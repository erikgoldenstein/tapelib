//! The fixity scheduler (D5) and the hash-list endpoint.

use std::time::Duration;

use jiff::SignedDuration;
use tapelib_store::Archive;
pub use tapelib_store::fixity::{RunOptions, RunReport};

use crate::AppState;
use crate::config::Fixity;

fn policy(f: &Fixity) -> tapelib_store::fixity::Policy {
    tapelib_store::fixity::Policy {
        full_period: SignedDuration::from_hours(24 * f.full_period_days),
        sample_per_mille: f.sample_per_mille,
        budget_bytes: f.budget_bytes,
        interval: SignedDuration::from_secs(i64::try_from(f.interval_s.max(1)).unwrap_or(i64::MAX)),
    }
}

pub fn run(a: &mut Archive, f: &Fixity, o: &RunOptions) -> Result<RunReport, tapelib_store::Error> {
    a.fixity(&policy(f), o)
}

pub fn hash_list(a: &Archive) -> Result<String, tapelib_store::Error> {
    a.hash_list()
}

/// Every `interval_s`: seal check, the paced share of the full pass, and the sample.
pub async fn scheduler(st: AppState) {
    let every = Duration::from_secs(st.cfg.fixity.interval_s.max(60));
    loop {
        tokio::time::sleep(every).await;
        let a = st.archive.clone();
        let f = st.cfg.fixity.clone();
        let r = tokio::task::spawn_blocking(move || {
            let mut g = a.lock().map_err(|_| "archive lock poisoned".to_owned())?;
            run(
                &mut g,
                &f,
                &RunOptions {
                    seal_check: true,
                    full: true,
                    sample: true,
                    everything: false,
                },
            )
            .map_err(|e| e.to_string())
        })
        .await;
        match r {
            Ok(Ok(rep)) if rep.failed.is_empty() => tracing::info!(
                "fixity: {} seal-checked, {} re-hashed, {} overdue",
                rep.seal_checked,
                rep.rehashed,
                rep.overdue
            ),
            Ok(Ok(rep)) => tracing::error!("FIXITY FAILURE: {:?}", rep.failed),
            Ok(Err(e)) => tracing::error!("fixity run failed: {e}"),
            Err(e) => tracing::error!("fixity task: {e}"),
        }
    }
}
