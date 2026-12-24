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
    #[serde(default)]
    pub analysis: Analysis,
    /// Other locations whose verifications count (replica, offline disks).
    #[serde(default)]
    pub locations: Vec<LocationCfg>,
}

impl Config {
    /// Effective full re-hash period in days (D5: 90 days off ZFS, 365 days on ZFS unless
    /// explicitly configured via `fixity.full_period_days`).
    #[must_use]
    pub fn effective_full_period_days(&self) -> i64 {
        if self.fixity.full_period_days > 0 {
            self.fixity.full_period_days
        } else if self.immutability == "zfs" {
            365
        } else {
            90
        }
    }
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
    /// Optional signing CA certificate chain (e.g. intermediate CA `[intermediate, root]`) paired
    /// with `ca_key` for online enrollment while `ca` remains the offline root trust anchor.
    /// Defaults to `ca` when omitted.
    #[serde(default)]
    pub ca_cert: Option<PathBuf>,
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
    /// signed. `tape pki signing-key` creates one.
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

/// Who runs content analysis (`docs/content-analysis.md`): remote workers (e.g. `g0`), the
/// archive host itself (`s0`), both cooperating, or disabled.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, Deserialize, utoipa::ToSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum AnalysisExecutor {
    /// Disabled: neither host nor remote workers run content analysis.
    Off,
    /// Remote workers claim analysis jobs via `/v1/jobs/derived?kind=analysis`.
    Worker,
    /// Only the archive host itself analyzes clips locally in isolated `tape analyze` subprocesses.
    Host,
    /// Both the archive host and remote workers can analyze clips without duplicating work.
    #[default]
    Both,
}

impl AnalysisExecutor {
    #[must_use]
    pub const fn allows_worker(self) -> bool {
        matches!(self, Self::Worker | Self::Both)
    }

    #[must_use]
    pub const fn allows_host(self) -> bool {
        matches!(self, Self::Host | Self::Both)
    }
}

/// Per-worker analyzer ACL (`[analysis.workers.<name>]` in `server.toml`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyzerWorkerAcl {
    /// Analyzer IDs this worker identity is permitted to claim.
    #[serde(default)]
    pub allowed_analyzers: Vec<String>,
    /// Input renditions this worker identity is permitted to receive (e.g. `["audio-only"]`).
    /// Empty means only the analyzer's own declared rendition is allowed when `Role::Worker`;
    /// for `Role::Analyzer`, at least one authorized rendition should be listed (or defaults to
    /// the analyzer's declared rendition when explicitly listed in `allowed_analyzers`).
    #[serde(default)]
    pub allowed_renditions: Vec<tapelib_analysis::manifest::RenditionKind>,
}

/// Content analysis scheduling, registry, worker ACLs, and annotation policies (`server.toml` `[analysis]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Analysis {
    #[serde(default)]
    pub mode: AnalysisExecutor,
    /// How often the server host checks for unanalyzed video clips when `mode` is `host` or
    /// `both`, in seconds (`0` disables the background loop; manual trigger still works).
    #[serde(default = "default_analysis_interval")]
    pub interval_s: u64,
    /// Maximum clips analyzed by the host per wake-up.
    #[serde(default = "default_analysis_batch")]
    pub batch_size: usize,
    /// Additional external/custom analyzer manifests registered alongside built-in `clip-quality`.
    #[serde(default)]
    pub analyzers: Vec<tapelib_analysis::manifest::AnalyzerManifest>,
    /// Least-privilege ACLs keyed by certificate `<name>` (from `analyzer:<name>` or `worker:<name>`).
    #[serde(default)]
    pub workers: std::collections::BTreeMap<String, AnalyzerWorkerAcl>,
    /// Per-kind annotation auto-apply policies (`suggest` | `fill-missing` | `auto`).
    #[serde(default)]
    pub policies: tapelib_analysis::policy::AnalysisPolicyConfig,
    /// Built-in opt-in analyzer IDs to enable for automatic scheduling
    /// (e.g. `["speech.whisper", "visual.embed"]` when GPU analyzer workers are deployed).
    #[serde(default)]
    pub enabled_analyzers: Vec<String>,
    /// Built-in analyzer IDs to disable from automatic scheduling (e.g. `["clip-quality"]`).
    #[serde(default)]
    pub disabled_analyzers: Vec<String>,
    /// Optional live CLIP/SigLIP text-to-vector encoder endpoint (e.g. `"http://10.0.10.240:18443/encode-text"`).
    /// When set, natural-language `visual:"..."` queries encode to a vector and run cosine similarity search.
    #[serde(default)]
    pub visual_text_encoder_url: Option<String>,
    /// Optional Bearer token sent to `visual_text_encoder_url`.
    #[serde(default)]
    pub visual_text_encoder_token: Option<String>,
}

impl Default for Analysis {
    fn default() -> Self {
        Self {
            mode: AnalysisExecutor::Both,
            interval_s: default_analysis_interval(),
            batch_size: default_analysis_batch(),
            analyzers: Vec::new(),
            workers: std::collections::BTreeMap::new(),
            policies: tapelib_analysis::policy::AnalysisPolicyConfig::default(),
            enabled_analyzers: Vec::new(),
            disabled_analyzers: Vec::new(),
            visual_text_encoder_url: None,
            visual_text_encoder_token: None,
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
    // 0 means "auto per D5": 90 days off ZFS, 365 days on ZFS.
    0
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
fn default_analysis_interval() -> u64 {
    60
}
fn default_analysis_batch() -> usize {
    4
}
