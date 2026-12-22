//! Single effective-value field resolver (`docs/content-analysis.md` seam 1).
//!
//! Collects every candidate value for capture time, GPS location, project, note, and tags
//! from file probes, filenames, filesystem mtimes, clock periods, and durable journaled
//! `annotation.accepted` decisions — never discarding alternative evidence or conflicts.

use std::collections::BTreeSet;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use tapelib_analysis::candidate::{
    EvidenceRef, FieldCandidate, FieldConfidence, FieldSource, LocationValue, ResolvedField,
    resolve_location, resolve_scalar, resolve_set,
};
use tapelib_core::event::{AnnotationAccepted, AnnotationSource, AnnotationTarget, ClockPeriod};
use tapelib_core::id::ContentId;

use crate::time::{RawTime, Source, corrected};
use crate::{Clip, FileFact};

/// Complete resolved field view for one clip (served by `GET /v1/contents/{cid}/fields` and
/// consumed by inspectors, XMP sidecars, and search).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ClipFields {
    pub content: ContentId,
    /// RFC 3339 capture time candidates with source, confidence, and conflicts.
    pub capture_time: ResolvedField<String>,
    /// Separate ingest upper bound: footage existed no later than this server timestamp.
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>, format = DateTime))]
    pub ingested_upper_bound: Option<Timestamp>,
    pub location: ResolvedField<LocationValue>,
    pub project: ResolvedField<String>,
    pub note: ResolvedField<String>,
    pub tags: Vec<String>,
}

/// One journaled accepted annotation paired with its journal sequence number.
#[derive(Debug, Clone)]
pub struct AcceptedDecision<'a> {
    pub seq: u64,
    pub body: &'a AnnotationAccepted,
}

fn source_from_annotation(body: &AnnotationAccepted) -> FieldSource {
    match body.source {
        AnnotationSource::User => FieldSource::User {
            actor: match &body.actor {
                tapelib_core::event::DecisionActor::User { actor } => actor.clone(),
                tapelib_core::event::DecisionActor::Policy { name, .. } => name.clone(),
            },
        },
        AnnotationSource::Measurement => FieldSource::Measurement {
            method: body
                .interpreter
                .as_ref()
                .map_or_else(|| "measurement".into(), |r| r.id.clone()),
        },
        AnnotationSource::Metadata => FieldSource::Metadata {
            reader: "journal".into(),
            field: body.kind.clone(),
        },
        AnnotationSource::Inferred => FieldSource::Inferred {
            rule: body
                .interpreter
                .as_ref()
                .map_or_else(|| "inferred".into(), |r| r.id.clone()),
        },
    }
}

fn decision_applies_to_clip(target: &AnnotationTarget, clip: &Clip) -> bool {
    match target {
        AnnotationTarget::Clip { content } | AnnotationTarget::Range { content, .. } => {
            *content == clip.id
        }
        AnnotationTarget::Session { device, .. } => clip.device.as_deref() == Some(device.as_str()),
        AnnotationTarget::Window {
            start,
            end,
            devices,
        } => {
            let in_time = clip.time.is_some_and(|t| t >= *start && t <= *end);
            let in_dev = devices.is_empty()
                || clip
                    .device
                    .as_deref()
                    .is_some_and(|d| devices.iter().any(|x| x == d));
            in_time && in_dev
        }
        AnnotationTarget::Shoot { .. } => false,
        AnnotationTarget::Relation { points } => points.iter().any(|p| p.content == clip.id),
    }
}

/// Resolves every field candidate for `clip` from its file fact, clock periods, base tags,
/// and durable `annotation.accepted` journal decisions.
#[must_use]
pub fn resolve_clip_fields(
    clip: &Clip,
    fact: Option<&FileFact>,
    periods: &[ClockPeriod],
    accepted: &[AcceptedDecision<'_>],
    base_tags: &[String],
    default_tz: &str,
) -> ClipFields {
    let mut time_cands: Vec<FieldCandidate<String>> = Vec::new();
    let mut loc_cands: Vec<FieldCandidate<LocationValue>> = Vec::new();
    let mut proj_cands: Vec<FieldCandidate<String>> = Vec::new();
    let mut note_cands: Vec<FieldCandidate<String>> = Vec::new();
    let mut tag_cands: Vec<FieldCandidate<String>> = base_tags
        .iter()
        .enumerate()
        .map(|(i, t)| FieldCandidate {
            id: format!("tag-base-{i}"),
            value: t.clone(),
            source: FieldSource::User {
                actor: "tags".into(),
            },
            confidence: FieldConfidence::default(),
            evidence: Vec::new(),
            decision_seq: None,
        })
        .collect();

    // 1. Collect ALL raw time candidates (metadata, filename, mtime) — never discard alternatives!
    if let Some(f) = fact {
        if let Some(probe) = &f.probe {
            if let Some(ct) = probe.create_time()
                && let Ok(civil) = ct.digits.parse::<jiff::civil::DateTime>()
            {
                let raw = RawTime {
                    civil,
                    offset_min: ct.offset_min,
                    source: Source::Metadata,
                };
                let (ts_opt, conf) = corrected(
                    Some(&raw),
                    clip.device.as_deref(),
                    periods,
                    f.ingested_at,
                    default_tz,
                );
                if let Some(ts) = ts_opt {
                    let is_measured = conf == crate::time::Confidence::Measured;
                    time_cands.push(FieldCandidate {
                        id: if is_measured {
                            "time-measured-period".into()
                        } else {
                            "time-probe-metadata".into()
                        },
                        value: ts.to_string(),
                        source: if is_measured {
                            FieldSource::Measurement {
                                method: "clock-period".into(),
                            }
                        } else {
                            FieldSource::Metadata {
                                reader: "probe".into(),
                                field: "create_time".into(),
                            }
                        },
                        confidence: FieldConfidence {
                            score: if is_measured { 0.95 } else { 0.80 },
                            uncertainty: Some(1000.0),
                        },
                        evidence: vec![EvidenceRef::Probe {
                            content: clip.id,
                            field: "create_time".into(),
                        }],
                        decision_seq: None,
                    });
                }
            }

            // GPS metadata from probe (if present).
            if let (Some(lat), Some(lon)) = (probe.num("gps_lat"), probe.num("gps_lon")) {
                loc_cands.push(FieldCandidate {
                    id: "loc-probe-gps".into(),
                    value: LocationValue {
                        lat,
                        lon,
                        alt_m: probe.num("gps_alt"),
                        accuracy_m: Some(25.0),
                    },
                    source: FieldSource::Metadata {
                        reader: "probe".into(),
                        field: "gps".into(),
                    },
                    confidence: FieldConfidence {
                        score: 0.85,
                        uncertainty: Some(25.0),
                    },
                    evidence: vec![EvidenceRef::Probe {
                        content: clip.id,
                        field: "gps".into(),
                    }],
                    decision_seq: None,
                });
            }
        }

        if let Some(ns) = f.mtime_ns
            && let Ok(ts) = Timestamp::from_nanosecond(ns)
        {
            let civil = TimeZone::UTC.to_datetime(ts);
            let raw = RawTime {
                civil,
                offset_min: None,
                source: Source::Mtime,
            };
            let (ts_opt, _) = corrected(
                Some(&raw),
                clip.device.as_deref(),
                periods,
                f.ingested_at,
                default_tz,
            );
            if let Some(t) = ts_opt {
                time_cands.push(FieldCandidate {
                    id: "time-carrier-mtime".into(),
                    value: t.to_string(),
                    source: FieldSource::Inferred {
                        rule: "carrier-mtime".into(),
                    },
                    confidence: FieldConfidence {
                        score: 0.45,
                        uncertainty: Some(2000.0),
                    },
                    evidence: vec![EvidenceRef::Occurrence {
                        ingest: f.ingest,
                        path: f.path.clone(),
                    }],
                    decision_seq: None,
                });
            }
        }
    } else if let Some(t) = clip.time {
        time_cands.push(FieldCandidate {
            id: "time-clip".into(),
            value: t.to_string(),
            source: FieldSource::Metadata {
                reader: "organizer".into(),
                field: "time".into(),
            },
            confidence: FieldConfidence {
                score: 0.75,
                uncertainty: Some(1000.0),
            },
            evidence: Vec::new(),
            decision_seq: None,
        });
    }

    // 2. Fold in durable journaled `annotation.accepted` decisions.
    for dec in accepted {
        if !decision_applies_to_clip(&dec.body.target, clip) {
            continue;
        }
        let source = source_from_annotation(dec.body);
        let mut evidence: Vec<EvidenceRef> = dec
            .body
            .evidence
            .iter()
            .map(|e| EvidenceRef::Observation {
                run_id: e.run_id.clone(),
                ordinal: e.ordinal,
            })
            .collect();
        evidence.push(EvidenceRef::Decision { seq: dec.seq });

        match dec.body.kind.as_str() {
            "capture-time" | "clock-offset" => {
                if let Some(ts_str) = dec
                    .body
                    .value
                    .get("capture_time")
                    .or_else(|| dec.body.value.get("reference_time"))
                    .and_then(serde_json::Value::as_str)
                {
                    let unc_ms = dec
                        .body
                        .value
                        .get("uncertainty_us")
                        .and_then(serde_json::Value::as_f64)
                        .map(|u| u / 1000.0);
                    time_cands.push(FieldCandidate {
                        id: format!("dec-{}", dec.seq),
                        value: ts_str.to_owned(),
                        source,
                        confidence: FieldConfidence {
                            score: 0.95,
                            uncertainty: unc_ms,
                        },
                        evidence,
                        decision_seq: Some(dec.seq),
                    });
                }
            }
            "location" => {
                if let Ok(loc) = serde_json::from_value::<LocationValue>(dec.body.value.clone()) {
                    loc_cands.push(FieldCandidate {
                        id: format!("dec-{}", dec.seq),
                        value: loc,
                        source,
                        confidence: FieldConfidence {
                            score: 0.95,
                            uncertainty: loc.accuracy_m,
                        },
                        evidence,
                        decision_seq: Some(dec.seq),
                    });
                }
            }
            "project" => {
                if let Some(name) = dec
                    .body
                    .value
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                {
                    proj_cands.push(FieldCandidate {
                        id: format!("dec-{}", dec.seq),
                        value: name.to_owned(),
                        source,
                        confidence: FieldConfidence::default(),
                        evidence,
                        decision_seq: Some(dec.seq),
                    });
                }
            }
            "note" => {
                if let Some(text) = dec
                    .body
                    .value
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                {
                    note_cands.push(FieldCandidate {
                        id: format!("dec-{}", dec.seq),
                        value: text.to_owned(),
                        source,
                        confidence: FieldConfidence::default(),
                        evidence,
                        decision_seq: Some(dec.seq),
                    });
                }
            }
            "tag" => {
                if let Some(tag) = dec
                    .body
                    .value
                    .get("tag")
                    .and_then(serde_json::Value::as_str)
                {
                    tag_cands.push(FieldCandidate {
                        id: format!("dec-{}", dec.seq),
                        value: tag.to_owned(),
                        source,
                        confidence: FieldConfidence::default(),
                        evidence,
                        decision_seq: Some(dec.seq),
                    });
                }
            }
            _ => {}
        }
    }

    let capture_time = resolve_scalar(time_cands, |a, b| {
        let ta = a.value.parse::<Timestamp>().ok()?;
        let tb = b.value.parse::<Timestamp>().ok()?;
        let diff_ms = ta.duration_since(tb).as_secs_f64().abs() * 1000.0;
        let tol_ms = a.confidence.uncertainty.unwrap_or(1000.0)
            + b.confidence.uncertainty.unwrap_or(1000.0)
            + 2000.0;
        (diff_ms > tol_ms).then(|| {
            format!(
                "{} and {} differ by {:.1}s",
                a.source.label(),
                b.source.label(),
                diff_ms / 1000.0
            )
        })
    });
    let location = resolve_location(loc_cands);
    let project = resolve_scalar(proj_cands, |a, b| {
        (!a.value.eq_ignore_ascii_case(&b.value)).then(|| {
            format!(
                "{} ({:?}) conflicts with {} ({:?})",
                a.source.label(),
                a.value,
                b.source.label(),
                b.value
            )
        })
    });
    let note = resolve_scalar(note_cands, |_, _| None);
    let tags = resolve_set(&tag_cands, &BTreeSet::new());

    ClipFields {
        content: clip.id,
        capture_time,
        ingested_upper_bound: fact.map(|f| f.ingested_at),
        location,
        project,
        note,
        tags,
    }
}
