//! Authoritative custody engine and type-enforced archive ownership (ADR 0017).
//!
//! Every safety-critical assessment and destructive authorization (CLI, server, web, desktop,
//! travel agent) routes through [`CustodyEngine`], guaranteeing I4, I5, I6, I7, I10, and I12:
//!
//! - **Read-only assessments** (`assess_content`, `assess_carrier`) live on [`CustodyView`] and
//!   are safe to expose in UIs and monitoring while reflecting live local payload integrity.
//! - **Destructive authorizations** (`authorize_release`, `authorize_reclaim`) are never cached,
//!   reject read-only or uncertain evidence, and bind explicitly to finalized inventories or
//!   durable physical copy incarnations (`CopyId`).
//! - **Single-writer ownership** is enforced by Rust types: [`ArchiveWriter`] holds `<root>/lock`
//!   for offline journal/catalog maintenance, [`Archive`] holds `<root>/lock` for live archive
//!   mutations, and [`ArchiveReader`] exposes read-only access only.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tapelib_catalog::Catalog;
use tapelib_core::event::{self, CopyState, RetiredCopy, kind};
use tapelib_core::id::{ContentId, CopyId, IngestId};
use tapelib_core::protection::{Facts, Level, Policy};

use crate::{Archive, Error, Result, effective_facts_for_root, io_at};

/// Exclusive writer handle for offline archive maintenance (I7).
///
/// Acquiring an `ArchiveWriter` takes a non-blocking exclusive `flock` on `<root>/lock`,
/// preventing offline maintenance (`repair-journal`, `rebuild-catalog`) from racing a live
/// `tapelib-server` or another writer.
#[derive(Debug)]
pub struct ArchiveWriter {
    root: PathBuf,
    _lock: File,
}

impl ArchiveWriter {
    /// Acquires exclusive writer ownership of the archive rooted at `root`.
    pub fn acquire(root: &Path) -> Result<Self> {
        tapelib_io::durable::create_dir_all_durable(root).map_err(io_at(root))?;
        let lock_path = root.join("lock");
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(io_at(&lock_path))?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| Error::Locked(lock_path))?;
        Ok(Self {
            root: root.to_owned(),
            _lock: lock,
        })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Safely repairs a legacy out-of-order journal under exclusive archive ownership.
    /// Skips healthy journals (`Ok(0)`) and stages + verifies the full replacement before swap.
    pub fn repair_journal(&self) -> Result<u64> {
        Ok(tapelib_journal::repair_out_of_order(
            &Archive::journal_dir(&self.root),
        )?)
    }

    /// Explicitly promotes a restored generation-based replica into a writable primary archive
    /// under exclusive archive ownership (retiring `CURRENT` to `generations/PROMOTED_FROM`).
    pub fn promote(&self) -> Result<Option<String>> {
        crate::generations::promote_replica_to_primary(&self.root).map_err(io_at(&self.root))
    }

    /// Rebuilds `<root>/catalog/catalog.db` from the authoritative journal (`generations/<CURRENT>/journal/`
    /// on a generation-based replica, or `<root>/journal/` on a primary archive) under exclusive ownership.
    pub fn rebuild_catalog(&self, replace: bool) -> Result<u64> {
        let jdir = if let Some(cg) =
            crate::generations::resolve_current(&self.root).map_err(io_at(&self.root))?
        {
            cg.verify_journal().map_err(io_at(&cg.dir))?;
            cg.journal_dir()
        } else {
            Archive::journal_dir(&self.root)
        };
        let cat_dir = self.root.join("catalog");
        tapelib_io::durable::create_dir_all_durable(&cat_dir).map_err(io_at(&cat_dir))?;
        let db = cat_dir.join("catalog.db");
        let tmp = cat_dir.join(format!("catalog.db.rebuild-{}", std::process::id()));
        for suffix in ["", "-wal", "-shm"] {
            let p = PathBuf::from(format!("{}{suffix}", tmp.display()));
            let _ = fs::remove_file(&p);
        }
        let target = if replace { &tmp } else { &db };
        let mut cat = Catalog::open(target)?;
        let n = cat.catch_up(&jdir)?;
        drop(cat);
        if replace {
            for suffix in ["-wal", "-shm"] {
                let _ = fs::remove_file(PathBuf::from(format!("{}{suffix}", db.display())));
                let _ = fs::remove_file(PathBuf::from(format!("{}{suffix}", tmp.display())));
            }
            fs::rename(&tmp, &db).map_err(io_at(&db))?;
            tapelib_io::durable::fsync_dir(&cat_dir).map_err(io_at(&cat_dir))?;
        }
        Ok(n)
    }
}

/// Read-only archive handle exposing authoritative custody assessment without write access.
#[derive(Debug)]
pub struct ArchiveReader {
    root: PathBuf,
    catalog: Catalog,
    local_location: String,
    policy: Policy,
    missing_sealed: BTreeSet<IngestId>,
    read_only_reason: Option<String>,
}

impl ArchiveReader {
    /// Opens a read-only view of an archive using an already-resolved local location and policy.
    ///
    /// Performs the same structural health checks as [`Archive::open`] so offline commands
    /// (`tape import release`, `tape whereis`) never trust a stale catalog, damaged journal,
    /// missing sealed directory, or unknown sealed ingest on disk (I4, I10, I12).
    pub fn open(root: &Path, local_location: impl Into<String>, policy: Policy) -> Result<Self> {
        let db = root.join("catalog/catalog.db");
        let catalog = Catalog::open_read_only(&db)?;
        let mut missing_sealed = BTreeSet::new();
        let mut sealed_dirs = BTreeSet::new();
        let mut read_only_reason: Option<String> = None;
        for row in catalog.ingests()? {
            if row.state == "sealed"
                && let Ok(id) = row.id.parse::<IngestId>()
            {
                if let Some(rel) = row.dir.as_deref() {
                    sealed_dirs.insert(rel.to_owned());
                }
                let ok = row.dir.as_deref().is_some_and(|rel| {
                    let dir = root.join("originals").join(rel);
                    dir.is_dir() && dir.join("SEALED").is_file()
                });
                if !ok {
                    missing_sealed.insert(id);
                    if read_only_reason.is_none() {
                        read_only_reason =
                            Some(format!("missing sealed ingest directory on disk for {id}"));
                    }
                }
            }
        }
        // Verify authoritative journal integrity and exact catalog checkpoint parity.
        if read_only_reason.is_none() {
            let jdir_res: std::io::Result<PathBuf> = match crate::generations::resolve_current(root)
            {
                Ok(Some(cg)) => cg.verify_journal().map(|()| cg.journal_dir()),
                Ok(None) => Ok(Archive::journal_dir(root)),
                Err(e) => Err(e),
            };
            match jdir_res {
                Err(e) => {
                    read_only_reason = Some(format!("committed generation journal invalid: {e}"));
                }
                Ok(jdir) => match crate::generations::verify_journal_dir_strict(&jdir) {
                    Err(e) => {
                        read_only_reason = Some(format!("journal verification failed: {e}"));
                    }
                    Ok((j_entries, j_head)) => {
                        let cat_seq = catalog.last_seq()?;
                        let cp = catalog.checkpoint()?;
                        let in_sync = if j_entries == 0 {
                            cat_seq == 0
                        } else {
                            cat_seq == j_entries
                                && cp
                                    .as_ref()
                                    .is_some_and(|c| c.seq == j_entries && c.hash == j_head)
                        };
                        if !in_sync {
                            read_only_reason = Some(format!(
                                "catalog (seq {cat_seq}) is out of sync with journal (seq {j_entries}); open the archive or run `tape rebuild-catalog --replace`"
                            ));
                        }
                    }
                },
            }
        }
        // Check for unknown SEALED ingest directories on disk not recorded as sealed in the journal.
        if read_only_reason.is_none() {
            let mut unknown = Vec::new();
            for group in ["ingests", "imports"] {
                let base = root.join("originals").join(group);
                let Ok(rd) = fs::read_dir(&base) else {
                    continue;
                };
                for entry in rd.flatten() {
                    let dir = entry.path();
                    if !dir.is_dir() || !dir.join("SEALED").is_file() {
                        continue;
                    }
                    let Some(leaf) = dir.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if leaf.starts_with('.') {
                        continue;
                    }
                    let rel = format!("{group}/{leaf}");
                    if !sealed_dirs.contains(&rel) {
                        unknown.push(rel);
                    }
                }
            }
            if !unknown.is_empty() {
                unknown.sort();
                read_only_reason = Some(format!(
                    "unknown sealed ingest(s) on disk not in journal: {}",
                    unknown.join(", ")
                ));
            }
        }
        Ok(Self {
            root: root.to_owned(),
            catalog,
            local_location: local_location.into(),
            policy,
            missing_sealed,
            read_only_reason,
        })
    }

    #[must_use]
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    #[must_use]
    pub fn custody(&self, now: Timestamp) -> CustodyView<'_> {
        CustodyView {
            catalog: &self.catalog,
            root: &self.root,
            local_location: &self.local_location,
            policy: self.policy,
            missing_sealed: &self.missing_sealed,
            read_only_reason: self.read_only_reason.as_deref(),
            now,
        }
    }
}

/// Summary of one active physical copy incarnation at a location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopySummary {
    pub copy_id: CopyId,
    pub location: String,
    pub state: CopyState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    pub verified_at: String,
}

/// Authoritative read-only assessment of one content's current protection state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentAssessment {
    pub content: ContentId,
    pub level: Level,
    pub current_copies: Vec<String>,
    pub active_copies: Vec<CopySummary>,
    pub assessed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_reason: Option<String>,
}

/// Authoritative read-only assessment of a carrier ingest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarrierAssessment {
    pub ingest: IngestId,
    pub level: Level,
    pub unreadable_files: usize,
    pub assessed_at: String,
}

/// One entry in a finalized inventory presented for source-release authorization (I4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseEntry {
    pub raw_path: Vec<u8>,
    pub display_path: String,
    pub size: u64,
    pub content: Option<ContentId>,
    pub excluded: bool,
    pub unreadable: bool,
}

/// Finalized inventory input to [`CustodyView::authorize_release`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInventory {
    pub inventory_id: String,
    pub digest: String,
    pub entries: Vec<ReleaseEntry>,
}

/// Authoritative destructive authorization for releasing/formatting a source (I4, I10, I12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseDecision {
    pub allowed: bool,
    pub inventory_id: String,
    pub inventory_digest: String,
    pub required_level: Level,
    pub achieved_level: Level,
    pub file_count: usize,
    pub reasons: Vec<String>,
    pub assessed_at: String,
}

/// Request to retire physical copies at a travel location (I5, I6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReclaimRequest {
    pub location: String,
    pub contents: Vec<ContentId>,
    pub authorization_id: Option<CopyId>,
    pub reason: String,
    pub tool: String,
}

/// Authoritative result of [`authorize_reclaim`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimDecision {
    pub authorization_id: CopyId,
    pub location: String,
    pub retired: Vec<RetiredCopy>,
    pub already_retired: bool,
    pub remaining_level: Level,
}

/// Authoritative read-only custody evaluator shared by [`Archive`] and [`ArchiveReader`].
#[derive(Debug)]
pub struct CustodyView<'a> {
    pub(crate) catalog: &'a Catalog,
    pub(crate) root: &'a Path,
    pub(crate) local_location: &'a str,
    pub(crate) policy: Policy,
    pub(crate) missing_sealed: &'a BTreeSet<IngestId>,
    pub(crate) read_only_reason: Option<&'a str>,
    pub(crate) now: Timestamp,
}

impl<'a> CustodyView<'a> {
    /// Constructs a view directly from raw components (used by server read pools that already
    /// have a read-only catalog handle and live root path).
    #[must_use]
    pub fn from_parts(
        catalog: &'a Catalog,
        root: &'a Path,
        local_location: &'a str,
        policy: Policy,
        missing_sealed: &'a BTreeSet<IngestId>,
        read_only_reason: Option<&'a str>,
        now: Timestamp,
    ) -> Self {
        Self {
            catalog,
            root,
            local_location,
            policy,
            missing_sealed,
            read_only_reason,
            now,
        }
    }

    /// Computes live verification facts reconciled against physical local originals (including
    /// duplicate siblings, `SEALED` marker, stat baseline, and uncached re-hash on changed/writable files).
    pub fn effective_facts(&self, contents: Option<&[ContentId]>) -> Result<Facts> {
        effective_facts_for_root(
            self.catalog,
            self.root,
            self.local_location,
            self.missing_sealed,
            contents,
        )
    }

    /// Assesses one content's current protection level and active physical copies.
    pub fn assess_content(&self, content: ContentId) -> Result<ContentAssessment> {
        let facts = self.effective_facts(Some(&[content]))?;
        let current_copies: Vec<String> = facts
            .current_copies(content, self.now)
            .into_iter()
            .map(|l| l.id.clone())
            .collect();
        let level = facts.level(content, self.policy, self.now);
        let active_copies: Vec<CopySummary> = self
            .catalog
            .active_copies_of(content)?
            .into_iter()
            .map(|r| CopySummary {
                copy_id: r.copy_id,
                location: r.location,
                state: r.state,
                generation: r.generation,
                verified_at: r.verified_at.to_string(),
            })
            .collect();
        Ok(ContentAssessment {
            content,
            level,
            current_copies,
            active_copies,
            assessed_at: self.now.to_string(),
            read_only_reason: self.read_only_reason.map(str::to_owned),
        })
    }

    /// Assesses a batch of contents in one pass (used by card summaries, library views, and CLI).
    pub fn assess_contents(&self, ids: &[ContentId]) -> Result<BTreeMap<ContentId, Level>> {
        let facts = self.effective_facts(Some(ids))?;
        let mut out = BTreeMap::new();
        for &c in ids {
            out.insert(c, facts.level(c, self.policy, self.now));
        }
        Ok(out)
    }

    /// Assesses one ingest carrier, optionally excluding one location.
    pub fn assess_carrier(
        &self,
        ingest: IngestId,
        exclude_location: Option<&str>,
    ) -> Result<CarrierAssessment> {
        let m = self.catalog.manifest(ingest)?;
        let contents: Vec<ContentId> = m.files.iter().filter_map(|f| f.content).collect();
        let facts = self.effective_facts(Some(&contents))?;
        let level = tapelib_core::protection::carrier_level_excluding(
            &facts,
            &m.protection_entries(),
            self.policy,
            self.now,
            exclude_location,
        );
        let unreadable_files = m.files.iter().filter(|f| f.content.is_none()).count();
        Ok(CarrierAssessment {
            ingest,
            level,
            unreadable_files,
            assessed_at: self.now.to_string(),
        })
    }

    /// Authoritatively evaluates whether a source described by a finalized inventory may be
    /// released/deleted (I4, I10, I12). Never cached; rejects read-only archives, empty/ambiguous
    /// inventories, unreadable entries, or any file below `SafeToFormat`.
    pub fn authorize_release(&self, inv: &ReleaseInventory) -> Result<ReleaseDecision> {
        let mut reasons = Vec::new();
        if let Some(ro) = self.read_only_reason {
            reasons.push(format!("archive is read-only: {ro}"));
        }
        if inv.entries.is_empty() {
            reasons.push("finalized inventory has zero entries".into());
        }
        let mut seen_raw: BTreeSet<&[u8]> = BTreeSet::new();
        let mut needed: Vec<ContentId> = Vec::new();
        for e in &inv.entries {
            if !seen_raw.insert(e.raw_path.as_slice()) {
                reasons.push(format!(
                    "duplicate raw path in inventory: {}",
                    e.display_path
                ));
                continue;
            }
            if e.excluded {
                continue;
            }
            if e.unreadable {
                reasons.push(format!("{}: unreadable", e.display_path));
                continue;
            }
            match e.content {
                Some(c) => needed.push(c),
                None => reasons.push(format!("{}: missing content ID", e.display_path)),
            }
        }
        needed.sort();
        needed.dedup();
        let facts = self.effective_facts(Some(&needed))?;
        let mut achieved = Level::Archived;
        for e in &inv.entries {
            if e.excluded {
                continue;
            }
            if e.unreadable {
                achieved = Level::None;
                continue;
            }
            let Some(c) = e.content else {
                achieved = Level::None;
                continue;
            };
            let lvl = facts.level(c, self.policy, self.now);
            if lvl < achieved {
                achieved = lvl;
            }
            if lvl < Level::SafeToFormat {
                reasons.push(format!("{}: {lvl:?}", e.display_path));
            }
        }
        if inv.entries.is_empty() {
            achieved = Level::None;
        }
        Ok(ReleaseDecision {
            allowed: reasons.is_empty() && achieved >= Level::SafeToFormat,
            inventory_id: inv.inventory_id.clone(),
            inventory_digest: inv.digest.clone(),
            required_level: Level::SafeToFormat,
            achieved_level: achieved,
            file_count: inv.entries.len(),
            reasons,
            assessed_at: self.now.to_string(),
        })
    }
}

/// Authoritatively checks and journals voluntary retirement of physical copies at `req.location`
/// under the archive's exclusive lock (I5, I6, I7).
///
/// - Idempotent ONLY when EVERY requested content has NO active copy at `req.location` AND
///   already has a durable `'retired'` incarnation there.
/// - Otherwise requires every requested content to remain at `SafeToFormat` or better under
///   `archive.cfg.policy` when `req.location` is excluded; if any falls below `SafeToFormat`,
///   journals nothing and returns `Err(Error::UnsafeReclaim { .. })`.
/// - Emits a typed `copy.retired` journal event carrying the retired `(content, copy_id)` pairs
///   so delayed verification reports for those copy incarnations can never reactivate them.
pub fn authorize_reclaim(archive: &mut Archive, req: ReclaimRequest) -> Result<ReclaimDecision> {
    archive.ensure_writable()?;
    if req.location == archive.cfg.location.id {
        return Err(Error::BadPath(format!(
            "refusing to reclaim primary location {}",
            req.location
        )));
    }
    let mut unique: Vec<ContentId> = req.contents;
    unique.sort();
    unique.dedup();
    let auth_id = req
        .authorization_id
        .unwrap_or_else(|| CopyId::new(archive.clock.now()));
    if unique.is_empty() {
        return Ok(ReclaimDecision {
            authorization_id: auth_id,
            location: req.location,
            retired: vec![],
            already_retired: true,
            remaining_level: Level::SafeToFormat,
        });
    }

    let now = archive.clock.now();
    let facts = archive.effective_facts(Some(&unique))?;
    let all_at_loc = archive.catalog.copies_at_location(&req.location)?;
    let mut active_by_content: BTreeMap<ContentId, CopyId> = BTreeMap::new();
    let mut retired_by_content: BTreeMap<ContentId, CopyId> = BTreeMap::new();
    for row in all_at_loc {
        if row.state == CopyState::Retired {
            retired_by_content.insert(row.content, row.copy_id);
        } else {
            active_by_content.insert(row.content, row.copy_id);
        }
    }

    let remaining_level = unique
        .iter()
        .map(|&c| facts.level_excluding(c, archive.cfg.policy, now, Some(&req.location)))
        .min()
        .unwrap_or(Level::SafeToFormat);

    // Idempotent retry ONLY if every requested content is ALREADY durably retired (and has no
    // active incarnation) at this location.
    let all_already_retired = unique
        .iter()
        .all(|c| !active_by_content.contains_key(c) && retired_by_content.contains_key(c));
    if all_already_retired {
        let retired: Vec<RetiredCopy> = unique
            .iter()
            .filter_map(|c| {
                retired_by_content.get(c).map(|&copy_id| RetiredCopy {
                    content: *c,
                    copy_id,
                })
            })
            .collect();
        return Ok(ReclaimDecision {
            authorization_id: auth_id,
            location: req.location,
            retired,
            already_retired: true,
            remaining_level,
        });
    }

    // Check SafeToFormat policy excluding this location before retiring anything (I6).
    for &c in &unique {
        let level = facts.level_excluding(c, archive.cfg.policy, now, Some(&req.location));
        if level < Level::SafeToFormat {
            return Err(Error::UnsafeReclaim {
                location: req.location,
                content: c,
                level,
            });
        }
    }

    // Build the explicit list of `(content, copy_id)` incarnations to retire.
    let mut retired = Vec::new();
    for &c in &unique {
        if let Some(&copy_id) = active_by_content.get(&c) {
            retired.push(RetiredCopy {
                content: c,
                copy_id,
            });
        } else if !retired_by_content.contains_key(&c) {
            // Location had no prior incarnation recorded; mint a retired tombstone incarnation
            // so delayed copy reports for this location are still blocked.
            retired.push(RetiredCopy {
                content: c,
                copy_id: CopyId::new(now),
            });
        }
    }

    archive.record(
        kind::COPY_RETIRED,
        &event::CopyRetired {
            authorization_id: auth_id,
            location: req.location.clone(),
            copies: retired.clone(),
            reason: req.reason,
            tool: req.tool,
        },
    )?;

    Ok(ReclaimDecision {
        authorization_id: auth_id,
        location: req.location,
        retired,
        already_retired: false,
        remaining_level,
    })
}

/// Records an unconditional post-deletion reconciliation (`reclaim-gone`) when a travel copy was
/// already deleted locally before home was notified (e.g. crash recovery). Emits `copy.retired`.
pub fn reconcile_gone(
    archive: &mut Archive,
    location: &str,
    contents: &[ContentId],
    tool: &str,
) -> Result<ReclaimDecision> {
    archive.ensure_writable()?;
    let mut unique: Vec<ContentId> = contents.to_vec();
    unique.sort();
    unique.dedup();
    let now = archive.clock.now();
    let auth_id = CopyId::new(now);
    let all_at_loc = archive.catalog.copies_at_location(location)?;
    let mut active_by_content: BTreeMap<ContentId, CopyId> = BTreeMap::new();
    let mut retired_by_content: BTreeMap<ContentId, CopyId> = BTreeMap::new();
    for row in all_at_loc {
        if row.state == CopyState::Retired {
            retired_by_content.insert(row.content, row.copy_id);
        } else {
            active_by_content.insert(row.content, row.copy_id);
        }
    }
    let mut retired = Vec::new();
    for &c in &unique {
        if let Some(&copy_id) = active_by_content.get(&c) {
            retired.push(RetiredCopy {
                content: c,
                copy_id,
            });
        } else if !retired_by_content.contains_key(&c) {
            retired.push(RetiredCopy {
                content: c,
                copy_id: CopyId::new(now),
            });
        }
    }
    let already_retired = retired.is_empty();
    if !already_retired {
        archive.record(
            kind::COPY_RETIRED,
            &event::CopyRetired {
                authorization_id: auth_id,
                location: location.to_owned(),
                copies: retired.clone(),
                reason: "reclaim-gone".into(),
                tool: tool.to_owned(),
            },
        )?;
    }
    let facts = archive.effective_facts(Some(&unique))?;
    let remaining_level = unique
        .iter()
        .map(|&c| facts.level(c, archive.cfg.policy, now))
        .min()
        .unwrap_or(Level::None);
    Ok(ReclaimDecision {
        authorization_id: auth_id,
        location: location.to_owned(),
        retired,
        already_retired,
        remaining_level,
    })
}
