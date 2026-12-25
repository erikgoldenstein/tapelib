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

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Strictly parses a `b3sum` list into `(hex, raw_path_bytes)`. Every non-empty line MUST have
/// a valid 64-hex digest, two spaces, and a non-empty path; any malformed line returns `Err`.
pub fn parse_b3sum_strict(list: &str) -> std::io::Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    for (idx, line) in list.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let (esc, rest) = line.strip_prefix('\\').map_or((false, line), |r| (true, r));
        let Some((hex, path)) = rest.split_once("  ") else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("malformed hashlist.b3 line {}: missing separator", idx + 1),
            ));
        };
        if !is_hex64(hex) || path.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "malformed hashlist.b3 line {}: invalid digest or path",
                    idx + 1
                ),
            ));
        }
        let path_bytes = if esc {
            unescape_bytes(path)
        } else {
            path.as_bytes().to_vec()
        };
        out.push((hex.to_ascii_lowercase(), path_bytes));
    }
    Ok(out)
}

/// Strictly parses `fixity/hashlist.ids` into `(ContentId, raw_path_bytes)`.
pub fn parse_ids_strict(ids: &str) -> std::io::Result<Vec<(ContentId, Vec<u8>)>> {
    let mut out = Vec::new();
    for (idx, line) in ids.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let Some((cid_s, path)) = line.split_once("  ") else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("malformed hashlist.ids line {}: missing separator", idx + 1),
            ));
        };
        let cid: ContentId = cid_s.parse().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "malformed hashlist.ids line {}: invalid content ID",
                    idx + 1
                ),
            )
        })?;
        if path.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("malformed hashlist.ids line {}: empty path", idx + 1),
            ));
        }
        out.push((cid, unescape_bytes(path)));
    }
    Ok(out)
}

/// Validates that `hashlist.b3` and `hashlist.ids` are both well-formed and have an exact
/// 1-to-1 path and digest correspondence before any verification or reporting begins.
/// Every path MUST appear at most once in each list and be consumed exactly once.
pub fn validate_inventory(list: &str, ids: &str) -> std::io::Result<usize> {
    let b3 = parse_b3sum_strict(list)?;
    let id_rows = parse_ids_strict(ids)?;
    if b3.len() != id_rows.len() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "inconsistent verification inventory: hashlist.b3 has {} entries, hashlist.ids has {}",
                b3.len(),
                id_rows.len()
            ),
        ));
    }
    let mut id_map: BTreeMap<Vec<u8>, ContentId> = BTreeMap::new();
    for (cid, path) in id_rows {
        if id_map.insert(path, cid).is_some() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "inconsistent verification inventory: duplicate path in hashlist.ids",
            ));
        }
    }
    let mut seen_b3: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (hex, path) in &b3 {
        if !seen_b3.insert(path.clone()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "inconsistent verification inventory: duplicate path {} in hashlist.b3",
                    String::from_utf8_lossy(path)
                ),
            ));
        }
        let Some(cid) = id_map.remove(path) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "inconsistent verification inventory: path {} missing from hashlist.ids",
                    String::from_utf8_lossy(path)
                ),
            ));
        };
        if blake3::Hash::from_bytes(cid.blake3).to_hex().as_str() != hex {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "inconsistent verification inventory: digest mismatch for {}",
                    String::from_utf8_lossy(path)
                ),
            ));
        }
    }
    if !id_map.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "inconsistent verification inventory: {} unmatched path(s) remain in hashlist.ids",
                id_map.len()
            ),
        ));
    }
    Ok(b3.len())
}

/// Resolved authoritative verification inventory for an archive tree (ADR 0017, I2, I9).
///
/// When `<tree>/CURRENT` exists, resolves directly to `<tree>/generations/<id>/`, validates the
/// committed journal and `generation.json` digests once, and carries the pinned handle through
/// inventory validation. Otherwise falls back to `<tree>/fixity/`.
#[derive(Debug, Clone)]
pub struct ResolvedInventory {
    pub generation: Option<String>,
    pub committed: Option<crate::generations::CommittedGeneration>,
    pub b3_path: PathBuf,
    pub ids_path: PathBuf,
    pub b3_sig_path: PathBuf,
    pub ids_sig_path: PathBuf,
    pub b3_bytes: Vec<u8>,
    pub ids_bytes: Vec<u8>,
    /// Declared active ingests when loaded from a committed generation.
    pub expected_ingests: Option<BTreeSet<String>>,
}

/// Resolves and pre-validates the verification inventory of `tree`, honoring `<tree>/CURRENT`
/// when present and falling back to `<tree>/fixity/` on primary or ZFS-replicated trees.
pub fn resolve_inventory(tree: &Path) -> std::io::Result<ResolvedInventory> {
    if let Some(cg) = crate::generations::resolve_current(tree)? {
        let (b3_bytes, ids_bytes) = cg.load_and_verify_lists()?;
        let expected = cg.ingest_set();
        return Ok(ResolvedInventory {
            generation: Some(cg.manifest.id.clone()),
            b3_path: cg.b3_path(),
            ids_path: cg.ids_path(),
            b3_sig_path: cg.b3_sig_path(),
            ids_sig_path: cg.ids_sig_path(),
            b3_bytes,
            ids_bytes,
            expected_ingests: Some(expected),
            committed: Some(cg),
        });
    }
    let fixity = tree.join("fixity");
    let b3_path = fixity.join("hashlist.b3");
    let ids_path = fixity.join("hashlist.ids");
    let b3_bytes = fs::read(&b3_path)?;
    let ids_bytes = fs::read(&ids_path)?;
    Ok(ResolvedInventory {
        generation: None,
        committed: None,
        b3_path,
        ids_path,
        b3_sig_path: fixity.join("hashlist.b3.minisig"),
        ids_sig_path: fixity.join("hashlist.ids.minisig"),
        b3_bytes,
        ids_bytes,
        expected_ingests: None,
    })
}

/// Resolves just `hashlist.b3` for standalone restore drills (no `hashlist.ids` required when
/// drilling without reporting to a server), honoring `<tree>/CURRENT` first.
pub fn resolve_b3_list(tree: &Path) -> std::io::Result<(Option<String>, String)> {
    if let Some(cg) = crate::generations::resolve_current(tree)? {
        let (b3_bytes, _) = cg.load_and_verify_lists()?;
        let list = String::from_utf8(b3_bytes).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("hashlist.b3 utf8: {e}"),
            )
        })?;
        return Ok((Some(cg.manifest.id), list));
    }
    let list = fs::read_to_string(tree.join("fixity/hashlist.b3"))?;
    Ok((None, list))
}

fn scan_sealed_dirs(tree: &Path) -> Vec<(String, PathBuf)> {
    let mut v = Vec::new();
    for group in ["ingests", "imports"] {
        let base = tree.join("originals").join(group);
        let Ok(rd) = fs::read_dir(&base) else {
            continue;
        };
        for entry in rd.flatten() {
            let dir = entry.path();
            if !dir.is_dir() || !dir.join("SEALED").is_file() {
                continue;
            }
            let Some(leaf) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if leaf.starts_with('.') {
                continue;
            }
            v.push((format!("{group}/{leaf}"), dir));
        }
    }
    v
}

/// Discovers every `ContentId` stored locally (`stored == Here`) in `SEALED` ingest directories
/// under `tree/originals/{ingests,imports}` (or strictly the ingests declared in `committed` when
/// resolved from `CURRENT`, refusing if unpromoted extra `SEALED` ingests exist on disk).
fn sealed_tree_holders_with(
    tree: &Path,
    committed: Option<&crate::generations::CommittedGeneration>,
) -> std::io::Result<BTreeMap<ContentId, Vec<Vec<Vec<u8>>>>> {
    let mut out: BTreeMap<ContentId, Vec<Vec<Vec<u8>>>> = BTreeMap::new();
    let dirs_to_check: Vec<(String, PathBuf)> = if let Some(cg) = committed {
        let declared = cg.ingest_set();
        let mut v = Vec::with_capacity(cg.manifest.ingests.len());
        for rel in &cg.manifest.ingests {
            let dir = tree.join("originals").join(rel);
            if !dir.is_dir() || !dir.join("SEALED").is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "committed generation {} references missing sealed ingest {rel}",
                        cg.manifest.id
                    ),
                ));
            }
            v.push((rel.clone(), dir));
        }
        let extra: Vec<String> = scan_sealed_dirs(tree)
            .into_iter()
            .map(|(rel, _)| rel)
            .filter(|rel| !declared.contains(rel))
            .collect();
        if !extra.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "archive has {} SEALED ingest(s) outside CURRENT generation {} ({}); promote or reconcile first",
                    extra.len(),
                    cg.manifest.id,
                    extra.join(", ")
                ),
            ));
        }
        v
    } else {
        scan_sealed_dirs(tree)
    };

    for (rel_dir, dir) in dirs_to_check {
        let Some((group, leaf_str)) = rel_dir.split_once('/') else {
            continue;
        };
        let Some(id) = leaf_str
            .split_once('_')
            .and_then(|(_, i)| i.parse::<tapelib_core::id::IngestId>().ok())
        else {
            continue;
        };
        let manifest_path = dir.join("manifest.jsonl");
        let raw = fs::read(&manifest_path)?;
        let manifest = crate::seal::parse_manifest_jsonl(id, &raw).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("malformed {}: {e}", manifest_path.display()),
            )
        })?;
        let lost_set: BTreeSet<ContentId> = committed
            .map(|cg| cg.manifest.declared_lost.iter().copied().collect())
            .unwrap_or_default();
        let mut per_ingest: BTreeMap<ContentId, Vec<Vec<u8>>> = BTreeMap::new();
        for mf in manifest.files {
            if mf.stored == Some(tapelib_core::ingest::Stored::Here)
                && let Some(cid) = mf.content
                && !lost_set.contains(&cid)
            {
                let mut rel =
                    Vec::with_capacity(10 + group.len() + 1 + leaf_str.len() + 7 + mf.path.len());
                rel.extend_from_slice(b"originals/");
                rel.extend_from_slice(group.as_bytes());
                rel.push(b'/');
                rel.extend_from_slice(leaf_str.as_bytes());
                rel.extend_from_slice(b"/files/");
                rel.extend_from_slice(&mf.path);
                per_ingest.entry(cid).or_default().push(rel);
            }
        }
        for (cid, paths) in per_ingest {
            out.entry(cid).or_default().push(paths);
        }
    }
    Ok(out)
}

fn sealed_tree_holders(tree: &Path) -> std::io::Result<BTreeMap<ContentId, Vec<Vec<Vec<u8>>>>> {
    let committed = crate::generations::resolve_current(tree)?;
    sealed_tree_holders_with(tree, committed.as_ref())
}

/// Validates an already-resolved [`ResolvedInventory`] against `tree` without resolving
/// `<tree>/CURRENT` a second time.
pub fn validate_resolved_inventory(
    tree: &Path,
    inv: &ResolvedInventory,
    list: &str,
    ids: &str,
) -> std::io::Result<usize> {
    let count = validate_inventory(list, ids)?;
    let holders = sealed_tree_holders_with(tree, inv.committed.as_ref())?;
    if holders.is_empty() {
        return Ok(count);
    }
    let mut listed_by_cid: BTreeMap<ContentId, BTreeSet<Vec<u8>>> = BTreeMap::new();
    for (cid, path) in parse_ids_strict(ids)? {
        listed_by_cid.entry(cid).or_default().insert(path);
    }
    for (cid, ingest_groups) in &holders {
        let covered = listed_by_cid.get(cid).is_some_and(|listed_paths| {
            ingest_groups
                .iter()
                .any(|paths| paths.iter().all(|p| listed_paths.contains(p)))
        });
        if !covered {
            let missing_hint = listed_by_cid
                .get(cid)
                .and_then(|listed_paths| {
                    ingest_groups
                        .iter()
                        .flat_map(|paths| paths.iter())
                        .find(|p| !listed_paths.contains(*p))
                        .map(|p| format!(" (missing sibling {})", String::from_utf8_lossy(p)))
                })
                .unwrap_or_default();
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "incomplete verification inventory: sealed content {cid} on disk is not fully covered in hashlist.ids{missing_hint}"
                ),
            ));
        }
    }
    Ok(count)
}

/// Validates `hashlist.b3` and `hashlist.ids` 1-to-1 AND verifies that the inventory covers
/// every content held in `SEALED` ingests on `tree` — requiring at least one sealed holder
/// ingest per content to have ALL of its `Stored::Here` sibling paths present in the lists
/// (preventing an empty, truncated, or sibling-omitting pair from reporting zero failures).
pub fn validate_inventory_for_tree(tree: &Path, list: &str, ids: &str) -> std::io::Result<usize> {
    let count = validate_inventory(list, ids)?;
    let holders = sealed_tree_holders(tree)?;
    if holders.is_empty() {
        return Ok(count);
    }
    let mut listed_by_cid: BTreeMap<ContentId, BTreeSet<Vec<u8>>> = BTreeMap::new();
    for (cid, path) in parse_ids_strict(ids)? {
        listed_by_cid.entry(cid).or_default().insert(path);
    }
    for (cid, ingest_groups) in &holders {
        let covered = listed_by_cid.get(cid).is_some_and(|listed_paths| {
            ingest_groups
                .iter()
                .any(|paths| paths.iter().all(|p| listed_paths.contains(p)))
        });
        if !covered {
            let missing_hint = listed_by_cid
                .get(cid)
                .and_then(|listed_paths| {
                    ingest_groups
                        .iter()
                        .flat_map(|paths| paths.iter())
                        .find(|p| !listed_paths.contains(*p))
                        .map(|p| format!(" (missing sibling {})", String::from_utf8_lossy(p)))
                })
                .unwrap_or_default();
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "incomplete verification inventory: sealed content {cid} on disk is not fully covered in hashlist.ids{missing_hint}"
                ),
            ));
        }
    }
    Ok(count)
}

/// Validates a standalone `hashlist.b3` (no duplicates, valid lines) and checks that it covers
/// every content stored in `SEALED` ingests under `tree/originals`, requiring all sibling paths
/// of at least one sealed holder ingest per content.
pub fn check_b3_covers_tree(tree: &Path, list: &str) -> std::io::Result<usize> {
    let b3 = parse_b3sum_strict(list)?;
    let mut seen_paths = BTreeSet::new();
    let mut listed_by_hex: BTreeMap<String, BTreeSet<Vec<u8>>> = BTreeMap::new();
    for (hex, path) in &b3 {
        if !seen_paths.insert(path.clone()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "inconsistent hashlist.b3: duplicate path {}",
                    String::from_utf8_lossy(path)
                ),
            ));
        }
        listed_by_hex
            .entry(hex.clone())
            .or_default()
            .insert(path.clone());
    }
    let holders = sealed_tree_holders(tree)?;
    for (cid, ingest_groups) in &holders {
        let hex = blake3::Hash::from_bytes(cid.blake3).to_hex().to_string();
        let covered = listed_by_hex.get(&hex).is_some_and(|listed_paths| {
            ingest_groups
                .iter()
                .any(|paths| paths.iter().all(|p| listed_paths.contains(p)))
        });
        if !covered {
            let missing_hint = listed_by_hex
                .get(&hex)
                .and_then(|listed_paths| {
                    ingest_groups
                        .iter()
                        .flat_map(|paths| paths.iter())
                        .find(|p| !listed_paths.contains(*p))
                        .map(|p| format!(" (missing sibling {})", String::from_utf8_lossy(p)))
                })
                .unwrap_or_default();
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "incomplete hashlist.b3: sealed content {cid} on disk is not fully covered in hashlist.b3{missing_hint}"
                ),
            ));
        }
    }
    Ok(b3.len())
}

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
    /// Exact raw path bytes for each failed entry (lossless for non-UTF-8 and colon filenames).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_paths: Vec<Vec<u8>>,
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
    let entries = parse_b3sum_strict(list)?;
    let mut r = DrillReport {
        source: tree.display().to_string(),
        uncached: true,
        ..DrillReport::default()
    };
    let mut seen_ok = BTreeSet::new();
    let mut failed_hexes = BTreeSet::new();
    for (hex, path_bytes) in entries {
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
                r.failed_paths.push(path_bytes);
            }
            Err(e) => {
                failed_hexes.insert(hex);
                r.failed.push(format!("{disp}: {e}"));
                r.failed_paths.push(path_bytes);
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
    let entries = match parse_b3sum_strict(list) {
        Ok(e) => e,
        Err(e) => {
            r.failed.push(e.to_string());
            return r;
        }
    };
    let mut seen_ok = BTreeSet::new();
    let mut failed_hexes = BTreeSet::new();
    let mut inode_cache: BTreeMap<(u64, u64), std::result::Result<(ContentId, bool), String>> =
        BTreeMap::new();
    for (hex, path_bytes) in entries {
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
                r.failed_paths.push(path_bytes);
            }
            Err(e) => {
                failed_hexes.insert(hex);
                r.failed.push(format!("{disp}: {e}"));
                r.failed_paths.push(path_bytes);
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
                r.failed_paths.push(path_bytes);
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
                r.failed_paths.push(path_bytes);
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

/// Content IDs of the failed paths of a report. Matches exact raw path bytes when available
/// (`DrillReport::failed_paths`), preventing collisions between distinct non-UTF-8 or colon paths.
#[must_use]
pub fn failed_ids(ids: &str, r: &DrillReport) -> Vec<ContentId> {
    if !r.failed_paths.is_empty() {
        let failed_set: BTreeSet<&[u8]> = r.failed_paths.iter().map(Vec::as_slice).collect();
        let mut seen = BTreeSet::new();
        return parse_ids_bytes(ids)
            .into_iter()
            .filter(|(_, p)| failed_set.contains(p.as_slice()))
            .filter_map(|(c, _)| seen.insert(c).then_some(c))
            .collect();
    }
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
