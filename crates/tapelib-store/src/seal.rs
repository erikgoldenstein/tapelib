//! The seal protocol (spec S2.2) and its recovery (S2.3).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tapelib_core::event::{self, Method, kind};
use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::ingest::{CarrierFacts, Manifest, ManifestFile, Stored, WalkAccounting};
use tapelib_core::protection::Verification;
use tapelib_io::durable::{create_dir_all_durable, fsync_dir, write_durable};
use tapelib_io::hash_uncached;
use tapelib_mhl::{Action, Creator, Entry};

use crate::{Archive, Error, Open, Result, Sealed, io_at};
use tapelib_core::wire::{Report, next_level_hint};

/// Name of an ingest's directory: UTC time of its ID, then the ID.
#[must_use]
pub fn ingest_dir_name(id: IngestId) -> String {
    let t = Timestamp::from_millisecond(i64::try_from(id.millis()).unwrap_or(0))
        .unwrap_or(Timestamp::UNIX_EPOCH);
    format!("{}_{id}", t.strftime("%Y%m%d-%H%M%S"))
}

#[derive(Serialize)]
struct ManifestLine<'a> {
    path: serde_json::Value,
    kind: &'static str,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    mtime_ns: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    xxh64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stored: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

fn path_json(p: &[u8]) -> serde_json::Value {
    match std::str::from_utf8(p) {
        Ok(s) => serde_json::Value::String(s.to_owned()),
        Err(_) => serde_json::json!({ "b64": base64::engine::general_purpose::STANDARD.encode(p) }),
    }
}

#[derive(Deserialize)]
struct ManifestLineIn {
    path: serde_json::Value,
    size: u64,
    #[serde(default)]
    mtime_ns: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    xxh64: Option<String>,
    #[serde(default)]
    stored: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

fn parse_path_json(v: &serde_json::Value) -> Result<Vec<u8>> {
    if let Some(s) = v.as_str() {
        return Ok(s.as_bytes().to_vec());
    }
    if let Some(b64) = v.get("b64").and_then(serde_json::Value::as_str) {
        return base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| Error::BadPath(format!("invalid base64 path in manifest: {e}")));
    }
    Err(Error::BadPath(
        "manifest line has invalid path field".into(),
    ))
}

pub(crate) fn parse_manifest_jsonl(id: IngestId, bytes: &[u8]) -> Result<Manifest> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| Error::BadPath(format!("manifest.jsonl is not UTF-8: {e}")))?;
    let mut files = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: ManifestLineIn = serde_json::from_str(trimmed).map_err(|e| {
            Error::BadPath(format!("manifest.jsonl line {} invalid JSON: {e}", idx + 1))
        })?;
        let path = parse_path_json(&parsed.path)?;
        crate::check_path(&path)?;
        let mtime_ns = parsed
            .mtime_ns
            .as_deref()
            .map(str::parse::<i128>)
            .transpose()
            .map_err(|e| Error::BadPath(format!("manifest line {} bad mtime_ns: {e}", idx + 1)))?;
        let content = parsed
            .content
            .as_deref()
            .map(str::parse::<ContentId>)
            .transpose()
            .map_err(|e| Error::BadPath(format!("manifest line {} bad content: {e}", idx + 1)))?;
        let xxh64 = parsed
            .xxh64
            .as_deref()
            .map(|h| u64::from_str_radix(h, 16))
            .transpose()
            .map_err(|e| Error::BadPath(format!("manifest line {} bad xxh64: {e}", idx + 1)))?;
        let stored = match parsed.stored.as_deref() {
            None => None,
            Some(s) => {
                let holder: IngestId = s.parse().map_err(|e| {
                    Error::BadPath(format!("manifest line {} bad stored id: {e}", idx + 1))
                })?;
                if holder == id {
                    Some(Stored::Here)
                } else {
                    Some(Stored::In(holder))
                }
            }
        };
        files.push(ManifestFile {
            path,
            size: parsed.size,
            mtime_ns,
            content,
            xxh64,
            stored,
            error: parsed.error,
        });
    }
    Ok(Manifest { files })
}

/// Moves an unsealed leftover directory to `originals/quarantine/` on the same dataset instead
/// of deleting it (Safety Rule 1: unknown never means deleted).
pub(crate) fn quarantine_tree(originals: &Path, src: &Path) -> io::Result<PathBuf> {
    let qdir = originals.join("quarantine");
    create_dir_all_durable(&qdir)?;
    let leaf = src
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("leftover");
    let mut dst = qdir.join(leaf);
    let mut suffix = 1u32;
    while dst.exists() {
        dst = qdir.join(format!("{leaf}-{suffix}"));
        suffix += 1;
    }
    fs::rename(src, &dst)?;
    if let Some(parent) = src.parent() {
        let _ = fsync_dir(parent);
    }
    fsync_dir(&qdir)?;
    Ok(dst)
}

/// One unknown sealed ingest verified and adopted into the journal by [`Archive::adopt_sealed`].
#[derive(Debug, Clone, Serialize)]
pub struct AdoptedIngest {
    pub ingest: IngestId,
    pub dir: String,
    pub files: usize,
    pub bytes: u64,
    pub uncached: bool,
}

/// Summary returned by [`Archive::adopt_sealed`].
#[derive(Debug, Default, Clone, Serialize)]
pub struct AdoptReport {
    pub adopted: Vec<AdoptedIngest>,
    /// Salvaged candidates skipped because their deduplicated holder was lost or unresolvable.
    #[serde(default)]
    pub skipped: Vec<(String, String)>,
}

fn manifest_jsonl(id: IngestId, m: &Manifest) -> Vec<u8> {
    let mut out = Vec::new();
    for f in &m.files {
        let line = ManifestLine {
            path: path_json(&f.path),
            kind: if f.content.is_some() {
                "file"
            } else {
                "unreadable"
            },
            size: f.size,
            mtime_ns: f.mtime_ns.map(|m| m.to_string()),
            content: f.content.map(|c| c.to_string()),
            xxh64: f.xxh64.map(|x| format!("{x:016x}")),
            stored: f.stored.map(|s| match s {
                Stored::Here => id.to_string(),
                Stored::In(o) => o.to_string(),
            }),
            error: f.error.as_deref(),
        };
        if let Ok(s) = serde_json::to_string(&line) {
            out.extend_from_slice(s.as_bytes());
            out.push(b'\n');
        }
    }
    out
}

fn mtime_of(ns: Option<i128>) -> Option<Timestamp> {
    Timestamp::from_nanosecond(ns?).ok()
}

/// Store filename semantics probed at open time (spec S1.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NameSemantics {
    pub folds_case: bool,
    pub normalizes_unicode: bool,
}

/// Probes whether `dir`'s filesystem folds ASCII/Unicode case or normalizes Unicode NFD/NFC.
///
/// Fails **closed** (assumes both case folding and Unicode normalization) whenever the probe
/// directory or probe files cannot be created, so collision protection (S1.4) never fails open.
#[must_use]
pub(crate) fn probe_name_semantics(dir: &Path) -> NameSemantics {
    let conservative = NameSemantics {
        folds_case: true,
        normalizes_unicode: true,
    };
    let probe = dir.join(format!(
        ".tapelib-name-probe-{}-{}",
        std::process::id(),
        Timestamp::now().as_nanosecond()
    ));
    if fs::create_dir(&probe).is_err() {
        return conservative;
    }
    let folds_case = match fs::write(probe.join("Aa"), b"") {
        Ok(()) => probe.join("aa").exists(),
        Err(_) => true,
    };
    let normalizes_unicode = match fs::write(probe.join("e\u{0301}"), b"") {
        Ok(()) => probe.join("\u{00e9}").exists(),
        Err(_) => true,
    };
    let _ = fs::remove_dir_all(&probe);
    NameSemantics {
        folds_case,
        normalizes_unicode,
    }
}

fn is_hard_link_unsupported(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
    ) || matches!(
        e.raw_os_error(),
        Some(
            18 /* EXDEV */ | 1 /* EPERM */ | 38 /* ENOSYS */ | 95 /* EOPNOTSUPP */
        )
    )
}

fn verify_existing_matches(dst: &Path, expected: ContentId) -> Result<()> {
    let hashed = hash_uncached(dst).map_err(io_at(dst))?;
    if hashed.digests.id == expected {
        Ok(())
    } else {
        Err(Error::Mismatch {
            expected,
            got: hashed.digests.id,
        })
    }
}

/// Places `src` at `dst`: hard link (same filesystem, no data written) or a durable copy
/// (`copy_file_range` / ZFS block clone / exFAT fallback) whenever hard links are unsupported.
///
/// If `dst` already exists, it is accepted ONLY if its uncached content hash matches `expected`
/// (closing silent loss on case-insensitive or normalizing filesystems). Returns whether bytes
/// were copied and must be re-hashed from the medium.
pub(crate) fn place(src: &Path, dst: &Path, expected: ContentId) -> Result<bool> {
    match fs::hard_link(src, dst) {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            verify_existing_matches(dst, expected)?;
            Ok(false)
        }
        Err(e) if is_hard_link_unsupported(&e) => {
            if dst.exists() {
                verify_existing_matches(dst, expected)?;
                return Ok(false);
            }
            let part = dst.with_extension("tapelib-part");
            let _ = fs::remove_file(&part);
            fs::copy(src, &part).map_err(io_at(&part))?; // uses copy_file_range on Linux
            fs::File::open(&part)
                .and_then(|f| f.sync_all())
                .map_err(io_at(&part))?;
            fs::rename(&part, dst).map_err(io_at(dst))?;
            Ok(true)
        }
        Err(e) => Err(io_at(dst)(e)),
    }
}

impl Archive {
    /// `imports` for J0 imports (source kind `import`), `ingests` for everything else.
    pub(crate) fn group_of(&self, id: IngestId) -> &'static str {
        match self.catalog.ingest(id) {
            Ok(Some(r)) if r.source_kind == "import" => "imports",
            _ => "ingests",
        }
    }

    pub(crate) fn existing_sealed_dir(&self, id: IngestId) -> Option<PathBuf> {
        let name = ingest_dir_name(id);
        let base = self.originals().join(self.group_of(id));
        [base.join(&name), base.join(format!(".sealing-{name}"))]
            .into_iter()
            .find(|candidate| candidate.join("SEALED").is_file())
    }

    /// Runs the seal protocol for a verified ingest. Out-of-order calls return `WrongState`
    /// without dropping the ingest from memory.
    #[allow(clippy::too_many_lines)]
    pub fn seal(&mut self, id: IngestId) -> Result<Sealed> {
        self.ensure_writable()?;
        match self.open.get(&id) {
            Some(Open::Verified(_)) => {}
            Some(other) => {
                return Err(Error::WrongState {
                    id,
                    state: other.name(),
                    expected: "verified",
                });
            }
            None => return Err(Error::UnknownIngest(id)),
        }
        let Open::Verified(v) = self.take(id)? else {
            unreachable!("checked above");
        };
        let r = self.seal_verified(id, &v);
        // Interrupted (not failed): keep it open; the next call or the next start finishes it.
        if r.is_err()
            && !self
                .catalog
                .ingest(id)?
                .is_some_and(|r| r.state == "failed" || r.state == "sealed")
        {
            self.open.insert(id, Open::Verified(v));
        }
        r
    }

    #[allow(clippy::too_many_lines)]
    fn seal_verified(
        &mut self,
        id: IngestId,
        v: &tapelib_core::ingest::Ingest<tapelib_core::ingest::Verified>,
    ) -> Result<Sealed> {
        let manifest = v.state().manifest.clone();
        let reduced = v.state().reduced_guarantee.clone();
        let name = ingest_dir_name(id);
        let group_dir = self.originals().join(self.group_of(id));
        let rel_dir = format!("{}/{name}", self.group_of(id));
        let final_dir = group_dir.join(&name);
        // Retry path (e.g. a previous ZFS snapshot/hold failed after `.sealing-<name>` was already
        // atomically renamed to `<name>`): validate the published `SEALED` directory and resume
        // directly from `complete_seal()` instead of building a duplicate `.sealing-<name>`.
        if final_dir.join("SEALED").is_file() {
            let val = validate_sealed_tree(&final_dir, id, &rel_dir, manifest.files.is_empty())?;
            if !manifests_match(&val.manifest, &manifest) {
                return Err(Error::BadPath(format!(
                    "{rel_dir}: pre-existing SEALED directory does not match verified manifest"
                )));
            }
            let effective_uncached = val.uncached && reduced.is_none();
            return self.complete_seal(
                id,
                &rel_dir,
                &manifest,
                &val.here,
                None,
                &val.manifest_blake3,
                &val.mhl_blake3,
                effective_uncached,
            );
        }
        // Build the sealed directory under a hidden `.sealing-<name>` sibling first, then
        // atomically rename into `originals/<group>/<name>` once `SEALED` is durable so a crash
        // midway never exposes a partial folder inside `originals/`.
        let dir = group_dir.join(format!(".sealing-{name}"));
        if dir.exists() {
            if dir.join("SEALED").exists() {
                return Err(Error::BadPath(format!(
                    "refusing to overwrite existing SEALED staging directory {}",
                    dir.display()
                )));
            }
            let moved = quarantine_tree(&self.originals(), &dir).map_err(io_at(&dir))?;
            self.recovery_notes.push(format!(
                "{id}: quarantined pre-existing unsealed staging folder to {}",
                moved.display()
            ));
        }
        let files_dir = dir.join("files");

        // 1. Place every content this ingest holds, in carrier layout.
        create_dir_all_durable(&files_dir).map_err(io_at(&files_dir))?;
        let mut first: BTreeMap<ContentId, PathBuf> = BTreeMap::new();
        let mut copied: Vec<(ContentId, PathBuf)> = Vec::new();
        let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
        for f in manifest
            .files
            .iter()
            .filter(|f| f.stored == Some(Stored::Here))
        {
            let Some(c) = f.content else { continue };
            let dst = files_dir.join(std::ffi::OsStr::from_bytes(&f.path));
            if let Some(parent) = dst.parent() {
                create_dir_all_durable(parent).map_err(io_at(parent))?;
                dirs.insert(parent.to_owned());
            }
            let src = first.get(&c).cloned().unwrap_or_else(|| self.object(c));
            if place(&src, &dst, c)? {
                copied.push((c, dst.clone()));
            }
            first.entry(c).or_insert(dst);
        }
        self.failpoints.hit("seal.placed")?;

        // A copy wrote new bytes: every copied path is verified again, from the medium (Inv. 2).
        let mut seal_uncached = v.state().reduced_guarantee.is_none();
        for (c, p) in &copied {
            let r = hash_uncached(p).map_err(io_at(p))?;
            seal_uncached &= r.is_guaranteed();
            if r.digests.id != *c {
                let f = tapelib_core::ingest::Failure {
                    reason: format!("copy into originals differs: {}", p.display()),
                    resumable: true,
                    paths: vec![],
                };
                let _ = quarantine_tree(&self.originals(), &dir);
                self.fail(id, &f)?;
                return Err(Error::Failed(f));
            }
        }

        // 2. manifest.jsonl, ascmhl/, report.*
        let mj = manifest_jsonl(id, &manifest);
        write_durable(&dir, "manifest.jsonl", &mj).map_err(io_at(&dir))?;
        let manifest_blake3 = blake3::hash(&mj).to_hex().to_string();
        let now = self.clock.now();
        let mut entries = Vec::new();
        let mut not_in_mhl = Vec::new();
        for f in manifest
            .files
            .iter()
            .filter(|f| f.stored == Some(Stored::Here))
        {
            let (Some(_), Some(x)) = (f.content, f.xxh64) else {
                continue;
            };
            let Ok(p) = std::str::from_utf8(&f.path) else {
                not_in_mhl.push(String::from_utf8_lossy(&f.path).into_owned());
                continue;
            };
            entries.push(Entry {
                path: format!("files/{p}"),
                size: f.size,
                mtime: mtime_of(f.mtime_ns),
                xxh64: x,
                action: Action::Original,
                hashdate: now,
            });
        }
        entries.push(Entry {
            path: "manifest.jsonl".into(),
            size: mj.len() as u64,
            mtime: None,
            xxh64: tapelib_io::digests_of(&mj).xxh64,
            action: Action::Original,
            hashdate: now,
        });
        // ascmhl compares the recorded modification date with the file's: set them.
        for f in manifest
            .files
            .iter()
            .filter(|f| f.stored == Some(Stored::Here))
        {
            if let Some(t) = f.mtime_ns.and_then(|n| i64::try_from(n).ok()) {
                let p = files_dir.join(std::ffi::OsStr::from_bytes(&f.path));
                let ts = rustix::fs::Timestamps {
                    last_access: rustix::fs::Timespec {
                        tv_sec: t / 1_000_000_000,
                        tv_nsec: t % 1_000_000_000,
                    },
                    last_modification: rustix::fs::Timespec {
                        tv_sec: t / 1_000_000_000,
                        tv_nsec: t % 1_000_000_000,
                    },
                };
                let _ =
                    rustix::fs::utimensat(rustix::fs::CWD, &p, &ts, rustix::fs::AtFlags::empty());
            }
        }
        for e in entries.iter_mut().filter(|e| e.path == "manifest.jsonl") {
            e.mtime = fs::metadata(dir.join("manifest.jsonl"))
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| Timestamp::try_from(t).ok());
        }
        let generation = tapelib_mhl::write_generation(
            &dir,
            &entries,
            &["SEALED", "report.json", "report.txt"],
            &Creator::default(),
            now,
        )?;

        // The level this seal reaches, with its own read-back verifications counted.
        let here: Vec<ContentId> = first.keys().copied().collect();
        let all: Vec<ContentId> = manifest.files.iter().filter_map(|f| f.content).collect();
        let mut facts = self.effective_facts(Some(&all))?;
        for c in &here {
            facts.record(&Verification {
                location: self.cfg.location.id.clone(),
                content: *c,
                at: now,
                ok: true,
            });
        }
        let level = tapelib_core::protection::carrier_level(
            &facts,
            &manifest.protection_entries(),
            self.cfg.policy,
            now,
        );
        let row = self.catalog.ingest(id)?;
        let (files, bytes, new_files, new_bytes, already) = Report::counts(&manifest);
        let mut report = Report {
            ingest: id.to_string(),
            source_kind: row
                .as_ref()
                .map(|r| r.source_kind.clone())
                .unwrap_or_default(),
            carrier: v.carrier.clone(),
            detected_at: row.map(|r| r.detected_at).unwrap_or_default(),
            sealed_at: now.to_string(),
            files,
            bytes,
            new_files,
            new_bytes,
            already_archived_files: already,
            unreadable: manifest
                .files
                .iter()
                .filter(|f| f.content.is_none())
                .map(|f| {
                    format!(
                        "{}: {}",
                        String::from_utf8_lossy(&f.path),
                        f.error.as_deref().unwrap_or("?")
                    )
                })
                .collect(),
            not_in_mhl,
            zero_length: manifest
                .files
                .iter()
                .filter(|f| f.size == 0 && f.content.is_some())
                .map(|f| String::from_utf8_lossy(&f.path).into_owned())
                .collect(),
            verification: vec![
                format!("store re-read of {} new contents (uncached)", here.len()),
                "source re-read of every readable file".into(),
                format!("MHL generation {} (xxh64)", generation.sequence),
            ],
            reduced_guarantee: reduced,
            immutability: self.immutability.name().to_owned(),
            snapshot: None,
            level,
            missing_for_next_level: next_level_hint(level, self.cfg.policy.numcopies),
        };
        if !self.immutability.effective() {
            report
                .verification
                .push("immutability: none on this store (files are read-only by mode only)".into());
        }
        let rj = serde_json::to_vec_pretty(&report).map_err(tapelib_journal::Error::Payload)?;
        write_durable(&dir, "report.json", &rj).map_err(io_at(&dir))?;
        write_durable(&dir, "report.txt", report.text().as_bytes()).map_err(io_at(&dir))?;
        for d in &dirs {
            fsync_dir(d).map_err(io_at(d))?;
        }
        fsync_dir(&dir).map_err(io_at(&dir))?;
        self.failpoints.hit("seal.before_marker")?;

        // 3. SEALED last, then atomically publish `.sealing-<name>` -> `<name>`.
        let marker = format!(
            "{id}\nmanifest blake3 {manifest_blake3}\nmhl blake3 {}\n",
            generation.blake3
        );
        write_durable(&dir, "SEALED", marker.as_bytes()).map_err(io_at(&dir))?;
        if final_dir.exists() {
            if final_dir.join("SEALED").exists() {
                return Err(Error::BadPath(format!(
                    "refusing to overwrite existing SEALED ingest directory {}",
                    final_dir.display()
                )));
            }
            let moved =
                quarantine_tree(&self.originals(), &final_dir).map_err(io_at(&final_dir))?;
            self.recovery_notes.push(format!(
                "{id}: quarantined pre-existing unsealed folder to {}",
                moved.display()
            ));
        }
        fs::rename(&dir, &final_dir).map_err(io_at(&final_dir))?;
        fsync_dir(&group_dir).map_err(io_at(&group_dir))?;
        self.complete_seal(
            id,
            &rel_dir,
            &manifest,
            &here,
            Some(report),
            &manifest_blake3,
            &generation.blake3,
            seal_uncached,
        )
    }

    /// Shared protection and publication step for both normal sealing and adoption (S2.2):
    /// enforces read-only permissions, applies immutability protection (e.g. ZFS held snapshot),
    /// journals `seal` + `verification`, cleans up staging, writes stat baseline, and refreshes
    /// the exported hash list.
    #[allow(clippy::too_many_arguments)]
    fn protect_and_journal_seal(
        &mut self,
        id: IngestId,
        rel_dir: &str,
        here: &[ContentId],
        manifest_blake3: &str,
        mhl_blake3: &str,
        verification_method: Method,
        verification_tool: String,
        verification_uncached: bool,
        always_record_verification: bool,
    ) -> Result<Option<String>> {
        let dir = self.originals().join(rel_dir);
        make_read_only(&dir.join("files")).map_err(io_at(&dir))?;
        self.failpoints.hit("seal.before_protect")?;
        let snapshot = self
            .immutability
            .protect(&dir, &format!("seal-{id}"))
            .map_err(io_at(&dir))?;
        self.failpoints.hit("seal.before_event")?;
        self.record(
            kind::SEAL,
            &event::Seal {
                ingest: id,
                dir: rel_dir.to_owned(),
                manifest_blake3: manifest_blake3.to_owned(),
                mhl_blake3: mhl_blake3.to_owned(),
                snapshot: snapshot.clone(),
            },
        )?;
        if always_record_verification || !here.is_empty() {
            self.record_verification(&event::Verification {
                location: self.cfg.location.id.clone(),
                method: verification_method,
                ok: here.to_vec(),
                failed: vec![],
                tool: verification_tool,
                uncached: verification_uncached,
                copy_id: None,
                generation: None,
            })?;
        }
        self.open.remove(&id);
        self.offers.remove(&id);
        self.failpoints.hit("seal.before_cleanup")?;
        self.cleanup_staging()?;
        // After cleanup: dropping any staging hard link changes the inode's ctime.
        self.write_baseline(rel_dir)?;
        // The hash list follows every seal (replicated with the tree; signed when configured).
        // The seal stands either way; a failed export is reported, and the next one catches up.
        if let Err(e) = self.export_hash_list() {
            self.recovery_notes
                .push(format!("hash-list export after seal {id}: {e}"));
        }
        Ok(snapshot)
    }

    /// After `SEALED`: read-only modes, immutability, journal, cleanup. Also used on resume.
    #[allow(clippy::too_many_arguments)]
    fn complete_seal(
        &mut self,
        id: IngestId,
        rel_dir: &str,
        manifest: &Manifest,
        here: &[ContentId],
        report: Option<Report>,
        manifest_blake3: &str,
        mhl_blake3: &str,
        uncached: bool,
    ) -> Result<Sealed> {
        let dir = self.originals().join(rel_dir);
        let snapshot = self.protect_and_journal_seal(
            id,
            rel_dir,
            here,
            manifest_blake3,
            mhl_blake3,
            Method::ReadBack,
            format!("tapelib-store {}", env!("CARGO_PKG_VERSION")),
            uncached,
            true,
        )?;
        let level = self.carrier_level(manifest)?;
        let mut report = match report {
            Some(r) => r,
            None => {
                serde_json::from_slice(&fs::read(dir.join("report.json")).map_err(io_at(&dir))?)
                    .map_err(tapelib_journal::Error::Payload)?
            }
        };
        report.snapshot = snapshot;
        report.level = level;
        Ok(Sealed {
            ingest: id,
            dir: rel_dir.to_owned(),
            level,
            report,
        })
    }

    /// Removes staged objects no open ingest needs any more, and state of closed ingests.
    pub(crate) fn cleanup_staging(&mut self) -> Result<()> {
        let mut needed: BTreeSet<ContentId> = BTreeSet::new();
        for offer in self.offers.values() {
            needed.extend(offer.iter().filter_map(|o| o.digests.map(|d| d.id)));
        }
        for o in self.open.values() {
            let m = match o {
                Open::Staged(s) => &s.state().manifest,
                Open::Verified(v) => &v.state().manifest,
                _ => continue,
            };
            needed.extend(m.files.iter().filter_map(|f| f.content));
        }
        let objects = self.objects();
        let stale_cutoff =
            std::time::SystemTime::now().checked_sub(std::time::Duration::from_hours(24));
        for e in fs::read_dir(&objects).map_err(io_at(&objects))?.flatten() {
            let n = e.file_name();
            let Some(s) = n.to_str() else { continue };
            let is_stale = stale_cutoff.is_some_and(|cut| {
                e.metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|mtime| mtime < cut)
            });
            if let Some(stem) = s.strip_suffix(".part") {
                if let Ok(c) = stem.parse::<ContentId>()
                    && !needed.contains(&c)
                    && (is_stale || self.catalog.holder(c)?.is_some())
                {
                    let _ = fs::remove_file(e.path());
                }
                continue;
            }
            let Ok(c) = s.parse::<ContentId>() else {
                continue;
            };
            // Remove objects already sealed here, or abandoned (failed/orphaned) objects older
            // than 24 h that no open ingest references.
            if !needed.contains(&c) && (self.catalog.holder(c)?.is_some() || is_stale) {
                let _ = fs::remove_file(e.path());
            }
        }
        let states = self.cfg.root.join("staging/ingests");
        for e in fs::read_dir(&states).map_err(io_at(&states))?.flatten() {
            let Some(id) = e
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<IngestId>().ok())
            else {
                continue;
            };
            if !self.open.contains_key(&id) {
                let _ = fs::remove_dir_all(e.path());
            }
        }
        fsync_dir(&objects).map_err(io_at(&objects))?;
        Ok(())
    }

    /// S2.3: reconciles expected sealed ingests from the catalog against physical directories on
    /// disk in **both** directions:
    /// - A directory with `SEALED` matching an open `Verified` ingest is completed only after
    ///   strictly validating `SEALED`, `manifest.jsonl`, `ascmhl/`, and every stored file on disk.
    /// - An unknown directory containing `SEALED` (not sealed in the journal) is left untouched
    ///   and forces read-only mode (`tape adopt-sealed` verifies and journals it).
    /// - Any catalog-sealed ingest whose physical directory or `SEALED` marker is missing on disk
    ///   is recorded in `missing_sealed` (suppressing `have()`) and forces read-only mode.
    /// - Unsealed leftovers without `SEALED` move to `originals/quarantine/` rather than deletion.
    /// - Travel-store interrupted reclaims (`reclaimed`) may still remove their bytes.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn finish_interrupted_seals(&mut self) -> Result<()> {
        let mut dirs: Vec<(IngestId, &'static str, String)> = Vec::new();
        let mut unknown_sealed: Vec<String> = Vec::new();
        for group in ["ingests", "imports"] {
            let base = self.originals().join(group);
            let rd = match fs::read_dir(&base) {
                Ok(rd) => rd,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_at(&base)(e)),
            };
            for e in rd {
                let e = e.map_err(io_at(&base))?;
                let n = e.file_name().to_string_lossy().into_owned();
                if let Some(target_name) = n.strip_prefix(".sealing-") {
                    let temp_dir = e.path();
                    let parsed_id = target_name
                        .split_once('_')
                        .and_then(|(_, i)| i.parse::<IngestId>().ok());
                    let state = match parsed_id {
                        Some(id) => self.catalog.ingest(id)?.map(|r| r.state),
                        None => None,
                    };
                    if state.as_deref() == Some("reclaimed") {
                        let _ = remove_tree(&temp_dir);
                        continue;
                    }
                    if temp_dir.join("SEALED").exists() {
                        if let Some(id) = parsed_id
                            && matches!(self.open.get(&id), Some(Open::Verified(_)))
                        {
                            let final_dir = base.join(target_name);
                            if !final_dir.exists() && fs::rename(&temp_dir, &final_dir).is_ok() {
                                let _ = fsync_dir(&base);
                                dirs.push((id, group, target_name.to_owned()));
                                continue;
                            }
                        }
                        let rel = format!("{group}/{n}");
                        unknown_sealed.push(rel.clone());
                        self.recovery_notes.push(format!(
                            "unknown sealed staging folder left in place (not in journal): {rel}"
                        ));
                        continue;
                    }
                    let moved =
                        quarantine_tree(&self.originals(), &temp_dir).map_err(io_at(&temp_dir))?;
                    self.recovery_notes.push(format!(
                        "quarantined unsealed staging folder {group}/{n} to {}",
                        moved.display()
                    ));
                    continue;
                }
                if let Some(id) = n
                    .split_once('_')
                    .and_then(|(_, i)| i.parse::<IngestId>().ok())
                {
                    dirs.push((id, group, n));
                }
            }
        }
        dirs.sort_by(|a, b| a.2.cmp(&b.2));

        // Bidirectional check: every ingest recorded as `sealed` in the catalog MUST still have
        // its exact directory and `SEALED` marker present on disk.
        let mut missing_sealed_dirs: Vec<String> = Vec::new();
        {
            let mut st = self
                .catalog
                .connection()
                .prepare("SELECT id, dir FROM ingests WHERE state = 'sealed' ORDER BY id")
                .map_err(tapelib_catalog::Error::from)?;
            let rows = st
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })
                .map_err(tapelib_catalog::Error::from)?;
            let mut sealed_rows = Vec::new();
            for row in rows {
                sealed_rows.push(row.map_err(tapelib_catalog::Error::from)?);
            }
            drop(st);
            for (id_s, dir_opt) in sealed_rows {
                let Ok(id) = id_s.parse::<IngestId>() else {
                    continue;
                };
                let ok = dir_opt.as_deref().is_some_and(|rel| {
                    let p = self.originals().join(rel);
                    p.is_dir() && p.join("SEALED").is_file()
                });
                if !ok {
                    let label = dir_opt.unwrap_or_else(|| id_s.clone());
                    self.missing_sealed.insert(id);
                    missing_sealed_dirs.push(label.clone());
                    self.recovery_notes.push(format!(
                        "{id}: expected sealed ingest directory missing or incomplete on disk: {label}"
                    ));
                }
            }
        }

        if !missing_sealed_dirs.is_empty() {
            // Do not mutate disk or run follow-ups when expected sealed originals are missing.
            self.unknown_sealed = unknown_sealed;
            self.set_read_only(Some(format!(
                "missing sealed ingest directory(s) on disk: {}",
                missing_sealed_dirs.join(", ")
            )));
            return Ok(());
        }

        let mut finish_sealed_dirs: Vec<String> = Vec::new();
        for (id, group, name) in dirs {
            let base = self.originals().join(group);
            let state = self.catalog.ingest(id)?.map(|r| r.state);
            if state.as_deref() == Some("sealed") {
                // Sealed before a crash that skipped the follow-up steps (S2.3).
                finish_sealed_dirs.push(format!("{group}/{name}"));
                continue;
            }
            if state.as_deref() == Some("reclaimed") {
                // Interrupted reclaim: journal recorded `reclaimed` before `remove_tree` finished.
                let _ = remove_tree(&base.join(&name));
                continue;
            }
            let dir = base.join(&name);
            let rel = format!("{group}/{name}");
            if dir.join("SEALED").exists() {
                if matches!(self.open.get(&id), Some(Open::Verified(_))) {
                    let Some(Open::Verified(v)) = self.open.remove(&id) else {
                        continue;
                    };
                    let expected_manifest = &v.state().manifest;
                    match validate_sealed_tree(&dir, id, &rel, expected_manifest.files.is_empty())
                        .and_then(|val| {
                            if manifests_match(&val.manifest, expected_manifest) {
                                Ok(val)
                            } else {
                                Err(Error::BadPath(format!(
                                    "{rel}: on-disk manifest.jsonl does not match journaled staged manifest"
                                )))
                            }
                        }) {
                        Ok(val) => {
                            let effective_uncached =
                                val.uncached && v.state().reduced_guarantee.is_none();
                            self.complete_seal(
                                id,
                                &rel,
                                expected_manifest,
                                &val.here,
                                None,
                                &val.manifest_blake3,
                                &val.mhl_blake3,
                                effective_uncached,
                            )?;
                            self.recovery_notes
                                .push(format!("{id}: completed an interrupted seal"));
                        }
                        Err(e) => {
                            unknown_sealed.push(rel.clone());
                            self.recovery_notes.push(format!(
                                "{id}: interrupted sealed directory failed validation, left untouched: {e}"
                            ));
                        }
                    }
                } else {
                    unknown_sealed.push(rel.clone());
                    self.recovery_notes.push(format!(
                        "{id}: unknown sealed ingest on disk not in journal, left untouched: {rel}"
                    ));
                }
            } else {
                let moved = quarantine_tree(&self.originals(), &dir).map_err(io_at(&dir))?;
                self.recovery_notes.push(format!(
                    "{id}: quarantined unsealed leftover to {}",
                    moved.display()
                ));
            }
        }
        if !unknown_sealed.is_empty() {
            let joined = unknown_sealed.join(", ");
            self.unknown_sealed = unknown_sealed;
            self.set_read_only(Some(format!(
                "unknown sealed ingest(s) on disk not in journal: {joined} (run `tape adopt-sealed` to verify and journal them)"
            )));
            return Ok(());
        }
        let mut exported_any_baseline = false;
        for rel in &finish_sealed_dirs {
            if self.finish_sealed(rel)? {
                exported_any_baseline = true;
            }
        }
        if exported_any_baseline && let Err(e) = self.export_hash_list() {
            self.recovery_notes
                .push(format!("hash-list export after recovery: {e}"));
        }
        let verified: Vec<IngestId> = self
            .open
            .iter()
            .filter(|(_, o)| matches!(o, Open::Verified(_)))
            .map(|(k, _)| *k)
            .collect();
        for id in verified {
            match self.seal(id) {
                Ok(_) => self.recovery_notes.push(format!("{id}: sealed on resume")),
                Err(e) => self
                    .recovery_notes
                    .push(format!("{id}: seal on resume failed: {e}")),
            }
        }
        // Objects of contents sealed before a crash during cleanup.
        self.cleanup_staging()
    }

    /// Explicit admin command: strictly verifies every unknown sealed ingest on disk against
    /// its `SEALED` marker, `manifest.jsonl`, `ascmhl/` chain, stored files (uncached), and
    /// deduplicated holders across groups; topologically orders dependencies; then applies
    /// read-only modes + immutability protection and journals the missing transitions.
    #[allow(clippy::too_many_lines)]
    pub fn adopt_sealed(
        cfg: crate::Config,
        immutability: Box<dyn tapelib_ports::Immutability>,
        clock: std::sync::Arc<dyn tapelib_ports::Clock>,
    ) -> Result<AdoptReport> {
        struct VerifiedAdoption {
            id: IngestId,
            clean_leaf: String,
            source_dir: PathBuf,
            source_label: String,
            final_rel: String,
            existing_state: Option<String>,
            manifest: Manifest,
            here: Vec<ContentId>,
            bytes: u64,
            uncached: bool,
            manifest_blake3: String,
            mhl_blake3: String,
            source_kind: String,
            carrier: CarrierFacts,
            is_salvage: bool,
            partial_lost_files: usize,
        }

        let mut a = Self::open(cfg, immutability, clock)?;

        // Also discover any healthy sealed ingests staged under `salvage/originals/{ingests,imports}`
        // AND per-file partial salvages staged under `salvage/partial/{ingests,imports}` by `tape salvage`.
        let mut salvaged: Vec<(String, PathBuf, bool)> = Vec::new();
        for (sub_root, is_partial) in [("salvage/originals", false), ("salvage/partial", true)] {
            for group in ["ingests", "imports"] {
                let base = a.cfg.root.join(sub_root).join(group);
                let Ok(rd) = fs::read_dir(&base) else {
                    continue;
                };
                for e in rd.flatten() {
                    let path = e.path();
                    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if name.starts_with('.') {
                        continue;
                    }
                    let ok = if is_partial {
                        path.is_dir()
                            && path.join("manifest.jsonl").is_file()
                            && path.join("loss.json").is_file()
                    } else {
                        path.is_dir() && path.join("SEALED").is_file()
                    };
                    if ok {
                        salvaged.push((format!("{group}/{name}"), path, is_partial));
                    }
                }
            }
        }
        salvaged.sort_by(|a, b| a.0.cmp(&b.0));

        if a.unknown_sealed.is_empty() && salvaged.is_empty() {
            if let Some(why) = &a.read_only {
                return Err(Error::ReadOnly(why.clone()));
            }
            return Ok(AdoptReport::default());
        }
        // Ensure read_only is ONLY due to unknown sealed ingests (never override journal damage,
        // missing sealed dirs, or unknown future schema versions!).
        if let Some(why) = &a.read_only
            && !why.starts_with("unknown sealed ingest")
        {
            return Err(Error::ReadOnly(why.clone()));
        }

        // If both `group/<name>` and `group/.sealing-<name>` exist with `SEALED` for the same
        // ingest (e.g. an archive created before snapshot-retry handling), prefer the canonical
        // `group/<name>` first and quarantine any redundant validated `.sealing-<name>` duplicate.
        // Tuple: `(rel, dir, is_salvage, is_partial_salvage)`.
        let mut candidates: Vec<(String, PathBuf, bool, bool)> =
            std::mem::take(&mut a.unknown_sealed)
                .into_iter()
                .map(|rel| {
                    let p = a.originals().join(&rel);
                    (rel, p, false, false)
                })
                .chain(
                    salvaged
                        .into_iter()
                        .map(|(rel, p, is_partial)| (rel, p, true, is_partial)),
                )
                .collect();
        candidates.sort_by_key(|(rel, _, is_salvage, is_partial)| {
            (
                *is_salvage,
                *is_partial,
                rel.rsplit('/')
                    .next()
                    .is_some_and(|n| n.starts_with(".sealing-")),
            )
        });
        let mut report = AdoptReport::default();

        // Phase 1: Validate every candidate's SEALED marker, manifest, MHL, and Stored::Here files
        // independently of directory group (`ingests/` vs `imports/`), indexing all `(ContentId, IngestId)`
        // holder pairs so cross-group and multi-holder references resolve accurately.
        let mut by_id: BTreeMap<IngestId, VerifiedAdoption> = BTreeMap::new();
        let mut redundant_sealing_dups: Vec<PathBuf> = Vec::new();
        let mut batch_holders: BTreeSet<(ContentId, IngestId)> = BTreeSet::new();

        for (rel, dir, is_salvage, is_partial) in &candidates {
            let rel = rel.as_str();
            let dir = dir.clone();
            let is_salvage = *is_salvage;
            let is_partial = *is_partial;
            let source_label = if is_partial {
                format!("salvage/partial/{rel}")
            } else if is_salvage {
                format!("salvage/originals/{rel}")
            } else {
                rel.to_owned()
            };
            let leaf = dir
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| Error::BadPath(format!("bad sealed dir name: {source_label}")))?;
            let clean_leaf = leaf.strip_prefix(".sealing-").unwrap_or(leaf);
            let id: IngestId = clean_leaf
                .split_once('_')
                .and_then(|(_, i)| i.parse().ok())
                .ok_or_else(|| {
                    Error::BadPath(format!("cannot parse ingest ID from {source_label}"))
                })?;

            let existing_state = a.catalog.ingest(id)?.map(|r| r.state);
            match existing_state.as_deref() {
                Some("sealed") => {
                    // If a redundant `.sealing-<name>` duplicate exists alongside an already-sealed
                    // canonical ingest (e.g. from an earlier failed snapshot retry), verify both
                    // and quarantine the redundant `.sealing-*` directory so read-only clears.
                    if leaf.starts_with(".sealing-") {
                        let group = rel.split_once('/').map_or("ingests", |(g, _)| g);
                        let canonical_rel = format!("{group}/{clean_leaf}");
                        let canonical_dir = a.originals().join(&canonical_rel);
                        if canonical_dir.join("SEALED").is_file() {
                            let canonical_val =
                                validate_sealed_tree(&canonical_dir, id, &canonical_rel, false)?;
                            let dup_val = validate_sealed_tree(&dir, id, rel, false)?;
                            if manifests_match(&canonical_val.manifest, &dup_val.manifest) {
                                redundant_sealing_dups.push(dir);
                                continue;
                            }
                        }
                        return Err(Error::BadPath(format!(
                            "{source_label}: unexpected sealed staging folder for already-sealed ingest {id}"
                        )));
                    }
                    continue;
                }
                Some("failed" | "reclaimed") => {
                    return Err(Error::BadPath(format!(
                        "{source_label}: cannot adopt ingest {id} already in terminal state {}",
                        existing_state.as_deref().unwrap_or("?")
                    )));
                }
                _ => {}
            }

            let (val, partial_lost_files) = if is_partial {
                let raw_mj = fs::read(dir.join("manifest.jsonl")).map_err(io_at(&dir))?;
                let mut manifest = parse_manifest_jsonl(id, &raw_mj)?;
                let mut here = Vec::new();
                let mut seen_here = BTreeSet::new();
                let mut bytes = 0u64;
                let mut uncached = true;
                let mut lost = 0usize;
                let files_dir = dir.join("files");
                for f in &mut manifest.files {
                    if f.stored == Some(Stored::Here)
                        && let Some(expected) = f.content
                    {
                        let p = files_dir.join(std::ffi::OsStr::from_bytes(&f.path));
                        if p.is_file() {
                            let hashed = hash_uncached(&p).map_err(io_at(&p))?;
                            if hashed.digests.id != expected {
                                return Err(Error::Mismatch {
                                    expected,
                                    got: hashed.digests.id,
                                });
                            }
                            uncached &= hashed.is_guaranteed();
                            bytes += f.size;
                            if seen_here.insert(expected) {
                                here.push(expected);
                            }
                        } else {
                            f.stored = None;
                            f.content = None;
                            f.xxh64 = None;
                            f.error = Some("lost during salvage".into());
                            lost += 1;
                        }
                    }
                }
                if here.is_empty() {
                    report.skipped.push((
                        source_label,
                        "partial salvage contains zero intact files".into(),
                    ));
                    continue;
                }
                (
                    ValidatedSealedTree {
                        manifest,
                        here,
                        bytes,
                        uncached,
                        manifest_blake3: String::new(),
                        mhl_blake3: String::new(),
                    },
                    lost.max(1),
                )
            } else {
                (validate_sealed_tree(&dir, id, &source_label, false)?, 0)
            };

            // Bind any pre-existing staged/verified manifest in the journal to the validated disk manifest.
            if !is_partial && matches!(existing_state.as_deref(), Some("staged" | "verified")) {
                let journal_manifest = a.catalog.manifest(id)?;
                if !manifests_match(&val.manifest, &journal_manifest) {
                    return Err(Error::BadPath(format!(
                        "{source_label}: disk manifest.jsonl disagrees with journaled staged manifest for {id}"
                    )));
                }
            }

            for &c in &val.here {
                batch_holders.insert((c, id));
            }

            let (source_kind, carrier) = fs::read(dir.join("report.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Report>(&b).ok())
                .map_or_else(
                    || ("adopt".to_owned(), CarrierFacts::default()),
                    |r| (r.source_kind, r.carrier),
                );

            let final_rel = if leaf.starts_with(".sealing-") || is_salvage {
                let group = rel.split_once('/').map_or("ingests", |(g, _)| g);
                let target = a.originals().join(group).join(clean_leaf);
                if target.exists() {
                    return Err(Error::BadPath(format!(
                        "{source_label}: cannot publish folder, target {} already exists",
                        target.display()
                    )));
                }
                format!("{group}/{clean_leaf}")
            } else {
                rel.to_owned()
            };

            if let Some(existing) = by_id.get(&id) {
                if (leaf.starts_with(".sealing-") || is_salvage)
                    && manifests_match(&val.manifest, &existing.manifest)
                {
                    // Redundant `.sealing-<name>` or salvage duplicate of an already-validated canonical folder.
                    redundant_sealing_dups.push(dir);
                    continue;
                }
                return Err(Error::BadPath(format!(
                    "{source_label}: duplicate unknown sealed candidate for ingest {id}"
                )));
            }
            by_id.insert(
                id,
                VerifiedAdoption {
                    id,
                    clean_leaf: clean_leaf.to_owned(),
                    source_dir: dir,
                    source_label,
                    final_rel,
                    existing_state,
                    manifest: val.manifest,
                    here: val.here,
                    bytes: val.bytes,
                    uncached: val.uncached,
                    manifest_blake3: val.manifest_blake3,
                    mhl_blake3: val.mhl_blake3,
                    source_kind,
                    carrier,
                    is_salvage,
                    partial_lost_files,
                },
            );
        }

        // Phase 2: Resolve every `Stored::In(other_id)` reference against either the batch's
        // validated holders or an existing sealed ingest in the catalog (verified uncached on disk),
        // and build the dependency graph so holders are always adopted before dependents.
        // For salvaged candidates whose deduplicated holder was lost, skip and report them rather
        // than blocking unrelated healthy salvaged cards.
        let mut verified_catalog_holders: BTreeSet<(ContentId, IngestId)> = BTreeSet::new();
        let (mut deps, rdeps): (
            BTreeMap<IngestId, BTreeSet<IngestId>>,
            BTreeMap<IngestId, Vec<IngestId>>,
        ) = loop {
            let mut deps: BTreeMap<IngestId, BTreeSet<IngestId>> = BTreeMap::new();
            let mut rdeps: BTreeMap<IngestId, Vec<IngestId>> = BTreeMap::new();
            for &id in by_id.keys() {
                deps.insert(id, BTreeSet::new());
                rdeps.insert(id, Vec::new());
            }

            let mut dropped_any = false;
            let ids_snapshot: Vec<IngestId> = by_id.keys().copied().collect();
            for id in ids_snapshot {
                let (rel, is_salvage, refs): (String, bool, Vec<(ContentId, IngestId)>) = {
                    let item = &by_id[&id];
                    let mut refs = Vec::new();
                    for f in &item.manifest.files {
                        if let Some(Stored::In(other_id)) = f.stored {
                            let expected = f.content.ok_or_else(|| {
                                Error::BadPath(format!(
                                    "{}: Stored::In({other_id}) entry missing content ID: {}",
                                    item.source_label,
                                    String::from_utf8_lossy(&f.path)
                                ))
                            })?;
                            refs.push((expected, other_id));
                        }
                    }
                    (item.source_label.clone(), item.is_salvage, refs)
                };

                let mut ref_uncached = true;
                let mut missing_reason: Option<String> = None;
                for (expected, other_id) in refs {
                    if other_id == id {
                        return Err(Error::BadPath(format!(
                            "{rel}: manifest entry references its own ingest {id} via Stored::In"
                        )));
                    }
                    if by_id.contains_key(&other_id)
                        && batch_holders.contains(&(expected, other_id))
                    {
                        if deps.get_mut(&id).is_some_and(|d| d.insert(other_id))
                            && let Some(rd) = rdeps.get_mut(&other_id)
                        {
                            rd.push(id);
                        }
                        continue;
                    }
                    if verified_catalog_holders.contains(&(expected, other_id)) {
                        continue;
                    }
                    let holder_row: Option<(String, Vec<u8>)> = a
                        .catalog
                        .connection()
                        .query_row(
                            "SELECT i.dir, o.path FROM occurrences o
                             JOIN ingests i ON i.id = o.ingest
                             WHERE o.ingest = ?1 AND o.stored_in = ?1 AND o.content = ?2 AND i.state = 'sealed'
                             LIMIT 1",
                            rusqlite::params![other_id.to_string(), expected.to_string()],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .ok();
                    let Some((holder_dir, holder_rel_path)) = holder_row else {
                        let why = format!(
                            "{rel}: deduplicated content {expected} references missing holder ingest {other_id}"
                        );
                        if is_salvage {
                            missing_reason = Some(why);
                            break;
                        }
                        return Err(Error::BadPath(why));
                    };
                    let holder_path = a
                        .originals()
                        .join(&holder_dir)
                        .join("files")
                        .join(std::ffi::OsStr::from_bytes(&holder_rel_path));
                    let hashed = hash_uncached(&holder_path).map_err(io_at(&holder_path))?;
                    if hashed.digests.id != expected {
                        return Err(Error::Mismatch {
                            expected,
                            got: hashed.digests.id,
                        });
                    }
                    ref_uncached &= hashed.is_guaranteed();
                    verified_catalog_holders.insert((expected, other_id));
                }
                if let Some(why) = missing_reason {
                    if let Some(removed) = by_id.remove(&id) {
                        for c in removed.here {
                            batch_holders.remove(&(c, id));
                        }
                        report.skipped.push((removed.source_label, why));
                    }
                    dropped_any = true;
                    break;
                }
                if let Some(item) = by_id.get_mut(&id) {
                    item.uncached &= ref_uncached;
                }
            }
            if !dropped_any {
                break (deps, rdeps);
            }
        };

        // Topological sort (Kahn's algorithm) with chronological `clean_leaf` tie-breaker.
        let mut ready_order: Vec<IngestId> = Vec::with_capacity(by_id.len());
        let mut available: BTreeSet<(String, IngestId)> = deps
            .iter()
            .filter(|(_, d)| d.is_empty())
            .map(|(&id, _)| (by_id[&id].clean_leaf.clone(), id))
            .collect();
        while let Some((_, id)) = available.pop_first() {
            ready_order.push(id);
            if let Some(dependents) = rdeps.get(&id) {
                for &dep_id in dependents {
                    if let Some(d) = deps.get_mut(&dep_id) {
                        d.remove(&id);
                        if d.is_empty() {
                            available.insert((by_id[&dep_id].clean_leaf.clone(), dep_id));
                        }
                    }
                }
            }
        }
        if ready_order.len() != by_id.len() {
            return Err(Error::BadPath(
                "cannot adopt unknown sealed ingests: circular holder dependency detected".into(),
            ));
        }

        // All candidate folders verified cleanly; clear the unknown-sealed read-only guard,
        // quarantine any redundant `.sealing-*` duplicates of validated canonical folders,
        // publish remaining `.sealing-*` dirs, enforce immutability + permissions, and journal.
        a.set_read_only(None);
        for dup in redundant_sealing_dups {
            let moved = quarantine_tree(&a.originals(), &dup).map_err(io_at(&dup))?;
            a.recovery_notes.push(format!(
                "quarantined redundant sealed staging duplicate to {}",
                moved.display()
            ));
        }
        a.declare_location()?;
        for id in ready_order {
            let Some(mut item) = by_id.remove(&id) else {
                continue;
            };
            let dst_dir = a.originals().join(&item.final_rel);
            if item.source_dir != dst_dir {
                if let Some(parent) = dst_dir.parent() {
                    create_dir_all_durable(parent).map_err(io_at(parent))?;
                }
                fs::rename(&item.source_dir, &dst_dir).map_err(io_at(&dst_dir))?;
                if let Some(parent) = dst_dir.parent() {
                    let _ = fsync_dir(parent);
                }
            }

            if item.partial_lost_files > 0 {
                let _ = fs::remove_file(dst_dir.join("loss.json"));
                let mj = manifest_jsonl(item.id, &item.manifest);
                write_durable(&dst_dir, "manifest.jsonl", &mj).map_err(io_at(&dst_dir))?;
                item.manifest_blake3 = blake3::hash(&mj).to_hex().to_string();
                let now = a.clock.now();
                let mut entries = Vec::new();
                for f in item
                    .manifest
                    .files
                    .iter()
                    .filter(|f| f.stored == Some(Stored::Here))
                {
                    let (Some(_), Some(x)) = (f.content, f.xxh64) else {
                        continue;
                    };
                    let Ok(p) = std::str::from_utf8(&f.path) else {
                        continue;
                    };
                    entries.push(Entry {
                        path: format!("files/{p}"),
                        size: f.size,
                        mtime: mtime_of(f.mtime_ns),
                        xxh64: x,
                        action: Action::Original,
                        hashdate: now,
                    });
                }
                entries.push(Entry {
                    path: "manifest.jsonl".into(),
                    size: mj.len() as u64,
                    mtime: fs::metadata(dst_dir.join("manifest.jsonl"))
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| Timestamp::try_from(t).ok()),
                    xxh64: tapelib_io::digests_of(&mj).xxh64,
                    action: Action::Original,
                    hashdate: now,
                });
                let generation = tapelib_mhl::write_generation(
                    &dst_dir,
                    &entries,
                    &["SEALED", "report.json", "report.txt"],
                    &Creator::default(),
                    now,
                )?;
                item.mhl_blake3 = generation.blake3;
                let marker = format!(
                    "{}\nmanifest blake3 {}\nmhl blake3 {}\n",
                    item.id, item.manifest_blake3, item.mhl_blake3
                );
                write_durable(&dst_dir, "SEALED", marker.as_bytes()).map_err(io_at(&dst_dir))?;
            }

            let file_count = item.manifest.files.len() as u64;
            let unreadable = item
                .manifest
                .files
                .iter()
                .filter(|f| f.content.is_none())
                .count() as u64;
            let walk = WalkAccounting {
                walked: file_count,
                files: file_count.saturating_sub(unreadable),
                dirs: 0,
                symlinks: 0,
                errors: unreadable,
                excluded: 0,
            };
            let state = item.existing_state.as_deref();
            if state.is_none() {
                a.record(
                    kind::DETECTED,
                    &event::Detected {
                        ingest: item.id,
                        source_kind: item.source_kind,
                        carrier: item.carrier,
                        agent: event::AgentClock {
                            agent: a.cfg.actor.clone(),
                            synchronized: None,
                            offset_ms: None,
                        },
                    },
                )?;
            }
            if matches!(state, None | Some("detected")) {
                a.record(
                    kind::SCANNED,
                    &event::Scanned {
                        ingest: item.id,
                        walk,
                        collisions: vec![],
                    },
                )?;
            }
            if matches!(state, None | Some("detected" | "scanned")) {
                a.record(
                    kind::STAGED,
                    &event::Staged {
                        ingest: item.id,
                        manifest: item.manifest.clone(),
                    },
                )?;
            }
            if matches!(state, None | Some("detected" | "scanned" | "staged")) {
                let reduced = if item.partial_lost_files > 0 {
                    format!(
                        "adopted from partial salvage ({} file(s) lost; original carrier not re-read)",
                        item.partial_lost_files
                    )
                } else if item.uncached {
                    "adopted from sealed directory (original carrier not re-read)".to_owned()
                } else {
                    "adopted from sealed directory (original carrier not re-read; read-back could not bypass page cache)".to_owned()
                };
                a.record(
                    kind::VERIFIED,
                    &event::Verified {
                        ingest: item.id,
                        store_reread: item.here.len(),
                        source_reread: 0,
                        camera_checksums: 0,
                        reduced_guarantee: Some(reduced),
                    },
                )?;
            }
            a.protect_and_journal_seal(
                item.id,
                &item.final_rel,
                &item.here,
                &item.manifest_blake3,
                &item.mhl_blake3,
                Method::Full,
                format!("tapelib-store {} adopt-sealed", env!("CARGO_PKG_VERSION")),
                item.uncached,
                false,
            )?;
            report.adopted.push(AdoptedIngest {
                ingest: item.id,
                dir: item.final_rel,
                files: item.manifest.files.len(),
                bytes: item.bytes,
                uncached: item.uncached,
            });
        }
        // Prune empty `salvage/` directories left after promoting salvaged ingests.
        let salvage = a.cfg.root.join("salvage");
        if salvage.is_dir() {
            for sub in ["originals", "partial"] {
                for group in ["ingests", "imports"] {
                    let _ = fs::remove_dir(salvage.join(sub).join(group));
                }
                let _ = fs::remove_dir(salvage.join(sub));
            }
            let _ = fs::remove_dir(&salvage);
        }
        Ok(report)
    }
}

pub(crate) struct ValidatedSealedTree {
    pub(crate) manifest: Manifest,
    pub(crate) here: Vec<ContentId>,
    pub(crate) bytes: u64,
    pub(crate) uncached: bool,
    pub(crate) manifest_blake3: String,
    pub(crate) mhl_blake3: String,
}

/// Validates `SEALED`, `manifest.jsonl`, and `ascmhl/` metadata of an on-disk sealed ingest
/// directory without hashing payload files (used by `validate_sealed_tree` and streaming
/// single-pass replication).
pub(crate) fn validate_sealed_metadata(
    dir: &Path,
    id: IngestId,
    rel: &str,
    allow_empty_manifest: bool,
) -> Result<(Manifest, String, String)> {
    let sealed_marker = fs::read_to_string(dir.join("SEALED")).map_err(io_at(dir))?;
    let (expected_manifest_b3, expected_mhl_b3) = parse_sealed_marker(&sealed_marker, id, rel)?;

    let mj = fs::read(dir.join("manifest.jsonl")).map_err(io_at(dir))?;
    if mj.is_empty() && !allow_empty_manifest {
        return Err(Error::BadPath(format!(
            "{rel}: empty manifest.jsonl cannot be adopted"
        )));
    }
    let manifest_blake3 = blake3::hash(&mj).to_hex().to_string();
    if manifest_blake3 != expected_manifest_b3 {
        return Err(Error::BadPath(format!(
            "{rel}: SEALED manifest blake3 mismatch (expected {expected_manifest_b3}, got {manifest_blake3})"
        )));
    }
    let manifest = parse_manifest_jsonl(id, &mj)?;
    if manifest.files.is_empty() && !allow_empty_manifest {
        return Err(Error::BadPath(format!(
            "{rel}: manifest has no entries and cannot be adopted"
        )));
    }

    let mhl_dir = dir.join("ascmhl");
    if !mhl_dir.is_dir() {
        return Err(Error::BadPath(format!("{rel}: missing ascmhl/ directory")));
    }
    let gens = tapelib_mhl::read_chain(&mhl_dir)?;
    let last_gen = gens
        .last()
        .ok_or_else(|| Error::BadPath(format!("{rel}: ascmhl/ chain contains no generations")))?;
    let mhl = fs::read(mhl_dir.join(&last_gen.path)).map_err(io_at(&mhl_dir))?;
    let mhl_blake3 = blake3::hash(&mhl).to_hex().to_string();
    if mhl_blake3 != expected_mhl_b3 {
        return Err(Error::BadPath(format!(
            "{rel}: SEALED mhl blake3 mismatch (expected {expected_mhl_b3}, got {mhl_blake3})"
        )));
    }
    Ok((manifest, manifest_blake3, mhl_blake3))
}

/// Shared strict validator for an on-disk sealed ingest directory (used by interrupted-seal
/// recovery and `adopt_sealed`): validates the 3-line `SEALED` marker, `manifest.jsonl` digest,
/// `ascmhl/` generation digest, and every `Stored::Here` file via uncached read-back.
pub(crate) fn validate_sealed_tree(
    dir: &Path,
    id: IngestId,
    rel: &str,
    allow_empty_manifest: bool,
) -> Result<ValidatedSealedTree> {
    let (manifest, manifest_blake3, mhl_blake3) =
        validate_sealed_metadata(dir, id, rel, allow_empty_manifest)?;

    let mut here_set = BTreeSet::new();
    let mut bytes = 0u64;
    let mut uncached = true;
    for f in &manifest.files {
        match f.stored {
            Some(Stored::Here) => {
                let expected = f.content.ok_or_else(|| {
                    Error::BadPath(format!(
                        "{rel}: Stored::Here entry missing content ID: {}",
                        String::from_utf8_lossy(&f.path)
                    ))
                })?;
                let p = dir.join("files").join(std::ffi::OsStr::from_bytes(&f.path));
                let hashed = hash_uncached(&p).map_err(io_at(&p))?;
                if hashed.digests.id != expected {
                    return Err(Error::Mismatch {
                        expected,
                        got: hashed.digests.id,
                    });
                }
                uncached &= hashed.is_guaranteed();
                bytes += expected.size;
                here_set.insert(expected);
            }
            Some(Stored::In(other_id)) => {
                if f.content.is_none() {
                    return Err(Error::BadPath(format!(
                        "{rel}: Stored::In({other_id}) entry missing content ID: {}",
                        String::from_utf8_lossy(&f.path)
                    )));
                }
            }
            None => {
                if f.content.is_some() {
                    return Err(Error::BadPath(format!(
                        "{rel}: readable manifest entry missing stored location: {}",
                        String::from_utf8_lossy(&f.path)
                    )));
                }
            }
        }
    }

    Ok(ValidatedSealedTree {
        manifest,
        here: here_set.into_iter().collect(),
        bytes,
        uncached,
        manifest_blake3,
        mhl_blake3,
    })
}

fn manifests_match(a: &Manifest, b: &Manifest) -> bool {
    fn key(m: &Manifest) -> BTreeMap<&[u8], (Option<ContentId>, Option<Stored>, u64)> {
        m.files
            .iter()
            .map(|f| (f.path.as_slice(), (f.content, f.stored, f.size)))
            .collect()
    }
    a.files.len() == b.files.len() && key(a) == key(b)
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Strictly parses a `SEALED` marker file written by `seal_verified`.
///
/// Requires exact 3 lines:
/// 1. `<ingest-id>` matching `expected_id`
/// 2. `manifest blake3 <64-hex>`
/// 3. `mhl blake3 <64-hex>`
fn parse_sealed_marker(raw: &str, expected_id: IngestId, rel: &str) -> Result<(String, String)> {
    let lines: Vec<&str> = raw.lines().collect();
    if lines.len() != 3 {
        return Err(Error::BadPath(format!(
            "{rel}: malformed SEALED marker (expected 3 lines, got {})",
            lines.len()
        )));
    }
    let marker_id: IngestId = lines[0].trim().parse().map_err(|_| {
        Error::BadPath(format!(
            "{rel}: malformed SEALED marker ingest ID {:?}",
            lines[0]
        ))
    })?;
    if marker_id != expected_id {
        return Err(Error::BadPath(format!(
            "{rel}: SEALED marker ingest ID mismatch (expected {expected_id}, got {marker_id})"
        )));
    }
    let manifest_b3 = lines[1]
        .strip_prefix("manifest blake3 ")
        .filter(|h| is_hex64(h))
        .ok_or_else(|| {
            Error::BadPath(format!(
                "{rel}: malformed SEALED marker manifest digest line"
            ))
        })?;
    let mhl_b3 = lines[2]
        .strip_prefix("mhl blake3 ")
        .filter(|h| is_hex64(h))
        .ok_or_else(|| Error::BadPath(format!("{rel}: malformed SEALED marker mhl digest line")))?;
    Ok((manifest_b3.to_owned(), mhl_b3.to_owned()))
}

pub(crate) fn make_read_only(dir: &Path) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let t = e.file_type()?;
        if t.is_dir() {
            make_read_only(&e.path())?;
        } else if t.is_file() {
            let mut p = e.metadata()?.permissions();
            p.set_mode(0o444);
            fs::set_permissions(e.path(), p)?;
        }
    }
    Ok(())
}

/// Removes a sealed tree (modes made writable first).
pub(crate) fn remove_tree(dir: &Path) -> io::Result<()> {
    make_writable(dir)?;
    fs::remove_dir_all(dir)
}

fn make_writable(dir: &Path) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            let mut p = e.metadata()?.permissions();
            p.set_mode(0o755);
            fs::set_permissions(e.path(), p)?;
            make_writable(&e.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn place_accepts_existing_only_when_hash_matches() {
        let t = tempfile::tempdir().unwrap();
        let src_a = t.path().join("src_a");
        let src_b = t.path().join("src_b");
        let dst = t.path().join("dst");
        fs::write(&src_a, b"alpha-bytes").unwrap();
        fs::write(&src_b, b"beta-different-bytes").unwrap();
        let cid_a = tapelib_io::digests_of(b"alpha-bytes").id;
        let cid_b = tapelib_io::digests_of(b"beta-different-bytes").id;

        // First placement links src_a -> dst.
        assert!(!place(&src_a, &dst, cid_a).unwrap());
        // Repeating with identical content hash succeeds.
        assert!(!place(&src_a, &dst, cid_a).unwrap());
        // Placing a different content over an existing file MUST fail with Mismatch!
        let err = place(&src_b, &dst, cid_b).unwrap_err();
        assert!(
            matches!(err, Error::Mismatch { expected, got } if expected == cid_b && got == cid_a),
            "expected Mismatch, got {err:?}"
        );
    }

    #[test]
    fn hard_link_unsupported_covers_exdev_and_exfat_errnos() {
        for errno in [
            18, /* EXDEV */
            1,  /* EPERM */
            38, /* ENOSYS */
            95, /* EOPNOTSUPP */
        ] {
            assert!(is_hard_link_unsupported(&io::Error::from_raw_os_error(
                errno
            )));
        }
        assert!(is_hard_link_unsupported(&io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported"
        )));
    }
}
