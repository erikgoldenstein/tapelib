//! Lightweight in-process video preview player over GStreamer (`BGRA` frames for native UI +
//! optional audio output).
//!
//! Supports both local files (e.g. checked-out proxies) and arbitrary `std::io::Read` byte
//! streams (e.g. authenticated fragmented-MP4 live streams from `tapelib-server`). Frames are
//! paced by GStreamer's clock (`appsink sync=true drop=true`) so the UI simply polls the latest
//! frame without building a custom A/V sync clock.

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

/// One decoded preview frame in tight `BGRA` pixel order (matching GPUI's `RenderImage`).
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub position_s: f64,
}

/// Source for [`PreviewPlayer`].
pub enum PreviewSource {
    /// Local media file (e.g. a local editing proxy).
    File { path: PathBuf, start_s: f64 },
    /// Byte stream (e.g. fragmented MP4 from `GET /v1/contents/{cid}/stream`).
    Stream {
        reader: Box<dyn Read + Send>,
        start_offset_s: f64,
    },
}

impl std::fmt::Debug for PreviewSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File { path, start_s } => f
                .debug_struct("File")
                .field("path", path)
                .field("start_s", start_s)
                .finish(),
            Self::Stream { start_offset_s, .. } => f
                .debug_struct("Stream")
                .field("start_offset_s", start_offset_s)
                .finish_non_exhaustive(),
        }
    }
}

struct SharedState {
    frame: Option<VideoFrame>,
    frame_seq: u64,
    position_s: f64,
    ended: bool,
    error: Option<String>,
}

/// Live GStreamer preview player handle. Stopping or dropping it tears down the pipeline cleanly.
pub struct PreviewPlayer {
    pipeline: gst::Pipeline,
    volume: Arc<Mutex<Option<gst::Element>>>,
    shared: Arc<Mutex<SharedState>>,
    stop: Arc<AtomicBool>,
    paused: AtomicBool,
    muted: AtomicBool,
    threads: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for PreviewPlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewPlayer")
            .field("paused", &self.paused.load(Ordering::Relaxed))
            .field("muted", &self.muted.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl PreviewPlayer {
    /// Starts decoding and playing `source`, scaling video down to at most `max_width` pixels
    /// while preserving aspect ratio.
    pub fn start(source: PreviewSource, max_width: u32, muted: bool) -> Result<Self> {
        crate::init()?;
        let max_w = max_width.clamp(160, 1280) & !1;
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();

        let pipeline = gst::Pipeline::new();
        let dec = gst::ElementFactory::make("decodebin").build()?;
        let mut start_offset_s = 0.0;
        let mut seek_file_to: Option<f64> = None;

        let src: gst::Element = match source {
            PreviewSource::File { path, start_s } => {
                if start_s > 0.05 {
                    seek_file_to = Some(start_s);
                }
                gst::ElementFactory::make("filesrc")
                    .property("location", &path)
                    .build()?
            }
            PreviewSource::Stream {
                mut reader,
                start_offset_s: off,
            } => {
                start_offset_s = off.max(0.0);
                let appsrc = gst::ElementFactory::make("appsrc")
                    .property("is-live", false)
                    .property("block", true)
                    .property("max-bytes", 2u64 * 1024 * 1024)
                    .build()?
                    .downcast::<gst_app::AppSrc>()
                    .map_err(|_| anyhow!("appsrc downcast failed"))?;
                appsrc.set_stream_type(gst_app::AppStreamType::Stream);
                let src_for_thread = appsrc.clone();
                let stop_feed = stop.clone();
                let feed = std::thread::Builder::new()
                    .name("tapelib-preview-feed".into())
                    .spawn(move || {
                        let mut buf = vec![0u8; 64 * 1024];
                        while !stop_feed.load(Ordering::Relaxed) {
                            match reader.read(&mut buf) {
                                Ok(0) | Err(_) => {
                                    let _ = src_for_thread.end_of_stream();
                                    break;
                                }
                                Ok(n) => {
                                    let gbuf = gst::Buffer::from_slice(buf[..n].to_vec());
                                    if src_for_thread.push_buffer(gbuf).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    })?;
                threads.push(feed);
                appsrc.upcast()
            }
        };

        let appsink = gst::ElementFactory::make("appsink")
            .property("sync", true)
            .property("drop", true)
            .property("max-buffers", 2u32)
            .property("emit-signals", false)
            .build()?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("appsink downcast failed"))?;

        pipeline.add_many([&src, &dec])?;
        gst::Element::link_many([&src, &dec])?;

        let video_linked = Arc::new(Mutex::new(false));
        let audio_linked = Arc::new(Mutex::new(false));
        let volume_slot: Arc<Mutex<Option<gst::Element>>> = Arc::new(Mutex::new(None));
        let weak = pipeline.downgrade();
        let sink_clone = appsink.clone();
        let vol_clone = volume_slot.clone();

        dec.connect_pad_added(move |_, pad| {
            let Some(pipeline) = weak.upgrade() else {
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
                if *vl {
                    link_fakesink(&pipeline, pad);
                    return;
                }
                let src_w = st
                    .get::<i32>("width")
                    .ok()
                    .unwrap_or(640)
                    .max(2)
                    .cast_unsigned();
                let src_h = st
                    .get::<i32>("height")
                    .ok()
                    .unwrap_or(360)
                    .max(2)
                    .cast_unsigned();
                let out_w = src_w.min(max_w).max(2) & !1;
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let out_h = ((f64::from(out_w) * f64::from(src_h) / f64::from(src_w)).round()
                    as u32)
                    .max(2)
                    & !1;
                let sink_el: gst::Element = sink_clone.clone().upcast();
                if let (Ok(q), Ok(conv), Ok(scale), Ok(cf)) = (
                    gst::ElementFactory::make("queue")
                        .property("max-size-buffers", 4u32)
                        .property("max-size-bytes", 0u32)
                        .property("max-size-time", 0u64)
                        .build(),
                    gst::ElementFactory::make("videoconvert").build(),
                    gst::ElementFactory::make("videoscale").build(),
                    gst::ElementFactory::make("capsfilter")
                        .property(
                            "caps",
                            gst::Caps::builder("video/x-raw")
                                .field("format", "BGRA")
                                .field("width", i32::try_from(out_w).unwrap_or(480))
                                .field("height", i32::try_from(out_h).unwrap_or(270))
                                .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                                .build(),
                        )
                        .build(),
                ) {
                    let els = [&q, &conv, &scale, &cf, &sink_el];
                    if pipeline.add_many(els).is_ok()
                        && gst::Element::link_many(els).is_ok()
                        && q.static_pad("sink").is_some_and(|sp| pad.link(&sp).is_ok())
                    {
                        for e in els {
                            let _ = e.sync_state_with_parent();
                        }
                        *vl = true;
                        return;
                    }
                }
                link_fakesink(&pipeline, pad);
            } else if name.starts_with("audio/x-raw") {
                let mut al = audio_linked
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if *al {
                    link_fakesink(&pipeline, pad);
                    return;
                }
                if let (Ok(q), Ok(conv), Ok(resamp), Ok(vol), Ok(asink)) = (
                    gst::ElementFactory::make("queue").build(),
                    gst::ElementFactory::make("audioconvert").build(),
                    gst::ElementFactory::make("audioresample").build(),
                    gst::ElementFactory::make("volume")
                        .property("mute", muted)
                        .build(),
                    gst::ElementFactory::make("autoaudiosink").build(),
                ) {
                    let els = [&q, &conv, &resamp, &vol, &asink];
                    if pipeline.add_many(els).is_ok()
                        && gst::Element::link_many(els).is_ok()
                        && q.static_pad("sink").is_some_and(|sp| pad.link(&sp).is_ok())
                    {
                        for e in els {
                            let _ = e.sync_state_with_parent();
                        }
                        if let Ok(mut g) = vol_clone.lock() {
                            *g = Some(vol);
                        }
                        *al = true;
                        return;
                    }
                }
                link_fakesink(&pipeline, pad);
            } else {
                link_fakesink(&pipeline, pad);
            }
        });

        let shared = Arc::new(Mutex::new(SharedState {
            frame: None,
            frame_seq: 0,
            position_s: start_offset_s.max(seek_file_to.unwrap_or(0.0)),
            ended: false,
            error: None,
        }));

        if let Some(seek_s) = seek_file_to {
            pipeline.set_state(gst::State::Paused)?;
            let _ = pipeline.state(crate::ct(Duration::from_secs(5)));
            let _ = pipeline.seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                crate::ct(Duration::from_secs_f64(seek_s)),
            );
        }
        pipeline.set_state(gst::State::Playing)?;

        // Pull frames from appsink and publish the latest tight BGRA buffer.
        let shared_pull = shared.clone();
        let stop_pull = stop.clone();
        let pipe_bus = pipeline.clone();
        let pull = std::thread::Builder::new()
            .name("tapelib-preview-pull".into())
            .spawn(move || {
                let bus = pipe_bus.bus();
                while !stop_pull.load(Ordering::Relaxed) {
                    if let Some(bus) = &bus {
                        while let Some(msg) = bus.pop() {
                            match msg.view() {
                                gst::MessageView::Eos(_) => {
                                    if let Ok(mut g) = shared_pull.lock() {
                                        g.ended = true;
                                    }
                                    return;
                                }
                                gst::MessageView::Error(e) => {
                                    if let Ok(mut g) = shared_pull.lock() {
                                        g.error = Some(e.error().to_string());
                                        g.ended = true;
                                    }
                                    return;
                                }
                                _ => {}
                            }
                        }
                    }

                    if let Some(sample) =
                        appsink.try_pull_sample(crate::ct(Duration::from_millis(50)))
                        && let Some(frame) = extract_bgra_frame(&sample, start_offset_s)
                        && let Ok(mut g) = shared_pull.lock()
                    {
                        g.position_s = frame.position_s;
                        g.frame = Some(frame);
                        g.frame_seq = g.frame_seq.wrapping_add(1);
                    }
                }
            })?;
        threads.push(pull);

        Ok(Self {
            pipeline,
            volume: volume_slot,
            shared,
            stop,
            paused: AtomicBool::new(false),
            muted: AtomicBool::new(muted),
            threads,
        })
    }

    /// Toggles pause/play on the live GStreamer pipeline.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        let state = if paused {
            gst::State::Paused
        } else {
            gst::State::Playing
        };
        let _ = self.pipeline.set_state(state);
    }

    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Mutes or unmutes audio output if an audio branch is linked.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
        if let Ok(g) = self.volume.lock()
            && let Some(vol) = g.as_ref()
        {
            vol.set_property("mute", muted);
        }
    }

    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Returns a newer frame if `frame_seq > last_seen_seq`.
    #[must_use]
    pub fn take_if_newer(&self, last_seen_seq: u64) -> Option<(u64, VideoFrame)> {
        let g = self.shared.lock().ok()?;
        if g.frame_seq == last_seen_seq {
            None
        } else {
            g.frame.clone().map(|f| (g.frame_seq, f))
        }
    }

    #[must_use]
    pub fn position_s(&self) -> f64 {
        self.shared.lock().map_or(0.0, |g| g.position_s)
    }

    #[must_use]
    pub fn is_ended(&self) -> bool {
        self.shared.lock().is_ok_and(|g| g.ended)
    }

    #[must_use]
    pub fn error(&self) -> Option<String> {
        self.shared.lock().ok().and_then(|g| g.error.clone())
    }
}

impl Drop for PreviewPlayer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

fn extract_bgra_frame(sample: &gst::Sample, start_offset_s: f64) -> Option<VideoFrame> {
    let caps = sample.caps()?;
    let st = caps.structure(0)?;
    let w = u32::try_from(st.get::<i32>("width").ok()?).ok()?;
    let h = u32::try_from(st.get::<i32>("height").ok()?).ok()?;
    let buf = sample.buffer()?;
    #[allow(clippy::cast_precision_loss)]
    let pts_s = buf
        .pts()
        .map_or(0.0, |t| t.nseconds() as f64 / 1_000_000_000.0);
    let map = buf.map_readable().ok()?;
    let row_bytes = (w as usize) * 4;
    let h_usize = h as usize;
    if h_usize == 0 || map.len() < row_bytes * h_usize {
        return None;
    }
    let stride = map.len() / h_usize;
    let mut bgra = Vec::with_capacity(row_bytes * h_usize);
    if stride == row_bytes {
        bgra.extend_from_slice(&map[..row_bytes * h_usize]);
    } else {
        for y in 0..h_usize {
            let start = y * stride;
            bgra.extend_from_slice(&map[start..start + row_bytes]);
        }
    }
    Some(VideoFrame {
        width: w,
        height: h,
        bgra,
        position_s: start_offset_s + pts_s,
    })
}

fn link_fakesink(pipeline: &gst::Pipeline, pad: &gst::Pad) {
    if let Ok(sink) = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        && pipeline.add(&sink).is_ok()
        && let Some(sp) = sink.static_pad("sink")
        && pad.link(&sp).is_ok()
    {
        let _ = sink.sync_state_with_parent();
    }
}
