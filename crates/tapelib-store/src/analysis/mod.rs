//! Independent, rebuildable analysis store (`derived/analysis.db` + `derived/analysis/`).
//!
//! Deliberately separated from `catalog/catalog.db` so `Catalog::dump()` determinism (Inv. 5 /
//! S3.5) and journal-projection rebuilds are never polluted by disposable queue state, leases,
//! or bulk observations.
//!
//! Physical layout:
//! ```text
//! derived/
//!   analysis.db
//!   analysis/<cid>/<analyzer>/v<version>/<params-hash>/
//!     active.json                 (atomic pointer for crash & DB-rebuild recovery)
//!     <run-id>/
//!       manifest.json
//!       observations.jsonl
//!   .incoming/
//!     analysis/<key-hash>/<attempt>/observations.jsonl
//!     inputs/<key-hash>/<attempt>/
//! ```

pub mod legacy;

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tapelib_analysis::key::AnalysisKey;
use tapelib_analysis::manifest::AnalyzerManifest;
use tapelib_analysis::observation::{
    ActiveRunPointer, CoverageInfo, ObservationEnvelope, RunManifest, TimelineMapping,
};
use tapelib_analysis::proposal::{Proposal, ProposalStatus};
use tapelib_analysis::quality::projection::project_clip_summary;
use tapelib_analysis::validation::{ValidationLimits, validate_jsonl_stream};
use tapelib_catalog::{AnnotationDecisionBody, AnnotationDecisionRow};
use tapelib_core::id::ContentId;
use tapelib_io::durable::{create_dir_all_durable, fsync_dir, write_durable};

#[derive(Debug, thiserror::Error)]
pub enum AnalysisError {
    #[error("analysis db: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("analysis I/O at {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("analysis json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("analysis validation failed: {0}")]
    Validation(#[from] tapelib_analysis::validation::ValidationError),
    #[error("stale or unauthorized lease")]
    StaleLease,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid analysis request: {0}")]
    BadInput(String),
}

pub type Result<T> = std::result::Result<T, AnalysisError>;

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> AnalysisError + '_ {
    move |source| AnalysisError::Io {
        path: path.to_owned(),
        source,
    }
}

const SCHEMA: &str = r"
CREATE TABLE IF NOT EXISTS analysis_meta (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS analysis_jobs (
  key TEXT PRIMARY KEY,
  content_id TEXT NOT NULL,
  analyzer_id TEXT NOT NULL,
  analyzer_version INTEGER NOT NULL,
  params_hash TEXT NOT NULL,
  requested_generation INTEGER NOT NULL,
  published_generation INTEGER NOT NULL,
  state TEXT NOT NULL,
  priority INTEGER NOT NULL,
  attempt INTEGER NOT NULL,
  lease_owner TEXT,
  lease_token TEXT,
  lease_expires_at INTEGER,
  next_attempt_at INTEGER NOT NULL,
  last_error TEXT,
  updated_at TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS analysis_jobs_sched
  ON analysis_jobs(analyzer_id, state, priority DESC, next_attempt_at ASC);

CREATE TABLE IF NOT EXISTS analysis_runs (
  run_id TEXT PRIMARY KEY,
  key TEXT NOT NULL,
  content_id TEXT NOT NULL,
  analyzer_id TEXT NOT NULL,
  analyzer_version INTEGER NOT NULL,
  params_hash TEXT NOT NULL,
  generation INTEGER NOT NULL,
  manifest_path TEXT NOT NULL,
  observations_path TEXT NOT NULL,
  observations_blake3 TEXT NOT NULL,
  manifest_digest TEXT NOT NULL,
  active INTEGER NOT NULL,
  completed_at TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS analysis_runs_key_active
  ON analysis_runs(key, active);
CREATE INDEX IF NOT EXISTS analysis_runs_content
  ON analysis_runs(content_id, analyzer_id, active);

CREATE TABLE IF NOT EXISTS analysis_kinds (
  run_id TEXT NOT NULL,
  schema_id TEXT NOT NULL,
  count INTEGER NOT NULL,
  PRIMARY KEY (run_id, schema_id)
) STRICT;

CREATE TABLE IF NOT EXISTS analysis_summaries (
  content_id TEXT NOT NULL,
  analyzer_id TEXT NOT NULL,
  run_id TEXT NOT NULL,
  summary_json TEXT NOT NULL,
  PRIMARY KEY (content_id, analyzer_id)
) STRICT;

CREATE TABLE IF NOT EXISTS analysis_proposals (
  id TEXT PRIMARY KEY,
  semantic_key TEXT NOT NULL,
  content_id TEXT NOT NULL,
  run_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  body_json TEXT NOT NULL,
  status TEXT NOT NULL,
  decision_seq INTEGER,
  updated_at TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS analysis_proposals_content
  ON analysis_proposals(content_id, status);
CREATE INDEX IF NOT EXISTS analysis_proposals_semantic
  ON analysis_proposals(semantic_key);
";

/// Monotonic revision + epoch identifying the current visible state of `derived/analysis.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AnalysisRevision {
    pub epoch: String,
    pub revision: u64,
}

/// One claimed job lease handed to a worker (or host subprocess).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimedJob {
    pub key: AnalysisKey,
    pub storage_key: String,
    pub generation: u64,
    pub attempt: u64,
    pub lease_owner: String,
    pub lease_token: String,
    pub lease_expires_at: i64,
}

/// Metadata supplied by a worker/runner upon completing an attempt.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompletionMeta {
    #[serde(default)]
    pub duration_us: Option<i64>,
    #[serde(default)]
    pub sampled_frames: Option<u64>,
    #[serde(default)]
    pub source_frame_count: Option<u64>,
    #[serde(default)]
    pub coverage: CoverageInfo,
    #[serde(default)]
    pub inputs: Vec<TimelineMapping>,
}

/// Outcome of publishing a validated run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishedRun {
    pub run_id: String,
    pub manifest: RunManifest,
    pub revision: AnalysisRevision,
}

/// Failure classification reported by a worker on `POST /v1/jobs/analyze/{id}/fail`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum FailKind {
    Retryable,
    Unsupported,
    Permanent,
}

/// Summary row of one job in the analysis queue (for Settings / Jobs overview).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct JobStatusRow {
    pub key: String,
    pub content_id: String,
    pub analyzer_id: String,
    pub analyzer_version: u32,
    pub state: String,
    pub requested_generation: u64,
    pub published_generation: u64,
    pub attempt: u64,
    pub lease_owner: Option<String>,
    pub last_error: Option<String>,
    pub updated_at: String,
}

/// Summary of one published run in `analysis_runs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RunRow {
    pub run_id: String,
    pub key: String,
    pub content_id: String,
    pub analyzer_id: String,
    pub analyzer_version: u32,
    pub params_hash: String,
    pub generation: u64,
    pub manifest_path: String,
    pub observations_path: String,
    pub observations_blake3: String,
    pub active: bool,
    pub completed_at: String,
}

/// Queue counts grouped by analyzer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AnalyzerQueueCounts {
    pub analyzer_id: String,
    pub pending: u64,
    pub leased: u64,
    pub completed: u64,
    pub failed: u64,
    pub unsupported: u64,
}

/// Independent analysis store backed by `<archive_root>/derived/analysis.db`.
#[derive(Debug)]
pub struct AnalysisStore {
    root: PathBuf,
    db: Connection,
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    let _ = getrandom::fill(&mut buf);
    let mut out = String::with_capacity(bytes * 2);
    for b in buf {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn now_unix_s() -> i64 {
    Timestamp::now().as_second()
}

fn key_hash(storage_key: &str) -> String {
    blake3::hash(storage_key.as_bytes()).to_hex()[..24].to_owned()
}

impl AnalysisStore {
    /// Opens or creates `<archive_root>/derived/analysis.db` in WAL mode.
    pub fn open(archive_root: &Path) -> Result<Self> {
        let derived = archive_root.join("derived");
        create_dir_all_durable(&derived).map_err(io_err(&derived))?;
        let db_path = derived.join("analysis.db");
        let db = Connection::open(&db_path)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        db.busy_timeout(std::time::Duration::from_secs(10))?;
        db.execute_batch(SCHEMA)?;

        let has_epoch: Option<String> = db
            .query_row(
                "SELECT value FROM analysis_meta WHERE key='epoch'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if has_epoch.is_none() {
            let epoch = format!("ep-{}", random_hex(8));
            db.execute(
                "INSERT OR REPLACE INTO analysis_meta(key, value) VALUES ('epoch', ?1)",
                [&epoch],
            )?;
            db.execute(
                "INSERT OR REPLACE INTO analysis_meta(key, value) VALUES ('revision', '0')",
                [],
            )?;
        }

        Ok(Self {
            root: archive_root.to_owned(),
            db,
        })
    }

    #[must_use]
    pub fn archive_root(&self) -> &Path {
        &self.root
    }

    /// Current epoch + monotonic revision of `analysis.db`.
    pub fn revision(&self) -> Result<AnalysisRevision> {
        let epoch: String = self
            .db
            .query_row(
                "SELECT value FROM analysis_meta WHERE key='epoch'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_else(|| "ep-0".into());
        let rev: u64 = self
            .db
            .query_row(
                "SELECT value FROM analysis_meta WHERE key='revision'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        Ok(AnalysisRevision {
            epoch,
            revision: rev,
        })
    }

    fn bump_revision_tx(tx: &rusqlite::Transaction<'_>) -> Result<AnalysisRevision> {
        let epoch: String = tx
            .query_row(
                "SELECT value FROM analysis_meta WHERE key='epoch'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_else(|| "ep-0".into());
        let cur: u64 = tx
            .query_row(
                "SELECT value FROM analysis_meta WHERE key='revision'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let next = cur + 1;
        tx.execute(
            "INSERT OR REPLACE INTO analysis_meta(key, value) VALUES ('revision', ?1)",
            [next.to_string()],
        )?;
        Ok(AnalysisRevision {
            epoch,
            revision: next,
        })
    }

    /// Enqueues (or updates) one job row for `key`.
    ///
    /// - Ordinary enqueue (`force = false`): inserts `requested_generation = 1` if missing;
    ///   otherwise leaves existing completed/pending/leased row untouched (raising priority if higher).
    /// - Forced enqueue (`force = true`): coalesces concurrent force requests by bumping
    ///   `requested_generation = published_generation + 1` ONLY when `requested_generation == published_generation`,
    ///   preserving the previously published active run until the new generation succeeds.
    pub fn enqueue(&mut self, key: &AnalysisKey, priority: i32, force: bool) -> Result<u64> {
        if !AnalyzerManifest::is_valid_id(&key.analyzer_id) {
            return Err(AnalysisError::BadInput(format!(
                "invalid analyzer id {:?}",
                key.analyzer_id
            )));
        }
        let sk = key.storage_key();
        let now_str = Timestamp::now().to_string();
        let tx = self.db.transaction()?;
        let existing: Option<(i64, i64, String, i32)> = tx
            .query_row(
                "SELECT requested_generation, published_generation, state, priority
                 FROM analysis_jobs WHERE key = ?1",
                [&sk],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        let req_gen = match existing {
            None => {
                tx.execute(
                    "INSERT INTO analysis_jobs(
                        key, content_id, analyzer_id, analyzer_version, params_hash,
                        requested_generation, published_generation, state, priority,
                        attempt, lease_owner, lease_token, lease_expires_at,
                        next_attempt_at, last_error, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 1, 0, 'pending', ?6, 0, NULL, NULL, NULL, 0, NULL, ?7)",
                    params![
                        &sk,
                        key.content_id.to_string(),
                        &key.analyzer_id,
                        i64::from(key.analyzer_version),
                        &key.params_hash,
                        priority,
                        &now_str,
                    ],
                )?;
                1
            }
            Some((req, pub_gen, state, old_prio)) => {
                let new_prio = old_prio.max(priority);
                if force {
                    let target_gen = if req <= pub_gen { pub_gen + 1 } else { req };
                    let new_state = if state == "leased" && req > pub_gen {
                        // Coalesce onto the already running fresh generation!
                        "leased"
                    } else {
                        "pending"
                    };
                    tx.execute(
                        "UPDATE analysis_jobs
                         SET requested_generation = ?1, state = ?2, priority = ?3,
                             next_attempt_at = 0, updated_at = ?4
                         WHERE key = ?5",
                        params![target_gen, new_state, new_prio, &now_str, &sk],
                    )?;
                    u64::try_from(target_gen).unwrap_or(1)
                } else {
                    if new_prio > old_prio {
                        tx.execute(
                            "UPDATE analysis_jobs SET priority = ?1, updated_at = ?2 WHERE key = ?3",
                            params![new_prio, &now_str, &sk],
                        )?;
                    }
                    u64::try_from(req).unwrap_or(1)
                }
            }
        };
        tx.commit()?;
        Ok(req_gen)
    }

    /// Atomically claims the highest-priority compatible job for `worker_id` whose `analyzer_id`
    /// is in `allowed_analyzers` (including recovering any job whose previous lease expired).
    pub fn claim(
        &mut self,
        worker_id: &str,
        allowed_analyzers: &[String],
        lease_secs: u64,
    ) -> Result<Option<ClaimedJob>> {
        if allowed_analyzers.is_empty() {
            return Ok(None);
        }
        let now = now_unix_s();
        let expires = now + i64::try_from(lease_secs.clamp(15, 3600)).unwrap_or(300);
        let now_str = Timestamp::now().to_string();

        let tx = self.db.transaction()?;
        // First expire any stale leases so they re-enter pending cleanly.
        tx.execute(
            "UPDATE analysis_jobs
             SET state = 'pending', lease_owner = NULL, lease_token = NULL,
                 lease_expires_at = NULL, updated_at = ?1
             WHERE state = 'leased' AND lease_expires_at IS NOT NULL AND lease_expires_at <= ?2",
            params![&now_str, now],
        )?;

        let placeholders: String = (0..allowed_analyzers.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT key, content_id, analyzer_id, analyzer_version, params_hash,
                    requested_generation, attempt
             FROM analysis_jobs
             WHERE state = 'pending' AND next_attempt_at <= ?1
               AND analyzer_id IN ({placeholders})
             ORDER BY priority DESC, next_attempt_at ASC, key ASC
             LIMIT 1"
        );

        let mut dyn_params: Vec<rusqlite::types::Value> =
            Vec::with_capacity(allowed_analyzers.len() + 1);
        dyn_params.push(rusqlite::types::Value::Integer(now));
        for a in allowed_analyzers {
            dyn_params.push(rusqlite::types::Value::Text(a.clone()));
        }

        let found: Option<(String, String, String, i64, String, i64, i64)> = tx
            .query_row(&sql, rusqlite::params_from_iter(dyn_params.iter()), |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .optional()?;

        let Some((sk, cid_s, analyzer_id, ver, params_hash, req_gen, prev_attempt)) = found else {
            tx.commit()?;
            return Ok(None);
        };

        let attempt = u64::try_from(prev_attempt).unwrap_or(0) + 1;
        let token = format!("lease-{}", random_hex(16));
        tx.execute(
            "UPDATE analysis_jobs
             SET state = 'leased', attempt = ?1, lease_owner = ?2, lease_token = ?3,
                 lease_expires_at = ?4, updated_at = ?5
             WHERE key = ?6",
            params![
                i64::try_from(attempt).unwrap_or(i64::MAX),
                worker_id,
                &token,
                expires,
                &now_str,
                &sk,
            ],
        )?;
        tx.commit()?;

        let content_id: ContentId = cid_s
            .parse()
            .map_err(|_| AnalysisError::BadInput(format!("corrupt content id {cid_s}")))?;
        Ok(Some(ClaimedJob {
            key: AnalysisKey {
                content_id,
                analyzer_id,
                analyzer_version: u32::try_from(ver).unwrap_or(1),
                params_hash,
            },
            storage_key: sk,
            generation: u64::try_from(req_gen).unwrap_or(1),
            attempt,
            lease_owner: worker_id.to_owned(),
            lease_token: token,
            lease_expires_at: expires,
        }))
    }

    /// Atomically claims one specific `AnalysisKey` if it is currently `pending` (or expired).
    /// Used by synchronous host execution so host and remote workers share one exact lease fence.
    pub fn claim_specific(
        &mut self,
        key: &AnalysisKey,
        worker_id: &str,
        lease_secs: u64,
    ) -> Result<Option<ClaimedJob>> {
        let sk = key.storage_key();
        let now = now_unix_s();
        let expires = now + i64::try_from(lease_secs.clamp(15, 3600)).unwrap_or(300);
        let now_str = Timestamp::now().to_string();

        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE analysis_jobs
             SET state = 'pending', lease_owner = NULL, lease_token = NULL,
                 lease_expires_at = NULL, updated_at = ?1
             WHERE key = ?2 AND state = 'leased'
               AND lease_expires_at IS NOT NULL AND lease_expires_at <= ?3",
            params![&now_str, &sk, now],
        )?;
        let row: Option<(i64, i64)> = tx
            .query_row(
                "SELECT requested_generation, attempt FROM analysis_jobs
                 WHERE key = ?1 AND state = 'pending'",
                [&sk],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((req_gen, prev_attempt)) = row else {
            tx.commit()?;
            return Ok(None);
        };
        let attempt = u64::try_from(prev_attempt).unwrap_or(0) + 1;
        let token = format!("lease-{}", random_hex(16));
        tx.execute(
            "UPDATE analysis_jobs
             SET state = 'leased', attempt = ?1, lease_owner = ?2, lease_token = ?3,
                 lease_expires_at = ?4, updated_at = ?5
             WHERE key = ?6",
            params![
                i64::try_from(attempt).unwrap_or(i64::MAX),
                worker_id,
                &token,
                expires,
                &now_str,
                &sk,
            ],
        )?;
        tx.commit()?;

        Ok(Some(ClaimedJob {
            key: key.clone(),
            storage_key: sk,
            generation: u64::try_from(req_gen).unwrap_or(1),
            attempt,
            lease_owner: worker_id.to_owned(),
            lease_token: token,
            lease_expires_at: expires,
        }))
    }

    /// Verifies that `(storage_key, worker_id, lease_token)` currently holds an unexpired lease.
    pub fn verify_lease(
        &self,
        storage_key: &str,
        worker_id: &str,
        lease_token: &str,
    ) -> Result<ClaimedJob> {
        let now = now_unix_s();
        let row: Option<(String, String, i64, String, i64, i64, String, String, i64)> = self
            .db
            .query_row(
                "SELECT content_id, analyzer_id, analyzer_version, params_hash,
                        requested_generation, attempt, lease_owner, lease_token, lease_expires_at
                 FROM analysis_jobs
                 WHERE key = ?1 AND state = 'leased'",
                [storage_key],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                    ))
                },
            )
            .optional()?;
        let Some((cid_s, analyzer_id, ver, params_hash, req_gen, attempt, owner, token, exp)) = row
        else {
            return Err(AnalysisError::StaleLease);
        };
        if owner != worker_id || token != lease_token || exp <= now {
            return Err(AnalysisError::StaleLease);
        }
        let content_id: ContentId = cid_s
            .parse()
            .map_err(|_| AnalysisError::BadInput(format!("corrupt content id {cid_s}")))?;
        Ok(ClaimedJob {
            key: AnalysisKey {
                content_id,
                analyzer_id,
                analyzer_version: u32::try_from(ver).unwrap_or(1),
                params_hash,
            },
            storage_key: storage_key.to_owned(),
            generation: u64::try_from(req_gen).unwrap_or(1),
            attempt: u64::try_from(attempt).unwrap_or(1),
            lease_owner: owner,
            lease_token: token,
            lease_expires_at: exp,
        })
    }

    /// Renews an active lease. Returns `StaleLease` (`409`) if expired or taken over.
    pub fn heartbeat(
        &mut self,
        storage_key: &str,
        worker_id: &str,
        lease_token: &str,
        lease_secs: u64,
    ) -> Result<i64> {
        let now = now_unix_s();
        let new_exp = now + i64::try_from(lease_secs.clamp(15, 3600)).unwrap_or(300);
        let now_str = Timestamp::now().to_string();
        let n = self.db.execute(
            "UPDATE analysis_jobs
             SET lease_expires_at = ?1, updated_at = ?2
             WHERE key = ?3 AND state = 'leased'
               AND lease_owner = ?4 AND lease_token = ?5
               AND lease_expires_at > ?6",
            params![new_exp, &now_str, storage_key, worker_id, lease_token, now],
        )?;
        if n == 0 {
            return Err(AnalysisError::StaleLease);
        }
        Ok(new_exp)
    }

    /// Per-attempt isolated staging directory for uploaded observations.
    #[must_use]
    pub fn staging_result_path(&self, storage_key: &str, attempt: u64) -> PathBuf {
        self.root
            .join("derived/.incoming/analysis")
            .join(key_hash(storage_key))
            .join(attempt.to_string())
            .join("observations.jsonl")
    }

    /// Per-attempt isolated scratch directory for server-prepared inputs.
    #[must_use]
    pub fn staging_input_dir(&self, storage_key: &str, attempt: u64) -> PathBuf {
        self.root
            .join("derived/.incoming/inputs")
            .join(key_hash(storage_key))
            .join(attempt.to_string())
    }

    /// Streams uploaded `observations.jsonl` into an isolated per-attempt file (no collision
    /// across competing workers or retries!).
    pub fn stage_result(
        &self,
        storage_key: &str,
        worker_id: &str,
        lease_token: &str,
        mut reader: impl Read,
    ) -> Result<u64> {
        let lease = self.verify_lease(storage_key, worker_id, lease_token)?;
        let target = self.staging_result_path(storage_key, lease.attempt);
        if let Some(parent) = target.parent() {
            create_dir_all_durable(parent).map_err(io_err(parent))?;
        }
        let mut f = File::create(&target).map_err(io_err(&target))?;
        let n = io::copy(&mut reader, &mut f).map_err(io_err(&target))?;
        f.flush()
            .and_then(|()| f.sync_all())
            .map_err(io_err(&target))?;
        Ok(n)
    }

    /// Validates the staged `observations.jsonl` outside the archive lock, rechecks the complete
    /// fence (`key + generation + lease_owner + lease_token + lease_expires_at`), publishes
    /// immutable `<run_id>/{manifest.json, observations.jsonl}`, atomically swaps `active.json`,
    /// updates `analysis.db` + bumps `revision`, and cleans up per-attempt scratch dirs.
    pub fn complete(
        &mut self,
        storage_key: &str,
        worker_id: &str,
        lease_token: &str,
        manifest_spec: &AnalyzerManifest,
        meta: CompletionMeta,
        max_duration_us: Option<i64>,
        summary_json: Option<serde_json::Value>,
        proposals: &[Proposal],
    ) -> Result<PublishedRun> {
        let lease = self.verify_lease(storage_key, worker_id, lease_token)?;
        let staged = self.staging_result_path(storage_key, lease.attempt);
        if !staged.is_file() {
            return Err(AnalysisError::BadInput(
                "no staged result uploaded for this attempt".into(),
            ));
        }

        // Step 1: Stream, hash, and validate staged observations against manifest & limits.
        let file = File::open(&staged).map_err(io_err(&staged))?;
        let validated = validate_jsonl_stream(
            BufReader::new(file),
            manifest_spec,
            max_duration_us,
            ValidationLimits::default(),
        )?;

        // Step 2: Recheck lease immediately before publishing immutable files.
        let lease2 = self.verify_lease(storage_key, worker_id, lease_token)?;
        if lease2.generation != lease.generation || lease2.attempt != lease.attempt {
            return Err(AnalysisError::StaleLease);
        }

        // Step 3: Publish immutable run files under `derived/analysis/<cid>/<analyzer>/v<N>/<hash>/<run_id>/`.
        let run_id = format!("run-{}", random_hex(12));
        let completed_at = Timestamp::now().to_string();
        let key_rel_dir = lease.key.relative_dir();
        let run_rel_dir = format!("{key_rel_dir}/{run_id}");
        let run_abs_dir = self.root.join(&run_rel_dir);
        create_dir_all_durable(&run_abs_dir).map_err(io_err(&run_abs_dir))?;

        let obs_rel = format!("{run_rel_dir}/observations.jsonl");
        let obs_abs = self.root.join(&obs_rel);
        fs::rename(&staged, &obs_abs).map_err(io_err(&obs_abs))?;

        let manifest = RunManifest {
            schema: 1,
            run_id: run_id.clone(),
            key: lease.key.clone(),
            generation: lease.generation,
            observations_blake3: validated.observations_blake3.clone(),
            observations_bytes: validated.observations_bytes,
            observation_count: validated.observation_count,
            kind_counts: validated.kind_counts.clone(),
            duration_us: meta.duration_us,
            sampled_frames: meta.sampled_frames,
            source_frame_count: meta.source_frame_count,
            coverage: meta.coverage,
            inputs: meta.inputs,
            worker_id: worker_id.to_owned(),
            completed_at: completed_at.clone(),
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
        let manifest_digest = blake3::hash(&manifest_bytes).to_hex().to_string();
        let manifest_rel = format!("{run_rel_dir}/manifest.json");
        write_durable(&run_abs_dir, "manifest.json", &manifest_bytes)
            .map_err(io_err(&run_abs_dir))?;
        fsync_dir(&run_abs_dir).map_err(io_err(&run_abs_dir))?;

        // Step 4: Transactionally verify fence one last time, atomically swap `active.json`,
        // and commit index rows + revision bump.
        let tx = self.db.transaction()?;
        let now = now_unix_s();
        let fenced: Option<(i64, String, String, i64)> = tx
            .query_row(
                "SELECT requested_generation, lease_owner, lease_token, lease_expires_at
                 FROM analysis_jobs WHERE key = ?1 AND state = 'leased'",
                [storage_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        match fenced {
            Some((g, o, t, exp))
                if u64::try_from(g).unwrap_or(0) == lease.generation
                    && o == worker_id
                    && t == lease_token
                    && exp > now => {}
            _ => return Err(AnalysisError::StaleLease),
        }

        // Durable active pointer written atomically (`active.json`).
        let key_abs_dir = self.root.join(&key_rel_dir);
        let ptr = ActiveRunPointer {
            schema: 1,
            generation: lease.generation,
            run_id: run_id.clone(),
            manifest_digest: manifest_digest.clone(),
        };
        let ptr_bytes = serde_json::to_vec_pretty(&ptr)?;
        write_durable(&key_abs_dir, "active.json", &ptr_bytes).map_err(io_err(&key_abs_dir))?;

        // Mark previous runs for this key inactive, insert new active run.
        tx.execute(
            "UPDATE analysis_runs SET active = 0 WHERE key = ?1",
            [storage_key],
        )?;
        tx.execute(
            "INSERT INTO analysis_runs(
                run_id, key, content_id, analyzer_id, analyzer_version, params_hash,
                generation, manifest_path, observations_path, observations_blake3,
                manifest_digest, active, completed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, ?12)",
            params![
                &run_id,
                storage_key,
                lease.key.content_id.to_string(),
                &lease.key.analyzer_id,
                i64::from(lease.key.analyzer_version),
                &lease.key.params_hash,
                i64::try_from(lease.generation).unwrap_or(i64::MAX),
                &manifest_rel,
                &obs_rel,
                &validated.observations_blake3,
                &manifest_digest,
                &completed_at,
            ],
        )?;
        for (schema_id, count) in &validated.kind_counts {
            tx.execute(
                "INSERT INTO analysis_kinds(run_id, schema_id, count) VALUES (?1, ?2, ?3)",
                params![
                    &run_id,
                    schema_id,
                    i64::try_from(*count).unwrap_or(i64::MAX)
                ],
            )?;
        }
        if let Some(sum) = summary_json {
            // Canonical version guard: never allow a lower-version late completion (e.g. v2) to
            // overwrite an active higher-version summary (e.g. v3) for the same (content, analyzer).
            let higher_exists: bool = tx
                .query_row(
                    "SELECT 1 FROM analysis_runs
                     WHERE content_id = ?1 AND analyzer_id = ?2 AND active = 1
                       AND (analyzer_version > ?3 OR (analyzer_version = ?3 AND generation > ?4))
                     LIMIT 1",
                    params![
                        lease.key.content_id.to_string(),
                        &lease.key.analyzer_id,
                        i64::from(lease.key.analyzer_version),
                        i64::try_from(lease.generation).unwrap_or(i64::MAX),
                    ],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !higher_exists {
                tx.execute(
                    "INSERT OR REPLACE INTO analysis_summaries(content_id, analyzer_id, run_id, summary_json)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        lease.key.content_id.to_string(),
                        &lease.key.analyzer_id,
                        &run_id,
                        serde_json::to_string(&sum)?,
                    ],
                )?;
            }
        }
        // Upsert materialized proposals (preserving existing accepted/rejected statuses!).
        for prop in proposals {
            let existing_status: Option<(String, Option<i64>)> = tx
                .query_row(
                    "SELECT status, decision_seq FROM analysis_proposals WHERE id = ?1 OR semantic_key = ?2 LIMIT 1",
                    params![&prop.id, &prop.semantic_key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let (status_s, dec_seq) = existing_status.unwrap_or_else(|| ("pending".into(), None));
            tx.execute(
                "INSERT OR REPLACE INTO analysis_proposals(
                    id, semantic_key, content_id, run_id, kind, body_json, status, decision_seq, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    &prop.id,
                    &prop.semantic_key,
                    lease.key.content_id.to_string(),
                    &run_id,
                    &prop.kind,
                    serde_json::to_string(prop)?,
                    &status_s,
                    dec_seq,
                    &completed_at,
                ],
            )?;
        }

        tx.execute(
            "UPDATE analysis_jobs
             SET published_generation = ?1, state = 'completed',
                 lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL,
                 last_error = NULL, updated_at = ?2
             WHERE key = ?3",
            params![
                i64::try_from(lease.generation).unwrap_or(i64::MAX),
                &completed_at,
                storage_key,
            ],
        )?;
        let revision = Self::bump_revision_tx(&tx)?;
        tx.commit()?;

        // Clean up attempt scratch dirs asynchronously/best-effort.
        if let Some(p) = staged.parent() {
            let _ = fs::remove_dir_all(p);
        }
        let _ = fs::remove_dir_all(self.staging_input_dir(storage_key, lease.attempt));

        Ok(PublishedRun {
            run_id,
            manifest,
            revision,
        })
    }

    /// Reports a classified failure for an active lease.
    /// Crucially, if a previous generation was already published, it remains active & accessible!
    pub fn fail(
        &mut self,
        storage_key: &str,
        worker_id: &str,
        lease_token: &str,
        kind: FailKind,
        error: &str,
    ) -> Result<()> {
        let lease = self.verify_lease(storage_key, worker_id, lease_token)?;
        let now = now_unix_s();
        let now_str = Timestamp::now().to_string();
        let backoff = (15_i64 << lease.attempt.min(6)).min(1800);
        let (new_state, next_at) = match kind {
            FailKind::Retryable if lease.attempt < 5 => ("pending", now + backoff),
            FailKind::Retryable | FailKind::Permanent => ("failed", now),
            FailKind::Unsupported => ("unsupported", now),
        };
        let tx = self.db.transaction()?;
        let n = tx.execute(
            "UPDATE analysis_jobs
             SET state = ?1, lease_owner = NULL, lease_token = NULL, lease_expires_at = NULL,
                 next_attempt_at = ?2, last_error = ?3, updated_at = ?4
             WHERE key = ?5 AND state = 'leased'
               AND lease_owner = ?6 AND lease_token = ?7",
            params![
                new_state,
                next_at,
                error,
                &now_str,
                storage_key,
                worker_id,
                lease_token,
            ],
        )?;
        if n == 0 {
            return Err(AnalysisError::StaleLease);
        }
        let _ = Self::bump_revision_tx(&tx)?;
        tx.commit()?;

        let staged = self.staging_result_path(storage_key, lease.attempt);
        if let Some(p) = staged.parent() {
            let _ = fs::remove_dir_all(p);
        }
        let _ = fs::remove_dir_all(self.staging_input_dir(storage_key, lease.attempt));
        Ok(())
    }

    /// Looks up the canonical active run for one `(content_id, analyzer_id)`, preferring the
    /// highest `analyzer_version` first, then the highest monotonic `generation`.
    pub fn active_run_for(&self, cid: ContentId, analyzer_id: &str) -> Result<Option<RunRow>> {
        self.db
            .query_row(
                "SELECT run_id, key, content_id, analyzer_id, analyzer_version, params_hash,
                        generation, manifest_path, observations_path, observations_blake3,
                        active, completed_at
                 FROM analysis_runs
                 WHERE content_id = ?1 AND analyzer_id = ?2 AND active = 1
                 ORDER BY analyzer_version DESC, generation DESC, completed_at DESC
                 LIMIT 1",
                params![cid.to_string(), analyzer_id],
                row_to_run,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Looks up an active run matching an exact [`AnalysisKey`] (`content_id`, `analyzer_id`,
    /// `analyzer_version`, and `params_hash`).
    pub fn active_run_for_key(&self, key: &AnalysisKey) -> Result<Option<RunRow>> {
        let sk = key.storage_key();
        self.db
            .query_row(
                "SELECT run_id, key, content_id, analyzer_id, analyzer_version, params_hash,
                        generation, manifest_path, observations_path, observations_blake3,
                        active, completed_at
                 FROM analysis_runs
                 WHERE key = ?1 AND active = 1
                 ORDER BY generation DESC
                 LIMIT 1",
                params![&sk],
                row_to_run,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Lists all active runs for one content ID across every analyzer.
    pub fn active_runs_for_content(&self, cid: ContentId) -> Result<Vec<RunRow>> {
        let mut st = self.db.prepare(
            "SELECT run_id, key, content_id, analyzer_id, analyzer_version, params_hash,
                    generation, manifest_path, observations_path, observations_blake3,
                    active, completed_at
             FROM analysis_runs
             WHERE content_id = ?1 AND active = 1
             ORDER BY analyzer_id ASC",
        )?;
        let rows = st.query_map([cid.to_string()], row_to_run)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Loads `RunManifest` and all `ObservationEnvelope`s for one [`RunRow`].
    pub fn load_run_observations(
        &self,
        run: &RunRow,
    ) -> Result<(RunManifest, Vec<ObservationEnvelope>)> {
        let mpath = self.root.join(&run.manifest_path);
        let mbytes = fs::read(&mpath).map_err(io_err(&mpath))?;
        let manifest: RunManifest = serde_json::from_slice(&mbytes)?;
        let opath = self.root.join(&run.observations_path);
        let text = fs::read_to_string(&opath).map_err(io_err(&opath))?;
        let mut obs = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            obs.push(serde_json::from_str::<ObservationEnvelope>(trimmed)?);
        }
        Ok((manifest, obs))
    }

    /// Reads all stored summaries for one `analyzer_id` (e.g. `"clip-quality"`).
    pub fn summaries_for(&self, analyzer_id: &str) -> Result<BTreeMap<String, serde_json::Value>> {
        let mut st = self.db.prepare(
            "SELECT content_id, summary_json FROM analysis_summaries WHERE analyzer_id = ?1",
        )?;
        let rows = st.query_map([analyzer_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = BTreeMap::new();
        for r in rows {
            let (cid, json_s) = r?;
            if let Ok(v) = serde_json::from_str(&json_s) {
                out.insert(cid, v);
            }
        }
        Ok(out)
    }

    /// Lists proposals filtered optionally by content ID and/or status.
    pub fn list_proposals(
        &self,
        content_id: Option<ContentId>,
        status: Option<ProposalStatus>,
    ) -> Result<Vec<Proposal>> {
        let status_s = status.map(status_to_str);
        let mut st = self.db.prepare(
            "SELECT body_json, status, decision_seq FROM analysis_proposals
             WHERE (?1 IS NULL OR content_id = ?1)
               AND (?2 IS NULL OR status = ?2)
             ORDER BY updated_at DESC, id ASC",
        )?;
        let cid_opt = content_id.map(|c| c.to_string());
        let rows = st.query_map(params![cid_opt, status_s], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (body, st_s, seq) = r?;
            if let Ok(mut p) = serde_json::from_str::<Proposal>(&body) {
                p.status = status_from_str(&st_s);
                p.decision_seq = seq.and_then(|x| u64::try_from(x).ok());
                out.push(p);
            }
        }
        Ok(out)
    }

    /// Loads one proposal by ID.
    pub fn get_proposal(&self, id: &str) -> Result<Option<Proposal>> {
        let row: Option<(String, String, Option<i64>)> = self
            .db
            .query_row(
                "SELECT body_json, status, decision_seq FROM analysis_proposals WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(row.and_then(|(body, st_s, seq)| {
            let mut p = serde_json::from_str::<Proposal>(&body).ok()?;
            p.status = status_from_str(&st_s);
            p.decision_seq = seq.and_then(|x| u64::try_from(x).ok());
            Some(p)
        }))
    }

    /// Reconciles materialized proposals in `derived/analysis.db` with the authoritative
    /// journaled `annotation_decisions` from `catalog/catalog.db`.
    pub fn reconcile_decisions(&mut self, decisions: &[AnnotationDecisionRow]) -> Result<usize> {
        if decisions.is_empty() {
            return Ok(0);
        }
        let mut by_proposal: HashMap<&str, (ProposalStatus, u64)> = HashMap::new();
        let mut by_semantic: HashMap<&str, (ProposalStatus, u64)> = HashMap::new();
        for row in decisions {
            let status = match row.body {
                AnnotationDecisionBody::Accepted(_) => ProposalStatus::Accepted,
                AnnotationDecisionBody::Rejected(_) => ProposalStatus::Rejected,
            };
            by_proposal.insert(row.proposal_id.as_str(), (status, row.seq));
            by_semantic.insert(row.semantic_key.as_str(), (status, row.seq));
        }

        // Fast read-only pre-check: avoid opening a write transaction on every proposal read when
        // every materialized proposal is already synchronized with the journaled decisions.
        let mut pending_updates: Vec<(String, ProposalStatus, u64)> = Vec::new();
        {
            let mut st = self
                .db
                .prepare("SELECT id, semantic_key, status, decision_seq FROM analysis_proposals")?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })?;
            for row in rows {
                let (id, sem, cur_st, cur_seq) = row?;
                if let Some(&(status, seq)) = by_proposal
                    .get(id.as_str())
                    .or_else(|| by_semantic.get(sem.as_str()))
                {
                    let want_st = status_to_str(status);
                    let want_seq = Some(i64::try_from(seq).unwrap_or(i64::MAX));
                    if cur_st != want_st || cur_seq != want_seq {
                        pending_updates.push((id, status, seq));
                    }
                }
            }
        }
        if pending_updates.is_empty() {
            return Ok(0);
        }

        let tx = self.db.transaction()?;
        let mut updated = 0usize;
        let now_str = Timestamp::now().to_string();
        for (id, status, seq) in pending_updates {
            let n = tx.execute(
                "UPDATE analysis_proposals SET status = ?1, decision_seq = ?2, updated_at = ?3
                 WHERE id = ?4 AND (status != ?1 OR decision_seq IS NOT ?2)",
                params![
                    status_to_str(status),
                    i64::try_from(seq).unwrap_or(i64::MAX),
                    &now_str,
                    &id,
                ],
            )?;
            updated += n;
        }
        if updated > 0 {
            let _ = Self::bump_revision_tx(&tx)?;
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Queue counts per analyzer (used by `GET /v1/jobs/overview`).
    pub fn queue_counts(&self) -> Result<Vec<AnalyzerQueueCounts>> {
        let mut st = self.db.prepare(
            "SELECT analyzer_id, state, COUNT(*) FROM analysis_jobs GROUP BY analyzer_id, state ORDER BY analyzer_id",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        let mut map: BTreeMap<String, AnalyzerQueueCounts> = BTreeMap::new();
        for r in rows {
            let (aid, state, cnt) = r?;
            let n = u64::try_from(cnt).unwrap_or(0);
            let entry = map
                .entry(aid.clone())
                .or_insert_with(|| AnalyzerQueueCounts {
                    analyzer_id: aid,
                    ..AnalyzerQueueCounts::default()
                });
            match state.as_str() {
                "pending" => entry.pending += n,
                "leased" => entry.leased += n,
                "completed" => entry.completed += n,
                "failed" => entry.failed += n,
                "unsupported" => entry.unsupported += n,
                _ => {}
            }
        }
        Ok(map.into_values().collect())
    }

    /// Recent/active jobs for inspection.
    pub fn list_jobs(&self, limit: usize) -> Result<Vec<JobStatusRow>> {
        let mut st = self.db.prepare(
            "SELECT key, content_id, analyzer_id, analyzer_version, state,
                    requested_generation, published_generation, attempt,
                    lease_owner, last_error, updated_at
             FROM analysis_jobs
             ORDER BY updated_at DESC
             LIMIT ?1",
        )?;
        let rows = st.query_map([i64::try_from(limit).unwrap_or(100)], |r| {
            Ok(JobStatusRow {
                key: r.get(0)?,
                content_id: r.get(1)?,
                analyzer_id: r.get(2)?,
                analyzer_version: u32::try_from(r.get::<_, i64>(3)?).unwrap_or(1),
                state: r.get(4)?,
                requested_generation: u64::try_from(r.get::<_, i64>(5)?).unwrap_or(0),
                published_generation: u64::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
                attempt: u64::try_from(r.get::<_, i64>(7)?).unwrap_or(0),
                lease_owner: r.get(8)?,
                last_error: r.get(9)?,
                updated_at: r.get(10)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Looks up one job row by storage key.
    pub fn get_job(&self, storage_key: &str) -> Result<Option<JobStatusRow>> {
        self.db
            .query_row(
                "SELECT key, content_id, analyzer_id, analyzer_version, state,
                        requested_generation, published_generation, attempt,
                        lease_owner, last_error, updated_at
                 FROM analysis_jobs WHERE key = ?1",
                [storage_key],
                |r| {
                    Ok(JobStatusRow {
                        key: r.get(0)?,
                        content_id: r.get(1)?,
                        analyzer_id: r.get(2)?,
                        analyzer_version: u32::try_from(r.get::<_, i64>(3)?).unwrap_or(1),
                        state: r.get(4)?,
                        requested_generation: u64::try_from(r.get::<_, i64>(5)?).unwrap_or(0),
                        published_generation: u64::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
                        attempt: u64::try_from(r.get::<_, i64>(7)?).unwrap_or(0),
                        lease_owner: r.get(8)?,
                        last_error: r.get(9)?,
                        updated_at: r.get(10)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Cleans abandoned temporary directories under `derived/.incoming/analysis` and
    /// `derived/.incoming/inputs` (safe at server startup).
    pub fn clean_abandoned_staging(&self) {
        for sub in ["derived/.incoming/analysis", "derived/.incoming/inputs"] {
            let p = self.root.join(sub);
            if p.is_dir() {
                let _ = fs::remove_dir_all(&p);
            }
        }
    }

    /// Rebuilds `analysis_runs`, `analysis_kinds`, `analysis_summaries`, and `analysis_jobs`
    /// completed state directly from durable `active.json` pointers under `derived/analysis/`.
    ///
    /// Guarantees full recovery after deleting `derived/analysis.db` or crashing after
    /// `active.json` publication!
    pub fn rebuild_from_disk(&mut self) -> Result<usize> {
        let base = self.root.join("derived/analysis");
        let mut discovered: Vec<(
            ActiveRunPointer,
            RunManifest,
            String,
            String,
            Vec<ObservationEnvelope>,
        )> = Vec::new();
        if base.is_dir() {
            walk_active_pointers(&self.root, &base, &mut discovered)?;
        }

        let tx = self.db.transaction()?;
        tx.execute("DELETE FROM analysis_runs", [])?;
        tx.execute("DELETE FROM analysis_kinds", [])?;
        tx.execute("DELETE FROM analysis_summaries", [])?;

        let count = discovered.len();
        for (ptr, manifest, manifest_rel, obs_rel, obs) in discovered {
            let sk = manifest.key.storage_key();
            tx.execute(
                "INSERT INTO analysis_runs(
                    run_id, key, content_id, analyzer_id, analyzer_version, params_hash,
                    generation, manifest_path, observations_path, observations_blake3,
                    manifest_digest, active, completed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, ?12)",
                params![
                    &manifest.run_id,
                    &sk,
                    manifest.key.content_id.to_string(),
                    &manifest.key.analyzer_id,
                    i64::from(manifest.key.analyzer_version),
                    &manifest.key.params_hash,
                    i64::try_from(ptr.generation).unwrap_or(i64::MAX),
                    &manifest_rel,
                    &obs_rel,
                    &manifest.observations_blake3,
                    &ptr.manifest_digest,
                    &manifest.completed_at,
                ],
            )?;
            for (schema_id, cnt) in &manifest.kind_counts {
                tx.execute(
                    "INSERT INTO analysis_kinds(run_id, schema_id, count) VALUES (?1, ?2, ?3)",
                    params![
                        &manifest.run_id,
                        schema_id,
                        i64::try_from(*cnt).unwrap_or(i64::MAX),
                    ],
                )?;
            }
            if manifest.key.analyzer_id == tapelib_analysis::quality::QUALITY_ANALYZER_ID {
                let higher_exists: bool = tx
                    .query_row(
                        "SELECT 1 FROM analysis_runs
                         WHERE content_id = ?1 AND analyzer_id = ?2 AND active = 1
                           AND (analyzer_version > ?3 OR (analyzer_version = ?3 AND generation > ?4))
                         LIMIT 1",
                        params![
                            manifest.key.content_id.to_string(),
                            &manifest.key.analyzer_id,
                            i64::from(manifest.key.analyzer_version),
                            i64::try_from(ptr.generation).unwrap_or(i64::MAX),
                        ],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                if !higher_exists {
                    let sum = project_clip_summary(&manifest, &obs);
                    tx.execute(
                        "INSERT OR REPLACE INTO analysis_summaries(content_id, analyzer_id, run_id, summary_json)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![
                            manifest.key.content_id.to_string(),
                            &manifest.key.analyzer_id,
                            &manifest.run_id,
                            serde_json::to_string(&sum)?,
                        ],
                    )?;
                }
            }
            tx.execute(
                "INSERT OR REPLACE INTO analysis_jobs(
                    key, content_id, analyzer_id, analyzer_version, params_hash,
                    requested_generation, published_generation, state, priority,
                    attempt, lease_owner, lease_token, lease_expires_at,
                    next_attempt_at, last_error, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, 'completed', 0, 1, NULL, NULL, NULL, 0, NULL, ?7)",
                params![
                    &sk,
                    manifest.key.content_id.to_string(),
                    &manifest.key.analyzer_id,
                    i64::from(manifest.key.analyzer_version),
                    &manifest.key.params_hash,
                    i64::try_from(ptr.generation).unwrap_or(i64::MAX),
                    &manifest.completed_at,
                ],
            )?;
        }
        let _ = Self::bump_revision_tx(&tx)?;
        tx.commit()?;
        self.clean_abandoned_staging();
        Ok(count)
    }
}

fn walk_active_pointers(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(
        ActiveRunPointer,
        RunManifest,
        String,
        String,
        Vec<ObservationEnvelope>,
    )>,
) -> Result<()> {
    for entry in fs::read_dir(dir).map_err(io_err(dir))? {
        let entry = entry.map_err(io_err(dir))?;
        let path = entry.path();
        if path.is_dir() {
            walk_active_pointers(root, &path, out)?;
        } else if path.file_name().and_then(|n| n.to_str()) == Some("active.json") {
            let Ok(ptr_bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(ptr) = serde_json::from_slice::<ActiveRunPointer>(&ptr_bytes) else {
                continue;
            };
            let Some(parent) = path.parent() else {
                continue;
            };
            let run_dir = parent.join(&ptr.run_id);
            let mpath = run_dir.join("manifest.json");
            let opath = run_dir.join("observations.jsonl");
            let (Ok(mbytes), Ok(obytes)) = (fs::read(&mpath), fs::read(&opath)) else {
                continue;
            };
            if blake3::hash(&mbytes).to_hex().as_str() != ptr.manifest_digest {
                continue;
            }
            let Ok(manifest) = serde_json::from_slice::<RunManifest>(&mbytes) else {
                continue;
            };
            if blake3::hash(&obytes).to_hex().as_str() != manifest.observations_blake3 {
                continue;
            }
            let text = String::from_utf8_lossy(&obytes);
            let mut obs = Vec::new();
            for line in text.lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty()
                    && let Ok(env) = serde_json::from_str::<ObservationEnvelope>(trimmed)
                {
                    obs.push(env);
                }
            }
            let mrel = mpath
                .strip_prefix(root)
                .unwrap_or(&mpath)
                .to_string_lossy()
                .into_owned();
            let orel = opath
                .strip_prefix(root)
                .unwrap_or(&opath)
                .to_string_lossy()
                .into_owned();
            out.push((ptr, manifest, mrel, orel, obs));
        }
    }
    Ok(())
}

fn row_to_run(r: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        run_id: r.get(0)?,
        key: r.get(1)?,
        content_id: r.get(2)?,
        analyzer_id: r.get(3)?,
        analyzer_version: u32::try_from(r.get::<_, i64>(4)?).unwrap_or(1),
        params_hash: r.get(5)?,
        generation: u64::try_from(r.get::<_, i64>(6)?).unwrap_or(1),
        manifest_path: r.get(7)?,
        observations_path: r.get(8)?,
        observations_blake3: r.get(9)?,
        active: r.get::<_, i64>(10)? != 0,
        completed_at: r.get(11)?,
    })
}

fn status_to_str(s: ProposalStatus) -> &'static str {
    match s {
        ProposalStatus::Pending => "pending",
        ProposalStatus::Accepted => "accepted",
        ProposalStatus::Rejected => "rejected",
        ProposalStatus::Superseded => "superseded",
    }
}

fn status_from_str(s: &str) -> ProposalStatus {
    match s {
        "accepted" => ProposalStatus::Accepted,
        "rejected" => ProposalStatus::Rejected,
        "superseded" => ProposalStatus::Superseded,
        _ => ProposalStatus::Pending,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapelib_analysis::key::compute_params_hash;
    use tapelib_analysis::manifest::clip_quality_manifest;

    #[test]
    fn lease_fencing_prevents_competing_workers_and_recovers_after_db_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AnalysisStore::open(dir.path()).unwrap();
        let m = clip_quality_manifest();
        let key = AnalysisKey {
            content_id: ContentId::of(b"video-bytes"),
            analyzer_id: m.id.clone(),
            analyzer_version: m.version,
            params_hash: compute_params_hash(&m, None).unwrap(),
        };

        store.enqueue(&key, 10, false).unwrap();
        // Worker A claims the job; Worker B gets None!
        let claim_a = store
            .claim("worker-a", std::slice::from_ref(&m.id), 60)
            .unwrap()
            .unwrap();
        assert!(
            store
                .claim("worker-b", std::slice::from_ref(&m.id), 60)
                .unwrap()
                .is_none()
        );

        // Worker B cannot stage or complete with a forged token.
        let jsonl = r#"{"kind":"scene.cut","schema":1,"start_us":1500000,"end_us":1500000,"confidence":0.9,"payload":{"strength":0.8}}"#;
        assert!(matches!(
            store.stage_result(&claim_a.storage_key, "worker-b", "fake", jsonl.as_bytes()),
            Err(AnalysisError::StaleLease)
        ));

        // Worker A stages & completes cleanly.
        store
            .stage_result(
                &claim_a.storage_key,
                "worker-a",
                &claim_a.lease_token,
                jsonl.as_bytes(),
            )
            .unwrap();
        let published = store
            .complete(
                &claim_a.storage_key,
                "worker-a",
                &claim_a.lease_token,
                &m,
                CompletionMeta {
                    duration_us: Some(5_000_000),
                    ..CompletionMeta::default()
                },
                Some(5_000_000),
                None,
                &[],
            )
            .unwrap();
        assert_eq!(published.manifest.observation_count, 1);

        // Concurrent force requests coalesce to generation 2!
        let g1 = store.enqueue(&key, 20, true).unwrap();
        let g2 = store.enqueue(&key, 20, true).unwrap();
        assert_eq!(g1, 2);
        assert_eq!(g2, 2);

        // If generation 2 fails, generation 1's active run remains intact!
        let claim_2 = store
            .claim("worker-b", std::slice::from_ref(&m.id), 60)
            .unwrap()
            .unwrap();
        assert_eq!(claim_2.generation, 2);
        store
            .fail(
                &claim_2.storage_key,
                "worker-b",
                &claim_2.lease_token,
                FailKind::Permanent,
                "oom",
            )
            .unwrap();
        let still_active = store
            .active_run_for(key.content_id, &m.id)
            .unwrap()
            .unwrap();
        assert_eq!(still_active.run_id, published.run_id);

        // Delete analysis.db completely and rebuild from `active.json` pointers!
        drop(store);
        fs::remove_file(dir.path().join("derived/analysis.db")).unwrap();
        let mut rebuilt = AnalysisStore::open(dir.path()).unwrap();
        let recovered = rebuilt.rebuild_from_disk().unwrap();
        assert_eq!(recovered, 1);
        let after = rebuilt
            .active_run_for(key.content_id, &m.id)
            .unwrap()
            .unwrap();
        assert_eq!(after.run_id, published.run_id);
    }

    #[test]
    fn canonical_run_prefers_higher_analyzer_version_over_older_high_generation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = AnalysisStore::open(dir.path()).unwrap();
        let cid = ContentId::of(b"fpv-analog-clip");

        // Publish a v2 run at generation 5 (simulating an archive upgraded after several forced v2 runs).
        let mut m_v2 = clip_quality_manifest();
        m_v2.version = 2;
        m_v2.outputs = vec![
            tapelib_analysis::manifest::OutputSchemaSpec {
                kind: "quality.segment".into(),
                schema: 2,
                required_fields: Vec::new(),
                allowed_types: std::collections::BTreeMap::new(),
            },
            tapelib_analysis::manifest::OutputSchemaSpec {
                kind: "scene.cut".into(),
                schema: 1,
                required_fields: Vec::new(),
                allowed_types: std::collections::BTreeMap::new(),
            },
        ];
        let key_v2 = AnalysisKey {
            content_id: cid,
            analyzer_id: m_v2.id.clone(),
            analyzer_version: 2,
            params_hash: compute_params_hash(&m_v2, None).unwrap(),
        };
        let v2_jsonl = r#"{"kind":"quality.segment","schema":2,"start_us":0,"end_us":2000000,"payload":{"sharpness":0.9,"exposure":0.9,"motion":0.2,"shake":0.1,"jerk":0.1,"mean_luma":0.5,"shadow_clip":0.0,"highlight_clip":0.0,"contrast":0.6}}"#;
        for _ in 0..5 {
            store.enqueue(&key_v2, 0, true).unwrap();
            let c = store.claim_specific(&key_v2, "w-v2", 60).unwrap().unwrap();
            store
                .stage_result(&c.storage_key, "w-v2", &c.lease_token, v2_jsonl.as_bytes())
                .unwrap();
            store
                .complete(
                    &c.storage_key,
                    "w-v2",
                    &c.lease_token,
                    &m_v2,
                    CompletionMeta {
                        duration_us: Some(2_000_000),
                        ..CompletionMeta::default()
                    },
                    Some(2_000_000),
                    Some(serde_json::json!({"version": 2})),
                    &[],
                )
                .unwrap();
        }

        // Now publish a current-version run at generation 1.
        let m_cur = clip_quality_manifest();
        let cur_ver = m_cur.version;
        assert!(cur_ver >= 3);
        let key_cur = AnalysisKey {
            content_id: cid,
            analyzer_id: m_cur.id.clone(),
            analyzer_version: cur_ver,
            params_hash: compute_params_hash(&m_cur, None).unwrap(),
        };
        let cur_jsonl = r#"{"kind":"quality.segment","schema":3,"start_us":0,"end_us":2000000,"payload":{"sharpness":0.7,"exposure":0.8,"motion":0.4,"shake":0.1,"jerk":0.1,"artifacts":0.55,"analog_artifacts":0.55,"digital_artifacts":0.1,"mean_luma":0.5,"shadow_clip":0.0,"highlight_clip":0.0,"contrast":0.6}}"#;
        store.enqueue(&key_cur, 0, false).unwrap();
        let c_cur = store
            .claim_specific(&key_cur, "w-cur", 60)
            .unwrap()
            .unwrap();
        assert_eq!(c_cur.generation, 1);
        store
            .stage_result(
                &c_cur.storage_key,
                "w-cur",
                &c_cur.lease_token,
                cur_jsonl.as_bytes(),
            )
            .unwrap();
        let pub_cur = store
            .complete(
                &c_cur.storage_key,
                "w-cur",
                &c_cur.lease_token,
                &m_cur,
                CompletionMeta {
                    duration_us: Some(2_000_000),
                    ..CompletionMeta::default()
                },
                Some(2_000_000),
                Some(serde_json::json!({"version": cur_ver})),
                &[],
            )
            .unwrap();

        // Canonical active run MUST be current version (gen 1), NOT v2 (gen 5)!
        let active = store.active_run_for(cid, &m_cur.id).unwrap().unwrap();
        assert_eq!(active.analyzer_version, cur_ver);
        assert_eq!(active.run_id, pub_cur.run_id);

        // Even if a late v2 generation 6 arrives, summary MUST NOT downgrade from current version!
        store.enqueue(&key_v2, 0, true).unwrap();
        let c2_late = store.claim_specific(&key_v2, "w-v2", 60).unwrap().unwrap();
        store
            .stage_result(
                &c2_late.storage_key,
                "w-v2",
                &c2_late.lease_token,
                v2_jsonl.as_bytes(),
            )
            .unwrap();
        store
            .complete(
                &c2_late.storage_key,
                "w-v2",
                &c2_late.lease_token,
                &m_v2,
                CompletionMeta {
                    duration_us: Some(2_000_000),
                    ..CompletionMeta::default()
                },
                Some(2_000_000),
                Some(serde_json::json!({"version": 2})),
                &[],
            )
            .unwrap();
        let sums = store.summaries_for(&m_cur.id).unwrap();
        assert_eq!(sums.get(&cid.to_string()).unwrap()["version"], cur_ver);

        // And surviving DB deletion + rebuild_from_disk MUST also pick current version consistently!
        drop(store);
        fs::remove_file(dir.path().join("derived/analysis.db")).unwrap();
        let mut rebuilt = AnalysisStore::open(dir.path()).unwrap();
        rebuilt.rebuild_from_disk().unwrap();
        let active_after = rebuilt.active_run_for(cid, &m_cur.id).unwrap().unwrap();
        assert_eq!(active_after.analyzer_version, cur_ver);
        let sums_after = rebuilt.summaries_for(&m_cur.id).unwrap();
        assert_eq!(
            sums_after.get(&cid.to_string()).unwrap()["version"],
            cur_ver
        );
    }
}
