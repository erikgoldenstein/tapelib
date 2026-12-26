//! Modular content-analysis orchestration, leased HTTP/mTLS worker protocol,
//! isolated GStreamer input preparation, stage-2 interpretation, and proposal decisions.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Extension, Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::TryStreamExt;
use serde::{Deserialize, Serialize};
use tapelib_analysis::interpreter::{
    InterpretationContext, ObservationRecord, ObservationSet, SubjectFacts,
};
use tapelib_analysis::key::{AnalysisKey, compute_params_hash};
use tapelib_analysis::manifest::{
    AnalyzerManifest, PrivacyClass, RenditionKind, classify_media, clip_quality_manifest,
    speech_whisper_manifest, visual_embed_manifest,
};
use tapelib_analysis::observation::{CoverageInfo, ObservationEnvelope, TimelineMapping};
use tapelib_analysis::policy::{PolicyOutcome, evaluate_policy};
use tapelib_analysis::proposal::{Proposal, ProposalStatus};
use tapelib_analysis::quality::interpreter::builtin_interpreters;
use tapelib_analysis::quality::projection::{project_clip_analysis, project_clip_summary};
use tapelib_analysis::quality::{ClipAnalysis, QUALITY_ANALYZER_ID};
use tapelib_api::{ApiError, Role};
use tapelib_catalog::AnnotationDecisionBody;
use tapelib_core::event::DecisionActor;
use tapelib_core::id::ContentId;
use tapelib_organize::resolve::ClipFields;
use tapelib_store::analysis::legacy::QualityRepository;
use tapelib_store::analysis::{
    AnalysisError, AnalysisRevision, AnalysisStore, AnalyzerQueueCounts, CompletionMeta, FailKind,
    JobStatusRow, PublishedRun, RunRow, TranscriptSegment, VisualMomentMatch,
};
use tokio_util::io::{StreamReader, SyncIoBridge};

use crate::config::{AnalysisExecutor, Config};
use crate::media::tapelib_binary;
use crate::{
    ApiFailure, ApiResult, AppState, LiveEvent, Peer, api_err, content_id, stream_file,
    with_archive,
};

const HOST_WORKER_ID: &str = concat!("host:tapelib-server-", env!("CARGO_PKG_VERSION"));

/// Shared runtime owning `derived/analysis.db`, the registered analyzer manifests, and
/// bounded input-preparation concurrency.
#[derive(Debug)]
pub struct AnalysisRuntime {
    pub store: Mutex<AnalysisStore>,
    pub registry: Vec<AnalyzerManifest>,
    pub input_permits: Arc<tokio::sync::Semaphore>,
}

impl AnalysisRuntime {
    pub fn open(cfg: &Config) -> Result<Self, AnalysisError> {
        let mut store = AnalysisStore::open(&cfg.root)?;
        store.clean_abandoned_staging();
        let _ = store.rebuild_from_disk();

        let mut registry = vec![
            clip_quality_manifest(),
            speech_whisper_manifest(),
            visual_embed_manifest(),
        ];
        for m in &mut registry {
            if cfg.analysis.enabled_analyzers.iter().any(|e| e == &m.id) {
                m.enabled = true;
            }
            if cfg.analysis.disabled_analyzers.iter().any(|d| d == &m.id) {
                m.enabled = false;
            }
        }
        for m in &cfg.analysis.analyzers {
            if AnalyzerManifest::is_valid_id(&m.id) && !registry.iter().any(|x| x.id == m.id) {
                registry.push(m.clone());
            }
        }
        Ok(Self {
            store: Mutex::new(store),
            registry,
            input_permits: Arc::new(tokio::sync::Semaphore::new(2)),
        })
    }

    #[must_use]
    pub fn manifest(&self, analyzer_id: &str) -> Option<&AnalyzerManifest> {
        self.registry.iter().find(|m| m.id == analyzer_id)
    }

    #[must_use]
    pub fn key_for(&self, cid: ContentId, analyzer_id: &str) -> Option<AnalysisKey> {
        let m = self.manifest(analyzer_id)?;
        let params_hash = compute_params_hash(m, None).ok()?;
        Some(AnalysisKey {
            content_id: cid,
            analyzer_id: m.id.clone(),
            analyzer_version: m.version,
            params_hash,
        })
    }

    /// Reads the latest published `lens.focal_equiv@1` observation for `cid`, if any.
    #[must_use]
    pub fn latest_lens_signal(
        &self,
        cid: ContentId,
    ) -> Option<tapelib_analysis::lens::VisualLensSignal> {
        let store = self.store.lock().ok()?;
        let run = store.active_run_for(cid, QUALITY_ANALYZER_ID).ok()??;
        let (_, obs) = store.load_run_observations(&run).ok()?;
        obs.into_iter().rev().find_map(|o| {
            if (o.kind.as_str(), o.schema) == tapelib_analysis::lens::LENS_FOCAL_EQUIV_SCHEMA {
                serde_json::from_value(o.payload).ok()
            } else {
                None
            }
        })
    }

    /// Intersects worker's advertised analyzers with server-side ACLs and rendition rules.
    /// A worker can NEVER grant itself access by advertising an analyzer it isn't authorized for.
    #[must_use]
    pub fn authorized_analyzers(
        &self,
        peer: &Peer,
        advertised: &[String],
        cfg: &Config,
    ) -> Vec<String> {
        let acl = cfg.analysis.workers.get(&peer.name);
        let mut allowed = Vec::new();
        for m in &self.registry {
            if !m.enabled {
                continue;
            }
            if !advertised.is_empty() && !advertised.iter().any(|a| a == &m.id) {
                continue;
            }
            let permitted = match (peer.role, acl) {
                // Explicit ACL configured for this worker identity: always enforce it.
                (_, Some(a)) => {
                    let id_ok = a.allowed_analyzers.iter().any(|x| x == &m.id);
                    let rend_ok = a.allowed_renditions.is_empty()
                        || a.allowed_renditions.contains(&m.input.rendition);
                    id_ok && rend_ok
                }
                // Full `Role::Worker` / `Role::Admin` without an explicit ACL may run non-biometric local analyzers.
                (Role::Worker | Role::Admin, None) => m.privacy != PrivacyClass::BiometricOptIn,
                // Least-privilege `Role::Analyzer` (and other roles) without an explicit ACL are denied by default.
                _ => false,
            };
            if permitted {
                allowed.push(m.id.clone());
            }
        }
        allowed
    }

    /// Populates pending jobs in `derived/analysis.db` for every enabled analyzer matching
    /// sealed clips in the archive (skipping already-completed runs and legacy v2 quality).
    pub fn sync_pending_jobs(&self, archive: &tapelib_store::Archive) {
        let Ok((clips, _)) = archive.organize(&tapelib_organize::Settings::default()) else {
            return;
        };
        let Ok(probes) = archive.catalog().probes() else {
            return;
        };
        let Ok(mut store) = self.store.lock() else {
            return;
        };
        for m in &self.registry {
            if !m.enabled {
                continue;
            }
            let Ok(params_hash) = compute_params_hash(m, None) else {
                continue;
            };
            for clip in &clips {
                let probe_val = probes.get(&clip.id).map(|(_, v)| v);
                let mc = classify_media(&clip.primary, probe_val);
                if !m.media_classes.contains(&mc) {
                    continue;
                }
                // Smart audio scheduling: skip silent clips (e.g. HDZero FPV .ts) for audio-only
                // analyzers like `speech.whisper` so workers never waste cycles on silent footage.
                if m.input.rendition == RenditionKind::AudioOnly
                    && !clip_likely_has_audio(&clip.primary, probe_val)
                {
                    continue;
                }
                let key = AnalysisKey {
                    content_id: clip.id,
                    analyzer_id: m.id.clone(),
                    analyzer_version: m.version,
                    params_hash: params_hash.clone(),
                };
                if m.id == QUALITY_ANALYZER_ID {
                    let repo = QualityRepository::new(&store, archive.catalog());
                    if repo.has_current_key(&key).unwrap_or(false) {
                        continue;
                    }
                }
                let _ = store.enqueue(&key, 0, false);
            }
        }
    }
}

fn map_analysis_err(e: AnalysisError) -> ApiFailure {
    match e {
        AnalysisError::StaleLease => api_err(
            StatusCode::CONFLICT,
            "stale-lease",
            "lease expired, superseded, or unauthorized",
        ),
        AnalysisError::NotFound(m) => api_err(StatusCode::NOT_FOUND, "not-found", m),
        AnalysisError::BadInput(m) => api_err(StatusCode::BAD_REQUEST, "bad-request", m),
        AnalysisError::Validation(v) => api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid-observations",
            v.to_string(),
        ),
        other => api_err(StatusCode::INTERNAL_SERVER_ERROR, "analysis-error", other),
    }
}

// ── Wire DTOs ────────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct AnalyzerInfo {
    pub manifest: AnalyzerManifest,
    pub queue: AnalyzerQueueCounts,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct AnalyzersOverview {
    pub mode: AnalysisExecutor,
    pub revision: AnalysisRevision,
    pub analyzers: Vec<AnalyzerInfo>,
    pub recent_jobs: Vec<JobStatusRow>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct EnqueueAnalysisReq {
    pub content: String,
    pub analyzer: String,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub priority: i32,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct ClaimReq {
    #[serde(default)]
    pub analyzers: Vec<String>,
    #[serde(default = "default_lease_secs")]
    pub lease_seconds: u64,
}

const fn default_lease_secs() -> u64 {
    300
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ClaimedInputDesc {
    pub index: usize,
    pub url: String,
    pub rendition: RenditionKind,
    pub stream: String,
    pub mime: String,
    pub source_start_us: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_end_us: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u8>,
    pub exact_pts: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ClaimResponse {
    pub protocol: u32,
    pub job_id: String,
    pub lease_token: String,
    pub lease_seconds: u64,
    pub generation: u64,
    pub attempt: u64,
    pub content_id: String,
    pub analyzer_id: String,
    pub analyzer_version: u32,
    pub params_hash: String,
    pub parameters: BTreeMap<String, serde_json::Value>,
    pub inputs: Vec<ClaimedInputDesc>,
    pub output_schemas: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct HeartbeatReq {
    pub lease_token: String,
    #[serde(default = "default_lease_secs")]
    pub lease_seconds: u64,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct CompleteReq {
    pub lease_token: String,
    #[serde(default)]
    pub duration_us: Option<i64>,
    #[serde(default)]
    pub sampled_frames: Option<u64>,
    #[serde(default)]
    pub source_frame_count: Option<u64>,
    #[serde(default)]
    pub coverage: CoverageInfo,
    #[serde(default)]
    pub inputs: Vec<TimelineMapping>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct FailReq {
    pub lease_token: String,
    pub kind: FailKind,
    pub error: String,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct LeaseTokenQ {
    pub lease_token: Option<String>,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ObservationsQ {
    pub analyzer: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ContentObservationsResponse {
    pub content: String,
    pub runs: Vec<RunRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observations: Option<Vec<ObservationEnvelope>>,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ProposalsQ {
    pub content: Option<String>,
    pub status: Option<ProposalStatus>,
}

#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
pub struct RejectProposalReq {
    #[serde(default)]
    pub reason: Option<String>,
}

fn extract_lease_token(headers: &HeaderMap, q: &LeaseTokenQ) -> Result<String, ApiFailure> {
    if let Some(v) = headers
        .get("x-tapelib-lease-token")
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(v.to_owned());
    }
    if let Some(v) = q
        .lease_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(v.to_owned());
    }
    Err(api_err(
        StatusCode::BAD_REQUEST,
        "missing-lease-token",
        "provide x-tapelib-lease-token header or ?lease_token= query parameter",
    ))
}

fn worker_identity(peer: &Peer) -> String {
    format!("{:?}:{}", peer.role, peer.name).to_ascii_lowercase()
}

// ── Route Handlers ───────────────────────────────────────────────────────────────────────────

/// `GET /v1/analysis/analyzers`: registered analyzer manifests, queue counts, and analysis revision.
#[utoipa::path(get, path = "/v1/analysis/analyzers", tag = "library", responses((status = 200, body = AnalyzersOverview), (status = "default", body = ApiError)))]
pub async fn list_analyzers(State(st): State<AppState>) -> ApiResult<AnalyzersOverview> {
    let mode = st.cfg.analysis.mode;
    let analysis = st.analysis.clone();
    // Sync pending queue against current catalog before reporting.
    let analysis_for_sync = analysis.clone();
    with_archive(&st, move |a| {
        analysis_for_sync.sync_pending_jobs(a);
        Ok(())
    })
    .await?;

    let overview = tokio::task::spawn_blocking(move || -> Result<AnalyzersOverview, ApiFailure> {
        let store = analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        let revision = store.revision().map_err(map_analysis_err)?;
        let counts = store.queue_counts().map_err(map_analysis_err)?;
        let recent_jobs = store.list_jobs(50).map_err(map_analysis_err)?;
        let analyzers = analysis
            .registry
            .iter()
            .map(|m| {
                let q = counts
                    .iter()
                    .find(|c| c.analyzer_id == m.id)
                    .cloned()
                    .unwrap_or_else(|| AnalyzerQueueCounts {
                        analyzer_id: m.id.clone(),
                        ..AnalyzerQueueCounts::default()
                    });
                AnalyzerInfo {
                    manifest: m.clone(),
                    queue: q,
                }
            })
            .collect();
        Ok(AnalyzersOverview {
            mode,
            revision,
            analyzers,
            recent_jobs,
        })
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(overview))
}

/// `POST /v1/analyses`: asynchronously enqueues (or forces a new generation of) any registered analyzer.
#[utoipa::path(post, path = "/v1/analyses", tag = "library", request_body = EnqueueAnalysisReq, responses((status = 202, body = JobStatusRow), (status = "default", body = ApiError)))]
pub async fn enqueue_analysis(
    State(st): State<AppState>,
    Json(req): Json<EnqueueAnalysisReq>,
) -> Result<Response, ApiFailure> {
    let cid = content_id(&req.content)?;
    let manifest = st.analysis.manifest(&req.analyzer).ok_or_else(|| {
        api_err(
            StatusCode::NOT_FOUND,
            "unknown-analyzer",
            format!("no registered analyzer {:?}", req.analyzer),
        )
    })?;
    if !manifest.enabled {
        return Err(api_err(
            StatusCode::BAD_REQUEST,
            "analyzer-disabled",
            format!(
                "analyzer {:?} is disabled; enable it under [analysis] enabled_analyzers in server.toml",
                req.analyzer
            ),
        ));
    }
    let key = st.analysis.key_for(cid, &req.analyzer).ok_or_else(|| {
        api_err(
            StatusCode::NOT_FOUND,
            "unknown-analyzer",
            format!("no registered analyzer {:?}", req.analyzer),
        )
    })?;
    // Verify original exists.
    with_archive(&st, move |a| {
        a.content_path(cid)?.ok_or_else(|| {
            api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("content {cid} is not stored here"),
            )
        })?;
        Ok(())
    })
    .await?;

    let analysis = st.analysis.clone();
    let job = tokio::task::spawn_blocking(move || -> Result<JobStatusRow, ApiFailure> {
        let mut store = analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        store
            .enqueue(&key, req.priority.max(10), req.force)
            .map_err(map_analysis_err)?;
        store
            .get_job(&key.storage_key())
            .map_err(map_analysis_err)?
            .ok_or_else(|| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "missing-job",
                    "enqueued job missing",
                )
            })
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok((StatusCode::ACCEPTED, Json(job)).into_response())
}

/// `POST /v1/jobs/analyze/claim`: atomically claims compatible work for a worker or least-privilege analyzer.
#[utoipa::path(post, path = "/v1/jobs/analyze/claim", tag = "derived", request_body = ClaimReq, responses((status = 200, body = ClaimResponse), (status = 204, description = "No compatible work available"), (status = "default", body = ApiError)))]
pub async fn claim_job(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    Json(req): Json<ClaimReq>,
) -> Result<Response, ApiFailure> {
    if !st.cfg.analysis.mode.allows_worker() {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let allowed = st
        .analysis
        .authorized_analyzers(&peer, &req.analyzers, &st.cfg);
    if allowed.is_empty() {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }

    // Ensure pending jobs are populated for sealed clips before claiming.
    let analysis_for_sync = st.analysis.clone();
    with_archive(&st, move |a| {
        analysis_for_sync.sync_pending_jobs(a);
        Ok(())
    })
    .await?;

    let wid = worker_identity(&peer);
    let lease_secs = req.lease_seconds.clamp(30, 1800);
    let analysis = st.analysis.clone();
    let claimed = tokio::task::spawn_blocking(
        move || -> Result<Option<tapelib_store::analysis::ClaimedJob>, ApiFailure> {
            let mut store = analysis.store.lock().map_err(|_| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "lock",
                    "analysis store poisoned",
                )
            })?;
            store
                .claim(&wid, &allowed, lease_secs)
                .map_err(map_analysis_err)
        },
    )
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;

    let Some(job) = claimed else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let manifest = st.analysis.manifest(&job.key.analyzer_id).ok_or_else(|| {
        api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "missing-manifest",
            "analyzer missing",
        )
    })?;

    let encoded_key = url_encode(&job.storage_key);
    let inputs = vec![ClaimedInputDesc {
        index: 0,
        url: format!("/v1/jobs/analyze/{encoded_key}/input/0"),
        rendition: manifest.input.rendition,
        stream: format!("{:?}", manifest.input.stream).to_ascii_lowercase(),
        mime: match manifest.input.rendition {
            RenditionKind::AudioOnly => "audio/wav".into(),
            _ => "application/octet-stream".into(),
        },
        source_start_us: 0,
        source_end_us: None,
        sample_rate: manifest.input.sample_rate,
        channels: manifest.input.channels,
        exact_pts: manifest.input.require_exact_pts
            || matches!(
                manifest.input.rendition,
                RenditionKind::Original | RenditionKind::AudioOnly
            ),
    }];

    Ok(Json(ClaimResponse {
        protocol: 1,
        job_id: job.storage_key,
        lease_token: job.lease_token,
        lease_seconds: lease_secs,
        generation: job.generation,
        attempt: job.attempt,
        content_id: job.key.content_id.to_string(),
        analyzer_id: job.key.analyzer_id,
        analyzer_version: job.key.analyzer_version,
        params_hash: job.key.params_hash,
        parameters: manifest.parameters.clone(),
        inputs,
        output_schemas: manifest.output_schema_ids(),
    })
    .into_response())
}

/// `POST /v1/jobs/analyze/{id}/heartbeat`: renews an active job lease (`409` on stale lease).
#[utoipa::path(post, path = "/v1/jobs/analyze/{id}/heartbeat", tag = "derived", params(("id" = String, Path, description = "Job key")), request_body = HeartbeatReq, responses((status = 200, body = serde_json::Value), (status = 409, body = ApiError), (status = "default", body = ApiError)))]
pub async fn heartbeat_job(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(job_id): UrlPath<String>,
    Json(req): Json<HeartbeatReq>,
) -> ApiResult<serde_json::Value> {
    let wid = worker_identity(&peer);
    let analysis = st.analysis.clone();
    let exp = tokio::task::spawn_blocking(move || -> Result<i64, ApiFailure> {
        let mut store = analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        store
            .heartbeat(&job_id, &wid, &req.lease_token, req.lease_seconds)
            .map_err(map_analysis_err)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(serde_json::json!({ "lease_expires_at": exp })))
}

/// `GET /v1/jobs/analyze/{id}/input/{idx}`: streams the authorized input rendition for an active lease.
///
/// Enforces rendition boundaries strictly: if an analyzer is configured for `audio-only`,
/// extraction failure returns `422` and NEVER falls back to streaming the original video!
#[utoipa::path(get, path = "/v1/jobs/analyze/{id}/input/{idx}", tag = "derived", params(("id" = String, Path, description = "Job key"), ("idx" = usize, Path, description = "Input index"), LeaseTokenQ), responses((status = 200, content_type = "application/octet-stream", body = Vec<u8>), (status = 409, body = ApiError), (status = "default", body = ApiError)))]
pub async fn get_job_input(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath((job_id, idx)): UrlPath<(String, usize)>,
    Query(q): Query<LeaseTokenQ>,
    headers: HeaderMap,
) -> Result<Response, ApiFailure> {
    let token = extract_lease_token(&headers, &q)?;
    let wid = worker_identity(&peer);
    let analysis = st.analysis.clone();
    let job_key = job_id.clone();
    let (lease, prep_dir) = tokio::task::spawn_blocking(move || -> Result<_, ApiFailure> {
        let store = analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        let lease = store
            .verify_lease(&job_key, &wid, &token)
            .map_err(map_analysis_err)?;
        let dir = store.staging_input_dir(&lease.storage_key, lease.attempt);
        Ok((lease, dir))
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;

    let manifest = st
        .analysis
        .manifest(&lease.key.analyzer_id)
        .ok_or_else(|| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "missing-manifest",
                "analyzer missing",
            )
        })?;

    // Check worker ACL rendition authorization.
    if let Some(acl) = st.cfg.analysis.workers.get(&peer.name)
        && !acl.allowed_renditions.is_empty()
        && !acl.allowed_renditions.contains(&manifest.input.rendition)
    {
        return Err(api_err(
            StatusCode::FORBIDDEN,
            "forbidden-rendition",
            "worker is not authorized for this input rendition",
        ));
    }

    let cid = lease.key.content_id;
    let orig_path = with_archive(&st, move |a| {
        a.content_path(cid)?
            .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "not-found", "original missing"))
    })
    .await?;

    match manifest.input.rendition {
        RenditionKind::Original => {
            if idx != 0 {
                return Err(api_err(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    "input index out of range",
                ));
            }
            stream_file(orig_path, &headers).await
        }
        RenditionKind::ProxyPreferred => {
            if idx != 0 {
                return Err(api_err(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    "input index out of range",
                ));
            }
            // Prefer verified proxy if present and compatible with exact_pts constraint.
            let require_exact_pts = manifest.input.require_exact_pts;
            let proxy_path = with_archive(&st, move |a| {
                if let Ok(derivs) = a.catalog().derivatives() {
                    for ((c, _), d) in derivs {
                        if c == cid && d.kind == "proxy" {
                            let conformed = d
                                .made
                                .get("conformed_vfr")
                                .and_then(serde_json::Value::as_bool)
                                .unwrap_or(false);
                            if require_exact_pts && conformed {
                                continue;
                            }
                            let p = a.config().root.join(&d.path);
                            if p.is_file() {
                                return Ok(Some(p));
                            }
                        }
                    }
                }
                Ok(None)
            })
            .await?;
            stream_file(proxy_path.unwrap_or(orig_path), &headers).await
        }
        RenditionKind::AudioOnly => {
            // Prepare isolated WAV via `tape prepare-input` (GStreamer, no FFmpeg!) once per attempt.
            let prepared_file = prep_dir.join(format!("input-{idx}.wav"));
            if !prepared_file.is_file() {
                let _permit = st
                    .analysis
                    .input_permits
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| {
                        api_err(StatusCode::SERVICE_UNAVAILABLE, "busy", "input prep busy")
                    })?;
                if !prepared_file.is_file() {
                    run_prepare_input(&orig_path, &manifest.input, &prep_dir)
                        .await
                        .map_err(|e| {
                            // CRITICAL: NEVER silently fall back to original video!
                            api_err(
                                StatusCode::UNPROCESSABLE_ENTITY,
                                "input-preparation-failed",
                                e,
                            )
                        })?;
                }
            }
            if !prepared_file.is_file() {
                return Err(api_err(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    "prepared input index missing",
                ));
            }
            stream_file(prepared_file, &headers).await
        }
        RenditionKind::SampledFrames => {
            if idx != 0 {
                return Err(api_err(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    "prepared input index missing",
                ));
            }
            let prepared_file = prep_dir.join("input-0.frames.jsonl");
            if !prepared_file.is_file() {
                let _permit = st
                    .analysis
                    .input_permits
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| {
                        api_err(StatusCode::SERVICE_UNAVAILABLE, "busy", "input prep busy")
                    })?;
                if !prepared_file.is_file() {
                    run_prepare_input(&orig_path, &manifest.input, &prep_dir)
                        .await
                        .map_err(|e| {
                            api_err(
                                StatusCode::UNPROCESSABLE_ENTITY,
                                "input-preparation-failed",
                                e,
                            )
                        })?;
                }
            }
            if !prepared_file.is_file() {
                return Err(api_err(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    "prepared sampled-frames input missing",
                ));
            }
            stream_file(prepared_file, &headers).await
        }
    }
}

/// `PUT /v1/jobs/analyze/{id}/result`: streams `observations.jsonl` into per-attempt staging dir.
#[utoipa::path(put, path = "/v1/jobs/analyze/{id}/result", tag = "derived", params(("id" = String, Path, description = "Job key"), LeaseTokenQ), request_body(content = Vec<u8>, content_type = "application/octet-stream"), responses((status = 200, body = serde_json::Value), (status = 409, body = ApiError), (status = "default", body = ApiError)))]
pub async fn put_job_result(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(job_id): UrlPath<String>,
    Query(q): Query<LeaseTokenQ>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<serde_json::Value> {
    let token = extract_lease_token(&headers, &q)?;
    let wid = worker_identity(&peer);
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let reader = SyncIoBridge::new(StreamReader::new(stream));
    let analysis = st.analysis.clone();
    let n = tokio::task::spawn_blocking(move || -> Result<u64, ApiFailure> {
        let store = analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        store
            .stage_result(&job_id, &wid, &token, reader)
            .map_err(map_analysis_err)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(serde_json::json!({ "len": n })))
}

/// `POST /v1/jobs/analyze/{id}/complete`: validates staged JSONL, runs stage-2 interpreters,
/// evaluates auto-apply policies, publishes immutable run + `active.json`, and emits SSE.
#[utoipa::path(post, path = "/v1/jobs/analyze/{id}/complete", tag = "derived", params(("id" = String, Path, description = "Job key")), request_body = CompleteReq, responses((status = 200, body = serde_json::Value), (status = 409, body = ApiError), (status = "default", body = ApiError)))]
pub async fn complete_job(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(job_id): UrlPath<String>,
    Json(req): Json<CompleteReq>,
) -> ApiResult<serde_json::Value> {
    let wid = worker_identity(&peer);
    let published = finalize_attempt(
        &st,
        &job_id,
        &wid,
        &req.lease_token,
        CompletionMeta {
            duration_us: req.duration_us,
            sampled_frames: req.sampled_frames,
            source_frame_count: req.source_frame_count,
            coverage: req.coverage,
            inputs: req.inputs,
        },
    )
    .await?;
    Ok(Json(serde_json::to_value(published).unwrap_or_default()))
}

/// `POST /v1/jobs/analyze/{id}/fail`: reports classified failure while preserving previous active runs.
#[utoipa::path(post, path = "/v1/jobs/analyze/{id}/fail", tag = "derived", params(("id" = String, Path, description = "Job key")), request_body = FailReq, responses((status = 200, body = serde_json::Value), (status = 409, body = ApiError), (status = "default", body = ApiError)))]
pub async fn fail_job(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(job_id): UrlPath<String>,
    Json(req): Json<FailReq>,
) -> ApiResult<serde_json::Value> {
    let wid = worker_identity(&peer);
    let analysis = st.analysis.clone();
    let err_msg = req.error.clone();
    tokio::task::spawn_blocking(move || -> Result<(), ApiFailure> {
        let mut store = analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        store
            .fail(&job_id, &wid, &req.lease_token, req.kind, &err_msg)
            .map_err(map_analysis_err)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// One zero-shot visual concept tag summary for a clip.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct VisualTagSummary {
    pub label: String,
    pub score: f32,
}

/// Response for `GET /v1/contents/{cid}/transcript`.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ContentTranscriptResponse {
    pub content_id: ContentId,
    pub segments: Vec<TranscriptSegment>,
    #[serde(default)]
    pub visual_tags: Vec<VisualTagSummary>,
}

/// `GET /v1/contents/{cid}/transcript`: returns indexed Whisper speech segments and visual tags.
#[utoipa::path(get, path = "/v1/contents/{cid}/transcript", tag = "contents", params(("cid" = String, Path, description = "Content ID")), responses((status = 200, body = ContentTranscriptResponse), (status = "default", body = ApiError)))]
pub async fn content_transcript(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
) -> ApiResult<ContentTranscriptResponse> {
    let cid = content_id(&cid)?;
    let analysis = st.analysis.clone();
    let resp =
        tokio::task::spawn_blocking(move || -> Result<ContentTranscriptResponse, ApiFailure> {
            let store = analysis.store.lock().map_err(|_| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "lock",
                    "analysis store poisoned",
                )
            })?;
            let segments = store.transcript_for(cid).map_err(map_analysis_err)?;
            let visual_tags = store
                .visual_tags_for(cid)
                .map_err(map_analysis_err)?
                .into_iter()
                .map(|(label, score)| VisualTagSummary { label, score })
                .collect();
            Ok(ContentTranscriptResponse {
                content_id: cid,
                segments,
                visual_tags,
            })
        })
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(resp))
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SimilarQuery {
    /// Optional timestamp in seconds inside the source clip to match against.
    #[serde(default)]
    pub at_s: Option<f64>,
    /// Maximum number of similar clips to return (default 12, max 50).
    #[serde(default)]
    pub limit: Option<usize>,
}

/// `GET /v1/contents/{cid}/similar`: finds visually similar clips using indexed CLIP/SigLIP embeddings.
#[utoipa::path(get, path = "/v1/contents/{cid}/similar", tag = "contents", params(("cid" = String, Path, description = "Content ID"), SimilarQuery), responses((status = 200, body = Vec<VisualMomentMatch>), (status = "default", body = ApiError)))]
pub async fn content_similar(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
    Query(q): Query<SimilarQuery>,
) -> ApiResult<Vec<VisualMomentMatch>> {
    let cid = content_id(&cid)?;
    let limit = q.limit.unwrap_or(12).clamp(1, 50);
    let analysis = st.analysis.clone();
    let matches =
        tokio::task::spawn_blocking(move || -> Result<Vec<VisualMomentMatch>, ApiFailure> {
            let store = analysis.store.lock().map_err(|_| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "lock",
                    "analysis store poisoned",
                )
            })?;
            store
                .similar_to_content(cid, q.at_s, limit)
                .map_err(map_analysis_err)
        })
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(matches))
}

/// Request body for `POST /v1/clips/search/visual`.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct VisualSearchRequest {
    /// Optional L2-normalized (or raw) CLIP/SigLIP text or image query vector.
    #[serde(default)]
    pub vector: Option<Vec<f32>>,
    /// Optional natural-language visual query matched against indexed captions/tags.
    #[serde(default)]
    pub text: Option<String>,
    /// Optional embedding model filter (e.g. `siglip-base-patch16-384`).
    #[serde(default)]
    pub model: Option<String>,
    /// Minimum cosine similarity score (default 0.15).
    #[serde(default)]
    pub min_score: Option<f32>,
    /// Maximum number of clips to return (default 24, max 100).
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Calls the optional configured live CLIP/SigLIP text-to-vector encoder endpoint (e.g. on `g0`),
/// returning `(model_id, normalized_vector)` within 3 seconds, or `None` if unconfigured/offline.
pub async fn encode_visual_query_text(cfg: &Config, text: &str) -> Option<(String, Vec<f32>)> {
    #[derive(Deserialize)]
    struct EncResp {
        model: String,
        vector: Vec<f32>,
    }
    let url = cfg.analysis.visual_text_encoder_url.as_deref()?.trim();
    if url.is_empty() || text.trim().is_empty() {
        return None;
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .ok()?;
    let mut req = client.post(url).json(&serde_json::json!({ "text": text }));
    if let Some(tok) = cfg.analysis.visual_text_encoder_token.as_deref()
        && !tok.trim().is_empty()
    {
        req = req.bearer_auth(tok.trim());
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let parsed: EncResp = resp.json().await.ok()?;
    (!parsed.vector.is_empty()).then_some((parsed.model, parsed.vector))
}

/// Heuristic audio-track check used by smart auto-scheduling to skip silent FPV `.ts` clips
/// when queuing `speech.whisper` jobs.
fn clip_likely_has_audio(path: &str, probe: Option<&serde_json::Value>) -> bool {
    let ext = Path::new(path).extension().and_then(|e| e.to_str());
    if ext.is_some_and(|e| {
        e.eq_ignore_ascii_case("wav")
            || e.eq_ignore_ascii_case("mp3")
            || e.eq_ignore_ascii_case("m4a")
            || e.eq_ignore_ascii_case("flac")
            || e.eq_ignore_ascii_case("opus")
    }) {
        return true;
    }
    let is_ts = ext.is_some_and(|e| e.eq_ignore_ascii_case("ts"));
    if let Some(fields) = probe.and_then(|p| p.get("fields")) {
        if let Some(has_audio) = fields.get("has_audio").and_then(serde_json::Value::as_bool) {
            return has_audio;
        }
        if fields
            .get("audio_codec")
            .and_then(serde_json::Value::as_str)
            .is_some()
            || fields
                .get("audio_channels")
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|c| c > 0)
            || fields
                .get("audio_rate")
                .and_then(serde_json::Value::as_u64)
                .is_some_and(|r| r > 0)
        {
            return true;
        }
        if is_ts {
            return false;
        }
    }
    !is_ts
}

/// `POST /v1/clips/search/visual`: semantic visual search over indexed CLIP/SigLIP keyframe
/// embeddings (by vector, live text encoder, or indexed captions/tags).
#[utoipa::path(post, path = "/v1/clips/search/visual", tag = "library", request_body = VisualSearchRequest, responses((status = 200, body = Vec<VisualMomentMatch>), (status = "default", body = ApiError)))]
pub async fn clips_search_visual(
    State(st): State<AppState>,
    Json(req): Json<VisualSearchRequest>,
) -> ApiResult<Vec<VisualMomentMatch>> {
    let limit = req.limit.unwrap_or(24).clamp(1, 100);
    let min_score = req.min_score.unwrap_or(0.15);
    let live_encoded = if req.vector.as_ref().is_none_or(Vec::is_empty)
        && let Some(text) = req.text.as_deref()
    {
        encode_visual_query_text(&st.cfg, text).await
    } else {
        None
    };
    let analysis = st.analysis.clone();
    let matches =
        tokio::task::spawn_blocking(move || -> Result<Vec<VisualMomentMatch>, ApiFailure> {
            let store = analysis.store.lock().map_err(|_| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "lock",
                    "analysis store poisoned",
                )
            })?;
            if let Some(vec) = req.vector.as_deref()
                && !vec.is_empty()
            {
                return store
                    .search_visual_by_vector(vec, req.model.as_deref(), None, min_score, limit)
                    .map_err(map_analysis_err);
            }
            if let Some((enc_model, enc_vec)) = live_encoded {
                let filter_model = req.model.as_deref().or(Some(enc_model.as_str()));
                let vec_hits = store
                    .search_visual_by_vector(&enc_vec, filter_model, None, min_score, limit)
                    .map_err(map_analysis_err)?;
                if !vec_hits.is_empty() {
                    return Ok(vec_hits);
                }
            }
            if let Some(text) = req.text.as_deref()
                && !text.trim().is_empty()
            {
                let mut list: Vec<VisualMomentMatch> = store
                    .search_visual_by_text(&[text.to_owned()])
                    .map_err(map_analysis_err)?
                    .into_values()
                    .collect();
                list.sort_by(|a, b| {
                    b.score
                        .total_cmp(&a.score)
                        .then_with(|| a.content_id.cmp(&b.content_id))
                });
                list.truncate(limit);
                return Ok(list);
            }
            Ok(Vec::new())
        })
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(matches))
}

/// `GET /v1/contents/{cid}/observations`: lists active analyzer runs + optional observation stream.
#[utoipa::path(get, path = "/v1/contents/{cid}/observations", tag = "contents", params(("cid" = String, Path, description = "Content ID"), ObservationsQ), responses((status = 200, body = ContentObservationsResponse), (status = "default", body = ApiError)))]
pub async fn content_observations(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
    Query(q): Query<ObservationsQ>,
) -> ApiResult<ContentObservationsResponse> {
    let c = content_id(&cid)?;
    let analysis = st.analysis.clone();
    let resp =
        tokio::task::spawn_blocking(move || -> Result<ContentObservationsResponse, ApiFailure> {
            let store = analysis.store.lock().map_err(|_| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "lock",
                    "analysis store poisoned",
                )
            })?;
            let runs = store.active_runs_for_content(c).map_err(map_analysis_err)?;
            let observations = if let Some(aid) = &q.analyzer {
                if let Some(run) = runs.iter().find(|r| &r.analyzer_id == aid) {
                    let (_, mut obs) =
                        store.load_run_observations(run).map_err(map_analysis_err)?;
                    if let Some(lim) = q.limit {
                        obs.truncate(lim.min(10_000));
                    }
                    Some(obs)
                } else {
                    Some(Vec::new())
                }
            } else {
                None
            };
            Ok(ContentObservationsResponse {
                content: c.to_string(),
                runs,
                observations,
            })
        })
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(resp))
}

/// `GET /v1/contents/{cid}/fields`: resolved field candidates (time, GPS, project, note, tags)
/// with provenance source, confidence, and explicit multi-source conflicts.
#[utoipa::path(get, path = "/v1/contents/{cid}/fields", tag = "contents", params(("cid" = String, Path, description = "Content ID")), responses((status = 200, body = ClipFields), (status = 404, body = ApiError), (status = "default", body = ApiError)))]
pub async fn content_fields(
    State(st): State<AppState>,
    UrlPath(cid): UrlPath<String>,
) -> ApiResult<ClipFields> {
    let c = content_id(&cid)?;
    let memo = st.library.clone();
    let fields = crate::with_reader(&st, move |cat| {
        let org = memo.organized(cat)?;
        let Some(clip) = org.clip_of(c) else {
            return Err(api_err(
                StatusCode::NOT_FOUND,
                "not-found",
                "clip not found",
            ));
        };
        let fact = org.primary_fact_of(clip);
        Ok(tapelib_store::library::resolve_clip_fields_indexed(
            cat,
            clip,
            fact,
            &org.periods,
            &tapelib_organize::Settings::default(),
        )?)
    })
    .await?;
    Ok(Json(fields))
}

/// `GET /v1/proposals`: lists stage-2 interpreter proposals reconciled against journaled decisions.
#[utoipa::path(get, path = "/v1/proposals", tag = "library", params(ProposalsQ), responses((status = 200, body = Vec<Proposal>), (status = "default", body = ApiError)))]
pub async fn list_proposals(
    State(st): State<AppState>,
    Query(q): Query<ProposalsQ>,
) -> ApiResult<Vec<Proposal>> {
    let cid_filter = match q.content.as_deref() {
        Some(s) if !s.trim().is_empty() => Some(content_id(s)?),
        _ => None,
    };
    let decisions = crate::with_reader(&st, |cat| {
        Ok(cat
            .annotation_decisions()
            .map_err(tapelib_store::Error::from)?)
    })
    .await?;
    let analysis = st.analysis.clone();
    let list = tokio::task::spawn_blocking(move || -> Result<Vec<Proposal>, ApiFailure> {
        let mut store = analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        let _ = store.reconcile_decisions(&decisions);
        store
            .list_proposals(cid_filter, q.status)
            .map_err(map_analysis_err)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
    Ok(Json(list))
}

/// `POST /v1/proposals/{id}/accept`: admin accepts a proposal, journaling `annotation.accepted`.
#[utoipa::path(post, path = "/v1/proposals/{id}/accept", tag = "library", params(("id" = String, Path, description = "Proposal ID")), responses((status = 200, body = Proposal), (status = 404, body = ApiError), (status = "default", body = ApiError)))]
pub async fn accept_proposal(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(id): UrlPath<String>,
) -> ApiResult<Proposal> {
    let analysis = st.analysis.clone();
    let pid = id.clone();
    let mut proposal = tokio::task::spawn_blocking(move || -> Result<Proposal, ApiFailure> {
        let store = analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        store
            .get_proposal(&pid)
            .map_err(map_analysis_err)?
            .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "not-found", "proposal not found"))
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;

    let actor = DecisionActor::User {
        actor: peer.name.clone(),
    };
    let accepted = proposal.to_accepted(actor, proposal.decision_seq);
    let (seq, decisions) = with_archive(&st, move |a| {
        let seq = a.add_annotation_accepted(&accepted)?;
        let decs = a
            .catalog()
            .annotation_decisions()
            .map_err(tapelib_store::Error::from)?;
        Ok((seq, decs))
    })
    .await?;

    let analysis2 = st.analysis.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(mut store) = analysis2.store.lock() {
            let _ = store.reconcile_decisions(&decisions);
        }
    })
    .await;

    proposal.status = ProposalStatus::Accepted;
    proposal.decision_seq = Some(seq);
    Ok(Json(proposal))
}

/// `POST /v1/proposals/{id}/reject`: admin rejects a proposal, journaling `annotation.rejected`.
#[utoipa::path(post, path = "/v1/proposals/{id}/reject", tag = "library", params(("id" = String, Path, description = "Proposal ID")), request_body = RejectProposalReq, responses((status = 200, body = Proposal), (status = 404, body = ApiError), (status = "default", body = ApiError)))]
pub async fn reject_proposal(
    State(st): State<AppState>,
    Extension(peer): Extension<Peer>,
    UrlPath(id): UrlPath<String>,
    Json(req): Json<RejectProposalReq>,
) -> ApiResult<Proposal> {
    let analysis = st.analysis.clone();
    let pid = id.clone();
    let mut proposal = tokio::task::spawn_blocking(move || -> Result<Proposal, ApiFailure> {
        let store = analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        store
            .get_proposal(&pid)
            .map_err(map_analysis_err)?
            .ok_or_else(|| api_err(StatusCode::NOT_FOUND, "not-found", "proposal not found"))
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;

    let actor = DecisionActor::User {
        actor: peer.name.clone(),
    };
    let rejected = proposal.to_rejected(actor, req.reason, proposal.decision_seq);
    let (seq, decisions) = with_archive(&st, move |a| {
        let seq = a.add_annotation_rejected(&rejected)?;
        let decs = a
            .catalog()
            .annotation_decisions()
            .map_err(tapelib_store::Error::from)?;
        Ok((seq, decs))
    })
    .await?;

    let analysis2 = st.analysis.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(mut store) = analysis2.store.lock() {
            let _ = store.reconcile_decisions(&decisions);
        }
    })
    .await;

    proposal.status = ProposalStatus::Rejected;
    proposal.decision_seq = Some(seq);
    Ok(Json(proposal))
}

// ── Shared Publication, Stage-2 Interpretation, and Host Execution ───────────────────────────

/// Shared publication path used by BOTH remote workers (`POST /v1/jobs/analyze/{id}/complete`)
/// AND local host execution (`run_host_clip_quality`), guaranteeing identical validation,
/// lease fencing, `active.json` durability, interpretation, policy evaluation, and SSE!
pub async fn finalize_attempt(
    st: &AppState,
    storage_key: &str,
    worker_id: &str,
    lease_token: &str,
    meta: CompletionMeta,
) -> Result<PublishedRun, ApiFailure> {
    // 1. Read staged observations & check lease before acquiring archive lock.
    let analysis = st.analysis.clone();
    let sk = storage_key.to_owned();
    let wid = worker_id.to_owned();
    let tok = lease_token.to_owned();
    let (lease, manifest_spec, staged_path) =
        tokio::task::spawn_blocking(move || -> Result<_, ApiFailure> {
            let store = analysis.store.lock().map_err(|_| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "lock",
                    "analysis store poisoned",
                )
            })?;
            let lease = store
                .verify_lease(&sk, &wid, &tok)
                .map_err(map_analysis_err)?;
            let spec = analysis
                .manifest(&lease.key.analyzer_id)
                .cloned()
                .ok_or_else(|| {
                    api_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "missing-manifest",
                        "analyzer missing",
                    )
                })?;
            let staged = store.staging_result_path(&lease.storage_key, lease.attempt);
            Ok((lease, spec, staged))
        })
        .await
        .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;

    // 2. Fetch read-only subject facts + probed duration from catalog.
    let cid = lease.key.content_id;
    let (subject, max_duration_us, existing_decisions) = with_archive(st, move |a| {
        let probes = a.catalog().probes().map_err(tapelib_store::Error::from)?;
        let dur_s = probes
            .get(&cid)
            .and_then(|(_, v)| v["fields"]["duration_s"].as_f64());
        let has_gps = probes
            .get(&cid)
            .is_some_and(|(_, v)| v["fields"]["gps_lat"].is_number());
        let tags = a
            .catalog()
            .tags_for(cid)
            .map_err(tapelib_store::Error::from)?;
        let decisions = a
            .catalog()
            .annotation_decisions()
            .map_err(tapelib_store::Error::from)?;
        #[allow(clippy::cast_possible_truncation)]
        let max_dur_us = dur_s.map(|d| (d.max(0.0) * 1_000_000.0).round() as i64);
        Ok((
            SubjectFacts {
                content: cid,
                duration_s: dur_s,
                device: None,
                has_gps,
                has_project: false,
                tags,
            },
            max_dur_us,
            decisions,
        ))
    })
    .await?;

    // 3. Parse staged JSONL to compute projection summary & run stage-2 interpreters.
    let staged_text = tokio::fs::read_to_string(&staged_path)
        .await
        .map_err(|e| api_err(StatusCode::BAD_REQUEST, "missing-result", e))?;
    let mut records = Vec::new();
    let mut envelopes = Vec::new();
    for (idx, line) in staged_text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(env) = serde_json::from_str::<ObservationEnvelope>(trimmed) {
            records.push(ObservationRecord {
                ordinal: idx as u64,
                envelope: env.clone(),
            });
            envelopes.push(env);
        }
    }

    let temp_manifest = tapelib_analysis::observation::RunManifest {
        schema: 1,
        run_id: "pending".into(),
        key: lease.key.clone(),
        generation: lease.generation,
        observations_blake3: String::new(),
        observations_bytes: staged_text.len() as u64,
        observation_count: envelopes.len() as u64,
        kind_counts: BTreeMap::new(),
        duration_us: meta.duration_us.or(max_duration_us),
        sampled_frames: meta.sampled_frames,
        source_frame_count: meta.source_frame_count,
        coverage: meta.coverage.clone(),
        inputs: meta.inputs.clone(),
        worker_id: worker_id.to_owned(),
        completed_at: jiff::Timestamp::now().to_string(),
    };

    let summary_json = if lease.key.analyzer_id == QUALITY_ANALYZER_ID {
        let sum = project_clip_summary(&temp_manifest, &envelopes);
        serde_json::to_value(sum).ok()
    } else {
        None
    };

    // Run pure stage-2 interpreters!
    let obs_set = ObservationSet {
        manifest: temp_manifest,
        records,
    };
    let dec_facts: Vec<tapelib_analysis::interpreter::DecisionFact> = existing_decisions
        .iter()
        .map(|d| tapelib_analysis::interpreter::DecisionFact {
            seq: d.seq,
            proposal_id: d.proposal_id.clone(),
            semantic_key: d.semantic_key.clone(),
            kind: d.kind.clone(),
            accepted: matches!(d.body, AnnotationDecisionBody::Accepted(_)),
        })
        .collect();
    let ctx = InterpretationContext {
        subject: &subject,
        related: &[],
        decisions: &dec_facts,
    };
    let mut proposals = Vec::new();
    for interp in builtin_interpreters() {
        let matches_schema = obs_set.records.iter().any(|r| {
            let sid = format!("{}@{}", r.envelope.kind, r.envelope.schema);
            interp.consumes().iter().any(|c| *c == sid)
        });
        if matches_schema {
            proposals.extend(interp.interpret(&ctx, &obs_set));
        }
    }

    // 4. Validate, publish immutable files, swap `active.json`, and commit to `analysis.db`.
    let analysis2 = st.analysis.clone();
    let sk2 = storage_key.to_owned();
    let wid2 = worker_id.to_owned();
    let tok2 = lease_token.to_owned();
    let props_for_store = proposals.clone();
    let published = tokio::task::spawn_blocking(move || -> Result<PublishedRun, ApiFailure> {
        let mut store = analysis2.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        let pub_run = store
            .complete(
                &sk2,
                &wid2,
                &tok2,
                &manifest_spec,
                meta,
                max_duration_us,
                summary_json,
                &props_for_store,
            )
            .map_err(map_analysis_err)?;
        let _ = store.reconcile_decisions(&existing_decisions);
        Ok(pub_run)
    })
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;

    // 5. Evaluate archive policy under the archive writer lock for any `auto` / `fill-missing` proposals.
    if !proposals.is_empty() {
        let policies = st.cfg.analysis.policies.clone();
        let new_decisions = with_archive(st, move |a| {
            let current = a
                .catalog()
                .annotation_decisions()
                .map_err(tapelib_store::Error::from)?;
            for prop in &proposals {
                // Skip if already decided (accepted or rejected).
                if current
                    .iter()
                    .any(|d| d.proposal_id == prop.id || d.semantic_key == prop.semantic_key)
                {
                    continue;
                }
                let field_set = match prop.kind.as_str() {
                    "location" => subject.has_gps,
                    "project" => subject.has_project,
                    _ => false,
                };
                if let PolicyOutcome::AutoAccept { policy_name } =
                    evaluate_policy(&policies, prop, field_set)
                {
                    let accepted = prop.to_accepted(
                        DecisionActor::Policy {
                            name: policy_name,
                            version: 1,
                        },
                        None,
                    );
                    let _ = a.add_annotation_accepted(&accepted);
                }
            }
            Ok(a.catalog()
                .annotation_decisions()
                .map_err(tapelib_store::Error::from)?)
        })
        .await?;
        let analysis3 = st.analysis.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut store) = analysis3.store.lock() {
                let _ = store.reconcile_decisions(&new_decisions);
            }
        })
        .await;
    }

    // 6. Emit typed `event: analysis.updated` SSE notification (only metadata, never payloads!).
    let _ = st.events.send(LiveEvent::AnalysisUpdated {
        content: published.manifest.key.content_id,
        analyzer: published.manifest.key.analyzer_id.clone(),
        run_id: published.run_id.clone(),
        revision: published.revision.revision,
    });

    Ok(published)
}

/// Runs `clip-quality` v2 on the host through the EXACT SAME leased queue + `active.json`
/// publication path as remote workers, returning the projected [`ClipAnalysis`].
pub async fn run_host_clip_quality(
    st: &AppState,
    cid: ContentId,
    orig_path: &Path,
    force: bool,
) -> Result<ClipAnalysis, ApiFailure> {
    let key = st
        .analysis
        .key_for(cid, QUALITY_ANALYZER_ID)
        .ok_or_else(|| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "missing-analyzer",
                "clip-quality unregistered",
            )
        })?;

    // 1. Enqueue (coalescing forced generation) and attempt to claim atomically.
    let analysis = st.analysis.clone();
    let key_clone = key.clone();
    let claimed = tokio::task::spawn_blocking(
        move || -> Result<Option<tapelib_store::analysis::ClaimedJob>, ApiFailure> {
            let mut store = analysis.store.lock().map_err(|_| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "lock",
                    "analysis store poisoned",
                )
            })?;
            store
                .enqueue(&key_clone, 50, force)
                .map_err(map_analysis_err)?;
            store
                .claim_specific(&key_clone, HOST_WORKER_ID, 300)
                .map_err(map_analysis_err)
        },
    )
    .await
    .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;

    let Some(lease) = claimed else {
        // Another worker or host request already holds the lease (or completed it):
        // return current result if present, else inform caller.
        let analysis2 = st.analysis.clone();
        let existing = with_archive(st, move |a| {
            let store = analysis2.store.lock().map_err(|_| {
                api_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "lock",
                    "analysis store poisoned",
                )
            })?;
            let repo = QualityRepository::new(&store, a.catalog());
            repo.get_analysis(cid).map_err(map_analysis_err)
        })
        .await?;
        if let Some(doc) = existing {
            return Ok(doc);
        }
        return Err(api_err(
            StatusCode::CONFLICT,
            "analysis-in-progress",
            "analysis is already leased by another worker",
        ));
    };

    // 2. Run isolated `tape analyze <orig> --format jsonl --out <attempt_jsonl>` under permit pool.
    let _permit = st
        .media
        .transcode_permits()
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

    let staged_path = {
        let store = st.analysis.store.lock().map_err(|_| {
            api_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "lock",
                "analysis store poisoned",
            )
        })?;
        store.staging_result_path(&lease.storage_key, lease.attempt)
    };
    if let Some(parent) = staged_path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }

    let run_res = run_tape_analyze_jsonl(orig_path, &staged_path).await;
    match run_res {
        Ok(meta) => {
            let published = finalize_attempt(
                st,
                &lease.storage_key,
                HOST_WORKER_ID,
                &lease.lease_token,
                meta,
            )
            .await?;
            // Reconstruct public ClipAnalysis from the newly published active run.
            let analysis3 = st.analysis.clone();
            let doc = tokio::task::spawn_blocking(move || -> Result<ClipAnalysis, ApiFailure> {
                let store = analysis3.store.lock().map_err(|_| {
                    api_err(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "lock",
                        "analysis store poisoned",
                    )
                })?;
                let run = store
                    .active_run_for(cid, QUALITY_ANALYZER_ID)
                    .map_err(map_analysis_err)?
                    .ok_or_else(|| {
                        api_err(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "missing-run",
                            format!("published run {} not found", published.run_id),
                        )
                    })?;
                let (manifest, obs) = store
                    .load_run_observations(&run)
                    .map_err(map_analysis_err)?;
                Ok(project_clip_analysis(&manifest, &obs))
            })
            .await
            .map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "internal", e))??;
            Ok(doc)
        }
        Err(err_msg) => {
            let analysis_fail = st.analysis.clone();
            let sk = lease.storage_key.clone();
            let tok = lease.lease_token.clone();
            let em = err_msg.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(mut store) = analysis_fail.store.lock() {
                    let _ = store.fail(&sk, HOST_WORKER_ID, &tok, FailKind::Retryable, &em);
                }
            })
            .await;
            Err(api_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "analysis-failed",
                err_msg,
            ))
        }
    }
}

async fn run_tape_analyze_jsonl(src: &Path, out_jsonl: &Path) -> Result<CompletionMeta, String> {
    if let Some(parent) = out_jsonl.parent() {
        crate::media::chown_for_media(parent);
    }
    let bin = tapelib_binary();
    let mut cmd = crate::media::media_command_for(&bin, src);
    cmd.arg("analyze")
        .arg(src)
        .arg("--format")
        .arg("jsonl")
        .arg("--out")
        .arg(out_jsonl)
        .env("ORC_CODE", "backup")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(180), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            let v: serde_json::Value = serde_json::from_slice(&out.stdout)
                .map_err(|e| format!("invalid tape analyze meta: {e}"))?;
            let duration_us = v.get("duration_us").and_then(serde_json::Value::as_i64);
            let sampled_frames = v.get("sampled_frames").and_then(serde_json::Value::as_u64);
            let coverage: CoverageInfo = v
                .get("coverage")
                .cloned()
                .and_then(|c| serde_json::from_value(c).ok())
                .unwrap_or_default();
            Ok(CompletionMeta {
                duration_us,
                sampled_frames,
                source_frame_count: None,
                coverage,
                inputs: Vec::new(),
            })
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
    }
}

async fn run_prepare_input(
    src: &Path,
    spec: &tapelib_analysis::manifest::InputSpec,
    out_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    crate::media::chown_for_media(out_dir);
    let bin = tapelib_binary();
    let mut cmd = crate::media::media_command_for(&bin, src);
    cmd.arg("prepare-input")
        .arg("--source")
        .arg(src)
        .arg("--output")
        .arg(out_dir)
        .arg("--rendition")
        .arg(match spec.rendition {
            RenditionKind::AudioOnly => "audio-only",
            RenditionKind::ProxyPreferred => "proxy-preferred",
            RenditionKind::SampledFrames => "sampled-frames",
            RenditionKind::Original => "original",
        });
    if let Some(sr) = spec.sample_rate {
        cmd.arg("--sample-rate").arg(sr.to_string());
    }
    if let Some(ch) = spec.channels {
        cmd.arg("--channels").arg(ch.to_string());
    }
    match spec.selection {
        tapelib_analysis::manifest::SelectionSpec::HeadTail { head_s, tail_s } => {
            cmd.arg("--head-s")
                .arg(head_s.to_string())
                .arg("--tail-s")
                .arg(tail_s.to_string());
        }
        tapelib_analysis::manifest::SelectionSpec::Sampled {
            fps_milli,
            max_frames,
        } => {
            cmd.arg("--fps-milli")
                .arg(fps_milli.to_string())
                .arg("--max-frames")
                .arg(max_frames.to_string());
        }
        tapelib_analysis::manifest::SelectionSpec::Full => {}
    }
    cmd.env("ORC_CODE", "backup")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(180), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            let v: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout)
                .map_err(|e| format!("invalid prepare-input output: {e}"))?;
            Ok(v.into_iter()
                .filter_map(|item| {
                    item.get("path")
                        .and_then(serde_json::Value::as_str)
                        .map(PathBuf::from)
                })
                .collect())
        }
        Ok(Ok(out)) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(if err.is_empty() {
                format!("tape prepare-input exited with {}", out.status)
            } else {
                err
            })
        }
        Ok(Err(e)) => Err(format!("could not spawn {}: {e}", bin.display())),
        Err(_) => Err("input preparation timed out".into()),
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::clip_likely_has_audio;
    use serde_json::json;

    #[test]
    fn smart_audio_scheduling_skips_silent_fpv_ts() {
        assert!(!clip_likely_has_audio("HDZ_0001.TS", None));
        assert!(!clip_likely_has_audio(
            "HDZ_0002.ts",
            Some(&json!({"fields": {"width": 1280, "height": 720}}))
        ));
        assert!(clip_likely_has_audio(
            "HDZ_0003.ts",
            Some(&json!({"fields": {"audio_codec": "aac"}}))
        ));
        assert!(clip_likely_has_audio("C0001.MP4", None));
        assert!(clip_likely_has_audio("interview.WAV", None));
        assert!(!clip_likely_has_audio(
            "timelapse.MP4",
            Some(&json!({"fields": {"has_audio": false}}))
        ));
    }
}
