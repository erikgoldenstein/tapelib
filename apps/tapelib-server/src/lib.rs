//! tapelib-server: the archive behind the v1 API, over HTTPS with mutual TLS.
//!
//! Every archive call runs on a blocking thread. Uploads take a shared lock (they only touch
//! their own staging object); everything else takes the exclusive one.

pub mod access;
pub mod analysis;
pub mod config;
pub mod enroll;
pub mod fixity;
pub mod hls;
pub mod media;
pub mod tls;
pub mod workbench;
pub mod worklog;

pub use tls::Revocations;
use tls::{peer_of, tls_config};

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use futures_util::TryStreamExt as _;
use jiff::SignedDuration;
use serde::Deserialize;
use tapelib_api::{ApiError, Begin, Health, IngestStatus, Role, ScannedBody};
use tapelib_core::event::Verification;
use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::protection::{Location, Policy};
use tapelib_core::wire::{Offered, SourceEvidence};
use tapelib_ports::{Immutability, NoImmutability, SystemClock};
use tapelib_store::{Archive, Config as StoreConfig, Error};
use tokio_util::io::{StreamReader, SyncIoBridge};

pub use config::Config;

/// Who is calling (from the client certificate).
#[derive(Debug, Clone)]
pub struct Peer {
    pub role: Role,
    pub name: String,
    /// Certificate serial, lowercase hex without separators.
    pub serial: String,
}

/// Typed live notification broadcast to `GET /v1/events` (SSE).
#[derive(Debug, Clone)]
pub enum LiveEvent {
    Journal(String),
    AnalysisUpdated {
        content: ContentId,
        analyzer: String,
        run_id: String,
        revision: u64,
    },
}

#[derive(Clone)]
pub struct AppState {
    pub archive: Arc<Mutex<Archive>>,
    /// Typed events for `GET /v1/events` (SSE): journal entries and analysis completions.
    pub events: tokio::sync::broadcast::Sender<LiveEvent>,
    pub staging: tapelib_store::Staging,
    pub incoming: tapelib_store::derived::Incoming,
    pub cfg: Arc<Config>,
    pub enroll: Arc<enroll::EnrollmentStore>,
    pub media: Arc<media::MediaRuntime>,
    /// Independent modular content-analysis runtime (`derived/analysis.db` + registry + leases).
    pub analysis: Arc<analysis::AnalysisRuntime>,
    /// One fixity run at a time (API and scheduler).
    pub fixity_gate: Arc<tokio::sync::Mutex<()>>,
    /// Health facts, readable without the archive lock.
    pub snapshot: Arc<SnapshotCell>,
    /// Read-only catalog connections for library queries.
    pub reader: Arc<ReadPool>,
    /// Organized library and card sessions, per journal position.
    pub library: Arc<LibraryMemo>,
    /// Revoked certificate serials.
    pub revocations: Arc<Revocations>,
    /// Active/recently seen worker nodes (recorded from authenticated `Role::Worker` / `Role::Analyzer` mTLS traffic).
    pub workers: Arc<WorkerTracker>,
    /// Live operational/error log ring buffer merged into `GET /v1/jobs/overview`.
    pub live_log: Arc<worklog::LiveLog>,
    /// Recent render failures reported by render workers (`POST /v1/renders/{id}/fail`),
    /// persisted to `derived/render_failures.json` so failed jobs surface in the UI instead of
    /// retrying silently forever.
    pub render_failures: Arc<RenderFailureTracker>,
}

/// One recorded render failure for a project.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct RenderFailure {
    pub project: ContentId,
    pub error: String,
    pub tool: String,
    pub worker: String,
    pub failed_at: String,
    pub attempts: u32,
}

/// Request body for `POST /v1/renders/{id}/fail`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct RenderFailReq {
    pub error: String,
    #[serde(default)]
    pub tool: String,
}

/// Tracks render failures per project (backed by `derived/render_failures.json`) with retry
/// backoff so permanently failing renders stop re-downloading originals every 30 s.
#[derive(Debug)]
pub struct RenderFailureTracker {
    path: std::path::PathBuf,
    entries: Mutex<std::collections::BTreeMap<ContentId, RenderFailure>>,
}

impl RenderFailureTracker {
    fn open(root: &Path) -> Self {
        let path = root.join("derived/render_failures.json");
        let entries = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    fn save_locked(path: &Path, map: &std::collections::BTreeMap<ContentId, RenderFailure>) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            if let Ok(bytes) = serde_json::to_vec_pretty(map) {
                let tmp = parent.join(format!(".render_failures.{}.tmp", std::process::id()));
                if std::fs::write(&tmp, &bytes).is_ok() {
                    let _ = std::fs::rename(&tmp, path);
                }
            }
        }
    }

    pub fn record(
        &self,
        project: ContentId,
        error: String,
        tool: String,
        worker: String,
    ) -> RenderFailure {
        let mut g = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let attempts = g
            .get(&project)
            .map_or(1, |prev| prev.attempts.saturating_add(1));
        let entry = RenderFailure {
            project,
            error,
            tool,
            worker,
            failed_at: jiff::Timestamp::now().to_string(),
            attempts,
        };
        g.insert(project, entry.clone());
        Self::save_locked(&self.path, &g);
        entry
    }

    pub fn clear(&self, project: ContentId) {
        let mut g = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.remove(&project).is_some() {
            Self::save_locked(&self.path, &g);
        }
    }

    pub fn list(&self) -> Vec<RenderFailure> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Returns true if `project` should be skipped right now because it has permanently failed
    /// (>= 3 attempts) or is still inside its retry cooldown window.
    pub fn should_skip(&self, project: ContentId) -> bool {
        let g = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(f) = g.get(&project) else {
            return false;
        };
        if f.attempts >= 3 {
            return true;
        }
        let Ok(ts) = f.failed_at.parse::<jiff::Timestamp>() else {
            return false;
        };
        let elapsed_s = jiff::Timestamp::now().duration_since(ts).as_secs().max(0);
        let cooldown_s = if f.attempts == 1 { 60 } else { 300 };
        elapsed_s < cooldown_s
    }
}

/// Tracks worker nodes seen over mTLS (`CN = worker:<name>`), without touching the archive lock.
#[derive(Debug, Default)]
pub struct WorkerTracker {
    entries: Mutex<std::collections::BTreeMap<String, WorkerEntry>>,
}

#[derive(Debug)]
struct WorkerEntry {
    name: String,
    serial: String,
    last_seen: std::time::Instant,
    last_seen_at: String,
    last_route: String,
    encoder: Option<String>,
    driver: Option<String>,
    compute: Option<String>,
    used_compute_ms: u64,
    jobs_completed: u64,
    capabilities: std::collections::BTreeSet<String>,
    derivatives_uploaded: u64,
    renders_uploaded: u64,
}

fn header_str(headers: &axum::http::HeaderMap, name: &str, max_len: usize) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= max_len)
        .map(str::to_owned)
}

fn header_u64(headers: &axum::http::HeaderMap, name: &str) -> Option<u64> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

impl WorkerTracker {
    /// Returns `true` when this worker is seen for the first time since server start.
    fn note(
        &self,
        peer: &Peer,
        method: &axum::http::Method,
        route: &str,
        headers: &axum::http::HeaderMap,
        ok: bool,
    ) -> bool {
        if !matches!(peer.role, Role::Worker | Role::Analyzer) {
            return false;
        }
        let hw = header_str(headers, "x-tapelib-hw", 64);
        let driver = header_str(headers, "x-tapelib-worker-driver", 96);
        let compute = header_str(headers, "x-tapelib-worker-compute", 160);
        let job_ms = header_u64(headers, "x-tapelib-job-ms");
        let reported_used_ms = header_u64(headers, "x-tapelib-worker-used-ms");
        let now_str = jiff::Timestamp::now().to_string();
        let Ok(mut g) = self.entries.lock() else {
            return false;
        };
        let first_time = !g.contains_key(&peer.name);
        let entry = g.entry(peer.name.clone()).or_insert_with(|| WorkerEntry {
            name: peer.name.clone(),
            serial: peer.serial.clone(),
            last_seen: std::time::Instant::now(),
            last_seen_at: now_str.clone(),
            last_route: String::new(),
            encoder: None,
            driver: None,
            compute: None,
            used_compute_ms: 0,
            jobs_completed: 0,
            capabilities: std::collections::BTreeSet::new(),
            derivatives_uploaded: 0,
            renders_uploaded: 0,
        });
        entry.serial.clone_from(&peer.serial);
        entry.last_seen = std::time::Instant::now();
        entry.last_seen_at = now_str;
        entry.last_route = format!("{method} {route}");
        if let Some(enc) = hw {
            entry.encoder = Some(enc);
        }
        if let Some(drv) = driver {
            entry.driver = Some(drv);
        }
        if let Some(comp) = compute {
            entry.compute = Some(comp);
        }
        match route {
            "/v1/jobs/derived" | "/v1/jobs/proxies" | "/v1/derived/{cid}/{recipe}" => {
                entry.capabilities.insert("derivatives".to_owned());
            }
            "/v1/jobs/analyze/claim"
            | "/v1/jobs/analyze/{id}/complete"
            | "/v1/jobs/analyze/{id}/heartbeat"
            | "/v1/jobs/analyze/{id}/result"
            | "/v1/jobs/analyze/{id}/input/{idx}" => {
                entry.capabilities.insert("analysis".to_owned());
            }
            "/v1/jobs/renders" | "/v1/renders/{id}" => {
                entry.capabilities.insert("render".to_owned());
            }
            _ => {}
        }
        if ok && *method == axum::http::Method::POST {
            let completed_job = match route {
                "/v1/derived/{cid}/{recipe}" => {
                    entry.derivatives_uploaded += 1;
                    true
                }
                "/v1/renders/{id}" => {
                    entry.renders_uploaded += 1;
                    true
                }
                "/v1/jobs/analyze/{id}/complete" => true,
                _ => false,
            };
            if completed_job {
                entry.jobs_completed += 1;
                if let Some(ms) = job_ms {
                    entry.used_compute_ms = entry.used_compute_ms.saturating_add(ms);
                }
            }
        }
        if let Some(total_ms) = reported_used_ms {
            entry.used_compute_ms = entry.used_compute_ms.max(total_ms);
        }
        first_time
    }

    fn list(&self) -> Vec<WorkerNode> {
        let Ok(g) = self.entries.lock() else {
            return Vec::new();
        };
        g.values()
            .map(|e| {
                let ago = e.last_seen.elapsed().as_secs();
                WorkerNode {
                    name: e.name.clone(),
                    serial: e.serial.clone(),
                    online: ago <= 120,
                    last_seen_s_ago: ago,
                    last_seen_at: e.last_seen_at.clone(),
                    last_route: e.last_route.clone(),
                    encoder: e.encoder.clone(),
                    driver: e.driver.clone(),
                    compute: e.compute.clone(),
                    used_compute_ms: e.used_compute_ms,
                    jobs_completed: e.jobs_completed,
                    capabilities: e.capabilities.iter().cloned().collect(),
                    derivatives_uploaded: e.derivatives_uploaded,
                    renders_uploaded: e.renders_uploaded,
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct WorkerNode {
    pub name: String,
    pub serial: String,
    /// True when the worker checked in within the last 120 seconds.
    pub online: bool,
    pub last_seen_s_ago: u64,
    pub last_seen_at: String,
    pub last_route: String,
    pub encoder: Option<String>,
    /// Graphics / acceleration driver reported by the worker (e.g. `VA-API (iHD / i915)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    /// Compute capacity reported by the worker (CPU threads, RAM, GPU/iGPU model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute: Option<String>,
    /// Cumulative compute time spent on completed jobs, in milliseconds.
    #[serde(default)]
    pub used_compute_ms: u64,
    /// Total completed jobs (derivatives, renders, and analysis runs).
    #[serde(default)]
    pub jobs_completed: u64,
    pub capabilities: Vec<String>,
    pub derivatives_uploaded: u64,
    pub renders_uploaded: u64,
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct WorkersStatus {
    pub host_location: String,
    pub analysis_mode: config::AnalysisExecutor,
    pub enrollment_enabled: bool,
    pub workers: Vec<WorkerNode>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState").finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct ApiFailure(StatusCode, Box<ApiError>);

impl IntoResponse for ApiFailure {
    fn into_response(self) -> Response {
        (self.0, Json(*self.1)).into_response()
    }
}

fn api_err(status: StatusCode, code: &str, message: impl ToString) -> ApiFailure {
    ApiFailure(
        status,
        Box::new(ApiError {
            code: code.into(),
            message: message.to_string(),
            failure: None,
            have: None,
        }),
    )
}

impl From<Error> for ApiFailure {
    fn from(e: Error) -> Self {
        match e {
            Error::Failed(f) => ApiFailure(
                StatusCode::UNPROCESSABLE_ENTITY,
                Box::new(ApiError {
                    code: "failed".into(),
                    message: f.reason.clone(),
                    failure: Some(f),
                    have: None,
                }),
            ),
            Error::Offset { have, .. } => ApiFailure(
                StatusCode::CONFLICT,
                Box::new(ApiError {
                    code: "offset".into(),
                    message: e.to_string(),
                    failure: None,
                    have: Some(have),
                }),
            ),
            Error::WrongState { .. } => api_err(StatusCode::CONFLICT, "wrong-state", e),
            Error::UnsafeReclaim { .. } => api_err(StatusCode::CONFLICT, "unsafe-reclaim", e),
            Error::CopyRetired { .. } => api_err(StatusCode::CONFLICT, "copy-retired", e),
            Error::StaleVerification { .. } => {
                api_err(StatusCode::CONFLICT, "stale-verification", e)
            }
            Error::UnknownIngest(_) => api_err(StatusCode::NOT_FOUND, "not-found", e),
            Error::BadPath(_) | Error::Mismatch { .. } => {
                api_err(StatusCode::BAD_REQUEST, "bad-request", e)
            }
            Error::ReadOnly(_) => api_err(StatusCode::SERVICE_UNAVAILABLE, "read-only", e),
            other => {
                tracing::error!("{other}");
                api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", other)
            }
        }
    }
}

type ApiResult<T> = Result<Json<T>, ApiFailure>;

fn poisoned<T>(_: T) -> ApiFailure {
    api_err(
        StatusCode::SERVICE_UNAVAILABLE,
        "poisoned",
        "archive lock poisoned",
    )
}

fn schedule_exit_on_poison() {
    tracing::error!("archive lock is poisoned; exiting so the supervisor can restart cleanly");
    if cfg!(not(test)) && std::env::var_os("TAPELIB_NO_EXIT_ON_POISON").is_none() {
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            std::process::exit(1);
        });
    }
}

/// Runs `f` with the archive locked exclusively on a blocking thread.
async fn with_archive<T: Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&mut Archive) -> Result<T, ApiFailure> + Send + 'static,
) -> Result<T, ApiFailure> {
    let a = st.archive.clone();
    let snap = st.snapshot.clone();
    let actor = ACTOR.try_with(Clone::clone).ok();
    tokio::task::spawn_blocking(move || {
        let Ok(mut g) = a.lock() else {
            schedule_exit_on_poison();
            return Err(poisoned(()));
        };
        g.set_request_actor(actor);
        let r = f(&mut g);
        g.set_request_actor(None);
        snap.refresh(&g);
        r
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?
}

fn ingest_id(s: &str) -> Result<IngestId, ApiFailure> {
    s.parse().map_err(|_| {
        api_err(
            StatusCode::BAD_REQUEST,
            "bad-request",
            format!("bad ingest id {s}"),
        )
    })
}

fn content_id(s: &str) -> Result<ContentId, ApiFailure> {
    s.parse().map_err(|_| {
        api_err(
            StatusCode::BAD_REQUEST,
            "bad-request",
            format!("bad content id {s}"),
        )
    })
}

/// Opens the archive described by the configuration.
pub fn open_archive(cfg: &Config) -> Result<Archive, Error> {
    let immutability: Box<dyn Immutability> = match cfg.immutability.as_str() {
        "zfs" => Box::new(
            tapelib_immutability_zfs::Zfs::detect(&cfg.root.join("originals")).map_err(|e| {
                Error::Io {
                    path: cfg.root.clone(),
                    source: e,
                }
            })?,
        ),
        _ => Box::new(NoImmutability),
    };
    let loc = |l: &config::LocationCfg| Location {
        id: l.id.clone(),
        device: l.device.clone(),
        domain: l.domain,
        max_age: SignedDuration::from_hours(24 * l.max_age_days),
    };
    let mut a = Archive::open(
        StoreConfig {
            root: cfg.root.clone(),
            location: loc(&cfg.location),
            store_kind: cfg.location.store.clone(),
            actor: format!("tapelib-server@{}", cfg.location.device),
            policy: Policy {
                numcopies: cfg.numcopies,
            },
        },
        immutability,
        Arc::new(SystemClock),
    )?;
    for note in &a.recovery_notes {
        tracing::warn!("recovery: {note}");
    }
    if let Some(k) = &cfg.fixity.signing_key {
        a.set_signing_key(k.clone())?;
    }
    let known = a.catalog().locations()?;
    for l in &cfg.locations {
        let l2 = loc(l);
        if !known.contains(&l2) {
            if a.read_only().is_some() {
                tracing::warn!(
                    "skipping declaration of location {} because archive is read-only",
                    l2.id
                );
            } else {
                a.declare(l2, &l.store)?;
            }
        }
    }
    Ok(a)
}

/// Verifies and adopts unknown `SEALED` ingest directories on disk into the journal (server stopped).
pub fn adopt_sealed_archive(cfg: &Config) -> Result<tapelib_store::AdoptReport, Error> {
    let immutability: Box<dyn Immutability> = match cfg.immutability.as_str() {
        "zfs" => Box::new(
            tapelib_immutability_zfs::Zfs::detect(&cfg.root.join("originals")).map_err(|e| {
                Error::Io {
                    path: cfg.root.clone(),
                    source: e,
                }
            })?,
        ),
        _ => Box::new(NoImmutability),
    };
    let loc = Location {
        id: cfg.location.id.clone(),
        device: cfg.location.device.clone(),
        domain: cfg.location.domain,
        max_age: SignedDuration::from_hours(24 * cfg.location.max_age_days),
    };
    Archive::adopt_sealed(
        StoreConfig {
            root: cfg.root.clone(),
            location: loc,
            store_kind: cfg.location.store.clone(),
            actor: format!("tapelib-server@{}", cfg.location.device),
            policy: Policy {
                numcopies: cfg.numcopies,
            },
        },
        immutability,
        Arc::new(SystemClock),
    )
}

#[derive(utoipa::OpenApi)]
#[openapi(
    info(
        title = "tapelib v1",
        description = "The tapelib archive API, served over HTTPS with mutual TLS. The client certificate's common name `<role>:<name>` decides what a caller may do (Inv. 10)."
    ),
    tags(
        (name = "ingest", description = "Card ingests and imports (agents)"),
        (name = "contents", description = "Originals by content ID"),
        (name = "custody", description = "Verifications, fixity, hash lists"),
        (name = "library", description = "Clips, shoots, clock periods, views"),
        (name = "derived", description = "Proxies and decode health (workers)"),
        (name = "edit", description = "Checkout, projects and renders"),
        (name = "ops", description = "Health, metrics, events")
    )
)]
struct ApiDoc;

/// Every route with its OpenAPI description; one declaration keeps them in step.
fn api() -> (Router<AppState>, utoipa::openapi::OpenApi) {
    use utoipa::OpenApi as _;
    use utoipa_axum::router::OpenApiRouter;
    use utoipa_axum::routes;
    OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(health))
        .routes(routes!(workers_status))
        .routes(routes!(jobs_overview))
        .routes(routes!(begin, list))
        .routes(routes!(status))
        .routes(routes!(staged))
        .routes(routes!(seal))
        .routes(routes!(fail))
        .routes(routes!(manifest))
        .routes(routes!(override_format))
        .routes(routes!(staged_len))
        .routes(routes!(download, upload, delete_content))
        .routes(routes!(whereis))
        .routes(routes!(content_metadata))
        .routes(routes!(content_stream))
        .routes(routes!(content_hls_master))
        .routes(routes!(content_hls_index))
        .routes(routes!(content_hls_segment))
        .routes(routes!(content_poster))
        .routes(routes!(content_sprite))
        .routes(routes!(content_scrub_stream))
        .routes(routes!(content_analysis))
        .routes(routes!(content_analyze_now))
        .routes(routes!(analysis_overview))
        .routes(routes!(analysis::list_analyzers))
        .routes(routes!(analysis::enqueue_analysis))
        .routes(routes!(analysis::claim_job))
        .routes(routes!(analysis::heartbeat_job))
        .routes(routes!(analysis::get_job_input))
        .routes(routes!(analysis::put_job_result))
        .routes(routes!(analysis::complete_job))
        .routes(routes!(analysis::fail_job))
        .routes(routes!(analysis::content_observations))
        .routes(routes!(analysis::content_fields))
        .routes(routes!(analysis::content_transcript))
        .routes(routes!(analysis::content_similar))
        .routes(routes!(analysis::clips_search_visual))
        .routes(routes!(workbench::content_chapters))
        .routes(routes!(workbench::get_markers, workbench::create_marker))
        .routes(routes!(workbench::remove_marker))
        .routes(routes!(workbench::list_selects, workbench::create_select))
        .routes(routes!(workbench::update_select, workbench::delete_select))
        .routes(routes!(workbench::export_select))
        .routes(routes!(workbench::render_select))
        .routes(routes!(analysis::list_proposals))
        .routes(routes!(analysis::accept_proposal))
        .routes(routes!(analysis::reject_proposal))
        .routes(routes!(hashlist))
        .routes(routes!(fixity_run))
        .routes(routes!(clips))
        .routes(routes!(clips_search))
        .routes(routes!(clips_search_parse))
        .routes(routes!(list_tags, update_tags))
        .routes(routes!(get_lut, delete_lut))
        .routes(routes!(upsert_lut_rule))
        .routes(routes!(delete_lut_rule))
        .routes(routes!(cards))
        .routes(routes!(infer_cards_route))
        .routes(routes!(proxy_jobs))
        .routes(routes!(derived_jobs))
        .routes(routes!(hls_playlist))
        .routes(routes!(get_derived, put_derived, add_derived))
        .routes(routes!(health_report))
        .routes(routes!(shoots))
        .routes(routes!(clock_period, clock_periods))
        .routes(routes!(shoot_decision))
        .routes(routes!(metrics))
        .routes(routes!(events))
        .routes(routes!(views))
        .routes(routes!(project_plan))
        .routes(routes!(render_jobs))
        .routes(routes!(render_failures))
        .routes(routes!(fail_render))
        .routes(routes!(get_render, put_render, add_render))
        .routes(routes!(enroll_ca))
        .routes(routes!(enroll_create_token))
        .routes(routes!(enroll_redeem))
        .merge(
            OpenApiRouter::new()
                .routes(routes!(scanned))
                .routes(routes!(offer))
                .routes(routes!(verify))
                .routes(routes!(have))
                .routes(routes!(verifications))
                .routes(routes!(reclaim))
                .routes(routes!(checkout, checkout_post))
                .routes(routes!(send_project, projects))
                .layer(axum::extract::DefaultBodyLimit::max(64 << 20)),
        )
        .merge(
            OpenApiRouter::new()
                .routes(routes!(list_luts, upload_lut))
                .layer(axum::extract::DefaultBodyLimit::max(20 << 20)),
        )
        .split_for_parts()
}

/// The OpenAPI document of the v1 API (`GET /v1/openapi.json`; the web client is generated
/// from it).
#[must_use]
pub fn openapi() -> utoipa::openapi::OpenApi {
    api().1
}

pub fn router(state: AppState) -> Router {
    let (routes, doc) = api();
    let doc = Arc::new(doc);
    routes
        .route(
            "/v1/openapi.json",
            get(move || {
                let doc = doc.clone();
                async move { Json((*doc).clone()) }
            }),
        )
        .route_layer(middleware::from_fn_with_state(state.clone(), authorize))
        .with_state(state)
}

/// Inv. 10: agents and verifiers can only add; reads need any role; the rest is admin.
/// When online enrollment is enabled (`tls.ca_key` configured), `GET /v1/enroll/ca` and
/// `POST /v1/enroll/redeem` are reachable without a client cert (protected by CA fingerprint
/// pinning and a single-use 128-bit token).
async fn authorize(State(st): State<AppState>, mut req: Request<Body>, next: Next) -> Response {
    // The route template axum matched (never a prefix of the raw path): see `access`.
    let Some(route) = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str().to_owned())
    else {
        return api_err(StatusCode::NOT_FOUND, "not-found", "no such route").into_response();
    };
    let path = route.as_str();
    let m = req.method().clone();
    let is_enroll_public = st.cfg.tls.ca_key.is_some() && access::public(&m, path);

    let Some(peer) = req.extensions().get::<Peer>().cloned() else {
        if is_enroll_public {
            return next.run(req).await;
        }
        return api_err(
            StatusCode::UNAUTHORIZED,
            "forbidden",
            "no client certificate",
        )
        .into_response();
    };
    if st.revocations.is_revoked(&st.cfg.tls, &peer.serial) {
        tracing::warn!(
            "refused revoked certificate {} ({})",
            peer.serial,
            peer.name
        );
        return api_err(
            StatusCode::FORBIDDEN,
            "revoked",
            "this certificate is revoked",
        )
        .into_response();
    }
    let peer = effective_peer(&st.cfg, &peer, req.headers());
    req.extensions_mut().insert(peer.clone());
    let allowed = is_enroll_public || access::allowed(peer.role, &m, path);
    if !allowed {
        tracing::warn!(
            "refused {m} {path} for {}:{}",
            serde_json::to_string(&peer.role).unwrap_or_default(),
            peer.name
        );
        return api_err(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("{m} {path} is not allowed for this role"),
        )
        .into_response();
    }
    let actor = actor_of(&st.cfg, &peer, req.headers());
    let worker_headers =
        matches!(peer.role, Role::Worker | Role::Analyzer).then(|| req.headers().clone());
    let resp = ACTOR.scope(actor, next.run(req)).await;
    if let Some(hdrs) = worker_headers {
        let status = resp.status();
        let first_time = st.workers.note(&peer, &m, path, &hdrs, status.is_success());
        if first_time {
            let hw = hdrs
                .get("x-tapelib-hw")
                .and_then(|v| v.to_str().ok())
                .map_or("unknown encoder", str::trim);
            st.live_log.push(
                "info",
                "worker",
                format!("worker:{}", peer.name),
                format!("Worker connected ({hw})"),
                Some(format!("cert serial: {}", peer.serial)),
            );
        }
        if !status.is_success() {
            st.live_log.push(
                "error",
                "worker",
                format!("worker:{}", peer.name),
                format!("{m} {path} returned HTTP {}", status.as_u16()),
                None,
            );
        }
    }
    resp
}

#[utoipa::path(get, path = "/v1/workers", tag = "ops", responses((status = 200, description = "Connected/recently seen worker nodes and server capabilities", body = WorkersStatus), (status = "default", description = "Error", body = ApiError)))]
async fn workers_status(State(st): State<AppState>) -> ApiResult<WorkersStatus> {
    Ok(Json(WorkersStatus {
        host_location: st.cfg.location.id.clone(),
        analysis_mode: st.cfg.analysis.mode,
        enrollment_enabled: st.cfg.tls.ca_key.is_some(),
        workers: st.workers.list(),
    }))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct WorkLogQuery {
    /// Maximum number of log entries to return (default 120, clamped to 10..=300).
    #[serde(default)]
    limit: Option<usize>,
}

#[utoipa::path(get, path = "/v1/jobs/overview", tag = "ops", params(WorkLogQuery), responses((status = 200, description = "Pending job queues, quarantined clip count, and combined durable journal + live work logs", body = worklog::WorkOverview), (status = "default", description = "Error", body = ApiError)))]
async fn jobs_overview(
    State(st): State<AppState>,
    Query(q): Query<WorkLogQuery>,
) -> ApiResult<worklog::WorkOverview> {
    let limit = q.limit.unwrap_or(120).clamp(10, 300);
    let analysis_mode = st.cfg.analysis.mode;
    let analysis_rt = st.analysis.clone();
    let (pending, quarantined) = with_archive(&st, move |a| {
        analysis_rt.sync_pending_jobs(a);
        Ok(worklog::compute_pending_queues(
            a,
            analysis_mode,
            &analysis_rt,
        )?)
    })
    .await?;
    let total_waiting = pending.iter().map(|p| p.waiting).sum();

    let jdir = tapelib_store::Archive::journal_dir(&st.cfg.root);
    let mut logs = tokio::task::spawn_blocking(move || worklog::read_journal_tail(&jdir, limit))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?;
    logs.extend(st.live_log.snapshot());
    logs.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.seq.cmp(&a.seq)));
    logs.truncate(limit);

    Ok(Json(worklog::WorkOverview {
        pending,
        total_waiting,
        quarantined,
        logs,
    }))
}

#[utoipa::path(get, path = "/v1/health", tag = "ops", responses((status = 200, body = Health), (status = "default", description = "Error", body = ApiError)))]
async fn health(State(st): State<AppState>, Extension(peer): Extension<Peer>) -> ApiResult<Health> {
    // Never waits for the archive: a long write must not make the server look dead.
    // Do surface a poisoned archive lock immediately as 503 so orchestrators restart it.
    if st.archive.is_poisoned() {
        return Err(api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "poisoned",
            "archive lock poisoned",
        ));
    }
    let s = st.snapshot.get();
    Ok(Json(Health {
        version: env!("CARGO_PKG_VERSION").into(),
        commit: option_env!("TAPELIB_GIT_REV")
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        location: s.location,
        journal_seq: s.journal_seq,
        read_only: s.read_only,
        open_ingests: s.open_ingests,
        journal_damage: s.journal_damage,
        seal_changed: s.seal_changed,
        you: format!(
            "{}:{}",
            serde_json::to_value(peer.role)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default(),
            peer.name
        ),
    }))
}

#[utoipa::path(post, path = "/v1/ingests", tag = "ingest", request_body = Begin, responses((status = 200, description = "`{id}` of the new ingest", body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn begin(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    Json(b): Json<Begin>,
) -> ApiResult<serde_json::Value> {
    let mut agent = b.agent;
    // The authenticated name, not what the body claims.
    agent.agent = peer.name;
    let id = with_archive(&st, move |a| {
        Ok(a.begin(&b.source_kind, b.carrier, agent, b.read_only)?)
    })
    .await?;
    Ok(Json(serde_json::json!({ "id": id.to_string() })))
}

/// Least-privilege ingest ownership check: `Role::Agent` may only mutate ingests that it
/// opened itself (`ingests.agent == peer.name`). Admins remain unrestricted.
fn ensure_ingest_owner(a: &Archive, id: IngestId, peer: &Peer) -> Result<(), ApiFailure> {
    if peer.role != Role::Agent {
        return Ok(());
    }
    match a.catalog().ingest_agent(id).map_err(Error::from)? {
        Some(owner) if owner == peer.name => Ok(()),
        Some(owner) => Err(api_err(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("ingest {id} belongs to agent {owner}, not {}", peer.name),
        )),
        None => Ok(()),
    }
}

#[utoipa::path(post, path = "/v1/ingests/{id}/scanned", tag = "ingest", params(("id" = String, Path, description = "Ingest ID")), request_body = ScannedBody, responses((status = 200, body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn scanned(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(id): UrlPath<String>,
    Json(b): Json<ScannedBody>,
) -> ApiResult<serde_json::Value> {
    let id = ingest_id(&id)?;
    with_archive(&st, move |a| {
        ensure_ingest_owner(a, id, &peer)?;
        Ok(a.scanned(id, b.walk, b.collisions)?)
    })
    .await?;
    Ok(Json(serde_json::json!({})))
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct OfferQuery {
    /// When true, appends to an existing offer for batched large-card offers.
    #[serde(default)]
    append: Option<bool>,
}

#[utoipa::path(post, path = "/v1/ingests/{id}/offer", tag = "ingest", params(("id" = String, Path, description = "Ingest ID"), OfferQuery), request_body = Vec<Offered>, responses((status = 200, description = "Contents the server still needs", body = Vec<ContentId>), (status = "default", description = "Error", body = ApiError)))]
async fn offer(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<OfferQuery>,
    Json(files): Json<Vec<Offered>>,
) -> ApiResult<Vec<ContentId>> {
    let id = ingest_id(&id)?;
    let append = q.append.unwrap_or(false);
    Ok(Json(
        with_archive(&st, move |a| {
            ensure_ingest_owner(a, id, &peer)?;
            Ok(a.offer_batch(id, files, append)?)
        })
        .await?,
    ))
}

#[utoipa::path(get, path = "/v1/contents/{cid}/staged", tag = "contents", params(("cid" = String, Path, description = "Content ID")), responses((status = 200, description = "`{len}` bytes staged so far", body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn staged_len(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
) -> ApiResult<serde_json::Value> {
    let c = content_id(&cid)?;
    Ok(Json(serde_json::json!({ "len": st.staging.staged_len(c) })))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct OffsetQ {
    offset: u64,
}

#[utoipa::path(put, path = "/v1/contents/{cid}", tag = "contents", params(("cid" = String, Path, description = "Content ID"), OffsetQ), request_body(content = Vec<u8>, content_type = "application/octet-stream"), responses((status = 200, description = "`{len}`", body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn upload(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
    Query(q): Query<OffsetQ>,
    body: Body,
) -> ApiResult<serde_json::Value> {
    let c = content_id(&cid)?;
    with_archive(&st, |a| {
        if let Some(why) = a.read_only() {
            return Err(ApiFailure::from(Error::ReadOnly(why.to_owned())));
        }
        Ok(())
    })
    .await?;
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let reader = SyncIoBridge::new(StreamReader::new(stream));
    let staging = st.staging.clone();
    let n = tokio::task::spawn_blocking(move || {
        staging
            .receive(c, q.offset, reader)
            .map_err(ApiFailure::from)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(serde_json::json!({ "len": n })))
}

#[utoipa::path(post, path = "/v1/ingests/{id}/staged", tag = "ingest", params(("id" = String, Path, description = "Ingest ID")), responses((status = 200, description = "`{files}`", body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn staged(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<serde_json::Value> {
    let id = ingest_id(&id)?;
    let m = with_archive(&st, move |a| {
        ensure_ingest_owner(a, id, &peer)?;
        Ok(a.staged(id)?)
    })
    .await?;
    Ok(Json(serde_json::json!({ "files": m.files.len() })))
}

#[utoipa::path(post, path = "/v1/ingests/{id}/verify", tag = "ingest", params(("id" = String, Path, description = "Ingest ID")), request_body = SourceEvidence, responses((status = 200, description = "`{reduced_guarantee}`", body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn verify(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(id): UrlPath<String>,
    Json(ev): Json<SourceEvidence>,
) -> ApiResult<serde_json::Value> {
    let id = ingest_id(&id)?;
    // Plan under the archive lock, hash every staged file uncached WITHOUT holding the lock,
    // then record the verified state under the lock.
    let plan = with_archive(&st, move |a| {
        ensure_ingest_owner(a, id, &peer)?;
        Ok(a.plan_verify(id, &ev)?)
    })
    .await?;
    let outcome = tokio::task::spawn_blocking(move || plan.execute())
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?;
    let r = with_archive(&st, move |a| Ok(a.finish_verify(outcome)?)).await?;
    Ok(Json(serde_json::json!({ "reduced_guarantee": r })))
}

#[utoipa::path(post, path = "/v1/ingests/{id}/seal", tag = "ingest", params(("id" = String, Path, description = "Ingest ID")), responses((status = 200, body = tapelib_core::wire::Sealed), (status = "default", description = "Error", body = ApiError)))]
async fn seal(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<tapelib_core::wire::Sealed> {
    let id = ingest_id(&id)?;
    let s = with_archive(&st, move |a| {
        ensure_ingest_owner(a, id, &peer)?;
        let s = a.seal(id)?;
        // Library facts follow custody; a probe failure never fails the seal.
        if let Err(e) = a.probe_new() {
            tracing::warn!("probing after seal of {id}: {e}");
        }
        Ok(s)
    })
    .await?;
    tracing::info!("sealed {} at {:?}: {}", s.ingest, s.level, s.dir);
    Ok(Json(s))
}

#[utoipa::path(post, path = "/v1/ingests/{id}/fail", tag = "ingest", params(("id" = String, Path, description = "Ingest ID")), request_body = tapelib_core::ingest::Failure, responses((status = 200, body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn fail(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(id): UrlPath<String>,
    Json(f): Json<tapelib_core::ingest::Failure>,
) -> ApiResult<serde_json::Value> {
    let id = ingest_id(&id)?;
    with_archive(&st, move |a| {
        ensure_ingest_owner(a, id, &peer)?;
        Ok(a.fail(id, &f)?)
    })
    .await?;
    Ok(Json(serde_json::json!({})))
}

fn status_of(
    a: &Archive,
    id: IngestId,
    exclude_location: Option<&str>,
) -> Result<Option<IngestStatus>, ApiFailure> {
    let open = a
        .open_ingests()
        .into_iter()
        .find(|(i, _)| *i == id)
        .map(|(_, s)| s.to_owned());
    let Some(row) = a.catalog().ingest(id).map_err(Error::from)? else {
        return Ok(None);
    };
    let level = if row.state == "sealed" {
        Some(a.carrier_level_excluding(
            &a.catalog().manifest(id).map_err(Error::from)?,
            exclude_location,
        )?)
    } else {
        None
    };
    Ok(Some(IngestStatus {
        id: row.id,
        state: open.unwrap_or(row.state),
        source_kind: Some(row.source_kind),
        dir: row.dir,
        reason: row.reason,
        level,
        reduced_guarantee: row.reduced_guarantee,
    }))
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct StatusQuery {
    /// Compute the carrier protection level as if this location no longer held copies.
    #[serde(default)]
    exclude_location: Option<String>,
}

#[utoipa::path(get, path = "/v1/ingests/{id}", tag = "ingest", params(("id" = String, Path, description = "Ingest ID"), StatusQuery), responses((status = 200, body = IngestStatus), (status = "default", description = "Error", body = ApiError)))]
async fn status(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<StatusQuery>,
) -> ApiResult<IngestStatus> {
    let id = ingest_id(&id)?;
    let exclude = q.exclude_location;
    with_archive(&st, move |a| status_of(a, id, exclude.as_deref()))
        .await?
        .map(Json)
        .ok_or_else(|| {
            api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("no ingest {id}"),
            )
        })
}

#[utoipa::path(get, path = "/v1/ingests", tag = "ingest", responses((status = 200, body = Vec<IngestStatus>), (status = "default", description = "Error", body = ApiError)))]
async fn list(State(st): State<AppState>) -> ApiResult<Vec<IngestStatus>> {
    with_archive(&st, |a| {
        let mut out = Vec::new();
        for r in a.catalog().ingests().map_err(Error::from)? {
            if let Ok(id) = r.id.parse() {
                out.extend(status_of(a, id, None)?);
            }
        }
        Ok(out)
    })
    .await
    .map(Json)
}

#[utoipa::path(get, path = "/v1/ingests/{id}/manifest", tag = "ingest", params(("id" = String, Path, description = "Ingest ID")), responses((status = 200, body = tapelib_core::ingest::Manifest), (status = "default", description = "Error", body = ApiError)))]
async fn manifest(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<tapelib_core::ingest::Manifest> {
    let id = ingest_id(&id)?;
    with_archive(&st, move |a| {
        Ok(a.catalog().manifest(id).map_err(Error::from)?)
    })
    .await
    .map(Json)
}

#[utoipa::path(post, path = "/v1/ingests/{id}/override", tag = "ingest", params(("id" = String, Path, description = "Ingest ID")), responses((status = 200, description = "`{level_at_override}`", body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn override_format(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<serde_json::Value> {
    let id = ingest_id(&id)?;
    let level = with_archive(&st, move |a| {
        ensure_ingest_owner(a, id, &peer)?;
        Ok(a.override_format(id, &peer.name)?)
    })
    .await?;
    Ok(Json(serde_json::json!({ "level_at_override": level })))
}

#[utoipa::path(get, path = "/v1/contents/{cid}/whereis", tag = "contents", params(("cid" = String, Path, description = "Content ID")), responses((status = 200, description = "`{occurrences, current_copies, level}`", body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn whereis(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
) -> ApiResult<serde_json::Value> {
    let c = content_id(&cid)?;
    with_archive(&st, move |a| {
        let occ: Vec<_> = a
            .catalog()
            .occurrences_of(c)
            .map_err(Error::from)?
            .into_iter()
            .map(|(i, p)| serde_json::json!({"ingest": i, "path": String::from_utf8_lossy(&p)}))
            .collect();
        let assessed = a.custody().assess_content(c)?;
        Ok(serde_json::json!({
            "occurrences": occ,
            "current_copies": assessed.current_copies,
            "active_copies": assessed.active_copies,
            "level": assessed.level,
        }))
    })
    .await
    .map(Json)
}

#[utoipa::path(post, path = "/v1/have", tag = "contents", request_body = Vec<ContentId>, responses((status = 200, description = "The listed contents held here", body = Vec<ContentId>), (status = "default", description = "Error", body = ApiError)))]
async fn have(
    State(st): State<AppState>,
    Json(ids): Json<Vec<ContentId>>,
) -> ApiResult<Vec<ContentId>> {
    with_archive(&st, move |a| {
        let mut out = Vec::new();
        for c in ids {
            if a.have(c)?.is_some() {
                out.push(c);
            }
        }
        Ok(out)
    })
    .await
    .map(Json)
}

#[utoipa::path(post, path = "/v1/verifications", tag = "custody", request_body = Verification, responses((status = 200, body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn verifications(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    Json(v): Json<Verification>,
) -> ApiResult<serde_json::Value> {
    // Agents and verifiers report only for locations named after themselves (`<name>` or
    // `<name>/…`), so one compromised agent cannot vouch for the NAS.
    let own = v.location == peer.name || v.location.starts_with(&format!("{}/", peer.name));
    if peer.role != Role::Admin && !own {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("{} may not report for location {}", peer.name, v.location),
        ));
    }
    with_archive(&st, move |a| {
        if !a
            .catalog()
            .locations()
            .map_err(Error::from)?
            .iter()
            .any(|l| l.id == v.location)
        {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                "bad-request",
                format!("unknown location {}", v.location),
            ));
        }
        // Voluntary travel-store reclaim (`... reclaim` with empty `ok`) MUST be authorized
        // atomically under the archive lock via `custody::authorize_reclaim` (emitting a typed
        // `copy.retired` event). Post-delete `... reclaim-gone` reconciliations emit `copy.retired`
        // unconditionally via `custody::reconcile_gone`.
        if v.tool.ends_with(" reclaim") && v.ok.is_empty() {
            tapelib_store::custody::authorize_reclaim(
                a,
                tapelib_store::custody::ReclaimRequest {
                    location: v.location,
                    contents: v.failed,
                    authorization_id: v.copy_id,
                    reason: "reclaim".into(),
                    tool: v.tool,
                },
            )?;
            Ok(())
        } else if v.tool.ends_with(" reclaim-gone") && v.ok.is_empty() {
            tapelib_store::custody::reconcile_gone(a, &v.location, &v.failed, &v.tool)?;
            Ok(())
        } else {
            Ok(a.record_verification(&v)?)
        }
    })
    .await?;
    Ok(Json(serde_json::json!({})))
}

#[utoipa::path(post, path = "/v1/reclaim", tag = "custody", request_body = tapelib_core::wire::ReclaimBody, responses((status = 200, body = tapelib_core::wire::ReclaimResponse), (status = "default", description = "Error", body = ApiError)))]
async fn reclaim(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<tapelib_core::wire::ReclaimBody>,
) -> ApiResult<tapelib_core::wire::ReclaimResponse> {
    let own = req.location == peer.name || req.location.starts_with(&format!("{}/", peer.name));
    if peer.role != Role::Admin && !own {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("{} may not reclaim location {}", peer.name, req.location),
        ));
    }
    let decision = with_archive(&st, move |a| {
        if !a
            .catalog()
            .locations()
            .map_err(Error::from)?
            .iter()
            .any(|l| l.id == req.location)
        {
            return Err(api_err(
                StatusCode::BAD_REQUEST,
                "bad-request",
                format!("unknown location {}", req.location),
            ));
        }
        let d = if req.reason == "reclaim-gone" {
            tapelib_store::custody::reconcile_gone(a, &req.location, &req.contents, &req.tool)?
        } else {
            tapelib_store::custody::authorize_reclaim(
                a,
                tapelib_store::custody::ReclaimRequest {
                    location: req.location,
                    contents: req.contents,
                    authorization_id: req.authorization_id,
                    reason: req.reason,
                    tool: req.tool,
                },
            )?
        };
        Ok(tapelib_core::wire::ReclaimResponse {
            authorization_id: d.authorization_id,
            location: d.location,
            retired: d.retired,
            already_retired: d.already_retired,
            remaining_level: d.remaining_level,
        })
    })
    .await?;
    Ok(Json(decision))
}

#[utoipa::path(get, path = "/v1/hashlist", tag = "custody", responses((status = 200, description = "b3sum list of every original", content_type = "text/plain", body = String), (status = "default", description = "Error", body = ApiError)))]
async fn hashlist(State(st): State<AppState>) -> Result<String, ApiFailure> {
    with_archive(&st, |a| Ok(fixity::hash_list(a)?)).await
}

#[utoipa::path(post, path = "/v1/fixity/run", tag = "custody", request_body = fixity::RunOptions, responses((status = 200, body = fixity::RunReport), (status = "default", description = "Error", body = ApiError)))]
async fn fixity_run(
    State(st): State<AppState>,
    Json(o): Json<fixity::RunOptions>,
) -> ApiResult<fixity::RunReport> {
    Ok(Json(fixity::run(&st, o).await?))
}

#[utoipa::path(delete, path = "/v1/contents/{cid}", tag = "contents", params(("cid" = String, Path, description = "Content ID")), responses((status = 501, description = "Deleting originals is not supported", body = ApiError)))]
async fn delete_content() -> ApiFailure {
    // Admin deletion (tombstones, numcopies check) is not implemented: refuse loudly.
    api_err(
        StatusCode::NOT_IMPLEMENTED,
        "not-implemented",
        "deleting originals is not supported",
    )
}

/// Serves until `shutdown` resolves. Returns the bound address through `bound`.
pub async fn serve(
    cfg: Config,
    mut archive: Archive,
    bound: tokio::sync::oneshot::Sender<SocketAddr>,
    shutdown: impl std::future::Future<Output = ()> + Send,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let tls = tokio_rustls::TlsAcceptor::from(tls_config(&cfg)?);
    let listener = tokio::net::TcpListener::bind(&cfg.listen).await?;
    let local_addr = listener.local_addr()?;
    let cfg = Arc::new(cfg);
    let (events, _) = tokio::sync::broadcast::channel(1024);
    let tx = events.clone();
    archive.on_event(move |e| {
        let _ = tx.send(LiveEvent::Journal(sse_record(e)));
    });
    let revocations = Arc::new(Revocations::load(&cfg.tls)?);
    let analysis_rt = Arc::new(analysis::AnalysisRuntime::open(&cfg)?);
    let snapshot = Arc::new(SnapshotCell::default());
    snapshot.refresh(&archive);
    let state = AppState {
        events,
        staging: archive.staging(),
        incoming: archive.incoming(),
        archive: Arc::new(Mutex::new(archive)),
        cfg: cfg.clone(),
        enroll: Arc::new(enroll::EnrollmentStore::default()),
        media: Arc::new(media::MediaRuntime::new(cfg.root.clone())),
        analysis: analysis_rt,
        fixity_gate: Arc::default(),
        snapshot,
        reader: Arc::new(ReadPool::new(cfg.root.join("catalog/catalog.db"), 4)),
        library: Arc::default(),
        revocations,
        workers: Arc::default(),
        live_log: Arc::default(),
        render_failures: Arc::new(RenderFailureTracker::open(&cfg.root)),
    };
    // Prewarm the indexed library memo in the background so the very first clip open is instant.
    {
        let warm = state.clone();
        tokio::spawn(async move {
            let memo = warm.library.clone();
            let _ = with_reader(&warm, move |cat| {
                let _ = memo.organized(cat)?;
                Ok(())
            })
            .await;
        });
    }
    if cfg.fixity.interval_s > 0 {
        tokio::spawn(fixity::scheduler(state.clone()));
    }
    if cfg.analysis.mode.allows_host() && cfg.analysis.interval_s > 0 {
        tokio::spawn(analysis_scheduler(state.clone()));
    }
    let app = router(state);
    let _ = bound.send(local_addr);
    tokio::pin!(shutdown);
    loop {
        let (tcp, addr) = tokio::select! {
            r = listener.accept() => match r {
                Ok(pair) => pair,
                Err(e) => {
                    tracing::warn!("accept failed (continuing): {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
            },
            () = &mut shutdown => return Ok(()),
        };
        let tls = tls.clone();
        let app = app.clone();
        let cfg = cfg.clone();
        tokio::spawn(async move {
            let stream = match tls.accept(tcp).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!("{addr}: TLS: {e}");
                    return;
                }
            };
            let peer = peer_of(stream.get_ref().1.peer_certificates());
            if peer.is_none() && cfg.tls.ca_key.is_none() {
                tracing::warn!("{addr}: client certificate without a tapelib role");
                return;
            }
            let svc = tower::ServiceExt::map_request(
                app,
                move |mut r: Request<hyper::body::Incoming>| {
                    if let Some(p) = &peer {
                        r.extensions_mut().insert(p.clone());
                    }
                    r
                },
            );
            let svc = hyper_util::service::TowerToHyperService::new(svc);
            if let Err(e) =
                hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new())
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                    .await
            {
                tracing::debug!("{addr}: {e}");
            }
        });
    }
}

#[utoipa::path(get, path = "/v1/contents/{cid}/metadata", tag = "contents", params(("cid" = String, Path, description = "Content ID"), media::MetadataQuery), responses((status = 200, description = "All catalog, probe, media, custody, camera, and card metadata for a content", body = media::ContentMetadata), (status = "default", description = "Error", body = ApiError)))]
async fn content_metadata(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
    Query(q): Query<media::MetadataQuery>,
) -> ApiResult<media::ContentMetadata> {
    let c = content_id(&cid)?;
    let rt = st.media.clone();
    let memo = st.library.clone();
    let root = st.cfg.root.clone();
    let policy = Policy {
        numcopies: st.cfg.numcopies,
    };
    let local_location_id = st.cfg.location.id.clone();
    let analysis_mode = st.cfg.analysis.mode;
    let snap = with_reader(&st, move |cat| {
        let now = jiff::Timestamp::now();
        let org = memo.organized(cat)?;
        let clip = org.clip_of(c).cloned();
        let (shoot_id, shoot_name) = org.shoot_info_of(c);
        let cards = memo.cards(cat, &root, &local_location_id, policy, now, &rt)?;
        Ok(media::snapshot_metadata_from_catalog(
            cat,
            &root,
            &local_location_id,
            policy,
            now,
            clip,
            shoot_id,
            shoot_name,
            &cards,
            c,
            analysis_mode,
        )?)
    })
    .await?;
    if snap.meta.size.is_none()
        && snap.meta.holder.is_none()
        && snap.meta.occurrences.is_empty()
        && snap.meta.clip.is_none()
    {
        return Err(api_err(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("unknown content {c}"),
        ));
    }
    let inspect_res = if q.inspect {
        if let Some(path) = snap.original_path.clone() {
            Some(media::inspect_isolated(&st.media, c, &path).await)
        } else {
            None
        }
    } else {
        // Fast path (`inspect=false`): attach cached / disk-persisted inspection immediately
        // without ever spawning a GStreamer subprocess or waiting on an in-flight inspection!
        st.media.peek_inspect(c).map(Ok)
    };
    let lut_cat = tapelib_store::luts::load_catalog(&st.cfg.root).ok();
    let visual_lens = st.analysis.latest_lens_signal(c);
    Ok(Json(media::finalize_metadata(
        snap,
        inspect_res,
        lut_cat.as_ref(),
        q.project.as_deref(),
        visual_lens.as_ref(),
    )))
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct UploadLutQ {
    /// Original `.cube` filename (e.g. `Lumix_VLog_Rec709.cube`).
    #[serde(default)]
    file_name: Option<String>,
    /// Optional friendly display name overriding the `.cube` TITLE header.
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
struct UpsertLutRuleReq {
    /// Optional project tag (`null` or empty = global default).
    #[serde(default)]
    project: Option<String>,
    /// Camera pattern (e.g. `"Lumix S9"`, `"Sony ZV-1"`, `"DJI Osmo Nano"`, or `"*"`).
    camera: String,
    /// Normalized color profile slug (e.g. `"v-log"`, `"s-log3"`, `"s-log2"`, `"hlg2"`, `"d-log-m"`, or `"*"`).
    profile: String,
    /// Uploaded LUT ID to apply by default.
    lut_id: String,
}

#[utoipa::path(get, path = "/v1/luts", tag = "library", responses((status = 200, description = "Uploaded 3D LUTs and project-scoped default camera/profile LUT rules", body = tapelib_store::luts::LutCatalog), (status = "default", description = "Error", body = ApiError)))]
async fn list_luts(State(st): State<AppState>) -> ApiResult<tapelib_store::luts::LutCatalog> {
    let root = st.cfg.root.clone();
    let cat = tokio::task::spawn_blocking(move || tapelib_store::luts::load_catalog(&root))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "join", e.to_string()))??;
    Ok(Json(cat))
}

#[utoipa::path(post, path = "/v1/luts", tag = "library", params(UploadLutQ), request_body(content = Vec<u8>, content_type = "application/octet-stream"), responses((status = 200, description = "Uploaded and validated .cube 3D LUT entry", body = tapelib_store::luts::LutEntry), (status = "default", description = "Error", body = ApiError)))]
async fn upload_lut(
    State(st): State<AppState>,
    Query(q): Query<UploadLutQ>,
    body: axum::body::Bytes,
) -> ApiResult<tapelib_store::luts::LutEntry> {
    let root = st.cfg.root.clone();
    let fname = q.file_name.unwrap_or_else(|| "uploaded.cube".into());
    let display = q.name;
    let entry = tokio::task::spawn_blocking(move || {
        tapelib_store::luts::add_lut(&root, &fname, display.as_deref(), &body)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "join", e.to_string()))??;
    Ok(Json(entry))
}

#[utoipa::path(get, path = "/v1/luts/{id}", tag = "library", params(("id" = String, Path, description = "LUT ID")), responses((status = 200, description = "Raw .cube 3D LUT text", content_type = "text/plain", body = String), (status = "default", description = "Error", body = ApiError)))]
async fn get_lut(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Response, ApiFailure> {
    let Some(path) = tapelib_store::luts::lut_file_path(&st.cfg.root, &id) else {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "bad-id",
            format!("invalid LUT id {id:?}"),
        ));
    };
    let bytes = tokio::fs::read(&path).await.map_err(|_| {
        api_err(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("LUT {id} not found"),
        )
    })?;
    Ok((
        StatusCode::OK,
        [
            (
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            ),
            (
                axum::http::header::CACHE_CONTROL,
                "public, max-age=86400, immutable",
            ),
        ],
        Body::from(bytes),
    )
        .into_response())
}

#[utoipa::path(delete, path = "/v1/luts/{id}", tag = "library", params(("id" = String, Path, description = "LUT ID")), responses((status = 200, body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn delete_lut(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<serde_json::Value> {
    let root = st.cfg.root.clone();
    let removed = tokio::task::spawn_blocking(move || tapelib_store::luts::delete_lut(&root, &id))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "join", e.to_string()))??;
    if !removed {
        return Err(api_err(StatusCode::NOT_FOUND, "not-found", "LUT not found"));
    }
    Ok(Json(serde_json::json!({ "deleted": true })))
}

#[utoipa::path(post, path = "/v1/lut-rules", tag = "library", request_body = UpsertLutRuleReq, responses((status = 200, description = "Created or updated default camera/profile LUT rule", body = tapelib_store::luts::LutRule), (status = "default", description = "Error", body = ApiError)))]
async fn upsert_lut_rule(
    State(st): State<AppState>,
    Json(req): Json<UpsertLutRuleReq>,
) -> ApiResult<tapelib_store::luts::LutRule> {
    let root = st.cfg.root.clone();
    let rule = tokio::task::spawn_blocking(move || {
        tapelib_store::luts::upsert_rule(
            &root,
            req.project.as_deref(),
            &req.camera,
            &req.profile,
            &req.lut_id,
        )
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "join", e.to_string()))??;
    Ok(Json(rule))
}

#[utoipa::path(delete, path = "/v1/lut-rules/{id}", tag = "library", params(("id" = String, Path, description = "LUT rule ID")), responses((status = 200, body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn delete_lut_rule(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<serde_json::Value> {
    let root = st.cfg.root.clone();
    let removed = tokio::task::spawn_blocking(move || tapelib_store::luts::delete_rule(&root, &id))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "join", e.to_string()))??;
    if !removed {
        return Err(api_err(
            StatusCode::NOT_FOUND,
            "not-found",
            "LUT rule not found",
        ));
    }
    Ok(Json(serde_json::json!({ "deleted": true })))
}

#[utoipa::path(get, path = "/v1/contents/{cid}/stream", tag = "contents", params(("cid" = String, Path, description = "Content ID"), media::StreamQuery), responses((status = 200, description = "Live remuxed or transcoded fragmented MP4 stream", content_type = "video/mp4", body = Vec<u8>), (status = "default", description = "Error", body = ApiError)))]
async fn content_stream(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
    Query(q): Query<media::StreamQuery>,
) -> Result<Response, ApiFailure> {
    let c = content_id(&cid)?;
    let root = st.cfg.root.clone();
    let path = with_reader(&st, move |cat| {
        tapelib_store::fixity::content_path_from_catalog(&root, cat, c)?.ok_or_else(|| {
            api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("content {c} is not stored here"),
            )
        })
    })
    .await?;
    media::live_stream_response(&st.media, &path, &q.quality, q.start).await
}

#[utoipa::path(get, path = "/v1/contents/{cid}/hls/master.m3u8", tag = "contents", params(("cid" = String, Path, description = "Content ID")), responses((status = 200, description = "On-demand VOD HLS multi-variant master playlist", content_type = "application/vnd.apple.mpegurl", body = String), (status = "default", description = "Error", body = ApiError)))]
async fn content_hls_master(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
) -> Result<Response, ApiFailure> {
    let c = content_id(&cid)?;
    let root = st.cfg.root.clone();
    let path = with_reader(&st, move |cat| {
        tapelib_store::fixity::content_path_from_catalog(&root, cat, c)?.ok_or_else(|| {
            api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("content {c} is not stored here"),
            )
        })
    })
    .await?;
    hls::master_playlist_response(&st.media, c, &path).await
}

#[utoipa::path(get, path = "/v1/contents/{cid}/hls/index.m3u8", tag = "contents", params(("cid" = String, Path, description = "Content ID"), hls::HlsQualityQuery), responses((status = 200, description = "On-demand VOD HLS variant media playlist", content_type = "application/vnd.apple.mpegurl", body = String), (status = "default", description = "Error", body = ApiError)))]
async fn content_hls_index(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
    Query(q): Query<hls::HlsQualityQuery>,
) -> Result<Response, ApiFailure> {
    let c = content_id(&cid)?;
    let root = st.cfg.root.clone();
    let path = with_reader(&st, move |cat| {
        tapelib_store::fixity::content_path_from_catalog(&root, cat, c)?.ok_or_else(|| {
            api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("content {c} is not stored here"),
            )
        })
    })
    .await?;
    hls::media_playlist_response(&st.media, c, &path, &q.quality).await
}

#[utoipa::path(get, path = "/v1/contents/{cid}/hls/seg/{segment}", tag = "contents", params(("cid" = String, Path, description = "Content ID"), ("segment" = String, Path, description = "Segment filename (e.g. 0.ts)"), hls::HlsQualityQuery), responses((status = 200, description = "On-demand MPEG-TS HLS media segment", content_type = "video/mp2t", body = Vec<u8>), (status = "default", description = "Error", body = ApiError)))]
async fn content_hls_segment(
    State(st): State<AppState>,
    UrlPath((cid, segment)): UrlPath<(String, String)>,
    Query(q): Query<hls::HlsQualityQuery>,
) -> Result<Response, ApiFailure> {
    let c = content_id(&cid)?;
    let idx: u32 = segment
        .strip_suffix(".ts")
        .unwrap_or(&segment)
        .parse()
        .map_err(|_| {
            api_err(
                StatusCode::BAD_REQUEST,
                "bad-request",
                format!("invalid HLS segment {segment:?}"),
            )
        })?;
    let root = st.cfg.root.clone();
    let path = with_reader(&st, move |cat| {
        tapelib_store::fixity::content_path_from_catalog(&root, cat, c)?.ok_or_else(|| {
            api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("content {c} is not stored here"),
            )
        })
    })
    .await?;
    hls::segment_response(st.media.clone(), c, &path, &q.quality, idx).await
}

#[utoipa::path(get, path = "/v1/contents/{cid}/poster", tag = "contents", params(("cid" = String, Path, description = "Content ID"), media::PosterQuery), responses((status = 200, description = "Cached JPEG preview/poster frame", content_type = "image/jpeg", body = Vec<u8>), (status = "default", description = "Error", body = ApiError)))]
async fn content_poster(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
    Query(q): Query<media::PosterQuery>,
) -> Result<Response, ApiFailure> {
    let c = content_id(&cid)?;
    let root = st.cfg.root.clone();
    let path = with_reader(&st, move |cat| {
        tapelib_store::fixity::content_path_from_catalog(&root, cat, c)?.ok_or_else(|| {
            api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("content {c} is not stored here"),
            )
        })
    })
    .await?;
    media::poster_response(&st.media, c, &path, &q).await
}

#[utoipa::path(get, path = "/v1/contents/{cid}/sprite", tag = "contents", params(("cid" = String, Path, description = "Content ID"), media::SpriteQuery), responses((status = 200, description = "Hover-scrub JPEG contact sheet (prebuilt worker sprite or cached on-demand strip); grid geometry in X-Sprite-* headers", content_type = "image/jpeg", body = Vec<u8>), (status = "default", description = "Error", body = ApiError)))]
async fn content_sprite(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
    Query(q): Query<media::SpriteQuery>,
) -> Result<Response, ApiFailure> {
    let c = content_id(&cid)?;
    let root = st.cfg.root.clone();
    let (path, prebuilt) = with_reader(&st, move |cat| {
        let path =
            tapelib_store::fixity::content_path_from_catalog(&root, cat, c)?.ok_or_else(|| {
                api_err(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    format!("content {c} is not stored here"),
                )
            })?;
        let prebuilt =
            tapelib_store::derived::derivative_for_from_catalog(&root, cat, c, "sprite-160")?
                .and_then(|(sp, d)| {
                    if d.recipes_version < media::CURRENT_SPRITE_VERSION {
                        return None;
                    }
                    serde_json::from_value::<media::SpriteMeta>(d.made)
                        .ok()
                        .filter(|meta| meta.version >= media::CURRENT_SPRITE_VERSION)
                        .map(|meta| (sp, meta))
                });
        Ok((path, prebuilt))
    })
    .await?;
    media::sprite_response(&st.media, c, &path, prebuilt, &q).await
}

#[utoipa::path(get, path = "/v1/contents/{cid}/scrub-stream", tag = "contents", params(("cid" = String, Path, description = "Content ID"), media::SpriteQuery), responses((status = 200, description = "Progressive NDJSON stream of 5%-spaced hover-scrub JPEG frames (25% -> 10% -> 5% on indexed clips, single-pass sequential stream on short/TS clips)", content_type = "application/x-ndjson", body = String), (status = "default", description = "Error", body = ApiError)))]
async fn content_scrub_stream(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
    Query(q): Query<media::SpriteQuery>,
) -> Result<Response, ApiFailure> {
    let c = content_id(&cid)?;
    let root = st.cfg.root.clone();
    let path = with_reader(&st, move |cat| {
        tapelib_store::fixity::content_path_from_catalog(&root, cat, c)?.ok_or_else(|| {
            api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("content {c} is not stored here"),
            )
        })
    })
    .await?;
    media::scrub_stream_response(&st.media, c, &path, &q).await
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
struct AnalysisOverview {
    mode: config::AnalysisExecutor,
    clips: std::collections::BTreeMap<String, tapelib_core::analysis::ClipAnalysisSummary>,
}

#[utoipa::path(get, path = "/v1/analysis", tag = "library", responses((status = 200, description = "Compact clip-quality analysis summaries for the library overview, plus the configured executor mode", body = AnalysisOverview), (status = "default", description = "Error", body = ApiError)))]
async fn analysis_overview(State(st): State<AppState>) -> ApiResult<AnalysisOverview> {
    let mode = st.cfg.analysis.mode;
    let analysis = st.analysis.clone();
    let clips = with_reader(&st, move |cat| {
        let store = analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        let repo = tapelib_store::analysis::legacy::QualityRepository::new(&store, cat);
        repo.all_summaries()
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "analysis-error", e))
    })
    .await?;
    Ok(Json(AnalysisOverview { mode, clips }))
}

#[utoipa::path(get, path = "/v1/contents/{cid}/analysis", tag = "contents", params(("cid" = String, Path, description = "Content ID")), responses((status = 200, description = "Full clip-quality analysis including per-segment scores, scene cuts, and proposals", body = tapelib_core::analysis::ClipAnalysis), (status = 404, description = "Not analyzed yet", body = ApiError), (status = "default", description = "Error", body = ApiError)))]
async fn content_analysis(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
) -> ApiResult<tapelib_core::analysis::ClipAnalysis> {
    let c = content_id(&cid)?;
    let analysis = st.analysis.clone();
    let parsed = with_reader(&st, move |cat| {
        let store = analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        let repo = tapelib_store::analysis::legacy::QualityRepository::new(&store, cat);
        repo.get_analysis(c)
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "analysis-error", e))?
            .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "not-found", "clip not analyzed yet"))
    })
    .await?;
    Ok(Json(parsed))
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct AnalyzeQ {
    /// When true, recomputes analysis on the host even if a current-version result is cached.
    force: Option<bool>,
}

#[utoipa::path(post, path = "/v1/contents/{cid}/analyze", tag = "contents", params(("cid" = String, Path, description = "Content ID"), AnalyzeQ), responses((status = 200, description = "Full clip-quality analysis (returned immediately if current version is cached, or computed on the host)", body = tapelib_core::analysis::ClipAnalysis), (status = "default", description = "Error", body = ApiError)))]
async fn content_analyze_now(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
    Query(q): Query<AnalyzeQ>,
) -> ApiResult<tapelib_core::analysis::ClipAnalysis> {
    let c = content_id(&cid)?;
    let force = q.force.unwrap_or(false);
    let analysis_rt = st.analysis.clone();
    let (orig_path, cached) = with_archive(&st, move |a| {
        let orig = a.content_path(c)?.ok_or_else(|| {
            api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("content {c} is not stored here"),
            )
        })?;
        let cached = if force {
            None
        } else {
            let store = analysis_rt.store.lock().map_err(|_| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "lock",
                    "analysis store poisoned",
                )
            })?;
            let repo = tapelib_store::analysis::legacy::QualityRepository::new(&store, a.catalog());
            repo.get_analysis(c)
                .ok()
                .flatten()
                .filter(|doc| doc.version >= tapelib_core::analysis::CLIP_QUALITY_VERSION)
        };
        Ok((orig, cached))
    })
    .await?;

    if let Some(doc) = cached {
        return Ok(Json(doc));
    }

    if !st.cfg.analysis.mode.allows_host() {
        return Err(api_err(
            StatusCode::CONFLICT,
            "host-analysis-disabled",
            format!(
                "host analysis is disabled (analysis.mode = {:?}); wait for a worker or switch analysis.mode to host/both",
                st.cfg.analysis.mode
            ),
        ));
    }

    let doc = analysis::run_host_clip_quality(&st, c, &orig_path, force).await?;
    Ok(Json(doc))
}

async fn analysis_scheduler(st: AppState) {
    let interval = std::time::Duration::from_secs(st.cfg.analysis.interval_s.max(5));
    let batch = st.cfg.analysis.batch_size.max(1);
    // Let the server settle before starting background work.
    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    loop {
        let analysis_rt = st.analysis.clone();
        let todo = with_archive(&st, move |a| {
            analysis_rt.sync_pending_jobs(a);
            let store = analysis_rt.store.lock().map_err(|_| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "lock",
                    "analysis store poisoned",
                )
            })?;
            let jobs = store.list_jobs(batch * 4).unwrap_or_default();
            let mut out = Vec::new();
            for j in jobs {
                if j.analyzer_id == tapelib_analysis::quality::QUALITY_ANALYZER_ID
                    && j.state == "pending"
                    && let Ok(cid) = j.content_id.parse::<ContentId>()
                    && let Some(p) = a.content_path(cid)?
                {
                    out.push((cid, p));
                    if out.len() >= batch {
                        break;
                    }
                }
            }
            Ok(out)
        })
        .await;

        if let Ok(list) = todo {
            for (c, path) in list {
                if let Err(e) = analysis::run_host_clip_quality(&st, c, &path, false).await {
                    tracing::warn!("host analysis failed for {c}: {e:?}");
                    st.live_log.push(
                        "error",
                        "analysis",
                        format!("tapelib-server@{}", st.cfg.location.device),
                        format!("Host analysis failed for {c}"),
                        Some(format!("{e:?}")),
                    );
                }
            }
        }
        tokio::time::sleep(interval).await;
    }
}

#[utoipa::path(get, path = "/v1/cards", tag = "library", responses((status = 200, description = "Inferred SD card sessions across sealed ingests", body = Vec<tapelib_organize::cards::CardSession>), (status = "default", description = "Error", body = ApiError)))]
async fn cards(State(st): State<AppState>) -> ApiResult<Vec<tapelib_organize::cards::CardSession>> {
    let rt = st.media.clone();
    let memo = st.library.clone();
    let root = st.cfg.root.clone();
    let local_location_id = st.cfg.location.id.clone();
    let policy = Policy {
        numcopies: st.cfg.numcopies,
    };
    with_reader(&st, move |cat| {
        let now = jiff::Timestamp::now();
        let c = memo.cards(cat, &root, &local_location_id, policy, now, &rt)?;
        Ok((*c).clone())
    })
    .await
    .map(Json)
}

#[utoipa::path(post, path = "/v1/cards/infer", tag = "ingest", request_body = tapelib_organize::cards::UploadInferRequest, responses((status = 200, description = "Inferred SD card status and camera for a pending upload", body = tapelib_organize::cards::UploadCardInference), (status = "default", description = "Error", body = ApiError)))]
async fn infer_cards_route(
    State(st): State<AppState>,
    Json(req): Json<tapelib_organize::cards::UploadInferRequest>,
) -> ApiResult<tapelib_organize::cards::UploadCardInference> {
    let rt = st.media.clone();
    with_archive(&st, move |a| Ok(media::infer_upload_against(a, &rt, &req)?))
        .await
        .map(Json)
}

#[utoipa::path(get, path = "/v1/tags", tag = "library", responses((status = 200, description = "Hierarchical project tag tree and per-content tags", body = media::TagIndex), (status = "default", description = "Error", body = ApiError)))]
async fn list_tags(State(st): State<AppState>) -> ApiResult<media::TagIndex> {
    with_reader(&st, |c| Ok(media::tag_index(c)?))
        .await
        .map(Json)
}

#[utoipa::path(post, path = "/v1/tags", tag = "library", request_body = tapelib_core::event::TagChange, responses((status = 200, description = "Updated hierarchical project tag tree", body = media::TagIndex), (status = "default", description = "Error", body = ApiError)))]
async fn update_tags(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    Json(change): Json<tapelib_core::event::TagChange>,
) -> ApiResult<media::TagIndex> {
    // Tags are a person's decisions: clients other than admin may add, never remove (Inv. 10).
    if peer.role != Role::Admin && !change.remove.is_empty() {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "only an admin may remove tags",
        ));
    }
    with_archive(&st, move |a| {
        a.update_tags(&change)?;
        Ok(media::tag_index(a.catalog())?)
    })
    .await
    .map(Json)
}

#[utoipa::path(get, path = "/v1/clips/search/parse", tag = "library", params(media::ClipSearchQuery), responses((status = 200, description = "How a search query is read: dates, tags, cameras, terms, and notes on parts not used", body = tapelib_organize::search::ParsedQuery), (status = "default", description = "Error", body = ApiError)))]
async fn clips_search_parse(
    Query(q): Query<media::ClipSearchQuery>,
) -> Json<tapelib_organize::search::ParsedQuery> {
    Json(tapelib_organize::search::parse_query(&q.q))
}

#[utoipa::path(get, path = "/v1/clips/search", tag = "library", params(media::ClipSearchQuery), responses((status = 200, description = "Clips matching natural-language date/camera/tag/speech/visual search", body = Vec<media::ClipSearchHit>), (status = "default", description = "Error", body = ApiError)))]
async fn clips_search(
    State(st): State<AppState>,
    Query(q): Query<media::ClipSearchQuery>,
) -> ApiResult<Vec<media::ClipSearchHit>> {
    let parsed_top = tapelib_organize::search::parse_query(&q.q);
    let live_visual_vec = if parsed_top.similar_to.is_none() && !parsed_top.visual_terms.is_empty()
    {
        let joined = parsed_top.visual_terms.join(" ");
        analysis::encode_visual_query_text(&st.cfg, &joined).await
    } else {
        None
    };
    let memo = st.library.clone();
    let analysis_rt = st.analysis.clone();
    with_reader(&st, move |c| {
        let o = memo.organized(c)?;
        let parsed = tapelib_organize::search::parse_query(&q.q);
        let mut extra = std::collections::BTreeMap::new();
        let mut semantic = media::SemanticSearchContext::default();
        if let Ok(s) = analysis_rt.store.lock() {
            if let Ok(sums) =
                tapelib_store::analysis::legacy::QualityRepository::new(&s, c).all_summaries()
            {
                extra = sums;
            }
            if !parsed.speech_phrases.is_empty() {
                semantic.has_transcripts = s.has_any_transcripts().unwrap_or(false);
                if semantic.has_transcripts {
                    semantic.transcripts = s.all_transcript_texts().unwrap_or_default();
                    semantic.speech_hits = s
                        .search_speech_hits(&parsed.speech_phrases)
                        .unwrap_or_default();
                }
            }
            if let Some(sim_prefix) = parsed.similar_to.as_deref() {
                let target_cid = sim_prefix.parse::<ContentId>().ok().or_else(|| {
                    o.clips
                        .iter()
                        .find(|cl| cl.id.to_string().starts_with(sim_prefix))
                        .map(|cl| cl.id)
                });
                if let Some(tcid) = target_cid
                    && let Ok(sim) = s.similar_to_content(tcid, None, 100)
                {
                    for m in sim {
                        semantic.visual_hits.insert(m.content_id, m);
                    }
                }
            } else if !parsed.visual_terms.is_empty() {
                if let Some((enc_model, enc_vec)) = live_visual_vec
                    && let Ok(vec_hits) =
                        s.search_visual_by_vector(&enc_vec, Some(&enc_model), None, 0.14, 100)
                {
                    for m in vec_hits {
                        semantic.visual_hits.insert(m.content_id, m);
                    }
                }
                if let Ok(vh) = s.search_visual_by_text(&parsed.visual_terms) {
                    for (cid, m) in vh {
                        semantic.visual_hits.entry(cid).or_insert(m);
                    }
                }
            }
        }
        Ok(media::search_clips(
            c, &o.clips, &o.shoots, &q, &extra, &semantic,
        )?)
    })
    .await
    .map(Json)
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct PageQ {
    /// Optional page size cap (omit for the full list).
    #[serde(default)]
    limit: Option<usize>,
    /// Optional 0-based offset into the list.
    #[serde(default)]
    offset: Option<usize>,
}

fn paginate_vec<T>(items: Vec<T>, q: &PageQ) -> (usize, Vec<T>) {
    let total = items.len();
    let offset = q.offset.unwrap_or(0);
    if offset == 0 && q.limit.is_none() {
        return (total, items);
    }
    let iter = items.into_iter().skip(offset);
    let page = match q.limit {
        Some(lim) => iter.take(lim).collect(),
        None => iter.collect(),
    };
    (total, page)
}

#[utoipa::path(get, path = "/v1/clips", tag = "library", params(PageQ), responses((status = 200, body = Vec<tapelib_organize::Clip>), (status = "default", description = "Error", body = ApiError)))]
async fn clips(State(st): State<AppState>, Query(q): Query<PageQ>) -> Result<Response, ApiFailure> {
    let memo = st.library.clone();
    let all = with_reader(&st, move |c| Ok(memo.organized(c)?.clips.clone())).await?;
    let (total, page) = paginate_vec(all, &q);
    Ok((
        [(
            axum::http::HeaderName::from_static("x-total-count"),
            total.to_string(),
        )],
        Json(page),
    )
        .into_response())
}

#[utoipa::path(get, path = "/v1/shoots", tag = "library", params(PageQ), responses((status = 200, body = Vec<tapelib_organize::Shoot>), (status = "default", description = "Error", body = ApiError)))]
async fn shoots(
    State(st): State<AppState>,
    Query(q): Query<PageQ>,
) -> Result<Response, ApiFailure> {
    let memo = st.library.clone();
    let all = with_reader(&st, move |c| Ok(memo.organized(c)?.shoots.clone())).await?;
    let (total, page) = paginate_vec(all, &q);
    Ok((
        [(
            axum::http::HeaderName::from_static("x-total-count"),
            total.to_string(),
        )],
        Json(page),
    )
        .into_response())
}

/// Admin: a measured or entered clock period; every derived time is recomputed from it.
#[utoipa::path(post, path = "/v1/clock-periods", tag = "library", request_body = tapelib_core::event::ClockPeriod, responses((status = 200, body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn clock_period(
    State(st): State<AppState>,
    Json(p): Json<tapelib_core::event::ClockPeriod>,
) -> ApiResult<serde_json::Value> {
    with_archive(&st, move |a| Ok(a.add_clock_period(&p)?)).await?;
    Ok(Json(serde_json::json!({})))
}

/// Streams a file to the client (an original or a derivative). One `Range` (`bytes=a-b`,
/// `a-`, `-n`) is honoured with 206, so players can seek and HLS can fetch byte ranges; other
/// range forms get the whole file.
async fn stream_file(
    p: std::path::PathBuf,
    headers: &axum::http::HeaderMap,
) -> Result<Response, ApiFailure> {
    use axum::http::header;
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
    let mut f = tokio::fs::File::open(&p)
        .await
        .map_err(|e| api_err(StatusCode::NOT_FOUND, "not_found", e))?;
    let len = f
        .metadata()
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?
        .len();
    let ctype = match p
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mov") => "video/quicktime",
        Some("mp4") => "video/mp4",
        Some("ts") => "video/mp2t",
        Some("mxf") => "application/mxf",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    };
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| byte_range(v, len));
    let (status, start, n) = match range {
        Some(Ok((a, b))) => (StatusCode::PARTIAL_CONTENT, a, b - a + 1),
        Some(Err(())) => {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{len}"))],
            )
                .into_response());
        }
        None => (StatusCode::OK, 0, len),
    };
    f.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?;
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(f.take(n)));
    let mut r = (
        status,
        [
            (header::CONTENT_LENGTH, n.to_string()),
            (header::CONTENT_TYPE, ctype.to_owned()),
            (header::ACCEPT_RANGES, "bytes".to_owned()),
        ],
        body,
    )
        .into_response();
    if status == StatusCode::PARTIAL_CONTENT {
        r.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{len}", start + n - 1)
                .parse()
                .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?,
        );
    }
    Ok(r)
}

/// One `bytes=` range of a `len`-byte file: `Some(Ok((first, last)))`, `Some(Err(()))` when
/// it cannot be satisfied, `None` when absent or not a single range (the whole file is sent).
fn byte_range(v: &str, len: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = v.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    let r = match (a.parse::<u64>().ok(), b.parse::<u64>().ok()) {
        (Some(a), Some(b)) if a <= b => (a, b.min(len.saturating_sub(1))),
        (Some(a), None) if b.is_empty() => (a, len.saturating_sub(1)),
        (None, Some(n)) if a.is_empty() && n > 0 => (len.saturating_sub(n), len.saturating_sub(1)),
        _ => return None,
    };
    Some(if len == 0 || r.0 >= len {
        Err(())
    } else {
        Ok(r)
    })
}

/// `GET /v1/contents/{cid}`: the bytes of an original (readers, workers, admin; Inv. 10 never
/// lets anyone change them).
#[utoipa::path(get, path = "/v1/contents/{cid}", tag = "contents", params(("cid" = String, Path, description = "Content ID")), responses((status = 200, description = "The original's bytes", content_type = "application/octet-stream", body = Vec<u8>), (status = "default", description = "Error", body = ApiError)))]
async fn download(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiFailure> {
    let c = content_id(&cid)?;
    let p = with_archive(&st, move |a| {
        a.content_path(c)?.ok_or_else(|| {
            api_err(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("{c} is not held here"),
            )
        })
    })
    .await?;
    stream_file(p, &headers).await
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct JobsQ {
    recipe: String,
    version: u32,
    tool: String,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct DerivedJobsQ {
    /// `proxy`, `sprite`, `waveform`, `hls` or `thumb`.
    kind: String,
    recipe: String,
    version: u32,
    tool: String,
}

#[utoipa::path(get, path = "/v1/jobs/derived", tag = "derived", params(DerivedJobsQ), responses((status = 200, description = "Originals of the kind's media class lacking this derivative", body = Vec<ContentId>), (status = "default", description = "Error", body = ApiError)))]
async fn derived_jobs(
    State(st): State<AppState>,
    Query(q): Query<DerivedJobsQ>,
) -> ApiResult<Vec<ContentId>> {
    // Analysis jobs are owned exclusively by the leased `/v1/jobs/analyze/*` queue.
    if q.kind == "analysis" {
        return Ok(Json(Vec::new()));
    }
    with_archive(&st, move |a| {
        Ok(a.derivative_jobs(&q.kind, &q.recipe, q.version, &q.tool)?)
    })
    .await
    .map(Json)
}

/// `GET /v1/derived/{cid}/{recipe}/index.m3u8`: the HLS playlist of an `hls` derivative, byte
/// ranges into the one file at `/v1/derived/{cid}/{recipe}`.
#[utoipa::path(get, path = "/v1/derived/{cid}/{recipe}/index.m3u8", tag = "derived", params(("cid" = String, Path, description = "Content ID"), ("recipe" = String, Path, description = "HLS recipe")), responses((status = 200, description = "HLS media playlist", content_type = "application/vnd.apple.mpegurl", body = String), (status = "default", description = "Error", body = ApiError)))]
async fn hls_playlist(
    State(st): State<AppState>,
    UrlPath((cid, recipe)): UrlPath<(String, String)>,
) -> Result<Response, ApiFailure> {
    let c = content_id(&cid)?;
    let r = recipe.clone();
    let d = with_reader(&st, move |cat| {
        cat.derivative_for(c, &r)
            .map_err(Error::from)?
            .filter(|d| d.kind == "hls")
            .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "not_found", "no such HLS derivative"))
    })
    .await?;
    let index: tapelib_core::hls::Index = serde_json::from_value(d.made)
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?;
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "application/vnd.apple.mpegurl",
        )],
        tapelib_core::hls::playlist(&index, &format!("/v1/derived/{cid}/{recipe}")),
    )
        .into_response())
}

#[utoipa::path(get, path = "/v1/jobs/proxies", tag = "derived", params(JobsQ), responses((status = 200, description = "Originals lacking this proxy", body = Vec<ContentId>), (status = "default", description = "Error", body = ApiError)))]
async fn proxy_jobs(
    State(st): State<AppState>,
    Query(q): Query<JobsQ>,
) -> ApiResult<Vec<ContentId>> {
    with_archive(&st, move |a| {
        Ok(a.proxy_jobs(&q.recipe, q.version, &q.tool)?)
    })
    .await
    .map(Json)
}

#[utoipa::path(get, path = "/v1/derived/{cid}/{recipe}", tag = "derived", params(("cid" = String, Path, description = "Content ID"), ("recipe" = String, Path, description = "Derivative recipe")), responses((status = 200, description = "The derivative's bytes", content_type = "application/octet-stream", body = Vec<u8>), (status = "default", description = "Error", body = ApiError)))]
async fn get_derived(
    State(st): State<AppState>,
    UrlPath((cid, recipe)): UrlPath<(String, String)>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiFailure> {
    let c = content_id(&cid)?;
    let root = st.cfg.root.clone();
    let p = with_reader(&st, move |cat| {
        tapelib_store::derived::derivative_for_from_catalog(&root, cat, c, &recipe)?
            .map(|(p, _)| p)
            .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "not_found", "no such derivative"))
    })
    .await?;
    stream_file(p, &headers).await
}

#[utoipa::path(put, path = "/v1/derived/{cid}/{recipe}", tag = "derived", params(("cid" = String, Path, description = "Content ID"), ("recipe" = String, Path, description = "Derivative recipe")), request_body(content = Vec<u8>, content_type = "application/octet-stream"), responses((status = 200, description = "`{len}`", body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn put_derived(
    State(st): State<AppState>,
    UrlPath((cid, recipe)): UrlPath<(String, String)>,
    body: Body,
) -> ApiResult<serde_json::Value> {
    if recipe == tapelib_core::analysis::CLIP_QUALITY_RECIPE {
        return Err(api_err(
            StatusCode::CONFLICT,
            "use-analyze-protocol",
            "analysis uploads moved to the leased /v1/jobs/analyze/* protocol",
        ));
    }
    let c = content_id(&cid)?;
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let reader = SyncIoBridge::new(StreamReader::new(stream));
    let incoming = st.incoming.clone();
    let n = tokio::task::spawn_blocking(move || {
        incoming
            .receive(c, &recipe, reader)
            .map_err(ApiFailure::from)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(serde_json::json!({ "len": n })))
}

/// `POST /v1/derived/{cid}/{recipe}`: the upload is complete; hash, place, journal.
#[derive(Debug, Clone, serde::Serialize, Deserialize, utoipa::ToSchema)]
pub struct DerivedDone {
    pub kind: String,
    pub recipes_version: u32,
    pub ext: String,
    pub made: serde_json::Value,
    pub tool: String,
}

#[utoipa::path(post, path = "/v1/derived/{cid}/{recipe}", tag = "derived", params(("cid" = String, Path, description = "Content ID"), ("recipe" = String, Path, description = "Derivative recipe")), request_body = DerivedDone, responses((status = 200, body = tapelib_core::event::Derived), (status = "default", description = "Error", body = ApiError)))]
async fn add_derived(
    State(st): State<AppState>,
    UrlPath((cid, recipe)): UrlPath<(String, String)>,
    Json(d): Json<DerivedDone>,
) -> ApiResult<tapelib_core::event::Derived> {
    if d.kind == "analysis" || recipe == tapelib_core::analysis::CLIP_QUALITY_RECIPE {
        return Err(api_err(
            StatusCode::CONFLICT,
            "use-analyze-protocol",
            "analysis completion moved to the leased /v1/jobs/analyze/* protocol",
        ));
    }
    let c = content_id(&cid)?;
    with_archive(&st, move |a| {
        Ok(a.add_derivative(
            c,
            &d.kind,
            &recipe,
            d.recipes_version,
            &d.ext,
            d.made,
            &d.tool,
        )?)
    })
    .await
    .map(Json)
}

#[utoipa::path(post, path = "/v1/health-reports", tag = "derived", request_body = tapelib_core::event::Health, responses((status = 200, body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn health_report(
    State(st): State<AppState>,
    Json(h): Json<tapelib_core::event::Health>,
) -> ApiResult<serde_json::Value> {
    with_archive(&st, move |a| Ok(a.record_health(&h)?)).await?;
    Ok(Json(serde_json::json!({})))
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct CheckoutQ {
    /// Comma-separated content IDs.
    contents: String,
    /// Comma-separated recipes in preference order.
    recipes: Option<String>,
    /// Optional resolution target (`auto-540p`, `auto-720p`, `auto-1080p`, or `fixed-full|half|quarter|eighth`).
    /// When set, resolves the optimal proxy scale per clip from its probed original dimensions.
    target: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
struct CheckoutBody {
    /// Content IDs to include in the checkout (no URL-length limit).
    contents: Vec<ContentId>,
    /// Optional recipes in preference order.
    #[serde(default)]
    recipes: Option<Vec<String>>,
    /// Optional resolution target (`auto-540p`, `auto-720p`, `auto-1080p`, or `fixed-full|half|quarter|eighth`).
    #[serde(default)]
    target: Option<String>,
}

fn default_checkout_recipes() -> Vec<String> {
    vec![
        "h264-intra-quarter".into(),
        "h264-intra-half".into(),
        "h264-gop12-half".into(),
        "h264-gop12-quarter".into(),
    ]
}

#[utoipa::path(get, path = "/v1/checkout", tag = "edit", params(CheckoutQ), responses((status = 200, body = tapelib_store::projects::Checkout), (status = "default", description = "Error", body = ApiError)))]
async fn checkout(
    State(st): State<AppState>,
    Query(q): Query<CheckoutQ>,
) -> ApiResult<tapelib_store::projects::Checkout> {
    let contents = q
        .contents
        .split(',')
        .filter(|s| !s.is_empty())
        .map(content_id)
        .collect::<Result<Vec<_>, _>>()?;
    let recipes: Vec<String> = q.recipes.map_or_else(default_checkout_recipes, |r| {
        r.split(',').map(str::to_owned).collect()
    });
    let target = q.target;
    with_archive(&st, move |a| {
        Ok(a.checkout_with_target(&contents, target.as_deref(), &recipes)?)
    })
    .await
    .map(Json)
}

#[utoipa::path(post, path = "/v1/checkout", tag = "edit", request_body = CheckoutBody, responses((status = 200, body = tapelib_store::projects::Checkout), (status = "default", description = "Error", body = ApiError)))]
async fn checkout_post(
    State(st): State<AppState>,
    Json(b): Json<CheckoutBody>,
) -> ApiResult<tapelib_store::projects::Checkout> {
    let recipes = b.recipes.unwrap_or_else(default_checkout_recipes);
    let target = b.target;
    let contents = b.contents;
    with_archive(&st, move |a| {
        Ok(a.checkout_with_target(&contents, target.as_deref(), &recipes)?)
    })
    .await
    .map(Json)
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct SendQ {
    /// `otio`, `fcp7`, or `edl:<fps>`
    format: String,
    name: String,
}

impl From<tapelib_store::projects::Refused> for ApiFailure {
    fn from(e: tapelib_store::projects::Refused) -> Self {
        use tapelib_store::projects::Refused;
        match e {
            Refused::Store(e) => e.into(),
            e @ (Refused::References(_) | Refused::Format(_)) => {
                api_err(StatusCode::UNPROCESSABLE_ENTITY, "project_refused", e)
            }
        }
    }
}

/// J5 send: the project bytes; refused with every unresolved reference listed.
#[utoipa::path(post, path = "/v1/projects", tag = "edit", params(SendQ), request_body(content = Vec<u8>, content_type = "application/octet-stream", description = "The project file as exported"), responses((status = 200, body = tapelib_core::event::ProjectSent), (status = 422, description = "Refused, with every unresolved reference", body = ApiError), (status = "default", description = "Error", body = ApiError)))]
async fn send_project(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    Query(q): Query<SendQ>,
    body: axum::body::Bytes,
) -> ApiResult<tapelib_core::event::ProjectSent> {
    let sent = with_archive(&st, move |a| {
        Ok(a.add_project(&q.format, &q.name, &body, &peer.name)?)
    })
    .await?;
    st.render_failures.clear(sent.project);
    Ok(Json(sent))
}

#[utoipa::path(get, path = "/v1/projects", tag = "edit", responses((status = 200, body = Vec<tapelib_core::event::ProjectSent>), (status = "default", description = "Error", body = ApiError)))]
async fn projects(State(st): State<AppState>) -> ApiResult<Vec<tapelib_core::event::ProjectSent>> {
    with_archive(&st, |a| {
        Ok(a.catalog()
            .projects()
            .map_err(Error::from)?
            .into_values()
            .collect())
    })
    .await
    .map(Json)
}

#[utoipa::path(get, path = "/v1/projects/{id}/plan", tag = "edit", params(("id" = String, Path, description = "Project content ID")), responses((status = 200, body = tapelib_edit::Plan), (status = "default", description = "Error", body = ApiError)))]
async fn project_plan(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<tapelib_edit::Plan> {
    let id = content_id(&id)?;
    with_archive(&st, move |a| Ok(a.project_plan(id)?))
        .await
        .map(Json)
}

#[utoipa::path(get, path = "/v1/jobs/renders", tag = "edit", responses((status = 200, description = "Projects without a render (excluding permanently failed or cooling-down jobs)", body = Vec<ContentId>), (status = "default", description = "Error", body = ApiError)))]
async fn render_jobs(State(st): State<AppState>) -> ApiResult<Vec<ContentId>> {
    let jobs = with_archive(&st, |a| Ok(a.render_jobs()?)).await?;
    let eligible = jobs
        .into_iter()
        .filter(|id| !st.render_failures.should_skip(*id))
        .collect();
    Ok(Json(eligible))
}

#[utoipa::path(get, path = "/v1/renders/failures", tag = "edit", responses((status = 200, description = "Projects whose render failed on a render worker", body = Vec<RenderFailure>), (status = "default", description = "Error", body = ApiError)))]
async fn render_failures(State(st): State<AppState>) -> ApiResult<Vec<RenderFailure>> {
    Ok(Json(st.render_failures.list()))
}

#[utoipa::path(post, path = "/v1/renders/{id}/fail", tag = "edit", params(("id" = String, Path, description = "Project content ID")), request_body = RenderFailReq, responses((status = 200, body = RenderFailure), (status = "default", description = "Error", body = ApiError)))]
async fn fail_render(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(id): UrlPath<String>,
    Json(req): Json<RenderFailReq>,
) -> ApiResult<RenderFailure> {
    let c = content_id(&id)?;
    let tool = if req.tool.trim().is_empty() {
        "tapelib-render".to_owned()
    } else {
        req.tool
    };
    let entry = st
        .render_failures
        .record(c, req.error.clone(), tool.clone(), peer.name.clone());
    st.live_log.push(
        "error",
        "render",
        format!("worker:{}", peer.name),
        format!(
            "Render failed for project {c} (attempt {}): {}",
            entry.attempts, entry.error
        ),
        Some(tool),
    );
    Ok(Json(entry))
}

#[utoipa::path(get, path = "/v1/renders/{id}", tag = "edit", params(("id" = String, Path, description = "Project content ID")), responses((status = 200, description = "The render's bytes", content_type = "application/octet-stream", body = Vec<u8>), (status = "default", description = "Error", body = ApiError)))]
async fn get_render(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiFailure> {
    let id = content_id(&id)?;
    let p = with_archive(&st, move |a| {
        let r = a.catalog().renders().map_err(Error::from)?.remove(&id);
        r.map(|r| a.config().root.join(r.path))
            .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "not_found", "no render"))
    })
    .await?;
    stream_file(p, &headers).await
}

#[utoipa::path(put, path = "/v1/renders/{id}", tag = "edit", params(("id" = String, Path, description = "Project content ID")), request_body(content = Vec<u8>, content_type = "application/octet-stream"), responses((status = 200, description = "`{len}`", body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn put_render(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    body: Body,
) -> ApiResult<serde_json::Value> {
    let c = content_id(&id)?;
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let reader = SyncIoBridge::new(StreamReader::new(stream));
    let incoming = st.incoming.clone();
    let n = tokio::task::spawn_blocking(move || {
        incoming
            .receive(c, "render", reader)
            .map_err(ApiFailure::from)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(serde_json::json!({ "len": n })))
}

/// `POST /v1/renders/{project}`: the upload is complete; hash, place, journal with lineage.
#[derive(Debug, Clone, serde::Serialize, Deserialize, utoipa::ToSchema)]
pub struct RenderDone {
    pub ext: String,
    pub made: serde_json::Value,
    pub tool: String,
}

#[utoipa::path(post, path = "/v1/renders/{id}", tag = "edit", params(("id" = String, Path, description = "Project content ID")), request_body = RenderDone, responses((status = 200, body = tapelib_core::event::RenderCreated), (status = "default", description = "Error", body = ApiError)))]
async fn add_render(
    State(st): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Json(d): Json<RenderDone>,
) -> ApiResult<tapelib_core::event::RenderCreated> {
    let c = content_id(&id)?;
    let created = with_archive(&st, move |a| Ok(a.add_render(c, &d.ext, d.made, &d.tool)?)).await?;
    st.render_failures.clear(c);
    Ok(Json(created))
}

/// Prometheus text format (scrape with a reader certificate).
#[utoipa::path(get, path = "/v1/metrics", tag = "ops", responses((status = 200, description = "Prometheus text format", content_type = "text/plain", body = String), (status = "default", description = "Error", body = ApiError)))]
async fn metrics(State(st): State<AppState>) -> Result<Response, ApiFailure> {
    let text = with_archive(&st, |a| Ok(a.metrics()?)).await?;
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        text,
    )
        .into_response())
}

/// Admin: rebuild views and XMP sidecars.
#[utoipa::path(post, path = "/v1/views", tag = "library", request_body = tapelib_store::views::ViewSettings, responses((status = 200, body = tapelib_store::views::Report), (status = "default", description = "Error", body = ApiError)))]
async fn views(
    State(st): State<AppState>,
    Json(v): Json<tapelib_store::views::ViewSettings>,
) -> ApiResult<tapelib_store::views::Report> {
    with_archive(&st, move |a| {
        Ok(a.build_views(&tapelib_organize::Settings::default(), &v)?)
    })
    .await
    .map(Json)
}

/// Admin: a person's shoot decision (rename, merge, split), journaled and replayed.
#[utoipa::path(post, path = "/v1/shoot-decisions", tag = "library", request_body = tapelib_core::event::ShootDecision, responses((status = 200, body = serde_json::Value), (status = "default", description = "Error", body = ApiError)))]
async fn shoot_decision(
    State(st): State<AppState>,
    Json(d): Json<tapelib_core::event::ShootDecision>,
) -> ApiResult<serde_json::Value> {
    with_archive(&st, move |a| Ok(a.add_shoot_decision(&d)?)).await?;
    Ok(Json(serde_json::json!({})))
}

/// Server-sent events: every journal event as it is appended (`event: journal`, data: JSON
/// with seq, ts, actor, kind, payload). A client that falls behind gets `event: lagged` and
/// should reload what it shows.
#[utoipa::path(get, path = "/v1/events", tag = "ops", responses((status = 200, description = "Server-sent events: `journal` (JSON: seq, ts, actor, kind, payload; payloads over 16 KiB are summarized and marked `truncated`) and `lagged`", content_type = "text/event-stream", body = String)))]
async fn events(
    State(st): State<AppState>,
) -> axum::response::sse::Sse<
    impl futures_util::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
> {
    use axum::response::sse::{Event, KeepAlive, Sse};
    use tokio::sync::broadcast::error::RecvError;
    let rx = st.events.subscribe();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        let ev = match rx.recv().await {
            Ok(LiveEvent::Journal(data)) => Event::default().event("journal").data(data),
            Ok(LiveEvent::AnalysisUpdated {
                content,
                analyzer,
                run_id,
                revision,
            }) => {
                let data = serde_json::json!({
                    "content": content.to_string(),
                    "analyzer": analyzer,
                    "run_id": run_id,
                    "revision": revision,
                })
                .to_string();
                Event::default().event("analysis.updated").data(data)
            }
            Err(RecvError::Lagged(n)) => Event::default().event("lagged").data(n.to_string()),
            Err(RecvError::Closed) => return None,
        };
        Some((Ok(ev), rx))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[utoipa::path(get, path = "/v1/clock-periods", tag = "library", responses((status = 200, body = Vec<tapelib_core::event::ClockPeriod>), (status = "default", description = "Error", body = ApiError)))]
async fn clock_periods(
    State(st): State<AppState>,
) -> ApiResult<Vec<tapelib_core::event::ClockPeriod>> {
    with_archive(&st, |a| {
        Ok(a.catalog().clock_periods().map_err(Error::from)?)
    })
    .await
    .map(Json)
}

/// Public CA certificate PEM for fingerprint-pinned enrollment bootstrap (`tapelib-enroll://v1/`).
#[utoipa::path(get, path = "/v1/enroll/ca", tag = "ops", responses((status = 200, description = "CA certificate PEM", content_type = "application/x-pem-file", body = String), (status = "default", description = "Error", body = ApiError)))]
async fn enroll_ca(State(st): State<AppState>) -> Result<Response, ApiFailure> {
    if st.cfg.tls.ca_key.is_none() {
        return Err(api_err(
            StatusCode::NOT_FOUND,
            "not-found",
            "online enrollment is not enabled on this server",
        ));
    }
    let pem = tokio::fs::read_to_string(&st.cfg.tls.ca)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?;
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/x-pem-file")],
        pem,
    )
        .into_response())
}

/// Admin: create a short-lived, single-use `tapelib-enroll://v1/...` device pairing bundle.
#[utoipa::path(post, path = "/v1/enroll/tokens", tag = "ops", request_body = tapelib_api::enroll::CreateTokenReq, responses((status = 200, body = tapelib_api::enroll::CreateTokenResp), (status = "default", description = "Error", body = ApiError)))]
async fn enroll_create_token(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<tapelib_api::enroll::CreateTokenReq>,
) -> ApiResult<tapelib_api::enroll::CreateTokenResp> {
    if st.cfg.tls.ca_key.is_none() {
        return Err(api_err(
            StatusCode::NOT_IMPLEMENTED,
            "not-enabled",
            "online enrollment requires tls.ca_key in server.toml",
        ));
    }
    let ca_pem = tokio::fs::read_to_string(&st.cfg.tls.ca)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?;
    let resp = st
        .enroll
        .create(&ca_pem, req)
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, "bad-request", e))?;
    tracing::info!(
        "admin {} issued enrollment token for {:?}:{} (expires {})",
        peer.name,
        resp.bundle.role,
        resp.bundle.name,
        resp.bundle.expires_at
    );
    Ok(Json(resp))
}

/// Redeem a single-use enrollment token + client-generated PKCS#10 CSR for a signed mTLS cert.
#[utoipa::path(post, path = "/v1/enroll/redeem", tag = "ops", request_body = tapelib_api::enroll::RedeemReq, responses((status = 200, body = tapelib_api::enroll::RedeemResp), (status = "default", description = "Error", body = ApiError)))]
async fn enroll_redeem(
    State(st): State<AppState>,
    Json(req): Json<tapelib_api::enroll::RedeemReq>,
) -> ApiResult<tapelib_api::enroll::RedeemResp> {
    let Some(ca_key_path) = &st.cfg.tls.ca_key else {
        return Err(api_err(
            StatusCode::NOT_IMPLEMENTED,
            "not-enabled",
            "online enrollment requires tls.ca_key in server.toml",
        ));
    };
    let trust_ca_pem = tokio::fs::read_to_string(&st.cfg.tls.ca)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?;
    let signing_ca_pem = match st.cfg.tls.ca_cert.as_ref() {
        Some(p) => tokio::fs::read_to_string(p)
            .await
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?,
        None => trust_ca_pem.clone(),
    };
    let ca_key_pem = tokio::fs::read_to_string(ca_key_path)
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?;
    let enroll = st.enroll.clone();
    let resp = tokio::task::spawn_blocking(move || {
        enroll.redeem(&trust_ca_pem, &signing_ca_pem, &ca_key_pem, req)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?
    .map_err(|e| api_err(StatusCode::UNAUTHORIZED, "enroll-failed", e))?;
    tracing::info!(
        "enrolled mTLS certificate for {:?}:{}",
        resp.role,
        resp.name
    );
    Ok(Json(resp))
}

#[cfg(test)]
mod range_tests {
    use super::byte_range;

    #[test]
    fn single_byte_ranges() {
        assert_eq!(byte_range("bytes=0-99", 1000), Some(Ok((0, 99))));
        assert_eq!(byte_range("bytes=900-", 1000), Some(Ok((900, 999))));
        assert_eq!(byte_range("bytes=-100", 1000), Some(Ok((900, 999))));
        assert_eq!(byte_range("bytes=-5000", 1000), Some(Ok((0, 999))));
        assert_eq!(byte_range("bytes=990-5000", 1000), Some(Ok((990, 999))));
        assert_eq!(byte_range("bytes=1000-", 1000), Some(Err(())));
        assert_eq!(byte_range("bytes=0-", 0), Some(Err(())));
        // Not one satisfiable-or-not single range: the whole file.
        assert_eq!(byte_range("bytes=0-1,5-9", 1000), None);
        assert_eq!(byte_range("bytes=9-1", 1000), None);
        assert_eq!(byte_range("items=0-1", 1000), None);
        assert_eq!(byte_range("bytes=-0", 1000), None);
    }
}

/// What `/v1/health` reports, refreshed after every archive operation so health checks never
/// wait for the archive lock.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub location: String,
    pub journal_seq: u64,
    pub read_only: Option<String>,
    pub open_ingests: usize,
    pub journal_damage: Option<String>,
    pub seal_changed: usize,
}

#[derive(Debug, Default)]
pub struct SnapshotCell(Mutex<Snapshot>);

impl SnapshotCell {
    fn refresh(&self, a: &Archive) {
        let s = Snapshot {
            location: a.config().location.id.clone(),
            journal_seq: a.journal_seq(),
            read_only: a.read_only().map(str::to_owned),
            open_ingests: a.open_ingests().len(),
            journal_damage: a.journal_damage().map(str::to_owned),
            seal_changed: a.seal_changed(),
        };
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = s;
    }

    fn get(&self) -> Snapshot {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Largest payload sent as is over SSE; bigger ones are summarized (`truncated: true`), so a
/// large event never floods every open browser tab.
const SSE_PAYLOAD_MAX: usize = 16 * 1024;

/// The SSE `journal` record for one entry: `seq`, `ts`, `actor`, `kind` and a bounded `payload`.
/// Verifications keep their shape with `ok` emptied and counted in `ok_count`, so watchers still
/// see every failure.
pub fn sse_record(e: &tapelib_journal::Entry) -> String {
    let raw = e.payload.get();
    let (payload, truncated) = if raw.len() <= SSE_PAYLOAD_MAX {
        (
            serde_json::from_str(raw).unwrap_or(serde_json::Value::Null),
            false,
        )
    } else if e.kind == tapelib_core::event::kind::VERIFICATION {
        match serde_json::from_str::<Verification>(raw) {
            Ok(v) => (
                serde_json::json!({
                    "location": v.location, "method": v.method, "ok": [], "ok_count": v.ok.len(),
                    "failed": v.failed, "tool": v.tool, "uncached": v.uncached,
                }),
                true,
            ),
            Err(_) => (serde_json::Value::Null, true),
        }
    } else {
        (serde_json::Value::Null, true)
    };
    let mut v = serde_json::json!({
        "seq": e.seq, "ts": e.ts, "actor": e.actor, "kind": e.kind, "payload": payload,
    });
    if truncated {
        v["truncated"] = serde_json::Value::Bool(true);
    }
    v.to_string()
}

#[cfg(test)]
mod sse_tests {
    use super::*;

    fn entry(kind: &str, payload: &serde_json::Value) -> tapelib_journal::Entry {
        tapelib_journal::Entry {
            v: 1,
            seq: 7,
            ts: jiff::Timestamp::UNIX_EPOCH,
            actor: "t".into(),
            kind: kind.into(),
            payload: serde_json::value::to_raw_value(payload).unwrap(),
            prev: String::new(),
            hash: String::new(),
            pos: tapelib_journal::Position {
                file: String::new(),
                start: 0,
                end: 0,
            },
        }
    }

    #[test]
    fn large_payloads_are_summarized_and_failures_kept() {
        let ok: Vec<ContentId> = (0..2000u32)
            .map(|i| ContentId::of(&i.to_le_bytes()))
            .collect();
        let bad = ContentId::of(b"bad");
        let v = Verification {
            location: "nas".into(),
            method: tapelib_core::event::Method::Full,
            ok,
            failed: vec![bad],
            tool: "t".into(),
            uncached: true,
            copy_id: None,
            generation: None,
        };
        let s = sse_record(&entry(
            tapelib_core::event::kind::VERIFICATION,
            &serde_json::to_value(&v).unwrap(),
        ));
        assert!(s.len() < 2048, "{} bytes", s.len());
        let r: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(r["truncated"], true);
        assert_eq!(r["payload"]["ok_count"], 2000);
        let back: Verification = serde_json::from_value(r["payload"].clone()).unwrap();
        assert_eq!(back.failed, vec![bad]);

        let small = sse_record(&entry("asset.tags", &serde_json::json!({"contents": []})));
        let r: serde_json::Value = serde_json::from_str(&small).unwrap();
        assert!(r.get("truncated").is_none());
        assert_eq!(r["payload"]["contents"], serde_json::json!([]));
    }
}

/// Read-only catalog connections for library queries, so browsing never waits for the archive
/// lock (WAL: readers see every committed entry and do not block the writer).
#[derive(Debug)]
pub struct ReadPool {
    path: std::path::PathBuf,
    conns: Vec<Mutex<Option<tapelib_catalog::Catalog>>>,
    next: std::sync::atomic::AtomicUsize,
}

impl ReadPool {
    #[must_use]
    pub fn new(path: std::path::PathBuf, size: usize) -> Self {
        Self {
            path,
            conns: (0..size.max(1)).map(|_| Mutex::new(None)).collect(),
            next: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Runs `f` on a free connection (opened on first use; blocking: call off the runtime).
    fn with<T>(
        &self,
        f: impl FnOnce(&tapelib_catalog::Catalog) -> Result<T, ApiFailure>,
    ) -> Result<T, ApiFailure> {
        let free = self.conns.iter().find_map(|c| c.try_lock().ok());
        let mut g = match free {
            Some(g) => g,
            None => {
                let i =
                    self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % self.conns.len();
                self.conns[i].lock().map_err(poisoned)?
            }
        };
        if g.is_none() {
            *g = Some(tapelib_catalog::Catalog::open_read_only(&self.path).map_err(Error::from)?);
        }
        match g.as_ref() {
            Some(c) => f(c),
            None => Err(api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "no catalog connection",
            )),
        }
    }
}

/// Runs `f` on a read-only catalog connection on a blocking thread.
async fn with_reader<T: Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&tapelib_catalog::Catalog) -> Result<T, ApiFailure> + Send + 'static,
) -> Result<T, ApiFailure> {
    let pool = st.reader.clone();
    tokio::task::spawn_blocking(move || pool.with(f))
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))?
}

/// Derived library views, computed once per journal position instead of on every request.
#[derive(Debug, Default)]
pub struct LibraryMemo {
    organized: Mutex<Option<(u64, Arc<Organized>)>>,
    organize_build: Mutex<()>,
    cards: Mutex<
        Option<(
            u64,
            std::time::Instant,
            Arc<Vec<tapelib_organize::cards::CardSession>>,
        )>,
    >,
}

/// The organizer's output plus O(1) lookup indexes by `ContentId` and `(IngestId, primary_path)`.
#[derive(Debug)]
pub struct Organized {
    pub clips: Vec<tapelib_organize::Clip>,
    pub shoots: Vec<tapelib_organize::Shoot>,
    pub facts: Vec<tapelib_organize::FileFact>,
    pub periods: Vec<tapelib_core::event::ClockPeriod>,
    clip_by_cid: std::collections::HashMap<ContentId, usize>,
    shoot_by_cid: std::collections::HashMap<ContentId, usize>,
    fact_by_primary: std::collections::HashMap<(IngestId, String), usize>,
}

impl Organized {
    #[must_use]
    pub fn clip_of(&self, cid: ContentId) -> Option<&tapelib_organize::Clip> {
        self.clip_by_cid.get(&cid).map(|&i| &self.clips[i])
    }

    #[must_use]
    pub fn shoot_info_of(&self, cid: ContentId) -> (Option<ContentId>, Option<String>) {
        let Some(&idx) = self.shoot_by_cid.get(&cid) else {
            return (None, None);
        };
        let sh = &self.shoots[idx];
        (
            Some(sh.id),
            sh.name.clone().or_else(|| sh.suggested_name.clone()),
        )
    }

    #[must_use]
    pub fn primary_fact_of(
        &self,
        clip: &tapelib_organize::Clip,
    ) -> Option<&tapelib_organize::FileFact> {
        self.fact_by_primary
            .get(&(clip.ingest, clip.primary.clone()))
            .map(|&i| &self.facts[i])
            .or_else(|| {
                self.facts
                    .iter()
                    .find(|f| f.content == clip.id && f.ingest == clip.ingest)
            })
    }
}

impl LibraryMemo {
    /// The organized library for the catalog's current journal position (single-flight per seq).
    pub(crate) fn organized(
        &self,
        cat: &tapelib_catalog::Catalog,
    ) -> Result<Arc<Organized>, ApiFailure> {
        let seq = cat.last_seq().map_err(Error::from)?;
        if let Some((s, o)) = self.organized.lock().map_err(poisoned)?.as_ref()
            && *s == seq
        {
            return Ok(o.clone());
        }
        // Single-flight guard prevents cold stampedes across ReadPool connections.
        let _build = self.organize_build.lock().map_err(poisoned)?;
        let seq = cat.last_seq().map_err(Error::from)?;
        if let Some((s, o)) = self.organized.lock().map_err(poisoned)?.as_ref()
            && *s == seq
        {
            return Ok(o.clone());
        }
        let (clips, shoots, _, facts, periods) = tapelib_store::library::organize_catalog_detailed(
            cat,
            &tapelib_organize::Settings::default(),
        )?;
        let mut clip_by_cid = std::collections::HashMap::with_capacity(clips.len());
        for (i, c) in clips.iter().enumerate() {
            clip_by_cid.entry(c.id).or_insert(i);
        }
        let mut shoot_by_cid = std::collections::HashMap::with_capacity(clips.len());
        for (si, sh) in shoots.iter().enumerate() {
            for &cid in &sh.clips {
                shoot_by_cid.entry(cid).or_insert(si);
            }
        }
        let mut fact_by_primary = std::collections::HashMap::with_capacity(facts.len());
        for (fi, f) in facts.iter().enumerate() {
            fact_by_primary
                .entry((f.ingest, f.path.clone()))
                .or_insert(fi);
        }
        let o = Arc::new(Organized {
            clips,
            shoots,
            facts,
            periods,
            clip_by_cid,
            shoot_by_cid,
            fact_by_primary,
        });
        let mut slot = self.organized.lock().map_err(poisoned)?;
        if slot.as_ref().is_none_or(|(prev, _)| seq >= *prev) {
            *slot = Some((seq, o.clone()));
        }
        Ok(o)
    }

    /// Cached SD card sessions keyed by journal seq + short TTL, computed on `ReadPool`.
    pub(crate) fn cards(
        &self,
        cat: &tapelib_catalog::Catalog,
        root: &Path,
        local_location_id: &str,
        policy: tapelib_core::protection::Policy,
        now: jiff::Timestamp,
        rt: &media::MediaRuntime,
    ) -> Result<Arc<Vec<tapelib_organize::cards::CardSession>>, ApiFailure> {
        let seq = cat.last_seq().map_err(Error::from)?;
        {
            let g = self.cards.lock().map_err(poisoned)?;
            if let Some((s, at, c)) = g.as_ref()
                && *s == seq
                && at.elapsed() < CARDS_TTL
            {
                let mut fresh = (**c).clone();
                drop(g);
                media::refresh_card_levels(cat, root, local_location_id, policy, now, &mut fresh)?;
                return Ok(Arc::new(fresh));
            }
        }
        let c = Arc::new(media::all_cards_from_catalog(
            cat,
            root,
            local_location_id,
            policy,
            now,
            rt,
        )?);
        let mut g = self.cards.lock().map_err(poisoned)?;
        if g.as_ref().is_none_or(|(prev, _, _)| seq >= *prev) {
            *g = Some((seq, std::time::Instant::now(), c.clone()));
        }
        Ok(c)
    }
}

/// Card sessions also depend on media inspections made after the last entry: recomputed when
/// the journal moves or after this long.
const CARDS_TTL: std::time::Duration = std::time::Duration::from_secs(60);

tokio::task_local! {
    /// Who the request in progress is for (`admin:me`, `user:alice via admin:web`).
    static ACTOR: String;
}

/// The header a trusted proxy sets to the signed-in person's name.
pub const USER_HEADER: &str = "x-tapelib-user";
/// Optional header a trusted proxy with an admin certificate may set (`reader` / `viewer`) to
/// downgrade a web user's request to read-only viewer privileges. Never upgrades a lower role.
pub const ROLE_HEADER: &str = "x-tapelib-role";

fn effective_peer(cfg: &Config, peer: &Peer, headers: &axum::http::HeaderMap) -> Peer {
    if peer.role == Role::Admin
        && cfg.tls.trusted_proxies.contains(&peer.name)
        && headers
            .get(ROLE_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .is_some_and(|r| r.eq_ignore_ascii_case("reader") || r.eq_ignore_ascii_case("viewer"))
    {
        return Peer {
            role: Role::Reader,
            name: peer.name.clone(),
            serial: peer.serial.clone(),
        };
    }
    peer.clone()
}

/// The request's actor: the certificate, and the signed-in person when a trusted proxy names
/// one. A name from anyone else, or not made of `[A-Za-z0-9._@+-]` (at most 64), is ignored.
fn actor_of(cfg: &Config, peer: &Peer, headers: &axum::http::HeaderMap) -> String {
    let role = serde_json::to_value(peer.role)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let cert = format!("{role}:{}", peer.name);
    let user = headers
        .get(USER_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|u| {
            !u.is_empty()
                && u.len() <= 64
                && u.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._@+-".contains(&b))
        });
    match user {
        Some(u) if cfg.tls.trusted_proxies.contains(&peer.name) => {
            format!("user:{u} via {cert}")
        }
        Some(_) => {
            tracing::warn!("ignored {USER_HEADER} from {cert}: not a trusted proxy");
            cert
        }
        None => cert,
    }
}

#[cfg(test)]
mod actor_tests {
    use super::*;

    fn cfg(trusted: &[&str]) -> Config {
        let mut c: Config = toml::from_str(
            r#"listen = "127.0.0.1:0"
root = "/x"
[location]
id = "nas"
device = "nas"
domain = "home"
[tls]
ca = "/ca"
cert = "/c"
key = "/k"
"#,
        )
        .unwrap();
        c.tls.trusted_proxies = trusted.iter().map(|s| (*s).to_owned()).collect();
        c
    }

    fn peer(name: &str) -> Peer {
        Peer {
            role: Role::Admin,
            name: name.into(),
            serial: "1".into(),
        }
    }

    fn headers(user: &str) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert(USER_HEADER, user.parse().unwrap());
        h
    }

    #[test]
    fn only_trusted_proxies_may_name_the_person() {
        let c = cfg(&["web"]);
        assert_eq!(
            actor_of(&c, &peer("web"), &headers("alice")),
            "user:alice via admin:web"
        );
        assert_eq!(
            actor_of(&c, &peer("laptop"), &headers("alice")),
            "admin:laptop"
        );
        assert_eq!(
            actor_of(&c, &peer("web"), &headers("al ice;rm")),
            "admin:web"
        );
        assert_eq!(
            actor_of(&c, &peer("web"), &axum::http::HeaderMap::new()),
            "admin:web"
        );
    }

    #[test]
    fn paginate_vec_preserves_total_and_slices_cleanly() {
        let items = vec![10, 20, 30, 40, 50];
        assert_eq!(
            paginate_vec(items.clone(), &PageQ::default()),
            (5, items.clone())
        );
        assert_eq!(
            paginate_vec(
                items.clone(),
                &PageQ {
                    limit: Some(2),
                    offset: Some(1)
                }
            ),
            (5, vec![20, 30])
        );
        assert_eq!(
            paginate_vec(
                items,
                &PageQ {
                    limit: Some(5),
                    offset: Some(10)
                }
            ),
            (5, vec![])
        );
    }
}
