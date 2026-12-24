//! Local NLE Extension Bridge (`tapelib-bridge-v1`).
//!
//! Exposes a lightweight, per-session Bearer-token-authenticated JSON API over both:
//! - Unix domain socket (`$XDG_RUNTIME_DIR/tapelib-bridge.sock`, mode `0600`)
//! - Optional loopback TCP (`127.0.0.1:<port>`) for browser/Electron/UXP NLE plugins
//!
//! Discovery info is written to `$XDG_RUNTIME_DIR/tapelib-bridge.json` (mode `0600`) so
//! Premiere Pro (UXP/CEP), DaVinci Resolve (Python/Lua/Workflow Integration), and Filmcraft
//! extensions can connect with zero manual configuration and reuse tapelib's auth, proxy
//! checkout, local proxy generation, SD card audit, and timeline submission.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use ring::rand::{SecureRandom as _, SystemRandom};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;
use tapelib_core::id::ContentId;
use tokio::sync::oneshot;

use crate::cards;
use crate::config::{DesktopConfig, runtime_dir};
use crate::ingest::{LocalProxyPlan, ingest_local_paths};
use crate::proxy;
use crate::session::Session;

/// Written to `$XDG_RUNTIME_DIR/tapelib-bridge.json` (mode `0600`) while running.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeDiscovery {
    pub version: u32,
    pub unix_socket: PathBuf,
    pub http_url: Option<String>,
    pub token: String,
    pub pid: u32,
}

#[derive(Clone)]
struct BridgeState {
    cfg: Arc<RwLock<DesktopConfig>>,
    token: String,
}

#[derive(Debug)]
pub struct BridgeHandle {
    pub discovery: BridgeDiscovery,
    pub discovery_path: PathBuf,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = std::fs::remove_file(&self.discovery.unix_socket);
        let _ = std::fs::remove_file(&self.discovery_path);
    }
}

/// Starts the local NLE Extension Bridge on a background thread with its own Tokio runtime.
pub fn start(cfg: Arc<RwLock<DesktopConfig>>) -> anyhow::Result<BridgeHandle> {
    let mut rand_bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut rand_bytes)
        .map_err(|_| anyhow::anyhow!("CSPRNG failure"))?;
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand_bytes);

    let rdir = runtime_dir();
    std::fs::create_dir_all(&rdir)?;
    let sock_path = rdir.join("tapelib-bridge.sock");
    let discovery_path = rdir.join("tapelib-bridge.json");
    let _ = std::fs::remove_file(&sock_path);

    let tcp_port = cfg.read().ok().and_then(|c| c.bridge_tcp_port);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<anyhow::Result<Option<String>>>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let state = BridgeState {
        cfg,
        token: token.clone(),
    };
    let sock_for_thread = sock_path.clone();

    std::thread::Builder::new()
        .name("tapelib-nle-bridge".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            else {
                let _ = ready_tx.send(Err(anyhow::anyhow!("failed to start bridge runtime")));
                return;
            };
            rt.block_on(async move {
                let app = router(state);
                let uds = match tokio::net::UnixListener::bind(&sock_for_thread) {
                    Ok(l) => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt as _;
                            let _ = std::fs::set_permissions(
                                &sock_for_thread,
                                std::fs::Permissions::from_mode(0o600),
                            );
                        }
                        l
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(anyhow::anyhow!("bind UDS: {e}")));
                        return;
                    }
                };

                let tcp_listener = if let Some(port) = tcp_port {
                    match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
                        Ok(l) => Some(l),
                        Err(_) => tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.ok(),
                    }
                } else {
                    None
                };
                let http_url = tcp_listener
                    .as_ref()
                    .and_then(|l| l.local_addr().ok())
                    .map(|a| format!("http://{a}"));

                let _ = ready_tx.send(Ok(http_url));

                let (stop_a, stop_b) = tokio::sync::watch::channel(false);
                let mut rx_a = stop_b.clone();
                let mut rx_b = stop_b;

                let uds_app = app.clone();
                let uds_task = tokio::spawn(async move {
                    let _ = axum::serve(uds, uds_app)
                        .with_graceful_shutdown(async move {
                            let _ = rx_a.changed().await;
                        })
                        .await;
                });

                let tcp_task = tcp_listener.map(|l| {
                    tokio::spawn(async move {
                        let _ = axum::serve(l, app)
                            .with_graceful_shutdown(async move {
                                let _ = rx_b.changed().await;
                            })
                            .await;
                    })
                });

                let _ = shutdown_rx.await;
                let _ = stop_a.send(true);
                let _ = uds_task.await;
                if let Some(t) = tcp_task {
                    let _ = t.await;
                }
            });
        })?;

    let http_url = ready_rx
        .recv()
        .map_err(|_| anyhow::anyhow!("bridge thread exited early"))??;

    let discovery = BridgeDiscovery {
        version: 1,
        unix_socket: sock_path,
        http_url,
        token,
        pid: std::process::id(),
    };
    write_private_json(&discovery_path, &discovery)?;

    Ok(BridgeHandle {
        discovery,
        discovery_path,
        shutdown_tx: Some(shutdown_tx),
    })
}

fn write_private_json<T: Serialize>(path: &PathBuf, value: &T) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let data = serde_json::to_vec_pretty(value)?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    std::io::Write::write_all(&mut f, &data)?;
    f.sync_all()?;
    Ok(())
}

fn router(state: BridgeState) -> Router {
    Router::new()
        .route("/v1/status", get(status))
        .route("/v1/shoots", get(shoots))
        .route("/v1/clips", get(clips))
        .route("/v1/search", get(search_handler))
        .route("/v1/selects", get(selects_handler))
        .route("/v1/selects/checkout", post(select_checkout_handler))
        .route(
            "/v1/contents/{cid}/markers",
            get(get_markers_handler).post(create_marker_handler),
        )
        .route("/v1/proxies/local", get(local_proxies))
        .route("/v1/checkout", post(checkout_handler))
        .route("/v1/proxies/generate", post(generate_proxies_handler))
        .route("/v1/projects/send", post(send_project_handler))
        .route("/v1/cards", get(cards_handler))
        .route("/v1/cards/check", post(check_card_handler))
        .route("/v1/ingest", post(ingest_handler))
        .layer(middleware::from_fn_with_state(state.clone(), bearer_auth))
        .with_state(state)
}

async fn bearer_auth(State(st): State<BridgeState>, req: Request<Body>, next: Next) -> Response {
    let expected = format!("Bearer {}", st.token);
    let ok = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|actual| {
            actual.len() == expected.len()
                && bool::from(actual.as_bytes().ct_eq(expected.as_bytes()))
        });
    if !ok {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "missing or invalid bridge bearer token" })),
        )
            .into_response();
    }
    next.run(req).await
}

type BridgeResult<T> = Result<Json<T>, (StatusCode, Json<serde_json::Value>)>;

fn err_resp(
    status: StatusCode,
    msg: impl std::fmt::Display,
) -> (StatusCode, Json<serde_json::Value>) {
    (
        status,
        Json(serde_json::json!({ "error": msg.to_string() })),
    )
}

fn session_of(st: &BridgeState) -> Result<Session, (StatusCode, Json<serde_json::Value>)> {
    let cfg = st
        .cfg
        .read()
        .map_err(|_| err_resp(StatusCode::INTERNAL_SERVER_ERROR, "config lock poisoned"))?
        .clone();
    Session::connect(cfg).map_err(|e| err_resp(StatusCode::BAD_GATEWAY, e))
}

async fn status(State(st): State<BridgeState>) -> BridgeResult<serde_json::Value> {
    let cfg = st
        .cfg
        .read()
        .map_err(|_| err_resp(StatusCode::INTERNAL_SERVER_ERROR, "config lock poisoned"))?
        .clone();
    let health =
        tokio::task::spawn_blocking(move || Session::connect(cfg).and_then(|s| s.health()))
            .await
            .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let cfg_now = st
        .cfg
        .read()
        .map_err(|_| err_resp(StatusCode::INTERNAL_SERVER_ERROR, "config lock poisoned"))?
        .clone();
    Ok(Json(serde_json::json!({
        "bridge_version": 1,
        "server_url": cfg_now.server_url,
        "proxy_dir": cfg_now.proxy_dir,
        "proxy_target": cfg_now.proxy_target,
        "proxy_recipe": cfg_now.proxy_recipe,
        "connected": health.is_ok(),
        "health": health.ok(),
    })))
}

async fn shoots(State(st): State<BridgeState>) -> BridgeResult<serde_json::Value> {
    let s = session_of(&st)?;
    let list = tokio::task::spawn_blocking(move || s.shoots())
        .await
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .map_err(|e| err_resp(StatusCode::BAD_GATEWAY, e))?;
    Ok(Json(serde_json::to_value(list).unwrap_or_default()))
}

async fn clips(State(st): State<BridgeState>) -> BridgeResult<serde_json::Value> {
    let s = session_of(&st)?;
    let list = tokio::task::spawn_blocking(move || s.clips())
        .await
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .map_err(|e| err_resp(StatusCode::BAD_GATEWAY, e))?;
    Ok(Json(serde_json::to_value(list).unwrap_or_default()))
}

async fn local_proxies(State(st): State<BridgeState>) -> BridgeResult<serde_json::Value> {
    let dir = st
        .cfg
        .read()
        .map_err(|_| err_resp(StatusCode::INTERNAL_SERVER_ERROR, "config lock poisoned"))?
        .proxy_dir
        .clone();
    let items = proxy::list_local_proxies(&dir);
    Ok(Json(serde_json::json!({ "dir": dir, "items": items })))
}

#[derive(Debug, Deserialize)]
struct CheckoutReq {
    shoot_id: Option<String>,
    contents: Option<Vec<ContentId>>,
    out_dir: Option<PathBuf>,
    recipes: Option<Vec<String>>,
}

async fn checkout_handler(
    State(st): State<BridgeState>,
    Json(req): Json<CheckoutReq>,
) -> BridgeResult<proxy::CheckoutReport> {
    let s = session_of(&st)?;
    let out_dir = req.out_dir.unwrap_or_else(|| s.cfg.proxy_dir.clone());
    let recipes = req.recipes.unwrap_or_else(|| {
        vec![
            s.cfg.proxy_recipe.clone(),
            "h264-gop12-half".into(),
            "h264-gop12-quarter".into(),
        ]
    });
    let report = tokio::task::spawn_blocking(move || -> anyhow::Result<proxy::CheckoutReport> {
        let contents = if let Some(c) = req.contents {
            c
        } else if let Some(shoot_id) = req.shoot_id {
            let shoots = s.shoots()?;
            let sh = shoots
                .into_iter()
                .find(|x| x.id.to_string() == shoot_id)
                .ok_or_else(|| anyhow::anyhow!("shoot {shoot_id} not found"))?;
            sh.clips
        } else {
            anyhow::bail!("provide shoot_id or contents");
        };
        let target = s.cfg.proxy_target;
        proxy::checkout_from_server_with_target(
            &s,
            &contents,
            &out_dir,
            Some(target),
            &recipes,
            |_| {},
        )
    })
    .await
    .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
    .map_err(|e| err_resp(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(report))
}

#[derive(Debug, Deserialize)]
struct GenerateProxiesReq {
    paths: Vec<PathBuf>,
    out_dir: Option<PathBuf>,
    recipe: Option<String>,
    upload_to_server: Option<bool>,
}

async fn generate_proxies_handler(
    State(st): State<BridgeState>,
    Json(req): Json<GenerateProxiesReq>,
) -> BridgeResult<Vec<proxy::GeneratedProxy>> {
    let cfg = st
        .cfg
        .read()
        .map_err(|_| err_resp(StatusCode::INTERNAL_SERVER_ERROR, "config lock poisoned"))?
        .clone();
    let out_dir = req.out_dir.unwrap_or_else(|| cfg.proxy_dir.clone());
    let recipe = req.recipe.unwrap_or_else(|| cfg.proxy_recipe.clone());
    let upload = req.upload_to_server.unwrap_or(cfg.upload_local_proxies);
    let target = cfg.proxy_target;
    let session = Session::connect(cfg).ok();
    let generated = tokio::task::spawn_blocking(move || {
        proxy::generate_for_local_files_with_target(
            session.as_ref(),
            &req.paths,
            &out_dir,
            Some(target),
            &recipe,
            upload,
            |_| {},
        )
    })
    .await
    .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
    .map_err(|e| err_resp(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(generated))
}

#[derive(Debug, Deserialize)]
struct SendProjectReq {
    path: PathBuf,
    name: Option<String>,
    edl_rate: Option<f64>,
}

async fn send_project_handler(
    State(st): State<BridgeState>,
    Json(req): Json<SendProjectReq>,
) -> BridgeResult<tapelib_core::event::ProjectSent> {
    let s = session_of(&st)?;
    let sent = tokio::task::spawn_blocking(move || {
        s.send_project(&req.path, req.name.as_deref(), req.edl_rate)
    })
    .await
    .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
    .map_err(|e| err_resp(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    Ok(Json(sent))
}

async fn cards_handler() -> BridgeResult<Vec<cards::CardInfo>> {
    let list = tokio::task::spawn_blocking(cards::list_cards)
        .await
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(list))
}

#[derive(Debug, Deserialize)]
struct CheckCardReq {
    object: String,
}

async fn check_card_handler(
    State(st): State<BridgeState>,
    Json(req): Json<CheckCardReq>,
) -> BridgeResult<cards::CardCheckReport> {
    let s = session_of(&st)?;
    let report = tokio::task::spawn_blocking(move || -> anyhow::Result<cards::CardCheckReport> {
        let list = cards::list_cards()?;
        let card = list
            .into_iter()
            .find(|c| c.object == req.object)
            .ok_or_else(|| anyhow::anyhow!("card {} not found", req.object))?;
        cards::check_card(&s, &card, |_, _, _| {})
    })
    .await
    .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
    .map_err(|e| err_resp(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(report))
}

#[derive(Debug, Deserialize)]
struct IngestReq {
    paths: Vec<PathBuf>,
    label: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    also_proxy: Option<LocalProxyPlan>,
}

async fn ingest_handler(
    State(st): State<BridgeState>,
    Json(req): Json<IngestReq>,
) -> BridgeResult<crate::ingest::IngestReport> {
    let s = session_of(&st)?;
    let report = tokio::task::spawn_blocking(move || {
        ingest_local_paths(
            &s,
            &req.paths,
            req.label,
            &req.tags,
            req.also_proxy.as_ref(),
            |_| {},
        )
    })
    .await
    .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
    .map_err(|e| err_resp(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(report))
}

#[derive(Debug, Default, Deserialize)]
struct SearchQ {
    #[serde(default)]
    q: String,
    #[serde(default)]
    tag: Option<String>,
}

async fn search_handler(
    State(st): State<BridgeState>,
    Query(q): Query<SearchQ>,
) -> BridgeResult<serde_json::Value> {
    let s = session_of(&st)?;
    let res = tokio::task::spawn_blocking(move || s.search_clips_json(&q.q, q.tag.as_deref()))
        .await
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .map_err(|e| err_resp(StatusCode::BAD_GATEWAY, e))?;
    Ok(Json(res))
}

async fn selects_handler(State(st): State<BridgeState>) -> BridgeResult<serde_json::Value> {
    let s = session_of(&st)?;
    let res = tokio::task::spawn_blocking(move || s.selects())
        .await
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .map_err(|e| err_resp(StatusCode::BAD_GATEWAY, e))?;
    Ok(Json(res))
}

#[derive(Debug, Deserialize)]
struct SelectCheckoutReq {
    reel_id: String,
    out_dir: Option<PathBuf>,
    format: Option<String>,
    recipes: Option<Vec<String>>,
}

async fn select_checkout_handler(
    State(st): State<BridgeState>,
    Json(req): Json<SelectCheckoutReq>,
) -> BridgeResult<serde_json::Value> {
    let s = session_of(&st)?;
    let out_dir = req.out_dir.unwrap_or_else(|| s.cfg.proxy_dir.clone());
    let fmt = req.format.unwrap_or_else(|| "otio".into());
    let recipes = req.recipes.unwrap_or_else(|| {
        vec![
            s.cfg.proxy_recipe.clone(),
            "h264-gop12-half".into(),
            "h264-gop12-quarter".into(),
        ]
    });
    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<serde_json::Value> {
        let reels = s.selects()?;
        let reel = reels
            .as_array()
            .and_then(|arr| {
                arr.iter()
                    .find(|r| r.get("id").and_then(|v| v.as_str()) == Some(req.reel_id.as_str()))
            })
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("select reel {} not found", req.reel_id))?;
        let mut contents = Vec::new();
        if let Some(items) = reel.get("items").and_then(|v| v.as_array()) {
            for it in items {
                if let Some(cs) = it.get("content_id").and_then(|v| v.as_str())
                    && let Ok(cid) = cs.parse::<ContentId>()
                    && !contents.contains(&cid)
                {
                    contents.push(cid);
                }
            }
        }
        let target = s.cfg.proxy_target;
        let checkout = proxy::checkout_from_server_with_target(
            &s,
            &contents,
            &out_dir,
            Some(target),
            &recipes,
            |_| {},
        )?;
        let bytes = s.export_select_bytes(&req.reel_id, &fmt)?;
        let ext = if fmt.eq_ignore_ascii_case("fcp7") || fmt.eq_ignore_ascii_case("xml") {
            "xml"
        } else {
            "otio"
        };
        let raw_name = reel
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("selects");
        let safe: String = raw_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        std::fs::create_dir_all(&out_dir)?;
        let timeline_path = out_dir.join(format!("{}.{ext}", safe.trim_matches('-')));
        std::fs::write(&timeline_path, bytes)?;
        Ok(serde_json::json!({
            "reel": reel,
            "timeline_path": timeline_path,
            "checkout": checkout,
        }))
    })
    .await
    .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
    .map_err(|e| err_resp(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(res))
}

async fn get_markers_handler(
    State(st): State<BridgeState>,
    UrlPath(cid): UrlPath<String>,
) -> BridgeResult<serde_json::Value> {
    let cid: ContentId = cid
        .parse()
        .map_err(|_| err_resp(StatusCode::BAD_REQUEST, "bad content id"))?;
    let s = session_of(&st)?;
    let res = tokio::task::spawn_blocking(move || s.fetch_clip_markers(cid))
        .await
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .map_err(|e| err_resp(StatusCode::BAD_GATEWAY, e))?;
    Ok(Json(res))
}

async fn create_marker_handler(
    State(st): State<BridgeState>,
    UrlPath(cid): UrlPath<String>,
    Json(body): Json<serde_json::Value>,
) -> BridgeResult<serde_json::Value> {
    let cid: ContentId = cid
        .parse()
        .map_err(|_| err_resp(StatusCode::BAD_REQUEST, "bad content id"))?;
    let s = session_of(&st)?;
    let res = tokio::task::spawn_blocking(move || s.create_clip_marker(cid, &body))
        .await
        .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e))?
        .map_err(|e| err_resp(StatusCode::BAD_GATEWAY, e))?;
    Ok(Json(res))
}
