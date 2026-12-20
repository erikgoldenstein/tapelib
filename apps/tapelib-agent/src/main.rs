//! `tapelib-agent` — ingest cards and folders, at home or on the go.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use tapelib_agent::{Agent, Config};
use tapelib_source_folder::FolderSource;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Agent configuration (TOML).
    #[arg(long, default_value = "/etc/tapelib/agent.toml")]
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
    let r: Result<(), tapelib_agent::Error> = (|| {
        match cli.cmd {
            Cmd::Ingest { path, kind } => print(&agent.ingest(&FolderSource::new(path, &kind))?),
            Cmd::Watch { interval_s, max } => {
                let vols = tapelib_source_udisks::Volumes::system()
                    .map_err(|e| tapelib_agent::Error::Other(e.to_string()))?;
                // Ingested volumes (until removed) and failed ones with their next attempt:
                // a card that stays in is retried (the ingest resumes), with backoff. Keyed by the
                // volume, not the device node: a card swapped between two polls reuses the node.
                let key = |v: &tapelib_source_udisks::Volume| {
                    format!("{}\0{:?}\0{:?}\0{:?}", v.object, v.uuid, v.label, v.fs_type)
                };
                let mut done = std::collections::BTreeSet::new();
                let mut retry: std::collections::BTreeMap<String, (std::time::Instant, u32)> =
                    std::collections::BTreeMap::new();
                let mut n = 0;
                loop {
                    let now = vols
                        .poll()
                        .map_err(|e| tapelib_agent::Error::Other(e.to_string()))?;
                    done.retain(|o: &String| now.iter().any(|v| &key(v) == o));
                    retry.retain(|o, _| now.iter().any(|v| &key(v) == o));
                    for v in now {
                        if done.contains(&key(&v))
                            || retry
                                .get(&key(&v))
                                .is_some_and(|(at, _)| std::time::Instant::now() < *at)
                        {
                            continue;
                        }
                        let mut failed = |why: String| {
                            let r = retry
                                .entry(key(&v))
                                .or_insert((std::time::Instant::now(), 0));
                            r.1 += 1;
                            let wait = Duration::from_secs((5u64 << r.1.min(4)).min(60));
                            r.0 = std::time::Instant::now() + wait;
                            eprintln!(
                                "tapelib-agent: {} FAILED: {why} — do not format this card; retrying in {}s",
                                v.device,
                                wait.as_secs()
                            );
                        };
                        eprintln!(
                            "tapelib-agent: new volume {} ({})",
                            v.device,
                            v.label.as_deref().unwrap_or("no label")
                        );
                        let src = match vols.mount_read_only(&v) {
                            Ok(s) => s,
                            Err(e) => {
                                failed(format!("cannot mount: {e}"));
                                continue;
                            }
                        };
                        match agent.ingest(&src) {
                            Ok(o) => {
                                eprintln!(
                                    "tapelib-agent: {} → {:?} ({} files, {} new)",
                                    v.device, o.level, o.files, o.new_files
                                );
                                print(&o);
                                done.insert(key(&v));
                                retry.remove(&key(&v));
                                n += 1;
                            }
                            Err(e) => failed(e.to_string()),
                        }
                        let _ = vols.unmount(&v);
                    }
                    if let Some(s) = &agent.cfg.send {
                        match tapelib_agent::send::scan(s, agent.home().as_ref()) {
                            Ok(r) => {
                                for d in r {
                                    match d {
                                        tapelib_agent::send::Dropped::Sent { file, .. } => {
                                            eprintln!("tapelib-agent: sent {file} for rendering");
                                        }
                                        tapelib_agent::send::Dropped::Rejected { file, why } => {
                                            eprintln!("tapelib-agent: NOT sent {file}: {why}");
                                        }
                                    }
                                }
                            }
                            Err(e) => eprintln!("tapelib-agent: send folder: {e}"),
                        }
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
            eprintln!("tapelib-agent: {e}");
            ExitCode::FAILURE
        }
    }
}
