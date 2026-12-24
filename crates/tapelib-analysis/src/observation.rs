//! Generic observation envelopes, run manifests, coverage metadata, and durable active pointers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tapelib_core::id::ContentId;

use crate::key::AnalysisKey;
use crate::manifest::RenditionKind;

/// Reserved built-in observation schemas (`(kind, schema_version)`).
pub const QUALITY_SEGMENT_V2_SCHEMA: (&str, u32) = ("quality.segment", 2);
pub const QUALITY_SEGMENT_V3_SCHEMA: (&str, u32) = ("quality.segment", 3);
pub const QUALITY_SEGMENT_SCHEMA: (&str, u32) = QUALITY_SEGMENT_V3_SCHEMA;
pub const QUALITY_IMPACT_SCHEMA: (&str, u32) = ("quality.impact", 1);
pub const SCENE_CUT_SCHEMA: (&str, u32) = ("scene.cut", 1);
pub const SPEECH_SEGMENT_SCHEMA: (&str, u32) = ("speech.segment", 1);
pub const MARKER_DETECTED_SCHEMA: (&str, u32) = ("marker.detected", 1);
pub const AUDIO_ENERGY_SCHEMA: (&str, u32) = ("audio.energy", 1);
pub const LENS_FOCAL_EQUIV_SCHEMA: (&str, u32) = crate::lens::LENS_FOCAL_EQUIV_SCHEMA;
pub const VISUAL_EMBEDDING_SCHEMA: (&str, u32) = ("visual.embedding", 1);
pub const VISUAL_TAG_SCHEMA: (&str, u32) = ("visual.tag", 1);

/// Typed payload for `speech.segment@1` observations (local Whisper/ASR transcription).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SpeechSegment {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
}

/// Typed payload for `visual.embedding@1` observations (local CLIP / SigLIP keyframe embeddings).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct VisualEmbedding {
    pub model: String,
    pub dim: u32,
    pub vector: Vec<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Typed payload for `visual.tag@1` zero-shot visual concept tags.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct VisualTag {
    pub label: String,
    pub score: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// One validated observation line in `observations.jsonl`.
///
/// Time semantics (normalized original-relative microseconds):
/// - `start_us: None, end_us: None` → whole-asset observation
/// - `start_us: Some(t), end_us: Some(t)` → point event at `t`
/// - `start_us: Some(a), end_us: Some(b)` with `a < b` → half-open interval `[a, b)`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObservationEnvelope {
    pub kind: String,
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_us: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_us: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    pub payload: serde_json::Value,
}

/// Coverage mode describing how completely the analyzer inspected the original timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum CoverageMode {
    #[default]
    Full,
    Sparse,
    HeadTail,
    LegacyEstimated,
}

/// One half-open observed interval `[start_us, end_us)` in original media microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CoverageSpan {
    pub start_us: i64,
    pub end_us: i64,
}

/// Explicit timeline coverage recorded on every published `RunManifest`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CoverageInfo {
    pub mode: CoverageMode,
    #[serde(default)]
    pub spans: Vec<CoverageSpan>,
}

/// Maps a prepared or proxy input stream back onto the original media timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TimelineMapping {
    pub rendition: RenditionKind,
    /// Offset in original media microseconds where input timestamp 0 begins.
    pub source_start_us: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_end_us: Option<i64>,
    /// True when the input preserves original presentation timestamps accurately.
    pub exact_pts: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_content: Option<ContentId>,
}

/// Immutable manifest written beside `observations.jsonl` inside `<run-id>/manifest.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RunManifest {
    pub schema: u32,
    pub run_id: String,
    pub key: AnalysisKey,
    pub generation: u64,
    pub observations_blake3: String,
    pub observations_bytes: u64,
    pub observation_count: u64,
    /// Counts per `<kind>@<schema>`.
    #[serde(default)]
    pub kind_counts: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_us: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_frames: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_frame_count: Option<u64>,
    #[serde(default)]
    pub coverage: CoverageInfo,
    #[serde(default)]
    pub inputs: Vec<TimelineMapping>,
    pub worker_id: String,
    pub completed_at: String,
}

/// Durable active-run pointer written atomically at
/// `derived/analysis/<cid>/<analyzer>/v<version>/<params_hash>/active.json`.
///
/// Guarantees deterministic recovery if `derived/analysis.db` is deleted and rebuilt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ActiveRunPointer {
    pub schema: u32,
    pub generation: u64,
    pub run_id: String,
    pub manifest_digest: String,
}
