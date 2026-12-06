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
    ];
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationDeclared {
    pub location: Location,
    /// Store kind (local, smb, travel, replica, offline).
    pub store: String,
}

/// The agent's view of its clock at detection (T13).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentClock {
    pub agent: String,
    pub synchronized: Option<bool>,
    pub offset_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detected {
    pub ingest: IngestId,
    pub source_kind: String,
    pub carrier: CarrierFacts,
    pub agent: AgentClock,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scanned {
    pub ingest: IngestId,
    pub walk: WalkAccounting,
    /// Paths that would collide on a case-insensitive or normalizing filesystem (S1.4).
    #[serde(default)]
    pub collisions: Vec<Vec<Vec<u8>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Staged {
    pub ingest: IngestId,
    pub manifest: Manifest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verified {
    pub ingest: IngestId,
    pub store_reread: usize,
    pub source_reread: usize,
    pub camera_checksums: usize,
    pub reduced_guarantee: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seal {
    pub ingest: IngestId,
    /// Directory below `originals/`.
    pub dir: String,
    pub manifest_blake3: String,
    pub mhl_blake3: String,
    pub snapshot: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failed {
    pub ingest: IngestId,
    pub reason: String,
    pub resumable: bool,
    #[serde(default)]
    pub paths: Vec<Vec<u8>>,
}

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

/// One batch of verification results at one location (spec §5 `Verification`).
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatOverride {
    pub ingest: IngestId,
    pub by: String,
    pub level_at_override: crate::protection::Level,
}

/// Bytes of a sealed ingest removed from a store that is not the archive of record (travel).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reclaimed {
    pub ingest: IngestId,
    /// The ingest at home that holds the same contents.
    pub home_ingest: Option<IngestId>,
    pub level_at_home: crate::protection::Level,
}
