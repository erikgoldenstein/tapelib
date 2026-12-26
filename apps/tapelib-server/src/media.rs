//! Isolated media inspection, full content metadata assembly, live transcoding streams, and SD
//! card session inference.
//!
//! `tapelib-server` never links GStreamer directly: both deep container inspection
//! (`tape inspect`) and live video transcoding/remuxing (`tape live-stream`) run in an
//! isolated child process with `kill_on_drop(true)`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use tapelib_core::event::Health as DecodeHealth;
use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::ingest::CarrierFacts;
use tapelib_core::protection::Level;
use tapelib_media::{MediaInspection, Probe};
use tapelib_organize::Clip;
use tapelib_organize::camera::{CameraInference, infer_file};
use tapelib_organize::cards::{
    CardFileFact, CardSession, IngestCardInput, UploadCardInference, UploadInferRequest,
    infer_cards, infer_upload,
};
use tapelib_organize::search::{SearchableClip, matches_clip_with_speech_mode, parse_query};
use tapelib_organize::tags::{TagSummary, build_tag_tree, normalize_tag, tag_matches};
use tapelib_store::{Archive, Error};
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::io::ReaderStream;

use crate::{ApiFailure, api_err};

const CAP_SETGID_BIT: u64 = 1 << 6;
const CAP_SETUID_BIT: u64 = 1 << 7;
const CAP_DROP_MASK: u64 = CAP_SETGID_BIT | CAP_SETUID_BIT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrivilegeDropEligibility {
    NotRoot,
    MissingCapabilities(u64),
    Allowed,
}

/// Inspects Linux `/proc/self/status` text to verify both effective UID 0 AND that `CapEff`
/// actually holds `CAP_SETGID` (bit 6) and `CAP_SETUID` (bit 7). Systemd 256+ strips
/// `CAP_SETUID` when `User=root` and `NoNewPrivileges=true` are combined, which otherwise makes
/// every `Command::uid` spawn fail with `EPERM (os error 1)`.
fn privilege_drop_eligibility(status: &str) -> PrivilegeDropEligibility {
    let is_root = status
        .lines()
        .find(|l| l.starts_with("Uid:"))
        .and_then(|l| l.split_whitespace().nth(2))
        .is_some_and(|euid| euid == "0");
    if !is_root {
        return PrivilegeDropEligibility::NotRoot;
    }
    let cap_eff = status
        .lines()
        .find(|l| l.starts_with("CapEff:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|hex| u64::from_str_radix(hex, 16).ok());
    match cap_eff {
        Some(mask) if (mask & CAP_DROP_MASK) == CAP_DROP_MASK => PrivilegeDropEligibility::Allowed,
        Some(mask) => PrivilegeDropEligibility::MissingCapabilities(mask),
        None => PrivilegeDropEligibility::MissingCapabilities(0),
    }
}

/// Unprivileged `(uid, gid)` to drop to for child media-decoding processes when `tapelib-server`
/// runs as root (e.g. for ZFS snapshot/hold management). Resolved once from `/etc/passwd` using
/// `TAPELIB_MEDIA_USER` (default `tapelib`) with zero extra dependencies.
fn media_drop_ids() -> Option<(u32, u32)> {
    static IDS: std::sync::OnceLock<Option<(u32, u32)>> = std::sync::OnceLock::new();
    *IDS.get_or_init(|| {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        match privilege_drop_eligibility(&status) {
            PrivilegeDropEligibility::NotRoot => return None,
            PrivilegeDropEligibility::MissingCapabilities(cap_eff) => {
                tracing::warn!(
                    "media subprocess privilege drop disabled: running as root without \
                     CAP_SETUID/CAP_SETGID (CapEff={cap_eff:016x}); remove explicit User=root \
                     alongside NoNewPrivileges=true in systemd unit to re-enable privilege drop"
                );
                return None;
            }
            PrivilegeDropEligibility::Allowed => {}
        }
        let target = std::env::var("TAPELIB_MEDIA_USER").unwrap_or_else(|_| "tapelib".into());
        if target.is_empty() || target == "root" {
            return None;
        }
        let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
        for line in passwd.lines() {
            let mut parts = line.split(':');
            let user = parts.next()?;
            if user == target {
                let _pw = parts.next()?;
                let uid = parts.next()?.parse::<u32>().ok()?;
                let gid = parts.next()?.parse::<u32>().ok()?;
                if uid != 0 {
                    tracing::info!(
                        "media subprocess privilege drop enabled: user={target} uid={uid} gid={gid}"
                    );
                    return Some((uid, gid));
                }
            }
        }
        None
    })
}

/// Returns a writable scratch `HOME` directory owned by `(uid, gid)` under `$TMPDIR` so dropped
/// media subprocesses never try to read/write `/root/.cache` (which is inaccessible under
/// `ProtectHome=true`).
fn media_scratch_home(uid: u32, gid: u32) -> &'static Path {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!(
            "tapelib-media-home-{}-{uid}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::os::unix::fs::chown(&dir, Some(uid), Some(gid));
        dir
    })
}

/// Checks whether `(uid, gid)` has search (`x`) permission on every ancestor directory of `path`
/// and read (`r`) permission on `path` itself. Returns `Err((offending_path, mode, owner_uid, owner_gid))`
/// when any path component would fail with `EACCES` after dropping privileges.
fn check_path_readable_by(
    path: &Path,
    uid: u32,
    gid: u32,
) -> Result<(), (PathBuf, u32, u32, u32)> {
    use std::os::unix::fs::MetadataExt as _;

    let can_access = |meta: &std::fs::Metadata, owner_bit: u32, group_bit: u32, other_bit: u32| {
        let mode = meta.mode();
        if meta.uid() == uid {
            mode & owner_bit != 0
        } else if meta.gid() == gid {
            mode & group_bit != 0
        } else {
            mode & other_bit != 0
        }
    };

    if let Ok(meta) = std::fs::metadata(path) {
        let (o, g, t) = if meta.is_dir() {
            (0o100, 0o010, 0o001)
        } else {
            (0o400, 0o040, 0o004)
        };
        if !can_access(&meta, o, g, t) {
            return Err((path.to_path_buf(), meta.mode() & 0o7777, meta.uid(), meta.gid()));
        }
    }

    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir.as_os_str().is_empty() {
            break;
        }
        if let Ok(meta) = std::fs::metadata(dir)
            && !can_access(&meta, 0o100, 0o010, 0o001)
        {
            return Err((dir.to_path_buf(), meta.mode() & 0o7777, meta.uid(), meta.gid()));
        }
        cur = dir.parent();
    }
    Ok(())
}

/// Builds a child `tape` media command, dropping root privileges to the unprivileged `tapelib`
/// user whenever the server runs as root with `CAP_SETUID`/`CAP_SETGID` and `input` (plus all
/// its ancestor directories) is readable/traversable by that user.
pub(crate) fn media_command_for(bin: &Path, input: &Path) -> Command {
    let mut cmd = Command::new(bin);
    if let Some((uid, gid)) = media_drop_ids() {
        match check_path_readable_by(input, uid, gid) {
            Ok(()) => {
                cmd.uid(uid).gid(gid);
                let home = media_scratch_home(uid, gid);
                cmd.env("HOME", home).env("XDG_CACHE_HOME", home);
            }
            Err((bad_path, mode, file_user, file_group)) => {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    tracing::warn!(
                        "skipping media subprocess privilege drop: {} (mode {:04o}, owner {}:{} \
                         is not accessible by media user uid={} gid={}); grant 0755 or group \
                         read/traverse permission on the archive path to re-enable privilege drop",
                        bad_path.display(),
                        mode,
                        file_user,
                        file_group,
                        uid,
                        gid,
                    );
                });
            }
        }
    }
    cmd
}

/// Hands ownership of a per-invocation scratch directory to the unprivileged media user when
/// privilege drop is active, so child `tape` decoders can write temp outputs there and nowhere
/// else.
pub(crate) fn chown_for_media(path: &Path) {
    if let Some((uid, gid)) = media_drop_ids() {
        let _ = std::os::unix::fs::chown(path, Some(uid), Some(gid));
    }
}

/// Cached on-demand preview sprite sheet (JPEG bytes + tile grid metadata).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SpriteMeta {
    #[serde(default)]
    pub version: u32,
    pub interval_s: f64,
    pub tile_width: u32,
    pub tile_height: u32,
    pub columns: u32,
    pub rows: u32,
    pub count: u32,
}

/// Versioned on-disk cache envelope for `MediaInspection` under `derived/inspect/v1/`.
const INSPECT_CACHE_SCHEMA: u32 = 1;
/// Short TTL for transient inspection failures so a 20s timeout never poisons a clip permanently.
const INSPECT_ERROR_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskInspectRecord {
    schema: u32,
    content: ContentId,
    media: MediaInspection,
}

#[derive(Debug, Clone)]
enum InspectCacheEntry {
    Ok(MediaInspection),
    Err(String, std::time::Instant),
}

type InspectWaiter = tokio::sync::watch::Receiver<Option<Result<MediaInspection, String>>>;

/// Runtime state for isolated media subprocesses: caches immutable `MediaInspection` (in-memory +
/// persistent `derived/inspect/v1/`), poster, and preview sprite JPEG results keyed by `ContentId`,
/// deduplicates concurrent cold inspections (single-flight), and caps concurrent transcode processes.
pub struct MediaRuntime {
    archive_root: Option<PathBuf>,
    inspect_cache: Mutex<BoundedCache<ContentId, InspectCacheEntry>>,
    inspect_flights: Mutex<HashMap<ContentId, InspectWaiter>>,
    inspect_permits: Arc<Semaphore>,
    poster_cache: Mutex<BoundedCache<(ContentId, Option<u32>, u32), Result<Bytes, String>>>,
    sprite_cache: Mutex<BoundedCache<(ContentId, u32, u32), Result<(Bytes, SpriteMeta), String>>>,
    scrub_cache: Mutex<BoundedCache<(ContentId, u32, u32), Vec<Bytes>>>,
    transcode_permits: Arc<Semaphore>,
    hls: crate::hls::HlsManager,
}

impl Default for MediaRuntime {
    fn default() -> Self {
        Self::new_inner(None)
    }
}

impl MediaRuntime {
    #[must_use]
    pub fn new(archive_root: PathBuf) -> Self {
        Self::new_inner(Some(archive_root))
    }

    fn new_inner(archive_root: Option<PathBuf>) -> Self {
        Self {
            archive_root,
            inspect_cache: Mutex::new(BoundedCache::new(4096)),
            inspect_flights: Mutex::new(HashMap::new()),
            inspect_permits: Arc::new(Semaphore::new(4)),
            poster_cache: Mutex::new(BoundedCache::new(256)),
            sprite_cache: Mutex::new(BoundedCache::new(128)),
            scrub_cache: Mutex::new(BoundedCache::new(96)),
            transcode_permits: Arc::new(Semaphore::new(4)),
            hls: crate::hls::HlsManager::default(),
        }
    }

    fn inspect_disk_path(&self, cid: ContentId) -> Option<PathBuf> {
        let root = self.archive_root.as_ref()?;
        let hex = cid.to_string();
        let prefix = &hex[..hex.len().min(2)];
        Some(
            root.join("derived")
                .join("inspect")
                .join("v1")
                .join(prefix)
                .join(format!("{hex}.json")),
        )
    }

    fn load_disk_inspect(&self, cid: ContentId) -> Option<MediaInspection> {
        let path = self.inspect_disk_path(cid)?;
        let bytes = std::fs::read(&path).ok()?;
        let rec: DiskInspectRecord = serde_json::from_slice(&bytes).ok()?;
        if rec.schema != INSPECT_CACHE_SCHEMA || rec.content != cid {
            return None;
        }
        Some(rec.media)
    }

    fn store_disk_inspect(&self, cid: ContentId, media: &MediaInspection) {
        let Some(path) = self.inspect_disk_path(cid) else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let rec = DiskInspectRecord {
            schema: INSPECT_CACHE_SCHEMA,
            content: cid,
            media: media.clone(),
        };
        let Ok(bytes) = serde_json::to_vec(&rec) else {
            return;
        };
        let tmp = parent.join(format!(".{cid}.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

impl std::fmt::Debug for MediaRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaRuntime").finish_non_exhaustive()
    }
}

impl MediaRuntime {
    pub fn hls(&self) -> &crate::hls::HlsManager {
        &self.hls
    }

    /// The one limit on concurrent transcode processes.
    pub fn transcode_permits(&self) -> Arc<Semaphore> {
        self.transcode_permits.clone()
    }

    /// Non-blocking cache peek (in-memory first, then fast disk cache). Never spawns GStreamer or
    /// waits for an in-flight inspection.
    pub fn peek_inspect(&self, cid: ContentId) -> Option<MediaInspection> {
        if let Some(res) = self.cached_inspect(cid) {
            return res.ok();
        }
        let disk = self.load_disk_inspect(cid)?;
        self.store_inspect(cid, Ok(disk.clone()));
        Some(disk)
    }

    fn cached_inspect(&self, cid: ContentId) -> Option<Result<MediaInspection, String>> {
        let g = self
            .inspect_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match g.get(&cid)? {
            InspectCacheEntry::Ok(m) => Some(Ok(m.clone())),
            InspectCacheEntry::Err(e, at) if at.elapsed() < INSPECT_ERROR_TTL => {
                Some(Err(e.clone()))
            }
            InspectCacheEntry::Err(_, _) => None,
        }
    }

    fn store_inspect(&self, cid: ContentId, res: Result<MediaInspection, String>) {
        let entry = match res {
            Ok(m) => InspectCacheEntry::Ok(m),
            Err(e) => InspectCacheEntry::Err(e, std::time::Instant::now()),
        };
        let mut g = self
            .inspect_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.insert(cid, entry);
    }

    fn cached_poster(&self, key: (ContentId, Option<u32>, u32)) -> Option<Result<Bytes, String>> {
        self.poster_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
    }

    fn store_poster(&self, key: (ContentId, Option<u32>, u32), res: Result<Bytes, String>) {
        let mut g = self
            .poster_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.insert(key, res);
    }

    fn cached_sprite(
        &self,
        key: (ContentId, u32, u32),
    ) -> Option<Result<(Bytes, SpriteMeta), String>> {
        self.sprite_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
    }

    fn store_sprite(&self, key: (ContentId, u32, u32), res: Result<(Bytes, SpriteMeta), String>) {
        let mut g = self
            .sprite_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.insert(key, res);
    }

    fn cached_scrub(&self, key: (ContentId, u32, u32)) -> Option<Vec<Bytes>> {
        self.scrub_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
    }

    fn store_scrub(&self, key: (ContentId, u32, u32), lines: Vec<Bytes>) {
        if lines.is_empty() {
            return;
        }
        let mut g = self
            .scrub_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.insert(key, lines);
    }
}

/// Locates the sibling `tape` CLI executable (wrapped with `GST_PLUGIN_SYSTEM_PATH_1_0` in
/// Nix builds), falling back to `TAPELIB_BIN` or `"tape"` on `PATH`.
pub fn tapelib_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("TAPELIB_BIN")
        && !p.is_empty()
    {
        let p = PathBuf::from(p);
        if p.is_dir() {
            return p.join("tape");
        }
        return p;
    }
    if let Ok(exe) = std::env::current_exe() {
        let sibling = exe.with_file_name("tape");
        if sibling.is_file() {
            return sibling;
        }
        // In `cargo test` (`target/debug/deps/api-...`), look one level up in `target/debug/tapelib`.
        if let Some(parent) = exe.parent().and_then(Path::parent) {
            let up = parent.join("tape");
            if up.is_file() {
                return up;
            }
        }
    }
    PathBuf::from("tape")
}

/// Runs `tape inspect <path>` in an isolated subprocess with single-flight deduplication and
/// persistent versioned disk caching under `derived/inspect/v1/`.
pub async fn inspect_isolated(
    rt: &Arc<MediaRuntime>,
    cid: ContentId,
    path: &Path,
) -> Result<MediaInspection, String> {
    if let Some(cached) = rt.cached_inspect(cid) {
        return cached;
    }
    if let Some(disk) = rt.load_disk_inspect(cid) {
        rt.store_inspect(cid, Ok(disk.clone()));
        return Ok(disk);
    }

    // Single-flight deduplication: if another caller (e.g. HLS or a second browser tab) is already
    // running `tape inspect` for this CID, await its broadcast result instead of spawning twice.
    let mut rx = {
        let mut flights = rt
            .inspect_flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = rt.cached_inspect(cid) {
            return cached;
        }
        if let Some(existing) = flights.get(&cid) {
            existing.clone()
        } else {
            let (tx, rx) = tokio::sync::watch::channel(None);
            flights.insert(cid, rx.clone());
            let rt_bg = rt.clone();
            let path_bg = path.to_path_buf();
            // Spawn detached so a disconnected HTTP waiter never cancels inspection for others.
            tokio::spawn(async move {
                let res = run_inspect_subprocess(&rt_bg, &path_bg).await;
                if let Ok(ref media) = res {
                    rt_bg.store_disk_inspect(cid, media);
                }
                rt_bg.store_inspect(cid, res.clone());
                {
                    let mut flights = rt_bg
                        .inspect_flights
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    flights.remove(&cid);
                }
                let _ = tx.send(Some(res));
            });
            rx
        }
    };

    loop {
        if let Some(res) = rx.borrow().clone() {
            return res;
        }
        if rx.changed().await.is_err() {
            return rt
                .cached_inspect(cid)
                .unwrap_or_else(|| Err("media inspection channel closed".into()));
        }
    }
}

async fn run_inspect_subprocess(rt: &MediaRuntime, path: &Path) -> Result<MediaInspection, String> {
    let _permit = rt
        .inspect_permits
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| "inspection pool unavailable".to_owned())?;
    let bin = tapelib_binary();
    let mut cmd = media_command_for(&bin, path);
    cmd.arg("inspect")
        .arg(path)
        .env("ORC_CODE", "backup")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let res = match tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            serde_json::from_slice::<MediaInspection>(&out.stdout)
                .map_err(|e| format!("bad inspect JSON: {e}"))
        }
        Ok(Ok(out)) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(if err.is_empty() {
                format!("tape inspect exited with {}", out.status)
            } else {
                err
            })
        }
        Ok(Err(e)) => Err(format!("could not spawn {}: {e}", bin.display())),
        Err(_) => Err("media inspection timed out".into()),
    };
    if let Err(ref e) = res {
        tracing::warn!("media inspect failed for {}: {e}", path.display());
    }
    res
}

/// Stream body that yields an initial pre-read chunk followed by the rest of a child process's
/// stdout, killing the child process and releasing the concurrency permit as soon as the stream
/// completes or the HTTP client disconnects.
struct ChildBodyStream {
    first: Option<Bytes>,
    reader: ReaderStream<ChildStdout>,
    _child: Child,
    _permit: OwnedSemaphorePermit,
}

impl Stream for ChildBodyStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(first) = this.first.take() {
            return Poll::Ready(Some(Ok(first)));
        }
        Pin::new(&mut this.reader).poll_next(cx)
    }
}

/// Spawns `tape live-stream` and streams fragmented MP4 (`video/mp4`) to the HTTP response.
pub async fn live_stream_response(
    rt: &MediaRuntime,
    path: &Path,
    quality: &str,
    start: f64,
) -> Result<Response, ApiFailure> {
    let quality_norm = match quality.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => "auto",
        "remux" | "copy" => "remux",
        "1080p" | "1080" => "1080p",
        "720p" | "720" => "720p",
        "480p" | "480" => "480p",
        "360p" | "360" => "360p",
        other => {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                "bad-request",
                format!(
                    "unknown stream quality {other:?} (expected auto, remux, 1080p, 720p, 480p, 360p)"
                ),
            ));
        }
    };
    if !start.is_finite() || start < 0.0 {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "bad-request",
            "start must be a non-negative finite number of seconds",
        ));
    }

    let permit = rt
        .transcode_permits
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| {
            api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "transcode pool unavailable",
            )
        })?;

    let bin = tapelib_binary();
    let mut cmd = media_command_for(&bin, path);
    cmd.arg("live-stream")
        .arg(path)
        .arg("--quality")
        .arg(quality_norm)
        .arg("--start")
        .arg(format!("{start:.3}"))
        .env("ORC_CODE", "backup")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| {
        tracing::warn!("live-stream spawn failed for {}: {e}", path.display());
        api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "transcode-unavailable",
            format!("could not spawn {}: {e}", bin.display()),
        )
    })?;
    let mut stdout = child.stdout.take().ok_or_else(|| {
        api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "missing child stdout",
        )
    })?;
    let stderr = child.stderr.take();

    // Read the first chunk before sending 200 OK so invalid/non-video files fail with JSON 422.
    let mut buf = vec![0u8; 64 * 1024];
    let n = match tokio::time::timeout(Duration::from_secs(20), stdout.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => n,
        Ok(Ok(_)) => {
            let mut err_text = String::new();
            if let Some(mut se) = stderr {
                let _ =
                    tokio::time::timeout(Duration::from_secs(2), se.read_to_string(&mut err_text))
                        .await;
            }
            let _ = child.wait().await;
            let msg = err_text.trim();
            return Err(api_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "transcode-failed",
                if msg.is_empty() {
                    "live transcode produced no video data".to_owned()
                } else {
                    msg.to_owned()
                },
            ));
        }
        Ok(Err(e)) => {
            return Err(api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "transcode-io",
                e,
            ));
        }
        Err(_) => {
            return Err(api_err(
                StatusCode::GATEWAY_TIMEOUT,
                "transcode-timeout",
                "live transcode timed out waiting for first frame",
            ));
        }
    };
    buf.truncate(n);

    // Drain stderr in background so the child can never block writing GStreamer warnings.
    if let Some(mut se) = stderr {
        tokio::spawn(async move {
            let mut sink = Vec::new();
            let _ = se.read_to_end(&mut sink).await;
            if !sink.is_empty() {
                tracing::debug!(
                    "tape live-stream stderr: {}",
                    String::from_utf8_lossy(&sink).trim()
                );
            }
        });
    }

    let stream = ChildBodyStream {
        first: Some(Bytes::from(buf)),
        reader: ReaderStream::with_capacity(stdout, 64 * 1024),
        _child: child,
        _permit: permit,
    };

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "video/mp4"),
            (header::CACHE_CONTROL, "no-store"),
            (
                header::HeaderName::from_static("x-tapelib-stream-quality"),
                quality_norm,
            ),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

#[derive(Debug, Clone, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct MetadataQuery {
    /// Run isolated GStreamer container/stream inspection (default `true`; cached per ContentId).
    #[serde(default = "default_true")]
    pub inspect: bool,
    /// Optional currently browsed project tag (used to resolve project-scoped default LUTs).
    #[serde(default)]
    pub project: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PosterQuery {
    /// Timestamp in seconds (optional; defaults to ~15% into the clip).
    #[serde(default)]
    pub at: Option<f64>,
    /// Maximum width in pixels (default 480, clamped to 64..=1280).
    #[serde(default)]
    pub width: Option<u32>,
}

/// Extracts and caches a JPEG preview frame via an isolated `tape poster` subprocess.
pub async fn poster_response(
    rt: &MediaRuntime,
    cid: ContentId,
    path: &Path,
    q: &PosterQuery,
) -> Result<Response, ApiFailure> {
    let width = q.width.unwrap_or(480).clamp(64, 1280);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let at_bucket =
        q.at.filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.round() as u32);
    let key = (cid, at_bucket, width);

    let res = if let Some(cached) = rt.cached_poster(key) {
        cached
    } else {
        let _permit = rt
            .transcode_permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                api_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "busy",
                    "media pool unavailable",
                )
            })?;
        let bin = tapelib_binary();
        let mut cmd = media_command_for(&bin, path);
        cmd.arg("poster")
            .arg(path)
            .arg("--width")
            .arg(width.to_string())
            .env("ORC_CODE", "backup")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(sec) = at_bucket {
            cmd.arg("--at").arg(sec.to_string());
        }
        let fetched = match tokio::time::timeout(Duration::from_secs(20), cmd.output()).await {
            Ok(Ok(out)) if out.status.success() && !out.stdout.is_empty() => {
                Ok(Bytes::from(out.stdout))
            }
            Ok(Ok(out)) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                Err(if err.is_empty() {
                    format!("tape poster exited with {}", out.status)
                } else {
                    err
                })
            }
            Ok(Err(e)) => Err(format!("could not spawn {}: {e}", bin.display())),
            Err(_) => Err("poster extraction timed out".into()),
        };
        if fetched.is_ok() {
            rt.store_poster(key, fetched.clone());
        } else if let Err(ref e) = fetched {
            tracing::warn!("poster extraction failed for {cid}: {e}");
        }
        fetched
    };

    match res {
        Ok(jpeg) => Ok((
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "public, max-age=86400, immutable"),
            ],
            Body::from(jpeg),
        )
            .into_response()),
        Err(e) => Err(api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "poster-failed",
            e,
        )),
    }
}

/// Current sprite recipe version required before serving a prebuilt worker `sprite-160`.
/// Older v1/v2 sprites on disk are bypassed in favor of clean v3 on-demand generation until
/// workers regenerate them.
pub const CURRENT_SPRITE_VERSION: u32 = 3;

#[derive(Debug, Clone, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SpriteQuery {
    /// Tile width in pixels (default 220, clamped to 80..=320). Ignored when serving a prebuilt
    /// worker sprite sheet.
    #[serde(default)]
    pub width: Option<u32>,
    /// Maximum number of frames in the contact sheet (default 16, clamped to 4..=32). Ignored
    /// when serving a prebuilt worker sprite sheet.
    #[serde(default)]
    pub frames: Option<u32>,
    /// Optional cache-busting sprite schema version (e.g. `v=3`).
    #[serde(default)]
    pub v: Option<u32>,
}

/// Serves a hover-scrub JPEG sprite sheet: returns the worker's prebuilt `sprite-160` derivative
/// with zero server transcode when present, otherwise generates and caches a compact on-demand
/// contact sheet via an isolated `tape sprite` subprocess. Grid geometry is returned in
/// `X-Sprite-*` response headers.
pub async fn sprite_response(
    rt: &MediaRuntime,
    cid: ContentId,
    path: &Path,
    prebuilt: Option<(PathBuf, SpriteMeta)>,
    q: &SpriteQuery,
) -> Result<Response, ApiFailure> {
    if let Some((sprite_path, meta)) = prebuilt
        && let Ok(bytes) = tokio::fs::read(&sprite_path).await
        && !bytes.is_empty()
    {
        return Ok(build_sprite_http_response(
            Bytes::from(bytes),
            &meta,
            "worker",
            q.v.is_some(),
        ));
    }

    let width = q.width.unwrap_or(240).clamp(80, 320);
    let frames = q.frames.unwrap_or(20).clamp(4, 32);
    let key = (cid, width, frames);

    let res = if let Some(cached) = rt.cached_sprite(key) {
        cached
    } else {
        let _permit = rt
            .transcode_permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                api_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "busy",
                    "media pool unavailable",
                )
            })?;
        let tmp = std::env::temp_dir().join(format!(
            "tapelib-sprite-{cid}-{width}-{frames}-{}.jpg",
            std::process::id()
        ));
        let bin = tapelib_binary();
        let mut cmd = media_command_for(&bin, path);
        cmd.arg("sprite")
            .arg(path)
            .arg("--out")
            .arg(&tmp)
            .arg("--width")
            .arg(width.to_string())
            .arg("--frames")
            .arg(frames.to_string())
            .env("ORC_CODE", "backup")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let fetched = match tokio::time::timeout(Duration::from_secs(30), cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => {
                let meta: Result<SpriteMeta, _> = serde_json::from_slice(&out.stdout);
                let jpeg = tokio::fs::read(&tmp).await;
                match (meta, jpeg) {
                    (Ok(m), Ok(b)) if !b.is_empty() => Ok((Bytes::from(b), m)),
                    (Err(e), _) => Err(format!("invalid sprite metadata: {e}")),
                    (_, Err(e)) => Err(format!("could not read generated sprite: {e}")),
                    _ => Err("generated sprite was empty".into()),
                }
            }
            Ok(Ok(out)) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                Err(if err.is_empty() {
                    format!("tape sprite exited with {}", out.status)
                } else {
                    err
                })
            }
            Ok(Err(e)) => Err(format!("could not spawn {}: {e}", bin.display())),
            Err(_) => Err("sprite extraction timed out".into()),
        };
        let _ = tokio::fs::remove_file(&tmp).await;
        if fetched.is_ok() {
            rt.store_sprite(key, fetched.clone());
        } else if let Err(ref e) = fetched {
            tracing::warn!("sprite extraction failed for {cid}: {e}");
        }
        fetched
    };

    match res {
        Ok((jpeg, meta)) => Ok(build_sprite_http_response(jpeg, &meta, "on-demand", false)),
        Err(e) => Err(api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "sprite-failed",
            e,
        )),
    }
}

fn build_sprite_http_response(
    jpeg: Bytes,
    meta: &SpriteMeta,
    source: &'static str,
    immutable: bool,
) -> Response {
    let cache_control = if immutable {
        "public, max-age=86400, immutable"
    } else {
        "public, max-age=3600"
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE.as_str(), "image/jpeg".to_owned()),
            (header::CACHE_CONTROL.as_str(), cache_control.to_owned()),
            ("x-sprite-cols", meta.columns.to_string()),
            ("x-sprite-rows", meta.rows.to_string()),
            ("x-sprite-count", meta.count.to_string()),
            ("x-sprite-tile-width", meta.tile_width.to_string()),
            ("x-sprite-tile-height", meta.tile_height.to_string()),
            ("x-sprite-interval", format!("{:.3}", meta.interval_s)),
            ("x-sprite-source", source.to_owned()),
        ],
        Body::from(jpeg),
    )
        .into_response()
}

/// Minimal `Stream` adapter over a `tokio::sync::mpsc::Receiver` (avoids extra `tokio-stream` dep).
struct MpscBodyStream {
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
}

impl Stream for MpscBodyStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// Streams individual 5%-spaced (default 20) hover-scrub JPEG frames as `application/x-ndjson`
/// (`{"index":..,"total":..,"pct":..,"time_s":..,"width":..,"height":..,"mode":..,"jpeg_b64":..}`)
/// via an isolated `tape scrub-stream` subprocess.
///
/// Completed frame sets are cached in `rt.scrub_cache` so repeat hovers flush all 20 frames in
/// `<2ms`. Long indexed MP4/MOV clips stream in progressive multi-tier order (`25% -> 10% -> 5%`),
/// while short clips and MPEG-TS streams decode sequentially in a single pass while still flushing
/// each frame immediately as it is decoded.
pub async fn scrub_stream_response(
    rt: &Arc<MediaRuntime>,
    cid: ContentId,
    path: &Path,
    q: &SpriteQuery,
) -> Result<Response, ApiFailure> {
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    let width = q.width.unwrap_or(240).clamp(80, 320);
    let frames = q.frames.unwrap_or(20).clamp(4, 32);
    let key = (cid, width, frames);

    if let Some(cached_lines) = rt.cached_scrub(key) {
        let total_len: usize = cached_lines.iter().map(Bytes::len).sum();
        let mut all = Vec::with_capacity(total_len);
        for line in cached_lines {
            all.extend_from_slice(&line);
        }
        return Ok((
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE.as_str(),
                    "application/x-ndjson; charset=utf-8".to_owned(),
                ),
                (
                    header::CACHE_CONTROL.as_str(),
                    "public, max-age=3600".to_owned(),
                ),
                ("x-scrub-cache", "hit".to_owned()),
            ],
            Body::from(all),
        )
            .into_response());
    }

    let permit = rt
        .transcode_permits
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| {
            api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "media pool unavailable",
            )
        })?;

    let bin = tapelib_binary();
    let mut cmd = media_command_for(&bin, path);
    cmd.arg("scrub-stream")
        .arg(path)
        .arg("--width")
        .arg(width.to_string())
        .arg("--frames")
        .arg(frames.to_string())
        .env("ORC_CODE", "backup")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| {
        tracing::warn!("scrub-stream spawn failed for {}: {e}", path.display());
        api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scrub-spawn",
            format!("could not spawn {}: {e}", bin.display()),
        )
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "scrub-pipe",
            "missing scrub-stream stdout pipe",
        )
    })?;

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    let rt_bg = Arc::clone(rt);
    tokio::spawn(async move {
        let _permit = permit;
        let mut lines = BufReader::new(stdout).lines();
        let mut collected = Vec::with_capacity(frames as usize);
        let mut client_gone = false;
        while let Ok(Some(mut line)) = lines.next_line().await {
            if line.is_empty() {
                continue;
            }
            line.push('\n');
            let chunk = Bytes::from(line);
            collected.push(chunk.clone());
            if tx.send(Ok(chunk)).await.is_err() {
                client_gone = true;
                break;
            }
        }
        if client_gone {
            let _ = child.kill().await;
            let _ = child.wait().await;
        } else if let Ok(status) = child.wait().await
            && status.success()
            && !collected.is_empty()
        {
            rt_bg.store_scrub(key, collected);
        }
    });

    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE.as_str(),
                "application/x-ndjson; charset=utf-8".to_owned(),
            ),
            (
                header::CACHE_CONTROL.as_str(),
                "public, max-age=3600".to_owned(),
            ),
            ("x-scrub-cache", "miss".to_owned()),
        ],
        Body::from_stream(MpscBodyStream { rx }),
    )
        .into_response())
}

/// Runs isolated `tape analyze <path> --out <tmp>` under the transcode permit pool,
/// returning `(full_json_bytes, summary_json_value)`.
pub async fn run_host_analysis(
    rt: &MediaRuntime,
    cid: ContentId,
    path: &Path,
) -> Result<(Vec<u8>, serde_json::Value), String> {
    let _permit = rt
        .transcode_permits
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| "media pool unavailable".to_owned())?;
    let tmp = std::env::temp_dir().join(format!(
        "tapelib-analysis-{cid}-{}.json",
        std::process::id()
    ));
    let bin = tapelib_binary();
    let mut cmd = media_command_for(&bin, path);
    cmd.arg("analyze")
        .arg(path)
        .arg("--out")
        .arg(&tmp)
        .env("ORC_CODE", "backup")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let result = match tokio::time::timeout(Duration::from_secs(180), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            let summary: Result<serde_json::Value, _> = serde_json::from_slice(&out.stdout);
            let full = tokio::fs::read(&tmp).await;
            match (summary, full) {
                (Ok(s), Ok(b)) if !b.is_empty() => Ok((b, s)),
                (Err(e), _) => Err(format!("invalid analysis summary: {e}")),
                (_, Err(e)) => Err(format!("could not read analysis output: {e}")),
                _ => Err("empty analysis output".into()),
            }
        }
        Ok(Ok(out)) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(if err.is_empty() {
                format!("tape analyze exited with {}", out.status)
            } else {
                err
            })
        }
        Ok(Err(e)) => Err(format!("could not spawn {}: {e}", bin.display())),
        Err(_) => Err("clip analysis timed out".into()),
    };
    let _ = tokio::fs::remove_file(&tmp).await;
    result
}

#[derive(Debug, Clone, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct StreamQuery {
    /// `auto` (remux H.264 or transcode 720p), `remux`, `1080p`, `720p`, `480p`, or `360p`.
    #[serde(default)]
    pub quality: String,
    /// Start offset in seconds (default `0`).
    #[serde(default)]
    pub start: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ContentHolder {
    pub ingest: IngestId,
    pub dir: String,
    pub path: String,
    pub file_name: String,
    pub extension: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct VerificationDetail {
    pub location: String,
    pub at: String,
    pub ok: bool,
    pub method: Option<String>,
    pub uncached: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct OccurrenceDetail {
    pub ingest: String,
    pub path: String,
    pub size: u64,
    pub mtime_ns: Option<String>,
    pub stored_in: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct IngestMetaSummary {
    pub id: String,
    pub source_kind: String,
    pub state: String,
    pub detected_at: String,
    pub updated_at: String,
    pub dir: Option<String>,
    pub reduced_guarantee: Option<String>,
    pub carrier: Option<CarrierFacts>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ProbeDetail {
    pub tool: String,
    pub readers: Vec<String>,
    pub fields: BTreeMap<String, serde_json::Value>,
    pub errors: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DerivativeDetail {
    pub recipe: String,
    pub version: u32,
    pub derived: ContentId,
    pub path: String,
    pub made: serde_json::Value,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct StreamPreset {
    pub id: String,
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ClipSearchQuery {
    /// Natural-language or structured search (e.g. `all shots made on the 19.12.2026 by the dji osmo pocket`, `#animal-documentary`, `untagged`).
    #[serde(default)]
    pub q: String,
    /// Optional hierarchical project tag filter (includes descendant tags).
    #[serde(default)]
    pub tag: Option<String>,
}

/// Full hierarchical tag index plus per-content direct tag map.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct TagIndex {
    pub tags: Vec<TagSummary>,
    pub by_content: BTreeMap<String, Vec<String>>,
}

/// One clip returned by `GET /v1/clips/search` with its tags and proxy status.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ClipSearchHit {
    pub clip: Clip,
    pub tags: Vec<String>,
    pub shoot_id: Option<ContentId>,
    pub shoot_name: Option<String>,
    pub proxy_recipes: Vec<String>,
    /// Matching timestamped Whisper transcript snippets when the query includes speech phrases.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speech_hits: Vec<tapelib_store::analysis::TranscriptSegment>,
    /// Best-matching semantic visual moment when the query includes `visual:` / `similar:`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_hit: Option<tapelib_store::analysis::VisualMomentMatch>,
}

/// Optional semantic search context loaded from `derived/analysis.db` (`speech.whisper` + `visual.embed`).
#[derive(Debug, Default)]
pub struct SemanticSearchContext {
    pub has_transcripts: bool,
    pub transcripts: HashMap<ContentId, String>,
    pub speech_hits: HashMap<ContentId, Vec<tapelib_store::analysis::TranscriptSegment>>,
    pub visual_hits: HashMap<ContentId, tapelib_store::analysis::VisualMomentMatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ContentMetadata {
    pub id: ContentId,
    pub asset_tag: String,
    pub size: Option<u64>,
    pub xxh64: Option<String>,
    pub holder: Option<ContentHolder>,
    pub clip: Option<Clip>,
    pub shoot_id: Option<ContentId>,
    pub shoot_name: Option<String>,
    pub tags: Vec<String>,
    pub camera: Option<CameraInference>,
    pub card: Option<CardSession>,
    pub level: Level,
    pub current_copies: Vec<String>,
    pub verifications: Vec<VerificationDetail>,
    pub occurrences: Vec<OccurrenceDetail>,
    pub ingests: Vec<IngestMetaSummary>,
    pub probe: Option<ProbeDetail>,
    pub media: Option<MediaInspection>,
    pub media_error: Option<String>,
    pub health: Option<DecodeHealth>,
    pub derivatives: Vec<DerivativeDetail>,
    pub streamable: bool,
    pub stream_presets: Vec<StreamPreset>,
    /// Extracted camera color profile & baked-LUT metadata (Sony ZV-1, Lumix S9, DJI Osmo Nano).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_profile: Option<tapelib_media::ColorProfileInfo>,
    /// Default 3D LUT resolved for this clip's camera, color profile, and project context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_lut: Option<tapelib_store::luts::ResolvedLut>,
    /// Full-frame (35mm) equivalent lens focal length & angle estimate (metadata + visual video cues).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens_estimate: Option<tapelib_analysis::lens::LensEstimate>,
    /// Configured clip-analysis executor mode so the clip review page doesn't need to fetch the
    /// full archive's `/v1/analysis` overview just to know whether the host can run analysis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis_mode: Option<crate::config::AnalysisExecutor>,
}

/// Computes carrier protection level from a read-only `Catalog` reconciled against actual
/// physical availability of local sealed originals under `root/originals`.
fn carrier_level_from_catalog(
    cat: &tapelib_catalog::Catalog,
    root: &Path,
    local_location_id: &str,
    policy: tapelib_core::protection::Policy,
    now: jiff::Timestamp,
    manifest: &tapelib_core::ingest::Manifest,
) -> Result<Level, Error> {
    if manifest.files.iter().any(|f| f.content.is_none()) {
        return Ok(Level::None);
    }
    let ids: Vec<ContentId> = manifest.files.iter().filter_map(|f| f.content).collect();
    if ids.is_empty() {
        return Ok(Level::SafeToFormat);
    }
    let facts = tapelib_store::effective_facts_for_root(
        cat,
        root,
        local_location_id,
        &std::collections::BTreeSet::new(),
        Some(&ids),
    )?;
    Ok(ids
        .iter()
        .map(|&c| facts.level(c, policy, now))
        .min()
        .unwrap_or(Level::None))
}

/// Read-only `IngestCardInput` builder operating on a `ReadPool` `Catalog` (no exclusive `Archive` lock).
pub fn card_inputs_from_catalog(
    cat: &tapelib_catalog::Catalog,
    root: &Path,
    local_location_id: &str,
    policy: tapelib_core::protection::Policy,
    now: jiff::Timestamp,
    rt: &MediaRuntime,
) -> Result<Vec<IngestCardInput>, Error> {
    let probes = cat.probes()?;

    let mut out = Vec::new();
    for row in cat.ingests()? {
        if row.state != "sealed" {
            continue;
        }
        let Ok(id) = row.id.parse::<IngestId>() else {
            continue;
        };
        let manifest = cat.manifest(id)?;
        let carrier = cat.carrier(id)?.unwrap_or(CarrierFacts {
            source_kind: row.source_kind.clone(),
            ..Default::default()
        });
        let level = Some(carrier_level_from_catalog(
            cat,
            root,
            local_location_id,
            policy,
            now,
            &manifest,
        )?);
        let files = manifest
            .files
            .into_iter()
            .map(|f| {
                let probe = f
                    .content
                    .and_then(|c| probes.get(&c))
                    .and_then(|(_, v)| serde_json::from_value::<Probe>(v.clone()).ok());
                let media = f.content.and_then(|c| rt.peek_inspect(c));
                CardFileFact {
                    path: String::from_utf8_lossy(&f.path).into_owned(),
                    size: f.size,
                    content: f.content,
                    probe,
                    media,
                }
            })
            .collect();
        out.push(IngestCardInput {
            id,
            source_kind: row.source_kind,
            detected_at: row.detected_at,
            carrier,
            level,
            files,
        });
    }
    Ok(out)
}

/// Builds `IngestCardInput` for every sealed ingest in the archive.
pub fn card_inputs(a: &Archive, rt: &MediaRuntime) -> Result<Vec<IngestCardInput>, Error> {
    card_inputs_from_catalog(
        a.catalog(),
        &a.config().root,
        &a.config().location.id,
        a.config().policy,
        a.now(),
        rt,
    )
}

/// Builds the hierarchical tag tree and per-content direct tag map.
pub fn tag_index(cat: &tapelib_catalog::Catalog) -> Result<TagIndex, Error> {
    let by_cid = cat.tags_by_content()?;
    let tags = build_tag_tree(&by_cid);
    let by_content = by_cid
        .into_iter()
        .map(|(cid, list)| (cid.to_string(), list))
        .collect();
    Ok(TagIndex { tags, by_content })
}

/// Searches all clips with natural-language dates, camera/device terms, and hierarchical project
/// tags (e.g. `animal-documentary-part-10` matches `animal-documentary`).
/// Search over an organized library (`clips`, `shoots` from the organizer).
pub fn search_clips(
    cat: &tapelib_catalog::Catalog,
    clips: &[Clip],
    shoots: &[tapelib_organize::Shoot],
    q: &ClipSearchQuery,
    extra_analyses: &std::collections::BTreeMap<
        String,
        tapelib_core::analysis::ClipAnalysisSummary,
    >,
    semantic: &SemanticSearchContext,
) -> Result<Vec<ClipSearchHit>, Error> {
    let tags_map = cat.tags_by_content()?;
    let probes = cat.probes()?;
    let derivatives = cat.derivatives()?;
    let mut analyses: HashMap<ContentId, tapelib_core::analysis::ClipAnalysisSummary> =
        HashMap::new();
    let mut proxies_by_cid: HashMap<ContentId, Vec<String>> = HashMap::new();
    for ((cid, recipe), d) in &derivatives {
        if d.kind == "proxy" {
            proxies_by_cid.entry(*cid).or_default().push(recipe.clone());
        } else if d.kind == "analysis"
            && recipe == tapelib_core::analysis::CLIP_QUALITY_RECIPE
            && let Ok(sum) = serde_json::from_value::<tapelib_core::analysis::ClipAnalysisSummary>(
                d.made.clone(),
            )
        {
            analyses.insert(*cid, sum);
        }
    }
    for (cid_s, sum) in extra_analyses {
        if let Ok(cid) = cid_s.parse::<ContentId>() {
            analyses.insert(cid, sum.clone());
        }
    }

    let mut shoot_for: HashMap<ContentId, (ContentId, Option<String>)> = HashMap::new();
    for sh in shoots {
        let name = sh.name.clone().or_else(|| sh.suggested_name.clone());
        for &cid in &sh.clips {
            shoot_for.insert(cid, (sh.id, name.clone()));
        }
    }

    let mut carrier_cache: HashMap<IngestId, Option<String>> = HashMap::new();
    let parsed = parse_query(&q.q);
    let explicit_tag = q.tag.as_deref().and_then(normalize_tag);

    let mut hits = Vec::new();
    for clip in clips {
        let clip = clip.clone();
        let clip_tags = tags_map.get(&clip.id).cloned().unwrap_or_default();
        if let Some(req_tag) = &explicit_tag
            && !clip_tags.iter().any(|ct| tag_matches(ct, req_tag))
        {
            continue;
        }
        let shoot_entry = shoot_for.get(&clip.id);
        let shoot_id = shoot_entry.map(|(id, _)| *id);
        let shoot_name = shoot_entry.and_then(|(_, n)| n.clone());
        let carrier_label = carrier_cache
            .entry(clip.ingest)
            .or_insert_with(|| {
                cat.carrier(clip.ingest)
                    .ok()
                    .flatten()
                    .and_then(|c| c.label)
            })
            .as_deref();
        let probe = probes
            .get(&clip.id)
            .and_then(|(_, v)| serde_json::from_value::<Probe>(v.clone()).ok());
        let make = probe.as_ref().and_then(|p| p.text("make"));
        let model = probe.as_ref().and_then(|p| p.text("model"));

        let needs_visual = !parsed.visual_terms.is_empty() || parsed.similar_to.is_some();
        if needs_visual && !semantic.visual_hits.contains_key(&clip.id) {
            continue;
        }

        if !matches_clip_with_speech_mode(
            &parsed,
            &SearchableClip {
                clip: &clip,
                tags: &clip_tags,
                shoot_name: shoot_name.as_deref(),
                carrier_label,
                make,
                model,
                analysis: analyses.get(&clip.id),
                transcript: semantic.transcripts.get(&clip.id).map(String::as_str),
            },
            semantic.has_transcripts,
        ) {
            continue;
        }

        let proxy_recipes = proxies_by_cid.get(&clip.id).cloned().unwrap_or_default();
        let speech_hits = semantic
            .speech_hits
            .get(&clip.id)
            .cloned()
            .unwrap_or_default();
        let visual_hit = semantic.visual_hits.get(&clip.id).cloned();

        hits.push(ClipSearchHit {
            clip,
            tags: clip_tags,
            shoot_id,
            shoot_name,
            proxy_recipes,
            speech_hits,
            visual_hit,
        });
    }
    if !parsed.visual_terms.is_empty() || parsed.similar_to.is_some() {
        hits.sort_by(|a, b| {
            let sa = a.visual_hit.as_ref().map_or(0.0, |v| v.score);
            let sb = b.visual_hit.as_ref().map_or(0.0, |v| v.score);
            sb.total_cmp(&sa)
                .then_with(|| b.clip.time.cmp(&a.clip.time))
                .then_with(|| a.clip.id.cmp(&b.clip.id))
        });
    } else {
        hits.sort_by(|a, b| {
            b.clip
                .time
                .cmp(&a.clip.time)
                .then_with(|| a.clip.id.cmp(&b.clip.id))
        });
    }
    Ok(hits)
}

/// Computes every inferred SD card session across sealed ingests (newest first) using `ReadPool`.
pub fn all_cards_from_catalog(
    cat: &tapelib_catalog::Catalog,
    root: &Path,
    local_location_id: &str,
    policy: tapelib_core::protection::Policy,
    now: jiff::Timestamp,
    rt: &MediaRuntime,
) -> Result<Vec<CardSession>, Error> {
    let mut cards = infer_cards(&card_inputs_from_catalog(
        cat,
        root,
        local_location_id,
        policy,
        now,
        rt,
    )?);
    cards.sort_by(|a, b| b.last_seen.cmp(&a.last_seen).then_with(|| b.id.cmp(&a.id)));
    Ok(cards)
}

/// Refreshes live protection levels on cached `CardSession` entries from current physical
/// filesystem availability so `GET /v1/cards` never serves stale `Archived` levels after
/// on-disk loss that did not advance the journal sequence.
pub fn refresh_card_levels(
    cat: &tapelib_catalog::Catalog,
    root: &Path,
    local_location_id: &str,
    policy: tapelib_core::protection::Policy,
    now: jiff::Timestamp,
    cards: &mut [CardSession],
) -> Result<(), Error> {
    let facts = tapelib_store::effective_facts_for_root(
        cat,
        root,
        local_location_id,
        &std::collections::BTreeSet::new(),
        None,
    )?;
    for card in cards {
        let mut latest_level: Option<Level> = None;
        for step in &mut card.ingests {
            let manifest = cat.manifest(step.ingest_id)?;
            let lvl = if manifest.files.iter().any(|f| f.content.is_none()) {
                Level::None
            } else {
                let ids: Vec<ContentId> = manifest.files.iter().filter_map(|f| f.content).collect();
                if ids.is_empty() {
                    Level::SafeToFormat
                } else {
                    ids.iter()
                        .map(|&c| facts.level(c, policy, now))
                        .min()
                        .unwrap_or(Level::None)
                }
            };
            step.level = Some(lvl);
            latest_level = Some(lvl);
        }
        card.latest_level = latest_level;
    }
    Ok(())
}

/// Computes every inferred SD card session across sealed ingests (newest first).
pub fn all_cards(a: &Archive, rt: &MediaRuntime) -> Result<Vec<CardSession>, Error> {
    all_cards_from_catalog(
        a.catalog(),
        &a.config().root,
        &a.config().location.id,
        a.config().policy,
        a.now(),
        rt,
    )
}

/// Runs live SD card and camera inference for an upload candidate.
pub fn infer_upload_against(
    a: &Archive,
    rt: &MediaRuntime,
    req: &UploadInferRequest,
) -> Result<UploadCardInference, Error> {
    Ok(infer_upload(&card_inputs(a, rt)?, req))
}

fn stream_presets_for(media: Option<&MediaInspection>) -> Vec<StreamPreset> {
    let video = media.and_then(|m| m.video.iter().find(|v| !v.is_image));
    let is_h264 = video.is_some_and(|v| v.codec == "video/x-h264");
    let has_audio = media.is_some_and(|m| !m.audio.is_empty());
    let audio_is_aac = media
        .and_then(|m| m.audio.first())
        .is_some_and(|a| a.codec == "audio/mpeg" && a.caps.contains("mpegversion=(int)4"));
    let can_remux = is_h264 && (!has_audio || audio_is_aac);
    let src_h = video.map_or(0, |v| v.height);

    let mut presets = vec![StreamPreset {
        id: "auto".into(),
        label: if can_remux && src_h <= 1080 {
            "Live Auto (Remux)".into()
        } else {
            "Live Auto (720p)".into()
        },
        description: if can_remux && src_h <= 1080 {
            "Fast H.264/AAC remux into fragmented MP4 without re-encoding".into()
        } else {
            "Real-time H.264/AAC transcode capped at 720p".into()
        },
    }];
    if can_remux {
        presets.push(StreamPreset {
            id: "remux".into(),
            label: "Live Remux (Original)".into(),
            description: "Copy original H.264 stream into fragmented MP4".into(),
        });
    }
    if src_h == 0 || src_h > 720 {
        presets.push(StreamPreset {
            id: "1080p".into(),
            label: "Live 1080p".into(),
            description: "Live H.264/AAC transcode up to 1080p".into(),
        });
    }
    presets.push(StreamPreset {
        id: "720p".into(),
        label: "Live 720p".into(),
        description: "Live H.264/AAC transcode up to 720p".into(),
    });
    presets.push(StreamPreset {
        id: "480p".into(),
        label: "Live 480p".into(),
        description: "Low-bandwidth live H.264/AAC transcode up to 480p".into(),
    });
    presets.push(StreamPreset {
        id: "360p".into(),
        label: "Live 360p".into(),
        description: "Minimal-bandwidth live H.264/AAC transcode up to 360p".into(),
    });
    presets
}

/// Snapshot of catalog facts for a content, collected under the archive lock before running any
/// external GStreamer subprocess.
#[derive(Debug)]
pub struct CatalogMetadataSnapshot {
    pub meta: ContentMetadata,
    pub original_path: Option<PathBuf>,
    pub raw_probe: Option<Probe>,
    pub carrier_label: Option<String>,
    pub primary_path: Option<String>,
}

/// Fast, read-only metadata snapshot using `ReadPool` + pre-indexed `Organized` & cached `cards`.
/// Performs zero full-archive scans and never acquires the exclusive `Archive` mutex.
#[allow(clippy::too_many_arguments)]
pub fn snapshot_metadata_from_catalog(
    cat: &tapelib_catalog::Catalog,
    root: &Path,
    local_location_id: &str,
    policy: tapelib_core::protection::Policy,
    now: jiff::Timestamp,
    clip: Option<Clip>,
    shoot_id: Option<ContentId>,
    shoot_name: Option<String>,
    cards: &[CardSession],
    cid: ContentId,
    analysis_mode: crate::config::AnalysisExecutor,
) -> Result<CatalogMetadataSnapshot, Error> {
    let content_row = cat.content_row(cid)?;
    let holder_row = cat.holder(cid)?;
    let occurrences_raw = cat.occurrences_detailed(cid)?;
    let verifications_raw = cat.verifications_for(cid)?;
    let facts = tapelib_store::effective_facts_for_root(
        cat,
        root,
        local_location_id,
        &std::collections::BTreeSet::new(),
        Some(&[cid]),
    )?;
    let level = facts.level(cid, policy, now);
    let current_copies: Vec<String> = facts
        .current_copies(cid, now)
        .into_iter()
        .map(|l| l.id.clone())
        .collect();

    let holder = holder_row.as_ref().map(|h| {
        let path_str = String::from_utf8_lossy(&h.path).into_owned();
        let file_name = path_str.rsplit('/').next().unwrap_or(&path_str).to_owned();
        let extension = file_name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase());
        ContentHolder {
            ingest: h.ingest,
            dir: h.dir.clone(),
            path: path_str,
            file_name,
            extension,
        }
    });

    let original_path = tapelib_store::fixity::content_path_from_catalog(root, cat, cid)?;

    // Gather ingest summaries for every ingest referenced by occurrences or holder.
    let mut ingest_ids: Vec<String> = occurrences_raw.iter().map(|o| o.ingest.clone()).collect();
    if let Some(h) = &holder_row {
        ingest_ids.push(h.ingest.to_string());
    }
    ingest_ids.sort();
    ingest_ids.dedup();
    let mut ingests = Vec::new();
    let mut carrier_label = None;
    for iid_str in &ingest_ids {
        if let Ok(iid) = iid_str.parse::<IngestId>()
            && let Some(row) = cat.ingest(iid)?
        {
            let carrier = cat.carrier(iid)?;
            if carrier_label.is_none() {
                carrier_label = carrier.as_ref().and_then(|c| c.label.clone());
            }
            ingests.push(IngestMetaSummary {
                id: row.id,
                source_kind: row.source_kind,
                state: row.state,
                detected_at: row.detected_at,
                updated_at: row.updated_at,
                dir: row.dir,
                reduced_guarantee: row.reduced_guarantee,
                carrier,
            });
        }
    }

    let mut raw_probe: Option<Probe> = None;
    let probe = cat.probe_for(cid)?.map(|(tool, body)| {
        raw_probe = serde_json::from_value::<Probe>(body.clone()).ok();
        let readers = body
            .get("readers")
            .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
            .unwrap_or_default();
        let fields = body
            .get("fields")
            .and_then(|v| {
                serde_json::from_value::<BTreeMap<String, serde_json::Value>>(v.clone()).ok()
            })
            .unwrap_or_default();
        let errors = body
            .get("errors")
            .and_then(|v| serde_json::from_value::<Vec<(String, String)>>(v.clone()).ok())
            .unwrap_or_default();
        ProbeDetail {
            tool,
            readers,
            fields,
            errors,
        }
    });

    let derivatives: Vec<DerivativeDetail> = cat
        .derivatives_for(cid)?
        .into_iter()
        .map(|d| DerivativeDetail {
            url: format!("/v1/derived/{cid}/{}", d.recipe),
            recipe: d.recipe,
            version: d.recipes_version,
            derived: d.derived,
            path: d.path,
            made: d.made,
        })
        .collect();
    let health = cat.health_for(cid)?;

    let card = holder_row.as_ref().and_then(|h| {
        cards
            .iter()
            .find(|c| c.ingests.iter().any(|s| s.ingest_id == h.ingest))
            .cloned()
    });

    let primary_path = clip
        .as_ref()
        .map(|c| c.primary.clone())
        .or_else(|| holder.as_ref().map(|h| h.path.clone()));

    let size = content_row
        .as_ref()
        .map(|r| r.size)
        .or_else(|| occurrences_raw.first().map(|o| o.size));
    let xxh64 = content_row
        .as_ref()
        .and_then(|r| r.xxh64.clone())
        .or_else(|| {
            holder_row
                .as_ref()
                .and_then(|h| h.xxh64.map(|x| format!("{x:016x}")))
        });

    let verifications = verifications_raw
        .into_iter()
        .map(|v| VerificationDetail {
            location: v.location,
            at: v.at,
            ok: v.ok,
            method: v.method.map(|m| m.trim_matches('"').to_owned()),
            uncached: v.uncached,
        })
        .collect();

    let occurrences = occurrences_raw
        .into_iter()
        .map(|o| OccurrenceDetail {
            ingest: o.ingest,
            path: String::from_utf8_lossy(&o.path).into_owned(),
            size: o.size,
            mtime_ns: o.mtime_ns,
            stored_in: o.stored_in,
            error: o.error,
        })
        .collect();

    let cid_hex = cid.to_string();
    let asset_tag = format!("__vl-{}", &cid_hex[..cid_hex.len().min(16)]);
    let tags = cat.tags_for(cid)?;

    // Resolve camera color profile: prefer XML sidecars + fast header/box read when not yet in probe.
    let mut xml_sidecar_paths = Vec::new();
    if let Some(ref cl) = clip {
        for (spath, scid) in &cl.sidecars {
            if spath.rsplit_once('.').is_some_and(|(_, e)| {
                e.eq_ignore_ascii_case("xml") || e.eq_ignore_ascii_case("xmp")
            }) && let Ok(Some(p)) =
                tapelib_store::fixity::content_path_from_catalog(root, cat, *scid)
            {
                xml_sidecar_paths.push(p);
            }
        }
    }
    let color_profile = raw_probe
        .as_ref()
        .and_then(|p| tapelib_media::color_profile::from_fields(&p.fields))
        .or_else(|| {
            let orig = original_path.as_deref()?;
            let sc_refs: Vec<&Path> = xml_sidecar_paths.iter().map(PathBuf::as_path).collect();
            tapelib_media::color_profile::extract_from_file(orig, &sc_refs)
        });

    let meta = ContentMetadata {
        id: cid,
        asset_tag,
        size,
        xxh64,
        holder,
        clip,
        shoot_id,
        shoot_name,
        tags,
        camera: None,
        card,
        level,
        current_copies,
        verifications,
        occurrences,
        ingests,
        probe,
        media: None,
        media_error: None,
        health,
        derivatives,
        streamable: false,
        stream_presets: Vec::new(),
        color_profile,
        resolved_lut: None,
        lens_estimate: None,
        analysis_mode: Some(analysis_mode),
    };

    Ok(CatalogMetadataSnapshot {
        meta,
        original_path,
        raw_probe,
        carrier_label,
        primary_path,
    })
}

/// Finalizes `ContentMetadata` with optional GStreamer inspection, camera inference, default LUT
/// resolution, FF-equivalent lens estimation, and stream preset metadata.
pub fn finalize_metadata(
    mut snap: CatalogMetadataSnapshot,
    inspect_result: Option<Result<MediaInspection, String>>,
    lut_catalog: Option<&tapelib_store::luts::LutCatalog>,
    browsing_project: Option<&str>,
    visual_lens: Option<&tapelib_analysis::lens::VisualLensSignal>,
) -> ContentMetadata {
    if let Some(res) = inspect_result {
        match res {
            Ok(m) => snap.meta.media = Some(m),
            Err(e) => snap.meta.media_error = Some(e),
        }
    }
    let path_for_cam = snap.primary_path.as_deref().unwrap_or("");
    snap.meta.camera = infer_file(
        path_for_cam,
        snap.raw_probe.as_ref(),
        snap.meta.media.as_ref(),
        snap.carrier_label.as_deref(),
    )
    .or_else(|| snap.meta.card.as_ref().and_then(|c| c.camera.clone()));

    let lens_prior = tapelib_analysis::lens::extract_lens_prior(
        snap.meta.probe.as_ref().map(|p| &p.fields),
        snap.meta.media.as_ref().map(|m| &m.tags),
        snap.meta.camera.as_ref().map(|c| c.name.as_str()),
    );
    snap.meta.lens_estimate =
        tapelib_analysis::lens::fuse_lens_estimate(lens_prior.as_ref(), visual_lens);

    snap.meta.resolved_lut = lut_catalog.and_then(|cat| {
        tapelib_store::luts::resolve_lut(
            cat,
            snap.meta.camera.as_ref().map(|c| c.name.as_str()),
            snap.meta.color_profile.as_ref(),
            &snap.meta.tags,
            browsing_project,
        )
    });

    let has_video = snap
        .meta
        .media
        .as_ref()
        .is_some_and(|m| m.video.iter().any(|v| !v.is_image));
    let ext_video = snap
        .meta
        .holder
        .as_ref()
        .and_then(|h| h.extension.as_deref())
        .is_some_and(|e| {
            matches!(
                e,
                "mp4"
                    | "mov"
                    | "mts"
                    | "m2ts"
                    | "m2t"
                    | "ts"
                    | "mxf"
                    | "avi"
                    | "mkv"
                    | "m4v"
                    | "mpg"
                    | "mpeg"
                    | "webm"
                    | "3gp"
                    | "insv"
                    | "lrv"
            )
        });
    snap.meta.streamable = snap.original_path.is_some() && (has_video || ext_video);
    if snap.meta.streamable {
        snap.meta.stream_presets = stream_presets_for(snap.meta.media.as_ref());
    }
    snap.meta
}

/// A map that drops its oldest entries past `cap` (instead of emptying itself, which made
/// every client recompute everything at the same moment).
#[derive(Debug)]
pub struct BoundedCache<K, V> {
    cap: usize,
    map: HashMap<K, V>,
    order: std::collections::VecDeque<K>,
}

impl<K: std::hash::Hash + Eq + Clone, V> BoundedCache<K, V> {
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            map: HashMap::new(),
            order: std::collections::VecDeque::new(),
        }
    }

    pub fn get(&self, k: &K) -> Option<&V> {
        self.map.get(k)
    }

    pub fn insert(&mut self, k: K, v: V) {
        if self.map.insert(k.clone(), v).is_none() {
            self.order.push_back(k);
        }
        while self.map.len() > self.cap {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&old);
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
mod cache_tests {
    use super::{
        BoundedCache, PrivilegeDropEligibility, check_path_readable_by, privilege_drop_eligibility,
    };

    #[test]
    fn oldest_entries_go_first() {
        let mut c = BoundedCache::new(2);
        c.insert(1, "a");
        c.insert(2, "b");
        c.insert(1, "a2");
        c.insert(3, "c");
        assert_eq!(
            (c.get(&1), c.get(&2), c.get(&3), c.len()),
            (None, Some(&"b"), Some(&"c"), 2)
        );
    }

    #[test]
    fn privilege_drop_requires_root_and_setuid_setgid_caps() {
        assert_eq!(
            privilege_drop_eligibility("Uid:\t0\t0\t0\t0\nCapEff:\t000001ffffffffff\n"),
            PrivilegeDropEligibility::Allowed
        );
        // Systemd 256+ strips CAP_SETUID (bit 7 = 0x80) when User=root + NoNewPrivileges=true.
        assert_eq!(
            privilege_drop_eligibility("Uid:\t0\t0\t0\t0\nCapEff:\t000001ffffffff7f\n"),
            PrivilegeDropEligibility::MissingCapabilities(0x0000_01ff_ffff_ff7f)
        );
        assert_eq!(
            privilege_drop_eligibility("Uid:\t0\t0\t0\t0\nCapEff:\t000001ffffffffbf\n"),
            PrivilegeDropEligibility::MissingCapabilities(0x0000_01ff_ffff_ffbf)
        );
        assert_eq!(
            privilege_drop_eligibility("Uid:\t1000\t1000\t1000\t1000\nCapEff:\t0000000000000000\n"),
            PrivilegeDropEligibility::NotRoot
        );
    }

    #[test]
    fn path_readable_check_catches_untraversable_archive_ancestor() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        // `tempfile::tempdir_in` defaults to 0700; make the test root world-traversable.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let archive = dir.path().join("archive");
        let files = archive.join("originals/ing/files");
        std::fs::create_dir_all(&files).unwrap();
        let clip = files.join("C0001.MP4");
        std::fs::write(&clip, b"data").unwrap();
        std::fs::set_permissions(&clip, std::fs::Permissions::from_mode(0o444)).unwrap();

        // Restrict archive root to 0750 (not world-traversable) and test with an unrelated uid/gid.
        std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o750)).unwrap();
        let err = check_path_readable_by(&clip, 65534, 65534).unwrap_err();
        assert_eq!(err.0, archive);
        assert_eq!(err.1, 0o750);

        // Once archive root is 0755, an unprivileged media user can traverse and read the 0444 clip.
        std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(check_path_readable_by(&clip, 65534, 65534).is_ok());
    }
}
