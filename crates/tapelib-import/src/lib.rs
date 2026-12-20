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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub size: u64,
    pub mtime_ns: i128,
    pub content: Option<ContentId>,
    pub error: Option<String>,
    pub excluded: Option<String>,
    pub symlink: bool,
    pub probe: Option<tapelib_media::Probe>,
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
    pub size: u64,
    pub content: Option<ContentId>,
    #[serde(flatten)]
    pub class: Class,
    pub time: Option<DateTime>,
    pub time_source: Option<String>,
    pub confidence: Option<Confidence>,
    pub mtime_rewritten: bool,
}

pub const RECORDS: &str = "inventory.jsonl";

fn rel_of(root: &Path, p: &Path) -> String {
    String::from_utf8_lossy(p.strip_prefix(root).unwrap_or(p).as_os_str().as_bytes()).into_owned()
}

/// Walks and hashes `root` (never writing under it), appending records to `state/inventory.jsonl`
/// (fsynced per record). A file already recorded with the same size and mtime is not hashed
/// again, so an interrupted inventory resumes. Returns the records, last one per path.
pub fn inventory(root: &Path, state: &Path, rules: &Rules) -> io::Result<Vec<Record>> {
    fs::create_dir_all(state)?;
    if state.starts_with(root) {
        return Err(io::Error::other(
            "the inventory state must live outside the source",
        ));
    }
    let mut known: HashMap<String, Record> = load(state)?;
    let mut out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(state.join(RECORDS))?;
    let mut stack = vec![root.to_path_buf()];
    let mut seen = Vec::new();
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = match fs::read_dir(&dir) {
            Ok(rd) => rd.flatten().collect(),
            Err(e) => {
                let rel = rel_of(root, &dir);
                let r = Record {
                    path: format!("{rel}/"),
                    size: 0,
                    mtime_ns: 0,
                    content: None,
                    error: Some(e.to_string()),
                    excluded: None,
                    symlink: false,
                    probe: None,
                };
                append(&mut out, &r)?;
                seen.push(r.path.clone());
                known.insert(r.path.clone(), r);
                continue;
            }
        };
        entries.sort_by_key(fs::DirEntry::file_name);
        for e in entries {
            let p = e.path();
            let rel = rel_of(root, &p);
            let Ok(md) = fs::symlink_metadata(&p) else {
                continue;
            };
            if md.is_dir() {
                if rules.excludes(&format!("{rel}/x")).is_some() {
                    // Count every file under an excluded directory, without reading it.
                    for f in walk_all(&p) {
                        let r = Record {
                            path: rel_of(root, &f),
                            size: fs::symlink_metadata(&f).map_or(0, |m| m.len()),
                            mtime_ns: 0,
                            content: None,
                            error: None,
                            excluded: rules.excludes(&rel_of(root, &f)),
                            symlink: false,
                            probe: None,
                        };
                        seen.push(r.path.clone());
                        if known.get(&r.path) != Some(&r) {
                            append(&mut out, &r)?;
                            known.insert(r.path.clone(), r);
                        }
                    }
                } else {
                    stack.push(p);
                }
                continue;
            }
            let mtime_ns = i128::from(md.mtime()) * 1_000_000_000 + i128::from(md.mtime_nsec());
            seen.push(rel.clone());
            if let Some(k) = known.get(&rel)
                && k.size == md.len()
                && k.mtime_ns == mtime_ns
                && k.error.is_none()
            {
                continue;
            }
            let mut r = Record {
                path: rel.clone(),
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
            known.insert(rel, r);
        }
    }
    // Files that disappeared since an earlier run are not part of this inventory.
    let mut v: Vec<Record> = seen.into_iter().filter_map(|p| known.remove(&p)).collect();
    v.sort_by(|a, b| a.path.cmp(&b.path));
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

fn load(state: &Path) -> io::Result<HashMap<String, Record>> {
    let mut m = HashMap::new();
    let Ok(f) = fs::File::open(state.join(RECORDS)) else {
        return Ok(m);
    };
    for line in io::BufReader::new(f).lines() {
        // A torn last line (crash mid-write) is ignored: that file is hashed again.
        if let Ok(r) = serde_json::from_str::<Record>(&line?) {
            m.insert(r.path.clone(), r);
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
    let mut first_of: BTreeMap<ContentId, &str> = BTreeMap::new();
    let mut by_second: HashMap<i128, usize> = HashMap::new();
    for r in records {
        if let Some(c) = r.content {
            first_of.entry(c).or_insert(&r.path);
        }
        if r.content.is_some() {
            *by_second
                .entry(r.mtime_ns.div_euclid(1_000_000_000))
                .or_default() += 1;
        }
    }
    // Stem → (path, content, duration) of the largest file with that stem (the likely original).
    let mut by_stem: HashMap<String, Vec<(&str, ContentId, Option<f64>, u64)>> = HashMap::new();
    for r in records {
        if let Some(c) = r.content {
            by_stem.entry(stem(&r.path)).or_default().push((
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
            let class = if let Some(rule) = &r.excluded {
                Class::Excluded { rule: rule.clone() }
            } else if r.symlink {
                Class::Excluded {
                    rule: "symlink".into(),
                }
            } else if let Some(e) = &r.error {
                Class::Unreadable { error: e.clone() }
            } else if let Some(c) = r.content {
                let first = first_of.get(&c).copied().unwrap_or(&r.path);
                let dur = r.probe.as_ref().and_then(|p| p.num("duration_s"));
                let original = by_stem.get(&stem(&r.path)).and_then(|v| {
                    v.iter()
                        .filter(|(p, oc, d, sz)| {
                            *p != r.path
                                && *oc != c
                                && *sz > r.size
                                && d.zip(dur).is_some_and(|(a, b)| (a - b).abs() < 0.5)
                        })
                        .max_by_key(|x| x.3)
                });
                if first != r.path {
                    Class::DuplicateInSource {
                        of: first.to_owned(),
                    }
                } else if in_archive(c) {
                    Class::DuplicateOfArchive
                } else if let Some((p, oc, ..)) = original {
                    // The first occurrence of the original's bytes names it (copies tie).
                    Class::ProbableDerivative {
                        of: first_of.get(oc).copied().unwrap_or(p).to_owned(),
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
