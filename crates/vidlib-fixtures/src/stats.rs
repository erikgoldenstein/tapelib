//! Summary statistics of an inventory, for `docs/evidence-report.md` (PLAN.md 0D): size,
//! duplicates, file types, modification-time spread, errors.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::inventory::{self, Kind, Record};

#[derive(Debug, Default, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct CountBytes {
    pub count: u64,
    pub bytes: u64,
}

impl CountBytes {
    fn add(&mut self, bytes: u64) {
        self.count += 1;
        self.bytes += bytes;
    }
}

#[derive(Debug, Serialize)]
pub struct Stats {
    pub root: Option<String>,
    pub consistent_snapshot: Option<bool>,
    pub files: CountBytes,
    pub symlinks: u64,
    pub other: u64,
    pub errors: u64,
    /// Distinct contents among regular files.
    pub unique_contents: CountBytes,
    /// Contents that occur under more than one path (hardlinks to one inode count once).
    pub duplicate_groups: u64,
    /// Bytes that would not be stored again if duplicates were imported once.
    pub redundant: CountBytes,
    /// Paths that are extra hardlinks of an inode already counted.
    pub hardlinks: CountBytes,
    pub by_extension: BTreeMap<String, CountBytes>,
    /// By year of the file modification time (UTC). Many files sharing one mtime point at
    /// copies that rewrote timestamps (PLAN.md 3.2).
    pub by_mtime_year: BTreeMap<i64, CountBytes>,
    /// Largest groups of files sharing one exact mtime (second resolution).
    pub top_shared_mtimes: Vec<(i128, u64)>,
    pub error_samples: Vec<(String, String)>,
}

fn extension(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && ext.len() <= 8 => {
            ext.to_ascii_lowercase()
        }
        _ => "(none)".to_owned(),
    }
}

/// Year (UTC, proleptic Gregorian) of a Unix time in seconds.
fn year_of(secs: i64) -> i64 {
    // Civil-from-days (Howard Hinnant), enough for a histogram.
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    yoe + era * 400 + i64::from(month <= 2)
}

#[must_use]
pub fn compute(records: &HashMap<Vec<u8>, Record>) -> Stats {
    let mut s = Stats {
        root: None,
        consistent_snapshot: None,
        files: CountBytes::default(),
        symlinks: 0,
        other: 0,
        errors: 0,
        unique_contents: CountBytes::default(),
        duplicate_groups: 0,
        redundant: CountBytes::default(),
        hardlinks: CountBytes::default(),
        by_extension: BTreeMap::new(),
        by_mtime_year: BTreeMap::new(),
        top_shared_mtimes: Vec::new(),
        error_samples: Vec::new(),
    };
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut by_hash: HashMap<&str, (u64, u64)> = HashMap::new(); // hash -> (paths, size)
    let mut by_mtime: HashMap<i128, u64> = HashMap::new();

    let mut sorted: Vec<_> = records.values().collect();
    sorted.sort_by_key(|r| r.path_bytes());
    for r in sorted {
        match r.kind {
            Kind::File => {}
            Kind::Symlink => {
                s.symlinks += 1;
                continue;
            }
            Kind::Other => {
                s.other += 1;
                continue;
            }
            Kind::Error => {
                s.errors += 1;
                if s.error_samples.len() < 50 {
                    s.error_samples
                        .push((r.display_path(), r.error.clone().unwrap_or_default()));
                }
                continue;
            }
        }
        s.files.add(r.size);
        s.by_extension
            .entry(extension(&r.display_path()))
            .or_default()
            .add(r.size);
        let secs = i64::try_from(r.mtime_ns.div_euclid(1_000_000_000)).unwrap_or(0);
        s.by_mtime_year
            .entry(year_of(secs))
            .or_default()
            .add(r.size);
        *by_mtime
            .entry(r.mtime_ns.div_euclid(1_000_000_000))
            .or_default() += 1;

        if r.nlink > 1 && !seen_inodes.insert((r.dev, r.ino)) {
            s.hardlinks.add(r.size);
            continue;
        }
        if let Some(h) = r.blake3.as_deref() {
            let e = by_hash.entry(h).or_insert((0, r.size));
            e.0 += 1;
        }
    }
    for (paths, size) in by_hash.values() {
        s.unique_contents.add(*size);
        if *paths > 1 {
            s.duplicate_groups += 1;
            for _ in 1..*paths {
                s.redundant.add(*size);
            }
        }
    }
    let mut shared: Vec<_> = by_mtime.into_iter().filter(|(_, n)| *n > 1).collect();
    shared.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    shared.truncate(20);
    s.top_shared_mtimes = shared;
    s
}

pub fn run(out_dir: &Path) -> Result<Stats> {
    let records = inventory::load(&out_dir.join(inventory::JSONL), false)?;
    let mut s = compute(&records);
    if let Some(last) = inventory::read_meta(out_dir)?.last() {
        s.root = Some(last.root.clone());
        s.consistent_snapshot = Some(last.consistent_snapshot);
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(path: &str, hash: &str, size: u64, ino: u64, nlink: u64) -> Record {
        Record {
            v: 1,
            path: Some(path.to_owned()),
            path_b64: None,
            kind: Kind::File,
            size,
            mtime_ns: 1_700_000_000_000_000_000,
            dev: 1,
            ino,
            nlink,
            blake3: Some(hash.to_owned()),
            symlink_target: None,
            error: None,
        }
    }

    #[test]
    fn duplicates_and_hardlinks_are_separated() {
        let mut m = HashMap::new();
        for r in [
            rec("a/C0001.MP4", "h1", 100, 1, 1),
            rec("b/copy.mp4", "h1", 100, 2, 1),
            rec("c/link.mp4", "h1", 100, 2, 2),
            rec("c/link2.mp4", "h1", 100, 2, 2),
            rec("d/x.wav", "h2", 7, 3, 1),
        ] {
            m.insert(r.path_bytes(), r);
        }
        let s = compute(&m);
        assert_eq!(
            s.files,
            CountBytes {
                count: 5,
                bytes: 407
            }
        );
        assert_eq!(
            s.hardlinks,
            CountBytes {
                count: 1,
                bytes: 100
            }
        );
        assert_eq!(
            s.unique_contents,
            CountBytes {
                count: 2,
                bytes: 107
            }
        );
        assert_eq!(s.duplicate_groups, 1);
        assert_eq!(
            s.redundant,
            CountBytes {
                count: 2,
                bytes: 200
            }
        );
        assert_eq!(s.by_extension["mp4"].count, 4);
        assert_eq!(s.by_mtime_year[&2023].count, 5);
    }

    #[test]
    fn years() {
        assert_eq!(year_of(0), 1970);
        assert_eq!(year_of(951_782_400), 2000); // 2000-02-29
        assert_eq!(year_of(1_798_675_200), 2026); // 2026-12-31
        assert_eq!(year_of(-1), 1969);
    }

    #[test]
    fn extensions() {
        assert_eq!(extension("DCIM/100MSDCF/DSC0001.JPG"), "jpg");
        assert_eq!(extension("a/.hidden"), "(none)");
        assert_eq!(extension("a/README"), "(none)");
    }
}
