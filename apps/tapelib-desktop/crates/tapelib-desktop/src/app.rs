//! Root GPUI application state, background job orchestration, thumbnail decoding, and tab routing.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use gpui::{
    AppContext as _, ClipboardItem, Context, Entity, ExternalPaths, FocusHandle,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement as _, Pixels, Render, RenderImage, StatefulInteractiveElement as _, Styled as _,
    Window, div, px,
};
use smallvec::SmallVec;
use tapelib_analysis::proposal::Proposal;
use tapelib_api::Role;
use tapelib_core::analysis::{ClipAnalysis, MetricRange, SelectFilter, SelectLens};
use tapelib_core::event::TagChange;
use tapelib_core::id::ContentId;
use tapelib_organize::resolve::ClipFields;
use tapelib_organize::tags::parse_tag_list;
use tapelib_workbench::bridge::BridgeHandle;
use tapelib_workbench::cards::{self, CardCheckReport, CardInfo};
use tapelib_workbench::config::{AuthMode, DesktopConfig, ProxySelectionMode};
use tapelib_workbench::ingest::{IngestProgress, IngestReport, LocalProxyPlan, ingest_local_paths};
use tapelib_workbench::player::{self, PreviewPlayer};
use tapelib_workbench::proxy::{
    self, CheckoutReport, GeneratedProxy, LocalProxyEntry, ProjectSyncReport, ProxyCodec,
    ProxyColor, ProxyGop, ProxyProgress, ProxyScale, ProxySpec, ProxySwitchReport, ProxyTarget,
    SystemBenchmark,
};
use tapelib_workbench::session::{
    ClipMarkerDto, ClipTranscriptDto, LibrarySnapshot, SceneChapterDto, SelectItemDto, Session,
    TagIndex, VisualMomentMatchDto,
};

use crate::scrub::{
    BoundsKey, BoundsMap, ScrubSprite, bgra_frame_to_render_image, decode_sprite_sheet, x_frac,
};
use crate::text_input::TextInput;
use crate::theme::{
    BG_CANVAS, BG_ELEVATED, BORDER_DEFAULT, INK_PRIMARY, LEVEL_NONE, LEVEL_SAFE, c,
};
use crate::views;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavTab {
    Library,
    Upload,
    Cards,
    Proxies,
    Settings,
}

#[derive(Debug, Clone)]
pub enum Notice {
    Info(String),
    Error(String),
}

#[derive(Debug, Clone)]
pub struct ActiveJob {
    pub title: String,
    pub stage: String,
    pub detail: String,
    pub done: usize,
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryFilter {
    All,
    Untagged,
    Project(String),
    Shoot(ContentId),
}

const HOVER_SCRUB_DELAY: Duration = Duration::from_secs(1);
const MAX_CACHED_SPRITES: usize = 24;

#[derive(Debug, Clone)]
pub struct HoverScrub {
    pub cid: ContentId,
    pub entered_at: Instant,
    pub active: bool,
    pub frac: f32,
    pub duration_s: Option<f64>,
}

pub struct ActivePreview {
    pub cid: ContentId,
    pub generation: u64,
    pub player: Option<PreviewPlayer>,
    pub loading: bool,
    pub paused: bool,
    pub muted: bool,
    pub frame: Option<Arc<RenderImage>>,
    pub frame_seq: u64,
    pub position_s: f64,
    pub error: Option<String>,
    pub source_label: &'static str,
}

#[derive(Debug, Clone, Default)]
pub struct ClipWorkbenchExtras {
    pub transcript: ClipTranscriptDto,
    pub similar: Vec<VisualMomentMatchDto>,
    pub chapters: Vec<SceneChapterDto>,
    pub markers: Vec<ClipMarkerDto>,
}

pub enum BgEvent {
    Snapshot(Box<Result<LibrarySnapshot, String>>),
    TagsUpdated(Result<(TagIndex, String), String>),
    Cards(Result<Vec<CardInfo>, String>),
    Thumb(ContentId, Option<Arc<RenderImage>>),
    ScrubFrame(ContentId, usize, usize, Arc<RenderImage>),
    Sprite(ContentId, Option<ScrubSprite>),
    ClipAnalysis(ContentId, Result<ClipAnalysis, String>),
    ClipExtras(
        ContentId,
        Box<(Option<ClipFields>, Vec<Proposal>, ClipWorkbenchExtras)>,
    ),
    ActionDone(Result<String, String>, Option<ContentId>, bool),
    ProposalDecided(ContentId, Result<Proposal, String>),
    PreviewStarted(
        ContentId,
        u64,
        Result<(PreviewPlayer, &'static str), String>,
    ),
    JobProgress(ActiveJob),
    IngestDone(Result<IngestReport, String>),
    CardCheckDone(Result<CardCheckReport, String>),
    CardEjectDone(Result<String, String>),
    ProxiesGenerated(Result<Vec<GeneratedProxy>, String>),
    ProjectSynced(Result<ProjectSyncReport, String>),
    CheckoutDone(Result<CheckoutReport, String>),
    ProxySwitched(Result<ProxySwitchReport, String>),
    BenchmarkDone(Box<Result<SystemBenchmark, String>>),
    ProjectSent(Result<String, String>),
    RenderDownloaded(Result<String, String>),
    EnrollRedeemed(Result<(String, DesktopConfig), String>),
    TokenCreated(Result<String, String>),
}

pub struct TapelibApp {
    pub tab: NavTab,
    pub cfg: Arc<RwLock<DesktopConfig>>,
    pub bridge: Option<BridgeHandle>,
    pub bridge_error: Option<String>,

    pub snapshot: Option<LibrarySnapshot>,
    pub connection_error: Option<String>,
    pub loading_snapshot: bool,

    // Library view state
    pub library_filter: LibraryFilter,
    pub active_lens: SelectLens,
    pub custom_filter: SelectFilter,
    pub use_custom_scales: bool,
    pub show_custom_scales: bool,
    pub filter_by_scales: bool,
    pub sort_by_lens: bool,
    pub library_search: Entity<TextInput>,
    pub project_tag_input: Entity<TextInput>,
    pub selected_shoot: Option<ContentId>,
    pub selected_clip: Option<ContentId>,
    pub selected_clips: HashSet<ContentId>,
    pub thumbs: HashMap<ContentId, Option<Arc<RenderImage>>>,
    pub thumbs_in_flight: HashSet<ContentId>,
    pub thumb_bounds: BoundsMap,
    pub sprites: HashMap<ContentId, Option<ScrubSprite>>,
    pub sprite_lru: VecDeque<ContentId>,
    pub sprites_in_flight: HashSet<ContentId>,
    pub clip_analyses: HashMap<ContentId, Option<ClipAnalysis>>,
    pub analysis_in_flight: HashSet<ContentId>,
    pub clip_fields: HashMap<ContentId, ClipFields>,
    pub clip_proposals: HashMap<ContentId, Vec<Proposal>>,
    pub clip_workbench: HashMap<ContentId, ClipWorkbenchExtras>,
    pub extras_in_flight: HashSet<ContentId>,
    pub mark_in_s: Option<f64>,
    pub mark_out_s: Option<f64>,
    pub hover_scrub: Option<HoverScrub>,
    pub inspector_scrub_frac: Option<f32>,
    pub preview_player: Option<ActivePreview>,
    preview_gen: u64,

    // Upload view state
    pub staged_paths: Vec<PathBuf>,
    pub staged_proxy_paths: HashSet<PathBuf>,
    pub upload_label: Entity<TextInput>,
    pub upload_tags: Entity<TextInput>,
    pub upload_also_proxy: bool,
    pub last_ingest: Option<IngestReport>,

    // SD Cards view state
    pub cards: Vec<CardInfo>,
    pub cards_error: Option<String>,
    pub card_report: Option<CardCheckReport>,
    pub card_also_proxy: bool,

    // Proxies & Edit view state
    pub local_proxies: Vec<LocalProxyEntry>,
    pub proxy_target: ProxyTarget,
    pub proxy_recipe: String,
    pub proxy_selection_mode: ProxySelectionMode,
    pub proxy_adjust_note: Option<String>,
    pub upload_local_proxies: bool,
    pub last_checkout: Option<CheckoutReport>,
    pub last_generated: Vec<GeneratedProxy>,
    pub last_benchmark: Option<SystemBenchmark>,

    // Settings & Pairing view state
    pub server_url_input: Entity<TextInput>,
    pub direct_server_input: Entity<TextInput>,
    pub enroll_uri_input: Entity<TextInput>,
    pub mint_name_input: Entity<TextInput>,
    pub mint_role: Role,
    pub minted_uri: Option<String>,

    // Shared job & feedback state
    pub active_job: Option<ActiveJob>,
    pub notice: Option<Notice>,
    pub root_focus: FocusHandle,
    bg_tx: Sender<BgEvent>,
}

impl std::fmt::Debug for TapelibApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TapelibApp")
            .field("tab", &self.tab)
            .finish_non_exhaustive()
    }
}

impl TapelibApp {
    pub fn new(
        cfg: Arc<RwLock<DesktopConfig>>,
        bridge: Option<BridgeHandle>,
        bridge_error: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let snap_cfg = cfg.read().map(|g| g.clone()).unwrap_or_default();
        let app_weak_conn = cx.entity().downgrade();
        let server_url_input = cx.new(|cx| {
            TextInput::new(
                snap_cfg.server_url.clone(),
                "https://tape.erik.gdn or https://10.0.10.209:7443",
                cx,
            )
            .on_submit(move |_, _, cx| {
                let _ = app_weak_conn.update(cx, TapelibApp::save_server_settings);
            })
        });
        let app_weak_direct = cx.entity().downgrade();
        let direct_server_input = cx.new(|cx| {
            TextInput::new(
                snap_cfg.direct_server_url.clone(),
                "https://10.0.10.209:7443",
                cx,
            )
            .on_submit(move |_, _, cx| {
                let _ = app_weak_direct.update(cx, TapelibApp::save_server_settings);
            })
        });
        let upload_label = cx.new(|cx| TextInput::new("", "Optional label (e.g. A-cam day 1)", cx));
        let upload_tags = cx.new(|cx| {
            TextInput::new(
                "",
                "Optional project tag(s), e.g. animal-documentary-part-10 (leave empty for untagged)",
                cx,
            )
        });
        let library_search = cx.new(|cx| {
            TextInput::new(
                "",
                "Search (e.g. overexposed shaking footage on 19.12.2026 from dji where \"i was there\" is said · shake:>=45 · #project)",
                cx,
            )
        });
        let app_weak_tag = cx.entity().downgrade();
        let project_tag_input = cx.new(|cx| {
            TextInput::new("", "Project tag (e.g. animal-documentary-part-10)", cx).on_submit(
                move |_, _, cx| {
                    let _ = app_weak_tag.update(cx, TapelibApp::add_input_tag_to_selection);
                },
            )
        });
        let app_weak_enroll = cx.entity().downgrade();
        let enroll_uri_input = cx.new(|cx| {
            TextInput::new("", "Paste tapelib-enroll://v1/… pairing URI", cx).on_submit(
                move |_, _, cx| {
                    let _ = app_weak_enroll.update(cx, TapelibApp::redeem_enrollment);
                },
            )
        });
        let app_weak_mint = cx.entity().downgrade();
        let mint_name_input = cx.new(|cx| {
            TextInput::new("workstation", "Device name", cx).on_submit(move |_, _, cx| {
                let _ = app_weak_mint.update(cx, TapelibApp::mint_enrollment_token);
            })
        });
        let root_focus = cx.focus_handle();

        let local_proxies = proxy::list_local_proxies(&snap_cfg.proxy_dir);
        let (bg_tx, bg_rx) = mpsc::channel();

        let mut app = Self {
            tab: NavTab::Library,
            cfg,
            bridge,
            bridge_error,
            snapshot: None,
            connection_error: None,
            loading_snapshot: false,
            library_filter: LibraryFilter::All,
            active_lens: SelectLens::CinematicSmooth,
            custom_filter: SelectLens::CinematicSmooth.filter(),
            use_custom_scales: false,
            show_custom_scales: false,
            filter_by_scales: false,
            sort_by_lens: false,
            library_search,
            project_tag_input,
            selected_shoot: None,
            selected_clip: None,
            selected_clips: HashSet::new(),
            thumbs: HashMap::new(),
            thumbs_in_flight: HashSet::new(),
            thumb_bounds: Rc::new(RefCell::new(HashMap::new())),
            sprites: HashMap::new(),
            sprite_lru: VecDeque::new(),
            sprites_in_flight: HashSet::new(),
            clip_analyses: HashMap::new(),
            analysis_in_flight: HashSet::new(),
            clip_fields: HashMap::new(),
            clip_proposals: HashMap::new(),
            clip_workbench: HashMap::new(),
            extras_in_flight: HashSet::new(),
            mark_in_s: None,
            mark_out_s: None,
            hover_scrub: None,
            inspector_scrub_frac: None,
            preview_player: None,
            preview_gen: 0,
            staged_paths: Vec::new(),
            staged_proxy_paths: HashSet::new(),
            upload_label,
            upload_tags,
            upload_also_proxy: false,
            last_ingest: None,
            cards: Vec::new(),
            cards_error: None,
            card_report: None,
            card_also_proxy: true,
            local_proxies,
            proxy_target: snap_cfg.proxy_target,
            proxy_recipe: snap_cfg.proxy_recipe.clone(),
            proxy_selection_mode: snap_cfg.proxy_selection_mode,
            proxy_adjust_note: None,
            upload_local_proxies: snap_cfg.upload_local_proxies,
            last_checkout: None,
            last_generated: Vec::new(),
            last_benchmark: snap_cfg.last_benchmark.clone(),
            server_url_input,
            direct_server_input,
            enroll_uri_input,
            mint_name_input,
            mint_role: Role::Admin,
            minted_uri: None,
            active_job: None,
            notice: None,
            root_focus,
            bg_tx,
        };

        Self::start_event_pump(bg_rx, cx);
        app.refresh_snapshot(cx);
        app.refresh_cards(cx);
        app
    }

    pub fn current_cfg(&self) -> DesktopConfig {
        self.cfg.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn save_cfg(&mut self, next: DesktopConfig, cx: &mut Context<Self>) {
        if let Ok(mut g) = self.cfg.write() {
            *g = next.clone();
        }
        if let Err(e) = next.save() {
            self.notice = Some(Notice::Error(format!("Could not save config: {e}")));
        }
        self.local_proxies = proxy::list_local_proxies(&next.proxy_dir);
        cx.notify();
    }

    fn start_event_pump(rx: Receiver<BgEvent>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                let mut drained = Vec::new();
                while let Ok(ev) = rx.try_recv() {
                    drained.push(ev);
                }
                let mut playing = false;
                let keep_going = this
                    .update(cx, |app, cx| {
                        let mut dirty = !drained.is_empty();
                        for ev in drained {
                            app.handle_bg_event(ev, cx);
                        }
                        if app.tick_hover_scrub() {
                            dirty = true;
                        }
                        if app.tick_preview_player() {
                            dirty = true;
                        }
                        playing = app
                            .preview_player
                            .as_ref()
                            .is_some_and(|p| p.player.is_some() && !p.paused);
                        if dirty {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
                let delay = if playing {
                    Duration::from_millis(33)
                } else {
                    Duration::from_millis(80)
                };
                cx.background_executor().timer(delay).await;
            }
        })
        .detach();
    }

    fn tick_hover_scrub(&mut self) -> bool {
        let Some(h) = &mut self.hover_scrub else {
            return false;
        };
        if !h.active && h.entered_at.elapsed() >= HOVER_SCRUB_DELAY {
            h.active = true;
            let cid = h.cid;
            self.ensure_sprite(cid);
            return true;
        }
        false
    }

    fn tick_preview_player(&mut self) -> bool {
        let Some(preview) = &mut self.preview_player else {
            return false;
        };
        let Some(player) = &preview.player else {
            return false;
        };
        let mut dirty = false;
        if let Some((seq, frame)) = player.take_if_newer(preview.frame_seq) {
            preview.frame_seq = seq;
            preview.position_s = frame.position_s;
            if let Some(img) = bgra_frame_to_render_image(&frame) {
                preview.frame = Some(img);
            }
            dirty = true;
        }
        if let Some(err) = player.error() {
            preview.error = Some(err);
            preview.player = None;
            preview.paused = true;
            dirty = true;
        } else if player.is_ended() {
            preview.player = None;
            preview.paused = true;
            dirty = true;
        }
        dirty
    }

    fn handle_bg_event(&mut self, ev: BgEvent, cx: &mut Context<Self>) {
        match ev {
            BgEvent::Snapshot(res) => match *res {
                Ok(snap) => {
                    self.loading_snapshot = false;
                    self.connection_error = None;
                    if self.selected_shoot.is_none() {
                        self.selected_shoot = snap.shoots.first().map(|s| s.id);
                    }
                    let clip_ids: Vec<ContentId> =
                        snap.clips.iter().take(48).map(|c| c.id).collect();
                    let selected_ready = self.selected_clip.filter(|cid| {
                        snap.analysis.of(*cid).is_some()
                            && !matches!(self.clip_analyses.get(cid), Some(Some(_)))
                    });
                    let selected_for_extras = self.selected_clip;
                    self.snapshot = Some(snap);
                    for cid in clip_ids {
                        self.ensure_thumb(cid);
                    }
                    if let Some(cid) = selected_ready {
                        self.ensure_clip_analysis(cid);
                    }
                    if let Some(cid) = selected_for_extras {
                        self.ensure_clip_extras(cid, true);
                    }
                }
                Err(e) => {
                    self.loading_snapshot = false;
                    self.connection_error = Some(e);
                }
            },
            BgEvent::TagsUpdated(Ok((idx, msg))) => {
                if let Some(snap) = &mut self.snapshot {
                    snap.tags = idx;
                }
                self.notice = Some(Notice::Info(msg));
            }
            BgEvent::TagsUpdated(Err(e)) => {
                self.notice = Some(Notice::Error(format!("Could not update project tags: {e}")));
            }
            BgEvent::Cards(Ok(list)) => {
                self.cards = list;
                self.cards_error = None;
            }
            BgEvent::Cards(Err(e)) => {
                self.cards_error = Some(e);
            }
            BgEvent::Thumb(cid, img) => {
                self.thumbs_in_flight.remove(&cid);
                self.thumbs.insert(cid, img);
            }
            BgEvent::ScrubFrame(cid, idx, total, frame_img) => {
                let entry = self
                    .sprites
                    .entry(cid)
                    .or_insert_with(|| Some(ScrubSprite::with_total(total, "stream")));
                if let Some(sprite) = entry.as_mut() {
                    sprite.insert_frame(idx, total, frame_img);
                } else {
                    let mut s = ScrubSprite::with_total(total, "stream");
                    s.insert_frame(idx, total, frame_img);
                    *entry = Some(s);
                }
            }
            BgEvent::Sprite(cid, sprite) => {
                self.sprites_in_flight.remove(&cid);
                if sprite.is_some() || !self.sprites.contains_key(&cid) {
                    self.sprites.insert(cid, sprite);
                }
                self.sprite_lru.retain(|id| *id != cid);
                self.sprite_lru.push_back(cid);
                while self.sprite_lru.len() > MAX_CACHED_SPRITES {
                    if let Some(old) = self.sprite_lru.pop_front()
                        && self.hover_scrub.as_ref().is_none_or(|h| h.cid != old)
                        && self.selected_clip != Some(old)
                    {
                        self.sprites.remove(&old);
                    }
                }
            }
            BgEvent::ClipAnalysis(cid, res) => {
                self.analysis_in_flight.remove(&cid);
                match res {
                    Ok(a) => {
                        if let Some(snap) = &mut self.snapshot {
                            snap.analysis.clips.insert(cid.to_string(), a.to_summary());
                        }
                        self.clip_analyses.insert(cid, Some(a));
                        self.ensure_clip_extras(cid, true);
                    }
                    Err(e) => {
                        // Do not permanently negative-cache 404/not-analyzed clips so that once
                        // a worker or host completes analysis, the next snapshot refresh loads it.
                        self.clip_analyses.remove(&cid);
                        if !e.contains("404") && !e.contains("not analyzed") {
                            self.notice = Some(Notice::Error(format!("Clip analysis failed: {e}")));
                        }
                    }
                }
            }
            BgEvent::ClipExtras(cid, boxed) => {
                let (fields, proposals, wb) = *boxed;
                self.extras_in_flight.remove(&cid);
                if let Some(f) = fields {
                    self.clip_fields.insert(cid, f);
                }
                self.clip_proposals.insert(cid, proposals);
                self.clip_workbench.insert(cid, wb);
            }
            BgEvent::ActionDone(res, refresh_cid, refresh_snap) => match res {
                Ok(msg) => {
                    self.notice = Some(Notice::Info(msg));
                    if let Some(cid) = refresh_cid {
                        self.ensure_clip_extras(cid, true);
                    }
                    if refresh_snap {
                        self.refresh_snapshot(cx);
                    }
                }
                Err(e) => {
                    self.notice = Some(Notice::Error(e));
                }
            },
            BgEvent::ProposalDecided(cid, res) => match res {
                Ok(p) => {
                    self.notice = Some(Notice::Info(format!(
                        "Proposal '{}' marked {:?}",
                        p.kind, p.status
                    )));
                    self.ensure_clip_extras(cid, true);
                    self.refresh_snapshot(cx);
                }
                Err(e) => {
                    self.notice = Some(Notice::Error(format!("Proposal decision failed: {e}")));
                }
            },
            BgEvent::PreviewStarted(cid, generation, res) => {
                if let Some(p) = &mut self.preview_player
                    && p.cid == cid
                    && p.generation == generation
                {
                    p.loading = false;
                    match res {
                        Ok((player, source_label)) => {
                            p.player = Some(player);
                            p.source_label = source_label;
                            p.paused = false;
                            p.error = None;
                        }
                        Err(e) => {
                            p.player = None;
                            p.paused = true;
                            p.error = Some(e);
                        }
                    }
                }
            }
            BgEvent::JobProgress(job) => {
                self.active_job = Some(job);
            }
            BgEvent::IngestDone(Ok(report)) => {
                self.active_job = None;
                let msg = format!(
                    "Sealed {} ({} files, {} uploaded, {} deduplicated{})",
                    report.ingest_id,
                    report.total_files,
                    report.uploaded_files,
                    report.deduplicated_files,
                    if report.proxies.is_empty() {
                        String::new()
                    } else {
                        format!(", {} local proxies ready", report.proxies.len())
                    }
                );
                self.notice = Some(Notice::Info(msg));
                self.last_ingest = Some(report);
                self.staged_paths.clear();
                self.staged_proxy_paths.clear();
                self.local_proxies = proxy::list_local_proxies(&self.current_cfg().proxy_dir);
                self.refresh_snapshot(cx);
            }
            BgEvent::IngestDone(Err(e)) => {
                self.active_job = None;
                self.notice = Some(Notice::Error(format!("Ingest failed: {e}")));
            }
            BgEvent::CardCheckDone(Ok(report)) => {
                self.active_job = None;
                let summary = if report.safe_to_format {
                    format!(
                        "{}: Safe to format ({} files verified across copies)",
                        report.card.display_name(),
                        report.total_files
                    )
                } else {
                    format!(
                        "{}: NOT safe to format — {} new, {} one-copy, {} safe",
                        report.card.display_name(),
                        report.new_files,
                        report.one_copy_files,
                        report.safe_to_format_files
                    )
                };
                self.notice = Some(Notice::Info(summary));
                self.card_report = Some(report);
            }
            BgEvent::CardCheckDone(Err(e)) => {
                self.active_job = None;
                self.notice = Some(Notice::Error(format!("Card check failed: {e}")));
            }
            BgEvent::CardEjectDone(Ok(name)) => {
                self.notice = Some(Notice::Info(format!("Ejected {name} safely")));
                self.card_report = None;
                self.refresh_cards(cx);
            }
            BgEvent::CardEjectDone(Err(e)) => {
                self.notice = Some(Notice::Error(format!("Eject failed: {e}")));
            }
            BgEvent::ProxiesGenerated(Ok(list)) => {
                self.active_job = None;
                let uploaded = list.iter().filter(|p| p.uploaded_to_server).count();
                let dir = self.current_cfg().proxy_dir;
                self.local_proxies = proxy::list_local_proxies(&dir);
                self.notice = Some(Notice::Info(format!(
                    "Generated {} local proxy file(s) in {} ({uploaded} uploaded to server)",
                    list.len(),
                    dir.display()
                )));
                self.last_generated = list;
                self.refresh_snapshot(cx);
            }
            BgEvent::ProxiesGenerated(Err(e)) => {
                self.active_job = None;
                self.notice = Some(Notice::Error(format!("Proxy generation failed: {e}")));
            }
            BgEvent::ProjectSynced(Ok(report)) => {
                self.active_job = None;
                self.local_proxies = proxy::list_local_proxies(&self.current_cfg().proxy_dir);
                self.notice = Some(Notice::Info(format!(
                    "Project '{}' synced to {} ({} downloaded, {} generated locally, {} already present)",
                    report.project,
                    report.out_dir.display(),
                    report.downloaded,
                    report.generated,
                    report.skipped_existing
                )));
                self.refresh_snapshot(cx);
            }
            BgEvent::ProjectSynced(Err(e)) => {
                self.active_job = None;
                self.notice = Some(Notice::Error(format!("Project proxy sync failed: {e}")));
            }
            BgEvent::CheckoutDone(Ok(report)) => {
                use std::fmt::Write as _;
                self.active_job = None;
                self.local_proxies.clone_from(&report.items);
                let mut msg = format!(
                    "Checked out {} proxy file(s) ({} already up to date) into {}",
                    report.downloaded,
                    report.skipped_existing,
                    report.out_dir.display()
                );
                if !report.missing.is_empty() {
                    let _ = write!(
                        msg,
                        " — {} clip(s) do not have a server proxy yet (use Generate Local Proxy)",
                        report.missing.len()
                    );
                }
                self.notice = Some(Notice::Info(msg));
                self.last_checkout = Some(report);
            }
            BgEvent::CheckoutDone(Err(e)) => {
                self.active_job = None;
                self.notice = Some(Notice::Error(format!("Checkout failed: {e}")));
            }
            BgEvent::ProxySwitched(Ok(rep)) => {
                use std::fmt::Write as _;
                self.active_job = None;
                self.local_proxies = proxy::list_local_proxies(&rep.out_dir);
                let mut msg = format!(
                    "Switched proxies to {} ({} updated, {} unchanged)",
                    rep.target.label(),
                    rep.switched,
                    rep.unchanged
                );
                if rep.projects_updated > 0 {
                    let _ = write!(
                        msg,
                        " · {} project(s) updated ({} transform(s) rescaled)",
                        rep.projects_updated, rep.transforms_rescaled
                    );
                }
                if !rep.missing.is_empty() {
                    let _ = write!(msg, " · {} missing on server", rep.missing.len());
                }
                self.notice = Some(Notice::Info(msg));
            }
            BgEvent::ProxySwitched(Err(e)) => {
                self.active_job = None;
                self.notice = Some(Notice::Error(format!("Proxy switch failed: {e}")));
            }
            BgEvent::BenchmarkDone(res) => {
                self.active_job = None;
                match *res {
                    Ok(report) => {
                        let summary = format!(
                            "Benchmark finished in {:.1}s — recommended {} ({})",
                            report.elapsed_ms as f64 / 1000.0,
                            report.recommended_target.label(),
                            report.recommended_spec.summary()
                        );
                        let mut cfg = self.current_cfg();
                        cfg.last_benchmark = Some(report.clone());
                        self.last_benchmark = Some(report);
                        self.save_cfg(cfg, cx);
                        self.notice = Some(Notice::Info(summary));
                    }
                    Err(e) => {
                        self.notice = Some(Notice::Error(format!("System benchmark failed: {e}")));
                    }
                }
            }
            BgEvent::ProjectSent(Ok(msg)) => {
                self.active_job = None;
                self.notice = Some(Notice::Info(msg));
                self.refresh_snapshot(cx);
            }
            BgEvent::ProjectSent(Err(e)) => {
                self.active_job = None;
                self.notice = Some(Notice::Error(format!("Project refused: {e}")));
            }
            BgEvent::RenderDownloaded(Ok(msg)) => {
                self.active_job = None;
                self.notice = Some(Notice::Info(msg));
            }
            BgEvent::RenderDownloaded(Err(e)) => {
                self.active_job = None;
                self.notice = Some(Notice::Error(format!("Download failed: {e}")));
            }
            BgEvent::EnrollRedeemed(Ok((msg, next_cfg))) => {
                self.active_job = None;
                let url = next_cfg.server_url.clone();
                self.save_cfg(next_cfg, cx);
                self.server_url_input
                    .update(cx, |inp, cx| inp.set_value(url, cx));
                self.enroll_uri_input
                    .update(cx, |inp, cx| inp.set_value("", cx));
                self.notice = Some(Notice::Info(msg));
                self.refresh_snapshot(cx);
            }
            BgEvent::EnrollRedeemed(Err(e)) => {
                self.active_job = None;
                self.notice = Some(Notice::Error(format!("Enrollment failed: {e}")));
            }
            BgEvent::TokenCreated(Ok(uri)) => {
                self.active_job = None;
                cx.write_to_clipboard(ClipboardItem::new_string(uri.clone()));
                self.minted_uri = Some(uri);
                self.notice = Some(Notice::Info(
                    "Created single-use pairing URI (valid 10 min) and copied to clipboard".into(),
                ));
            }
            BgEvent::TokenCreated(Err(e)) => {
                self.active_job = None;
                self.notice = Some(Notice::Error(format!("Could not mint pairing token: {e}")));
            }
        }
    }

    pub fn refresh_snapshot(&mut self, cx: &mut Context<Self>) {
        self.loading_snapshot = true;
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .and_then(|s| s.snapshot())
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::Snapshot(Box::new(res)));
        });
        cx.notify();
    }

    pub fn refresh_cards(&mut self, cx: &mut Context<Self>) {
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let res = cards::list_cards().map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::Cards(res));
        });
        cx.notify();
    }

    pub fn refresh_local_proxies(&mut self, cx: &mut Context<Self>) {
        self.local_proxies = proxy::list_local_proxies(&self.current_cfg().proxy_dir);
        cx.notify();
    }

    pub fn ensure_thumb(&mut self, cid: ContentId) {
        if self.thumbs.contains_key(&cid) || self.thumbs_in_flight.contains(&cid) {
            return;
        }
        self.thumbs_in_flight.insert(cid);
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let img = Session::connect(cfg)
                .ok()
                .and_then(|s| s.fetch_thumb(cid).ok())
                .and_then(|bytes| decode_gpui_image(&bytes));
            let _ = tx.send(BgEvent::Thumb(cid, img));
        });
    }

    pub fn ensure_sprite(&mut self, cid: ContentId) {
        if self.sprites.contains_key(&cid) || self.sprites_in_flight.contains(&cid) {
            return;
        }
        self.sprites_in_flight.insert(cid);
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let Ok(session) = Session::connect(cfg) else {
                let _ = tx.send(BgEvent::Sprite(cid, None));
                return;
            };
            let mut got_any = false;
            let tx_stream = tx.clone();
            let stream_res = session.stream_scrub_frames(cid, 240, 20, |idx, total, jpeg| {
                if let Some(img) = decode_gpui_image(&jpeg) {
                    got_any = true;
                    let _ = tx_stream.send(BgEvent::ScrubFrame(cid, idx, total, img));
                }
            });
            if stream_res.is_ok() && got_any {
                let _ = tx.send(BgEvent::Sprite(cid, None));
                return;
            }
            // Fallback to single contact sheet if streaming endpoint is unavailable on an older server.
            let sprite = session
                .fetch_sprite(cid, 240, 20)
                .ok()
                .and_then(|sheet| decode_sprite_sheet(&sheet));
            let _ = tx.send(BgEvent::Sprite(cid, sprite));
        });
    }

    pub fn set_clip_hover(
        &mut self,
        cid: ContentId,
        hovered: bool,
        duration_s: Option<f64>,
        cx: &mut Context<Self>,
    ) {
        if hovered {
            if self.hover_scrub.as_ref().is_some_and(|h| h.cid == cid) {
                return;
            }
            self.hover_scrub = Some(HoverScrub {
                cid,
                entered_at: Instant::now(),
                active: false,
                frac: 0.0,
                duration_s,
            });
            cx.notify();
        } else if self.hover_scrub.as_ref().is_some_and(|h| h.cid == cid) {
            self.hover_scrub = None;
            cx.notify();
        }
    }

    pub fn update_clip_hover_x(&mut self, cid: ContentId, mouse_x: Pixels, cx: &mut Context<Self>) {
        let Some(bounds) = self
            .thumb_bounds
            .borrow()
            .get(&BoundsKey::CardThumb(cid))
            .copied()
        else {
            return;
        };
        let frac = x_frac(bounds, mouse_x);
        if let Some(h) = &mut self.hover_scrub
            && h.cid == cid
        {
            let changed = (h.frac - frac).abs() > 0.005;
            h.frac = frac;
            if h.active && changed {
                cx.notify();
            }
        }
    }

    pub fn select_clip(&mut self, cid: ContentId, cx: &mut Context<Self>) {
        if self.selected_clip != Some(cid) {
            self.selected_clip = Some(cid);
            self.inspector_scrub_frac = None;
            self.mark_in_s = None;
            self.mark_out_s = None;
            if self.preview_player.as_ref().is_some_and(|p| p.cid != cid) {
                self.preview_player = None;
            }
            self.ensure_thumb(cid);
            self.ensure_sprite(cid);
            self.ensure_clip_analysis(cid);
            self.ensure_clip_extras(cid, false);
            cx.notify();
        }
    }

    pub fn ensure_clip_analysis(&mut self, cid: ContentId) {
        if matches!(self.clip_analyses.get(&cid), Some(Some(_)))
            || self.analysis_in_flight.contains(&cid)
        {
            return;
        }
        let has_summary = self
            .snapshot
            .as_ref()
            .is_some_and(|s| s.analysis.of(cid).is_some());
        if !has_summary {
            return;
        }
        self.analysis_in_flight.insert(cid);
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .and_then(|s| s.fetch_clip_analysis(cid))
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::ClipAnalysis(cid, res));
        });
    }

    pub fn ensure_clip_extras(&mut self, cid: ContentId, force: bool) {
        if self.extras_in_flight.contains(&cid) {
            return;
        }
        if !force
            && self.clip_fields.contains_key(&cid)
            && self.clip_proposals.contains_key(&cid)
            && self.clip_workbench.contains_key(&cid)
        {
            return;
        }
        self.extras_in_flight.insert(cid);
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let (fields, proposals, wb) = match Session::connect(cfg) {
                Ok(s) => (
                    s.fetch_clip_fields(cid).ok(),
                    s.fetch_proposals(cid).unwrap_or_default(),
                    ClipWorkbenchExtras {
                        transcript: s.fetch_clip_transcript_typed(cid).unwrap_or_default(),
                        similar: s.fetch_clip_similar_typed(cid, 8).unwrap_or_default(),
                        chapters: s.fetch_clip_chapters_typed(cid).unwrap_or_default(),
                        markers: s.fetch_clip_markers_typed(cid).unwrap_or_default(),
                    },
                ),
                Err(_) => (None, Vec::new(), ClipWorkbenchExtras::default()),
            };
            let _ = tx.send(BgEvent::ClipExtras(cid, Box::new((fields, proposals, wb))));
        });
    }

    pub fn current_playhead_s(&self, cid: ContentId, duration_s: Option<f64>) -> f64 {
        if let Some(p) = &self.preview_player
            && p.cid == cid
        {
            return p.position_s.max(0.0);
        }
        self.inspector_scrub_frac
            .zip(duration_s)
            .map_or(0.0, |(f, d)| (f64::from(f) * d).max(0.0))
    }

    pub fn seek_preview_to_s(
        &mut self,
        cid: ContentId,
        target_s: f64,
        duration_s: Option<f64>,
        cx: &mut Context<Self>,
    ) {
        let t = target_s.max(0.0);
        if let Some(dur) = duration_s
            && dur > 0.0
        {
            #[allow(clippy::cast_possible_truncation)]
            {
                self.inspector_scrub_frac = Some((t / dur).clamp(0.0, 1.0) as f32);
            }
        }
        let muted = self.preview_player.as_ref().is_some_and(|p| p.muted);
        self.start_preview_at(cid, t, muted, cx);
    }

    pub fn queue_analyzer_for_clip(
        &mut self,
        cid: ContentId,
        analyzer: &'static str,
        cx: &mut Context<Self>,
    ) {
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .and_then(|s| s.enqueue_analysis(cid, analyzer, true))
                .map(|()| format!("Queued {analyzer} for clip"))
                .map_err(|e| format!("Could not queue {analyzer}: {e}"));
            let _ = tx.send(BgEvent::ActionDone(res, Some(cid), true));
        });
        cx.notify();
    }

    pub fn add_quick_marker(
        &mut self,
        cid: ContentId,
        duration_s: Option<f64>,
        label: &'static str,
        color: &'static str,
        cx: &mut Context<Self>,
    ) {
        let start_s = self.current_playhead_s(cid, duration_s);
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let body = serde_json::json!({
                "start_s": start_s,
                "duration_s": 0.0,
                "label": label,
                "note": "",
                "color": color,
            });
            let res = Session::connect(cfg)
                .and_then(|s| s.create_clip_marker(cid, &body))
                .map(|_| format!("Added '{label}' marker at {start_s:.1}s"))
                .map_err(|e| format!("Add marker failed: {e}"));
            let _ = tx.send(BgEvent::ActionDone(res, Some(cid), false));
        });
        cx.notify();
    }

    pub fn delete_marker(&mut self, cid: ContentId, marker_id: String, cx: &mut Context<Self>) {
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .and_then(|s| s.delete_clip_marker(cid, &marker_id))
                .map(|()| "Removed clip marker".to_owned())
                .map_err(|e| format!("Remove marker failed: {e}"));
            let _ = tx.send(BgEvent::ActionDone(res, Some(cid), false));
        });
        cx.notify();
    }

    pub fn set_mark_in(&mut self, cid: ContentId, duration_s: Option<f64>, cx: &mut Context<Self>) {
        let t = self.current_playhead_s(cid, duration_s);
        self.mark_in_s = Some(t);
        if self.mark_out_s.is_some_and(|o| o <= t) {
            self.mark_out_s = None;
        }
        cx.notify();
    }

    pub fn set_mark_out(
        &mut self,
        cid: ContentId,
        duration_s: Option<f64>,
        cx: &mut Context<Self>,
    ) {
        let t = self.current_playhead_s(cid, duration_s);
        self.mark_out_s = Some(t);
        if self.mark_in_s.is_some_and(|i| i >= t) {
            self.mark_in_s = Some(0.0);
        }
        cx.notify();
    }

    pub fn add_range_to_select(
        &mut self,
        cid: ContentId,
        start_s: f64,
        end_s: f64,
        label: String,
        cx: &mut Context<Self>,
    ) {
        let s_clamped = start_s.max(0.0);
        let e_clamped = if end_s > s_clamped + 0.1 {
            end_s
        } else {
            s_clamped + 3.0
        };
        let existing_reel = self
            .snapshot
            .as_ref()
            .and_then(|snap| snap.selects.first().cloned());
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let item = SelectItemDto {
                id: String::new(),
                content_id: cid,
                start_s: s_clamped,
                end_s: e_clamped,
                label: Some(label),
                note: None,
            };
            let res = Session::connect(cfg)
                .and_then(|s| match existing_reel {
                    Some(mut reel) => {
                        reel.items.push(item);
                        let updated = s.update_select_reel_items(&reel.id, &reel.items)?;
                        Ok(format!(
                            "Added {s_clamped:.1}s–{e_clamped:.1}s to Select reel '{}'",
                            updated.name
                        ))
                    }
                    None => {
                        let created = s.create_select_reel("Selects", &[item])?;
                        Ok(format!(
                            "Created Select reel '{}' with {s_clamped:.1}s–{e_clamped:.1}s",
                            created.name
                        ))
                    }
                })
                .map_err(|e| format!("Add to Select reel failed: {e}"));
            let _ = tx.send(BgEvent::ActionDone(res, None, true));
        });
        cx.notify();
    }

    pub fn export_select_reel(
        &mut self,
        reel_id: String,
        reel_name: String,
        fmt: &'static str,
        cx: &mut Context<Self>,
    ) {
        let cfg = self.current_cfg();
        let out_dir = cfg.proxy_dir.clone();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let ext = if fmt == "fcp7" { "xml" } else { "otio" };
            let slug: String = reel_name
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            let slug = slug.trim_matches('-');
            let base = if slug.is_empty() { "selects" } else { slug };
            let out_path = out_dir.join(format!("{base}.{ext}"));
            let res = Session::connect(cfg)
                .and_then(|s| s.export_select_bytes(&reel_id, fmt))
                .and_then(|bytes| {
                    std::fs::create_dir_all(&out_dir)?;
                    std::fs::write(&out_path, bytes)?;
                    Ok(format!("Exported timeline to {}", out_path.display()))
                })
                .map_err(|e| format!("Export failed: {e}"));
            let _ = tx.send(BgEvent::ActionDone(res, None, false));
        });
        cx.notify();
    }

    pub fn render_select_reel(
        &mut self,
        reel_id: String,
        reel_name: String,
        cx: &mut Context<Self>,
    ) {
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .and_then(|s| s.render_select_reel(&reel_id))
                .map(|_| format!("Queued full-res render for Select reel '{reel_name}'"))
                .map_err(|e| format!("Render select failed: {e}"));
            let _ = tx.send(BgEvent::ActionDone(res, None, true));
        });
        cx.notify();
    }

    pub fn delete_select_reel(
        &mut self,
        reel_id: String,
        reel_name: String,
        cx: &mut Context<Self>,
    ) {
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .and_then(|s| s.delete_select_reel(&reel_id))
                .map(|()| format!("Deleted Select reel '{reel_name}'"))
                .map_err(|e| format!("Delete select failed: {e}"));
            let _ = tx.send(BgEvent::ActionDone(res, None, true));
        });
        cx.notify();
    }

    pub fn accept_proposal(&mut self, cid: ContentId, proposal_id: String, cx: &mut Context<Self>) {
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .and_then(|s| s.accept_proposal(&proposal_id))
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::ProposalDecided(cid, res));
        });
        cx.notify();
    }

    pub fn reject_proposal(&mut self, cid: ContentId, proposal_id: String, cx: &mut Context<Self>) {
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .and_then(|s| s.reject_proposal(&proposal_id, None))
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::ProposalDecided(cid, res));
        });
        cx.notify();
    }

    pub fn set_select_lens(&mut self, lens: SelectLens, cx: &mut Context<Self>) {
        self.active_lens = lens;
        self.use_custom_scales = false;
        self.custom_filter = lens.filter();
        cx.notify();
    }

    pub fn toggle_show_custom_scales(&mut self, cx: &mut Context<Self>) {
        self.show_custom_scales = !self.show_custom_scales;
        cx.notify();
    }

    pub fn toggle_filter_by_scales(&mut self, cx: &mut Context<Self>) {
        self.filter_by_scales = !self.filter_by_scales;
        cx.notify();
    }

    pub fn toggle_sort_by_lens(&mut self, cx: &mut Context<Self>) {
        self.sort_by_lens = !self.sort_by_lens;
        cx.notify();
    }

    pub fn adjust_metric_scale(
        &mut self,
        metric: &'static str,
        delta_min: f32,
        delta_max: f32,
        toggle_invert: bool,
        cx: &mut Context<Self>,
    ) {
        let range: &mut MetricRange = match metric {
            "focus" => &mut self.custom_filter.focus,
            "exposure" => &mut self.custom_filter.exposure,
            "motion" => &mut self.custom_filter.motion,
            "shake" => &mut self.custom_filter.shake,
            "highlights" => &mut self.custom_filter.highlights,
            "shadows" => &mut self.custom_filter.shadows,
            "artifacts" => &mut self.custom_filter.artifacts,
            "analog_artifacts" => &mut self.custom_filter.analog_artifacts,
            "digital_artifacts" => &mut self.custom_filter.digital_artifacts,
            _ => return,
        };
        if delta_min != 0.0 {
            range.min = (range.min + delta_min).clamp(0.0, range.max);
        }
        if delta_max != 0.0 {
            range.max = (range.max + delta_max).clamp(range.min, 1.0);
        }
        if toggle_invert {
            range.invert = !range.invert;
        }
        self.use_custom_scales = true;
        self.filter_by_scales = true;
        cx.notify();
    }

    pub fn toggle_impacts_only(&mut self, cx: &mut Context<Self>) {
        self.custom_filter.impacts_only = !self.custom_filter.impacts_only;
        self.use_custom_scales = true;
        self.filter_by_scales = true;
        cx.notify();
    }

    pub fn reset_custom_scales(&mut self, cx: &mut Context<Self>) {
        self.custom_filter = SelectFilter {
            focus: MetricRange::new(0.0, 1.0, false),
            exposure: MetricRange::new(0.0, 1.0, false),
            motion: MetricRange::new(0.0, 1.0, false),
            shake: MetricRange::new(0.0, 1.0, false),
            highlights: MetricRange::new(0.0, 1.0, false),
            shadows: MetricRange::new(0.0, 1.0, false),
            artifacts: MetricRange::new(0.0, 1.0, false),
            analog_artifacts: MetricRange::new(0.0, 1.0, false),
            digital_artifacts: MetricRange::new(0.0, 1.0, false),
            max_clip: 1.0,
            min_duration_s: 0.5,
            handle_s: 0.5,
            impacts_only: false,
        };
        self.use_custom_scales = true;
        self.filter_by_scales = false;
        cx.notify();
    }

    pub fn run_clip_analysis(&mut self, cid: ContentId, force: bool, cx: &mut Context<Self>) {
        if self.analysis_in_flight.contains(&cid) {
            return;
        }
        self.analysis_in_flight.insert(cid);
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .and_then(|s| s.analyze_clip(cid, force))
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::ClipAnalysis(cid, res));
        });
        cx.notify();
    }

    pub fn jump_preview_to_time(
        &mut self,
        cid: ContentId,
        target_s: f64,
        duration_s: Option<f64>,
        cx: &mut Context<Self>,
    ) {
        if let Some(dur) = duration_s
            && dur > 0.0
        {
            self.inspector_scrub_frac = Some((target_s / dur).clamp(0.0, 1.0) as f32);
        }
        let muted = self.preview_player.as_ref().is_some_and(|p| p.muted);
        self.start_preview_at(cid, target_s.max(0.0), muted, cx);
    }

    pub fn set_inspector_hover(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if !hovered && self.inspector_scrub_frac.is_some() {
            self.inspector_scrub_frac = None;
            cx.notify();
        }
    }

    pub fn update_inspector_hover_x(
        &mut self,
        key: BoundsKey,
        mouse_x: Pixels,
        cx: &mut Context<Self>,
    ) {
        let Some(bounds) = self.thumb_bounds.borrow().get(&key).copied() else {
            return;
        };
        let frac = x_frac(bounds, mouse_x);
        if self
            .inspector_scrub_frac
            .is_none_or(|prev| (prev - frac).abs() > 0.004)
        {
            self.inspector_scrub_frac = Some(frac);
            cx.notify();
        }
    }

    pub fn toggle_preview_play(
        &mut self,
        cid: ContentId,
        duration_s: Option<f64>,
        cx: &mut Context<Self>,
    ) {
        if let Some(p) = &mut self.preview_player
            && p.cid == cid
        {
            if p.loading {
                return;
            }
            if let Some(player) = &p.player {
                let next_paused = !p.paused;
                player.set_paused(next_paused);
                p.paused = next_paused;
                cx.notify();
                return;
            }
            // Ended or errored: restart from current position or 0.
            let start = if duration_s.is_some_and(|d| p.position_s >= (d - 0.5).max(0.0)) {
                0.0
            } else {
                p.position_s
            };
            let muted = p.muted;
            self.start_preview_at(cid, start, muted, cx);
            return;
        }
        let start = self
            .inspector_scrub_frac
            .zip(duration_s)
            .map_or(0.0, |(f, d)| f64::from(f) * d);
        self.start_preview_at(cid, start, false, cx);
    }

    pub fn seek_preview_click(
        &mut self,
        cid: ContentId,
        mouse_x: Pixels,
        duration_s: Option<f64>,
        cx: &mut Context<Self>,
    ) {
        let Some(bounds) = self
            .thumb_bounds
            .borrow()
            .get(&BoundsKey::InspectorTimeline)
            .copied()
        else {
            return;
        };
        let frac = x_frac(bounds, mouse_x);
        self.inspector_scrub_frac = Some(frac);
        if let Some(dur) = duration_s {
            let target_s = f64::from(frac) * dur;
            let muted = self.preview_player.as_ref().is_some_and(|p| p.muted);
            self.start_preview_at(cid, target_s, muted, cx);
        } else {
            cx.notify();
        }
    }

    fn start_preview_at(
        &mut self,
        cid: ContentId,
        start_s: f64,
        muted: bool,
        cx: &mut Context<Self>,
    ) {
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let generation = self.preview_gen;
        let prev_frame = self
            .preview_player
            .as_ref()
            .filter(|p| p.cid == cid)
            .and_then(|p| p.frame.clone());
        let local_proxy = self
            .local_proxies
            .iter()
            .find(|p| p.content == Some(cid))
            .map(|p| p.path.clone());
        self.preview_player = Some(ActivePreview {
            cid,
            generation,
            player: None,
            loading: true,
            paused: false,
            muted,
            frame: prev_frame,
            frame_seq: 0,
            position_s: start_s.max(0.0),
            error: None,
            source_label: if local_proxy.is_some() {
                "Local proxy"
            } else {
                "Live 480p"
            },
        });
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let res = player::start_clip_preview(cfg, cid, local_proxy, start_s, 560, muted)
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::PreviewStarted(cid, generation, res));
        });
        cx.notify();
    }

    pub fn toggle_preview_mute(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.preview_player {
            p.muted = !p.muted;
            if let Some(player) = &p.player {
                player.set_muted(p.muted);
            }
            cx.notify();
        }
    }

    pub fn stop_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview_player.take().is_some() {
            cx.notify();
        }
    }

    pub fn open_clip_in_web(&mut self, cid: ContentId, cx: &mut Context<Self>) {
        let base = self.current_cfg().server_url;
        let url = format!("{}/review/{cid}", base.trim_end_matches('/'));
        if let Err(e) = open::that(&url) {
            self.notice = Some(Notice::Error(format!("Could not open {url}: {e}")));
            cx.notify();
        }
    }

    // ---- File & folder pickers ----

    pub fn pick_upload_files(&mut self, cx: &mut Context<Self>) {
        if let Some(files) = rfd::FileDialog::new()
            .set_title("Select footage files to upload")
            .pick_files()
        {
            self.add_staged_paths(files, cx);
        }
    }

    pub fn pick_upload_folder(&mut self, cx: &mut Context<Self>) {
        if let Some(dir) = rfd::FileDialog::new()
            .set_title("Select folder or card root to upload")
            .pick_folder()
        {
            self.add_staged_paths(vec![dir], cx);
        }
    }

    pub fn add_staged_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        for p in paths {
            if !self.staged_paths.contains(&p) {
                self.staged_proxy_paths.insert(p.clone());
                self.staged_paths.push(p);
            }
        }
        cx.notify();
    }

    pub fn toggle_staged_proxy_path(&mut self, path: &PathBuf, cx: &mut Context<Self>) {
        if !self.staged_proxy_paths.remove(path) {
            self.staged_proxy_paths.insert(path.clone());
        }
        cx.notify();
    }

    pub fn start_upload(&mut self, cx: &mut Context<Self>) {
        if self.active_job.is_some() || self.staged_paths.is_empty() {
            return;
        }
        let cfg = self.current_cfg();
        let paths = self.staged_paths.clone();
        let label_text = self.upload_label.read(cx).value().trim().to_owned();
        let label = (!label_text.is_empty()).then_some(label_text);
        let tags = parse_tag_list(self.upload_tags.read(cx).value());
        let selected_proxy_paths: Vec<PathBuf> = self
            .staged_paths
            .iter()
            .filter(|p| self.staged_proxy_paths.contains(*p))
            .cloned()
            .collect();
        let also_proxy =
            (self.upload_also_proxy && !selected_proxy_paths.is_empty()).then(|| LocalProxyPlan {
                out_dir: cfg.proxy_dir.clone(),
                recipe: self.proxy_recipe.clone(),
                upload_to_server: self.upload_local_proxies,
                only_paths: Some(selected_proxy_paths),
            });
        let tx = self.bg_tx.clone();
        self.active_job = Some(ActiveJob {
            title: "Verified Ingest".into(),
            stage: "Starting".into(),
            detail: format!("{} selected path(s)", paths.len()),
            done: 0,
            total: paths.len(),
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|session| {
                    ingest_local_paths(
                        &session,
                        &paths,
                        label,
                        &tags,
                        also_proxy.as_ref(),
                        |p: IngestProgress| {
                            let _ = tx.send(BgEvent::JobProgress(ActiveJob {
                                title: "Verified Ingest".into(),
                                stage: format!("{:?}", p.phase),
                                detail: if p.current_file.is_empty() {
                                    p.message
                                } else {
                                    format!("{} — {}", p.message, p.current_file)
                                },
                                done: p.files_done,
                                total: p.files_total.max(1),
                            }));
                        },
                    )
                    .map_err(|e| e.to_string())
                });
            let _ = tx.send(BgEvent::IngestDone(res));
        });
        cx.notify();
    }

    // ---- SD Card actions ----

    pub fn check_card(&mut self, card: CardInfo, cx: &mut Context<Self>) {
        if self.active_job.is_some() {
            return;
        }
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        let title = format!("Checking {}", card.display_name());
        self.active_job = Some(ActiveJob {
            title: title.clone(),
            stage: "Mounting read-only".into(),
            detail: card.device.clone(),
            done: 0,
            total: 1,
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|session| {
                    cards::check_card(&session, &card, |done, total, file| {
                        let _ = tx.send(BgEvent::JobProgress(ActiveJob {
                            title: title.clone(),
                            stage: "Hashing & checking custody".into(),
                            detail: file,
                            done,
                            total: total.max(1),
                        }));
                    })
                    .map_err(|e| e.to_string())
                });
            let _ = tx.send(BgEvent::CardCheckDone(res));
        });
        cx.notify();
    }

    pub fn ingest_card(&mut self, card: CardInfo, cx: &mut Context<Self>) {
        if self.active_job.is_some() {
            return;
        }
        let cfg = self.current_cfg();
        let also_proxy = self.card_also_proxy.then(|| LocalProxyPlan {
            out_dir: cfg.proxy_dir.clone(),
            recipe: self.proxy_recipe.clone(),
            upload_to_server: self.upload_local_proxies,
            only_paths: None,
        });
        let tags = parse_tag_list(self.upload_tags.read(cx).value());
        let tx = self.bg_tx.clone();
        let title = format!("Ingesting {}", card.display_name());
        self.active_job = Some(ActiveJob {
            title: title.clone(),
            stage: "Mounting read-only".into(),
            detail: card.device.clone(),
            done: 0,
            total: 1,
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|session| {
                    cards::ingest_card(&session, &card, &tags, also_proxy.as_ref(), |p| {
                        let _ = tx.send(BgEvent::JobProgress(ActiveJob {
                            title: title.clone(),
                            stage: format!("{:?}", p.phase),
                            detail: if p.current_file.is_empty() {
                                p.message
                            } else {
                                format!("{} — {}", p.message, p.current_file)
                            },
                            done: p.files_done,
                            total: p.files_total.max(1),
                        }));
                    })
                    .map_err(|e| e.to_string())
                });
            let _ = tx.send(BgEvent::IngestDone(res));
        });
        cx.notify();
    }

    pub fn eject_card(&mut self, card: CardInfo, cx: &mut Context<Self>) {
        let tx = self.bg_tx.clone();
        let name = card.display_name();
        std::thread::spawn(move || {
            let res = cards::eject_card(&card)
                .map(|()| name)
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::CardEjectDone(res));
        });
        cx.notify();
    }

    // ---- Proxy & Edit actions ----

    pub fn pick_proxy_dir(&mut self, cx: &mut Context<Self>) {
        let mut cfg = self.current_cfg();
        if let Some(dir) = rfd::FileDialog::new()
            .set_title("Choose local editing proxy folder")
            .set_directory(&cfg.proxy_dir)
            .pick_folder()
        {
            cfg.proxy_dir = dir;
            self.save_cfg(cfg, cx);
        }
    }

    pub fn open_proxy_dir(&mut self, cx: &mut Context<Self>) {
        let dir = self.current_cfg().proxy_dir;
        let _ = std::fs::create_dir_all(&dir);
        if let Err(e) = open::that(&dir) {
            self.notice = Some(Notice::Error(format!(
                "Could not open {}: {e}",
                dir.display()
            )));
            cx.notify();
        }
    }

    #[must_use]
    pub fn proxy_spec(&self) -> ProxySpec {
        ProxySpec::from_recipe_name(&self.proxy_recipe).unwrap_or_default()
    }

    pub fn set_proxy_mode(&mut self, mode: ProxySelectionMode, cx: &mut Context<Self>) {
        self.proxy_selection_mode = mode;
        self.proxy_adjust_note = None;
        let mut cfg = self.current_cfg();
        cfg.proxy_selection_mode = mode;
        self.save_cfg(cfg, cx);
    }

    pub fn set_proxy_target(&mut self, target: ProxyTarget, cx: &mut Context<Self>) {
        self.proxy_target = target;
        let mut cfg = self.current_cfg();
        cfg.proxy_target = target;
        if let ProxyTarget::Fixed(scale) = target {
            let mut spec = self.proxy_spec();
            spec.scale = scale;
            let recipe = spec.recipe_name().to_owned();
            self.proxy_recipe.clone_from(&recipe);
            cfg.proxy_recipe = recipe;
        }
        self.save_cfg(cfg, cx);
    }

    pub fn set_recipe(&mut self, recipe: String, cx: &mut Context<Self>) {
        self.proxy_adjust_note = None;
        self.apply_recipe(recipe, cx);
    }

    fn apply_recipe(&mut self, recipe: String, cx: &mut Context<Self>) {
        self.proxy_recipe.clone_from(&recipe);
        let mut cfg = self.current_cfg();
        cfg.proxy_recipe = recipe;
        self.save_cfg(cfg, cx);
    }

    pub fn set_proxy_scale(&mut self, scale: ProxyScale, cx: &mut Context<Self>) {
        let mut spec = self.proxy_spec();
        self.proxy_adjust_note = spec.set_scale(scale).map(str::to_owned);
        self.proxy_target = ProxyTarget::Fixed(scale);
        let mut cfg = self.current_cfg();
        cfg.proxy_target = self.proxy_target;
        let recipe = spec.recipe_name().to_owned();
        self.proxy_recipe.clone_from(&recipe);
        cfg.proxy_recipe = recipe;
        self.save_cfg(cfg, cx);
    }

    pub fn run_system_benchmark(&mut self, cx: &mut Context<Self>) {
        if self.active_job.is_some() {
            return;
        }
        let tx = self.bg_tx.clone();
        self.active_job = Some(ActiveJob {
            title: "Benchmarking System".into(),
            stage: "Measuring H.264 / ProRes decode & scrub latency".into(),
            detail: "Takes ~2–4 seconds…".into(),
            done: 0,
            total: 1,
        });
        std::thread::spawn(move || {
            let res = proxy::run_system_benchmark().map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::BenchmarkDone(Box::new(res)));
        });
        cx.notify();
    }

    pub fn apply_benchmark_recommendation(&mut self, cx: &mut Context<Self>) {
        let Some(bench) = self.last_benchmark.clone() else {
            return;
        };
        let recipe = bench.recommended_spec.recipe_name().to_owned();
        self.proxy_target = bench.recommended_target;
        self.proxy_recipe.clone_from(&recipe);
        self.proxy_adjust_note = None;
        let mut cfg = self.current_cfg();
        cfg.proxy_target = bench.recommended_target;
        cfg.proxy_recipe = recipe;
        self.save_cfg(cfg, cx);
        self.notice = Some(Notice::Info(format!(
            "Applied recommended proxy settings: {} · {}",
            bench.recommended_target.label(),
            bench.recommended_spec.summary()
        )));
        cx.notify();
    }

    pub fn switch_local_proxy_quality(&mut self, generate_missing: bool, cx: &mut Context<Self>) {
        if self.active_job.is_some() {
            return;
        }
        let cfg = self.current_cfg();
        let out_dir = cfg.proxy_dir.clone();
        let target = self.proxy_target;
        let base_spec = self.proxy_spec();
        let upload = self.upload_local_proxies;
        let tx = self.bg_tx.clone();
        let count = self.local_proxies.len().max(1);
        self.active_job = Some(ActiveJob {
            title: format!("Switching Proxy Quality ({})", target.label()),
            stage: "Checking server & rescaling project files".into(),
            detail: out_dir.display().to_string(),
            done: 0,
            total: count,
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|s| {
                    proxy::switch_proxy_quality(
                        &s,
                        &out_dir,
                        target,
                        base_spec,
                        &[],
                        generate_missing,
                        upload,
                        |pp| {
                            let _ = tx.send(BgEvent::JobProgress(ActiveJob {
                                title: format!("Switching Proxy Quality ({})", target.label()),
                                stage: pp.stage,
                                detail: pp.current,
                                done: pp.done,
                                total: pp.total.max(1),
                            }));
                        },
                    )
                    .map_err(|e| e.to_string())
                });
            let _ = tx.send(BgEvent::ProxySwitched(res));
        });
        cx.notify();
    }

    pub fn set_proxy_codec(&mut self, codec: ProxyCodec, cx: &mut Context<Self>) {
        let mut spec = self.proxy_spec();
        self.proxy_adjust_note = spec.set_codec(codec).map(str::to_owned);
        self.apply_recipe(spec.recipe_name().to_owned(), cx);
    }

    pub fn set_proxy_gop(&mut self, gop: ProxyGop, cx: &mut Context<Self>) {
        let mut spec = self.proxy_spec();
        self.proxy_adjust_note = spec.set_gop(gop).map(str::to_owned);
        self.apply_recipe(spec.recipe_name().to_owned(), cx);
    }

    pub fn set_proxy_color(&mut self, color: ProxyColor, cx: &mut Context<Self>) {
        let mut spec = self.proxy_spec();
        self.proxy_adjust_note = spec.set_color(color).map(str::to_owned);
        self.apply_recipe(spec.recipe_name().to_owned(), cx);
    }

    pub fn toggle_upload_local_proxies(&mut self, cx: &mut Context<Self>) {
        self.upload_local_proxies = !self.upload_local_proxies;
        let mut cfg = self.current_cfg();
        cfg.upload_local_proxies = self.upload_local_proxies;
        self.save_cfg(cfg, cx);
    }

    pub fn pick_and_generate_local_proxies(&mut self, cx: &mut Context<Self>) {
        if self.active_job.is_some() {
            return;
        }
        let Some(files) = rfd::FileDialog::new()
            .set_title("Select local video files to generate proxies for")
            .pick_files()
        else {
            return;
        };
        self.generate_local_proxies_for_files(files, cx);
    }

    pub fn generate_local_proxies_for_files(
        &mut self,
        files: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.active_job.is_some() || files.is_empty() {
            return;
        }
        let cfg = self.current_cfg();
        let out_dir = cfg.proxy_dir.clone();
        let target = self.proxy_target;
        let recipe = self.proxy_recipe.clone();
        let upload = self.upload_local_proxies;
        let tx = self.bg_tx.clone();
        self.active_job = Some(ActiveJob {
            title: "Generating Local Proxies".into(),
            stage: "Preparing".into(),
            detail: format!("{} file(s) → {} ({})", files.len(), target.label(), recipe),
            done: 0,
            total: files.len(),
        });
        std::thread::spawn(move || {
            let session = Session::connect(cfg).ok();
            let res = proxy::generate_for_local_files_with_target(
                session.as_ref(),
                &files,
                &out_dir,
                Some(target),
                &recipe,
                upload,
                |pp: ProxyProgress| {
                    let _ = tx.send(BgEvent::JobProgress(ActiveJob {
                        title: "Generating Local Proxies".into(),
                        stage: pp.stage,
                        detail: pp.current,
                        done: pp.done,
                        total: pp.total.max(1),
                    }));
                },
            )
            .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::ProxiesGenerated(res));
        });
        cx.notify();
    }

    pub fn toggle_clip_selected(&mut self, cid: ContentId, cx: &mut Context<Self>) {
        if !self.selected_clips.remove(&cid) {
            self.selected_clips.insert(cid);
        }
        cx.notify();
    }

    pub fn select_clips(&mut self, cids: Vec<ContentId>, cx: &mut Context<Self>) {
        self.selected_clips.extend(cids);
        cx.notify();
    }

    pub fn clear_clip_selection(&mut self, cx: &mut Context<Self>) {
        self.selected_clips.clear();
        cx.notify();
    }

    pub fn add_input_tag_to_selection(&mut self, cx: &mut Context<Self>) {
        let tags = parse_tag_list(self.project_tag_input.read(cx).value());
        if tags.is_empty() {
            return;
        }
        let targets: Vec<ContentId> = if !self.selected_clips.is_empty() {
            self.selected_clips.iter().copied().collect()
        } else if let Some(cid) = self.selected_clip {
            vec![cid]
        } else {
            return;
        };
        self.project_tag_input
            .update(cx, |inp, cx| inp.set_value("", cx));
        self.mutate_tags(targets, tags, Vec::new(), cx);
    }

    pub fn mutate_tags(
        &mut self,
        contents: Vec<ContentId>,
        add: Vec<String>,
        remove: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if contents.is_empty() || (add.is_empty() && remove.is_empty()) {
            return;
        }
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        let summary = if add.is_empty() {
            format!(
                "Removed {} from {} clip(s)",
                remove.join(", "),
                contents.len()
            )
        } else {
            format!(
                "Added {} clip(s) to project(s): {}",
                contents.len(),
                add.join(", ")
            )
        };
        let change = TagChange {
            contents,
            add,
            remove,
        };
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .and_then(|s| s.update_tags(&change))
                .map(|idx| (idx, summary))
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::TagsUpdated(res));
        });
        cx.notify();
    }

    pub fn generate_local_proxies_for_clips(
        &mut self,
        clips: Vec<(ContentId, String)>,
        out_subdir: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.active_job.is_some() || clips.is_empty() {
            return;
        }
        let cfg = self.current_cfg();
        let out_dir = match out_subdir {
            Some(sub) => cfg.proxy_dir.join(sub.replace(['/', ':'], "-")),
            None => cfg.proxy_dir.clone(),
        };
        let target = self.proxy_target;
        let recipe = self.proxy_recipe.clone();
        let upload = self.upload_local_proxies;
        let tx = self.bg_tx.clone();
        let count = clips.len();
        self.active_job = Some(ActiveJob {
            title: format!("Generating {count} Local Proxy File(s)"),
            stage: "Preparing".into(),
            detail: format!("{} · {}", target.label(), recipe),
            done: 0,
            total: count,
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|s| {
                    proxy::generate_for_archived_clips_with_target(
                        &s,
                        &clips,
                        &out_dir,
                        Some(target),
                        &recipe,
                        upload,
                        |pp| {
                            let _ = tx.send(BgEvent::JobProgress(ActiveJob {
                                title: format!("Generating {count} Local Proxy File(s)"),
                                stage: pp.stage,
                                detail: pp.current,
                                done: pp.done,
                                total: pp.total.max(1),
                            }));
                        },
                    )
                    .map_err(|e| e.to_string())
                });
            let _ = tx.send(BgEvent::ProxiesGenerated(res));
        });
        cx.notify();
    }

    pub fn sync_project_proxies_locally(
        &mut self,
        project_tag: String,
        generate_missing: bool,
        cx: &mut Context<Self>,
    ) {
        if self.active_job.is_some() {
            return;
        }
        let Some(snap) = &self.snapshot else {
            return;
        };
        let Some(tag_summary) = snap.tags.tags.iter().find(|t| t.tag == project_tag) else {
            return;
        };
        let clips_by_id: HashMap<ContentId, String> = snap
            .clips
            .iter()
            .map(|c| (c.id, c.primary.clone()))
            .collect();
        let clips: Vec<(ContentId, String)> = tag_summary
            .contents
            .iter()
            .filter_map(|cid| clips_by_id.get(cid).map(|p| (*cid, p.clone())))
            .collect();
        if clips.is_empty() {
            self.notice = Some(Notice::Info(format!(
                "Project '{project_tag}' has no media clips yet."
            )));
            cx.notify();
            return;
        }
        let cfg = self.current_cfg();
        let out_dir = cfg.proxy_dir.join(project_tag.replace(['/', ':'], "-"));
        let target = self.proxy_target;
        let recipe = self.proxy_recipe.clone();
        let upload = self.upload_local_proxies;
        let tx = self.bg_tx.clone();
        let total = clips.len();
        let proj_title = project_tag.clone();
        self.active_job = Some(ActiveJob {
            title: format!("Loading Project '{proj_title}'"),
            stage: "Checking server proxies".into(),
            detail: format!("{total} clip(s) · {}", target.label()),
            done: 0,
            total,
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|s| {
                    proxy::sync_project_proxies_with_target(
                        &s,
                        &project_tag,
                        &clips,
                        &out_dir,
                        Some(target),
                        &recipe,
                        generate_missing,
                        upload,
                        |pp| {
                            let _ = tx.send(BgEvent::JobProgress(ActiveJob {
                                title: format!("Loading Project '{proj_title}'"),
                                stage: pp.stage,
                                detail: pp.current,
                                done: pp.done,
                                total: pp.total.max(1),
                            }));
                        },
                    )
                    .map_err(|e| e.to_string())
                });
            let _ = tx.send(BgEvent::ProjectSynced(res));
        });
        cx.notify();
    }

    pub fn generate_local_proxy_for_clip(
        &mut self,
        cid: ContentId,
        original: String,
        cx: &mut Context<Self>,
    ) {
        if self.active_job.is_some() {
            return;
        }
        let cfg = self.current_cfg();
        let out_dir = cfg.proxy_dir.clone();
        let target = self.proxy_target;
        let recipe = self.proxy_recipe.clone();
        let upload = self.upload_local_proxies;
        let tx = self.bg_tx.clone();
        self.active_job = Some(ActiveJob {
            title: "Local Proxy from Archive".into(),
            stage: "Downloading original".into(),
            detail: original.clone(),
            done: 0,
            total: 1,
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|s| {
                    proxy::generate_for_archived_clip_with_target(
                        &s,
                        cid,
                        &original,
                        &out_dir,
                        Some(target),
                        &recipe,
                        upload,
                        |pp| {
                            let _ = tx.send(BgEvent::JobProgress(ActiveJob {
                                title: "Local Proxy from Archive".into(),
                                stage: pp.stage,
                                detail: pp.current,
                                done: pp.done,
                                total: pp.total.max(1),
                            }));
                        },
                    )
                    .map(|one| vec![one])
                    .map_err(|e| e.to_string())
                });
            let _ = tx.send(BgEvent::ProxiesGenerated(res));
        });
        cx.notify();
    }

    pub fn checkout_contents(&mut self, contents: Vec<ContentId>, cx: &mut Context<Self>) {
        if self.active_job.is_some() || contents.is_empty() {
            return;
        }
        let cfg = self.current_cfg();
        let out_dir = cfg.proxy_dir.clone();
        let target = self.proxy_target;
        let recipes = vec![
            self.proxy_recipe.clone(),
            "h264-intra-quarter".into(),
            "h264-intra-half".into(),
            "h264-gop12-half".into(),
            "h264-gop12-quarter".into(),
        ];
        let tx = self.bg_tx.clone();
        self.active_job = Some(ActiveJob {
            title: "Checking Out Proxies".into(),
            stage: "Querying server".into(),
            detail: format!("{} clip(s) · {}", contents.len(), target.label()),
            done: 0,
            total: contents.len(),
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|s| {
                    proxy::checkout_from_server_with_target(
                        &s,
                        &contents,
                        &out_dir,
                        Some(target),
                        &recipes,
                        |pp| {
                            let _ = tx.send(BgEvent::JobProgress(ActiveJob {
                                title: "Checking Out Proxies".into(),
                                stage: pp.stage,
                                detail: pp.current,
                                done: pp.done,
                                total: pp.total.max(1),
                            }));
                        },
                    )
                    .map_err(|e| e.to_string())
                });
            let _ = tx.send(BgEvent::CheckoutDone(res));
        });
        cx.notify();
    }

    pub fn pick_and_send_project(&mut self, cx: &mut Context<Self>) {
        if self.active_job.is_some() {
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .set_title("Select timeline export (.otio, .xml, .edl)")
            .add_filter("Timeline", &["otio", "xml", "edl"])
            .pick_file()
        else {
            return;
        };
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        self.active_job = Some(ActiveJob {
            title: "Sending Timeline".into(),
            stage: "Resolving originals".into(),
            detail: path.display().to_string(),
            done: 0,
            total: 1,
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|s| {
                    let sent = s
                        .send_project(&path, None, Some(25.0))
                        .map_err(|e| e.to_string())?;
                    Ok(format!(
                        "{}: {} originals resolved — queued for render on g0",
                        sent.name,
                        sent.assets.len()
                    ))
                });
            let _ = tx.send(BgEvent::ProjectSent(res));
        });
        cx.notify();
    }

    pub fn download_render(&mut self, project: ContentId, name: String, cx: &mut Context<Self>) {
        if self.active_job.is_some() {
            return;
        }
        let Some(dest) = rfd::FileDialog::new()
            .set_title("Save rendered video")
            .set_file_name(format!("{name}.mov"))
            .save_file()
        else {
            return;
        };
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        self.active_job = Some(ActiveJob {
            title: "Downloading Render".into(),
            stage: "Fetching".into(),
            detail: dest.display().to_string(),
            done: 0,
            total: 1,
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|s| {
                    let bytes = s
                        .download_render(project, &dest)
                        .map_err(|e| e.to_string())?;
                    Ok(format!(
                        "Saved render to {} ({})",
                        dest.display(),
                        crate::theme::fmt_bytes(bytes)
                    ))
                });
            let _ = tx.send(BgEvent::RenderDownloaded(res));
        });
        cx.notify();
    }

    // ---- Settings & Enrollment actions ----

    pub fn save_server_settings(&mut self, cx: &mut Context<Self>) {
        let mut cfg = self.current_cfg();
        let url = self.server_url_input.read(cx).value().trim().to_owned();
        let direct = self.direct_server_input.read(cx).value().trim().to_owned();
        if !url.is_empty() {
            cfg.server_url = url;
        }
        if !direct.is_empty() {
            cfg.direct_server_url = direct;
        }
        self.save_cfg(cfg, cx);
        self.notice = Some(Notice::Info(
            "Saved connection settings — reconnecting…".into(),
        ));
        self.refresh_snapshot(cx);
    }

    pub fn switch_to_https_proxy(&mut self, cx: &mut Context<Self>) {
        let mut cfg = self.current_cfg();
        cfg.auth = AuthMode::HttpsProxy;
        cfg.server_url = "https://tape.erik.gdn".into();
        self.server_url_input
            .update(cx, |inp, cx| inp.set_value("https://tape.erik.gdn", cx));
        self.save_cfg(cfg, cx);
        self.notice = Some(Notice::Info(
            "Switched to HTTPS proxy (https://tape.erik.gdn)".into(),
        ));
        self.refresh_snapshot(cx);
    }

    pub fn redeem_enrollment(&mut self, cx: &mut Context<Self>) {
        if self.active_job.is_some() {
            return;
        }
        let uri = self.enroll_uri_input.read(cx).value().trim().to_owned();
        if uri.is_empty() {
            self.notice = Some(Notice::Error(
                "Paste a tapelib-enroll://v1/… pairing URI first".into(),
            ));
            cx.notify();
            return;
        }
        let cfg = self.current_cfg();
        let tx = self.bg_tx.clone();
        self.active_job = Some(ActiveJob {
            title: "mTLS Device Enrollment".into(),
            stage: "Generating local P-256 keypair & CSR".into(),
            detail: "Private key stays on this machine; CA pinned by SHA-256".into(),
            done: 0,
            total: 1,
        });
        std::thread::spawn(move || {
            let res = Session::enroll_from_uri(&uri, cfg)
                .map(|(enrolled, next_cfg)| {
                    (
                        format!(
                            "Enrolled {:?}:{} for {} (certs saved in {})",
                            enrolled.role,
                            enrolled.name,
                            enrolled.server,
                            enrolled.tls_dir.display()
                        ),
                        next_cfg,
                    )
                })
                .map_err(|e| e.to_string());
            let _ = tx.send(BgEvent::EnrollRedeemed(res));
        });
        cx.notify();
    }

    pub fn mint_enrollment_token(&mut self, cx: &mut Context<Self>) {
        if self.active_job.is_some() {
            return;
        }
        let name = self.mint_name_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.notice = Some(Notice::Error("Enter a device name to pair".into()));
            cx.notify();
            return;
        }
        let cfg = self.current_cfg();
        let role = self.mint_role;
        let direct = self.direct_server_input.read(cx).value().trim().to_owned();
        let enroll_url = matches!(cfg.auth, AuthMode::HttpsProxy).then(|| cfg.server_url.clone());
        let tx = self.bg_tx.clone();
        self.active_job = Some(ActiveJob {
            title: "Minting Pairing Token".into(),
            stage: "Requesting single-use token".into(),
            detail: name.clone(),
            done: 0,
            total: 1,
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|s| {
                    s.create_enrollment_token(&name, role, &direct, enroll_url, 600)
                        .map(|r| r.uri)
                        .map_err(|e| e.to_string())
                });
            let _ = tx.send(BgEvent::TokenCreated(res));
        });
        cx.notify();
    }

    fn on_external_drop(
        &mut self,
        paths: &ExternalPaths,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dropped: Vec<PathBuf> = paths.paths().to_vec();
        if dropped.is_empty() {
            return;
        }
        if self.tab == NavTab::Proxies {
            self.generate_local_proxies_for_files(dropped, cx);
        } else {
            self.tab = NavTab::Upload;
            self.add_staged_paths(dropped, cx);
        }
    }

    fn on_root_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let primary = mods.control || mods.platform;

        if primary
            && key == "c"
            && let Some(sel) = crate::selectable_text::selected_text()
        {
            cx.write_to_clipboard(ClipboardItem::new_string(sel));
            cx.stop_propagation();
            return;
        }
        if key == "escape" {
            if crate::selectable_text::clear_selection() {
                window.refresh();
                cx.stop_propagation();
                return;
            }
            if self.notice.is_some() {
                self.notice = None;
                cx.notify();
                cx.stop_propagation();
                return;
            }
        }
        if (primary && key == "r") || key == "f5" {
            self.refresh_snapshot(cx);
            self.refresh_cards(cx);
            self.refresh_local_proxies(cx);
            cx.stop_propagation();
            return;
        }
        if primary {
            let next = match key {
                "1" => Some(NavTab::Library),
                "2" => Some(NavTab::Upload),
                "3" => Some(NavTab::Cards),
                "4" => Some(NavTab::Proxies),
                "5" => Some(NavTab::Settings),
                _ => None,
            };
            if let Some(tab) = next {
                self.tab = tab;
                cx.notify();
                cx.stop_propagation();
            }
        }
    }
}

impl Render for TapelibApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.tab {
            NavTab::Library => views::library::render(self, cx),
            NavTab::Upload => views::upload::render(self, cx),
            NavTab::Cards => views::cards::render(self, cx),
            NavTab::Proxies => views::proxies::render(self, cx),
            NavTab::Settings => views::settings::render(self, cx),
        };

        let banner = self.notice.as_ref().map(|n| {
            let (bg, border, text) = match n {
                Notice::Info(m) => (BG_ELEVATED, LEVEL_SAFE, m.clone()),
                Notice::Error(m) => (BG_ELEVATED, LEVEL_NONE, m.clone()),
            };
            div()
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(8.0))
                .bg(c(bg))
                .border_1()
                .border_color(c(border))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(13.0))
                        .text_color(c(INK_PRIMARY))
                        .child(crate::selectable_text::selectable_text(
                            "notice-banner",
                            text,
                        )),
                )
                .child(
                    crate::theme::ghost_button("dismiss-notice", "Dismiss").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.notice = None;
                            cx.notify();
                        },
                    )),
                )
        });

        let job_bar = self.active_job.as_ref().map(|job| {
            let pct = if job.total == 0 {
                0.0
            } else {
                (job.done as f32 / job.total as f32).clamp(0.0, 1.0)
            };
            div()
                .px(px(14.0))
                .py(px(10.0))
                .rounded(px(8.0))
                .bg(c(BG_ELEVATED))
                .border_1()
                .border_color(c(BORDER_DEFAULT))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(c(INK_PRIMARY))
                                .child(format!("{} — {}", job.title, job.stage)),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(c(crate::theme::INK_SECONDARY))
                                .child(format!("{}/{}", job.done, job.total)),
                        ),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(c(crate::theme::INK_SECONDARY))
                        .child(job.detail.clone()),
                )
                .child(
                    div()
                        .h(px(4.0))
                        .w_full()
                        .rounded(px(999.0))
                        .bg(c(BG_CANVAS))
                        .child(
                            div()
                                .h_full()
                                .w(gpui::relative(pct.max(0.05)))
                                .rounded(px(999.0))
                                .bg(c(crate::theme::ACCENT_INK)),
                        ),
                )
        });

        div()
            .id("tapelib-root")
            .track_focus(&self.root_focus)
            .on_key_down(cx.listener(Self::on_root_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    window.focus(&this.root_focus, cx);
                    if crate::selectable_text::clear_selection() {
                        window.refresh();
                    }
                }),
            )
            .on_drop(cx.listener(Self::on_external_drop))
            .flex()
            .size_full()
            .bg(c(BG_CANVAS))
            .text_color(c(INK_PRIMARY))
            .child(views::sidebar::render(self, cx))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .p(px(24.0))
                    .gap(px(16.0))
                    .children(job_bar)
                    .children(banner)
                    .child(div().flex_1().overflow_hidden().child(content)),
            )
    }
}

/// Decodes JPEG/PNG/WebP bytes into a GPU-ready BGRA `RenderImage` for GPUI.
fn decode_gpui_image(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let mut rgba = image::load_from_memory(bytes).ok()?.into_rgba8();
    // GPUI expects BGRA pixel order inside `image::Frame`.
    for px in rgba.pixels_mut() {
        px.0.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    Some(Arc::new(RenderImage::new(SmallVec::from_elem(frame, 1))))
}
