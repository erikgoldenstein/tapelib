//! Types that cross process boundaries (agent ⇄ server API, reports on disk).

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::event::RetiredCopy;
use crate::id::{ContentId, CopyId, Digests, IngestId};
use crate::ingest::{CarrierFacts, Manifest, Stored};
use crate::protection::Level;

/// One file offered by the agent, with the hashes of its first read.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offered {
    pub path: Vec<u8>,
    pub size: u64,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<i64>))]
    pub mtime_ns: Option<i128>,
    pub digests: Option<Digests>,
    pub error: Option<String>,
}

/// What the source side found on its second read (S2 `Verified` b, c).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceEvidence {
    pub reread: Vec<(Vec<u8>, ContentId)>,
    pub camera_checksums: Vec<(Vec<u8>, bool)>,
    pub uncached: bool,
}

/// The outcome of a seal.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sealed {
    pub ingest: IngestId,
    pub dir: String,
    pub level: Level,
    pub report: Report,
}
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "openapi", schema(as = TransferReport))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub ingest: String,
    pub source_kind: String,
    pub carrier: CarrierFacts,
    pub detected_at: String,
    pub sealed_at: String,
    pub files: u64,
    pub bytes: u64,
    pub new_files: u64,
    pub new_bytes: u64,
    pub already_archived_files: u64,
    pub unreadable: Vec<String>,
    /// Paths ASC MHL cannot carry (not UTF-8); still archived and in `manifest.jsonl`.
    pub not_in_mhl: Vec<String>,
    pub zero_length: Vec<String>,
    pub verification: Vec<String>,
    pub reduced_guarantee: Option<String>,
    pub immutability: String,
    pub snapshot: Option<String>,
    pub level: Level,
    pub missing_for_next_level: String,
}

impl Report {
    #[must_use]
    pub fn counts(m: &Manifest) -> (u64, u64, u64, u64, u64) {
        let mut r = (0, 0, 0, 0, 0);
        for f in &m.files {
            r.0 += 1;
            r.1 += f.size;
            match f.stored {
                Some(Stored::Here) => {
                    r.2 += 1;
                    r.3 += f.size;
                }
                Some(Stored::In(_)) => r.4 += 1,
                None => {}
            }
        }
        r
    }

    #[must_use]
    pub fn text(&self) -> String {
        let mut t = String::new();
        let _ = writeln!(t, "tapelib transfer report");
        let _ = writeln!(t, "ingest:        {}", self.ingest);
        let _ = writeln!(
            t,
            "source:        {} ({})",
            self.source_kind,
            self.carrier.filesystem.as_deref().unwrap_or("?")
        );
        if let Some(l) = &self.carrier.label {
            let _ = writeln!(t, "label:         {l}");
        }
        let _ = writeln!(t, "detected:      {}", self.detected_at);
        let _ = writeln!(t, "sealed:        {}", self.sealed_at);
        let _ = writeln!(t, "files:         {} ({} bytes)", self.files, self.bytes);
        let _ = writeln!(
            t,
            "  new:         {} ({} bytes)",
            self.new_files, self.new_bytes
        );
        let _ = writeln!(t, "  already archived: {}", self.already_archived_files);
        let _ = writeln!(t, "  unreadable:  {}", self.unreadable.len());
        for u in &self.unreadable {
            let _ = writeln!(t, "    ! {u}");
        }
        for z in &self.zero_length {
            let _ = writeln!(t, "    0-byte: {z}");
        }
        for v in &self.verification {
            let _ = writeln!(t, "verified:      {v}");
        }
        if let Some(r) = &self.reduced_guarantee {
            let _ = writeln!(t, "REDUCED GUARANTEE: {r}");
        }
        for p in &self.not_in_mhl {
            let _ = writeln!(t, "not in MHL (non-UTF-8 name): {p}");
        }
        let _ = writeln!(
            t,
            "immutability:  {} {}",
            self.immutability,
            self.snapshot.as_deref().unwrap_or("")
        );
        let _ = writeln!(t, "protection:    {:?}", self.level);
        let _ = writeln!(t, "next level:    {}", self.missing_for_next_level);
        t
    }
}

/// Request body for `POST /v1/reclaim` (typed voluntary travel-copy retirement, ADR 0017).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimBody {
    pub location: String,
    pub contents: Vec<ContentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_id: Option<CopyId>,
    /// `"reclaim"` (check policy first) or `"reclaim-gone"` (already deleted locally).
    #[serde(default = "default_reclaim_reason")]
    pub reason: String,
    pub tool: String,
}

fn default_reclaim_reason() -> String {
    "reclaim".into()
}

/// Response body for `POST /v1/reclaim`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimResponse {
    pub authorization_id: CopyId,
    pub location: String,
    pub retired: Vec<RetiredCopy>,
    pub already_retired: bool,
    pub remaining_level: Level,
}

/// What is missing for the next level, in words.
#[must_use]
pub fn next_level_hint(level: Level, numcopies: usize) -> String {
    match level {
        Level::None => "a verified copy of every file (unreadable files block this)".into(),
        Level::Ingested => format!(
            "{numcopies} verified copies on independent devices, one at home (do not format the card yet)"
        ),
        Level::TravelSafe => "a verified copy at home".into(),
        Level::SafeToFormat => "a verified copy offsite or on an offline disk".into(),
        Level::Archived => "nothing: archived".into(),
    }
}
