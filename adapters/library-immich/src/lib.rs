//! Immich dates (decision D3). Immich indexes the read-only originals as an external library;
//! this adapter compares three dates per asset, the way version control merges:
//! - **base**: what the file's own metadata says (what Immich read when indexing),
//! - **tapelib**: the corrected date (clock periods, decisions),
//! - **Immich**: what Immich shows now.
//!
//! Immich ≠ base means someone edited it in Immich; tapelib ≠ base means tapelib corrected it.
//! Nothing the other side's user edited is ever overwritten. Mode `independent` (default) only
//! reads; `tapelib-to-immich` pushes dates where Immich still shows the base or tapelib's last
//! push; `immich-to-tapelib` turns Immich edits into suggestions. Files are never written.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    Independent,
    TapelibToImmich,
    ImmichToTapelib,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub url: String,
    pub api_key: String,
    /// How Immich sees the archive root (`/mnt/tapelib` for `/srv/tapelib`).
    pub path_prefix: String,
    #[serde(default)]
    pub mode: Mode,
    /// Differences up to this many seconds count as equal (sub-second and rounding).
    #[serde(default = "one")]
    pub tolerance_s: i64,
    /// What Immich's external library indexes: `originals`, or `by-shoot` (the views with
    /// tapelib's XMP sidecars, recommended: Immich keeps a date edit only by writing a sidecar
    /// beside the file, which a read-only archive refuses, so it reverts every edit).
    #[serde(default)]
    pub library: Library,
    /// Push mode re-reads what it pushed after this many seconds; a date Immich did not keep
    /// is reported as reverted, never as pushed.
    #[serde(default = "ten")]
    pub verify_after_s: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Library {
    #[default]
    Originals,
    ByShoot,
}

fn one() -> i64 {
    1
}

fn ten() -> u64 {
    10
}

/// One original as tapelib sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub content: String,
    /// Path under the archive root (`originals/…/files/…`).
    pub path: String,
    pub base: Option<Timestamp>,
    pub tapelib: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Outcome {
    /// Immich shows tapelib's date (within tolerance).
    Same,
    /// Immich shows another date; nothing written (independent mode, or an Immich edit).
    Differs {
        immich: Timestamp,
        edited_in_immich: bool,
    },
    /// tapelib's date was pushed, and Immich still showed it when re-read.
    Pushed { from: Timestamp, to: Timestamp },
    /// tapelib's date was pushed, but Immich went back to `shown` (it could not write its
    /// sidecar: a read-only library). Not remembered as pushed.
    Reverted { to: Timestamp, shown: Timestamp },
    /// An Immich edit offered as a correction (immich-to-tapelib).
    Suggested { immich: Timestamp },
    /// Immich does not know the file (not indexed yet, other prefix).
    NotInImmich,
    /// No date on tapelib's side.
    NoDate,
}

/// The decision for one asset; `last_pushed` is what tapelib wrote to Immich before, if anything.
#[must_use]
pub fn decide(
    item: &Item,
    immich: Option<Timestamp>,
    last_pushed: Option<Timestamp>,
    mode: Mode,
    tol_s: i64,
) -> Outcome {
    let Some(shown) = immich else {
        return Outcome::NotInImmich;
    };
    let Some(ours) = item.tapelib else {
        return Outcome::NoDate;
    };
    let eq = |a: Timestamp, b: Timestamp| a.duration_since(b).as_secs().abs() <= tol_s;
    if eq(shown, ours) {
        return Outcome::Same;
    }
    let untouched =
        item.base.is_some_and(|b| eq(shown, b)) || last_pushed.is_some_and(|p| eq(shown, p));
    match mode {
        Mode::TapelibToImmich if untouched => Outcome::Pushed {
            from: shown,
            to: ours,
        },
        Mode::ImmichToTapelib if !untouched => Outcome::Suggested { immich: shown },
        _ => Outcome::Differs {
            immich: shown,
            edited_in_immich: !untouched,
        },
    }
}

/// Read access (and, in push mode, date writes) to an Immich server.
#[derive(Debug)]
pub struct Immich {
    cfg: Config,
    http: reqwest::blocking::Client,
}

#[derive(Debug, Deserialize)]
struct Search {
    assets: Page,
}
#[derive(Debug, Deserialize)]
struct Page {
    items: Vec<Asset>,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Asset {
    id: String,
    original_path: String,
    #[serde(default)]
    exif_info: Option<Exif>,
    file_created_at: Option<Timestamp>,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Exif {
    date_time_original: Option<Timestamp>,
}

pub type Error = Box<dyn std::error::Error + Send + Sync>;

impl Immich {
    pub fn new(cfg: Config) -> Result<Self, Error> {
        let http = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        Ok(Self { cfg, http })
    }

    /// The asset Immich holds for an archive path, with the date it shows.
    pub fn find(&self, path: &str) -> Result<Option<(String, Timestamp)>, Error> {
        let full = format!("{}/{}", self.cfg.path_prefix.trim_end_matches('/'), path);
        let r: Search = self
            .http
            .post(format!(
                "{}/api/search/metadata",
                self.cfg.url.trim_end_matches('/')
            ))
            .header("x-api-key", &self.cfg.api_key)
            .json(&serde_json::json!({ "originalPath": full, "withExif": true }))
            .send()?
            .error_for_status()?
            .json()?;
        Ok(r.assets
            .items
            .into_iter()
            .find(|a| a.original_path == full)
            .and_then(|a| {
                let t = a
                    .exif_info
                    .and_then(|e| e.date_time_original)
                    .or(a.file_created_at)?;
                Some((a.id, t))
            }))
    }

    fn set_date(&self, id: &str, t: Timestamp) -> Result<(), Error> {
        self.http
            .put(format!(
                "{}/api/assets/{id}",
                self.cfg.url.trim_end_matches('/')
            ))
            .header("x-api-key", &self.cfg.api_key)
            .json(&serde_json::json!({ "dateTimeOriginal": t.to_string() }))
            .send()?
            .error_for_status()?;
        Ok(())
    }

    /// Compares (and in push mode, pushes) every item. `pushed` is the adapter's memory of
    /// what it wrote, keyed by content; the caller persists it.
    pub fn run(
        &self,
        items: &[Item],
        pushed: &mut BTreeMap<String, Timestamp>,
    ) -> Result<Vec<(String, Outcome)>, Error> {
        let mut out = Vec::new();
        let mut written = Vec::new();
        for it in items {
            let found = self.find(&it.path)?;
            let o = decide(
                it,
                found.as_ref().map(|f| f.1),
                pushed.get(&it.content).copied(),
                self.cfg.mode,
                self.cfg.tolerance_s,
            );
            if let (Outcome::Pushed { to, .. }, Some((id, _))) = (&o, &found) {
                self.set_date(id, *to)?;
                pushed.insert(it.content.clone(), *to);
                written.push((out.len(), it, *to));
            }
            out.push((it.content.clone(), o));
        }
        // Immich applies an edit, then re-reads the file and its sidecar: a date it could not
        // store comes back a moment later. Only what is still there counts as pushed.
        if !written.is_empty() {
            std::thread::sleep(std::time::Duration::from_secs(self.cfg.verify_after_s));
            for (i, it, to) in written {
                let shown = self.find(&it.path)?.map(|f| f.1);
                if let Some(shown) =
                    shown.filter(|s| s.duration_since(to).as_secs().abs() > self.cfg.tolerance_s)
                {
                    pushed.remove(&it.content);
                    out[i].1 = Outcome::Reverted { to, shown };
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn t(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn three_way() {
        let it = Item {
            content: "c".into(),
            path: "p".into(),
            base: Some(t("2024-01-01T10:00:00Z")),
            tapelib: Some(t("2024-01-01T09:00:00Z")),
        };
        let base = it.base;
        let edited = Some(t("2023-12-31T12:00:00Z"));
        assert_eq!(
            decide(&it, it.tapelib, None, Mode::Independent, 1),
            Outcome::Same
        );
        assert!(matches!(
            decide(&it, base, None, Mode::Independent, 1),
            Outcome::Differs {
                edited_in_immich: false,
                ..
            }
        ));
        assert!(matches!(
            decide(&it, base, None, Mode::TapelibToImmich, 1),
            Outcome::Pushed { .. }
        ));
        // An Immich edit is never overwritten, and becomes a suggestion only when asked.
        assert!(matches!(
            decide(&it, edited, None, Mode::TapelibToImmich, 1),
            Outcome::Differs {
                edited_in_immich: true,
                ..
            }
        ));
        assert!(matches!(
            decide(&it, edited, None, Mode::ImmichToTapelib, 1),
            Outcome::Suggested { .. }
        ));
        // After a later tapelib correction, a value tapelib pushed itself may be replaced.
        let pushed = Some(t("2024-01-01T09:30:00Z"));
        assert!(matches!(
            decide(&it, pushed, pushed, Mode::TapelibToImmich, 1),
            Outcome::Pushed { .. }
        ));
        assert_eq!(
            decide(&it, None, None, Mode::TapelibToImmich, 1),
            Outcome::NotInImmich
        );
    }
}
