use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

/// Synthetic recording devices: deterministic card trees with ground truth.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Run device specs (TOML) and write `<out>/<name>/<snapshot>/{card/, truth.json}`.
    Card {
        #[arg(short, long)]
        out: PathBuf,
        #[arg(required = true)]
        specs: Vec<PathBuf>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Card { out, specs } => {
            for s in specs {
                let spec = vidlib_testkit::load(&s)?;
                for snap in vidlib_testkit::card::generate(&spec, &out)? {
                    println!("{}", snap.display());
                }
            }
        }
    }
    Ok(())
}
