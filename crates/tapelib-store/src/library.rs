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

    /// Journals an accepted annotation decision (`annotation.accepted`).
    pub fn add_annotation_accepted(&mut self, d: &event::AnnotationAccepted) -> Result<u64> {
        self.record(kind::ANNOTATION_ACCEPTED, d)
    }

    /// Journals a rejected annotation decision (`annotation.rejected`).
    pub fn add_annotation_rejected(&mut self, d: &event::AnnotationRejected) -> Result<u64> {
        self.record(kind::ANNOTATION_REJECTED, d)
    }

    /// Clips (deduplicated across re-ingests) and shoots, from the catalog's facts.
    pub fn organize(&self, s: &Settings) -> Result<(Vec<Clip>, Vec<Shoot>)> {
        organize_catalog(&self.catalog, s)
    }

    /// Opens the independent, rebuildable `derived/analysis.db` store beside the catalog.
    pub fn open_analysis_store(&self) -> crate::analysis::Result<crate::analysis::AnalysisStore> {
        crate::analysis::AnalysisStore::open(&self.config().root)
    }
}

/// The organizer over a catalog opened read-only (CLI tools beside a running server).
pub fn organize_catalog(
    catalog: &tapelib_catalog::Catalog,
    s: &Settings,
) -> Result<(Vec<Clip>, Vec<Shoot>)> {
    let (clips, shoots, _) = organize_catalog_with_diagnostics(catalog, s)?;
    Ok((clips, shoots))
}

/// Same as [`organize_catalog`], also surfacing any shoot decisions that could no longer be
/// applied (e.g. after clock corrections regrouped clips).
pub fn organize_catalog_with_diagnostics(
    catalog: &tapelib_catalog::Catalog,
    s: &Settings,
) -> Result<(Vec<Clip>, Vec<Shoot>, Vec<event::ShootDecision>)> {
    let (clips, shoots, skipped, _, _) = organize_catalog_detailed(catalog, s)?;
    Ok((clips, shoots, skipped))
}

/// Full organization output including collected [`FileFact`]s and [`event::ClockPeriod`]s so
/// read-side caches can index clip facts and periods in O(1) without rescanning the catalog.
pub fn organize_catalog_detailed(
    catalog: &tapelib_catalog::Catalog,
    s: &Settings,
) -> Result<(
    Vec<Clip>,
    Vec<Shoot>,
    Vec<event::ShootDecision>,
    Vec<FileFact>,
    Vec<event::ClockPeriod>,
)> {
    let probes = catalog.probes()?;
    let periods = catalog.clock_periods()?;
    let facts = collect_file_facts(catalog, &probes)?;
    let clips = tapelib_organize::dedup(tapelib_organize::clips(&facts, &periods, s));
    let (shoots, skipped) = tapelib_organize::apply(
        tapelib_organize::shoots(&clips, s),
        &clips,
        &catalog.shoot_decisions()?,
    );
    Ok((clips, shoots, skipped, facts, periods))
}

/// Resolves full [`tapelib_organize::resolve::ClipFields`] for a pre-indexed `clip` and optional
/// primary `fact` + `periods` without rescanning all ingests in the catalog.
pub fn resolve_clip_fields_indexed(
    catalog: &tapelib_catalog::Catalog,
    clip: &Clip,
    fact: Option<&FileFact>,
    periods: &[event::ClockPeriod],
    s: &Settings,
) -> Result<tapelib_organize::resolve::ClipFields> {
    let decisions = catalog.annotation_decisions()?;
    let accepted: Vec<tapelib_organize::resolve::AcceptedDecision<'_>> = decisions
        .iter()
        .filter_map(|row| match &row.body {
            tapelib_catalog::AnnotationDecisionBody::Accepted(body) => {
                Some(tapelib_organize::resolve::AcceptedDecision { seq: row.seq, body })
            }
            tapelib_catalog::AnnotationDecisionBody::Rejected(_) => None,
        })
        .collect();
    let tags = catalog.tags_for(clip.id)?;
    Ok(tapelib_organize::resolve::resolve_clip_fields(
        clip,
        fact,
        periods,
        &accepted,
        &tags,
        &s.default_tz,
    ))
}

/// Collects every sealed manifest file fact across the catalog (shared by organizer, clock
/// sessions, and field candidate resolution).
pub fn collect_file_facts(
    catalog: &tapelib_catalog::Catalog,
    probes: &std::collections::BTreeMap<ContentId, (String, serde_json::Value)>,
) -> Result<Vec<FileFact>> {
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
    Ok(facts)
}

/// Computes full [`tapelib_organize::resolve::ClipFields`] (every candidate + conflicts) for one clip.
pub fn resolve_clip_fields_from_catalog(
    catalog: &tapelib_catalog::Catalog,
    cid: ContentId,
    s: &Settings,
) -> Result<Option<tapelib_organize::resolve::ClipFields>> {
    let probes = catalog.probes()?;
    let periods = catalog.clock_periods()?;
    let facts = collect_file_facts(catalog, &probes)?;
    let clips = tapelib_organize::dedup(tapelib_organize::clips(&facts, &periods, s));
    let Some(clip) = clips.into_iter().find(|c| c.id == cid) else {
        return Ok(None);
    };
    let fact = facts
        .iter()
        .find(|f| f.content == cid && f.ingest == clip.ingest);
    let decisions = catalog.annotation_decisions()?;
    let accepted: Vec<tapelib_organize::resolve::AcceptedDecision<'_>> = decisions
        .iter()
        .filter_map(|row| match &row.body {
            tapelib_catalog::AnnotationDecisionBody::Accepted(body) => {
                Some(tapelib_organize::resolve::AcceptedDecision { seq: row.seq, body })
            }
            tapelib_catalog::AnnotationDecisionBody::Rejected(_) => None,
        })
        .collect();
    let base_tags = catalog.tags_for(cid)?;
    Ok(Some(tapelib_organize::resolve::resolve_clip_fields(
        &clip,
        fact,
        &periods,
        &accepted,
        &base_tags,
        &s.default_tz,
    )))
}
