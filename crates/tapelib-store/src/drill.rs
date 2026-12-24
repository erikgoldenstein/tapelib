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
    let mut r = DrillReport {
        source: tree.display().to_string(),
        uncached: true,
        ..DrillReport::default()
    };
    let mut seen_ok = BTreeSet::new();
    for (i, (hex, path)) in parse_b3sum(list).into_iter().enumerate() {
        if sample > 1 && i % sample != 0 {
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
            Ok(_) => r.failed.push(format!("{path}: restored bytes differ")),
            Err(e) => r.failed.push(format!("{path}: {e}")),
        }
    }
    Ok(r)
}

/// Verifies a copy of the archive tree in place (a replica's received dataset, an offline
/// disk): every `sample`-th entry of `list` re-hashed with an uncached read, deduplicating
/// identical hard-linked inodes so each inode is read once.
pub fn verify_tree(tree: &Path, list: &str, sample: usize) -> DrillReport {
    let mut r = DrillReport {
        source: tree.display().to_string(),
        uncached: true,
        ..DrillReport::default()
    };
    let mut seen_ok = BTreeSet::new();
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
            Ok(_) => r.failed.push(format!("{path}: bytes differ")),
            Err(e) => r.failed.push(format!("{path}: {e}")),
        }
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
/// Hard-linked duplicate inodes are hashed once. Every batch invokes `on_batch(ok, failed, uncached)`.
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

    let mut path_to_cid: BTreeMap<String, ContentId> = BTreeMap::new();
    for line in ids_text.lines() {
        let Some((id_s, rel)) = line.split_once("  ") else {
            continue;
        };
        let rel = rel.replace("\\n", "\n").replace("\\\\", "\\");
        if let Ok(cid) = id_s.parse::<ContentId>() {
            path_to_cid.insert(rel, cid);
        }
    }

    let mut entries = parse_b3sum(list);
    // Newest ingests first so recently replicated cards reach SafeToFormat immediately instead
    // of waiting behind terabytes of older footage.
    entries.sort_by(|a, b| {
        ingest_sort_key(&b.1)
            .cmp(ingest_sort_key(&a.1))
            .then_with(|| a.1.cmp(&b.1))
    });

    let mut r = DrillReport {
        source: tree.display().to_string(),
        uncached: true,
        ..DrillReport::default()
    };
    let mut seen_ok = BTreeSet::new();
    let mut inode_cache: BTreeMap<(u64, u64), std::result::Result<(ContentId, bool), String>> =
        BTreeMap::new();

    let mut batch_ok: Vec<ContentId> = Vec::new();
    let mut batch_failed: Vec<ContentId> = Vec::new();
    let mut batch_uncached = true;
    let mut batch_count = 0usize;

    for (i, (hex, path)) in entries.into_iter().enumerate() {
        if sample > 1 && i % sample != offset {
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
                batch_uncached &= guaranteed;
                if seen_ok.insert(cid) {
                    r.ok.push(cid);
                    batch_ok.push(cid);
                }
            }
            Ok(_) => {
                r.failed.push(format!("{path}: bytes differ"));
                if let Some(&cid) = path_to_cid.get(&path)
                    && !batch_failed.contains(&cid)
                {
                    batch_failed.push(cid);
                }
            }
            Err(e) => {
                r.failed.push(format!("{path}: {e}"));
                if let Some(&cid) = path_to_cid.get(&path)
                    && !batch_failed.contains(&cid)
                {
                    batch_failed.push(cid);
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
