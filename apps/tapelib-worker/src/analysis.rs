//! Modular leased analysis execution for `tapelib-worker` (`/v1/jobs/analyze/*`).
//!
//! Never calls full-file `health()` decode or writes `asset.health` — downloads only the
//! server-authorized input stream, runs the analyzer in isolated per-attempt scratch space,
//! uploads `observations.jsonl`, and completes or fails cleanly under the lease token.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::Deserialize;
use tapelib_analysis::quality::QUALITY_ANALYZER_ID;
use tapelib_api::Client;

#[derive(Debug, Deserialize)]
struct ClaimedInput {
    url: String,
}

#[derive(Debug, Deserialize)]
struct ClaimedJob {
    job_id: String,
    lease_token: String,
    attempt: u64,
    analyzer_id: String,
    inputs: Vec<ClaimedInput>,
}

/// Claims and executes available modular analysis jobs (currently `clip-quality` v3) via
/// `/v1/jobs/analyze/*`, returning `(completed, errors)`.
pub fn run_analysis_pass(
    client: &Client,
    scratch: &Path,
    used_compute_ms: &AtomicU64,
) -> (usize, Vec<String>) {
    let mut made = 0usize;
    let mut errors = Vec::new();
    let max_per_pass = 16usize;

    for _ in 0..max_per_pass {
        let claimed: Option<ClaimedJob> = match client.post_json_optional(
            "/v1/jobs/analyze/claim",
            &serde_json::json!({
                "analyzers": [QUALITY_ANALYZER_ID],
                "lease_seconds": 300,
            }),
        ) {
            Ok(c) => c,
            Err(e) => {
                errors.push(format!("analysis claim: {e}"));
                break;
            }
        };
        let Some(job) = claimed else {
            break;
        };

        let encoded_id = url_encode(&job.job_id);
        let dir = scratch
            .join("analyze")
            .join(format!("attempt-{}", job.attempt));
        let _ = std::fs::remove_dir_all(&dir);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            errors.push(format!("{}: scratch dir: {e}", job.job_id));
            break;
        }

        let res = (|| -> Result<(), String> {
            let input = job
                .inputs
                .first()
                .ok_or_else(|| "claim returned no inputs".to_owned())?;
            let src = dir.join("input");
            client
                .download_with_header(&input.url, &src, "x-tapelib-lease-token", &job.lease_token)
                .map_err(|e| format!("download input: {e}"))?;

            if job.analyzer_id != QUALITY_ANALYZER_ID {
                return Err(format!("unsupported analyzer {}", job.analyzer_id));
            }
            let started = Instant::now();
            let out_jsonl = dir.join("observations.jsonl");
            let meta = tapelib_media_gstreamer::analyze::analyze_clip_jsonl(&src, &out_jsonl)
                .map_err(|e| format!("analyze_clip_jsonl: {e}"))?;
            let job_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
            let total_ms = used_compute_ms.fetch_add(job_ms, Ordering::Relaxed) + job_ms;
            let job_ms_s = job_ms.to_string();
            let total_ms_s = total_ms.to_string();

            client
                .put_file_with_header(
                    &format!("/v1/jobs/analyze/{encoded_id}/result"),
                    &out_jsonl,
                    "x-tapelib-lease-token",
                    &job.lease_token,
                )
                .map_err(|e| format!("upload observations: {e}"))?;

            let _: serde_json::Value = client
                .post_json_with_headers(
                    &format!("/v1/jobs/analyze/{encoded_id}/complete"),
                    &serde_json::json!({
                        "lease_token": job.lease_token,
                        "duration_us": meta.duration_us,
                        "sampled_frames": meta.sampled_frames,
                        "coverage": meta.coverage,
                    }),
                    &[
                        ("x-tapelib-job-ms", &job_ms_s),
                        ("x-tapelib-worker-used-ms", &total_ms_s),
                    ],
                )
                .map_err(|e| format!("complete job: {e}"))?;
            Ok(())
        })();

        let _ = std::fs::remove_dir_all(&dir);
        match res {
            Ok(()) => made += 1,
            Err(err_msg) => {
                let _ = client.post_json::<_, serde_json::Value>(
                    &format!("/v1/jobs/analyze/{encoded_id}/fail"),
                    &serde_json::json!({
                        "lease_token": job.lease_token,
                        "kind": "retryable",
                        "error": err_msg,
                    }),
                );
                errors.push(format!("{}: {err_msg}", job.job_id));
            }
        }
    }

    (made, errors)
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}
