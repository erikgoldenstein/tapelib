//! Prometheus text exposition of the archive's state (PLAN 2D operations): copies per
//! protection level, fixity coverage and age per location, pool fill, jobs waiting. Read-only;
//! computed from the catalog on each scrape.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use tapelib_core::protection::Level;

use crate::{Archive, Result};

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

impl Archive {
    /// The metrics in Prometheus text format.
    pub fn metrics(&self) -> Result<String> {
        let now = self.now();
        let cat = self.catalog();
        let sealed = cat.sealed_contents()?;
        let facts = self.effective_facts(None)?;
        let mut out = String::new();
        let mut g = |name: &str, help: &str, rows: &[(String, f64)]| {
            let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge");
            for (labels, v) in rows {
                let _ = writeln!(out, "{name}{labels} {v}");
            }
        };
        #[allow(clippy::cast_precision_loss)]
        let n = |x: usize| x as f64;
        g(
            "tapelib_journal_seq",
            "Last journal sequence number.",
            &[(String::new(), {
                #[allow(clippy::cast_precision_loss)]
                let s = self.journal_seq() as f64;
                s
            })],
        );
        g(
            "tapelib_read_only",
            "1 when the archive refuses writes (unknown journal kinds, damage).",
            &[(
                String::new(),
                if self.read_only().is_some() { 1.0 } else { 0.0 },
            )],
        );
        g(
            "tapelib_journal_damaged",
            "1 when the latest fixity journal verification found chain damage.",
            &[(
                String::new(),
                if self.journal_damage().is_some() {
                    1.0
                } else {
                    0.0
                },
            )],
        );
        g(
            "tapelib_seal_changed",
            "Sealed files whose stat/baseline/snapshot changed since seal in the latest fixity run.",
            &[(String::new(), n(self.seal_changed()))],
        );
        g(
            "tapelib_open_ingests",
            "Ingests not sealed or failed yet.",
            &[(String::new(), n(self.open_ingests().len()))],
        );
        #[allow(clippy::cast_precision_loss)]
        g(
            "tapelib_staging_bytes",
            "Bytes currently occupying staging/objects (complete and partial uploads).",
            &[(String::new(), self.staging().total_bytes() as f64)],
        );
        g(
            "tapelib_contents",
            "Sealed originals.",
            &[(String::new(), n(sealed.len()))],
        );

        let mut levels: BTreeMap<Level, usize> = [
            Level::None,
            Level::Ingested,
            Level::TravelSafe,
            Level::SafeToFormat,
            Level::Archived,
        ]
        .into_iter()
        .map(|l| (l, 0))
        .collect();
        for (c, _) in &sealed {
            *levels
                .entry(facts.level(*c, self.config().policy, now))
                .or_default() += 1;
        }
        let rows: Vec<(String, f64)> = levels
            .iter()
            .map(|(l, k)| (format!("{{level=\"{}\"}}", esc(&format!("{l:?}"))), n(*k)))
            .collect();
        g(
            "tapelib_contents_by_level",
            "Sealed originals per protection level (alert on anything below SafeToFormat older than a day).",
            &rows,
        );

        let mut cover = Vec::new();
        let mut age = Vec::new();
        let mut failed = Vec::new();
        for l in cat.locations()? {
            let last = cat.last_verified(&l.id)?;
            let lab = format!("{{location=\"{}\"}}", esc(&l.id));
            let current: Vec<_> = last
                .iter()
                .filter(|(_, at, ok)| *ok && now.duration_since(*at) <= l.max_age)
                .collect();
            cover.push((lab.clone(), n(current.len())));
            failed.push((lab.clone(), n(last.iter().filter(|(_, _, ok)| !ok).count())));
            // Oldest verification among the sealed contents held there: fixity age.
            let by: BTreeMap<_, _> = last.iter().map(|(c, at, _)| (*c, *at)).collect();
            let oldest = sealed.iter().filter_map(|(c, _)| by.get(c)).min();
            if let Some(o) = oldest {
                age.push((lab, now.duration_since(*o).as_secs_f64()));
            }
        }
        g(
            "tapelib_location_current_contents",
            "Contents with a current, passing verification per location.",
            &cover,
        );
        g(
            "tapelib_location_failed_contents",
            "Contents whose latest verification failed, per location.",
            &failed,
        );
        g(
            "tapelib_location_oldest_verification_seconds",
            "Age of the oldest verification per location (fixity coverage age; offline disk last verified).",
            &age,
        );

        if let Ok(s) = rustix::fs::statvfs(&self.config().root) {
            #[allow(clippy::cast_precision_loss)]
            let (total, free) = (
                (s.f_blocks * s.f_frsize) as f64,
                (s.f_bavail * s.f_frsize) as f64,
            );
            g(
                "tapelib_pool_bytes",
                "Filesystem holding the archive root.",
                &[
                    ("{kind=\"total\"}".into(), total),
                    ("{kind=\"free\"}".into(), free),
                ],
            );
            g(
                "tapelib_pool_fill_ratio",
                "Used fraction of the archive filesystem (alert at 0.8).",
                &[(
                    String::new(),
                    if total > 0.0 { 1.0 - free / total } else { 0.0 },
                )],
            );
        }
        g(
            "tapelib_render_jobs",
            "Sent projects without a render.",
            &[(String::new(), n(self.render_jobs()?.len()))],
        );
        Ok(out)
    }
}
