//! The seal protocol (spec S2.2) and its recovery (S2.3).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use jiff::Timestamp;
use serde::Serialize;
use tapelib_core::event::{self, Method, kind};
use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::ingest::{Manifest, Stored};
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

/// Places `src` at `dst`: hard link (same filesystem, no data written) or a copy through
/// `copy_file_range` (ZFS block clone across datasets). Returns whether bytes were copied.
fn place(src: &Path, dst: &Path) -> io::Result<bool> {
    match fs::hard_link(src, dst) {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) if e.raw_os_error() == Some(18) /* EXDEV */ => {
            let part = dst.with_extension("tapelib-part");
            fs::copy(src, &part)?; // uses copy_file_range on Linux
            fs::File::open(&part)?.sync_all()?;
            fs::rename(&part, dst)?;
            Ok(true)
        }
        Err(e) => Err(e),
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

    pub(crate) fn sealing_path(&self, id: IngestId, rel: &[u8]) -> PathBuf {
        let name = ingest_dir_name(id);
        let base = self.originals().join(self.group_of(id));
        let rel_os = std::ffi::OsStr::from_bytes(rel);
        let staging = base.join(format!(".sealing-{name}")).join("files").join(rel_os);
        if staging.exists() {
            return staging;
        }
        base.join(name).join("files").join(rel_os)
    }

    /// Runs the seal protocol for a verified ingest.
    #[allow(clippy::too_many_lines)]
    pub fn seal(&mut self, id: IngestId) -> Result<Sealed> {
        let Open::Verified(v) = self.take(id)? else {
            return Err(Error::WrongState {
                id,
                state: "other",
                expected: "verified",
            });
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
        // Build the sealed directory under a hidden `.sealing-<name>` sibling first, then
        // atomically rename into `originals/<group>/<name>` once `SEALED` is durable so a crash
        // midway never exposes a partial folder inside `originals/`.
        let dir = group_dir.join(format!(".sealing-{name}"));
        if dir.exists() {
            let _ = remove_tree(&dir);
        }
        let files_dir = dir.join("files");

        // 1. Place every content this ingest holds, in carrier layout.
        create_dir_all_durable(&files_dir).map_err(io_at(&files_dir))?;
        let mut first: BTreeMap<ContentId, PathBuf> = BTreeMap::new();
        let mut copied: BTreeSet<ContentId> = BTreeSet::new();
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
            if place(&src, &dst).map_err(io_at(&dst))? {
                copied.insert(c);
            }
            first.entry(c).or_insert(dst);
        }
        self.failpoints.hit("seal.placed")?;

        // A copy wrote new bytes: they are verified again, from the medium (Inv. 2).
        for c in &copied {
            let p = &first[c];
            let r = hash_uncached(p).map_err(io_at(p))?;
            if r.digests.id != *c {
                let f = tapelib_core::ingest::Failure {
                    reason: format!("copy into originals differs: {}", p.display()),
                    resumable: true,
                    paths: vec![],
                };
                let _ = fs::remove_dir_all(&dir);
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
        let mut facts = self.catalog.facts(Some(&all))?;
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
            let _ = remove_tree(&final_dir);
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
        )
    }

    /// After `SEALED`: read-only modes, immutability, journal, cleanup. Also used on resume.
    fn complete_seal(
        &mut self,
        id: IngestId,
        rel_dir: &str,
        manifest: &Manifest,
        here: &[ContentId],
        report: Option<Report>,
        manifest_blake3: &str,
        mhl_blake3: &str,
    ) -> Result<Sealed> {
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
        self.record_verification(&event::Verification {
            location: self.cfg.location.id.clone(),
            method: Method::ReadBack,
            ok: here.to_vec(),
            failed: vec![],
            tool: format!("tapelib-store {}", env!("CARGO_PKG_VERSION")),
            uncached: true,
        })?;
        self.offers.remove(&id);
        self.failpoints.hit("seal.before_cleanup")?;
        self.cleanup_staging()?;
        // After cleanup: dropping the staging hard link changes the inode's ctime.
        self.write_baseline(rel_dir)?;
        // The hash list follows every seal (replicated with the tree; signed when configured).
        // The seal stands either way; a failed export is reported, and the next one catches up.
        if let Err(e) = self.export_hash_list() {
            self.recovery_notes
                .push(format!("hash-list export after seal {id}: {e}"));
        }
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

    /// S2.3: a directory with `SEALED` but no `seal` event is completed; one without `SEALED`
    /// is removed (its contents are still in staging); verified ingests are then sealed.
    pub(crate) fn finish_interrupted_seals(&mut self) -> Result<()> {
        let mut dirs: Vec<(IngestId, &'static str, String)> = Vec::new();
        for group in ["ingests", "imports"] {
            let base = self.originals().join(group);
            let Ok(rd) = fs::read_dir(&base) else {
                continue;
            };
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if let Some(target_name) = n.strip_prefix(".sealing-") {
                    let temp_dir = e.path();
                    if let Some(id) = target_name
                        .split_once('_')
                        .and_then(|(_, i)| i.parse::<IngestId>().ok())
                        && temp_dir.join("SEALED").exists()
                        && matches!(self.open.get(&id), Some(Open::Verified(_)))
                    {
                        let final_dir = base.join(target_name);
                        if !final_dir.exists() && fs::rename(&temp_dir, &final_dir).is_ok() {
                            let _ = fsync_dir(&base);
                            dirs.push((id, group, target_name.to_owned()));
                            continue;
                        }
                    }
                    let _ = remove_tree(&temp_dir);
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
        for (id, group, name) in dirs {
            let base = self.originals().join(group);
            let state = self.catalog.ingest(id)?.map(|r| r.state);
            if state.as_deref() == Some("sealed") {
                // Sealed before a crash that skipped the follow-up steps (S2.3).
                self.finish_sealed(&format!("{group}/{name}"))?;
                continue;
            }
            if state.as_deref() == Some("reclaimed") {
                // Interrupted reclaim: journal recorded `reclaimed` before `remove_tree` finished.
                let _ = remove_tree(&base.join(&name));
                continue;
            }
            let dir = base.join(&name);
            if dir.join("SEALED").exists() && matches!(self.open.get(&id), Some(Open::Verified(_)))
            {
                let Some(Open::Verified(v)) = self.open.remove(&id) else {
                    continue;
                };
                let manifest = v.state().manifest.clone();
                let mj = fs::read(dir.join("manifest.jsonl")).map_err(io_at(&dir))?;
                let gens = tapelib_mhl::read_chain(&dir.join("ascmhl"))?;
                let mhl = gens
                    .last()
                    .map(|g| fs::read(dir.join("ascmhl").join(&g.path)))
                    .transpose()
                    .map_err(io_at(&dir))?
                    .unwrap_or_default();
                let here: Vec<ContentId> = manifest
                    .files
                    .iter()
                    .filter(|f| f.stored == Some(Stored::Here))
                    .filter_map(|f| f.content)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                self.complete_seal(
                    id,
                    &format!("{group}/{name}"),
                    &manifest,
                    &here,
                    None,
                    &blake3::hash(&mj).to_hex(),
                    &blake3::hash(&mhl).to_hex(),
                )?;
                self.recovery_notes
                    .push(format!("{id}: completed an interrupted seal"));
            } else {
                make_writable(&dir).map_err(io_at(&dir))?;
                fs::remove_dir_all(&dir).map_err(io_at(&dir))?;
                fsync_dir(&base).map_err(io_at(&base))?;
                self.recovery_notes
                    .push(format!("{id}: rolled back an unfinished seal"));
            }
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
}

fn make_read_only(dir: &Path) -> io::Result<()> {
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
