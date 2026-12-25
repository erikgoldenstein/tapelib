//! Immutable replication generations and atomic `CURRENT` pointer (ADR 0017, I2, I3, I9).
//!
//! Layout on a replicated target:
//! ```text
//! <dst>/
//! ├── CURRENT                        # atomic single-line generation ID ("000001\n")
//! ├── generations/
//! │   └── 000001/
//! │       ├── generation.json        # authoritative metadata + inventory digests
//! │       ├── journal/               # verified journal prefix for this generation
//! │       ├── hashlist.b3            # exact b3sum list (paths relative to <dst>)
//! │       ├── hashlist.ids           # exact ContentId list
//! │       ├── hashlist.b3.minisig    # present iff signed
//! │       ├── hashlist.ids.minisig   # present iff signed
//! │       └── hashlist.pub           # present iff signed
//! ├── originals/                     # shared immutable per-ingest payloads (ADR 0012)
//! ├── staging/                       # private candidate area (never read by verifiers)
//! ├── journal/                       # convenience mirror of CURRENT generation's journal
//! └── fixity/                        # convenience mirror of CURRENT generation's hash lists
//! ```

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const CURRENT_FILE: &str = "CURRENT";
pub const GENERATIONS_DIR: &str = "generations";
pub const MANIFEST_FILE: &str = "generation.json";

/// Immutable descriptor written inside `<dst>/generations/<id>/generation.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationManifest {
    pub schema: u32,
    pub id: String,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev: Option<String>,
    pub created_at: String,
    pub journal_entries: u64,
    pub journal_head_hash: String,
    /// Active sealed ingest relative directories (`ingests/<leaf>`, `imports/<leaf>`) belonging
    /// to this committed generation.
    pub ingests: Vec<String>,
    pub signed: bool,
    /// BLAKE3 hex of `hashlist.b3` in this generation directory.
    pub hashlist_b3_blake3: String,
    /// BLAKE3 hex of `hashlist.ids` in this generation directory.
    pub hashlist_ids_blake3: String,
}

/// A resolved committed generation loaded from `<tree>/CURRENT -> generations/<id>/`.
#[derive(Debug, Clone)]
pub struct CommittedGeneration {
    pub manifest: GenerationManifest,
    pub dir: PathBuf,
}

impl CommittedGeneration {
    #[must_use]
    pub fn journal_dir(&self) -> PathBuf {
        self.dir.join("journal")
    }

    #[must_use]
    pub fn b3_path(&self) -> PathBuf {
        self.dir.join("hashlist.b3")
    }

    #[must_use]
    pub fn ids_path(&self) -> PathBuf {
        self.dir.join("hashlist.ids")
    }

    #[must_use]
    pub fn b3_sig_path(&self) -> PathBuf {
        self.dir.join("hashlist.b3.minisig")
    }

    #[must_use]
    pub fn ids_sig_path(&self) -> PathBuf {
        self.dir.join("hashlist.ids.minisig")
    }

    #[must_use]
    pub fn pub_key_path(&self) -> PathBuf {
        self.dir.join("hashlist.pub")
    }

    #[must_use]
    pub fn ingest_set(&self) -> BTreeSet<String> {
        self.manifest.ingests.iter().cloned().collect()
    }

    /// Verifies that `hashlist.b3` and `hashlist.ids` inside this generation directory match the
    /// BLAKE3 digests recorded in `generation.json`, and that required signature files exist when
    /// `manifest.signed` is true. Returns `(b3_bytes, ids_bytes)`.
    pub fn load_and_verify_lists(&self) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let b3 = fs::read(self.b3_path())?;
        let ids = fs::read(self.ids_path())?;
        let got_b3 = blake3::hash(&b3).to_hex().to_string();
        if got_b3 != self.manifest.hashlist_b3_blake3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "generation {}: hashlist.b3 digest mismatch (expected {}, got {got_b3})",
                    self.manifest.id, self.manifest.hashlist_b3_blake3
                ),
            ));
        }
        let got_ids = blake3::hash(&ids).to_hex().to_string();
        if got_ids != self.manifest.hashlist_ids_blake3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "generation {}: hashlist.ids digest mismatch (expected {}, got {got_ids})",
                    self.manifest.id, self.manifest.hashlist_ids_blake3
                ),
            ));
        }
        if self.manifest.signed && (!self.b3_sig_path().is_file() || !self.ids_sig_path().is_file())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "generation {} is marked signed but .minisig files are missing",
                    self.manifest.id
                ),
            ));
        }
        Ok((b3, ids))
    }
}

fn validate_gen_id(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id == "."
        || id == ".."
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid generation id {id:?}"),
        ));
    }
    Ok(())
}

/// Resolves `<tree>/CURRENT` into a validated [`CommittedGeneration`].
///
/// Returns `Ok(None)` when `<tree>/CURRENT` does not exist (e.g. a primary archive or ZFS
/// snapshot replica that does not use file-copy generations). Returns `Err` if `CURRENT` exists
/// but points to a missing, invalid, or malformed generation.
pub fn resolve_current(tree: &Path) -> io::Result<Option<CommittedGeneration>> {
    let cur_path = tree.join(CURRENT_FILE);
    let raw = match fs::read_to_string(&cur_path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let id = raw.trim();
    validate_gen_id(id)?;
    let dir = tree.join(GENERATIONS_DIR).join(id);
    let manifest_raw = fs::read(dir.join(MANIFEST_FILE)).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "committed generation {id} missing {}: {e}",
                dir.join(MANIFEST_FILE).display()
            ),
        )
    })?;
    let manifest: GenerationManifest = serde_json::from_slice(&manifest_raw).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid generation.json for {id}: {e}"),
        )
    })?;
    if manifest.schema != 1 || manifest.id != id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "generation.json mismatch for {id} (schema {}, id {:?})",
                manifest.schema, manifest.id
            ),
        ));
    }
    Ok(Some(CommittedGeneration { manifest, dir }))
}

/// Formats a monotonic generation sequence number as a fixed-width sortable directory name.
#[must_use]
pub fn format_gen_id(seq: u64) -> String {
    format!("{seq:06}")
}
