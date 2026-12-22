//! Generalized `FieldCandidate<T>` and `ResolvedField<T>` (`docs/content-analysis.md` seam 1).
//!
//! Keeps provenance authority (`User > Measurement > Metadata > Inferred`) strictly separate
//! from numerical confidence so an auto-accepted measurement stays a measurement and never
//! overrides an explicit user decision.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use tapelib_core::event::AnnotationSource;
use tapelib_core::id::{ContentId, IngestId};

/// Provenance of one candidate field value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "tier", rename_all = "kebab-case")]
pub enum FieldSource {
    User { actor: String },
    Measurement { method: String },
    Metadata { reader: String, field: String },
    Inferred { rule: String },
}

impl FieldSource {
    /// Precedence tier: User (4) > Measurement (3) > Metadata (2) > Inferred (1).
    #[must_use]
    pub fn authority(&self) -> AnnotationSource {
        match self {
            Self::User { .. } => AnnotationSource::User,
            Self::Measurement { .. } => AnnotationSource::Measurement,
            Self::Metadata { .. } => AnnotationSource::Metadata,
            Self::Inferred { .. } => AnnotationSource::Inferred,
        }
    }

    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::User { actor } => format!("user ({actor})"),
            Self::Measurement { method } => format!("measured ({method})"),
            Self::Metadata { reader, field } => format!("{reader}:{field}"),
            Self::Inferred { rule } => format!("inferred ({rule})"),
        }
    }
}

/// Confidence & optional quantitative uncertainty for one field candidate.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FieldConfidence {
    /// Reliability in `0.0..=1.0`.
    pub score: f32,
    /// Optional quantitative uncertainty (milliseconds for time, meters for GPS).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertainty: Option<f64>,
}

impl Default for FieldConfidence {
    fn default() -> Self {
        Self {
            score: 1.0,
            uncertainty: None,
        }
    }
}

/// Evidence backing a field candidate (either archive metadata, observation, or journal decision).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum EvidenceRef {
    Probe { content: ContentId, field: String },
    Occurrence { ingest: IngestId, path: String },
    Observation { run_id: String, ordinal: u64 },
    Decision { seq: u64 },
}

/// One candidate value for a clip's time, location, project, note, or person field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FieldCandidate<T> {
    pub id: String,
    pub value: T,
    pub source: FieldSource,
    pub confidence: FieldConfidence,
    #[serde(default)]
    pub evidence: Vec<EvidenceRef>,
    /// Journal sequence number if this candidate came from an accepted decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_seq: Option<u64>,
}

/// A recorded disagreement between two candidates for the same field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FieldConflict {
    pub winner_id: String,
    pub other_id: String,
    pub reason: String,
}

/// Resolved scalar field carrying the effective winner, every alternative candidate, and any
/// material conflicts between sources.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResolvedField<T> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective: Option<String>,
    #[serde(default = "Vec::new")]
    pub candidates: Vec<FieldCandidate<T>>,
    #[serde(default = "Vec::new")]
    pub conflicts: Vec<FieldConflict>,
}

impl<T> Default for ResolvedField<T> {
    fn default() -> Self {
        Self {
            effective: None,
            candidates: Vec::new(),
            conflicts: Vec::new(),
        }
    }
}

impl<T> ResolvedField<T> {
    #[must_use]
    pub fn effective_candidate(&self) -> Option<&FieldCandidate<T>> {
        let id = self.effective.as_deref()?;
        self.candidates.iter().find(|c| c.id == id)
    }

    #[must_use]
    pub fn effective_value(&self) -> Option<&T> {
        self.effective_candidate().map(|c| &c.value)
    }
}

/// Atomic geographic coordinate value (never resolve lat and lon from different sources!).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LocationValue {
    pub lat: f64,
    pub lon: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accuracy_m: Option<f64>,
}

impl LocationValue {
    /// Great-circle Haversine distance in meters between two WGS84 points.
    #[must_use]
    pub fn distance_m(&self, other: &Self) -> f64 {
        const EARTH_R_M: f64 = 6_371_000.0;
        let dlat = (other.lat - self.lat).to_radians();
        let dlon = (other.lon - self.lon).to_radians();
        let lat1 = self.lat.to_radians();
        let lat2 = other.lat.to_radians();
        let a = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
        let c = 2.0 * a.sqrt().min(1.0).asin();
        EARTH_R_M * c
    }
}

/// Resolves a list of scalar candidates using provenance authority (`User > Measurement > Metadata > Inferred`),
/// then confidence, then latest journal sequence, then deterministic ID tie-break.
/// `conflicts_with(winner, other)` returns `Some(reason)` when two candidates materially disagree.
pub fn resolve_scalar<T>(
    mut candidates: Vec<FieldCandidate<T>>,
    conflicts_with: impl Fn(&FieldCandidate<T>, &FieldCandidate<T>) -> Option<String>,
) -> ResolvedField<T> {
    if candidates.is_empty() {
        return ResolvedField::default();
    }
    candidates.sort_by(|a, b| {
        b.source
            .authority()
            .cmp(&a.source.authority())
            .then_with(|| b.decision_seq.cmp(&a.decision_seq))
            .then_with(|| b.confidence.score.total_cmp(&a.confidence.score))
            .then_with(|| a.id.cmp(&b.id))
    });
    let winner_id = candidates[0].id.clone();
    let mut conflicts = Vec::new();
    for other in &candidates[1..] {
        if let Some(reason) = conflicts_with(&candidates[0], other) {
            conflicts.push(FieldConflict {
                winner_id: winner_id.clone(),
                other_id: other.id.clone(),
                reason,
            });
        }
    }
    ResolvedField {
        effective: Some(winner_id),
        candidates,
        conflicts,
    }
}

/// Resolves geographic coordinates, surfacing a conflict when two sources disagree beyond
/// their combined accuracy plus 50 m slack.
#[must_use]
pub fn resolve_location(
    candidates: Vec<FieldCandidate<LocationValue>>,
) -> ResolvedField<LocationValue> {
    resolve_scalar(candidates, |a, b| {
        let dist = a.value.distance_m(&b.value);
        let tol = a.value.accuracy_m.unwrap_or(25.0) + b.value.accuracy_m.unwrap_or(25.0) + 50.0;
        (dist > tol).then(|| {
            format!(
                "{} and {} differ by {:.0} m",
                a.source.label(),
                b.source.label(),
                dist
            )
        })
    })
}

/// Resolves multi-valued set fields (tags, projects, people) honoring explicit removals.
#[must_use]
pub fn resolve_set(
    additions: &[FieldCandidate<String>],
    explicit_removals: &BTreeSet<String>,
) -> Vec<String> {
    let mut active = BTreeSet::new();
    for c in additions {
        let trimmed = c.value.trim();
        if !trimmed.is_empty() && !explicit_removals.contains(trimmed) {
            active.insert(trimmed.to_owned());
        }
    }
    active.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_prefers_user_over_measurement_over_metadata_regardless_of_confidence() {
        let cands: Vec<FieldCandidate<String>> = vec![
            FieldCandidate {
                id: "meta".into(),
                value: "2026-01-01T12:00:00Z".into(),
                source: FieldSource::Metadata {
                    reader: "quicktime".into(),
                    field: "create_time".into(),
                },
                confidence: FieldConfidence {
                    score: 0.99,
                    uncertainty: Some(1000.0),
                },
                evidence: Vec::new(),
                decision_seq: None,
            },
            FieldCandidate {
                id: "qr".into(),
                value: "2026-01-01T11:55:00Z".into(),
                source: FieldSource::Measurement {
                    method: "tapelib-marker".into(),
                },
                confidence: FieldConfidence {
                    score: 0.80,
                    uncertainty: Some(120.0),
                },
                evidence: Vec::new(),
                decision_seq: Some(12),
            },
        ];
        let res = resolve_scalar(cands, |a, b| {
            (a.value != b.value).then(|| "timestamps disagree".into())
        });
        assert_eq!(res.effective.as_deref(), Some("qr"));
        assert_eq!(res.conflicts.len(), 1);
    }

    #[test]
    fn location_conflict_respects_accuracy_tolerance() {
        let cands = vec![
            FieldCandidate {
                id: "marker".into(),
                value: LocationValue {
                    lat: 47.3769,
                    lon: 8.5417,
                    alt_m: Some(408.0),
                    accuracy_m: Some(10.0),
                },
                source: FieldSource::Measurement {
                    method: "tapelib-marker".into(),
                },
                confidence: FieldConfidence::default(),
                evidence: Vec::new(),
                decision_seq: Some(3),
            },
            FieldCandidate {
                id: "exif".into(),
                value: LocationValue {
                    lat: 47.4100,
                    lon: 8.5417,
                    alt_m: None,
                    accuracy_m: Some(20.0),
                },
                source: FieldSource::Metadata {
                    reader: "exif".into(),
                    field: "gps".into(),
                },
                confidence: FieldConfidence::default(),
                evidence: Vec::new(),
                decision_seq: None,
            },
        ];
        let res = resolve_location(cands);
        assert_eq!(res.effective.as_deref(), Some("marker"));
        assert_eq!(res.conflicts.len(), 1);
        assert!(res.conflicts[0].reason.contains("differ by"));
    }
}
