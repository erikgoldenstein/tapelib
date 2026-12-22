//! On-demand live transcoding, remuxing, and poster frame extraction via `GStreamer`.
//!
//! - Live streaming produces fragmented MP4 (`video/mp4`) written to any `std::io::Write`
//!   (typically stdout of an isolated `tapelib live-stream` subprocess).
//! - Seeking on unindexed MPEG-TS (`.ts`) jumps directly to the packet-aligned (`0x47`) byte
//!   offset via `fdsrc` so jumping to the middle of a clip starts immediately at that point
//!   rather than restarting from 0:00.
//! - Uses only LGPL/BSD GStreamer elements (`openh264enc`, `avenc_aac`, `mp4mux`, `jpegenc`).

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::ct;

/// Live playback quality / mode preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveQuality {
    /// Remux directly to fragmented MP4 when source is browser-compatible H.264 (+ optional
    /// AAC); otherwise live-transcode to 720p.
    Auto,
    /// Copy H.264 video stream without re-encoding (requires browser-compatible H.264 + optional AAC).
    Remux,
    P1080,
    P720,
    P480,
    P360,
}

impl LiveQuality {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "remux" | "copy" => Ok(Self::Remux),
            "1080p" | "1080" => Ok(Self::P1080),
            "720p" | "720" => Ok(Self::P720),
            "480p" | "480" => Ok(Self::P480),
            "360p" | "360" => Ok(Self::P360),
            other => bail!("unknown live stream quality {other:?}"),
        }
    }

    #[must_use]
    pub fn max_height(self) -> Option<u32> {
        match self {
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
            Self::P480 => Some(480),
            Self::P360 => Some(360),
            Self::Auto | Self::Remux => None,
        }
    }
}

/// Returns `(is_h264, has_audio, audio_is_aac)` from a `MediaInspection`.
fn source_codec_flags(info: &tapelib_media::MediaInspection) -> (bool, bool, bool) {
    let v = info.video.iter().find(|v| !v.is_image);
    let is_h264 = v.is_some_and(|v| v.codec == "video/x-h264");
    let has_audio = !info.audio.is_empty();
    let audio_is_aac = info
        .audio
        .first()
        .is_some_and(|a| a.codec == "audio/mpeg" && a.caps.contains("mpegversion=(int)4"));
    (is_h264, has_audio, audio_is_aac)
}

/// Detects whether a file is an MPEG-TS container (`video/mpegts` or `.ts`/`.m2ts`/`.mts`/`.m2t`).
fn is_mpegts(input: &Path, info: &tapelib_media::MediaInspection) -> bool {
    if info
        .container
        .as_deref()
        .is_some_and(|c| c.contains("mpegts"))
    {
        return true;
    }
    input.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "ts" | "m2ts" | "mts" | "m2t"
        )
    })
}

/// Finds an MPEG-TS (`0x47` every 188 or 192 bytes) packet boundary near `approx_offset`.
fn find_ts_sync_offset(file: &mut File, approx_offset: u64) -> Result<u64> {
    let len = file.metadata()?.len();
    if approx_offset == 0 || len < 188 * 4 {
        return Ok(0);
    }
    let start = approx_offset.min(len.saturating_sub(188 * 4));
    file.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; 4096];
    let n = file.read(&mut buf)?;
    buf.truncate(n);
    for stride in [188usize, 192usize] {
        if buf.len() >= stride * 3 {
            for i in 0..=(buf.len() - stride * 3) {
                let off = if stride == 192 { 4 } else { 0 };
                if buf[i + off] == 0x47
                    && buf[i + stride + off] == 0x47
                    && buf[i + stride * 2 + off] == 0x47
                {
                    return Ok(start + i as u64);
                }
            }
        }
    }
    // Fallback to nearest 188-byte boundary.
    Ok((start / 188) * 188)
}

/// Builds the source element (`filesrc` normally, or `fdsrc` pre-seeked to a packet boundary for
/// mid-stream MPEG-TS seeking). Keeps the opened `File` alive for the pipeline's lifetime.
fn make_source_element(
    input: &Path,
    info: &tapelib_media::MediaInspection,
    start_s: f64,
) -> Result<(gst::Element, Option<File>, bool)> {
    if start_s > 0.25
        && is_mpegts(input, info)
        && let Some(dur) = info.duration_s
        && dur > 0.5
    {
        let mut f = File::open(input)?;
        let len = f.metadata()?.len();
        let ratio = (start_s / dur).clamp(0.0, 0.985);
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let approx = ((len as f64) * ratio) as u64;
        let aligned = find_ts_sync_offset(&mut f, approx)?;
        if aligned > 0 {
            f.seek(SeekFrom::Start(aligned))?;
            let fd = f.as_raw_fd();
            let src = gst::ElementFactory::make("fdsrc")
                .property("fd", fd)
                .build()?;
            return Ok((src, Some(f), true));
        }
    }
    let src = gst::ElementFactory::make("filesrc")
        .property("location", input)
        .build()?;
    Ok((src, None, false))
}

fn link_fakesink(pipeline: &gst::Pipeline, pad: &gst::Pad) {
    if let Ok(sink) = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        && pipeline.add(&sink).is_ok()
    {
        let _ = sink.sync_state_with_parent();
        if let Some(sp) = sink.static_pad("sink") {
            let _ = pad.link(&sp);
        }
    }
}

fn link_branch_to_mux(
    pipeline: &gst::Pipeline,
    src_pad: &gst::Pad,
    elems: &[&gst::Element],
    mux: &gst::Element,
    mux_pad_template: &str,
    pad_offset_ns: i64,
) -> bool {
    if pipeline.add_many(elems).is_err() {
        return false;
    }
    if gst::Element::link_many(elems).is_err() {
        let _ = pipeline.remove_many(elems);
        return false;
    }
    for el in elems {
        let _ = el.sync_state_with_parent();
    }
    let Some(first_sink) = elems.first().and_then(|e| e.static_pad("sink")) else {
        let _ = pipeline.remove_many(elems);
        return false;
    };
    let Some(last_src) = elems.last().and_then(|e| e.static_pad("src")) else {
        let _ = pipeline.remove_many(elems);
        return false;
    };
    if src_pad.link(&first_sink).is_err() {
        let _ = pipeline.remove_many(elems);
        return false;
    }
    if pad_offset_ns > 0 {
        last_src.set_offset(pad_offset_ns);
    }
    let Some(mux_sink) = mux.request_pad_simple(mux_pad_template) else {
        let _ = src_pad.unlink(&first_sink);
        let _ = pipeline.remove_many(elems);
        return false;
    };
    if last_src.link(&mux_sink).is_err() {
        mux.release_request_pad(&mux_sink);
        let _ = src_pad.unlink(&first_sink);
        let _ = pipeline.remove_many(elems);
        return false;
    }
    true
}

fn make_mux_and_sink() -> Result<(gst::Element, gst_app::AppSink)> {
    let mux = gst::ElementFactory::make("mp4mux")
        .property("fragment-duration", 500u32)
        .build()?;
    let sink = gst_app::AppSink::builder()
        .sync(false)
        .max_buffers(32)
        .drop(false)
        .build();
    Ok((mux, sink))
}

fn make_mux_queue() -> Result<gst::Element, gst::glib::BoolError> {
    gst::ElementFactory::make("queue")
        .property("max-size-buffers", 0u32)
        .property("max-size-time", 0u64)
        .property("max-size-bytes", 33_554_432u32)
        .build()
}

/// Builds a fast remux pipeline (`src ! parsebin` → `h264parse` (+ optional `aacparse`) → `mp4mux` → `appsink`).
fn build_remux_pipeline(src: gst::Element) -> Result<(gst::Pipeline, gst_app::AppSink)> {
    let pipeline = gst::Pipeline::new();
    let parse = gst::ElementFactory::make("parsebin").build()?;
    let (mux, sink) = make_mux_and_sink()?;
    let sink_el: gst::Element = sink.clone().upcast();

    pipeline.add_many([&src, &parse, &mux, &sink_el])?;
    gst::Element::link_many([&src, &parse])?;
    gst::Element::link_many([&mux, &sink_el])?;

    let video_linked = Arc::new(Mutex::new(false));
    let audio_linked = Arc::new(Mutex::new(false));
    let weak = pipeline.downgrade();
    let mux_weak = mux.downgrade();

    parse.connect_pad_added(move |_, pad| {
        let (Some(pipeline), Some(mux)) = (weak.upgrade(), mux_weak.upgrade()) else {
            return;
        };
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let Some(st) = caps.structure(0) else {
            link_fakesink(&pipeline, pad);
            return;
        };
        let name = st.name().as_str();

        if name == "video/x-h264" {
            let mut vl = video_linked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*vl
                && let (Ok(q), Ok(h264p), Ok(cf)) = (
                    make_mux_queue(),
                    gst::ElementFactory::make("h264parse")
                        .property("config-interval", -1i32)
                        .build(),
                    gst::ElementFactory::make("capsfilter")
                        .property(
                            "caps",
                            gst::Caps::builder("video/x-h264")
                                .field("stream-format", "avc")
                                .field("alignment", "au")
                                .build(),
                        )
                        .build(),
                )
                && link_branch_to_mux(&pipeline, pad, &[&q, &h264p, &cf], &mux, "video_%u", 0)
            {
                *vl = true;
                return;
            }
            link_fakesink(&pipeline, pad);
        } else if name == "audio/mpeg" {
            let mut al = audio_linked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*al
                && let (Ok(q), Ok(aacp)) = (
                    make_mux_queue(),
                    gst::ElementFactory::make("aacparse").build(),
                )
                && link_branch_to_mux(&pipeline, pad, &[&q, &aacp], &mux, "audio_%u", 0)
            {
                *al = true;
                return;
            }
            link_fakesink(&pipeline, pad);
        } else {
            link_fakesink(&pipeline, pad);
        }
    });

    Ok((pipeline, sink))
}

/// Builds a live transcode pipeline (`src ! decodebin` → `openh264enc` + `avenc_aac` → `mp4mux` → `appsink`).
fn build_transcode_pipeline(
    src: gst::Element,
    src_w: u32,
    src_h: u32,
    src_fps: f64,
    max_height: u32,
) -> Result<(gst::Pipeline, gst_app::AppSink)> {
    let h = src_h.min(max_height).max(2) & !1;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let w =
        ((f64::from(h) * f64::from(src_w) / f64::from(src_h.max(1))).round() as u32).max(2) & !1;
    let clamped_fps = if src_fps > 60.0 {
        60.0
    } else if src_fps <= 0.0 {
        30.0
    } else {
        src_fps
    };
    let fps = crate::proxy::timebase(clamped_fps);
    let fps_f = f64::from(fps.0) / f64::from(fps.1);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let gop = fps_f.round().clamp(12.0, 60.0) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bitrate = ((f64::from(w) * f64::from(h) * fps_f * 0.075) as u32).clamp(350_000, 6_000_000);
    let threads = std::thread::available_parallelism()
        .map_or(2, |n| u32::try_from(n.get()).unwrap_or(2).clamp(1, 4));

    let pipeline = gst::Pipeline::new();
    let dec = gst::ElementFactory::make("decodebin").build()?;
    let (mux, sink) = make_mux_and_sink()?;
    let sink_el: gst::Element = sink.clone().upcast();

    pipeline.add_many([&src, &dec, &mux, &sink_el])?;
    gst::Element::link_many([&src, &dec])?;
    gst::Element::link_many([&mux, &sink_el])?;

    let video_linked = Arc::new(Mutex::new(false));
    let audio_linked = Arc::new(Mutex::new(false));
    let weak = pipeline.downgrade();
    let mux_weak = mux.downgrade();

    dec.connect_pad_added(move |_, pad| {
        let (Some(pipeline), Some(mux)) = (weak.upgrade(), mux_weak.upgrade()) else {
            return;
        };
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let Some(st) = caps.structure(0) else {
            link_fakesink(&pipeline, pad);
            return;
        };
        let name = st.name().as_str();

        if name.starts_with("video/x-raw") {
            let mut vl = video_linked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*vl
                && let (
                    Ok(q),
                    Ok(conv),
                    Ok(rate),
                    Ok(scale),
                    Ok(v_caps),
                    Ok(enc),
                    Ok(h264p),
                    Ok(h264_caps),
                ) = (
                    make_mux_queue(),
                    gst::ElementFactory::make("videoconvert").build(),
                    gst::ElementFactory::make("videorate").build(),
                    gst::ElementFactory::make("videoscale").build(),
                    gst::ElementFactory::make("capsfilter")
                        .property(
                            "caps",
                            gst::Caps::builder("video/x-raw")
                                .field("format", "I420")
                                .field("width", i32::try_from(w).unwrap_or(1280))
                                .field("height", i32::try_from(h).unwrap_or(720))
                                .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                                .field("framerate", gst::Fraction::new(fps.0, fps.1))
                                .build(),
                        )
                        .build(),
                    gst::ElementFactory::make("openh264enc")
                        .property_from_str("complexity", "low")
                        .property_from_str("rate-control", "bitrate")
                        .property("bitrate", bitrate)
                        .property("gop-size", gop)
                        .property("multi-thread", threads)
                        .build(),
                    gst::ElementFactory::make("h264parse")
                        .property("config-interval", -1i32)
                        .build(),
                    gst::ElementFactory::make("capsfilter")
                        .property(
                            "caps",
                            gst::Caps::builder("video/x-h264")
                                .field("stream-format", "avc")
                                .field("alignment", "au")
                                .build(),
                        )
                        .build(),
                )
                && link_branch_to_mux(
                    &pipeline,
                    pad,
                    &[&q, &conv, &rate, &scale, &v_caps, &enc, &h264p, &h264_caps],
                    &mux,
                    "video_%u",
                    0,
                )
            {
                *vl = true;
                return;
            }
            link_fakesink(&pipeline, pad);
        } else if name.starts_with("audio/x-raw") {
            let mut al = audio_linked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*al
                && let (Ok(q), Ok(conv), Ok(resamp), Ok(a_caps), Ok(enc), Ok(aacp)) = (
                    make_mux_queue(),
                    gst::ElementFactory::make("audioconvert").build(),
                    gst::ElementFactory::make("audioresample").build(),
                    gst::ElementFactory::make("capsfilter")
                        .property(
                            "caps",
                            gst::Caps::builder("audio/x-raw")
                                .field("rate", 48_000i32)
                                .build(),
                        )
                        .build(),
                    gst::ElementFactory::make("avenc_aac")
                        .property("bitrate", 128_000i32)
                        .build(),
                    gst::ElementFactory::make("aacparse").build(),
                )
                && link_branch_to_mux(
                    &pipeline,
                    pad,
                    &[&q, &conv, &resamp, &a_caps, &enc, &aacp],
                    &mux,
                    "audio_%u",
                    0,
                )
            {
                *al = true;
                return;
            }
            link_fakesink(&pipeline, pad);
        } else {
            link_fakesink(&pipeline, pad);
        }
    });

    Ok((pipeline, sink))
}

/// Streams a fragmented MP4 of `input` directly to `out` (typically stdout).
///
/// When `start_s > 0.0`, jumps directly to the requested timestamp (using packet-aligned byte
/// seeking via `fdsrc` on unindexed MPEG-TS files, or container `TIME` seeking on indexed
/// formats like MP4/MOV/MKV).
pub fn stream_to_writer(
    input: &Path,
    quality: LiveQuality,
    start_s: f64,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let info = crate::inspect::inspect(input)?;
    let video = info
        .video
        .iter()
        .find(|v| !v.is_image)
        .ok_or_else(|| anyhow!("no video stream in {}", input.display()))?;
    let (is_h264, has_audio, audio_is_aac) = source_codec_flags(&info);
    let can_remux = is_h264 && (!has_audio || audio_is_aac);

    let (src_el, _keep_file_alive, pre_seeked) = make_source_element(input, &info, start_s)?;

    let use_remux = match quality {
        LiveQuality::Remux => {
            if !can_remux {
                bail!(
                    "cannot remux video={} audio_aac={} without transcoding",
                    video.codec,
                    audio_is_aac
                );
            }
            true
        }
        LiveQuality::Auto => {
            can_remux && video.height <= 1080 && (pre_seeked || start_s <= 0.05 || info.seekable)
        }
        _ => false,
    };

    let (pipeline, sink) = if use_remux {
        build_remux_pipeline(src_el)?
    } else {
        let max_h = quality.max_height().unwrap_or(720);
        build_transcode_pipeline(src_el, video.width, video.height, video.fps, max_h)?
    };

    // For indexed containers (MP4/MOV/MKV/etc.) that were not pre-seeked via fdsrc, seek in TIME
    // after preroll and drain any pre-seek preroll buffer before starting output.
    if !pre_seeked && start_s > 0.05 {
        pipeline.set_state(gst::State::Paused)?;
        let (r, _, _) = pipeline.state(ct(Duration::from_secs(15)));
        r.map_err(|e| anyhow!("preroll failed: {e}"))?;
        let seek_pos = ct(Duration::from_secs_f64(start_s));
        if pipeline
            .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, seek_pos)
            .is_ok()
        {
            let _ = pipeline.state(ct(Duration::from_secs(10)));
        }
    }

    pipeline.set_state(gst::State::Playing)?;

    let mut stream_err: Option<anyhow::Error> = None;
    loop {
        match sink.try_pull_sample(ct(Duration::from_secs(30))) {
            Some(sample) => {
                if let Some(buf) = sample.buffer() {
                    let map = buf.map_readable()?;
                    if let Err(e) = out.write_all(&map) {
                        if e.kind() == std::io::ErrorKind::BrokenPipe {
                            break;
                        }
                        stream_err = Some(e.into());
                        break;
                    }
                    let _ = out.flush();
                }
            }
            None => {
                if sink.is_eos() {
                    break;
                }
                if let Some(bus) = pipeline.bus() {
                    while let Some(msg) = bus.pop() {
                        if let gst::MessageView::Error(e) = msg.view() {
                            stream_err = Some(anyhow!(
                                "{} ({})",
                                e.error(),
                                e.debug().map(|d| d.to_string()).unwrap_or_default()
                            ));
                            break;
                        }
                    }
                }
                if stream_err.is_none() {
                    stream_err = Some(anyhow!("live stream stalled waiting for buffers"));
                }
                break;
            }
        }
    }

    let _ = pipeline.set_state(gst::State::Null);
    if let Some(e) = stream_err {
        return Err(e);
    }
    Ok(())
}

/// Computes target `(width, height, fps_num, fps_den, bitrate_bps)` for a live transcode tier.
/// Low-bandwidth tiers (`480p`/`360p`) cap framerate at 30 fps to double encode throughput.
fn transcode_profile(
    src_w: u32,
    src_h: u32,
    src_fps: f64,
    max_height: u32,
) -> (u32, u32, (i32, i32), u32, u32) {
    let h = src_h.min(max_height).max(2) & !1;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let w =
        ((f64::from(h) * f64::from(src_w) / f64::from(src_h.max(1))).round() as u32).max(2) & !1;
    let fps_cap = if max_height <= 480 { 30.0 } else { 60.0 };
    let clamped_fps = if src_fps > fps_cap {
        fps_cap
    } else if src_fps <= 0.0 {
        30.0
    } else {
        src_fps
    };
    let fps = crate::proxy::timebase(clamped_fps);
    let fps_f = f64::from(fps.0) / f64::from(fps.1);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let gop = fps_f.round().clamp(12.0, 60.0) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bitrate = ((f64::from(w) * f64::from(h) * fps_f * 0.075) as u32).clamp(350_000, 6_000_000);
    (w, h, fps, gop, bitrate)
}

fn make_hls_splitmux(
    start_segment: u32,
    segment_secs: u32,
    out_dir: &Path,
) -> Result<gst::Element> {
    let muxer = gst::ElementFactory::make("mpegtsmux").build()?;
    let split = gst::ElementFactory::make("splitmuxsink")
        .property("muxer", &muxer)
        .property("max-size-time", u64::from(segment_secs) * 1_000_000_000u64)
        .property("send-keyframe-requests", true)
        .property("start-index", i32::try_from(start_segment).unwrap_or(0))
        .build()?;
    let dir_for_loc = out_dir.to_path_buf();
    split.connect("format-location", false, move |vals| {
        let idx: u32 = vals[1].get().unwrap_or(0);
        let path = dir_for_loc.join(format!(".tmp_seg_{idx:06}.ts"));
        Some(path.to_string_lossy().into_owned().into())
    });
    Ok(split)
}

fn build_hls_remux_pipeline(
    src: gst::Element,
    split: gst::Element,
    pad_offset_ns: i64,
) -> Result<gst::Pipeline> {
    let pipeline = gst::Pipeline::new();
    let parse = gst::ElementFactory::make("parsebin").build()?;
    pipeline.add_many([&src, &parse, &split])?;
    gst::Element::link_many([&src, &parse])?;

    let video_linked = Arc::new(Mutex::new(false));
    let audio_linked = Arc::new(Mutex::new(false));
    let weak = pipeline.downgrade();
    let split_weak = split.downgrade();

    parse.connect_pad_added(move |_, pad| {
        let (Some(pipeline), Some(split)) = (weak.upgrade(), split_weak.upgrade()) else {
            return;
        };
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let Some(st) = caps.structure(0) else {
            link_fakesink(&pipeline, pad);
            return;
        };
        let name = st.name().as_str();
        if name == "video/x-h264" {
            let mut vl = video_linked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*vl
                && let (Ok(q), Ok(h264p), Ok(cf)) = (
                    make_mux_queue(),
                    gst::ElementFactory::make("h264parse")
                        .property("config-interval", -1i32)
                        .build(),
                    gst::ElementFactory::make("capsfilter")
                        .property(
                            "caps",
                            gst::Caps::builder("video/x-h264")
                                .field("stream-format", "byte-stream")
                                .field("alignment", "au")
                                .build(),
                        )
                        .build(),
                )
                && link_branch_to_mux(
                    &pipeline,
                    pad,
                    &[&q, &h264p, &cf],
                    &split,
                    "video",
                    pad_offset_ns,
                )
            {
                *vl = true;
                return;
            }
            link_fakesink(&pipeline, pad);
        } else if name == "audio/mpeg" {
            let mut al = audio_linked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*al
                && let (Ok(q), Ok(aacp), Ok(cf)) = (
                    make_mux_queue(),
                    gst::ElementFactory::make("aacparse").build(),
                    gst::ElementFactory::make("capsfilter")
                        .property(
                            "caps",
                            gst::Caps::builder("audio/mpeg")
                                .field("mpegversion", 4i32)
                                .field("stream-format", "adts")
                                .build(),
                        )
                        .build(),
                )
                && link_branch_to_mux(
                    &pipeline,
                    pad,
                    &[&q, &aacp, &cf],
                    &split,
                    "audio_%u",
                    pad_offset_ns,
                )
            {
                *al = true;
                return;
            }
            link_fakesink(&pipeline, pad);
        } else {
            link_fakesink(&pipeline, pad);
        }
    });

    Ok(pipeline)
}

fn build_hls_transcode_pipeline(
    src: gst::Element,
    split: gst::Element,
    src_w: u32,
    src_h: u32,
    src_fps: f64,
    max_height: u32,
    pad_offset_ns: i64,
) -> Result<gst::Pipeline> {
    let (w, h, fps, gop, bitrate) = transcode_profile(src_w, src_h, src_fps, max_height);
    let threads = std::thread::available_parallelism()
        .map_or(2, |n| u32::try_from(n.get()).unwrap_or(2).clamp(1, 4));

    let pipeline = gst::Pipeline::new();
    let dec = gst::ElementFactory::make("decodebin").build()?;
    pipeline.add_many([&src, &dec, &split])?;
    gst::Element::link_many([&src, &dec])?;

    let video_linked = Arc::new(Mutex::new(false));
    let audio_linked = Arc::new(Mutex::new(false));
    let weak = pipeline.downgrade();
    let split_weak = split.downgrade();

    dec.connect_pad_added(move |_, pad| {
        let (Some(pipeline), Some(split)) = (weak.upgrade(), split_weak.upgrade()) else {
            return;
        };
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let Some(st) = caps.structure(0) else {
            link_fakesink(&pipeline, pad);
            return;
        };
        let name = st.name().as_str();

        if name.starts_with("video/x-raw") {
            let mut vl = video_linked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*vl
                && let (
                    Ok(q),
                    Ok(conv),
                    Ok(rate),
                    Ok(scale),
                    Ok(v_caps),
                    Ok(enc),
                    Ok(h264p),
                    Ok(h264_caps),
                ) = (
                    make_mux_queue(),
                    gst::ElementFactory::make("videoconvert").build(),
                    gst::ElementFactory::make("videorate").build(),
                    gst::ElementFactory::make("videoscale").build(),
                    gst::ElementFactory::make("capsfilter")
                        .property(
                            "caps",
                            gst::Caps::builder("video/x-raw")
                                .field("format", "I420")
                                .field("width", i32::try_from(w).unwrap_or(1280))
                                .field("height", i32::try_from(h).unwrap_or(720))
                                .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                                .field("framerate", gst::Fraction::new(fps.0, fps.1))
                                .build(),
                        )
                        .build(),
                    gst::ElementFactory::make("openh264enc")
                        .property_from_str("complexity", "low")
                        .property_from_str("rate-control", "bitrate")
                        .property("bitrate", bitrate)
                        .property("gop-size", gop)
                        .property("multi-thread", threads)
                        .build(),
                    gst::ElementFactory::make("h264parse")
                        .property("config-interval", -1i32)
                        .build(),
                    gst::ElementFactory::make("capsfilter")
                        .property(
                            "caps",
                            gst::Caps::builder("video/x-h264")
                                .field("stream-format", "byte-stream")
                                .field("alignment", "au")
                                .build(),
                        )
                        .build(),
                )
                && link_branch_to_mux(
                    &pipeline,
                    pad,
                    &[&q, &conv, &rate, &scale, &v_caps, &enc, &h264p, &h264_caps],
                    &split,
                    "video",
                    pad_offset_ns,
                )
            {
                *vl = true;
                return;
            }
            link_fakesink(&pipeline, pad);
        } else if name.starts_with("audio/x-raw") {
            let mut al = audio_linked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*al
                && let (Ok(q), Ok(conv), Ok(resamp), Ok(a_caps), Ok(enc), Ok(aacp), Ok(aac_caps)) = (
                    make_mux_queue(),
                    gst::ElementFactory::make("audioconvert").build(),
                    gst::ElementFactory::make("audioresample").build(),
                    gst::ElementFactory::make("capsfilter")
                        .property(
                            "caps",
                            gst::Caps::builder("audio/x-raw")
                                .field("rate", 48_000i32)
                                .build(),
                        )
                        .build(),
                    gst::ElementFactory::make("avenc_aac")
                        .property("bitrate", 128_000i32)
                        .build(),
                    gst::ElementFactory::make("aacparse").build(),
                    gst::ElementFactory::make("capsfilter")
                        .property(
                            "caps",
                            gst::Caps::builder("audio/mpeg")
                                .field("mpegversion", 4i32)
                                .field("stream-format", "adts")
                                .build(),
                        )
                        .build(),
                )
                && link_branch_to_mux(
                    &pipeline,
                    pad,
                    &[&q, &conv, &resamp, &a_caps, &enc, &aacp, &aac_caps],
                    &split,
                    "audio_%u",
                    pad_offset_ns,
                )
            {
                *al = true;
                return;
            }
            link_fakesink(&pipeline, pad);
        } else {
            link_fakesink(&pipeline, pad);
        }
    });

    Ok(pipeline)
}

fn publish_tmp_segment(tmp_path: &Path) {
    let Some(name) = tmp_path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let Some(final_name) = name.strip_prefix(".tmp_") else {
        return;
    };
    let final_path = tmp_path.with_file_name(final_name);
    if std::fs::metadata(tmp_path).is_ok_and(|m| m.len() > 0) {
        let _ = std::fs::rename(tmp_path, final_path);
    } else {
        let _ = std::fs::remove_file(tmp_path);
    }
}

/// Continuously transcodes or remuxes `input` into atomic MPEG-TS HLS segments (`seg_000000.ts`,
/// `seg_000001.ts`, ...) inside `out_dir`, starting at `start_segment`.
///
/// Segments are written to `.tmp_seg_XXXXXX.ts` and atomically renamed to `seg_XXXXXX.ts` once
/// finalized by `splitmuxsink` so HTTP readers never see partial files. Timestamps are offset by
/// `start_segment * segment_secs` so mid-clip seeks and ABR quality switches stay seamlessly
/// aligned in Safari (`AVFoundation`) and `hls.js`.
pub fn stream_hls_segments(
    input: &Path,
    quality: LiveQuality,
    start_segment: u32,
    segment_secs: u32,
    out_dir: &Path,
) -> Result<()> {
    let seg_secs = segment_secs.clamp(2, 10);
    std::fs::create_dir_all(out_dir)?;

    let info = crate::inspect::inspect(input)?;
    let video = info
        .video
        .iter()
        .find(|v| !v.is_image)
        .ok_or_else(|| anyhow!("no video stream in {}", input.display()))?;
    let (is_h264, has_audio, audio_is_aac) = source_codec_flags(&info);
    let can_remux = is_h264 && (!has_audio || audio_is_aac);

    let start_s = f64::from(start_segment) * f64::from(seg_secs);
    let pad_offset_ns = i64::from(start_segment) * i64::from(seg_secs) * 1_000_000_000i64;
    let (src_el, _keep_file_alive, pre_seeked) = make_source_element(input, &info, start_s)?;

    let use_remux = match quality {
        LiveQuality::Remux => {
            if !can_remux {
                bail!(
                    "cannot remux video={} audio_aac={} without transcoding",
                    video.codec,
                    audio_is_aac
                );
            }
            true
        }
        LiveQuality::Auto => {
            can_remux && video.height <= 1080 && (pre_seeked || start_s <= 0.05 || info.seekable)
        }
        _ => false,
    };

    let split = make_hls_splitmux(start_segment, seg_secs, out_dir)?;
    let pipeline = if use_remux {
        build_hls_remux_pipeline(src_el, split, pad_offset_ns)?
    } else {
        let max_h = quality.max_height().unwrap_or(720);
        build_hls_transcode_pipeline(
            src_el,
            split,
            video.width,
            video.height,
            video.fps,
            max_h,
            pad_offset_ns,
        )?
    };

    if !pre_seeked && start_s > 0.05 {
        pipeline.set_state(gst::State::Paused)?;
        let (r, _, _) = pipeline.state(ct(Duration::from_secs(15)));
        r.map_err(|e| anyhow!("hls preroll failed: {e}"))?;
        let seek_pos = ct(Duration::from_secs_f64(start_s));
        if pipeline
            .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, seek_pos)
            .is_ok()
        {
            let _ = pipeline.state(ct(Duration::from_secs(10)));
        }
    }

    pipeline.set_state(gst::State::Playing)?;

    let bus = pipeline
        .bus()
        .ok_or_else(|| anyhow!("HLS pipeline missing bus"))?;
    let mut stream_err: Option<anyhow::Error> = None;
    for msg in bus.iter_timed(gst::ClockTime::NONE) {
        match msg.view() {
            gst::MessageView::Element(el) => {
                if let Some(st) = el.structure()
                    && st.name() == "splitmuxsink-fragment-closed"
                    && let Ok(loc) = st.get::<&str>("location")
                {
                    publish_tmp_segment(Path::new(loc));
                }
            }
            gst::MessageView::Eos(_) => break,
            gst::MessageView::Error(e) => {
                stream_err = Some(anyhow!(
                    "{} ({})",
                    e.error(),
                    e.debug().map(|d| d.to_string()).unwrap_or_default()
                ));
                break;
            }
            _ => {}
        }
    }

    let _ = pipeline.set_state(gst::State::Null);

    // Finalize any closed temp segment left at EOS, or clean up incomplete temp files on error.
    if let Ok(entries) = std::fs::read_dir(out_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".tmp_seg_"))
            {
                if stream_err.is_none() {
                    publish_tmp_segment(&path);
                } else {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }

    if let Some(e) = stream_err {
        return Err(e);
    }
    Ok(())
}

/// Extracts a single JPEG preview/poster frame from `input` at `at_s` (defaults to ~15% into the
/// clip, capped at 5s), scaled to at most `max_width` pixels wide.
pub fn poster_jpeg(input: &Path, at_s: Option<f64>, max_width: u32) -> Result<Vec<u8>> {
    let info = crate::inspect::inspect(input)?;
    let video = info
        .video
        .iter()
        .find(|v| !v.is_image)
        .or_else(|| info.video.first())
        .ok_or_else(|| anyhow!("no video or image stream in {}", input.display()))?;
    let target_s = at_s.unwrap_or_else(|| {
        let dur = info.duration_s.unwrap_or(0.0);
        if dur > 2.0 {
            (dur * 0.15).min(5.0)
        } else {
            0.0
        }
    });
    let w = video.width.min(max_width.clamp(64, 1280)).max(2) & !1;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let h = ((f64::from(w) * f64::from(video.height) / f64::from(video.width.max(1))).round()
        as u32)
        .max(2)
        & !1;

    let (src_el, _keep_file, pre_seeked) = make_source_element(input, &info, target_s)?;

    let pipeline = gst::Pipeline::new();
    let dec = gst::ElementFactory::make("decodebin").build()?;
    let sink = gst_app::AppSink::builder()
        .sync(false)
        .max_buffers(1)
        .build();
    let sink_el: gst::Element = sink.clone().upcast();

    pipeline.add_many([&src_el, &dec])?;
    src_el.link(&dec)?;

    let linked = Arc::new(Mutex::new(false));
    let weak = pipeline.downgrade();
    dec.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let name = caps
            .structure(0)
            .map(|s| s.name().to_string())
            .unwrap_or_default();
        if !name.starts_with("video/x-raw") {
            link_fakesink(&pipeline, pad);
            return;
        }
        let mut l = linked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *l {
            link_fakesink(&pipeline, pad);
            return;
        }
        if let (Ok(q), Ok(conv), Ok(scale), Ok(cf), Ok(jpeg)) = (
            gst::ElementFactory::make("queue").build(),
            gst::ElementFactory::make("videoconvert").build(),
            gst::ElementFactory::make("videoscale").build(),
            gst::ElementFactory::make("capsfilter")
                .property(
                    "caps",
                    gst::Caps::builder("video/x-raw")
                        .field("width", i32::try_from(w).unwrap_or(480))
                        .field("height", i32::try_from(h).unwrap_or(270))
                        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                        .build(),
                )
                .build(),
            gst::ElementFactory::make("jpegenc")
                .property("quality", 82i32)
                .build(),
        ) {
            let elems = [&q, &conv, &scale, &cf, &jpeg, &sink_el];
            if pipeline.add_many(elems).is_ok() && gst::Element::link_many(elems).is_ok() {
                for el in elems {
                    let _ = el.sync_state_with_parent();
                }
                if let Some(q_sink) = q.static_pad("sink")
                    && pad.link(&q_sink).is_ok()
                {
                    *l = true;
                    return;
                }
            }
        }
        link_fakesink(&pipeline, pad);
    });

    pipeline.set_state(gst::State::Paused)?;
    let (r, _, _) = pipeline.state(ct(Duration::from_secs(15)));
    r.map_err(|e| anyhow!("poster preroll failed: {e}"))?;

    if !pre_seeked && target_s > 0.05 {
        let _ = pipeline.seek_simple(
            gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
            ct(Duration::from_secs_f64(target_s)),
        );
        let _ = pipeline.state(ct(Duration::from_secs(10)));
    }

    let sample = sink
        .try_pull_preroll(ct(Duration::from_secs(10)))
        .ok_or_else(|| anyhow!("no poster frame decoded"))?;
    let bytes = sample
        .buffer()
        .ok_or_else(|| anyhow!("poster sample has no buffer"))?
        .map_readable()?
        .to_vec();
    let _ = pipeline.set_state(gst::State::Null);
    Ok(bytes)
}
