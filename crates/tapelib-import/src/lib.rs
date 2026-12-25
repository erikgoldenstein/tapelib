//! J0, the existing archive (PLAN Phase 3). Everything here reads the source only.
//!
//! 1. [`inventory`] walks a source (a ZFS snapshot or a read-only mount), hashes every file
//!    with an uncached read, and keeps a resumable record list outside the source.
//! 2. [`classify`] gives every file exactly one class: new, duplicate (within the source or of
//!    an existing asset), probable derivative (same name and duration, other bytes — reported,
//!    never merged), unreadable, or excluded by an explicit rule.
//! 3. Per file, a time with its source: metadata > file name > folder date > mtime, and mtimes
//!    that look rewritten (a burst of files with one copy time) are flagged.
//! 4. [`Filtered`] is the source the import ingests: excluded entries are counted, not copied.
//! 5. [`reconcile`]: counts and bytes per class sum to the whole; checked against the external
//!    `b3sum` listing from Phase 0.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use jiff::civil::DateTime;
use serde::{Deserialize, Serialize};
use tapelib_core::id::ContentId;
use tapelib_organize::{Confidence, Source as TimeSource};

pub mod filtered;
pub use filtered::Filtered;

/// Explicit exclusion rules (user preferences with safe defaults; every exclusion is counted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rules {
    /// File names left out (case-insensitive).
    pub names: Vec<String>,
    /// File name prefixes left out (AppleDouble `._`).
    pub prefixes: Vec<String>,
    /// Directory names whose whole subtree is left out.
    pub dirs: Vec<String>,
    /// This many files or more sharing one mtime second are flagged as copied (mtime rewritten).
    pub mtime_burst: usize,
}

impl Default for Rules {
    fn default() -> Self {
        let v = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect();
        Self {
            names: v(&[
                ".DS_Store",
                "Thumbs.db",
                "desktop.ini",
                "ehthumbs.db",
                ".localized",
            ]),
            prefixes: v(&["._"]),
            dirs: v(&[
                ".Trashes",
                ".Spotlight-V100",
                ".fseventsd",
                ".TemporaryItems",
                "@eaDir",
                "$RECYCLE.BIN",
                "System Volume Information",
                ".thumbnails",
                ".cache",
            ]),
            mtime_burst: 20,
        }
    }
}

impl Rules {
    /// The rule that excludes `rel` (a path relative to the source root), if any.
    #[must_use]
    pub fn excludes(&self, rel: &str) -> Option<String> {
        let mut parts = rel.split('/').peekable();
        while let Some(p) = parts.next() {
            if parts.peek().is_some() {
                if self.dirs.iter().any(|d| d == p) {
                    return Some(format!("dir:{p}"));
                }
            } else {
                if self.names.iter().any(|n| n.eq_ignore_ascii_case(p)) {
                    return Some(format!("name:{p}"));
                }
                if let Some(x) = self.prefixes.iter().find(|x| p.starts_with(x.as_str())) {
                    return Some(format!("prefix:{x}"));
                }
            }
        }
        None
    }
}

/// One walked file (inventory line; the last line for a path wins).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub path: String,
    /// Hex-encoded raw Unix path bytes when `path` is not valid UTF-8 (lossless identity key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_hex: Option<String>,
    pub size: u64,
    pub mtime_ns: i128,
    pub content: Option<ContentId>,
    pub error: Option<String>,
    pub excluded: Option<String>,
    pub symlink: bool,
    pub probe: Option<tapelib_media::Probe>,
}

impl Record {
    /// Lossless raw path bytes (falls back to `path.as_bytes()` for valid UTF-8).
    #[must_use]
    pub fn raw_path(&self) -> Vec<u8> {
        self.path_hex
            .as_deref()
            .and_then(decode_hex)
            .unwrap_or_else(|| self.path.as_bytes().to_vec())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "class")]
pub enum Class {
    New,
    DuplicateInSource { of: String },
    DuplicateOfArchive,
    ProbableDerivative { of: String },
    Unreadable { error: String },
    Excluded { rule: String },
}

impl Class {
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::New => "new",
            Self::DuplicateInSource { .. } => "duplicate-in-source",
            Self::DuplicateOfArchive => "duplicate-of-archive",
            Self::ProbableDerivative { .. } => "probable-derivative",
            Self::Unreadable { .. } => "unreadable",
            Self::Excluded { .. } => "excluded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Classified {
    pub path: String,
    /// Hex-encoded raw Unix path bytes when `path` is not valid UTF-8 (lossless identity key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_hex: Option<String>,
    pub size: u64,
    pub content: Option<ContentId>,
    #[serde(flatten)]
    pub class: Class,
    pub time: Option<DateTime>,
    pub time_source: Option<String>,
    pub confidence: Option<Confidence>,
    pub mtime_rewritten: bool,
}

impl Classified {
    /// Lossless raw path bytes (falls back to `path.as_bytes()` for valid UTF-8).
    #[must_use]
    pub fn raw_path(&self) -> Vec<u8> {
        self.path_hex
            .as_deref()
            .and_then(decode_hex)
            .unwrap_or_else(|| self.path.as_bytes().to_vec())
    }
}

pub const RECORDS: &str = "inventory.jsonl";
pub const FINALIZED: &str = "finalized.json";

/// Lifecycle status of an import inventory (ADR 0017).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InventoryStatus {
    Scanning,
    Reconciled,
    Finalized,
}

/// One lossless entry inside a [`FinalizedInventory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalizedEntry {
    pub path: String,
    pub path_hex: String,
    pub size: u64,
    pub content: Option<ContentId>,
    pub class: Class,
}

impl FinalizedEntry {
    #[must_use]
    pub fn raw_path(&self) -> Vec<u8> {
        decode_hex(&self.path_hex).unwrap_or_else(|| self.path.as_bytes().to_vec())
    }
}

/// Immutable, digest-verified import inventory bound to release authorization (ADR 0017, I4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalizedInventory {
    pub schema: u32,
    pub inventory_id: String,
    pub status: InventoryStatus,
    pub source_root: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub unreadable_count: usize,
    pub excluded_count: usize,
    /// Exclusion rules that were active when this inventory was finalized (reused at release time).
    #[serde(default)]
    pub rules: Rules,
    /// Canonical BLAKE3 hex over sorted `(path_hex, size, content, class)` entries.
    pub digest: String,
    pub entries: Vec<FinalizedEntry>,
}

impl FinalizedInventory {
    /// Recomputes the canonical BLAKE3 digest of this inventory's entries and header counts.
    #[must_use]
    pub fn compute_digest(&self) -> String {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"tapelib-finalized-inventory-v1\n");
        buf.extend_from_slice(self.source_root.as_bytes());
        buf.push(b'\n');
        let mut sorted = self.entries.clone();
        sorted.sort_by(|a, b| a.path_hex.cmp(&b.path_hex));
        for e in &sorted {
            buf.extend_from_slice(e.path_hex.as_bytes());
            buf.push(b'\t');
            buf.extend_from_slice(e.size.to_string().as_bytes());
            buf.push(b'\t');
            if let Some(c) = e.content {
                buf.extend_from_slice(c.to_string().as_bytes());
            } else {
                buf.extend_from_slice(b"none");
            }
            buf.push(b'\t');
            buf.extend_from_slice(e.class.name().as_bytes());
            buf.push(b'\n');
        }
        ContentId::of(&buf).to_string()
    }

    /// Validates internal structural integrity and digest consistency.
    pub fn verify_integrity(&self) -> io::Result<()> {
        if self.schema != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported finalized inventory schema {}", self.schema),
            ));
        }
        if self.status != InventoryStatus::Finalized {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "inventory {} is not finalized ({:?})",
                    self.inventory_id, self.status
                ),
            ));
        }
        if self.entries.len() != self.file_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "inventory {} file_count mismatch: header says {}, found {}",
                    self.inventory_id,
                    self.file_count,
                    self.entries.len()
                ),
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut bytes = 0u64;
        let mut unreadable = 0usize;
        let mut excluded = 0usize;
        for e in &self.entries {
            if !seen.insert(e.path_hex.as_str()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "inventory {} contains duplicate raw path {}",
                        self.inventory_id, e.path
                    ),
                ));
            }
            bytes = bytes.saturating_add(e.size);
            match e.class {
                Class::Unreadable { .. } => unreadable += 1,
                Class::Excluded { .. } => excluded += 1,
                _ => {}
            }
        }
        if bytes != self.total_bytes
            || unreadable != self.unreadable_count
            || excluded != self.excluded_count
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "inventory {} summary counts disagree with entries",
                    self.inventory_id
                ),
            ));
        }
        let expected = self.compute_digest();
        if self.digest != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "inventory {} digest mismatch (expected {expected}, got {})",
                    self.inventory_id, self.digest
                ),
            ));
        }
        Ok(())
    }
}

/// Validates complete 1-to-1 coverage between `records` and `classified`, builds an immutable
/// [`FinalizedInventory`] using default exclusion rules, and writes `state/finalized.json` atomically.
pub fn finalize_inventory(
    source_root: &Path,
    state: &Path,
    records: &[Record],
    classified: &[Classified],
) -> io::Result<FinalizedInventory> {
    finalize_inventory_with_rules(source_root, state, records, classified, &Rules::default())
}

/// Validates complete 1-to-1 coverage between `records` and `classified`, builds an immutable
/// [`FinalizedInventory`] capturing the active exclusion `rules`, and writes `state/finalized.json`
/// atomically.
pub fn finalize_inventory_with_rules(
    source_root: &Path,
    state: &Path,
    records: &[Record],
    classified: &[Classified],
    rules: &Rules,
) -> io::Result<FinalizedInventory> {
    let rec_by_raw: HashMap<Vec<u8>, &Record> = records.iter().map(|r| (r.raw_path(), r)).collect();
    let cls_by_raw: HashMap<Vec<u8>, &Classified> =
        classified.iter().map(|c| (c.raw_path(), c)).collect();
    if rec_by_raw.len() != cls_by_raw.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "cannot finalize inventory: {} raw inventoried path(s) vs {} classified path(s)",
                rec_by_raw.len(),
                cls_by_raw.len()
            ),
        ));
    }
    let mut entries = Vec::with_capacity(cls_by_raw.len());
    let mut total_bytes = 0u64;
    let mut unreadable_count = 0usize;
    let mut excluded_count = 0usize;
    for (raw, rec) in &rec_by_raw {
        let Some(cls) = cls_by_raw.get(raw) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "cannot finalize inventory: raw path {:?} missing from classification",
                    String::from_utf8_lossy(raw)
                ),
            ));
        };
        if cls.size != rec.size || cls.content != rec.content {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "cannot finalize inventory: classification disagrees with inventory for {}",
                    rec.path
                ),
            ));
        }
        total_bytes = total_bytes.saturating_add(cls.size);
        match cls.class {
            Class::Unreadable { .. } => unreadable_count += 1,
            Class::Excluded { .. } => excluded_count += 1,
            _ => {}
        }
        entries.push(FinalizedEntry {
            path: cls.path.clone(),
            path_hex: encode_hex(raw),
            size: cls.size,
            content: cls.content,
            class: cls.class.clone(),
        });
    }
    entries.sort_by(|a, b| a.path_hex.cmp(&b.path_hex));
    let source_canonical = fs::canonicalize(source_root)
        .unwrap_or_else(|_| source_root.to_path_buf())
        .display()
        .to_string();
    let mut fin = FinalizedInventory {
        schema: 1,
        inventory_id: tapelib_core::id::IngestId::new(jiff::Timestamp::now()).to_string(),
        status: InventoryStatus::Finalized,
        source_root: source_canonical,
        file_count: entries.len(),
        total_bytes,
        unreadable_count,
        excluded_count,
        rules: rules.clone(),
        digest: String::new(),
        entries,
    };
    fin.digest = fin.compute_digest();
    let bytes = serde_json::to_vec_pretty(&fin).map_err(io::Error::other)?;
    tapelib_io::durable::write_durable(state, FINALIZED, &bytes)?;
    Ok(fin)
}

/// Rescans `fin.source_root` live at release time (I4) to confirm the source has not gained new
/// unarchived files, had inventoried files modified, or developed unreadable entries since the
/// finalized inventory was recorded. Returns blocking reasons (empty means source matches).
pub fn verify_source_matches_finalized(fin: &FinalizedInventory) -> io::Result<Vec<String>> {
    let root = Path::new(&fin.source_root);
    let mut reasons = Vec::new();
    match fs::metadata(root) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            reasons.push(format!(
                "source root {} is no longer a directory",
                fin.source_root
            ));
            return Ok(reasons);
        }
        Err(e) => {
            reasons.push(format!(
                "source root {} is missing or unreadable: {e}",
                fin.source_root
            ));
            return Ok(reasons);
        }
    }
    let inv_by_raw: HashMap<Vec<u8>, &FinalizedEntry> =
        fin.entries.iter().map(|e| (e.raw_path(), e)).collect();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = match fs::read_dir(&dir) {
            Ok(rd) => rd.flatten().collect(),
            Err(e) => {
                let raw = raw_rel_of(root, &dir);
                let (rel, _) = display_and_hex(&raw);
                reasons.push(format!(
                    "source directory unreadable during release check ({rel}): {e}"
                ));
                continue;
            }
        };
        entries.sort_by_key(fs::DirEntry::file_name);
        for e in entries {
            let p = e.path();
            let raw = raw_rel_of(root, &p);
            let (rel, _) = display_and_hex(&raw);
            let md = match fs::symlink_metadata(&p) {
                Ok(m) => m,
                Err(err) => {
                    reasons.push(format!(
                        "source entry unreadable during release check ({rel}): {err}"
                    ));
                    continue;
                }
            };
            if md.is_dir() {
                if fin.rules.excludes(&format!("{rel}/x")).is_none() {
                    stack.push(p);
                }
                continue;
            }
            if fin.rules.excludes(&rel).is_some() {
                continue;
            }
            let Some(entry) = inv_by_raw.get(&raw) else {
                reasons.push(format!(
                    "source gained uninventoried file since inventory: {rel} (re-run `tape import inventory`)"
                ));
                continue;
            };
            if md.file_type().is_symlink() {
                if entry.content.is_some() {
                    reasons.push(format!(
                        "source file was replaced by a symlink since inventory: {rel}"
                    ));
                }
                continue;
            }
            let Some(expected_cid) = entry.content else {
                reasons.push(format!(
                    "source entry changed since inventory: {rel} (re-run `tape import inventory`)"
                ));
                continue;
            };
            if md.len() != entry.size {
                reasons.push(format!(
                    "source file size changed since inventory: {rel} (was {} bytes, now {} bytes)",
                    entry.size,
                    md.len()
                ));
                continue;
            }
            match tapelib_io::hash_uncached(&p) {
                Ok(u) if u.digests.id == expected_cid => {}
                Ok(_) => {
                    reasons.push(format!(
                        "source file content changed since inventory: {rel} (re-run `tape import inventory`)"
                    ));
                }
                Err(err) => {
                    reasons.push(format!(
                        "source file became unreadable during release check ({rel}): {err}"
                    ));
                }
            }
        }
    }
    Ok(reasons)
}

/// Loads `state/finalized.json` and cross-checks its digest, completeness, and agreement with
/// `state/inventory.jsonl` and `state/classified.jsonl` so truncated or tampered state can never
/// authorize deletion (I4).
pub fn load_finalized(state: &Path) -> io::Result<FinalizedInventory> {
    let raw = fs::read(state.join(FINALIZED))?;
    let fin: FinalizedInventory = serde_json::from_slice(&raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid finalized.json: {e}"),
        )
    })?;
    fin.verify_integrity()?;

    // Cross-check against `inventory.jsonl` if present.
    let inv_path = state.join(RECORDS);
    if inv_path.is_file() {
        let inv = load(state)?;
        if inv.len() != fin.entries.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "finalized inventory has {} entries, but inventory.jsonl has {}",
                    fin.entries.len(),
                    inv.len()
                ),
            ));
        }
        for e in &fin.entries {
            let Some(rec) = inv.get(&e.raw_path()) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("finalized entry {} absent from inventory.jsonl", e.path),
                ));
            };
            if rec.content != e.content || rec.size != e.size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("finalized entry {} disagrees with inventory.jsonl", e.path),
                ));
            }
        }
    }

    // Cross-check against `classified.jsonl` if present (catches empty/truncated classified files).
    let cls_path = state.join("classified.jsonl");
    if cls_path.is_file() {
        let text = fs::read_to_string(&cls_path)?;
        let mut cls_map: HashMap<Vec<u8>, Classified> = HashMap::new();
        for (idx, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let c: Classified = serde_json::from_str(line).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("classified.jsonl line {}: {e}", idx + 1),
                )
            })?;
            cls_map.insert(c.raw_path(), c);
        }
        if cls_map.len() != fin.entries.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "classified.jsonl has {} entries, expected {} from finalized inventory",
                    cls_map.len(),
                    fin.entries.len()
                ),
            ));
        }
        for e in &fin.entries {
            let Some(c) = cls_map.get(&e.raw_path()) else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("classified.jsonl missing finalized path {}", e.path),
                ));
            };
            if c.content != e.content || c.size != e.size || c.class != e.class {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "classified.jsonl disagrees with finalized inventory for {}",
                        e.path
                    ),
                ));
            }
        }
    }
    Ok(fin)
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.as_bytes().as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(u8::try_from((hi << 4) | lo).ok()?);
    }
    Some(out)
}

fn raw_rel_of(root: &Path, p: &Path) -> Vec<u8> {
    p.strip_prefix(root)
        .unwrap_or(p)
        .as_os_str()
        .as_bytes()
        .to_vec()
}

fn display_and_hex(raw: &[u8]) -> (String, Option<String>) {
    match std::str::from_utf8(raw) {
        Ok(s) => (s.to_owned(), None),
        Err(_) => (
            String::from_utf8_lossy(raw).into_owned(),
            Some(encode_hex(raw)),
        ),
    }
}

/// Loads `state/inventory.jsonl` keyed by lossless raw path bytes (last record per raw path wins).
pub fn load_inventory(state: &Path) -> io::Result<HashMap<Vec<u8>, Record>> {
    load(state)
}

/// Walks and hashes `root` (never writing under it), appending records to `state/inventory.jsonl`
/// (fsynced per record). A file already recorded with the same size and mtime is not hashed
/// again, so an interrupted inventory resumes. Returns the records, last one per raw path.
pub fn inventory(root: &Path, state: &Path, rules: &Rules) -> io::Result<Vec<Record>> {
    fs::create_dir_all(state)?;
    // Starting a new scan invalidates any previously finalized snapshot until re-classified.
    let _ = fs::remove_file(state.join(FINALIZED));
    if state.starts_with(root) {
        return Err(io::Error::other(
            "the inventory state must live outside the source",
        ));
    }
    let mut known: HashMap<Vec<u8>, Record> = load(state)?;
    let mut out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(state.join(RECORDS))?;
    let mut stack = vec![root.to_path_buf()];
    let mut seen: Vec<Vec<u8>> = Vec::new();
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = match fs::read_dir(&dir) {
            Ok(rd) => rd.flatten().collect(),
            Err(e) => {
                let mut raw = raw_rel_of(root, &dir);
                raw.push(b'/');
                let (path, path_hex) = display_and_hex(&raw);
                let r = Record {
                    path,
                    path_hex,
                    size: 0,
                    mtime_ns: 0,
                    content: None,
                    error: Some(e.to_string()),
                    excluded: None,
                    symlink: false,
                    probe: None,
                };
                append(&mut out, &r)?;
                seen.push(raw.clone());
                known.insert(raw, r);
                continue;
            }
        };
        entries.sort_by_key(fs::DirEntry::file_name);
        for e in entries {
            let p = e.path();
            let raw = raw_rel_of(root, &p);
            let (rel, path_hex) = display_and_hex(&raw);
            let md = match fs::symlink_metadata(&p) {
                Ok(m) => m,
                Err(e) => {
                    let r = Record {
                        path: rel,
                        path_hex,
                        size: 0,
                        mtime_ns: 0,
                        content: None,
                        error: Some(e.to_string()),
                        excluded: None,
                        symlink: false,
                        probe: None,
                    };
                    append(&mut out, &r)?;
                    seen.push(raw.clone());
                    known.insert(raw, r);
                    continue;
                }
            };
            if md.is_dir() {
                if rules.excludes(&format!("{rel}/x")).is_some() {
                    // Count every file under an excluded directory, without reading it.
                    for f in walk_all(&p) {
                        let f_raw = raw_rel_of(root, &f);
                        let (f_rel, f_hex) = display_and_hex(&f_raw);
                        let r = Record {
                            path: f_rel.clone(),
                            path_hex: f_hex,
                            size: fs::symlink_metadata(&f).map_or(0, |m| m.len()),
                            mtime_ns: 0,
                            content: None,
                            error: None,
                            excluded: rules.excludes(&f_rel),
                            symlink: false,
                            probe: None,
                        };
                        seen.push(f_raw.clone());
                        if known.get(&f_raw) != Some(&r) {
                            append(&mut out, &r)?;
                            known.insert(f_raw, r);
                        }
                    }
                } else {
                    stack.push(p);
                }
                continue;
            }
            let mtime_ns = i128::from(md.mtime()) * 1_000_000_000 + i128::from(md.mtime_nsec());
            seen.push(raw.clone());
            if let Some(k) = known.get(&raw)
                && k.size == md.len()
                && k.mtime_ns == mtime_ns
                && k.error.is_none()
            {
                continue;
            }
            let mut r = Record {
                path: rel.clone(),
                path_hex,
                size: md.len(),
                mtime_ns,
                content: None,
                error: None,
                excluded: rules.excludes(&rel),
                symlink: md.file_type().is_symlink(),
                probe: None,
            };
            if r.excluded.is_none() && !r.symlink {
                match tapelib_io::hash_uncached(&p) {
                    Ok(u) => {
                        r.content = Some(u.digests.id);
                        r.probe = Some(tapelib_media::probe(&p));
                    }
                    Err(e) => r.error = Some(e.to_string()),
                }
            }
            append(&mut out, &r)?;
            known.insert(raw, r);
        }
    }
    // Files that disappeared since an earlier run are not part of this inventory.
    let mut v: Vec<Record> = seen.into_iter().filter_map(|p| known.remove(&p)).collect();
    v.sort_by_key(Record::raw_path);
    Ok(v)
}

fn walk_all(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(e.path());
            } else {
                out.push(e.path());
            }
        }
    }
    out
}

fn append(out: &mut fs::File, r: &Record) -> io::Result<()> {
    let mut line = serde_json::to_vec(r).map_err(io::Error::other)?;
    line.push(b'\n');
    out.write_all(&line)?;
    out.sync_data()
}

fn load(state: &Path) -> io::Result<HashMap<Vec<u8>, Record>> {
    let mut m = HashMap::new();
    let Ok(f) = fs::File::open(state.join(RECORDS)) else {
        return Ok(m);
    };
    for line in io::BufReader::new(f).lines() {
        // A torn last line (crash mid-write) is ignored: that file is hashed again.
        if let Ok(r) = serde_json::from_str::<Record>(&line?) {
            m.insert(r.raw_path(), r);
        }
    }
    Ok(m)
}

fn folder_date(path: &str) -> Option<DateTime> {
    let dirs: Vec<&str> = path.split('/').collect();
    for d in dirs[..dirs.len().saturating_sub(1)].iter().rev() {
        let digits: String = d
            .chars()
            .take_while(|c| c.is_ascii_digit() || "-_. ".contains(*c))
            .filter(char::is_ascii_digit)
            .collect();
        if digits.len() >= 8
            && let Ok(dt) = format!(
                "{}-{}-{}T12:00:00",
                &digits[0..4],
                &digits[4..6],
                &digits[6..8]
            )
            .parse::<DateTime>()
            && (1990..=2100).contains(&dt.year())
        {
            return Some(dt);
        }
    }
    None
}

fn stem(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .map_or(name, |(s, _)| s)
        .to_ascii_lowercase()
}

/// One class per record, plus its time. `in_archive` says whether a content is already an
/// asset (any location); `archive_names` maps stems of existing assets with their durations
/// for derivative detection across the archive.
#[must_use]
pub fn classify(
    records: &[Record],
    in_archive: &dyn Fn(ContentId) -> bool,
    rules: &Rules,
) -> Vec<Classified> {
    let mut first_of: BTreeMap<ContentId, (Vec<u8>, &str)> = BTreeMap::new();
    let mut by_second: HashMap<i128, usize> = HashMap::new();
    for r in records {
        if let Some(c) = r.content {
            first_of
                .entry(c)
                .or_insert_with(|| (r.raw_path(), r.path.as_str()));
        }
        if r.content.is_some() {
            *by_second
                .entry(r.mtime_ns.div_euclid(1_000_000_000))
                .or_default() += 1;
        }
    }
    // Stem → (raw_path, display_path, content, duration, size) of the largest file with that stem.
    let mut by_stem: HashMap<String, Vec<(Vec<u8>, &str, ContentId, Option<f64>, u64)>> =
        HashMap::new();
    for r in records {
        if let Some(c) = r.content {
            by_stem.entry(stem(&r.path)).or_default().push((
                r.raw_path(),
                &r.path,
                c,
                r.probe.as_ref().and_then(|p| p.num("duration_s")),
                r.size,
            ));
        }
    }
    records
        .iter()
        .map(|r| {
            let r_raw = r.raw_path();
            let class = if let Some(rule) = &r.excluded {
                Class::Excluded { rule: rule.clone() }
            } else if r.symlink {
                Class::Excluded {
                    rule: "symlink".into(),
                }
            } else if let Some(e) = &r.error {
                Class::Unreadable { error: e.clone() }
            } else if let Some(c) = r.content {
                let (first_raw, first_disp) = first_of
                    .get(&c)
                    .map_or((r_raw.as_slice(), r.path.as_str()), |(b, s)| {
                        (b.as_slice(), *s)
                    });
                let dur = r.probe.as_ref().and_then(|p| p.num("duration_s"));
                let original = by_stem.get(&stem(&r.path)).and_then(|v| {
                    v.iter()
                        .filter(|(p_raw, _, oc, d, sz)| {
                            *p_raw != r_raw
                                && *oc != c
                                && *sz > r.size
                                && d.zip(dur).is_some_and(|(a, b)| (a - b).abs() < 0.5)
                        })
                        .max_by_key(|x| x.4)
                });
                if first_raw != r_raw.as_slice() {
                    Class::DuplicateInSource {
                        of: first_disp.to_owned(),
                    }
                } else if in_archive(c) {
                    Class::DuplicateOfArchive
                } else if let Some((_, p, oc, ..)) = original {
                    // The first occurrence of the original's bytes names it (copies tie).
                    Class::ProbableDerivative {
                        of: first_of.get(oc).map_or(*p, |(_, s)| *s).to_owned(),
                    }
                } else {
                    Class::New
                }
            } else {
                Class::Unreadable {
                    error: "not hashed".into(),
                }
            };
            let rewritten = by_second
                .get(&r.mtime_ns.div_euclid(1_000_000_000))
                .is_some_and(|n| *n >= rules.mtime_burst);
            let (time, source, conf) = time_of(r, rewritten);
            Classified {
                path: r.path.clone(),
                path_hex: r.path_hex.clone(),
                size: r.size,
                content: r.content,
                class,
                time,
                time_source: source,
                confidence: conf,
                mtime_rewritten: rewritten,
            }
        })
        .collect()
}

fn time_of(
    r: &Record,
    mtime_rewritten: bool,
) -> (Option<DateTime>, Option<String>, Option<Confidence>) {
    if r.content.is_none() {
        return (None, None, None);
    }
    let fact = tapelib_organize::FileFact {
        ingest: tapelib_core::id::IngestId::new(jiff::Timestamp::UNIX_EPOCH),
        path: r.path.clone(),
        content: r.content.unwrap_or(ContentId {
            size: 0,
            blake3: [0; 32],
        }),
        size: r.size,
        mtime_ns: None,
        ingested_at: jiff::Timestamp::UNIX_EPOCH,
        probe: r.probe.clone(),
        carrier_label: None,
    };
    match tapelib_organize::raw_time(&fact) {
        Some(t) if t.source == TimeSource::Metadata => {
            return (
                Some(t.civil),
                Some("metadata".into()),
                Some(Confidence::Metadata),
            );
        }
        Some(t) if t.source == TimeSource::Filename => {
            return (
                Some(t.civil),
                Some("filename".into()),
                Some(Confidence::Inferred),
            );
        }
        _ => {}
    }
    if let Some(d) = folder_date(&r.path) {
        return (Some(d), Some("folder".into()), Some(Confidence::Inferred));
    }
    let ts = jiff::Timestamp::from_nanosecond(r.mtime_ns)
        .ok()
        .map(|t| jiff::tz::TimeZone::UTC.to_datetime(t));
    // A rewritten mtime is only an upper bound for when it was recorded.
    (
        ts,
        Some(
            if mtime_rewritten {
                "mtime-rewritten"
            } else {
                "mtime"
            }
            .into(),
        ),
        Some(if mtime_rewritten {
            Confidence::UpperBound
        } else {
            Confidence::Inferred
        }),
    )
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Tally {
    pub files: u64,
    pub bytes: u64,
}

/// Reconciliation of one source (3.4).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reconciliation {
    pub total: Tally,
    pub by_class: BTreeMap<String, Tally>,
    /// Against the external listing (`b3sum` format, Phase 0): paths listed with the same hash,
    /// listed with another hash, listed but absent now, and present but not listed.
    pub external: Option<External>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct External {
    pub listed: usize,
    pub matched: usize,
    pub differing: Vec<String>,
    pub missing: Vec<String>,
    pub unlisted: Vec<String>,
}

impl Reconciliation {
    /// Every file is in exactly one class: the classes sum to the total.
    #[must_use]
    pub fn sums_up(&self) -> bool {
        let f: u64 = self.by_class.values().map(|t| t.files).sum();
        let b: u64 = self.by_class.values().map(|t| t.bytes).sum();
        f == self.total.files && b == self.total.bytes
    }

    #[must_use]
    pub fn text(&self) -> String {
        use std::fmt::Write as _;
        let mut s = String::new();
        #[allow(clippy::cast_precision_loss)]
        let pct = |n: u64, d: u64| {
            if d == 0 {
                0.0
            } else {
                n as f64 * 100.0 / d as f64
            }
        };
        let _ = writeln!(
            s,
            "{:<22} {:>10} {:>16} {:>7}",
            "class", "files", "bytes", "%"
        );
        for (k, t) in &self.by_class {
            let _ = writeln!(
                s,
                "{k:<22} {:>10} {:>16} {:>6.2}%",
                t.files,
                t.bytes,
                pct(t.bytes, self.total.bytes)
            );
        }
        let _ = writeln!(
            s,
            "{:<22} {:>10} {:>16} {:>6.2}%",
            "total", self.total.files, self.total.bytes, 100.0
        );
        if let Some(x) = &self.external {
            let _ = writeln!(
                s,
                "external listing: {} listed, {} matched, {} differing, {} missing, {} unlisted",
                x.listed,
                x.matched,
                x.differing.len(),
                x.missing.len(),
                x.unlisted.len()
            );
        }
        s
    }
}

/// Builds the reconciliation, optionally against an external `b3sum` listing of the source.
#[must_use]
pub fn reconcile(items: &[Classified], external_b3sum: Option<&str>) -> Reconciliation {
    let mut r = Reconciliation::default();
    for i in items {
        r.total.files += 1;
        r.total.bytes += i.size;
        let t = r.by_class.entry(i.class.name().to_owned()).or_default();
        t.files += 1;
        t.bytes += i.size;
    }
    if let Some(list) = external_b3sum {
        let mine: HashMap<&str, Option<ContentId>> =
            items.iter().map(|i| (i.path.as_str(), i.content)).collect();
        let mut x = External::default();
        let mut listed = std::collections::HashSet::new();
        for line in list.lines() {
            let (esc, l) = line.strip_prefix('\\').map_or((false, line), |r| (true, r));
            let Some((hex, path)) = l.split_once("  ") else {
                continue;
            };
            let path = if esc {
                path.replace("\\n", "\n").replace("\\\\", "\\")
            } else {
                path.to_owned()
            };
            let path = path.strip_prefix("./").unwrap_or(&path).to_owned();
            x.listed += 1;
            match mine.get(path.as_str()) {
                Some(Some(c)) if c.to_string().ends_with(hex) => x.matched += 1,
                Some(_) => x.differing.push(path.clone()),
                None => x.missing.push(path.clone()),
            }
            listed.insert(path);
        }
        x.unlisted = items
            .iter()
            .filter(|i| !listed.contains(&i.path) && !matches!(i.class, Class::Excluded { .. }))
            .map(|i| i.path.clone())
            .collect();
        r.external = Some(x);
    }
    r
}
