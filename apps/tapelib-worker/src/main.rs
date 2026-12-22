//! `tapelib-worker --config worker.toml [--passes N]`

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[arg(long, default_value = "/etc/tapelib/worker.toml")]
    config: PathBuf,
    /// Stop after this many passes (default: run forever).
    #[arg(long)]
    passes: Option<usize>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let r = std::fs::read_to_string(&cli.config)
        .map_err(|e| e.to_string())
        .and_then(|s| toml::from_str::<tapelib_worker::Config>(&s).map_err(|e| e.to_string()))
        .and_then(|c| tapelib_worker::Worker::new(c).map_err(|e| e.to_string()))
        .and_then(|w| {
            let hw = tapelib_media_gstreamer::hw::detect_h264();
            eprintln!("tapelib-worker: h264 encoder = {}", hw.label());
            w.run(cli.passes).map_err(|e| e.to_string())
        });
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tapelib-worker: {e}");
            ExitCode::FAILURE
        }
    }
}
