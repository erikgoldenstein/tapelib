//! File-copy replication to targets without ZFS (USB/offline disks, SMB shares): sealed
//! ingests are copied whole (files, MHL, manifest, `SEALED`), each file through a `.part` and
//! a rename, then the hash lists. A target never counts because of the copy: the verifier
//! re-hashes it against the hash list and only its report adds the location (Inv. 3, J6).
//! Files already present with the same size are left alone; the verify pass judges them.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use tapelib_io::durable::{create_dir_all_durable, fsync_dir};

use crate::{Result, io_at};

#[derive(Debug, Default, Clone, Serialize)]
pub struct Report {
    pub copied_files: usize,
    pub copied_bytes: u64,
    pub present: usize,
    pub ingests: usize,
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

/// Copies every sealed ingest of `src` (an archive root) to `dst`, then the hash lists.
/// Ingests without `SEALED` (in progress, interrupted) are skipped.
pub fn replicate(src: &Path, dst: &Path) -> Result<Report> {
    let mut r = Report::default();
    for group in ["ingests", "imports"] {
        let g = src.join("originals").join(group);
        let Ok(rd) = fs::read_dir(&g) else { continue };
        let mut dirs: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.join("SEALED").is_file())
            .collect();
        dirs.sort();
        for d in dirs {
            let mut files = Vec::new();
            walk(&d, &mut files)?;
            // SEALED last: a half-copied ingest never looks complete on the target.
            files.sort_by_key(|f| f.file_name().is_some_and(|n| n == "SEALED"));
            for f in files {
                let rel = f.strip_prefix(src).unwrap_or(&f);
                copy_file(&f, &dst.join(rel), &mut r)?;
            }
            r.ingests += 1;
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
