//! Ports (spec §8, ADR 0006). Each is a trait without adapter dependencies; adapters live in
//! `adapters/` and pass the port's conformance suite in `tapelib-testkit`.

use std::io::{self, Read};
use std::path::Path;

use jiff::Timestamp;
use tapelib_core::ingest::{CarrierFacts, WalkAccounting};
use tapelib_io::UncachedRead;

/// One regular file found on a carrier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkFile {
    /// Relative path, `/`-separated, raw bytes.
    pub path: Vec<u8>,
    pub size: u64,
    pub mtime_ns: Option<i128>,
}

/// The result of walking a carrier: every entry accounted for (S2 `Scanned`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Walk {
    pub accounting: WalkAccounting,
    pub files: Vec<WalkFile>,
    pub symlinks: Vec<Vec<u8>>,
    pub errors: Vec<(Vec<u8>, String)>,
}

/// A carrier or folder tapelib reads from. Never writes.
pub trait Source: Send + Sync {
    /// `card`, `folder`, `image`, …
    fn kind(&self) -> &str;
    fn facts(&self) -> CarrierFacts;
    /// Whether the source is mounted read-only (a writable source is refused).
    fn read_only(&self) -> bool;
    /// Still attached? A removed source makes every later read fail, never return short data.
    fn present(&self) -> bool;
    fn walk(&self) -> io::Result<Walk>;
    /// A normal read (the first read, streamed to the store).
    fn open(&self, path: &[u8]) -> io::Result<Box<dyn Read + Send>>;
    /// The second read, from the medium (S1.1).
    fn reread_uncached(&self, path: &[u8]) -> io::Result<UncachedRead>;
}

/// Makes a sealed directory immutable (ZFS snapshot + hold, `chattr +i`, or nothing).
pub trait Immutability: Send + Sync {
    fn name(&self) -> &str;
    /// Protects `dir` after it was sealed; returns the snapshot name if one was taken.
    fn protect(&self, dir: &Path, label: &str) -> io::Result<Option<String>>;
    /// Whether this adapter actually protects anything (the no-op one is flagged in reports).
    fn effective(&self) -> bool;
}

/// Does nothing; reports itself as not effective (tests, filesystems without support).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoImmutability;

impl Immutability for NoImmutability {
    fn name(&self) -> &'static str {
        "none"
    }
    fn protect(&self, _: &Path, _: &str) -> io::Result<Option<String>> {
        Ok(None)
    }
    fn effective(&self) -> bool {
        false
    }
}

pub trait Clock: Send + Sync {
    fn now(&self) -> Timestamp;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

/// A clock tests move by hand.
#[derive(Debug)]
pub struct FakeClock(std::sync::Mutex<Timestamp>);

impl FakeClock {
    #[must_use]
    pub fn new(t: Timestamp) -> Self {
        Self(std::sync::Mutex::new(t))
    }
    pub fn set(&self, t: Timestamp) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = t;
    }
    pub fn advance(&self, d: jiff::SignedDuration) {
        let mut g = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *g = g.checked_add(d).unwrap_or(*g);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Timestamp {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Tells a person something (log, desktop notification, webhook).
pub trait Notifier: Send + Sync {
    fn notify(&self, title: &str, body: &str);
}

#[derive(Debug, Default, Clone, Copy)]
pub struct LogNotifier;

impl Notifier for LogNotifier {
    fn notify(&self, title: &str, body: &str) {
        eprintln!("[tapelib] {title}: {body}");
    }
}
