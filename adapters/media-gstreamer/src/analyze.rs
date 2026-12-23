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
    ActivityKind, ArtifactBreakdown, CLIP_QUALITY_VERSION, ClipAnalysis, ClipAnalysisSummary,
    QualityBand, SegmentConfidence, SegmentDynamics, SegmentObservation, UnobservableReason,
};

use crate::analyze_dsp::{
    NativeFrame, SimilarityModel, analyze_artifacts, measure_robust_exposure,
    measure_structural_focus, percentile_sorted, ramp,
};
use crate::analyze_flow::{MicroPairEstimate, PersistentFlowTracker, SceneActivity};
use crate::{ct, discover};

/// Analysis working width for luma focus, exposure, and impulse cleaning.
const SAMPLE_WIDTH: u32 = 320;
/// Maximum sampled frames per clip (up to 6 min continuous: 6 fps <=60s, 3 fps <=270s, 2 fps <=360s).
const MAX_SAMPLES: usize = 850;
/// Duration threshold (seconds) up to which we run full continuous sequential analysis.
const SEQUENTIAL_MAX_DUR_S: f64 = 360.0;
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
    /// Analytical translation fit uncertainty (grid px) and conditioning flags from persistent flow.
    pub fit_sigma_px: f32,
    pub scale_observable: bool,
    pub effective_anchors: f32,
    pub lr_disagree_px: f32,
    pub camera_uncertain: bool,
    pub unobservable_reason: Option<UnobservableReason>,
    pub switched_background: bool,
    pub screen_locked_frac: f32,
    pub travel_evidence: f32,
    pub scene: SceneActivity,
    /// Native-rate micro-pair velocity (`frame(t)` -> `frame(t + Δt_native)`) for zero-aliasing
    /// tremor (>4 Hz), cadence invariance (59s vs 61s), and fast FPV rescue.
    pub micro: MicroPairEstimate,
    pub flow_gw: usize,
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

    let is_sparse = dur > SEQUENTIAL_MAX_DUR_S;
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

    let (samples, _lens) = if dur <= SEQUENTIAL_MAX_DUR_S {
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
    let step_s = if dur <= 60.0 {
        1.0 / 6.0
    } else if dur <= 270.0 {
        1.0 / 3.0
    } else {
        0.5
    };
    // Pull native frames directly (discarding non-selected frames by PTS in Rust with zero pixel
    // touch!) so we can grab a cheap native **micro-pair** (`frame(t + Δt_native)`) right after
    // each analysis tick — zero extra decode cost, eliminates 3–12 Hz tremor aliasing, enforces
    // 59s-vs-61s cadence invariance, and tracks fast FPV maneuvers cleanly!
    let desc = "filesrc name=src ! decodebin ! videoconvert ! \
                video/x-raw,format=I420 ! appsink name=sink sync=false max-buffers=4";
    let pipeline = gst::parse::launch(desc)?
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
    let mut samples: Vec<FrameSample> = Vec::new();
    let mut next_tick_s: Option<f64> = None;
    let mut want_micro_pair = false;
    let mut micro_base_t = 0.0_f64;
    let mut raw_idx = 0usize;

    while samples.len() < MAX_SAMPLES {
        let Some(sample) = sink.try_pull_sample(ct(Duration::from_secs(15))) else {
            break;
        };
        let Some(buf) = sample.buffer() else {
            continue;
        };
        #[allow(clippy::cast_precision_loss)]
        let time_s = buf
            .pts()
            .map_or(raw_idx as f64 / 30.0, |t| t.nseconds() as f64 / 1e9);
        raw_idx += 1;

        let is_tick = next_tick_s.is_none_or(|nt| time_s >= nt);
        let dt_micro = time_s - micro_base_t;
        let is_micro = !is_tick && want_micro_pair && (0.010..=0.090).contains(&dt_micro);
        if !is_tick && !is_micro {
            // Skip unselected native frame without mapping/touching pixels!
            continue;
        }

        let Some(caps) = sample.caps() else {
            continue;
        };
        let Ok(map) = buf.map_readable() else {
            continue;
        };
        let Some(frame) = decode_sample_frame(&map, caps) else {
            continue;
        };

        if is_tick {
            samples.push(tracker.push_native_frame(&frame, time_s, true));
            micro_base_t = time_s;
            want_micro_pair = true;
            next_tick_s = Some(time_s + step_s - 0.004);
        } else if is_micro {
            want_micro_pair = false;
            let prefer_fresh = samples.last().is_some_and(|s| {
                s.camera_uncertain
                    || (s.inlier_count <= 14
                        && s.scene.activity >= 0.60
                        && s.vel_tx.hypot(s.vel_ty) < 0.035)
            });
            let prev_rigid = recent_rigid_lock(&samples);
            #[allow(clippy::cast_possible_truncation)]
            let mp = tracker.observe_micro_pair(&frame, dt_micro as f32, prefer_fresh);
            if let Some(last) = samples.last_mut()
                && apply_micro_pair(last, mp, prev_rigid)
            {
                tracker.note_micro_pair_motion(last.artifact_detail.signal_loss.unwrap_or(0.0));
            }
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok((samples, tracker.finish_lens_signal()))
}

/// For long clips (>3 min), seeks to 45 evenly spaced timestamps and decodes a 5-tick burst
/// (~6 fps + native micro-pairs, ~0.83s per burst) so path-domain shake & tremor work identically!
fn sample_paired_bursts(
    src: &Path,
    aw: usize,
    ah: usize,
    dur: f64,
) -> Result<(
    Vec<FrameSample>,
    Option<tapelib_analysis::lens::VisualLensSignal>,
)> {
    let desc = "filesrc name=src ! decodebin ! videoconvert ! \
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

    let bursts = 64usize;
    let ticks_per_burst = 5u32;
    let tick_step_s = 1.0 / 6.0;
    #[allow(clippy::cast_precision_loss)]
    let step_s = dur / bursts as f64;
    let mut tracker = FlowTracker::new(aw, ah);
    let mut samples: Vec<FrameSample> = Vec::with_capacity(bursts * ticks_per_burst as usize);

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
        let mut ticks = 0u32;
        let mut next_tick_s: Option<f64> = None;
        let mut want_micro = false;
        let mut micro_base_t = t;
        let mut pulled = 0u32;
        while ticks < ticks_per_burst && pulled < 90 {
            let Some(sample) = sink.try_pull_sample(ct(Duration::from_secs(15))) else {
                break;
            };
            pulled += 1;
            let Some(buf) = sample.buffer() else {
                continue;
            };
            #[allow(clippy::cast_precision_loss)]
            let ts = buf
                .pts()
                .map_or(t + f64::from(pulled) / 30.0, |p| p.nseconds() as f64 / 1e9);
            let is_tick = next_tick_s.is_none_or(|nt| ts >= nt);
            let dt_micro = ts - micro_base_t;
            let is_micro = !is_tick && want_micro && (0.010..=0.090).contains(&dt_micro);
            if !is_tick && !is_micro {
                continue;
            }
            let Some(caps) = sample.caps() else {
                continue;
            };
            let Ok(map) = buf.map_readable() else {
                continue;
            };
            let Some(frame) = decode_sample_frame(&map, caps) else {
                continue;
            };
            if is_tick {
                samples.push(tracker.push_native_frame(&frame, ts, ticks > 0));
                ticks += 1;
                micro_base_t = ts;
                want_micro = true;
                next_tick_s = Some(ts + tick_step_s - 0.004);
            } else if is_micro {
                want_micro = false;
                let prefer_fresh = samples.last().is_some_and(|s| {
                    s.camera_uncertain
                        || (s.inlier_count <= 14
                            && s.scene.activity >= 0.60
                            && s.vel_tx.hypot(s.vel_ty) < 0.035)
                });
                let prev_rigid = recent_rigid_lock(&samples);
                #[allow(clippy::cast_possible_truncation)]
                let mp = tracker.observe_micro_pair(&frame, dt_micro as f32, prefer_fresh);
                if let Some(last) = samples.last_mut()
                    && apply_micro_pair(last, mp, prev_rigid)
                {
                    tracker.note_micro_pair_motion(last.artifact_detail.signal_loss.unwrap_or(0.0));
                }
            }
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    Ok((samples, tracker.finish_lens_signal()))
}

/// Returns true when the shot achieved genuine post-warmup **macro** rigid background lock
/// (`idx >= 3`, `inlier_count >= 4`, `confidence.motion >= 0.32`) within the last `1.15 s` —
/// bridging short macro dips (e.g. thin window frame during bump/zoom onset) without EVER
/// allowing warmup frame `fidx <= 2` or an infinite micro-only chain to rescue full-frame
/// chaotic water!
fn recent_rigid_lock(samples: &[FrameSample]) -> bool {
    let n = samples.len();
    if n < 4 || !samples[n - 1].contiguous {
        return false;
    }
    let cur_t = samples[n - 1].time_s;
    let mut i = n - 1;
    while i > 3 {
        i -= 1;
        let p = &samples[i];
        if (cur_t - p.time_s) > 1.15 {
            break;
        }
        if !p.camera_uncertain && p.inlier_count >= 4 && p.confidence.motion >= 0.32 {
            return true;
        }
        if !p.contiguous {
            break;
        }
    }
    false
}

/// Attaches a native micro-pair velocity measurement to its owning [`FrameSample`] and rescues
/// fast 3D FPV flight, sudden camera bumps, or screen-locked overlay hijacks (e.g. Betaflight
/// OSD locking a 1/6s macro step at `(0,0)` during fast yaw turns while the native 1/60s
/// micro-pair tracks the rigid moving world cleanly across the whole frame!).
///
/// Returns `true` when the micro-pair proved verified rigid camera motion (`|v| >= 0.15 fw/s`),
/// signalling [`FlowTracker::note_micro_pair_motion`] to update the persistent 2D-glyph OSD mask.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn apply_micro_pair(sample: &mut FrameSample, mp: MicroPairEstimate, prev_rigid: bool) -> bool {
    sample.micro = mp;

    // If BOTH macro and micro trackers find zero rigid anchors on heavy broadband RF snow or
    // severe analog corruption, classify the frame as `SignalLoss` rather than `TooFast`/`Nonrigid`
    // so dead RF static never fires a false crash impact!
    if sample.camera_uncertain
        && sample.inlier_count == 0
        && mp.confidence < 0.20
        && (sample.artifact_detail.snow.unwrap_or(0.0) >= 0.58 || sample.analog_artifacts >= 0.80)
    {
        sample.unobservable_reason = Some(UnobservableReason::SignalLoss);
        return false;
    }

    let max_hist_diff = if sample.dt_s > 0.25 { 0.85 } else { 0.50 };
    if sample.hist_diff > max_hist_diff
        || sample.artifact_detail.signal_loss.unwrap_or(0.0) >= 0.50
        || mp.confidence < 0.40
    {
        return false;
    }

    let mp_speed = mp.vel_tx.hypot(mp.vel_ty).max(0.35 * mp.vel_rot.abs());

    // Case 0: Screen-locked overlay hijack (e.g. unmasked Betaflight OSD / HUD text holding
    // 5–14 macro tracks at `(0,0)` during a fast turn while >= 60% of the frame moves rigidly!).
    let macro_speed = sample.vel_tx.hypot(sample.vel_ty);
    let overlay_hijack = !sample.camera_uncertain
        && macro_speed < 0.035
        && sample.vel_rot.abs() < 0.08
        && sample.inlier_count <= 14
        && sample.scene.activity >= 0.62
        && mp.inlier_count >= 12
        && mp.distinct_cells >= 5
        && mp.inlier_frac >= 0.55
        && mp.med_ncc >= 0.80
        && mp.med_res_px <= 0.45
        && mp.periodic_frac < 0.20
        && mp_speed >= 0.22;

    if overlay_hijack {
        sample.vel_tx = mp.vel_tx;
        sample.vel_ty = mp.vel_ty;
        sample.vel_rot = mp.vel_rot;
        sample.vel_zoom = mp.vel_zoom;
        sample.fit_sigma_px = mp.fit_sigma_px;
        sample.effective_anchors = (mp.inlier_count as f32).max(sample.effective_anchors);
        sample.lr_disagree_px = mp.med_res_px;
        sample.confidence.motion = (mp.confidence * 0.85).clamp(0.45, 0.90);
        sample.confidence.shake = sample.confidence.motion;
        return true;
    }

    let rescue_candidate = matches!(
        sample.unobservable_reason,
        Some(UnobservableReason::TooFast | UnobservableReason::Nonrigid)
    );
    if !rescue_candidate {
        return false;
    }

    // 1. Fast / 3D rigid motion rescue (indoor FPV forward flight, fast turns, violent bumps):
    let toofast_rescue = sample.unobservable_reason == Some(UnobservableReason::TooFast)
        && mp.inlier_count >= 5
        && mp.distinct_cells >= 3
        && mp.med_ncc >= 0.70
        && mp.med_res_px <= 0.65
        && mp.periodic_frac < 0.35;

    let fast_rigid_rescue = toofast_rescue
        || (mp.inlier_count >= 10
            && mp.distinct_cells >= 4
            && mp.inlier_frac >= 0.45
            && mp.med_ncc >= 0.80
            && mp.med_res_px <= 0.50
            && mp.periodic_frac < 0.30
            && (mp.disp_px >= 0.85
                || mp.vel_tx.hypot(mp.vel_ty) >= 0.15
                || mp.vel_rot.abs() >= 0.35
                || mp.vel_zoom.abs() >= 0.35));

    // 2. Thin-border continuity bridge (e.g. single window frame around ocean on C0291):
    //    if the shot had verified rigid lock within the last 1–2 ticks and the micro-pair locks
    //    tightly across >= 3 cells, bridge across the macro dip so path-domain shake & zoom stay
    //    unbroken (never fires on full-frame chaotic water, which lacks prior rigid lock!).
    //    Allow higher frame-wide `periodic_frac` (< 0.55) when the winning rigid inliers themselves
    //    are ultra-crisp (`med_ncc >= 0.85, med_res_px <= 0.28`), because ocean waves filling 80%
    //    of a window inflate frame-wide `periodic_frac` without hurting the rigid window corners.
    let continuity_bridge = prev_rigid
        && mp.inlier_count >= 5
        && mp.distinct_cells >= 3
        && ((mp.med_ncc >= 0.82 && mp.med_res_px <= 0.38 && mp.periodic_frac < 0.25)
            || (mp.med_ncc >= 0.85 && mp.med_res_px <= 0.28 && mp.periodic_frac < 0.55));

    if fast_rigid_rescue || continuity_bridge {
        sample.vel_tx = mp.vel_tx;
        sample.vel_ty = mp.vel_ty;
        sample.vel_rot = mp.vel_rot;
        sample.vel_zoom = mp.vel_zoom;
        if mp.inlier_count >= 8 && mp.distinct_cells >= 4 && sample.scene.activity < 0.30 {
            sample.d_ln_zoom = (mp.vel_zoom * sample.dt_s as f32).clamp(-0.35, 0.35);
            sample.scale_observable = true;
        }
        sample.fit_sigma_px = mp.fit_sigma_px;
        sample.effective_anchors = (mp.inlier_count as f32).max(sample.effective_anchors);
        sample.lr_disagree_px = mp.med_res_px;
        sample.camera_uncertain = false;
        sample.unobservable_reason = None;
        sample.confidence.motion = (mp.confidence * 0.85).clamp(0.35, 0.90);
        sample.confidence.shake = sample.confidence.motion;
        return mp_speed >= 0.15 && mp.inlier_count >= 10 && mp.distinct_cells >= 4;
    }
    false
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
    prev_prev_clean_y: Option<Vec<u8>>,
    prev_time_s: Option<f64>,
    prev_signal_loss: f32,
    /// Per-pixel persistence score for detecting static FPV OSD overlays during moving flight.
    osd_accum: Vec<u8>,
    osd_mask: Vec<bool>,
    /// Rolling reliable chroma magnitude baseline for color-dropout detection.
    chroma_baseline: Option<f32>,
    /// Short sliding window of reliable camera velocity vectors for causal preview shake.
    traj: VecDeque<TrajPoint>,
    /// Cached active content rect `(x0, y0, w, h)` after removing black pillarbox/letterbox bars
    /// so micro-pairs and macro steps always crop the exact same pixels.
    active_crop: Option<(usize, usize, usize, usize)>,
    /// Multi-frame persistent-anchor camera estimator (adaptive corners + NCC + cycle check).
    persistent: PersistentFlowTracker,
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
            prev_prev_clean_y: None,
            prev_time_s: None,
            prev_signal_loss: 0.0,
            osd_accum: vec![0; aw * ah],
            osd_mask: vec![false; aw * ah],
            chroma_baseline: None,
            traj: VecDeque::with_capacity(TRAJ_HISTORY_MAX),
            active_crop: None,
            persistent: PersistentFlowTracker::new(gw, gh),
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
        self.prev_prev_clean_y = None;
        self.prev_clean_y = None;
        self.prev_time_s = None;
        self.traj.clear();
        self.persistent.reset();
    }

    /// Updates the persistent 2D-glyph OSD mask after a native micro-pair proves strong rigid
    /// camera motion (e.g. fast indoor FPV flight or OSD-hijacked yaw turn), so Betaflight /
    /// HUD overlays get masked immediately instead of starving the macro tracker.
    pub fn note_micro_pair_motion(&mut self, signal_loss: f32) {
        if signal_loss < 0.45
            && let (Some(prev_cy), Some(curr_cy)) = (&self.prev_prev_clean_y, &self.prev_clean_y)
        {
            update_osd_mask_if_scene_changed(
                prev_cy,
                curr_cy,
                self.aw,
                self.ah,
                &mut self.osd_accum,
                &mut self.osd_mask,
            );
        }
    }

    /// Tracks locked active anchors across an adjacent native frame (`Δt_native ≈ 1/24–1/60 s`)
    /// without running expensive artifact/focus/exposure pipelines or full hypothesis search.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    pub fn observe_micro_pair(
        &self,
        frame: &NativeFrame<'_>,
        dt_s: f32,
        prefer_fresh: bool,
    ) -> MicroPairEstimate {
        let Some(base_grid) = &self.prev_grid else {
            return MicroPairEstimate::default();
        };
        if self.prev_signal_loss >= 0.55 || frame.w < 16 || frame.h < 16 {
            return MicroPairEstimate::default();
        }
        let cropped = if let Some((cx0, cy0, cw, ch)) = self.active_crop {
            frame.crop_rect(cx0, cy0, cw, ch)
        } else {
            *frame
        };
        // Fast direct downsample from active native Y into `gw × gh` flow grid.
        let mut next_grid = vec![0u8; self.gw * self.gh];
        for gy in 0..self.gh {
            let y0 = gy * cropped.h / self.gh;
            let y1 = ((gy + 1) * cropped.h / self.gh).max(y0 + 1).min(cropped.h);
            for gx in 0..self.gw {
                let x0 = gx * cropped.w / self.gw;
                let x1 = ((gx + 1) * cropped.w / self.gw).max(x0 + 1).min(cropped.w);
                let mut sum = 0.0_f32;
                let mut cnt = 0u32;
                for y in y0..y1 {
                    let row = y * cropped.y_stride;
                    for x in x0..x1 {
                        let raw = f32::from(cropped.y[row + x]);
                        let v = if cropped.limited_range {
                            ((raw - 16.0) * (255.0 / 219.0)).clamp(0.0, 255.0)
                        } else {
                            raw
                        };
                        sum += v;
                        cnt += 1;
                    }
                }
                next_grid[gy * self.gw + gx] =
                    (sum / cnt.max(1) as f32).round().clamp(0.0, 255.0) as u8;
            }
        }
        // Reject micro-pairs straddling a camera flash strobe or sudden lens blackout.
        let n_px = (self.gw * self.gh).max(1) as f32;
        let mean_base = base_grid.iter().map(|&v| f32::from(v)).sum::<f32>() / n_px;
        let mean_next = next_grid.iter().map(|&v| f32::from(v)).sum::<f32>() / n_px;
        if mean_base < 18.0 || mean_next < 18.0 || (mean_next - mean_base).abs() > 24.0 {
            return MicroPairEstimate::default();
        }
        let osd_grid = downsample_bool_mask(&self.osd_mask, self.aw, self.ah, self.gw, self.gh);
        self.persistent.track_micro_pair(
            base_grid,
            &next_grid,
            &self.prev_corrupt_grid,
            &osd_grid,
            0.0,
            dt_s,
            prefer_fresh,
        )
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
        // Stage 0: Zero-copy active viewport crop (eliminates 4:3 pillarbox & 2.39:1 letterbox
        // matte bars before artifact, exposure, focus, OSD, and optical-flow analysis!).
        let crop_rect = frame.detect_active_rect();
        // Stabilize active crop when a momentary dark frame shrinks it, but immediately release
        // back to full frame if a later shot/chapter fills more of the frame!
        let use_rect = match self.active_crop {
            Some(prev) if prev.2 < frame.w || prev.3 < frame.h => {
                if crop_rect.2 > prev.2 + 8 || crop_rect.3 > prev.3 + 8 {
                    crop_rect
                } else if crop_rect.2 >= prev.2.saturating_sub(16)
                    && crop_rect.3 >= prev.3.saturating_sub(16)
                {
                    prev
                } else {
                    crop_rect
                }
            }
            _ => crop_rect,
        };
        if use_rect.2 < frame.w || use_rect.3 < frame.h {
            self.active_crop = Some(use_rect);
        } else {
            self.active_crop = None;
        }
        let active_frame = frame.crop_rect(use_rect.0, use_rect.1, use_rect.2, use_rect.3);

        // Stage A: Native-resolution artifact analysis + cleaned analysis-sized luma + masks.
        let art = analyze_artifacts(
            &active_frame,
            self.aw,
            self.ah,
            self.chroma_baseline,
            &self.osd_mask,
        );
        let signal_loss = art.detail.signal_loss.unwrap_or(0.0);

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

        // Build downsampled flow grid + mapped row-corruption & OSD masks.
        // On interlaced 480i/576i footage (`combing >= 0.30`), downsample a single field (even rows)
        // so field blending never creates double-edges that break patch matching!
        let single_field = art.detail.combing.unwrap_or(0.0) >= 0.30;
        let grid = downsample_box(
            &art.clean_y,
            self.aw,
            self.ah,
            self.gw,
            self.gh,
            single_field,
        );
        let corrupt_grid = map_row_mask(&art.corrupt_rows, self.gh);
        let osd_grid = downsample_bool_mask(&self.osd_mask, self.aw, self.ah, self.gw, self.gh);

        let dt_s = self
            .prev_time_s
            .map_or(0.167, |t0| (time_s - t0).clamp(0.02, 2.0));
        let monotonic_dt = self
            .prev_time_s
            .is_some_and(|t0| time_s > t0 + 0.005 && time_s - t0 <= 1.2);
        let contiguous = allow_continuity && monotonic_dt && self.prev_grid.is_some();

        // Compute exposure first so `hist` is ready for cut detection alongside persistent flow.
        let (exposure, mean_luma, shadow_clip, highlight_clip, contrast, hist, conf_exp) =
            measure_robust_exposure(
                &art.clean_y,
                self.aw,
                self.ah,
                &art.corrupt_rows,
                signal_loss,
            );

        let mut verified_camera_moved = false;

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
            fit_sigma_px,
            scale_observable,
            effective_anchors,
            lr_disagree_px,
            camera_uncertain,
            unobservable_reason,
            switched_background,
            screen_locked_frac,
            travel_evidence,
            scene,
            flow_jerk,
            shake,
            impact_evidence,
            conf_motion,
            conf_shake,
        ) = if !contiguous || signal_loss >= 0.65 || self.prev_signal_loss >= 0.65 {
            if !contiguous {
                self.traj.clear();
                if signal_loss < 0.65 {
                    self.persistent.seed_first_frame(
                        &grid,
                        &corrupt_grid,
                        &osd_grid,
                        art.noise_sigma,
                    );
                } else {
                    self.persistent.reset();
                }
            } else if signal_loss >= 0.65 {
                self.traj.clear();
                // Let `persistent.step` handle brief 1–2 frame RF dropout retention!
                if let Some(prev_g) = &self.prev_grid {
                    let _ = self.persistent.step(
                        prev_g,
                        &grid,
                        &self.prev_corrupt_grid,
                        &corrupt_grid,
                        &osd_grid,
                        art.noise_sigma,
                        signal_loss,
                    );
                }
            } else {
                // Recovering on the first clean frame after signal loss: re-seed tracker cleanly
                // so stale RF snow frames never pollute 3-step cycle consistency!
                self.traj.clear();
                self.persistent
                    .seed_first_frame(&grid, &corrupt_grid, &osd_grid, art.noise_sigma);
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
            let reason = if signal_loss >= 0.55 || self.prev_signal_loss >= 0.55 {
                Some(UnobservableReason::SignalLoss)
            } else {
                None
            };
            (
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                false,
                0.0,
                0.0,
                true,
                reason,
                false,
                0.0,
                0.0,
                SceneActivity::default(),
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
            )
        } else if let (Some(prev_g), Some(prev_h)) = (&self.prev_grid, &self.prev_hist) {
            let hist_diff: f32 = hist
                .iter()
                .zip(prev_h.iter())
                .map(|(a, b)| (a - b).abs())
                .sum();

            let pres = self.persistent.step(
                prev_g,
                &grid,
                &self.prev_corrupt_grid,
                &corrupt_grid,
                &osd_grid,
                art.noise_sigma,
                signal_loss,
            );
            let flow = &pres.flow;
            self.lens.observe_frame(
                &art.clean_y,
                self.aw,
                self.ah,
                &art.corrupt_rows,
                &self.osd_mask,
                signal_loss,
                Some(flow),
                self.gw,
                self.gh,
            );

            if pres.camera_uncertain || flow.confidence < 0.25 {
                self.traj.clear();
                let unc_conf = (flow.confidence * (1.0 - signal_loss)).clamp(0.0, 0.18);
                (
                    hist_diff,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    flow.inlier_frac,
                    flow.inlier_count,
                    flow.incoherence_px,
                    0.0,
                    0.0,
                    0.0,
                    pres.fit_sigma_px,
                    false,
                    pres.effective_anchors,
                    pres.lr_disagree_px,
                    true,
                    pres.unobservable_reason
                        .or(Some(UnobservableReason::Nonrigid)),
                    pres.switched_background,
                    pres.screen_locked_frac,
                    0.0,
                    pres.scene,
                    0.0,
                    0.0,
                    0.0,
                    unc_conf,
                    unc_conf,
                )
            } else {
                let bg_disp_px = flow.model.tx.hypot(flow.model.ty);
                let bg_rot = flow.model.rotation_rad().abs();
                let bg_scale = flow.model.scale().ln().abs();
                if flow.confidence >= 0.45
                    && (bg_disp_px >= 1.5 || bg_rot >= 0.025 || bg_scale >= 0.025)
                {
                    verified_camera_moved = true;
                }

                let dt_f = dt_s as f32;
                let inv_w_dt = 1.0 / (self.gw as f32 * dt_f).max(1.0);
                let vel = model_reference_velocities(flow.model, self.gw, self.gh, dt_f);
                let rms_v = rms_velocity(&vel);
                let motion_speed = (rms_v / 0.70).clamp(0.0, 1.0);

                let v_tx = flow.model.tx * inv_w_dt;
                let v_ty = flow.model.ty * inv_w_dt;
                let scale = flow.model.scale().clamp(0.65, 1.55);
                let d_ln_zoom = scale.ln();
                let v_rot = flow.model.rotation_rad() / dt_f.max(0.02);
                let v_zoom = d_ln_zoom / dt_f.max(0.02);

                let (flow_jerk, traj_dev, conf_shake_traj) =
                    trajectory_shake(&self.traj, time_s, &vel);
                let anchor_gate = ramp(pres.effective_anchors, 3.5, 6.5);
                let shake = (ramp(traj_dev, 0.085, 0.42) * anchor_gate).clamp(0.0, 1.0);

                let delta_v = self
                    .traj
                    .back()
                    .map_or(0.0, |p| velocity_diff_rms(&vel, &p.vel));
                let impact_ev = if self.traj.len() >= 2
                    && flow.confidence >= 0.45
                    && pres.effective_anchors >= 5.0
                {
                    ramp(delta_v, 0.38, 0.85) * shake.max(flow_jerk) * anchor_gate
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
                    pres.fit_sigma_px,
                    pres.scale_observable,
                    pres.effective_anchors,
                    pres.lr_disagree_px,
                    false,
                    None,
                    pres.switched_background,
                    pres.screen_locked_frac,
                    pres.travel_evidence,
                    pres.scene,
                    flow_jerk,
                    shake,
                    impact_ev,
                    conf_motion,
                    conf_shake,
                )
            }
        } else {
            (
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0,
                0.0,
                0.0,
                0.0,
                0.0,
                1.0,
                false,
                0.0,
                0.0,
                true,
                None,
                false,
                0.0,
                0.0,
                SceneActivity::default(),
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
            )
        };

        // Update persistent screen-space OSD mask ONLY when verified rigid background camera
        // motion (`>= 1.5 px`) occurred, requiring 2D glyph corner contrast (never masks 1D
        // straight window jambs/sills or static shorelines!). Do NOT wipe out learned OSD pixels
        // during stationary hovers/pauses (`update_osd_mask_if_scene_changed` already decays any
        // pixel that stops being a static 2D glyph once the camera moves again!).
        if verified_camera_moved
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

        // Stage B1: Artifact-decoupled focus (uses up-to-date OSD mask so Betaflight glyphs never
        // rescue blurry focus while static shorelines on tripod lakes remain unmasked!).
        let (sharpness, conf_sharp) = measure_structural_focus(
            &art.clean_y,
            self.aw,
            self.ah,
            &art.corrupt_rows,
            &self.osd_mask,
            art.noise_sigma,
            signal_loss,
        );

        // Reset rolling chroma baseline across abrupt scene changes so cutting from a vivid
        // shot to a clean desaturated/Log shot never mimics analog colorburst dropout.
        if hist_diff > 0.55 && signal_loss < 0.35 && art.analog < 0.35 {
            self.chroma_baseline = art.chroma_p75;
        }
        self.prev_grid = Some(grid);
        self.prev_corrupt_grid = corrupt_grid;
        self.prev_hist = Some(hist);
        self.prev_prev_clean_y = self.prev_clean_y.take();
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
            fit_sigma_px,
            scale_observable,
            effective_anchors,
            lr_disagree_px,
            camera_uncertain,
            unobservable_reason,
            switched_background,
            screen_locked_frac,
            travel_evidence,
            scene,
            micro: MicroPairEstimate::default(),
            flow_gw: self.gw,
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
    // Precompute per-pixel horizontal & vertical contrast so a fast 5×5 neighborhood check
    // confirms 2D glyph structure (both horizontal AND vertical sharp edges nearby — true for
    // every stroke of Betaflight OSD text/crosshairs, FALSE for 1D straight window jambs/sills!).
    let mut h_edge = vec![0u8; w * h];
    let mut v_edge = vec![0u8; w * h];
    for y in 1..(h - 1) {
        let row = y * w;
        for x in 1..(w - 1) {
            let idx = row + x;
            let c = curr[idx];
            h_edge[idx] = c.abs_diff(curr[idx - 1]).max(c.abs_diff(curr[idx + 1]));
            v_edge[idx] = c.abs_diff(curr[idx - w]).max(c.abs_diff(curr[idx + w]));
        }
    }
    for y in 2..(h - 2) {
        let row = y * w;
        for x in 2..(w - 2) {
            let idx = row + x;
            let local_c = h_edge[idx].max(v_edge[idx]);
            let static_px = curr[idx].abs_diff(prev[idx]) <= 4;
            let mut is_2d_glyph = false;
            if local_c >= 40 && static_px {
                let mut max_h = 0u8;
                let mut max_v = 0u8;
                for dy in -2isize..=2 {
                    #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
                    let r = (y as isize + dy) as usize * w;
                    for dx in -2isize..=2 {
                        #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
                        let ni = r + (x as isize + dx) as usize;
                        max_h = max_h.max(h_edge[ni]);
                        max_v = max_v.max(v_edge[ni]);
                    }
                }
                is_2d_glyph = max_h >= 34 && max_v >= 34;
            }
            if is_2d_glyph {
                accum[idx] = accum[idx].saturating_add(3).min(24);
            } else {
                accum[idx] = accum[idx].saturating_sub(1);
            }
            if accum[idx] >= 6 {
                raw_osd[idx] = true;
            }
        }
    }
    dilate_osd_mask(&raw_osd, mask, w, h);
}

fn dilate_osd_mask(raw_osd: &[bool], mask: &mut [bool], w: usize, h: usize) {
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

fn downsample_box(
    src: &[u8],
    w: usize,
    h: usize,
    gw: usize,
    gh: usize,
    single_field: bool,
) -> Vec<u8> {
    let mut out = vec![0u8; gw * gh];
    let y_step = if single_field && h >= gh * 2 { 2 } else { 1 };
    for gy in 0..gh {
        let mut y0 = gy * h / gh;
        if y_step == 2 {
            y0 &= !1;
        }
        let y1 = ((gy + 1) * h / gh).max(y0 + 1).min(h);
        for gx in 0..gw {
            let x0 = gx * w / gw;
            let x1 = ((gx + 1) * w / gw).max(x0 + 1).min(w);
            let mut acc = 0u32;
            let mut cnt = 0u32;
            let mut y = y0;
            while y < y1 {
                let row = y * w;
                for x in x0..x1 {
                    acc += u32::from(src[row + x]);
                    cnt += 1;
                }
                y += y_step;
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

    // 1. Detect 1-sample and 2-sample camera flash / lightning strobes FIRST so they veto false
    //    cuts AND false shake/zoom spikes!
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
        } else if i + 2 < samples.len() {
            let after_l = samples[i + 2].mean_luma;
            if (cur_l - prev_l) > 0.20
                && (next_l - prev_l) > 0.20
                && (cur_l - after_l) > 0.20
                && (after_l - prev_l).abs() < 0.10
            {
                is_flash[i] = true;
                is_flash[i + 1] = true;
            }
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
            && prev.artifact_detail.signal_loss.unwrap_or(0.0) < 0.45
            && s.analog_artifacts < 0.45
            && prev.analog_artifacts < 0.45;
        let cut_hist_thr = if s.dt_s > 0.25 { 0.80 } else { 0.50 };
        let abrupt_jump =
            s.hist_diff > cut_hist_thr && (s.confidence.motion < 0.35 || s.inlier_count == 0);
        let prev_calm = i <= 1 || samples[i - 1].hist_diff < 0.22;
        let next_calm = i + 1 >= samples.len() || samples[i + 1].hist_diff < 0.22;
        if clean_sides && abrupt_jump && prev_calm && next_calm {
            is_cut[i] = true;
        }
    }

    // 3. Reconstruct time-varying zoom trajectories AND run cadence-invariant path-domain
    //    decomposition (`P(t) = S(t) + (P - S)` + native micro-pair tremor + directional mix)!
    let zoom_track = reconstruct_zoom_trajectory(samples, &is_cut, &is_flash);
    let decomposed = decompose_path_and_dynamics(samples, &is_cut, &is_flash, &zoom_track);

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
        let mut shake_vals: Vec<f32> = Vec::with_capacity(slice.len());
        let mut shake_peak = 0.0_f32;
        let mut jerk_peak = 0.0_f32;
        let mut motion_samples = 0u32;
        let mut uncertain_frames = 0u32;
        let mut unc_conf_sum = 0.0_f32;

        // Physical SegmentDynamics accumulators
        let mut move_speed_num = 0.0_f32;
        let mut dir_energy_sum = [0.0_f32; 5];
        let mut instab_sq_num = 0.0_f32;
        let mut instab_den = 0.0_f32;
        let mut band_energy_sum = [0.0_f32; 3];
        let mut peak_dev_fw = 0.0_f32;
        let mut act_sum = 0.0_f32;
        let mut act_cov_sum = 0.0_f32;
        let mut act_cnt = 0u32;
        let mut kind_counts = [0u32; 4]; // Static, Ambient, Subject, Mixed
        let mut locked_frac_sum = 0.0_f32;
        let mut reason_counts = [0u32; 5]; // Nonrigid, Featureless, TooFast, SignalLoss, Overlay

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
                act_sum += s.scene.activity;
                act_cov_sum += s.scene.coverage;
                act_cnt += 1;
                let ki = match s.scene.kind {
                    ActivityKind::Static => 0,
                    ActivityKind::Ambient => 1,
                    ActivityKind::Subject => 2,
                    ActivityKind::Mixed => 3,
                };
                kind_counts[ki] += 1;
                locked_frac_sum += s.screen_locked_frac;
            }
            let fd = decomposed[gidx];
            if s.contiguous && !s.camera_uncertain && s.confidence.motion >= 0.25 {
                let wm = s.confidence.motion;
                motion_num += fd.motion * wm;
                motion_den += wm;
                move_speed_num += fd.move_speed * wm;
                for (dst, &src) in dir_energy_sum.iter_mut().zip(fd.dir_energy.iter()) {
                    *dst += src * wm;
                }
                motion_samples += 1;

                if fd.conf_shake >= 0.25 {
                    let ws = fd.conf_shake;
                    shake_num += fd.shake * ws;
                    shake_den += ws;
                    shake_vals.push(fd.shake);
                    shake_peak = shake_peak.max(fd.shake);
                    jerk_peak = jerk_peak.max(fd.jerk);
                    instab_sq_num += fd.instab_pct * fd.instab_pct * ws;
                    instab_den += ws;
                    for (dst, &src) in band_energy_sum.iter_mut().zip(fd.band_energy.iter()) {
                        *dst += src * ws;
                    }
                    peak_dev_fw = peak_dev_fw.max(fd.peak_dev_fw);
                }

                if !impact
                    && s.artifact_detail.signal_loss.unwrap_or(0.0) < 0.50
                    && s.effective_anchors >= 4.5
                    && fd.impact_ev >= 0.45
                {
                    impact = true;
                    impact_times.push((s.time_s * 10.0).round() / 10.0);
                }
            } else if s.contiguous && s.camera_uncertain {
                uncertain_frames += 1;
                unc_conf_sum += s.confidence.motion;
                if let Some(reason) = s.unobservable_reason {
                    let ri = match reason {
                        UnobservableReason::Nonrigid => 0,
                        UnobservableReason::Featureless => 1,
                        UnobservableReason::TooFast => 2,
                        UnobservableReason::SignalLoss => 3,
                        UnobservableReason::Overlay => 4,
                    };
                    reason_counts[ri] += 1;
                    // Tracking-independent violence fallback: if a previously tracked shot suddenly
                    // collapses into TooFast + heavy activity spike, record crash impact & tumble!
                    if reason == UnobservableReason::TooFast
                        && s.artifact_detail.signal_loss.unwrap_or(0.0) < 0.50
                    {
                        if fd.shake >= 0.50 {
                            shake_peak = shake_peak.max(fd.shake);
                            shake_num += fd.shake * 0.55;
                            shake_den += 0.55;
                            shake_vals.push(fd.shake);
                            motion_samples = motion_samples.max(1);
                        }
                        if !impact && fd.impact_ev >= 0.55 {
                            impact = true;
                            shake_peak = shake_peak.max(fd.impact_ev);
                            impact_times.push((s.time_s * 10.0).round() / 10.0);
                        }
                    }
                }
            }
        }

        let (motion, conf_motion) = if motion_den > 0.0 {
            (
                (motion_num / motion_den).clamp(0.0, 1.0),
                (motion_den / len_f).clamp(0.0, 1.0),
            )
        } else if uncertain_frames > 0 {
            (0.0, (unc_conf_sum / len_f).clamp(0.0, 0.18))
        } else {
            (0.0, 0.0)
        };
        let (shake, conf_shake) = if shake_den > 0.0 && motion_samples > 0 {
            let mean_s = shake_num / shake_den;
            shake_vals.sort_by(f32::total_cmp);
            let p90_s = percentile_sorted(&shake_vals, 0.90);
            let combined = (0.65 * mean_s + 0.35 * p90_s).clamp(0.0, 1.0);
            let final_s = if impact {
                combined.max(shake_peak)
            } else {
                combined
            };
            (final_s, (shake_den / len_f).clamp(0.0, 1.0))
        } else if impact {
            (shake_peak.clamp(0.0, 1.0), 0.50)
        } else if uncertain_frames > 0 {
            (0.0, (unc_conf_sum / len_f).clamp(0.0, 0.18))
        } else {
            (0.0, 0.0)
        };

        let move_speed = if motion_den > 0.0 {
            ((move_speed_num / motion_den) * 1000.0).round() / 1000.0
        } else {
            0.0
        };
        let move_mix = normalize_shares_u8(&dir_energy_sum, 1e-4);
        let instability = if instab_den > 0.0 {
            (((instab_sq_num / instab_den).sqrt()) * 100.0).round() / 100.0
        } else {
            0.0
        };
        let instability_bands = normalize_shares_u8(&band_energy_sum, 0.02);
        let stab_crop = (((2.0 * peak_dev_fw).clamp(0.0, 0.50)) * 1000.0).round() / 1000.0;
        let (activity, activity_coverage, activity_kind) = if act_cnt > 0 {
            let a = (act_sum / act_cnt as f32).clamp(0.0, 1.0);
            let c = (act_cov_sum / act_cnt as f32).clamp(0.0, 1.0);
            let k = if a < 0.05 {
                ActivityKind::Static
            } else if kind_counts[3] > 0 || (kind_counts[1] > 0 && kind_counts[2] > 0) {
                ActivityKind::Mixed
            } else if kind_counts[2] >= kind_counts[1] && kind_counts[2] > 0 {
                ActivityKind::Subject
            } else if kind_counts[1] > 0 {
                ActivityKind::Ambient
            } else {
                ActivityKind::Static
            };
            ((a * 100.0).round() / 100.0, (c * 100.0).round() / 100.0, k)
        } else {
            (0.0, 0.0, ActivityKind::Static)
        };
        let screen_locked_frac = if act_cnt > 0 {
            ((locked_frac_sum / act_cnt as f32).clamp(0.0, 1.0) * 100.0).round() / 100.0
        } else {
            0.0
        };
        let reasons = [
            UnobservableReason::Nonrigid,
            UnobservableReason::Featureless,
            UnobservableReason::TooFast,
            UnobservableReason::SignalLoss,
            UnobservableReason::Overlay,
        ];
        let cam_unobservable =
            if motion_samples == 0 && (uncertain_frames > 0 || valid_fraction < 0.25) {
                reason_counts
                    .iter()
                    .enumerate()
                    .max_by_key(|&(_, &c)| c)
                    .filter(|&(_, &c)| c > 0)
                    .map(|(i, _)| reasons[i])
                    .or(if valid_fraction < 0.25 {
                        Some(UnobservableReason::SignalLoss)
                    } else {
                        Some(UnobservableReason::Featureless)
                    })
            } else {
                None
            };
        let dynamics = SegmentDynamics {
            move_speed,
            move_mix,
            instability,
            instability_bands,
            stab_crop,
            activity,
            activity_coverage,
            activity_kind,
            cam_conf: (conf_motion * 100.0).round() / 100.0,
            cam_unobservable,
            screen_locked_frac,
        };
        let mut seg_flags = Vec::new();
        if let Some(reason) = cam_unobservable {
            seg_flags.push(match reason {
                UnobservableReason::Nonrigid => "camera-uncertain-nonrigid".to_owned(),
                UnobservableReason::Featureless => "camera-uncertain-featureless".to_owned(),
                UnobservableReason::TooFast => "camera-uncertain-too-fast".to_owned(),
                UnobservableReason::SignalLoss => "signal-loss".to_owned(),
                UnobservableReason::Overlay => "camera-uncertain-overlay".to_owned(),
            });
        }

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
            dynamics: Some(dynamics),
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
            flags: seg_flags,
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

#[derive(Debug, Clone, Copy, Default)]
struct FrameDynamics {
    move_speed: f32,
    dir_energy: [f32; 5],
    instab_pct: f32,
    band_energy: [f32; 3],
    peak_dev_fw: f32,
    motion: f32,
    shake: f32,
    jerk: f32,
    impact_ev: f32,
    conf_shake: f32,
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn normalize_shares_u8<const N: usize>(energies: &[f32; N], min_total: f32) -> [u8; N] {
    let total: f32 = energies.iter().copied().sum();
    if total < min_total || !total.is_finite() {
        return [0u8; N];
    }
    let mut out = [0u8; N];
    let mut sum = 0u16;
    let mut max_i = 0usize;
    let mut max_v = -1.0_f32;
    for i in 0..N {
        let v = ((energies[i] / total) * 255.0).round().clamp(0.0, 255.0) as u8;
        out[i] = v;
        sum += u16::from(v);
        if energies[i] > max_v {
            max_v = energies[i];
            max_i = i;
        }
    }
    if sum < 255 {
        out[max_i] = out[max_i].saturating_add((255 - sum) as u8);
    } else if sum > 255 {
        out[max_i] = out[max_i].saturating_sub((sum - 255) as u8);
    }
    out
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ramp(x, edge0, edge1);
    t * t * (3.0 - 2.0 * t)
}

/// Cadence-invariant **path-domain** camera decomposition (`P(t) = S(t) + (P - S)`) combined with
/// native micro-pair tremor (>4 Hz) and directional energy breakdown:
///
/// 1. Splits into tracked runs broken at cuts, flashes, gaps, signal loss, uncertain spans, AND
///    background layer switches (`switched_background`), so layer changes never look like jolts.
/// 2. Integrates signed camera velocity `v = (vx, vy, 0.35 * v_rot)` into cumulative path `P(t)`
///    (in frame-widths) and fits a zero-phase local-linear physical-time Gaussian smoother `S(t)`
///    (`σ = 0.42 s`, zero boundary bias on constant pans, 100% invariant to 6 / 3 / 2 fps!).
/// 3. Smooth intentional velocity = `dS/dt`; path instability (`sway/bob`, `0.7–4 Hz`) = `P - S`
///    in frame-% (with monotonic-reframe protection so deliberate bell pans and quick reframes
///    never leak Gaussian corner-rounding into shake!).
/// 4. Native micro-pair tremor (`> 4 Hz`) = `||v_micro - dS/dt||` gated by `||v_micro - v_macro||`
///    (zero aliasing up to 12–30 Hz; identical scores on 59 s vs 61 s clips!).
/// 5. Emits `stab_crop = 2 * max|P - S|`, 3-band instability shares `[tremor, sway, bumps]`,
///    5-way directional move shares `[pan, tilt, roll, zoom, travel]`, second-difference `jerk`,
///    and both rigid-tracked + tracking-collapse (`TooFast`) impact detection.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::too_many_lines,
    clippy::needless_range_loop
)]
fn decompose_path_and_dynamics(
    samples: &[FrameSample],
    is_cut: &[bool],
    is_flash: &[bool],
    zoom_track: &[(Option<f32>, f32, f32, f32)],
) -> Vec<FrameDynamics> {
    let n = samples.len();
    let mut out = vec![FrameDynamics::default(); n];
    if n == 0 {
        return out;
    }

    let orient_vel = |s: &FrameSample| -> [f32; 3] { [s.vel_tx, s.vel_ty, 0.35 * s.vel_rot] };
    let v_sub = |a: [f32; 3], b: [f32; 3]| -> [f32; 3] { [a[0] - b[0], a[1] - b[1], a[2] - b[2]] };
    let v_norm_sq = |a: [f32; 3]| -> f32 { a[0] * a[0] + a[1] * a[1] + a[2] * a[2] };
    let v_norm = |a: [f32; 3]| -> f32 { v_norm_sq(a).sqrt() };

    let valid_track = |idx: usize| -> bool {
        let s = &samples[idx];
        let prev_flash = idx > 0 && is_flash[idx - 1];
        let blackout = s.mean_luma < 0.14
            || s.shadow_clip > 0.65
            || (idx > 0
                && (samples[idx - 1].mean_luma < 0.14
                    || (s.mean_luma - samples[idx - 1].mean_luma).abs() > 0.18));
        s.contiguous
            && !is_cut[idx]
            && !is_flash[idx]
            && !prev_flash
            && !blackout
            && !s.camera_uncertain
            && s.confidence.motion >= 0.25
            && s.artifact_detail.signal_loss.unwrap_or(0.0) < 0.55
    };

    // Tracking-independent violence detector for sudden `TooFast` track collapse right after
    // a solidly tracked shot (e.g. violent FPV crash blur/tumble that kills optical flow!), gated
    // against scene cuts, flashes, RF dropouts, and lens blackouts / sudden brightness plunges.
    // Note: violent rotation/tumble of the same scene keeps global luma histogram nearly constant,
    // so we require high raw frame-difference `scene.activity >= 0.42` rather than `hist_diff`.
    let mut last_toofast_impact_t = f64::NEG_INFINITY;
    for i in 1..n {
        let s = &samples[i];
        let prev = &samples[i - 1];
        let stable_exposure = s.mean_luma >= 0.16
            && prev.mean_luma >= 0.16
            && (s.mean_luma - prev.mean_luma).abs() < 0.16
            && s.shadow_clip < 0.45
            && s.highlight_clip < 0.45;
        let prev_tracked_or_crashing =
            valid_track(i - 1) || (s.time_s - last_toofast_impact_t) <= 1.2;
        // Never declare a violent crash/tumble when the native 1/60s micro-pair tracked cleanly
        // and measured gentle motion (e.g. someone walking past a landed drone or a normal 0.33–0.5s
        // indoor FPV turn where only the coarse macro step lost track!).
        let micro_speed = s
            .micro
            .vel_tx
            .hypot(s.micro.vel_ty)
            .max(0.35 * s.micro.vel_rot.abs());
        let micro_disproves_violence = s.micro.confidence >= 0.40 && micro_speed < 0.85;
        let coarse_cadence_ok = s.dt_s <= 0.25 || s.micro.confidence < 0.30;
        if s.unobservable_reason == Some(UnobservableReason::TooFast)
            && !is_cut[i]
            && !is_flash[i]
            && stable_exposure
            && s.artifact_detail.signal_loss.unwrap_or(0.0) < 0.45
            && prev_tracked_or_crashing
            && !micro_disproves_violence
            && coarse_cadence_ok
            && s.scene.activity >= 0.42
        {
            let ev = (0.60 + 0.40 * ramp(s.scene.activity, 0.42, 0.85)).clamp(0.0, 1.0);
            out[i].shake = ev;
            if valid_track(i - 1) && (s.time_s - last_toofast_impact_t) >= 0.80 {
                out[i].impact_ev = ev;
                last_toofast_impact_t = s.time_s;
            }
        }
    }

    let sigma_t = 0.44_f64; // physical smoothing timescale in seconds (cadence-invariant!)

    let mut start = 0usize;
    while start < n {
        if !valid_track(start) {
            start += 1;
            continue;
        }
        let mut end = start + 1;
        while end < n
            && valid_track(end)
            && !samples[end].switched_background
            && (samples[end].time_s - samples[end - 1].time_s) <= 1.2
        {
            end += 1;
        }

        let len = end - start;
        let v: Vec<[f32; 3]> = (start..end).map(|i| orient_vel(&samples[i])).collect();

        // 1. Velocity jumps `D[k]` and time-normalized second-difference `jerk`.
        let mut d_step = vec![0.0_f32; len];
        for k in 1..len {
            d_step[k] = v_norm(v_sub(v[k], v[k - 1]));
        }
        let mut j_val = vec![0.0_f32; len];
        for k in 0..len {
            if k > 0 && k + 1 < len {
                let dt1 = (samples[start + k].time_s - samples[start + k - 1].time_s)
                    .clamp(0.04, 1.2) as f32;
                let dt2 = (samples[start + k + 1].time_s - samples[start + k].time_s)
                    .clamp(0.04, 1.2) as f32;
                let a1 = [
                    (v[k][0] - v[k - 1][0]) / dt1,
                    (v[k][1] - v[k - 1][1]) / dt1,
                    (v[k][2] - v[k - 1][2]) / dt1,
                ];
                let a2 = [
                    (v[k + 1][0] - v[k][0]) / dt2,
                    (v[k + 1][1] - v[k][1]) / dt2,
                    (v[k + 1][2] - v[k][2]) / dt2,
                ];
                j_val[k] = v_norm(v_sub(a2, a1)) / 6.0;
            } else if k > 0 {
                j_val[k] = d_step[k] * 0.65;
            }
        }

        // 2. Exceptional-impulse impact detection (merged within 0.5 s).
        //    Compare against `min(pre_baseline, post_baseline)` so a crash onset transitioning
        //    from smooth flight into a violent tumble doesn't get masked by its own tumble tail,
        //    while sustained handheld tremor (high baseline on BOTH sides) stays `impact = false`!
        let mut impact_ev = vec![0.0_f32; len];
        let mut last_impact_t = f64::NEG_INFINITY;
        for k in 1..len {
            let gi = start + k;
            let s = &samples[gi];
            let mut pre_vals: Vec<f32> = Vec::with_capacity(4);
            let mut post_vals: Vec<f32> = Vec::with_capacity(4);
            for offset in 2usize..=5 {
                if let Some(jl) = k.checked_sub(offset)
                    && jl >= 1
                {
                    pre_vals.push(d_step[jl]);
                }
                let jr = k + offset;
                if jr < len {
                    post_vals.push(d_step[jr]);
                }
            }
            let pre_b = if pre_vals.is_empty() {
                f32::INFINITY
            } else {
                pre_vals.sort_by(f32::total_cmp);
                percentile_sorted(&pre_vals, 0.50)
            };
            let post_b = if post_vals.is_empty() {
                f32::INFINITY
            } else {
                post_vals.sort_by(f32::total_cmp);
                percentile_sorted(&post_vals, 0.50)
            };
            let baseline = pre_b.min(post_b);
            let baseline = if baseline.is_finite() { baseline } else { 0.0 };
            let j_peak = j_val[k].max(j_val[k - 1]);
            let rot_snap = s.vel_rot.abs();
            let exceptional = (d_step[k] > 0.52 && d_step[k] > 2.5 * baseline + 0.14)
                || (rot_snap > 0.55 && d_step[k] > 0.45);
            let verified_rigid = s.confidence.motion >= 0.50
                && s.effective_anchors >= 4.5
                && s.lr_disagree_px <= 1.35
                && s.artifact_detail.signal_loss.unwrap_or(0.0) < 0.45;
            if exceptional && j_peak > 0.35 && verified_rigid {
                let ev = (ramp(d_step[k], 0.42, 0.90) * ramp(j_peak, 0.30, 0.80)
                    + 0.25 * ramp(rot_snap, 0.45, 1.2))
                .clamp(0.0, 1.0);
                if ev >= 0.45 && (s.time_s - last_impact_t) >= 0.50 {
                    impact_ev[k] = ev;
                    last_impact_t = s.time_s;
                }
            }
        }

        // 3. Integrate camera path `P[0..=len]` (in frame-widths) at physical timestamps `tp`.
        //    On coarse cadences (`dt > 0.25 s`) where instantaneous micro-pair velocities stand in
        //    for macro steps, use 2nd-order trapezoidal integration so a single 16 ms twitch isn't
        //    over-integrated across a full 0.33–0.50 s step.
        let mut p_path = vec![[0.0_f64; 3]; len + 1];
        let mut tp = vec![0.0_f64; len + 1];
        tp[0] = samples[start].time_s - samples[start].dt_s.clamp(0.02, 1.2);
        for k in 0..len {
            let dt = samples[start + k].dt_s.clamp(0.02, 1.2);
            tp[k + 1] = samples[start + k].time_s;
            for c in 0..3 {
                let v_eff = if dt > 0.25 && k > 0 && samples[start + k].inlier_count == 0 {
                    f64::midpoint(f64::from(v[k - 1][c]), f64::from(v[k][c]))
                } else {
                    f64::from(v[k][c])
                };
                p_path[k + 1][c] = p_path[k][c] + v_eff * dt;
            }
        }

        // 4. Zero-phase local-quadratic Gaussian smoother `S(t)` (`σ = 0.44 s`, exact for both
        //    constant velocity AND smooth constant-acceleration curves like bell pans, orbits, and
        //    0.25 Hz Dutch rolls — 10× lower corner-rounding leak than local-linear, while still
        //    passing 99%+ of >=1.4 Hz handheld walking/sway into `P - S`!).
        let mut s_path = vec![[0.0_f64; 3]; len + 1];
        let mut ds_dt = vec![[0.0_f32; 3]; len];
        let inv_2sig2 = 0.5 / (sigma_t * sigma_t);

        for k in 0..=len {
            let tk = tp[k];
            let mut m0 = 0.0_f64;
            let mut m1 = 0.0_f64;
            let mut m2 = 0.0_f64;
            let mut m3 = 0.0_f64;
            let mut m4 = 0.0_f64;
            let mut b0 = [0.0_f64; 3];
            let mut b1 = [0.0_f64; 3];
            let mut b2 = [0.0_f64; 3];
            let mut pts_in_win = 0usize;
            for j in 0..=len {
                let dt = tp[j] - tk;
                if dt.abs() > 3.2 * sigma_t {
                    continue;
                }
                let w = (-dt * dt * inv_2sig2).exp();
                let dt2 = dt * dt;
                m0 += w;
                m1 += w * dt;
                m2 += w * dt2;
                m3 += w * dt2 * dt;
                m4 += w * dt2 * dt2;
                for c in 0..3 {
                    let pj = p_path[j][c];
                    b0[c] += w * pj;
                    b1[c] += w * dt * pj;
                    b2[c] += w * dt2 * pj;
                }
                pts_in_win += 1;
            }
            // Symmetric 3x3 normal matrix: [[m0, m1, m2], [m1, m2, m3], [m2, m3, m4]]
            let c00 = m2 * m4 - m3 * m3;
            let c01 = m2 * m3 - m1 * m4;
            let c02 = m1 * m3 - m2 * m2;
            let c11 = m0 * m4 - m2 * m2;
            let c12 = m1 * m2 - m0 * m3;
            let det3 = m0 * c00 + m1 * c01 + m2 * c02;
            let det2 = m0 * m2 - m1 * m1;

            for c in 0..3 {
                if pts_in_win >= 5 && det3 > 1e-9 {
                    s_path[k][c] = (c00 * b0[c] + c01 * b1[c] + c02 * b2[c]) / det3;
                    if k > 0 {
                        ds_dt[k - 1][c] = ((c01 * b0[c] + c11 * b1[c] + c12 * b2[c]) / det3) as f32;
                    }
                } else if det2 > 1e-8 {
                    s_path[k][c] = (m2 * b0[c] - m1 * b1[c]) / det2;
                    if k > 0 {
                        ds_dt[k - 1][c] = ((m0 * b1[c] - m1 * b0[c]) / det2) as f32;
                    }
                } else if m0 > 1e-8 {
                    s_path[k][c] = b0[c] / m0;
                }
            }
        }

        // 5. Path deviation `res[k] = P[k+1] - S[k+1]` (frame-widths) with monotonic-reframe
        //    protection so smooth bell-curve pans / quick single reframes never leak Gaussian
        //    corner-rounding into instability!
        let mut res_fw = vec![[0.0_f32; 3]; len];
        for k in 0..len {
            for c in 0..3 {
                res_fw[k][c] = (p_path[k + 1][c] - s_path[k + 1][c]) as f32;
            }
        }

        // Per-axis oscillation check over `±1.1 s`: if the signed path residual `P - S` reverses
        // direction (`>= 2` crossings or local velocity reversal), it is genuine sway/shake; if
        // the camera moved purely monotonically along that axis (single deliberate reframe), damp
        // the Gaussian corner rounding!
        let mut sway_fw = vec![[0.0_f32; 3]; len];
        for k in 0..len {
            let tk = samples[start + k].time_s;
            let mut w_lo = k;
            while w_lo > 0 && (tk - samples[start + w_lo - 1].time_s) <= 1.15 {
                w_lo -= 1;
            }
            let mut w_hi = k;
            while w_hi + 1 < len && (samples[start + w_hi + 1].time_s - tk) <= 1.15 {
                w_hi += 1;
            }
            for c in 0..3 {
                let mut vel_pos = false;
                let mut vel_neg = false;
                let mut res_flips = 0u32;
                let mut prev_res_sign = 0i8;
                let mut acc_flips = 0u32;
                let mut prev_acc_sign = 0i8;
                for j in w_lo..=w_hi {
                    if v[j][c] > 0.03 {
                        vel_pos = true;
                    } else if v[j][c] < -0.03 {
                        vel_neg = true;
                    }
                    if res_fw[j][c].abs() >= 0.0025 {
                        let rs = if res_fw[j][c] > 0.0 { 1i8 } else { -1i8 };
                        if prev_res_sign != 0 && rs != prev_res_sign {
                            res_flips += 1;
                        }
                        prev_res_sign = rs;
                    }
                    if j > w_lo {
                        let a = v[j][c] - v[j - 1][c];
                        if a.abs() >= 0.025 {
                            let asgn = if a > 0.0 { 1i8 } else { -1i8 };
                            if prev_acc_sign != 0 && asgn != prev_acc_sign {
                                acc_flips += 1;
                            }
                            prev_acc_sign = asgn;
                        }
                    }
                }
                // A single deliberate monotonic reframe (`0 -> fast -> 0`) NEVER reverses velocity
                // and has at most 1–2 acceleration sign transitions, even though its smoother
                // residual `P - S` naturally rings through 2 zero-crossings around ramp-in/out!
                // True oscillatory shake/sway either reverses velocity direction OR exhibits
                // repeated velocity pulsing (`acc_flips >= 3`).
                let _ = res_flips;
                let oscillatory = (vel_pos && vel_neg) || acc_flips >= 3;
                let scale = if oscillatory { 1.0_f32 } else { 0.14_f32 };
                sway_fw[k][c] = res_fw[k][c] * scale;
            }
        }

        // 6. Compute physical per-frame dynamics + backwards-compatible legacy projections!
        let traj_conf = if len >= 3 { 1.0_f32 } else { 0.65_f32 };
        for k in 0..len {
            let gi = start + k;
            let s = &samples[gi];

            // Short 3-sample RMS envelope on path deviation `sway_fw` (frame-widths -> frame-%).
            // If the camera is stationary at `k` and on an adjacent step (settled tripod or
            // entering/exiting a hold), don't let Gaussian stop-corner ringing leak phantom sway!
            let km = k.saturating_sub(1);
            let kp = (k + 1).min(len - 1);
            let local_still = v_norm(v[k]) < 0.028
                && ((k > 0 && v_norm(v[km]) < 0.028) || (k + 1 < len && v_norm(v[kp]) < 0.028));
            let rms_sway_fw = if local_still {
                0.0
            } else {
                ((v_norm_sq(sway_fw[km]) + 2.0 * v_norm_sq(sway_fw[k]) + v_norm_sq(sway_fw[kp]))
                    * 0.25)
                    .sqrt()
            };
            let sigma_pos_fw = (s.fit_sigma_px / s.flow_gw.max(32) as f32) * 1.15;
            let sway_fw_corr = (rms_sway_fw * rms_sway_fw - sigma_pos_fw * sigma_pos_fw)
                .max(0.0)
                .sqrt();
            let sway_pct = sway_fw_corr * 100.0;

            // High-frequency (>4 Hz) native micro-pair tremor — strictly cadence-invariant!
            // Gated by `||v_micro - v_macro||` so smooth pans / single reframes (where micro and
            // macro agree!) emit 0.0% tremor while aliased 5–10 Hz telephoto jitter fires strongly!
            let tremor_pct = if s.micro.confidence >= 0.40 {
                let v_mic = [s.micro.vel_tx, s.micro.vel_ty, 0.35 * s.micro.vel_rot];
                let diff_smooth = v_norm(v_sub(v_mic, ds_dt[k]));
                let diff_macro = v_norm(v_sub(v_mic, v[k]));
                let sigma_m = (s.micro.fit_sigma_px / (s.flow_gw.max(32) as f32 * 0.042)).min(0.12);
                let hf_v = diff_smooth.min(diff_macro * 1.15);
                let hf_corr = (hf_v * hf_v - sigma_m * sigma_m).max(0.0).sqrt();
                hf_corr * 4.4
            } else {
                0.0
            };

            let bump_pct = if impact_ev[k] >= 0.45 {
                impact_ev[k] * 4.0
            } else {
                0.0
            };
            let instab_pct = (sway_pct * sway_pct + tremor_pct * tremor_pct + bump_pct * bump_pct)
                .sqrt()
                .clamp(0.0, 50.0);

            // Smooth intentional camera speed (orientation `dS/dt`) + 5-way directional mix!
            let d_pan = ds_dt[k][0];
            let d_tilt = ds_dt[k][1];
            let d_roll = ds_dt[k][2];
            let z_rate = zoom_track[gi].1;
            let trav = s.travel_evidence;
            let d_zoom = 0.28 * z_rate * (1.0 - trav);
            let d_travel = 0.32 * z_rate.max(0.0) * trav;
            let orient_speed = (d_pan * d_pan + d_tilt * d_tilt + d_roll * d_roll).sqrt();
            let total_move_speed =
                (orient_speed * orient_speed + d_zoom * d_zoom + d_travel * d_travel).sqrt();

            // When high-frequency tremor/sway dominates an otherwise in-place shake (`instab >= 1.2%`
            // and smooth speed is small residual), suppress residual bleed into `motion`.
            let orient_clean = if instab_pct >= 1.2 && orient_speed < 0.09 {
                0.0
            } else {
                orient_speed
            };

            let r_motion = (orient_clean / 0.70).clamp(0.0, 1.0);
            let r_jerk = smoothstep(0.16, 0.60, j_val[k]);
            let mut r_shake = smoothstep(0.32, 2.35, instab_pct);
            if impact_ev[k] >= 0.45 {
                r_shake = r_shake.max(impact_ev[k]);
            }
            let r_conf = (s.confidence.motion * traj_conf).clamp(0.0, 1.0);

            out[gi] = FrameDynamics {
                move_speed: total_move_speed,
                dir_energy: [
                    d_pan * d_pan,
                    d_tilt * d_tilt,
                    d_roll * d_roll,
                    d_zoom * d_zoom,
                    d_travel * d_travel,
                ],
                instab_pct,
                band_energy: [
                    tremor_pct * tremor_pct,
                    sway_pct * sway_pct,
                    bump_pct * bump_pct,
                ],
                peak_dev_fw: v_norm(sway_fw[k]).max(tremor_pct * 0.01),
                motion: r_motion,
                shake: r_shake,
                jerk: r_jerk,
                impact_ev: impact_ev[k],
                conf_shake: r_conf,
            };
        }

        start = end;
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
            && !s.camera_uncertain
            && s.scale_observable
            && s.effective_anchors >= 4.5
            && s.inlier_count >= 5
            && s.radial_spread >= 0.12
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
        let conf = (ramp(s.radial_spread, 0.10, 0.24)
            * ramp(s.effective_anchors, 4.0, 10.0)
            * s.confidence.motion)
            .clamp(0.0, 1.0);
        frame_conf[i] = conf;

        let prev_same = i > 0
            && valid_zoom(i - 1)
            && samples[i - 1].d_ln_zoom * dz > 0.0
            && samples[i - 1].d_ln_zoom.abs() >= 0.0020;
        let next_same = i + 1 < n
            && valid_zoom(i + 1)
            && samples[i + 1].d_ln_zoom * dz > 0.0
            && samples[i + 1].d_ln_zoom.abs() >= 0.0020;

        let strong_step = abs_dz >= 0.006 && (s.rigid_res_gain >= 0.030 || abs_dz >= 0.014);
        let sustained_slow = abs_dz >= 0.0020 && (prev_same || next_same);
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

    #[test]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    fn pillarboxed_4x3_moving_footage_crops_matte_bars_and_tracks_motion_cleanly() {
        // Simulate 1280×720 HDZero/analog DVR recording with 160 px pure-black 4:3 pillarbox bars
        // on left & right (`[160..1120]`) while the active camera pans smoothly right.
        let (w, h) = (320usize, 180usize);
        let bar = 40usize; // 40/320 == 160/1280 (exact 4:3 in 16:9)
        let mut tracker = FlowTracker::new(160, 90);
        let mut samples = Vec::new();
        for i in 0..18 {
            let shift = i as f32 * 4.5;
            let mut y = vec![0u8; w * h];
            for py in 0..h {
                for px in bar..(w - bar) {
                    let sx = px as f32 + shift;
                    let sy = py as f32;
                    let pat = ((sx * 0.17).sin() * 48.0
                        + (sy * 0.21).cos() * 44.0
                        + ((sx + sy) * 0.11).sin() * 32.0
                        + ((sx * 0.37).sin() * (sy * 0.33).cos()) * 28.0)
                        + 128.0;
                    y[py * w + px] = pat.round().clamp(16.0, 235.0) as u8;
                }
            }
            let nf = NativeFrame::from_gray(&y, w, h);
            let rect = nf.detect_active_rect();
            assert!(
                rect.0 >= 32 && rect.2 <= w - 64,
                "pillarbox matte bars should be cropped out, got rect={rect:?}"
            );
            samples.push(tracker.push_native_frame(&nf, f64::from(i) / 6.0, i > 0));
        }
        let doc = build_clip_analysis(3.0, &samples);
        let mid: Vec<_> = doc
            .segments
            .iter()
            .filter(|s| s.start_s >= 0.6 && s.end_s <= 2.4)
            .collect();
        assert!(mid.len() >= 2, "expected middle segments in 3s clip");
        let mean_mot = mid.iter().map(|s| s.motion).sum::<f32>() / mid.len() as f32;
        let max_shk = mid.iter().map(|s| s.shake).fold(0.0_f32, f32::max);
        assert!(
            mean_mot >= 0.08,
            "4:3 pillarbox bars must not hijack moving flight to static! mean_mot={mean_mot}"
        );
        assert!(
            max_shk <= 0.15,
            "4:3 pillarbox bars must not fabricate shake on smooth pan! max_shk={max_shk}"
        );
    }

    #[test]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    fn ntsc_colorburst_dropout_and_rainbow_chroma_bands_register_as_analog_artifacts() {
        let (w, h) = (320usize, 180usize);
        let (uv_w, uv_h) = (w / 2, h / 2);
        let make_luma = || {
            let mut y = vec![128u8; w * h];
            for py in 0..h {
                for px in 0..w {
                    let v = 120.0 + ((px as f32 * 0.08).sin() * (py as f32 * 0.09).cos()) * 42.0;
                    y[py * w + px] = v.round().clamp(30.0, 220.0) as u8;
                }
            }
            y
        };
        let y = make_luma();
        let u_vivid = vec![172u8; uv_w * uv_h];
        let v_vivid = vec![96u8; uv_w * uv_h];
        let mut tracker = FlowTracker::new(w, h);
        // Warm up chroma baseline on vivid clean color frames.
        for i in 0..6 {
            let nf = NativeFrame {
                y: &y,
                y_stride: w,
                w,
                h,
                u: Some(&u_vivid),
                v: Some(&v_vivid),
                uv_stride: uv_w,
                uv_w,
                uv_h,
                limited_range: false,
            };
            let s = tracker.push_native_frame(&nf, f64::from(i) / 6.0, i > 0);
            assert!(
                s.analog_artifacts < 0.10,
                "clean vivid frame should have ~0 analog artifacts, got {}",
                s.analog_artifacts
            );
        }

        // Frame 6: Sudden total NTSC/PAL colorburst dropout (pure B&W U=128, V=128).
        let u_bw = vec![128u8; uv_w * uv_h];
        let v_bw = vec![128u8; uv_w * uv_h];
        let nf_bw = NativeFrame {
            y: &y,
            y_stride: w,
            w,
            h,
            u: Some(&u_bw),
            v: Some(&v_bw),
            uv_stride: uv_w,
            uv_w,
            uv_h,
            limited_range: false,
        };
        let s_bw = tracker.push_native_frame(&nf_bw, 1.0, true);
        assert!(
            s_bw.analog_artifacts >= 0.55,
            "NTSC/PAL colorburst dropout should fire analog_artifacts, got {} ({:?})",
            s_bw.analog_artifacts,
            s_bw.artifact_detail
        );

        // Frame 7: Horizontal rainbow analog phase-unlock chroma bands on luma-smooth frame.
        let mut u_band = u_vivid.clone();
        let mut v_band = v_vivid.clone();
        for ry in 0..uv_h {
            if ry % 4 == 0 {
                let u_val = if (ry / 4) % 2 == 0 { 220u8 } else { 40u8 };
                let v_val = if (ry / 4) % 2 == 0 { 45u8 } else { 215u8 };
                for rx in 0..uv_w {
                    u_band[ry * uv_w + rx] = u_val;
                    v_band[ry * uv_w + rx] = v_val;
                }
            }
        }
        let nf_band = NativeFrame {
            y: &y,
            y_stride: w,
            w,
            h,
            u: Some(&u_band),
            v: Some(&v_band),
            uv_stride: uv_w,
            uv_w,
            uv_h,
            limited_range: false,
        };
        let s_band = tracker.push_native_frame(&nf_band, 1.17, true);
        assert!(
            s_band.analog_artifacts >= 0.45,
            "horizontal rainbow chroma bands should fire analog_artifacts, got {} ({:?})",
            s_band.analog_artifacts,
            s_band.artifact_detail
        );
    }

    #[test]
    fn upscaled_480i_rf_snow_triggers_signal_loss_not_toofast() {
        // Simulate 480i CVBS RF static snow upscaled 2× into 720p DVR (each 2×2 block shares
        // a random snow value so 1px Haar is attenuated while 2×2 coarse Haar catches it!).
        let (w, h) = (640usize, 360usize);
        let mut y = vec![0u8; w * h];
        let mut state: u64 = 0x517c_c1b7_2722_0a95;
        let mut next_u8 = || -> u8 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 24) & 0xff) as u8
        };
        for by in 0..(h / 2) {
            for bx in 0..(w / 2) {
                let v = next_u8();
                for dy in 0..2 {
                    for dx in 0..2 {
                        y[(by * 2 + dy) * w + (bx * 2 + dx)] = v;
                    }
                }
            }
        }
        let mut tracker = FlowTracker::new(w, h);
        let nf = NativeFrame::from_gray(&y, w, h);
        let s = tracker.push_native_frame(&nf, 0.0, false);
        assert!(
            s.analog_artifacts >= 0.70,
            "upscaled 480i->720p RF snow should register high analog_artifacts, got {} ({:?})",
            s.analog_artifacts,
            s.artifact_detail
        );
        assert!(
            s.artifact_detail.signal_loss.unwrap_or(0.0) >= 0.50,
            "upscaled pure RF snow should trigger signal_loss, got {:?}",
            s.artifact_detail
        );
        assert_eq!(
            s.unobservable_reason,
            Some(UnobservableReason::SignalLoss),
            "upscaled pure RF snow must classify as SignalLoss, not TooFast/Nonrigid"
        );
    }
}
