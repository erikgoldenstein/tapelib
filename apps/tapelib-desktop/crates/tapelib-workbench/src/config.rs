//! Persistent desktop & NLE workbench configuration (`~/.config/tapelib/desktop.toml`).

use std::path::{Path, PathBuf};

use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use tapelib_io::durable::{create_dir_all_durable, write_durable};
use tapelib_media_gstreamer::proxy::ProxyTarget;
use tapelib_media_gstreamer::sysbench::SystemBenchmark;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum AuthMode {
    /// Connect over standard HTTPS (e.g. `https://tape.erik.gdn` behind the LAN/VPN reverse proxy).
    HttpsProxy,
    /// Connect directly to `tapelib-server` with mutual TLS certificates (`ca.pem`, `<identity>.pem|.key`).
    Mtls { tls_dir: PathBuf, identity: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxySelectionMode {
    /// Curated one-click presets (`RECIPE_CATALOG`).
    #[default]
    Simple,
    /// Orthogonal per-setting toggles (scale, codec, GOP, bit depth / chroma).
    Extended,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopConfig {
    /// Server base URL (defaults to `https://tape.erik.gdn`).
    pub server_url: String,
    /// Authentication mode (`https-proxy` or `mtls`).
    pub auth: AuthMode,
    /// Default local folder where checked-out or locally-generated proxies are placed.
    pub proxy_dir: PathBuf,
    /// Resolution-independent proxy sizing target (`Auto540p`, `Auto720p`, `Auto1080p`, or `Fixed`).
    pub proxy_target: ProxyTarget,
    /// Base local proxy encoding recipe (codec/GOP/color, plus scale when `proxy_target` is Fixed).
    pub proxy_recipe: String,
    /// Whether proxy selection UI is in Simple (presets) or Extended (per-setting toggles) mode.
    pub proxy_selection_mode: ProxySelectionMode,
    /// When generating proxies locally, also upload them to `s0` so `g0` doesn't duplicate work.
    pub upload_local_proxies: bool,
    /// Local loopback TCP port for the NLE Extension Bridge (bound to `127.0.0.1` only, bearer-token authenticated).
    pub bridge_tcp_port: Option<u16>,
    /// Default direct mTLS server URL suggested when minting new `tapelib-enroll://v1/...` tokens.
    pub direct_server_url: String,
    /// Most recent local system benchmark result, cached for quick display in Proxies & Edit.
    pub last_benchmark: Option<SystemBenchmark>,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        let proxy_dir = UserDirs::new()
            .and_then(|u| u.video_dir().map(Path::to_path_buf))
            .or_else(|| UserDirs::new().map(|u| u.home_dir().join("Videos")))
            .unwrap_or_else(|| PathBuf::from("."))
            .join("tapelib-proxies");
        Self {
            server_url: "https://tape.erik.gdn".into(),
            auth: AuthMode::HttpsProxy,
            proxy_dir,
            proxy_target: ProxyTarget::Auto540p,
            proxy_recipe: "h264-intra-quarter".to_owned(),
            proxy_selection_mode: ProxySelectionMode::Simple,
            upload_local_proxies: true,
            bridge_tcp_port: Some(17443),
            direct_server_url: "https://10.0.10.209:7443".into(),
            last_benchmark: None,
        }
    }
}

/// Config directory (`$XDG_CONFIG_HOME/tapelib` or `~/.config/tapelib`).
#[must_use]
pub fn config_dir() -> PathBuf {
    ProjectDirs::from("", "", "tapelib")
        .map(|d| d.config_dir().to_path_buf())
        .or_else(|| UserDirs::new().map(|u| u.home_dir().join(".config/tapelib")))
        .unwrap_or_else(|| PathBuf::from(".tapelib"))
}

/// Default local PKI directory for enrolled mTLS certs (`~/.config/tapelib/pki`).
#[must_use]
pub fn default_pki_dir() -> PathBuf {
    config_dir().join("pki")
}

/// Runtime directory for the local NLE bridge socket & discovery file.
#[must_use]
pub fn runtime_dir() -> PathBuf {
    ProjectDirs::from("", "", "tapelib")
        .and_then(|d| d.runtime_dir().map(Path::to_path_buf))
        .unwrap_or_else(config_dir)
}

#[must_use]
pub fn config_path() -> PathBuf {
    config_dir().join("desktop.toml")
}

impl DesktopConfig {
    pub fn load() -> Self {
        let path = config_path();
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let dir = config_dir();
        create_dir_all_durable(&dir)?;
        let text = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        write_durable(&dir, "desktop.toml", text.as_bytes())
    }
}
