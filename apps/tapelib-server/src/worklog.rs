//! Pending job queue overview and combined durable journal + live operational work logs.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tapelib_store::Archive;

use crate::analysis::AnalysisRuntime;
use crate::config::AnalysisExecutor;

const MAX_LIVE_LOGS: usize = 200;

/// One job queue summary for the Settings & Workers dashboard.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PendingJobQueue {
    pub kind: String,
    pub recipe: String,
    pub waiting: usize,
    pub completed: usize,
    /// `worker`, `host`, `both`, or `off`.
    pub executor: String,
}

/// One durable journal work entry or live operational/error log entry.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct WorkLogEntry {
    pub ts: String,
    pub seq: Option<u64>,
    /// `"journal"` (permanent, survives restarts) or `"live"` (in-memory operational/error log).
    pub source: String,
    /// `"ok"`, `"info"`, `"warn"`, or `"error"`.
    pub level: String,
    pub kind: String,
    pub actor: String,
    pub summary: String,
    pub detail: Option<String>,
}

/// `GET /v1/jobs/overview` response: pending queues + quarantined count + work history & logs.
#[derive(Debug, Clone, Default, Serialize, Deserialize, utoipa::ToSchema)]
pub struct WorkOverview {
    pub pending: Vec<PendingJobQueue>,
    pub total_waiting: usize,
    pub quarantined: usize,
    pub logs: Vec<WorkLogEntry>,
}

/// In-memory ring buffer of live operational & error logs (worker check-ins, failures, host runs).
#[derive(Debug, Default)]
pub struct LiveLog {
    entries: Mutex<VecDeque<WorkLogEntry>>,
}

impl LiveLog {
    pub fn push(
        &self,
        level: &str,
        kind: &str,
        actor: impl Into<String>,
        summary: impl Into<String>,
        detail: Option<String>,
    ) {
        let entry = WorkLogEntry {
            ts: jiff::Timestamp::now().to_string(),
            seq: None,
            source: "live".to_owned(),
            level: level.to_owned(),
            kind: kind.to_owned(),
            actor: actor.into(),
            summary: summary.into(),
            detail,
        };
        if let Ok(mut g) = self.entries.lock() {
            if g.len() >= MAX_LIVE_LOGS {
                g.pop_front();
            }
            g.push_back(entry);
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> Vec<WorkLogEntry> {
        self.entries
            .lock()
            .map(|g| g.iter().rev().cloned().collect())
            .unwrap_or_default()
    }
}

/// Computes pending + completed counts for every standard derivative, render, and modular analysis queue.
pub fn compute_pending_queues(
    archive: &Archive,
    analysis_mode: AnalysisExecutor,
    analysis_rt: &AnalysisRuntime,
) -> tapelib_store::Result<(Vec<PendingJobQueue>, usize)> {
    const WORKER_TOOL: &str = concat!("tapelib-worker ", env!("CARGO_PKG_VERSION"));
    let derivs = archive.catalog().derivatives()?;
    let health = archive.catalog().health()?;
    let quarantined = health.values().filter(|h| !h.ok).count();

    let analysis_exec = match analysis_mode {
        AnalysisExecutor::Off => "off",
        AnalysisExecutor::Worker => "worker",
        AnalysisExecutor::Host => "host",
        AnalysisExecutor::Both => "both",
    };

    let specs: &[(&str, &str, u32, &str)] = &[
        ("proxy", "h264-gop12-half", 1, "worker"),
        (
            "sprite",
            "sprite-160",
            crate::media::CURRENT_SPRITE_VERSION,
            "worker",
        ),
        ("hls", "hls-720", 1, "worker"),
        ("waveform", "waveform", 1, "worker"),
        ("thumb", "thumb-512", 1, "worker"),
    ];

    let mut pending = Vec::with_capacity(specs.len() + analysis_rt.registry.len() + 1);
    for &(kind, recipe, version, executor) in specs {
        let completed = derivs
            .iter()
            .filter(|((_, r), d)| r == recipe && d.recipes_version >= version)
            .count();
        let waiting = if executor == "off" {
            0
        } else {
            archive
                .derivative_jobs(kind, recipe, version, WORKER_TOOL)?
                .len()
        };
        pending.push(PendingJobQueue {
            kind: kind.to_owned(),
            recipe: recipe.to_owned(),
            waiting,
            completed,
            executor: executor.to_owned(),
        });
    }

    // Modular analyzers from `derived/analysis.db` (+ legacy v2 count fallback).
    if let Ok(store) = analysis_rt.store.lock() {
        let counts = store.queue_counts().unwrap_or_default();
        for m in &analysis_rt.registry {
            let c = counts.iter().find(|x| x.analyzer_id == m.id);
            let waiting = if analysis_exec == "off" {
                0
            } else {
                c.map_or(0, |x| usize::try_from(x.pending + x.leased).unwrap_or(0))
            };
            let completed = c.map_or(0, |x| usize::try_from(x.completed).unwrap_or(0));
            pending.push(PendingJobQueue {
                kind: "analysis".to_owned(),
                recipe: format!("{}@v{}", m.id, m.version),
                waiting,
                completed,
                executor: analysis_exec.to_owned(),
            });
        }
    }

    let renders_waiting = archive.render_jobs()?.len();
    let renders_done = archive.catalog().renders()?.len();
    pending.push(PendingJobQueue {
        kind: "render".to_owned(),
        recipe: "project-render".to_owned(),
        waiting: renders_waiting,
        completed: renders_done,
        executor: "worker".to_owned(),
    });

    Ok((pending, quarantined))
}

/// Reads the newest `limit` durable entries from `<journal_dir>/<YYYY>/<YYYY-MM-DD>.jsonl`
/// without holding the archive lock.
#[must_use]
pub fn read_journal_tail(journal_dir: &Path, limit: usize) -> Vec<WorkLogEntry> {
    let mut files = collect_jsonl_files(journal_dir);
    // Paths sort chronologically because names are `<YYYY>/<YYYY-MM-DD>.jsonl`; reverse for newest first.
    files.sort();
    files.reverse();

    let mut out = Vec::with_capacity(limit.min(200));
    for path in files {
        if out.len() >= limit {
            break;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines().rev() {
            if out.len() >= limit {
                break;
            }
            if line.trim().is_empty() {
                continue;
            }
            if let Some(entry) = parse_journal_line(line) {
                out.push(entry);
            }
        }
    }
    out
}

fn collect_jsonl_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() {
            out.extend(collect_jsonl_files(&p));
        } else if p.extension().is_some_and(|e| e == "jsonl") {
            out.push(p);
        }
    }
    out
}

fn parse_journal_line(line: &str) -> Option<WorkLogEntry> {
    let v: Value = serde_json::from_str(line).ok()?;
    let seq = v.get("seq").and_then(Value::as_u64);
    let ts = v.get("ts").and_then(Value::as_str)?.to_owned();
    let actor = v
        .get("actor")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let kind = v
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("event")
        .to_owned();
    let payload = v.get("payload").unwrap_or(&Value::Null);

    let (level, summary) = summarize_event(&kind, payload);
    // Redact raw annotation payloads (person names, notes, coordinates) from operational worklogs.
    let detail = if matches!(
        kind.as_str(),
        tapelib_core::event::kind::ANNOTATION_ACCEPTED
            | tapelib_core::event::kind::ANNOTATION_REJECTED
    ) {
        None
    } else {
        serde_json::to_string(payload).ok().map(|s| {
            if s.len() > 600 {
                format!("{}…", &s[..600])
            } else {
                s
            }
        })
    };

    Some(WorkLogEntry {
        ts,
        seq,
        source: "journal".to_owned(),
        level: level.to_owned(),
        kind,
        actor,
        summary,
        detail,
    })
}

fn short_id(s: &str) -> &str {
    if s.len() > 22 { &s[..22] } else { s }
}

#[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
fn summarize_event(kind: &str, p: &Value) -> (&'static str, String) {
    use tapelib_core::event::kind as k;
    match kind {
        k::DERIVED => {
            let dk = p.get("kind").and_then(Value::as_str).unwrap_or("derived");
            let recipe = p.get("recipe").and_then(Value::as_str).unwrap_or("?");
            let cid = p
                .get("content")
                .and_then(Value::as_str)
                .map_or("?", short_id);
            let tool = p.get("tool").and_then(Value::as_str).unwrap_or("");
            let extra = if dk == "analysis" {
                p.pointer("/made/summary")
                    .and_then(Value::as_str)
                    .map(|s| format!(" — {s}"))
                    .unwrap_or_default()
            } else {
                p.pointer("/made/bytes")
                    .and_then(Value::as_u64)
                    .map(|b| format!(" ({:.1} MiB)", b as f64 / (1024.0 * 1024.0)))
                    .unwrap_or_default()
            };
            (
                "ok",
                format!("Built {dk} ({recipe}) for {cid}{extra} via {tool}"),
            )
        }
        k::HEALTH => {
            let ok = p.get("ok").and_then(Value::as_bool).unwrap_or(true);
            let cid = p
                .get("content")
                .and_then(Value::as_str)
                .map_or("?", short_id);
            if ok {
                ("ok", format!("Decode health OK for {cid}"))
            } else {
                let err = p
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("decode failed");
                ("error", format!("Quarantined {cid}: {err}"))
            }
        }
        k::RENDER => {
            let proj = p
                .get("project")
                .and_then(Value::as_str)
                .map_or("?", short_id);
            let tool = p.get("tool").and_then(Value::as_str).unwrap_or("");
            (
                "ok",
                format!("Completed render for project {proj} via {tool}"),
            )
        }
        k::SEAL => {
            let id = p.get("ingest").and_then(Value::as_str).unwrap_or("?");
            let dir = p.get("dir").and_then(Value::as_str).unwrap_or("");
            ("ok", format!("Sealed ingest {id} ({dir})"))
        }
        k::VERIFIED => {
            let id = p.get("ingest").and_then(Value::as_str).unwrap_or("?");
            let n = p.get("store_reread").and_then(Value::as_u64).unwrap_or(0);
            ("ok", format!("Verified ingest {id} ({n} file(s) re-read)"))
        }
        k::ANNOTATION_ACCEPTED => {
            let ak = p
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("annotation");
            let pid = p.get("proposal_id").and_then(Value::as_str).unwrap_or("?");
            ("ok", format!("Accepted {ak} proposal ({pid})"))
        }
        k::ANNOTATION_REJECTED => {
            let ak = p
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("annotation");
            let pid = p.get("proposal_id").and_then(Value::as_str).unwrap_or("?");
            ("info", format!("Rejected {ak} proposal ({pid})"))
        }
        k::FAILED => {
            let id = p.get("ingest").and_then(Value::as_str).unwrap_or("?");
            let reason = p.get("reason").and_then(Value::as_str).unwrap_or("failed");
            ("error", format!("Ingest {id} failed: {reason}"))
        }
        k::DETECTED => {
            let id = p.get("ingest").and_then(Value::as_str).unwrap_or("?");
            let src = p.get("source_kind").and_then(Value::as_str).unwrap_or("?");
            ("info", format!("Detected {src} ingest {id}"))
        }
        k::SCANNED => {
            let id = p.get("ingest").and_then(Value::as_str).unwrap_or("?");
            ("info", format!("Scanned ingest {id}"))
        }
        k::STAGED => {
            let id = p.get("ingest").and_then(Value::as_str).unwrap_or("?");
            let n = p
                .pointer("/manifest/entries")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            ("info", format!("Staged ingest {id} ({n} file(s))"))
        }
        k::SWEEP => {
            let loc = p.get("location").and_then(Value::as_str).unwrap_or("?");
            let count = p.get("covered").and_then(Value::as_u64).unwrap_or(0);
            let excl = p
                .get("excluded")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if excl > 0 {
                (
                    "warn",
                    format!("Fixity sweep on {loc}: {count} renewed, {excl} excluded"),
                )
            } else {
                ("ok", format!("Fixity sweep on {loc}: {count} renewed"))
            }
        }
        k::VERIFICATION => {
            let loc = p.get("location").and_then(Value::as_str).unwrap_or("?");
            let ok = p.get("ok").and_then(Value::as_array).map_or(0, Vec::len);
            let fail = p
                .get("failed")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if fail > 0 {
                (
                    "error",
                    format!("Verification on {loc}: {ok} ok, {fail} FAILED"),
                )
            } else {
                ("ok", format!("Verified {ok} file(s) on {loc}"))
            }
        }
        k::TAGS => {
            let n = p
                .get("contents")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            ("info", format!("Updated project tags on {n} clip(s)"))
        }
        k::PROJECT => {
            let name = p.get("name").and_then(Value::as_str).unwrap_or("project");
            ("info", format!("Queued render project '{name}'"))
        }
        k::SHOOT => ("info", "Recorded shoot organization decision".to_owned()),
        k::CLOCK => {
            let dev = p.get("device").and_then(Value::as_str).unwrap_or("device");
            ("info", format!("Recorded clock offset period for {dev}"))
        }
        k::PROBED => {
            let cid = p
                .get("content")
                .and_then(Value::as_str)
                .map_or("?", short_id);
            ("info", format!("Probed media metadata for {cid}"))
        }
        k::LOCATION => {
            let store = p.get("store").and_then(Value::as_str).unwrap_or("store");
            ("info", format!("Declared storage location ({store})"))
        }
        k::OVERRIDE => {
            let id = p.get("ingest").and_then(Value::as_str).unwrap_or("?");
            let by = p.get("by").and_then(Value::as_str).unwrap_or("user");
            ("warn", format!("Format override on ingest {id} by {by}"))
        }
        k::RECLAIMED => {
            let id = p.get("ingest").and_then(Value::as_str).unwrap_or("?");
            ("info", format!("Reclaimed travel ingest {id}"))
        }
        _ => ("info", format!("Recorded {kind}")),
    }
}
