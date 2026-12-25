//! File-copy replication to targets without ZFS (USB/offline disks, SMB shares): sealed
//! ingests are copied whole (files, MHL, manifest, `SEALED`), each file through a `.part` and
//! a rename, streaming-verified against its manifest BLAKE3 digest while copying, followed by
//! a verified hash-chained prefix of `journal/` and matching hash lists generated from that
//! exact pinned generation.
//!
//! A target never counts because of the copy: the verifier re-hashes it against the hash list
//! and only its report adds the location (Inv. 3, J6).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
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

use crate::{Error, Result, io_at};

const JOURNAL_GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default, Clone, Serialize)]
pub struct Report {
    pub copied_files: usize,
    pub copied_bytes: u64,
    pub present: usize,
    pub repaired_files: usize,
    pub ingests: usize,
    pub journal_files: usize,
    pub journal_entries: u64,
}

fn run_tmp_dir(dst_root: &Path) -> PathBuf {
    dst_root
        .join(".tapelib-replicate-tmp")
        .join(format!("pid-{}", std::process::id()))
}

fn temp_staging_path(dst_root: &Path, dir: &Path) -> PathBuf {
    let tmp_dir = run_tmp_dir(dst_root);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!(".{}-{seq}.part", std::process::id());
    if create_dir_all_durable(&tmp_dir).is_ok() {
        return tmp_dir.join(name);
    }
    dir.join(format!(".tapelib-tmp-{name}"))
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
///
/// When `expected_cid` is `Some(cid)`:
/// - Fast-skips only if `to` already exists, is read-only (`0o444`), has matching byte length
///   and mtime with a read-only `from`.
/// - If `to` exists otherwise (e.g. equal-size modified/writable destination file, or source
///   became writable), hashes `to` uncached first: if `to` already matches `cid`, preserves it
///   (restoring `0o444`) so a damaged source can never overwrite an intact backup copy.
/// - Otherwise streams `from` into `.part` while hashing BLAKE3 on the fly in one pass and
///   refuses to publish `to` unless the exact written bytes match `cid`.
fn copy_file_checked(
    dst_root: &Path,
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
                return Ok(());
            }
            // Destination exists with changed stat or permissions (or source became writable):
            // verify destination bytes first so we keep an intact copy or repair a damaged one.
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
            return Ok(());
        }
    }

    let dir = to.parent().unwrap_or(to);
    create_dir_all_durable(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let part = temp_staging_path(dst_root, dir);
    let _ = fs::remove_file(&part);

    let mut src = fs::File::open(from).map_err(|e| format!("{}: {e}", from.display()))?;
    let mut f = fs::File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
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
        // Fallback when `.tapelib-replicate-tmp` is on a different mount than `to` (EXDEV).
        let local_part = dir.join(format!(
            ".tapelib-part-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_file(&local_part);
        let mut s2 = fs::File::open(&part).map_err(|e| format!("{}: {e}", part.display()))?;
        let mut f2 =
            fs::File::create(&local_part).map_err(|e| format!("{}: {e}", local_part.display()))?;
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
        ".{}.{}.part",
        to.file_name().and_then(|n| n.to_str()).unwrap_or("x"),
        std::process::id()
    ));
    let _ = fs::remove_file(&part);
    let mut f = fs::File::create(&part).map_err(io_at(&part))?;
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

/// Validates and copies one sealed ingest directory with single-pass streaming BLAKE3 checks
/// against its `manifest.jsonl`. Never publishes `SEALED` unless every expected `Stored::Here`
/// payload file is present and verified.
fn copy_and_verify_ingest(
    dst: &Path,
    src_dir: &Path,
    rel: &str,
    r: &mut Report,
) -> std::result::Result<(), String> {
    if !src_dir.join("SEALED").is_file() {
        return Err(format!(
            "{rel}: missing SEALED marker at {}",
            src_dir.display()
        ));
    }
    let leaf = src_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{rel}: invalid directory name"))?;
    let id: IngestId = leaf
        .split_once('_')
        .and_then(|(_, i)| i.parse().ok())
        .ok_or_else(|| format!("{rel}: cannot parse ingest ID from {leaf}"))?;

    // Validate `SEALED`, `manifest.jsonl`, and `ascmhl/` metadata cheaply (no payload double-read).
    let (manifest, _, _) = crate::seal::validate_sealed_metadata(src_dir, id, rel, true)
        .map_err(|e| format!("{rel}: {e}"))?;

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

    // Verify every expected `Stored::Here` file exists on `src` (or is already intact on `dst`)
    // before touching any directories on `dst`.
    let files_root = src_dir.join("files");
    for (raw_rel, expected_cid) in &expected_payloads {
        let src_file = files_root.join(std::ffi::OsStr::from_bytes(raw_rel));
        if !src_file.is_file() {
            let dst_file = dst
                .join("originals")
                .join(rel)
                .join("files")
                .join(std::ffi::OsStr::from_bytes(raw_rel));
            let dst_ok = dst_file.is_file()
                && hash_uncached(&dst_file).is_ok_and(|h| h.digests.id == *expected_cid);
            if !dst_ok {
                return Err(format!(
                    "{rel}/files/{}: missing expected payload file",
                    String::from_utf8_lossy(raw_rel)
                ));
            }
        }
    }

    let dst_final_dir = dst.join("originals").join(rel);
    let already_sealed = dst_final_dir.join("SEALED").is_file();
    let dst_work_dir = if already_sealed {
        dst_final_dir.clone()
    } else {
        let parent = dst_final_dir.parent().unwrap_or(dst);
        parent.join(format!(".replicating-{}-{leaf}", std::process::id()))
    };
    if !already_sealed {
        let _ = crate::seal::remove_tree(&dst_work_dir);
    }

    let copy_res: std::result::Result<(), String> = (|| {
        // Preserve empty directories (e.g. `files/` on 100%-deduplicated imports).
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

        // Copy every non-`SEALED` file first, streaming-verifying all `files/` payloads against
        // `expected_payloads`; copy root `SEALED` marker LAST.
        let root_marker = src_dir.join("SEALED");
        files.sort_by_key(|f| *f == root_marker);
        for f in files {
            let expected_cid = f
                .strip_prefix(&files_root)
                .ok()
                .and_then(|p| expected_payloads.get(p.as_os_str().as_bytes()).copied());
            let sub = f.strip_prefix(src_dir).unwrap_or(&f);
            let target = dst_work_dir.join(sub);
            copy_file_checked(dst, &f, &target, expected_cid, r)
                .map_err(|e| format!("{rel}/{}: {e}", sub.display()))?;
        }
        Ok(())
    })();

    if let Err(why) = copy_res {
        if !already_sealed {
            let _ = crate::seal::remove_tree(&dst_work_dir);
        }
        return Err(why);
    }

    if !already_sealed {
        if dst_final_dir.exists() {
            let _ = crate::seal::remove_tree(&dst_final_dir);
        }
        fs::rename(&dst_work_dir, &dst_final_dir)
            .map_err(|e| format!("{rel}: publish {}: {e}", dst_final_dir.display()))?;
        if let Some(parent) = dst_final_dir.parent() {
            fsync_dir(parent).map_err(|e| format!("{rel}: fsync {}: {e}", parent.display()))?;
        }
    }

    // Ensure `dst` has `SEALED` only after every expected payload passed.
    r.ingests += 1;
    Ok(())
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
    /// `(relative path from archive root, verified line bytes)` in chronological order.
    files: Vec<(PathBuf, Vec<u8>)>,
    entries: u64,
    /// Sealed ingest directories (`ingests/<name>` or `imports/<name>`) active in this prefix
    /// (excluding travel ingests subsequently marked `ingest.reclaimed`).
    active_sealed_dirs: BTreeSet<String>,
}

/// Reads and verifies a consistent hash-chained prefix of `src/journal/` in memory without
/// writing to `dst` yet, so callers can ensure every sealed original referenced by the prefix
/// is durably copied to `dst` BEFORE publishing `dst/journal/`.
fn read_verified_journal(src: &Path, has_sealed_ingests: bool) -> Result<VerifiedJournal> {
    let src_jdir = src.join("journal");
    let files = list_journal_files(&src_jdir, has_sealed_ingests)?;
    let mut expected_seq = 1u64;
    let mut expected_prev = JOURNAL_GENESIS.to_owned();
    let mut sealed_by_ingest: BTreeMap<String, String> = BTreeMap::new();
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
                // Incomplete trailing line (live writer mid-append): stop cleanly at last complete entry.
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
            if parsed.kind == tapelib_core::event::kind::SEAL
                && let Some(dir) = parsed
                    .payload
                    .get("dir")
                    .and_then(serde_json::Value::as_str)
            {
                let key = parsed
                    .payload
                    .get("ingest")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(dir)
                    .to_owned();
                sealed_by_ingest.insert(key, dir.to_owned());
            } else if parsed.kind == tapelib_core::event::kind::RECLAIMED
                && let Some(ingest) = parsed
                    .payload
                    .get("ingest")
                    .and_then(serde_json::Value::as_str)
            {
                sealed_by_ingest.remove(ingest);
            }
            expected_prev = blake3::hash(line_bytes).to_hex().to_string();
            expected_seq += 1;
            verified_buf.extend_from_slice(&raw[cursor..=cursor + rel_end]);
            cursor += rel_end + 1;
            entries += 1;
        }
        if !verified_buf.is_empty() {
            let rel = path.strip_prefix(src).unwrap_or(path).to_path_buf();
            verified_files.push((rel, verified_buf));
        }
    }
    if has_sealed_ingests && entries == 0 {
        return Err(Error::BadPath(format!(
            "source journal at {} is missing or empty while sealed ingests exist",
            src_jdir.display()
        )));
    }
    Ok(VerifiedJournal {
        files: verified_files,
        entries,
        active_sealed_dirs: sealed_by_ingest.into_values().collect(),
    })
}

/// Ensures that if `dst/journal/` already exists, it is an exact byte-for-byte prefix of
/// `src_journal`. Refuses older or divergent source journals so replication can never roll back
/// or destroy backup history.
fn verify_dst_journal_is_prefix(dst: &Path, src_journal: &VerifiedJournal) -> Result<()> {
    let dst_jdir = dst.join("journal");
    if !dst_jdir.exists() {
        return Ok(());
    }
    let dst_journal = read_verified_journal(dst, false)?;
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

/// Replays `dst/journal/` into an ephemeral in-memory catalog to generate the exact `hashlist.b3`
/// and `hashlist.ids` matching the pinned generation just published to `dst`, immune to any
/// concurrent imports that happened on `src` while copying.
fn publish_generation_hash_lists(src: &Path, dst: &Path, r: &mut Report) -> Result<()> {
    let mut cat = tapelib_catalog::Catalog::open_in_memory()?;
    let jdir = dst.join("journal");
    if jdir.is_dir() {
        cat.catch_up(&jdir)?;
    }
    let mut rows = cat.sealed_stored_paths()?;
    if rows.is_empty() {
        rows = cat.sealed_contents()?;
    }
    let list = crate::fixity::format_hash_list(&rows);
    let ids = crate::fixity::format_hash_ids(&rows);

    let dst_fixity = dst.join("fixity");
    create_dir_all_durable(&dst_fixity).map_err(io_at(&dst_fixity))?;
    write_atomic_bytes(&dst_fixity.join("hashlist.b3"), list.as_bytes())?;
    write_atomic_bytes(&dst_fixity.join("hashlist.ids"), ids.as_bytes())?;
    r.copied_files += 2;
    r.copied_bytes += (list.len() + ids.len()) as u64;

    // Copy signatures ONLY if `src/fixity/hashlist.{b3,ids}` still match the exact generation we
    // generated (otherwise a concurrent import already advanced `src`, and copying `src`'s newer
    // `.minisig` would mismatch our pinned lists).
    let src_fixity = src.join("fixity");
    let sigs_match = fs::read(src_fixity.join("hashlist.b3")).is_ok_and(|b| b == list.as_bytes())
        && fs::read(src_fixity.join("hashlist.ids")).is_ok_and(|b| b == ids.as_bytes());
    for sig_file in [
        "hashlist.b3.minisig",
        "hashlist.ids.minisig",
        "hashlist.pub",
    ] {
        let from = src_fixity.join(sig_file);
        let to = dst_fixity.join(sig_file);
        if sigs_match && from.is_file() {
            let bytes = fs::read(&from).map_err(io_at(&from))?;
            write_atomic_bytes(&to, &bytes)?;
            r.copied_files += 1;
            r.copied_bytes += bytes.len() as u64;
        } else if !sigs_match && sig_file.ends_with(".minisig") && to.exists() {
            let _ = fs::remove_file(&to);
        }
    }
    Ok(())
}

/// Copies sealed ingests of `src` (an archive root) to `dst`, pinning a verified journal prefix
/// first and streaming-verifying every copied payload file against its manifest BLAKE3 digest.
///
/// Safety guarantees:
/// 1. Validates `src/journal/` AND verifies that an existing `dst/journal/` is an exact prefix
///    of `src/journal/` **before** modifying a single byte on `dst`.
/// 2. Pins the exact set of active sealed ingests from that journal prefix so concurrent imports
///    on `src` never produce mismatched originals vs hash lists.
/// 3. Streams each payload file in a single pass while verifying its BLAKE3 digest against
///    `manifest.jsonl`. Damaged or mid-copy-mutated ingests are skipped (never publishing
///    `SEALED` and never overwriting an intact destination copy) while all healthy ingests still
///    copy cleanly, and replication exits with an error naming every damaged ingest and path.
/// 4. Generates `dst/fixity/hashlist.{b3,ids}` directly from the pinned `dst/journal/` so every
///    successful replication publishes a self-consistent, drill-ready generation.
pub fn replicate(src: &Path, dst: &Path) -> Result<Report> {
    let mut r = Report::default();

    // 1. Cheap check for any SEALED dirs on `src` (no hashing yet).
    let mut has_any_sealed = false;
    for group in ["ingests", "imports"] {
        let g = src.join("originals").join(group);
        let Ok(rd) = fs::read_dir(&g) else { continue };
        if rd
            .flatten()
            .any(|e| e.path().is_dir() && e.path().join("SEALED").is_file())
        {
            has_any_sealed = true;
            break;
        }
    }

    // 2. Pin & verify `src/journal/` and check `dst/journal/` prefix compatibility BEFORE touching `dst`.
    let journal = read_verified_journal(src, has_any_sealed)?;
    verify_dst_journal_is_prefix(dst, &journal)?;

    // 3. Copy every active sealed ingest belonging to this pinned generation.
    //    Healthy ingests always copy cleanly; damaged ingests are skipped and named.
    let mut damaged: Vec<String> = Vec::new();
    for rel in &journal.active_sealed_dirs {
        let src_dir = src.join("originals").join(rel);
        if let Err(why) = copy_and_verify_ingest(dst, &src_dir, rel, &mut r) {
            damaged.push(why);
        }
    }

    // Clean up only this process's temp dir (and parent `.tapelib-replicate-tmp` if empty).
    let _ = fs::remove_dir_all(run_tmp_dir(dst));
    let _ = fs::remove_dir(dst.join(".tapelib-replicate-tmp"));

    if !damaged.is_empty() {
        return Err(Error::BadPath(format!(
            "replication copied {} healthy ingest(s) but skipped {} damaged ingest(s) (run `tape adopt-sealed` to salvage healthy copies on a fresh restore): {}",
            r.ingests,
            damaged.len(),
            damaged.join("; ")
        )));
    }

    // 4. Publish the pinned journal prefix only now that EVERY active ingest in this generation
    //    is durably verified on `dst`.
    for (rel, verified_buf) in &journal.files {
        let target = dst.join(rel);
        let already_same = fs::read(&target).is_ok_and(|existing| existing == *verified_buf);
        if already_same {
            r.present += 1;
        } else {
            write_atomic_bytes(&target, verified_buf)?;
            r.copied_bytes += verified_buf.len() as u64;
            r.copied_files += 1;
        }
        r.journal_files += 1;
    }
    r.journal_entries = journal.entries;

    // 5. Generate and publish matching hash lists from the exact pinned `dst/journal/`.
    publish_generation_hash_lists(src, dst, &mut r)?;
    Ok(r)
}
