//! `GStreamer` measurements: source facts, demux-only frame scan, encode, decode headroom,
//! real-time playback, accurate-seek latency.

use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_pbutils as pbutils;
use pbutils::prelude::*;
use serde::{Deserialize, Serialize};

use crate::recipe::Recipe;

fn ct(d: Duration) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

fn uri(path: &Path) -> Result<String> {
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
fn run_to_eos(pipeline: &gst::Pipeline, timeout: Duration) -> Result<()> {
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
type Recorded = Arc<Mutex<Vec<(i64, bool)>>>;

/// Appsink that records the PTS (and keyframe flag) of every buffer it gets.
fn recording_sink(sync: bool) -> (gst_app::AppSink, Recorded) {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Encode {
    pub wall_s: f64,
    pub cpu_s: f64,
    pub x_realtime: f64,
    pub bytes: u64,
    pub mbit_s: f64,
    pub width: u32,
    pub height: u32,
}

/// Process CPU time (user + system) from /proc, in seconds. `USER_HZ` is 100 on Linux.
fn cpu_seconds() -> f64 {
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return 0.0;
    };
    // Fields after the parenthesised command name; utime and stime are fields 14 and 15.
    let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else {
        return 0.0;
    };
    let f: Vec<&str> = rest.split_whitespace().collect();
    let t = |i: usize| f.get(i).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
    (t(11) + t(12)) / 100.0
}

/// Fail with a clear message if the encoder (first element of `enc`) cannot take `raw`.
/// gst-libav, for example, restricts `avenc_dnxhd` to the legacy `DNxHD` frame sizes.
fn accepts(enc: &str, raw: &str) -> Result<()> {
    let name = enc.split_whitespace().next().unwrap_or_default();
    let factory = gst::ElementFactory::find(name).ok_or_else(|| anyhow!("no element {name}"))?;
    let want = gst::Caps::from_str(raw)?;
    let ok = factory
        .static_pad_templates()
        .iter()
        .any(|t| t.direction() == gst::PadDirection::Sink && t.caps().can_intersect(&want));
    if !ok {
        bail!("{name} does not accept {raw} (encoder caps limit the frame size or format)");
    }
    Ok(())
}

pub fn encode(src: &Path, info: &Source, recipe: &Recipe, out: &Path) -> Result<Encode> {
    let (w, h) = recipe.size(info.width, info.height);
    let audio = if info.has_audio {
        // Same channel layout as the source (proxy contract); PCM keeps editing cheap.
        "d. ! audioconvert ! queue ! audio/x-raw,format=S16LE ! queue ! mux."
    } else {
        ""
    };
    let enc = recipe.encoder(w, h, info.fps);
    let raw = format!(
        "video/x-raw,width={w},height={h},format={}",
        recipe.format()
    );
    accepts(&enc, &raw)?;
    let desc = format!(
        "filesrc name=src ! decodebin name=d \
         d. ! videoconvert ! queue ! videoscale ! videoconvert ! \
         {raw},pixel-aspect-ratio=1/1 ! {enc} ! queue ! \
         {mux} name=mux ! filesink name=sink {audio}",
        mux = recipe.container().0,
    );
    let pipeline = gst::parse::launch(&desc)
        .with_context(|| format!("pipeline: {desc}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    let by = |n: &str| pipeline.by_name(n).ok_or_else(|| anyhow!("no element {n}"));
    by("src")?.set_property("location", src);
    by("sink")?.set_property("location", out);
    let timeout = Duration::from_secs_f64((info.duration_s * 30.0).max(120.0));
    let (c0, t0) = (cpu_seconds(), Instant::now());
    run_to_eos(&pipeline, timeout).with_context(|| format!("encoding {}", recipe.name))?;
    let wall_s = t0.elapsed().as_secs_f64();
    let bytes = std::fs::metadata(out)?.len();
    #[allow(clippy::cast_precision_loss)]
    let mbit_s = if info.duration_s > 0.0 {
        bytes as f64 * 8.0 / 1e6 / info.duration_s
    } else {
        0.0
    };
    Ok(Encode {
        wall_s,
        cpu_s: cpu_seconds() - c0,
        x_realtime: if wall_s > 0.0 {
            info.duration_s / wall_s
        } else {
            0.0
        },
        bytes,
        mbit_s,
        width: w,
        height: h,
    })
}

/// A playbin with fake audio output and the given video sink.
fn player(path: &Path, video: &gst::Element, sync: bool, with_audio: bool) -> Result<gst::Element> {
    let p = gst::ElementFactory::make("playbin")
        .property("uri", uri(path)?)
        .build()?;
    p.set_property_from_str("flags", if with_audio { "video+audio" } else { "video" });
    p.set_property("video-sink", video);
    if with_audio {
        let a = gst::ElementFactory::make("fakesink")
            .property("sync", sync)
            .build()?;
        p.set_property("audio-sink", &a);
    }
    Ok(p)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Decode {
    pub frames: u64,
    pub fps: f64,
    pub x_realtime: f64,
}

/// Decode every frame as fast as possible: headroom over real time.
pub fn decode(path: &Path, src_fps: f64, timeout: Duration) -> Result<Decode> {
    let (sink, rec) = recording_sink(false);
    let p = player(path, sink.upcast_ref(), false, false)?;
    let pipeline = p
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("playbin is not a pipeline"))?;
    let t0 = Instant::now();
    run_to_eos(&pipeline, timeout)?;
    let s = t0.elapsed().as_secs_f64();
    let frames = rec
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .len() as u64;
    #[allow(clippy::cast_precision_loss)]
    let fps = frames as f64 / s;
    Ok(Decode {
        frames,
        fps,
        x_realtime: if src_fps > 0.0 { fps / src_fps } else { 0.0 },
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Playback {
    pub secs: f64,
    pub expected: u64,
    pub shown: u64,
    pub dropped: u64,
}

/// Play in real time (clock-synchronised sinks, quality-of-service events on) for up to `secs` and count frames that
/// reached the sink versus frames the container has in that interval. Rendering to a screen is
/// not included: this is the decode side of playback.
pub fn playback(path: &Path, scan: &Scan, secs: f64, with_audio: bool) -> Result<Playback> {
    let (sink, rec) = recording_sink(true);
    let p = player(path, sink.upcast_ref(), true, with_audio)?;
    let pipeline = p
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("playbin is not a pipeline"))?;
    let len = scan.last_pts_s - scan.first_pts_s;
    let play = secs.min(len + 1.0);
    pipeline.set_state(gst::State::Playing)?;
    let bus = pipeline.bus().ok_or_else(|| anyhow!("no bus"))?;
    let msg = bus.timed_pop_filtered(
        ct(Duration::from_secs_f64(play)),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    let pos = pipeline.query_position::<gst::ClockTime>();
    let _ = pipeline.set_state(gst::State::Null);
    if let Some(gst::MessageView::Error(e)) = msg.as_ref().map(|m| m.view()) {
        bail!("playback: {}", e.error());
    }
    #[allow(clippy::cast_precision_loss)]
    let reached = pos.map_or(play, |p| p.nseconds() as f64 / 1e9);
    let shown_pts = std::mem::take(
        &mut *rec
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let shown = shown_pts.len() as u64;
    // Frames in [first, reached): from the container's own count, pro rata.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    // Frames with a timestamp in [first, reached): those due before playback stopped.
    let expected = if len > 0.0 {
        let interval = len / (scan.frames - 1) as f64;
        (((reached - scan.first_pts_s) / interval - 1e-6)
            .ceil()
            .max(0.0) as u64)
            .min(scan.frames)
    } else {
        scan.frames
    };
    Ok(Playback {
        secs: reached,
        expected,
        shown,
        dropped: expected.saturating_sub(shown),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Seeks {
    pub n: usize,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    /// Seeks that landed more than one frame away from the target.
    pub inaccurate: usize,
}

/// `n` accurate seeks to pseudo-random positions in a paused pipeline (scrubbing); time from
/// seek to the new frame being ready.
pub fn seeks(path: &Path, scan: &Scan, n: usize) -> Result<Seeks> {
    let sink = gst_app::AppSink::builder().sync(true).build();
    let p = player(path, sink.upcast_ref(), true, false)?;
    let pipeline = p
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("playbin is not a pipeline"))?;
    let bus = pipeline.bus().ok_or_else(|| anyhow!("no bus"))?;
    pipeline.set_state(gst::State::Paused)?;
    let wait = |what: &str| -> Result<()> {
        let m = bus.timed_pop_filtered(
            ct(Duration::from_secs(30)),
            &[gst::MessageType::AsyncDone, gst::MessageType::Error],
        );
        match m.as_ref().map(|m| m.view()) {
            Some(gst::MessageView::AsyncDone(_)) => Ok(()),
            Some(gst::MessageView::Error(e)) => bail!("{what}: {}", e.error()),
            _ => bail!("{what}: timed out"),
        }
    };
    wait("preroll")?;
    let len = (scan.last_pts_s - scan.first_pts_s).max(0.0);
    #[allow(clippy::cast_precision_loss)]
    let frame = if scan.frames > 1 {
        len / (scan.frames - 1) as f64
    } else {
        0.04
    };
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut times = Vec::with_capacity(n);
    let mut inaccurate = 0;
    for _ in 0..n {
        // xorshift: deterministic positions, the same for every recipe.
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        #[allow(clippy::cast_precision_loss)]
        let target = scan.first_pts_s + (state % 10_000) as f64 / 10_000.0 * len;
        let t0 = Instant::now();
        pipeline.seek_simple(
            gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
            ct(Duration::from_secs_f64(target.max(0.0))),
        )?;
        wait("seek")?;
        times.push(t0.elapsed().as_secs_f64() * 1000.0);
        let got = sink
            .try_pull_preroll(ct(Duration::from_secs(5)))
            .and_then(|s| s.buffer().and_then(gst::BufferRef::pts))
            .map(|t| {
                #[allow(clippy::cast_precision_loss)]
                let s = t.nseconds() as f64 / 1e9;
                s
            });
        if got.is_none_or(|g| (g - target).abs() > frame * 1.01) {
            inaccurate += 1;
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    times.sort_by(f64::total_cmp);
    let q = |p: f64| {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let i = ((times.len() - 1) as f64 * p).round() as usize;
        times[i]
    };
    if times.is_empty() {
        bail!("no seeks");
    }
    Ok(Seeks {
        n,
        median_ms: q(0.5),
        p95_ms: q(0.95),
        max_ms: q(1.0),
        inaccurate,
    })
}
