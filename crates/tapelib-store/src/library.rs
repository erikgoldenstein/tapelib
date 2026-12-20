//! The library side of the archive: probes journaled after each seal, and the organizer run
//! over the catalog (clips and shoots are derived, never stored as truth).

use jiff::Timestamp;
use tapelib_core::event::{self, ClockPeriod, kind};
use tapelib_core::id::{ContentId, IngestId};
use tapelib_organize::{Clip, FileFact, Settings, Shoot};

use crate::{Archive, Result};

/// Reader identity journaled with each probe.
pub const PROBE_TOOL: &str = concat!("tapelib-media ", env!("CARGO_PKG_VERSION"));

impl Archive {
    /// Probes every content this archive holds that has no probe by the current reader yet
    /// (header reads only; nothing is decoded). Returns how many were probed.
    pub fn probe_new(&mut self) -> Result<usize> {
        let have = self.catalog.probes()?;
        let todo: Vec<ContentId> = self
            .catalog
            .sealed_contents()?
            .into_iter()
            .map(|(c, _)| c)
            .filter(|c| have.get(c).is_none_or(|(t, _)| t != PROBE_TOOL))
            .collect();
        let mut n = 0;
        for c in todo {
            let Some(p) = self.content_path(c)? else {
                continue;
            };
            let probe = tapelib_media::probe(&p);
            let probe = serde_json::to_value(&probe).unwrap_or_default();
            self.record(
                kind::PROBED,
                &event::Probed {
                    content: c,
                    tool: PROBE_TOOL.into(),
                    probe,
                },
            )?;
            n += 1;
        }
        Ok(n)
    }

    /// Journals a person's shoot decision (rename, merge, split).
    pub fn add_shoot_decision(&mut self, d: &tapelib_core::event::ShootDecision) -> Result<()> {
        self.record(kind::SHOOT, d).map(|_| ())
    }

    /// Journals a clock period (a measurement or a user entry).
    pub fn add_clock_period(&mut self, p: &ClockPeriod) -> Result<()> {
        self.record(kind::CLOCK, p).map(|_| ())
    }

    /// Clips (deduplicated across re-ingests) and shoots, from the catalog's facts.
    pub fn organize(&self, s: &Settings) -> Result<(Vec<Clip>, Vec<Shoot>)> {
        organize_catalog(&self.catalog, s)
    }
}

/// The organizer over a catalog opened read-only (CLI tools beside a running server).
pub fn organize_catalog(
    catalog: &tapelib_catalog::Catalog,
    s: &Settings,
) -> Result<(Vec<Clip>, Vec<Shoot>)> {
    {
        let probes = catalog.probes()?;
        let periods = catalog.clock_periods()?;
        let mut facts = Vec::new();
        for row in catalog.ingests()? {
            if row.state != "sealed" {
                continue;
            }
            let Ok(id) = row.id.parse::<IngestId>() else {
                continue;
            };
            let ingested_at: Timestamp = row.detected_at.parse().unwrap_or_default();
            let label = catalog.carrier(id)?.and_then(|c| c.label);
            for f in catalog.manifest(id)?.files {
                let Some(content) = f.content else { continue };
                facts.push(FileFact {
                    ingest: id,
                    path: String::from_utf8_lossy(&f.path).into_owned(),
                    content,
                    size: f.size,
                    mtime_ns: f.mtime_ns,
                    ingested_at,
                    probe: probes
                        .get(&content)
                        .and_then(|(_, v)| serde_json::from_value(v.clone()).ok()),
                    carrier_label: label.clone(),
                });
            }
        }
        let clips = tapelib_organize::dedup(tapelib_organize::clips(&facts, &periods, s));
        let (shoots, _) = tapelib_organize::apply(
            tapelib_organize::shoots(&clips, s),
            &clips,
            &catalog.shoot_decisions()?,
        );
        Ok((clips, shoots))
    }
}
