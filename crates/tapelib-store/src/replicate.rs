//! Transactional file-copy replication with immutable generations and separate salvage
//! (ADR 0017, invariants I1, I2, I3, I7, I9, I11).
//!
//! - **Normal replication ([`DestinationWriter::replicate_from`], [`replicate`]):**
//!   Holds an exclusive non-blocking `flock` on `<dst>/.tapelib-replicate.lock`, stages new or
//!   unsealed ingests privately under `<dst>/staging/gen-<id>/`, verifies every manifest payload
//!   streaming in one pass, builds an immutable `<dst>/generations/<seq>/` containing
//!   `generation.json`, the pinned `journal/` prefix, `hashlist.b3`, `hashlist.ids`, and matching
//!   signatures, and atomically flips `<dst>/CURRENT` only once every file is durable. On ANY
//!   failure, `<dst>/CURRENT`, `<dst>/generations/`, and `<dst>/originals/` remain untouched at
//!   the previous committed generation.
//! - **Partial recovery ([`salvage`]):**
//!   Explicit operator-directed rescue of healthy `SEALED` ingests from a damaged archive into
//!   `<target>/salvage/originals/` for `tape adopt-sealed`, never modifying any committed
//!   generation.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::ingest::Stored;
use tapelib_io::durable::{create_dir_all_durable, fsync_dir};
use tapelib_io::hash_uncached;

use crate::generations::{
    CURRENT_FILE, CommittedGeneration, GENERATIONS_DIR, GenerationManifest, MANIFEST_FILE,
    format_gen_id, resolve_current,
};
use crate::{Error, Result, io_at};

const JOURNAL_GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const MAX_RETAINED_GENERATIONS: usize = 3;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default, Clone, Serialize)]
pub struct Report {
    pub copied_files: usize,
    pub copied_bytes: u64,
    pub present: usize,
    /// Files skipped on the metadata-only fast path (matching size, mtime, and read-only mode)
    /// without re-hashing; independent verification is still required before trusting the copy.
    pub metadata_skipped: usize,
    pub repaired_files: usize,
    pub ingests: usize,
    pub journal_files: usize,
    pub journal_entries: u64,
    /// Committed immutable generation ID published to `<dst>/CURRENT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
}

/// Output of explicit operator-directed partial salvage ([`salvage`]).
#[derive(Debug, Default, Clone, Serialize)]
pub struct SalvageReport {
    pub salvaged: Vec<String>,
    /// Partially salvaged ingests whose intact files were rescued into `salvage/partial/<rel>/`
    /// alongside a `loss.json` listing the damaged or missing paths.
    #[serde(default)]
    pub partial_ingests: Vec<String>,
    #[serde(default)]
    pub salvaged_partial_files: usize,
    #[serde(default)]
    pub lost_files: Vec<(String, String)>,
    /// Verified journal prefix entries salvaged into `salvage/journal/`.
    #[serde(default)]
    pub journal_entries: u64,
    pub skipped: Vec<(String, String)>,
    pub copied_files: usize,
    pub copied_bytes: u64,
}

/// Metadata written alongside rescued intact files in `salvage/partial/<group>/<leaf>/loss.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartialSalvageLoss {
    pub ingest: String,
    pub lost_files: Vec<(String, String)>,
    pub intact_files: usize,
}

/// Exclusive writer handle for a replication or salvage destination (I7).
///
/// Acquiring a [`DestinationWriter`] holds a non-blocking exclusive `flock` on
/// `<dst>/.tapelib-replicate.lock` for the lifetime of the handle so overlapping writers cannot
/// race or roll back a newer generation.
#[derive(Debug)]
pub struct DestinationWriter {
    dst: PathBuf,
    _lock: File,
}

impl DestinationWriter {
    /// Acquires exclusive writer ownership of `dst`.
    pub fn acquire(dst: &Path) -> Result<Self> {
        create_dir_all_durable(dst).map_err(io_at(dst))?;
        let lock_path = dst.join(".tapelib-replicate.lock");
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(io_at(&lock_path))?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| Error::Locked(lock_path))?;
        Ok(Self {
            dst: dst.to_owned(),
            _lock: lock,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.dst
    }

    /// Resolves the currently committed generation on this destination, if any.
    pub fn current(&self) -> Result<Option<CommittedGeneration>> {
        resolve_current(&self.dst).map_err(io_at(&self.dst))
    }

    /// Transactionally replicates `src` into a new immutable generation on `self.dst`.
    ///
    /// Preserves the previous committed generation on any error (I1, I2, I3).
    pub fn replicate_from(&mut self, src: &Path) -> Result<Report> {
        replicate_locked(src, &self.dst)
    }

    /// Explicitly rescues every intact `SEALED` ingest from a damaged `src` into
    /// `<dst>/salvage/originals/`, never touching `<dst>/CURRENT`, `<dst>/generations/`, or
    /// `<dst>/originals/` (I11).
    pub fn salvage_from(&mut self, src: &Path) -> Result<SalvageReport> {
        salvage_locked(src, &self.dst)
    }
}

/// Transactionally replicates `src` into a new immutable generation on `dst`.
pub fn replicate(src: &Path, dst: &Path) -> Result<Report> {
    DestinationWriter::acquire(dst)?.replicate_from(src)
}

/// Explicitly salvages healthy `SEALED` ingests from a damaged `src` into `dst/salvage/originals/`
/// without modifying any committed backup generation on `dst`.
pub fn salvage(src: &Path, dst: &Path) -> Result<SalvageReport> {
    DestinationWriter::acquire(dst)?.salvage_from(src)
}

fn new_staging_root(dst: &Path, prefix: &str) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    dst.join("staging")
        .join(format!("{prefix}-{}-{seq}", std::process::id()))
}

fn temp_part_path(stage_root: &Path, dir: &Path) -> PathBuf {
    let tmp_dir = stage_root.join("parts");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!(".{}-{seq}.part", std::process::id());
    if create_dir_all_durable(&tmp_dir).is_ok() {
        return tmp_dir.join(name);
    }
    dir.join(format!(".tapelib-tmp-{name}"))
}

fn cleanup_staging(dst: &Path, stage_root: &Path) {
    let _ = crate::seal::remove_tree(stage_root);
    let _ = fs::remove_dir(dst.join("staging"));
}

fn restore_ro_mode(from_meta: &fs::Metadata, to: &Path) {
    if from_meta.permissions().mode() & 0o222 == 0 {
        let mut p = from_meta.permissions();
        p.set_mode(0o444);
        let _ = fs::set_permissions(to, p);
    }
}

fn cleanup_legacy_part(from: &Path, to: &Path, dir: &Path) {
    if let Some(name) = to.file_name().and_then(|n| n.to_str()) {
        let legacy_name = format!(".{name}.part");
        let legacy_part = dir.join(&legacy_name);
        if legacy_part.is_file() && !from.with_file_name(&legacy_name).exists() {
            if let Ok(mut p) = fs::metadata(&legacy_part).map(|m| m.permissions()) {
                p.set_mode(0o644);
                let _ = fs::set_permissions(&legacy_part, p);
            }
            let _ = fs::remove_file(&legacy_part);
        }
    }
}

/// Copies a single file into `to` atomically via `.part` + fsync + rename.
fn copy_file_checked(
    stage_root: &Path,
    from: &Path,
    to: &Path,
    expected_cid: Option<ContentId>,
    r: &mut Report,
) -> std::result::Result<(), String> {
    let from_meta = fs::metadata(from).map_err(|e| format!("{}: {e}", from.display()))?;
    let src_len = from_meta.len();
    let src_ro = from_meta.permissions().mode() & 0o222 == 0;
    let src_mtime = from_meta.modified().ok();
    let mut replacing_bad_dst = false;

    if let Ok(dst_meta) = fs::metadata(to) {
        let dst_ro = dst_meta.permissions().mode() & 0o222 == 0;
        let dst_mtime = dst_meta.modified().ok();
        if let Some(cid) = expected_cid {
            if dst_meta.is_file()
                && dst_meta.len() == cid.size
                && dst_ro
                && src_ro
                && dst_mtime.is_some()
                && dst_mtime == src_mtime
            {
                r.present += 1;
                r.metadata_skipped += 1;
                return Ok(());
            }
            if dst_meta.is_file() && hash_uncached(to).is_ok_and(|h| h.digests.id == cid) {
                restore_ro_mode(&from_meta, to);
                r.present += 1;
                return Ok(());
            }
            replacing_bad_dst = true;
        } else if dst_meta.is_file()
            && dst_meta.len() == src_len
            && (!src_ro || dst_ro)
            && dst_mtime == src_mtime
        {
            restore_ro_mode(&from_meta, to);
            r.present += 1;
            r.metadata_skipped += 1;
            return Ok(());
        }
    }

    let dir = to.parent().unwrap_or(to);
    create_dir_all_durable(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let part = temp_part_path(stage_root, dir);
    let _ = fs::remove_file(&part);

    let mut src = File::open(from).map_err(|e| format!("{}: {e}", from.display()))?;
    let mut f = File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut written = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = src
            .read(&mut buf)
            .map_err(|e| format!("{}: {e}", from.display()))?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])
            .map_err(|e| format!("{}: {e}", part.display()))?;
        if expected_cid.is_some() {
            hasher.update(&buf[..n]);
        }
        written += n as u64;
    }

    if let Some(cid) = expected_cid {
        let got = ContentId {
            size: written,
            blake3: *hasher.finalize().as_bytes(),
        };
        if got != cid {
            drop(f);
            let _ = fs::remove_file(&part);
            return Err(format!("digest mismatch (expected {cid}, got {got})"));
        }
    }

    if let Some(m) = src_mtime {
        let _ = f.set_modified(m);
    }
    f.sync_all()
        .map_err(|e| format!("{}: {e}", part.display()))?;
    drop(f);

    if fs::rename(&part, to).is_err() {
        let local_part = dir.join(format!(
            ".tapelib-part-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_file(&local_part);
        let mut s2 = File::open(&part).map_err(|e| format!("{}: {e}", part.display()))?;
        let mut f2 =
            File::create(&local_part).map_err(|e| format!("{}: {e}", local_part.display()))?;
        std::io::copy(&mut s2, &mut f2).map_err(|e| format!("{}: {e}", local_part.display()))?;
        if let Some(m) = src_mtime {
            let _ = f2.set_modified(m);
        }
        f2.sync_all()
            .map_err(|e| format!("{}: {e}", local_part.display()))?;
        drop(f2);
        let _ = fs::remove_file(&part);
        fs::rename(&local_part, to).map_err(|e| format!("{}: {e}", to.display()))?;
    }
    restore_ro_mode(&from_meta, to);
    cleanup_legacy_part(from, to, dir);
    fsync_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    r.copied_files += 1;
    r.copied_bytes += written;
    if replacing_bad_dst {
        r.repaired_files += 1;
    }
    Ok(())
}

fn write_atomic_bytes(to: &Path, bytes: &[u8]) -> Result<()> {
    let dir = to.parent().unwrap_or(to);
    create_dir_all_durable(dir).map_err(io_at(dir))?;
    let part = dir.join(format!(
        ".{}.{}-{}.part",
        to.file_name().and_then(|n| n.to_str()).unwrap_or("x"),
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_file(&part);
    let mut f = File::create(&part).map_err(io_at(&part))?;
    f.write_all(bytes).map_err(io_at(&part))?;
    f.sync_all().map_err(io_at(&part))?;
    drop(f);
    fs::rename(&part, to).map_err(io_at(to))?;
    fsync_dir(dir).map_err(io_at(dir))?;
    Ok(())
}

fn walk_tree(dir: &Path, dirs_out: &mut Vec<PathBuf>, files_out: &mut Vec<PathBuf>) -> Result<()> {
    dirs_out.push(dir.to_owned());
    for e in fs::read_dir(dir).map_err(io_at(dir))? {
        let e = e.map_err(io_at(dir))?;
        let t = e.file_type().map_err(io_at(dir))?;
        if t.is_dir() {
            walk_tree(&e.path(), dirs_out, files_out)?;
        } else if t.is_file() {
            files_out.push(e.path());
        }
    }
    Ok(())
}

struct StagedIngest {
    work_dir: PathBuf,
    final_dir: PathBuf,
}

/// Validates and copies/stages one sealed ingest directory with single-pass streaming BLAKE3
/// checks against every `Stored::Here` entry in `manifest.jsonl`.
///
/// New or unsealed ingests are staged privately inside `stage_root/originals/<rel>` (never
/// visible under `dst/originals/` until the entire generation commits). If `src` is missing a
/// payload while an existing unsealed `dst/originals/<rel>` holds intact bytes, those bytes are
/// streaming-verified into the candidate so good backup data is never lost (I1).
fn stage_or_verify_ingest(
    stage_root: &Path,
    dst: &Path,
    src_dir: &Path,
    rel: &str,
    declared_lost: &BTreeSet<ContentId>,
    r: &mut Report,
) -> std::result::Result<Option<StagedIngest>, String> {
    let dst_final_dir = dst.join("originals").join(rel);
    let already_sealed = dst_final_dir.join("SEALED").is_file();

    let leaf = src_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{rel}: invalid directory name"))?;
    let id: IngestId = leaf
        .split_once('_')
        .and_then(|(_, i)| i.parse().ok())
        .ok_or_else(|| format!("{rel}: cannot parse ingest ID from {leaf}"))?;

    let manifest = match crate::seal::validate_sealed_metadata(src_dir, id, rel, true) {
        Ok((m, _, _)) => m,
        Err(src_err) => {
            if already_sealed
                && crate::seal::validate_sealed_tree(&dst_final_dir, id, rel, true).is_ok()
            {
                r.ingests += 1;
                return Ok(None);
            }
            return Err(format!("{rel}: {src_err}"));
        }
    };

    let mut expected_payloads: BTreeMap<Vec<u8>, ContentId> = BTreeMap::new();
    for mf in &manifest.files {
        if mf.stored == Some(Stored::Here)
            && let Some(cid) = mf.content
        {
            expected_payloads.insert(mf.path.clone(), cid);
        }
    }

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    walk_tree(src_dir, &mut dirs, &mut files).map_err(|e| format!("{rel}: {e}"))?;

    let files_root = src_dir.join("files");
    let dst_files_root = dst_final_dir.join("files");

    if already_sealed {
        for d in &dirs {
            let sub = d.strip_prefix(src_dir).unwrap_or(d);
            let target = if sub.as_os_str().is_empty() {
                dst_final_dir.clone()
            } else {
                dst_final_dir.join(sub)
            };
            create_dir_all_durable(&target)
                .map_err(|e| format!("{rel}: {}: {e}", target.display()))?;
        }
        for (raw_rel, &expected_cid) in &expected_payloads {
            let src_file = files_root.join(OsStr::from_bytes(raw_rel));
            let dst_file = dst_files_root.join(OsStr::from_bytes(raw_rel));
            if src_file.is_file() {
                match copy_file_checked(stage_root, &src_file, &dst_file, Some(expected_cid), r) {
                    Ok(()) => {}
                    Err(_) if declared_lost.contains(&expected_cid) => {}
                    Err(e) => {
                        return Err(format!(
                            "{rel}/files/{}: {e}",
                            String::from_utf8_lossy(raw_rel)
                        ));
                    }
                }
            } else if dst_file.is_file()
                && hash_uncached(&dst_file).is_ok_and(|h| h.digests.id == expected_cid)
            {
                if let Ok(m) = fs::metadata(&dst_file) {
                    let mut p = m.permissions();
                    p.set_mode(0o444);
                    let _ = fs::set_permissions(&dst_file, p);
                }
                r.present += 1;
            } else if declared_lost.contains(&expected_cid) {
                // Explicitly declared permanently lost via `content.lost`: skip copying.
            } else {
                return Err(format!(
                    "{rel}/files/{}: missing expected payload file",
                    String::from_utf8_lossy(raw_rel)
                ));
            }
        }
        let root_marker = src_dir.join("SEALED");
        files.sort_by_key(|f| *f == root_marker);
        for f in files {
            if f.strip_prefix(&files_root).is_ok() {
                continue;
            }
            let sub = f.strip_prefix(src_dir).unwrap_or(&f);
            let target = dst_final_dir.join(sub);
            copy_file_checked(stage_root, &f, &target, None, r)
                .map_err(|e| format!("{rel}/{}: {e}", sub.display()))?;
        }
        r.ingests += 1;
        return Ok(None);
    }

    // Stage privately inside `stage_root/originals/<rel>` (never touching `dst/originals/<rel>`).
    let dst_work_dir = stage_root.join("originals").join(rel);
    let _ = crate::seal::remove_tree(&dst_work_dir);

    let stage_res: std::result::Result<(), String> = (|| {
        for d in &dirs {
            let sub = d.strip_prefix(src_dir).unwrap_or(d);
            let target = if sub.as_os_str().is_empty() {
                dst_work_dir.clone()
            } else {
                dst_work_dir.join(sub)
            };
            create_dir_all_durable(&target)
                .map_err(|e| format!("{rel}: {}: {e}", target.display()))?;
        }
        create_dir_all_durable(&dst_work_dir.join("files"))
            .map_err(|e| format!("{rel}: {}: {e}", dst_work_dir.join("files").display()))?;

        let root_marker = src_dir.join("SEALED");
        for f in &files {
            if *f == root_marker || f.strip_prefix(&files_root).is_ok() {
                continue;
            }
            let sub = f.strip_prefix(src_dir).unwrap_or(f);
            let target = dst_work_dir.join(sub);
            copy_file_checked(stage_root, f, &target, None, r)
                .map_err(|e| format!("{rel}/{}: {e}", sub.display()))?;
        }

        for (raw_rel, &expected_cid) in &expected_payloads {
            let rel_os = OsStr::from_bytes(raw_rel);
            let src_file = files_root.join(rel_os);
            let existing_dst_file = dst_files_root.join(rel_os);
            let staged_file = dst_work_dir.join("files").join(rel_os);

            let src_res = if src_file.is_file() {
                copy_file_checked(stage_root, &src_file, &staged_file, Some(expected_cid), r)
            } else {
                Err("missing expected payload file".to_owned())
            };
            if let Err(src_why) = src_res {
                if existing_dst_file.is_file()
                    && copy_file_checked(
                        stage_root,
                        &existing_dst_file,
                        &staged_file,
                        Some(expected_cid),
                        r,
                    )
                    .is_ok()
                {
                    continue;
                }
                if declared_lost.contains(&expected_cid) {
                    // Explicitly declared permanently lost via `content.lost`: omit from staged
                    // payloads and record in `generation.json.declared_lost`.
                    continue;
                }
                return Err(format!(
                    "{rel}/files/{}: {src_why}",
                    String::from_utf8_lossy(raw_rel)
                ));
            }
        }

        for (raw_rel, &expected_cid) in &expected_payloads {
            if declared_lost.contains(&expected_cid) {
                continue;
            }
            let staged_file = dst_work_dir.join("files").join(OsStr::from_bytes(raw_rel));
            if !staged_file.is_file() {
                return Err(format!(
                    "{rel}/files/{}: missing from staged candidate",
                    String::from_utf8_lossy(raw_rel)
                ));
            }
        }

        copy_file_checked(
            stage_root,
            &root_marker,
            &dst_work_dir.join("SEALED"),
            None,
            r,
        )
        .map_err(|e| format!("{rel}/SEALED: {e}"))?;
        Ok(())
    })();

    if let Err(why) = stage_res {
        let _ = crate::seal::remove_tree(&dst_work_dir);
        return Err(why);
    }

    r.ingests += 1;
    Ok(Some(StagedIngest {
        work_dir: dst_work_dir,
        final_dir: dst_final_dir,
    }))
}

fn publish_staged_ingest(s: &StagedIngest) -> Result<()> {
    let parent = s.final_dir.parent().unwrap_or(&s.final_dir);
    create_dir_all_durable(parent).map_err(io_at(parent))?;
    let leaf = s
        .final_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ingest");
    if s.final_dir.exists() {
        let replaced = parent.join(format!(
            ".replaced-{}-{}-{leaf}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = crate::seal::remove_tree(&replaced);
        fs::rename(&s.final_dir, &replaced).map_err(io_at(&s.final_dir))?;
        if let Err(e) = fs::rename(&s.work_dir, &s.final_dir) {
            let _ = fs::rename(&replaced, &s.final_dir);
            return Err(io_at(&s.final_dir)(e));
        }
        fsync_dir(parent).map_err(io_at(parent))?;
        let _ = crate::seal::remove_tree(&replaced);
    } else {
        fs::rename(&s.work_dir, &s.final_dir).map_err(io_at(&s.final_dir))?;
        fsync_dir(parent).map_err(io_at(parent))?;
    }
    Ok(())
}

fn list_sealed_dirs(root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for group in ["ingests", "imports"] {
        let g = root.join("originals").join(group);
        let Ok(rd) = fs::read_dir(&g) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() && path.join("SEALED").is_file() {
                out.insert(format!("{group}/{name}"));
            }
        }
    }
    out
}

#[derive(Deserialize)]
struct JournalLineHeader {
    seq: u64,
    kind: String,
    prev: String,
    payload: serde_json::Value,
}

fn list_journal_files(journal_dir: &Path, has_sealed_ingests: bool) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let years = match fs::read_dir(journal_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !has_sealed_ingests => {
            return Ok(out);
        }
        Err(e) => return Err(io_at(journal_dir)(e)),
    };
    for y in years {
        let y = y.map_err(io_at(journal_dir))?.path();
        let name = y.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !(y.is_dir() && name.len() == 4 && name.bytes().all(|b| b.is_ascii_digit())) {
            continue;
        }
        for f in fs::read_dir(&y).map_err(io_at(&y))? {
            let f = f.map_err(io_at(&y))?.path();
            if f.extension().is_some_and(|e| e == "jsonl") {
                out.push(f);
            }
        }
    }
    out.sort();
    Ok(out)
}

struct VerifiedJournal {
    /// `(relative path below journal/, verified line bytes)` in chronological order, e.g. `2026/2026-12-25.jsonl`.
    files: Vec<(PathBuf, Vec<u8>)>,
    entries: u64,
    head_hash: String,
    active_sealed_dirs: BTreeSet<String>,
    all_journaled_sealed_dirs: BTreeSet<String>,
    open_ingests: BTreeSet<String>,
}

fn read_verified_journal_dir(jdir: &Path, has_sealed_ingests: bool) -> Result<VerifiedJournal> {
    let files = list_journal_files(jdir, has_sealed_ingests)?;
    let mut expected_seq = 1u64;
    let mut expected_prev = JOURNAL_GENESIS.to_owned();
    let mut sealed_by_ingest: BTreeMap<String, String> = BTreeMap::new();
    let mut all_journaled_sealed_dirs: BTreeSet<String> = BTreeSet::new();
    let mut open_ingests: BTreeSet<String> = BTreeSet::new();
    let mut verified_files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut entries = 0u64;

    for (file_idx, path) in files.iter().enumerate() {
        let is_last_file = file_idx + 1 == files.len();
        let raw = fs::read(path).map_err(io_at(path))?;
        let mut verified_buf = Vec::with_capacity(raw.len());
        let mut cursor = 0usize;
        let mut line_no = 0usize;
        while cursor < raw.len() {
            line_no += 1;
            let nl = raw[cursor..].iter().position(|&b| b == b'\n');
            let Some(rel_end) = nl else {
                if is_last_file {
                    break;
                }
                return Err(tapelib_journal::Error::Damaged {
                    file: path.clone(),
                    line: line_no,
                    seq: expected_seq,
                    reason: "missing trailing newline".into(),
                }
                .into());
            };
            let line_bytes = &raw[cursor..cursor + rel_end];
            let parsed: JournalLineHeader = match serde_json::from_slice(line_bytes) {
                Ok(p) => p,
                Err(e) if is_last_file && cursor + rel_end + 1 == raw.len() => {
                    let _ = e;
                    break;
                }
                Err(e) => {
                    return Err(tapelib_journal::Error::Damaged {
                        file: path.clone(),
                        line: line_no,
                        seq: expected_seq,
                        reason: format!("invalid JSON: {e}"),
                    }
                    .into());
                }
            };
            if parsed.seq != expected_seq || parsed.prev != expected_prev {
                return Err(tapelib_journal::Error::Damaged {
                    file: path.clone(),
                    line: line_no,
                    seq: expected_seq,
                    reason: format!("chain break (got seq {}, prev {})", parsed.seq, parsed.prev),
                }
                .into());
            }
            let ingest_key = parsed
                .payload
                .get("ingest")
                .and_then(serde_json::Value::as_str);
            match parsed.kind.as_str() {
                tapelib_core::event::kind::DETECTED
                | tapelib_core::event::kind::SCANNED
                | tapelib_core::event::kind::STAGED
                | tapelib_core::event::kind::VERIFIED => {
                    if let Some(id) = ingest_key {
                        open_ingests.insert(id.to_owned());
                    }
                }
                tapelib_core::event::kind::SEAL => {
                    if let Some(dir) = parsed
                        .payload
                        .get("dir")
                        .and_then(serde_json::Value::as_str)
                    {
                        let key = ingest_key.unwrap_or(dir).to_owned();
                        sealed_by_ingest.insert(key.clone(), dir.to_owned());
                        all_journaled_sealed_dirs.insert(dir.to_owned());
                        open_ingests.remove(&key);
                    }
                }
                tapelib_core::event::kind::RECLAIMED => {
                    if let Some(id) = ingest_key {
                        sealed_by_ingest.remove(id);
                        open_ingests.remove(id);
                    }
                }
                tapelib_core::event::kind::FAILED => {
                    if let Some(id) = ingest_key {
                        open_ingests.remove(id);
                    }
                }
                _ => {}
            }
            expected_prev = blake3::hash(line_bytes).to_hex().to_string();
            expected_seq += 1;
            verified_buf.extend_from_slice(&raw[cursor..=cursor + rel_end]);
            cursor += rel_end + 1;
            entries += 1;
        }
        if !verified_buf.is_empty() {
            let rel = path.strip_prefix(jdir).unwrap_or(path).to_path_buf();
            verified_files.push((rel, verified_buf));
        }
    }
    if has_sealed_ingests && entries == 0 {
        return Err(Error::BadPath(format!(
            "source journal at {} is missing or empty while sealed ingests exist",
            jdir.display()
        )));
    }
    Ok(VerifiedJournal {
        files: verified_files,
        entries,
        head_hash: expected_prev,
        active_sealed_dirs: sealed_by_ingest.into_values().collect(),
        all_journaled_sealed_dirs,
        open_ingests,
    })
}

fn verify_dst_journal_is_prefix(
    dst: &Path,
    prev_gen: Option<&CommittedGeneration>,
    src_journal: &VerifiedJournal,
) -> Result<()> {
    let dst_jdir = prev_gen.map_or_else(|| dst.join("journal"), CommittedGeneration::journal_dir);
    if !dst_jdir.exists() {
        return Ok(());
    }
    let dst_journal = read_verified_journal_dir(&dst_jdir, false)?;
    if dst_journal.entries == 0 && dst_journal.files.is_empty() {
        return Ok(());
    }
    if src_journal.entries < dst_journal.entries {
        return Err(Error::BadPath(format!(
            "refusing to roll back destination journal: destination has {} entries, source only has {}",
            dst_journal.entries, src_journal.entries
        )));
    }
    let src_map: BTreeMap<&Path, &[u8]> = src_journal
        .files
        .iter()
        .map(|(p, b)| (p.as_path(), b.as_slice()))
        .collect();
    for (idx, (dst_rel, dst_bytes)) in dst_journal.files.iter().enumerate() {
        let Some(&src_bytes) = src_map.get(dst_rel.as_path()) else {
            return Err(Error::BadPath(format!(
                "refusing to overwrite destination journal: {} exists on destination but not on source",
                dst_rel.display()
            )));
        };
        let is_last = idx + 1 == dst_journal.files.len();
        let ok = if is_last {
            src_bytes.starts_with(dst_bytes)
        } else {
            src_bytes == dst_bytes.as_slice()
        };
        if !ok {
            return Err(Error::BadPath(format!(
                "refusing to overwrite divergent destination journal at {}",
                dst_rel.display()
            )));
        }
    }
    Ok(())
}

#[derive(Default)]
struct FixitySnapshot {
    b3: Option<Vec<u8>>,
    ids: Option<Vec<u8>>,
    b3_sig: Option<Vec<u8>>,
    ids_sig: Option<Vec<u8>>,
    pub_key: Option<Vec<u8>>,
}

impl FixitySnapshot {
    fn capture_dir(dir: &Path) -> Self {
        Self {
            b3: fs::read(dir.join("hashlist.b3")).ok(),
            ids: fs::read(dir.join("hashlist.ids")).ok(),
            b3_sig: fs::read(dir.join("hashlist.b3.minisig")).ok(),
            ids_sig: fs::read(dir.join("hashlist.ids.minisig")).ok(),
            pub_key: fs::read(dir.join("hashlist.pub")).ok(),
        }
    }

    fn is_signed(&self, fallback_dir: &Path) -> bool {
        self.pub_key.is_some()
            || self.b3_sig.is_some()
            || self.ids_sig.is_some()
            || fallback_dir.join("hashlist.pub").is_file()
            || fallback_dir.join("hashlist.b3.minisig").is_file()
            || fallback_dir.join("hashlist.ids.minisig").is_file()
    }

    fn matching_signatures(
        &self,
        fallback_dir: &Path,
        list: &[u8],
        ids: &[u8],
    ) -> Option<(Vec<u8>, Vec<u8>, Option<Vec<u8>>)> {
        if self.b3.as_deref() == Some(list)
            && self.ids.as_deref() == Some(ids)
            && let (Some(bs), Some(is)) = (&self.b3_sig, &self.ids_sig)
        {
            return Some((bs.clone(), is.clone(), self.pub_key.clone()));
        }
        if fs::read(fallback_dir.join("hashlist.b3")).is_ok_and(|b| b == list)
            && fs::read(fallback_dir.join("hashlist.ids")).is_ok_and(|b| b == ids)
            && let (Ok(bs), Ok(is)) = (
                fs::read(fallback_dir.join("hashlist.b3.minisig")),
                fs::read(fallback_dir.join("hashlist.ids.minisig")),
            )
        {
            let pk = fs::read(fallback_dir.join("hashlist.pub"))
                .ok()
                .or_else(|| self.pub_key.clone());
            return Some((bs, is, pk));
        }
        None
    }
}

fn generate_pinned_hash_lists(
    stage_root: &Path,
    journal: &VerifiedJournal,
) -> Result<(String, String, BTreeSet<ContentId>)> {
    let mut cat = tapelib_catalog::Catalog::open_in_memory()?;
    if !journal.files.is_empty() {
        let scratch = stage_root.join("journal-eval");
        let _ = fs::remove_dir_all(&scratch);
        for (rel, bytes) in &journal.files {
            let p = scratch.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).map_err(io_at(parent))?;
            }
            fs::write(&p, bytes).map_err(io_at(&p))?;
        }
        let res = cat.catch_up(&scratch).map_err(Error::from);
        let _ = fs::remove_dir_all(&scratch);
        res?;
    }
    let declared_lost = cat.declared_losses()?;
    let mut rows = cat.sealed_stored_paths()?;
    if rows.is_empty() {
        rows = cat.sealed_contents()?;
    }
    rows.retain(|(c, _)| !declared_lost.contains(c));
    Ok((
        crate::fixity::format_hash_list(&rows),
        crate::fixity::format_hash_ids(&rows),
        declared_lost,
    ))
}

fn find_unjournaled_orphans(
    pre_sealed: &BTreeSet<String>,
    journal: &VerifiedJournal,
) -> (Vec<String>, bool) {
    let mut orphans = Vec::new();
    let mut all_in_flight = true;
    for rel in pre_sealed {
        if journal.all_journaled_sealed_dirs.contains(rel) {
            continue;
        }
        let id_str = rel
            .rsplit('/')
            .next()
            .and_then(|leaf| leaf.split_once('_'))
            .map(|(_, i)| i);
        if !id_str.is_some_and(|i| journal.open_ingests.contains(i)) {
            all_in_flight = false;
        }
        orphans.push(rel.clone());
    }
    (orphans, all_in_flight)
}

fn ensure_dir_following_symlink(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    create_dir_all_durable(dir).map_err(io_at(dir))
}

fn new_payload_staging_root(dst: &Path) -> Result<PathBuf> {
    let orig = dst.join("originals");
    ensure_dir_following_symlink(&orig)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = orig.join(format!(".staging-gen-{}-{seq}", std::process::id()));
    create_dir_all_durable(&root).map_err(io_at(&root))?;
    Ok(root)
}

fn new_meta_staging_root(dst: &Path) -> Result<PathBuf> {
    let gens = dst.join(GENERATIONS_DIR);
    ensure_dir_following_symlink(&gens)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = gens.join(format!(".staging-gen-{}-{seq}", std::process::id()));
    create_dir_all_durable(&root).map_err(io_at(&root))?;
    Ok(root)
}

fn prune_old_generations(dst: &Path, keep_a: &str, keep_b: Option<&str>) {
    let gens_dir = dst.join(GENERATIONS_DIR);
    let Ok(rd) = fs::read_dir(&gens_dir) else {
        return;
    };
    let mut seqs: Vec<(u64, String, PathBuf)> = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if path.is_dir()
            && let Some(seq) = crate::generations::parse_gen_seq(name)
        {
            seqs.push((seq, name.to_owned(), path));
        }
    }
    seqs.sort_by_key(|(s, _, _)| *s);
    if seqs.len() <= MAX_RETAINED_GENERATIONS {
        return;
    }
    let remove_count = seqs.len() - MAX_RETAINED_GENERATIONS;
    for (_, name, path) in seqs.into_iter().take(remove_count) {
        if name == keep_a || keep_b == Some(name.as_str()) {
            continue;
        }
        let _ = crate::seal::remove_tree(&path);
    }
}

fn update_convenience_mirrors(
    dst: &Path,
    journal: &VerifiedJournal,
    list: &str,
    ids: &str,
    sigs: Option<&(Vec<u8>, Vec<u8>, Option<Vec<u8>>)>,
    r: &mut Report,
) -> Result<()> {
    for (rel, verified_buf) in &journal.files {
        let target = dst.join("journal").join(rel);
        let already_same = fs::read(&target).is_ok_and(|existing| existing == *verified_buf);
        if already_same {
            r.present += 1;
        } else {
            write_atomic_bytes(&target, verified_buf)?;
            r.copied_bytes += verified_buf.len() as u64;
            r.copied_files += 1;
        }
    }

    let dst_fixity = dst.join("fixity");
    ensure_dir_following_symlink(&dst_fixity)?;
    let b3_target = dst_fixity.join("hashlist.b3");
    if fs::read(&b3_target).ok().as_deref() != Some(list.as_bytes()) {
        write_atomic_bytes(&b3_target, list.as_bytes())?;
        r.copied_files += 1;
        r.copied_bytes += list.len() as u64;
    }
    let ids_target = dst_fixity.join("hashlist.ids");
    if fs::read(&ids_target).ok().as_deref() != Some(ids.as_bytes()) {
        write_atomic_bytes(&ids_target, ids.as_bytes())?;
        r.copied_files += 1;
        r.copied_bytes += ids.len() as u64;
    }

    if let Some((b3_sig, ids_sig, pub_key)) = sigs {
        write_atomic_bytes(&dst_fixity.join("hashlist.b3.minisig"), b3_sig)?;
        write_atomic_bytes(&dst_fixity.join("hashlist.ids.minisig"), ids_sig)?;
        r.copied_files += 2;
        r.copied_bytes += (b3_sig.len() + ids_sig.len()) as u64;
        if let Some(pk) = pub_key {
            write_atomic_bytes(&dst_fixity.join("hashlist.pub"), pk)?;
            r.copied_files += 1;
            r.copied_bytes += pk.len() as u64;
        }
    } else {
        for sig in ["hashlist.b3.minisig", "hashlist.ids.minisig"] {
            let p = dst_fixity.join(sig);
            if p.exists() {
                let _ = fs::remove_file(&p);
            }
        }
    }
    Ok(())
}

fn replicate_locked(src: &Path, dst: &Path) -> Result<Report> {
    let mut r = Report::default();

    // 1. Resolve source generation (if replicating from a generation-based disk) or primary tree.
    let src_gen = resolve_current(src).map_err(io_at(src))?;
    if let Some(cg) = &src_gen {
        // Strictly validate committed generation's journal count + head hash before reading.
        cg.verify_journal().map_err(io_at(&cg.dir))?;
        // Divergence guard: refuse if `src` has BOTH `CURRENT` AND extra sealed ingests or a
        // longer live root journal (an unpromoted restored archive).
        let declared = cg.ingest_set();
        let live_sealed = list_sealed_dirs(src);
        let extra: Vec<String> = live_sealed.difference(&declared).cloned().collect();
        if !extra.is_empty() {
            return Err(Error::BadPath(format!(
                "source has {} SEALED ingest(s) outside CURRENT generation {} ({}); open or promote the archive before replicating",
                extra.len(),
                cg.manifest.id,
                extra.join(", ")
            )));
        }
        let root_jdir = src.join("journal");
        if root_jdir.is_dir()
            && let Ok((live_n, _)) = crate::generations::verify_journal_dir_strict(&root_jdir)
            && live_n > cg.manifest.journal_entries
        {
            return Err(Error::BadPath(format!(
                "source root journal ({live_n} entries) is ahead of CURRENT generation {} ({} entries); promote the restored archive before replicating",
                cg.manifest.id, cg.manifest.journal_entries
            )));
        }
    }

    let src_jdir = src_gen
        .as_ref()
        .map_or_else(|| src.join("journal"), CommittedGeneration::journal_dir);
    let src_fixity_dir = src_gen
        .as_ref()
        .map_or_else(|| src.join("fixity"), |g| g.dir.clone());

    let pre_sealed = if let Some(g) = &src_gen {
        g.ingest_set()
    } else {
        list_sealed_dirs(src)
    };
    let has_any_sealed = !pre_sealed.is_empty();

    // 2. Pin & verify `src` journal and capture its matching `fixity` signatures immediately.
    let mut journal = read_verified_journal_dir(&src_jdir, has_any_sealed)?;
    if let Some(cg) = &src_gen
        && (journal.entries != cg.manifest.journal_entries
            || journal.head_hash != cg.manifest.journal_head_hash)
    {
        return Err(Error::BadPath(format!(
            "committed generation {} journal mismatch (expected {} entries / {}, got {} / {})",
            cg.manifest.id,
            cg.manifest.journal_entries,
            cg.manifest.journal_head_hash,
            journal.entries,
            journal.head_hash
        )));
    }
    let mut fixity_snap = FixitySnapshot::capture_dir(&src_fixity_dir);

    // 3. Verify `dst` continuity BEFORE anything else so a rollback attempt is always refused
    //    with a clear rollback error (I3).
    let prev_gen = resolve_current(dst).map_err(io_at(dst))?;
    verify_dst_journal_is_prefix(dst, prev_gen.as_ref(), &journal)?;

    // 4. Reconcile pre-existing `SEALED` dirs on `src` against the pinned journal prefix.
    let (mut orphans, all_in_flight) = find_unjournaled_orphans(&pre_sealed, &journal);
    if !orphans.is_empty() && all_in_flight {
        std::thread::sleep(std::time::Duration::from_millis(50));
        journal = read_verified_journal_dir(&src_jdir, has_any_sealed)?;
        fixity_snap = FixitySnapshot::capture_dir(&src_fixity_dir);
        (orphans, _) = find_unjournaled_orphans(&pre_sealed, &journal);
    }
    if !orphans.is_empty() {
        return Err(Error::BadPath(format!(
            "source has {} unjournaled SEALED ingest(s) ({}); run `tape adopt-sealed` on source before replicating",
            orphans.len(),
            orphans.join(", ")
        )));
    }

    // 5. Create private staging roots on their OWN target filesystems so every directory rename
    //    is strictly same-filesystem (EXDEV-free across separate datasets/mounts!).
    let meta_stage = new_meta_staging_root(dst)?;
    let (list, ids, declared_lost) = match generate_pinned_hash_lists(&meta_stage, &journal) {
        Ok(triple) => triple,
        Err(e) => {
            let _ = crate::seal::remove_tree(&meta_stage);
            return Err(e);
        }
    };
    let sigs = fixity_snap.matching_signatures(&src_fixity_dir, list.as_bytes(), ids.as_bytes());
    if sigs.is_none() && fixity_snap.is_signed(&src_fixity_dir) {
        let _ = crate::seal::remove_tree(&meta_stage);
        return Err(Error::BadPath(
            "signed source archive advanced concurrently; matching hashlist signatures are unavailable for this pinned generation — retry replication".into(),
        ));
    }

    let payload_stage = match new_payload_staging_root(dst) {
        Ok(p) => p,
        Err(e) => {
            let _ = crate::seal::remove_tree(&meta_stage);
            return Err(e);
        }
    };

    // 6. Stage/verify every pinned ingest privately inside `payload_stage` (on the originals FS).
    let mut staged: Vec<StagedIngest> = Vec::new();
    let mut damaged: Vec<String> = Vec::new();
    for rel in &journal.active_sealed_dirs {
        let orig_dir = src.join("originals").join(rel);
        match stage_or_verify_ingest(&payload_stage, dst, &orig_dir, rel, &declared_lost, &mut r) {
            Ok(Some(s)) => staged.push(s),
            Ok(None) => {}
            Err(why) => damaged.push(why),
        }
    }

    if !damaged.is_empty() {
        // Strict transactional rollback (I1, I2, I3): discard candidate staging and leave
        // `dst/CURRENT`, `dst/generations/`, and `dst/originals/` completely untouched.
        let _ = crate::seal::remove_tree(&payload_stage);
        let _ = crate::seal::remove_tree(&meta_stage);
        return Err(Error::BadPath(format!(
            "replication aborted without modifying destination ({} damaged ingest(s); run `tape salvage` for partial recovery): {}",
            damaged.len(),
            damaged.join("; ")
        )));
    }

    // 7. Re-verify `dst/CURRENT` and continuity right before publication.
    let current_check = resolve_current(dst).map_err(io_at(dst))?;
    if current_check.as_ref().map(|g| &g.manifest.id) != prev_gen.as_ref().map(|g| &g.manifest.id) {
        let _ = crate::seal::remove_tree(&payload_stage);
        let _ = crate::seal::remove_tree(&meta_stage);
        return Err(Error::BadPath(
            "destination CURRENT generation changed concurrently during replication".into(),
        ));
    }
    verify_dst_journal_is_prefix(dst, prev_gen.as_ref(), &journal)?;

    // Idempotent no-op check: if `prev_gen` already represents this exact journal head, ingest
    // set, and signing state with zero newly staged or repaired files, avoid minting redundant
    // duplicate generations; just ensure convenience mirrors are healthy.
    let signed = sigs.is_some();
    let active_vec: Vec<String> = journal.active_sealed_dirs.iter().cloned().collect();
    let declared_lost_vec: Vec<ContentId> = declared_lost.iter().copied().collect();
    if let Some(prev) = &prev_gen
        && staged.is_empty()
        && r.copied_files == 0
        && r.repaired_files == 0
        && prev.manifest.journal_entries == journal.entries
        && prev.manifest.journal_head_hash == journal.head_hash
        && prev.manifest.ingests == active_vec
        && prev.manifest.signed == signed
        && prev.manifest.declared_lost == declared_lost_vec
    {
        r.journal_files = journal.files.len();
        r.journal_entries = journal.entries;
        r.generation = Some(prev.manifest.id.clone());
        let mirror_res =
            update_convenience_mirrors(dst, &journal, &list, &ids, sigs.as_ref(), &mut r);
        let _ = crate::seal::remove_tree(&payload_stage);
        let _ = crate::seal::remove_tree(&meta_stage);
        mirror_res?;
        return Ok(r);
    }

    // 8. Build the complete immutable candidate generation directory inside `meta_stage/generation`
    //    (on the generations FS).
    let next_seq = prev_gen.as_ref().map_or(1, |g| g.manifest.seq + 1);
    let gen_id = format_gen_id(next_seq);
    let cand_gen_dir = meta_stage.join("generation");
    let cand_jdir = cand_gen_dir.join("journal");
    create_dir_all_durable(&cand_jdir).map_err(io_at(&cand_jdir))?;

    for (rel, verified_buf) in &journal.files {
        let target = cand_jdir.join(rel);
        write_atomic_bytes(&target, verified_buf)?;
        r.journal_files += 1;
    }
    r.journal_entries = journal.entries;

    write_atomic_bytes(&cand_gen_dir.join("hashlist.b3"), list.as_bytes())?;
    write_atomic_bytes(&cand_gen_dir.join("hashlist.ids"), ids.as_bytes())?;
    if let Some((ref b3_sig, ref ids_sig, ref pub_key)) = sigs {
        write_atomic_bytes(&cand_gen_dir.join("hashlist.b3.minisig"), b3_sig)?;
        write_atomic_bytes(&cand_gen_dir.join("hashlist.ids.minisig"), ids_sig)?;
        if let Some(pk) = pub_key {
            write_atomic_bytes(&cand_gen_dir.join("hashlist.pub"), pk)?;
        }
    }

    let manifest = GenerationManifest {
        schema: 1,
        id: gen_id.clone(),
        seq: next_seq,
        prev: prev_gen.as_ref().map(|g| g.manifest.id.clone()),
        created_at: jiff::Timestamp::now().to_string(),
        journal_entries: journal.entries,
        journal_head_hash: journal.head_hash.clone(),
        ingests: active_vec,
        signed,
        hashlist_b3_blake3: blake3::hash(list.as_bytes()).to_hex().to_string(),
        hashlist_ids_blake3: blake3::hash(ids.as_bytes()).to_hex().to_string(),
        declared_lost: declared_lost_vec,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| Error::BadPath(format!("serialize generation.json: {e}")))?;
    write_atomic_bytes(&cand_gen_dir.join(MANIFEST_FILE), &manifest_bytes)?;

    // 9. Publish staged ingests into `dst/originals/` (same-FS rollback-safe rename).
    for s in &staged {
        publish_staged_ingest(s)?;
    }

    // 10. Publish immutable generation directory `dst/generations/<gen_id>` (same-FS rename) and
    //     atomically flip `dst/CURRENT` — the single commit point for the entire generation!
    let gens_dir = dst.join(GENERATIONS_DIR);
    let final_gen_dir = gens_dir.join(&gen_id);
    if final_gen_dir.exists() {
        let _ = crate::seal::remove_tree(&final_gen_dir);
    }
    fs::rename(&cand_gen_dir, &final_gen_dir).map_err(io_at(&final_gen_dir))?;
    fsync_dir(&gens_dir).map_err(io_at(&gens_dir))?;

    write_atomic_bytes(&dst.join(CURRENT_FILE), format!("{gen_id}\n").as_bytes())?;
    prune_old_generations(
        dst,
        &gen_id,
        prev_gen.as_ref().map(|g| g.manifest.id.as_str()),
    );

    let _ = crate::seal::remove_tree(&payload_stage);
    let _ = crate::seal::remove_tree(&meta_stage);

    // 11. Refresh convenience mirrors (`dst/journal/` and `dst/fixity/`) from the just-committed
    //     generation. Authoritative readers (`verifier`, `restore-drill`, `rebuild-catalog`,
    //     `replicate`) read directly from `CURRENT -> generations/<gen_id>/`.
    if let Err(e) = update_convenience_mirrors(dst, &journal, &list, &ids, sigs.as_ref(), &mut r) {
        return Err(Error::BadPath(format!(
            "generation {gen_id} committed to CURRENT, but convenience mirror update failed ({e}); authoritative generation {gen_id} is intact"
        )));
    }

    r.generation = Some(gen_id);
    Ok(r)
}

#[derive(Deserialize)]
struct SalvageJournalLine {
    seq: u64,
    prev: String,
}

fn salvage_journal_prefix(src: &Path, dst: &Path) -> Result<u64> {
    let src_jdir = resolve_current(src)
        .ok()
        .flatten()
        .map_or_else(|| src.join("journal"), |cg| cg.journal_dir());
    let mut files = Vec::new();
    if let Ok(rd) = fs::read_dir(&src_jdir) {
        for y in rd.flatten() {
            let yp = y.path();
            let name = yp.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !(yp.is_dir() && name.len() == 4 && name.bytes().all(|b| b.is_ascii_digit())) {
                continue;
            }
            if let Ok(fdir) = fs::read_dir(&yp) {
                for f in fdir.flatten() {
                    let fp = f.path();
                    if fp.extension().is_some_and(|e| e == "jsonl") {
                        files.push(fp);
                    }
                }
            }
        }
    }
    files.sort();

    let mut expected_seq = 1u64;
    let mut prev_hash = JOURNAL_GENESIS.to_owned();
    let mut salvaged_files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut stopped = false;

    for f in files {
        if stopped {
            break;
        }
        let Ok(raw) = fs::read(&f) else {
            break;
        };
        let mut valid_buf = Vec::new();
        for chunk in raw.split_inclusive(|&b| b == b'\n') {
            let trimmed = chunk.strip_suffix(b"\n").unwrap_or(chunk);
            if trimmed.is_empty() {
                continue;
            }
            if !chunk.ends_with(b"\n") {
                stopped = true;
                break;
            }
            let Ok(hdr) = serde_json::from_slice::<SalvageJournalLine>(trimmed) else {
                stopped = true;
                break;
            };
            if hdr.seq != expected_seq || hdr.prev != prev_hash {
                stopped = true;
                break;
            }
            prev_hash = blake3::hash(trimmed).to_hex().to_string();
            expected_seq += 1;
            valid_buf.extend_from_slice(chunk);
        }
        if !valid_buf.is_empty()
            && let Ok(rel) = f.strip_prefix(&src_jdir)
        {
            salvaged_files.push((rel.to_owned(), valid_buf));
        }
    }

    let entries = expected_seq - 1;
    if entries > 0 {
        let dst_jdir = dst.join("salvage/journal");
        create_dir_all_durable(&dst_jdir).map_err(io_at(&dst_jdir))?;
        for (rel, bytes) in salvaged_files {
            write_atomic_bytes(&dst_jdir.join(rel), &bytes)?;
        }
    }
    Ok(entries)
}

fn salvage_locked(src: &Path, dst: &Path) -> Result<SalvageReport> {
    let mut out = SalvageReport::default();
    let stage_root = new_staging_root(dst, "salvage");
    create_dir_all_durable(&stage_root).map_err(io_at(&stage_root))?;

    // Preserve the longest verified hash-chained prefix of the source journal so history is not
    // lost when salvaging from a damaged archive.
    out.journal_entries = salvage_journal_prefix(src, dst)?;

    let mut copy_r = Report::default();
    let sealed = list_sealed_dirs(src);
    for rel in sealed {
        let src_dir = src.join("originals").join(&rel);
        let work_dir = stage_root.join("originals").join(&rel);
        let leaf = src_dir.file_name().and_then(|n| n.to_str()).unwrap_or(&rel);
        let Some(id) = leaf
            .split_once('_')
            .and_then(|(_, i)| i.parse::<IngestId>().ok())
        else {
            out.skipped
                .push((rel, "cannot parse ingest ID from directory name".into()));
            continue;
        };
        let (manifest, meta_ok, meta_err) =
            match crate::seal::validate_sealed_metadata(&src_dir, id, &rel, true) {
                Ok((m, _, _)) => (m, true, None),
                Err(e) => match fs::read(src_dir.join("manifest.jsonl"))
                    .ok()
                    .and_then(|raw| crate::seal::parse_manifest_jsonl(id, &raw).ok())
                {
                    Some(m) => (m, false, Some(e.to_string())),
                    None => {
                        out.skipped.push((rel, e.to_string()));
                        continue;
                    }
                },
            };
        let mut expected_payloads: BTreeMap<Vec<u8>, ContentId> = BTreeMap::new();
        for mf in &manifest.files {
            if mf.stored == Some(Stored::Here)
                && let Some(cid) = mf.content
            {
                expected_payloads.insert(mf.path.clone(), cid);
            }
        }
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        if let Err(e) = walk_tree(&src_dir, &mut dirs, &mut files) {
            out.skipped.push((rel, e.to_string()));
            continue;
        }
        let files_root = src_dir.join("files");
        let root_marker = src_dir.join("SEALED");
        let _ = crate::seal::remove_tree(&work_dir);
        if let Err(e) = create_dir_all_durable(&work_dir.join("files")) {
            out.skipped.push((rel, e.to_string()));
            continue;
        }

        // Copy every intact `Stored::Here` file individually (verified by uncached BLAKE3),
        // tracking any damaged or missing files instead of discarding healthy siblings.
        let mut intact_files = 0usize;
        let mut ingest_losses: Vec<(String, String)> = Vec::new();
        for (raw_rel, &expected_cid) in &expected_payloads {
            let rel_os = OsStr::from_bytes(raw_rel);
            let src_file = files_root.join(rel_os);
            let dst_file = work_dir.join("files").join(rel_os);
            let display = String::from_utf8_lossy(raw_rel).into_owned();
            if !src_file.is_file() {
                ingest_losses.push((display, "missing payload file".into()));
                continue;
            }
            if let Some(parent) = dst_file.parent()
                && let Err(e) = create_dir_all_durable(parent)
            {
                ingest_losses.push((display, e.to_string()));
                continue;
            }
            match copy_file_checked(
                &stage_root,
                &src_file,
                &dst_file,
                Some(expected_cid),
                &mut copy_r,
            ) {
                Ok(()) => intact_files += 1,
                Err(why) => {
                    let _ = fs::remove_file(&dst_file);
                    ingest_losses.push((display, why));
                }
            }
        }

        if ingest_losses.is_empty() && meta_ok {
            let full_meta: std::result::Result<(), String> = (|| {
                for d in &dirs {
                    let sub = d.strip_prefix(&src_dir).unwrap_or(d);
                    let target = if sub.as_os_str().is_empty() {
                        work_dir.clone()
                    } else {
                        work_dir.join(sub)
                    };
                    create_dir_all_durable(&target)
                        .map_err(|e| format!("{}: {e}", target.display()))?;
                }
                for f in &files {
                    if *f == root_marker || f.strip_prefix(&files_root).is_ok() {
                        continue;
                    }
                    let sub = f.strip_prefix(&src_dir).unwrap_or(f);
                    copy_file_checked(&stage_root, f, &work_dir.join(sub), None, &mut copy_r)?;
                }
                copy_file_checked(
                    &stage_root,
                    &root_marker,
                    &work_dir.join("SEALED"),
                    None,
                    &mut copy_r,
                )?;
                Ok(())
            })();
            match full_meta {
                Ok(()) => {
                    let target = dst.join("salvage").join("originals").join(&rel);
                    let parent = target.parent().unwrap_or(dst);
                    create_dir_all_durable(parent).map_err(io_at(parent))?;
                    if target.exists() {
                        let _ = crate::seal::remove_tree(&target);
                    }
                    fs::rename(&work_dir, &target).map_err(io_at(&target))?;
                    fsync_dir(parent).map_err(io_at(parent))?;
                    out.salvaged.push(rel);
                    continue;
                }
                Err(why) => {
                    ingest_losses.push(("<metadata>".into(), why));
                }
            }
        }

        if intact_files > 0 {
            if let Some(merr) = meta_err {
                ingest_losses.push(("<metadata>".into(), merr));
            }
            for meta_name in ["manifest.jsonl", "report.json"] {
                let sf = src_dir.join(meta_name);
                if sf.is_file() {
                    let _ = copy_file_checked(
                        &stage_root,
                        &sf,
                        &work_dir.join(meta_name),
                        None,
                        &mut copy_r,
                    );
                }
            }
            let loss_doc = PartialSalvageLoss {
                ingest: id.to_string(),
                lost_files: ingest_losses.clone(),
                intact_files,
            };
            let loss_bytes = serde_json::to_vec_pretty(&loss_doc)
                .map_err(|e| Error::BadPath(format!("serialize loss.json: {e}")))?;
            write_atomic_bytes(&work_dir.join("loss.json"), &loss_bytes)?;
            let target = dst.join("salvage").join("partial").join(&rel);
            let parent = target.parent().unwrap_or(dst);
            create_dir_all_durable(parent).map_err(io_at(parent))?;
            if target.exists() {
                let _ = crate::seal::remove_tree(&target);
            }
            fs::rename(&work_dir, &target).map_err(io_at(&target))?;
            fsync_dir(parent).map_err(io_at(parent))?;
            for (path, why) in ingest_losses {
                out.lost_files.push((format!("{rel}/files/{path}"), why));
            }
            out.salvaged_partial_files += intact_files;
            out.partial_ingests.push(rel);
        } else {
            let _ = crate::seal::remove_tree(&work_dir);
            let why = ingest_losses
                .into_iter()
                .map(|(p, w)| format!("{p}: {w}"))
                .collect::<Vec<_>>()
                .join("; ");
            out.skipped.push((
                rel,
                if why.is_empty() {
                    meta_err.unwrap_or_else(|| "no intact payloads found".into())
                } else {
                    why
                },
            ));
        }
    }

    cleanup_staging(dst, &stage_root);
    out.copied_files = copy_r.copied_files;
    out.copied_bytes = copy_r.copied_bytes;
    Ok(out)
}
