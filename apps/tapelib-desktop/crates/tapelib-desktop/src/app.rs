//! Root GPUI application state, background job orchestration, thumbnail decoding, and tab routing.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use gpui::{
    AppContext as _, ClipboardItem, Context, Entity, ExternalPaths, FocusHandle,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement as _, Render, RenderImage, StatefulInteractiveElement as _, Styled as _, Window,
    div, px,
};
use smallvec::SmallVec;
use tapelib_api::Role;
use tapelib_core::id::ContentId;
use tapelib_workbench::bridge::BridgeHandle;
use tapelib_workbench::cards::{self, CardCheckReport, CardInfo};
use tapelib_workbench::config::{AuthMode, DesktopConfig};
use tapelib_workbench::ingest::{IngestProgress, IngestReport, LocalProxyPlan, ingest_local_paths};
use tapelib_workbench::proxy::{
    self, CheckoutReport, GeneratedProxy, LocalProxyEntry, ProxyProgress,
};
use tapelib_workbench::session::{LibrarySnapshot, Session};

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

pub enum BgEvent {
    Snapshot(Result<LibrarySnapshot, String>),
    Cards(Result<Vec<CardInfo>, String>),
    Thumb(ContentId, Option<Arc<RenderImage>>),
    JobProgress(ActiveJob),
    IngestDone(Result<IngestReport, String>),
    CardCheckDone(Result<CardCheckReport, String>),
    CardEjectDone(Result<String, String>),
    ProxiesGenerated(Result<Vec<GeneratedProxy>, String>),
    CheckoutDone(Result<CheckoutReport, String>),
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
    pub selected_shoot: Option<ContentId>,
    pub selected_clip: Option<ContentId>,
    pub thumbs: HashMap<ContentId, Option<Arc<RenderImage>>>,
    pub thumbs_in_flight: HashSet<ContentId>,

    // Upload view state
    pub staged_paths: Vec<PathBuf>,
    pub upload_label: Entity<TextInput>,
    pub upload_also_proxy: bool,
    pub last_ingest: Option<IngestReport>,

    // SD Cards view state
    pub cards: Vec<CardInfo>,
    pub cards_error: Option<String>,
    pub card_report: Option<CardCheckReport>,
    pub card_also_proxy: bool,

    // Proxies & Edit view state
    pub local_proxies: Vec<LocalProxyEntry>,
    pub proxy_recipe: String,
    pub upload_local_proxies: bool,
    pub last_checkout: Option<CheckoutReport>,
    pub last_generated: Vec<GeneratedProxy>,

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
            selected_shoot: None,
            selected_clip: None,
            thumbs: HashMap::new(),
            thumbs_in_flight: HashSet::new(),
            staged_paths: Vec::new(),
            upload_label,
            upload_also_proxy: true,
            last_ingest: None,
            cards: Vec::new(),
            cards_error: None,
            card_report: None,
            card_also_proxy: true,
            local_proxies,
            proxy_recipe: snap_cfg.proxy_recipe.clone(),
            upload_local_proxies: snap_cfg.upload_local_proxies,
            last_checkout: None,
            last_generated: Vec::new(),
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
                if !drained.is_empty() {
                    let keep_going = this
                        .update(cx, |app, cx| {
                            for ev in drained {
                                app.handle_bg_event(ev, cx);
                            }
                            cx.notify();
                        })
                        .is_ok();
                    if !keep_going {
                        break;
                    }
                }
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
            }
        })
        .detach();
    }

    fn handle_bg_event(&mut self, ev: BgEvent, cx: &mut Context<Self>) {
        match ev {
            BgEvent::Snapshot(Ok(snap)) => {
                self.loading_snapshot = false;
                self.connection_error = None;
                if self.selected_shoot.is_none() {
                    self.selected_shoot = snap.shoots.first().map(|s| s.id);
                }
                let clip_ids: Vec<ContentId> = snap.clips.iter().take(48).map(|c| c.id).collect();
                self.snapshot = Some(snap);
                for cid in clip_ids {
                    self.ensure_thumb(cid);
                }
            }
            BgEvent::Snapshot(Err(e)) => {
                self.loading_snapshot = false;
                self.connection_error = Some(e);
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
            let _ = tx.send(BgEvent::Snapshot(res));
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

    fn ensure_thumb(&mut self, cid: ContentId) {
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
                self.staged_paths.push(p);
            }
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
        let also_proxy = self.upload_also_proxy.then(|| LocalProxyPlan {
            out_dir: cfg.proxy_dir.clone(),
            recipe: self.proxy_recipe.clone(),
            upload_to_server: self.upload_local_proxies,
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
        });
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
                    cards::ingest_card(&session, &card, also_proxy.as_ref(), |p| {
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

    pub fn set_recipe(&mut self, recipe: String, cx: &mut Context<Self>) {
        self.proxy_recipe.clone_from(&recipe);
        let mut cfg = self.current_cfg();
        cfg.proxy_recipe = recipe;
        self.save_cfg(cfg, cx);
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
        let recipe = self.proxy_recipe.clone();
        let upload = self.upload_local_proxies;
        let tx = self.bg_tx.clone();
        self.active_job = Some(ActiveJob {
            title: "Generating Local Proxies".into(),
            stage: "Preparing".into(),
            detail: format!("{} file(s) → {}", files.len(), recipe),
            done: 0,
            total: files.len(),
        });
        std::thread::spawn(move || {
            let session = Session::connect(cfg).ok();
            let res = proxy::generate_for_local_files(
                session.as_ref(),
                &files,
                &out_dir,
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
                    proxy::generate_for_archived_clip(
                        &s,
                        cid,
                        &original,
                        &out_dir,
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
        let recipes = vec![
            self.proxy_recipe.clone(),
            "h264-gop12-half".into(),
            "h264-gop12-quarter".into(),
        ];
        let tx = self.bg_tx.clone();
        self.active_job = Some(ActiveJob {
            title: "Checking Out Proxies".into(),
            stage: "Querying server".into(),
            detail: format!("{} clip(s)", contents.len()),
            done: 0,
            total: contents.len(),
        });
        std::thread::spawn(move || {
            let res = Session::connect(cfg)
                .map_err(|e| e.to_string())
                .and_then(|s| {
                    proxy::checkout_from_server(&s, &contents, &out_dir, &recipes, |pp| {
                        let _ = tx.send(BgEvent::JobProgress(ActiveJob {
                            title: "Checking Out Proxies".into(),
                            stage: pp.stage,
                            detail: pp.current,
                            done: pp.done,
                            total: pp.total.max(1),
                        }));
                    })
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
