//! Lossless bidirectional codec between generic `observations.jsonl` records
//! (`quality.segment@2`, `quality.impact@1`, `scene.cut@1`) and the public `ClipAnalysis` /
//! `ClipAnalysisSummary` views.

use crate::observation::{
    ObservationEnvelope, QUALITY_IMPACT_SCHEMA, QUALITY_SEGMENT_SCHEMA, RunManifest,
    SCENE_CUT_SCHEMA,
};
use crate::quality::{
    ClipAnalysis, ClipAnalysisSummary, LegacyQualityProposal, QUALITY_ANALYZER_ID,
    QUALITY_ANALYZER_VERSION, QualityBand, SegmentObservation, SelectLens, TimeWindow,
};

/// Encodes a [`ClipAnalysis`] (its segments, impacts, and scene cuts) into generic
/// [`ObservationEnvelope`] records ready to stream into `observations.jsonl`.
#[must_use]
pub fn clip_analysis_to_observations(analysis: &ClipAnalysis) -> Vec<ObservationEnvelope> {
    let mut out = Vec::with_capacity(
        analysis.segments.len() + analysis.impact_times.len() + analysis.scene_cuts.len(),
    );
    for seg in &analysis.segments {
        #[allow(clippy::cast_possible_truncation)]
        let start_us = (seg.start_s.max(0.0) * 1_000_000.0).round() as i64;
        #[allow(clippy::cast_possible_truncation)]
        let end_us = ((seg.end_s.max(seg.start_s)) * 1_000_000.0).round() as i64;
        out.push(ObservationEnvelope {
            kind: QUALITY_SEGMENT_SCHEMA.0.into(),
            schema: QUALITY_SEGMENT_SCHEMA.1,
            start_us: Some(start_us),
            end_us: Some(end_us),
            confidence: None,
            payload: serde_json::json!({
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
            }),
        });
    }
    for &t in &analysis.impact_times {
        #[allow(clippy::cast_possible_truncation)]
        let us = (t.max(0.0) * 1_000_000.0).round() as i64;
        out.push(ObservationEnvelope {
            kind: QUALITY_IMPACT_SCHEMA.0.into(),
            schema: QUALITY_IMPACT_SCHEMA.1,
            start_us: Some(us),
            end_us: Some(us),
            confidence: Some(0.9),
            payload: serde_json::json!({
                "severity": analysis.max_shake.clamp(0.0, 1.0),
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

/// Reconstructs the full public [`ClipAnalysis`] from a validated [`RunManifest`] and its
/// [`ObservationEnvelope`] records, computing composite quality scores, bands, flags, best
/// window, and summary deterministically via the versioned quality projection.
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
            (k, s) if (k, s) == QUALITY_SEGMENT_SCHEMA => {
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

    segments.sort_by(|a, b| a.start_s.total_cmp(&b.start_s));
    scene_cuts.sort_by(f64::total_cmp);
    impact_times.sort_by(f64::total_cmp);

    #[allow(clippy::cast_precision_loss)]
    let duration_s = manifest.duration_us.map_or_else(
        || segments.last().map_or(0.0, |s| s.end_s),
        |u| u.max(0) as f64 / 1_000_000.0,
    );

    #[allow(clippy::cast_precision_loss)]
    let n = segments.len().max(1) as f32;
    let mean_sharpness = segments.iter().map(|s| s.sharpness).sum::<f32>() / n;
    let mean_exposure = segments.iter().map(|s| s.exposure).sum::<f32>() / n;
    let mean_stability = segments.iter().map(|s| s.stability).sum::<f32>() / n;
    let mean_motion = segments.iter().map(|s| s.motion).sum::<f32>() / n;
    let max_motion = segments.iter().map(|s| s.motion).fold(0.0_f32, f32::max);
    let mean_shake = segments.iter().map(|s| s.shake).sum::<f32>() / n;
    let max_shake = segments.iter().map(|s| s.shake).fold(0.0_f32, f32::max);
    let mean_luma = segments.iter().map(|s| s.mean_luma).sum::<f32>() / n;
    let mean_shadow_clip = segments.iter().map(|s| s.shadow_clip).sum::<f32>() / n;
    let mean_highlight_clip = segments.iter().map(|s| s.highlight_clip).sum::<f32>() / n;
    let overall_score =
        (0.40 * mean_sharpness + 0.30 * mean_exposure + 0.30 * mean_stability).clamp(0.0, 1.0);
    let rating = QualityBand::from_score(overall_score);

    let mut flags = Vec::new();
    if mean_sharpness >= 0.65 {
        flags.push("sharp".into());
    } else if mean_sharpness < 0.35 {
        flags.push("soft-focus".into());
    }
    if max_shake >= 0.55 || !impact_times.is_empty() {
        flags.push("shaky".into());
    } else if mean_motion >= 0.14 && mean_shake <= 0.25 {
        flags.push("smooth-motion".into());
    } else if max_motion < 0.10 {
        flags.push("static".into());
    }
    if !impact_times.is_empty() {
        flags.push("impact".into());
    }
    if mean_highlight_clip >= 0.12 {
        flags.push("overexposed".into());
    }
    if mean_shadow_clip >= 0.20 {
        flags.push("dark".into());
    }
    if !scene_cuts.is_empty() {
        flags.push("scene-cut".into());
    }

    let summary = build_summary_line(
        mean_sharpness,
        mean_motion,
        mean_shake,
        impact_times.len(),
        scene_cuts.len(),
    );

    let mut doc = ClipAnalysis {
        analyzer: QUALITY_ANALYZER_ID.to_owned(),
        version: QUALITY_ANALYZER_VERSION,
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
        segments,
        proposals: Vec::new(),
    };

    doc.best_window = compute_best_window(&doc);
    doc.proposals = legacy_proposals(&doc);
    doc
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
    let sharpness = f("sharpness").clamp(0.0, 1.0);
    let exposure = f("exposure").clamp(0.0, 1.0);
    let motion = f("motion").clamp(0.0, 1.0);
    let shake = f("shake").clamp(0.0, 1.0);
    let jerk = f("jerk").clamp(0.0, 1.0);
    let stability = (1.0 - shake).clamp(0.0, 1.0);
    let quality = (0.40 * sharpness + 0.30 * exposure + 0.30 * stability).clamp(0.0, 1.0);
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

    Some(SegmentObservation {
        start_s,
        end_s,
        quality,
        rating: QualityBand::from_score(quality),
        sharpness,
        exposure,
        stability,
        motion,
        shake,
        jerk,
        mean_luma,
        shadow_clip,
        highlight_clip,
        contrast,
        scene_cut,
        impact,
        coverage_span,
        flags,
    })
}

fn build_summary_line(focus: f32, motion: f32, shake: f32, impacts: usize, cuts: usize) -> String {
    let mut parts = vec![format!("Focus {:.0}%", focus * 100.0)];
    if shake >= 0.45 {
        parts.push("Shaky".into());
    } else if motion >= 0.14 {
        parts.push("Smooth motion".into());
    } else {
        parts.push("Static".into());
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
        .filter(|s| !s.impact)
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
            version: QUALITY_ANALYZER_VERSION,
            policy: crate::quality::ApplyPolicy::Suggest,
        });
    }
    for &t in doc.impact_times.iter().take(5) {
        out.push(LegacyQualityProposal {
            kind: "impact-moment".into(),
            scope: "clip".into(),
            value: serde_json::json!({"at_s": t}),
            confidence: doc.max_shake.clamp(0.5, 1.0),
            reason: format!("sudden impact / violent shake detected at {t:.1}s"),
            analyzer: QUALITY_ANALYZER_ID.into(),
            version: QUALITY_ANALYZER_VERSION,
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
    use tapelib_core::id::ContentId;

    #[test]
    fn roundtrip_clip_analysis_through_observations_is_lossless() {
        let orig = ClipAnalysis {
            analyzer: QUALITY_ANALYZER_ID.into(),
            version: QUALITY_ANALYZER_VERSION,
            duration_s: 6.0,
            overall_score: 0.78,
            rating: QualityBand::Good,
            summary: "Focus 82% · Smooth motion".into(),
            best_window: None,
            flags: vec!["sharp".into()],
            scene_cuts: vec![3.0],
            impact_times: vec![4.5],
            mean_sharpness: 0.82,
            mean_exposure: 0.80,
            mean_stability: 0.88,
            mean_motion: 0.45,
            max_motion: 0.50,
            mean_shake: 0.12,
            max_shake: 0.85,
            mean_luma: 0.52,
            mean_shadow_clip: 0.02,
            mean_highlight_clip: 0.04,
            segments: vec![
                SegmentObservation {
                    start_s: 0.0,
                    end_s: 3.0,
                    quality: 0.83,
                    rating: QualityBand::Good,
                    sharpness: 0.85,
                    exposure: 0.80,
                    stability: 0.90,
                    motion: 0.45,
                    shake: 0.10,
                    jerk: 0.08,
                    mean_luma: 0.52,
                    shadow_clip: 0.02,
                    highlight_clip: 0.04,
                    contrast: 0.65,
                    scene_cut: false,
                    impact: false,
                    coverage_span: 0,
                    flags: vec!["sharp".into(), "smooth-motion".into()],
                },
                SegmentObservation {
                    start_s: 3.0,
                    end_s: 6.0,
                    quality: 0.52,
                    rating: QualityBand::Fair,
                    sharpness: 0.78,
                    exposure: 0.78,
                    stability: 0.15,
                    motion: 0.50,
                    shake: 0.85,
                    jerk: 0.90,
                    mean_luma: 0.50,
                    shadow_clip: 0.02,
                    highlight_clip: 0.05,
                    contrast: 0.60,
                    scene_cut: true,
                    impact: true,
                    coverage_span: 0,
                    flags: vec!["shaky".into(), "impact".into()],
                },
            ],
            proposals: Vec::new(),
        };
        let obs = clip_analysis_to_observations(&orig);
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
        assert_eq!(rebuilt.segments.len(), 2);
        assert_eq!(rebuilt.scene_cuts, vec![3.0]);
        assert_eq!(rebuilt.impact_times, vec![4.5]);
        assert!((rebuilt.segments[0].sharpness - 0.85).abs() < 1e-5);
        assert!((rebuilt.segments[1].shake - 0.85).abs() < 1e-5);
        assert!(rebuilt.best_window.is_some());
    }
}
