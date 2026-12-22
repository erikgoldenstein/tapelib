//! What a person is told (J1, J2, J5, J6): the server's journal stream turned into a few
//! notifications. Levels are re-read from the server after each custody event and compared
//! with what was seen before, so a notification says what is true now, and history from
//! before the watcher started is never announced.

use std::collections::BTreeMap;

use serde::Deserialize;
use tapelib_core::event::{self, kind};
use tapelib_core::protection::Level;

use crate::IngestStatus;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub title: String,
    pub body: String,
    /// Something is wrong (shown as critical).
    pub urgent: bool,
}

/// One journal record as `GET /v1/events` sends it.
#[derive(Debug, Clone, Deserialize)]
pub struct Record {
    pub kind: String,
    #[serde(default)]
    pub payload: serde_json::Value,
}

#[derive(Debug, Default)]
pub struct Watch {
    seen: BTreeMap<String, (String, Option<Level>)>,
}

fn name(i: &IngestStatus) -> String {
    i.dir
        .as_deref()
        .and_then(|d| d.rsplit('/').next())
        .map_or_else(|| i.id.clone(), str::to_owned)
}

fn note(title: impl Into<String>, body: impl Into<String>, urgent: bool) -> Note {
    Note {
        title: title.into(),
        body: body.into(),
        urgent,
    }
}

impl Watch {
    /// Starts from the server's current state (nothing is announced for it).
    #[must_use]
    pub fn new(ingests: &[IngestStatus]) -> Self {
        let mut w = Self::default();
        w.remember(ingests);
        w
    }

    fn remember(&mut self, ingests: &[IngestStatus]) {
        for i in ingests {
            self.seen.insert(i.id.clone(), (i.state.clone(), i.level));
        }
    }

    /// Whether a record can change an ingest's state or level (then call [`Self::levels`]).
    #[must_use]
    pub fn affects_levels(r: &Record) -> bool {
        matches!(
            r.kind.as_str(),
            kind::SEAL | kind::FAILED | kind::VERIFICATION | kind::SWEEP | kind::RECLAIMED
        )
    }

    /// Notifications carried by a record itself.
    #[must_use]
    pub fn record(&self, r: &Record) -> Vec<Note> {
        let mut out = Vec::new();
        match r.kind.as_str() {
            kind::VERIFICATION => {
                if let Ok(v) = serde_json::from_value::<event::Verification>(r.payload.clone())
                    && !v.failed.is_empty()
                    && !v.tool.ends_with(" reclaim")
                {
                    out.push(note(
                        format!("Fixity failure at {}", v.location),
                        format!(
                            "{} file(s) did not verify; stop the server and run `tape repair` from a verified copy",
                            v.failed.len()
                        ),
                        true,
                    ));
                }
            }
            kind::RENDER => {
                if let Ok(rc) = serde_json::from_value::<event::RenderCreated>(r.payload.clone()) {
                    out.push(note(
                        "Render ready",
                        format!(
                            "{} is in the library",
                            rc.path.rsplit('/').next().unwrap_or("")
                        ),
                        false,
                    ));
                }
            }
            _ => {}
        }
        out
    }

    /// Notifications from the ingests' new states and levels.
    pub fn levels(&mut self, ingests: &[IngestStatus]) -> Vec<Note> {
        let mut out = Vec::new();
        for i in ingests {
            let before = self.seen.get(&i.id).cloned();
            let (state0, level0) = before.clone().unzip();
            let level0 = level0.flatten();
            if i.state == "sealed" && state0.as_deref() != Some("sealed") {
                out.push(note(
                    "Card copied",
                    format!(
                        "{} is sealed at home ({}); keep the card until it is safe to format",
                        name(i),
                        i.level
                            .map_or_else(|| "unknown".into(), |l| format!("{l:?}"))
                    ),
                    false,
                ));
            }
            if i.state == "failed" && state0.as_deref() != Some("failed") {
                out.push(note(
                    "Ingest failed — do not format the card",
                    format!(
                        "{}: {}",
                        name(i),
                        i.reason.as_deref().unwrap_or("see tapelib status")
                    ),
                    true,
                ));
            }
            let up = |l: Level| i.level >= Some(l) && level0 < Some(l);
            if up(Level::SafeToFormat) {
                out.push(note(
                    "Safe to format",
                    format!(
                        "{} has enough verified copies: its card can be formatted",
                        name(i)
                    ),
                    false,
                ));
            } else if before.is_some()
                && level0 >= Some(Level::SafeToFormat)
                && i.level < Some(Level::SafeToFormat)
            {
                out.push(note(
                    "Protection dropped",
                    format!(
                        "{} is now {} — do not format its card",
                        name(i),
                        i.level
                            .map_or_else(|| "unknown".into(), |l| format!("{l:?}"))
                    ),
                    true,
                ));
            }
        }
        self.remember(ingests);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ing(id: &str, state: &str, level: Option<Level>) -> IngestStatus {
        IngestStatus {
            id: id.into(),
            state: state.into(),
            source_kind: Some("card".into()),
            dir: Some(format!("ingests/20261207-1000_{id}")),
            reason: None,
            level,
            reduced_guarantee: None,
        }
    }

    #[test]
    fn history_is_quiet_changes_are_told() {
        let mut w = Watch::new(&[ing("A", "sealed", Some(Level::SafeToFormat))]);
        assert_eq!(
            w.levels(&[ing("A", "sealed", Some(Level::SafeToFormat))]),
            vec![]
        );
        // A new card: open, then sealed at Ingested, then safe to format.
        assert_eq!(w.levels(&[ing("B", "open", None)]), vec![]);
        let n = w.levels(&[ing("B", "sealed", Some(Level::Ingested))]);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].title, "Card copied");
        assert!(n[0].body.contains("20261207-1000_B") && n[0].body.contains("Ingested"));
        let n = w.levels(&[ing("B", "sealed", Some(Level::SafeToFormat))]);
        assert_eq!(n[0].title, "Safe to format");
        // Archived is above SafeToFormat: nothing more to say.
        assert_eq!(
            w.levels(&[ing("B", "sealed", Some(Level::Archived))]),
            vec![]
        );
        // Fixity takes a copy away: told, urgently.
        let n = w.levels(&[ing("B", "sealed", Some(Level::Ingested))]);
        assert!(n[0].urgent && n[0].title == "Protection dropped", "{n:?}");
        // A failure.
        let mut f = ing("C", "failed", None);
        f.reason = Some("source removed".into());
        let n = w.levels(&[f]);
        assert!(n[0].urgent && n[0].body.contains("source removed"));
    }

    #[test]
    fn failed_verifications_and_renders() {
        let w = Watch::default();
        let r = Record {
            kind: kind::VERIFICATION.into(),
            payload: serde_json::json!({"location": "nas", "method": "full", "ok": [], "failed": ["b3:" ], "tool": "t", "uncached": true}),
        };
        // An unparseable content ID: no note rather than a wrong one.
        assert_eq!(w.record(&r), vec![]);
        assert!(Watch::affects_levels(&r));
        let c = tapelib_core::id::ContentId::of(b"x");
        let r = Record {
            kind: kind::VERIFICATION.into(),
            payload: serde_json::json!({"location": "nas", "method": "full", "ok": [], "failed": [c, c], "tool": "t", "uncached": true}),
        };
        let n = w.record(&r);
        assert!(
            n[0].urgent
                && n[0].title == "Fixity failure at nas"
                && n[0].body.starts_with("2 file(s)")
                && n[0].body.contains("tape repair"),
            "{n:?}"
        );
        // Intentional travel reclaim clears a location's verification without alarming as corruption.
        let reclaim = Record {
            kind: kind::VERIFICATION.into(),
            payload: serde_json::json!({"location": "laptop/disk", "method": "copy", "ok": [], "failed": [c], "tool": "tapelib-agent 0.0.0 reclaim", "uncached": true}),
        };
        assert_eq!(w.record(&reclaim), vec![]);
        let r = Record {
            kind: kind::RENDER.into(),
            payload: serde_json::json!({"project": tapelib_core::id::ContentId::of(b"p"), "derived": tapelib_core::id::ContentId::of(b"d"), "path": "derived/render/x/edit.mov", "made": {}, "tool": "t"}),
        };
        assert_eq!(w.record(&r)[0].body, "edit.mov is in the library");
        assert!(!Watch::affects_levels(&r));
    }
}

/// Posts each notification as JSON (`{"title", "body", "urgent"}`) to a URL: chat bridges,
/// ntfy, Home Assistant, … A failed post is logged, never retried (notifications are not
/// custody).
#[derive(Debug)]
pub struct Webhook {
    url: String,
    http: reqwest::blocking::Client,
}

impl Webhook {
    pub fn new(url: &str) -> tapelib_ingest::Result<Self> {
        // A public endpoint: the system's trusted roots (the mTLS client never uses them).
        let http = reqwest::blocking::Client::builder()
            .use_rustls_tls()
            .tls_built_in_native_certs(true)
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| tapelib_ingest::Error::Target(e.to_string()))?;
        Ok(Self {
            url: url.to_owned(),
            http,
        })
    }

    pub fn send(&self, n: &Note) {
        let r = self
            .http
            .post(&self.url)
            .json(&serde_json::json!({"title": n.title, "body": n.body, "urgent": n.urgent}))
            .send()
            .and_then(reqwest::blocking::Response::error_for_status);
        if let Err(e) = r {
            eprintln!("[tapelib] webhook {}: {e}", self.url);
        }
    }
}
