//! On-demand VOD HLS playlist generation and continuous MPEG-TS segmenter session manager.
//!
//! Why HLS in addition to `/stream` (fragmented MP4):
//! - Apple `AVFoundation` (iOS Safari and macOS Safari) does not play unbounded chunked
//!   fragmented MP4 over plain `<video src>`; it requires VOD HLS (`.m3u8` + `.ts`) for live
//!   transcoded playback, scrubbing, AirPlay, and PiP.
//! - Chromium and Firefox play the exact same HLS endpoints via `hls.js` (MSE), gaining
//!   segment-cached scrubbing and seamless segment-boundary ABR switching across all browsers.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use serde::Deserialize;
use tapelib_core::id::ContentId;
use tapelib_media::MediaInspection;
use tokio::io::AsyncReadExt as _;
use tokio::process::Child;

use crate::media::{MediaRuntime, inspect_isolated, tapelib_binary};
use crate::{ApiFailure, api_err};

/// Target duration in seconds per MPEG-TS HLS segment.
pub const SEGMENT_SECS: u32 = 4;
/// RFC 8216 `EXT-X-TARGETDURATION` ceiling (leaves headroom for GOP/audio rounding).
const TARGET_DURATION_SECS: u32 = 6;
/// Stop an idle background transcode worker if no segment is requested for this long.
const IDLE_WORKER_TIMEOUT: Duration = Duration::from_secs(45);
/// Evict cached HLS segment directories after this long without access.
const SESSION_TTL: Duration = Duration::from_mins(15);
/// Disk budget for temporary HLS segments across all active sessions.
const MAX_CACHE_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum time to wait for a freshly-requested segment to be encoded.
const SEGMENT_WAIT_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct HlsQualityQuery {
    /// `auto`, `remux`, `1080p`, `720p`, `480p`, or `360p`.
    #[serde(default)]
    pub quality: String,
}

struct ActiveWorker {
    child: Child,
    /// A slot of `MediaRuntime`'s transcode limit, freed when the worker is dropped.
    _permit: tokio::sync::OwnedSemaphorePermit,
    start_segment: u32,
    stderr: Arc<Mutex<String>>,
}

struct HlsSession {
    dir: PathBuf,
    worker: Option<ActiveWorker>,
    last_access: Instant,
}

impl Drop for HlsSession {
    fn drop(&mut self) {
        if let Some(mut w) = self.worker.take() {
            let _ = w.child.start_kill();
        }
    }
}

/// Manages bounded temporary MPEG-TS HLS transcode sessions under `$TMPDIR/tapelib-hls-<pid>`.
pub struct HlsManager {
    base_dir: PathBuf,
    sessions: Mutex<HashMap<(ContentId, String), Arc<tokio::sync::Mutex<HlsSession>>>>,
}

impl std::fmt::Debug for HlsManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HlsManager")
            .field("base_dir", &self.base_dir)
            .finish_non_exhaustive()
    }
}

impl Default for HlsManager {
    fn default() -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let tmp = std::env::temp_dir();
        sweep_stale_dirs(&tmp);
        let seq = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let base_dir = tmp.join(format!("tapelib-hls-{}-{seq}", std::process::id()));
        Self {
            base_dir,
            sessions: Mutex::new(HashMap::new()),
        }
    }
}

impl Drop for HlsManager {
    fn drop(&mut self) {
        if let Ok(mut map) = self.sessions.lock() {
            map.clear();
        }
        let _ = std::fs::remove_dir_all(&self.base_dir);
    }
}

impl HlsManager {
    fn session_for(&self, cid: ContentId, quality: &str) -> Arc<tokio::sync::Mutex<HlsSession>> {
        let key = (cid, quality.to_owned());
        let mut map = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.entry(key)
            .or_insert_with(|| {
                let cid_s = cid.to_string();
                let short = &cid_s[..cid_s.len().min(28)];
                let dir = self.base_dir.join(format!("{short}_{quality}"));
                Arc::new(tokio::sync::Mutex::new(HlsSession {
                    dir,
                    worker: None,
                    last_access: Instant::now(),
                }))
            })
            .clone()
    }

    /// Stops the workers of `cid` in other qualities than `quality` whose session is not in
    /// use right now (never waits: the caller holds its own session).
    pub fn stop_other_qualities(&self, cid: ContentId, quality: &str) {
        let others: Vec<Arc<tokio::sync::Mutex<HlsSession>>> = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|((c, q), _)| *c == cid && q != quality)
            .map(|(_, s)| s.clone())
            .collect();
        for s in others {
            if let Ok(mut sess) = s.try_lock()
                && let Some(mut w) = sess.worker.take()
            {
                let _ = w.child.start_kill();
            }
        }
    }

    /// Stops idle transcode workers and prunes old segment directories when over budget.
    pub async fn cleanup_idle(&self) {
        let entries: Vec<((ContentId, String), Arc<tokio::sync::Mutex<HlsSession>>)> = {
            let map = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };

        let mut dir_sizes: Vec<((ContentId, String), PathBuf, Instant, u64)> = Vec::new();
        let mut total_bytes: u64 = 0;

        for (key, sess_arc) in entries {
            let mut sess = sess_arc.lock().await;
            let idle = sess.last_access.elapsed();
            if idle > IDLE_WORKER_TIMEOUT
                && let Some(mut w) = sess.worker.take()
            {
                let _ = w.child.start_kill();
                let _ = w.child.wait().await;
            }
            if idle > SESSION_TTL && sess.worker.is_none() {
                let dir = sess.dir.clone();
                drop(sess);
                let _ = std::fs::remove_dir_all(&dir);
                let mut map = self
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                map.remove(&key);
                continue;
            }
            let bytes = dir_byte_size(&sess.dir);
            total_bytes = total_bytes.saturating_add(bytes);
            dir_sizes.push((key, sess.dir.clone(), sess.last_access, bytes));
        }

        if total_bytes > MAX_CACHE_BYTES {
            dir_sizes.sort_by_key(|(_, _, last, _)| *last);
            for (key, dir, _, bytes) in dir_sizes {
                if total_bytes <= MAX_CACHE_BYTES / 2 {
                    break;
                }
                let maybe_sess = {
                    let map = self
                        .sessions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    map.get(&key).cloned()
                };
                if let Some(sess_arc) = maybe_sess {
                    let sess = sess_arc.lock().await;
                    if sess.worker.is_none() {
                        let _ = std::fs::remove_dir_all(&dir);
                        total_bytes = total_bytes.saturating_sub(bytes);
                        drop(sess);
                        let mut map = self
                            .sessions
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        map.remove(&key);
                    }
                }
            }
        }
    }
}

fn dir_byte_size(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

fn seg_file_path(dir: &Path, index: u32) -> PathBuf {
    dir.join(format!("seg_{index:06}.ts"))
}

fn highest_ready_segment_from(dir: &Path, start_segment: u32) -> Option<u32> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut best: Option<u32> = None;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        let Some(num_str) = s.strip_prefix("seg_").and_then(|r| r.strip_suffix(".ts")) else {
            continue;
        };
        if let Ok(idx) = num_str.parse::<u32>()
            && idx >= start_segment
        {
            best = Some(best.map_or(idx, |b| b.max(idx)));
        }
    }
    best
}

/// Computes segment durations for a clip of length `duration_s`.
/// Avoids creating tiny trailing fragments (< 0.35s) by absorbing them into the final segment.
#[must_use]
pub fn segment_durations(duration_s: f64) -> Vec<f64> {
    let seg = f64::from(SEGMENT_SECS);
    if !duration_s.is_finite() || duration_s <= seg + 0.35 {
        return vec![duration_s.clamp(0.5, f64::from(TARGET_DURATION_SECS))];
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let full = (duration_s / seg).floor() as usize;
    #[allow(clippy::cast_precision_loss)]
    let rem = duration_s - (full as f64) * seg;
    let mut out = vec![seg; full];
    if rem >= 0.35 {
        out.push(rem);
    } else if let Some(last) = out.last_mut() {
        *last += rem;
    }
    out
}

fn can_remux_source(info: &MediaInspection) -> bool {
    let video = info.video.iter().find(|v| !v.is_image);
    let is_h264 = video.is_some_and(|v| v.codec == "video/x-h264");
    let has_audio = !info.audio.is_empty();
    let audio_is_aac = info
        .audio
        .first()
        .is_some_and(|a| a.codec == "audio/mpeg" && a.caps.contains("mpegversion=(int)4"));
    is_h264 && (!has_audio || audio_is_aac)
}

fn normalize_hls_quality(raw: &str, info: &MediaInspection) -> Result<&'static str, ApiFailure> {
    let can_remux = can_remux_source(info);
    let src_h = info
        .video
        .iter()
        .find(|v| !v.is_image)
        .map_or(0, |v| v.height);
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(if can_remux && src_h <= 1080 {
            "remux"
        } else {
            "720p"
        }),
        "remux" | "copy" => {
            if can_remux {
                Ok("remux")
            } else {
                Err(api_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "cannot-remux",
                    "source stream requires transcoding for browser HLS playback",
                ))
            }
        }
        "1080p" | "1080" => Ok("1080p"),
        "720p" | "720" => Ok("720p"),
        "480p" | "480" => Ok("480p"),
        "360p" | "360" => Ok("360p"),
        other => Err(api_err(
            StatusCode::BAD_REQUEST,
            "bad-request",
            format!("unknown HLS quality {other:?}"),
        )),
    }
}

fn variant_dims_and_fps(src_w: u32, src_h: u32, src_fps: f64, tier: &str) -> (u32, u32, f64, u32) {
    if tier == "remux" {
        let fps = if src_fps > 0.0 { src_fps } else { 30.0 };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let bw = ((f64::from(src_w) * f64::from(src_h) * fps * 0.10) as u32)
            .clamp(1_000_000, 14_000_000);
        return (src_w.max(2), src_h.max(2), fps, bw);
    }
    let max_h = match tier {
        "1080p" => 1080,
        "480p" => 480,
        "360p" => 360,
        _ => 720,
    };
    let h = src_h.min(max_h).max(2) & !1;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let w =
        ((f64::from(h) * f64::from(src_w) / f64::from(src_h.max(1))).round() as u32).max(2) & !1;
    let fps_cap = if max_h <= 480 { 30.0 } else { 60.0 };
    let fps = if src_fps > fps_cap {
        fps_cap
    } else if src_fps <= 0.0 {
        30.0
    } else {
        src_fps
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let v_bps = ((f64::from(w) * f64::from(h) * fps * 0.075) as u32).clamp(350_000, 6_000_000);
    (w, h, fps, v_bps + 128_000)
}

fn codecs_attr(w: u32, h: u32, fps: f64, has_audio: bool) -> String {
    // Constrained Baseline profile (42c0) with H.264 level matching resolution & frame rate:
    // 1f = 3.1 (720p30), 20 = 3.2 (720p60), 28 = 4.0 (1080p30), 2a = 4.2 (1080p60).
    let level = if h > 720 || w > 1280 {
        if fps > 35.0 { "2a" } else { "28" }
    } else if h > 480 && fps > 35.0 {
        "20"
    } else {
        "1f"
    };
    if has_audio {
        format!("avc1.42c0{level},mp4a.40.2")
    } else {
        format!("avc1.42c0{level}")
    }
}

/// Generates an RFC 8216 HLS master playlist listing all available live variants.
pub fn build_master_playlist(info: &MediaInspection) -> Result<String, ApiFailure> {
    let video = info
        .video
        .iter()
        .find(|v| !v.is_image)
        .ok_or_else(|| api_err(StatusCode::UNPROCESSABLE_ENTITY, "no-video", "not a video"))?;
    let has_audio = !info.audio.is_empty();
    let can_remux = can_remux_source(info);

    // Put the default startup variant first (Safari & hls.js start on the first variant).
    let mut tiers: Vec<&'static str> = Vec::new();
    if can_remux && video.height <= 1080 {
        tiers.push("remux");
    }
    tiers.push("720p");
    if can_remux && video.height > 1080 {
        tiers.push("remux");
    }
    if video.height > 720 {
        tiers.push("1080p");
    }
    tiers.push("480p");
    tiers.push("360p");

    let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-INDEPENDENT-SEGMENTS\n");
    for tier in tiers {
        let (w, h, fps, bw) = variant_dims_and_fps(video.width, video.height, video.fps, tier);
        let codecs = codecs_attr(w, h, fps, has_audio);
        let _ = write!(
            out,
            "#EXT-X-STREAM-INF:BANDWIDTH={bw},RESOLUTION={w}x{h},FRAME-RATE={fps:.3},CODECS=\"{codecs}\",NAME=\"{tier}\"\nindex.m3u8?quality={tier}\n"
        );
    }
    Ok(out)
}

/// Generates a deterministic VOD media playlist for `quality` covering `duration_s`.
#[must_use]
pub fn build_media_playlist(quality: &str, duration_s: f64) -> String {
    let durs = segment_durations(duration_s);
    let mut out = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{TARGET_DURATION_SECS}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-INDEPENDENT-SEGMENTS\n"
    );
    for (idx, dur) in durs.iter().enumerate() {
        let _ = write!(out, "#EXTINF:{dur:.3},\nseg/{idx}.ts?quality={quality}\n");
    }
    out.push_str("#EXT-X-ENDLIST\n");
    out
}

/// Serves `GET /v1/contents/{cid}/hls/master.m3u8`.
pub async fn master_playlist_response(
    rt: &Arc<MediaRuntime>,
    cid: ContentId,
    path: &Path,
) -> Result<Response, ApiFailure> {
    let info = inspect_isolated(rt, cid, path)
        .await
        .map_err(|e| api_err(StatusCode::UNPROCESSABLE_ENTITY, "inspect-failed", e))?;
    let body = build_master_playlist(&info)?;
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from(body),
    )
        .into_response())
}

/// Serves `GET /v1/contents/{cid}/hls/index.m3u8?quality=...`.
pub async fn media_playlist_response(
    rt: &Arc<MediaRuntime>,
    cid: ContentId,
    path: &Path,
    quality: &str,
) -> Result<Response, ApiFailure> {
    let info = inspect_isolated(rt, cid, path)
        .await
        .map_err(|e| api_err(StatusCode::UNPROCESSABLE_ENTITY, "inspect-failed", e))?;
    let dur = info
        .duration_s
        .filter(|d| d.is_finite() && *d > 0.0)
        .ok_or_else(|| {
            api_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown-duration",
                "cannot build VOD HLS playlist without container duration",
            )
        })?;
    let q = normalize_hls_quality(quality, &info)?;
    let body = build_media_playlist(q, dur);
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from(body),
    )
        .into_response())
}

/// Serves `GET /v1/contents/{cid}/hls/seg/{index}.ts?quality=...`, starting or seeking an
/// isolated `tape hls-stream` worker on demand and caching finalized segments.
pub async fn segment_response(
    rt: Arc<MediaRuntime>,
    cid: ContentId,
    path: &Path,
    quality: &str,
    index: u32,
) -> Result<Response, ApiFailure> {
    let info = inspect_isolated(&rt, cid, path)
        .await
        .map_err(|e| api_err(StatusCode::UNPROCESSABLE_ENTITY, "inspect-failed", e))?;
    let dur = info
        .duration_s
        .filter(|d| d.is_finite() && *d > 0.0)
        .ok_or_else(|| {
            api_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unknown-duration",
                "cannot serve VOD HLS segment without container duration",
            )
        })?;
    let total = u32::try_from(segment_durations(dur).len()).unwrap_or(1);
    if index >= total {
        return Err(api_err(
            StatusCode::NOT_FOUND,
            "segment-out-of-range",
            format!("segment {index} out of range (total {total})"),
        ));
    }
    let q = normalize_hls_quality(quality, &info)?;
    let sess_arc = rt.hls().session_for(cid, q);

    // Fast path + worker management under session mutex.
    let seg_path = {
        let mut sess = sess_arc.lock().await;
        sess.last_access = Instant::now();
        let target = seg_file_path(&sess.dir, index);
        if target.is_file() {
            target
        } else {
            // Check whether an existing worker is already heading straight toward `index`.
            let dir = sess.dir.clone();
            let mut keep_worker = false;
            if let Some(w) = sess.worker.as_mut() {
                let alive = matches!(w.child.try_wait(), Ok(None));
                if alive && w.start_segment <= index {
                    let latest = highest_ready_segment_from(&dir, w.start_segment)
                        .unwrap_or(w.start_segment);
                    if index <= latest.saturating_add(4) {
                        keep_worker = true;
                    }
                }
            }

            if !keep_worker {
                if let Some(mut old) = sess.worker.take() {
                    let _ = old.child.start_kill();
                    let _ = old.child.wait().await;
                }
                std::fs::create_dir_all(&sess.dir).map_err(|e| {
                    api_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "hls-io",
                        format!("create hls dir: {e}"),
                    )
                })?;

                // Every transcode counts against one limit (live streams, posters, HLS). A
                // viewer switching quality frees the other quality's worker first.
                let permit = match rt.transcode_permits().try_acquire_owned() {
                    Ok(p) => p,
                    Err(_) => {
                        rt.hls().stop_other_qualities(cid, q);
                        rt.transcode_permits().try_acquire_owned().map_err(|_| {
                            api_err(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "busy",
                                "every transcode slot is in use; retry shortly",
                            )
                        })?
                    }
                };

                if let Some(parent) = sess.dir.parent() {
                    crate::media::chown_for_media(parent);
                }
                crate::media::chown_for_media(&sess.dir);
                let bin = tapelib_binary();
                let mut cmd = crate::media::media_command_for(&bin, path);
                cmd.arg("hls-stream")
                    .arg(path)
                    .arg("--quality")
                    .arg(q)
                    .arg("--start-segment")
                    .arg(index.to_string())
                    .arg("--segment-secs")
                    .arg(SEGMENT_SECS.to_string())
                    .arg("--out-dir")
                    .arg(&sess.dir)
                    .env("ORC_CODE", "backup")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);

                let mut child = cmd.spawn().map_err(|e| {
                    tracing::warn!("hls-stream spawn failed for {}: {e}", path.display());
                    api_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "hls-spawn",
                        format!("could not spawn {}: {e}", bin.display()),
                    )
                })?;
                let stderr_buf = Arc::new(Mutex::new(String::new()));
                if let Some(mut se) = child.stderr.take() {
                    let buf_clone = stderr_buf.clone();
                    tokio::spawn(async move {
                        let mut bytes = Vec::new();
                        let _ = se.read_to_end(&mut bytes).await;
                        if !bytes.is_empty() {
                            let text = String::from_utf8_lossy(&bytes).trim().to_owned();
                            tracing::debug!("tape hls-stream stderr: {text}");
                            *buf_clone
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = text;
                        }
                    });
                }

                sess.worker = Some(ActiveWorker {
                    child,
                    _permit: permit,
                    start_segment: index,
                    stderr: stderr_buf,
                });

                // Spawn idle watchdog & cache reaper for this runtime.
                let rt_bg = rt.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(IDLE_WORKER_TIMEOUT + Duration::from_secs(2)).await;
                    rt_bg.hls().cleanup_idle().await;
                });
            }
            target
        }
    };

    // Wait for the atomic rename of `seg_{index:06}.ts` to complete.
    let deadline = Instant::now() + SEGMENT_WAIT_TIMEOUT;
    loop {
        if let Ok(bytes) = tokio::fs::read(&seg_path).await
            && !bytes.is_empty()
        {
            return Ok((
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "video/mp2t"),
                    (header::CACHE_CONTROL, "private, max-age=3600"),
                    (header::ACCEPT_RANGES, "bytes"),
                ],
                Body::from(bytes),
            )
                .into_response());
        }

        // Check whether the worker exited before producing this segment.
        {
            let mut sess = sess_arc.lock().await;
            sess.last_access = Instant::now();
            if let Some(w) = sess.worker.as_mut()
                && let Ok(Some(status)) = w.child.try_wait()
            {
                let err_msg = w
                    .stderr
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                sess.worker = None;
                // Re-check file once in case rename happened just before exit.
                if let Ok(bytes) = tokio::fs::read(&seg_path).await
                    && !bytes.is_empty()
                {
                    return Ok((
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, "video/mp2t"),
                            (header::CACHE_CONTROL, "private, max-age=3600"),
                            (header::ACCEPT_RANGES, "bytes"),
                        ],
                        Body::from(bytes),
                    )
                        .into_response());
                }
                return Err(api_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "hls-transcode-failed",
                    if err_msg.is_empty() {
                        format!("hls-stream exited ({status}) before producing segment {index}")
                    } else {
                        err_msg
                    },
                ));
            }
        }

        if Instant::now() >= deadline {
            return Err(api_err(
                StatusCode::GATEWAY_TIMEOUT,
                "hls-timeout",
                format!("timed out waiting for HLS segment {index}"),
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use tapelib_media::{AudioStreamInfo, VideoStreamInfo};

    fn sample_inspection(codec: &str, h: u32, fps: f64, has_audio: bool) -> MediaInspection {
        #[allow(clippy::cast_possible_truncation)]
        let fps_num = fps as i32;
        MediaInspection {
            container: Some("video/mpegts".into()),
            duration_s: Some(263.838),
            seekable: true,
            video: vec![VideoStreamInfo {
                codec: codec.into(),
                width: (h * 16) / 9,
                height: h,
                fps,
                fps_num,
                fps_den: 1,
                par_num: 1,
                par_den: 1,
                bitrate: None,
                max_bitrate: None,
                depth: Some(8),
                interlaced: false,
                is_image: false,
                caps: codec.into(),
                tags: BTreeMap::default(),
            }],
            audio: if has_audio {
                vec![AudioStreamInfo {
                    codec: "audio/mpeg".into(),
                    channels: 2,
                    sample_rate: 48_000,
                    bitrate: Some(128_000),
                    max_bitrate: None,
                    depth: None,
                    language: None,
                    caps: "audio/mpeg, mpegversion=(int)4".into(),
                    tags: BTreeMap::default(),
                }]
            } else {
                vec![]
            },
            subtitles: vec![],
            tags: BTreeMap::default(),
        }
    }

    #[test]
    fn segment_durations_absorbs_tiny_tail() {
        let d = segment_durations(8.1);
        assert_eq!(d.len(), 2);
        assert!((d[0] - 4.0).abs() < 1e-6);
        assert!((d[1] - 4.1).abs() < 1e-6);

        let d2 = segment_durations(263.838);
        assert_eq!(d2.len(), 66);
        assert!((d2[65] - 3.838).abs() < 1e-3);
    }

    #[test]
    fn master_playlist_omits_audio_codec_when_silent() {
        let info = sample_inspection("video/x-h265", 720, 60.0, false);
        let m = build_master_playlist(&info).unwrap();
        assert!(m.contains("CODECS=\"avc1.42c020\""));
        assert!(!m.contains("mp4a.40.2"));
        assert!(!m.contains("quality=remux"));
        assert!(m.contains("index.m3u8?quality=720p"));
    }

    #[test]
    fn master_playlist_includes_remux_first_for_h264_aac() {
        let info = sample_inspection("video/x-h264", 1080, 30.0, true);
        let m = build_master_playlist(&info).unwrap();
        let remux_pos = m.find("quality=remux").unwrap();
        let p720_pos = m.find("quality=720p").unwrap();
        assert!(remux_pos < p720_pos);
        assert!(m.contains("mp4a.40.2"));
    }

    #[test]
    fn media_playlist_is_vod_with_endlist() {
        let pl = build_media_playlist("720p", 10.0);
        assert!(pl.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
        assert!(pl.contains("seg/0.ts?quality=720p"));
        assert!(pl.contains("seg/1.ts?quality=720p"));
        assert!(pl.contains("seg/2.ts?quality=720p"));
        assert!(pl.ends_with("#EXT-X-ENDLIST\n"));
    }
}

/// Removes `tapelib-hls-<pid>` directories of processes that are gone (a crash or SIGKILL
/// skips `Drop`, which would leave segments in `$TMPDIR` for good).
fn sweep_stale_dirs(tmp: &Path) {
    let Ok(rd) = std::fs::read_dir(tmp) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("tapelib-hls-"))
            .and_then(|rest| rest.split('-').next())
            .and_then(|p| p.parse::<u32>().ok())
        else {
            continue;
        };
        if pid != std::process::id() && !Path::new(&format!("/proc/{pid}")).exists() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

#[cfg(test)]
mod sweep_tests {
    #[test]
    fn stale_segment_dirs_of_dead_processes_are_removed() {
        let t = tempfile::tempdir().unwrap();
        // PIDs above the kernel maximum (2^22) never exist.
        let dead = t.path().join("tapelib-hls-4294967");
        let mine = t.path().join(format!("tapelib-hls-{}", std::process::id()));
        let other = t.path().join("unrelated");
        for d in [&dead, &mine, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        super::sweep_stale_dirs(t.path());
        assert!(!dead.exists());
        assert!(mine.exists() && other.exists());
    }
}
