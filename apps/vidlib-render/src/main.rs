//! `vidlib-render --config render.toml [--passes N]`

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[arg(long, default_value = "/etc/vidlib/render.toml")]
    config: PathBuf,
    /// Stop after this many passes (default: run forever).
    #[arg(long)]
    passes: Option<usize>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let r = std::fs::read_to_string(&cli.config)
        .map_err(|e| e.to_string())
        .and_then(|s| toml::from_str::<vidlib_render::Config>(&s).map_err(|e| e.to_string()))
        .and_then(|c| vidlib_render::Worker::new(c).map_err(|e| e.to_string()))
        .and_then(|w| w.run(cli.passes).map_err(|e| e.to_string()));
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vidlib-render: {e}");
            ExitCode::FAILURE
        }
    }
}
