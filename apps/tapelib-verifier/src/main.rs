//! `tapelib-verifier` — a copy counts only after it is verified (Invariant 3, J6).
//!
//! Runs where the copy is (the replica after each `zfs receive`, an offline disk when plugged
//! in). Re-hashes the copy's originals with uncached reads against the hash list the copy
//! itself carries (`fixity/hashlist.b3` + `.ids`, written by home after every seal and fixity
//! run), then reports successes and failures as verifications of its location. Its
//! certificate (`verifier:<name>`) lets it report only for `<name>` and `<name>/…` (Inv. 10).

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use tapelib_api::Client;
use tapelib_core::event::{Method, Verification};
use tapelib_store::drill::{failed_ids, restore_drill, verify_tree};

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

fn run(cli: Cli) -> Result<bool, Box<dyn std::error::Error>> {
    let list = std::fs::read_to_string(cli.tree.join("fixity/hashlist.b3"))?;
    let ids = std::fs::read_to_string(cli.tree.join("fixity/hashlist.ids"))?;
    if let Some(p) = &cli.public {
        let public = std::fs::read_to_string(p)?;
        for f in ["hashlist.b3", "hashlist.ids"] {
            tapelib_store::sign::verify_file(&public, &cli.tree.join("fixity").join(f))
                .map_err(|e| format!("{f}: signature check failed: {e}"))?;
        }
    }
    let (r, method) = match &cli.drill {
        Some(scratch) => (
            restore_drill(&cli.tree, &list, scratch, cli.sample.max(1))?,
            Method::Drill,
        ),
        None => (
            verify_tree(&cli.tree, &list, cli.sample.max(1)),
            if cli.sample > 1 {
                Method::Sample
            } else {
                Method::Full
            },
        ),
    };
    let failed = failed_ids(&ids, &r);
    let c = Client::new(&cli.server, &cli.ca, &cli.cert, &cli.key)?;
    c.report_verification(&Verification {
        location: cli.location.clone(),
        method,
        ok: r.ok.clone(),
        failed,
        tool: format!("tapelib-verifier {}", env!("CARGO_PKG_VERSION")),
        uncached: r.uncached,
    })?;
    println!(
        "{}",
        serde_json::json!({ "location": cli.location, "verified": r.restored, "bytes": r.bytes, "failed": r.failed })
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
