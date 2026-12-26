//! GStreamer adapter (MediaProbe and derivative ports): source facts, demux-only frame scan,
//! decode health, and proxies under the proxy contract (PLAN "The edit → render loop").
//!
//! GStreamer runs in the worker process only; a crash on a corrupt file takes down a worker
//! job, never custody (Risks: worker isolation, quarantine).

pub mod analyze;
mod analyze_dsp;
mod analyze_flow;
pub mod derive;
pub mod gyro;
pub mod hw;
pub mod inputs;
pub mod inspect;
pub mod lens;
pub mod live;
pub mod player;
pub mod proxy;
pub mod render;
pub mod sysbench;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_pbutils as pbutils;
use pbutils::prelude::*;
use serde::{Deserialize, Serialize};

pub use gstreamer;

/// Initializes GStreamer once per process.
pub fn init() -> Result<()> {
    gst::init()?;
    Ok(())
}

pub fn ct(d: Duration) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Reorders `decodebin` candidate video decoders so deterministic software decoders (`avdec_*`)
/// are preferred ahead of hardware decoders (`va*`, `nv*`, `v4l2*`, `qsv*`) for this pipeline.
///
/// Hardware decoders (`vah264dec`/`vah265dec`/`nvh264dec`/`nvh265dec`) do not support
/// `output-corrupt=false` and frequently emit zeroed NV12 surfaces (`Y=0, U=0, V=0` -> solid green
/// frames with motion residual outlines) after flush-seeks on MPEG-TS, open-GOP, or non-IDR
/// streams. Hardware decoders remain at the end of the candidate list as a fallback.
pub fn prefer_software_video_decoders(decodebin: &gst::Element) {
    decodebin.connect("autoplug-sort", false, |values| {
        let factories = values.get(3)?.get::<gst::glib::ValueArray>().ok()?;
        let mut sw = Vec::with_capacity(factories.len());
        let mut hw = Vec::new();
        for val in factories.as_slice() {
            let is_hw_video_dec = val.get::<gst::ElementFactory>().is_ok_and(|f| {
                let klass = f.klass();
                let name = f.name();
                klass.contains("Decoder")
                    && klass.contains("Video")
                    && (name.starts_with("va")
                        || name.starts_with("nv")
                        || name.starts_with("v4l2")
                        || name.starts_with("qsv"))
            });
            if is_hw_video_dec {
                hw.push(val.clone());
            } else {
                sw.push(val.clone());
            }
        }
        let sorted = gst::glib::ValueArray::new(sw.into_iter().chain(hw));
        Some(sorted.to_value())
    });
}

/// Prevents video decoders (`avdec_*`, `vah264dec`/`vah265dec`, `nvh264dec`/`nvh265dec`) from
/// decoding reference-less P/B frames after mid-GOP seeks (especially in MPEG-TS or open-GOP
/// streams), which otherwise render as solid green/grey frames with motion residual outlines.
///
/// Connects to `deep-element-added` on `bin` (a `Pipeline` or `decodebin`) and for every video
/// decoder:
/// 1. Disables corrupt frame output (`output-corrupt=false`, `discard-corrupted-frames=true`).
/// 2. Installs a sink-pad probe that drops `DELTA_UNIT` buffers/buffer-lists on start and after
///    every `FlushStop` until a clean keyframe arrives.
pub fn install_keyframe_gate(bin: &gst::Bin) {
    use std::sync::atomic::{AtomicBool, Ordering};

    bin.connect_deep_element_added(|_bin, _sub, el| {
        let is_video_dec = el.factory().is_some_and(|f| {
            let klass = f.klass();
            klass.contains("Decoder") && klass.contains("Video")
        });
        if !is_video_dec {
            return;
        }
        if el.find_property("output-corrupt").is_some() {
            el.set_property("output-corrupt", false);
        }
        if el.find_property("discard-corrupted-frames").is_some() {
            el.set_property("discard-corrupted-frames", true);
        }
        let Some(sink_pad) = el.static_pad("sink") else {
            return;
        };
        let awaiting_keyframe = Arc::new(AtomicBool::new(true));
        sink_pad.add_probe(
            gst::PadProbeType::BUFFER
                | gst::PadProbeType::BUFFER_LIST
                | gst::PadProbeType::EVENT_DOWNSTREAM
                | gst::PadProbeType::EVENT_FLUSH,
            move |_pad, info| match &info.data {
                Some(gst::PadProbeData::Event(ev)) => {
                    if ev.type_() == gst::EventType::FlushStop {
                        awaiting_keyframe.store(true, Ordering::Relaxed);
                    }
                    gst::PadProbeReturn::Ok
                }
                Some(gst::PadProbeData::Buffer(buf)) => {
                    if awaiting_keyframe.load(Ordering::Relaxed) {
                        let flags = buf.flags();
                        if flags.contains(gst::BufferFlags::DELTA_UNIT)
                            || flags.contains(gst::BufferFlags::CORRUPTED)
                        {
                            return gst::PadProbeReturn::Drop;
                        }
                        awaiting_keyframe.store(false, Ordering::Relaxed);
                    }
                    gst::PadProbeReturn::Ok
                }
                Some(gst::PadProbeData::BufferList(list)) => {
                    if awaiting_keyframe.load(Ordering::Relaxed) {
                        let has_key = list.iter().any(|b| {
                            let f = b.flags();
                            !f.contains(gst::BufferFlags::DELTA_UNIT)
                                && !f.contains(gst::BufferFlags::CORRUPTED)
                        });
                        if !has_key {
                            return gst::PadProbeReturn::Drop;
                        }
                        awaiting_keyframe.store(false, Ordering::Relaxed);
                    }
                    gst::PadProbeReturn::Ok
                }
                _ => gst::PadProbeReturn::Ok,
            },
        );
    });
}

pub fn uri(path: &Path) -> Result<String> {
    let abs = std::fs::canonicalize(path)?;
    Ok(gst::glib::filename_to_uri(&abs, None)?.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration_s: f64,
    pub codec: String,
    pub has_audio: bool,
}

pub fn discover(path: &Path) -> Result<Source> {
    let d = pbutils::Discoverer::new(ct(Duration::from_secs(60)))?;
    let info = d.discover_uri(&uri(path)?)?;
    let v = info
        .video_streams()
        .into_iter()
        .find(|v| !v.is_image())
        .ok_or_else(|| anyhow!("no video stream"))?;
    let fr = v.framerate();
    Ok(Source {
        width: v.width(),
        height: v.height(),
        fps: if fr.denom() > 0 {
            f64::from(fr.numer()) / f64::from(fr.denom())
        } else {
            0.0
        },
        #[allow(clippy::cast_precision_loss)]
        duration_s: info.duration().map_or(0.0, |d| d.nseconds() as f64 / 1e9),
        codec: v
            .caps()
            .and_then(|c| c.structure(0).map(|s| s.name().to_string()))
            .unwrap_or_default(),
        has_audio: !info.audio_streams().is_empty(),
    })
}

/// Frame facts from the container, without decoding.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scan {
    pub frames: u64,
    pub keyframes: u64,
    pub first_pts_s: f64,
    pub last_pts_s: f64,
    pub vfr: bool,
}

/// Run a pipeline to EOS (or error / timeout).
pub fn run_to_eos(pipeline: &gst::Pipeline, timeout: Duration) -> Result<()> {
    pipeline.set_state(gst::State::Playing)?;
    let bus = pipeline.bus().ok_or_else(|| anyhow!("no bus"))?;
    let msg = bus.timed_pop_filtered(
        ct(timeout),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    let _ = pipeline.set_state(gst::State::Null);
    match msg.as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Eos(_)) => Ok(()),
        Some(gst::MessageView::Error(e)) => {
            bail!(
                "{} ({})",
                e.error(),
                e.debug().map(|d| d.to_string()).unwrap_or_default()
            )
        }
        _ => bail!("timed out after {timeout:?}"),
    }
}

/// Buffers seen by a recording sink: (PTS in ns, keyframe).
pub type Recorded = Arc<Mutex<Vec<(i64, bool)>>>;

/// Appsink that records the PTS (and keyframe flag) of every buffer it gets.
pub fn recording_sink(sync: bool) -> (gst_app::AppSink, Recorded) {
    let rec: Recorded = Arc::default();
    let r = Arc::clone(&rec);
    let sink = gst_app::AppSink::builder()
        .sync(sync)
        .async_(sync) // async only matters when synchronised to the clock
        .qos(true)
        .callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(b) = sample.buffer() {
                        let pts = b
                            .pts()
                            .or_else(|| b.dts())
                            .map_or(-1, |t| i64::try_from(t.nseconds()).unwrap_or(i64::MAX));
                        let key = !b.flags().contains(gst::BufferFlags::DELTA_UNIT);
                        r.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push((pts, key));
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        )
        .build();
    (sink, rec)
}

pub fn scan(path: &Path, timeout: Duration) -> Result<Scan> {
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc")
        .property("location", path)
        .build()?;
    let parse = gst::ElementFactory::make("parsebin").build()?;
    pipeline.add_many([&src, &parse])?;
    src.link(&parse)?;
    let (sink, rec) = recording_sink(false);
    let sink: gst::Element = sink.upcast();
    let linked = Arc::new(Mutex::new(false));
    let weak = pipeline.downgrade();
    parse.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let name = caps
            .structure(0)
            .map(|s| s.name().to_string())
            .unwrap_or_default();
        let mut l = linked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let target = if (name.starts_with("video/") || name == "image/jpeg") && !*l {
            *l = true;
            sink.clone()
        } else {
            match gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
            {
                Ok(e) => e,
                Err(_) => return,
            }
        };
        if pipeline.add(&target).is_err() {
            return;
        }
        let _ = target.sync_state_with_parent();
        if let Some(sp) = target.static_pad("sink") {
            let _ = pad.link(&sp);
        }
    });
    run_to_eos(&pipeline, timeout)?;
    let mut v = std::mem::take(
        &mut *rec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    if v.is_empty() {
        bail!("no video buffers");
    }
    v.sort_unstable();
    let pts: Vec<i64> = v.iter().map(|(p, _)| *p).collect();
    let mut deltas: Vec<i64> = pts.windows(2).map(|w| w[1] - w[0]).collect();
    deltas.sort_unstable();
    let vfr = deltas.len() >= 2 && {
        let median = deltas[deltas.len() / 2];
        let tol = (median / 10).max(1_000_000);
        deltas.iter().any(|d| (d - median).abs() > tol)
    };
    #[allow(clippy::cast_precision_loss)]
    let s = |ns: i64| ns as f64 / 1e9;
    Ok(Scan {
        frames: v.len() as u64,
        keyframes: v.iter().filter(|(_, k)| *k).count() as u64,
        first_pts_s: s(pts[0]),
        last_pts_s: s(pts[pts.len() - 1]),
        vfr,
    })
}

/// Decode health: every frame decoded without an error (Inv. 4: a file that does not decode is
/// still archived; this is a library fact, reported, never a custody failure).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Health {
    pub ok: bool,
    pub frames: u64,
    pub error: Option<String>,
}

/// Decodes the first video stream to the end.
#[must_use]
pub fn health(path: &Path, timeout: Duration) -> Health {
    let r = (|| -> Result<u64> {
        let desc = "filesrc name=src ! decodebin name=d d. ! video/x-raw ! queue ! appsink name=sink sync=false";
        let pipeline = gst::parse::launch(desc)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        pipeline
            .by_name("src")
            .ok_or_else(|| anyhow!("no src"))?
            .set_property("location", path);
        let sink = pipeline
            .by_name("sink")
            .ok_or_else(|| anyhow!("no sink"))?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("not an appsink"))?;
        // (frames, end of the last frame in ns)
        let n = Arc::new(Mutex::new((0u64, 0u64)));
        let c = Arc::clone(&n);
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let s = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let end = s.buffer().and_then(|b| {
                        Some(b.pts()?.nseconds() + b.duration().map_or(0, gst::ClockTime::nseconds))
                    });
                    let mut g = c.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.0 += 1;
                    g.1 = g.1.max(end.unwrap_or(0));
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        run_to_eos(&pipeline, timeout)?;
        let (frames, end_ns) = *n.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if frames == 0 {
            bail!("no frames decoded");
        }
        // A file that stops early (truncated, damaged tail) decodes less time than its container
        // declares. Time, not a frame count: variable-rate files have fewer frames than
        // duration × peak rate.
        if let Ok(s) = discover(path) {
            #[allow(clippy::cast_precision_loss)]
            let decoded = end_ns as f64 / 1e9;
            let slack = (2.0 / s.fps.max(1.0)).max(0.1);
            if s.duration_s > 0.0 && decoded + slack < s.duration_s {
                bail!(
                    "decoded {decoded:.2} s of {:.2} s ({frames} frames)",
                    s.duration_s
                );
            }
        }
        Ok(frames)
    })();
    match r {
        Ok(frames) => Health {
            ok: true,
            frames,
            error: None,
        },
        Err(e) => Health {
            ok: false,
            frames: 0,
            error: Some(e.to_string()),
        },
    }
}

/// Grey frames of the first video stream (or the one picture of an image file), every
/// `every`-th, at most `max`: (seconds from the first frame, width, height, pixels).
#[allow(clippy::many_single_char_names)]
pub fn gray_frames(
    path: &Path,
    every: usize,
    max: usize,
) -> Result<Vec<(f64, usize, usize, Vec<u8>)>> {
    let desc = "filesrc name=src ! decodebin ! videoconvert ! video/x-raw,format=GRAY8 ! appsink name=sink sync=false max-buffers=4";
    let pipeline = gst::parse::launch(desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    pipeline
        .by_name("src")
        .ok_or_else(|| anyhow!("no src"))?
        .set_property("location", path);
    let sink = pipeline
        .by_name("sink")
        .ok_or_else(|| anyhow!("no sink"))?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow!("not an appsink"))?;
    pipeline.set_state(gst::State::Playing)?;
    let mut out = Vec::new();
    let mut first = None;
    let mut i = 0usize;
    while out.len() < max {
        let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(30)) else {
            break;
        };
        i += 1;
        if !(i - 1).is_multiple_of(every.max(1)) {
            continue;
        }
        let (Some(b), Some(caps)) = (s.buffer(), s.caps()) else {
            continue;
        };
        let st = caps.structure(0).ok_or_else(|| anyhow!("caps"))?;
        let (w, h) = (
            usize::try_from(st.get::<i32>("width")?)?,
            usize::try_from(st.get::<i32>("height")?)?,
        );
        let m = b.map_readable()?;
        // Rows may be padded to a 4-byte stride.
        let stride = m.len() / h.max(1);
        let mut px = Vec::with_capacity(w * h);
        for row in m.chunks(stride).take(h) {
            px.extend_from_slice(&row[..w.min(row.len())]);
        }
        let pts = b.pts().map_or(0, gst::ClockTime::nseconds);
        let f0 = *first.get_or_insert(pts);
        #[allow(clippy::cast_precision_loss)]
        out.push((pts.saturating_sub(f0) as f64 / 1e9, w, h, px));
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok(out)
}
