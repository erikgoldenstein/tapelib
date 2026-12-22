//! Objective, granular video clip analyzer (`docs/content-analysis.md`, `clip-quality` v2).
//!
//! Unlike coarse single-score pixel-diff heuristics, this analyzer measures orthogonal physical
//! signals per time segment so editors can filter for **any** creative intent (smooth FPV flight,
//! locked tripod shots, fast action, or crashes/shaky moments) without re-analyzing:
//!
//! 1. **Subject Focus (`sharpness`)**: Top-35% interior tile Sobel+Laplacian gradient energy at
//!    `320px` wide (ignores outer OSD/vignette border and does not penalize blue sky or bokeh).
//! 2. **4-Quadrant Optical Flow Alignment (`motion`, `shake`, `jerk`, `impact`)**:
//!    Estimates per-quadrant 2D translational shift `(dx, dy)` between consecutive ~6 fps frames.
//!    - Smooth panning, tilting, rolling, and forward FPV flying produce coherent quadrant flow
//!      with low frame-to-frame velocity **jerk** and low motion-compensated **residual** →
//!      high `motion`, **low `shake`**!
//!    - Camera shake, jello, handheld stumbles, and drone crashes produce violent velocity
//!      reversals (**high `jerk`**) and chaotic unaligned **residual** → **high `shake`** and
//!      explicit **`impact`** markers (never misclassified as zero-motion "scene cuts"!).
//! 3. **Granular Exposure (`exposure`, `mean_luma`, `shadow_clip`, `highlight_clip`, `contrast`)**:
//!    Measures 10th–90th percentile dynamic range and exact crushed-black / blown-highlight ratios.

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use tapelib_analysis::observation::{CoverageInfo, CoverageMode, CoverageSpan};
use tapelib_analysis::quality::projection::clip_analysis_to_observations;
use tapelib_core::analysis::{
    ApplyPolicy, CLIP_QUALITY_ANALYZER, CLIP_QUALITY_VERSION, ClipAnalysis, ClipAnalysisSummary,
    Proposal, QualityBand, SegmentObservation, SelectLens, TimeWindow,
};

use crate::{ct, discover};

/// Analysis decode width: 320px keeps real focus detail intact while staying very fast.
const SAMPLE_WIDTH: u32 = 320;
/// Maximum sampled frames per clip (6 fps × 60 s = 360 frames).
const MAX_SAMPLES: usize = 360;
/// Number of timeline segments emitted in the full analysis document.
const MAX_SEGMENTS: usize = 64;

/// 4-quadrant flow vectors `(dx, dy)` in downsampled-grid pixels.
type QuadFlow = [(f32, f32); 4];

/// Raw per-frame measurements extracted from one `320px` grayscale frame + its flow vs previous.
#[derive(Debug, Clone, Copy)]
pub struct FrameSample {
    pub time_s: f64,
    pub dt_s: f64,
    /// Subject-aware focus sharpness (`0.0..=1.0`).
    pub sharpness: f32,
    /// Exposure balance (`0.0..=1.0`).
    pub exposure: f32,
    pub mean_luma: f32,
    pub shadow_clip: f32,
    pub highlight_clip: f32,
    pub contrast: f32,
    /// Raw unaligned pixel MAD vs previous frame (`0.0..=255.0`).
    pub raw_mad: f32,
    /// Histogram L1 distance vs previous frame (`0.0..=2.0`, strong signal for true scene cuts).
    pub hist_diff: f32,
    /// Coherent camera/scene motion speed (`0.0..=1.0`, normalized to frame width per second).
    pub motion_speed: f32,
    /// Frame-to-frame flow jerk / direction reversal (`0.0..=1.0`).
    pub flow_jerk: f32,
    /// Motion-compensated chaotic residual after 4-quadrant alignment (`0.0..=1.0`).
    pub residual: f32,
    /// Combined per-frame shake/instability estimate (`0.0..=1.0`).
    pub shake: f32,
    /// True when the sample pair was temporally contiguous (valid for flow/jerk).
    pub contiguous: bool,
}

/// Output metadata printed by `tape analyze --format jsonl` alongside `observations.jsonl`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AnalyzeJsonlMeta {
    pub duration_us: i64,
    pub sampled_frames: u64,
    pub coverage: CoverageInfo,
    pub observation_count: u64,
    pub summary: ClipAnalysisSummary,
}

/// Runs v2 granular clip analysis on `src`, writes generic `observations.jsonl`
/// (`quality.segment@2`, `quality.impact@1`, `scene.cut@1`) to `out_jsonl`, and returns
/// accurate coverage & summary metadata.
pub fn analyze_clip_jsonl(src: &Path, out_jsonl: &Path) -> Result<AnalyzeJsonlMeta> {
    let info = discover(src)?;
    let dur = info.duration_s.max(0.1);
    let tw = SAMPLE_WIDTH.min(info.width.max(32)) & !1;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let th = ((f64::from(tw) * f64::from(info.height) / f64::from(info.width.max(1))).round()
        as u32)
        .max(24)
        & !1;

    let is_sparse = dur > 180.0;
    let samples = if is_sparse {
        sample_paired_bursts(src, tw, th, dur)?
    } else {
        sample_sequential(src, tw, th, dur)?
    };
    let sampled_frames = samples.len() as u64;
    let analysis = build_clip_analysis(dur, &samples);
    let observations = clip_analysis_to_observations(&analysis);

    let mut body = String::new();
    for obs in &observations {
        body.push_str(&serde_json::to_string(obs)?);
        body.push('\n');
    }
    std::fs::write(out_jsonl, body)?;

    #[allow(clippy::cast_possible_truncation)]
    let duration_us = (dur * 1_000_000.0).round() as i64;
    let coverage = if is_sparse {
        let mut spans: Vec<CoverageSpan> = Vec::new();
        for seg in &analysis.segments {
            #[allow(clippy::cast_possible_truncation)]
            let s_us = (seg.start_s.max(0.0) * 1_000_000.0).round() as i64;
            #[allow(clippy::cast_possible_truncation)]
            let e_us = (seg.end_s.max(seg.start_s) * 1_000_000.0).round() as i64;
            if let Some(last) = spans.last_mut()
                && s_us <= last.end_us + 250_000
            {
                last.end_us = last.end_us.max(e_us);
            } else {
                spans.push(CoverageSpan {
                    start_us: s_us,
                    end_us: e_us,
                });
            }
        }
        CoverageInfo {
            mode: CoverageMode::Sparse,
            spans,
        }
    } else {
        CoverageInfo {
            mode: CoverageMode::Full,
            spans: vec![CoverageSpan {
                start_us: 0,
                end_us: duration_us,
            }],
        }
    };

    Ok(AnalyzeJsonlMeta {
        duration_us,
        sampled_frames,
        coverage,
        observation_count: observations.len() as u64,
        summary: analysis.to_summary(),
    })
}

/// Runs v2 granular clip analysis on `src`, writes the full [`ClipAnalysis`] JSON to `out_json`,
/// and returns it.
pub fn analyze_clip(src: &Path, out_json: &Path) -> Result<ClipAnalysis> {
    let info = discover(src)?;
    let dur = info.duration_s.max(0.1);
    let tw = SAMPLE_WIDTH.min(info.width.max(32)) & !1;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let th = ((f64::from(tw) * f64::from(info.height) / f64::from(info.width.max(1))).round()
        as u32)
        .max(24)
        & !1;

    let samples = if dur <= 180.0 {
        sample_sequential(src, tw, th, dur)?
    } else {
        sample_paired_bursts(src, tw, th, dur)?
    };

    let analysis = build_clip_analysis(dur, &samples);
    let json = serde_json::to_vec(&analysis)?;
    std::fs::write(out_json, json)?;
    Ok(analysis)
}

fn sample_sequential(src: &Path, tw: u32, th: u32, dur: f64) -> Result<Vec<FrameSample>> {
    // 6 fps for clips <= 60s (167 ms step tracks fast FPV flight & shake accurately),
    // 3 fps for 60..120s, 2 fps for 120..180s.
    let (fps_n, fps_d) = if dur <= 60.0 {
        (6, 1)
    } else if dur <= 120.0 {
        (3, 1)
    } else {
        (2, 1)
    };
    let desc = format!(
        "filesrc name=src ! decodebin ! videoconvert ! videoscale ! videorate ! \
         video/x-raw,format=GRAY8,width={tw},height={th},pixel-aspect-ratio=1/1,framerate={fps_n}/{fps_d} ! \
         appsink name=sink sync=false max-buffers=4"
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
    let w = tw as usize;
    let h = th as usize;
    let mut tracker = FlowTracker::new(w, h);
    let mut samples = Vec::new();
    let step_s = f64::from(fps_d) / f64::from(fps_n);

    while samples.len() < MAX_SAMPLES {
        let Some(sample) = sink.try_pull_sample(ct(Duration::from_secs(15))) else {
            break;
        };
        let Some(buf) = sample.buffer() else {
            continue;
        };
        let Ok(map) = buf.map_readable() else {
            continue;
        };
        let gray = tight_gray(&map, w, h);
        #[allow(clippy::cast_precision_loss)]
        let time_s = buf
            .pts()
            .map_or(samples.len() as f64 * step_s, |t| t.nseconds() as f64 / 1e9);
        let measured = tracker.push_frame(&gray, time_s, true);
        samples.push(measured);
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok(samples)
}

/// For very long clips (>3 min), seeks to 60 evenly spaced timestamps and decodes a short
/// 3-frame burst (~6 fps) at each point so 4-quadrant motion & shake are still measured on
/// genuine ~167 ms adjacent frame intervals!
fn sample_paired_bursts(src: &Path, tw: u32, th: u32, dur: f64) -> Result<Vec<FrameSample>> {
    let desc = format!(
        "filesrc name=src ! decodebin ! videoconvert ! videoscale ! videorate ! \
         video/x-raw,format=GRAY8,width={tw},height={th},pixel-aspect-ratio=1/1,framerate=6/1 ! \
         appsink name=sink sync=false max-buffers=4"
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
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

    pipeline.set_state(gst::State::Playing)?;
    let (r, _, _) = pipeline.state(ct(Duration::from_secs(60)));
    r.map_err(|e| anyhow!("preroll: {e}"))?;

    let w = tw as usize;
    let h = th as usize;
    let bursts = 60usize;
    #[allow(clippy::cast_precision_loss)]
    let step_s = dur / bursts as f64;
    let mut tracker = FlowTracker::new(w, h);
    let mut samples = Vec::with_capacity(bursts * 3);

    for b in 0..bursts {
        #[allow(clippy::cast_precision_loss)]
        let t = (b as f64 * step_s).min((dur - 0.5).max(0.0));
        if b > 0 {
            tracker.reset_continuity();
            if pipeline
                .seek_simple(
                    gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE,
                    ct(Duration::from_secs_f64(t)),
                )
                .is_err()
            {
                break;
            }
        }
        for k in 0..3 {
            let Some(sample) = sink.try_pull_sample(ct(Duration::from_secs(15))) else {
                break;
            };
            let Some(buf) = sample.buffer() else {
                continue;
            };
            let Ok(map) = buf.map_readable() else {
                continue;
            };
            let gray = tight_gray(&map, w, h);
            #[allow(clippy::cast_precision_loss)]
            let ts = buf
                .pts()
                .map_or(t + f64::from(k) / 6.0, |p| p.nseconds() as f64 / 1e9);
            samples.push(tracker.push_frame(&gray, ts, k > 0));
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok(samples)
}

fn tight_gray(raw: &[u8], w: usize, h: usize) -> Vec<u8> {
    if h == 0 || w == 0 {
        return Vec::new();
    }
    let stride = (raw.len() / h).max(w);
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        let start = y * stride;
        let end = (start + w).min(raw.len());
        out.extend_from_slice(&raw[start..end]);
        if end - start < w {
            out.resize(out.len() + (w - (end - start)), 0);
        }
    }
    out
}

/// Stateful per-frame analyzer maintaining downsampled previous frame + 4-quadrant velocity history
/// so coherent motion (smooth FPV flight / pan / zoom) cleanly separates from camera shake / jerk.
#[derive(Debug)]
pub struct FlowTracker {
    w: usize,
    h: usize,
    /// Downsampled grid for fast 4-quadrant block matching (~80×45).
    gw: usize,
    gh: usize,
    prev_grid: Option<Vec<u8>>,
    prev_hist: Option<[f32; 16]>,
    prev_flow: Option<QuadFlow>,
    prev_time_s: Option<f64>,
}

impl FlowTracker {
    #[must_use]
    pub fn new(w: usize, h: usize) -> Self {
        // Downsample so flow grid is ~80px wide (exact integer factor >= 1).
        let factor = (w / 80).max(1);
        let gw = (w / factor).max(16);
        let gh = (h / factor).max(12);
        Self {
            w,
            h,
            gw,
            gh,
            prev_grid: None,
            prev_hist: None,
            prev_flow: None,
            prev_time_s: None,
        }
    }

    pub fn reset_continuity(&mut self) {
        self.prev_grid = None;
        self.prev_hist = None;
        self.prev_flow = None;
        self.prev_time_s = None;
    }

    pub fn push_frame(&mut self, gray: &[u8], time_s: f64, allow_continuity: bool) -> FrameSample {
        let (sharpness, exposure, mean_luma, shadow_clip, highlight_clip, contrast, hist) =
            measure_static_frame(gray, self.w, self.h);
        let grid = downsample_box(gray, self.w, self.h, self.gw, self.gh);

        let dt_s = self
            .prev_time_s
            .map_or(0.167, |t0| (time_s - t0).clamp(0.02, 2.0));
        let contiguous = allow_continuity && self.prev_grid.is_some();

        let (raw_mad, hist_diff, motion_speed, flow_jerk, residual, shake, next_flow) =
            if contiguous && let (Some(prev_g), Some(prev_h)) = (&self.prev_grid, &self.prev_hist) {
                let raw_mad = mean_abs_diff(&grid, prev_g);
                let hist_diff: f32 = hist
                    .iter()
                    .zip(prev_h.iter())
                    .map(|(a, b)| (a - b).abs())
                    .sum();

                let (flow, aligned_mad) = estimate_quad_flow(prev_g, &grid, self.gw, self.gh);

                // Normalize motion speed to frame-widths per second (at 6 fps, 4px shift on 80px
                // grid = 0.05 width/frame = 0.30 width/sec -> smooth pan/flight ~0.45).
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let scale_rate = 1.0 / (self.gw as f32 * dt_s as f32).max(1.0);
                let mean_speed_px = flow.iter().map(|(dx, dy)| dx.hypot(*dy)).sum::<f32>() / 4.0;
                // Convert to 0..1: 0.70 frame-widths/sec = 1.0 (very fast whip pan / FPV dive).
                let flow_speed = (mean_speed_px * scale_rate / 0.70).clamp(0.0, 1.0);
                // Also blend a gentle contribution from raw change so extreme motion beyond search
                // window still registers as motion rather than zero.
                let mad_speed = ((raw_mad - 1.5).max(0.0) / 48.0).clamp(0.0, 1.0);
                let motion_speed = flow_speed.max(mad_speed * 0.85).clamp(0.0, 1.0);

                // Temporal jerk: frame-to-frame change in the 4-quadrant velocity field.
                // Smooth constant pan, smooth forward FPV zoom, or steady bank has near-zero jerk;
                // handheld shake, propwash oscillation, and crash impacts have huge jerk!
                let flow_jerk = if let Some(pf) = self.prev_flow {
                    let delta = flow
                        .iter()
                        .zip(pf.iter())
                        .map(|((x1, y1), (x0, y0))| (x1 - x0).hypot(y1 - y0))
                        .sum::<f32>()
                        / 4.0;
                    // Normalize by grid width; ~10% of frame width sudden velocity jump = 1.0.
                    #[allow(clippy::cast_precision_loss)]
                    let norm = (delta / (self.gw as f32 * 0.11)).clamp(0.0, 1.0);
                    norm
                } else {
                    0.0
                };

                // Spatial incoherence: how well the 4 quadrants match a smooth rigid+zoom camera
                // field vs chaotic opposing motion, PLUS the residual pixel error after aligning
                // each quadrant.
                let residual = ((aligned_mad - 4.0).max(0.0) / 34.0).clamp(0.0, 1.0);
                let quad_incoh = quadrant_incoherence(&flow, self.gw);

                // Shake combines temporal jerk + chaotic residual + non-smooth quadrant chaos.
                // Crucially, if aligned_mad is very low (smooth pan / smooth FPV forward flight),
                // shake stays low even at high `motion_speed`!
                let shake =
                    (0.50 * flow_jerk + 0.35 * residual + 0.15 * quad_incoh).clamp(0.0, 1.0);

                (
                    raw_mad,
                    hist_diff,
                    motion_speed,
                    flow_jerk,
                    residual,
                    shake,
                    Some(flow),
                )
            } else {
                (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, None)
            };

        self.prev_grid = Some(grid);
        self.prev_hist = Some(hist);
        if next_flow.is_some() {
            self.prev_flow = next_flow;
        } else if !allow_continuity {
            self.prev_flow = None;
        }
        self.prev_time_s = Some(time_s);

        FrameSample {
            time_s,
            dt_s,
            sharpness,
            exposure,
            mean_luma,
            shadow_clip,
            highlight_clip,
            contrast,
            raw_mad,
            hist_diff,
            motion_speed,
            flow_jerk,
            residual,
            shake,
            contiguous,
        }
    }
}

/// Measures static per-frame properties:
/// - **Top-tile subject focus** (8×6 grid, excludes outer OSD border, takes top 35% textured tiles
///   so blue sky / shallow bokeh doesn't penalize a razor-sharp subject)
/// - **Granular exposure**: mean luma, shadow clip, highlight clip, 10–90% contrast, and 16-bin histogram.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn measure_static_frame(
    gray: &[u8],
    w: usize,
    h: usize,
) -> (f32, f32, f32, f32, f32, f32, [f32; 16]) {
    let n = (w * h).max(1);
    let mut sum = 0.0_f64;
    let mut dark = 0usize;
    let mut bright = 0usize;
    let mut hist_counts = [0u32; 256];
    let mut hist16 = [0u32; 16];

    for &p in gray.iter().take(n) {
        sum += f64::from(p);
        hist_counts[usize::from(p)] += 1;
        hist16[usize::from(p >> 4)] += 1;
        if p < 12 {
            dark += 1;
        } else if p > 244 {
            bright += 1;
        }
    }

    let nf = n as f64;
    let mean_255 = sum / nf;
    let mean_luma = (mean_255 / 255.0) as f32;
    let shadow_clip = (dark as f64 / nf) as f32;
    let highlight_clip = (bright as f64 / nf) as f32;

    // 10th and 90th percentile luma for robust contrast (handles Log footage gracefully while
    // flagging lens-cap / solid flat frames).
    let p10 = percentile(&hist_counts, n, 0.10);
    let p90 = percentile(&hist_counts, n, 0.90);
    let spread = (p90 - p10).max(0.0);
    let contrast = (spread / 145.0).clamp(0.0, 1.0) as f32;

    let mut hist = [0.0_f32; 16];
    for i in 0..16 {
        hist[i] = hist16[i] as f32 / n as f32;
    }

    // Subject-aware focus on interior tiles (excludes outer border to ignore FPV OSD & vignette).
    let sharpness = measure_tile_focus(gray, w, h);

    // Exposure balance: ideal mean luma 0.22..0.76, low clipping, reasonable contrast.
    let luma_score = if mean_luma < 0.08 {
        (mean_luma / 0.08) * 0.25
    } else if mean_luma < 0.22 {
        0.25 + ((mean_luma - 0.08) / 0.14) * 0.70
    } else if mean_luma <= 0.76 {
        1.0
    } else if mean_luma < 0.92 {
        1.0 - ((mean_luma - 0.76) / 0.16) * 0.70
    } else {
        ((1.0 - mean_luma) / 0.08).max(0.0) * 0.30
    };
    let clip_penalty = (shadow_clip - 0.22).max(0.0) * 1.4 + (highlight_clip - 0.18).max(0.0) * 1.5;
    let contrast_factor = 0.60 + 0.40 * (contrast / 0.55).clamp(0.0, 1.0);
    let exposure = (luma_score * contrast_factor - clip_penalty).clamp(0.0, 1.0);

    (
        sharpness,
        exposure,
        mean_luma,
        shadow_clip,
        highlight_clip,
        contrast,
        hist,
    )
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn percentile(hist: &[u32; 256], total: usize, frac: f64) -> f64 {
    let target = (total as f64 * frac) as usize;
    let mut acc = 0usize;
    for (v, &c) in hist.iter().enumerate() {
        acc += c as usize;
        if acc >= target {
            return v as f64;
        }
    }
    255.0
}

/// Computes subject-aware focus sharpness over an interior tile grid using Sobel gradient energy
/// (Tenengrad) + high-frequency Laplacian ratio, taking the top 35% sharpest interior tiles.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn measure_tile_focus(gray: &[u8], w: usize, h: usize) -> f32 {
    if w < 6 || h < 6 {
        return 0.0;
    }
    // Trim 8% outer margin on larger frames to avoid FPV OSD overlays / camera burn-ins.
    let mx = if w >= 64 { w / 12 } else { 1 };
    let my = if h >= 48 { h / 12 } else { 1 };
    let x_start = mx.max(1);
    let x_end = (w - mx).min(w - 1);
    let y_start = my.max(1);
    let y_end = (h - my).min(h - 1);
    if x_end <= x_start + 2 || y_end <= y_start + 2 {
        return 0.0;
    }

    let cols = if x_end - x_start >= 48 { 6 } else { 2 };
    let rows = if y_end - y_start >= 32 { 4 } else { 2 };
    let mut tile_scores = Vec::with_capacity(cols * rows);

    for r in 0..rows {
        let ty0 = y_start + r * (y_end - y_start) / rows;
        let ty1 = y_start + (r + 1) * (y_end - y_start) / rows;
        for c in 0..cols {
            let tx0 = x_start + c * (x_end - x_start) / cols;
            let tx1 = x_start + (c + 1) * (x_end - x_start) / cols;
            let mut tenengrad = 0.0_f64;
            let mut lap_sq = 0.0_f64;
            let mut count = 0usize;
            for y in ty0..ty1 {
                let row = y * w;
                for x in tx0..tx1 {
                    let tl = i32::from(gray[row - w + x - 1]);
                    let tc = i32::from(gray[row - w + x]);
                    let tr = i32::from(gray[row - w + x + 1]);
                    let ml = i32::from(gray[row + x - 1]);
                    let mc = i32::from(gray[row + x]);
                    let mr = i32::from(gray[row + x + 1]);
                    let bl = i32::from(gray[row + w + x - 1]);
                    let bc = i32::from(gray[row + w + x]);
                    let br = i32::from(gray[row + w + x + 1]);
                    let gx = -tl + tr - 2 * ml + 2 * mr - bl + br;
                    let gy = -tl - 2 * tc - tr + bl + 2 * bc + br;
                    tenengrad += f64::from(gx * gx + gy * gy) / 16.0;
                    let lap = 4 * mc - ml - mr - tc - bc;
                    lap_sq += f64::from(lap * lap);
                    count += 1;
                }
            }
            if count > 0 {
                // Blend Sobel edge energy with high-frequency Laplacian detail.
                let energy = 0.55 * (tenengrad / count as f64) + 0.45 * (lap_sq / count as f64);
                tile_scores.push(energy);
            }
        }
    }

    if tile_scores.is_empty() {
        return 0.0;
    }
    tile_scores.sort_by(f64::total_cmp);
    // Average the top 35% sharpest interior tiles (subject focus, ignoring sky/bokeh).
    let keep = (tile_scores.len() * 35 / 100).max(1);
    let top_mean = tile_scores[tile_scores.len() - keep..].iter().sum::<f64>() / keep as f64;
    // Calibrated saturating curve at 320px: soft/blurry < 120 -> <0.30, crisp > 700 -> >0.75.
    (top_mean / (top_mean + 280.0)).clamp(0.0, 1.0) as f32
}

/// Fast box downsample into a `gw × gh` grid for optical-flow alignment.
fn downsample_box(src: &[u8], w: usize, h: usize, gw: usize, gh: usize) -> Vec<u8> {
    let mut out = vec![0u8; gw * gh];
    for gy in 0..gh {
        let y0 = gy * h / gh;
        let y1 = ((gy + 1) * h / gh).max(y0 + 1).min(h);
        for gx in 0..gw {
            let x0 = gx * w / gw;
            let x1 = ((gx + 1) * w / gw).max(x0 + 1).min(w);
            let mut acc = 0u32;
            let mut cnt = 0u32;
            for y in y0..y1 {
                let row = y * w;
                for x in x0..x1 {
                    acc += u32::from(src[row + x]);
                    cnt += 1;
                }
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                out[gy * gw + gx] = (acc / cnt.max(1)) as u8;
            }
        }
    }
    out
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn mean_abs_diff(a: &[u8], b: &[u8]) -> f32 {
    let n = a.len().min(b.len()).max(1);
    let sum: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| u64::from(x.abs_diff(y)))
        .sum();
    (sum as f64 / n as f64) as f32
}

/// Coarse-to-fine 4-quadrant translational shift estimation on `gw × gh` (~80×45).
/// Returns `(quad_flows, mean_aligned_mad)`.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]
fn estimate_quad_flow(prev: &[u8], curr: &[u8], gw: usize, gh: usize) -> (QuadFlow, f32) {
    let half_w = gw / 2;
    let half_h = gh / 2;
    let max_shift_x = (gw / 6).clamp(3, 12) as isize;
    let max_shift_y = (gh / 6).clamp(2, 8) as isize;

    let quads = [
        (0, half_w, 0, half_h),
        (half_w, gw, 0, half_h),
        (0, half_w, half_h, gh),
        (half_w, gw, half_h, gh),
    ];

    let mut flows: QuadFlow = [(0.0, 0.0); 4];
    let mut residual_sum = 0.0_f32;

    for (qi, &(qx0, qx1, qy0, qy1)) in quads.iter().enumerate() {
        let mut shift_x = 0isize;
        let mut shift_y = 0isize;
        let mut best_mad = f32::MAX;

        // Coarse pass (step 2)
        let mut dy = -max_shift_y;
        while dy <= max_shift_y {
            let mut dx = -max_shift_x;
            while dx <= max_shift_x {
                let mad = quad_shifted_mad(prev, curr, gw, gh, qx0, qx1, qy0, qy1, dx, dy, 2);
                if mad < best_mad {
                    best_mad = mad;
                    shift_x = dx;
                    shift_y = dy;
                }
                dx += 2;
            }
            dy += 2;
        }

        // Fine 1-pixel refinement around coarse minimum
        let (cx, cy) = (shift_x, shift_y);
        best_mad = f32::MAX;
        for ddy in -1..=1 {
            for ddx in -1..=1 {
                let dx = (cx + ddx).clamp(-max_shift_x, max_shift_x);
                let dy = (cy + ddy).clamp(-max_shift_y, max_shift_y);
                let mad = quad_shifted_mad(prev, curr, gw, gh, qx0, qx1, qy0, qy1, dx, dy, 1);
                if mad < best_mad {
                    best_mad = mad;
                    shift_x = dx;
                    shift_y = dy;
                }
            }
        }

        flows[qi] = (shift_x as f32, shift_y as f32);
        residual_sum += best_mad;
    }

    (flows, residual_sum / 4.0)
}

#[allow(
    clippy::too_many_arguments,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]
fn quad_shifted_mad(
    prev: &[u8],
    curr: &[u8],
    gw: usize,
    gh: usize,
    qx0: usize,
    qx1: usize,
    qy0: usize,
    qy1: usize,
    dx: isize,
    dy: isize,
    step: usize,
) -> f32 {
    let mut sum = 0u64;
    let mut cnt = 0u64;
    let mut y = qy0;
    while y < qy1 {
        let py = y as isize - dy;
        if py >= 0 && (py as usize) < gh {
            let crow = y * gw;
            let prow = (py as usize) * gw;
            let mut x = qx0;
            while x < qx1 {
                let px = x as isize - dx;
                if px >= 0 && (px as usize) < gw {
                    sum += u64::from(curr[crow + x].abs_diff(prev[prow + px as usize]));
                    cnt += 1;
                }
                x += step;
            }
        }
        y += step;
    }
    if cnt == 0 {
        255.0
    } else {
        (sum as f64 / cnt as f64) as f32
    }
}

/// Checks how much the 4 quadrant flows deviate from a smooth camera model
/// (translation + uniform zoom/forward-flight + 2D roll rotation).
///
/// For any rigid pan + tilt + forward FPV expansion + roll:
/// - `TL + BR == TR + BL` (exact affine parallelogram identity!).
///
/// Deviation from that identity indicates non-rigid chaos / jello / crash tumble.
#[allow(clippy::cast_precision_loss)]
fn quadrant_incoherence(f: &QuadFlow, gw: usize) -> f32 {
    // f = [TL, TR, BL, BR]
    let err_x = (f[0].0 + f[3].0) - (f[1].0 + f[2].0);
    let err_y = (f[0].1 + f[3].1) - (f[1].1 + f[2].1);
    let err = err_x.hypot(err_y);
    (err / (gw as f32 * 0.14)).clamp(0.0, 1.0)
}

/// Aggregates sampled frames into a v2 [`ClipAnalysis`] with granular per-segment metrics,
/// true hard scene-cut detection, crash/impact detection, and stage-2 proposals.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn build_clip_analysis(duration_s: f64, samples: &[FrameSample]) -> ClipAnalysis {
    if samples.is_empty() {
        return ClipAnalysis {
            analyzer: CLIP_QUALITY_ANALYZER.to_owned(),
            version: CLIP_QUALITY_VERSION,
            duration_s,
            overall_score: 0.0,
            rating: QualityBand::Poor,
            summary: "No video frames decoded".to_owned(),
            best_window: None,
            flags: vec!["unreadable".to_owned()],
            scene_cuts: Vec::new(),
            impact_times: Vec::new(),
            mean_sharpness: 0.0,
            mean_exposure: 0.0,
            mean_stability: 0.0,
            mean_motion: 0.0,
            max_motion: 0.0,
            mean_shake: 0.0,
            max_shake: 0.0,
            mean_luma: 0.0,
            mean_shadow_clip: 0.0,
            mean_highlight_clip: 0.0,
            mean_artifacts: None,
            max_artifacts: None,
            mean_analog_artifacts: None,
            mean_digital_artifacts: None,
            segments: Vec::new(),
            proposals: Vec::new(),
        };
    }

    // Identify true hard scene cuts FIRST:
    // A true hard cut is an isolated single-frame jump in BOTH pixel MAD and histogram distance,
    // surrounded by relatively calmer frames (NOT sustained crash/tumble chaos!).
    let mut is_cut = vec![false; samples.len()];
    for i in 1..samples.len() {
        let s = &samples[i];
        if !s.contiguous {
            continue;
        }
        let abrupt_jump = s.raw_mad > 42.0 && s.hist_diff > 0.45;
        let prev_calm = i <= 1 || samples[i - 1].raw_mad < 24.0;
        let next_calm = i + 1 >= samples.len() || samples[i + 1].raw_mad < 24.0;
        if abrupt_jump && prev_calm && next_calm {
            is_cut[i] = true;
        }
    }

    // Partition samples into contiguous spans first so sparse seek bursts NEVER get aggregated
    // across uncovered timeline gaps or assigned fabricated intervals.
    let mut runs: Vec<(usize, usize, u32)> = Vec::new();
    let mut run_start = 0usize;
    let mut span_idx = 0u32;
    for (i, sample) in samples.iter().enumerate().skip(1) {
        if !sample.contiguous {
            runs.push((run_start, i, span_idx));
            run_start = i;
            span_idx += 1;
        }
    }
    runs.push((run_start, samples.len(), span_idx));

    let is_multi_span = runs.len() > 1;
    let mut chunks: Vec<(usize, usize, u32, f64, f64)> = Vec::new();
    if is_multi_span {
        for (r_lo, r_hi, sp) in runs {
            let slice = &samples[r_lo..r_hi];
            let s0 = slice[0].time_s.clamp(0.0, duration_s);
            let last = slice[slice.len() - 1];
            let s1 = (last.time_s + last.dt_s.max(0.15)).clamp(s0 + 0.05, duration_s);
            chunks.push((r_lo, r_hi, sp, s0, s1));
        }
    } else {
        let seg_count = samples.len().clamp(1, MAX_SEGMENTS);
        for i in 0..seg_count {
            let lo = i * samples.len() / seg_count;
            let hi = ((i + 1) * samples.len() / seg_count).max(lo + 1);
            #[allow(clippy::cast_precision_loss)]
            let start_s = (i as f64 / seg_count as f64) * duration_s;
            #[allow(clippy::cast_precision_loss)]
            let end_s = ((i + 1) as f64 / seg_count as f64) * duration_s;
            chunks.push((lo, hi, 0, start_s, end_s));
        }
    }

    let mut segments = Vec::with_capacity(chunks.len());
    let mut scene_cuts = Vec::new();
    let mut impact_times = Vec::new();

    for (lo, hi, coverage_span, start_s, end_s) in chunks {
        let slice = &samples[lo..hi];
        #[allow(clippy::cast_precision_loss)]
        let len_f = slice.len() as f32;

        let sharpness = slice.iter().map(|s| s.sharpness).sum::<f32>() / len_f;
        let exposure = slice.iter().map(|s| s.exposure).sum::<f32>() / len_f;
        let mean_luma = slice.iter().map(|s| s.mean_luma).sum::<f32>() / len_f;
        let shadow_clip = slice.iter().map(|s| s.shadow_clip).sum::<f32>() / len_f;
        let highlight_clip = slice.iter().map(|s| s.highlight_clip).sum::<f32>() / len_f;
        let contrast = slice.iter().map(|s| s.contrast).sum::<f32>() / len_f;

        let mut scene_cut = false;
        let mut impact = false;
        let mut motion_sum = 0.0_f32;
        let mut shake_sum = 0.0_f32;
        let mut shake_peak = 0.0_f32;
        let mut jerk_peak = 0.0_f32;
        let mut motion_n = 0u32;

        for (offset, s) in slice.iter().enumerate() {
            let gidx = lo + offset;
            if is_cut[gidx] {
                if !scene_cut {
                    scene_cut = true;
                    scene_cuts.push((s.time_s * 10.0).round() / 10.0);
                }
                continue;
            }
            if s.contiguous {
                motion_sum += s.motion_speed;
                shake_sum += s.shake;
                shake_peak = shake_peak.max(s.shake);
                jerk_peak = jerk_peak.max(s.flow_jerk);
                motion_n += 1;

                // Impact / crash spike: violent shake + jerk or extreme unaligned residual.
                if !impact
                    && ((s.shake >= 0.58 && (s.flow_jerk >= 0.45 || s.residual >= 0.55))
                        || s.shake >= 0.72)
                {
                    impact = true;
                    impact_times.push((s.time_s * 10.0).round() / 10.0);
                }
            }
        }

        #[allow(clippy::cast_precision_loss)]
        let motion = if motion_n > 0 {
            (motion_sum / motion_n as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        // Blend mean & peak shake so a sudden crash impact in part of a window is never washed out!
        #[allow(clippy::cast_precision_loss)]
        let shake = if motion_n > 0 {
            let mean_s = shake_sum / motion_n as f32;
            (0.45 * mean_s + 0.55 * shake_peak).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let stability = (1.0 - shake).clamp(0.0, 1.0);

        // Technical cleanliness score (focus + exposure + low shake; penalizes impacts).
        let impact_pen = if impact { 0.35 } else { 0.0 };
        let quality =
            (0.40 * sharpness + 0.30 * exposure + 0.30 * stability - impact_pen).clamp(0.0, 1.0);
        let rating = QualityBand::from_score(quality);

        let mut flags = Vec::new();
        if sharpness >= 0.60 {
            flags.push("sharp".to_owned());
        } else if sharpness < 0.32 {
            flags.push("soft-focus".to_owned());
        }
        if mean_luma < 0.16 || shadow_clip > 0.45 {
            flags.push("dark".to_owned());
        } else if mean_luma > 0.84 || highlight_clip > 0.35 {
            flags.push("overexposed".to_owned());
        }
        if impact {
            flags.push("impact".to_owned());
        } else if shake >= 0.42 {
            flags.push("shaky".to_owned());
        } else if motion >= 0.14 && shake <= 0.28 {
            flags.push("smooth-motion".to_owned());
        } else if motion < 0.06 && shake < 0.12 {
            flags.push("static".to_owned());
        }
        if motion >= 0.55 {
            flags.push("fast-motion".to_owned());
        }
        if scene_cut {
            flags.push("scene-cut".to_owned());
        }

        segments.push(SegmentObservation {
            start_s,
            end_s,
            quality,
            rating,
            sharpness,
            exposure,
            stability,
            motion,
            shake,
            jerk: jerk_peak,
            artifacts: None,
            analog_artifacts: None,
            digital_artifacts: None,
            artifact_detail: None,
            confidence: None,
            valid_fraction: None,
            mean_luma,
            shadow_clip,
            highlight_clip,
            contrast,
            scene_cut,
            impact,
            coverage_span,
            flags,
        });
    }

    #[allow(clippy::cast_precision_loss)]
    let n_seg = segments.len() as f32;
    let overall_score = (segments.iter().map(|s| s.quality).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let mean_sharpness =
        (segments.iter().map(|s| s.sharpness).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let mean_exposure = (segments.iter().map(|s| s.exposure).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let mean_stability =
        (segments.iter().map(|s| s.stability).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let mean_motion = (segments.iter().map(|s| s.motion).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let max_motion = segments.iter().map(|s| s.motion).fold(0.0_f32, f32::max);
    let mean_shake = (segments.iter().map(|s| s.shake).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let max_shake = segments.iter().map(|s| s.shake).fold(0.0_f32, f32::max);
    let mean_luma = (segments.iter().map(|s| s.mean_luma).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let mean_shadow_clip =
        (segments.iter().map(|s| s.shadow_clip).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let mean_highlight_clip =
        (segments.iter().map(|s| s.highlight_clip).sum::<f32>() / n_seg).clamp(0.0, 1.0);
    let rating = QualityBand::from_score(overall_score);

    // Prefer a clean contiguous span without impacts (preferring smooth motion when present).
    let best_window = find_best_window(&segments);

    let mut flags = Vec::new();
    if mean_sharpness >= 0.58 {
        flags.push("sharp".to_owned());
    } else if mean_sharpness < 0.34 {
        flags.push("soft-focus".to_owned());
    }
    if !impact_times.is_empty() {
        flags.push(format!("{} impact(s)", impact_times.len()));
    }
    if max_shake >= 0.45 && impact_times.is_empty() {
        flags.push("shaky".to_owned());
    } else if mean_motion >= 0.14 && mean_shake <= 0.26 {
        flags.push("smooth-motion".to_owned());
    } else if mean_motion < 0.07 && mean_shake < 0.14 {
        flags.push("static".to_owned());
    }
    if mean_shadow_clip > 0.35 {
        flags.push("dark".to_owned());
    }
    if mean_highlight_clip > 0.30 {
        flags.push("overexposed".to_owned());
    }
    if !scene_cuts.is_empty() {
        flags.push(format!("{} cut(s)", scene_cuts.len()));
    }

    let summary = build_summary(
        mean_sharpness,
        mean_exposure,
        mean_motion,
        max_shake,
        &impact_times,
        &flags,
    );

    let mut proposals = Vec::new();
    if let Some(best) = best_window
        && best.score >= 0.55
    {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let best_pct = (best.score * 100.0).round() as u32;
        proposals.push(Proposal {
            kind: "best-take-window".to_owned(),
            scope: "clip".to_owned(),
            value: serde_json::json!({
                "start_s": (best.start_s * 10.0).round() / 10.0,
                "end_s": (best.end_s * 10.0).round() / 10.0,
                "score": best.score,
            }),
            confidence: best.score,
            reason: format!("Cleanest contiguous span ({best_pct}%)"),
            analyzer: CLIP_QUALITY_ANALYZER.to_owned(),
            version: CLIP_QUALITY_VERSION,
            policy: ApplyPolicy::Suggest,
        });
    }
    for &t in impact_times.iter().take(5) {
        proposals.push(Proposal {
            kind: "impact-marker".to_owned(),
            scope: "clip".to_owned(),
            value: serde_json::json!({ "time_s": t }),
            confidence: max_shake,
            reason: format!("High-shake / impact spike at {t:.1}s"),
            analyzer: CLIP_QUALITY_ANALYZER.to_owned(),
            version: CLIP_QUALITY_VERSION,
            policy: ApplyPolicy::Suggest,
        });
    }

    ClipAnalysis {
        analyzer: CLIP_QUALITY_ANALYZER.to_owned(),
        version: CLIP_QUALITY_VERSION,
        duration_s,
        overall_score,
        rating,
        summary,
        best_window,
        flags,
        scene_cuts,
        impact_times,
        mean_sharpness,
        mean_exposure,
        mean_stability,
        mean_motion,
        max_motion,
        mean_shake,
        max_shake,
        mean_luma,
        mean_shadow_clip,
        mean_highlight_clip,
        mean_artifacts: None,
        max_artifacts: None,
        mean_analog_artifacts: None,
        mean_digital_artifacts: None,
        segments,
        proposals,
    }
}

/// Finds the strongest clean contiguous span (using `CinematicSmooth` if the clip has active
/// smooth motion, falling back to `TechnicalClean`, then highest single non-impact segment).
fn find_best_window(segments: &[SegmentObservation]) -> Option<TimeWindow> {
    if segments.is_empty() {
        return None;
    }
    let dummy = ClipAnalysis {
        analyzer: String::new(),
        version: CLIP_QUALITY_VERSION,
        duration_s: segments.last().map_or(0.0, |s| s.end_s),
        overall_score: 0.0,
        rating: QualityBand::Fair,
        summary: String::new(),
        best_window: None,
        flags: Vec::new(),
        scene_cuts: Vec::new(),
        impact_times: Vec::new(),
        mean_sharpness: 0.0,
        mean_exposure: 0.0,
        mean_stability: 0.0,
        mean_motion: 0.0,
        max_motion: 0.0,
        mean_shake: 0.0,
        max_shake: 0.0,
        mean_luma: 0.0,
        mean_shadow_clip: 0.0,
        mean_highlight_clip: 0.0,
        mean_artifacts: None,
        max_artifacts: None,
        mean_analog_artifacts: None,
        mean_digital_artifacts: None,
        segments: segments.to_vec(),
        proposals: Vec::new(),
    };

    for lens in [SelectLens::CinematicSmooth, SelectLens::TechnicalClean] {
        let mut f = lens.filter();
        f.min_duration_s = 0.0;
        let moments = f.extract_moments(&dummy);
        if let Some(best) = moments.into_iter().max_by(|a, b| {
            let ra = (a.end_s - a.start_s) * f64::from(a.mean_focus + a.mean_exposure);
            let rb = (b.end_s - b.start_s) * f64::from(b.mean_focus + b.mean_exposure);
            ra.total_cmp(&rb)
        }) {
            let score = ((best.mean_focus + best.mean_exposure + (1.0 - best.max_shake)) / 3.0)
                .clamp(0.0, 1.0);
            return Some(TimeWindow {
                start_s: best.start_s,
                end_s: best.end_s,
                score,
            });
        }
    }

    segments
        .iter()
        .filter(|s| !s.impact)
        .max_by(|a, b| a.quality.total_cmp(&b.quality))
        .or_else(|| {
            segments
                .iter()
                .max_by(|a, b| a.quality.total_cmp(&b.quality))
        })
        .map(|s| TimeWindow {
            start_s: s.start_s,
            end_s: s.end_s,
            score: s.quality,
        })
}

fn build_summary(
    focus: f32,
    exposure: f32,
    motion: f32,
    max_shake: f32,
    impacts: &[f64],
    flags: &[String],
) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pct = |v: f32| (v.clamp(0.0, 1.0) * 100.0).round() as u32;
    let motion_tag = if !impacts.is_empty() {
        format!("{} impact(s)", impacts.len())
    } else if max_shake >= 0.45 {
        format!("shaky (peak {}%)", pct(max_shake))
    } else if motion >= 0.14 {
        format!("smooth motion {}%", pct(motion))
    } else {
        "static".to_owned()
    };
    let extra: Vec<&str> = flags
        .iter()
        .filter(|f| *f == "dark" || *f == "overexposed" || *f == "soft-focus")
        .map(String::as_str)
        .collect();
    if extra.is_empty() {
        format!(
            "Focus {}% · Exp {}% · {motion_tag}",
            pct(focus),
            pct(exposure)
        )
    } else {
        format!(
            "Focus {}% · Exp {}% · {motion_tag} · {}",
            pct(focus),
            pct(exposure),
            extra.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Generates a rich multi-frequency textured scene shifted by `(shift_x, shift_y)` pixels.
    fn shifted_scene(w: usize, h: usize, shift_x: isize, shift_y: isize) -> Vec<u8> {
        let mut v = vec![128u8; w * h];
        for y in 0..h {
            #[allow(clippy::cast_possible_wrap)]
            let sy = y as isize - shift_y;
            for x in 0..w {
                #[allow(clippy::cast_possible_wrap)]
                let sx = x as isize - shift_x;
                // Deterministic textured hills + crisp stripes (non-periodic within search range).
                let bx = sx.div_euclid(11);
                let by = sy.div_euclid(9);
                let hash = ((bx.wrapping_mul(37) ^ by.wrapping_mul(91)).wrapping_add(bx * by))
                    .rem_euclid(5);
                let edge = if sx.rem_euclid(11) == 0 || sy.rem_euclid(9) == 0 {
                    45
                } else {
                    0
                };
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                let val = (60 + hash * 30 + edge).clamp(25, 230) as u8;
                v[y * w + x] = val;
            }
        }
        v
    }

    /// Generates chaotic crash noise / smeared tumble frame.
    fn crash_frame(w: usize, h: usize, seed: u64) -> Vec<u8> {
        let mut s = seed ^ 0x9E37_79B9_7F4A_7C15;
        let mut v = Vec::with_capacity(w * h);
        for _ in 0..(w * h) {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            v.push((s & 0xff) as u8);
        }
        v
    }

    #[test]
    fn fpv_flight_vs_crash_vs_dead_in_grass_separates_cleanly() {
        let (w, h) = (160, 90);
        let mut tracker = FlowTracker::new(w, h);
        let mut samples = Vec::new();

        // 0..3.0s (18 frames @ 6 fps): smooth steady camera pan (+4 px/frame) -> smooth cinematic flight
        for i in 0..18i32 {
            let frame = shifted_scene(w, h, (i * 4) as isize, i as isize);
            samples.push(tracker.push_frame(&frame, f64::from(i) / 6.0, true));
        }
        // 3.0..4.5s (9 frames @ 6 fps): violent FPV crash & tumble!
        for i in 18..27u32 {
            let frame = crash_frame(w, h, (u64::from(i) + 1) * 7919);
            samples.push(tracker.push_frame(&frame, f64::from(i) / 6.0, true));
        }
        // 4.5..7.5s (18 frames @ 6 fps): drone sitting motionless in sharp grass!
        let grass = shifted_scene(w, h, 3, -7);
        for i in 27..45i32 {
            samples.push(tracker.push_frame(&grass, f64::from(i) / 6.0, true));
        }

        let res = build_clip_analysis(7.5, &samples);

        // Must detect the crash as impact(s), NOT as a clean steady segment!
        assert!(
            !res.impact_times.is_empty(),
            "expected crash impact detection, got {:?}",
            res.segments
        );
        assert!(
            res.impact_times.iter().all(|&t| (2.5..=5.0).contains(&t)),
            "impacts should be during crash window: {:?}",
            res.impact_times
        );

        // Smooth flight segments (around 1..2.5s) must have real motion AND low shake!
        let flight_segs: Vec<&SegmentObservation> = res
            .segments
            .iter()
            .filter(|s| s.start_s >= 0.5 && s.end_s <= 2.8)
            .collect();
        #[allow(clippy::cast_precision_loss)]
        let flight_len = flight_segs.len() as f32;
        let mean_flight_motion = flight_segs.iter().map(|s| s.motion).sum::<f32>() / flight_len;
        let mean_flight_shake = flight_segs.iter().map(|s| s.shake).sum::<f32>() / flight_len;
        assert!(
            mean_flight_motion >= 0.15,
            "smooth flight motion too low: {mean_flight_motion}"
        );
        assert!(
            mean_flight_shake <= 0.30,
            "smooth flight misclassified as shaky: {mean_flight_shake}"
        );

        // Cinematic Smooth lens must select the smooth flight and REJECT both crash & dead grass!
        let cin = SelectLens::CinematicSmooth.filter().extract_moments(&res);
        assert!(!cin.is_empty(), "expected cinematic smooth flight match");
        assert!(
            cin.iter().all(|m| m.end_s <= 3.3),
            "cinematic lens leaked into crash or dead grass: {cin:?}"
        );

        // Crash / Shaky lens must jump straight to the crash window (3.0..4.8s)!
        let crash = SelectLens::CrashAndShake.filter().extract_moments(&res);
        assert!(!crash.is_empty(), "expected crash lens match");
        assert!(
            crash
                .iter()
                .any(|m| m.start_s >= 2.5 && m.end_s <= 5.2 && m.has_impact),
            "crash lens did not isolate the crash: {crash:?}"
        );

        // Static / Locked lens must pick ONLY the motionless post-crash tail!
        let stat = SelectLens::StaticClean.filter().extract_moments(&res);
        assert!(!stat.is_empty(), "expected static tail match");
        assert!(
            stat.iter().all(|m| m.start_s >= 4.2),
            "static lens matched moving flight: {stat:?}"
        );

        // Best window must be during the smooth flight, NEVER the crash!
        let best = res.best_window.expect("expected best window");
        assert!(
            best.end_s <= 3.3,
            "best window should be the smooth flight, not the crash or dead grass: {best:?}"
        );
    }

    #[test]
    fn sharp_steady_beats_dark_blurry_and_detects_scene_cut() {
        let (w, h) = (160, 90);
        let dark_blur = vec![8u8; w * h];
        let crisp = shifted_scene(w, h, 0, 0);

        let mut tracker = FlowTracker::new(w, h);
        let mut samples = Vec::new();
        for i in 0..18i32 {
            let frame = if (6..14).contains(&i) {
                &crisp
            } else {
                &dark_blur
            };
            samples.push(tracker.push_frame(frame, f64::from(i) / 6.0, true));
        }

        let res = build_clip_analysis(3.0, &samples);
        assert_eq!(res.segments[0].rating, QualityBand::Poor);
        assert_eq!(res.segments[9].rating, QualityBand::Good);
        assert!(res.segments[9].sharpness > 0.65);
        assert!(!res.scene_cuts.is_empty(), "expected hard scene cut");
    }
}
