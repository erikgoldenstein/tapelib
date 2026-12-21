//! On-demand live transcoding and remuxing to fragmented MP4 (`video/mp4`) over stdout, for
//! browser playback without waiting for prebuilt worker proxies.
//!
//! Uses only LGPL/BSD GStreamer elements (`openh264enc`, `avenc_aac`, `mp4mux`, `appsink`).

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

/// Builds a fast remux pipeline (`parsebin` → `h264parse` (+ optional `aacparse`) → `mp4mux` → `appsink`).
fn build_remux_pipeline(input: &Path) -> Result<(gst::Pipeline, gst_app::AppSink)> {
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc")
        .property("location", input)
        .build()?;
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
                && link_branch_to_mux(&pipeline, pad, &[&q, &h264p, &cf], &mux, "video_%u")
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
                && link_branch_to_mux(&pipeline, pad, &[&q, &aacp], &mux, "audio_%u")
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

/// Builds a live transcode pipeline (`decodebin` → `openh264enc` + `avenc_aac` → `mp4mux` → `appsink`).
fn build_transcode_pipeline(
    input: &Path,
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
    let src = gst::ElementFactory::make("filesrc")
        .property("location", input)
        .build()?;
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
/// When `start_s > 0.0`, seeks to the nearest keyframe at or before `start_s` before streaming
/// bytes to `out`, so the output always starts cleanly with the MP4 `ftyp`/`moov` header.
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

    // Seeking mid-stream on raw MPEG-TS works much more reliably through decodebin (transcode)
    // than through parsebin remux; keep remux for start_s == 0 or seekable containers.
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
            can_remux && video.height <= 1080 && (start_s <= 0.05 || info.seekable)
        }
        _ => false,
    };

    let (pipeline, sink) = if use_remux {
        build_remux_pipeline(input)?
    } else {
        let max_h = quality.max_height().unwrap_or(720);
        build_transcode_pipeline(input, video.width, video.height, video.fps, max_h)?
    };

    if start_s > 0.05 {
        pipeline.set_state(gst::State::Paused)?;
        let (r, _, _) = pipeline.state(ct(Duration::from_secs(15)));
        r.map_err(|e| anyhow!("preroll failed: {e}"))?;
        let mut seek_q = gst::query::Seeking::new(gst::Format::Time);
        if pipeline.query(&mut seek_q) && seek_q.result().0 {
            let seek_pos = ct(Duration::from_secs_f64(start_s));
            if pipeline
                .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, seek_pos)
                .is_ok()
            {
                let _ = pipeline.state(ct(Duration::from_secs(10)));
            }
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
