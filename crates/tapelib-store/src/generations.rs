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
//! ├── journal/                       # convenience mirror of CURRENT generation's journal
//! └── fixity/                        # convenience mirror of CURRENT generation's hash lists
//! ```
//!
//! When a restored backup target is promoted to a writable primary archive (`Archive::open` or
//! `ArchiveWriter::promote`), `CURRENT` is verified and retired to `generations/PROMOTED_FROM`,
//! establishing `<root>/journal/` as the single authoritative writable history.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tapelib_io::durable::{create_dir_all_durable, fsync_dir, write_durable};

pub const CURRENT_FILE: &str = "CURRENT";
pub const PROMOTED_FILE: &str = "PROMOTED_FROM";
pub const GENERATIONS_DIR: &str = "generations";
pub const MANIFEST_FILE: &str = "generation.json";
const JOURNAL_GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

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
    /// Contents explicitly declared permanently lost (`content.lost`) and excluded from this
    /// generation's expected payloads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub declared_lost: Vec<tapelib_core::id::ContentId>,
}

/// A resolved committed generation loaded from `<tree>/CURRENT -> generations/<id>/`.
#[derive(Debug, Clone)]
pub struct CommittedGeneration {
    pub manifest: GenerationManifest,
    pub dir: PathBuf,
}

#[derive(Deserialize)]
struct MinimalJournalLine {
    seq: u64,
    prev: String,
}

/// Strictly walks a journal directory (no live-writer trailing-line tolerance) and returns
/// `(entry_count, head_hash)`.
pub fn verify_journal_dir_strict(jdir: &Path) -> io::Result<(u64, String)> {
    let mut files = Vec::new();
    match fs::read_dir(jdir) {
        Ok(rd) => {
            for y in rd {
                let y = y?.path();
                let name = y.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !(y.is_dir() && name.len() == 4 && name.bytes().all(|b| b.is_ascii_digit())) {
                    continue;
                }
                for f in fs::read_dir(&y)? {
                    let f = f?.path();
                    if f.extension().is_some_and(|e| e == "jsonl") {
                        files.push(f);
                    }
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok((0, JOURNAL_GENESIS.to_owned()));
        }
        Err(e) => return Err(e),
    }
    files.sort();

    let mut expected_seq = 1u64;
    let mut expected_prev = JOURNAL_GENESIS.to_owned();
    let mut entries = 0u64;
    for path in &files {
        let raw = fs::read(path)?;
        let mut cursor = 0usize;
        let mut line_no = 0usize;
        while cursor < raw.len() {
            line_no += 1;
            let Some(rel_end) = raw[cursor..].iter().position(|&b| b == b'\n') else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} line {line_no}: truncated trailing line without newline",
                        path.display()
                    ),
                ));
            };
            let line_bytes = &raw[cursor..cursor + rel_end];
            let parsed: MinimalJournalLine = serde_json::from_slice(line_bytes).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} line {line_no}: invalid JSON: {e}", path.display()),
                )
            })?;
            if parsed.seq != expected_seq || parsed.prev != expected_prev {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} line {line_no}: chain break (expected seq {expected_seq}, got {})",
                        path.display(),
                        parsed.seq
                    ),
                ));
            }
            expected_prev = blake3::hash(line_bytes).to_hex().to_string();
            expected_seq += 1;
            entries += 1;
            cursor += rel_end + 1;
        }
    }
    Ok((entries, expected_prev))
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

    /// Verifies that the committed generation's `journal/` is intact and matches the exact
    /// `journal_entries` count and `journal_head_hash` declared in `generation.json`.
    pub fn verify_journal(&self) -> io::Result<()> {
        let (entries, head) = verify_journal_dir_strict(&self.journal_dir())?;
        if entries != self.manifest.journal_entries || head != self.manifest.journal_head_hash {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "generation {} journal mismatch: expected {} entries (head {}), found {entries} entries (head {head})",
                    self.manifest.id,
                    self.manifest.journal_entries,
                    self.manifest.journal_head_hash
                ),
            ));
        }
        Ok(())
    }

    /// Verifies that `hashlist.b3` and `hashlist.ids` inside this generation directory match the
    /// BLAKE3 digests recorded in `generation.json`, that the committed journal matches
    /// `generation.json`, and that required signature files exist when `manifest.signed` is true.
    /// Returns `(b3_bytes, ids_bytes)`.
    pub fn load_and_verify_lists(&self) -> io::Result<(Vec<u8>, Vec<u8>)> {
        self.verify_journal()?;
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

/// Parses a generation ID (`"000001"`) into its monotonic sequence number (`1`).
#[must_use]
pub fn parse_gen_seq(id: &str) -> Option<u64> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok()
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

/// Promotes a generation-based restored replica root into a writable primary archive under
/// exclusive archive ownership:
/// 1. Validates the committed generation's journal strictly.
/// 2. Syncs `generations/<CURRENT>/journal/` into `<root>/journal/` if the root mirror is missing
///    or behind the committed generation (never clobbering a newer live root journal).
/// 3. Retires `<root>/CURRENT` to `<root>/generations/PROMOTED_FROM`, preserving the recovery
///    generation for audit while making `<root>/journal/` the single authoritative history.
pub fn promote_replica_to_primary(root: &Path) -> io::Result<Option<String>> {
    let Some(cg) = resolve_current(root)? else {
        return Ok(None);
    };
    cg.verify_journal()?;
    let root_jdir = root.join("journal");
    let root_ok = verify_journal_dir_strict(&root_jdir).ok();
    let root_entries = root_ok.as_ref().map_or(0, |(n, _)| *n);
    if root_ok.is_none() || root_entries < cg.manifest.journal_entries {
        if root_jdir.is_dir() && root_ok.is_none() {
            // Broken/partial mirror in root/journal: clear before copying the verified committed
            // generation's journal so the promoted primary starts from the committed chain.
            let _ = fs::remove_dir_all(&root_jdir);
        }
        let src_jdir = cg.journal_dir();
        if src_jdir.is_dir() {
            for y in fs::read_dir(&src_jdir)? {
                let y = y?.path();
                let Some(yname) = y.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !(y.is_dir() && yname.len() == 4 && yname.bytes().all(|b| b.is_ascii_digit())) {
                    continue;
                }
                let dst_y = root_jdir.join(yname);
                create_dir_all_durable(&dst_y)?;
                for f in fs::read_dir(&y)? {
                    let f = f?.path();
                    if f.extension().is_some_and(|e| e == "jsonl")
                        && let Some(fname) = f.file_name().and_then(|n| n.to_str())
                    {
                        let bytes = fs::read(&f)?;
                        write_durable(&dst_y, fname, &bytes)?;
                    }
                }
            }
        }
    }
    let root_fixity = root.join("fixity");
    if !root_fixity.join("hashlist.b3").is_file() || !root_fixity.join("hashlist.ids").is_file() {
        create_dir_all_durable(&root_fixity)?;
        for name in [
            "hashlist.b3",
            "hashlist.ids",
            "hashlist.b3.minisig",
            "hashlist.ids.minisig",
            "hashlist.pub",
        ] {
            let src = cg.dir.join(name);
            if src.is_file() {
                let bytes = fs::read(&src)?;
                write_durable(&root_fixity, name, &bytes)?;
            }
        }
    }
    let gens_dir = root.join(GENERATIONS_DIR);
    create_dir_all_durable(&gens_dir)?;
    let cur_path = root.join(CURRENT_FILE);
    let promoted_path = gens_dir.join(PROMOTED_FILE);
    fs::rename(&cur_path, &promoted_path)?;
    fsync_dir(&gens_dir)?;
    fsync_dir(root)?;
    Ok(Some(cg.manifest.id))
}

/// Formats a monotonic generation sequence number as a fixed-width sortable directory name.
#[must_use]
pub fn format_gen_id(seq: u64) -> String {
    format!("{seq:06}")
}
