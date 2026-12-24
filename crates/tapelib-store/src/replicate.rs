//! File-copy replication to targets without ZFS (USB/offline disks, SMB shares): sealed
//! ingests are copied whole (files, MHL, manifest, `SEALED`), each file through a `.part` and
//! a rename, followed by a verified hash-chained prefix of `journal/` covering every copied
//! ingest, and the hash lists. A target never counts because of the copy: the verifier
//! re-hashes it against the hash list and only its report adds the location (Inv. 3, J6).
//! Files already present with the same size are left alone; the verify pass judges them.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tapelib_io::durable::{create_dir_all_durable, fsync_dir};

use crate::{Result, io_at};

const JOURNAL_GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Default, Clone, Serialize)]
pub struct Report {
    pub copied_files: usize,
    pub copied_bytes: u64,
    pub present: usize,
    pub ingests: usize,
    pub journal_files: usize,
    pub journal_entries: u64,
}

fn copy_file(from: &Path, to: &Path, r: &mut Report) -> Result<()> {
    let len = fs::metadata(from).map_err(io_at(from))?.len();
    if fs::metadata(to).is_ok_and(|m| m.len() == len) {
        r.present += 1;
        return Ok(());
    }
    let dir = to.parent().unwrap_or(to);
    create_dir_all_durable(dir).map_err(io_at(dir))?;
    let part = dir.join(format!(
        ".{}.part",
        to.file_name().and_then(|n| n.to_str()).unwrap_or("x")
    ));
    // Not `fs::copy`: it gives the `.part` the original's read-only mode, and an interrupted
    // copy then leaves a `.part` the next run cannot overwrite (a Samba share enforces that
    // even for root). Our own handle stays writable and also sets the mtime.
    let _ = fs::remove_file(&part);
    let mut src = fs::File::open(from).map_err(io_at(from))?;
    let mut f = fs::File::create(&part).map_err(io_at(&part))?;
    std::io::copy(&mut src, &mut f).map_err(io_at(&part))?;
    if let Ok(m) = src.metadata().and_then(|m| m.modified()) {
        let _ = f.set_modified(m);
    }
    f.sync_all().map_err(io_at(&part))?;
    drop(f);
    fs::rename(&part, to).map_err(io_at(to))?;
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

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for e in fs::read_dir(dir).map_err(io_at(dir))? {
        let e = e.map_err(io_at(dir))?;
        let t = e.file_type().map_err(io_at(dir))?;
        if t.is_dir() {
            walk(&e.path(), out)?;
        } else if t.is_file() {
            out.push(e.path());
        }
    }
    Ok(())
}

fn copy_sealed_ingest_dir(src: &Path, dst: &Path, dir: &Path, r: &mut Report) -> Result<()> {
    let mut files = Vec::new();
    walk(dir, &mut files)?;
    // SEALED last: a half-copied ingest never looks complete on the target.
    files.sort_by_key(|f| f.file_name().is_some_and(|n| n == "SEALED"));
    for f in files {
        let rel = f.strip_prefix(src).unwrap_or(&f);
        copy_file(&f, &dst.join(rel), r)?;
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

fn list_journal_files(journal_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let Ok(years) = fs::read_dir(journal_dir) else {
        return Ok(out);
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

/// Copies a valid hash-chained prefix of `src/journal/` into `dst/journal/`, returning the set
/// of `seal` ingest directories (`ingests/<name>` or `imports/<name>`) referenced by that prefix.
fn copy_consistent_journal(src: &Path, dst: &Path, r: &mut Report) -> Result<BTreeSet<String>> {
    let src_jdir = src.join("journal");
    let files = list_journal_files(&src_jdir)?;
    let mut expected_seq = 1u64;
    let mut expected_prev = JOURNAL_GENESIS.to_owned();
    let mut sealed_dirs = BTreeSet::new();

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
                    reason: format!(
                        "chain break (got seq {}, prev {})",
                        parsed.seq, parsed.prev
                    ),
                }
                .into());
            }
            if parsed.kind == tapelib_core::event::kind::SEAL
                && let Some(dir) = parsed.payload.get("dir").and_then(serde_json::Value::as_str)
            {
                sealed_dirs.insert(dir.to_owned());
            }
            expected_prev = blake3::hash(line_bytes).to_hex().to_string();
            expected_seq += 1;
            verified_buf.extend_from_slice(&raw[cursor..=cursor + rel_end]);
            cursor += rel_end + 1;
            r.journal_entries += 1;
        }
        if !verified_buf.is_empty() {
            let rel = path.strip_prefix(src).unwrap_or(path);
            let target = dst.join(rel);
            let already_same = fs::read(&target).is_ok_and(|existing| existing == verified_buf);
            if already_same {
                r.present += 1;
            } else {
                write_atomic_bytes(&target, &verified_buf)?;
                r.copied_bytes += verified_buf.len() as u64;
                r.copied_files += 1;
            }
            r.journal_files += 1;
        }
    }
    Ok(sealed_dirs)
}

/// Copies every sealed ingest of `src` (an archive root) to `dst`, a consistent verified prefix
/// of `journal/` covering every copied ingest, and the hash lists. Ingests without `SEALED`
/// (in progress, interrupted) are skipped.
pub fn replicate(src: &Path, dst: &Path) -> Result<Report> {
    let mut r = Report::default();
    let mut copied_dirs: BTreeSet<String> = BTreeSet::new();

    for group in ["ingests", "imports"] {
        let g = src.join("originals").join(group);
        let Ok(rd) = fs::read_dir(&g) else { continue };
        let mut dirs: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.join("SEALED").is_file())
            .collect();
        dirs.sort();
        for d in dirs {
            copy_sealed_ingest_dir(src, dst, &d, &mut r)?;
            if let Some(name) = d.file_name().and_then(|n| n.to_str()) {
                copied_dirs.insert(format!("{group}/{name}"));
            }
        }
    }

    // Copy a verified hash-chained journal prefix AFTER copying sealed ingests so every copied
    // sealed ingest is covered by its `seal` event in `dst/journal/`.
    let journal_sealed = copy_consistent_journal(src, dst, &mut r)?;

    // If an ingest sealed concurrently between the originals pass and the journal pass, copy it
    // too so the destination holds every sealed original referenced by its journal.
    for rel in journal_sealed {
        if copied_dirs.contains(&rel) {
            continue;
        }
        let d = src.join("originals").join(&rel);
        if d.join("SEALED").is_file() {
            copy_sealed_ingest_dir(src, dst, &d, &mut r)?;
            copied_dirs.insert(rel);
        }
    }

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
            copy_file(&from, &tmp, &mut r)?;
            fs::rename(&tmp, &to).map_err(io_at(&to))?;
            if let Some(parent) = to.parent() {
                fsync_dir(parent).map_err(io_at(parent))?;
            }
        }
    }
    Ok(r)
}
