//! `~/.config/vidlib/agent.toml` (or `/etc/vidlib/agent.toml`).

use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// This agent's name; must match its certificate (`agent:<name>`).
    pub name: String,
    /// Where the agent keeps its own state (sync map).
    pub state_dir: PathBuf,
    pub server: Option<Server>,
    /// Travel stores, used when home is unreachable (J2). Location IDs start with `<name>/`.
    #[serde(default)]
    pub travel: Vec<TravelStore>,
    #[serde(default = "default_numcopies")]
    pub numcopies: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub url: String,
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TravelStore {
    /// `<agent>/<store>`, e.g. `laptop/disk`, `laptop/ssd`.
    pub id: String,
    /// Physical device (two stores on one device count once).
    pub device: String,
    pub root: PathBuf,
    /// `gocryptfs` (default for removable stores: refused unless the root is inside a mounted
    /// gocryptfs vault), `luks`, or `none` (D6).
    #[serde(default = "default_encryption")]
    pub encryption: String,
    #[serde(default = "default_max_age")]
    pub max_age_days: i64,
}

fn default_numcopies() -> usize {
    2
}
fn default_encryption() -> String {
    "none".into()
}
fn default_max_age() -> i64 {
    30
}
