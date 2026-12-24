//! Restore drills (J6): restore contents from any copy of an archive tree (the archive itself,
//! a replica, an offline disk) into scratch space and check them against the exported hash
//! list. Needs no lock and writes nothing into the source tree.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tapelib_core::id::ContentId;
use tapelib_io::hash_uncached;

/// One line of a `b3sum` list: `(hex, raw_path_bytes)`, losslessly reversing `\\`, `\n`, `\r`,
/// and `\xHH` escapes on leading-`\` lines so arbitrary non-UTF-8 Unix filenames round-trip.
#[must_use]
pub fn parse_b3sum_bytes(list: &str) -> Vec<(String, Vec<u8>)> {
    list.lines()
        .filter_map(|l| {
            let (esc, l) = l.strip_prefix('\\').map_or((false, l), |r| (true, r));
            let (hex, path) = l.split_once("  ")?;
            let path = if esc {
                unescape_bytes(path)
            } else {
                path.as_bytes().to_vec()
            };
            Some((hex.to_owned(), path))
        })
        .collect()
}

/// One line of a `b3sum` list: (hex, path), b3sum escaping undone (lossy for non-UTF-8).
#[must_use]
pub fn parse_b3sum(list: &str) -> Vec<(String, String)> {
    parse_b3sum_bytes(list)
        .into_iter()
        .map(|(h, p)| (h, String::from_utf8_lossy(&p).into_owned()))
        .collect()
}

/// Deterministic sample bucket keyed by the content's BLAKE3 hex prefix so every sibling path
/// of the same `ContentId` ALWAYS lands in the same sample slice, and buckets stay invariant
/// when new ingests are added.
fn content_bucket(hex: &str, sample: usize) -> usize {
    if sample <= 1 {
        return 0;
    }
    let prefix = &hex[..hex.len().min(8)];
    let v = u32::from_str_radix(prefix, 16).unwrap_or(0);
    (v as usize) % sample
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrillReport {
    pub source: String,
    pub restored: usize,
    pub bytes: u64,
    /// Paths whose restored bytes differ from the list, or that could not be restored.
    pub failed: Vec<String>,
    /// Content IDs of every file restored and verified.
    pub ok: Vec<ContentId>,
    /// True iff every restored/verified file was hashed with a guaranteed uncached read.
    #[serde(default)]
    pub uncached: bool,
}

/// Restores every `sample`-th entry (1 = all) of `list` from `tree` into `scratch` and checks
/// each restored file, read from the scratch medium, against its BLAKE3.
pub fn restore_drill(
    tree: &Path,
    list: &str,
    scratch: &Path,
    sample: usize,
) -> std::io::Result<DrillReport> {
    restore_drill_offset(tree, list, scratch, sample, 0)
}

/// Like [`restore_drill`], selecting contents whose stable content bucket matches
/// `sample_offset % sample` so sampled restore drills rotate across slices without splitting
/// duplicate sibling paths across different runs. Failure on any duplicate path dominates success.
pub fn restore_drill_offset(
    tree: &Path,
    list: &str,
    scratch: &Path,
    sample: usize,
    sample_offset: usize,
) -> std::io::Result<DrillReport> {
    let sample = sample.max(1);
    let offset = sample_offset % sample;
    let mut r = DrillReport {
        source: tree.display().to_string(),
        uncached: true,
        ..DrillReport::default()
    };
    let mut seen_ok = BTreeSet::new();
    let mut failed_hexes = BTreeSet::new();
    for (hex, path_bytes) in parse_b3sum_bytes(list) {
        if sample > 1 && content_bucket(&hex, sample) != offset {
            continue;
        }
        let rel_os = OsStr::from_bytes(&path_bytes);
        let disp = String::from_utf8_lossy(&path_bytes);
        let src = tree.join(rel_os);
        let dst: PathBuf = scratch.join(rel_os);
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p)?;
        }
        let copied = fs::copy(&src, &dst).and_then(|_| fs::File::open(&dst)?.sync_all());
        let check = copied.and_then(|()| hash_uncached(&dst));
        match check {
            Ok(u)
                if blake3::Hash::from_bytes(u.digests.id.blake3)
                    .to_hex()
                    .as_str()
                    == hex =>
            {
                r.restored += 1;
                r.bytes += u.digests.id.size;
                r.uncached &= u.is_guaranteed();
                if seen_ok.insert(u.digests.id) {
                    r.ok.push(u.digests.id);
                }
            }
            Ok(_) => {
                failed_hexes.insert(hex);
                r.failed.push(format!("{disp}: restored bytes differ"));
            }
            Err(e) => {
                failed_hexes.insert(hex);
                r.failed.push(format!("{disp}: {e}"));
            }
        }
    }
    if !failed_hexes.is_empty() {
        r.ok.retain(|cid| {
            !failed_hexes.contains(blake3::Hash::from_bytes(cid.blake3).to_hex().as_str())
        });
    }
    Ok(r)
}

/// Verifies a copy of the archive tree in place (a replica's received dataset, an offline
/// disk): every content in bucket `0` of `sample` (1 = all) re-hashed with an uncached read,
/// deduplicating identical hard-linked inodes so each inode is read once. Failure on any
/// duplicate path dominates success for that content.
pub fn verify_tree(tree: &Path, list: &str, sample: usize) -> DrillReport {
    let sample = sample.max(1);
    let mut r = DrillReport {
        source: tree.display().to_string(),
        uncached: true,
        ..DrillReport::default()
    };
    let mut seen_ok = BTreeSet::new();
    let mut failed_hexes = BTreeSet::new();
    let mut inode_cache: BTreeMap<(u64, u64), std::result::Result<(ContentId, bool), String>> =
        BTreeMap::new();
    for (hex, path_bytes) in parse_b3sum_bytes(list) {
        if sample > 1 && content_bucket(&hex, sample) != 0 {
            continue;
        }
        let disp = String::from_utf8_lossy(&path_bytes);
        let full = tree.join(OsStr::from_bytes(&path_bytes));
        let key = fs::metadata(&full).ok().map(|m| (m.dev(), m.ino()));
        let check = if let Some(k) = key
            && let Some(cached) = inode_cache.get(&k)
        {
            cached.clone()
        } else {
            let computed = match hash_uncached(&full) {
                Ok(u) => {
                    r.bytes += u.digests.id.size;
                    Ok((u.digests.id, u.is_guaranteed()))
                }
                Err(e) => Err(e.to_string()),
            };
            if let Some(k) = key {
                inode_cache.insert(k, computed.clone());
            }
            computed
        };
        match check {
            Ok((cid, guaranteed))
                if blake3::Hash::from_bytes(cid.blake3).to_hex().as_str() == hex =>
            {
                r.restored += 1;
                r.uncached &= guaranteed;
                if seen_ok.insert(cid) {
                    r.ok.push(cid);
                }
            }
            Ok(_) => {
                failed_hexes.insert(hex);
                r.failed.push(format!("{disp}: bytes differ"));
            }
            Err(e) => {
                failed_hexes.insert(hex);
                r.failed.push(format!("{disp}: {e}"));
            }
        }
    }
    if !failed_hexes.is_empty() {
        r.ok.retain(|cid| {
            !failed_hexes.contains(blake3::Hash::from_bytes(cid.blake3).to_hex().as_str())
        });
    }
    r
}

/// Extracts the ingest sort key (`YYYYMMDD-HHMMSS_<ulid>`) from a relative archive path like
/// `originals/ingests/20261224-120000_01.../files/...` so newer ingests sort first.
fn ingest_sort_key(path: &[u8]) -> &[u8] {
    let mut parts = path.split(|&b| b == b'/');
    let _orig = parts.next();
    let _group = parts.next();
    parts.next().unwrap_or(path)
}

/// Verifies a copy of the archive tree in place, **newest ingests first**, reporting in
/// incremental batches of `batch_size` files and rotating `--sample` via `sample_offset`.
///
/// Sampling uses stable per-content bucketing so every duplicate sibling path of a `ContentId`
/// is verified together in the same slice (never allowing a later slice to renew a failed content
/// while a sibling remains missing/corrupt). Hard-linked duplicate inodes are hashed once.
/// Outcomes are aggregated per [`ContentId`] across all selected paths in the run: failure always
/// dominates success regardless of batch boundaries or traversal order, and a content ID is
/// published in `ok` only after every expected path for that content has passed.
#[allow(clippy::too_many_lines)]
pub fn verify_tree_batched<E>(
    tree: &Path,
    list: &str,
    ids_text: &str,
    sample: usize,
    sample_offset: usize,
    batch_size: usize,
    mut on_batch: impl FnMut(&[ContentId], &[ContentId], bool) -> Result<(), E>,
) -> Result<DrillReport, E> {
    let sample = sample.max(1);
    let offset = sample_offset % sample;
    let batch_size = batch_size.max(1);

    let path_to_cid: BTreeMap<Vec<u8>, ContentId> = parse_ids_bytes(ids_text)
        .into_iter()
        .map(|(cid, rel)| (rel, cid))
        .collect();

    let mut entries = parse_b3sum_bytes(list);
    // Newest ingests first so recently replicated cards reach SafeToFormat immediately instead
    // of waiting behind terabytes of older footage.
    entries.sort_by(|a, b| {
        ingest_sort_key(&b.1)
            .cmp(ingest_sort_key(&a.1))
            .then_with(|| a.1.cmp(&b.1))
    });

    let selected: Vec<(String, Vec<u8>)> = entries
        .into_iter()
        .filter(|(hex, _)| sample <= 1 || content_bucket(hex, sample) == offset)
        .collect();

    // Count how many selected paths belong to each content ID (and hex digest fallback) so
    // `ok` is never emitted until every expected path for that content has passed.
    let mut remaining_by_cid: BTreeMap<ContentId, usize> = BTreeMap::new();
    let mut remaining_by_hex: BTreeMap<String, usize> = BTreeMap::new();
    for (hex, path) in &selected {
        *remaining_by_hex.entry(hex.clone()).or_insert(0) += 1;
        if let Some(&cid) = path_to_cid.get(path) {
            *remaining_by_cid.entry(cid).or_insert(0) += 1;
        }
    }

    let mut r = DrillReport {
        source: tree.display().to_string(),
        uncached: true,
        ..DrillReport::default()
    };
    let mut seen_ok = BTreeSet::new();
    let mut failed_cids = BTreeSet::new();
    let mut failed_hexes = BTreeSet::new();
    let mut reported_failed = BTreeSet::new();
    let mut cid_uncached: BTreeMap<ContentId, bool> = BTreeMap::new();
    let mut inode_cache: BTreeMap<(u64, u64), std::result::Result<(ContentId, bool), String>> =
        BTreeMap::new();

    let mut batch_ok: Vec<ContentId> = Vec::new();
    let mut batch_failed: Vec<ContentId> = Vec::new();
    let mut batch_uncached = true;
    let mut batch_count = 0usize;

    for (hex, path_bytes) in selected {
        let expected_cid = path_to_cid.get(&path_bytes).copied();
        if let Some(rem) = remaining_by_hex.get_mut(&hex) {
            *rem = rem.saturating_sub(1);
        }
        if let Some(cid) = expected_cid
            && let Some(rem) = remaining_by_cid.get_mut(&cid)
        {
            *rem = rem.saturating_sub(1);
        }

        let disp = String::from_utf8_lossy(&path_bytes);
        let full = tree.join(OsStr::from_bytes(&path_bytes));
        let key = fs::metadata(&full).ok().map(|m| (m.dev(), m.ino()));
        let check = if let Some(k) = key
            && let Some(cached) = inode_cache.get(&k)
        {
            cached.clone()
        } else {
            let computed = match hash_uncached(&full) {
                Ok(u) => {
                    r.bytes += u.digests.id.size;
                    Ok((u.digests.id, u.is_guaranteed()))
                }
                Err(e) => Err(e.to_string()),
            };
            if let Some(k) = key {
                inode_cache.insert(k, computed.clone());
            }
            computed
        };
        match check {
            Ok((cid, guaranteed))
                if blake3::Hash::from_bytes(cid.blake3).to_hex().as_str() == hex =>
            {
                r.restored += 1;
                r.uncached &= guaranteed;
                let entry_uncached = cid_uncached.entry(cid).or_insert(true);
                *entry_uncached &= guaranteed;
                let cid_done = remaining_by_cid.get(&cid).copied().unwrap_or(0) == 0
                    && remaining_by_hex.get(&hex).copied().unwrap_or(0) == 0;
                if cid_done
                    && !failed_cids.contains(&cid)
                    && !failed_hexes.contains(&hex)
                    && seen_ok.insert(cid)
                {
                    batch_uncached &= *entry_uncached;
                    r.ok.push(cid);
                    batch_ok.push(cid);
                }
            }
            Ok(_) => {
                r.failed.push(format!("{disp}: bytes differ"));
                failed_hexes.insert(hex);
                if let Some(cid) = expected_cid {
                    failed_cids.insert(cid);
                    if reported_failed.insert(cid) {
                        batch_failed.push(cid);
                    }
                }
            }
            Err(e) => {
                r.failed.push(format!("{disp}: {e}"));
                failed_hexes.insert(hex);
                if let Some(cid) = expected_cid {
                    failed_cids.insert(cid);
                    if reported_failed.insert(cid) {
                        batch_failed.push(cid);
                    }
                }
            }
        }
        batch_count += 1;
        if batch_count >= batch_size && (!batch_ok.is_empty() || !batch_failed.is_empty()) {
            on_batch(&batch_ok, &batch_failed, batch_uncached)?;
            batch_ok.clear();
            batch_failed.clear();
            batch_uncached = true;
            batch_count = 0;
        }
    }
    if !batch_ok.is_empty() || !batch_failed.is_empty() {
        on_batch(&batch_ok, &batch_failed, batch_uncached)?;
    }
    Ok(r)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn unescape_bytes(p: &str) -> Vec<u8> {
    let b = p.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            match b[i + 1] {
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'x' if i + 3 < b.len() => {
                    if let (Some(hi), Some(lo)) = (hex_nibble(b[i + 2]), hex_nibble(b[i + 3])) {
                        out.push((hi << 4) | lo);
                        i += 4;
                    } else {
                        out.push(b[i + 1]);
                        i += 2;
                    }
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// `fixity/hashlist.ids`: `<content-id>  <path>` per line, losslessly decoded to raw path bytes.
#[must_use]
pub fn parse_ids_bytes(ids: &str) -> Vec<(ContentId, Vec<u8>)> {
    ids.lines()
        .filter_map(|l| {
            let (c, p) = l.split_once("  ")?;
            Some((c.parse().ok()?, unescape_bytes(p)))
        })
        .collect()
}

/// `fixity/hashlist.ids`: `<content-id>  <path>` per line, the same order as the b3sum list.
/// Lets a verifier name failed contents exactly (the b3sum list has no sizes).
#[must_use]
pub fn parse_ids(ids: &str) -> Vec<(ContentId, String)> {
    parse_ids_bytes(ids)
        .into_iter()
        .map(|(c, p)| (c, String::from_utf8_lossy(&p).into_owned()))
        .collect()
}

/// Content IDs of the failed paths of a report.
#[must_use]
pub fn failed_ids(ids: &str, r: &DrillReport) -> Vec<ContentId> {
    parse_ids(ids)
        .into_iter()
        .filter(|(_, p)| {
            r.failed.iter().any(|f| {
                f.strip_prefix(p.as_str())
                    .is_some_and(|rest| rest.starts_with(':'))
            })
        })
        .map(|(c, _)| c)
        .collect()
}
