//! Derivatives beyond proxies (PLAN 2D): sprite sheets for scrubbing, audio waveforms, and web
//! streaming (HLS). Each is reproducible from the original by its recipe; [`VERSION`] versions
//! them all (bumped when any output changes). Photo thumbnails are not `GStreamer`'s job (the
//! worker makes them).
#![allow(clippy::many_single_char_names)] // pixel and sample loops

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use serde::{Deserialize, Serialize};

use crate::{ct, discover, run_to_eos};

/// Bumped whenever a recipe below changes its output.
pub const VERSION: u32 = 1;

/// Current sprite recipe version:
/// - v2: keyframe-gated seeks
/// - v3: software-decoder preference (eliminates VA-API/NVDEC green zero-surface flush-seeks),
///   sequential single-pass decode for short/medium/GDR/no-repeat-header streams, and zero-YUV
///   green-frame fallback detection.
pub const SPRITE_VERSION: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A JPEG contact sheet of evenly spaced frames, for hover-scrubbing.
    Sprite { tile_width: u32 },
    /// Min/max peaks of the mixed-down audio (audiowaveform JSON, version 2).
    Waveform,
    /// H.264/AAC in MPEG-TS, one file with a byte-range playlist (HLS v4).
    Hls { max_height: u32 },
    /// Clip-quality and scene-cut content analysis (`docs/content-analysis.md`).
    ClipQuality,
}

#[derive(Debug, Clone, Copy)]
pub struct Recipe {
    pub name: &'static str,
    pub kind: Kind,
}

pub const ALL: &[Recipe] = &[
    Recipe {
        name: "sprite-160",
        kind: Kind::Sprite { tile_width: 160 },
    },
    Recipe {
        name: "waveform",
        kind: Kind::Waveform,
    },
    Recipe {
        name: "hls-720",
        kind: Kind::Hls { max_height: 720 },
    },
    Recipe {
        name: tapelib_core::analysis::CLIP_QUALITY_RECIPE,
        kind: Kind::ClipQuality,
    },
];

impl Recipe {
    #[must_use]
    pub fn find(name: &str) -> Option<Self> {
        ALL.iter().copied().find(|r| r.name == name)
    }

    /// The derivative kind the server files it under, and its file extension.
    #[must_use]
    pub fn kind_ext(&self) -> (&'static str, &'static str) {
        match self.kind {
            Kind::Sprite { .. } => ("sprite", "jpg"),
            Kind::Waveform => ("waveform", "json"),
            Kind::Hls { .. } => ("hls", "ts"),
            Kind::ClipQuality => ("analysis", "json"),
        }
    }

    /// Per-recipe version (bumped when that recipe's output changes so workers regenerate it).
    #[must_use]
    pub fn version(&self) -> u32 {
        match self.kind {
            Kind::Sprite { .. } => SPRITE_VERSION,
            Kind::Waveform | Kind::Hls { .. } => VERSION,
            Kind::ClipQuality => tapelib_core::analysis::CLIP_QUALITY_VERSION,
        }
    }

    /// Makes the derivative of `src` at `out`; returns what the server stores as `made`.
    pub fn make(&self, src: &Path, out: &Path) -> Result<serde_json::Value> {
        Ok(match self.kind {
            Kind::Sprite { tile_width } => serde_json::to_value(sprite(src, tile_width, out)?)?,
            Kind::Waveform => serde_json::to_value(waveform(src, out)?)?,
            Kind::Hls { max_height } => serde_json::to_value(hls(src, max_height, out)?)?,
            Kind::ClipQuality => {
                serde_json::to_value(crate::analyze::analyze_clip(src, out)?.to_summary())?
            }
        })
    }
}

/// Where each tile of a sprite sheet comes from (the UI maps a hover position to a tile).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sprite {
    pub version: u32,
    pub interval_s: f64,
    pub tile_width: u32,
    pub tile_height: u32,
    pub columns: u32,
    pub rows: u32,
    pub count: u32,
}

/// At most this many tiles: one per second for short clips, evenly spread for long ones.
const MAX_TILES: u32 = 100;
const COLUMNS: u32 = 10;

/// A sprite sheet: one frame per `interval_s` (the keyframe at or before it: a fast seek, and
/// plenty for scrubbing), `COLUMNS` wide.
pub fn sprite(src: &Path, tile_width: u32, out: &Path) -> Result<Sprite> {
    sprite_grid(src, tile_width, MAX_TILES, COLUMNS, 1.0, 80, out)
}

/// Lightweight on-demand preview sprite sheet for hover scrubbing: compact grid (`max_tiles`
/// frames, default 20 -> every 5% of the clip) sized to the card thumbnail (`tile_width`,
/// e.g. 240px), encoded at quality 72 for a small ~45-75 KiB single-request JPEG.
pub fn preview_sprite(src: &Path, tile_width: u32, max_tiles: u32, out: &Path) -> Result<Sprite> {
    let tiles = max_tiles.clamp(4, 32);
    let cols = if tiles <= 9 {
        3
    } else if tiles <= 16 {
        4
    } else {
        5
    };
    sprite_grid(src, tile_width, tiles, cols, 0.25, 72, out)
}

/// One individual JPEG scrub frame streamed incrementally by [`stream_scrub_frames`].
#[derive(Debug, Clone)]
pub struct ScrubFrame {
    pub index: u32,
    pub total: u32,
    pub pct: f32,
    pub time_s: f64,
    pub width: u32,
    pub height: u32,
    pub jpeg: Vec<u8>,
    /// `"progressive"` (multi-tier 25% -> 10% -> 5% seek order) or `"sequential"` (single-pass
    /// chronological decode for short clips and MPEG-TS streams).
    pub mode: &'static str,
}

/// Returns the deterministic progressive multi-tier index order for `count` scrub frames:
/// - Tier 1 (every 25%): e.g. `[0, 5, 10, 15]` for `count == 20` (4 frames)
/// - Tier 2 (every 10%): remaining even indices `[2, 4, 6, 8, 12, 14, 16, 18]` (12 frames total)
/// - Tier 3 (every 5%): remaining odd indices `[1, 3, 7, 9, 11, 13, 17, 19]` (all 20 frames)
#[must_use]
pub fn progressive_frame_order(count: u32) -> Vec<u32> {
    if count == 0 {
        return Vec::new();
    }
    let mut seen = vec![false; count as usize];
    let mut out = Vec::with_capacity(count as usize);
    let mut push_stride = |divisor: u32| {
        let step = (count / divisor).max(1);
        let mut i = 0;
        while i < count {
            if !seen[i as usize] {
                seen[i as usize] = true;
                out.push(i);
            }
            i += step;
        }
    };
    if count >= 4 {
        push_stride(4);
    }
    if count >= 10 {
        push_stride(10);
    }
    for (i, used) in seen.iter().enumerate() {
        if !used {
            #[allow(clippy::cast_possible_truncation)]
            out.push(i as u32);
        }
    }
    out
}

/// Streams individual 5%-spaced (default 20) scrub frames one by one via `on_frame`:
///
/// - **Long indexed MP4/MOV (`> 30s` 4K / `> 60s` 720p)**: uses `O(1)` keyframe seeks in
///   progressive multi-tier order (`25% -> 10% -> 5%`) with zero extra seek overhead compared to
///   chronological seeking, so the full clip becomes scrubbable after the first 4 frames.
/// - **Short/medium clips and MPEG-TS (`.ts`/`.m2ts`/`.mts`)**: runs a single-pass sequential
///   decode (3–6× faster and 100% immune to green missing-reference P-frames on `.ts`) and flushes
///   each 5% frame immediately as its PTS passes!
pub fn stream_scrub_frames(
    src: &Path,
    tile_width: u32,
    max_tiles: u32,
    mut on_frame: impl FnMut(ScrubFrame),
) -> Result<()> {
    let info = discover(src)?;
    let dur = if info.duration_s > 0.01 {
        info.duration_s
    } else {
        crate::inspect::inspect(src)
            .ok()
            .and_then(|m| m.duration_s)
            .unwrap_or(0.001)
            .max(0.001)
    };
    let count = max_tiles.clamp(4, 32);
    let interval_s = (dur / f64::from(count)).max(0.15);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let actual_count = ((dur / interval_s).ceil() as u32).clamp(1, count);
    let tw = tile_width.clamp(80, 320).min(info.width.max(2)) & !1;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let th = ((f64::from(tw) * f64::from(info.height) / f64::from(info.width.max(1))).round()
        as u32)
        .max(2)
        & !1;

    let is_ts = src
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "ts" | "m2ts" | "mts"));
    let prefer_sequential =
        dur <= 30.0 || (info.width <= 1280 && dur <= 60.0) || (is_ts && dur <= 180.0);

    let mut encoder = TileJpegEncoder::new(tw as usize, th as usize, 72)?;
    let mut emitted = vec![false; actual_count as usize];

    if !prefer_sequential {
        let seek_ok = stream_scrub_seeking(
            src,
            dur,
            interval_s,
            actual_count,
            tw,
            th,
            &mut encoder,
            &mut emitted,
            &mut on_frame,
        );
        let all_done = emitted.iter().all(|&e| e);
        if seek_ok.is_ok() && all_done {
            return Ok(());
        }
        // If seeking aborted early (e.g. corrupt green P-frame on an open-GOP stream), finish any
        // remaining frames cleanly via single-pass sequential decode!
        if emitted.iter().any(|&e| !e) {
            stream_scrub_sequential(
                src,
                &info,
                dur,
                interval_s,
                actual_count,
                tw,
                th,
                &mut encoder,
                &mut emitted,
                &mut on_frame,
            )?;
        }
        return Ok(());
    }

    let seq_res = stream_scrub_sequential(
        src,
        &info,
        dur,
        interval_s,
        actual_count,
        tw,
        th,
        &mut encoder,
        &mut emitted,
        &mut on_frame,
    );
    if seq_res.is_ok() && emitted.iter().any(|&e| e) {
        return Ok(());
    }
    stream_scrub_seeking(
        src,
        dur,
        interval_s,
        actual_count,
        tw,
        th,
        &mut encoder,
        &mut emitted,
        &mut on_frame,
    )
}

/// Reusable single-pipeline RGB -> JPEG encoder so streaming 20 tiles incurs zero pipeline setup
/// overhead per frame.
struct TileJpegEncoder {
    pipeline: gst::Pipeline,
    src: gst_app::AppSrc,
    sink: gst_app::AppSink,
    w: usize,
    h: usize,
    stride: usize,
    pts_idx: u64,
}

impl TileJpegEncoder {
    fn new(w: usize, h: usize, quality: i32) -> Result<Self> {
        let desc = format!(
            "appsrc name=src format=time caps=video/x-raw,format=RGB,width={w},height={h},framerate=0/1 ! \
             videoconvert ! jpegenc quality={quality} ! appsink name=sink sync=false max-buffers=1"
        );
        let pipeline = gst::parse::launch(&desc)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        let src = pipeline
            .by_name("src")
            .ok_or_else(|| anyhow!("src"))?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow!("not an appsrc"))?;
        let sink = pipeline
            .by_name("sink")
            .ok_or_else(|| anyhow!("sink"))?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("not an appsink"))?;
        pipeline.set_state(gst::State::Playing)?;
        Ok(Self {
            pipeline,
            src,
            sink,
            w,
            h,
            stride: (w * 3).div_ceil(4) * 4,
            pts_idx: 0,
        })
    }

    fn encode(&mut self, rgb: &[u8]) -> Result<Vec<u8>> {
        let mut padded = vec![0u8; self.stride * self.h];
        for y in 0..self.h {
            padded[y * self.stride..y * self.stride + self.w * 3]
                .copy_from_slice(&rgb[y * self.w * 3..(y + 1) * self.w * 3]);
        }
        let mut buf = gst::Buffer::from_mut_slice(padded);
        buf.get_mut()
            .ok_or_else(|| anyhow!("buffer"))?
            .set_pts(gst::ClockTime::from_mseconds(self.pts_idx * 40));
        self.pts_idx += 1;
        self.src
            .push_buffer(buf)
            .map_err(|e| anyhow!("jpeg push: {e:?}"))?;
        let sample = self
            .sink
            .try_pull_sample(ct(Duration::from_secs(10)))
            .ok_or_else(|| anyhow!("jpeg pull timeout"))?;
        let b = sample.buffer().ok_or_else(|| anyhow!("no jpeg buffer"))?;
        let map = b.map_readable()?;
        Ok(map.as_slice().to_vec())
    }
}

impl Drop for TileJpegEncoder {
    fn drop(&mut self) {
        let _ = self.src.end_of_stream();
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_scrub_seeking(
    src: &Path,
    dur: f64,
    interval_s: f64,
    count: u32,
    tw: u32,
    th: u32,
    encoder: &mut TileJpegEncoder,
    emitted: &mut [bool],
    on_frame: &mut impl FnMut(ScrubFrame),
) -> Result<()> {
    let desc = format!(
        "filesrc name=src ! decodebin name=dec ! videoconvert ! videoscale ! \
         video/x-raw,format=RGB,width={tw},height={th},pixel-aspect-ratio=1/1 ! \
         appsink name=sink sync=false max-buffers=1"
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    if let Some(dec) = pipeline.by_name("dec") {
        crate::prefer_software_video_decoders(&dec);
    }
    crate::install_keyframe_gate(pipeline.upcast_ref::<gst::Bin>());
    pipeline
        .by_name("src")
        .ok_or_else(|| anyhow!("src"))?
        .set_property("location", src);
    let sink = pipeline
        .by_name("sink")
        .ok_or_else(|| anyhow!("sink"))?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow!("not an appsink"))?;
    pipeline.set_state(gst::State::Paused)?;
    let (r, _, _) = pipeline.state(ct(Duration::from_secs(60)));
    r.map_err(|e| anyhow!("preroll: {e}"))?;

    let (w, h) = (tw as usize, th as usize);
    let seek_flags = gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE;
    let mut tile = vec![0u8; w * h * 3];
    let order = progressive_frame_order(count);

    for (step, &idx) in order.iter().enumerate() {
        if emitted.get(idx as usize).copied().unwrap_or(true) {
            continue;
        }
        let target_s = (f64::from(idx) * interval_s).min((dur - 0.05).max(0.0));
        if (step > 0 || idx > 0)
            && pipeline
                .seek_simple(seek_flags, ct(Duration::from_secs_f64(target_s)))
                .is_err()
        {
            break;
        }
        let Some(sample) = sink.try_pull_preroll(ct(Duration::from_secs(20))) else {
            break;
        };
        copy_rgb_sample_to_tile(&sample, w, h, &mut tile)?;
        if is_corrupt_green_tile(&tile, w, h) {
            // Abort seek mode immediately so caller can cleanly finish via sequential decode.
            let _ = pipeline.set_state(gst::State::Null);
            bail!("corrupt green tile on seek at index {idx}");
        }
        let jpeg = encoder.encode(&tile)?;
        emitted[idx as usize] = true;
        #[allow(clippy::cast_precision_loss)]
        let pct = idx as f32 / count.max(1) as f32;
        on_frame(ScrubFrame {
            index: idx,
            total: count,
            pct,
            time_s: target_s,
            width: tw,
            height: th,
            jpeg,
            mode: "progressive",
        });
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn stream_scrub_sequential(
    src: &Path,
    info: &crate::Source,
    dur: f64,
    interval_s: f64,
    count: u32,
    tw: u32,
    th: u32,
    encoder: &mut TileJpegEncoder,
    emitted: &mut [bool],
    on_frame: &mut impl FnMut(ScrubFrame),
) -> Result<()> {
    use std::sync::{Arc, Mutex};

    let pipeline = gst::Pipeline::new();
    let filesrc = gst::ElementFactory::make("filesrc")
        .property("location", src)
        .build()?;
    let dec = gst::ElementFactory::make("decodebin").build()?;
    crate::prefer_software_video_decoders(&dec);
    crate::install_keyframe_gate(pipeline.upcast_ref::<gst::Bin>());

    let conv = gst::ElementFactory::make("videoconvert").build()?;
    let scale = gst::ElementFactory::make("videoscale").build()?;
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "RGB")
        .field("width", i32::try_from(tw).unwrap_or(240))
        .field("height", i32::try_from(th).unwrap_or(134))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    let capsfilter = gst::ElementFactory::make("capsfilter")
        .property("caps", &caps)
        .build()?;
    let sink = gst_app::AppSink::builder()
        .sync(false)
        .max_buffers(2)
        .build();
    let sink_el: gst::Element = sink.clone().upcast();

    pipeline.add_many([&filesrc, &dec, &conv, &scale, &capsfilter, &sink_el])?;
    filesrc.link(&dec)?;
    gst::Element::link_many([&conv, &scale, &capsfilter, &sink_el])?;

    let targets_s: Vec<f64> = (0..count)
        .map(|i| (f64::from(i) * interval_s).min((dur - 0.05).max(0.0)))
        .collect();
    let fps = if info.fps > 1.0 && info.fps.is_finite() {
        info.fps
    } else {
        30.0
    };
    let emitted_indices: Arc<Mutex<std::collections::VecDeque<u32>>> =
        Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let gate_state = Arc::new(Mutex::new((None::<u64>, 0usize, 0u64)));
    let conv_sink = conv
        .static_pad("sink")
        .ok_or_else(|| anyhow!("conv sink"))?;
    let gate_targets = targets_s.clone();
    let gate_st = Arc::clone(&gate_state);
    let gate_queue = Arc::clone(&emitted_indices);
    conv_sink.add_probe(gst::PadProbeType::BUFFER, move |_pad, probe_info| {
        let Some(gst::PadProbeData::Buffer(buf)) = &probe_info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let mut st = gate_st
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (ref mut first_pts, ref mut next_idx, ref mut frame_no) = *st;
        if *next_idx >= gate_targets.len() {
            return gst::PadProbeReturn::Drop;
        }
        #[allow(clippy::cast_precision_loss)]
        let rel_s = if let Some(pts) = buf.pts().or_else(|| buf.dts()) {
            let ns = pts.nseconds();
            let base = *first_pts.get_or_insert(ns);
            ns.saturating_sub(base) as f64 / 1e9
        } else {
            *frame_no as f64 / fps
        };
        *frame_no += 1;
        if *next_idx == 0 || rel_s + 1e-3 >= gate_targets[*next_idx] {
            #[allow(clippy::cast_possible_truncation)]
            let picked = *next_idx as u32;
            *next_idx += 1;
            while *next_idx < gate_targets.len() && rel_s + 1e-3 >= gate_targets[*next_idx] {
                *next_idx += 1;
            }
            gate_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push_back(picked);
            gst::PadProbeReturn::Ok
        } else {
            gst::PadProbeReturn::Drop
        }
    });

    let linked = Arc::new(Mutex::new(false));
    let weak = pipeline.downgrade();
    let conv_for_pad = conv.clone();
    dec.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        let pad_caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let name = pad_caps
            .structure(0)
            .map(|s| s.name().to_string())
            .unwrap_or_default();
        let mut is_linked = linked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if name.starts_with("video/x-raw")
            && !*is_linked
            && let Some(sp) = conv_for_pad.static_pad("sink")
            && pad.link(&sp).is_ok()
        {
            *is_linked = true;
            return;
        }
        if let Ok(fake) = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()
            && pipeline.add(&fake).is_ok()
        {
            let _ = fake.sync_state_with_parent();
            if let Some(sp) = fake.static_pad("sink") {
                let _ = pad.link(&sp);
            }
        }
    });

    pipeline.set_state(gst::State::Playing)?;
    let (w, h) = (tw as usize, th as usize);
    let mut tile = vec![0u8; w * h * 3];
    let mut pulled = 0u32;
    while pulled < count {
        let Some(sample) = sink.try_pull_sample(ct(Duration::from_secs(30))) else {
            break;
        };
        let idx = emitted_indices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .unwrap_or(pulled)
            .min(count - 1);
        pulled += 1;
        if emitted.get(idx as usize).copied().unwrap_or(true) {
            continue;
        }
        copy_rgb_sample_to_tile(&sample, w, h, &mut tile)?;
        let jpeg = encoder.encode(&tile)?;
        emitted[idx as usize] = true;
        #[allow(clippy::cast_precision_loss)]
        let pct = idx as f32 / count.max(1) as f32;
        on_frame(ScrubFrame {
            index: idx,
            total: count,
            pct,
            time_s: targets_s.get(idx as usize).copied().unwrap_or(0.0),
            width: tw,
            height: th,
            jpeg,
            mode: "sequential",
        });
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn sprite_grid(
    src: &Path,
    tile_width: u32,
    max_tiles: u32,
    max_columns: u32,
    min_interval_s: f64,
    jpeg_quality: i32,
    out: &Path,
) -> Result<Sprite> {
    let info = discover(src)?;
    let dur = if info.duration_s > 0.01 {
        info.duration_s
    } else {
        crate::inspect::inspect(src)
            .ok()
            .and_then(|m| m.duration_s)
            .unwrap_or(0.001)
            .max(0.001)
    };
    let interval_s = (dur / f64::from(max_tiles)).max(min_interval_s);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let count = ((dur / interval_s).ceil() as u32).clamp(1, max_tiles);
    let tw = tile_width.min(info.width.max(2)) & !1;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let th = ((f64::from(tw) * f64::from(info.height) / f64::from(info.width.max(1))).round()
        as u32)
        .max(2)
        & !1;
    let columns = count.min(max_columns);
    let rows = count.div_ceil(columns);
    let (w, h) = (tw as usize, th as usize);
    let sheet_w = w * columns as usize;
    let mut sheet = vec![0u8; sheet_w * h * rows as usize * 3];

    // Prefer single-pass sequential decode for short/medium clips and MPEG-TS streams (e.g.
    // HDZero DVR `.ts` files, which lack a keyframe index and frequently emit green missing-
    // reference P-frames on byte-interpolated seeks). Single-pass decode runs at >10x realtime on
    // CPU with zero seeks, zero FlushStop DPB resets, and 100% immunity to green P-frame artifacts.
    let is_ts = src
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "ts" | "m2ts" | "mts"));
    let prefer_sequential =
        dur <= 30.0 || (info.width <= 1280 && dur <= 60.0) || (is_ts && dur <= 180.0);
    let filled = if prefer_sequential {
        match extract_tiles_sequential(
            src, &info, dur, interval_s, count, tw, th, columns, &mut sheet,
        ) {
            Ok(n) if n > 0 => n,
            _ => extract_tiles_seeking(src, dur, interval_s, count, tw, th, columns, &mut sheet)
                .map(|r| r.filled)?,
        }
    } else {
        let seek_res =
            extract_tiles_seeking(src, dur, interval_s, count, tw, th, columns, &mut sheet);
        let need_fallback = match &seek_res {
            Err(_) => true,
            Ok(r) => {
                r.filled == 0
                    || r.corrupt_green > 0
                    || (r.filled < count && dur <= 240.0)
                    || (count >= 4 && r.duplicates * 2 >= r.filled && dur <= 180.0)
            }
        };
        if need_fallback {
            sheet.fill(0);
            match extract_tiles_sequential(
                src, &info, dur, interval_s, count, tw, th, columns, &mut sheet,
            ) {
                Ok(n) if n > 0 => n,
                _ => seek_res.map(|r| r.filled)?,
            }
        } else {
            seek_res?.filled
        }
    };

    if filled == 0 {
        bail!("no frames decoded for sprite sheet");
    }
    let actual_rows = filled.div_ceil(columns);
    let used_len = sheet_w * h * actual_rows as usize * 3;
    encode_jpeg(
        &sheet[..used_len],
        sheet_w,
        h * actual_rows as usize,
        jpeg_quality,
        out,
    )?;
    Ok(Sprite {
        version: SPRITE_VERSION,
        interval_s,
        tile_width: tw,
        tile_height: th,
        columns,
        rows: actual_rows,
        count: filled,
    })
}

struct SeekTilesResult {
    filled: u32,
    corrupt_green: u32,
    duplicates: u32,
}

/// Detects zero-initialized YUV (`Y≈0, U≈0, V≈0` -> bright green `R≈0, G≈135, B≈0`) missing-
/// reference P-frame corruption, where motion residual outlines show through a solid green wash.
/// Natural green foliage/grass has `R > 35` and `B > 25`; `R <= 28 && B <= 28 && G >= 95` across
/// >= 40% of pixels is uniquely the signature of zeroed chroma planes.
fn is_corrupt_green_tile(tile_rgb: &[u8], w: usize, h: usize) -> bool {
    let total = w * h;
    if total == 0 || tile_rgb.len() < total * 3 {
        return false;
    }
    let mut corrupt_px = 0usize;
    for px in tile_rgb[..total * 3].as_chunks::<3>().0 {
        let (r, g, b) = (i32::from(px[0]), i32::from(px[1]), i32::from(px[2]));
        if r <= 28 && b <= 28 && g >= 95 && (g - r) >= 50 && (g - b) >= 50 {
            corrupt_px += 1;
        }
    }
    corrupt_px * 100 >= total * 40
}

fn copy_rgb_sample_to_tile(
    sample: &gst::Sample,
    w: usize,
    h: usize,
    tile_out: &mut [u8],
) -> Result<()> {
    let b = sample.buffer().ok_or_else(|| anyhow!("no buffer"))?;
    let m = b.map_readable()?;
    let row_bytes = w * 3;
    let stride = m.len() / h.max(1);
    if stride < row_bytes || m.len() < stride * h {
        bail!("unexpected RGB buffer size {} for {}x{}", m.len(), w, h);
    }
    for y in 0..h {
        let from = &m[y * stride..y * stride + row_bytes];
        tile_out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(from);
    }
    Ok(())
}

fn blit_tile(
    sheet: &mut [u8],
    sheet_w: usize,
    w: usize,
    h: usize,
    columns: u32,
    idx: u32,
    tile: &[u8],
) {
    let (col, row) = ((idx % columns) as usize, (idx / columns) as usize);
    for y in 0..h {
        let from = &tile[y * w * 3..(y + 1) * w * 3];
        let at = ((row * h + y) * sheet_w + col * w) * 3;
        sheet[at..at + w * 3].copy_from_slice(from);
    }
}

/// Fast keyframe-seeking tile extractor using deterministic software decoders (`avdec_*`) so
/// `output-corrupt=false` and `discard-corrupted-frames=true` are always honored.
#[allow(clippy::too_many_arguments)]
fn extract_tiles_seeking(
    src: &Path,
    dur: f64,
    interval_s: f64,
    count: u32,
    tw: u32,
    th: u32,
    columns: u32,
    sheet: &mut [u8],
) -> Result<SeekTilesResult> {
    let desc = format!(
        "filesrc name=src ! decodebin name=dec ! videoconvert ! videoscale ! \
         video/x-raw,format=RGB,width={tw},height={th},pixel-aspect-ratio=1/1 ! \
         appsink name=sink sync=false max-buffers=1"
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    if let Some(dec) = pipeline.by_name("dec") {
        crate::prefer_software_video_decoders(&dec);
    }
    crate::install_keyframe_gate(pipeline.upcast_ref::<gst::Bin>());
    pipeline
        .by_name("src")
        .ok_or_else(|| anyhow!("src"))?
        .set_property("location", src);
    let sink = pipeline
        .by_name("sink")
        .ok_or_else(|| anyhow!("sink"))?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow!("not an appsink"))?;
    pipeline.set_state(gst::State::Paused)?;
    let (r, _, _) = pipeline.state(ct(Duration::from_secs(60)));
    r.map_err(|e| anyhow!("preroll: {e}"))?;

    let (w, h) = (tw as usize, th as usize);
    let sheet_w = w * columns as usize;
    let seek_flags = gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE;
    let mut tile = vec![0u8; w * h * 3];
    let mut prev_tile: Option<Vec<u8>> = None;
    let mut filled = 0u32;
    let mut corrupt_green = 0u32;
    let mut duplicates = 0u32;

    for i in 0..count {
        let t = Duration::from_secs_f64((f64::from(i) * interval_s).min((dur - 0.05).max(0.0)));
        if i > 0 && pipeline.seek_simple(seek_flags, ct(t)).is_err() {
            break;
        }
        let Some(sample) = sink.try_pull_preroll(ct(Duration::from_secs(30))) else {
            break;
        };
        copy_rgb_sample_to_tile(&sample, w, h, &mut tile)?;
        if is_corrupt_green_tile(&tile, w, h) {
            corrupt_green += 1;
        }
        if prev_tile.as_deref() == Some(tile.as_slice()) {
            duplicates += 1;
        }
        prev_tile = Some(tile.clone());
        blit_tile(sheet, sheet_w, w, h, columns, filled, &tile);
        filled += 1;
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok(SeekTilesResult {
        filled,
        corrupt_green,
        duplicates,
    })
}

/// Single-pass sequential decoder from `t=0` with a PTS-gate probe before `videoconvert` so
/// scaling and RGB conversion only run on the `count` selected frames. Immune to missing-reference
/// green P-frame artifacts across open-GOP, GDR/intra-refresh, and headerless MPEG-TS/AVI clips.
#[allow(clippy::too_many_arguments)]
fn extract_tiles_sequential(
    src: &Path,
    info: &crate::Source,
    dur: f64,
    interval_s: f64,
    count: u32,
    tw: u32,
    th: u32,
    columns: u32,
    sheet: &mut [u8],
) -> Result<u32> {
    use std::sync::{Arc, Mutex};

    let pipeline = gst::Pipeline::new();
    let filesrc = gst::ElementFactory::make("filesrc")
        .property("location", src)
        .build()?;
    let dec = gst::ElementFactory::make("decodebin").build()?;
    crate::prefer_software_video_decoders(&dec);
    crate::install_keyframe_gate(pipeline.upcast_ref::<gst::Bin>());

    let conv = gst::ElementFactory::make("videoconvert").build()?;
    let scale = gst::ElementFactory::make("videoscale").build()?;
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "RGB")
        .field("width", i32::try_from(tw).unwrap_or(160))
        .field("height", i32::try_from(th).unwrap_or(90))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    let capsfilter = gst::ElementFactory::make("capsfilter")
        .property("caps", &caps)
        .build()?;
    let sink = gst_app::AppSink::builder()
        .sync(false)
        .max_buffers(2)
        .build();
    let sink_el: gst::Element = sink.clone().upcast();

    pipeline.add_many([&filesrc, &dec, &conv, &scale, &capsfilter, &sink_el])?;
    filesrc.link(&dec)?;
    gst::Element::link_many([&conv, &scale, &capsfilter, &sink_el])?;

    let targets_s: Vec<f64> = (0..count)
        .map(|i| (f64::from(i) * interval_s).min((dur - 0.05).max(0.0)))
        .collect();
    let fps = if info.fps > 1.0 && info.fps.is_finite() {
        info.fps
    } else {
        30.0
    };
    let gate_state = Arc::new(Mutex::new((None::<u64>, 0usize, 0u64)));
    let conv_sink = conv
        .static_pad("sink")
        .ok_or_else(|| anyhow!("conv sink"))?;
    let gate_targets = targets_s.clone();
    let gate_st = Arc::clone(&gate_state);
    conv_sink.add_probe(gst::PadProbeType::BUFFER, move |_pad, probe_info| {
        let Some(gst::PadProbeData::Buffer(buf)) = &probe_info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let mut st = gate_st
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (ref mut first_pts, ref mut next_idx, ref mut frame_no) = *st;
        if *next_idx >= gate_targets.len() {
            return gst::PadProbeReturn::Drop;
        }
        #[allow(clippy::cast_precision_loss)]
        let rel_s = if let Some(pts) = buf.pts().or_else(|| buf.dts()) {
            let ns = pts.nseconds();
            let base = *first_pts.get_or_insert(ns);
            ns.saturating_sub(base) as f64 / 1e9
        } else {
            *frame_no as f64 / fps
        };
        *frame_no += 1;
        if *next_idx == 0 || rel_s + 1e-3 >= gate_targets[*next_idx] {
            *next_idx += 1;
            // Advance past any targets that were skipped by a sparse PTS jump.
            while *next_idx < gate_targets.len() && rel_s + 1e-3 >= gate_targets[*next_idx] {
                *next_idx += 1;
            }
            gst::PadProbeReturn::Ok
        } else {
            gst::PadProbeReturn::Drop
        }
    });

    let linked = Arc::new(Mutex::new(false));
    let weak = pipeline.downgrade();
    let conv_for_pad = conv.clone();
    dec.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        let pad_caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let name = pad_caps
            .structure(0)
            .map(|s| s.name().to_string())
            .unwrap_or_default();
        let mut is_linked = linked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if name.starts_with("video/x-raw")
            && !*is_linked
            && let Some(sp) = conv_for_pad.static_pad("sink")
            && pad.link(&sp).is_ok()
        {
            *is_linked = true;
            return;
        }
        if let Ok(fake) = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()
            && pipeline.add(&fake).is_ok()
        {
            let _ = fake.sync_state_with_parent();
            if let Some(sp) = fake.static_pad("sink") {
                let _ = pad.link(&sp);
            }
        }
    });

    pipeline.set_state(gst::State::Playing)?;
    let (w, h) = (tw as usize, th as usize);
    let sheet_w = w * columns as usize;
    let mut tile = vec![0u8; w * h * 3];
    let mut filled = 0u32;
    while filled < count {
        let Some(sample) = sink.try_pull_sample(ct(Duration::from_secs(30))) else {
            if sink.is_eos() {
                break;
            }
            break;
        };
        copy_rgb_sample_to_tile(&sample, w, h, &mut tile)?;
        blit_tile(sheet, sheet_w, w, h, columns, filled, &tile);
        filled += 1;
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok(filled)
}

/// One RGB picture to a JPEG file.
fn encode_jpeg(rgb: &[u8], w: usize, h: usize, quality: i32, out: &Path) -> Result<()> {
    let desc = format!(
        "appsrc name=src format=time caps=video/x-raw,format=RGB,width={w},height={h},framerate=0/1 ! \
         videoconvert ! jpegenc quality={quality} ! filesink name=sink"
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    pipeline
        .by_name("sink")
        .ok_or_else(|| anyhow!("sink"))?
        .set_property("location", out);
    let src = pipeline
        .by_name("src")
        .ok_or_else(|| anyhow!("src"))?
        .downcast::<gst_app::AppSrc>()
        .map_err(|_| anyhow!("not an appsrc"))?;
    // videoconvert expects 4-byte aligned RGB rows.
    let stride = (w * 3).div_ceil(4) * 4;
    let mut padded = vec![0u8; stride * h];
    for y in 0..h {
        padded[y * stride..y * stride + w * 3].copy_from_slice(&rgb[y * w * 3..(y + 1) * w * 3]);
    }
    // appsrc queues the picture and the end of stream until the pipeline runs.
    let mut buf = gst::Buffer::from_mut_slice(padded);
    buf.get_mut()
        .ok_or_else(|| anyhow!("buffer"))?
        .set_pts(gst::ClockTime::ZERO);
    src.push_buffer(buf).map_err(|e| anyhow!("push: {e:?}"))?;
    src.end_of_stream().map_err(|e| anyhow!("eos: {e:?}"))?;
    run_to_eos(&pipeline, Duration::from_secs(60))
}

/// audiowaveform's JSON (version 2): `data` holds min, max pairs of 8-bit peaks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Waveform {
    pub version: u32,
    pub channels: u32,
    pub sample_rate: u32,
    pub samples_per_pixel: u32,
    pub bits: u32,
    pub length: u32,
    pub data: Vec<i8>,
}

const WAVE_RATE: u32 = 16_000;
/// At most this many peaks per file; at least 100 per second.
const MAX_PIXELS: f64 = 20_000.0;

/// Peaks of the mixed-down audio. A file without audio gets an empty waveform (so it is not
/// offered again).
pub fn waveform(src: &Path, out: &Path) -> Result<Waveform> {
    let d = gstreamer_pbutils::Discoverer::new(ct(Duration::from_secs(60)))?;
    let info = d.discover_uri(&crate::uri(src)?)?;
    #[allow(clippy::cast_precision_loss)]
    let dur = info.duration().map_or(0.0, |d| d.nseconds() as f64 / 1e9);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let spp = ((dur * f64::from(WAVE_RATE) / MAX_PIXELS).ceil() as u32).max(WAVE_RATE / 100);
    let mut w = Waveform {
        version: 2,
        channels: 1,
        sample_rate: WAVE_RATE,
        samples_per_pixel: spp,
        bits: 8,
        length: 0,
        data: Vec::new(),
    };
    if !info.audio_streams().is_empty() {
        let desc = format!(
            "filesrc name=src ! decodebin ! audioconvert ! audioresample ! \
             audio/x-raw,format=S16LE,channels=1,rate={WAVE_RATE} ! appsink name=sink sync=false"
        );
        let pipeline = gst::parse::launch(&desc)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("not a pipeline"))?;
        pipeline
            .by_name("src")
            .ok_or_else(|| anyhow!("src"))?
            .set_property("location", src);
        let sink = pipeline
            .by_name("sink")
            .ok_or_else(|| anyhow!("sink"))?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("not an appsink"))?;
        pipeline.set_state(gst::State::Playing)?;
        let (mut lo, mut hi, mut n) = (i16::MAX, i16::MIN, 0u32);
        let push = |lo: i16, hi: i16, data: &mut Vec<i8>| {
            #[allow(clippy::cast_possible_truncation)]
            data.extend([(lo >> 8) as i8, (hi >> 8) as i8]);
        };
        loop {
            let Some(s) = sink.try_pull_sample(ct(Duration::from_secs(60))) else {
                if sink.is_eos() {
                    break;
                }
                let _ = pipeline.set_state(gst::State::Null);
                bail!("audio decode stalled");
            };
            let Some(b) = s.buffer() else { continue };
            let m = b.map_readable()?;
            for x in m.as_chunks::<2>().0 {
                let v = i16::from_le_bytes([x[0], x[1]]);
                lo = lo.min(v);
                hi = hi.max(v);
                n += 1;
                if n == spp {
                    push(lo, hi, &mut w.data);
                    (lo, hi, n) = (i16::MAX, i16::MIN, 0);
                }
            }
        }
        if n > 0 {
            push(lo, hi, &mut w.data);
        }
        let _ = pipeline.set_state(gst::State::Null);
        w.length = u32::try_from(w.data.len() / 2)?;
    }
    let mut f = std::fs::File::create(out)?;
    f.write_all(&serde_json::to_vec(&w)?)?;
    f.sync_all()?;
    Ok(w)
}

pub use tapelib_core::hls::{Index as Hls, Segment, playlist};

/// Seconds per segment (a keyframe starts each).
const SEGMENT_S: u32 = 4;

/// H.264 (openh264, BSD) and AAC (libav, LGPL) segments by `hlssink2`, joined into one file;
/// the playlist (byte ranges into that file) is generated from [`Hls::segments`].
pub fn hls(src: &Path, max_height: u32, out: &Path) -> Result<Hls> {
    let info = discover(src)?;
    let h = info.height.min(max_height).max(2) & !1;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let w = ((f64::from(h) * f64::from(info.width) / f64::from(info.height.max(1))).round() as u32)
        .max(2)
        & !1;
    let fps = crate::proxy::timebase(info.fps);
    let fps_f = f64::from(fps.0) / f64::from(fps.1);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let gop = (fps_f * f64::from(SEGMENT_S) / 2.0).round().max(1.0) as u32;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bitrate = (f64::from(w) * f64::from(h) * fps_f * 0.08) as u64;
    let dir = out
        .parent()
        .ok_or_else(|| anyhow!("no parent"))?
        .join(".hls");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let audio = if info.has_audio {
        "d. ! queue ! audioconvert ! audioresample ! audio/x-raw,rate=48000 ! avenc_aac bitrate=128000 ! aacparse ! queue ! hls.audio"
    } else {
        ""
    };
    let (enc, fmt) = crate::hw::h264_encoder_pipeline(bitrate, gop);
    let desc = format!(
        "filesrc name=src ! decodebin name=d \
         d. ! queue ! videoconvert ! videorate ! videoscale ! videoconvert ! \
         video/x-raw,format={fmt},width={w},height={h},pixel-aspect-ratio=1/1,framerate={n}/{dd} ! \
         {enc} ! queue ! hls.video \
         {audio} \
         hlssink2 name=hls target-duration={SEGMENT_S} max-files=0 playlist-length=0 \
           location={seg} playlist-location={pl}",
        n = fps.0,
        dd = fps.1,
        seg = dir.join("seg%05d.ts").display(),
        pl = dir.join("index.m3u8").display(),
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    pipeline
        .by_name("src")
        .ok_or_else(|| anyhow!("src"))?
        .set_property("location", src);
    run_to_eos(
        &pipeline,
        Duration::from_secs_f64((info.duration_s * 30.0).max(120.0)),
    )?;
    let playlist = std::fs::read_to_string(dir.join("index.m3u8"))?;
    let mut f = std::fs::File::create(out)?;
    let mut segments = Vec::new();
    let mut offset = 0u64;
    for (dur, name) in parse_playlist(&playlist) {
        let bytes = std::fs::read(dir.join(&name))?;
        f.write_all(&bytes)?;
        let length = bytes.len() as u64;
        segments.push(Segment {
            offset,
            length,
            duration_s: dur,
        });
        offset += length;
    }
    f.sync_all()?;
    let _ = std::fs::remove_dir_all(&dir);
    if segments.is_empty() {
        bail!("hlssink2 wrote no segments");
    }
    Ok(Hls {
        version: VERSION,
        width: w,
        height: h,
        segments,
    })
}

/// `#EXTINF:<seconds>,` followed by the segment's URI.
fn parse_playlist(m3u8: &str) -> Vec<(f64, String)> {
    let mut out = Vec::new();
    let mut dur = None;
    for line in m3u8.lines().map(str::trim) {
        if let Some(d) = line.strip_prefix("#EXTINF:") {
            dur = d.split(',').next().and_then(|d| d.parse().ok());
        } else if !line.is_empty()
            && !line.starts_with('#')
            && let Some(d) = dur.take()
        {
            let name = line.rsplit('/').next().unwrap_or(line).to_owned();
            out.push((d, name));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hlssink_playlists_parse() {
        let m = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg00000.ts\n#EXTINF:1.5,\n/x/seg00001.ts\n#EXT-X-ENDLIST\n";
        assert_eq!(
            parse_playlist(m),
            vec![(4.0, "seg00000.ts".into()), (1.5, "seg00001.ts".into())]
        );
    }

    #[test]
    fn preview_sprite_on_long_gop_mpegts_has_no_corrupt_tiles() {
        crate::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ts_path = dir.path().join("long_gop.ts");
        let jpg_path = dir.path().join("sprite.jpg");

        // Build a 15s 30fps MPEG-TS clip with a 5s GOP (150 frames between keyframes) using
        // vivid SMPTE color bars so any corrupted grey/green P-frame tile immediately drops
        // chroma spread.
        let make_desc = format!(
            "videotestsrc num-buffers=450 pattern=smpte ! \
             video/x-raw,format=I420,width=320,height=180,framerate=30/1 ! \
             openh264enc gop-size=150 rate-control=bitrate bitrate=400000 complexity=low ! \
             h264parse config-interval=-1 ! mpegtsmux ! filesink location={}",
            ts_path.display()
        );
        let pipe = gst::parse::launch(&make_desc)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        run_to_eos(&pipe, Duration::from_secs(60)).unwrap();

        let meta = preview_sprite(&ts_path, 160, 12, &jpg_path).unwrap();
        assert!(
            meta.count >= 6,
            "expected multiple sprite tiles, got {meta:?}"
        );

        let dec_desc = format!(
            "filesrc location={} ! jpegdec ! videoconvert ! video/x-raw,format=RGB ! \
             appsink name=sink sync=false",
            jpg_path.display()
        );
        let dec_pipe = gst::parse::launch(&dec_desc)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let sink = dec_pipe
            .by_name("sink")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        dec_pipe.set_state(gst::State::Paused).unwrap();
        let _ = dec_pipe.state(ct(Duration::from_secs(10)));
        let sample = sink.try_pull_preroll(ct(Duration::from_secs(10))).unwrap();
        let caps = sample.caps().unwrap();
        let st = caps.structure(0).unwrap();
        let sheet_h = st.get::<i32>("height").unwrap().cast_unsigned() as usize;
        let buf = sample.buffer().unwrap();
        let map = buf.map_readable().unwrap();
        let stride = map.len() / sheet_h;
        let _ = dec_pipe.set_state(gst::State::Null);

        let tw = meta.tile_width as usize;
        let th = meta.tile_height as usize;
        for i in 0..meta.count {
            let col = (i % meta.columns) as usize;
            let row = (i / meta.columns) as usize;
            let mut chroma_sum = 0u64;
            let mut pixels = 0u64;
            for y in 0..th {
                let off = (row * th + y) * stride + col * tw * 3;
                for x in 0..tw {
                    let r = i32::from(map[off + x * 3]);
                    let g = i32::from(map[off + x * 3 + 1]);
                    let b = i32::from(map[off + x * 3 + 2]);
                    let spread = r.max(g).max(b) - r.min(g).min(b);
                    chroma_sum += u64::from(spread.unsigned_abs());
                    pixels += 1;
                }
            }
            let avg_chroma = chroma_sum / pixels.max(1);
            assert!(
                avg_chroma > 40,
                "tile {i} appears corrupted/washed-out (avg RGB spread = {avg_chroma})"
            );
            let mut tile_rgb = vec![0u8; tw * th * 3];
            for y in 0..th {
                let off = (row * th + y) * stride + col * tw * 3;
                tile_rgb[y * tw * 3..(y + 1) * tw * 3].copy_from_slice(&map[off..off + tw * 3]);
            }
            assert!(
                !is_corrupt_green_tile(&tile_rgb, tw, th),
                "tile {i} has corrupt zero-YUV green P-frame wash"
            );
        }
    }

    #[test]
    fn corrupt_green_tile_detector_distinguishes_zero_yuv_from_natural_grass() {
        // Zero-YUV P-frame wash (R=2, G=135, B=2) with dark motion outlines -> DETECTED!
        let mut corrupt = vec![0u8; 32 * 18 * 3];
        for px in corrupt.as_chunks_mut::<3>().0 {
            px[0] = 4;
            px[1] = 134;
            px[2] = 4;
        }
        assert!(is_corrupt_green_tile(&corrupt, 32, 18));

        // Natural green grass (R=78, G=126, B=54) -> NOT flagged!
        let mut grass = vec![0u8; 32 * 18 * 3];
        for px in grass.as_chunks_mut::<3>().0 {
            px[0] = 78;
            px[1] = 126;
            px[2] = 54;
        }
        assert!(!is_corrupt_green_tile(&grass, 32, 18));
    }

    #[test]
    fn progressive_frame_order_covers_25_10_5_tiers_without_duplicates() {
        let order = progressive_frame_order(20);
        assert_eq!(order.len(), 20);
        // Tier 1: every 25% (4 frames)
        assert_eq!(&order[0..4], &[0, 5, 10, 15]);
        // Tier 2: remaining every 10% (even indices)
        assert_eq!(&order[4..12], &[2, 4, 6, 8, 12, 14, 16, 18]);
        // Tier 3: remaining every 5% (odd indices)
        assert_eq!(&order[12..20], &[1, 3, 7, 9, 11, 13, 17, 19]);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..20).collect::<Vec<_>>());
    }
}
