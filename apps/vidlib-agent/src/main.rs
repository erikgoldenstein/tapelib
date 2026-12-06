//! `vidlib-agent` — ingest cards and folders, at home or on the go.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use vidlib_agent::{Agent, Config};
use vidlib_source_folder::FolderSource;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Agent configuration (TOML).
    #[arg(long, default_value = "/etc/vidlib/agent.toml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Ingest a mounted carrier or folder (must be mounted read-only).
    Ingest {
        path: PathBuf,
        /// Source kind recorded in the journal.
        #[arg(long, default_value = "card")]
        kind: String,
    },
    /// Watch for removable volumes (`UDisks2`), mount them read-only and ingest each one.
    Watch {
        #[arg(long, default_value_t = 2)]
        interval_s: u64,
        /// Stop after this many carriers (tests).
        #[arg(long)]
        max: Option<usize>,
    },
    /// Send sealed travel ingests home.
    Sync,
    /// Remove travel ingests whose home copy is safe to format.
    Reclaim,
    /// Show the configured stores and whether home is reachable.
    Status,
}

fn print<T: serde::Serialize>(v: &T) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cfg: Config = match std::fs::read_to_string(&cli.config)
        .map_err(|e| e.to_string())
        .and_then(|s| toml::from_str(&s).map_err(|e| e.to_string()))
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: {e}", cli.config.display());
            return ExitCode::from(78);
        }
    };
    let agent = Agent::new(cfg);
    let r: Result<(), vidlib_agent::Error> = (|| {
        match cli.cmd {
            Cmd::Ingest { path, kind } => print(&agent.ingest(&FolderSource::new(path, &kind))?),
            Cmd::Watch { interval_s, max } => {
                let vols = vidlib_source_udisks::Volumes::system()
                    .map_err(|e| vidlib_agent::Error::Other(e.to_string()))?;
                let mut seen = std::collections::BTreeSet::new();
                let mut n = 0;
                loop {
                    let now = vols
                        .poll()
                        .map_err(|e| vidlib_agent::Error::Other(e.to_string()))?;
                    seen.retain(|o: &String| now.iter().any(|v| &v.object == o));
                    for v in now {
                        if !seen.insert(v.object.clone()) {
                            continue;
                        }
                        eprintln!(
                            "vidlib-agent: new volume {} ({})",
                            v.device,
                            v.label.as_deref().unwrap_or("no label")
                        );
                        let src = match vols.mount_read_only(&v) {
                            Ok(s) => s,
                            Err(e) => {
                                eprintln!("vidlib-agent: cannot mount {}: {e}", v.device);
                                continue;
                            }
                        };
                        match agent.ingest(&src) {
                            Ok(o) => {
                                eprintln!(
                                    "vidlib-agent: {} → {:?} ({} files, {} new)",
                                    v.device, o.level, o.files, o.new_files
                                );
                                print(&o);
                            }
                            Err(e) => eprintln!(
                                "vidlib-agent: {} FAILED: {e} — do not format this card",
                                v.device
                            ),
                        }
                        let _ = vols.unmount(&v);
                        n += 1;
                    }
                    if max.is_some_and(|m| n >= m) {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_secs(interval_s));
                }
            }
            Cmd::Sync => print(&agent.sync()?),
            Cmd::Reclaim => print(&agent.reclaim()?),
            Cmd::Status => print(&serde_json::json!({
                "name": agent.cfg.name,
                "home_reachable": agent.home().is_some(),
                "travel": agent.cfg.travel.iter().map(|t| &t.id).collect::<Vec<_>>(),
            })),
        }
        Ok(())
    })();
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vidlib-agent: {e}");
            ExitCode::FAILURE
        }
    }
}
