//! `tapelib-fixtures` — Phase 0 evidence tools (PLAN.md §Phase 0). Read-only on sources.

mod b3sum;
mod clock;
mod inventory;
mod stats;
mod sys;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Read-only, resumable listing of a tree: BLAKE3 + size + mtime + path of every file
    /// (PLAN.md 0.3). Re-run the same command to resume; unchanged files are skipped.
    Inventory {
        /// Root to list; normally a ZFS snapshot directory (`<mnt>/.zfs/snapshot/<name>`).
        root: PathBuf,
        /// Where `inventory.jsonl`, `inventory.b3sum` and `meta.json` go (outside the root).
        #[arg(long, short)]
        out: PathBuf,
        /// Parallel hashing threads. Use 1 for a single spinning disk.
        #[arg(long, short, default_value_t = 2)]
        jobs: usize,
        /// Allow a root that is not a ZFS snapshot (read-only mounted drive or card image).
        #[arg(long)]
        allow_live: bool,
        /// Keep normal CPU and I/O priority instead of nice 19 + idle I/O class.
        #[arg(long)]
        normal_priority: bool,
        /// No progress lines on stderr.
        #[arg(long, short)]
        quiet: bool,
    },
    /// Summary of one or more inventories: sizes, duplicates, file types, time spread, errors,
    /// diverging copies, recycled names, zero-filled files, case collisions, and (with several
    /// inventories, one per source) how many sources hold each content.
    Stats {
        /// Inventory output directories.
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Clock evidence (PLAN.md 0.2): QR clock page and offset measurement.
    #[command(subcommand)]
    Clock(ClockCommand),
}

#[derive(Debug, Subcommand)]
enum ClockCommand {
    /// Serve the QR clock page. Run it on an NTP-synchronized host.
    Serve {
        #[arg(long, default_value = "0.0.0.0:8080")]
        listen: String,
    },
    /// Decode the clock QR in photos/videos of the page and compare with the device's own
    /// time tags. One JSON line per file on stdout.
    Measure {
        files: Vec<PathBuf>,
        /// IANA zone the device clock was set to, e.g. Europe/Berlin.
        #[arg(long)]
        tz: Option<String>,
        /// Force one exiftool tag (e.g. QuickTime:CreateDate) as the device time.
        #[arg(long)]
        tag: Option<String>,
        /// Seconds of each video to decode.
        #[arg(long, default_value_t = 6.0)]
        seconds: f64,
    },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Inventory {
            root,
            out,
            jobs,
            allow_live,
            normal_priority,
            quiet,
        } => {
            let meta = inventory::run(&inventory::Options {
                root,
                out_dir: out,
                jobs,
                allow_live,
                low_priority: !normal_priority,
                progress: !quiet,
            })?;
            println!("{}", serde_json::to_string_pretty(&meta)?);
            if meta.errors_this_run > 0 {
                eprintln!(
                    "{} path(s) could not be read; they are recorded as errors and retried on \
                     the next run",
                    meta.errors_this_run
                );
                std::process::exit(2);
            }
        }
        Command::Stats { dirs, json } => {
            let s = stats::run(&dirs)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&s)?);
            } else {
                print_stats(&s);
            }
        }
        Command::Clock(ClockCommand::Serve { listen }) => clock::serve::run(&listen)?,
        Command::Clock(ClockCommand::Measure {
            files,
            tz,
            tag,
            seconds,
        }) => {
            let results = clock::measure::run(&clock::measure::Options {
                files,
                tz,
                tag,
                seconds,
            })?;
            let mut failed = 0;
            for m in &results {
                println!("{}", serde_json::to_string(m)?);
                if m.qr.is_none() || m.device_time.is_none() {
                    failed += 1;
                }
                for p in &m.problems {
                    eprintln!("{}: {p}", m.file);
                }
            }
            if failed > 0 {
                eprintln!("{failed} file(s) without a complete measurement");
                std::process::exit(2);
            }
        }
    }
    Ok(())
}

#[allow(clippy::cast_precision_loss)]
fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1u64 << 30) as f64
}

fn cb(c: stats::CountBytes) -> String {
    format!("{} ({:.2} GiB)", c.count, gib(c.bytes))
}

#[allow(clippy::too_many_lines)] // a flat report
fn print_stats(s: &stats::Stats) {
    for (i, src) in s.sources.iter().enumerate() {
        println!(
            "source {i}:            {}",
            src.root.as_deref().unwrap_or(&src.dir)
        );
        println!(
            "  consistent snapshot: {}   inventory intact: {}",
            src.consistent_snapshot
                .map_or("?", |b| if b { "yes" } else { "NO" }),
            src.sealed_intact
                .map_or("? (older inventory)", |b| if b { "yes" } else { "NO" })
        );
        println!("  files:             {}", cb(src.files));
        if s.sources.len() > 1 {
            println!("  only in this source: {}", cb(src.only_here));
        }
    }
    println!("\nfiles:               {}", cb(s.files));
    println!("unique contents:     {}", cb(s.unique_contents));
    println!(
        "duplicates:          {} groups, {} redundant copies ({:.2} GiB)",
        s.duplicate_groups,
        s.redundant.count,
        gib(s.redundant.bytes)
    );
    println!("hardlinks:           {}", cb(s.hardlinks));
    println!("symlinks / other:    {} / {}", s.symlinks, s.other);
    println!("errors:              {}", s.errors);
    for (p, e) in &s.error_samples {
        println!("  {p}: {e}");
    }
    if s.sources.len() > 1 {
        println!("\ncontents by number of sources holding them:");
        for (k, c) in &s.copies_by_sources {
            println!("  {k:<3} {}", cb(*c));
        }
    }

    println!("\ncustody signals (look at each):");
    println!(
        "  same name + size, different content: {} groups (corrupt or partial copy?)",
        s.diverging_groups
    );
    for d in &s.diverging_copies {
        println!(
            "    {} ({} bytes): {}",
            d.name,
            d.size,
            d.variants.join("  |  ")
        );
    }
    println!(
        "  names held by several contents:      {} (recycled camera numbers, generic names)",
        s.recycled_names
    );
    for (n, k) in s.recycled_name_samples.iter().take(10) {
        println!("    {n}: {k} contents");
    }
    println!(
        "  zero-length files:                   {}",
        s.zero_length.count
    );
    println!(
        "  mostly zero-filled (≥ 1 MiB):        {}",
        cb(s.mostly_zero)
    );
    for p in &s.mostly_zero_samples {
        println!("    {p}");
    }
    println!(
        "  paths differing only in case:        {} (collapse on case-insensitive targets)",
        s.case_collisions
    );
    for c in s.case_collision_samples.iter().take(10) {
        println!("    {}", c.join("  |  "));
    }
    println!(
        "  copied with mtime preserved:         {} (birth time after mtime)",
        cb(s.copied_preserving_mtime)
    );

    println!("\nby extension:");
    let mut ext: Vec<_> = s.by_extension.iter().collect();
    ext.sort_by_key(|(_, cb)| std::cmp::Reverse(cb.bytes));
    for (e, c) in ext.iter().take(30) {
        println!("  {e:<10} {:>9} files {:>10.2} GiB", c.count, gib(c.bytes));
    }
    println!("\nby mtime year:");
    for (y, c) in &s.by_mtime_year {
        println!("  {y}  {:>9} files {:>10.2} GiB", c.count, gib(c.bytes));
    }
    if !s.top_shared_mtimes.is_empty() {
        println!("\nmost files sharing one mtime (second) — possible rewritten timestamps:");
        for (t, n) in s.top_shared_mtimes.iter().take(10) {
            println!("  unix {t}: {n} files");
        }
    }
}
