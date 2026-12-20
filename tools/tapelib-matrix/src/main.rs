//! `tapelib-matrix` — Phase 0.9 evidence tool (PLAN.md §Phase 0): which fields the native media
//! readers (`GStreamer`, nom-exif, tapelib's BWF/iXML, MP4 and XMP parsers; optionally the
//! external `exiv2` program) get right, compared with exiftool, ffprobe and `MediaInfo`, per
//! device and field. Read-only on its inputs.

use tapelib_media::field;
mod native;
mod oracle;
mod probe;
mod report;

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "tapelib-matrix",
    about = "Native media readers vs oracles (Phase 0.9)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Probe files (directories are walked) and write one JSON line per file.
    Probe {
        /// Device label, the same name as in the other evidence steps (e.g. a7iv).
        #[arg(long)]
        label: String,
        /// Output JSONL file (must not exist).
        #[arg(long)]
        out: PathBuf,
        /// Skip the per-frame timestamp scans (frame count, VFR); much faster on long clips.
        #[arg(long)]
        no_frames: bool,
        /// Per-file timeout for `GStreamer`, seconds.
        #[arg(long, default_value_t = 120)]
        timeout_s: u64,
        /// Also run the external `exiv2` program (GPL, not linked, not bundled) as a fallback
        /// reader; optionally its path.
        #[arg(long, num_args = 0..=1, default_missing_value = "exiv2", value_name = "BIN")]
        exiv2: Option<PathBuf>,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Render the Markdown matrix from one or more probe JSONL files.
    Report {
        #[arg(required = true)]
        jsonl: Vec<PathBuf>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Probe {
            label,
            out,
            no_frames,
            timeout_s,
            exiv2,
            paths,
        } => {
            native::gst::init()?;
            let file = File::options()
                .write(true)
                .create_new(true)
                .open(&out)
                .with_context(|| format!("creating {}", out.display()))?;
            let mut w = BufWriter::new(file);
            let opt = probe::Options {
                frames: !no_frames,
                timeout: Duration::from_secs(timeout_s),
                exiv2,
            };
            let mut n = 0usize;
            for root in &paths {
                for entry in walkdir::WalkDir::new(root).sort_by_file_name() {
                    let entry = entry?;
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    eprintln!("probing {}", entry.path().display());
                    let rec = probe::probe(&label, entry.path(), &opt)?;
                    serde_json::to_writer(&mut w, &rec)?;
                    w.write_all(b"\n")?;
                    n += 1;
                }
            }
            w.flush()?;
            w.get_ref().sync_all()?;
            if n == 0 {
                bail!("no files found");
            }
            eprintln!("{n} files → {}", out.display());
        }
        Cmd::Report { jsonl } => {
            let mut records = Vec::new();
            for p in &jsonl {
                for (i, line) in BufReader::new(File::open(p)?).lines().enumerate() {
                    let line = line?;
                    if line.trim().is_empty() {
                        continue;
                    }
                    records.push(
                        serde_json::from_str(&line)
                            .with_context(|| format!("{}:{}", p.display(), i + 1))?,
                    );
                }
            }
            print!("{}", report::render(&records));
        }
    }
    Ok(())
}
