//! Compatibility facade (`QualityRepository`) for `clip-quality` v2:
//! reads active runs from the generic `AnalysisStore` (`observations.jsonl` + `manifest.json`)
//! and falls back seamlessly to legacy `derived/analysis/<cid>/clip-quality-v1.json` artifacts
//! so existing archives and clients keep working without rewriting a single legacy file.

use std::collections::BTreeMap;
use std::fs;

use tapelib_analysis::quality::projection::project_clip_analysis;
use tapelib_analysis::quality::{
    CLIP_QUALITY_RECIPE, ClipAnalysis, ClipAnalysisSummary, QUALITY_ANALYZER_ID,
};
use tapelib_catalog::Catalog;
use tapelib_core::id::ContentId;

use crate::analysis::{AnalysisStore, Result};

/// Read-only facade merging generic `AnalysisStore` runs with legacy `clip-quality-v1.json`.
#[derive(Debug)]
pub struct QualityRepository<'a> {
    store: &'a AnalysisStore,
    catalog: &'a Catalog,
}

impl<'a> QualityRepository<'a> {
    #[must_use]
    pub fn new(store: &'a AnalysisStore, catalog: &'a Catalog) -> Self {
        Self { store, catalog }
    }

    /// Loads full [`ClipAnalysis`] for `cid`, preferring the active generic run over legacy JSON.
    pub fn get_analysis(&self, cid: ContentId) -> Result<Option<ClipAnalysis>> {
        if let Some(run) = self.store.active_run_for(cid, QUALITY_ANALYZER_ID)? {
            let (manifest, obs) = self.store.load_run_observations(&run)?;
            return Ok(Some(project_clip_analysis(&manifest, &obs)));
        }
        // Fallback to legacy `derived/analysis/<cid>/clip-quality-v1.json`.
        let Ok(mut derivs) = self.catalog.derivatives() else {
            return Ok(None);
        };
        let Some(d) = derivs.remove(&(cid, CLIP_QUALITY_RECIPE.to_owned())) else {
            return Ok(None);
        };
        let path = self.store.archive_root().join(&d.path);
        if !path.is_file() {
            return Ok(None);
        }
        let bytes = fs::read(&path)
            .map_err(|source| crate::analysis::AnalysisError::Io { path, source })?;
        let parsed: ClipAnalysis = serde_json::from_slice(&bytes)?;
        Ok(Some(parsed))
    }

    /// Loads compact [`ClipAnalysisSummary`] for every analyzed clip (generic store wins over legacy).
    pub fn all_summaries(&self) -> Result<BTreeMap<String, ClipAnalysisSummary>> {
        let mut out: BTreeMap<String, ClipAnalysisSummary> = BTreeMap::new();
        // 1. Seed with legacy catalog summaries so un-migrated archives remain visible.
        if let Ok(derivs) = self.catalog.derivatives() {
            for ((cid, recipe), d) in derivs {
                if d.kind == "analysis"
                    && recipe == CLIP_QUALITY_RECIPE
                    && let Ok(sum) = serde_json::from_value::<ClipAnalysisSummary>(d.made)
                {
                    out.insert(cid.to_string(), sum);
                }
            }
        }
        // 2. Overlay authoritative generic `AnalysisStore` summaries.
        for (cid, val) in self.store.summaries_for(QUALITY_ANALYZER_ID)? {
            if let Ok(sum) = serde_json::from_value::<ClipAnalysisSummary>(val) {
                out.insert(cid, sum);
            }
        }
        Ok(out)
    }

    /// Returns whether `cid` already has a current v2 result (either in `AnalysisStore` or a
    /// verified legacy v2 `clip-quality-v1.json` artifact).
    pub fn has_current_v2(&self, cid: ContentId) -> Result<bool> {
        if self
            .store
            .active_run_for(cid, QUALITY_ANALYZER_ID)?
            .is_some()
        {
            return Ok(true);
        }
        if let Ok(derivs) = self.catalog.derivatives()
            && let Some(d) = derivs.get(&(cid, CLIP_QUALITY_RECIPE.to_owned()))
            && d.recipes_version >= tapelib_analysis::quality::QUALITY_ANALYZER_VERSION
            && self.store.archive_root().join(&d.path).is_file()
        {
            return Ok(true);
        }
        Ok(false)
    }
}
