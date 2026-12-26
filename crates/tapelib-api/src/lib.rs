//! The v1 API shared by server and clients (PLAN.md: HTTPS with mutual TLS over `WireGuard`).
//!
//! Roles come from the client certificate's common name, `<role>:<name>`:
//! `agent` (ingest, report verifications: append-only, Inv. 10), `verifier` (report
//! verifications), `admin` (everything), `reader` (read-only views).

pub mod client;
pub mod enroll;
pub mod notify;
pub mod pki;

use serde::{Deserialize, Serialize};
use tapelib_core::event::AgentClock;
use tapelib_core::ingest::{CarrierFacts, Failure, WalkAccounting};

pub use client::Client;

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Agent,
    Verifier,
    Reader,
    Admin,
    /// Makes derivatives: reads originals, adds derivatives and health facts only.
    Worker,
    /// Least-privilege external content-analysis worker: may only call `/v1/jobs/analyze/*`
    /// for its configured analyzers and authorized input renditions; no blanket GET/HEAD access.
    Analyzer,
}

impl Role {
    #[must_use]
    pub fn parse(common_name: &str) -> Option<(Self, String)> {
        let (r, name) = common_name.split_once(':')?;
        let role = match r {
            "agent" => Self::Agent,
            "verifier" => Self::Verifier,
            "reader" => Self::Reader,
            "admin" => Self::Admin,
            "worker" => Self::Worker,
            "analyzer" => Self::Analyzer,
            _ => return None,
        };
        Some((role, name.to_owned()))
    }
}

/// `POST /v1/ingests`
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Begin {
    pub source_kind: String,
    pub carrier: CarrierFacts,
    pub agent: AgentClock,
    pub read_only: bool,
}

/// `POST /v1/ingests/{id}/scanned`
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScannedBody {
    pub walk: WalkAccounting,
    pub collisions: Vec<Vec<Vec<u8>>>,
}

/// Every error body.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    /// `failed`, `offset`, `wrong-state`, `not-found`, `bad-request`, `forbidden`, `read-only`, `internal`
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub have: Option<u64>,
}

/// `GET /v1/ingests/{id}`
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestStatus {
    pub id: String,
    pub state: String,
    pub source_kind: Option<String>,
    pub dir: Option<String>,
    pub reason: Option<String>,
    pub level: Option<tapelib_core::protection::Level>,
    pub reduced_guarantee: Option<String>,
}

/// `GET /v1/health`
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Health {
    pub version: String,
    /// Git commit hash of the deployed server binary, if embedded at build time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub location: String,
    pub journal_seq: u64,
    pub read_only: Option<String>,
    pub open_ingests: usize,
    /// Journal chain damage reported by the latest fixity seal check, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journal_damage: Option<String>,
    /// Number of breached seals reported by the latest fixity seal check.
    #[serde(default)]
    pub seal_changed: usize,
    /// The caller as the server sees it.
    pub you: String,
}
