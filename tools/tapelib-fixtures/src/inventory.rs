//! Read-only inventory of a directory tree (PLAN.md 0.3): BLAKE3, size, mtime and path of
//! every file, resumable, kept outside tapelib as the reference for J0 reconciliation.
//!
//! Output directory:
//! - `inventory.jsonl` — one [`Record`] per line, appended and fsynced as the walk goes. When a
//!   path appears more than once (resume, retry of an unreadable file), the last record wins.
//! - `meta.json` — one entry per run: root, whether it was a consistent snapshot, tool version.
//! - `inventory.b3sum` — written at the end; `cd <root> && b3sum -c inventory.b3sum` checks
//!   the source with a tool that is not tapelib.
//!
//! Nothing is ever written below the root.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

use crate::{b3sum, sys};

pub const JSONL: &str = "inventory.jsonl";
pub const META: &str = "meta.json";
pub const B3SUM: &str = "inventory.b3sum";
const RECORD_VERSION: u32 = 1;
const READ_BUF: usize = 1 << 20;
const SYNC_EVERY_RECORDS: usize = 256;
const SYNC_EVERY: Duration = Duration::from_secs(5);
/// Granularity of the zero-run measure (aligned blocks within each read).
pub const ZERO_BLOCK: usize = 64 << 10;

/// What was found at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A regular file, hashed.
    File,
    /// A symbolic link; never followed, its target is recorded.
    Symlink,
    /// A FIFO, socket or device node.
    Other,
    /// Could not be read, or changed while it was read. Retried on the next run.
    Error,
}

/// One line of `inventory.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub v: u32,
    /// Path relative to the root, when it is valid UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Path relative to the root as base64 bytes, when it is not valid UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_b64: Option<String>,
    pub kind: Kind,
    pub size: u64,
    pub mtime_ns: i128,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symlink_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Birth time, where the filesystem records it. A birth time after the mtime means the file
    /// was copied here with its mtime preserved; equal ones on many files, a bulk copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub btime_ns: Option<i128>,
    /// Bytes in all-zero [`ZERO_BLOCK`]-sized blocks: large zero runs in media files point at
    /// truncated recordings, preallocated-but-unwritten files or failed copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_bytes: Option<u64>,
}

impl Record {
    /// The relative path as raw bytes (the identity of the record within one inventory).
    #[must_use]
    pub fn path_bytes(&self) -> Vec<u8> {
        if let Some(p) = &self.path {
            p.as_bytes().to_vec()
        } else if let Some(b) = &self.path_b64 {
            B64.decode(b).unwrap_or_default()
        } else {
            Vec::new()
        }
    }

    /// Human-readable path (lossy for non-UTF-8 names).
    #[must_use]
    pub fn display_path(&self) -> String {
        self.path
            .clone()
            .unwrap_or_else(|| String::from_utf8_lossy(&self.path_bytes()).into_owned())
    }
}

/// One run, appended to `meta.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunMeta {
    pub tool: String,
    pub tool_version: String,
    pub root: String,
    /// True when the root is inside a ZFS snapshot (`.zfs/snapshot/<name>`), so the listing is
    /// of one consistent point in time.
    pub consistent_snapshot: bool,
    pub started_unix: u64,
    pub finished_unix: Option<u64>,
    pub files_hashed_this_run: u64,
    pub bytes_hashed_this_run: u64,
    pub skipped_unchanged: u64,
    pub errors_this_run: u64,
    pub priority_warning: Option<String>,
    /// Entries the walk found (files, links, others, unreadable); must equal
    /// `records_written + skipped_unchanged`, or the run fails — no entry goes unaccounted.
    #[serde(default)]
    pub entries_walked: u64,
    #[serde(default)]
    pub records_written: u64,
    /// BLAKE3 of `inventory.jsonl` and `inventory.b3sum` when the run finished: the reference
    /// itself is checkable (`b3sum`), and `stats` refuses one that changed since.
    #[serde(default)]
    pub jsonl_blake3: Option<String>,
    #[serde(default)]
    pub b3sum_blake3: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub root: PathBuf,
    pub out_dir: PathBuf,
    pub jobs: usize,
    /// Allow a root that is not a ZFS snapshot (a read-only mounted drive or card image).
    pub allow_live: bool,
    pub low_priority: bool,
    pub progress: bool,
}

/// Whether `path` lies inside a ZFS snapshot directory.
#[must_use]
pub fn is_zfs_snapshot_path(path: &Path) -> bool {
    let parts: Vec<_> = path
        .components()
        .map(|c| c.as_os_str().to_owned())
        .collect();
    parts
        .windows(3)
        .any(|w| w[0] == ".zfs" && w[1] == "snapshot" && !w[2].is_empty())
}

/// Load the records of an existing `inventory.jsonl`, last record per path wins.
///
/// A torn final line (crash while appending) is cut off; a malformed line anywhere else is an
/// error, never skipped silently.
pub fn load(jsonl: &Path, repair_tail: bool) -> Result<HashMap<Vec<u8>, Record>> {
    let mut map = HashMap::new();
    if !jsonl.exists() {
        return Ok(map);
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(repair_tail)
        .open(jsonl)
        .with_context(|| format!("open {}", jsonl.display()))?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;

    let mut good_end = 0usize;
    let mut offset = 0usize;
    let mut line_no = 0usize;
    while offset < data.len() {
        line_no += 1;
        let end = data[offset..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| offset + p);
        let (line, next, complete) = match end {
            Some(e) => (&data[offset..e], e + 1, true),
            None => (&data[offset..], data.len(), false),
        };
        match serde_json::from_slice::<Record>(line) {
            Ok(rec) if complete => {
                map.insert(rec.path_bytes(), rec);
                good_end = next;
            }
            Ok(_) | Err(_) if next == data.len() => {
                // Torn tail: the last line was cut off by a crash.
                if !repair_tail {
                    bail!("{}: incomplete last line {line_no}", jsonl.display());
                }
                eprintln!(
                    "warning: {}: dropping incomplete last line {line_no} (interrupted run)",
                    jsonl.display()
                );
                file.set_len(good_end as u64)?;
                file.sync_all()?;
                break;
            }
            Ok(_) => unreachable!("only the final line can be incomplete"),
            Err(e) => bail!("{}: line {line_no} is malformed: {e}", jsonl.display()),
        }
        offset = next;
    }
    Ok(map)
}

fn mtime_ns(md: &fs::Metadata) -> i128 {
    i128::from(md.mtime()) * 1_000_000_000 + i128::from(md.mtime_nsec())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn error_record(rel: &[u8], error: String) -> Record {
    let (path, path_b64) = match std::str::from_utf8(rel) {
        Ok(s) => (Some(s.to_owned()), None),
        Err(_) => (None, Some(B64.encode(rel))),
    };
    Record {
        v: RECORD_VERSION,
        path,
        path_b64,
        kind: Kind::Error,
        size: 0,
        mtime_ns: 0,
        dev: 0,
        ino: 0,
        nlink: 0,
        blake3: None,
        symlink_target: None,
        error: Some(error),
        btime_ns: None,
        zero_bytes: None,
    }
}

fn base_record(rel: &[u8], kind: Kind, md: &fs::Metadata) -> Record {
    Record {
        kind,
        size: md.len(),
        mtime_ns: mtime_ns(md),
        dev: md.dev(),
        ino: md.ino(),
        nlink: md.nlink(),
        error: None,
        btime_ns: md.created().ok().and_then(|t| {
            let d = t.duration_since(UNIX_EPOCH).ok()?;
            i128::try_from(d.as_nanos()).ok()
        }),
        ..error_record(rel, String::new())
    }
}

/// Hash one regular file, checking that it did not change while it was read.
fn hash_file(abs: &Path, rel: &[u8], before: &fs::Metadata) -> Record {
    let mut rec = base_record(rel, Kind::File, before);
    let result = (|| -> std::io::Result<(blake3::Hash, u64, u64, fs::Metadata)> {
        let mut f = File::open(abs)?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; READ_BUF];
        let (mut total, mut zeros) = (0u64, 0u64);
        loop {
            // Fill the buffer completely (short reads would misalign the zero blocks).
            let mut n = 0;
            while n < buf.len() {
                let k = f.read(&mut buf[n..])?;
                if k == 0 {
                    break;
                }
                n += k;
            }
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            zeros += zero_bytes(&buf[..n]);
            total += n as u64;
        }
        let after = f.metadata()?;
        Ok((hasher.finalize(), total, zeros, after))
    })();
    match result {
        Ok((hash, read, zeros, after)) => {
            rec.zero_bytes = Some(zeros);
            if read != before.len()
                || after.len() != before.len()
                || mtime_ns(&after) != rec.mtime_ns
            {
                rec.kind = Kind::Error;
                rec.error = Some(format!(
                    "changed during read (stat size {}, read {read} bytes, size after {}, mtime \
                     changed: {})",
                    before.len(),
                    after.len(),
                    mtime_ns(&after) != rec.mtime_ns
                ));
            } else {
                rec.blake3 = Some(hash.to_hex().to_string());
            }
        }
        Err(e) => {
            rec.kind = Kind::Error;
            rec.error = Some(e.to_string());
        }
    }
    rec
}

/// Bytes of `buf` in [`ZERO_BLOCK`]-sized chunks (the last one may be shorter) that are all zero.
fn zero_bytes(buf: &[u8]) -> u64 {
    buf.chunks(ZERO_BLOCK)
        .filter(|c| c.iter().all(|b| *b == 0))
        .map(|c| c.len() as u64)
        .sum()
}

struct Job {
    abs: PathBuf,
    rel: Vec<u8>,
    md: fs::Metadata,
}

/// Run (or resume) an inventory.
#[allow(clippy::too_many_lines)]
pub fn run(opts: &Options) -> Result<RunMeta> {
    let root =
        fs::canonicalize(&opts.root).with_context(|| format!("root {}", opts.root.display()))?;
    if !fs::metadata(&root)?.is_dir() {
        bail!("root {} is not a directory", root.display());
    }
    let consistent = is_zfs_snapshot_path(&root);
    if !consistent && !opts.allow_live {
        bail!(
            "root {} is not inside a ZFS snapshot (.zfs/snapshot/<name>); a live tree can change \
             during the listing. Snapshot it first, or pass --allow-live for a read-only mounted \
             drive or card image.",
            root.display()
        );
    }
    fs::create_dir_all(&opts.out_dir)?;
    let out_dir = fs::canonicalize(&opts.out_dir)?;
    if out_dir.starts_with(&root) {
        bail!(
            "output directory {} is inside the root; inventories never write to the source",
            out_dir.display()
        );
    }

    let jsonl_path = out_dir.join(JSONL);
    let previous = load(&jsonl_path, true)?;
    let mut meta = RunMeta {
        tool: env!("CARGO_PKG_NAME").to_owned(),
        tool_version: env!("CARGO_PKG_VERSION").to_owned(),
        root: root.display().to_string(),
        consistent_snapshot: consistent,
        started_unix: unix_now(),
        finished_unix: None,
        files_hashed_this_run: 0,
        bytes_hashed_this_run: 0,
        skipped_unchanged: 0,
        errors_this_run: 0,
        priority_warning: None,
        entries_walked: 0,
        records_written: 0,
        jsonl_blake3: None,
        b3sum_blake3: None,
    };
    if let Some(last) = read_meta(&out_dir)?.last()
        && last.root != meta.root
    {
        bail!(
            "{} holds an inventory of {}, not {}",
            out_dir.display(),
            last.root,
            meta.root
        );
    }
    append_meta(&out_dir, &meta)?;

    let mut out = BufWriter::new(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&jsonl_path)?,
    );
    let jobs = opts.jobs.max(1);
    let (job_tx, job_rx) = mpsc::sync_channel::<Job>(jobs * 4);
    let job_rx = Arc::new(Mutex::new(job_rx));
    let (rec_tx, rec_rx) = mpsc::channel::<Record>();
    let prio_warning: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let mut workers = Vec::new();
    for _ in 0..jobs {
        let job_rx = Arc::clone(&job_rx);
        let rec_tx = rec_tx.clone();
        let low = opts.low_priority;
        let prio_warning = Arc::clone(&prio_warning);
        workers.push(std::thread::spawn(move || {
            if low && let Err(e) = sys::lower_current_thread_priority() {
                prio_warning.lock().expect("poisoned").get_or_insert(e);
            }
            loop {
                let job = { job_rx.lock().expect("poisoned").recv() };
                let Ok(job) = job else { break };
                if rec_tx.send(hash_file(&job.abs, &job.rel, &job.md)).is_err() {
                    break;
                }
            }
        }));
    }

    // Walk in this thread; records that need no hashing go straight to the writer channel.
    let walk_tx = rec_tx.clone();
    drop(rec_tx);
    let walker = {
        let root = root.clone();
        std::thread::spawn(move || -> Result<(u64, u64)> {
            let (mut skipped, mut walked) = (0u64, 0u64);
            for entry in walkdir::WalkDir::new(&root)
                .follow_links(false)
                .sort_by_file_name()
                .min_depth(1)
            {
                let entry = match entry {
                    Ok(e) => e,
                    Err(e) => {
                        walked += 1;
                        let rel = e
                            .path()
                            .and_then(|p| p.strip_prefix(&root).ok())
                            .map(|p| p.as_os_str().as_bytes().to_vec())
                            .unwrap_or_default();
                        let _ = walk_tx.send(error_record(&rel, format!("walk: {e}")));
                        continue;
                    }
                };
                let rel = entry
                    .path()
                    .strip_prefix(&root)
                    .expect("walkdir yields paths below the root")
                    .as_os_str()
                    .as_bytes()
                    .to_vec();
                let md = match entry.metadata() {
                    Ok(md) => md,
                    Err(e) => {
                        walked += 1;
                        let _ = walk_tx.send(error_record(&rel, format!("stat: {e}")));
                        continue;
                    }
                };
                let ft = md.file_type();
                if ft.is_dir() {
                    continue;
                }
                walked += 1;
                if ft.is_symlink() {
                    let mut rec = base_record(&rel, Kind::Symlink, &md);
                    rec.symlink_target = fs::read_link(entry.path())
                        .ok()
                        .map(|t| t.to_string_lossy().into_owned());
                    let _ = walk_tx.send(rec);
                    continue;
                }
                if !ft.is_file() {
                    let _ = walk_tx.send(base_record(&rel, Kind::Other, &md));
                    continue;
                }
                if let Some(prev) = previous.get(&rel)
                    && prev.kind == Kind::File
                    && prev.size == md.len()
                    && prev.mtime_ns == mtime_ns(&md)
                {
                    skipped += 1;
                    continue;
                }
                if job_tx
                    .send(Job {
                        abs: entry.path().to_owned(),
                        rel,
                        md,
                    })
                    .is_err()
                {
                    break;
                }
            }
            Ok((skipped, walked))
        })
    };

    // Writer: this thread.
    let start = Instant::now();
    let mut last_sync = Instant::now();
    let mut last_progress = Instant::now();
    let mut since_sync = 0usize;
    for rec in rec_rx {
        serde_json::to_writer(&mut out, &rec)?;
        out.write_all(b"\n")?;
        meta.records_written += 1;
        match rec.kind {
            Kind::File => {
                meta.files_hashed_this_run += 1;
                meta.bytes_hashed_this_run += rec.size;
            }
            Kind::Error => {
                meta.errors_this_run += 1;
                eprintln!(
                    "error: {}: {}",
                    rec.display_path(),
                    rec.error.as_deref().unwrap_or("")
                );
            }
            Kind::Symlink | Kind::Other => {}
        }
        since_sync += 1;
        if since_sync >= SYNC_EVERY_RECORDS || last_sync.elapsed() >= SYNC_EVERY {
            out.flush()?;
            out.get_ref().sync_data()?;
            since_sync = 0;
            last_sync = Instant::now();
        }
        if opts.progress && last_progress.elapsed() >= Duration::from_secs(10) {
            progress(&meta, start);
            last_progress = Instant::now();
        }
    }
    out.flush()?;
    out.get_ref().sync_all()?;
    drop(out);

    (meta.skipped_unchanged, meta.entries_walked) = walker.join().expect("walker panicked")?;
    for w in workers {
        w.join().expect("worker panicked");
    }
    meta.priority_warning = prio_warning.lock().expect("poisoned").take();
    if let Some(w) = &meta.priority_warning {
        eprintln!("warning: could not lower priority: {w}");
    }

    if meta.entries_walked != meta.records_written + meta.skipped_unchanged {
        bail!(
            "accounting error: walked {} entries but wrote {} records and skipped {}",
            meta.entries_walked,
            meta.records_written,
            meta.skipped_unchanged
        );
    }
    write_b3sum(&out_dir)?;
    meta.jsonl_blake3 = Some(hash_file_hex(&jsonl_path)?);
    meta.b3sum_blake3 = Some(hash_file_hex(&out_dir.join(B3SUM))?);
    meta.finished_unix = Some(unix_now());
    replace_last_meta(&out_dir, &meta)?;
    if opts.progress {
        progress(&meta, start);
    }
    Ok(meta)
}

#[allow(clippy::cast_precision_loss)]
fn progress(meta: &RunMeta, start: Instant) {
    let secs = start.elapsed().as_secs_f64().max(0.001);
    eprintln!(
        "{} files, {:.1} GiB hashed ({:.0} MiB/s), {} unchanged skipped, {} errors",
        meta.files_hashed_this_run,
        meta.bytes_hashed_this_run as f64 / (1u64 << 30) as f64,
        meta.bytes_hashed_this_run as f64 / (1u64 << 20) as f64 / secs,
        meta.skipped_unchanged,
        meta.errors_this_run
    );
}

/// BLAKE3 of a whole file, hex.
pub fn hash_file_hex(p: &Path) -> Result<String> {
    let mut h = blake3::Hasher::new();
    h.update_reader(File::open(p).with_context(|| format!("open {}", p.display()))?)?;
    Ok(h.finalize().to_hex().to_string())
}

/// Read every run recorded in `meta.json`.
pub fn read_meta(out_dir: &Path) -> Result<Vec<RunMeta>> {
    let p = out_dir.join(META);
    if !p.exists() {
        return Ok(Vec::new());
    }
    serde_json::from_slice(&fs::read(&p)?).with_context(|| format!("parse {}", p.display()))
}

fn write_meta(out_dir: &Path, runs: &[RunMeta]) -> Result<()> {
    atomic_write(&out_dir.join(META), &serde_json::to_vec_pretty(runs)?)
}

fn append_meta(out_dir: &Path, meta: &RunMeta) -> Result<()> {
    let mut runs = read_meta(out_dir)?;
    runs.push(meta.clone());
    write_meta(out_dir, &runs)
}

fn replace_last_meta(out_dir: &Path, meta: &RunMeta) -> Result<()> {
    let mut runs = read_meta(out_dir)?;
    runs.pop();
    runs.push(meta.clone());
    write_meta(out_dir, &runs)
}

/// Write `path` via a temporary file, fsync and rename, then fsync the directory.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("path has no parent")?;
    let tmp = path.with_extension("tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Regenerate `inventory.b3sum` from `inventory.jsonl`: hashed files only, sorted by path.
/// Non-UTF-8 names cannot be written in `b3sum` format; they are counted and reported.
pub fn write_b3sum(out_dir: &Path) -> Result<()> {
    let records = load(&out_dir.join(JSONL), false)?;
    let mut lines: Vec<(Vec<u8>, String)> = Vec::new();
    let mut non_utf8 = 0usize;
    for (key, rec) in &records {
        if rec.kind != Kind::File {
            continue;
        }
        let (Some(path), Some(hash)) = (&rec.path, &rec.blake3) else {
            non_utf8 += 1;
            continue;
        };
        lines.push((key.clone(), b3sum::line(hash, path)));
    }
    lines.sort();
    let mut data = Vec::new();
    for (_, l) in lines {
        data.extend_from_slice(l.as_bytes());
        data.push(b'\n');
    }
    atomic_write(&out_dir.join(B3SUM), &data)?;
    if non_utf8 > 0 {
        eprintln!(
            "warning: {non_utf8} file(s) with non-UTF-8 names are in {JSONL} but not in {B3SUM}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_paths_are_recognized() {
        assert!(is_zfs_snapshot_path(Path::new(
            "/tank/footage/.zfs/snapshot/inv-2026/a"
        )));
        assert!(!is_zfs_snapshot_path(Path::new("/tank/footage/a")));
        assert!(!is_zfs_snapshot_path(Path::new("/tank/.zfs/snapshot")));
    }

    #[test]
    fn torn_tail_is_dropped_but_middle_corruption_fails() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(JSONL);
        let good = r#"{"v":1,"path":"a","kind":"file","size":1,"mtime_ns":0,"dev":0,"ino":0,"nlink":1,"blake3":"00"}"#;
        fs::write(&p, format!("{good}\n{{\"v\":1,\"pa")).unwrap();
        let map = load(&p, true).unwrap();
        assert_eq!(map.len(), 1);
        assert_eq!(fs::read_to_string(&p).unwrap(), format!("{good}\n"));

        fs::write(&p, format!("garbage\n{good}\n")).unwrap();
        assert!(load(&p, true).is_err());
    }
}
