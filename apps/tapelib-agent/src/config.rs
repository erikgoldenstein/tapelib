//! `~/.config/tapelib/agent.toml` (or `/etc/tapelib/agent.toml`).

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
    /// The send drop folder (J5), if any.
    #[serde(default)]
    pub send: Option<Send>,
}

/// Projects saved into `drop` are sent for rendering by the watching agent.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Send {
    pub drop: PathBuf,
    /// Frame rate for an EDL whose name does not state one (`cut@25.edl`).
    #[serde(default)]
    pub edl_rate: Option<f64>,
    /// A file is sent once unchanged for this long (an editor may still be writing it).
    #[serde(default = "default_settle")]
    pub settle_s: u64,
}

fn default_settle() -> u64 {
    5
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
