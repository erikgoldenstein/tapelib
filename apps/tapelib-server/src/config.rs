//! `/etc/tapelib/server.toml`

use std::path::PathBuf;

use serde::Deserialize;
use tapelib_core::protection::FailureDomain;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// `0.0.0.0:7443`
    pub listen: String,
    /// The archive root (journal, staging, originals, fixity, catalog).
    pub root: PathBuf,
    pub location: LocationCfg,
    #[serde(default = "default_numcopies")]
    pub numcopies: usize,
    pub tls: Tls,
    /// `none` or `zfs`.
    #[serde(default = "default_immutability")]
    pub immutability: String,
    #[serde(default)]
    pub fixity: Fixity,
    /// Other locations whose verifications count (replica, offline disks).
    #[serde(default)]
    pub locations: Vec<LocationCfg>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocationCfg {
    pub id: String,
    pub device: String,
    pub domain: FailureDomain,
    /// How long a verification stays current, in days (spec §3.2).
    #[serde(default = "default_max_age")]
    pub max_age_days: i64,
    #[serde(default = "default_store")]
    pub store: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tls {
    pub ca: PathBuf,
    /// Optional CA private key for single-use CSR device enrollment (`POST /v1/enroll/tokens`,
    /// `POST /v1/enroll/redeem`). Omit to disable online enrollment.
    #[serde(default)]
    pub ca_key: Option<PathBuf>,
    pub cert: PathBuf,
    pub key: PathBuf,
    /// Revoked client certificates by serial (hex, as `openssl x509 -serial` prints it),
    /// e.g. a stolen laptop's. Refused before any route runs.
    #[serde(default)]
    pub revoked: Vec<String>,
    /// A file of revoked serials, one per line (`#` comments), re-read when it changes: revoke
    /// without restarting the server.
    #[serde(default)]
    pub revoked_file: Option<PathBuf>,
    /// Client certificate names (the `<name>` of `<role>:<name>`) allowed to say which signed-in
    /// person a request is for, in the `X-Tapelib-User` header (the web UI's nginx, which
    /// takes it from the forward-auth response). Journal entries then name that person.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
}

/// Fixity scheduling (D5): full pass period and daily sample.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fixity {
    #[serde(default = "default_period")]
    pub full_period_days: i64,
    #[serde(default = "default_sample")]
    pub sample_per_mille: u32,
    /// How often the scheduler wakes up, in seconds (0 = never; tests trigger it by API).
    #[serde(default = "default_interval")]
    pub interval_s: u64,
    /// How often the seal check and the sample run, in seconds (D5: daily).
    #[serde(default = "default_daily")]
    pub daily_s: u64,
    /// Maximum bytes re-hashed per wake-up (time-limited, incremental).
    #[serde(default = "default_budget")]
    pub budget_bytes: u64,
    /// Hash-list signing key (minisign, outside the archive tree): every exported list is
    /// signed. `tapelib pki signing-key` creates one.
    #[serde(default)]
    pub signing_key: Option<std::path::PathBuf>,
}

impl Default for Fixity {
    fn default() -> Self {
        Self {
            full_period_days: default_period(),
            sample_per_mille: default_sample(),
            interval_s: default_interval(),
            daily_s: default_daily(),
            budget_bytes: default_budget(),
            signing_key: None,
        }
    }
}

fn default_numcopies() -> usize {
    2
}
fn default_immutability() -> String {
    "none".into()
}
fn default_max_age() -> i64 {
    7
}
fn default_store() -> String {
    "local".into()
}
fn default_period() -> i64 {
    365
}
fn default_sample() -> u32 {
    1
}
fn default_interval() -> u64 {
    3600
}
fn default_daily() -> u64 {
    86_400
}
fn default_budget() -> u64 {
    50 << 30
}
