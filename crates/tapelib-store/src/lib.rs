//! The archive (spec §2, §4, §6): one directory tree holding the journal, staging, sealed
//! originals and fixity records, plus the catalog projection.
//!
//! ```text
//! <root>/journal/              append-only, hash-chained (truth)
//! <root>/catalog/catalog.db    projection (rebuildable)
//! <root>/staging/objects/      content-addressed: <content-id>[.part]
//! <root>/staging/ingests/<id>/ offer.json, evidence.json (resume state)
//! <root>/originals/ingests/<YYYYMMDD-HHMMSS>_<id>/{files/…, manifest.jsonl, ascmhl/, report.*, SEALED}
//! <root>/fixity/               later MHL generations, hash lists, drill reports
//! ```
//!
//! Every state change is: journal entry (fsynced) → catalog transaction (S2.1). The open
//! ingests are held as `tapelib_core::ingest` typestates, so the order of checks is enforced by
//! the compiler, and rebuilt from the journal on open (S2.3).

pub mod analysis;
pub mod custody;
pub mod derived;
pub mod drill;
mod failpoint;
pub mod fixity;
pub mod generations;
pub mod library;
pub mod luts;
pub mod metrics;
pub mod projects;
pub mod replicate;
pub mod selects;
pub mod sign;
pub mod views;

pub use tapelib_core::event::ClockPeriod;
mod target;

mod seal;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use tapelib_catalog::Catalog;
use tapelib_core::event::{self, CopyState, kind};
use tapelib_core::id::{ContentId, CopyId, IngestId};
use tapelib_core::ingest::{
    self as core_ingest, CarrierFacts, Evidence, Ingest, Manifest, ManifestFile, Stored,
    WalkAccounting,
};
use tapelib_core::protection::{Level, Location, Policy};
use tapelib_io::durable::{create_dir_all_durable, fsync_dir, write_durable};
use tapelib_io::{hash_reader, hash_uncached};
use tapelib_journal::Journal;
use tapelib_ports::{Clock, Immutability};

pub use failpoint::{ALL as FAILPOINTS, Failpoints, failpoint};
pub use seal::{AdoptReport, AdoptedIngest, ingest_dir_name};
pub use tapelib_core::wire::{Offered, Report, Sealed, SourceEvidence};
pub use tapelib_journal::repair_out_of_order as repair_journal_out_of_order;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O at {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Journal(#[from] tapelib_journal::Error),
    #[error(transparent)]
    Catalog(#[from] tapelib_catalog::Error),
    #[error(transparent)]
    Mhl(#[from] tapelib_mhl::Error),
    #[error("ingest {0} is not open")]
    UnknownIngest(IngestId),
    #[error("ingest {id} is {state}, expected {expected}")]
    WrongState {
        id: IngestId,
        state: &'static str,
        expected: &'static str,
    },
    #[error(transparent)]
    Failed(#[from] core_ingest::Failure),
    #[error("upload of {content} at offset {offset}, but {have} bytes are already staged")]
    Offset {
        content: ContentId,
        offset: u64,
        have: u64,
    },
    #[error("upload of {expected} produced {got}: discarded")]
    Mismatch { expected: ContentId, got: ContentId },
    #[error("invalid path {0:?}")]
    BadPath(String),
    #[error("{0}: other ingests in this store refer to its contents; reclaim them first")]
    StillReferenced(IngestId),
    #[error("the archive is read-only: {0}")]
    ReadOnly(String),
    #[error(
        "refusing to reclaim {location}: {content} would drop to {level:?} (below SafeToFormat)"
    )]
    UnsafeReclaim {
        location: String,
        content: ContentId,
        level: Level,
    },
    #[error(
        "refusing verification for retired physical copy at {location} ({content}{}): re-acquire with a fresh copy ID and uncached verification",
        copy_id.map_or_else(String::new, |id| format!(", copy {id}"))
    )]
    CopyRetired {
        location: String,
        content: ContentId,
        copy_id: Option<CopyId>,
    },
    #[error(
        "refusing stale verification for {location} ({content}): generation {incoming_generation} is older than recorded generation {current_generation}"
    )]
    StaleVerification {
        location: String,
        content: ContentId,
        incoming_generation: String,
        current_generation: String,
    },
    #[error("another process holds the archive lock at {0}")]
    Locked(PathBuf),
    #[error("failpoint {0} triggered")]
    Injected(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn io_at(path: &Path) -> impl FnOnce(io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_owned(),
        source,
    }
}

/// Last configured runtime protection policy persisted alongside `catalog/catalog.db`
/// so offline CLI commands (`tape whereis`, `tape import release`) evaluate the archive using
/// the same authoritative policy and local location identity as `tapelib-server`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RuntimePolicy {
    pub location_id: String,
    pub numcopies: usize,
}

impl RuntimePolicy {
    #[must_use]
    pub fn policy(&self) -> Policy {
        Policy {
            numcopies: self.numcopies,
        }
    }
}

/// Reads `<root>/catalog/runtime_policy.json` if present.
pub fn load_runtime_policy(root: &Path) -> Result<Option<RuntimePolicy>> {
    let p = root.join("catalog/runtime_policy.json");
    match fs::read(&p) {
        Ok(bytes) => {
            let rp: RuntimePolicy = serde_json::from_slice(&bytes)
                .map_err(|e| Error::BadPath(format!("bad {}: {e}", p.display())))?;
            Ok(Some(rp))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_at(&p)(e)),
    }
}

fn save_runtime_policy(root: &Path, cfg: &Config) -> Result<()> {
    let dir = root.join("catalog");
    let rp = RuntimePolicy {
        location_id: cfg.location.id.clone(),
        numcopies: cfg.policy.numcopies,
    };
    let bytes = serde_json::to_vec_pretty(&rp)
        .map_err(|e| Error::BadPath(format!("serialize runtime policy: {e}")))?;
    write_durable(&dir, "runtime_policy.json", &bytes).map_err(io_at(&dir))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PayloadHashCacheKey {
    path: PathBuf,
    dev: u64,
    ino: u64,
    len: u64,
    mtime_s: i64,
    mtime_ns: i64,
    ctime_s: i64,
    ctime_ns: i64,
    mode: u32,
    expected: ContentId,
}

fn payload_hash_cache()
-> &'static std::sync::Mutex<std::collections::HashMap<PayloadHashCacheKey, bool>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PayloadHashCacheKey, bool>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn path_intact_on_disk(
    root: &Path,
    dir_baselines: &mut BTreeMap<String, Option<BTreeMap<String, fixity::Stat>>>,
    dir: &str,
    raw_path: &[u8],
    full_path: &Path,
    expected: ContentId,
) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let Ok(meta) = fs::metadata(full_path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != expected.size {
        return false;
    }
    let baseline = dir_baselines.entry(dir.to_owned()).or_insert_with(|| {
        let bp = root
            .join("fixity/baseline")
            .join(format!("{}.json", dir.replace('/', "_")));
        fs::read(&bp)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    });
    let key = fixity::baseline_key(raw_path);
    let baseline_ok = baseline.as_ref().map(|b| {
        b.get(&key)
            .is_some_and(|exp| fixity::stat(full_path).ok().as_ref() == Some(exp))
    });
    let writable = meta.permissions().mode() & 0o222 != 0;
    // Fast path: untouched read-only file matching its seal baseline (inode, size, mtime).
    // Suspect or unverified-baseline path: baseline missing/changed or file became writable ->
    // verify uncached BLAKE3 (memoized by full stat+ctime+inode tuple so repeated level queries
    // against a damaged or unbaselined large clip do not re-read hundreds of MB on every call).
    if baseline_ok != Some(true) || writable {
        let cache_key = PayloadHashCacheKey {
            path: full_path.to_path_buf(),
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime_s: meta.mtime(),
            mtime_ns: meta.mtime_nsec(),
            ctime_s: meta.ctime(),
            ctime_ns: meta.ctime_nsec(),
            mode: meta.mode(),
            expected,
        };
        if let Ok(guard) = payload_hash_cache().lock()
            && let Some(&cached) = guard.get(&cache_key)
        {
            return cached;
        }
        let ok = hash_uncached(full_path).is_ok_and(|r| r.digests.id == expected);
        // Always cache negative (damaged) outcomes (fail-safe; repair replaces the inode).
        // Cache positive outcomes only for read-only files whose ctime is at least 1s old so
        // rapid same-tick in-place mutations in tests cannot hit a stale positive entry.
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
        let cache_positive = !writable && now_s.saturating_sub(meta.ctime()) >= 1;
        if (!ok || cache_positive)
            && let Ok(mut guard) = payload_hash_cache().lock()
        {
            if guard.len() >= 4096 {
                guard.clear();
            }
            guard.insert(cache_key, ok);
        }
        return ok;
    }
    true
}

/// Checks whether EVERY active stored path of `c` in its current holder ingest exists on disk
/// under `root/originals`, inside a `SEALED` directory, with byte size == `c.size` (re-hashing
/// any file whose stat drifted from its seal baseline or became writable).
pub fn local_payload_present(
    catalog: &Catalog,
    root: &Path,
    missing_sealed: &BTreeSet<IngestId>,
    c: ContentId,
) -> Result<bool> {
    let paths = catalog.stored_paths_of(c)?;
    if paths.is_empty() {
        return Ok(false);
    }
    let originals = root.join("originals");
    let mut dir_ok: BTreeMap<&str, bool> = BTreeMap::new();
    let mut dir_baselines: BTreeMap<String, Option<BTreeMap<String, fixity::Stat>>> =
        BTreeMap::new();
    for h in &paths {
        if missing_sealed.contains(&h.ingest) {
            return Ok(false);
        }
        let sealed = *dir_ok
            .entry(h.dir.as_str())
            .or_insert_with(|| originals.join(&h.dir).join("SEALED").is_file());
        if !sealed {
            return Ok(false);
        }
        let p = originals
            .join(&h.dir)
            .join("files")
            .join(std::ffi::OsStr::from_bytes(&h.path));
        if !path_intact_on_disk(root, &mut dir_baselines, &h.dir, &h.path, &p, c) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Reconciles catalog verification facts against actual physical availability of every stored
/// original (including duplicate siblings, `SEALED` marker, expected byte size, and baseline
/// stat verification with on-the-fly re-hash for modified/writable files) under `root/originals`.
/// Any content missing or damaged on disk has `local_location_id` suppressed (`ok = false`),
/// ensuring `Archive`, `ReadPool` media routes, and offline CLI commands make identical decisions.
pub fn effective_facts_for_root(
    catalog: &Catalog,
    root: &Path,
    local_location_id: &str,
    missing_sealed: &BTreeSet<IngestId>,
    contents: Option<&[ContentId]>,
) -> Result<tapelib_core::protection::Facts> {
    let mut facts = catalog.facts(contents)?;
    let suppress = |facts: &mut tapelib_core::protection::Facts, c: ContentId| {
        facts.record(&tapelib_core::protection::Verification {
            location: local_location_id.to_owned(),
            content: c,
            at: jiff::Timestamp::MAX,
            ok: false,
        });
    };
    if let Some(cs) = contents {
        for &c in cs {
            if !local_payload_present(catalog, root, missing_sealed, c)? {
                suppress(&mut facts, c);
            }
        }
    } else {
        let originals = root.join("originals");
        let mut dir_ok_cache: BTreeMap<String, bool> = BTreeMap::new();
        let mut dir_baselines: BTreeMap<String, Option<BTreeMap<String, fixity::Stat>>> =
            BTreeMap::new();
        let mut seen_present: BTreeMap<ContentId, bool> = BTreeMap::new();
        for (c, h) in catalog.sealed_stored_paths()? {
            let entry = seen_present.entry(c).or_insert(true);
            if !*entry {
                continue;
            }
            if missing_sealed.contains(&h.ingest) {
                *entry = false;
                continue;
            }
            let sealed = *dir_ok_cache
                .entry(h.dir.clone())
                .or_insert_with(|| originals.join(&h.dir).join("SEALED").is_file());
            if !sealed {
                *entry = false;
                continue;
            }
            let p = originals
                .join(&h.dir)
                .join("files")
                .join(std::ffi::OsStr::from_bytes(&h.path));
            if !path_intact_on_disk(root, &mut dir_baselines, &h.dir, &h.path, &p, c) {
                *entry = false;
            }
        }
        for (c, _) in catalog.sealed_contents()? {
            if !seen_present.get(&c).copied().unwrap_or(false) {
                suppress(&mut facts, c);
            }
        }
    }
    Ok(facts)
}

/// Acquires the exclusive archive writer lock at `<root>/lock` before running out-of-order
/// journal repair so repair can NEVER execute concurrently with a live `tapelib-server` or CLI
/// writer (delegates to [`custody::ArchiveWriter::repair_journal`]).
pub fn repair_archive_journal(root: &Path) -> Result<u64> {
    custody::ArchiveWriter::acquire(root)?.repair_journal()
}

/// The archive's own settings.
#[derive(Debug, Clone)]
pub struct Config {
    pub root: PathBuf,
    /// This store as a location (counts toward protection levels).
    pub location: Location,
    /// `local`, `smb`, `travel`, …
    pub store_kind: String,
    /// Journal actor (`tapelib-server@nas`).
    pub actor: String,
    pub policy: Policy,
}

enum Open {
    Detected(Ingest<core_ingest::Detected>),
    Scanned(Ingest<core_ingest::Scanned>),
    Staged(Ingest<core_ingest::Staged>),
    Verified(Ingest<core_ingest::Verified>),
}

impl Open {
    fn name(&self) -> &'static str {
        match self {
            Self::Detected(_) => "detected",
            Self::Scanned(_) => "scanned",
            Self::Staged(_) => "staged",
            Self::Verified(_) => "verified",
        }
    }
}

/// Staged files to re-hash outside the archive lock ([`Archive::plan_verify`]).
#[derive(Debug, Clone)]
pub struct VerifyPlan {
    id: IngestId,
    source: SourceEvidence,
    here: Vec<(ContentId, PathBuf)>,
}

/// Result of [`VerifyPlan::execute`], ready for [`Archive::finish_verify`].
#[derive(Debug)]
pub struct VerifyOutcome {
    id: IngestId,
    evidence: Evidence,
}

impl VerifyPlan {
    /// Re-reads every staged content uncached without holding the archive lock.
    #[must_use]
    pub fn execute(self) -> VerifyOutcome {
        let mut ev = Evidence {
            uncached: self.source.uncached,
            ..Evidence::default()
        };
        for (c, path) in &self.here {
            // An unreadable object is missing from the evidence: verify fails for that file.
            if let Ok(r) = hash_uncached(path) {
                ev.uncached &= r.is_guaranteed();
                ev.store_reread.insert(*c, r.digests.id);
            }
        }
        ev.source_reread = self.source.reread.into_iter().collect();
        ev.camera_checksums = self.source.camera_checksums.into_iter().collect();
        VerifyOutcome {
            id: self.id,
            evidence: ev,
        }
    }
}

pub struct Archive {
    cfg: Config,
    journal: Journal,
    catalog: Catalog,
    immutability: Box<dyn Immutability>,
    clock: Arc<dyn Clock>,
    open: BTreeMap<IngestId, Open>,
    offers: BTreeMap<IngestId, Vec<Offered>>,
    read_only: Option<String>,
    /// Sealed ingest directories found on disk with no matching journal state (kept intact).
    pub(crate) unknown_sealed: Vec<String>,
    /// Sealed ingests recorded in the catalog whose directory or `SEALED` marker is missing on disk.
    pub(crate) missing_sealed: BTreeSet<IngestId>,
    /// Case-folding and Unicode normalization semantics probed on `originals/`.
    pub(crate) name_semantics: seal::NameSemantics,
    /// Journal damage observed by the latest fixity run (exposed in health & metrics).
    pub(crate) journal_damage: Option<String>,
    /// Count of breached seals observed by the latest fixity run (exposed in health & metrics).
    pub(crate) seal_changed: usize,
    _lock: File,
    /// Notes from opening (recovered torn tail, resumed ingests).
    pub recovery_notes: Vec<String>,
    pub failpoints: Arc<Failpoints>,
    staging: Staging,
    /// Hash-list signing key (outside the archive tree), if configured.
    signing_key: Option<PathBuf>,
    /// Called after every journaled event (the server streams them as SSE).
    on_event: Option<Box<dyn Fn(&tapelib_journal::Entry) + Send>>,
    /// Who asked for the operation in progress (a server request), appended to the actor.
    request_actor: Option<String>,
}

impl std::fmt::Debug for Archive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Archive")
            .field("root", &self.cfg.root)
            .field("open", &self.open.len())
            .finish_non_exhaustive()
    }
}

/// Paths from agents are untrusted: relative, `/`-separated, no `.`/`..`/empty components.
pub fn check_path(p: &[u8]) -> Result<()> {
    let bad = || Error::BadPath(String::from_utf8_lossy(p).into_owned());
    if p.is_empty() || p[0] == b'/' || p.contains(&0) {
        return Err(bad());
    }
    for c in p.split(|&b| b == b'/') {
        if c.is_empty() || c == b"." || c == b".." {
            return Err(bad());
        }
    }
    Ok(())
}

impl Archive {
    pub fn journal_dir(root: &Path) -> PathBuf {
        root.join("journal")
    }
    fn objects(&self) -> PathBuf {
        self.cfg.root.join("staging/objects")
    }
    fn ingest_state_dir(&self, id: IngestId) -> PathBuf {
        self.cfg.root.join("staging/ingests").join(id.to_string())
    }
    #[must_use]
    pub fn originals(&self) -> PathBuf {
        self.cfg.root.join("originals")
    }
    #[must_use]
    pub fn fixity_dir(&self) -> PathBuf {
        self.cfg.root.join("fixity")
    }
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.cfg
    }
    #[must_use]
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }
    #[must_use]
    pub fn now(&self) -> jiff::Timestamp {
        self.clock.now()
    }

    /// Opens (or creates) the archive: single-writer lock, journal recovery, catalog catch-up,
    /// location declaration, and resume of every unfinished ingest (S2.3).
    pub fn open(
        cfg: Config,
        immutability: Box<dyn Immutability>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self> {
        for d in [
            "staging/objects",
            "staging/ingests",
            "originals/ingests",
            "fixity",
            "catalog",
        ] {
            let p = cfg.root.join(d);
            create_dir_all_durable(&p).map_err(io_at(&p))?;
        }
        let lock_path = cfg.root.join("lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(io_at(&lock_path))?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| Error::Locked(lock_path.clone()))?;

        // If this root was restored from a generation-based backup (`CURRENT` exists), promote
        // it atomically to a writable primary archive BEFORE opening the journal so `<root>/journal/`
        // is the single authoritative writable head and later backups never read a stale `CURRENT`.
        let mut notes = Vec::new();
        if let Some(promoted_gen) =
            generations::promote_replica_to_primary(&cfg.root).map_err(io_at(&cfg.root))?
        {
            notes.push(format!(
                "promoted restored generation {promoted_gen} to writable primary (CURRENT retired to generations/PROMOTED_FROM)"
            ));
        }

        // One pass over the journal: verify it from the catalog's checkpoint (or from the
        // start) and catch the catalog up in the same walk. Opening thus costs what was
        // written since the last run, not the whole history; the prefix is verified on a
        // schedule (`verify_journal`).
        let jdir = Self::journal_dir(&cfg.root);
        let db = cfg.root.join("catalog/catalog.db");
        let mut catalog = Catalog::open(&db)?;
        let cp = catalog.checkpoint()?;
        let (journal, rec, applied) = match open_journal(&jdir, &mut catalog, cp.as_ref()) {
            Err(Error::Journal(tapelib_journal::Error::Checkpoint(why))) => {
                notes.push(format!(
                    "journal: catalog checkpoint not usable ({why}); verified the whole chain"
                ));
                open_journal(&jdir, &mut catalog, None)?
            }
            r => r?,
        };
        if let Some(t) = &rec.torn {
            notes.push(format!("journal: torn tail moved to {}", t.display()));
        }
        let mut read_only = rec.read_only.clone();
        match applied {
            Ok(_) => {
                // A catalog from before checkpoints: record one now that the chain is verified.
                if cp.is_none()
                    && let Some(jcp) = journal.checkpoint()
                    && catalog.last_seq()? == jcp.seq
                {
                    catalog.set_checkpoint(&jcp)?;
                }
            }
            Err(tapelib_catalog::Error::UnknownKind(k)) => {
                read_only = Some(format!(
                    "journal has event kind {k:?} this version does not know (S3.4)"
                ));
            }
            Err(e) => return Err(e.into()),
        }
        let failpoints = Arc::new(Failpoints::default());
        let cfg_objects = cfg.root.join("staging/objects");
        let name_semantics = seal::probe_name_semantics(&cfg.root.join("originals/ingests"));
        let shared_read_only = Arc::new(std::sync::RwLock::new(read_only.clone()));
        let mut a = Self {
            cfg,
            journal,
            catalog,
            immutability,
            clock,
            open: BTreeMap::new(),
            offers: BTreeMap::new(),
            read_only,
            unknown_sealed: Vec::new(),
            missing_sealed: BTreeSet::new(),
            name_semantics,
            journal_damage: None,
            seal_changed: 0,
            _lock: lock,
            recovery_notes: notes,
            failpoints: failpoints.clone(),
            staging: Staging {
                objects: cfg_objects,
                failpoints,
                read_only: shared_read_only,
                locks: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            },
            signing_key: None,
            on_event: None,
            request_actor: None,
        };
        if a.read_only.is_none() {
            a.declare_location()?;
            a.resume()?;
        }
        if a.read_only.is_none() {
            save_runtime_policy(&a.cfg.root, &a.cfg)?;
        }
        Ok(a)
    }

    pub(crate) fn set_read_only(&mut self, reason: Option<String>) {
        self.read_only.clone_from(&reason);
        *self
            .staging
            .read_only
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = reason;
    }

    /// Returns `Err(Error::ReadOnly)` immediately if the archive is in read-only mode.
    /// Must be called BEFORE any filesystem mutation so read-only archives never suffer side effects.
    pub(crate) fn ensure_writable(&self) -> Result<()> {
        if let Some(why) = &self.read_only {
            return Err(Error::ReadOnly(why.clone()));
        }
        Ok(())
    }

    /// Validates and applies the event in an open SQLite transaction, durably appends + fsyncs
    /// to the journal, then commits SQLite.
    ///
    /// - If catalog projection rejects the event: SQLite rolls back, nothing is journaled, and
    ///   the archive stays writable.
    /// - If journal append fails: SQLite rolls back and the archive enters read-only mode.
    /// - If SQLite commit fails after journal append: the archive enters read-only mode so
    ///   replay catches up on the next open.
    fn record<P: Serialize>(&mut self, kind: &str, payload: &P) -> Result<u64> {
        self.ensure_writable()?;
        let now = self.clock.now();
        let actor = match &self.request_actor {
            Some(r) => format!("{} for {r}", self.cfg.actor),
            None => self.cfg.actor.clone(),
        };
        let raw =
            serde_json::value::to_raw_value(payload).map_err(tapelib_journal::Error::Payload)?;
        let next_seq = self.journal.last_seq() + 1;
        let mut entry = tapelib_journal::Entry {
            v: tapelib_journal::VERSION,
            seq: next_seq,
            ts: now,
            actor: actor.clone(),
            kind: kind.to_owned(),
            payload: raw,
            prev: String::new(),
            hash: String::new(),
            pos: tapelib_journal::Position {
                file: String::new(),
                start: 0,
                end: 0,
            },
        };
        let journal = &mut self.journal;
        let appended = match self
            .catalog
            .apply_with_commit(&entry, || journal.append_at(now, &actor, kind, payload))
        {
            Ok(a) => a,
            Err(tapelib_catalog::ApplyWithCommitError::BeforePersist(e)) => {
                // Catalog rejected the event BEFORE touching the journal: archive stays writable!
                return Err(e.into());
            }
            Err(tapelib_catalog::ApplyWithCommitError::Persist(e)) => {
                self.set_read_only(Some(format!("journal write failed: {e}")));
                return Err(e.into());
            }
            Err(tapelib_catalog::ApplyWithCommitError::Commit { appended, source }) => {
                self.set_read_only(Some(format!(
                    "catalog commit failed after journal seq {}: {source}",
                    appended.seq
                )));
                return Err(source.into());
            }
        };
        entry.seq = appended.seq;
        entry.hash = appended.hash;
        entry.pos = appended.pos;
        if let Some(f) = &self.on_event {
            f(&entry);
        }
        Ok(appended.seq)
    }

    fn declare_location(&mut self) -> Result<()> {
        let known = self
            .catalog
            .locations()?
            .into_iter()
            .find(|l| l.id == self.cfg.location.id);
        if known.as_ref() != Some(&self.cfg.location) {
            let p = event::LocationDeclared {
                location: self.cfg.location.clone(),
                store: self.cfg.store_kind.clone(),
            };
            self.record(kind::LOCATION, &p)?;
        }
        Ok(())
    }

    /// Sets who the following operations are done for (`user:alice via admin:web`): journal
    /// entries get actor `<server actor> for <who>`. `None` after the request.
    pub fn set_request_actor(&mut self, who: Option<String>) {
        self.request_actor = who;
    }

    /// Declares another location (replica, offline disk, travel store) this archive counts.
    pub fn declare(&mut self, location: Location, store: &str) -> Result<()> {
        let p = event::LocationDeclared {
            location,
            store: store.to_owned(),
        };
        self.record(kind::LOCATION, &p)?;
        Ok(())
    }

    /// Records a capability probe result (S4.1).
    pub fn record_capabilities(&mut self, c: &event::Capabilities) -> Result<()> {
        self.record(kind::CAPABILITIES, c)?;
        Ok(())
    }

    /// Records verification results (seal read-back, fixity, verifier reports).
    ///
    /// Enforces physical copy lifecycle invariant I5 and generation ordering:
    /// - A verification naming an explicit `copy_id` that is already `Retired` is refused.
    /// - A positive report without a fresh explicit `copy_id` (regardless of method, including
    ///   `Method::Full`), or any `Method::Copy` positive report, for a location whose copy of that
    ///   content was retired (with no active incarnation) is refused; genuine re-acquisition must
    ///   supply a fresh explicit `copy_id` and uncached verification (`Full`/`Drill`/`ReadBack`).
    /// - A verification naming an older replication generation than already recorded for
    ///   `(content, location)` is refused with [`Error::StaleVerification`].
    pub fn record_verification(&mut self, v: &event::Verification) -> Result<()> {
        if v.ok.is_empty() && v.failed.is_empty() {
            return Ok(());
        }
        if let Some(cid_copy) = v.copy_id
            && let Some(row) = self.catalog.copy_by_id(cid_copy)?
            && row.state == CopyState::Retired
        {
            return Err(Error::CopyRetired {
                location: v.location.clone(),
                content: row.content,
                copy_id: Some(cid_copy),
            });
        }
        let in_gen_seq = v.generation.as_deref().and_then(generations::parse_gen_seq);
        let need_location_scan = !v.ok.is_empty() || in_gen_seq.is_some();
        if need_location_scan {
            let rows = self.catalog.copies_at_location(&v.location)?;
            let mut active: BTreeSet<ContentId> = BTreeSet::new();
            let mut retired: BTreeMap<ContentId, CopyId> = BTreeMap::new();
            let mut max_gen: BTreeMap<ContentId, (u64, String)> = BTreeMap::new();
            for row in rows {
                if let Some(ref g) = row.generation
                    && let Some(gseq) = generations::parse_gen_seq(g)
                {
                    let replace = max_gen
                        .get(&row.content)
                        .is_none_or(|(prev, _)| gseq > *prev);
                    if replace {
                        max_gen.insert(row.content, (gseq, g.clone()));
                    }
                }
                if row.state == CopyState::Retired {
                    retired.insert(row.content, row.copy_id);
                } else {
                    active.insert(row.content);
                }
            }
            if let (Some(in_seq), Some(in_gen)) = (in_gen_seq, v.generation.as_deref()) {
                for &c in v.ok.iter().chain(v.failed.iter()) {
                    if let Some((cur_seq, cur_gen)) = max_gen.get(&c)
                        && in_seq < *cur_seq
                    {
                        return Err(Error::StaleVerification {
                            location: v.location.clone(),
                            content: c,
                            incoming_generation: in_gen.to_owned(),
                            current_generation: cur_gen.clone(),
                        });
                    }
                }
            }
            if !v.ok.is_empty() {
                for &c in &v.ok {
                    if !active.contains(&c)
                        && let Some(&ret_id) = retired.get(&c)
                        && (v.copy_id.is_none() || v.method == event::Method::Copy)
                    {
                        return Err(Error::CopyRetired {
                            location: v.location.clone(),
                            content: c,
                            copy_id: Some(ret_id),
                        });
                    }
                }
            }
        }
        self.record(kind::VERIFICATION, v)?;
        Ok(())
    }

    /// `ingest.detected`. A writable source is refused here (S2 `Detected`).
    pub fn begin(
        &mut self,
        source_kind: &str,
        carrier: CarrierFacts,
        agent: event::AgentClock,
        read_only: bool,
    ) -> Result<IngestId> {
        self.ensure_writable()?;
        let id = IngestId::new(self.clock.now());
        let ing = Ingest::detect(id, carrier.clone(), read_only)?;
        self.record(
            kind::DETECTED,
            &event::Detected {
                ingest: id,
                source_kind: source_kind.to_owned(),
                carrier,
                agent,
            },
        )?;
        let d = self.ingest_state_dir(id);
        create_dir_all_durable(&d).map_err(io_at(&d))?;
        self.open.insert(id, Open::Detected(ing));
        Ok(id)
    }

    fn take(&mut self, id: IngestId) -> Result<Open> {
        self.open.remove(&id).ok_or(Error::UnknownIngest(id))
    }

    /// Records a failure (and closes the ingest).
    pub fn fail(&mut self, id: IngestId, f: &core_ingest::Failure) -> Result<()> {
        self.open.remove(&id);
        self.offers.remove(&id);
        self.record(
            kind::FAILED,
            &event::Failed {
                ingest: id,
                reason: f.reason.clone(),
                resumable: f.resumable,
                paths: f.paths.clone(),
            },
        )?;
        Ok(())
    }

    fn failing<T>(
        &mut self,
        id: IngestId,
        r: std::result::Result<T, core_ingest::Failure>,
    ) -> Result<T> {
        match r {
            Ok(v) => Ok(v),
            Err(f) => {
                self.fail(id, &f)?;
                Err(Error::Failed(f))
            }
        }
    }

    /// `ingest.scanned`. Idempotent if the ingest is already in `Scanned` with matching walk
    /// accounting; out-of-order calls return `WrongState` without dropping the ingest from memory.
    pub fn scanned(
        &mut self,
        id: IngestId,
        walk: WalkAccounting,
        collisions: Vec<Vec<Vec<u8>>>,
    ) -> Result<()> {
        self.ensure_writable()?;
        match self.open.get(&id) {
            Some(Open::Scanned(existing)) if existing.state().walk == walk => return Ok(()),
            Some(Open::Detected(_)) => {}
            Some(other) => {
                return Err(Error::WrongState {
                    id,
                    state: other.name(),
                    expected: "detected",
                });
            }
            None => return Err(Error::UnknownIngest(id)),
        }
        if !collisions.is_empty()
            && (self.name_semantics.folds_case || self.name_semantics.normalizes_unicode)
        {
            let flat: Vec<Vec<u8>> = collisions.iter().flatten().cloned().collect();
            let names: Vec<String> = collisions
                .iter()
                .map(|grp| {
                    grp.iter()
                        .map(|p| String::from_utf8_lossy(p).into_owned())
                        .collect::<Vec<_>>()
                        .join(" vs ")
                })
                .collect();
            let failure = core_ingest::Failure {
                reason: format!(
                    "store cannot hold colliding paths (S1.4): {}",
                    names.join("; ")
                ),
                resumable: false,
                paths: flat,
            };
            self.fail(id, &failure)?;
            return Err(Error::Failed(failure));
        }
        let Open::Detected(d) = self.take(id)? else {
            unreachable!("checked above");
        };
        let s = d.scanned(walk);
        let s = self.failing(id, s)?;
        self.record(
            kind::SCANNED,
            &event::Scanned {
                ingest: id,
                walk,
                collisions,
            },
        )?;
        self.open.insert(id, Open::Scanned(s));
        Ok(())
    }

    /// Whether this store has `c` sealed, physically present (every stored path + expected size),
    /// and currently verified here (S2.4).
    pub fn have(&self, c: ContentId) -> Result<Option<IngestId>> {
        let Some(h) = self.catalog.holder(c)? else {
            return Ok(None);
        };
        if !local_payload_present(&self.catalog, &self.cfg.root, &self.missing_sealed, c)? {
            return Ok(None);
        }
        let facts = self.catalog.facts(Some(&[c]))?;
        let here = facts
            .current_copies(c, self.clock.now())
            .iter()
            .any(|l| l.id == self.cfg.location.id);
        Ok(here.then_some(h.ingest))
    }

    fn object(&self, c: ContentId) -> PathBuf {
        self.objects().join(c.to_string())
    }

    /// Bytes of `c` already in staging (complete or partial), for resumable uploads.
    pub fn staged_len(&self, c: ContentId) -> u64 {
        self.staging.staged_len(c)
    }

    /// See [`Staging::receive`]. Refuses writes when the archive is read-only.
    pub fn receive(&self, c: ContentId, offset: u64, body: impl Read) -> Result<u64> {
        self.ensure_writable()?;
        self.staging.receive(c, offset, body)
    }

    /// A handle for uploads that needs no lock on the archive.
    pub fn staging(&self) -> Staging {
        self.staging.clone()
    }

    /// The have-list exchange: records the offer and answers which contents must be sent.
    pub fn offer(&mut self, id: IngestId, files: Vec<Offered>) -> Result<Vec<ContentId>> {
        self.offer_batch(id, files, false)
    }

    /// Like [`Archive::offer`]; when `append` is true, appends to an existing offer for batched
    /// large-card uploads rather than replacing it.
    pub fn offer_batch(
        &mut self,
        id: IngestId,
        files: Vec<Offered>,
        append: bool,
    ) -> Result<Vec<ContentId>> {
        self.ensure_writable()?;
        if !matches!(self.open.get(&id), Some(Open::Scanned(_))) {
            return Err(Error::WrongState {
                id,
                state: self.open.get(&id).map_or("closed", Open::name),
                expected: "scanned",
            });
        }
        for f in &files {
            check_path(&f.path)?;
        }
        // Merge existing offers (when append=true) with incoming files: an identical repeated
        // path entry is an idempotent no-op (safe across browser pause/resume retries); a
        // conflicting duplicate path is rejected before mutating state or writing offer.json.
        let mut combined: Vec<Offered> = if append {
            self.offers.get(&id).cloned().unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut by_path: BTreeMap<Vec<u8>, usize> = combined
            .iter()
            .enumerate()
            .map(|(i, o)| (o.path.clone(), i))
            .collect();
        for f in &files {
            if let Some(&idx) = by_path.get(&f.path) {
                if &combined[idx] != f {
                    return Err(Error::BadPath(format!(
                        "conflicting duplicate path in offer: {}",
                        String::from_utf8_lossy(&f.path)
                    )));
                }
                continue;
            }
            by_path.insert(f.path.clone(), combined.len());
            combined.push(f.clone());
        }
        // S1.4 defense-in-depth: even if an agent did not report collisions in `scanned`,
        // refuse colliding paths before copying when the store folds case or normalizes names.
        if self.name_semantics.folds_case || self.name_semantics.normalizes_unicode {
            let paths: Vec<Vec<u8>> = combined.iter().map(|o| o.path.clone()).collect();
            let cols = tapelib_ingest::collisions(&paths);
            if !cols.is_empty() {
                let names: Vec<String> = cols
                    .iter()
                    .map(|grp| {
                        grp.iter()
                            .map(|p| String::from_utf8_lossy(p).into_owned())
                            .collect::<Vec<_>>()
                            .join(" vs ")
                    })
                    .collect();
                return Err(Error::BadPath(format!(
                    "store cannot hold colliding paths (S1.4): {}",
                    names.join("; ")
                )));
            }
        }
        let mut missing = BTreeSet::new();
        let mut verified_staged = BTreeSet::new();
        for f in &files {
            if let Some(d) = f.digests
                && self.have(d.id)?.is_none()
                && !verified_staged.contains(&d.id)
                && !missing.contains(&d.id)
            {
                let obj = self.object(d.id);
                if obj.exists() {
                    let intact = hash_uncached(&obj).is_ok_and(|r| r.digests.id == d.id);
                    if intact {
                        verified_staged.insert(d.id);
                    } else {
                        // A corrupt staged object (e.g. bit rot, or hardlinked to an original
                        // that later rotted while an earlier open ingest kept it in staging)
                        // must be evicted so the agent uploads a fresh copy instead of failing
                        // verification forever.
                        let _ = fs::remove_file(&obj);
                        missing.insert(d.id);
                    }
                } else {
                    missing.insert(d.id);
                }
            }
        }
        // FMEA T2 free-space precheck: refuse before copying if missing content bytes exceed
        // available filesystem space on staging/objects (resumable once space is freed).
        let needed_bytes: u64 = missing.iter().map(|c| c.size).sum();
        if needed_bytes > 0
            && let Ok(vfs) = rustix::fs::statvfs(self.objects())
        {
            #[allow(clippy::useless_conversion)]
            let avail = u64::from(vfs.f_bavail).saturating_mul(u64::from(vfs.f_frsize));
            if needed_bytes > avail {
                return Err(Error::Failed(core_ingest::Failure {
                    reason: format!(
                        "insufficient free space: need {needed_bytes} bytes, only {avail} bytes available"
                    ),
                    resumable: true,
                    paths: vec![],
                }));
            }
        }
        let d = self.ingest_state_dir(id);
        write_durable(
            &d,
            "offer.json",
            &serde_json::to_vec(&combined).map_err(tapelib_journal::Error::Payload)?,
        )
        .map_err(io_at(&d))?;
        self.offers.insert(id, combined);
        Ok(missing.into_iter().collect())
    }

    /// `ingest.staged`: every readable file is either held already or complete in staging.
    /// Idempotent if already `Staged`; out-of-order calls never drop the ingest from memory.
    pub fn staged(&mut self, id: IngestId) -> Result<Manifest> {
        self.ensure_writable()?;
        match self.open.get(&id) {
            Some(Open::Staged(existing)) => return Ok(existing.state().manifest.clone()),
            Some(Open::Scanned(_)) => {}
            Some(other) => {
                return Err(Error::WrongState {
                    id,
                    state: other.name(),
                    expected: "scanned",
                });
            }
            None => return Err(Error::UnknownIngest(id)),
        }
        let Some(files) = self.offers.get(&id).cloned() else {
            return Err(Error::WrongState {
                id,
                state: self.open.get(&id).map_or("closed", Open::name),
                expected: "scanned with an offer",
            });
        };
        let mut manifest = Manifest::default();
        let mut not_there = Vec::new();
        for f in files {
            let stored = match f.digests {
                None => None,
                Some(d) => match self.have(d.id)? {
                    Some(holder) if holder != id => Some(Stored::In(holder)),
                    _ if self.object(d.id).exists() => Some(Stored::Here),
                    _ => {
                        not_there.push(f.path.clone());
                        None
                    }
                },
            };
            manifest.files.push(ManifestFile {
                path: f.path,
                size: f.size,
                mtime_ns: f.mtime_ns,
                content: f.digests.map(|d| d.id),
                xxh64: f.digests.map(|d| d.xxh64),
                stored,
                error: f.error,
            });
        }
        if !not_there.is_empty() {
            // Not a failure: the agent continues uploading and calls again.
            return Err(Error::Failed(core_ingest::Failure {
                reason: format!("{} contents not uploaded yet", not_there.len()),
                resumable: true,
                paths: not_there,
            }));
        }
        let Open::Scanned(s) = self.take(id)? else {
            unreachable!("checked above");
        };
        let carrier_backup = s.carrier.clone();
        let walk_backup = s.state().walk;
        let st = s.staged(manifest.clone());
        let st = self.failing(id, st)?;
        if let Err(e) = self.record(
            kind::STAGED,
            &event::Staged {
                ingest: id,
                manifest: manifest.clone(),
            },
        ) {
            // If record() rejected the event before persisting to the journal, restore Scanned
            // in memory so the ingest stays recoverable without restarting.
            if self.read_only.is_none()
                && let Ok(restored) = core_ingest::Ingest::detect(id, carrier_backup, true)
                    .and_then(|d| d.scanned(walk_backup))
            {
                self.open.insert(id, Open::Scanned(restored));
            }
            return Err(e);
        }
        self.open.insert(id, Open::Staged(st));
        Ok(manifest)
    }

    /// `ingest.verified`: the store re-reads every staged content uncached (a), the source's
    /// second read (b) and camera checksums (c) come from the agent.
    ///
    /// For servers that must not hold the archive lock while hashing a whole card, use
    /// [`Archive::plan_verify`], [`VerifyPlan::execute`] without the lock, and
    /// [`Archive::finish_verify`].
    pub fn verify(&mut self, id: IngestId, source: &SourceEvidence) -> Result<Option<String>> {
        let plan = self.plan_verify(id, source)?;
        let outcome = plan.execute();
        self.finish_verify(outcome)
    }

    /// Prepares an ingest verification under the archive lock: checks state, persists source
    /// evidence durably, and collects the staged object paths to hash outside the lock.
    pub fn plan_verify(&mut self, id: IngestId, source: &SourceEvidence) -> Result<VerifyPlan> {
        self.ensure_writable()?;
        let Some(Open::Staged(st)) = self.open.get(&id) else {
            return Err(Error::WrongState {
                id,
                state: self.open.get(&id).map_or("closed", Open::name),
                expected: "staged",
            });
        };
        let d = self.ingest_state_dir(id);
        write_durable(
            &d,
            "evidence.json",
            &serde_json::to_vec(source).map_err(tapelib_journal::Error::Payload)?,
        )
        .map_err(io_at(&d))?;
        let here: Vec<(ContentId, PathBuf)> = st
            .state()
            .manifest
            .files
            .iter()
            .filter(|f| f.stored == Some(Stored::Here))
            .filter_map(|f| f.content)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|c| (c, self.object(c)))
            .collect();
        Ok(VerifyPlan {
            id,
            source: source.clone(),
            here,
        })
    }

    /// Completes a verification executed by [`VerifyPlan::execute`], checking evidence and
    /// journaling `ingest.verified` under the archive lock.
    pub fn finish_verify(&mut self, outcome: VerifyOutcome) -> Result<Option<String>> {
        self.ensure_writable()?;
        let id = outcome.id;
        match self.open.get(&id) {
            Some(Open::Staged(_)) => {}
            Some(other) => {
                return Err(Error::WrongState {
                    id,
                    state: other.name(),
                    expected: "staged",
                });
            }
            None => return Err(Error::UnknownIngest(id)),
        }
        let Open::Staged(st) = self.take(id)? else {
            unreachable!("checked above");
        };
        let store_reread = outcome.evidence.store_reread.len();
        let source_reread = outcome.evidence.source_reread.len();
        let camera_checksums = outcome.evidence.camera_checksums.len();
        let v = st.verify(&outcome.evidence);
        let v = self.failing(id, v)?;
        let reduced = v.state().reduced_guarantee.clone();
        self.record(
            kind::VERIFIED,
            &event::Verified {
                ingest: id,
                store_reread,
                source_reread,
                camera_checksums,
                reduced_guarantee: reduced.clone(),
            },
        )?;
        self.open.insert(id, Open::Verified(v));
        Ok(reduced)
    }

    /// Protection verification facts reconciled against physical availability of local sealed
    /// originals (including duplicate siblings, `SEALED` marker, and expected byte size).
    pub fn effective_facts(
        &self,
        contents: Option<&[ContentId]>,
    ) -> Result<tapelib_core::protection::Facts> {
        effective_facts_for_root(
            &self.catalog,
            &self.cfg.root,
            &self.cfg.location.id,
            &self.missing_sealed,
            contents,
        )
    }

    /// Authoritative custody evaluator view over this live archive (ADR 0017).
    #[must_use]
    pub fn custody(&self) -> custody::CustodyView<'_> {
        custody::CustodyView {
            catalog: &self.catalog,
            root: &self.cfg.root,
            local_location: &self.cfg.location.id,
            policy: self.cfg.policy,
            missing_sealed: &self.missing_sealed,
            read_only_reason: self.read_only.as_deref(),
            now: self.clock.now(),
        }
    }

    /// Atomically authorizes and journals voluntary retirement of travel copies under the archive
    /// lock via [`custody::authorize_reclaim`] (I5, I6, I7).
    pub fn reclaim_location(
        &mut self,
        location: &str,
        contents: &[ContentId],
        tool: &str,
    ) -> Result<Level> {
        let decision = custody::authorize_reclaim(
            self,
            custody::ReclaimRequest {
                location: location.to_owned(),
                contents: contents.to_vec(),
                authorization_id: None,
                reason: "reclaim".into(),
                tool: tool.to_owned(),
            },
        )?;
        Ok(decision.remaining_level)
    }

    /// The level a carrier's manifest has reached now.
    pub fn carrier_level(&self, manifest: &Manifest) -> Result<Level> {
        self.carrier_level_excluding(manifest, None)
    }

    /// Like [`Archive::carrier_level`], optionally excluding one location ID (used to ensure
    /// reclaiming a travel location does not drop the carrier below `SafeToFormat`).
    pub fn carrier_level_excluding(
        &self,
        manifest: &Manifest,
        exclude_location: Option<&str>,
    ) -> Result<Level> {
        let contents: Vec<ContentId> = manifest.files.iter().filter_map(|f| f.content).collect();
        let facts = self.effective_facts(Some(&contents))?;
        Ok(tapelib_core::protection::carrier_level_excluding(
            &facts,
            &manifest.protection_entries(),
            self.cfg.policy,
            self.clock.now(),
            exclude_location,
        ))
    }

    /// Open ingests and their states (status API).
    #[must_use]
    pub fn open_ingests(&self) -> Vec<(IngestId, &'static str)> {
        self.open.iter().map(|(k, v)| (*k, v.name())).collect()
    }

    /// The journal's last sequence number.
    #[must_use]
    pub fn journal_seq(&self) -> u64 {
        self.journal.last_seq()
    }

    #[must_use]
    pub fn read_only(&self) -> Option<&str> {
        self.read_only.as_deref()
    }

    #[must_use]
    pub fn journal_damage(&self) -> Option<&str> {
        self.journal_damage.as_deref()
    }

    #[must_use]
    pub fn seal_changed(&self) -> usize {
        self.seal_changed
    }

    /// Records a "format anyway" override (S2.9).
    pub fn override_format(&mut self, id: IngestId, by: &str) -> Result<Level> {
        let m = self.catalog.manifest(id)?;
        let level = self.carrier_level(&m)?;
        self.record(
            kind::OVERRIDE,
            &event::FormatOverride {
                ingest: id,
                by: by.to_owned(),
                level_at_override: level,
            },
        )?;
        Ok(level)
    }

    /// Explicitly records that `content`'s original bytes are permanently lost at this archive
    /// location (`content.lost`, ADR 0017). Retires any active local copy and lets subsequent
    /// replication generations acknowledge the loss explicitly so fresh backups of healthy footage
    /// can proceed.
    pub fn declare_loss(&mut self, content: ContentId, reason: &str) -> Result<()> {
        self.ensure_writable()?;
        let reason = reason.trim();
        if reason.is_empty() {
            return Err(Error::BadPath(
                "declare-loss requires a non-empty --reason".into(),
            ));
        }
        let actor = self.cfg.actor.clone();
        let location = self.cfg.location.id.clone();
        self.record(
            kind::CONTENT_LOST,
            &event::ContentLost {
                content,
                location,
                reason: reason.to_owned(),
                actor,
            },
        )?;
        let _ = self.export_hash_list();
        Ok(())
    }

    /// S2.3: rebuild open ingests from the catalog (a projection of the journal).
    fn resume(&mut self) -> Result<()> {
        let rows = self.catalog.ingests()?;
        for row in rows
            .into_iter()
            .filter(|r| !matches!(r.state.as_str(), "sealed" | "failed" | "reclaimed"))
        {
            let Ok(id) = row.id.parse::<IngestId>() else {
                continue;
            };
            let carrier = self.carrier_of(id)?;
            let d = Ingest::detect(id, carrier, true).map_err(Error::Failed)?;
            if row.state == "detected" {
                self.open.insert(id, Open::Detected(d));
                self.recovery_notes
                    .push(format!("resumed {id} at detected"));
                continue;
            }
            let walk = self.walk_of(id)?;
            let s = d.scanned(walk).map_err(Error::Failed)?;
            if row.state == "scanned" {
                if let Ok(b) = fs::read(self.ingest_state_dir(id).join("offer.json"))
                    && let Ok(o) = serde_json::from_slice(&b)
                {
                    self.offers.insert(id, o);
                }
                self.open.insert(id, Open::Scanned(s));
                self.recovery_notes.push(format!("resumed {id} at scanned"));
                continue;
            }
            let manifest = self.catalog.manifest(id)?;
            let st = s.staged(manifest).map_err(Error::Failed)?;
            if row.state == "staged" {
                self.open.insert(id, Open::Staged(st));
                self.recovery_notes.push(format!("resumed {id} at staged"));
                continue;
            }
            // Verified: staged/published contents are re-read again before use (S2.3).
            // If a restored journal stops at `ingest.verified` without `staging/ingests/<id>/evidence.json`,
            // AND a `SEALED` directory for this ingest already exists on disk, do NOT synthesize empty
            // source evidence and fail the ingest terminally — leave it for `finish_interrupted_seals`
            // so `tape adopt-sealed` can validate the sealed folder on disk and complete it.
            let evidence_path = self.ingest_state_dir(id).join("evidence.json");
            if !evidence_path.is_file() && self.existing_sealed_dir(id).is_some() {
                self.recovery_notes.push(format!(
                    "{id}: verified in journal without staging evidence, sealed directory present on disk (deferred to adoption)"
                ));
                continue;
            }
            let ev: SourceEvidence = fs::read(&evidence_path)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            match self.verify_again(id, st, &ev) {
                Ok(()) => self
                    .recovery_notes
                    .push(format!("resumed {id} at verified (re-verified)")),
                Err(e) => self
                    .recovery_notes
                    .push(format!("{id}: re-verification on resume failed: {e}")),
            }
        }
        self.finish_interrupted_seals()?;
        Ok(())
    }

    fn verify_again(
        &mut self,
        id: IngestId,
        st: Ingest<core_ingest::Staged>,
        ev: &SourceEvidence,
    ) -> Result<()> {
        // Same checks as `verify`, without journaling a second `ingest.verified`.
        // CRITICAL: separate marked vs unmarked directories!
        // - If a `SEALED` directory already exists on disk, hash the actual published/sealing
        //   files inside that `SEALED` directory (never hiding a corrupted original behind an
        //   intact `staging/objects/` copy).
        // - If NO `SEALED` marker exists yet, any unmarked `.sealing-*` directory will be
        //   quarantined and rebuilt from `staging/objects/`, so we MUST hash `staging/objects/`
        //   (the exact bytes that `seal()` is about to place) rather than an incomplete or
        //   divergent unmarked `.sealing-*` tree!
        let sealed_dir = self.existing_sealed_dir(id);
        let mut e = Evidence {
            uncached: ev.uncached,
            ..Evidence::default()
        };
        let mut failed_contents: BTreeSet<ContentId> = BTreeSet::new();
        for f in st
            .state()
            .manifest
            .files
            .iter()
            .filter(|f| f.stored == Some(Stored::Here))
        {
            let Some(c) = f.content else { continue };
            let p = if let Some(dir) = &sealed_dir {
                dir.join("files").join(std::ffi::OsStr::from_bytes(&f.path))
            } else {
                self.object(c)
            };
            match hash_uncached(&p) {
                Ok(r) => {
                    e.uncached &= r.is_guaranteed();
                    if r.digests.id != c {
                        failed_contents.insert(c);
                        e.store_reread.insert(c, r.digests.id);
                    } else if !failed_contents.contains(&c) {
                        e.store_reread.insert(c, r.digests.id);
                    }
                }
                Err(_) => {
                    failed_contents.insert(c);
                    e.store_reread.remove(&c);
                }
            }
        }
        e.source_reread = ev.reread.iter().cloned().collect();
        e.camera_checksums = ev.camera_checksums.iter().cloned().collect();
        let v = st.verify(&e);
        let v = self.failing(id, v)?;
        self.open.insert(id, Open::Verified(v));
        Ok(())
    }

    /// The carrier an ingest was begun for.
    pub fn carrier_of(&self, id: IngestId) -> Result<CarrierFacts> {
        let c: String = self
            .catalog
            .connection()
            .query_row(
                "SELECT carrier FROM ingests WHERE id = ?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .map_err(tapelib_catalog::Error::from)?;
        Ok(serde_json::from_str(&c).unwrap_or_default())
    }

    fn walk_of(&self, id: IngestId) -> Result<WalkAccounting> {
        let w: Option<String> = self
            .catalog
            .connection()
            .query_row(
                "SELECT walk FROM ingests WHERE id = ?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .map_err(tapelib_catalog::Error::from)?;
        Ok(w.and_then(|w| serde_json::from_str(&w).ok())
            .unwrap_or_default())
    }
}

/// Content-addressed staging: uploads touch only their own object, so they run without
/// holding the archive (and its catalog connection). Per-`ContentId` locking serializes
/// concurrent uploads or overlapping retries for the same object without blocking others.
#[derive(Debug, Clone)]
pub struct Staging {
    objects: PathBuf,
    failpoints: Arc<Failpoints>,
    read_only: Arc<std::sync::RwLock<Option<String>>>,
    locks: Arc<std::sync::Mutex<std::collections::HashMap<ContentId, Arc<std::sync::Mutex<()>>>>>,
}

impl Staging {
    fn ensure_writable(&self) -> Result<()> {
        if let Some(why) = self
            .read_only
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            return Err(Error::ReadOnly(why.clone()));
        }
        Ok(())
    }

    fn object(&self, c: ContentId) -> PathBuf {
        self.objects.join(c.to_string())
    }

    /// Total bytes currently held in `staging/objects` (complete and `.part` files).
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        fs::read_dir(&self.objects).ok().map_or(0, |rd| {
            rd.flatten()
                .filter_map(|e| e.metadata().ok())
                .filter(fs::Metadata::is_file)
                .map(|m| m.len())
                .sum()
        })
    }

    /// Bytes of `c` already in staging (complete or partial), for resumable uploads.
    #[must_use]
    pub fn staged_len(&self, c: ContentId) -> u64 {
        if self.object(c).exists() {
            return c.size;
        }
        fs::metadata(self.objects.clone().join(format!("{c}.part"))).map_or(0, |m| m.len())
    }

    /// Receives bytes of `c` at `offset` (resumable). Completes the object when all bytes are
    /// there and they hash to `c`; a wrong result is discarded (torn or corrupted upload).
    /// Takes `&self`: uploads for different `ContentId`s run concurrently while overlapping
    /// uploads for the same `ContentId` serialize cleanly.
    pub fn receive(&self, c: ContentId, offset: u64, mut body: impl Read) -> Result<u64> {
        self.ensure_writable()?;
        let cell = {
            let mut map = self
                .locks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.entry(c)
                .or_insert_with(|| Arc::new(std::sync::Mutex::new(())))
                .clone()
        };
        let guard = cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let res = self.receive_locked(c, offset, &mut body);
        drop(guard);
        if let Ok(mut map) = self.locks.lock()
            && map.get(&c).is_some_and(|a| Arc::strong_count(a) == 1)
        {
            map.remove(&c);
        }
        res
    }

    fn receive_locked(&self, c: ContentId, offset: u64, body: &mut impl Read) -> Result<u64> {
        let fin = self.object(c);
        if fin.exists() {
            return Ok(c.size);
        }
        let part = self.objects.clone().join(format!("{c}.part"));
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&part)
            .map_err(io_at(&part))?;
        let have = f.metadata().map_err(io_at(&part))?.len();
        if offset != have {
            return Err(Error::Offset {
                content: c,
                offset,
                have,
            });
        }
        f.seek(SeekFrom::Start(offset)).map_err(io_at(&part))?;
        let mut buf = vec![0u8; 1 << 20];
        let mut len = have;
        loop {
            let n = match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    // Keep what arrived (fsynced) for the next attempt.
                    f.sync_data().map_err(io_at(&part))?;
                    return Err(io_at(&part)(e));
                }
            };
            let take = usize::try_from((c.size - len).min(n as u64)).unwrap_or(n);
            f.write_all(&buf[..take]).map_err(io_at(&part))?;
            len += take as u64;
            if take < n {
                break; // more bytes than the content has: the hash check below decides
            }
        }
        f.sync_all().map_err(io_at(&part))?;
        if len < c.size {
            return Ok(len);
        }
        f.seek(SeekFrom::Start(0)).map_err(io_at(&part))?;
        let got = hash_reader(&mut f).map_err(io_at(&part))?;
        if got.id != c {
            let _ = fs::remove_file(&part);
            return Err(Error::Mismatch {
                expected: c,
                got: got.id,
            });
        }
        self.failpoints.hit("receive.before_rename")?;
        if let Err(e) = self.ensure_writable() {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        fs::rename(&part, &fin).map_err(io_at(&fin))?;
        fsync_dir(&self.objects.clone()).map_err(io_at(&fin))?;
        Ok(len)
    }
}

/// A sealed ingest of an archive, read back as a [`tapelib_ports::Source`]: original carrier
/// paths, sizes and mtimes; bytes from wherever this archive holds them. Used to sync travel
/// ingests home and for restore drills.
#[derive(Debug, Clone)]
pub struct SealedIngestSource {
    pub ingest: IngestId,
    kind: String,
    facts: CarrierFacts,
    files: Vec<(tapelib_ports::WalkFile, PathBuf)>,
    unreadable: Vec<(Vec<u8>, String)>,
}

impl Archive {
    /// A sealed ingest as a source.
    pub fn sealed_source(&self, id: IngestId, kind: &str) -> Result<SealedIngestSource> {
        let row = self.catalog.ingest(id)?.ok_or(Error::UnknownIngest(id))?;
        if row.state != "sealed" {
            return Err(Error::WrongState {
                id,
                state: "not sealed",
                expected: "sealed",
            });
        }
        let m = self.catalog.manifest(id)?;
        let mut files = Vec::new();
        let mut unreadable = Vec::new();
        for f in m.files {
            match f.content {
                Some(c) => {
                    let p = self
                        .content_path(c)?
                        .ok_or_else(|| Error::BadPath(format!("{c} has no holder")))?;
                    files.push((
                        tapelib_ports::WalkFile {
                            path: f.path,
                            size: f.size,
                            mtime_ns: f.mtime_ns,
                        },
                        p,
                    ));
                }
                None => unreadable.push((f.path, f.error.unwrap_or_default())),
            }
        }
        Ok(SealedIngestSource {
            ingest: id,
            kind: kind.to_owned(),
            facts: self.carrier_of(id)?,
            files,
            unreadable,
        })
    }

    /// Returns whether `id` is sealed here and has no other sealed ingest in this store still
    /// referencing its held contents (used by `tapelib-agent` before withdrawing at home).
    pub fn can_reclaim(&self, id: IngestId) -> Result<bool> {
        let Some(row) = self.catalog.ingest(id)? else {
            return Ok(false);
        };
        if row.state != "sealed" || row.dir.is_none() {
            return Ok(false);
        }
        let here = self.catalog.manifest(id)?;
        for c in here.files.iter().filter_map(|f| f.content) {
            if self.catalog.holder(c)?.is_some_and(|h| h.ingest == id) {
                for (other_id, _) in self.catalog.occurrences_of(c)? {
                    if other_id != id.to_string()
                        && let Ok(oid) = other_id.parse()
                        && self
                            .catalog
                            .ingest(oid)?
                            .is_some_and(|r| r.state == "sealed")
                    {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    /// Removes a sealed ingest's bytes from this store (travel stores only: the caller checked
    /// that home holds every content at `SafeToFormat` or better). Journaled.
    pub fn reclaim(
        &mut self,
        id: IngestId,
        home_ingest: Option<IngestId>,
        level_at_home: tapelib_core::protection::Level,
    ) -> Result<()> {
        self.ensure_writable()?;
        let row = self.catalog.ingest(id)?.ok_or(Error::UnknownIngest(id))?;
        let dir = row.dir.ok_or(Error::WrongState {
            id,
            state: "not sealed",
            expected: "sealed",
        })?;
        // Copies held here that other sealed ingests of this store still point to must stay.
        // Contents this ingest only refers to (held by an earlier ingest) do not hold it back:
        // the same card ingested twice is reclaimed newest first.
        if !self.can_reclaim(id)? {
            return Err(Error::StillReferenced(id));
        }
        self.record(
            kind::RECLAIMED,
            &event::Reclaimed {
                ingest: id,
                home_ingest,
                level_at_home,
            },
        )?;
        let p = self.originals().join(&dir);
        seal::remove_tree(&p).map_err(io_at(&p))?;
        Ok(())
    }
}

impl tapelib_ports::Source for SealedIngestSource {
    fn kind(&self) -> &str {
        &self.kind
    }
    fn facts(&self) -> CarrierFacts {
        self.facts.clone()
    }
    fn read_only(&self) -> bool {
        true
    }
    fn present(&self) -> bool {
        self.files.iter().all(|(_, p)| p.exists())
    }
    fn walk(&self) -> io::Result<tapelib_ports::Walk> {
        let mut w = tapelib_ports::Walk::default();
        for (f, _) in &self.files {
            w.files.push(f.clone());
        }
        w.errors.clone_from(&self.unreadable);
        // Directories are implied by paths; account for files and errors only.
        w.accounting = WalkAccounting {
            walked: (w.files.len() + w.errors.len()) as u64,
            files: w.files.len() as u64,
            dirs: 0,
            symlinks: 0,
            errors: w.errors.len() as u64,
            excluded: 0,
        };
        Ok(w)
    }
    fn open(&self, path: &[u8]) -> io::Result<Box<dyn Read + Send>> {
        let (_, p) = self
            .files
            .iter()
            .find(|(f, _)| f.path == path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not in this ingest"))?;
        Ok(Box::new(File::open(p)?))
    }
    fn reread_uncached(&self, path: &[u8]) -> io::Result<tapelib_io::UncachedRead> {
        let (_, p) = self
            .files
            .iter()
            .find(|(f, _)| f.path == path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not in this ingest"))?;
        hash_uncached(p)
    }
}

impl Archive {
    /// Signs every hash list exported from now on (and exports + signs one now if writable).
    pub fn set_signing_key(&mut self, key: PathBuf) -> Result<()> {
        sign::public_of(&key)?;
        self.signing_key = Some(key);
        if self.read_only.is_none() {
            self.export_hash_list().map(|_| ())
        } else {
            Ok(())
        }
    }

    pub(crate) fn signing_key(&self) -> Option<&Path> {
        self.signing_key.as_deref()
    }
}

impl Archive {
    /// Observes every journaled event from now on (after it is durable and projected).
    pub fn on_event(&mut self, f: impl Fn(&tapelib_journal::Entry) + Send + 'static) {
        self.on_event = Some(Box::new(f));
    }

    /// Adds and/or removes hierarchical project tags on one or more contents (journaled).
    pub fn update_tags(&mut self, change: &event::TagChange) -> Result<event::TagChange> {
        let mut add = Vec::new();
        for t in &change.add {
            if let Some(norm) = tapelib_organize::tags::normalize_tag(t)
                && !add.contains(&norm)
            {
                add.push(norm);
            }
        }
        let mut remove = Vec::new();
        for t in &change.remove {
            if let Some(norm) = tapelib_organize::tags::normalize_tag(t)
                && !remove.contains(&norm)
            {
                remove.push(norm);
            }
        }
        let mut contents = change.contents.clone();
        contents.sort();
        contents.dedup();
        let normalized = event::TagChange {
            contents,
            add,
            remove,
        };
        if !normalized.contents.is_empty()
            && (!normalized.add.is_empty() || !normalized.remove.is_empty())
        {
            self.record(kind::TAGS, &normalized)?;
        }
        Ok(normalized)
    }
}

/// Opens the journal from `cp` and applies what follows to the catalog in the same walk.
fn open_journal(
    dir: &Path,
    catalog: &mut Catalog,
    cp: Option<&tapelib_journal::Checkpoint>,
) -> Result<(
    Journal,
    tapelib_journal::Recovery,
    std::result::Result<u64, tapelib_catalog::Error>,
)> {
    let mut ap = catalog.applier()?;
    let (journal, rec) = Journal::open_from(dir, cp, |e| {
        ap.apply(e);
        Ok(())
    })?;
    let applied = ap.finish(journal.last_seq());
    Ok((journal, rec, applied))
}
