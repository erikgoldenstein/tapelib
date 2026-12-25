//! The journal: append-only, hash-chained JSONL, the source of truth (PLAN.md Invariant 5,
//! `docs/spec.md` §3).
//!
//! - Files `<dir>/<YYYY>/<YYYY-MM-DD>.jsonl`, one entry per line.
//! - Entry: `v`, `seq` (from 1, no gaps), `ts`, `actor`, `kind`, `payload`, `prev` (BLAKE3 of
//!   the previous line's bytes). The chain hashes bytes, so readers never re-serialize.
//! - An append is acknowledged only after the line is fsynced (S3.1).
//! - Opening verifies the chain (S3.2) from the start or from a [`Checkpoint`] (the prefix is then
//!   checked by [`verify_upto`] on a schedule), recovers a torn tail by moving it aside (S3.3) and
//!   refuses any other damage; entries of a newer schema make the journal read-only (S3.4).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// Schema version this code writes and fully understands.
pub const VERSION: u32 = 1;
const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("journal I/O at {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("journal damaged at {file}:{line} (expected seq {seq}): {reason}")]
    Damaged {
        file: PathBuf,
        line: usize,
        seq: u64,
        reason: String,
    },
    #[error("journal is read-only: {0}")]
    ReadOnly(String),
    #[error("journal checkpoint does not match: {0}")]
    Checkpoint(String),
    #[error("payload is not serializable: {0}")]
    Payload(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_owned(),
        source,
    }
}

/// One verified entry, as read.
#[derive(Debug, Clone)]
pub struct Entry {
    pub v: u32,
    pub seq: u64,
    pub ts: Timestamp,
    pub actor: String,
    pub kind: String,
    /// The payload exactly as written.
    pub payload: Box<RawValue>,
    pub prev: String,
    /// BLAKE3 of this entry's line (what the next entry's `prev` must be).
    pub hash: String,
    /// Where the line is.
    pub pos: Position,
}

#[derive(Deserialize)]
struct Line {
    v: u32,
    seq: u64,
    ts: Timestamp,
    actor: String,
    kind: String,
    payload: Box<RawValue>,
    prev: String,
}

#[derive(Serialize)]
struct LineOut<'a> {
    v: u32,
    seq: u64,
    ts: Timestamp,
    actor: &'a str,
    kind: &'a str,
    payload: &'a RawValue,
    prev: &'a str,
}

/// What opening the journal found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recovery {
    pub entries: u64,
    /// A torn tail that was moved aside, if any.
    pub torn: Option<PathBuf>,
    /// Why the journal is read-only, if it is.
    pub read_only: Option<String>,
}

/// An acknowledged append.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Appended {
    pub seq: u64,
    pub hash: String,
    pub pos: Position,
}

/// The journal, open for appending.
#[derive(Debug)]
pub struct Journal {
    dir: PathBuf,
    current: Option<(PathBuf, File)>,
    last_seq: u64,
    last_hash: String,
    last_ts: Option<Timestamp>,
    last_pos: Option<Position>,
    max_v: u32,
    read_only: Option<String>,
}

fn file_for(dir: &Path, ts: Timestamp) -> PathBuf {
    let d = ts.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
    dir.join(format!("{:04}", d.year()))
        .join(format!("{d}.jsonl"))
}

/// Journal files in order (by name: `YYYY/YYYY-MM-DD.jsonl`).
fn files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let years = match fs::read_dir(dir) {
        Ok(r) => r,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(io_at(dir)(e)),
    };
    for y in years {
        let y = y.map_err(io_at(dir))?.path();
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

fn fsync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(io_at(dir))
}

/// Where an entry's line is in the journal: file relative to the journal directory and the
/// byte range of the line (without its newline).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub file: String,
    pub start: u64,
    pub end: u64,
}

/// A verified point of the chain to resume from: the entry `seq` with line hash `hash` at
/// `pos`. Opening from a checkpoint re-checks that line's bytes and verifies only what follows,
/// so opening does not grow with the journal's history; [`verify_upto`] checks the prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub seq: u64,
    pub hash: String,
    pub pos: Position,
    /// Highest schema version up to `seq` (a newer one makes the journal read-only).
    pub max_v: u32,
}

/// Walk state: last verified entry.
struct Head {
    seq: u64,
    hash: String,
    last_ts: Option<Timestamp>,
    read_only: Option<String>,
    pos: Option<Position>,
    max_v: u32,
}

fn rel(dir: &Path, path: &Path) -> String {
    path.strip_prefix(dir)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

fn schema_note(seq: u64, v: u32) -> String {
    format!("entry {seq} has schema v{v} (this build writes v{VERSION})")
}

/// Checks a checkpoint against the bytes on disk; returns the head it stands for.
fn check_point(dir: &Path, cp: &Checkpoint) -> Result<Head> {
    let path = dir.join(&cp.pos.file);
    let bad =
        |reason: &str| Error::Checkpoint(format!("seq {} at {}: {reason}", cp.seq, path.display()));
    let bytes = fs::read(&path).map_err(|_| bad("file unreadable"))?;
    let (s, e) = (
        usize::try_from(cp.pos.start).map_err(|_| bad("offset"))?,
        usize::try_from(cp.pos.end).map_err(|_| bad("offset"))?,
    );
    if s > e || e >= bytes.len() || bytes[e] != b'\n' || (s > 0 && bytes[s - 1] != b'\n') {
        return Err(bad("not a line boundary"));
    }
    let line = &bytes[s..e];
    if blake3::hash(line).to_hex().as_str() != cp.hash {
        return Err(bad("line hash differs"));
    }
    let l: Line = serde_json::from_slice(line).map_err(|_| bad("unparsable line"))?;
    if l.seq != cp.seq {
        return Err(bad("seq differs"));
    }
    let max_v = cp.max_v.max(l.v);
    Ok(Head {
        seq: cp.seq,
        hash: cp.hash.clone(),
        last_ts: Some(l.ts),
        read_only: (max_v > VERSION).then(|| schema_note(cp.seq, max_v)),
        pos: Some(cp.pos.clone()),
        max_v,
    })
}

/// Walks the entries in order from `from` (or the start), verifying the chain; calls `each`
/// per verified entry after it, which returns `false` to stop. `on_tail` decides what to do
/// with a damaged last line of the last file: returning `true` means "torn, handled"; `false`
/// makes it an error.
fn walk(
    dir: &Path,
    from: Option<&Checkpoint>,
    mut each: impl FnMut(&Entry) -> Result<bool>,
    mut on_tail: impl FnMut(&Path, u64, usize, u64) -> Result<bool>,
) -> Result<Head> {
    let mut head = match from {
        Some(cp) => check_point(dir, cp)?,
        None => Head {
            seq: 0,
            hash: GENESIS.to_owned(),
            last_ts: None,
            read_only: None,
            pos: None,
            max_v: 0,
        },
    };
    let list = files(dir)?;
    let start_file = from.map(|cp| dir.join(&cp.pos.file));
    for (fi, path) in list.iter().enumerate() {
        if let Some(sf) = &start_file
            && path < sf
        {
            continue;
        }
        let bytes = fs::read(path).map_err(io_at(path))?;
        let last_file = fi + 1 == list.len();
        let mut offset = match (from, &start_file) {
            (Some(cp), Some(sf)) if path == sf => usize::try_from(cp.pos.end)
                .unwrap_or(usize::MAX)
                .saturating_add(1),
            _ => 0,
        };
        let mut lineno = 0usize;
        while offset < bytes.len() {
            lineno += 1;
            let end = bytes[offset..]
                .iter()
                .position(|&b| b == b'\n')
                .map(|i| offset + i);
            let line = &bytes[offset..end.unwrap_or(bytes.len())];
            let parsed = end.and_then(|_| serde_json::from_slice::<Line>(line).ok());
            let Some(l) = parsed else {
                let is_tail = last_file
                    && end.is_none_or(|e| {
                        e + 1 == bytes.len() || bytes[e + 1..].iter().all(|&b| b == 0)
                    });
                if is_tail && on_tail(path, offset as u64, lineno, head.seq + 1)? {
                    return Ok(head);
                }
                let reason = if end.is_none() {
                    "incomplete line"
                } else {
                    "unparsable line"
                };
                return Err(damaged(path, lineno, head.seq + 1, reason));
            };
            let damaged_here = |reason: String| damaged(path, lineno, head.seq + 1, &reason);
            if l.seq != head.seq + 1 {
                return Err(damaged_here(format!("seq {} out of order", l.seq)));
            }
            if l.prev != head.hash {
                return Err(damaged_here(
                    "prev does not match the previous entry's hash".into(),
                ));
            }
            if l.v > VERSION && head.read_only.is_none() {
                head.read_only = Some(schema_note(l.seq, l.v));
            }
            let h = blake3::hash(line).to_hex().to_string();
            let line_end = end.unwrap_or(bytes.len());
            let pos = Position {
                file: rel(dir, path),
                start: offset as u64,
                end: line_end as u64,
            };
            let entry = Entry {
                v: l.v,
                seq: l.seq,
                ts: l.ts,
                actor: l.actor,
                kind: l.kind,
                payload: l.payload,
                prev: l.prev,
                hash: h.clone(),
                pos: pos.clone(),
            };
            let go_on = each(&entry)?;
            head.seq = entry.seq;
            head.hash = h;
            head.last_ts = Some(entry.ts);
            head.pos = Some(pos);
            head.max_v = head.max_v.max(entry.v);
            if !go_on {
                return Ok(head);
            }
            offset = line_end + 1;
        }
    }
    Ok(head)
}

fn damaged(file: &Path, line: usize, seq: u64, reason: &str) -> Error {
    Error::Damaged {
        file: file.to_owned(),
        line,
        seq,
        reason: reason.to_owned(),
    }
}

/// Reads and verifies every entry without modifying anything (a torn tail is an error here;
/// `Journal::open` recovers it).
pub fn replay(dir: &Path, each: impl FnMut(&Entry) -> Result<()>) -> Result<u64> {
    replay_from(dir, None, each)
}

/// [`replay`] from a checkpoint: `each` gets the entries after it.
pub fn replay_from(
    dir: &Path,
    from: Option<&Checkpoint>,
    mut each: impl FnMut(&Entry) -> Result<()>,
) -> Result<u64> {
    walk(
        dir,
        from,
        |e| each(e).map(|()| true),
        |_, _, _, _| Ok(false),
    )
    .map(|h| h.seq)
}

/// Verifies the chain from the start up to entry `seq` and returns that entry's hash. Safe
/// while a writer appends: it stops before the line being written.
pub fn verify_upto(dir: &Path, seq: u64) -> Result<String> {
    if seq == 0 {
        return Ok(GENESIS.to_owned());
    }
    let h = walk(dir, None, |e| Ok(e.seq < seq), |_, _, _, _| Ok(false))?;
    if h.seq == seq {
        Ok(h.hash)
    } else {
        Err(Error::Checkpoint(format!(
            "the journal ends at seq {}, expected at least {seq}",
            h.seq
        )))
    }
}

impl Journal {
    /// Opens (or creates) the journal at `dir`: verifies the whole chain, recovers a torn tail.
    pub fn open(dir: &Path) -> Result<(Self, Recovery)> {
        Self::open_from(dir, None, |_| Ok(()))
    }

    /// Opens from a checkpoint (see [`Checkpoint`]): re-checks the checkpoint's line, verifies
    /// the chain after it, recovers a torn tail and calls `each` for every entry after the
    /// checkpoint (a projection catching up). Without a checkpoint this is [`Journal::open`].
    pub fn open_from(
        dir: &Path,
        from: Option<&Checkpoint>,
        mut each: impl FnMut(&Entry) -> Result<()>,
    ) -> Result<(Self, Recovery)> {
        fs::create_dir_all(dir).map_err(io_at(dir))?;
        let mut torn = None;
        let head = walk(
            dir,
            from,
            |e| each(e).map(|()| true),
            |path, offset, _line, seq| {
                torn = Some(move_torn_tail(dir, path, offset, seq)?);
                Ok(true)
            },
        )?;
        let read_only = head.read_only.clone();
        let entries = head.seq;
        let j = Self {
            dir: dir.to_owned(),
            current: None,
            last_seq: head.seq,
            last_hash: head.hash,
            last_ts: head.last_ts,
            last_pos: head.pos,
            max_v: head.max_v,
            read_only: read_only.clone(),
        };
        Ok((
            j,
            Recovery {
                entries,
                torn,
                read_only,
            },
        ))
    }

    /// The last entry as a checkpoint to open from next time, if there is one.
    #[must_use]
    pub fn checkpoint(&self) -> Option<Checkpoint> {
        self.last_pos.as_ref().map(|pos| Checkpoint {
            seq: self.last_seq,
            hash: self.last_hash.clone(),
            pos: pos.clone(),
            max_v: self.max_v,
        })
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    #[must_use]
    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// Appends with the system clock. Returns only after the entry is durable.
    pub fn append<P: Serialize>(
        &mut self,
        actor: &str,
        kind: &str,
        payload: &P,
    ) -> Result<Appended> {
        self.append_at(Timestamp::now(), actor, kind, payload)
    }

    /// Appends with an explicit timestamp (tests, replays of imported history).
    pub fn append_at<P: Serialize>(
        &mut self,
        ts: Timestamp,
        actor: &str,
        kind: &str,
        payload: &P,
    ) -> Result<Appended> {
        if let Some(why) = &self.read_only {
            return Err(Error::ReadOnly(why.clone()));
        }
        let raw = serde_json::value::to_raw_value(payload)?;
        let seq = self.last_seq + 1;
        let line = serde_json::to_string(&LineOut {
            v: VERSION,
            seq,
            ts,
            actor,
            kind,
            payload: &raw,
            prev: &self.last_hash,
        })?;
        // Never move back to an earlier file when the clock steps back (even across restarts
        // where `last_ts` was the entry's own timestamp rather than the last file's date):
        // replay order is strictly by `YYYY/YYYY-MM-DD.jsonl` path.
        let file_ts = self.last_ts.map_or(ts, |l| l.max(ts));
        let candidate = file_for(&self.dir, file_ts);
        let path = match self.last_pos.as_ref().map(|p| p.file.as_str()) {
            Some(last_file) if rel(&self.dir, &candidate).as_str() < last_file => {
                self.dir.join(last_file)
            }
            _ => candidate,
        };
        let file = self.file(&path)?;
        let mut buf = line.clone().into_bytes();
        buf.push(b'\n');
        let start = file.metadata().map(|m| m.len());
        let written = start.and_then(|start| {
            file.write_all(&buf)
                .and_then(|()| file.sync_data())
                .map(|()| start)
        });
        let start = match written {
            Ok(s) => s,
            Err(e) => {
                // The state of the file is unknown now; refuse further appends until reopened.
                self.read_only = Some(format!("append failed: {e}"));
                self.current = None;
                return Err(io_at(&path)(e));
            }
        };
        let hash = blake3::hash(line.as_bytes()).to_hex().to_string();
        let pos = Position {
            file: rel(&self.dir, &path),
            start,
            end: start + line.len() as u64,
        };
        self.last_seq = seq;
        self.last_hash.clone_from(&hash);
        self.last_ts = Some(file_ts);
        self.last_pos = Some(pos.clone());
        self.max_v = self.max_v.max(VERSION);
        Ok(Appended { seq, hash, pos })
    }

    fn file(&mut self, path: &Path) -> Result<&mut File> {
        if self.current.as_ref().is_none_or(|(p, _)| p != path) {
            let parent = path.parent().unwrap_or(&self.dir).to_owned();
            let new_dir = !parent.exists();
            fs::create_dir_all(&parent).map_err(io_at(&parent))?;
            if new_dir {
                fsync_dir(&self.dir)?;
            }
            let new_file = !path.exists();
            let f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(io_at(path))?;
            if new_file {
                f.sync_all().map_err(io_at(path))?;
                fsync_dir(&parent)?;
            }
            self.current = Some((path.to_owned(), f));
        }
        Ok(&mut self.current.as_mut().expect("set above").1)
    }
}

/// Moves the bytes from `offset` to the end of `path` into `<dir>/torn/`, then truncates.
fn move_torn_tail(dir: &Path, path: &Path, offset: u64, seq: u64) -> Result<PathBuf> {
    let torn_dir = dir.join("torn");
    fs::create_dir_all(&torn_dir).map_err(io_at(&torn_dir))?;
    let bytes = fs::read(path).map_err(io_at(path))?;
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let name = format!(
        "{}.{seq}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("journal")
    );
    let dest = torn_dir.join(name);
    let mut out = File::create(&dest).map_err(io_at(&dest))?;
    out.write_all(&bytes[start..])
        .and_then(|()| out.sync_all())
        .map_err(io_at(&dest))?;
    fsync_dir(&torn_dir)?;
    let f = OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(io_at(path))?;
    f.set_len(offset)
        .and_then(|()| f.sync_all())
        .map_err(io_at(path))?;
    Ok(dest)
}

/// Repairs a journal whose entries were written across out-of-order date files (for example,
/// from an older build after a backward wall-clock step across a restart).
///
/// Safety guarantees:
/// - **Skips healthy histories**: if `replay(dir, ..)` already succeeds cleanly, returns `Ok(0)`
///   immediately without touching a single file.
/// - Reads and parses EVERY entry across all `YYYY/*.jsonl` files in `dir`, sorts by `seq`, and
///   verifies the COMPLETE cryptographic hash chain (`seq == 1..=N`, exact `prev` hashes, no
///   gaps, no duplicates, no corrupt lines). If ANY integrity check fails, refuses without
///   modifying a single file on disk.
/// - Stages and replay-verifies the ENTIRE replacement in `.repair-stage-<pid>-<ns>/` BEFORE
///   switching live files, moves originals into a unique `repaired-backup-<pid>-<ns>/` folder,
///   and rolls back from backup if switching fails.
pub fn repair_out_of_order(dir: &Path) -> Result<u64> {
    let list = files(dir)?;
    if list.is_empty() {
        return Ok(0);
    }
    // Never touch an already-healthy monotonic journal!
    if replay(dir, |_| Ok(())).is_ok() {
        return Ok(0);
    }
    let mut entries: Vec<(u64, Timestamp, String, Vec<u8>, PathBuf, usize)> = Vec::new();
    for path in &list {
        let bytes = fs::read(path).map_err(io_at(path))?;
        for (idx, chunk) in bytes.split(|&b| b == b'\n').enumerate() {
            if chunk.is_empty() {
                continue;
            }
            let l: Line = serde_json::from_slice(chunk).map_err(|e| {
                damaged(
                    path,
                    idx + 1,
                    0,
                    &format!("unparsable line during repair: {e}"),
                )
            })?;
            entries.push((l.seq, l.ts, l.prev, chunk.to_vec(), path.clone(), idx + 1));
        }
    }
    if entries.is_empty() {
        return Ok(0);
    }
    entries.sort_by_key(|e| e.0);
    let mut expected_prev = GENESIS.to_owned();
    for (expected_seq, (seq, _ts, prev, raw, path, lineno)) in (1u64..).zip(entries.iter()) {
        if *seq != expected_seq {
            return Err(damaged(
                path,
                *lineno,
                expected_seq,
                &format!("cannot repair journal: expected seq {expected_seq}, found {seq}"),
            ));
        }
        if prev != &expected_prev {
            return Err(damaged(
                path,
                *lineno,
                expected_seq,
                "cannot repair journal: hash chain mismatch",
            ));
        }
        expected_prev = blake3::hash(raw).to_hex().to_string();
    }

    // Group the verified raw bytes into monotonic `YYYY/YYYY-MM-DD.jsonl` files.
    let mut by_file: std::collections::BTreeMap<String, Vec<u8>> =
        std::collections::BTreeMap::new();
    let mut max_rel = String::new();
    for (_seq, ts, _prev, raw, _path, _lineno) in &entries {
        let cand = rel(dir, &file_for(dir, *ts));
        let chosen = if cand < max_rel {
            max_rel.clone()
        } else {
            max_rel.clone_from(&cand);
            cand
        };
        let buf = by_file.entry(chosen).or_default();
        buf.extend_from_slice(raw);
        buf.push(b'\n');
    }

    let unique = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let stage = dir.join(format!(".repair-stage-{unique}"));
    for (r, buf) in &by_file {
        let dst = stage.join(r);
        let parent = dst.parent().unwrap_or(&stage);
        fs::create_dir_all(parent).map_err(io_at(parent))?;
        let mut f = File::create(&dst).map_err(io_at(&dst))?;
        f.write_all(buf)
            .and_then(|()| f.sync_all())
            .map_err(io_at(&dst))?;
        fsync_dir(parent)?;
    }
    // Verify the complete staged replacement BEFORE touching live files!
    let staged_n = replay(&stage, |_| Ok(()))?;
    if staged_n != entries.len() as u64 {
        let _ = fs::remove_dir_all(&stage);
        return Err(damaged(
            &stage,
            0,
            staged_n,
            "staged journal verification count mismatch",
        ));
    }

    // Back up original files under a unique directory before switching in the verified stage.
    let backup = dir.join(format!("repaired-backup-{unique}"));
    let mut moved_originals: Vec<(PathBuf, PathBuf)> = Vec::new();
    for path in &list {
        let r = rel(dir, path);
        let dst = backup.join(&r);
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p).map_err(io_at(p))?;
        }
        if let Err(e) = fs::rename(path, &dst) {
            for (orig, bak) in moved_originals.iter().rev() {
                let _ = fs::rename(bak, orig);
            }
            let _ = fs::remove_dir_all(&stage);
            return Err(io_at(&dst)(e));
        }
        moved_originals.push((path.clone(), dst));
    }

    let mut installed: Vec<PathBuf> = Vec::new();
    for r in by_file.keys() {
        let src = stage.join(r);
        let dst = dir.join(r);
        let parent = dst.parent().unwrap_or(dir);
        if let Err(e) = fs::create_dir_all(parent).and_then(|()| fs::rename(&src, &dst)) {
            for p in installed.iter().rev() {
                let _ = fs::remove_file(p);
            }
            for (orig, bak) in moved_originals.iter().rev() {
                let _ = fs::rename(bak, orig);
            }
            let _ = fs::remove_dir_all(&stage);
            return Err(io_at(&dst)(e));
        }
        fsync_dir(parent)?;
        installed.push(dst);
    }
    let _ = fs::remove_dir_all(&stage);
    fsync_dir(dir)?;

    let verified = replay(dir, |_| Ok(()))?;
    Ok(verified)
}
