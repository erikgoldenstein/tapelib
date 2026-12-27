//! Lossless bidirectional codec and single-source-of-truth projection between generic
//! `observations.jsonl` records (`quality.segment@3` / `quality.segment@2`, `quality.impact@1`,
//! `scene.cut@1`) and the public [`ClipAnalysis`] / [`ClipAnalysisSummary`] views.

use crate::observation::{
    ObservationEnvelope, QUALITY_IMPACT_SCHEMA, QUALITY_SEGMENT_SCHEMA, QUALITY_SEGMENT_V2_SCHEMA,
    RunManifest, SCENE_CUT_SCHEMA,
};
use crate::quality::{
    ArtifactBreakdown, ClipAnalysis, ClipAnalysisSummary, LegacyQualityProposal,
    QUALITY_ANALYZER_ID, QualityBand, SegmentConfidence, SegmentDynamics, SegmentObservation,
    SelectLens, TimeWindow,
};

/// Encodes a [`ClipAnalysis`] (its segments, impacts, and scene cuts) into generic
/// [`ObservationEnvelope`] records ready to stream into `observations.jsonl`.
#[must_use]
pub fn clip_analysis_to_observations(analysis: &ClipAnalysis) -> Vec<ObservationEnvelope> {
    let mut out = Vec::with_capacity(
        analysis.segments.len() + analysis.impact_times.len() + analysis.scene_cuts.len(),
    );
    let is_v3 = analysis.version >= 3 || analysis.segments.iter().any(|s| s.artifacts.is_some());
    let (seg_kind, seg_schema) = if is_v3 {
        QUALITY_SEGMENT_SCHEMA
    } else {
        QUALITY_SEGMENT_V2_SCHEMA
    };

    for seg in &analysis.segments {
        #[allow(clippy::cast_possible_truncation)]
        let start_us = (seg.start_s.max(0.0) * 1_000_000.0).round() as i64;
        #[allow(clippy::cast_possible_truncation)]
        let end_us = ((seg.end_s.max(seg.start_s)) * 1_000_000.0).round() as i64;
        let payload = if is_v3 {
            let mut obj = serde_json::json!({
                "sharpness": seg.sharpness,
                "exposure": seg.exposure,
                "motion": seg.motion,
                "shake": seg.shake,
                "jerk": seg.jerk,
                "artifacts": seg.artifacts.unwrap_or(0.0),
                "analog_artifacts": seg.analog_artifacts.unwrap_or(0.0),
                "digital_artifacts": seg.digital_artifacts.unwrap_or(0.0),
                "mean_luma": seg.mean_luma,
                "shadow_clip": seg.shadow_clip,
                "highlight_clip": seg.highlight_clip,
                "contrast": seg.contrast,
                "scene_cut": seg.scene_cut,
                "impact": seg.impact,
                "coverage_span": seg.coverage_span,
                "flags": seg.flags,
            });
            if let Some(map) = obj.as_object_mut() {
                if let Some(detail) = &seg.artifact_detail
                    && let Ok(v) = serde_json::to_value(detail)
                {
                    map.insert("artifact_detail".into(), v);
                }
                if let Some(conf) = &seg.confidence
                    && let Ok(v) = serde_json::to_value(conf)
                {
                    map.insert("confidence".into(), v);
                }
                if let Some(vf) = seg.valid_fraction {
                    map.insert("valid_fraction".into(), serde_json::json!(vf));
                }
                if let Some(zl) = seg.zoom_level {
                    map.insert("zoom_level".into(), serde_json::json!(zl));
                }
                if let Some(zr) = seg.zoom_rate {
                    map.insert("zoom_rate".into(), serde_json::json!(zr));
                }
                if let Some(zc) = seg.zoom_confidence {
                    map.insert("zoom_confidence".into(), serde_json::json!(zc));
                }
                if let Some(ref cause) = seg.zoom_cause {
                    map.insert("zoom_cause".into(), serde_json::json!(cause));
                }
                if let Some(ref dyn_obs) = seg.dynamics
                    && let Ok(v) = serde_json::to_value(dyn_obs)
                {
                    map.insert("dynamics".into(), v);
                }
            }
            obj
        } else {
            serde_json::json!({
                "sharpness": seg.sharpness,
                "exposure": seg.exposure,
                "motion": seg.motion,
                "shake": seg.shake,
                "jerk": seg.jerk,
                "mean_luma": seg.mean_luma,
                "shadow_clip": seg.shadow_clip,
                "highlight_clip": seg.highlight_clip,
                "contrast": seg.contrast,
                "scene_cut": seg.scene_cut,
                "impact": seg.impact,
                "coverage_span": seg.coverage_span,
                "flags": seg.flags,
            })
        };
        out.push(ObservationEnvelope {
            kind: seg_kind.into(),
            schema: seg_schema,
            start_us: Some(start_us),
            end_us: Some(end_us),
            confidence: seg.valid_fraction.map(f64::from),
            payload,
        });
    }
    for &t in &analysis.impact_times {
        #[allow(clippy::cast_possible_truncation)]
        let us = (t.max(0.0) * 1_000_000.0).round() as i64;
        // Per-impact severity from the owning segment rather than the clip-wide maximum shake.
        let sev = analysis
            .segments
            .iter()
            .find(|s| t >= s.start_s - 0.15 && t <= s.end_s + 0.15)
            .map_or(analysis.max_shake, |s| s.shake.max(s.jerk))
            .clamp(0.0, 1.0);
        out.push(ObservationEnvelope {
            kind: QUALITY_IMPACT_SCHEMA.0.into(),
            schema: QUALITY_IMPACT_SCHEMA.1,
            start_us: Some(us),
            end_us: Some(us),
            confidence: Some(0.9),
            payload: serde_json::json!({
                "severity": sev,
            }),
        });
    }
    for &t in &analysis.scene_cuts {
        #[allow(clippy::cast_possible_truncation)]
        let us = (t.max(0.0) * 1_000_000.0).round() as i64;
        out.push(ObservationEnvelope {
            kind: SCENE_CUT_SCHEMA.0.into(),
            schema: SCENE_CUT_SCHEMA.1,
            start_us: Some(us),
            end_us: Some(us),
            confidence: Some(0.9),
            payload: serde_json::json!({
                "strength": 0.85,
            }),
        });
    }
    out
}

/// Computes the deterministic technical quality score for one segment (single source of truth).
#[must_use]
pub fn compute_segment_quality(seg: &SegmentObservation) -> f32 {
    let conf = seg.confidence.unwrap_or_default();
    let valid_frac = seg.valid_fraction.unwrap_or(1.0);
    if valid_frac < 0.15
        || (conf.sharpness < 0.15
            && conf.exposure < 0.15
            && conf.motion < 0.15
            && conf.shake < 0.15)
    {
        return 0.0;
    }
    let stability = (1.0 - seg.shake).clamp(0.0, 1.0);
    // Weakest-link multiplicative gate: a single fatal flaw on a confident axis (severe defocus,
    // hard analog/digital breakup, violent shake, or blown exposure) caps segment quality so
    // unusable footage scores Poor instead of being averaged up to ~60% by the other axes.
    let weakest_gate = |axes: &[(f32, f32)]| -> f32 {
        let worst = axes
            .iter()
            .filter(|&&(_, c)| c >= 0.25)
            .map(|&(v, _)| v)
            .fold(1.0_f32, f32::min);
        if worst < 0.55 {
            let r = worst / 0.55;
            0.20 + 0.80 * r * r
        } else {
            1.0
        }
    };
    if let Some(art) = seg.artifacts {
        let impact_pen = if seg.impact { 0.25 } else { 0.0 };
        let clean = (1.0 - art).clamp(0.0, 1.0);
        let base = 0.35 * seg.sharpness + 0.25 * seg.exposure + 0.20 * stability + 0.20 * clean;
        let gate = weakest_gate(&[
            (seg.sharpness, conf.sharpness),
            (seg.exposure, conf.exposure),
            (stability, conf.shake),
            (clean, conf.artifacts),
        ]);
        (base * gate - impact_pen).clamp(0.0, 1.0)
    } else {
        let impact_pen = if seg.impact { 0.35 } else { 0.0 };
        let base = 0.40 * seg.sharpness + 0.30 * seg.exposure + 0.30 * stability;
        let gate = weakest_gate(&[
            (seg.sharpness, conf.sharpness),
            (seg.exposure, conf.exposure),
            (stability, conf.shake),
        ]);
        (base * gate - impact_pen).clamp(0.0, 1.0)
    }
}

/// Rebuilds a full [`ClipAnalysis`] from raw segments, impacts, cuts, duration, and version
/// (single source of truth shared by both GStreamer analyzers and generic run projection).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn finalize_clip_analysis(
    version: u32,
    duration_s: f64,
    mut segments: Vec<SegmentObservation>,
    mut scene_cuts: Vec<f64>,
    mut impact_times: Vec<f64>,
) -> ClipAnalysis {
    segments.sort_by(|a, b| a.start_s.total_cmp(&b.start_s));
    scene_cuts.sort_by(f64::total_cmp);
    impact_times.sort_by(f64::total_cmp);

    for seg in &mut segments {
        seg.stability = (1.0 - seg.shake).clamp(0.0, 1.0);
        seg.quality = compute_segment_quality(seg);
        seg.rating = QualityBand::from_score(seg.quality);
        if seg.flags.is_empty() {
            seg.flags = build_segment_flags(seg);
        }
    }

    if segments.is_empty() {
        return ClipAnalysis {
            analyzer: QUALITY_ANALYZER_ID.to_owned(),
            version,
            duration_s,
            overall_score: 0.0,
            rating: QualityBand::Poor,
            summary: "No video frames decoded".to_owned(),
            best_window: None,
            flags: vec!["unreadable".to_owned()],
            scene_cuts,
            impact_times,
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
            zoom_min: None,
            zoom_max: None,
            zoom_change: None,
            segments,
            proposals: Vec::new(),
        };
    }

    let weighted_mean =
        |val: fn(&SegmentObservation) -> f32, wt: fn(&SegmentObservation) -> f32| -> f32 {
            let mut num = 0.0_f32;
            let mut den = 0.0_f32;
            for s in &segments {
                let w = wt(s).max(0.0);
                if w > 0.05 {
                    num += val(s) * w;
                    den += w;
                }
            }
            if den > 0.0 {
                (num / den).clamp(0.0, 1.0)
            } else {
                #[allow(clippy::cast_precision_loss)]
                let n = segments.len() as f32;
                (segments.iter().map(val).sum::<f32>() / n).clamp(0.0, 1.0)
            }
        };

    #[allow(clippy::cast_precision_loss)]
    let n = segments.len() as f32;
    let overall_score = (segments.iter().map(|s| s.quality).sum::<f32>() / n).clamp(0.0, 1.0);
    let mean_sharpness = weighted_mean(
        |s| s.sharpness,
        |s| s.confidence.map_or(1.0, |c| c.sharpness),
    );
    let mean_exposure = weighted_mean(|s| s.exposure, |s| s.confidence.map_or(1.0, |c| c.exposure));
    let mean_stability = weighted_mean(|s| s.stability, |s| s.confidence.map_or(1.0, |c| c.shake));
    let mean_motion = weighted_mean(|s| s.motion, |s| s.confidence.map_or(1.0, |c| c.motion));
    let max_motion = segments
        .iter()
        .filter(|s| s.confidence.is_none_or(|c| c.motion >= 0.20))
        .map(|s| s.motion)
        .fold(0.0_f32, f32::max);
    let mean_shake = weighted_mean(|s| s.shake, |s| s.confidence.map_or(1.0, |c| c.shake));
    let max_shake = segments
        .iter()
        .filter(|s| s.confidence.is_none_or(|c| c.shake >= 0.20) || s.impact)
        .map(|s| s.shake)
        .fold(0.0_f32, f32::max);
    let mean_luma = weighted_mean(
        |s| s.mean_luma,
        |s| s.confidence.map_or(1.0, |c| c.exposure),
    );
    let mean_shadow_clip = weighted_mean(
        |s| s.shadow_clip,
        |s| s.confidence.map_or(1.0, |c| c.exposure),
    );
    let mean_highlight_clip = weighted_mean(
        |s| s.highlight_clip,
        |s| s.confidence.map_or(1.0, |c| c.exposure),
    );

    let has_artifacts = segments.iter().any(|s| s.artifacts.is_some());
    let (mean_artifacts, max_artifacts, mean_analog_artifacts, mean_digital_artifacts) =
        if has_artifacts {
            // Burst-aware clip aggregation (0.50 mean + 0.50 p90) so hard analog RF breakup
            // bursts are not washed out by clean segments or out-voted by mild DVR baseline floor.
            let burst_agg = |f: fn(&SegmentObservation) -> f32| -> f32 {
                let mut vals: Vec<f32> = segments.iter().map(f).collect();
                let mean = vals.iter().sum::<f32>() / n;
                vals.sort_by(f32::total_cmp);
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_precision_loss,
                    clippy::cast_sign_loss
                )]
                let p90_idx = ((vals.len() - 1) as f32 * 0.90).round() as usize;
                let p90 = vals[p90_idx.min(vals.len() - 1)];
                (0.50 * mean + 0.50 * p90).clamp(0.0, 1.0)
            };
            let ma = burst_agg(|s| s.artifacts.unwrap_or(0.0));
            let xa = segments
                .iter()
                .map(|s| s.artifacts.unwrap_or(0.0))
                .fold(0.0_f32, f32::max);
            let man = burst_agg(|s| s.analog_artifacts.unwrap_or(0.0));
            let md = burst_agg(|s| s.digital_artifacts.unwrap_or(0.0));
            (Some(ma), Some(xa), Some(man), Some(md))
        } else {
            (None, None, None, None)
        };

    let zoom_vals: Vec<f32> = segments
        .iter()
        .filter(|s| s.zoom_confidence.unwrap_or(1.0) >= 0.25)
        .filter_map(|s| s.zoom_level)
        .filter(|z| z.is_finite() && *z > 0.0)
        .collect();
    let (zoom_min, zoom_max, zoom_change) = if zoom_vals.is_empty() {
        (None, None, None)
    } else {
        let zmin = zoom_vals.iter().copied().fold(f32::INFINITY, f32::min);
        let zmax = zoom_vals.iter().copied().fold(0.0_f32, f32::max);
        let zchg = (zmax / zmin.max(0.01)).clamp(1.0, 12.0);
        (Some(zmin), Some(zmax), Some(zchg))
    };

    let rating = QualityBand::from_score(overall_score);

    let mut flags = Vec::new();
    if mean_sharpness >= 0.58 {
        flags.push("sharp".into());
    } else if mean_sharpness < 0.34 {
        flags.push("soft-focus".into());
    }
    if !impact_times.is_empty() {
        flags.push("impact".into());
    }
    if max_shake >= 0.45 && impact_times.is_empty() {
        flags.push("shaky".into());
    } else if mean_motion >= 0.14 && mean_shake <= 0.26 {
        flags.push("smooth-motion".into());
    } else if mean_motion < 0.07 && mean_shake < 0.14 {
        flags.push("static".into());
    }
    if mean_highlight_clip >= 0.18 {
        flags.push("overexposed".into());
    }
    if mean_shadow_clip >= 0.28 {
        flags.push("dark".into());
    }
    if let Some(ma) = mean_artifacts {
        if ma >= 0.35 || max_artifacts.unwrap_or(0.0) >= 0.55 {
            if mean_analog_artifacts.unwrap_or(0.0) >= mean_digital_artifacts.unwrap_or(0.0)
                && mean_analog_artifacts.unwrap_or(0.0) >= 0.25
            {
                flags.push("analog-artifacts".into());
            }
            if mean_digital_artifacts.unwrap_or(0.0) >= 0.25 {
                flags.push("digital-artifacts".into());
            }
        } else if ma <= 0.15 {
            flags.push("clean".into());
        }
    }
    if segments
        .iter()
        .any(|s| s.flags.iter().any(|f| f == "signal-loss"))
    {
        flags.push("signal-loss".into());
    }
    if !scene_cuts.is_empty() {
        flags.push("scene-cut".into());
    }
    if zoom_change.is_some_and(|zc| zc >= 1.18) {
        flags.push("zoom".into());
    }

    let summary = build_summary_line(
        mean_sharpness,
        mean_motion,
        mean_shake,
        mean_artifacts,
        zoom_change,
        impact_times.len(),
        scene_cuts.len(),
    );

    let mut doc = ClipAnalysis {
        analyzer: QUALITY_ANALYZER_ID.to_owned(),
        version,
        duration_s,
        overall_score,
        rating,
        summary,
        best_window: None,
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
        mean_artifacts,
        max_artifacts,
        mean_analog_artifacts,
        mean_digital_artifacts,
        zoom_min,
        zoom_max,
        zoom_change,
        segments,
        proposals: Vec::new(),
    };

    doc.best_window = compute_best_window(&doc);
    doc.proposals = legacy_proposals(&doc);
    doc
}

/// Reconstructs the full public [`ClipAnalysis`] from a validated [`RunManifest`] and its
/// [`ObservationEnvelope`] records, preserving `manifest.key.analyzer_version`.
#[must_use]
pub fn project_clip_analysis(
    manifest: &RunManifest,
    observations: &[ObservationEnvelope],
) -> ClipAnalysis {
    let mut segments = Vec::new();
    let mut scene_cuts = Vec::new();
    let mut impact_times = Vec::new();

    for obs in observations {
        match (obs.kind.as_str(), obs.schema) {
            (k, s) if (k, s) == QUALITY_SEGMENT_SCHEMA || (k, s) == QUALITY_SEGMENT_V2_SCHEMA => {
                if let Some(seg) = segment_from_envelope(obs) {
                    segments.push(seg);
                }
            }
            (k, s) if (k, s) == SCENE_CUT_SCHEMA => {
                if let Some(us) = obs.start_us {
                    #[allow(clippy::cast_precision_loss)]
                    scene_cuts.push((us as f64 / 1_000_000.0 * 10.0).round() / 10.0);
                }
            }
            (k, s) if (k, s) == QUALITY_IMPACT_SCHEMA => {
                if let Some(us) = obs.start_us {
                    #[allow(clippy::cast_precision_loss)]
                    impact_times.push((us as f64 / 1_000_000.0 * 10.0).round() / 10.0);
                }
            }
            _ => {}
        }
    }

    #[allow(clippy::cast_precision_loss)]
    let duration_s = manifest.duration_us.map_or_else(
        || segments.last().map_or(0.0, |s| s.end_s),
        |u| u.max(0) as f64 / 1_000_000.0,
    );

    finalize_clip_analysis(
        manifest.key.analyzer_version,
        duration_s,
        segments,
        scene_cuts,
        impact_times,
    )
}

/// Convenience helper computing the compact [`ClipAnalysisSummary`] directly from observations.
#[must_use]
pub fn project_clip_summary(
    manifest: &RunManifest,
    observations: &[ObservationEnvelope],
) -> ClipAnalysisSummary {
    project_clip_analysis(manifest, observations).to_summary()
}

fn segment_from_envelope(obs: &ObservationEnvelope) -> Option<SegmentObservation> {
    let obj = obs.payload.as_object()?;
    let f = |k: &str| -> f32 {
        #[allow(clippy::cast_possible_truncation)]
        {
            obj.get(k)
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0) as f32
        }
    };
    let opt_f = |k: &str| -> Option<f32> {
        #[allow(clippy::cast_possible_truncation)]
        obj.get(k)
            .and_then(serde_json::Value::as_f64)
            .map(|v| (v as f32).clamp(0.0, 1.0))
    };
    let opt_raw_f = |k: &str| -> Option<f32> {
        #[allow(clippy::cast_possible_truncation)]
        obj.get(k)
            .and_then(serde_json::Value::as_f64)
            .map(|v| v as f32)
    };
    let sharpness = f("sharpness").clamp(0.0, 1.0);
    let exposure = f("exposure").clamp(0.0, 1.0);
    let motion = f("motion").clamp(0.0, 1.0);
    let shake = f("shake").clamp(0.0, 1.0);
    let jerk = f("jerk").clamp(0.0, 1.0);
    let zoom_level = opt_raw_f("zoom_level").map(|v| v.clamp(0.25, 12.0));
    let zoom_rate = opt_raw_f("zoom_rate").map(|v| v.clamp(-6.0, 6.0));
    let zoom_confidence = opt_f("zoom_confidence");
    let zoom_cause = obj
        .get("zoom_cause")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned);
    let dynamics = obj
        .get("dynamics")
        .and_then(|v| serde_json::from_value::<SegmentDynamics>(v.clone()).ok());
    let artifacts = opt_f("artifacts");
    let analog_artifacts = opt_f("analog_artifacts");
    let digital_artifacts = opt_f("digital_artifacts");
    let artifact_detail = obj
        .get("artifact_detail")
        .and_then(|v| serde_json::from_value::<ArtifactBreakdown>(v.clone()).ok());
    let confidence = obj
        .get("confidence")
        .and_then(|v| serde_json::from_value::<SegmentConfidence>(v.clone()).ok());
    let valid_fraction = opt_f("valid_fraction");
    let stability = (1.0 - shake).clamp(0.0, 1.0);
    let mean_luma = f("mean_luma").clamp(0.0, 1.0);
    let shadow_clip = f("shadow_clip").clamp(0.0, 1.0);
    let highlight_clip = f("highlight_clip").clamp(0.0, 1.0);
    let contrast = f("contrast").clamp(0.0, 1.0);
    let scene_cut = obj
        .get("scene_cut")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let impact = obj
        .get("impact")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    #[allow(clippy::cast_possible_truncation)]
    let coverage_span = obj
        .get("coverage_span")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as u32;
    let flags = obj
        .get("flags")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();

    #[allow(clippy::cast_precision_loss)]
    let start_s = obs.start_us.unwrap_or(0) as f64 / 1_000_000.0;
    #[allow(clippy::cast_precision_loss)]
    let end_s = obs.end_us.unwrap_or(obs.start_us.unwrap_or(0)) as f64 / 1_000_000.0;

    let mut seg = SegmentObservation {
        start_s,
        end_s,
        quality: 0.0,
        rating: QualityBand::Fair,
        sharpness,
        exposure,
        stability,
        motion,
        shake,
        jerk,
        zoom_level,
        zoom_rate,
        zoom_confidence,
        zoom_cause,
        dynamics,
        artifacts,
        analog_artifacts,
        digital_artifacts,
        artifact_detail,
        confidence,
        valid_fraction,
        mean_luma,
        shadow_clip,
        highlight_clip,
        contrast,
        scene_cut,
        impact,
        coverage_span,
        flags,
    };
    seg.quality = compute_segment_quality(&seg);
    seg.rating = QualityBand::from_score(seg.quality);
    Some(seg)
}

/// Builds transparent objective trait flags for one segment.
#[must_use]
pub fn build_segment_flags(seg: &SegmentObservation) -> Vec<String> {
    let mut flags = Vec::new();
    let conf = seg.confidence.unwrap_or_default();
    if let Some(detail) = &seg.artifact_detail {
        if detail.signal_loss.unwrap_or(0.0) >= 0.65 || seg.valid_fraction.unwrap_or(1.0) < 0.15 {
            flags.push("signal-loss".into());
        }
        if detail.snow.unwrap_or(0.0) >= 0.40 || detail.static_band.unwrap_or(0.0) >= 0.45 {
            flags.push("analog-static".into());
        }
        if detail.line_tear.unwrap_or(0.0) >= 0.35 {
            flags.push("line-tear".into());
        }
        if detail.combing.unwrap_or(0.0) >= 0.35 {
            flags.push("combing".into());
        }
        if detail.blockiness.unwrap_or(0.0) >= 0.40
            || detail.macroblock_collapse.unwrap_or(0.0) >= 0.40
        {
            flags.push("blocky".into());
        }
        if detail.color_dropout.unwrap_or(0.0) >= 0.50 {
            flags.push("color-dropout".into());
        }
    }
    if let Some(a) = seg.artifacts {
        if a >= 0.40 {
            if seg.analog_artifacts.unwrap_or(0.0) >= 0.35 {
                flags.push("analog-artifacts".into());
            }
            if seg.digital_artifacts.unwrap_or(0.0) >= 0.35 {
                flags.push("digital-artifacts".into());
            }
        } else if a <= 0.15 {
            flags.push("clean".into());
        }
    }
    if conf.sharpness >= 0.25 {
        if seg.sharpness >= 0.60 {
            flags.push("sharp".into());
        } else if seg.sharpness < 0.32 {
            flags.push("soft-focus".into());
        }
    }
    if conf.exposure >= 0.25 {
        if seg.mean_luma < 0.16 || seg.shadow_clip > 0.45 {
            flags.push("dark".into());
        } else if seg.mean_luma > 0.84 || seg.highlight_clip > 0.35 {
            flags.push("overexposed".into());
        }
    }
    if seg.impact {
        flags.push("impact".into());
    } else if conf.shake >= 0.25 && seg.shake >= 0.42 {
        flags.push("shaky".into());
    } else if conf.motion >= 0.25 && seg.motion >= 0.14 && seg.shake <= 0.28 {
        flags.push("smooth-motion".into());
    } else if conf.motion >= 0.25 && seg.motion < 0.06 && seg.shake < 0.12 {
        flags.push("static".into());
    }
    if conf.motion >= 0.25 && seg.motion >= 0.55 {
        flags.push("fast-motion".into());
    }
    if seg.scene_cut {
        flags.push("scene-cut".into());
    }
    if seg.zoom_confidence.unwrap_or(0.0) >= 0.35
        && let Some(zr) = seg.zoom_rate
    {
        if zr >= 0.08 {
            flags.push("zoom-in".into());
        } else if zr <= -0.08 {
            flags.push("zoom-out".into());
        }
    }
    flags
}

fn build_summary_line(
    focus: f32,
    motion: f32,
    shake: f32,
    artifacts: Option<f32>,
    zoom_change: Option<f32>,
    impacts: usize,
    cuts: usize,
) -> String {
    let mut parts = vec![format!("Focus {:.0}%", focus * 100.0)];
    if shake >= 0.45 {
        parts.push("Shaky".into());
    } else if motion >= 0.14 {
        parts.push("Smooth motion".into());
    } else {
        parts.push("Static".into());
    }
    if let Some(zc) = zoom_change
        && zc >= 1.18
    {
        parts.push(format!("Zoom {zc:.1}×"));
    }
    if let Some(a) = artifacts {
        if a >= 0.45 {
            parts.push(format!("Artifacts {:.0}%", a * 100.0));
        } else if a <= 0.15 {
            parts.push("Clean".into());
        }
    }
    if impacts > 0 {
        parts.push(format!(
            "{impacts} impact{}",
            if impacts == 1 { "" } else { "s" }
        ));
    }
    if cuts > 0 {
        parts.push(format!("{cuts} cut{}", if cuts == 1 { "" } else { "s" }));
    }
    parts.join(" · ")
}

fn compute_best_window(doc: &ClipAnalysis) -> Option<TimeWindow> {
    for lens in [SelectLens::CinematicSmooth, SelectLens::TechnicalClean] {
        let mut f = lens.filter();
        f.min_duration_s = 1.0;
        let moments = f.extract_moments(doc);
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
    doc.segments
        .iter()
        .filter(|s| !s.impact && s.valid_fraction.unwrap_or(1.0) >= 0.25)
        .max_by(|a, b| a.quality.total_cmp(&b.quality))
        .map(|s| TimeWindow {
            start_s: s.start_s,
            end_s: s.end_s,
            score: s.quality,
        })
}

fn legacy_proposals(doc: &ClipAnalysis) -> Vec<LegacyQualityProposal> {
    let mut out = Vec::new();
    if let Some(bw) = doc.best_window
        && bw.score >= 0.55
    {
        out.push(LegacyQualityProposal {
            kind: "best-window".into(),
            scope: "clip".into(),
            value: serde_json::json!({"start_s": bw.start_s, "end_s": bw.end_s}),
            confidence: bw.score,
            reason: format!(
                "cleanest span ({:.1}s–{:.1}s, score {:.0}%)",
                bw.start_s,
                bw.end_s,
                bw.score * 100.0
            ),
            analyzer: QUALITY_ANALYZER_ID.into(),
            version: doc.version,
            policy: crate::quality::ApplyPolicy::Suggest,
        });
    }
    for &t in doc.impact_times.iter().take(5) {
        let sev = doc
            .segments
            .iter()
            .find(|s| t >= s.start_s - 0.15 && t <= s.end_s + 0.15)
            .map_or(doc.max_shake, |s| s.shake.max(s.jerk))
            .clamp(0.5, 1.0);
        out.push(LegacyQualityProposal {
            kind: "impact-moment".into(),
            scope: "clip".into(),
            value: serde_json::json!({"at_s": t}),
            confidence: sev,
            reason: format!("sudden impact / violent shake detected at {t:.1}s"),
            analyzer: QUALITY_ANALYZER_ID.into(),
            version: doc.version,
            policy: crate::quality::ApplyPolicy::Suggest,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::AnalysisKey;
    use crate::observation::CoverageInfo;
    use crate::quality::QUALITY_ANALYZER_VERSION;
    use tapelib_core::id::ContentId;

    #[test]
    fn roundtrip_clip_analysis_v3_through_observations_is_lossless() {
        let orig = finalize_clip_analysis(
            QUALITY_ANALYZER_VERSION,
            6.0,
            vec![
                SegmentObservation {
                    start_s: 0.0,
                    end_s: 3.0,
                    quality: 0.0,
                    rating: QualityBand::Good,
                    sharpness: 0.85,
                    exposure: 0.80,
                    stability: 0.90,
                    motion: 0.45,
                    shake: 0.10,
                    jerk: 0.08,
                    zoom_level: Some(1.0),
                    zoom_rate: Some(0.18),
                    zoom_confidence: Some(0.85),
                    zoom_cause: Some("consistent-with-optical".into()),
                    dynamics: None,
                    artifacts: Some(0.12),
                    analog_artifacts: Some(0.12),
                    digital_artifacts: Some(0.05),
                    artifact_detail: Some(ArtifactBreakdown {
                        snow: Some(0.12),
                        blockiness: Some(0.05),
                        ..Default::default()
                    }),
                    confidence: Some(SegmentConfidence {
                        sharpness: 0.90,
                        exposure: 0.95,
                        motion: 0.90,
                        shake: 0.85,
                        artifacts: 0.92,
                    }),
                    valid_fraction: Some(0.95),
                    mean_luma: 0.52,
                    shadow_clip: 0.02,
                    highlight_clip: 0.04,
                    contrast: 0.65,
                    scene_cut: false,
                    impact: false,
                    coverage_span: 0,
                    flags: Vec::new(),
                },
                SegmentObservation {
                    start_s: 3.0,
                    end_s: 6.0,
                    quality: 0.0,
                    rating: QualityBand::Fair,
                    sharpness: 0.78,
                    exposure: 0.78,
                    stability: 0.15,
                    motion: 0.50,
                    shake: 0.85,
                    jerk: 0.90,
                    zoom_level: Some(1.65),
                    zoom_rate: Some(0.0),
                    zoom_confidence: Some(0.80),
                    zoom_cause: Some("constant".into()),
                    dynamics: None,
                    artifacts: Some(0.58),
                    analog_artifacts: Some(0.58),
                    digital_artifacts: Some(0.10),
                    artifact_detail: Some(ArtifactBreakdown {
                        snow: Some(0.58),
                        line_tear: Some(0.45),
                        ..Default::default()
                    }),
                    confidence: Some(SegmentConfidence::default()),
                    valid_fraction: Some(0.70),
                    mean_luma: 0.50,
                    shadow_clip: 0.02,
                    highlight_clip: 0.05,
                    contrast: 0.60,
                    scene_cut: true,
                    impact: true,
                    coverage_span: 0,
                    flags: Vec::new(),
                },
            ],
            vec![3.0],
            vec![4.5],
        );
        let obs = clip_analysis_to_observations(&orig);
        assert_eq!(obs[0].kind, "quality.segment");
        assert_eq!(obs[0].schema, 3);
        let manifest = RunManifest {
            schema: 1,
            run_id: "run-1".into(),
            key: AnalysisKey {
                content_id: ContentId::of(b"vid"),
                analyzer_id: QUALITY_ANALYZER_ID.into(),
                analyzer_version: QUALITY_ANALYZER_VERSION,
                params_hash: "0".repeat(32),
            },
            generation: 1,
            observations_blake3: "abc".into(),
            observations_bytes: 100,
            observation_count: obs.len() as u64,
            kind_counts: std::collections::BTreeMap::new(),
            duration_us: Some(6_000_000),
            sampled_frames: Some(36),
            source_frame_count: None,
            coverage: CoverageInfo::default(),
            inputs: Vec::new(),
            worker_id: "host".into(),
            completed_at: "2026-12-22T00:00:00Z".into(),
        };
        let rebuilt = project_clip_analysis(&manifest, &obs);
        assert_eq!(rebuilt.version, QUALITY_ANALYZER_VERSION);
        assert_eq!(rebuilt.segments.len(), 2);
        assert_eq!(rebuilt.scene_cuts, vec![3.0]);
        assert_eq!(rebuilt.impact_times, vec![4.5]);
        assert!((rebuilt.segments[0].sharpness - 0.85).abs() < 1e-5);
        assert_eq!(rebuilt.segments[0].artifacts, Some(0.12));
        assert_eq!(rebuilt.segments[1].analog_artifacts, Some(0.58));
        assert_eq!(rebuilt.segments[0].zoom_level, Some(1.0));
        assert_eq!(rebuilt.segments[1].zoom_level, Some(1.65));
        assert_eq!(
            rebuilt.segments[0].zoom_cause.as_deref(),
            Some("consistent-with-optical")
        );
        assert!(rebuilt.zoom_max.unwrap_or(0.0) >= 1.64);
        assert!(rebuilt.best_window.is_some());
    }

    #[test]
    fn weakest_link_gate_pushes_single_fatal_flaw_to_poor() {
        let base = SegmentObservation {
            start_s: 0.0,
            end_s: 2.0,
            quality: 0.0,
            rating: QualityBand::Fair,
            sharpness: 0.85,
            exposure: 0.85,
            stability: 0.90,
            motion: 0.10,
            shake: 0.10,
            jerk: 0.05,
            zoom_level: None,
            zoom_rate: None,
            zoom_confidence: None,
            zoom_cause: None,
            dynamics: None,
            artifacts: Some(0.05),
            analog_artifacts: Some(0.02),
            digital_artifacts: Some(0.05),
            artifact_detail: None,
            confidence: Some(SegmentConfidence {
                sharpness: 0.9,
                exposure: 0.9,
                motion: 0.9,
                shake: 0.9,
                artifacts: 0.92,
            }),
            valid_fraction: Some(1.0),
            mean_luma: 0.50,
            shadow_clip: 0.0,
            highlight_clip: 0.0,
            contrast: 0.50,
            scene_cut: false,
            impact: false,
            coverage_span: 1,
            flags: Vec::new(),
        };
        let q_clean = compute_segment_quality(&base);
        assert!(q_clean >= 0.80, "clean segment must stay high: {q_clean:.2}");

        let mut blurry = base.clone();
        blurry.sharpness = 0.05;
        let q_blur = compute_segment_quality(&blurry);
        assert!(
            q_blur <= 0.30,
            "severely blurry segment must score Poor, not ~0.57: {q_blur:.2}"
        );

        let mut breakup = base;
        breakup.artifacts = Some(0.85);
        let q_art = compute_segment_quality(&breakup);
        assert!(
            q_art <= 0.45,
            "heavy 85% breakup must score low: {q_art:.2}"
        );
    }
}
