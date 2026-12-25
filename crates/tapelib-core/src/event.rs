//! Journal event payloads (spec §2, §3): the one vocabulary the journal, the catalog projection
//! and every reader share. `kind` strings are stable; new fields are added with defaults.

use serde::{Deserialize, Serialize};

use crate::id::{ContentId, CopyId, IngestId};
use crate::ingest::{CarrierFacts, Manifest, WalkAccounting};
use crate::protection::Location;

pub mod kind {
    pub const LOCATION: &str = "location.declared";
    pub const DETECTED: &str = "ingest.detected";
    pub const SCANNED: &str = "ingest.scanned";
    pub const STAGED: &str = "ingest.staged";
    pub const VERIFIED: &str = "ingest.verified";
    pub const SEAL: &str = "seal";
    pub const FAILED: &str = "ingest.failed";
    pub const VERIFICATION: &str = "verification";
    /// Explicit retirement of one or more physical copy incarnations (reclaim, replacement, loss).
    pub const COPY_RETIRED: &str = "copy.retired";
    /// Explicit operator declaration that a content's original bytes are permanently lost.
    pub const CONTENT_LOST: &str = "content.lost";
    pub const CAPABILITIES: &str = "store.capabilities";
    pub const OVERRIDE: &str = "override.format";
    /// A travel-store ingest whose bytes were removed after home reached `SafeToFormat`.
    pub const RECLAIMED: &str = "ingest.reclaimed";
    /// What a content's own metadata says (derived from bytes; journaled so a rebuild needs no re-read).
    pub const PROBED: &str = "asset.probed";
    /// A device clock period (a measured or entered decision).
    pub const CLOCK: &str = "clock.period";
    /// A derivative (proxy, thumbnail) made from an original and stored under `derived/`.
    pub const DERIVED: &str = "derivative.created";
    /// Decode health of an original (a library fact; never a custody failure, Inv. 4).
    pub const HEALTH: &str = "asset.health";
    /// An edit sent back (J5): stored by hash, every reference resolved to an asset.
    pub const PROJECT: &str = "project.sent";
    /// A render of a project from originals, with lineage.
    pub const RENDER: &str = "render.created";
    /// A person's decision about shoots (rename, merge, split); replayed over the automatic grouping.
    pub const SHOOT: &str = "shoot.decision";
    /// Project / organizational tags added to or removed from contents (0..N projects per clip).
    pub const TAGS: &str = "asset.tags";
    /// A seal-check sweep: every sealed content at a location, except the listed ones, was
    /// found unchanged since its seal. One small entry per run, whatever the archive size.
    pub const SWEEP: &str = "fixity.sweep";
    /// An accepted analysis proposal or user/policy annotation decision (docs/content-analysis.md).
    pub const ANNOTATION_ACCEPTED: &str = "annotation.accepted";
    /// A rejected analysis proposal (suppressed across identical reanalysis).
    pub const ANNOTATION_REJECTED: &str = "annotation.rejected";
    /// Every kind this version understands; anything else puts a writer in read-only mode.
    pub const ALL: &[&str] = &[
        LOCATION,
        DETECTED,
        SCANNED,
        STAGED,
        VERIFIED,
        SEAL,
        FAILED,
        VERIFICATION,
        COPY_RETIRED,
        CONTENT_LOST,
        CAPABILITIES,
        OVERRIDE,
        RECLAIMED,
        PROBED,
        CLOCK,
        DERIVED,
        HEALTH,
        PROJECT,
        RENDER,
        SHOOT,
        TAGS,
        SWEEP,
        ANNOTATION_ACCEPTED,
        ANNOTATION_REJECTED,
    ];
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationDeclared {
    pub location: Location,
    /// Store kind (local, smb, travel, replica, offline).
    pub store: String,
}

/// The agent's view of its clock at detection (T13).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentClock {
    pub agent: String,
    pub synchronized: Option<bool>,
    pub offset_ms: Option<i64>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detected {
    pub ingest: IngestId,
    pub source_kind: String,
    pub carrier: CarrierFacts,
    pub agent: AgentClock,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "openapi", schema(as = ScannedEvent))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scanned {
    pub ingest: IngestId,
    pub walk: WalkAccounting,
    /// Paths that would collide on a case-insensitive or normalizing filesystem (S1.4).
    #[serde(default)]
    pub collisions: Vec<Vec<Vec<u8>>>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Staged {
    pub ingest: IngestId,
    pub manifest: Manifest,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verified {
    pub ingest: IngestId,
    pub store_reread: usize,
    pub source_reread: usize,
    pub camera_checksums: usize,
    pub reduced_guarantee: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seal {
    pub ingest: IngestId,
    /// Directory below `originals/`.
    pub dir: String,
    pub manifest_blake3: String,
    pub mhl_blake3: String,
    pub snapshot: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failed {
    pub ingest: IngestId,
    pub reason: String,
    pub resumable: bool,
    #[serde(default)]
    pub paths: Vec<Vec<u8>>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Method {
    /// The store read back what it wrote (seal).
    ReadBack,
    /// Daily sample.
    Sample,
    /// Full fixity pass.
    Full,
    /// A copy written to another location and read back there.
    Copy,
    /// Restore drill.
    Drill,
    /// Unchanged since seal (stat baseline, snapshot present): renews currency, no re-hash.
    SealCheck,
}

/// A seal-check sweep (`fixity.sweep`). It covers **every content held sealed when the entry
/// is applied**, except `excluded`; the catalog knows that set at that point of the journal, so
/// the entry does not list it. `covered` and `digest` let the projection (and anyone auditing
/// the journal) check that the set the writer saw is the set being renewed.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sweep {
    pub location: String,
    /// Number of contents renewed.
    pub covered: u64,
    /// [`sweep_digest`] of the renewed contents.
    pub digest: String,
    /// Sealed contents not renewed (changed stat, missing snapshot): re-hashed and reported by
    /// separate `verification` entries.
    #[serde(default)]
    pub excluded: Vec<ContentId>,
    /// Tool and version that did the check.
    pub tool: String,
}

/// BLAKE3 over the sorted content IDs, one `<id>\n` line each, lowercase hex.
pub fn sweep_digest<'a>(ids: impl IntoIterator<Item = &'a ContentId>) -> String {
    let mut v: Vec<String> = ids.into_iter().map(ToString::to_string).collect();
    v.sort();
    let mut h = blake3::Hasher::new();
    for id in &v {
        h.update(id.as_bytes());
        h.update(b"\n");
    }
    h.finalize().to_hex().to_string()
}

/// Lifecycle state of one physical copy incarnation (ADR 0017).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CopyState {
    Present,
    Verified,
    Suspect,
    Damaged,
    Retiring,
    Retired,
}

impl CopyState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Verified => "verified",
            Self::Suspect => "suspect",
            Self::Damaged => "damaged",
            Self::Retiring => "retiring",
            Self::Retired => "retired",
        }
    }

    #[must_use]
    pub fn from_db(s: &str) -> Option<Self> {
        match s {
            "present" => Some(Self::Present),
            "verified" => Some(Self::Verified),
            "suspect" => Some(Self::Suspect),
            "damaged" => Some(Self::Damaged),
            "retiring" => Some(Self::Retiring),
            "retired" => Some(Self::Retired),
            _ => None,
        }
    }
}

/// One physical copy incarnation retired by a [`CopyRetired`] event.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetiredCopy {
    pub content: ContentId,
    pub copy_id: CopyId,
}

/// Durable retirement of physical copy incarnations at one location (`copy.retired`, ADR 0017).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyRetired {
    pub authorization_id: CopyId,
    pub location: String,
    pub copies: Vec<RetiredCopy>,
    /// Why the copies were retired (`reclaim`, `reclaim-gone`, `replaced`).
    pub reason: String,
    pub tool: String,
}

/// Explicit operator declaration that a content's original bytes are permanently lost at a
/// location (`content.lost`, ADR 0017). Retires any active copy at that location and records the
/// loss durably so future backup generations can proceed without silently ignoring missing bytes.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentLost {
    pub content: ContentId,
    pub location: String,
    pub reason: String,
    pub actor: String,
}

/// One batch of verification results at one location (spec §5 `Verification`, ADR 0017).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    pub location: String,
    pub method: Method,
    pub ok: Vec<ContentId>,
    #[serde(default)]
    pub failed: Vec<ContentId>,
    /// Tool and version that did the check.
    pub tool: String,
    /// Whether every read bypassed caches (S1.1).
    pub uncached: bool,
    /// Optional explicit physical copy incarnation ID this verification examined (ADR 0017).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_id: Option<CopyId>,
    /// Optional immutable replication generation ID this verification examined (ADR 0017).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one probed capability"
)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub location: String,
    pub atomic_rename: bool,
    pub durable_fsync: bool,
    pub uncached_reads: bool,
    pub block_clone: bool,
    pub immutability: String,
}

/// "Format anyway" (S2.9).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatOverride {
    pub ingest: IngestId,
    pub by: String,
    pub level_at_override: crate::protection::Level,
}

/// Bytes of a sealed ingest removed from a store that is not the archive of record (travel).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reclaimed {
    pub ingest: IngestId,
    /// The ingest at home that holds the same contents.
    pub home_ingest: Option<IngestId>,
    pub level_at_home: crate::protection::Level,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Probed {
    pub content: ContentId,
    /// Reader and version (`tapelib-media 0.0.0`); a newer reader may probe again.
    pub tool: String,
    pub probe: serde_json::Value,
}

/// A device clock's error over a validity range (measured with the QR clock, GPS, or entered).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockPeriod {
    pub device: String,
    /// Device wall-clock range (inclusive start, exclusive end) the period covers.
    #[cfg_attr(feature = "openapi", schema(value_type = String, example = "2026-07-14T09:00:00"))]
    pub from: jiff::civil::DateTime,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub to: Option<jiff::civil::DateTime>,
    /// True time = device time − offset (device ahead → positive).
    #[cfg_attr(feature = "openapi", schema(value_type = String, example = "PT3600S"))]
    pub offset: jiff::SignedDuration,
    /// IANA zone the device clock was set to.
    pub tz: String,
    /// `qr`, `gps`, `user`, …
    pub source: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Derived {
    /// The original it was made from.
    pub content: ContentId,
    /// `proxy`, `thumbnail`, …
    pub kind: String,
    pub recipe: String,
    pub recipes_version: u32,
    /// The derivative's own content ID.
    pub derived: ContentId,
    /// Path under the archive root.
    pub path: String,
    /// The maker's report (contract facts: frames, timebase, size).
    pub made: serde_json::Value,
    pub tool: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "openapi", schema(as = HealthReport))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub content: ContentId,
    pub ok: bool,
    pub frames: u64,
    pub error: Option<String>,
    pub tool: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSent {
    /// Content ID of the project file as sent.
    pub project: ContentId,
    pub format: String,
    pub name: String,
    /// Path under the archive root.
    pub path: String,
    /// Every asset the edit uses.
    pub assets: Vec<ContentId>,
    pub by: String,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenderCreated {
    pub project: ContentId,
    pub derived: ContentId,
    pub path: String,
    pub made: serde_json::Value,
    pub tool: String,
}

/// Shoots are named by their first clip's content ID (stable while no earlier clip appears).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "kebab-case")]
pub enum ShootDecision {
    Rename {
        shoot: ContentId,
        name: String,
    },
    /// The listed shoots become one (named by the earliest).
    Merge {
        shoots: Vec<ContentId>,
    },
    /// Clips at or after `at` start a new shoot.
    Split {
        shoot: ContentId,
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = DateTime))]
        at: jiff::Timestamp,
    },
}

/// Batch tag update for 1..N contents (e.g. a search selection, an entire upload, or one clip).
/// Tags support hierarchical inheritance (e.g. `animal-documentary-part-10` is a child of
/// `animal-documentary`).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagChange {
    pub contents: Vec<ContentId>,
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

/// Byte-safe identifier of one file occurrence within a sealed ingest manifest.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OccurrenceKey {
    pub ingest: IngestId,
    /// Raw path bytes from the carrier manifest (lossless for non-UTF-8 paths).
    pub path: Vec<u8>,
}

/// A point in one recording's original-relative media timeline.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MediaPointRef {
    pub content: ContentId,
    /// Microseconds from the start of the recording's original timeline.
    pub media_us: i64,
}

/// Durable target scope of an accepted or rejected annotation decision.
/// Self-contained so catalog replay never depends on derived analysis artifacts.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum AnnotationTarget {
    Clip {
        content: ContentId,
    },
    Range {
        content: ContentId,
        start_us: i64,
        end_us: i64,
    },
    Session {
        device: String,
        first_occurrence: OccurrenceKey,
    },
    Window {
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = DateTime))]
        start: jiff::Timestamp,
        #[cfg_attr(feature = "openapi", schema(value_type = String, format = DateTime))]
        end: jiff::Timestamp,
        #[serde(default)]
        devices: Vec<String>,
    },
    Shoot {
        shoot: ContentId,
    },
    Relation {
        points: Vec<MediaPointRef>,
    },
}

/// Reference to one validated observation record that backed an annotation decision.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnotationEvidence {
    pub run_id: String,
    pub ordinal: u64,
}

/// Provenance authority tier for a durable annotation fact.
/// Kept distinct from confidence and from who accepted it (an auto-accepted marker measurement
/// remains `Measurement`, never acquiring `User` authority).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AnnotationSource {
    Inferred,
    Metadata,
    Measurement,
    User,
}

/// Versioned identity of an interpreter rule that produced a proposal.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleRef {
    pub id: String,
    pub version: u32,
}

/// Who or what accepted or rejected an annotation proposal.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum DecisionActor {
    User { actor: String },
    Policy { name: String, version: u32 },
}

/// Durable journal record (`annotation.accepted`): self-contained fact + provenance + scope so
/// deleting all derived analysis artifacts and rebuilding the catalog preserves every decision.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnnotationAccepted {
    pub schema: u32,
    pub proposal_id: String,
    /// Stable semantic fingerprint across equivalent interpreter revisions.
    pub semantic_key: String,
    /// Annotation kind: `clock-offset`, `location`, `project`, `note`, `tag`, `person`, `chapter`, ...
    pub kind: String,
    pub target: AnnotationTarget,
    /// Self-contained accepted payload value (must reconstruct the fact without observations).
    pub value: serde_json::Value,
    pub source: AnnotationSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpreter: Option<RuleRef>,
    #[serde(default)]
    pub evidence: Vec<AnnotationEvidence>,
    pub actor: DecisionActor,
    /// Earlier journal sequence number superseded or reversed by this decision, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_seq: Option<u64>,
}

/// Durable journal record (`annotation.rejected`): suppresses a proposal across identical
/// reanalysis and supports explicit reversal via `supersedes_seq`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnotationRejected {
    pub schema: u32,
    pub proposal_id: String,
    pub semantic_key: String,
    pub kind: String,
    pub target: AnnotationTarget,
    pub actor: DecisionActor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_seq: Option<u64>,
}
