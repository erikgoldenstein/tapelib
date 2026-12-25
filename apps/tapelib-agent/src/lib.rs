//! tapelib-agent: one carrier in, protection level out (J1, J2).
//!
//! - **Home**: the server is reachable → ingest there (source re-read, have-list, seal).
//! - **Travel**: it is not → ingest into every travel store (laptop disk, encrypted SSD), each
//!   verified and sealed; `TravelSafe` once copies on `numcopies` devices are sealed.
//! - **Sync**: sealed travel ingests go home oldest first (only missing contents travel),
//!   and the travel copies are reported as verifications of the agent's own locations.
//! - **Reclaim**: a travel ingest is removed only after home reports `SafeToFormat`.

pub mod config;
pub mod send;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use jiff::SignedDuration;
use serde::{Deserialize, Serialize};
use tapelib_api::Client;
use tapelib_core::event::{AgentClock, Method, Verification};
use tapelib_core::id::{ContentId, CopyId, IngestId};
use tapelib_core::protection::{FailureDomain, Level, Location, Policy};
use tapelib_core::wire::ReclaimBody;
use tapelib_ingest::Target;
use tapelib_ports::{NoImmutability, Source, SystemClock};
use tapelib_store::{Archive, Config as StoreConfig};

pub use config::Config;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Ingest(#[from] tapelib_ingest::Error),
    #[error(transparent)]
    Store(#[from] tapelib_store::Error),
    #[error(transparent)]
    Catalog(#[from] tapelib_catalog::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// What happened to one carrier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub mode: String,
    pub level: Level,
    /// Where it was sealed: `home` or the travel store IDs.
    pub sealed_at: Vec<String>,
    pub ingests: Vec<String>,
    pub new_files: u64,
    pub files: u64,
    pub problems: Vec<String>,
}

/// Synced travel ingests: travel ingest → home ingest.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SyncMap {
    synced: BTreeMap<String, String>,
    /// Manifest key (paths and contents) → home ingest: the same carrier sealed in two
    /// travel stores goes home once.
    #[serde(default)]
    by_manifest: BTreeMap<String, String>,
    /// Travel ingests (`<location>:<ingest_id>`) whose removal has been acknowledged by home.
    #[serde(default)]
    reclaimed_acked: BTreeSet<String>,
    /// Persistent physical copy incarnation IDs (`<location>:<content_id>` → `CopyId`, ADR 0017).
    #[serde(default)]
    copy_ids: BTreeMap<String, CopyId>,
    /// Pending reclaim authorization IDs (`<location>:<ingest_id>` → `CopyId`) for idempotent retries.
    #[serde(default)]
    reclaim_auth_ids: BTreeMap<String, CopyId>,
}

fn manifest_key(m: &tapelib_core::ingest::Manifest) -> String {
    let mut h = blake3::Hasher::new();
    let mut files: Vec<_> = m
        .files
        .iter()
        .map(|f| (f.path.clone(), f.content.map(|c| c.to_string())))
        .collect();
    files.sort();
    for (p, c) in files {
        h.update(&(p.len() as u64).to_le_bytes());
        h.update(&p);
        h.update(c.unwrap_or_default().as_bytes());
        h.update(b"\n");
    }
    h.finalize().to_hex().to_string()
}

pub struct Agent {
    pub cfg: Config,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("name", &self.cfg.name)
            .finish()
    }
}

/// Whether `root` lives inside a mounted gocryptfs vault (D6). The store's folder need not
/// exist yet (a fresh vault): its nearest existing ancestor decides.
pub fn inside_gocryptfs(root: &Path) -> bool {
    let mut p = root;
    let resolved = loop {
        match std::fs::canonicalize(p) {
            Ok(r) => break r,
            Err(_) => match p.parent() {
                Some(up) if !up.as_os_str().is_empty() => p = up,
                _ => return false,
            },
        }
    };
    std::fs::read_to_string("/proc/self/mountinfo")
        .is_ok_and(|m| holding_fstype(&m, &resolved).as_deref() == Some("fuse.gocryptfs"))
}

/// The filesystem type of the mount that holds `path` (an absolute, resolved path): the one
/// with the longest mountpoint above it, the later one where a mount covers another.
fn holding_fstype(mountinfo: &str, path: &Path) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for l in mountinfo.lines() {
        let mut parts = l.split(" - ");
        let left = parts.next().unwrap_or("");
        let Some(fstype) = parts.next().and_then(|r| r.split(' ').next()) else {
            continue;
        };
        let Some(mp) = left.split(' ').nth(4) else {
            continue;
        };
        let mp = unescape_mountinfo(mp);
        if path.starts_with(&mp) {
            let depth = Path::new(&mp).components().count();
            if best.as_ref().is_none_or(|(d, _)| depth >= *d) {
                best = Some((depth, fstype.to_owned()));
            }
        }
    }
    best.map(|(_, t)| t)
}

/// mountinfo writes space, tab, newline and backslash as `\ooo` octal escapes.
fn unescape_mountinfo(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Agent {
    #[must_use]
    pub fn new(cfg: Config) -> Self {
        Self { cfg }
    }

    fn agent_clock(&self) -> AgentClock {
        AgentClock {
            agent: self.cfg.name.clone(),
            synchronized: None,
            offset_ms: None,
        }
    }

    /// The server client, if configured and reachable now.
    pub fn home(&self) -> Option<Client> {
        let s = self.cfg.server.as_ref()?;
        let c = Client::new(&s.url, &s.ca, &s.cert, &s.key).ok()?;
        c.health().ok().map(|_| c)
    }

    fn travel_archive(&self, t: &config::TravelStore) -> Result<Archive> {
        if t.encryption == "gocryptfs" && !inside_gocryptfs(&t.root) {
            return Err(Error::Other(format!(
                "travel store {} must be inside a mounted gocryptfs vault (D6)",
                t.id
            )));
        }
        Ok(Archive::open(
            StoreConfig {
                root: t.root.clone(),
                location: Location {
                    id: t.id.clone(),
                    device: t.device.clone(),
                    domain: FailureDomain::Travel,
                    max_age: SignedDuration::from_hours(24 * t.max_age_days),
                },
                store_kind: "travel".into(),
                actor: format!("tapelib-agent@{}", self.cfg.name),
                policy: Policy {
                    numcopies: self.cfg.numcopies,
                },
            },
            Box::new(NoImmutability),
            Arc::new(SystemClock),
        )?)
    }

    /// Home ingests begun and not sealed yet, by carrier: a retry (after a dropped link, a
    /// yanked card, a crash of either side) continues the same ingest, and its uploads continue
    /// at the bytes the server already has, instead of starting over.
    fn inflight(&self) -> BTreeMap<String, IngestId> {
        std::fs::read(self.cfg.state_dir.join("inflight.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save_inflight(&self, m: &BTreeMap<String, IngestId>) -> Result<()> {
        tapelib_io::durable::create_dir_all_durable(&self.cfg.state_dir)
            .map_err(|e| Error::Other(e.to_string()))?;
        tapelib_io::durable::write_durable(
            &self.cfg.state_dir,
            "inflight.json",
            &serde_json::to_vec_pretty(m).map_err(|e| Error::Other(e.to_string()))?,
        )
        .map_err(|e| Error::Other(e.to_string()))
    }

    /// Continues this carrier's open ingest at home, or begins one.
    fn ingest_home(
        &self,
        c: &mut Client,
        source: &dyn Source,
    ) -> Result<tapelib_core::wire::Sealed> {
        let key = serde_json::to_string(&(source.kind(), source.facts()))
            .map_err(|e| Error::Other(e.to_string()))?;
        let mut inflight = self.inflight();
        if let Some(&id) = inflight.get(&key) {
            let open = c
                .state(id)?
                .is_some_and(|s| !matches!(s.as_str(), "sealed" | "failed" | "reclaimed"));
            if open {
                match tapelib_ingest::resume(c, id, source) {
                    Ok(s) => {
                        inflight.remove(&key);
                        self.save_inflight(&inflight)?;
                        return Ok(s);
                    }
                    // Unreachable again: keep the ingest for the next try.
                    Err(e) if self.home().is_none() => return Err(e.into()),
                    // The carrier is not what was begun (another card without an ID), or the
                    // server refused to continue: begin afresh.
                    Err(e) => eprintln!("tapelib-agent: cannot resume {id}: {e}; beginning anew"),
                }
            }
        }
        let id = c.begin(
            source.kind(),
            source.facts(),
            self.agent_clock(),
            source.read_only(),
        )?;
        inflight.insert(key.clone(), id);
        self.save_inflight(&inflight)?;
        let s = tapelib_ingest::resume(c, id, source)?;
        inflight.remove(&key);
        self.save_inflight(&inflight)?;
        Ok(s)
    }

    /// Ingests one carrier: home if reachable, else travel.
    pub fn ingest(&self, source: &dyn Source) -> Result<Outcome> {
        if let Some(mut c) = self.home() {
            let s = self.ingest_home(&mut c, source)?;
            return Ok(Outcome {
                mode: "home".into(),
                level: s.level,
                sealed_at: vec!["home".into()],
                ingests: vec![s.ingest.to_string()],
                new_files: s.report.new_files,
                files: s.report.files,
                problems: s.report.unreadable.clone(),
            });
        }
        self.ingest_travel(source)
    }

    /// Travel mode: every available travel store gets its own verified, sealed copy.
    pub fn ingest_travel(&self, source: &dyn Source) -> Result<Outcome> {
        let mut problems = Vec::new();
        let mut archives = Vec::new();
        for t in &self.cfg.travel {
            match self.travel_archive(t) {
                Ok(a) => archives.push((t.clone(), a)),
                Err(e) => problems.push(format!("{}: {e}", t.id)),
            }
        }
        if archives.is_empty() {
            return Err(Error::Other(format!(
                "home unreachable and no travel store available: {problems:?}"
            )));
        }
        // An earlier attempt at this carrier that never sealed (a store pulled mid-ingest):
        // resume it on that store, as home mode does. One that cannot be resumed (another card
        // with the same facts) is closed, so its staged objects are freed at the next seal.
        let facts = source.facts();
        let mut sealed = Vec::new();
        let mut done = Vec::new();
        let mut fresh = Vec::new();
        for (t, mut a) in archives {
            let stale: Vec<IngestId> = a
                .open_ingests()
                .into_iter()
                .map(|(id, _)| id)
                .filter(|id| a.carrier_of(*id).is_ok_and(|c| c == facts))
                .collect();
            let mut resumed = None;
            for id in stale {
                if resumed.is_none() {
                    match tapelib_ingest::resume(&mut a, id, source) {
                        Ok(s) => {
                            resumed = Some(s);
                            continue;
                        }
                        Err(e) => {
                            eprintln!(
                                "tapelib-agent: {}: cannot resume {id}: {e}; beginning anew",
                                t.id
                            );
                        }
                    }
                }
                let _ = a.fail(
                    id,
                    &tapelib_core::ingest::Failure {
                        reason: "superseded by a new ingest of the same carrier".into(),
                        resumable: false,
                        paths: vec![],
                    },
                );
            }
            match resumed {
                Some(s) => {
                    sealed.push(s);
                    done.push(t);
                }
                None => fresh.push((t, a)),
            }
        }
        if !fresh.is_empty() {
            let mut targets: Vec<&mut dyn Target> = fresh
                .iter_mut()
                .map(|(_, a)| a as &mut dyn Target)
                .collect();
            sealed.extend(tapelib_ingest::ingest(
                &mut targets,
                source,
                &self.agent_clock(),
            )?);
            done.extend(fresh.into_iter().map(|(t, _)| t));
        }
        let devices: std::collections::BTreeSet<&str> =
            done.iter().map(|t| t.device.as_str()).collect();
        let level = if devices.len() >= self.cfg.numcopies.max(1) {
            Level::TravelSafe
        } else {
            Level::Ingested
        };
        Ok(Outcome {
            mode: "travel".into(),
            level,
            sealed_at: done.iter().map(|t| t.id.clone()).collect(),
            ingests: sealed.iter().map(|s| s.ingest.to_string()).collect(),
            new_files: sealed.first().map_or(0, |s| s.report.new_files),
            files: sealed.first().map_or(0, |s| s.report.files),
            problems,
        })
    }

    fn sync_map(&self) -> SyncMap {
        std::fs::read(self.cfg.state_dir.join("sync.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save_sync_map(&self, m: &SyncMap) -> Result<()> {
        tapelib_io::durable::create_dir_all_durable(&self.cfg.state_dir)
            .map_err(|e| Error::Other(e.to_string()))?;
        tapelib_io::durable::write_durable(
            &self.cfg.state_dir,
            "sync.json",
            &serde_json::to_vec_pretty(m).map_err(|e| Error::Other(e.to_string()))?,
        )
        .map_err(|e| Error::Other(e.to_string()))
    }

    /// Sends every sealed travel ingest home that is not there yet, oldest first, and reports
    /// the travel copies. Returns the home ingests created.
    pub fn sync(&self) -> Result<Vec<String>> {
        let mut home = self
            .home()
            .ok_or_else(|| Error::Other("home is not reachable".into()))?;
        let mut map = self.sync_map();
        let mut done = Vec::new();
        for t in &self.cfg.travel {
            let Ok(mut a) = self.travel_archive(t) else {
                continue;
            };
            let mut rows: Vec<_> = a
                .catalog()
                .ingests()?
                .into_iter()
                .filter(|r| r.state == "sealed")
                .collect();
            rows.sort_by(|x, y| x.id.cmp(&y.id));
            for r in rows {
                let id: IngestId =
                    r.id.parse()
                        .map_err(|_| Error::Other(format!("bad ingest id {}", r.id)))?;
                let manifest = a.catalog().manifest(id)?;
                let contents: Vec<ContentId> =
                    manifest.files.iter().filter_map(|f| f.content).collect();
                let key = manifest_key(&manifest);
                if !map.synced.contains_key(&r.id)
                    && let Some(h) = map.by_manifest.get(&key).cloned()
                {
                    map.synced.insert(r.id.clone(), h);
                    self.save_sync_map(&map)?;
                }
                if !map.synced.contains_key(&r.id) {
                    let src = a.sealed_source(id, "travel")?;
                    let s = tapelib_ingest::ingest(
                        &mut [&mut home as &mut dyn Target],
                        &src,
                        &self.agent_clock(),
                    )?
                    .remove(0);
                    map.synced.insert(r.id.clone(), s.ingest.to_string());
                    map.by_manifest.insert(key.clone(), s.ingest.to_string());
                    self.save_sync_map(&map)?;
                    done.push(s.ingest.to_string());
                }
                // Verify travel files on disk uncached before vouching for them to home:
                // missing or corrupt files must be reported as failed, never silently renewed.
                // Each `(travel_location, content)` carries a persistent `CopyId` (ADR 0017, I5)
                // so delayed sync reports can never reactivate a retired travel copy.
                let unique: std::collections::BTreeSet<ContentId> =
                    contents.iter().copied().collect();
                let mut map_dirty = false;
                let mut checks: Vec<(ContentId, CopyId, bool, bool)> = Vec::new();
                for c in unique {
                    let ckey = format!("{}:{c}", t.id);
                    let copy_id = *map.copy_ids.entry(ckey).or_insert_with(|| {
                        map_dirty = true;
                        CopyId::new(jiff::Timestamp::now())
                    });
                    let mut uncached = true;
                    let verified_ok = a.content_path(c)?.is_some_and(|p| {
                        tapelib_io::hash_uncached(&p).is_ok_and(|r| {
                            uncached &= r.is_guaranteed();
                            r.digests.id == c
                        })
                    });
                    checks.push((c, copy_id, verified_ok, uncached));
                }
                if map_dirty {
                    self.save_sync_map(&map)?;
                }
                let tool = format!("tapelib-agent {}", env!("CARGO_PKG_VERSION"));
                for (c, copy_id, verified_ok, uncached) in checks {
                    let (ok, failed) = if verified_ok {
                        (vec![c], vec![])
                    } else {
                        (vec![], vec![c])
                    };
                    let v = Verification {
                        location: t.id.clone(),
                        method: Method::Full,
                        ok,
                        failed,
                        tool: tool.clone(),
                        uncached,
                        copy_id: Some(copy_id),
                        generation: None,
                    };
                    let _ = a.record_verification(&v);
                    let _ = home.report_verification(&v);
                }
            }
        }
        Ok(done)
    }

    /// Removes travel ingests whose home copy is at `SafeToFormat` or better.
    ///
    /// Safety ordering:
    /// 1. First reconciles any already-`reclaimed` travel ingests whose withdrawal was not yet
    ///    acknowledged by home (recovering from an earlier crash or dropped connection before
    ///    considering any other travel store).
    /// 2. For each eligible sealed ingest, withdraws the travel location at home **before**
    ///    deleting local bytes so a crash or link drop can never leave home counting a deleted copy.
    pub fn reclaim(&self) -> Result<Vec<String>> {
        let home = self
            .home()
            .ok_or_else(|| Error::Other("home is not reachable: nothing is reclaimed".into()))?;
        let mut map = self.sync_map();
        let mut out = Vec::new();

        // Pass 1: re-send withdrawals to home for any travel ingest already marked `reclaimed`
        // whose home acknowledgement was not recorded yet, BEFORE checking any other travel store.
        for t in &self.cfg.travel {
            let Ok(a) = self.travel_archive(t) else {
                continue;
            };
            let still_held: BTreeSet<ContentId> = a
                .catalog()
                .sealed_contents()?
                .into_iter()
                .map(|(c, _)| c)
                .collect();
            for r in a
                .catalog()
                .ingests()?
                .into_iter()
                .filter(|r| r.state == "reclaimed")
            {
                let ack_key = format!("{}:{}", t.id, r.id);
                if map.reclaimed_acked.contains(&ack_key) {
                    continue;
                }
                let Ok(id) = r.id.parse::<IngestId>() else {
                    continue;
                };
                let withdraw: Vec<ContentId> = a
                    .catalog()
                    .manifest(id)?
                    .files
                    .iter()
                    .filter_map(|f| f.content)
                    .filter(|c| !still_held.contains(c))
                    .collect();
                if !withdraw.is_empty() {
                    home.try_reclaim(&ReclaimBody {
                        location: t.id.clone(),
                        contents: withdraw.clone(),
                        authorization_id: map.reclaim_auth_ids.get(&ack_key).copied(),
                        reason: "reclaim-gone".into(),
                        tool: format!("tapelib-agent {}", env!("CARGO_PKG_VERSION")),
                    })?;
                    for c in &withdraw {
                        map.copy_ids.remove(&format!("{}:{c}", t.id));
                    }
                }
                map.reclaim_auth_ids.remove(&ack_key);
                map.reclaimed_acked.insert(ack_key);
                self.save_sync_map(&map)?;
            }
        }

        // Pass 2: withdraw at home FIRST, then reclaim & delete locally.
        for t in &self.cfg.travel {
            let Ok(mut a) = self.travel_archive(t) else {
                continue;
            };
            let mut rows: Vec<_> = a
                .catalog()
                .ingests()?
                .into_iter()
                .filter(|r| r.state == "sealed")
                .collect();
            // Newest first: a later ingest of the same card refers to the earlier one's contents
            // (IDs are time-ordered), so it has to go before the earlier one can.
            rows.sort_by(|x, y| y.id.cmp(&x.id));
            for r in rows {
                let Some(h) = map.synced.get(&r.id) else {
                    continue;
                };
                let Ok(hid) = h.parse::<IngestId>() else {
                    continue;
                };
                let id: IngestId = r.id.parse().map_err(|_| Error::Other("bad id".into()))?;
                // Check local reference constraints BEFORE withdrawing at home so we never
                // withdraw an ingest that another sealed ingest in this travel store still needs.
                if !a.can_reclaim(id)? {
                    eprintln!(
                        "tapelib-agent: kept {}: another sealed ingest still references its contents",
                        r.id
                    );
                    continue;
                }
                // Ask home for the protection level WITHOUT counting this travel store, so
                // reclaiming can never drop an ingest below SafeToFormat (e.g. down to 1 copy).
                let level = home
                    .status_excluding(hid, &t.id)?
                    .level
                    .unwrap_or(Level::None);
                if level < Level::SafeToFormat {
                    continue;
                }
                // Only withdraw contents whose holder in this travel store is `id` (contents held
                // by an earlier still-sealed ingest remain on this store until that ingest reclaims).
                let mut withdraw: Vec<ContentId> = Vec::new();
                for f in a.catalog().manifest(id)?.files {
                    if let Some(c) = f.content
                        && a.catalog().holder(c)?.is_some_and(|h| h.ingest == id)
                        && !withdraw.contains(&c)
                    {
                        withdraw.push(c);
                    }
                }
                // Atomically check and withdraw at home FIRST via typed `POST /v1/reclaim` so
                // neither a crash/link drop nor another concurrent agent reclaiming simultaneously
                // can drop any content below `SafeToFormat`. If home refuses with 409 Conflict,
                // keep the local copy intact.
                let ack_key = format!("{}:{}", t.id, r.id);
                if !withdraw.is_empty() {
                    let auth_id = *map
                        .reclaim_auth_ids
                        .entry(ack_key.clone())
                        .or_insert_with(|| CopyId::new(jiff::Timestamp::now()));
                    self.save_sync_map(&map)?;
                    let decision = home.try_reclaim(&ReclaimBody {
                        location: t.id.clone(),
                        contents: withdraw.clone(),
                        authorization_id: Some(auth_id),
                        reason: "reclaim".into(),
                        tool: format!("tapelib-agent {}", env!("CARGO_PKG_VERSION")),
                    })?;
                    if decision.is_none() {
                        continue;
                    }
                }
                a.reclaim(id, Some(hid), level)?;
                for c in &withdraw {
                    map.copy_ids.remove(&format!("{}:{c}", t.id));
                }
                map.reclaim_auth_ids.remove(&ack_key);
                map.reclaimed_acked.insert(ack_key);
                self.save_sync_map(&map)?;
                out.push(format!("{}: {}", t.id, r.id));
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod mount_tests {
    use super::holding_fstype;
    use std::path::Path;

    const M: &str = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
40 22 0:50 / /mnt/vault rw,nosuid,nodev shared:20 - fuse.gocryptfs /mnt/ssd/vault rw,user_id=0
41 40 0:51 / /mnt/vault/plain rw shared:21 - tmpfs tmpfs rw
42 22 0:52 / /mnt/my\\040vault rw shared:22 - fuse.gocryptfs /mnt/ssd/v2 rw,user_id=0
";

    fn t(p: &str) -> Option<String> {
        holding_fstype(M, Path::new(p))
    }

    #[test]
    fn the_deepest_mount_decides() {
        assert_eq!(t("/mnt/vault/tapelib").as_deref(), Some("fuse.gocryptfs"));
        assert_eq!(t("/mnt/vault").as_deref(), Some("fuse.gocryptfs"));
        // Another filesystem mounted inside the vault is not encrypted by it.
        assert_eq!(t("/mnt/vault/plain/tapelib").as_deref(), Some("tmpfs"));
        // A sibling whose name merely starts the same is not inside.
        assert_eq!(t("/mnt/vaultx/tapelib").as_deref(), Some("ext4"));
        assert_eq!(t("/home").as_deref(), Some("ext4"));
    }

    #[test]
    fn escaped_mountpoints_are_matched() {
        assert_eq!(
            t("/mnt/my vault/tapelib").as_deref(),
            Some("fuse.gocryptfs")
        );
    }
}
