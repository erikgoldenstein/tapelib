//! Typed client session over `tapelib-api` supporting both `https://tape.erik.gdn` (WebPKI
//! reverse proxy) and direct mTLS (`https://10.0.10.209:7443`).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tapelib_analysis::manifest::AnalyzerManifest;
use tapelib_analysis::proposal::Proposal;
use tapelib_api::enroll::{CreateTokenReq, CreateTokenResp, Enrolled, redeem_to_dir};
use tapelib_api::{Client, Health, IngestStatus, Role};
use tapelib_core::analysis::{ClipAnalysis, ClipAnalysisSummary};
use tapelib_core::event::{ProjectSent, ShootDecision, TagChange};
use tapelib_core::id::ContentId;
use tapelib_core::protection::Level;
use tapelib_organize::resolve::ClipFields;
use tapelib_organize::tags::TagSummary;
use tapelib_organize::{Clip, Shoot};

use crate::config::{AuthMode, DesktopConfig, default_pki_dir};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("client: {0}")]
    Api(#[from] tapelib_ingest::Error),
    #[error("enrollment: {0}")]
    Enroll(#[from] tapelib_api::enroll::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Parsed Prometheus metrics from `GET /v1/metrics`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Metrics {
    pub contents: u64,
    pub by_level: BTreeMap<String, u64>,
    pub locations: Vec<LocationMetric>,
    pub pool_fill: Option<f64>,
    pub read_only: bool,
    pub open_ingests: u64,
    pub render_jobs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocationMetric {
    pub id: String,
    pub current: u64,
    pub failed: u64,
    pub oldest_s: Option<f64>,
}

/// `GET /v1/checkout` response item (matches `tapelib_store::projects::CheckoutItem`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckoutItem {
    pub content: ContentId,
    pub original: String,
    pub recipe: String,
    pub file_name: String,
    pub made: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_fps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_duration_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_start_tc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_height: Option<u32>,
}

/// `GET /v1/checkout` response (matches `tapelib_store::projects::Checkout`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checkout {
    pub v: u32,
    pub items: Vec<CheckoutItem>,
    pub missing: Vec<ContentId>,
}

/// `GET /v1/contents/{cid}/whereis` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhereIs {
    pub occurrences: Vec<Occurrence>,
    pub current_copies: Vec<String>,
    pub level: Level,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Occurrence {
    pub ingest: String,
    pub path: String,
}

/// `GET /v1/tags` response: hierarchical project tags and per-content direct tag map.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TagIndex {
    pub tags: Vec<TagSummary>,
    pub by_content: BTreeMap<String, Vec<String>>,
}

impl TagIndex {
    #[must_use]
    pub fn tags_of(&self, cid: ContentId) -> &[String] {
        self.by_content
            .get(&cid.to_string())
            .map_or(&[], Vec::as_slice)
    }
}

/// Hover-scrub JPEG contact sheet fetched from `GET /v1/contents/{cid}/sprite`.
#[derive(Debug, Clone)]
pub struct SpriteSheet {
    pub jpeg: Vec<u8>,
    pub columns: u32,
    pub rows: u32,
    pub count: u32,
    pub tile_width: u32,
    pub tile_height: u32,
    pub interval_s: f64,
    pub source: String,
}

/// `GET /v1/analysis` response: compact clip-quality summaries for the library overview.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnalysisOverview {
    pub mode: String,
    pub clips: BTreeMap<String, ClipAnalysisSummary>,
}

impl AnalysisOverview {
    #[must_use]
    pub fn of(&self, cid: ContentId) -> Option<&ClipAnalysisSummary> {
        self.clips.get(&cid.to_string())
    }
}

/// One worker node reported by `GET /v1/workers`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerNode {
    pub name: String,
    pub serial: String,
    pub online: bool,
    pub last_seen_s_ago: u64,
    pub last_seen_at: String,
    pub last_route: String,
    pub encoder: Option<String>,
    pub capabilities: Vec<String>,
    pub derivatives_uploaded: u64,
    pub renders_uploaded: u64,
}

/// `GET /v1/workers` response: connected worker nodes and server capabilities.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkersStatus {
    pub host_location: String,
    pub analysis_mode: String,
    pub enrollment_enabled: bool,
    pub workers: Vec<WorkerNode>,
}

/// One pending job queue from `GET /v1/jobs/overview`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingJobQueue {
    pub kind: String,
    pub recipe: String,
    pub waiting: usize,
    pub completed: usize,
    pub executor: String,
}

/// One durable journal or live operational work log entry from `GET /v1/jobs/overview`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkLogEntry {
    pub ts: String,
    pub seq: Option<u64>,
    pub source: String,
    pub level: String,
    pub kind: String,
    pub actor: String,
    pub summary: String,
    pub detail: Option<String>,
}

/// `GET /v1/jobs/overview` response.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkOverview {
    pub pending: Vec<PendingJobQueue>,
    pub total_waiting: usize,
    pub quarantined: usize,
    pub logs: Vec<WorkLogEntry>,
}

/// Per-analyzer queue counts returned inside `GET /v1/analysis/analyzers`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnalyzerQueueCounts {
    #[serde(default)]
    pub analyzer_id: String,
    #[serde(default)]
    pub pending: u64,
    #[serde(default)]
    pub leased: u64,
    #[serde(default)]
    pub completed: u64,
    #[serde(default)]
    pub failed: u64,
    #[serde(default)]
    pub unsupported: u64,
}

/// One registered analyzer entry from `GET /v1/analysis/analyzers`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzerInfo {
    pub manifest: AnalyzerManifest,
    pub queue: AnalyzerQueueCounts,
}

/// `GET /v1/analysis/analyzers` response.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnalyzersOverview {
    pub mode: String,
    pub analyzers: Vec<AnalyzerInfo>,
}

/// One indexed speech transcript segment from `GET /v1/contents/{cid}/transcript`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TranscriptSegmentDto {
    pub start_s: f64,
    pub end_s: f64,
    pub text: String,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub speaker: Option<String>,
}

/// `GET /v1/contents/{cid}/transcript` response.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClipTranscriptDto {
    #[serde(default)]
    pub segments: Vec<TranscriptSegmentDto>,
    #[serde(default)]
    pub visual_tags: Vec<String>,
    #[serde(default)]
    pub full_text: String,
}

/// One visually similar clip match from `GET /v1/contents/{cid}/similar`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisualMomentMatchDto {
    pub content_id: ContentId,
    pub time_s: f64,
    pub score: f32,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// One auto-derived scene chapter from `GET /v1/contents/{cid}/chapters`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneChapterDto {
    pub index: u32,
    pub start_s: f64,
    pub end_s: f64,
    pub duration_s: f64,
    pub label: String,
    #[serde(default)]
    pub camera_mode: String,
    #[serde(default)]
    pub has_impact: bool,
}

/// One timecode-pinned clip marker from `GET /v1/contents/{cid}/markers`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipMarkerDto {
    pub id: String,
    pub content_id: ContentId,
    pub start_s: f64,
    #[serde(default)]
    pub duration_s: f64,
    pub label: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub color: String,
}

/// One subclip inside a Select reel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectItemDto {
    #[serde(default)]
    pub id: String,
    pub content_id: ContentId,
    pub start_s: f64,
    pub end_s: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One saved Select reel from `GET /v1/selects`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectReelDto {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub fps: Option<f64>,
    #[serde(default)]
    pub items: Vec<SelectItemDto>,
    #[serde(default)]
    pub updated_at: String,
}

/// Full snapshot fetched for the desktop UI or NLE bridge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibrarySnapshot {
    pub health: Health,
    pub metrics: Metrics,
    pub shoots: Vec<Shoot>,
    pub clips: Vec<Clip>,
    pub tags: TagIndex,
    #[serde(default)]
    pub analysis: AnalysisOverview,
    #[serde(default)]
    pub analyzers: AnalyzersOverview,
    #[serde(default)]
    pub workers: WorkersStatus,
    #[serde(default)]
    pub work_overview: WorkOverview,
    #[serde(default)]
    pub selects: Vec<SelectReelDto>,
    pub ingests: Vec<IngestStatus>,
    pub projects: Vec<ProjectSent>,
    pub waiting_renders: Vec<ContentId>,
}

/// Live connection to a tapelib server.
#[derive(Debug, Clone)]
pub struct Session {
    pub cfg: DesktopConfig,
    client: Client,
}

impl Session {
    pub fn connect(cfg: DesktopConfig) -> Result<Self> {
        let client = match &cfg.auth {
            AuthMode::HttpsProxy => Client::new_https(&cfg.server_url)?,
            AuthMode::Mtls { tls_dir, identity } => Client::new(
                &cfg.server_url,
                &tls_dir.join("ca.pem"),
                &tls_dir.join(format!("{identity}.pem")),
                &tls_dir.join(format!("{identity}.key")),
            )?,
        };
        Ok(Self { cfg, client })
    }

    #[must_use]
    pub fn client(&self) -> &Client {
        &self.client
    }

    #[must_use]
    pub fn client_clone(&self) -> Client {
        self.client.clone()
    }

    pub fn health(&self) -> Result<Health> {
        Ok(self.client.health()?)
    }

    pub fn metrics(&self) -> Result<Metrics> {
        let text = self.client.get_text("/v1/metrics")?;
        Ok(parse_metrics(&text))
    }

    pub fn shoots(&self) -> Result<Vec<Shoot>> {
        Ok(self.client.get("/v1/shoots")?)
    }

    pub fn clips(&self) -> Result<Vec<Clip>> {
        Ok(self.client.get("/v1/clips")?)
    }

    pub fn ingests(&self) -> Result<Vec<IngestStatus>> {
        Ok(self.client.ingests()?)
    }

    pub fn projects(&self) -> Result<Vec<ProjectSent>> {
        Ok(self.client.get("/v1/projects")?)
    }

    pub fn render_jobs(&self) -> Result<Vec<ContentId>> {
        Ok(self.client.get("/v1/jobs/renders")?)
    }

    pub fn tags(&self) -> Result<TagIndex> {
        Ok(self.client.get("/v1/tags")?)
    }

    pub fn analysis_overview(&self) -> Result<AnalysisOverview> {
        Ok(self.client.get("/v1/analysis")?)
    }

    pub fn analyzers_overview(&self) -> Result<AnalyzersOverview> {
        Ok(self.client.get("/v1/analysis/analyzers")?)
    }

    pub fn fetch_clip_fields(&self, content: ContentId) -> Result<ClipFields> {
        Ok(self.client.get(&format!("/v1/contents/{content}/fields"))?)
    }

    pub fn fetch_clip_transcript(&self, content: ContentId) -> Result<serde_json::Value> {
        Ok(self
            .client
            .get(&format!("/v1/contents/{content}/transcript"))?)
    }

    pub fn fetch_clip_transcript_typed(&self, content: ContentId) -> Result<ClipTranscriptDto> {
        Ok(self
            .client
            .get(&format!("/v1/contents/{content}/transcript"))?)
    }

    pub fn fetch_clip_similar(
        &self,
        content: ContentId,
        limit: usize,
    ) -> Result<serde_json::Value> {
        Ok(self
            .client
            .get(&format!("/v1/contents/{content}/similar?limit={limit}"))?)
    }

    pub fn fetch_clip_similar_typed(
        &self,
        content: ContentId,
        limit: usize,
    ) -> Result<Vec<VisualMomentMatchDto>> {
        Ok(self
            .client
            .get(&format!("/v1/contents/{content}/similar?limit={limit}"))?)
    }

    pub fn fetch_clip_chapters(&self, content: ContentId) -> Result<serde_json::Value> {
        Ok(self
            .client
            .get(&format!("/v1/contents/{content}/chapters"))?)
    }

    pub fn fetch_clip_chapters_typed(&self, content: ContentId) -> Result<Vec<SceneChapterDto>> {
        Ok(self
            .client
            .get(&format!("/v1/contents/{content}/chapters"))?)
    }

    pub fn fetch_clip_markers(&self, content: ContentId) -> Result<serde_json::Value> {
        Ok(self
            .client
            .get(&format!("/v1/contents/{content}/markers"))?)
    }

    pub fn fetch_clip_markers_typed(&self, content: ContentId) -> Result<Vec<ClipMarkerDto>> {
        Ok(self
            .client
            .get(&format!("/v1/contents/{content}/markers"))?)
    }

    pub fn create_clip_marker(
        &self,
        content: ContentId,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        Ok(self
            .client
            .post_json(&format!("/v1/contents/{content}/markers"), body)?)
    }

    pub fn delete_clip_marker(&self, content: ContentId, marker_id: &str) -> Result<()> {
        let _ = self.client.delete(&format!(
            "/v1/contents/{content}/markers/{}",
            pct_encode(marker_id)
        ))?;
        Ok(())
    }

    pub fn enqueue_analysis(&self, content: ContentId, analyzer: &str, force: bool) -> Result<()> {
        let _: serde_json::Value = self.client.post_json(
            "/v1/analysis/jobs",
            &serde_json::json!({
                "content": content.to_string(),
                "analyzer": analyzer,
                "force": force,
                "priority": 50
            }),
        )?;
        Ok(())
    }

    pub fn search_clips_json(&self, q: &str, tag: Option<&str>) -> Result<serde_json::Value> {
        let mut path = format!("/v1/clips/search?q={}", pct_encode(q));
        if let Some(t) = tag
            && !t.is_empty()
        {
            path.push_str("&tag=");
            path.push_str(&pct_encode(t));
        }
        Ok(self.client.get(&path)?)
    }

    pub fn selects(&self) -> Result<serde_json::Value> {
        Ok(self.client.get("/v1/selects")?)
    }

    pub fn selects_typed(&self) -> Result<Vec<SelectReelDto>> {
        Ok(self.client.get("/v1/selects")?)
    }

    pub fn create_select_reel(&self, name: &str, items: &[SelectItemDto]) -> Result<SelectReelDto> {
        Ok(self.client.post_json(
            "/v1/selects",
            &serde_json::json!({ "name": name, "items": items }),
        )?)
    }

    pub fn update_select_reel_items(
        &self,
        reel_id: &str,
        items: &[SelectItemDto],
    ) -> Result<SelectReelDto> {
        Ok(self.client.put_json(
            &format!("/v1/selects/{}", pct_encode(reel_id)),
            &serde_json::json!({ "items": items }),
        )?)
    }

    pub fn render_select_reel(&self, reel_id: &str) -> Result<ProjectSent> {
        Ok(self.client.post_json(
            &format!("/v1/selects/{}/render", pct_encode(reel_id)),
            &serde_json::json!({}),
        )?)
    }

    pub fn delete_select_reel(&self, reel_id: &str) -> Result<()> {
        let _ = self
            .client
            .delete(&format!("/v1/selects/{}", pct_encode(reel_id)))?;
        Ok(())
    }

    pub fn export_select_bytes(&self, reel_id: &str, format: &str) -> Result<Vec<u8>> {
        Ok(self.client.get_bytes(&format!(
            "/v1/selects/{}/export?format={}",
            pct_encode(reel_id),
            pct_encode(format)
        ))?)
    }

    pub fn fetch_proposals(&self, content: ContentId) -> Result<Vec<Proposal>> {
        Ok(self
            .client
            .get(&format!("/v1/proposals?content={content}"))?)
    }

    pub fn accept_proposal(&self, proposal_id: &str) -> Result<Proposal> {
        Ok(self.client.post_json(
            &format!("/v1/proposals/{proposal_id}/accept"),
            &serde_json::json!({}),
        )?)
    }

    pub fn reject_proposal(&self, proposal_id: &str, reason: Option<&str>) -> Result<Proposal> {
        Ok(self.client.post_json(
            &format!("/v1/proposals/{proposal_id}/reject"),
            &serde_json::json!({ "reason": reason }),
        )?)
    }

    pub fn workers_status(&self) -> Result<WorkersStatus> {
        Ok(self.client.get("/v1/workers")?)
    }

    pub fn work_overview(&self) -> Result<WorkOverview> {
        Ok(self.client.get("/v1/jobs/overview?limit=80")?)
    }

    pub fn fetch_clip_analysis(&self, content: ContentId) -> Result<ClipAnalysis> {
        Ok(self
            .client
            .get(&format!("/v1/contents/{content}/analysis"))?)
    }

    pub fn analyze_clip(&self, content: ContentId, force: bool) -> Result<ClipAnalysis> {
        let url = if force {
            format!("/v1/contents/{content}/analyze?force=true")
        } else {
            format!("/v1/contents/{content}/analyze")
        };
        Ok(self.client.post_json(&url, &serde_json::json!({}))?)
    }

    pub fn update_tags(&self, change: &TagChange) -> Result<TagIndex> {
        Ok(self.client.post_json("/v1/tags", change)?)
    }

    pub fn snapshot(&self) -> Result<LibrarySnapshot> {
        let health = self.health()?;
        let metrics = self.metrics()?;
        let mut shoots = self.shoots()?;
        shoots.sort_by_key(|a| std::cmp::Reverse(a.start));
        let clips = self.clips()?;
        let tags = self.tags().unwrap_or_default();
        let analysis = self.analysis_overview().unwrap_or_default();
        let analyzers = self.analyzers_overview().unwrap_or_default();
        let workers = self.workers_status().unwrap_or_default();
        let work_overview = self.work_overview().unwrap_or_default();
        let selects = self.selects_typed().unwrap_or_default();
        let mut ingests = self.ingests()?;
        ingests.sort_by(|a, b| b.id.cmp(&a.id));
        let projects = self.projects()?;
        let waiting_renders = self.render_jobs()?;
        Ok(LibrarySnapshot {
            health,
            metrics,
            shoots,
            clips,
            tags,
            analysis,
            analyzers,
            workers,
            work_overview,
            selects,
            ingests,
            projects,
            waiting_renders,
        })
    }

    pub fn have(&self, ids: &[ContentId]) -> Result<Vec<ContentId>> {
        Ok(self.client.post_json("/v1/have", ids)?)
    }

    pub fn whereis(&self, id: ContentId) -> Result<WhereIs> {
        Ok(self.client.get(&format!("/v1/contents/{id}/whereis"))?)
    }

    pub fn checkout(&self, contents: &[ContentId], recipes: &[String]) -> Result<Checkout> {
        self.checkout_with_target(contents, None, recipes)
    }

    pub fn checkout_with_target(
        &self,
        contents: &[ContentId],
        target: Option<tapelib_media_gstreamer::proxy::ProxyTarget>,
        recipes: &[String],
    ) -> Result<Checkout> {
        let body = serde_json::json!({
            "contents": contents,
            "target": target.map(tapelib_media_gstreamer::proxy::ProxyTarget::slug),
            "recipes": (!recipes.is_empty()).then_some(recipes),
        });
        Ok(self.client.post_json("/v1/checkout", &body)?)
    }

    /// Fetches a clip's thumbnail, preferring the prebuilt `thumb` derivative and falling back
    /// to an on-demand cached poster JPEG (so video clips show previews immediately).
    pub fn fetch_thumb(&self, content: ContentId) -> Result<Vec<u8>> {
        if let Ok(bytes) = self
            .client
            .get_bytes(&format!("/v1/derived/{content}/thumb"))
            && !bytes.is_empty()
        {
            return Ok(bytes);
        }
        Ok(self
            .client
            .get_bytes(&format!("/v1/contents/{content}/poster?width=280"))?)
    }

    /// Fetches a single cached poster frame at an optional timestamp (seconds) and pixel width.
    pub fn fetch_poster(
        &self,
        content: ContentId,
        at_s: Option<f64>,
        width: u32,
    ) -> Result<Vec<u8>> {
        let path = match at_s {
            Some(at) if at.is_finite() && at >= 0.0 => {
                format!("/v1/contents/{content}/poster?at={at:.2}&width={width}")
            }
            _ => format!("/v1/contents/{content}/poster?width={width}"),
        };
        Ok(self.client.get_bytes(&path)?)
    }

    /// Fetches a hover-scrub JPEG sprite sheet (prebuilt worker `sprite-160` when available,
    /// otherwise a compact on-demand contact sheet sized to `width` × `frames`).
    pub fn fetch_sprite(&self, content: ContentId, width: u32, frames: u32) -> Result<SpriteSheet> {
        let path = format!("/v1/contents/{content}/sprite?width={width}&frames={frames}&v=3");
        let (jpeg, headers) = self.client.get_bytes_with_headers(&path)?;
        let parse_u32 = |k: &str, default: u32| -> u32 {
            headers
                .get(k)
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|&v| v > 0)
                .unwrap_or(default)
        };
        let columns = parse_u32("x-sprite-cols", 4);
        let rows = parse_u32("x-sprite-rows", 4);
        let count = parse_u32("x-sprite-count", columns * rows);
        let tile_width = parse_u32("x-sprite-tile-width", width);
        let tile_height = parse_u32("x-sprite-tile-height", (width * 9) / 16);
        let interval_s = headers
            .get("x-sprite-interval")
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(1.0);
        let source = headers
            .get("x-sprite-source")
            .cloned()
            .unwrap_or_else(|| "on-demand".to_owned());
        Ok(SpriteSheet {
            jpeg,
            columns,
            rows,
            count,
            tile_width,
            tile_height,
            interval_s,
            source,
        })
    }

    /// Streams individual 5%-spaced (default 20) hover-scrub JPEG frames from
    /// `GET /v1/contents/{cid}/scrub-stream` one by one as decoded.
    pub fn stream_scrub_frames(
        &self,
        content: ContentId,
        width: u32,
        frames: u32,
        mut on_frame: impl FnMut(usize, usize, Vec<u8>),
    ) -> Result<()> {
        use std::io::{BufRead as _, BufReader};

        #[derive(serde::Deserialize)]
        struct Msg {
            index: usize,
            total: usize,
            jpeg_b64: String,
        }

        let path = format!("/v1/contents/{content}/scrub-stream?width={width}&frames={frames}&v=4");
        let reader = BufReader::new(self.client.open_stream(&path)?);
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(msg) = serde_json::from_str::<Msg>(trimmed)
                && let Some(jpeg) = decode_base64(&msg.jpeg_b64)
            {
                on_frame(msg.index, msg.total.max(1), jpeg);
            }
        }
        Ok(())
    }

    /// Opens an authenticated live fragmented-MP4 preview stream (`quality`: `480p`, `720p`,
    /// `auto`, etc.) starting at `start_s` seconds.
    pub fn open_preview_stream(
        &self,
        content: ContentId,
        quality: &str,
        start_s: f64,
    ) -> Result<Box<dyn std::io::Read + Send>> {
        let start = start_s.max(0.0);
        let path = format!("/v1/contents/{content}/stream?quality={quality}&start={start:.2}");
        Ok(self.client.open_stream(&path)?)
    }

    pub fn download_original(&self, content: ContentId, out: &Path) -> Result<u64> {
        Ok(self
            .client
            .download(&format!("/v1/contents/{content}"), out)?)
    }

    pub fn download_derived(&self, content: ContentId, recipe: &str, out: &Path) -> Result<u64> {
        Ok(self
            .client
            .download(&format!("/v1/derived/{content}/{recipe}"), out)?)
    }

    pub fn download_render(&self, project: ContentId, out: &Path) -> Result<u64> {
        Ok(self
            .client
            .download(&format!("/v1/renders/{project}"), out)?)
    }

    /// Uploads a locally-generated derivative to the server (`PUT` bytes, then `POST` metadata).
    pub fn upload_derived(
        &self,
        content: ContentId,
        recipe: &str,
        file: &Path,
        kind: &str,
        recipes_version: u32,
        ext: &str,
        made: serde_json::Value,
        tool: &str,
    ) -> Result<()> {
        let path = format!("/v1/derived/{content}/{recipe}");
        self.client.put_file(&path, file)?;
        let body = serde_json::json!({
            "kind": kind,
            "recipes_version": recipes_version,
            "ext": ext,
            "made": made,
            "tool": tool,
        });
        let _: serde_json::Value = self.client.post_json(&path, &body)?;
        Ok(())
    }

    pub fn send_project(
        &self,
        path: &Path,
        name: Option<&str>,
        edl_rate: Option<f64>,
    ) -> Result<ProjectSent> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        let format = match (ext.as_deref(), edl_rate) {
            (Some("otio"), _) => "otio".to_owned(),
            (Some("xml"), _) => "fcp7".to_owned(),
            (Some("edl"), Some(r)) => format!("edl:{r}"),
            (Some("edl"), None) => "edl:25".to_owned(),
            (other, _) => {
                return Err(Error::Other(format!(
                    "unsupported project extension {other:?} (use .otio, .xml, or .edl)"
                )));
            }
        };
        let bytes = std::fs::read(path)?;
        let raw_name = name.map_or_else(
            || {
                path.file_stem()
                    .map_or_else(|| "edit".into(), |s| s.to_string_lossy().into_owned())
            },
            str::to_owned,
        );
        let safe_name: String = raw_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let sent: ProjectSent = self.client.post_bytes(
            &format!("/v1/projects?format={format}&name={safe_name}"),
            bytes,
        )?;
        Ok(sent)
    }

    pub fn decide_shoot(&self, decision: &ShootDecision) -> Result<()> {
        let _: serde_json::Value = self.client.post_json("/v1/shoot-decisions", decision)?;
        Ok(())
    }

    /// Admin: mint a single-use `tapelib-enroll://v1/...` device pairing bundle.
    pub fn create_enrollment_token(
        &self,
        device_name: &str,
        role: Role,
        direct_server: &str,
        enroll_url: Option<String>,
        ttl_secs: u64,
    ) -> Result<CreateTokenResp> {
        let req = CreateTokenReq {
            name: device_name.to_owned(),
            role,
            server: direct_server.to_owned(),
            enroll_url,
            ttl_secs: Some(ttl_secs),
        };
        Ok(self.client.post_json("/v1/enroll/tokens", &req)?)
    }

    /// Redeems a single-use `tapelib-enroll://v1/...` artifact into `~/.config/tapelib/pki`,
    /// returning an updated [`DesktopConfig`] switched to direct mTLS.
    pub fn enroll_from_uri(
        uri: &str,
        mut base_cfg: DesktopConfig,
    ) -> Result<(Enrolled, DesktopConfig)> {
        let pki = default_pki_dir();
        let enrolled = redeem_to_dir(uri, &pki)?;
        base_cfg.server_url.clone_from(&enrolled.server);
        base_cfg.direct_server_url.clone_from(&enrolled.server);
        base_cfg.auth = AuthMode::Mtls {
            tls_dir: enrolled.tls_dir.clone(),
            identity: enrolled.name.clone(),
        };
        base_cfg.save()?;
        Ok((enrolled, base_cfg))
    }
}

/// Parses Prometheus exposition format emitted by `GET /v1/metrics`.
#[must_use]
pub fn parse_metrics(text: &str) -> Metrics {
    let mut m = Metrics::default();
    let mut locs: BTreeMap<String, LocationMetric> = BTreeMap::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((lhs, raw_val)) = line.rsplit_once(' ') else {
            continue;
        };
        let Ok(v) = raw_val.trim().parse::<f64>() else {
            continue;
        };
        let (name, label) = if let Some((n, rest)) = lhs.split_once('{') {
            let lbl = rest
                .split_once("=\"")
                .and_then(|(_, r)| r.split_once('"'))
                .map(|(val, _)| val.to_owned());
            (n, lbl)
        } else {
            (lhs, None)
        };
        match name {
            "tapelib_contents" => m.contents = v.max(0.0) as u64,
            "tapelib_contents_by_level" => {
                if let Some(l) = label {
                    m.by_level.insert(l, v.max(0.0) as u64);
                }
            }
            "tapelib_location_current_contents" => {
                if let Some(l) = label {
                    locs.entry(l.clone())
                        .or_insert_with(|| LocationMetric {
                            id: l,
                            ..Default::default()
                        })
                        .current = v.max(0.0) as u64;
                }
            }
            "tapelib_location_failed_contents" => {
                if let Some(l) = label {
                    locs.entry(l.clone())
                        .or_insert_with(|| LocationMetric {
                            id: l,
                            ..Default::default()
                        })
                        .failed = v.max(0.0) as u64;
                }
            }
            "tapelib_location_oldest_verification_seconds" => {
                if let Some(l) = label {
                    locs.entry(l.clone())
                        .or_insert_with(|| LocationMetric {
                            id: l,
                            ..Default::default()
                        })
                        .oldest_s = Some(v);
                }
            }
            "tapelib_pool_fill_ratio" => m.pool_fill = Some(v),
            "tapelib_read_only" => m.read_only = (v - 1.0).abs() < f64::EPSILON,
            "tapelib_open_ingests" => m.open_ingests = v.max(0.0) as u64,
            "tapelib_render_jobs" => m.render_jobs = v.max(0.0) as u64,
            _ => {}
        }
    }
    m.locations = locs.into_values().collect();
    m
}

/// Minimal RFC 4648 standard base64 decoder for streamed scrub-preview JPEG frames.
fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

fn pct_encode(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}
