//! The journal: append-only, hash-chained JSONL, the source of truth (PLAN.md Invariant 5,
//! `docs/spec.md` §3).
//!
//! - Files `<dir>/<YYYY>/<YYYY-MM-DD>.jsonl`, one entry per line.
//! - Entry: `v`, `seq` (from 1, no gaps), `ts`, `actor`, `kind`, `payload`, `prev` (BLAKE3 of
//!   the previous line's bytes). The chain hashes bytes, so readers never re-serialize.
//! - An append is acknowledged only after the line is fsynced (S3.1).
//! - Opening verifies the whole chain (S3.2), recovers a torn tail by moving it aside (S3.3) and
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
}

/// The journal, open for appending.
#[derive(Debug)]
pub struct Journal {
    dir: PathBuf,
    current: Option<(PathBuf, File)>,
    last_seq: u64,
    last_hash: String,
    last_ts: Option<Timestamp>,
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

/// Walks every entry in order, verifying the chain; calls `each` per verified entry.
/// `on_tail` decides what to do with a damaged last line of the last file: returning
/// `true` means "torn, handled"; `false` makes it an error.
fn walk(
    dir: &Path,
    mut each: impl FnMut(&Entry) -> Result<()>,
    mut on_tail: impl FnMut(&Path, u64, usize, u64) -> Result<bool>,
) -> Result<(u64, String, Option<Timestamp>, Option<String>)> {
    let (mut seq, mut hash, mut last_ts, mut read_only) = (0u64, GENESIS.to_owned(), None, None);
    let list = files(dir)?;
    for (fi, path) in list.iter().enumerate() {
        let bytes = fs::read(path).map_err(io_at(path))?;
        let last_file = fi + 1 == list.len();
        let mut offset = 0usize;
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
                if is_tail && on_tail(path, offset as u64, lineno, seq + 1)? {
                    return Ok((seq, hash, last_ts, read_only));
                }
                let reason = if end.is_none() {
                    "incomplete line"
                } else {
                    "unparsable line"
                };
                return Err(damaged(path, lineno, seq + 1, reason));
            };
            let damaged_here = |reason: String| damaged(path, lineno, seq + 1, &reason);
            if l.seq != seq + 1 {
                return Err(damaged_here(format!("seq {} out of order", l.seq)));
            }
            if l.prev != hash {
                return Err(damaged_here(
                    "prev does not match the previous entry's hash".into(),
                ));
            }
            if l.v > VERSION && read_only.is_none() {
                read_only = Some(format!(
                    "entry {} has schema v{} (this build writes v{VERSION})",
                    l.seq, l.v
                ));
            }
            let h = blake3::hash(line).to_hex().to_string();
            let entry = Entry {
                v: l.v,
                seq: l.seq,
                ts: l.ts,
                actor: l.actor,
                kind: l.kind,
                payload: l.payload,
                prev: l.prev,
                hash: h.clone(),
            };
            each(&entry)?;
            seq = entry.seq;
            hash = h;
            last_ts = Some(entry.ts);
            offset = end.map_or(bytes.len(), |e| e + 1);
        }
    }
    Ok((seq, hash, last_ts, read_only))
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
    walk(dir, each, |_, _, _, _| Ok(false)).map(|(seq, ..)| seq)
}

impl Journal {
    /// Opens (or creates) the journal at `dir`: verifies the chain, recovers a torn tail.
    pub fn open(dir: &Path) -> Result<(Self, Recovery)> {
        fs::create_dir_all(dir).map_err(io_at(dir))?;
        let mut torn = None;
        let (last_seq, last_hash, last_ts, read_only) = walk(
            dir,
            |_| Ok(()),
            |path, offset, _line, seq| {
                torn = Some(move_torn_tail(dir, path, offset, seq)?);
                Ok(true)
            },
        )?;
        let j = Self {
            dir: dir.to_owned(),
            current: None,
            last_seq,
            last_hash,
            last_ts,
            read_only: read_only.clone(),
        };
        Ok((
            j,
            Recovery {
                entries: last_seq,
                torn,
                read_only,
            },
        ))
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
        // Never move back to an earlier file when the clock steps back: order is by file name.
        let file_ts = self.last_ts.map_or(ts, |l| l.max(ts));
        let path = file_for(&self.dir, file_ts);
        let file = self.file(&path)?;
        let mut buf = line.clone().into_bytes();
        buf.push(b'\n');
        let written = file.write_all(&buf).and_then(|()| file.sync_data());
        if let Err(e) = written {
            // The state of the file is unknown now; refuse further appends until reopened.
            self.read_only = Some(format!("append failed: {e}"));
            self.current = None;
            return Err(io_at(&path)(e));
        }
        let hash = blake3::hash(line.as_bytes()).to_hex().to_string();
        self.last_seq = seq;
        self.last_hash.clone_from(&hash);
        self.last_ts = Some(file_ts);
        Ok(Appended { seq, hash })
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
