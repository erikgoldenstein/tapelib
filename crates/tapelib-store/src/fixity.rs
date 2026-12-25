//! Fixity (J6, D5): checks that keep verifications current and catch damage.
//!
//! - **Seal check** (daily, cheap): every sealed file is still the same inode with the size and
//!   mtime recorded at seal (`fixity/baseline/<ingest-dir>.json`), and on ZFS the held seal
//!   snapshot still exists. Not ctime: hard links from staging change it legitimately. Content
//!   changes that keep size and mtime are the full pass's and ZFS checksums' job.
//! - **Full pass** (incremental): re-hash from the medium, oldest verification first, paced so
//!   that everything is covered within the configured period.
//! - **Sample** (daily): a random per-mille of all contents, re-hashed.
//!
//! Results are journal `verification` events (re-hashes) and one `fixity.sweep` summary per
//! seal check (its size does not grow with the archive); each run also writes `fixity/runs/<time>.json`
//! and refreshes `fixity/hashlist.b3` (`b3sum -c` from the archive root).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use tapelib_core::event::{Method, Sweep, Verification, kind, sweep_digest};
use tapelib_core::id::{ContentId, IngestId};
use tapelib_io::durable::{create_dir_all_durable, write_durable};
use tapelib_io::hash_uncached;

use crate::{Archive, Error, Result, io_at};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub full_period: SignedDuration,
    pub sample_per_mille: u32,
    /// Upper bound of bytes re-hashed per run.
    pub budget_bytes: u64,
    /// How often runs happen (pacing of the full pass).
    pub interval: SignedDuration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            // D5: 90 days off ZFS (ZFS overrides to 365 days in server config).
            full_period: SignedDuration::from_hours(24 * 90),
            sample_per_mille: 1,
            budget_bytes: 50 << 30,
            interval: SignedDuration::from_hours(24),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOptions {
    #[serde(default)]
    pub seal_check: bool,
    #[serde(default)]
    pub full: bool,
    #[serde(default)]
    pub sample: bool,
    /// Re-hash everything now, ignoring pacing and budget (drills, `tape verify --all`).
    #[serde(default)]
    pub everything: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReport {
    pub at: String,
    pub seal_checked: usize,
    pub rehashed: usize,
    pub bytes: u64,
    pub failed: Vec<(ContentId, String)>,
    /// Sealed files whose stat changed since the seal, whose baseline is missing, or whose
    /// ZFS snapshot is gone: the seal was breached. Their bytes were re-hashed in the same run
    /// (a bad copy is in `failed`); this list is the alarm either way.
    #[serde(default)]
    pub seal_changed: Vec<(ContentId, String)>,
    /// Contents never verified here or overdue for a full re-hash after this run.
    pub overdue: usize,
    /// With the seal check: the journal chain was verified from its first entry up to this
    /// seq (opening verifies only what follows the catalog's checkpoint).
    #[serde(default)]
    pub journal_verified: Option<u64>,
    /// Why the journal chain did not verify; an alarm like `failed`.
    #[serde(default)]
    pub journal_damage: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stat {
    pub(crate) size: u64,
    pub(crate) mtime: i64,
    pub(crate) mtime_ns: i64,
    pub(crate) ino: u64,
}

pub(crate) fn stat(p: &Path) -> std::io::Result<Stat> {
    let m = fs::symlink_metadata(p)?;
    Ok(Stat {
        size: m.len(),
        mtime: m.mtime(),
        mtime_ns: m.mtime_nsec(),
        ino: m.ino(),
    })
}

/// Lossless JSON map key for an arbitrary relative Unix path inside `files/`.
/// Valid UTF-8 paths keep their exact string key (compatible with existing baselines); non-UTF-8
/// byte sequences use a collision-free `\0hex:<hex>` prefix (NUL bytes cannot appear in Unix paths).
pub(crate) fn baseline_key(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) if !s.starts_with("\0hex:") => s.to_owned(),
        _ => {
            use std::fmt::Write as _;
            let mut out = String::with_capacity(5 + raw.len() * 2);
            out.push_str("\0hex:");
            for &b in raw {
                let _ = write!(out, "{b:02x}");
            }
            out
        }
    }
}

/// One stored on-disk path belonging to a sealed content (multiple entries when identical
/// files appear at more than one path in an ingest).
#[derive(Debug, Clone)]
struct StoredPath {
    path: PathBuf,
    /// Path relative to the ingest's `files/` (the baseline key).
    rel: String,
    /// Index into [`FixityPlan::ingests`].
    ingest: usize,
}

/// One sealed content as a fixity run sees it.
#[derive(Debug, Clone)]
struct Item {
    content: ContentId,
    /// The primary holder ingest recorded in `contents`.
    holder: IngestId,
    /// Every stored path of this content on disk (hard-linked duplicates included).
    paths: Vec<StoredPath>,
}

#[derive(Debug, Clone)]
struct IngestCheck {
    baseline: PathBuf,
    /// The held seal snapshot's directory, when the ingest has one.
    snapshot_dir: Option<PathBuf>,
}

/// What a fixity run will check, taken from the catalog ([`Archive::plan_fixity`]).
/// [`FixityPlan::execute`] only reads files, so it runs without the archive lock.
#[derive(Debug, Clone)]
pub struct FixityPlan {
    now: Timestamp,
    policy: Policy,
    opts: RunOptions,
    items: Vec<Item>,
    ingests: Vec<IngestCheck>,
    /// Last re-hash per content at this location.
    hashed: BTreeMap<ContentId, Timestamp>,
    /// Journal directory and the last entry to verify the chain up to (with the seal check).
    journal: Option<(PathBuf, tapelib_journal::Checkpoint)>,
}

/// One batch of re-hash results, carrying each content's checked holder ingest ID so stale
/// outcomes from a superseded holder are discarded when finishing fixity.
#[derive(Debug, Clone)]
struct Batch {
    method: Method,
    tool_suffix: &'static str,
    ok: Vec<(ContentId, IngestId)>,
    failed: Vec<(ContentId, IngestId, String)>,
    bytes: u64,
    uncached: bool,
}

/// What [`FixityPlan::execute`] found, to record with [`Archive::finish_fixity`].
#[derive(Debug, Clone)]
pub struct FixityOutcome {
    now: Timestamp,
    policy: Policy,
    /// Seal check: unchanged (content, holder) and changed (content, path).
    seal: Option<(Vec<(ContentId, IngestId)>, Vec<(ContentId, String)>)>,
    batches: Vec<Batch>,
    /// Journal chain check: the seq verified, or the damage found.
    journal: Option<std::result::Result<u64, String>>,
}

fn inode_key(p: &Path) -> Option<(u64, u64)> {
    let m = fs::metadata(p).ok()?;
    Some((m.dev(), m.ino()))
}

fn rehash_items(method: Method, tool_suffix: &'static str, list: &[&Item]) -> Batch {
    let mut b = Batch {
        method,
        tool_suffix,
        ok: Vec::new(),
        failed: Vec::new(),
        bytes: 0,
        uncached: true,
    };
    // Deduplicate reads by `(dev, ino)` so hard-linked duplicate paths inside an ingest are
    // hashed only once, while any distinct inode (e.g. a broken hard link or corrupt sibling)
    // is hashed independently.
    let mut inode_cache: BTreeMap<(u64, u64), std::result::Result<(ContentId, bool), String>> =
        BTreeMap::new();
    for it in list {
        let mut first_err: Option<String> = None;
        for sp in &it.paths {
            let key = inode_key(&sp.path);
            let res = if let Some(k) = key
                && let Some(cached) = inode_cache.get(&k)
            {
                cached.clone()
            } else {
                let computed = match hash_uncached(&sp.path) {
                    Ok(r) => {
                        b.bytes += r.digests.id.size;
                        Ok((r.digests.id, r.is_guaranteed()))
                    }
                    Err(e) => Err(e.to_string()),
                };
                if let Some(k) = key {
                    inode_cache.insert(k, computed.clone());
                }
                computed
            };
            match res {
                Ok((got, guaranteed)) if got == it.content => {
                    b.uncached &= guaranteed;
                }
                Ok((got, _)) => {
                    if first_err.is_none() {
                        first_err = Some(format!("{}: hashes to {got}", sp.path.display()));
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(format!("{}: {e}", sp.path.display()));
                    }
                }
            }
        }
        if let Some(err) = first_err {
            b.failed.push((it.content, it.holder, err));
        } else {
            b.ok.push((it.content, it.holder));
        }
    }
    b
}

impl FixityPlan {
    /// Number of contents the plan covers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Stats and re-hashes files. Touches no archive state: run it without the lock.
    #[must_use]
    pub fn execute(self) -> FixityOutcome {
        let Self {
            now,
            policy,
            opts: o,
            items,
            ingests,
            hashed,
            journal,
        } = self;
        let journal = journal.map(
            |(dir, cp)| match tapelib_journal::verify_upto(&dir, cp.seq) {
                Ok(h) if h == cp.hash => Ok(cp.seq),
                Ok(h) => Err(format!(
                    "entry {} hashes to {h}, the writer has {}",
                    cp.seq, cp.hash
                )),
                Err(e) => Err(e.to_string()),
            },
        );
        // Contents re-hashed in this run are not re-hashed or sampled again in it.
        let mut done: BTreeSet<ContentId> = BTreeSet::new();
        let mut batches = Vec::new();
        let mut seal = None;

        if o.seal_check {
            let baselines: Vec<Option<BTreeMap<String, Stat>>> = ingests
                .iter()
                .map(|i| {
                    fs::read(&i.baseline)
                        .ok()
                        .and_then(|b| serde_json::from_slice(&b).ok())
                })
                .collect();
            let snapshot_ok: Vec<bool> = ingests
                .iter()
                .map(|i| i.snapshot_dir.as_ref().is_none_or(|d| d.is_dir()))
                .collect();
            let (mut ok, mut suspect, mut suspects) = (Vec::new(), Vec::new(), Vec::new());
            for it in &items {
                let mut changed_path: Option<String> = None;
                for sp in &it.paths {
                    let now_stat = stat(&sp.path).ok();
                    let same = baselines[sp.ingest]
                        .as_ref()
                        .and_then(|b| b.get(&sp.rel))
                        .is_some_and(|b| now_stat.as_ref() == Some(b));
                    if !(same && snapshot_ok[sp.ingest]) {
                        changed_path = Some(sp.path.display().to_string());
                        break;
                    }
                }
                if let Some(bad_path) = changed_path {
                    suspect.push((it.content, bad_path));
                    suspects.push(it);
                } else {
                    ok.push((it.content, it.holder));
                }
            }
            // A changed stat says nothing about the bytes: re-hash those files now and let
            // the bytes decide (a failure recorded for the stat alone would also outvote the
            // re-hash that proves the copy good). The breach itself is reported.
            if !suspects.is_empty() {
                batches.push(rehash_items(Method::Full, " seal-check re-hash", &suspects));
                done.extend(suspects.iter().map(|i| i.content));
            }
            seal = Some((ok, suspect));
        }

        if o.full || o.everything {
            let mut due: Vec<(Option<Timestamp>, &Item)> = items
                .iter()
                .filter(|i| !done.contains(&i.content))
                .map(|i| (hashed.get(&i.content).copied(), i))
                .collect();
            due.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.content.cmp(&b.1.content)));
            let total: u64 = items.iter().map(|i| i.content.size).sum();
            // Pace: cover `total` within `full_period`, in runs every `interval`.
            let paced = if policy.full_period.as_secs() > 0 {
                let share = u128::from(total)
                    * u128::try_from(policy.interval.as_secs().max(1)).unwrap_or(1)
                    / u128::try_from(policy.full_period.as_secs()).unwrap_or(1);
                u64::try_from(share).unwrap_or(u64::MAX).max(1)
            } else {
                total
            };
            let (hard, paced) = if o.everything {
                (u64::MAX, u64::MAX)
            } else {
                (policy.budget_bytes, paced.min(policy.budget_bytes))
            };
            let mut pick = Vec::new();
            let mut sum = 0u64;
            for (t, it) in due {
                // Overdue contents (oldest first) are not held back by pacing, only by the
                // hard per-run budget; the rest get the paced share.
                let overdue = t.is_none_or(|t| now.duration_since(t) >= policy.full_period);
                if sum >= hard || (!overdue && sum >= paced) {
                    break;
                }
                pick.push(it);
                sum += it.content.size;
            }
            done.extend(pick.iter().map(|i| i.content));
            batches.push(rehash_items(Method::Full, "", &pick));
        }

        let rest: Vec<&Item> = items
            .iter()
            .filter(|i| !done.contains(&i.content))
            .collect();
        if o.sample && !rest.is_empty() {
            let n = (items.len() * policy.sample_per_mille as usize)
                .div_ceil(1000)
                .max(1);
            let mut seed = [0u8; 8];
            // Without entropy the sample is still taken, from the clock.
            if getrandom::fill(&mut seed).is_err() {
                seed = now.as_nanosecond().to_le_bytes()[..8]
                    .try_into()
                    .unwrap_or([7; 8]);
            }
            let mut x = u64::from_le_bytes(seed) | 1;
            let mut pick: Vec<&Item> = Vec::with_capacity(n);
            for _ in 0..n {
                // xorshift: uniform enough for picking a sample
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                pick.push(rest[usize::try_from(x % rest.len() as u64).unwrap_or(0)]);
            }
            pick.sort_by_key(|i| i.content);
            pick.dedup_by_key(|i| i.content);
            batches.push(rehash_items(Method::Sample, "", &pick));
        }
        FixityOutcome {
            now,
            policy,
            seal,
            batches,
            journal,
        }
    }
}

/// Read-only O(1) lookup for where a sealed content's original bytes live on disk, using a
/// read-pool `Catalog` and the archive root (no exclusive `Archive` lock required).
pub fn content_path_from_catalog(
    root: &Path,
    catalog: &tapelib_catalog::Catalog,
    c: ContentId,
) -> Result<Option<PathBuf>> {
    Ok(catalog.holder(c)?.map(|h| {
        root.join("originals")
            .join(&h.dir)
            .join("files")
            .join(std::ffi::OsStr::from_bytes(&h.path))
    }))
}

impl Archive {
    /// Where a sealed content's bytes are.
    pub fn content_path(&self, c: ContentId) -> Result<Option<PathBuf>> {
        content_path_from_catalog(&self.config().root, &self.catalog, c)
    }

    fn baseline_path(&self, dir: &str) -> PathBuf {
        self.fixity_dir()
            .join("baseline")
            .join(format!("{}.json", dir.replace('/', "_")))
    }

    /// Records the stat baseline of a sealed ingest directory (at seal). Rewritten only for
    /// the ingest a repair touched.
    pub(crate) fn write_baseline(&self, rel_dir: &str) -> Result<()> {
        let files = self.originals().join(rel_dir).join("files");
        if !files.is_dir() {
            // Older backups copied only files and omitted an empty `files/` directory on a
            // 100%-deduplicated or unreadable-only ingest. Only reconstruct `files/` if the
            // catalog confirms zero `Stored::Here` files belong in this ingest.
            let expected_here: i64 = self
                .catalog
                .connection()
                .query_row(
                    "SELECT COUNT(*) FROM occurrences o
                     JOIN ingests i ON i.id = o.ingest
                     WHERE i.dir = ?1 AND o.stored_in = o.ingest AND o.content IS NOT NULL",
                    [rel_dir],
                    |r| r.get(0),
                )
                .map_err(tapelib_catalog::Error::from)?;
            if expected_here == 0 {
                create_dir_all_durable(&files).map_err(io_at(&files))?;
            }
        }
        let mut out: BTreeMap<String, Stat> = BTreeMap::new();
        let mut stack = vec![files.clone()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).map_err(io_at(&d))?.flatten() {
                let p = e.path();
                if e.file_type().map_err(io_at(&p))?.is_dir() {
                    stack.push(p);
                } else {
                    let rel =
                        baseline_key(p.strip_prefix(&files).unwrap_or(&p).as_os_str().as_bytes());
                    out.insert(rel, stat(&p).map_err(io_at(&p))?);
                }
            }
        }
        let b = self.baseline_path(rel_dir);
        let parent = b.parent().unwrap_or(&b).to_owned();
        create_dir_all_durable(&parent).map_err(io_at(&parent))?;
        let name = b
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        write_durable(
            &parent,
            &name,
            &serde_json::to_vec(&out).map_err(tapelib_journal::Error::Payload)?,
        )
        .map_err(io_at(&b))
    }

    /// Updates ONLY the specified `rels` inside an ingest's stat baseline so repairing one file
    /// never re-baselines (and hides tampering on) unrelated files in the same ingest.
    ///
    /// If the existing baseline is missing, unreadable, or malformed, this starts from an **empty**
    /// map containing only the verified repaired entries — leaving every unrelated file untrusted
    /// (absent from the baseline) until a full-content verification succeeds.
    fn update_baseline_entries(&self, rel_dir: &str, rels: &[Vec<u8>]) -> Result<()> {
        let b = self.baseline_path(rel_dir);
        let mut map: BTreeMap<String, Stat> = fs::read(&b)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        let files_root = self.originals().join(rel_dir).join("files");
        for rel in rels {
            let p = files_root.join(std::ffi::OsStr::from_bytes(rel));
            map.insert(baseline_key(rel), stat(&p).map_err(io_at(&p))?);
        }
        let parent = b.parent().unwrap_or(&b).to_owned();
        create_dir_all_durable(&parent).map_err(io_at(&parent))?;
        let name = b
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        write_durable(
            &parent,
            &name,
            &serde_json::to_vec(&map).map_err(tapelib_journal::Error::Payload)?,
        )
        .map_err(io_at(&b))
    }

    /// Finishes what a crash between the seal event and its follow-up skipped (or a file-copy
    /// restore that had no stat baselines yet): verifies stored files uncached, enforces read-only
    /// (`0444`) modes, and writes the stat baseline. Returns `Ok(true)` if a baseline was written
    /// (caller exports the hash list once at the end of recovery).
    pub(crate) fn finish_sealed(&mut self, rel_dir: &str) -> Result<bool> {
        if self.baseline_path(rel_dir).exists() {
            return Ok(false);
        }
        let ids: Vec<ContentId> = self
            .catalog
            .sealed_contents()?
            .into_iter()
            .filter(|(_, h)| h.dir == rel_dir)
            .map(|(c, _)| c)
            .collect();
        let (ok, failed, _, uncached) = self.rehash(&ids)?;
        let good = failed.is_empty();
        if !ids.is_empty() {
            self.record_verification(&Verification {
                location: self.cfg.location.id.clone(),
                method: Method::Full,
                ok,
                failed: failed.iter().map(|f| f.0).collect(),
                tool: format!("tapelib-store {} recovery", env!("CARGO_PKG_VERSION")),
                uncached,
                copy_id: None,
                generation: None,
            })?;
        }
        if good {
            let files_dir = self.originals().join(rel_dir).join("files");
            if files_dir.is_dir() {
                crate::seal::make_read_only(&files_dir).map_err(io_at(&files_dir))?;
            }
            self.write_baseline(rel_dir)?;
            self.recovery_notes
                .push(format!("{rel_dir}: finished an interrupted seal follow-up"));
            Ok(true)
        } else {
            self.recovery_notes.push(format!(
                "{rel_dir}: files differ after an interrupted seal follow-up: {failed:?}"
            ));
            Ok(false)
        }
    }

    fn snapshot_of(&self, ingest: &str) -> Result<Option<String>> {
        Ok(self
            .catalog
            .connection()
            .query_row(
                "SELECT snapshot FROM ingests WHERE id = ?1",
                [ingest],
                |r| r.get::<_, Option<String>>(0),
            )
            .map_err(tapelib_catalog::Error::from)?)
    }

    fn rehash(
        &self,
        list: &[ContentId],
    ) -> Result<(Vec<ContentId>, Vec<(ContentId, String)>, u64, bool)> {
        let (mut ok, mut failed, mut bytes, mut uncached) = (Vec::new(), Vec::new(), 0u64, true);
        let mut inode_cache: BTreeMap<(u64, u64), std::result::Result<(ContentId, bool), String>> =
            BTreeMap::new();
        for c in list {
            let mut holders = self.catalog.stored_paths_of(*c)?;
            if holders.is_empty()
                && let Some(h) = self.catalog.holder(*c)?
            {
                holders.push(h);
            }
            if holders.is_empty() {
                continue;
            }
            let mut first_err: Option<String> = None;
            for h in holders {
                let p = self
                    .originals()
                    .join(&h.dir)
                    .join("files")
                    .join(std::ffi::OsStr::from_bytes(&h.path));
                let key = inode_key(&p);
                let res = if let Some(k) = key
                    && let Some(cached) = inode_cache.get(&k)
                {
                    cached.clone()
                } else {
                    let computed = match hash_uncached(&p) {
                        Ok(r) => {
                            bytes += r.digests.id.size;
                            Ok((r.digests.id, r.is_guaranteed()))
                        }
                        Err(e) => Err(e.to_string()),
                    };
                    if let Some(k) = key {
                        inode_cache.insert(k, computed.clone());
                    }
                    computed
                };
                match res {
                    Ok((got, guaranteed)) if got == *c => {
                        uncached &= guaranteed;
                    }
                    Ok((got, _)) => {
                        if first_err.is_none() {
                            first_err = Some(format!("{}: hashes to {got}", p.display()));
                        }
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(format!("{}: {e}", p.display()));
                        }
                    }
                }
            }
            if let Some(err) = first_err {
                failed.push((*c, err));
            } else {
                ok.push(*c);
            }
        }
        Ok((ok, failed, bytes, uncached))
    }

    /// One fixity run, start to finish, holding `&mut self` throughout (CLI, tests). A server
    /// should use [`Archive::plan_fixity`], [`FixityPlan::execute`] without the archive lock,
    /// and [`Archive::finish_fixity`], so files are hashed while ingests and readers go on.
    pub fn fixity(&mut self, policy: &Policy, o: &RunOptions) -> Result<RunReport> {
        let plan = self.plan_fixity(policy, o)?;
        let outcome = plan.execute();
        self.finish_fixity(outcome)
    }

    /// What a fixity run will check, from the catalog (fast; needs the archive).
    pub fn plan_fixity(&self, policy: &Policy, o: &RunOptions) -> Result<FixityPlan> {
        let mut ingest_index: BTreeMap<String, usize> = BTreeMap::new();
        let mut ingests = Vec::new();
        let mut by_content: BTreeMap<ContentId, Item> = BTreeMap::new();

        let mut stored_rows = self.catalog.sealed_stored_paths()?;
        if stored_rows.is_empty() {
            stored_rows = self.catalog.sealed_contents()?;
        }
        let primary_holders: BTreeMap<ContentId, IngestId> = self
            .catalog
            .sealed_contents()?
            .into_iter()
            .map(|(c, h)| (c, h.ingest))
            .collect();

        for (c, h) in stored_rows {
            let idx = if let Some(i) = ingest_index.get(&h.dir) {
                *i
            } else {
                let snapshot_dir = self.snapshot_of(&h.ingest.to_string())?.map(|snap| {
                    self.originals()
                        .join(".zfs/snapshot")
                        .join(snap.rsplit('@').next().unwrap_or(""))
                });
                ingests.push(IngestCheck {
                    baseline: self.baseline_path(&h.dir),
                    snapshot_dir,
                });
                ingest_index.insert(h.dir.clone(), ingests.len() - 1);
                ingests.len() - 1
            };
            let full_path = self
                .originals()
                .join(&h.dir)
                .join("files")
                .join(std::ffi::OsStr::from_bytes(&h.path));
            let sp = StoredPath {
                path: full_path,
                rel: baseline_key(&h.path),
                ingest: idx,
            };
            by_content
                .entry(c)
                .or_insert_with(|| Item {
                    content: c,
                    holder: primary_holders.get(&c).copied().unwrap_or(h.ingest),
                    paths: Vec::new(),
                })
                .paths
                .push(sp);
        }
        let items: Vec<Item> = by_content.into_values().collect();
        Ok(FixityPlan {
            now: self.now(),
            policy: *policy,
            opts: o.clone(),
            items,
            ingests,
            hashed: self.last_rehash(&self.cfg.location.id)?,
            journal: if o.seal_check {
                self.journal
                    .checkpoint()
                    .map(|cp| (self.journal.dir().to_owned(), cp))
            } else {
                None
            },
        })
    }

    /// Records what [`FixityPlan::execute`] found: one `fixity.sweep`, one `verification` per
    /// re-hash batch, the run report and a fresh hash list.
    pub fn finish_fixity(&mut self, out: FixityOutcome) -> Result<RunReport> {
        self.ensure_writable()?;
        let loc = self.cfg.location.id.clone();
        let tool = format!("tapelib-store {}", env!("CARGO_PKG_VERSION"));
        let mut report = RunReport {
            at: out.now.to_string(),
            ..RunReport::default()
        };
        let hashed_before = self.last_rehash(&loc)?;
        // Never allow a stat-only seal check to renew any content whose latest verification failed
        // (`ok = 0`): silent bit-rot leaves stat unchanged, so only a full cryptographic re-hash
        // may clear a failure.
        let failed_before: BTreeSet<ContentId> = self
            .catalog
            .last_verified(&loc)?
            .into_iter()
            .filter_map(|(c, _, ok)| (!ok).then_some(c))
            .collect();
        if let Some((ok, suspect)) = out.seal {
            report.seal_checked = ok.len() + suspect.len();
            // Contents sealed, re-ingested or reclaimed while the files were read are not
            // renewed: only a content whose holder is still the one that was checked, whose latest
            // verification did not fail, AND whose cryptographic hash is still within `full_period`
            // (D5: a stat-only seal check never extends cryptographic freshness past `full_period`).
            let checked: BTreeSet<(ContentId, IngestId)> = ok.into_iter().collect();
            let current = self.catalog.sealed_contents()?;
            let mut renewed = BTreeSet::new();
            let mut excluded = Vec::new();
            for (c, h) in &current {
                let hash_fresh = hashed_before
                    .get(c)
                    .is_some_and(|t| out.now.duration_since(*t) < out.policy.full_period);
                if checked.contains(&(*c, h.ingest)) && hash_fresh && !failed_before.contains(c) {
                    renewed.insert(*c);
                } else {
                    excluded.push(*c);
                }
            }
            if !renewed.is_empty() {
                self.record(
                    kind::SWEEP,
                    &Sweep {
                        location: loc.clone(),
                        covered: renewed.len() as u64,
                        digest: sweep_digest(&renewed),
                        excluded,
                        tool: format!("{tool} seal-check"),
                    },
                )?;
            }
            self.seal_changed = suspect.len();
            report.seal_changed = suspect;
        }
        match out.journal {
            Some(Ok(seq)) => {
                self.journal_damage = None;
                report.journal_verified = Some(seq);
            }
            Some(Err(why)) => {
                self.journal_damage = Some(why.clone());
                report.journal_damage = Some(why);
            }
            None => {}
        }
        let current_holders: BTreeMap<ContentId, IngestId> = self
            .catalog
            .sealed_contents()?
            .into_iter()
            .map(|(c, h)| (c, h.ingest))
            .collect();
        for b in out.batches {
            // Discard stale outcomes whose holder was replaced between `plan_fixity` and
            // `finish_fixity` so an old failing holder can never overwrite a newly re-ingested copy.
            let ok: Vec<ContentId> =
                b.ok.into_iter()
                    .filter(|(c, h)| current_holders.get(c) == Some(h))
                    .map(|(c, _)| c)
                    .collect();
            let failed: Vec<(ContentId, String)> = b
                .failed
                .into_iter()
                .filter(|(c, h, _)| current_holders.get(c) == Some(h))
                .map(|(c, _, e)| (c, e))
                .collect();
            report.rehashed += ok.len() + failed.len();
            report.bytes += b.bytes;
            report.failed.extend(failed.iter().cloned());
            if !ok.is_empty() || !failed.is_empty() {
                self.record_verification(&Verification {
                    location: loc.clone(),
                    method: b.method,
                    ok,
                    failed: failed.iter().map(|f| f.0).collect(),
                    tool: format!("{tool}{}", b.tool_suffix),
                    uncached: b.uncached,
                    copy_id: None,
                    generation: None,
                })?;
            }
        }
        let hashed = self.last_rehash(&loc)?;
        report.overdue = self
            .catalog
            .sealed_contents()?
            .iter()
            .filter(|(c, _)| {
                hashed
                    .get(c)
                    .is_none_or(|t| out.now.duration_since(*t) >= out.policy.full_period)
            })
            .count();

        let runs = self.fixity_dir().join("runs");
        create_dir_all_durable(&runs).map_err(io_at(&runs))?;
        let name = format!("{}.json", out.now.strftime("%Y%m%dT%H%M%S%.3fZ"));
        write_durable(
            &runs,
            &name,
            &serde_json::to_vec_pretty(&report).map_err(tapelib_journal::Error::Payload)?,
        )
        .map_err(io_at(&runs))?;
        self.export_hash_list()?;
        Ok(report)
    }
    fn last_rehash(&self, loc: &str) -> Result<BTreeMap<ContentId, Timestamp>> {
        let mut st = self
            .catalog
            .connection()
            .prepare("SELECT content, MAX(at) FROM verifications WHERE location = ?1 AND ok = 1 AND method IN ('\"full\"', '\"sample\"', '\"read-back\"', '\"drill\"') GROUP BY content")
            .map_err(tapelib_catalog::Error::from)?;
        let rows = st
            .query_map([loc], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(tapelib_catalog::Error::from)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (c, at) = row.map_err(tapelib_catalog::Error::from)?;
            if let (Ok(c), Ok(at)) = (c.parse(), at.parse()) {
                out.insert(c, at);
            }
        }
        Ok(out)
    }

    /// `b3sum -c` list of every stored sealed path, relative to the archive root.
    /// Byte-preserving: valid UTF-8 paths without `\`, `\n`, `\r` are emitted verbatim for
    /// standard `b3sum -c`; paths with control/escape characters or non-UTF-8 bytes use the
    /// leading-`\` escaped format (`\\`, `\n`, `\r`, `\xHH`) decoded losslessly by `drill`.
    pub fn hash_list(&self) -> Result<String> {
        let lost = self.catalog.declared_losses()?;
        let mut rows = self.catalog.sealed_stored_paths()?;
        if rows.is_empty() {
            rows = self.catalog.sealed_contents()?;
        }
        rows.retain(|(c, _)| !lost.contains(c));
        Ok(format_hash_list(&rows))
    }

    /// Writes `fixity/hashlist.b3` (replicated with the archive; `b3sum -c` from the root).
    pub fn export_hash_list(&self) -> Result<PathBuf> {
        let declared_lost = self.catalog.declared_losses()?;
        let mut rows = self.catalog.sealed_stored_paths()?;
        if rows.is_empty() {
            rows = self.catalog.sealed_contents()?;
        }
        rows.retain(|(c, _)| !declared_lost.contains(c));
        let list = format_hash_list(&rows);
        let ids = format_hash_ids(&rows);
        let dir = self.fixity_dir();
        write_durable(&dir, "hashlist.b3", list.as_bytes()).map_err(io_at(&dir))?;
        write_durable(&dir, "hashlist.ids", ids.as_bytes()).map_err(io_at(&dir))?;
        if let Some(key) = self.signing_key() {
            let comment = format!(
                "journal-seq {} location {}",
                self.journal_seq(),
                self.cfg.location.id
            );
            crate::sign::sign_file(key, &dir.join("hashlist.b3"), &comment)?;
            crate::sign::sign_file(key, &dir.join("hashlist.ids"), &comment)?;
            let public = crate::sign::public_of(key)?;
            write_durable(&dir, "hashlist.pub", public.as_bytes()).map_err(io_at(&dir))?;
        }
        Ok(dir.join("hashlist.b3"))
    }

    /// Physical audit of historical (superseded-ingest) stored occurrences across all sealed
    /// ingests. Active holder copies are covered by [`Archive::fixity`]; this catches damage left
    /// behind in older ingests that would otherwise cause `tape replicate` to skip them, and
    /// directs operators to [`Archive::repair`] (which repairs both active and historical paths).
    pub fn audit_historical_copies(&self) -> Result<Vec<(ContentId, String)>> {
        let mut active_paths: BTreeSet<PathBuf> = BTreeSet::new();
        for (_, h) in self.catalog.sealed_stored_paths()? {
            active_paths.insert(
                self.originals()
                    .join(&h.dir)
                    .join("files")
                    .join(std::ffi::OsStr::from_bytes(&h.path)),
            );
        }
        let mut failed = Vec::new();
        for (c, h) in self.catalog.all_sealed_stored_paths()? {
            let path = self
                .originals()
                .join(&h.dir)
                .join("files")
                .join(std::ffi::OsStr::from_bytes(&h.path));
            if active_paths.contains(&path) {
                continue;
            }
            match hash_uncached(&path) {
                Ok(r) if r.digests.id == c => {}
                Ok(r) => failed.push((
                    c,
                    format!(
                        "historical copy {}: hashes to {} (run `tape repair`)",
                        path.display(),
                        r.digests.id
                    ),
                )),
                Err(e) => failed.push((
                    c,
                    format!(
                        "historical copy {}: {e} (run `tape repair`)",
                        path.display()
                    ),
                )),
            }
        }
        Ok(failed)
    }

    /// Replaces every stored sealed path of `c` (including hard-linked duplicate paths within
    /// an ingest) with a verified copy from `good`, updates ONLY the repaired files' stat
    /// baseline entries, and journals the verification.
    pub fn repair(&mut self, c: ContentId, good: &Path) -> Result<PathBuf> {
        use std::os::unix::fs::PermissionsExt;

        self.ensure_writable()?;
        let r = hash_uncached(good).map_err(io_at(good))?;
        if r.digests.id != c {
            return Err(Error::Mismatch {
                expected: c,
                got: r.digests.id,
            });
        }
        let mut holders = self.catalog.all_sealed_stored_paths_of(c)?;
        if holders.is_empty()
            && let Some(h) = self.catalog.holder(c)?
        {
            holders.push(h);
        }
        if holders.is_empty() {
            return Err(Error::BadPath(format!("{c} is not sealed here")));
        }

        let mut first_target: Option<PathBuf> = None;
        let mut first_in_ingest: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut repaired_by_dir: BTreeMap<String, Vec<Vec<u8>>> = BTreeMap::new();
        let mut repaired_paths: Vec<PathBuf> = Vec::new();

        for h in &holders {
            let target = self
                .originals()
                .join(&h.dir)
                .join("files")
                .join(std::ffi::OsStr::from_bytes(&h.path));
            let dir = target.parent().unwrap_or(&target).to_owned();
            create_dir_all_durable(&dir).map_err(io_at(&dir))?;
            let mtime = fs::metadata(&target).ok().and_then(|m| m.modified().ok());
            let part = dir.join(format!(".{c}.repair"));
            let _ = fs::remove_file(&part);

            // Preserve hard-link sharing among identical files within the same ingest when
            // possible, falling back to a full durable copy if hard links are unsupported.
            let linked = first_in_ingest
                .get(&h.dir)
                .is_some_and(|src| fs::hard_link(src, &part).is_ok());
            if !linked {
                fs::copy(good, &part).map_err(io_at(&part))?;
                if let Some(t) = mtime {
                    let _ = fs::File::options()
                        .write(true)
                        .open(&part)
                        .and_then(|f| f.set_modified(t));
                }
                let mut perms = fs::metadata(&part).map_err(io_at(&part))?.permissions();
                perms.set_mode(0o444);
                let _ = fs::set_permissions(&part, perms);
                fs::File::open(&part)
                    .and_then(|f| f.sync_all())
                    .map_err(io_at(&part))?;
            }
            fs::rename(&part, &target).map_err(io_at(&target))?;
            tapelib_io::durable::fsync_dir(&dir).map_err(io_at(&dir))?;

            first_in_ingest
                .entry(h.dir.clone())
                .or_insert_with(|| target.clone());
            if first_target.is_none() {
                first_target = Some(target.clone());
            }
            repaired_by_dir
                .entry(h.dir.clone())
                .or_default()
                .push(h.path.clone());
            repaired_paths.push(target);
        }

        // Re-hash every repaired path (deduplicating identical inodes) before journaling.
        let mut ok = true;
        let mut uncached = true;
        let mut last_got = c;
        let mut checked_inodes: BTreeSet<(u64, u64)> = BTreeSet::new();
        for target in &repaired_paths {
            let key = inode_key(target);
            if let Some(k) = key
                && !checked_inodes.insert(k)
            {
                continue;
            }
            let back = hash_uncached(target).map_err(io_at(target))?;
            uncached &= back.is_guaranteed();
            if back.digests.id != c {
                ok = false;
                last_got = back.digests.id;
            }
        }
        self.record_verification(&Verification {
            location: self.cfg.location.id.clone(),
            method: Method::Full,
            ok: if ok { vec![c] } else { vec![] },
            failed: if ok { vec![] } else { vec![c] },
            tool: format!("tapelib-store {} repair", env!("CARGO_PKG_VERSION")),
            uncached,
            copy_id: None,
            generation: None,
        })?;
        if ok {
            // Surgically update ONLY the verified repaired path(s) in each ingest's stat
            // baseline so unrelated files in the same ingest are never re-baselined.
            for (rel_dir, rels) in &repaired_by_dir {
                self.update_baseline_entries(rel_dir, rels)?;
            }
            Ok(first_target.unwrap_or_default())
        } else {
            Err(Error::Mismatch {
                expected: c,
                got: last_got,
            })
        }
    }
}

/// Losslessly escapes arbitrary Unix path bytes for `hashlist.b3` / `hashlist.ids`.
///
/// Valid UTF-8 paths without `\`, `\n`, or `\r` are returned verbatim (`needs_escape = false`)
/// so standard `b3sum -c` checks them directly. Paths containing escape characters or non-UTF-8
/// bytes escape `\\`, `\n`, `\r`, and invalid bytes as `\xHH` (`needs_escape = true`), decoded
/// losslessly by `tapelib_store::drill`.
#[must_use]
pub fn escape_b3sum_path(raw: &[u8]) -> (bool, String) {
    use std::fmt::Write as _;
    if let Ok(s) = std::str::from_utf8(raw)
        && !s.contains(['\\', '\n', '\r'])
    {
        return (false, s.to_owned());
    }
    let mut out = String::with_capacity(raw.len() + 8);
    let mut rest = raw;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                for ch in valid.chars() {
                    match ch {
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        other => out.push(other),
                    }
                }
                break;
            }
            Err(e) => {
                let valid = std::str::from_utf8(&rest[..e.valid_up_to()]).unwrap_or("");
                for ch in valid.chars() {
                    match ch {
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        other => out.push(other),
                    }
                }
                let bad_len = e.error_len().unwrap_or(rest.len() - e.valid_up_to());
                for &b in &rest[e.valid_up_to()..e.valid_up_to() + bad_len] {
                    let _ = write!(out, "\\x{b:02x}");
                }
                rest = &rest[e.valid_up_to() + bad_len..];
            }
        }
    }
    (true, out)
}

/// Formats a byte-preserving `b3sum -c` hash list for every stored path in `rows` (shared by
/// `Archive::hash_list`, `Archive::export_hash_list`, and `tape hashlist`).
#[must_use]
pub fn format_hash_list(rows: &[(ContentId, tapelib_catalog::Holder)]) -> String {
    use std::fmt::Write as _;
    let mut sorted: Vec<(Vec<u8>, ContentId)> = rows
        .iter()
        .map(|(c, h)| {
            let mut full = format!("originals/{}/files/", h.dir).into_bytes();
            full.extend_from_slice(&h.path);
            (full, *c)
        })
        .collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::new();
    for (raw_path, cid) in sorted {
        let hex = blake3::Hash::from_bytes(cid.blake3).to_hex();
        let (escaped, p) = escape_b3sum_path(&raw_path);
        if escaped {
            let _ = writeln!(out, "\\{hex}  {p}");
        } else {
            let _ = writeln!(out, "{hex}  {p}");
        }
    }
    out
}

/// Formats a byte-preserving `hashlist.ids` matching `format_hash_list` order.
#[must_use]
pub fn format_hash_ids(rows: &[(ContentId, tapelib_catalog::Holder)]) -> String {
    use std::fmt::Write as _;
    let mut sorted: Vec<(Vec<u8>, ContentId)> = rows
        .iter()
        .map(|(c, h)| {
            let mut full = format!("originals/{}/files/", h.dir).into_bytes();
            full.extend_from_slice(&h.path);
            (full, *c)
        })
        .collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::new();
    for (raw_path, cid) in sorted {
        let (_, p) = escape_b3sum_path(&raw_path);
        let _ = writeln!(out, "{cid}  {p}");
    }
    out
}
