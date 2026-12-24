//! Restore drills (J6): restore contents from any copy of an archive tree (the archive itself,
//! a replica, an offline disk) into scratch space and check them against the exported hash
//! list. Needs no lock and writes nothing into the source tree.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tapelib_core::id::ContentId;
use tapelib_io::hash_uncached;

/// One line of a `b3sum` list: (hex, path), b3sum escaping undone.
pub fn parse_b3sum(list: &str) -> Vec<(String, String)> {
    list.lines()
        .filter_map(|l| {
            let (esc, l) = l.strip_prefix('\\').map_or((false, l), |r| (true, r));
            let (hex, path) = l.split_once("  ")?;
            let path = if esc { unescape(path) } else { path.to_owned() };
            Some((hex.to_owned(), path))
        })
        .collect()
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

/// Like [`restore_drill`], selecting entries at `i % sample == sample_offset % sample` so
/// sampled restore drills rotate across slices. Failure on any duplicate path dominates success
/// for that content across the entire run.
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
    for (i, (hex, path)) in parse_b3sum(list).into_iter().enumerate() {
        if sample > 1 && i % sample != offset {
            continue;
        }
        let src = tree.join(&path);
        let dst: PathBuf = scratch.join(&path);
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
                r.failed.push(format!("{path}: restored bytes differ"));
            }
            Err(e) => {
                failed_hexes.insert(hex);
                r.failed.push(format!("{path}: {e}"));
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
/// disk): every `sample`-th entry of `list` re-hashed with an uncached read, deduplicating
/// identical hard-linked inodes so each inode is read once. Failure on any duplicate path
/// dominates success for that content.
pub fn verify_tree(tree: &Path, list: &str, sample: usize) -> DrillReport {
    let mut r = DrillReport {
        source: tree.display().to_string(),
        uncached: true,
        ..DrillReport::default()
    };
    let mut seen_ok = BTreeSet::new();
    let mut failed_hexes = BTreeSet::new();
    let mut inode_cache: BTreeMap<(u64, u64), std::result::Result<(ContentId, bool), String>> =
        BTreeMap::new();
    for (i, (hex, path)) in parse_b3sum(list).into_iter().enumerate() {
        if sample > 1 && i % sample != 0 {
            continue;
        }
        let full = tree.join(&path);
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
                r.failed.push(format!("{path}: bytes differ"));
            }
            Err(e) => {
                failed_hexes.insert(hex);
                r.failed.push(format!("{path}: {e}"));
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
fn ingest_sort_key(path: &str) -> &str {
    let mut parts = path.split('/');
    let _orig = parts.next();
    let _group = parts.next();
    parts.next().unwrap_or(path)
}

/// Verifies a copy of the archive tree in place, **newest ingests first**, reporting in
/// incremental batches of `batch_size` files and rotating `--sample` via `sample_offset`.
///
/// Hard-linked duplicate inodes are hashed once. Outcomes are aggregated per [`ContentId`] across
/// all selected paths in the run: failure always dominates success regardless of batch boundaries
/// or traversal order, and a content ID is published in `ok` only after every expected path for
/// that content in the run has passed. Every batch invokes `on_batch(ok, failed, uncached)`.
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

    let path_to_cid: BTreeMap<String, ContentId> = parse_ids(ids_text)
        .into_iter()
        .map(|(cid, rel)| (rel, cid))
        .collect();

    let mut entries = parse_b3sum(list);
    // Newest ingests first so recently replicated cards reach SafeToFormat immediately instead
    // of waiting behind terabytes of older footage.
    entries.sort_by(|a, b| {
        ingest_sort_key(&b.1)
            .cmp(ingest_sort_key(&a.1))
            .then_with(|| a.1.cmp(&b.1))
    });

    let selected: Vec<(String, String)> = entries
        .into_iter()
        .enumerate()
        .filter(|(i, _)| sample <= 1 || i % sample == offset)
        .map(|(_, e)| e)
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

    for (hex, path) in selected {
        let expected_cid = path_to_cid.get(&path).copied();
        if let Some(rem) = remaining_by_hex.get_mut(&hex) {
            *rem = rem.saturating_sub(1);
        }
        if let Some(cid) = expected_cid
            && let Some(rem) = remaining_by_cid.get_mut(&cid)
        {
            *rem = rem.saturating_sub(1);
        }

        let full = tree.join(&path);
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
                r.failed.push(format!("{path}: bytes differ"));
                failed_hexes.insert(hex);
                if let Some(cid) = expected_cid {
                    failed_cids.insert(cid);
                    if reported_failed.insert(cid) {
                        batch_failed.push(cid);
                    }
                }
            }
            Err(e) => {
                r.failed.push(format!("{path}: {e}"));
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

fn unescape(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    let mut it = p.chars();
    while let Some(ch) = it.next() {
        if ch == '\\' {
            match it.next() {
                Some('n') => out.push('\n'),
                Some(o) => out.push(o),
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// `fixity/hashlist.ids`: `<content-id>  <path>` per line, the same order as the b3sum list.
/// Lets a verifier name failed contents exactly (the b3sum list has no sizes).
#[must_use]
pub fn parse_ids(ids: &str) -> Vec<(ContentId, String)> {
    ids.lines()
        .filter_map(|l| {
            let (c, p) = l.split_once("  ")?;
            Some((c.parse().ok()?, unescape(p)))
        })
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
