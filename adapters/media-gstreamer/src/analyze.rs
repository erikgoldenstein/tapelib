//! Artifact-decoupled visual clip analyzer (`docs/content-analysis.md`, `clip-quality` v3).
//!
//! Decodes native-resolution frames (`I420` preferred, falling back to `GRAY8`) with temporal
//! rate selection (`videorate drop-only=true`) BEFORE color conversion so discarded frames pay
//! zero conversion cost, then runs:
//!
//! 1. **Orthogonal Image Artifacts (`artifacts`, `analog_artifacts`, `digital_artifacts`)**:
//!    - Analog family: RF snow/broadband noise, isolated impulse noise, horizontal line tearing,
//!      native interlacing combing, rolling static bands, full signal loss, and I420 chroma
//!      noise / relative color dropout.
//!    - Digital family: split-patch cross-validated native-resolution blockiness (`B ∈ {8, 16}`),
//!      macroblock collapse, ringing overshoot, and shallow-gradient banding.
//! 2. **Decoupled Scene Measurements with Per-Axis Confidence**:
//!    - **Structural Focus (`sharpness`)**: multiscale noise-compensated Sobel gradient ratio
//!      (`s1=0.85`, `s2=1.65`) excluding corrupted rows, impulses, and persistent screen-space OSD.
//!    - **Robust Exposure (`exposure`)**: negotiated limited/full range normalization with 4×4
//!      block-mean `P90 - P10` contrast (4× noise suppression) and impulse-rejected clipping.
//!    - **Robust Motion & Shake (`motion`, `shake`, `jerk`, `impact`)**: 8×5 patch block flow
//!      with zero-tie preference, uniqueness, forward-backward consistency, 4-DOF similarity
//!      RANSAC (pan + tilt + forward FPV zoom + roll), and local smooth trajectory regression.
//!      RF snow bursts emit `signal-loss` / high `analog_artifacts` with low scene confidence —
//!      never fabricated crashes!
//! 3. **Single-Source-of-Truth Projection**: delegates composite quality, flags, best window, and
//!    summaries directly to `tapelib_analysis::quality::projection::finalize_clip_analysis`.

use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use tapelib_analysis::observation::{CoverageInfo, CoverageMode, CoverageSpan};
use tapelib_analysis::quality::projection::{
    clip_analysis_to_observations, finalize_clip_analysis,
};
use tapelib_core::analysis::{
    ArtifactBreakdown, CLIP_QUALITY_VERSION, ClipAnalysis, ClipAnalysisSummary, QualityBand,
    SegmentConfidence, SegmentObservation,
};

use crate::analyze_dsp::{
    NativeFrame, SimilarityModel, analyze_artifacts, estimate_similarity_flow,
    measure_robust_exposure, measure_structural_focus, percentile_sorted, ramp,
};
use crate::{ct, discover};

/// Analysis working width for luma focus, exposure, and impulse cleaning.
const SAMPLE_WIDTH: u32 = 320;
/// Maximum sampled frames per clip (6 fps × 60 s = 360 frames).
const MAX_SAMPLES: usize = 360;
/// Number of timeline segments emitted in the full analysis document.
const MAX_SEGMENTS: usize = 64;
/// Number of trajectory history points kept for local smooth-velocity regression (~0.65s at 6 fps).
const TRAJ_HISTORY_MAX: usize = 4;

/// Per-frame measurements extracted from one native frame + temporal trajectory vs previous.
#[derive(Debug, Clone)]
pub struct FrameSample {
    pub time_s: f64,
    pub dt_s: f64,
    pub sharpness: f32,
    pub exposure: f32,
    pub mean_luma: f32,
    pub shadow_clip: f32,
    pub highlight_clip: f32,
    pub contrast: f32,
    pub artifacts: f32,
    pub analog_artifacts: f32,
    pub digital_artifacts: f32,
    pub artifact_detail: ArtifactBreakdown,
    pub confidence: SegmentConfidence,
    pub valid_fraction: f32,
    pub hist_diff: f32,
    pub motion_speed: f32,
    /// Decomposed camera translation + roll velocity (frame-widths/sec; roll scaled to edge speed)
    /// used by the non-causal oscillatory shake detector so monotonic slow zooms never trigger shake.
    pub vel_tx: f32,
    pub vel_ty: f32,
    pub vel_rot: f32,
    pub vel_zoom: f32,
    /// Exact frame-to-frame logarithmic scale step `ln(sqrt((1+a)^2 + b^2))` for zoom trajectory.
    pub d_ln_zoom: f32,
    /// RANSAC rigid background support and radial observability metrics for this frame.
    pub inlier_frac: f32,
    pub inlier_count: usize,
    pub inlier_res_px: f32,
    pub radial_spread: f32,
    pub rigid_res_gain: f32,
    pub parallax_score: f32,
    pub flow_jerk: f32,
    pub shake: f32,
    pub impact_evidence: f32,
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

/// Runs v3 artifact-decoupled clip analysis on `src`, writes generic `observations.jsonl`
/// (`quality.segment@3`, `quality.impact@1`, `scene.cut@1`) to `out_jsonl`, and returns
/// accurate coverage & summary metadata.
pub fn analyze_clip_jsonl(src: &Path, out_jsonl: &Path) -> Result<AnalyzeJsonlMeta> {
    let info = discover(src)?;
    let dur = info.duration_s.max(0.1);
    let (aw, ah) = analysis_dims(info.width, info.height);

    let is_sparse = dur > 180.0;
    let (samples, lens_signal) = if is_sparse {
        sample_paired_bursts(src, aw, ah, dur)?
    } else {
        sample_sequential(src, aw, ah, dur)?
    };
    let sampled_frames = samples.len() as u64;
    let analysis = build_clip_analysis(dur, &samples);
    let mut observations = clip_analysis_to_observations(&analysis);
    if let Some(sig) = lens_signal {
        observations.push(tapelib_analysis::observation::ObservationEnvelope {
            kind: tapelib_analysis::lens::LENS_FOCAL_EQUIV_SCHEMA.0.to_owned(),
            schema: tapelib_analysis::lens::LENS_FOCAL_EQUIV_SCHEMA.1,
            start_us: None,
            end_us: None,
            confidence: Some(f64::from(sig.confidence)),
            payload: serde_json::to_value(&sig)?,
        });
    }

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

/// Runs v3 artifact-decoupled clip analysis on `src`, writes the full [`ClipAnalysis`] JSON to
/// `out_json`, and returns it.
pub fn analyze_clip(src: &Path, out_json: &Path) -> Result<ClipAnalysis> {
    let info = discover(src)?;
    let dur = info.duration_s.max(0.1);
    let (aw, ah) = analysis_dims(info.width, info.height);

    let (samples, _lens) = if dur <= 180.0 {
        sample_sequential(src, aw, ah, dur)?
    } else {
        sample_paired_bursts(src, aw, ah, dur)?
    };

    let analysis = build_clip_analysis(dur, &samples);
    let json = serde_json::to_vec(&analysis)?;
    std::fs::write(out_json, json)?;
    Ok(analysis)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn analysis_dims(src_w: u32, src_h: u32) -> (usize, usize) {
    let tw = (SAMPLE_WIDTH.min(src_w.max(32)) & !1).max(32);
    let th = ((f64::from(tw) * f64::from(src_h.max(24)) / f64::from(src_w.max(1))).round() as u32)
        .max(24)
        & !1;
    (tw as usize, th as usize)
}

fn sample_sequential(
    src: &Path,
    aw: usize,
    ah: usize,
    dur: f64,
) -> Result<(
    Vec<FrameSample>,
    Option<tapelib_analysis::lens::VisualLensSignal>,
)> {
    let (fps_n, fps_d) = if dur <= 60.0 {
        (6, 1)
    } else if dur <= 120.0 {
        (3, 1)
    } else {
        (2, 1)
    };
    // Place `videorate drop-only=true` BEFORE `videoconvert` so discarded frames never incur
    // color-space conversion, and preserve native resolution `I420` for blockiness & combing!
    let desc = format!(
        "filesrc name=src ! decodebin ! videorate drop-only=true ! \
         video/x-raw,framerate={fps_n}/{fps_d} ! videoconvert ! \
         video/x-raw,format=I420 ! appsink name=sink sync=false max-buffers=4"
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
    let mut tracker = FlowTracker::new(aw, ah);
    let mut samples = Vec::new();
    let step_s = f64::from(fps_d) / f64::from(fps_n);

    while samples.len() < MAX_SAMPLES {
        let Some(sample) = sink.try_pull_sample(ct(Duration::from_secs(15))) else {
            break;
        };
        let Some(buf) = sample.buffer() else {
            continue;
        };
        let Some(caps) = sample.caps() else {
            continue;
        };
        let Ok(map) = buf.map_readable() else {
            continue;
        };
        let Some(frame) = decode_sample_frame(&map, caps) else {
            continue;
        };
        #[allow(clippy::cast_precision_loss)]
        let time_s = buf
            .pts()
            .map_or(samples.len() as f64 * step_s, |t| t.nseconds() as f64 / 1e9);
        samples.push(tracker.push_native_frame(&frame, time_s, true));
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok((samples, tracker.finish_lens_signal()))
}

/// For long clips (>3 min), seeks to 45 evenly spaced timestamps and decodes a 5-frame burst
/// (~6 fps, ~0.83s per burst) so smooth-trajectory shake regression has real multi-frame support!
fn sample_paired_bursts(
    src: &Path,
    aw: usize,
    ah: usize,
    dur: f64,
) -> Result<(
    Vec<FrameSample>,
    Option<tapelib_analysis::lens::VisualLensSignal>,
)> {
    let desc = "filesrc name=src ! decodebin ! videorate drop-only=true ! \
                video/x-raw,framerate=6/1 ! videoconvert ! \
                video/x-raw,format=I420 ! appsink name=sink sync=false max-buffers=4";
    let pipeline = gst::parse::launch(desc)?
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

    let bursts = 45usize;
    let frames_per_burst = 5u32;
    #[allow(clippy::cast_precision_loss)]
    let step_s = dur / bursts as f64;
    let mut tracker = FlowTracker::new(aw, ah);
    let mut samples = Vec::with_capacity(bursts * frames_per_burst as usize);

    for b in 0..bursts {
        #[allow(clippy::cast_precision_loss)]
        let t = (b as f64 * step_s).min((dur - 0.85).max(0.0));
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
        for k in 0..frames_per_burst {
            let Some(sample) = sink.try_pull_sample(ct(Duration::from_secs(15))) else {
                break;
            };
            let Some(buf) = sample.buffer() else {
                continue;
            };
            let Some(caps) = sample.caps() else {
                continue;
            };
            let Ok(map) = buf.map_readable() else {
                continue;
            };
            let Some(frame) = decode_sample_frame(&map, caps) else {
                continue;
            };
            #[allow(clippy::cast_precision_loss)]
            let ts = buf
                .pts()
                .map_or(t + f64::from(k) / 6.0, |p| p.nseconds() as f64 / 1e9);
            samples.push(tracker.push_native_frame(&frame, ts, k > 0));
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok((samples, tracker.finish_lens_signal()))
}

/// Parses negotiated `I420` / `GRAY8` buffer layout and limited-vs-full color range from GStreamer caps.
#[allow(clippy::many_single_char_names)]
fn decode_sample_frame<'a>(raw: &'a [u8], caps: &gst::CapsRef) -> Option<NativeFrame<'a>> {
    let st = caps.structure(0)?;
    let w = usize::try_from(st.get::<i32>("width").ok()?).ok()?;
    let h = usize::try_from(st.get::<i32>("height").ok()?).ok()?;
    if w < 8 || h < 8 {
        return None;
    }
    let fmt = st.get::<&str>("format").unwrap_or("I420");
    // Negotiated GStreamer colorimetry: `"bt601"`, `"bt709"`, `"smpte240m"`, or `"2:..."` -> limited (16..235);
    // `"1:..."` or `"bt601-full"` / `"jpeg"` -> full (0..255).
    let limited_range = st
        .get::<&str>("colorimetry")
        .is_ok_and(|c| !c.starts_with("1:") && !c.contains("full") && !c.contains("jpeg"));

    if fmt == "I420" {
        let uv_w = w.div_ceil(2);
        let uv_h = h.div_ceil(2);
        // Standard GStreamer 4-byte-aligned I420 layout (with fallback to tightly packed).
        let y_stride_aligned = (w + 3) & !3;
        let uv_stride_aligned = (uv_w + 3) & !3;
        let y_h_aligned = (h + 1) & !1;
        let y_size_aligned = y_stride_aligned * y_h_aligned;
        let uv_size_aligned = uv_stride_aligned * uv_h;

        if raw.len() >= y_size_aligned + 2 * uv_size_aligned {
            let y = &raw[..y_size_aligned];
            let u = &raw[y_size_aligned..y_size_aligned + uv_size_aligned];
            let v = &raw[y_size_aligned + uv_size_aligned..y_size_aligned + 2 * uv_size_aligned];
            return Some(NativeFrame {
                y,
                y_stride: y_stride_aligned,
                w,
                h,
                u: Some(u),
                v: Some(v),
                uv_stride: uv_stride_aligned,
                uv_w,
                uv_h,
                limited_range,
            });
        }
        let y_size_packed = w * h;
        let uv_size_packed = uv_w * uv_h;
        if raw.len() >= y_size_packed + 2 * uv_size_packed {
            return Some(NativeFrame {
                y: &raw[..y_size_packed],
                y_stride: w,
                w,
                h,
                u: Some(&raw[y_size_packed..y_size_packed + uv_size_packed]),
                v: Some(&raw[y_size_packed + uv_size_packed..y_size_packed + 2 * uv_size_packed]),
                uv_stride: uv_w,
                uv_w,
                uv_h,
                limited_range,
            });
        }
    }

    // Fallback: grayscale plane
    let y_stride = (raw.len() / h).max(w);
    if raw.len() >= (h - 1) * y_stride + w {
        return Some(NativeFrame {
            y: raw,
            y_stride,
            w,
            h,
            u: None,
            v: None,
            uv_stride: 0,
            uv_w: 0,
            uv_h: 0,
            limited_range,
        });
    }
    None
}

// ── Stateful Tracker: OSD Mask + Patch Flow + Trajectory Regression ──────────────────────────

#[derive(Debug, Clone, Copy)]
struct TrajPoint {
    time_s: f64,
    /// Normalized velocities (frame-widths/sec) at 5 stable reference points (center + 4 mid-quads).
    vel: [(f32, f32); 5],
}

/// Stateful per-frame analyzer maintaining cleaned flow grid, persistent screen-space OSD mask,
/// rolling chroma baseline, and local smooth velocity trajectory for artifact-decoupled motion,
/// shake, and impact estimation.
#[derive(Debug)]
pub struct FlowTracker {
    aw: usize,
    ah: usize,
    /// Flow grid dimensions (~112×64).
    gw: usize,
    gh: usize,
    prev_grid: Option<Vec<u8>>,
    prev_corrupt_grid: Vec<bool>,
    prev_hist: Option<[f32; 16]>,
    prev_clean_y: Option<Vec<u8>>,
    prev_time_s: Option<f64>,
    prev_signal_loss: f32,
    /// Per-pixel persistence score for detecting static FPV OSD overlays during moving flight.
    osd_accum: Vec<u8>,
    osd_mask: Vec<bool>,
    /// Rolling reliable chroma magnitude baseline for color-dropout detection.
    chroma_baseline: Option<f32>,
    /// Short sliding window of reliable camera velocity vectors for smooth-trajectory shake.
    traj: VecDeque<TrajPoint>,
    /// Modular visual lens focal-length estimator reusing decoded luma & patch flow.
    lens: crate::lens::LensVisualAccumulator,
}

impl FlowTracker {
    #[must_use]
    pub fn new(aw: usize, ah: usize) -> Self {
        let factor = (aw / 112).max(1);
        let gw = (aw / factor).max(32);
        let gh = (ah / factor).max(24);
        Self {
            aw,
            ah,
            gw,
            gh,
            prev_grid: None,
            prev_corrupt_grid: vec![false; gh],
            prev_hist: None,
            prev_clean_y: None,
            prev_time_s: None,
            prev_signal_loss: 0.0,
            osd_accum: vec![0; aw * ah],
            osd_mask: vec![false; aw * ah],
            chroma_baseline: None,
            traj: VecDeque::with_capacity(TRAJ_HISTORY_MAX),
            lens: crate::lens::LensVisualAccumulator::default(),
        }
    }

    /// Returns the accumulated visual FF-equivalent lens estimate across all observed frames.
    #[must_use]
    pub fn finish_lens_signal(&self) -> Option<tapelib_analysis::lens::VisualLensSignal> {
        self.lens.finish()
    }

    pub fn reset_continuity(&mut self) {
        self.prev_grid = None;
        self.prev_hist = None;
        self.prev_clean_y = None;
        self.prev_time_s = None;
        self.traj.clear();
    }

    /// Convenience entrypoint for unit tests supplying an already-tight grayscale buffer.
    pub fn push_frame(&mut self, gray: &[u8], time_s: f64, allow_continuity: bool) -> FrameSample {
        let nf = NativeFrame::from_gray(gray, self.aw, self.ah);
        self.push_native_frame(&nf, time_s, allow_continuity)
    }

    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::too_many_lines,
        clippy::similar_names
    )]
    pub fn push_native_frame(
        &mut self,
        frame: &NativeFrame<'_>,
        time_s: f64,
        allow_continuity: bool,
    ) -> FrameSample {
        // Stage A: Native-resolution artifact analysis + cleaned analysis-sized luma + masks.
        let art = analyze_artifacts(
            frame,
            self.aw,
            self.ah,
            self.chroma_baseline,
            &self.osd_mask,
        );
        let signal_loss = art.detail.signal_loss.unwrap_or(0.0);

        // Update persistent screen-space OSD mask BEFORE focus and flow whenever background pixels
        // are visibly changing (>= 25% of frame changed by >= 10 luma) while high-contrast OSD
        // glyphs stay rock-steady! Works even before motion estimation warms up so Betaflight OSD
        // can NEVER fool flow into thinking a moving flight is static!
        if allow_continuity
            && signal_loss < 0.45
            && let Some(prev_cy) = &self.prev_clean_y
        {
            update_osd_mask_if_scene_changed(
                prev_cy,
                &art.clean_y,
                self.aw,
                self.ah,
                &mut self.osd_accum,
                &mut self.osd_mask,
            );
        }

        // Update reliable chroma baseline only on frames without signal loss.
        if let Some(cp75) = art.chroma_p75
            && signal_loss < 0.35
            && art.artifacts < 0.45
        {
            self.chroma_baseline = Some(match self.chroma_baseline {
                Some(b) => 0.85 * b + 0.15 * cp75,
                None => cp75,
            });
        }

        // Stage B1 & B2: Artifact-decoupled focus and robust exposure.
        let (sharpness, conf_sharp) = measure_structural_focus(
            &art.clean_y,
            self.aw,
            self.ah,
            &art.corrupt_rows,
            &self.osd_mask,
            art.noise_sigma,
            signal_loss,
        );
        let (exposure, mean_luma, shadow_clip, highlight_clip, contrast, hist, conf_exp) =
            measure_robust_exposure(
                &art.clean_y,
                self.aw,
                self.ah,
                &art.corrupt_rows,
                signal_loss,
            );

        // Build downsampled flow grid + mapped row-corruption & OSD masks.
        let grid = downsample_box(&art.clean_y, self.aw, self.ah, self.gw, self.gh);
        let corrupt_grid = map_row_mask(&art.corrupt_rows, self.gh);
        let osd_grid = downsample_bool_mask(&self.osd_mask, self.aw, self.ah, self.gw, self.gh);

        let dt_s = self
            .prev_time_s
            .map_or(0.167, |t0| (time_s - t0).clamp(0.02, 2.0));
        let monotonic_dt = self
            .prev_time_s
            .is_some_and(|t0| time_s > t0 + 0.005 && time_s - t0 <= 1.2);
        let contiguous = allow_continuity && monotonic_dt && self.prev_grid.is_some();

        let (
            hist_diff,
            motion_speed,
            vel_tx,
            vel_ty,
            vel_rot,
            vel_zoom,
            d_ln_zoom,
            inlier_frac,
            inlier_count,
            inlier_res_px,
            radial_spread,
            rigid_res_gain,
            parallax_score,
            flow_jerk,
            shake,
            impact_evidence,
            conf_motion,
            conf_shake,
        ) = if !contiguous || signal_loss >= 0.65 || self.prev_signal_loss >= 0.65 {
            // Reset trajectory on signal loss / gap so recovery never triggers a fake crash!
            if !contiguous || signal_loss >= 0.65 {
                self.traj.clear();
            }
            self.lens.observe_frame(
                &art.clean_y,
                self.aw,
                self.ah,
                &art.corrupt_rows,
                &self.osd_mask,
                signal_loss,
                None,
                self.gw,
                self.gh,
            );
            (
                0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                0.0,
            )
        } else if let (Some(prev_g), Some(prev_h)) = (&self.prev_grid, &self.prev_hist) {
            let hist_diff: f32 = hist
                .iter()
                .zip(prev_h.iter())
                .map(|(a, b)| (a - b).abs())
                .sum();

            let flow = estimate_similarity_flow(
                prev_g,
                &grid,
                self.gw,
                self.gh,
                &self.prev_corrupt_grid,
                &corrupt_grid,
                &osd_grid,
                art.noise_sigma,
            );
            self.lens.observe_frame(
                &art.clean_y,
                self.aw,
                self.ah,
                &art.corrupt_rows,
                &self.osd_mask,
                signal_loss,
                Some(&flow),
                self.gw,
                self.gh,
            );

            if flow.confidence < 0.25 {
                // Insufficient trackable support (e.g. featureless wall or total occlusion).
                self.traj.clear();
                (
                    hist_diff, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                    0.0, 0.0, 0.0,
                )
            } else {
                let dt_f = dt_s as f32;
                let inv_w_dt = 1.0 / (self.gw as f32 * dt_f).max(1.0);
                let vel = model_reference_velocities(flow.model, self.gw, self.gh, dt_f);
                let rms_v = rms_velocity(&vel);
                // 0.70 frame-widths/sec -> 1.0 (fast whip pan / FPV dive).
                let motion_speed = (rms_v / 0.70).clamp(0.0, 1.0);

                let v_tx = flow.model.tx * inv_w_dt;
                let v_ty = flow.model.ty * inv_w_dt;
                // Exact similarity scale `sqrt((1+a)^2 + b^2)` and rotation `atan2(b, 1+a)` so
                // pure roll NEVER leaks into fake zoom-out (`cos(theta) - 1`)!
                let scale = flow.model.scale().clamp(0.65, 1.55);
                let d_ln_zoom = scale.ln();
                let v_rot = flow.model.rotation_rad() / dt_f.max(0.02);
                let v_zoom = d_ln_zoom / dt_f.max(0.02);

                // Preliminary causal jerk/shake (refined non-causally in `build_clip_analysis`
                // using centered 3-point interpolation + oscillation-reversal gating).
                let (flow_jerk, traj_dev, conf_shake_traj) =
                    trajectory_shake(&self.traj, time_s, &vel);
                let rigidity =
                    ramp(flow.inlier_frac, 0.35, 0.70) * ramp(flow.inlier_count as f32, 4.0, 9.0);
                let jello_gate = ramp(v_tx.hypot(v_ty), 0.08, 0.25);
                let incoh_score = ramp(flow.incoherence_px, 1.0, 2.8) * jello_gate;
                let shake = ((0.88 * ramp(traj_dev, 0.085, 0.42) + 0.12 * incoh_score) * rigidity)
                    .clamp(0.0, 1.0);

                let delta_v = self
                    .traj
                    .back()
                    .map_or(0.0, |p| velocity_diff_rms(&vel, &p.vel));
                let impact_ev =
                    if self.traj.len() >= 2 && flow.confidence >= 0.45 && flow.inlier_count >= 8 {
                        ramp(delta_v, 0.32, 0.85) * shake.max(flow_jerk) * rigidity
                    } else {
                        0.0
                    };

                if self.traj.len() >= TRAJ_HISTORY_MAX {
                    self.traj.pop_front();
                }
                self.traj.push_back(TrajPoint { time_s, vel });

                let conf_motion = (flow.confidence * (1.0 - signal_loss)).clamp(0.0, 1.0);
                let conf_shake = (conf_motion * conf_shake_traj).clamp(0.0, 1.0);
                (
                    hist_diff,
                    motion_speed,
                    v_tx,
                    v_ty,
                    v_rot,
                    v_zoom,
                    d_ln_zoom,
                    flow.inlier_frac,
                    flow.inlier_count,
                    flow.incoherence_px,
                    flow.radial_spread,
                    flow.rigid_res_gain,
                    flow.parallax_score,
                    flow_jerk,
                    shake,
                    impact_ev,
                    conf_motion,
                    conf_shake,
                )
            }
        } else {
            (
                0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
                0.0,
            )
        };

        self.prev_grid = Some(grid);
        self.prev_corrupt_grid = corrupt_grid;
        self.prev_hist = Some(hist);
        self.prev_clean_y = Some(art.clean_y);
        self.prev_time_s = Some(time_s);
        self.prev_signal_loss = signal_loss;

        let confidence = SegmentConfidence {
            sharpness: conf_sharp,
            exposure: conf_exp,
            motion: conf_motion,
            shake: conf_shake,
            artifacts: 0.92,
        };

        FrameSample {
            time_s,
            dt_s,
            sharpness,
            exposure,
            mean_luma,
            shadow_clip,
            highlight_clip,
            contrast,
            artifacts: art.artifacts,
            analog_artifacts: art.analog,
            digital_artifacts: art.digital,
            artifact_detail: art.detail,
            confidence,
            valid_fraction: art.valid_fraction,
            hist_diff,
            motion_speed,
            vel_tx,
            vel_ty,
            vel_rot,
            vel_zoom,
            d_ln_zoom,
            inlier_frac,
            inlier_count,
            inlier_res_px,
            radial_spread,
            rigid_res_gain,
            parallax_score,
            flow_jerk,
            shake,
            impact_evidence,
            contiguous,
        }
    }
}

/// Evaluates normalized velocities (frame-widths/sec) at 5 stable reference points (center + 4 quads).
#[allow(clippy::cast_precision_loss)]
fn model_reference_velocities(
    m: SimilarityModel,
    gw: usize,
    gh: usize,
    dt_s: f32,
) -> [(f32, f32); 5] {
    let qx = gw as f32 * 0.25;
    let qy = gh as f32 * 0.25;
    let pts = [(0.0, 0.0), (-qx, -qy), (qx, -qy), (-qx, qy), (qx, qy)];
    let inv = 1.0 / (gw as f32 * dt_s).max(1.0);
    let mut out = [(0.0, 0.0); 5];
    for (i, &(cx, cy)) in pts.iter().enumerate() {
        let (u, v) = m.predict(cx, cy);
        out[i] = (u * inv, v * inv);
    }
    out
}

fn rms_velocity(v: &[(f32, f32); 5]) -> f32 {
    let s: f32 = v.iter().map(|(x, y)| x * x + y * y).sum();
    (s / 5.0).sqrt()
}

fn velocity_diff_rms(a: &[(f32, f32); 5], b: &[(f32, f32); 5]) -> f32 {
    let s: f32 = a
        .iter()
        .zip(b.iter())
        .map(|((x1, y1), (x0, y0))| (x1 - x0).powi(2) + (y1 - y0).powi(2))
        .sum();
    (s / 5.0).sqrt()
}

/// Computes instantaneous velocity jump (`flow_jerk`) and deviation from a smooth linear velocity
/// trajectory fitted to recent reliable history (`traj_dev`), plus confidence (`0..=1`).
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::needless_range_loop
)]
fn trajectory_shake(
    hist: &VecDeque<TrajPoint>,
    now_s: f64,
    cur: &[(f32, f32); 5],
) -> (f32, f32, f32) {
    let Some(last) = hist.back() else {
        return (0.0, 0.0, 0.35);
    };
    let delta_v = velocity_diff_rms(cur, &last.vel);
    let flow_jerk = ramp(delta_v, 0.06, 0.55);

    // If the camera has clearly settled to rest across consecutive frames, don't let pre-stop
    // linear-regression overshoot fabricate phantom shake!
    if rms_velocity(cur) < 0.035 && rms_velocity(&last.vel) < 0.035 {
        return (flow_jerk, delta_v, 0.90);
    }

    if hist.len() < 2 {
        return (flow_jerk, delta_v * 0.65, 0.65);
    }

    // Extrapolate smooth linear trend (constant acceleration -> smooth pan ramp or banked turn
    // has ~0 deviation, while oscillatory shake or abrupt impact reversal has huge deviation!).
    let mut pred = [(0.0_f32, 0.0_f32); 5];
    let t_ref = last.time_s;
    let dt_now = (now_s - t_ref) as f32;
    let n = hist.len() as f32;
    let mut st = 0.0_f32;
    let mut stt = 0.0_f32;
    for p in hist {
        let t = (p.time_s - t_ref) as f32;
        st += t;
        stt += t * t;
    }
    let den = (n * stt - st * st).max(1e-4);
    for k in 0..5 {
        let (mut sx, mut sy, mut stx, mut sty) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
        for p in hist {
            let t = (p.time_s - t_ref) as f32;
            sx += p.vel[k].0;
            sy += p.vel[k].1;
            stx += t * p.vel[k].0;
            sty += t * p.vel[k].1;
        }
        let slope_x = (n * stx - st * sx) / den;
        let slope_y = (n * sty - st * sy) / den;
        let int_x = (sx - slope_x * st) / n;
        let int_y = (sy - slope_y * st) / n;
        pred[k] = (int_x + slope_x * dt_now, int_y + slope_y * dt_now);
    }

    let dev = velocity_diff_rms(cur, &pred);
    // Blend linear-trend deviation with step-to-step delta so sustained high-frequency oscillation
    // registers strongly while smooth constant-acceleration sweeps stay near zero.
    let traj_dev = 0.65 * dev + 0.35 * delta_v;
    let conf = (hist.len() as f32 / 3.0).clamp(0.5, 1.0);
    (flow_jerk, traj_dev, conf)
}

/// Updates the persistent screen-space OSD mask (Betaflight / HDZero / Walksnail / DJI overlays)
/// whenever at least 22% of frame pixels changed by >= 10 luma levels (proving the background
/// scene is moving rather than a tripod shot) while high-contrast OSD glyphs remain rock-steady!
/// Dilates detected OSD glyphs by 1px so black drop-shadows / outlines are also masked cleanly.
fn update_osd_mask_if_scene_changed(
    prev: &[u8],
    curr: &[u8],
    w: usize,
    h: usize,
    accum: &mut [u8],
    mask: &mut [bool],
) {
    if prev.len() < w * h || curr.len() < w * h || accum.len() < w * h || w < 4 || h < 4 {
        return;
    }
    let mut changed = 0usize;
    let total = (w * h).max(1);
    for i in 0..(w * h) {
        if curr[i].abs_diff(prev[i]) >= 10 {
            changed += 1;
        }
    }
    if changed * 100 < total * 22 {
        // Scene itself is static (tripod / resting drone): don't mark static scene features as OSD!
        return;
    }

    let mut raw_osd = vec![false; w * h];
    for y in 1..(h - 1) {
        let row = y * w;
        for x in 1..(w - 1) {
            let idx = row + x;
            let c = curr[idx];
            let local_contrast = c
                .abs_diff(curr[idx - 1])
                .max(c.abs_diff(curr[idx + 1]))
                .max(c.abs_diff(curr[idx - w]))
                .max(c.abs_diff(curr[idx + w]));
            // Betaflight / FPV OSD glyphs have sharp white-on-black contrast (>= 40) and remain
            // pixel-stable across moving frames (`abs_diff <= 4`).
            let static_px = c.abs_diff(prev[idx]) <= 4;
            if local_contrast >= 40 && static_px {
                accum[idx] = accum[idx].saturating_add(3).min(24);
            } else {
                accum[idx] = accum[idx].saturating_sub(1);
            }
            if accum[idx] >= 6 {
                raw_osd[idx] = true;
            }
        }
    }
    // 1px dilation so glyph outlines and interiors are masked out of focus & flow patches.
    mask.fill(false);
    for y in 1..(h - 1) {
        let row = y * w;
        for x in 1..(w - 1) {
            if raw_osd[row + x] {
                for dy in -1isize..=1 {
                    #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
                    let ny = (y as isize + dy) as usize;
                    for dx in -1isize..=1 {
                        #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
                        let nx = (x as isize + dx) as usize;
                        mask[ny * w + nx] = true;
                    }
                }
            }
        }
    }
}

fn downsample_bool_mask(src: &[bool], w: usize, h: usize, gw: usize, gh: usize) -> Vec<bool> {
    if src.len() < w * h || gw == 0 || gh == 0 {
        return vec![false; gw * gh];
    }
    let mut out = vec![false; gw * gh];
    for gy in 0..gh {
        let y0 = gy * h / gh;
        let y1 = ((gy + 1) * h / gh).max(y0 + 1).min(h);
        for gx in 0..gw {
            let x0 = gx * w / gw;
            let x1 = ((gx + 1) * w / gw).max(x0 + 1).min(w);
            let mut hits = 0usize;
            for y in y0..y1 {
                let row = y * w;
                for x in x0..x1 {
                    if src[row + x] {
                        hits += 1;
                    }
                }
            }
            // Any OSD pixel inside a downsampled cell marks that flow cell as OSD-contaminated.
            out[gy * gw + gx] = hits > 0;
        }
    }
    out
}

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

fn map_row_mask(src: &[bool], gh: usize) -> Vec<bool> {
    let h = src.len();
    if h == 0 || gh == 0 {
        return vec![false; gh];
    }
    (0..gh)
        .map(|gy| {
            let y0 = gy * h / gh;
            let y1 = ((gy + 1) * h / gh).max(y0 + 1).min(h);
            let bad = src[y0..y1].iter().filter(|&&c| c).count();
            bad * 2 >= (y1 - y0).max(1)
        })
        .collect()
}

// ── Segment Aggregation (delegates final scoring/projection to tapelib-analysis!) ────────────

/// Aggregates sampled frames into a v3 [`ClipAnalysis`] via the unified
/// [`finalize_clip_analysis`] projection.
#[must_use]
#[allow(clippy::too_many_lines, clippy::cast_precision_loss)]
pub fn build_clip_analysis(duration_s: f64, samples: &[FrameSample]) -> ClipAnalysis {
    if samples.is_empty() {
        return finalize_clip_analysis(
            CLIP_QUALITY_VERSION,
            duration_s,
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
    }

    // 1. Detect single-frame camera flash / lightning strobes FIRST so they veto false cuts
    //    AND false shake/zoom spikes!
    let mut is_flash = vec![false; samples.len()];
    for i in 1..samples.len().saturating_sub(1) {
        let prev_l = samples[i - 1].mean_luma;
        let cur_l = samples[i].mean_luma;
        let next_l = samples[i + 1].mean_luma;
        if (cur_l - prev_l).abs() > 0.20
            && (cur_l - next_l).abs() > 0.20
            && (next_l - prev_l).abs() < 0.10
        {
            is_flash[i] = true;
        }
    }

    // 2. Identify true hard scene cuts (never triggered by single-frame flashes or RF dropouts!).
    let mut is_cut = vec![false; samples.len()];
    for i in 1..samples.len() {
        let s = &samples[i];
        let prev = &samples[i - 1];
        if !s.contiguous || is_flash[i] || is_flash[i - 1] {
            continue;
        }
        let clean_sides = s.artifact_detail.signal_loss.unwrap_or(0.0) < 0.45
            && prev.artifact_detail.signal_loss.unwrap_or(0.0) < 0.45;
        let abrupt_jump = s.hist_diff > 0.48 && s.confidence.motion < 0.40;
        let prev_calm = i <= 1 || samples[i - 1].hist_diff < 0.22;
        let next_calm = i + 1 >= samples.len() || samples[i + 1].hist_diff < 0.22;
        if clean_sides && abrupt_jump && prev_calm && next_calm {
            is_cut[i] = true;
        }
    }

    // 3. Refine per-frame shake, jerk, impact, AND reconstruct time-varying zoom trajectories
    //    non-causally across shot boundaries!
    let refined = refine_shake_and_impacts(samples, &is_cut, &is_flash);
    let zoom_track = reconstruct_zoom_trajectory(samples, &is_cut, &is_flash);

    // 4. Partition samples into contiguous spans using actual PTS (`sample.time_s`), subdividing
    //    long runs proportionally up to `MAX_SEGMENTS` so neither VFR nor single gaps collapse
    //    temporal resolution!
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

    let total_samples = samples.len().max(1);
    let mut chunks: Vec<(usize, usize, u32, f64, f64)> = Vec::new();
    for (r_lo, r_hi, sp) in &runs {
        let r_len = r_hi - r_lo;
        let seg_count = if runs.len() == 1 {
            r_len.clamp(1, MAX_SEGMENTS)
        } else {
            ((r_len * MAX_SEGMENTS) / total_samples).clamp(1, r_len)
        };
        let run_start_t = samples[*r_lo].time_s.clamp(0.0, duration_s);
        let run_last = &samples[*r_hi - 1];
        let run_end_t = if runs.len() == 1 && (duration_s - run_last.time_s) <= 1.5 {
            duration_s
        } else {
            (run_last.time_s + run_last.dt_s.max(0.15))
                .min(duration_s)
                .max(run_start_t + 0.05)
        };
        let run_span = (run_end_t - run_start_t).max(0.05);

        if seg_count == 1 {
            chunks.push((*r_lo, *r_hi, *sp, run_start_t, run_end_t));
        } else {
            let mut cur_lo = *r_lo;
            for b in 0..seg_count {
                let b_start = run_start_t + (b as f64 / seg_count as f64) * run_span;
                let b_end = run_start_t + ((b + 1) as f64 / seg_count as f64) * run_span;
                let mut cur_hi = cur_lo;
                if b + 1 == seg_count {
                    cur_hi = *r_hi;
                } else {
                    while cur_hi < *r_hi && samples[cur_hi].time_s < b_end {
                        cur_hi += 1;
                    }
                }
                if cur_hi > cur_lo {
                    chunks.push((cur_lo, cur_hi, *sp, b_start, b_end));
                    cur_lo = cur_hi;
                }
            }
        }
    }

    let mut segments = Vec::with_capacity(chunks.len());
    let mut scene_cuts = Vec::new();
    let mut impact_times = Vec::new();

    for (lo, hi, coverage_span, start_s, end_s) in chunks {
        let slice = &samples[lo..hi];
        let len_f = slice.len() as f32;

        // Confidence-weighted averages for scene metrics so corrupted frames inside a segment
        // don't drag down reliable neighboring frames!
        let (sharpness, conf_sharp) =
            weighted_avg(slice, |s| s.sharpness, |s| s.confidence.sharpness);
        let (exposure, conf_exp) = weighted_avg(slice, |s| s.exposure, |s| s.confidence.exposure);
        let (mean_luma, _) = weighted_avg(slice, |s| s.mean_luma, |s| s.confidence.exposure);
        let (shadow_clip, _) = weighted_avg(slice, |s| s.shadow_clip, |s| s.confidence.exposure);
        let (highlight_clip, _) =
            weighted_avg(slice, |s| s.highlight_clip, |s| s.confidence.exposure);
        let (contrast, _) = weighted_avg(slice, |s| s.contrast, |s| s.confidence.exposure);

        // Segment-level artifacts: 0.60 mean + 0.40 p90 (retaining short interference bursts!).
        let artifacts = agg_artifact(slice, |s| s.artifacts);
        let analog_artifacts = agg_artifact(slice, |s| s.analog_artifacts);
        let digital_artifacts = agg_artifact(slice, |s| s.digital_artifacts);
        let artifact_detail = aggregate_breakdown(slice);
        let valid_fraction = slice.iter().map(|s| s.valid_fraction).sum::<f32>() / len_f;

        let mut scene_cut = false;
        let mut impact = false;
        let mut motion_num = 0.0_f32;
        let mut motion_den = 0.0_f32;
        let mut shake_num = 0.0_f32;
        let mut shake_den = 0.0_f32;
        let mut shake_peak = 0.0_f32;
        let mut jerk_peak = 0.0_f32;
        let mut motion_samples = 0u32;

        for (offset, s) in slice.iter().enumerate() {
            let gidx = lo + offset;
            if is_cut[gidx] {
                if !scene_cut {
                    scene_cut = true;
                    scene_cuts.push((s.time_s * 10.0).round() / 10.0);
                }
                continue;
            }
            let (r_shake, r_jerk, r_impact_ev, r_conf_shake) = refined[gidx];
            if s.contiguous && s.confidence.motion >= 0.25 {
                let wm = s.confidence.motion;
                motion_num += s.motion_speed * wm;
                motion_den += wm;
                motion_samples += 1;

                if r_conf_shake >= 0.25 {
                    let ws = r_conf_shake;
                    shake_num += r_shake * ws;
                    shake_den += ws;
                    shake_peak = shake_peak.max(r_shake);
                    jerk_peak = jerk_peak.max(r_jerk);
                }

                // Impact requires genuine reliable rigid tracking AND an extreme velocity/rotational
                // jolt (separating crashes/drops from regular handheld shake).
                if !impact
                    && s.artifact_detail.signal_loss.unwrap_or(0.0) < 0.50
                    && s.inlier_count >= 6
                    && s.inlier_frac >= 0.35
                    && r_impact_ev >= 0.45
                {
                    impact = true;
                    impact_times.push((s.time_s * 10.0).round() / 10.0);
                }
            }
        }

        let (motion, conf_motion) = if motion_den > 0.0 {
            (
                (motion_num / motion_den).clamp(0.0, 1.0),
                (motion_den / len_f).clamp(0.0, 1.0),
            )
        } else {
            (0.0, 0.0)
        };
        let (shake, conf_shake) = if shake_den > 0.0 && motion_samples > 0 {
            let mean_s = shake_num / shake_den;
            (
                (0.45 * mean_s + 0.55 * shake_peak).clamp(0.0, 1.0),
                (shake_den / len_f).clamp(0.0, 1.0),
            )
        } else {
            (0.0, 0.0)
        };

        // Aggregate time-varying zoom level, signed rate, confidence, and cause over this segment.
        let mut z_num = 0.0_f32;
        let mut z_den = 0.0_f32;
        let mut z_min_seg = f32::INFINITY;
        let mut z_max_seg = 0.0_f32;
        let mut z_rate_peak = 0.0_f32;
        let mut z_conf_sum = 0.0_f32;
        let mut z_par_num = 0.0_f32;
        let mut z_par_den = 0.0_f32;
        for offset in 0..slice.len() {
            let (zl, zr, zc, zp) = zoom_track[lo + offset];
            z_conf_sum += zc;
            if let Some(level) = zl {
                let w = zc.max(0.10);
                z_num += level * w;
                z_den += w;
                z_min_seg = z_min_seg.min(level);
                z_max_seg = z_max_seg.max(level);
            }
            if zr.abs() > z_rate_peak.abs() {
                z_rate_peak = zr;
            }
            if zr.abs() >= 0.03 {
                z_par_num += zp * zc.max(0.10);
                z_par_den += zc.max(0.10);
            }
        }
        let zoom_conf = (z_conf_sum / len_f).clamp(0.0, 1.0);
        let zoom_level = if z_den > 0.0 && zoom_conf >= 0.15 {
            Some(((z_num / z_den) * 100.0).round() / 100.0)
        } else {
            None
        };
        let zoom_rate = if zoom_level.is_some() {
            Some((z_rate_peak * 100.0).round() / 100.0)
        } else {
            None
        };
        let zoom_cause = if zoom_level.is_none() || zoom_conf < 0.25 {
            Some("unknown".to_owned())
        } else {
            let span = if z_min_seg.is_finite() && z_min_seg > 0.0 {
                z_max_seg / z_min_seg
            } else {
                1.0
            };
            if z_rate_peak.abs() < 0.035 && span < 1.04 {
                Some("constant".to_owned())
            } else {
                let mean_par = if z_par_den > 0.0 {
                    z_par_num / z_par_den
                } else {
                    0.0
                };
                if mean_par >= 0.50 {
                    Some("parallax".to_owned())
                } else if mean_par >= 0.25 {
                    Some("mixed".to_owned())
                } else {
                    Some("consistent-with-optical".to_owned())
                }
            }
        };

        segments.push(SegmentObservation {
            start_s,
            end_s,
            quality: 0.0,
            rating: QualityBand::Fair,
            sharpness,
            exposure,
            stability: (1.0 - shake).clamp(0.0, 1.0),
            motion,
            shake,
            jerk: jerk_peak,
            zoom_level,
            zoom_rate,
            zoom_confidence: Some((zoom_conf * 100.0).round() / 100.0),
            zoom_cause,
            artifacts: Some(artifacts),
            analog_artifacts: Some(analog_artifacts),
            digital_artifacts: Some(digital_artifacts),
            artifact_detail: Some(artifact_detail),
            confidence: Some(SegmentConfidence {
                sharpness: conf_sharp,
                exposure: conf_exp,
                motion: conf_motion,
                shake: conf_shake,
                artifacts: 0.92,
            }),
            valid_fraction: Some(valid_fraction),
            mean_luma,
            shadow_clip,
            highlight_clip,
            contrast,
            scene_cut,
            impact,
            coverage_span,
            flags: Vec::new(),
        });
    }

    finalize_clip_analysis(
        CLIP_QUALITY_VERSION,
        duration_s,
        segments,
        scene_cuts,
        impact_times,
    )
}

/// Non-causal per-frame refinement of `(shake, jerk, impact_evidence, conf_shake)` using centered
/// 3-point trajectory curvature, oscillation/reversal gating, rigid-background support weighting,
/// and hard-cut / flash isolation.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn refine_shake_and_impacts(
    samples: &[FrameSample],
    is_cut: &[bool],
    is_flash: &[bool],
) -> Vec<(f32, f32, f32, f32)> {
    let n = samples.len();
    let mut out = vec![(0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32); n];
    if n == 0 {
        return out;
    }

    // Orientation-velocity vector `(vx, vy, 0.35 * v_rot)` in frame-widths/sec; excludes smooth
    // radial zoom (`vel_zoom`) so a stable camera performing a slow zoom out never registers shake!
    let orient_vel = |s: &FrameSample| -> [f32; 3] { [s.vel_tx, s.vel_ty, 0.35 * s.vel_rot] };
    let v_sub = |a: [f32; 3], b: [f32; 3]| -> [f32; 3] { [a[0] - b[0], a[1] - b[1], a[2] - b[2]] };
    let v_norm = |a: [f32; 3]| -> f32 { (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt() };
    let v_dot = |a: [f32; 3], b: [f32; 3]| -> f32 { a[0] * b[0] + a[1] * b[1] + a[2] * b[2] };

    let valid_track = |idx: usize| -> bool {
        let s = &samples[idx];
        let prev_flash = idx > 0 && is_flash[idx - 1];
        s.contiguous
            && !is_cut[idx]
            && !is_flash[idx]
            && !prev_flash
            && s.confidence.motion >= 0.25
            && s.artifact_detail.signal_loss.unwrap_or(0.0) < 0.55
    };

    // Pass 1: compute raw centered oscillatory shake & velocity-discontinuity jerk per frame.
    let mut raw_shake = vec![0.0_f32; n];
    let mut raw_jerk = vec![0.0_f32; n];
    let mut raw_impact = vec![0.0_f32; n];
    let mut raw_conf = vec![0.0_f32; n];

    for i in 0..n {
        if !valid_track(i) {
            continue;
        }
        let s = &samples[i];
        let v_cur = orient_vel(s);
        let speed_cur = v_norm(v_cur);
        // Rigid background dominance: genuine camera shake moves the rigid scene coherently even
        // when half the frame is dynamic water (`inlier_frac ≈ 0.45`, `inlier_count >= 8`), while
        // chaotic full-frame ripples or tiny bokeh slivers stay damped.
        let rigidity = ramp(s.inlier_frac, 0.22, 0.48) * ramp(s.inlier_count as f32, 4.0, 8.0);

        let has_prev = i > 0 && valid_track(i - 1) && (s.time_s - samples[i - 1].time_s) <= 1.2;
        let has_next = i + 1 < n && valid_track(i + 1) && (samples[i + 1].time_s - s.time_s) <= 1.2;

        // If the camera is essentially stationary across neighbors (e.g. tripod filming water or
        // moving foreground subject), keep shake strictly 0.
        if speed_cur < 0.035 && (!has_prev || v_norm(orient_vel(&samples[i - 1])) < 0.035) {
            raw_conf[i] = (s.confidence.motion * 0.90).clamp(0.0, 1.0);
            continue;
        }

        let (jitter, delta_v, conf_traj) = if has_prev && has_next {
            let sp = &samples[i - 1];
            let sn = &samples[i + 1];
            let v_prev = orient_vel(sp);
            let v_next = orient_vel(sn);
            let span_t = (sn.time_s - sp.time_s).max(0.02);
            let alpha = ((s.time_s - sp.time_s) / span_t).clamp(0.1, 0.9) as f32;
            let v_interp = [
                v_prev[0] + (v_next[0] - v_prev[0]) * alpha,
                v_prev[1] + (v_next[1] - v_prev[1]) * alpha,
                v_prev[2] + (v_next[2] - v_prev[2]) * alpha,
            ];
            let centered_dev = v_norm(v_sub(v_cur, v_interp));

            let d1 = v_sub(v_cur, v_prev);
            let d2 = v_sub(v_next, v_cur);
            let n1 = v_norm(d1);
            let n2 = v_norm(d2);
            // Acceleration direction reversal: +1.0 for oscillatory shake (`+ - +`), ~0.0 for
            // smooth ease-in/ease-out acceleration!
            let osc = if n1 > 1e-4 && n2 > 1e-4 {
                let cos_a = (v_dot(d1, d2) / (n1 * n2)).clamp(-1.0, 1.0);
                (0.5 * (1.0 - cos_a)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            // Direct velocity reversal boost (camera literally snapping backward)
            let rev_boost = if v_dot(v_cur, v_prev) < -0.002 || v_dot(v_cur, v_next) < -0.002 {
                1.20_f32
            } else {
                1.0_f32
            };
            let jitter = centered_dev * (0.20 + 0.80 * osc) * rev_boost;
            let dv = n1.max(n2 * 0.75);
            (jitter, dv, 1.0_f32)
        } else if has_prev {
            let v_prev = orient_vel(&samples[i - 1]);
            let dv = v_norm(v_sub(v_cur, v_prev));
            let reversed = v_dot(v_cur, v_prev) < -0.002;
            let jitter = if reversed { dv * 0.75 } else { dv * 0.30 };
            (jitter, dv, 0.65_f32)
        } else {
            (0.0, 0.0, 0.35_f32)
        };

        let jerk = ramp(delta_v, 0.09, 0.45) * rigidity;
        // Rolling-shutter / jello inlier residual ONLY contributes when the camera is genuinely moving.
        let jello = ramp(s.inlier_res_px, 1.05, 2.8) * ramp(speed_cur, 0.08, 0.25);
        let shake = ((0.90 * ramp(jitter, 0.055, 0.26) + 0.10 * jello) * rigidity).clamp(0.0, 1.0);

        // Sudden crash/impact requires an extreme rigid velocity jolt OR violent rotational snap,
        // separating genuine crashes/drops from regular handheld shake.
        let rot_snap = ramp(s.vel_rot.abs(), 0.35, 1.0);
        let vel_jolt = ramp(delta_v, 0.42, 0.90);
        let impact_ev = if has_prev && s.inlier_count >= 6 && s.inlier_frac >= 0.35 {
            vel_jolt.max(rot_snap * ramp(delta_v, 0.22, 0.55)) * shake.max(jerk) * rigidity
        } else {
            0.0
        };

        raw_shake[i] = shake;
        raw_jerk[i] = jerk;
        raw_impact[i] = impact_ev;
        raw_conf[i] = (s.confidence.motion * conf_traj).clamp(0.0, 1.0);
    }

    // Pass 2: suppress isolated single-frame tracking glitches (e.g. a lone bokeh/leaf occlusion
    // frame where both neighbors are calm and rigid support is thin), while preserving genuine
    // multi-frame handheld tremor AND unambiguous high-support hard impacts!
    for i in 0..n {
        let prev_s = if i > 0 { raw_shake[i - 1] } else { 0.0 };
        let next_s = if i + 1 < n { raw_shake[i + 1] } else { 0.0 };
        let isolated = prev_s < 0.10 && next_s < 0.10;
        let strong_rigid_support = samples[i].inlier_count >= 12 && samples[i].inlier_frac >= 0.65;

        let (sh, jk, imp) = if isolated && !strong_rigid_support {
            (raw_shake[i] * 0.30, raw_jerk[i] * 0.30, 0.0)
        } else if isolated && raw_impact[i] < 0.50 {
            // Even with good support, a lone 1-frame non-impact blip is damped slightly.
            (
                raw_shake[i] * 0.55,
                raw_jerk[i] * 0.65,
                raw_impact[i] * 0.50,
            )
        } else {
            (raw_shake[i], raw_jerk[i], raw_impact[i])
        };
        out[i] = (sh, jk, imp, raw_conf[i]);
    }
    out
}

/// Reconstructs a zero-drift, shot-aware time-varying zoom trajectory `(zoom_level, zoom_rate,
/// zoom_confidence, parallax_score)` per frame using exact log-scale steps `ln(sqrt((1+a)^2+b^2))`.
#[allow(clippy::cast_precision_loss)]
fn reconstruct_zoom_trajectory(
    samples: &[FrameSample],
    is_cut: &[bool],
    is_flash: &[bool],
) -> Vec<(Option<f32>, f32, f32, f32)> {
    let n = samples.len();
    let mut out = vec![(None, 0.0_f32, 0.0_f32, 0.0_f32); n];
    if n == 0 {
        return out;
    }

    let valid_zoom = |idx: usize| -> bool {
        let s = &samples[idx];
        let prev_flash = idx > 0 && is_flash[idx - 1];
        s.contiguous
            && !is_cut[idx]
            && !is_flash[idx]
            && !prev_flash
            && s.inlier_count >= 6
            && s.inlier_frac >= 0.38
            && s.radial_spread >= 0.14
            && s.confidence.motion >= 0.35
            && s.artifact_detail.signal_loss.unwrap_or(0.0) < 0.45
    };

    let mut accepted_dz = vec![0.0_f32; n];
    let mut frame_conf = vec![0.0_f32; n];
    for i in 0..n {
        if !valid_zoom(i) {
            continue;
        }
        let s = &samples[i];
        let dz = s.d_ln_zoom;
        let abs_dz = dz.abs();
        let conf = (ramp(s.radial_spread, 0.12, 0.25)
            * ramp(s.inlier_count as f32, 5.0, 12.0)
            * s.confidence.motion)
            .clamp(0.0, 1.0);
        frame_conf[i] = conf;

        let prev_same = i > 0
            && valid_zoom(i - 1)
            && samples[i - 1].d_ln_zoom * dz > 0.0
            && samples[i - 1].d_ln_zoom.abs() >= 0.0025;
        let next_same = i + 1 < n
            && valid_zoom(i + 1)
            && samples[i + 1].d_ln_zoom * dz > 0.0
            && samples[i + 1].d_ln_zoom.abs() >= 0.0025;

        let strong_step = abs_dz >= 0.006 && (s.rigid_res_gain >= 0.035 || abs_dz >= 0.014);
        let sustained_slow = abs_dz >= 0.0025 && (prev_same || next_same);
        if strong_step || sustained_slow {
            accepted_dz[i] = dz.clamp(-0.45, 0.45);
        }
    }

    let mut shot_start = 0usize;
    while shot_start < n {
        let mut shot_end = shot_start + 1;
        while shot_end < n && samples[shot_end].contiguous && !is_cut[shot_end] {
            shot_end += 1;
        }

        let len = shot_end - shot_start;
        let mut z = vec![0.0_f32; len];
        let mut z_min = 0.0_f32;
        let mut obs_count = 0usize;
        for k in 0..len {
            let gi = shot_start + k;
            if k > 0 {
                z[k] = (z[k - 1] + accepted_dz[gi]).clamp(-2.5, 2.5);
            }
            if frame_conf[gi] >= 0.20 {
                obs_count += 1;
                z_min = z_min.min(z[k]);
            }
        }

        for (k, &zk) in z.iter().enumerate() {
            let gi = shot_start + k;
            let level = if obs_count > 0 {
                Some((zk - z_min).exp().clamp(1.0, 12.0))
            } else {
                None
            };
            let rate = if accepted_dz[gi] == 0.0 {
                0.0
            } else {
                #[allow(clippy::cast_possible_truncation)]
                let dt = (samples[gi].dt_s as f32).max(0.02);
                (accepted_dz[gi] / dt).clamp(-6.0, 6.0)
            };
            let conf = if k == 0 && len > 1 && frame_conf[gi] == 0.0 {
                frame_conf[gi + 1]
            } else {
                frame_conf[gi]
            };
            out[gi] = (level, rate, conf, samples[gi].parallax_score);
        }

        shot_start = shot_end;
    }

    out
}

#[allow(clippy::cast_precision_loss)]
fn weighted_avg(
    slice: &[FrameSample],
    val: impl Fn(&FrameSample) -> f32,
    wt: impl Fn(&FrameSample) -> f32,
) -> (f32, f32) {
    let mut num = 0.0_f32;
    let mut den = 0.0_f32;
    for s in slice {
        let w = wt(s).max(0.0);
        if w > 0.05 {
            num += val(s) * w;
            den += w;
        }
    }
    if den > 0.0 {
        (
            (num / den).clamp(0.0, 1.0),
            (den / slice.len().max(1) as f32).clamp(0.0, 1.0),
        )
    } else {
        (0.0, 0.0)
    }
}

#[allow(clippy::cast_precision_loss)]
fn agg_artifact(slice: &[FrameSample], get: impl Fn(&FrameSample) -> f32) -> f32 {
    if slice.is_empty() {
        return 0.0;
    }
    let mut vals: Vec<f32> = slice.iter().map(get).collect();
    let mean = vals.iter().sum::<f32>() / vals.len() as f32;
    vals.sort_by(f32::total_cmp);
    let p90 = percentile_sorted(&vals, 0.90);
    (0.60 * mean + 0.40 * p90).clamp(0.0, 1.0)
}

fn aggregate_breakdown(slice: &[FrameSample]) -> ArtifactBreakdown {
    let agg_opt = |f: fn(&ArtifactBreakdown) -> Option<f32>| -> Option<f32> {
        let mut vals: Vec<f32> = slice.iter().filter_map(|s| f(&s.artifact_detail)).collect();
        if vals.is_empty() {
            return None;
        }
        #[allow(clippy::cast_precision_loss)]
        let mean = vals.iter().sum::<f32>() / vals.len() as f32;
        vals.sort_by(f32::total_cmp);
        let p90 = percentile_sorted(&vals, 0.90);
        Some((0.60 * mean + 0.40 * p90).clamp(0.0, 1.0))
    };
    ArtifactBreakdown {
        snow: agg_opt(|b| b.snow),
        impulse: agg_opt(|b| b.impulse),
        line_tear: agg_opt(|b| b.line_tear),
        combing: agg_opt(|b| b.combing),
        static_band: agg_opt(|b| b.static_band),
        signal_loss: agg_opt(|b| b.signal_loss),
        blockiness: agg_opt(|b| b.blockiness),
        macroblock_collapse: agg_opt(|b| b.macroblock_collapse),
        ringing: agg_opt(|b| b.ringing),
        banding: agg_opt(|b| b.banding),
        chroma_noise: agg_opt(|b| b.chroma_noise),
        color_dropout: agg_opt(|b| b.color_dropout),
    }
}

#[cfg(test)]
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::similar_names
)]
mod tests {
    use tapelib_core::analysis::SelectLens;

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
                let bx = sx.div_euclid(13);
                let by = sy.div_euclid(11);
                let hash = ((bx.wrapping_mul(37) ^ by.wrapping_mul(91)).wrapping_add(bx * by))
                    .rem_euclid(5);
                let edge = if sx.rem_euclid(13) == 0 || sy.rem_euclid(11) == 0 {
                    42
                } else {
                    0
                };
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                let val = (55 + hash * 30 + edge).clamp(25, 230) as u8;
                v[y * w + x] = val;
            }
        }
        v
    }

    /// Deterministic Gaussian-like noise generator (Box-Muller approximation via sum of uniforms).
    fn add_noise(src: &[u8], sigma: f32, seed: u64) -> Vec<u8> {
        let mut s = seed ^ 0x9E37_79B9_7F4A_7C15;
        let mut next_u = || -> f32 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            ((s & 0xffff) as f32 / 65535.0) - 0.5
        };
        src.iter()
            .map(|&p| {
                // Sum of 4 uniforms in [-0.5, 0.5] has variance 4/12 = 1/3 -> std = 1/sqrt(3).
                let g = (next_u() + next_u() + next_u() + next_u()) * 1.732_050_8 * sigma;
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                {
                    (f32::from(p) + g).round().clamp(0.0, 255.0) as u8
                }
            })
            .collect()
    }

    /// Simple separable box blur for testing blur monotonicity.
    fn blur_img(src: &[u8], w: usize, h: usize, passes: usize) -> Vec<u8> {
        let mut cur = src.to_vec();
        for _ in 0..passes {
            let mut next = cur.clone();
            for y in 1..(h - 1) {
                for x in 1..(w - 1) {
                    let sum: u32 = u32::from(cur[(y - 1) * w + x - 1])
                        + u32::from(cur[(y - 1) * w + x])
                        + u32::from(cur[(y - 1) * w + x + 1])
                        + u32::from(cur[y * w + x - 1])
                        + u32::from(cur[y * w + x])
                        + u32::from(cur[y * w + x + 1])
                        + u32::from(cur[(y + 1) * w + x - 1])
                        + u32::from(cur[(y + 1) * w + x])
                        + u32::from(cur[(y + 1) * w + x + 1]);
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        next[y * w + x] = (sum / 9) as u8;
                    }
                }
            }
            cur = next;
        }
        cur
    }

    #[test]
    fn pure_rf_snow_scores_high_analog_artifacts_and_zero_false_focus_or_crash() {
        let (w, h) = (320, 180);
        let flat = vec![128u8; w * h];
        let mut tracker = FlowTracker::new(w, h);
        let mut samples = Vec::new();
        for i in 0..12u64 {
            let snow = add_noise(&flat, 32.0, (i + 1) * 9973);
            samples.push(tracker.push_frame(&snow, i as f64 / 6.0, true));
        }
        let res = build_clip_analysis(2.0, &samples);
        let art = res.mean_artifacts.expect("v3 artifacts");
        let analog = res.mean_analog_artifacts.expect("v3 analog");
        assert!(art >= 0.70, "pure RF snow must have high artifacts: {art}");
        assert!(analog >= 0.70, "pure RF snow must flag analog: {analog}");
        // Must NEVER score as high focus, must NEVER fabricate a crash impact, and must NEVER
        // match CinematicSmooth or StaticClean!
        assert!(
            res.impact_times.is_empty(),
            "RF snow must not fabricate crashes: {:?}",
            res.impact_times
        );
        assert!(
            res.segments
                .iter()
                .all(|s| s.confidence.unwrap().sharpness < 0.25),
            "pure RF snow focus confidence must collapse: {:?}",
            res.segments
        );
        assert!(
            SelectLens::StaticClean
                .filter()
                .extract_moments(&res)
                .is_empty(),
            "pure RF snow must never match StaticClean"
        );
        assert!(
            SelectLens::TechnicalClean
                .filter()
                .extract_moments(&res)
                .is_empty(),
            "pure RF snow must never match TechnicalClean"
        );
    }

    #[test]
    fn blur_decreases_focus_monotonically_and_moderate_noise_preserves_focus() {
        let (w, h) = (320, 180);
        let crisp = shifted_scene(w, h, 0, 0);
        let soft = blur_img(&crisp, w, h, 3);
        let very_soft = blur_img(&crisp, w, h, 8);
        let noisy_crisp = add_noise(&crisp, 12.0, 42);

        let mut t = FlowTracker::new(w, h);
        let s_crisp = t.push_frame(&crisp, 0.0, false);
        let s_soft = t.push_frame(&soft, 0.0, false);
        let s_vsoft = t.push_frame(&very_soft, 0.0, false);
        let s_noisy = t.push_frame(&noisy_crisp, 0.0, false);

        assert!(
            s_crisp.sharpness > s_soft.sharpness + 0.10,
            "crisp ({}) should beat soft ({})",
            s_crisp.sharpness,
            s_soft.sharpness
        );
        assert!(
            s_soft.sharpness > s_vsoft.sharpness,
            "soft ({}) should beat very_soft ({})",
            s_soft.sharpness,
            s_vsoft.sharpness
        );
        // Moderate analog noise raises artifacts while keeping crisp focus reasonably stable!
        assert!(
            s_noisy.analog_artifacts > s_crisp.analog_artifacts + 0.20,
            "moderate noise should raise analog artifacts ({} vs {})",
            s_noisy.analog_artifacts,
            s_crisp.analog_artifacts
        );
        assert!(
            (s_noisy.sharpness - s_crisp.sharpness).abs() < 0.22,
            "crisp focus drifted too much under σ=12 noise ({} vs {})",
            s_noisy.sharpness,
            s_crisp.sharpness
        );
    }

    #[test]
    fn native_8x8_blockiness_is_detected_as_digital_artifacts() {
        let (w, h) = (320, 180);
        let clean = shifted_scene(w, h, 0, 0);
        // Quantize every 8×8 block to its mean to simulate severe low-bitrate DCT blocking.
        let mut blocky = clean.clone();
        for by in (0..h).step_by(8) {
            for bx in (0..w).step_by(8) {
                let mut sum = 0u32;
                let mut cnt = 0u32;
                for y in by..(by + 8).min(h) {
                    for x in bx..(bx + 8).min(w) {
                        sum += u32::from(clean[y * w + x]);
                        cnt += 1;
                    }
                }
                #[allow(clippy::cast_possible_truncation)]
                let m = (sum / cnt.max(1)) as u8;
                for y in by..(by + 8).min(h) {
                    for x in bx..(bx + 8).min(w) {
                        blocky[y * w + x] = m;
                    }
                }
            }
        }
        let mut t = FlowTracker::new(w, h);
        let s_clean = t.push_frame(&clean, 0.0, false);
        let s_blocky = t.push_frame(&blocky, 0.0, false);
        assert!(
            s_blocky.digital_artifacts > s_clean.digital_artifacts + 0.35,
            "8x8 blocking should strongly raise digital_artifacts ({} vs {})",
            s_blocky.digital_artifacts,
            s_clean.digital_artifacts
        );
        assert!(
            s_blocky.digital_artifacts >= 0.45,
            "expected strong digital artifact score, got {}",
            s_blocky.digital_artifacts
        );
    }

    #[test]
    fn horizontal_line_tear_raises_analog_tear_without_corrupting_shake() {
        let (w, h) = (320, 180);
        let mut tracker = FlowTracker::new(w, h);
        let mut samples = Vec::new();
        for i in 0..12i32 {
            let mut frame = shifted_scene(w, h, (i * 4) as isize, 0);
            // Inject horizontal sync tear on rows 60..76 (shifted by +8px) on frames 4..8.
            if (4..8).contains(&i) {
                for y in 60..76 {
                    let row_copy = frame[y * w..(y + 1) * w].to_vec();
                    for x in 0..w {
                        frame[y * w + x] = row_copy[(x + w - 8) % w];
                    }
                }
            }
            samples.push(tracker.push_frame(&frame, f64::from(i) / 6.0, true));
        }
        let torn_slice = &samples[4..8];
        let peak_tear = torn_slice
            .iter()
            .filter_map(|s| s.artifact_detail.line_tear)
            .fold(0.0_f32, f32::max);
        let max_shake = torn_slice.iter().map(|s| s.shake).fold(0.0_f32, f32::max);
        assert!(
            peak_tear >= 0.25,
            "expected line tear detection, got {peak_tear}"
        );
        assert!(
            max_shake <= 0.30,
            "horizontal line tear must not fabricate camera shake: {max_shake}"
        );
    }

    #[test]
    fn smooth_flight_interrupted_by_rf_snow_has_no_false_crash_while_real_tumble_triggers_impact() {
        let (w, h) = (320, 180);

        // Fixture 1: Smooth flight interrupted by a 1-second RF snow burst -> ZERO false impacts!
        let mut t1 = FlowTracker::new(w, h);
        let mut s1 = Vec::new();
        let flat = vec![128u8; w * h];
        for i in 0..24i32 {
            let frame = if (10..15).contains(&i) {
                add_noise(&flat, 36.0, (i as u64 + 1) * 4099)
            } else {
                shifted_scene(w, h, (i * 5) as isize, i as isize)
            };
            s1.push(t1.push_frame(&frame, f64::from(i) / 6.0, true));
        }
        let r1 = build_clip_analysis(4.0, &s1);
        assert!(
            r1.impact_times.is_empty(),
            "RF snow burst mid-flight must NOT trigger false crash impacts: {:?}",
            r1.impact_times
        );
        assert!(
            r1.max_artifacts.unwrap_or(0.0) >= 0.70,
            "RF snow burst must register on artifacts axis"
        );

        // Fixture 2: Smooth flight -> violent alternating camera tumble -> stationary rest -> REAL impact!
        let mut t2 = FlowTracker::new(w, h);
        let mut s2 = Vec::new();
        let mut x_pos = 0isize;
        let mut y_pos = 0isize;
        for i in 0..30i32 {
            if i < 12 {
                x_pos += 8;
                y_pos += 2;
            } else if i < 20 {
                // Violent direction reversals (physical camera impact / tumble!)
                let dir = if i % 2 == 0 { 1 } else { -1 };
                x_pos += dir * 24;
                y_pos += -dir * 14;
            }
            // i >= 20: stationary rest
            let frame = shifted_scene(w, h, x_pos, y_pos);
            s2.push(t2.push_frame(&frame, f64::from(i) / 6.0, true));
        }
        let r2 = build_clip_analysis(5.0, &s2);
        assert!(
            !r2.impact_times.is_empty(),
            "genuine violent tumble must detect impact: {:?}",
            r2.segments
        );
        assert!(
            r2.impact_times.iter().all(|&t| (1.6..=3.8).contains(&t)),
            "impacts should fall in tumble window: {:?}",
            r2.impact_times
        );
        let cin = SelectLens::CinematicSmooth.filter().extract_moments(&r2);
        assert!(
            !cin.is_empty() && cin.iter().all(|m| m.end_s <= 2.3),
            "CinematicSmooth should pick only smooth flight: {cin:?}; segs[0..6]={:#?}",
            &r2.segments[..6]
        );
        let stat = SelectLens::StaticClean.filter().extract_moments(&r2);
        assert!(
            !stat.is_empty() && stat.iter().all(|m| m.start_s >= 3.2),
            "StaticClean should pick only motionless tail: {stat:?}"
        );
    }

    #[test]
    fn identical_flat_frames_have_zero_motion_not_tie_break_artifact() {
        let (w, h) = (320, 180);
        let flat = vec![100u8; w * h];
        let mut t = FlowTracker::new(w, h);
        let _ = t.push_frame(&flat, 0.0, true);
        let s = t.push_frame(&flat, 1.0 / 6.0, true);
        assert!(
            s.motion_speed <= 1e-4,
            "identical flat frames must have 0 motion, got {}",
            s.motion_speed
        );
    }

    /// Stamps realistic Betaflight-style white-with-black-outline OSD bars (top/bottom telemetry
    /// plus a central crosshair + horizon ticks) onto a 320×180 frame.
    fn stamp_betaflight_osd(frame: &mut [u8], w: usize, h: usize) {
        let mut draw_glyph_box = |x0: usize, y0: usize, gw: usize, gh: usize| {
            for y in y0..(y0 + gh).min(h) {
                for x in x0..(x0 + gw).min(w) {
                    let border = x == x0 || x + 1 == x0 + gw || y == y0 || y + 1 == y0 + gh;
                    let stroke = (x - x0) % 3 == 1 || (y - y0) % 3 == 1;
                    frame[y * w + x] = if border {
                        10
                    } else if stroke {
                        245
                    } else {
                        15
                    };
                }
            }
        };
        // Top telemetry row, bottom voltage/timer/RSSI row, and center crosshair/horizon!
        for c in 0..8 {
            draw_glyph_box(24 + c * 34, 18, 22, 12);
            draw_glyph_box(24 + c * 34, h - 32, 22, 12);
        }
        // Center crosshair + side artificial horizon ticks
        draw_glyph_box(w / 2 - 14, h / 2 - 5, 28, 10);
        draw_glyph_box(w / 2 - 58, h / 2 - 16, 12, 32);
        draw_glyph_box(w / 2 + 46, h / 2 - 16, 12, 32);
    }

    #[test]
    fn betaflight_osd_does_not_make_moving_flight_look_static_or_rescue_blurry_focus() {
        let (w, h) = (320, 180);

        // 1. Crisp moving flight WITH heavy Betaflight OSD overlay -> MUST still measure smooth
        //    motion (NOT static!) and low shake!
        let mut t_move = FlowTracker::new(w, h);
        let mut s_move = Vec::new();
        for i in 0..18i32 {
            let mut frame = shifted_scene(w, h, (i * 8) as isize, (i * 2) as isize);
            stamp_betaflight_osd(&mut frame, w, h);
            s_move.push(t_move.push_frame(&frame, f64::from(i) / 6.0, true));
        }
        let steady = &s_move[6..16];
        let mean_motion = steady.iter().map(|s| s.motion_speed).sum::<f32>() / steady.len() as f32;
        let mean_shake = steady.iter().map(|s| s.shake).sum::<f32>() / steady.len() as f32;
        assert!(
            mean_motion >= 0.18,
            "Betaflight OSD hijacked moving flight as static! mean_motion={mean_motion}"
        );
        assert!(
            mean_shake <= 0.28,
            "Betaflight OSD caused false shake during smooth flight: mean_shake={mean_shake}"
        );

        // 2. Heavily blurred moving scene WITH razor-sharp static Betaflight OSD -> OSD must NOT
        //    rescue focus into looking crisp!
        let mut t_blur = FlowTracker::new(w, h);
        let mut s_blur = Vec::new();
        for i in 0..18i32 {
            let mut frame = blur_img(
                &shifted_scene(w, h, (i * 8) as isize, (i * 2) as isize),
                w,
                h,
                8,
            );
            stamp_betaflight_osd(&mut frame, w, h);
            s_blur.push(t_blur.push_frame(&frame, f64::from(i) / 6.0, true));
        }
        let crisp_focus = s_move[10..16].iter().map(|s| s.sharpness).sum::<f32>() / 6.0;
        let blur_focus = s_blur[10..16].iter().map(|s| s.sharpness).sum::<f32>() / 6.0;
        assert!(
            crisp_focus > blur_focus + 0.15,
            "static Betaflight OSD rescued blurry scene focus! crisp={crisp_focus}, blur_with_osd={blur_focus}"
        );
    }
}
