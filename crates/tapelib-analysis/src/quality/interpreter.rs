//! Pure stage-2 [`Interpreter`]s for quality observations (`quality.segment@2`,
//! `quality.impact@1`, `scene.cut@1`) and marker observations (`marker.detected@1`).

use tapelib_core::event::{AnnotationEvidence, AnnotationSource, AnnotationTarget, RuleRef};

use crate::interpreter::{InterpretationContext, Interpreter, ObservationSet};
use crate::marker::MarkerCodec;
use crate::observation::ObservationEnvelope;
use crate::proposal::Proposal;
use crate::quality::QUALITY_INTERPRETER_VERSION;
use crate::quality::projection::project_clip_analysis;

/// Pure interpreter that turns `quality.segment@2`, `quality.impact@1`, and `scene.cut@1`
/// observations into deterministic `best-window`, `impact-moment`, and `chapter` proposals.
#[derive(Debug, Clone, Copy, Default)]
pub struct QualityInterpreter;

impl Interpreter for QualityInterpreter {
    fn id(&self) -> &'static str {
        "quality.selects"
    }

    fn version(&self) -> u32 {
        QUALITY_INTERPRETER_VERSION
    }

    fn consumes(&self) -> &'static [&'static str] {
        &[
            "quality.segment@3",
            "quality.segment@2",
            "quality.impact@1",
            "scene.cut@1",
        ]
    }

    fn interpret(
        &self,
        ctx: &InterpretationContext<'_>,
        observations: &ObservationSet,
    ) -> Vec<Proposal> {
        let envelopes: Vec<ObservationEnvelope> = observations
            .records
            .iter()
            .map(|r| r.envelope.clone())
            .collect();
        let projected = project_clip_analysis(&observations.manifest, &envelopes);
        let rule = RuleRef {
            id: self.id().into(),
            version: self.version(),
        };
        let cid = ctx.subject.content;
        let run_id = observations.manifest.run_id.clone();

        let mut proposals = Vec::new();
        if let Some(bw) = projected.best_window
            && bw.score >= 0.55
        {
            #[allow(clippy::cast_possible_truncation)]
            let start_us = (bw.start_s.max(0.0) * 1_000_000.0).round() as i64;
            #[allow(clippy::cast_possible_truncation)]
            let end_us = (bw.end_s.max(bw.start_s) * 1_000_000.0).round() as i64;
            let evidence = observations
                .records
                .iter()
                .filter(|r| {
                    r.envelope.kind == "quality.segment"
                        && r.envelope.start_us.is_some_and(|s| s < end_us)
                        && r.envelope.end_us.is_some_and(|e| e > start_us)
                })
                .take(8)
                .map(|r| AnnotationEvidence {
                    run_id: run_id.clone(),
                    ordinal: r.ordinal,
                })
                .collect();
            proposals.push(Proposal::new(
                rule.clone(),
                "best-window",
                1,
                AnnotationTarget::Range {
                    content: cid,
                    start_us,
                    end_us,
                },
                serde_json::json!({
                    "start_s": (bw.start_s * 10.0).round() / 10.0,
                    "end_s": (bw.end_s * 10.0).round() / 10.0,
                    "score": (f64::from(bw.score) * 100.0).round() / 100.0,
                }),
                AnnotationSource::Inferred,
                bw.score,
                evidence,
                format!(
                    "cleanest contiguous span ({:.1}s–{:.1}s, score {:.0}%)",
                    bw.start_s,
                    bw.end_s,
                    bw.score * 100.0
                ),
            ));
        }

        let mut impact_count = 0usize;
        for rec in &observations.records {
            if rec.envelope.kind == "quality.impact" && impact_count < 5 {
                let impact_us = rec.envelope.start_us.unwrap_or(0);
                #[allow(clippy::cast_precision_loss)]
                let impact_sec = (impact_us as f64 / 1_000_000.0 * 10.0).round() / 10.0;
                #[allow(clippy::cast_possible_truncation)]
                let sev = rec
                    .envelope
                    .payload
                    .get("severity")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.8) as f32;
                proposals.push(Proposal::new(
                    rule.clone(),
                    "impact-moment",
                    1,
                    AnnotationTarget::Range {
                        content: cid,
                        start_us: impact_us,
                        end_us: impact_us,
                    },
                    serde_json::json!({ "at_s": impact_sec, "severity": sev }),
                    AnnotationSource::Inferred,
                    sev.clamp(0.5, 1.0),
                    vec![AnnotationEvidence {
                        run_id: run_id.clone(),
                        ordinal: rec.ordinal,
                    }],
                    format!("sudden impact / violent shake at {impact_sec:.1}s"),
                ));
                impact_count += 1;
            }
        }

        proposals
    }
}

/// Pure interpreter that turns `marker.detected@1` observations into `location`, `project`,
/// and `note` proposals (and `clock-offset` proposals when clock context is supplied).
#[derive(Debug, Clone, Copy, Default)]
pub struct MarkerInterpreter;

impl Interpreter for MarkerInterpreter {
    fn id(&self) -> &'static str {
        "marker.metadata"
    }

    fn version(&self) -> u32 {
        1
    }

    fn consumes(&self) -> &'static [&'static str] {
        &["marker.detected@1"]
    }

    fn interpret(
        &self,
        ctx: &InterpretationContext<'_>,
        observations: &ObservationSet,
    ) -> Vec<Proposal> {
        let rule = RuleRef {
            id: self.id().into(),
            version: self.version(),
        };
        let cid = ctx.subject.content;
        let run_id = observations.manifest.run_id.clone();
        let mut out = Vec::new();

        for rec in &observations.records {
            if rec.envelope.kind != "marker.detected" {
                continue;
            }
            let Some(raw) = rec
                .envelope
                .payload
                .get("raw")
                .and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            let Some(parsed) = MarkerCodec::parse(raw) else {
                continue;
            };
            #[allow(clippy::cast_possible_truncation)]
            let conf = rec.envelope.confidence.unwrap_or(0.9) as f32;
            let evidence = vec![AnnotationEvidence {
                run_id: run_id.clone(),
                ordinal: rec.ordinal,
            }];

            if let Some(loc) = parsed.location {
                out.push(Proposal::new(
                    rule.clone(),
                    "location",
                    1,
                    AnnotationTarget::Clip { content: cid },
                    serde_json::to_value(loc).unwrap_or_default(),
                    AnnotationSource::Measurement,
                    conf,
                    evidence.clone(),
                    format!("marker GPS ({:.5}, {:.5})", loc.lat, loc.lon),
                ));
            }
            if let Some(proj) = parsed.project {
                out.push(Proposal::new(
                    rule.clone(),
                    "project",
                    1,
                    AnnotationTarget::Clip { content: cid },
                    serde_json::json!({ "name": proj }),
                    AnnotationSource::Measurement,
                    conf,
                    evidence.clone(),
                    format!("marker project {proj:?}"),
                ));
            }
            if let Some(note) = parsed.note {
                out.push(Proposal::new(
                    rule.clone(),
                    "note",
                    1,
                    AnnotationTarget::Clip { content: cid },
                    serde_json::json!({ "text": note }),
                    AnnotationSource::Measurement,
                    conf,
                    evidence,
                    "marker note",
                ));
            }
        }
        out
    }
}

/// Returns all built-in pure stage-2 interpreters.
#[must_use]
pub fn builtin_interpreters() -> Vec<Box<dyn Interpreter>> {
    vec![Box::new(QualityInterpreter), Box::new(MarkerInterpreter)]
}
