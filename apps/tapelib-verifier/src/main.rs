//! `tapelib-verifier` — a copy counts only after it is verified (Invariant 3, J6).
//!
//! Runs where the copy is (the replica after each `zfs receive`, an offline disk when plugged
//! in). Re-hashes the copy's originals **newest ingests first** with uncached reads against the
//! hash list the copy itself carries (`fixity/hashlist.b3` + `.ids`, written by home after every
//! seal and fixity run), reporting successes and failures incrementally in batches so new cards
//! reach `SafeToFormat` quickly even on multi-TB archives. When `--sample N` is used, the slice
//! offset rotates daily (or via `--sample-offset`) so every file is covered across `N` runs.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use tapelib_api::Client;
use tapelib_core::event::{Method, Verification};
use tapelib_store::drill::{
    failed_ids, restore_drill_offset, validate_resolved_inventory, verify_tree_batched,
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// The copy of the archive tree (e.g. the replica's mounted dataset or a snapshot of it).
    #[arg(long)]
    tree: PathBuf,
    /// Location this copy is (`replica`, `offline-1`).
    #[arg(long)]
    location: String,
    /// Every n-th file (1 = everything).
    #[arg(long, default_value_t = 1)]
    sample: usize,
    /// Optional slice offset in `0..sample` (defaults to current UTC day-of-year % sample so
    /// repeated sampled runs cover every file instead of re-checking the same slice forever).
    #[arg(long)]
    sample_offset: Option<usize>,
    /// Files per incremental verification report sent to the server.
    #[arg(long, default_value_t = 200)]
    batch_size: usize,
    /// Restore into this scratch directory instead of verifying in place (a restore drill).
    #[arg(long)]
    drill: Option<PathBuf>,
    /// The hash-list public key given at setup (minisign `.pub`). With it, unsigned or
    /// altered lists are refused instead of trusted.
    #[arg(long)]
    public: Option<PathBuf>,
    #[arg(long)]
    server: String,
    #[arg(long)]
    ca: PathBuf,
    #[arg(long)]
    cert: PathBuf,
    #[arg(long)]
    key: PathBuf,
}

fn default_sample_offset(sample: usize) -> usize {
    if sample <= 1 {
        return 0;
    }
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 86_400);
    usize::try_from(days % (sample as u64)).unwrap_or(0)
}

fn run(cli: Cli) -> Result<bool, Box<dyn std::error::Error>> {
    let inv = tapelib_store::drill::resolve_inventory(&cli.tree)?;
    if let Some(p) = &cli.public {
        let public = std::fs::read_to_string(p)?;
        let c_b3 = tapelib_store::sign::verify_bytes(&public, &inv.b3_bytes, &inv.b3_sig_path)
            .map_err(|e| format!("hashlist.b3: signature check failed: {e}"))?;
        let c_ids = tapelib_store::sign::verify_bytes(&public, &inv.ids_bytes, &inv.ids_sig_path)
            .map_err(|e| format!("hashlist.ids: signature check failed: {e}"))?;
        let gen_b3 = c_b3.strip_prefix("hashlist.b3 ").unwrap_or(&c_b3);
        let gen_ids = c_ids.strip_prefix("hashlist.ids ").unwrap_or(&c_ids);
        if gen_b3 != gen_ids {
            return Err(format!(
                "hashlist.b3 and hashlist.ids signatures belong to different generations ({gen_b3:?} vs {gen_ids:?})"
            )
            .into());
        }
    }
    let list = String::from_utf8(inv.b3_bytes.clone())?;
    let ids = String::from_utf8(inv.ids_bytes.clone())?;
    validate_resolved_inventory(&cli.tree, &inv, &list, &ids)?;
    let c = Client::new(&cli.server, &cli.ca, &cli.cert, &cli.key)?;
    let tool = format!("tapelib-verifier {}", env!("CARGO_PKG_VERSION"));
    let sample = cli.sample.max(1);
    let offset = cli
        .sample_offset
        .unwrap_or_else(|| default_sample_offset(sample));
    let generation = inv.generation;
    let r = match &cli.drill {
        Some(scratch) => {
            let r = restore_drill_offset(&cli.tree, &list, scratch, sample, offset)?;
            let failed = failed_ids(&ids, &r);
            let failed_set: std::collections::BTreeSet<_> = failed.iter().copied().collect();
            let ok: Vec<_> =
                r.ok.iter()
                    .copied()
                    .filter(|cid| !failed_set.contains(cid))
                    .collect();
            c.report_verification(&Verification {
                location: cli.location.clone(),
                method: Method::Drill,
                ok,
                failed,
                tool,
                uncached: r.uncached,
                copy_id: None,
                generation: generation.clone(),
            })?;
            r
        }
        None => {
            let method = if sample > 1 {
                Method::Sample
            } else {
                Method::Full
            };
            verify_tree_batched(
                &cli.tree,
                &list,
                &ids,
                sample,
                offset,
                cli.batch_size.max(1),
                |ok, failed, uncached| -> Result<(), Box<dyn std::error::Error>> {
                    c.report_verification(&Verification {
                        location: cli.location.clone(),
                        method,
                        ok: ok.to_vec(),
                        failed: failed.to_vec(),
                        tool: tool.clone(),
                        uncached,
                        copy_id: None,
                        generation: generation.clone(),
                    })?;
                    Ok(())
                },
            )?
        }
    };
    println!(
        "{}",
        serde_json::json!({
            "location": cli.location,
            "generation": generation,
            "verified": r.restored,
            "bytes": r.bytes,
            "failed": r.failed,
        })
    );
    Ok(r.failed.is_empty())
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("tapelib-verifier: {e}");
            ExitCode::from(2)
        }
    }
}
