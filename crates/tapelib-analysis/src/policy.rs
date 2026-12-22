//! Per-kind annotation apply policies (`suggest` | `fill-missing` | `auto`).
//!
//! Policy belongs exclusively to the archive/server configuration — never to workers or
//! interpreters. Default for every descriptive kind is `suggest`; trusted marker `clock-offset`
//! defaults to `auto` with plausibility safeguards (`docs/content-analysis.md`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tapelib_core::analysis::ApplyPolicy;
use tapelib_core::event::AnnotationSource;

use crate::proposal::Proposal;

/// Policy configuration for one annotation kind (`[analysis.policies.<kind>]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct KindPolicy {
    #[serde(default)]
    pub apply: ApplyPolicy,
    /// Minimum confidence required before `fill-missing` or `auto` may auto-accept.
    #[serde(default = "default_min_confidence")]
    pub min_confidence: f32,
    /// Optional allowlist of interpreter IDs permitted for auto-application.
    #[serde(default)]
    pub trusted_interpreters: Vec<String>,
}

const fn default_min_confidence() -> f32 {
    0.75
}

impl Default for KindPolicy {
    fn default() -> Self {
        Self {
            apply: ApplyPolicy::Suggest,
            min_confidence: default_min_confidence(),
            trusted_interpreters: Vec::new(),
        }
    }
}

/// Archive-wide map of per-kind policies (`analysis.<kind>.apply`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AnalysisPolicyConfig {
    #[serde(default)]
    pub kinds: BTreeMap<String, KindPolicy>,
}

impl Default for AnalysisPolicyConfig {
    fn default() -> Self {
        let mut kinds = BTreeMap::new();
        kinds.insert(
            "clock-offset".into(),
            KindPolicy {
                apply: ApplyPolicy::Auto,
                min_confidence: 0.85,
                trusted_interpreters: vec!["marker.clock".into()],
            },
        );
        for k in [
            "location",
            "project",
            "note",
            "tag",
            "person",
            "chapter",
            "best-window",
            "impact-moment",
        ] {
            kinds.insert(k.into(), KindPolicy::default());
        }
        Self { kinds }
    }
}

impl AnalysisPolicyConfig {
    #[must_use]
    pub fn for_kind(&self, kind: &str) -> KindPolicy {
        self.kinds.get(kind).cloned().unwrap_or_default()
    }
}

/// Outcome of evaluating a proposal against archive policy under the archive writer lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyOutcome {
    /// Store as pending for human review.
    Suggest,
    /// Automatically journal `annotation.accepted` with policy provenance.
    AutoAccept { policy_name: String },
    /// Field already has a value under `fill-missing`; keep as suggestion instead of overwriting.
    KeepAsSuggestionFieldSet,
}

/// Evaluates whether `proposal` may be auto-applied given `field_already_set` (checked under
/// the archive writer lock to prevent concurrent `fill-missing` races).
#[must_use]
pub fn evaluate_policy(
    cfg: &AnalysisPolicyConfig,
    proposal: &Proposal,
    field_already_set: bool,
) -> PolicyOutcome {
    let pol = cfg.for_kind(&proposal.kind);
    if proposal.confidence < pol.min_confidence {
        return PolicyOutcome::Suggest;
    }
    if !pol.trusted_interpreters.is_empty()
        && !pol
            .trusted_interpreters
            .iter()
            .any(|t| t == &proposal.interpreter.id)
    {
        return PolicyOutcome::Suggest;
    }
    match pol.apply {
        ApplyPolicy::Suggest => PolicyOutcome::Suggest,
        ApplyPolicy::FillMissing => {
            if field_already_set {
                PolicyOutcome::KeepAsSuggestionFieldSet
            } else {
                PolicyOutcome::AutoAccept {
                    policy_name: format!("fill-missing:{}", proposal.kind),
                }
            }
        }
        ApplyPolicy::Auto => {
            // Extra safeguard: never auto-apply inferred-only clock offsets without measurement.
            if proposal.kind == "clock-offset" && proposal.source < AnnotationSource::Measurement {
                return PolicyOutcome::Suggest;
            }
            PolicyOutcome::AutoAccept {
                policy_name: format!("auto:{}", proposal.kind),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapelib_core::event::{AnnotationTarget, RuleRef};
    use tapelib_core::id::ContentId;

    #[test]
    fn default_policy_auto_accepts_trusted_marker_clock_and_suggests_descriptive_kinds() {
        let cfg = AnalysisPolicyConfig::default();
        let cid = ContentId::of(b"c");
        let trusted_clock = Proposal::new(
            RuleRef {
                id: "marker.clock".into(),
                version: 1,
            },
            "clock-offset",
            1,
            AnnotationTarget::Clip { content: cid },
            serde_json::json!({"offset_us": 1000}),
            AnnotationSource::Measurement,
            0.95,
            Vec::new(),
            "trusted QR marker",
        );
        assert!(matches!(
            evaluate_policy(&cfg, &trusted_clock, false),
            PolicyOutcome::AutoAccept { .. }
        ));

        let untrusted_clock = Proposal::new(
            RuleRef {
                id: "thirdparty.guess".into(),
                version: 1,
            },
            "clock-offset",
            1,
            AnnotationTarget::Clip { content: cid },
            serde_json::json!({"offset_us": 1000}),
            AnnotationSource::Measurement,
            0.99,
            Vec::new(),
            "untrusted",
        );
        assert_eq!(
            evaluate_policy(&cfg, &untrusted_clock, false),
            PolicyOutcome::Suggest
        );

        let loc = Proposal::new(
            RuleRef {
                id: "marker.location".into(),
                version: 1,
            },
            "location",
            1,
            AnnotationTarget::Clip { content: cid },
            serde_json::json!({"lat": 47.0, "lon": 8.0}),
            AnnotationSource::Measurement,
            0.99,
            Vec::new(),
            "marker gps",
        );
        assert_eq!(evaluate_policy(&cfg, &loc, false), PolicyOutcome::Suggest);
    }
}
