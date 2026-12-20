//! The ingest state machine as types (spec §2, S2.7): each transition consumes the previous
//! state, and `Verified` can only be reached by passing every check. Skipping it does not
//! compile:
//!
//! ```compile_fail
//! # use tapelib_core::ingest::*;
//! fn skip(staged: Ingest<Staged>, seal: SealRecord) -> Ingest<Sealed> {
//!     staged.seal(seal) // no `seal` on a staged ingest
//! }
//! ```
//!
//! while the same call on a verified ingest does (so the test above fails for the right reason):
//!
//! ```
//! # use tapelib_core::ingest::*;
//! fn ok(verified: Ingest<Verified>, seal: SealRecord) -> Ingest<Sealed> {
//!     verified.seal(seal)
//! }
//! ```
//!
//! Persistence (journal first, then catalog) is the caller's job; this module decides only
//! what may follow what, and on which evidence.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::id::{ContentId, IngestId};
use crate::protection::ManifestEntry;

/// Why an ingest stopped. `resumable` failures continue from the last journaled state.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{reason}")]
pub struct Failure {
    pub reason: String,
    pub resumable: bool,
    /// Carrier paths concerned (bytes).
    pub paths: Vec<Vec<u8>>,
}

impl Failure {
    fn new(reason: impl Into<String>, resumable: bool, paths: Vec<Vec<u8>>) -> Self {
        Self {
            reason: reason.into(),
            resumable,
            paths,
        }
    }
}

/// Facts about the carrier: provenance only, never used for decisions (S1.2).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarrierFacts {
    pub source_kind: String,
    pub filesystem: Option<String>,
    pub label: Option<String>,
    pub volume_serial: Option<String>,
    pub sd_cid: Option<String>,
}

/// Every walked entry ends up as exactly one of these (S2 `Scanned`).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkAccounting {
    pub walked: u64,
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub errors: u64,
    /// Left out by an explicit, reported rule (J0 imports: system files, caches).
    #[serde(default)]
    pub excluded: u64,
}

/// Where a content's bytes are kept.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stored {
    /// Sent and stored by this ingest.
    Here,
    /// Already held, verified, by an earlier ingest (have-list, S2.4).
    In(IngestId),
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestFile {
    /// Path on the carrier, as bytes.
    pub path: Vec<u8>,
    pub size: u64,
    #[cfg_attr(feature = "openapi", schema(value_type = Option<i64>))]
    pub mtime_ns: Option<i128>,
    /// `None`: unreadable (the reason is in `error`).
    pub content: Option<ContentId>,
    /// XXH64 of the same bytes (ASC MHL interchange).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xxh64: Option<u64>,
    pub stored: Option<Stored>,
    pub error: Option<String>,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub files: Vec<ManifestFile>,
}

impl Manifest {
    #[must_use]
    pub fn protection_entries(&self) -> Vec<ManifestEntry> {
        self.files
            .iter()
            .map(|f| {
                f.content
                    .map_or(ManifestEntry::Unreadable, ManifestEntry::File)
            })
            .collect()
    }
}

/// What the checks found (S2 `Verified` a–c).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evidence {
    /// The receiving store's uncached re-read of every content sent in this ingest.
    pub store_reread: BTreeMap<ContentId, ContentId>,
    /// The carrier's uncached second read, per path.
    pub source_reread: BTreeMap<Vec<u8>, ContentId>,
    /// Camera checksum files: path → matched.
    pub camera_checksums: BTreeMap<Vec<u8>, bool>,
    /// Whether every verification read bypassed caches (S1.1); `false` is a reduced guarantee.
    pub uncached: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealRecord {
    pub manifest_blake3: String,
    pub mhl_blake3: String,
    pub snapshot: Option<String>,
}

#[derive(Debug)]
pub struct Ingest<S> {
    pub id: IngestId,
    pub carrier: CarrierFacts,
    state: S,
}

#[derive(Debug)]
pub struct Detected;
#[derive(Debug)]
pub struct Scanned {
    pub walk: WalkAccounting,
}
#[derive(Debug)]
pub struct Staged {
    pub walk: WalkAccounting,
    pub manifest: Manifest,
}
#[derive(Debug)]
pub struct Verified {
    pub walk: WalkAccounting,
    pub manifest: Manifest,
    pub reduced_guarantee: Option<String>,
}
#[derive(Debug)]
pub struct Sealed {
    pub manifest: Manifest,
    pub seal: SealRecord,
    pub reduced_guarantee: Option<String>,
}

impl<S> Ingest<S> {
    pub fn state(&self) -> &S {
        &self.state
    }
}

impl Ingest<Detected> {
    /// A carrier was mounted. A writable mount is refused (S2 `Detected`).
    pub fn detect(
        id: IngestId,
        carrier: CarrierFacts,
        mounted_read_only: bool,
    ) -> Result<Self, Failure> {
        if !mounted_read_only {
            return Err(Failure::new(
                "carrier is mounted writable; tapelib only reads read-only mounts",
                false,
                vec![],
            ));
        }
        Ok(Self {
            id,
            carrier,
            state: Detected,
        })
    }

    /// The walk must account for every entry.
    pub fn scanned(self, walk: WalkAccounting) -> Result<Ingest<Scanned>, Failure> {
        let accounted = walk.files + walk.dirs + walk.symlinks + walk.errors + walk.excluded;
        if accounted != walk.walked {
            return Err(Failure::new(
                format!(
                    "walk accounting: {} walked, {accounted} accounted",
                    walk.walked
                ),
                true,
                vec![],
            ));
        }
        Ok(Ingest {
            id: self.id,
            carrier: self.carrier,
            state: Scanned { walk },
        })
    }
}

impl Ingest<Scanned> {
    /// Every file was read once and hashed; unknown contents are staged.
    pub fn staged(self, manifest: Manifest) -> Result<Ingest<Staged>, Failure> {
        let files = manifest.files.len() as u64;
        if files != self.state.walk.files + self.state.walk.errors {
            return Err(Failure::new(
                format!(
                    "manifest has {files} entries, the walk found {} files and {} errors",
                    self.state.walk.files, self.state.walk.errors
                ),
                true,
                vec![],
            ));
        }
        let missing: Vec<Vec<u8>> = manifest
            .files
            .iter()
            .filter(|f| f.content.is_some() && f.stored.is_none())
            .map(|f| f.path.clone())
            .collect();
        if !missing.is_empty() {
            return Err(Failure::new(
                "readable files without a store",
                true,
                missing,
            ));
        }
        Ok(Ingest {
            id: self.id,
            carrier: self.carrier,
            state: Staged {
                walk: self.state.walk,
                manifest,
            },
        })
    }
}

impl Ingest<Staged> {
    /// The only way to `Verified`: every check must pass (Invariant 2).
    pub fn verify(self, ev: &Evidence) -> Result<Ingest<Verified>, Failure> {
        let mut bad = Vec::new();
        for f in &self.state.manifest.files {
            let Some(c) = f.content else { continue };
            // (b) the carrier's second read matches the first
            if ev.source_reread.get(&f.path) != Some(&c) {
                bad.push(f.path.clone());
                continue;
            }
            // (a) the store re-read what it received
            if f.stored == Some(Stored::Here) && ev.store_reread.get(&c) != Some(&c) {
                bad.push(f.path.clone());
            }
        }
        // (c) camera checksums, where present
        bad.extend(
            ev.camera_checksums
                .iter()
                .filter(|(_, ok)| !**ok)
                .map(|(p, _)| p.clone()),
        );
        if !bad.is_empty() {
            bad.sort();
            bad.dedup();
            return Err(Failure::new("verification failed", true, bad));
        }
        let reduced_guarantee = (!ev.uncached)
            .then(|| "verification reads may have been served from a cache (S1.1)".to_owned());
        Ok(Ingest {
            id: self.id,
            carrier: self.carrier,
            state: Verified {
                walk: self.state.walk,
                manifest: self.state.manifest,
                reduced_guarantee,
            },
        })
    }
}

impl Ingest<Verified> {
    /// After the seal protocol (S2.2) completed.
    #[must_use]
    pub fn seal(self, seal: SealRecord) -> Ingest<Sealed> {
        let Verified {
            manifest,
            reduced_guarantee,
            ..
        } = self.state;
        Ingest {
            id: self.id,
            carrier: self.carrier,
            state: Sealed {
                manifest,
                seal,
                reduced_guarantee,
            },
        }
    }
}
