//! Restore drills (J6): restore contents from any copy of an archive tree (the archive itself,
//! a replica, an offline disk) into scratch space and check them against the exported hash
//! list. Needs no lock and writes nothing into the source tree.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use vidlib_core::id::ContentId;
use vidlib_io::hash_uncached;

/// One line of a `b3sum` list: (hex, path), b3sum escaping undone.
pub fn parse_b3sum(list: &str) -> Vec<(String, String)> {
    list.lines()
        .filter_map(|l| {
            let (esc, l) = l.strip_prefix('\\').map_or((false, l), |r| (true, r));
            let (hex, path) = l.split_once("  ")?;
            let path = if esc {
                path.replace("\\n", "\n").replace("\\\\", "\\")
            } else {
                path.to_owned()
            };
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
        ..DrillReport::default()
    };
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
                r.ok.push(u.digests.id);
            }
            Ok(_) => r.failed.push(format!("{path}: restored bytes differ")),
            Err(e) => r.failed.push(format!("{path}: {e}")),
        }
    }
    Ok(r)
}
