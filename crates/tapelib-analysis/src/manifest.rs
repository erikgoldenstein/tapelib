//! Declarative analyzer manifests and input/output contracts (`docs/content-analysis.md`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::observation::{
    AUDIO_ENERGY_SCHEMA, LENS_FOCAL_EQUIV_SCHEMA, MARKER_DETECTED_SCHEMA, QUALITY_IMPACT_SCHEMA,
    QUALITY_SEGMENT_SCHEMA, QUALITY_SEGMENT_V2_SCHEMA, SCENE_CUT_SCHEMA, SPEECH_SEGMENT_SCHEMA,
    VISUAL_EMBEDDING_SCHEMA, VISUAL_TAG_SCHEMA,
};

pub const SPEECH_ANALYZER_ID: &str = "speech.whisper";
pub const VISUAL_EMBED_ANALYZER_ID: &str = "visual.embed";

/// Broad media category used consistently across analysis, derivatives, and views.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum MediaClass {
    Video,
    Audio,
    Image,
    Data,
}

/// Which logical stream(s) an analyzer consumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum StreamKind {
    #[default]
    Video,
    Audio,
    Image,
    Container,
}

/// Which media rendition an analyzer prefers or requires.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum RenditionKind {
    /// Original immutable bytes from the archive.
    #[default]
    Original,
    /// Verified proxy when compatible, else original (only when authorized).
    ProxyPreferred,
    /// Prepared audio-only stream (no video download or decode).
    AudioOnly,
    /// Sampled still frames extracted from video or image.
    SampledFrames,
}

/// Which temporal portion of the asset an analyzer inspects.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum SelectionSpec {
    #[default]
    Full,
    /// First `head_s` and last `tail_s` seconds (merged into one input if overlapping).
    HeadTail { head_s: u32, tail_s: u32 },
    /// Uniformly sampled frames at `fps` (capped at `max_frames`).
    Sampled { fps_milli: u32, max_frames: u32 },
}

/// Compute class for worker scheduling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum ComputeClass {
    #[default]
    Cpu,
    GpuPreferred,
    GpuRequired,
}

/// Privacy classification for opt-in and notification redaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum PrivacyClass {
    #[default]
    Local,
    Sensitive,
    BiometricOptIn,
}

/// Primitive JSON value type for lightweight declarative validation of external schemas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum FieldType {
    String,
    Number,
    Integer,
    Boolean,
    Array,
    Object,
}

/// Declarative output observation schema declared by an analyzer manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct OutputSchemaSpec {
    pub kind: String,
    pub schema: u32,
    #[serde(default)]
    pub required_fields: Vec<String>,
    #[serde(default)]
    pub allowed_types: BTreeMap<String, FieldType>,
}

impl OutputSchemaSpec {
    #[must_use]
    pub fn schema_id(&self) -> String {
        format!("{}@{}", self.kind, self.schema)
    }
}

/// Input preparation contract for an analyzer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct InputSpec {
    #[serde(default)]
    pub stream: StreamKind,
    #[serde(default)]
    pub rendition: RenditionKind,
    #[serde(default)]
    pub selection: SelectionSpec,
    /// Optional target audio sample rate when `rendition == AudioOnly` (e.g. 16000 for Whisper).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    /// Optional target channel count when `rendition == AudioOnly` (e.g. 1 for mono).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u8>,
    /// When true, VFR-conformed proxies without exact original PTS mapping are rejected.
    #[serde(default)]
    pub require_exact_pts: bool,
}

impl Default for InputSpec {
    fn default() -> Self {
        Self {
            stream: StreamKind::Video,
            rendition: RenditionKind::Original,
            selection: SelectionSpec::Full,
            sample_rate: None,
            channels: None,
            require_exact_pts: false,
        }
    }
}

/// Server-owned declarative manifest for one registered analyzer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AnalyzerManifest {
    pub id: String,
    pub version: u32,
    #[serde(default)]
    pub description: String,
    pub media_classes: Vec<MediaClass>,
    #[serde(default)]
    pub privacy: PrivacyClass,
    #[serde(default)]
    pub compute: ComputeClass,
    /// Whether this analyzer is enabled for automatic background scheduling.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub input: InputSpec,
    #[serde(default)]
    pub outputs: Vec<OutputSchemaSpec>,
    /// Default parameters merged into canonical `params_hash` computation.
    #[serde(default)]
    pub parameters: BTreeMap<String, serde_json::Value>,
    /// Optional model/weights revision included in `params_hash`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_revision: Option<String>,
}

const fn default_true() -> bool {
    true
}

impl AnalyzerManifest {
    /// Checks whether this analyzer's identifier is safe for storage paths and APIs.
    #[must_use]
    pub fn is_valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 96
            && !id.starts_with('.')
            && !id.contains("..")
            && id.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            })
    }

    #[must_use]
    pub fn allows_output(&self, kind: &str, schema: u32) -> bool {
        self.outputs
            .iter()
            .any(|o| o.kind == kind && o.schema == schema)
    }

    #[must_use]
    pub fn output_schema_ids(&self) -> Vec<String> {
        self.outputs
            .iter()
            .map(OutputSchemaSpec::schema_id)
            .collect()
    }
}

/// Built-in manifest for `clip-quality` v8 (15 Hz spine, two-scale decomposition, & anti-OSD tracking).
#[must_use]
pub fn clip_quality_manifest() -> AnalyzerManifest {
    let mut params = BTreeMap::new();
    params.insert(
        "sampling_policy".into(),
        serde_json::Value::String("artifact-decoupled-v8".into()),
    );
    params.insert("max_segments".into(), serde_json::json!(64));
    AnalyzerManifest {
        id: crate::quality::QUALITY_ANALYZER_ID.to_owned(),
        version: crate::quality::QUALITY_ANALYZER_VERSION,
        description: "Artifact-decoupled visual analysis: orthogonal analog & digital artifacts, multiscale structural focus, robust exposure, RANSAC similarity motion/shake, impacts, and scene cuts".into(),
        media_classes: vec![MediaClass::Video],
        privacy: PrivacyClass::Local,
        compute: ComputeClass::Cpu,
        enabled: true,
        input: InputSpec {
            stream: StreamKind::Video,
            rendition: RenditionKind::Original,
            selection: SelectionSpec::Full,
            sample_rate: None,
            channels: None,
            require_exact_pts: true,
        },
        outputs: vec![
            OutputSchemaSpec {
                kind: QUALITY_SEGMENT_SCHEMA.0.into(),
                schema: QUALITY_SEGMENT_SCHEMA.1,
                required_fields: Vec::new(),
                allowed_types: BTreeMap::new(),
            },
            OutputSchemaSpec {
                kind: QUALITY_IMPACT_SCHEMA.0.into(),
                schema: QUALITY_IMPACT_SCHEMA.1,
                required_fields: Vec::new(),
                allowed_types: BTreeMap::new(),
            },
            OutputSchemaSpec {
                kind: SCENE_CUT_SCHEMA.0.into(),
                schema: SCENE_CUT_SCHEMA.1,
                required_fields: Vec::new(),
                allowed_types: BTreeMap::new(),
            },
            OutputSchemaSpec {
                kind: LENS_FOCAL_EQUIV_SCHEMA.0.into(),
                schema: LENS_FOCAL_EQUIV_SCHEMA.1,
                required_fields: Vec::new(),
                allowed_types: BTreeMap::new(),
            },
        ],
        parameters: params,
        model_revision: None,
    }
}

/// Built-in manifest for local Whisper/ASR speech transcription (`speech.whisper` v1).
#[must_use]
pub fn speech_whisper_manifest() -> AnalyzerManifest {
    let mut params = BTreeMap::new();
    params.insert(
        "task".into(),
        serde_json::Value::String("transcribe".into()),
    );
    AnalyzerManifest {
        id: SPEECH_ANALYZER_ID.to_owned(),
        version: 1,
        description: "Local Whisper speech-to-text transcription producing timestamped speech.segment@1 observations".into(),
        media_classes: vec![MediaClass::Video, MediaClass::Audio],
        privacy: PrivacyClass::Local,
        compute: ComputeClass::GpuPreferred,
        enabled: false,
        input: InputSpec {
            stream: StreamKind::Audio,
            rendition: RenditionKind::AudioOnly,
            selection: SelectionSpec::Full,
            sample_rate: Some(16_000),
            channels: Some(1),
            require_exact_pts: true,
        },
        outputs: vec![OutputSchemaSpec {
            kind: SPEECH_SEGMENT_SCHEMA.0.into(),
            schema: SPEECH_SEGMENT_SCHEMA.1,
            required_fields: Vec::new(),
            allowed_types: BTreeMap::new(),
        }],
        parameters: params,
        model_revision: None,
    }
}

/// Built-in manifest for local CLIP/SigLIP semantic visual embeddings (`visual.embed` v1).
#[must_use]
pub fn visual_embed_manifest() -> AnalyzerManifest {
    let mut params = BTreeMap::new();
    params.insert(
        "sampling".into(),
        serde_json::Value::String("keyframes-320w".into()),
    );
    AnalyzerManifest {
        id: VISUAL_EMBED_ANALYZER_ID.to_owned(),
        version: 1,
        description:
            "Local CLIP/SigLIP keyframe semantic embeddings and zero-shot visual concept tags"
                .into(),
        media_classes: vec![MediaClass::Video, MediaClass::Image],
        privacy: PrivacyClass::Local,
        compute: ComputeClass::GpuPreferred,
        enabled: false,
        input: InputSpec {
            stream: StreamKind::Video,
            rendition: RenditionKind::SampledFrames,
            selection: SelectionSpec::Sampled {
                fps_milli: 500,
                max_frames: 32,
            },
            sample_rate: None,
            channels: None,
            require_exact_pts: true,
        },
        outputs: vec![
            OutputSchemaSpec {
                kind: VISUAL_EMBEDDING_SCHEMA.0.into(),
                schema: VISUAL_EMBEDDING_SCHEMA.1,
                required_fields: Vec::new(),
                allowed_types: BTreeMap::new(),
            },
            OutputSchemaSpec {
                kind: VISUAL_TAG_SCHEMA.0.into(),
                schema: VISUAL_TAG_SCHEMA.1,
                required_fields: Vec::new(),
                allowed_types: BTreeMap::new(),
            },
        ],
        parameters: params,
        model_revision: None,
    }
}

/// Built-in schema identifiers reserved by Tapelib so external manifests cannot weaken
/// their typed validation rules.
#[must_use]
pub fn is_builtin_schema(kind: &str, schema: u32) -> bool {
    matches!(
        (kind, schema),
        (k, s) if (k, s) == QUALITY_SEGMENT_SCHEMA
            || (k, s) == QUALITY_SEGMENT_V2_SCHEMA
            || (k, s) == QUALITY_IMPACT_SCHEMA
            || (k, s) == SCENE_CUT_SCHEMA
            || (k, s) == SPEECH_SEGMENT_SCHEMA
            || (k, s) == MARKER_DETECTED_SCHEMA
            || (k, s) == AUDIO_ENERGY_SCHEMA
            || (k, s) == LENS_FOCAL_EQUIV_SCHEMA
            || (k, s) == VISUAL_EMBEDDING_SCHEMA
            || (k, s) == VISUAL_TAG_SCHEMA
    )
}

/// Shared media classification rule used by analysis jobs, derivative jobs, and views.
#[must_use]
pub fn classify_media(path: &str, probe: Option<&serde_json::Value>) -> MediaClass {
    const STILLS: &[&str] = &[
        "jpg", "jpeg", "png", "tif", "tiff", "heic", "heif", "webp", "dng", "cr2", "cr3", "nef",
        "arw", "raf", "orf", "rw2", "pef", "srw",
    ];
    const VIDEO_FALLBACK: &[&str] = &[
        "mp4", "mov", "mts", "m2ts", "m2t", "ts", "mxf", "avi", "mkv", "m4v", "mpg", "mpeg",
        "webm", "3gp", "braw", "r3d", "insv",
    ];
    const AUDIO_EXT: &[&str] = &[
        "wav", "bwf", "mp3", "m4a", "flac", "ogg", "opus", "aac", "aif", "aiff",
    ];

    let fields = probe.map(|p| &p["fields"]);
    let has = |k: &str| fields.is_some_and(|f| f[k].is_number());
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    if ext.as_deref().is_some_and(|e| STILLS.contains(&e)) || (has("width") && !has("duration_s")) {
        return MediaClass::Image;
    }
    if (has("width") && has("duration_s"))
        || ext.as_deref().is_some_and(|e| VIDEO_FALLBACK.contains(&e))
    {
        return MediaClass::Video;
    }
    if has("duration_s") || ext.as_deref().is_some_and(|e| AUDIO_EXT.contains(&e)) {
        return MediaClass::Audio;
    }
    MediaClass::Data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_media_handles_video_audio_image_and_data() {
        let video_probe = serde_json::json!({"fields": {"width": 1920, "duration_s": 12.5}});
        let audio_probe = serde_json::json!({"fields": {"duration_s": 42.0}});
        let photo_probe = serde_json::json!({"fields": {"width": 4000, "height": 3000}});
        assert_eq!(
            classify_media("A001.MP4", Some(&video_probe)),
            MediaClass::Video
        );
        assert_eq!(classify_media("FPV.TS", None), MediaClass::Video);
        assert_eq!(
            classify_media("ZOOM0001.WAV", Some(&audio_probe)),
            MediaClass::Audio
        );
        assert_eq!(
            classify_media("IMG_0001.JPG", Some(&photo_probe)),
            MediaClass::Image
        );
        assert_eq!(classify_media("track.gpx", None), MediaClass::Data);
    }

    #[test]
    fn analyzer_id_validation_blocks_path_traversal() {
        assert!(AnalyzerManifest::is_valid_id("clip-quality"));
        assert!(AnalyzerManifest::is_valid_id("speech.whisper_v1"));
        assert!(!AnalyzerManifest::is_valid_id("../escape"));
        assert!(!AnalyzerManifest::is_valid_id(".hidden"));
        assert!(!AnalyzerManifest::is_valid_id("UpperCase"));
        assert!(!AnalyzerManifest::is_valid_id("a/b"));
    }
}
