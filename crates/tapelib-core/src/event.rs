//! Journal event payloads (spec §2, §3): the one vocabulary the journal, the catalog projection
//! and every reader share. `kind` strings are stable; new fields are added with defaults.

use serde::{Deserialize, Serialize};

use crate::id::{ContentId, IngestId};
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

/// One batch of verification results at one location (spec §5 `Verification`).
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
