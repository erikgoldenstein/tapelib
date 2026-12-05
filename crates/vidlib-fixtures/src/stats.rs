//! Summary statistics of one or more inventories, for `docs/evidence-report.md` (PLAN.md 0D)
//! and the J0 design (`docs/inventory.md`): size, duplicates, file types, time spread, and the
//! custody signals — copies that disagree, recycled names, zero-filled files, case-only path
//! collisions, and how many sources hold each content.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::Serialize;

use crate::inventory::{self, Kind, Record};

/// Samples kept per finding; the full lists come from the JSONL.
const SAMPLES: usize = 20;
/// A file counts as mostly zero when at least half its bytes are in all-zero blocks.
const MOSTLY_ZERO_MIN_SIZE: u64 = 1 << 20;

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

/// One inventory in the set.
#[derive(Debug, Serialize)]
pub struct Source {
    pub dir: String,
    pub root: Option<String>,
    pub consistent_snapshot: Option<bool>,
    /// The inventory files still hash to what the run recorded (`None`: older inventory).
    pub sealed_intact: Option<bool>,
    pub files: CountBytes,
    /// Contents found in no other source of the set: what this source alone holds.
    pub only_here: CountBytes,
}

#[derive(Debug, Serialize)]
pub struct Stats {
    pub sources: Vec<Source>,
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
    /// Distinct contents by the number of sources holding them ("1", "2", "3+"). With one
    /// source everything is "1"; with all drives listed, "1" is what exists only once.
    pub copies_by_sources: BTreeMap<String, CountBytes>,
    /// Same file name and size, different content: a corrupted or partial copy of one file,
    /// or (rarely, for media) a recycled name with equal size. Each group needs a look.
    pub diverging_copies: Vec<Diverging>,
    pub diverging_groups: u64,
    /// File names held by more than one content (camera counters restarting, generic names).
    pub recycled_names: u64,
    pub recycled_name_samples: Vec<(String, u64)>,
    pub zero_length: CountBytes,
    /// Files ≥ 1 MiB with at least half their bytes in all-zero blocks.
    pub mostly_zero: CountBytes,
    pub mostly_zero_samples: Vec<String>,
    /// Paths that differ only in letter case: they collapse into one on a case-insensitive
    /// target (SMB to macOS/Windows, exFAT, APFS default).
    pub case_collisions: u64,
    pub case_collision_samples: Vec<Vec<String>>,
    pub by_extension: BTreeMap<String, CountBytes>,
    /// By year of the file modification time (UTC). Many files sharing one mtime point at
    /// copies that rewrote timestamps (PLAN.md 3.2).
    pub by_mtime_year: BTreeMap<i64, CountBytes>,
    /// Largest groups of files sharing one exact mtime (second resolution).
    pub top_shared_mtimes: Vec<(i128, u64)>,
    /// Files whose birth time is after their mtime: copied here with the mtime preserved.
    pub copied_preserving_mtime: CountBytes,
    pub error_samples: Vec<(String, String)>,
}

#[derive(Debug, Serialize)]
pub struct Diverging {
    pub name: String,
    pub size: u64,
    /// `source-index:path` per distinct content (first path of each).
    pub variants: Vec<String>,
}

fn extension(path: &str) -> String {
    let name = basename(path);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && ext.len() <= 8 => {
            ext.to_ascii_lowercase()
        }
        _ => "(none)".to_owned(),
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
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

/// Statistics over a set of inventories (one per source), each a map path → record.
#[must_use]
#[allow(clippy::too_many_lines)] // one pass, one accumulator per finding
pub fn compute(inventories: &[&HashMap<Vec<u8>, Record>]) -> Stats {
    let mut s = Stats {
        sources: Vec::new(),
        files: CountBytes::default(),
        symlinks: 0,
        other: 0,
        errors: 0,
        unique_contents: CountBytes::default(),
        duplicate_groups: 0,
        redundant: CountBytes::default(),
        hardlinks: CountBytes::default(),
        copies_by_sources: BTreeMap::new(),
        diverging_copies: Vec::new(),
        diverging_groups: 0,
        recycled_names: 0,
        recycled_name_samples: Vec::new(),
        zero_length: CountBytes::default(),
        mostly_zero: CountBytes::default(),
        mostly_zero_samples: Vec::new(),
        case_collisions: 0,
        case_collision_samples: Vec::new(),
        by_extension: BTreeMap::new(),
        by_mtime_year: BTreeMap::new(),
        top_shared_mtimes: Vec::new(),
        copied_preserving_mtime: CountBytes::default(),
        error_samples: Vec::new(),
    };
    // hash → (paths, size, sources holding it)
    let mut by_hash: HashMap<&str, (u64, u64, BTreeSet<usize>)> = HashMap::new();
    let mut by_mtime: HashMap<i128, u64> = HashMap::new();
    // (name, size) → hash → first "src:path"
    let mut name_size: HashMap<(&str, u64), BTreeMap<&str, String>> = HashMap::new();
    let mut names: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut per_source_files = vec![CountBytes::default(); inventories.len()];

    for (si, records) in inventories.iter().enumerate() {
        let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
        let mut folded: HashMap<String, Vec<String>> = HashMap::new();
        let mut sorted: Vec<_> = records.values().collect();
        sorted.sort_by_key(|r| r.path_bytes());
        for r in sorted {
            let path = r.display_path();
            folded
                .entry(path.to_lowercase())
                .or_default()
                .push(path.clone());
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
                            .push((path, r.error.clone().unwrap_or_default()));
                    }
                    continue;
                }
            }
            s.files.add(r.size);
            per_source_files[si].add(r.size);
            s.by_extension
                .entry(extension(&path))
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
            if r.btime_ns.is_some_and(|b| b > r.mtime_ns + 1_000_000_000) {
                s.copied_preserving_mtime.add(r.size);
            }
            if r.size == 0 {
                s.zero_length.add(0);
            } else if r.size >= MOSTLY_ZERO_MIN_SIZE
                && r.zero_bytes.is_some_and(|z| z * 2 >= r.size)
            {
                s.mostly_zero.add(r.size);
                if s.mostly_zero_samples.len() < SAMPLES {
                    s.mostly_zero_samples.push(format!("{si}:{path}"));
                }
            }

            if r.nlink > 1 && !seen_inodes.insert((r.dev, r.ino)) {
                s.hardlinks.add(r.size);
                continue;
            }
            if let Some(h) = r.blake3.as_deref() {
                let e = by_hash.entry(h).or_insert((0, r.size, BTreeSet::new()));
                e.0 += 1;
                e.2.insert(si);
                let name = basename(r.path.as_deref().unwrap_or(""));
                if !name.is_empty() {
                    name_size
                        .entry((name, r.size))
                        .or_default()
                        .entry(h)
                        .or_insert_with(|| format!("{si}:{path}"));
                    names.entry(name).or_default().insert(h);
                }
            }
        }
        let mut collisions: Vec<Vec<String>> =
            folded.into_values().filter(|v| v.len() > 1).collect();
        collisions.sort();
        s.case_collisions += collisions.len() as u64;
        for c in collisions {
            if s.case_collision_samples.len() < SAMPLES {
                s.case_collision_samples.push(c);
            }
        }
    }

    let mut only_here = vec![CountBytes::default(); inventories.len()];
    for (paths, size, srcs) in by_hash.values() {
        s.unique_contents.add(*size);
        if *paths > 1 {
            s.duplicate_groups += 1;
            for _ in 1..*paths {
                s.redundant.add(*size);
            }
        }
        let key = match srcs.len() {
            1 => "1",
            2 => "2",
            _ => "3+",
        };
        s.copies_by_sources
            .entry(key.to_owned())
            .or_default()
            .add(*size);
        if let [only] = srcs.iter().copied().collect::<Vec<_>>()[..] {
            only_here[only].add(*size);
        }
    }

    let mut diverging: Vec<Diverging> = name_size
        .into_iter()
        .filter(|(_, v)| v.len() > 1)
        .map(|((name, size), v)| Diverging {
            name: name.to_owned(),
            size,
            variants: v.into_values().collect(),
        })
        .collect();
    diverging.sort_by(|a, b| b.size.cmp(&a.size).then(a.name.cmp(&b.name)));
    s.diverging_groups = diverging.len() as u64;
    diverging.truncate(SAMPLES);
    s.diverging_copies = diverging;

    let mut recycled: Vec<(String, u64)> = names
        .into_iter()
        .filter(|(_, h)| h.len() > 1)
        .map(|(n, h)| (n.to_owned(), h.len() as u64))
        .collect();
    recycled.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    s.recycled_names = recycled.len() as u64;
    recycled.truncate(SAMPLES);
    s.recycled_name_samples = recycled;

    let mut shared: Vec<_> = by_mtime.into_iter().filter(|(_, n)| *n > 1).collect();
    shared.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    shared.truncate(20);
    s.top_shared_mtimes = shared;

    s.sources = per_source_files
        .into_iter()
        .zip(only_here)
        .map(|(files, only_here)| Source {
            dir: String::new(),
            root: None,
            consistent_snapshot: None,
            sealed_intact: None,
            files,
            only_here,
        })
        .collect();
    s
}

/// Statistics of the inventories in `dirs`. Refuses an inventory whose files no longer hash
/// to what its run recorded: a changed reference is not a reference.
pub fn run(dirs: &[PathBuf]) -> Result<Stats> {
    let mut sets = Vec::new();
    let mut infos = Vec::new();
    for dir in dirs {
        let last = inventory::read_meta(dir)?.pop();
        let sealed = match last.as_ref().and_then(|m| m.jsonl_blake3.clone()) {
            Some(want) => {
                let ok = inventory::hash_file_hex(&dir.join(inventory::JSONL))? == want;
                if !ok {
                    bail!(
                        "{}: {} changed since the inventory run recorded its hash; re-run the \
                         inventory (it resumes) or restore the file",
                        dir.display(),
                        inventory::JSONL
                    );
                }
                Some(true)
            }
            None => None,
        };
        sets.push(inventory::load(&dir.join(inventory::JSONL), false)?);
        infos.push((dir, last, sealed));
    }
    let refs: Vec<_> = sets.iter().collect();
    let mut s = compute(&refs);
    for (src, (dir, last, sealed)) in s.sources.iter_mut().zip(infos) {
        src.dir = dir.display().to_string();
        src.root = last.as_ref().map(|m| m.root.clone());
        src.consistent_snapshot = last.as_ref().map(|m| m.consistent_snapshot);
        src.sealed_intact = sealed;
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
            btime_ns: None,
            zero_bytes: Some(0),
        }
    }

    fn set(recs: Vec<Record>) -> HashMap<Vec<u8>, Record> {
        recs.into_iter().map(|r| (r.path_bytes(), r)).collect()
    }

    #[test]
    fn duplicates_and_hardlinks_are_separated() {
        let m = set(vec![
            rec("a/C0001.MP4", "h1", 100, 1, 1),
            rec("b/copy.mp4", "h1", 100, 2, 1),
            rec("c/link.mp4", "h1", 100, 2, 2),
            rec("c/link2.mp4", "h1", 100, 2, 2),
            rec("d/x.wav", "h2", 7, 3, 1),
        ]);
        let s = compute(&[&m]);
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
    fn custody_signals() {
        let mut zero = rec("x/BROKEN.MP4", "hz", 4 << 20, 9, 1);
        zero.zero_bytes = Some(3 << 20);
        let nas = set(vec![
            rec("2019/C0001.MP4", "a", 500, 1, 1),
            rec("2020/C0001.MP4", "b", 600, 2, 1), // recycled name
            rec("2019/A.WAV", "w", 10, 3, 1),
            rec("2019/a.wav", "w2", 11, 4, 1), // case collision
            rec("empty.txt", "e", 0, 5, 1),
            zero,
        ]);
        let drive = set(vec![
            rec("old/C0001.MP4", "a", 500, 1, 1),  // second copy of "a"
            rec("old/C0001b.MP4", "c", 700, 2, 1), // only on the drive
            rec("x/A.WAV", "w-bad", 10, 3, 1),     // diverges from the NAS A.WAV
        ]);
        let s = compute(&[&nas, &drive]);
        assert_eq!(s.copies_by_sources["2"].count, 1);
        assert_eq!(s.sources[1].only_here.bytes, 700 + 10);
        assert_eq!(s.diverging_groups, 1);
        assert_eq!(s.diverging_copies[0].name, "A.WAV");
        assert_eq!(s.recycled_names, 2); // C0001.MP4 and A.WAV
        assert_eq!(s.case_collisions, 1);
        assert_eq!(s.zero_length.count, 1);
        assert_eq!(s.mostly_zero.count, 1);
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
