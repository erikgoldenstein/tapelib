//! Fixity (J6, D5): checks that keep verifications current and catch damage.
//!
//! - **Seal check** (daily, cheap): every sealed file is still the same inode with the size and
//!   mtime recorded at seal (`fixity/baseline/<ingest-dir>.json`), and on ZFS the held seal
//!   snapshot still exists. Not ctime: hard links from staging change it legitimately. Content
//!   changes that keep size and mtime are the full pass's and ZFS checksums' job.
//! - **Full pass** (incremental): re-hash from the medium, oldest verification first, paced so
//!   that everything is covered within the configured period.
//! - **Sample** (daily): a random per-mille of all contents, re-hashed.
//!
//! Results are journal `verification` events (re-hashes) and one `fixity.sweep` summary per
//! seal check (its size does not grow with the archive); each run also writes `fixity/runs/<time>.json`
//! and refreshes `fixity/hashlist.b3` (`b3sum -c` from the archive root).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use tapelib_core::event::{Method, Sweep, Verification, kind, sweep_digest};
use tapelib_core::id::ContentId;
use tapelib_io::durable::{create_dir_all_durable, write_durable};
use tapelib_io::hash_uncached;

use crate::{Archive, Error, Result, io_at};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub full_period: SignedDuration,
    pub sample_per_mille: u32,
    /// Upper bound of bytes re-hashed per run.
    pub budget_bytes: u64,
    /// How often runs happen (pacing of the full pass).
    pub interval: SignedDuration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            full_period: SignedDuration::from_hours(24 * 365),
            sample_per_mille: 1,
            budget_bytes: 50 << 30,
            interval: SignedDuration::from_hours(24),
        }
    }
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOptions {
    #[serde(default)]
    pub seal_check: bool,
    #[serde(default)]
    pub full: bool,
    #[serde(default)]
    pub sample: bool,
    /// Re-hash everything now, ignoring pacing and budget (drills, `tapelib verify --all`).
    #[serde(default)]
    pub everything: bool,
}

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReport {
    pub at: String,
    pub seal_checked: usize,
    pub rehashed: usize,
    pub bytes: u64,
    pub failed: Vec<(ContentId, String)>,
    /// Sealed files whose stat changed since the seal, whose baseline is missing, or whose
    /// ZFS snapshot is gone: the seal was breached. Their bytes were re-hashed in the same run
    /// (a bad copy is in `failed`); this list is the alarm either way.
    #[serde(default)]
    pub seal_changed: Vec<(ContentId, String)>,
    /// Contents never verified here or overdue for a full re-hash after this run.
    pub overdue: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stat {
    size: u64,
    mtime: i64,
    mtime_ns: i64,
    ino: u64,
}

fn stat(p: &Path) -> std::io::Result<Stat> {
    let m = fs::symlink_metadata(p)?;
    Ok(Stat {
        size: m.len(),
        mtime: m.mtime(),
        mtime_ns: m.mtime_nsec(),
        ino: m.ino(),
    })
}

impl Archive {
    /// Where a sealed content's bytes are.
    pub fn content_path(&self, c: ContentId) -> Result<Option<PathBuf>> {
        Ok(self.catalog.holder(c)?.map(|h| {
            self.originals()
                .join(&h.dir)
                .join("files")
                .join(std::ffi::OsStr::from_bytes(&h.path))
        }))
    }

    fn baseline_path(&self, dir: &str) -> PathBuf {
        self.fixity_dir()
            .join("baseline")
            .join(format!("{}.json", dir.replace('/', "_")))
    }

    /// Records the stat baseline of a sealed ingest directory (at seal). Rewritten only for
    /// the ingest a repair touched.
    pub(crate) fn write_baseline(&self, rel_dir: &str) -> Result<()> {
        let files = self.originals().join(rel_dir).join("files");
        let mut out: BTreeMap<String, Stat> = BTreeMap::new();
        let mut stack = vec![files.clone()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).map_err(io_at(&d))?.flatten() {
                let p = e.path();
                if e.file_type().map_err(io_at(&p))?.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p
                        .strip_prefix(&files)
                        .unwrap_or(&p)
                        .to_string_lossy()
                        .into_owned();
                    out.insert(rel, stat(&p).map_err(io_at(&p))?);
                }
            }
        }
        let b = self.baseline_path(rel_dir);
        let parent = b.parent().unwrap_or(&b).to_owned();
        create_dir_all_durable(&parent).map_err(io_at(&parent))?;
        let name = b
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        write_durable(
            &parent,
            &name,
            &serde_json::to_vec(&out).map_err(tapelib_journal::Error::Payload)?,
        )
        .map_err(io_at(&b))
    }

    /// Finishes what a crash between the seal event and its follow-up skipped: the stat
    /// baseline (staging cleanup and the hash list follow in recovery). The baseline is written
    /// only after the files re-hash correctly, so it never vouches for bytes nobody read.
    pub(crate) fn finish_sealed(&mut self, rel_dir: &str) -> Result<()> {
        if self.baseline_path(rel_dir).exists() {
            return Ok(());
        }
        let ids: Vec<ContentId> = self
            .catalog
            .sealed_contents()?
            .into_iter()
            .filter(|(_, h)| h.dir == rel_dir)
            .map(|(c, _)| c)
            .collect();
        let (ok, failed, _, uncached) = self.rehash(&ids)?;
        let good = failed.is_empty();
        self.record_verification(&Verification {
            location: self.cfg.location.id.clone(),
            method: Method::Full,
            ok,
            failed: failed.iter().map(|f| f.0).collect(),
            tool: format!("tapelib-store {} recovery", env!("CARGO_PKG_VERSION")),
            uncached,
        })?;
        if good {
            self.write_baseline(rel_dir)?;
            if let Err(e) = self.export_hash_list() {
                self.recovery_notes
                    .push(format!("hash-list export after recovery: {e}"));
            }
            self.recovery_notes
                .push(format!("{rel_dir}: finished an interrupted seal follow-up"));
        } else {
            self.recovery_notes.push(format!(
                "{rel_dir}: files differ after an interrupted seal follow-up: {failed:?}"
            ));
        }
        Ok(())
    }

    /// Seal check of every sealed ingest: unchanged stat and, on ZFS, the snapshot is there.
    fn seal_check(&mut self) -> Result<(Vec<ContentId>, Vec<(ContentId, String)>)> {
        let mut ok = Vec::new();
        let mut failed = Vec::new();
        let rows: Vec<_> = self
            .catalog
            .ingests()?
            .into_iter()
            .filter(|r| r.state == "sealed")
            .collect();
        let contents = self.catalog.sealed_contents()?;
        let mut by_ingest: BTreeMap<String, Vec<(ContentId, Vec<u8>)>> = BTreeMap::new();
        for (c, h) in contents {
            by_ingest
                .entry(h.ingest.to_string())
                .or_default()
                .push((c, h.path));
        }
        for r in rows {
            let Some(dir) = r.dir else { continue };
            let Some(list) = by_ingest.get(&r.id) else {
                continue;
            };
            let baseline: Option<BTreeMap<String, Stat>> = fs::read(self.baseline_path(&dir))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok());
            let snapshot_ok = match self.snapshot_of(&r.id)? {
                Some(snap) => self
                    .originals()
                    .join(".zfs/snapshot")
                    .join(snap.rsplit('@').next().unwrap_or(""))
                    .is_dir(),
                None => true,
            };
            for (c, path) in list {
                let rel = String::from_utf8_lossy(path).into_owned();
                let p = self
                    .originals()
                    .join(&dir)
                    .join("files")
                    .join(std::ffi::OsStr::from_bytes(path));
                let now = stat(&p).ok();
                let same = baseline
                    .as_ref()
                    .and_then(|b| b.get(&rel))
                    .is_some_and(|b| now.as_ref() == Some(b));
                if same && snapshot_ok {
                    ok.push(*c);
                } else {
                    failed.push((*c, p.display().to_string()));
                }
            }
        }
        Ok((ok, failed))
    }

    fn snapshot_of(&self, ingest: &str) -> Result<Option<String>> {
        Ok(self
            .catalog
            .connection()
            .query_row(
                "SELECT snapshot FROM ingests WHERE id = ?1",
                [ingest],
                |r| r.get::<_, Option<String>>(0),
            )
            .map_err(tapelib_catalog::Error::from)?)
    }

    fn rehash(
        &self,
        list: &[ContentId],
    ) -> Result<(Vec<ContentId>, Vec<(ContentId, String)>, u64, bool)> {
        let (mut ok, mut failed, mut bytes, mut uncached) = (Vec::new(), Vec::new(), 0u64, true);
        for c in list {
            let Some(p) = self.content_path(*c)? else {
                continue;
            };
            match hash_uncached(&p) {
                Ok(r) if r.digests.id == *c => {
                    uncached &= r.is_guaranteed();
                    ok.push(*c);
                }
                Ok(r) => failed.push((*c, format!("{}: hashes to {}", p.display(), r.digests.id))),
                Err(e) => failed.push((*c, format!("{}: {e}", p.display()))),
            }
            bytes += c.size;
        }
        Ok((ok, failed, bytes, uncached))
    }

    /// One fixity run.
    pub fn fixity(&mut self, policy: &Policy, o: &RunOptions) -> Result<RunReport> {
        let now = self.now();
        let loc = self.cfg.location.id.clone();
        let tool = format!("tapelib-store {}", env!("CARGO_PKG_VERSION"));
        let mut report = RunReport {
            at: now.to_string(),
            ..RunReport::default()
        };
        let all: Vec<(ContentId, u64)> = self
            .catalog
            .sealed_contents()?
            .into_iter()
            .map(|(c, _)| (c, c.size))
            .collect();

        // Contents re-hashed in this run are not re-hashed or sampled again in it.
        let mut done: std::collections::BTreeSet<ContentId> = std::collections::BTreeSet::new();
        if o.seal_check {
            let (ok, suspect) = self.seal_check()?;
            report.seal_checked = ok.len() + suspect.len();
            // Unchanged files renew currency without being read. One summary entry: listing
            // every content each run would grow the journal with the archive times the runs.
            let ok_set: std::collections::BTreeSet<ContentId> = ok.iter().copied().collect();
            let excluded: Vec<ContentId> = all
                .iter()
                .map(|(c, _)| *c)
                .filter(|c| !ok_set.contains(c))
                .collect();
            if !ok_set.is_empty() {
                self.record(
                    kind::SWEEP,
                    &Sweep {
                        location: loc.clone(),
                        covered: ok_set.len() as u64,
                        digest: sweep_digest(&ok_set),
                        excluded,
                        tool: format!("{tool} seal-check"),
                    },
                )?;
            }
            // A changed stat says nothing about the bytes: re-hash those files now and let
            // the bytes decide (a failure recorded for the stat alone would also outvote the
            // re-hash that proves the copy good). The breach itself is reported.
            if !suspect.is_empty() {
                let ids: Vec<ContentId> = suspect.iter().map(|s| s.0).collect();
                let (ok, failed, bytes, uncached) = self.rehash(&ids)?;
                report.rehashed += ok.len() + failed.len();
                report.bytes += bytes;
                report.failed.extend(failed.iter().cloned());
                self.record_verification(&Verification {
                    location: loc.clone(),
                    method: Method::Full,
                    ok,
                    failed: failed.iter().map(|f| f.0).collect(),
                    tool: format!("{tool} seal-check re-hash"),
                    uncached,
                })?;
                done.extend(ids);
                report.seal_changed = suspect;
            }
        }

        // Last full re-hash per content (method full/sample/read-back count as a hash).
        let hashed: BTreeMap<ContentId, Timestamp> = self.last_rehash(&loc)?;
        if o.full || o.everything {
            let mut due: Vec<(Option<Timestamp>, ContentId)> = all
                .iter()
                .filter(|(c, _)| !done.contains(c))
                .map(|(c, _)| (hashed.get(c).copied(), *c))
                .collect();
            due.sort();
            let total: u64 = all.iter().map(|a| a.1).sum();
            // Pace: cover `total` within `full_period`, in runs every `interval`.
            let paced = if policy.full_period.as_secs() > 0 {
                let share = u128::from(total)
                    * u128::try_from(policy.interval.as_secs().max(1)).unwrap_or(1)
                    / u128::try_from(policy.full_period.as_secs()).unwrap_or(1);
                u64::try_from(share).unwrap_or(u64::MAX).max(1)
            } else {
                total
            };
            let budget = if o.everything {
                u64::MAX
            } else {
                paced.min(policy.budget_bytes)
            };
            let mut pick = Vec::new();
            let mut sum = 0u64;
            for (t, c) in due {
                let overdue = t.is_none_or(|t| now.duration_since(t) >= policy.full_period);
                if !o.everything && !overdue && sum >= budget {
                    break;
                }
                if sum >= budget && !o.everything {
                    break;
                }
                pick.push(c);
                sum += c.size;
            }
            done.extend(pick.iter().copied());
            let (ok, failed, bytes, uncached) = self.rehash(&pick)?;
            report.rehashed += ok.len() + failed.len();
            report.bytes += bytes;
            report.failed.extend(failed.iter().cloned());
            self.record_verification(&Verification {
                location: loc.clone(),
                method: Method::Full,
                ok,
                failed: failed.iter().map(|f| f.0).collect(),
                tool: tool.clone(),
                uncached,
            })?;
        }
        let rest: Vec<_> = all.iter().filter(|(c, ..)| !done.contains(c)).collect();
        if o.sample && !rest.is_empty() {
            let n = (all.len() * policy.sample_per_mille as usize)
                .div_ceil(1000)
                .max(1);
            let mut pick = Vec::with_capacity(n);
            let mut seed = [0u8; 8];
            getrandom::fill(&mut seed).map_err(|e| Error::Io {
                path: "getrandom".into(),
                source: std::io::Error::other(e.to_string()),
            })?;
            let mut x = u64::from_le_bytes(seed) | 1;
            for _ in 0..n {
                // xorshift: uniform enough for picking a sample
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                pick.push(rest[usize::try_from(x % rest.len() as u64).unwrap_or(0)].0);
            }
            pick.sort();
            pick.dedup();
            let (ok, failed, bytes, uncached) = self.rehash(&pick)?;
            report.rehashed += ok.len() + failed.len();
            report.bytes += bytes;
            report.failed.extend(failed.iter().cloned());
            self.record_verification(&Verification {
                location: loc.clone(),
                method: Method::Sample,
                ok,
                failed: failed.iter().map(|f| f.0).collect(),
                tool,
                uncached,
            })?;
        }
        let hashed = self.last_rehash(&loc)?;
        report.overdue = all
            .iter()
            .filter(|(c, _)| {
                hashed
                    .get(c)
                    .is_none_or(|t| now.duration_since(*t) >= policy.full_period)
            })
            .count();

        let runs = self.fixity_dir().join("runs");
        create_dir_all_durable(&runs).map_err(io_at(&runs))?;
        let name = format!("{}.json", now.strftime("%Y%m%dT%H%M%S%.3fZ"));
        write_durable(
            &runs,
            &name,
            &serde_json::to_vec_pretty(&report).map_err(tapelib_journal::Error::Payload)?,
        )
        .map_err(io_at(&runs))?;
        self.export_hash_list()?;
        Ok(report)
    }

    fn last_rehash(&self, loc: &str) -> Result<BTreeMap<ContentId, Timestamp>> {
        let mut st = self
            .catalog
            .connection()
            .prepare("SELECT content, MAX(at) FROM verifications WHERE location = ?1 AND ok = 1 AND method IN ('\"full\"', '\"sample\"', '\"read-back\"', '\"drill\"') GROUP BY content")
            .map_err(tapelib_catalog::Error::from)?;
        let rows = st
            .query_map([loc], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(tapelib_catalog::Error::from)?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (c, at) = row.map_err(tapelib_catalog::Error::from)?;
            if let (Ok(c), Ok(at)) = (c.parse(), at.parse()) {
                out.insert(c, at);
            }
        }
        Ok(out)
    }

    /// `b3sum -c` list of every sealed content, paths relative to the archive root.
    pub fn hash_list(&self) -> Result<String> {
        let rows = self.catalog.sealed_contents()?;
        let paths: Vec<(String, ContentId)> = rows
            .iter()
            .map(|(c, h)| {
                (
                    format!(
                        "originals/{}/files/{}",
                        h.dir,
                        String::from_utf8_lossy(&h.path)
                    ),
                    *c,
                )
            })
            .collect();
        Ok(tapelib_mhl::b3sum_list(
            paths.iter().map(|(p, c)| (p.as_str(), c)),
        ))
    }

    /// Writes `fixity/hashlist.b3` (replicated with the archive; `b3sum -c` from the root).
    pub fn export_hash_list(&self) -> Result<PathBuf> {
        let list = self.hash_list()?;
        let dir = self.fixity_dir();
        write_durable(&dir, "hashlist.b3", list.as_bytes()).map_err(io_at(&dir))?;
        let ids = self
            .catalog
            .sealed_contents()?
            .iter()
            .fold(String::new(), |mut s, (c, h)| {
                use std::fmt::Write as _;
                let _ = writeln!(
                    s,
                    "{c}  originals/{}/files/{}",
                    h.dir,
                    String::from_utf8_lossy(&h.path)
                        .replace('\\', "\\\\")
                        .replace('\n', "\\n")
                );
                s
            });
        write_durable(&dir, "hashlist.ids", ids.as_bytes()).map_err(io_at(&dir))?;
        if let Some(key) = self.signing_key() {
            let comment = format!(
                "journal-seq {} location {}",
                self.journal_seq(),
                self.cfg.location.id
            );
            crate::sign::sign_file(key, &dir.join("hashlist.b3"), &comment)?;
            crate::sign::sign_file(key, &dir.join("hashlist.ids"), &comment)?;
            let public = crate::sign::public_of(key)?;
            write_durable(&dir, "hashlist.pub", public.as_bytes()).map_err(io_at(&dir))?;
        }
        Ok(dir.join("hashlist.b3"))
    }

    /// Replaces a damaged sealed file with a good copy from another location: the copy is
    /// hashed from its medium first, the replacement is written durably and re-read, and the
    /// repair is journaled as a verification.
    pub fn repair(&mut self, c: ContentId, good: &Path) -> Result<PathBuf> {
        let r = hash_uncached(good).map_err(io_at(good))?;
        if r.digests.id != c {
            return Err(Error::Mismatch {
                expected: c,
                got: r.digests.id,
            });
        }
        let target = self
            .content_path(c)?
            .ok_or_else(|| Error::BadPath(format!("{c} is not sealed here")))?;
        let dir = target.parent().unwrap_or(&target).to_owned();
        let part = dir.join(format!(".{c}.repair"));
        let _ = fs::remove_file(&part);
        fs::copy(good, &part).map_err(io_at(&part))?;
        fs::File::open(&part)
            .and_then(|f| f.sync_all())
            .map_err(io_at(&part))?;
        // Keep the recorded modification time (MHL compares it).
        let mtime = fs::metadata(&target).ok().and_then(|m| m.modified().ok());
        if let Some(t) = mtime {
            let _ = fs::File::options()
                .write(true)
                .open(&part)
                .and_then(|f| f.set_modified(t));
        }
        fs::rename(&part, &target).map_err(io_at(&target))?;
        tapelib_io::durable::fsync_dir(&dir).map_err(io_at(&dir))?;
        let back = hash_uncached(&target).map_err(io_at(&target))?;
        let ok = back.digests.id == c;
        self.record_verification(&Verification {
            location: self.cfg.location.id.clone(),
            method: Method::Full,
            ok: if ok { vec![c] } else { vec![] },
            failed: if ok { vec![] } else { vec![c] },
            tool: format!("tapelib-store {} repair", env!("CARGO_PKG_VERSION")),
            uncached: back.is_guaranteed(),
        })?;
        // The replacement is a new inode: refresh that ingest's seal-check baseline.
        if let Some(h) = self.catalog.holder(c)? {
            self.write_baseline(&h.dir)?;
        }
        if ok {
            Ok(target)
        } else {
            Err(Error::Mismatch {
                expected: c,
                got: back.digests.id,
            })
        }
    }
}
