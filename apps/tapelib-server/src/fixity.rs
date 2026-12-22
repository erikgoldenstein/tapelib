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

/// A whole run holding the archive (the CLI, with the server stopped).
pub fn run_offline(
    a: &mut Archive,
    f: &Fixity,
    o: &RunOptions,
) -> Result<RunReport, tapelib_store::Error> {
    a.fixity(&policy(f), o)
}

pub fn hash_list(a: &Archive) -> Result<String, tapelib_store::Error> {
    a.hash_list()
}

/// One fixity run without holding the archive lock while files are read: the plan and the
/// results take the lock briefly, hashing runs on a blocking thread on its own. Runs are
/// serialized (`AppState::fixity_gate`), so the API and the scheduler never overlap.
pub async fn run(st: &AppState, o: RunOptions) -> Result<RunReport, crate::ApiFailure> {
    let _gate = st.fixity_gate.lock().await;
    let p = policy(&st.cfg.fixity);
    let plan = crate::with_archive(st, move |a| Ok(a.plan_fixity(&p, &o)?)).await?;
    let outcome = tokio::task::spawn_blocking(move || plan.execute())
        .await
        .map_err(|e| {
            crate::api_err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "internal", e)
        })?;
    crate::with_archive(st, move |a| Ok(a.finish_fixity(outcome)?)).await
}

/// Every `interval_s`: the paced share of the full pass. Every `daily_s` (and at the first
/// wake-up): also the seal check and the sample (D5: daily, not every run).
pub async fn scheduler(st: AppState) {
    let every = Duration::from_secs(st.cfg.fixity.interval_s.max(60));
    let daily = Duration::from_secs(st.cfg.fixity.daily_s.max(60));
    let mut last_daily: Option<std::time::Instant> = None;
    loop {
        tokio::time::sleep(every).await;
        let due_daily = last_daily.is_none_or(|t| t.elapsed() >= daily);
        let r = run(
            &st,
            RunOptions {
                seal_check: due_daily,
                full: true,
                sample: due_daily,
                everything: false,
            },
        )
        .await;
        match r {
            Ok(rep) if rep.failed.is_empty() && rep.journal_damage.is_none() => {
                if due_daily {
                    last_daily = Some(std::time::Instant::now());
                }
                tracing::info!(
                    "fixity: {} seal-checked, {} re-hashed, {} overdue",
                    rep.seal_checked,
                    rep.rehashed,
                    rep.overdue
                );
            }
            Ok(rep) => {
                if due_daily {
                    last_daily = Some(std::time::Instant::now());
                }
                if let Some(why) = &rep.journal_damage {
                    tracing::error!("JOURNAL DAMAGE: {why}");
                }
                if !rep.failed.is_empty() {
                    tracing::error!("FIXITY FAILURE: {:?}", rep.failed);
                }
            }
            Err(e) => tracing::error!("fixity run failed: {}", e.1.message),
        }
    }
}
