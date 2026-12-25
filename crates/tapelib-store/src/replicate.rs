//! File-copy replication to targets without ZFS (USB/offline disks, SMB shares): sealed
//! ingests are copied whole (files, MHL, manifest, `SEALED`), each file through a `.part` and
//! a rename, followed by a verified hash-chained prefix of `journal/` covering every copied
//! ingest, and the hash lists. A target never counts because of the copy: the verifier
//! re-hashes it against the hash list and only its report adds the location (Inv. 3, J6).
//! Files already present with the same size are left alone; the verify pass judges them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tapelib_io::durable::{create_dir_all_durable, fsync_dir};

use crate::{Error, Result, io_at};

const JOURNAL_GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default, Clone, Serialize)]
pub struct Report {
    pub copied_files: usize,
    pub copied_bytes: u64,
    pub present: usize,
    pub ingests: usize,
    pub journal_files: usize,
    pub journal_entries: u64,
}

fn temp_staging_path(dst_root: &Path, dir: &Path) -> PathBuf {
    let tmp_dir = dst_root.join(".tapelib-replicate-tmp");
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

fn copy_file(dst_root: &Path, from: &Path, to: &Path, r: &mut Report) -> Result<()> {
    let from_meta = fs::metadata(from).map_err(io_at(from))?;
    let len = from_meta.len();
    if fs::metadata(to).is_ok_and(|m| m.len() == len) {
        restore_ro_mode(&from_meta, to);
        r.present += 1;
        return Ok(());
    }
    let dir = to.parent().unwrap_or(to);
    create_dir_all_durable(dir).map_err(io_at(dir))?;
    let part = temp_staging_path(dst_root, dir);
    // Not `fs::copy`: it gives the temp file the original's read-only mode, and an interrupted
    // copy then leaves a read-only temp file the next run cannot overwrite (a Samba share enforces
    // that even for root). Our own handle stays writable, sets mtime, renames into place, and then
    // restores read-only mode on the final destination.
    let _ = fs::remove_file(&part);
    let mut src = fs::File::open(from).map_err(io_at(from))?;
    let mut f = fs::File::create(&part).map_err(io_at(&part))?;
    std::io::copy(&mut src, &mut f).map_err(io_at(&part))?;
    if let Ok(m) = from_meta.modified() {
        let _ = f.set_modified(m);
    }
    f.sync_all().map_err(io_at(&part))?;
    drop(f);
    if fs::rename(&part, to).is_err() {
        // Fallback when `.tapelib-replicate-tmp` is on a different mount than `to` (EXDEV).
        let local_part = dir.join(format!(
            ".tapelib-part-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_file(&local_part);
        let mut s2 = fs::File::open(&part).map_err(io_at(&part))?;
        let mut f2 = fs::File::create(&local_part).map_err(io_at(&local_part))?;
        std::io::copy(&mut s2, &mut f2).map_err(io_at(&local_part))?;
        if let Ok(m) = from_meta.modified() {
            let _ = f2.set_modified(m);
        }
        f2.sync_all().map_err(io_at(&local_part))?;
        drop(f2);
        let _ = fs::remove_file(&part);
        fs::rename(&local_part, to).map_err(io_at(to))?;
    }
    restore_ro_mode(&from_meta, to);
    // Clean up any legacy orphaned `.<name>.part` left by an older interrupted copier (only if
    // the source tree does not legitimately contain a carrier file of that exact name).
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
    fsync_dir(dir).map_err(io_at(dir))?;
    r.copied_files += 1;
    r.copied_bytes += len;
    Ok(())
}

fn write_atomic_bytes(to: &Path, bytes: &[u8]) -> Result<()> {
    let dir = to.parent().unwrap_or(to);
    create_dir_all_durable(dir).map_err(io_at(dir))?;
    let part = dir.join(format!(
        ".{}.part",
        to.file_name().and_then(|n| n.to_str()).unwrap_or("x")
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

fn copy_sealed_ingest_dir(src: &Path, dst: &Path, dir: &Path, r: &mut Report) -> Result<()> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    walk_tree(dir, &mut dirs, &mut files)?;
    // Preserve empty directories (e.g. `files/` on a 100%-deduplicated second import) durably
    // before writing the root `SEALED` marker.
    for d in dirs {
        let rel = d.strip_prefix(src).unwrap_or(&d);
        let target = dst.join(rel);
        create_dir_all_durable(&target).map_err(io_at(&target))?;
    }
    // Exact root `SEALED` marker last (never confuse a legitimate carrier file `files/SEALED`!).
    let root_marker = dir.join("SEALED");
    files.sort_by_key(|f| *f == root_marker);
    for f in files {
        let rel = f.strip_prefix(src).unwrap_or(&f);
        copy_file(dst, &f, &dst.join(rel), r)?;
    }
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
                    // Torn last line at the very end of the journal: skip it cleanly.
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

/// Validates a source sealed ingest directory against its `SEALED` marker, `manifest.jsonl`,
/// `ascmhl/` chain, and every `Stored::Here` payload file before copying any bytes to `dst`.
fn validate_source_ingest(dir: &Path, rel: &str) -> Result<()> {
    let leaf = dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::BadPath(format!("bad sealed dir name: {rel}")))?;
    let id: tapelib_core::id::IngestId = leaf
        .split_once('_')
        .and_then(|(_, i)| i.parse().ok())
        .ok_or_else(|| Error::BadPath(format!("cannot parse ingest ID from {rel}")))?;
    let _ = crate::seal::validate_sealed_tree(dir, id, rel, true)?;
    Ok(())
}

/// Copies every sealed ingest of `src` (an archive root) to `dst`, a consistent verified prefix
/// of `journal/` covering every copied ingest, and the hash lists. Ingests without `SEALED`
/// (in progress, interrupted) are skipped.
///
/// Safety guarantees:
/// 1. Validates `src/journal/` AND verifies that an existing `dst/journal/` is an exact prefix
///    of `src/journal/` **before** modifying a single byte on `dst` (preventing rollback and
///    preserving existing backups on any rejected replication).
/// 2. Validates every source sealed ingest directory (`SEALED`, `manifest.jsonl`, `ascmhl/`, and
///    all `Stored::Here` payload bytes) before copying so a damaged or incomplete source never
///    publishes a `SEALED` marker or corrupts an existing copy on `dst`.
/// 3. Publishes `dst/journal/` only after every non-reclaimed sealed original referenced by the
///    journal prefix is durably present on `dst`.
pub fn replicate(src: &Path, dst: &Path) -> Result<Report> {
    let mut r = Report::default();

    // 1. Discover sealed ingest directories on `src` (read-only).
    let mut pass1_dirs: Vec<(String, PathBuf)> = Vec::new();
    let mut planned_rels: BTreeSet<String> = BTreeSet::new();
    for group in ["ingests", "imports"] {
        let g = src.join("originals").join(group);
        let rd = match fs::read_dir(&g) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io_at(&g)(e)),
        };
        let mut dirs: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.join("SEALED").is_file())
            .collect();
        dirs.sort();
        for d in dirs {
            if let Some(name) = d.file_name().and_then(|n| n.to_str()) {
                let rel = format!("{group}/{name}");
                planned_rels.insert(rel.clone());
                pass1_dirs.push((rel, d));
            }
        }
    }

    // 2. Verify `src/journal/` and check `dst/journal/` prefix compatibility BEFORE touching `dst`.
    let journal = read_verified_journal(src, !pass1_dirs.is_empty())?;
    verify_dst_journal_is_prefix(dst, &journal)?;

    // 3. Include any non-reclaimed ingest referenced by `journal` (e.g. sealed concurrently) and
    //    verify every planned source ingest is complete and intact BEFORE modifying `dst`.
    for rel in &journal.active_sealed_dirs {
        if planned_rels.contains(rel) {
            continue;
        }
        let d = src.join("originals").join(rel);
        if !d.join("SEALED").is_file() {
            return Err(Error::BadPath(format!(
                "source journal references sealed ingest {rel} whose SEALED directory is missing at {}",
                d.display()
            )));
        }
        planned_rels.insert(rel.clone());
        pass1_dirs.push((rel.clone(), d));
    }
    for (rel, d) in &pass1_dirs {
        validate_source_ingest(d, rel)?;
    }

    // 4. All source payloads and journal continuity validated: copy sealed ingests to `dst`.
    for (_, d) in &pass1_dirs {
        copy_sealed_ingest_dir(src, dst, d, &mut r)?;
    }

    // 5. Publish the verified journal prefix only now that all referenced originals exist
    //    durably on `dst`.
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

    let _ = fs::remove_dir_all(dst.join(".tapelib-replicate-tmp"));

    for f in [
        "hashlist.b3",
        "hashlist.ids",
        "hashlist.b3.minisig",
        "hashlist.ids.minisig",
        "hashlist.pub",
    ] {
        let from = src.join("fixity").join(f);
        if from.is_file() {
            // Lists change after every seal: copy to a temp file and atomically rename so a
            // failure or crash midway never leaves the target without a hash list.
            let to = dst.join("fixity").join(f);
            let tmp = dst.join("fixity").join(format!(".{f}.tmp"));
            let _ = fs::remove_file(&tmp);
            copy_file(dst, &from, &tmp, &mut r)?;
            fs::rename(&tmp, &to).map_err(io_at(&to))?;
            if let Some(parent) = to.parent() {
                fsync_dir(parent).map_err(io_at(parent))?;
            }
        }
    }
    Ok(r)
}
