//! `vidlib` — administration and checks. Commands that change the archive open it directly
//! and need the server stopped (single writer); read-only checks never take the lock.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use vidlib_api::{Client, Role};
use vidlib_catalog::Catalog;
use vidlib_core::event::{Method, Verification};
use vidlib_store::drill::restore_drill;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Private CA for server and clients.
    Pki {
        #[command(subcommand)]
        cmd: Pki,
    },
    /// Replay the journal into a new catalog and compare it with the live one (S3.5).
    /// `--replace` swaps the rebuilt one in (server stopped).
    RebuildCatalog {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        replace: bool,
    },
    /// Fixity run on the archive (server stopped; the server schedules its own runs).
    Verify {
        #[arg(long)]
        config: PathBuf,
        /// Re-hash everything now.
        #[arg(long)]
        all: bool,
    },
    /// Where a content is, and its protection level (read-only, from the catalog).
    Whereis {
        #[arg(long)]
        root: PathBuf,
        content: String,
    },
    /// Print the `b3sum -c` list of every sealed original (read-only).
    Hashlist {
        #[arg(long)]
        root: PathBuf,
    },
    /// Restore from a copy of the archive tree into scratch and verify against its hash list.
    RestoreDrill {
        /// The archive tree to restore from (archive root, replica mount, offline disk).
        #[arg(long)]
        from: PathBuf,
        /// Scratch directory (a temporary one when omitted; removed afterwards).
        #[arg(long)]
        to: Option<PathBuf>,
        /// Every n-th file (1 = everything).
        #[arg(long, default_value_t = 1)]
        sample: usize,
        /// Report the result to the server as verifications of this location.
        #[arg(long)]
        location: Option<String>,
        #[arg(long, requires = "location")]
        server: Option<String>,
        #[arg(long, requires = "server")]
        tls_dir: Option<PathBuf>,
        #[arg(long, requires = "server")]
        identity: Option<String>,
    },
    /// Import a folder (read-only mount or snapshot) into the archive (server stopped).
    Import {
        #[arg(long)]
        config: PathBuf,
        path: PathBuf,
        /// Accept a writable folder (only for trees nothing else writes to; reported).
        #[arg(long)]
        assume_read_only: bool,
    },
}

#[derive(Subcommand)]
enum Pki {
    Init {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value = "home")]
        name: String,
    },
    /// Server certificate (`--host` repeated) or client (`--role`).
    Issue {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        name: String,
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        host: Vec<String>,
        #[arg(long)]
        out: PathBuf,
    },
}

type R = Result<(), Box<dyn std::error::Error>>;

fn print<T: serde::Serialize>(v: &T) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

fn server_cfg(p: &Path) -> Result<vidlib_server::Config, Box<dyn std::error::Error>> {
    Ok(toml::from_str(&std::fs::read_to_string(p)?)?)
}

fn rebuild(root: &Path, replace: bool) -> R {
    let live_path = root.join("catalog/catalog.db");
    let live = Catalog::open(&live_path)?;
    let tmp = tempfile::tempdir_in(root.join("catalog"))?;
    let mut fresh = Catalog::open(&tmp.path().join("catalog.db"))?;
    let n = fresh.catch_up(&root.join("journal"))?;
    let (a, b) = (live.dump()?, fresh.dump()?);
    if a == b {
        println!(
            "rebuild-catalog: {n} entries replayed; rebuilt catalog is identical to the live one"
        );
        return Ok(());
    }
    let diff: Vec<_> = a
        .lines()
        .zip(b.lines())
        .filter(|(x, y)| x != y)
        .take(10)
        .collect();
    eprintln!("rebuild-catalog: DIFFERENT from the live catalog; first differences: {diff:#?}");
    if replace {
        drop(fresh);
        drop(live);
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(root.join(format!("catalog/catalog.db{ext}")));
        }
        let mut c = Catalog::open(&live_path)?;
        c.catch_up(&root.join("journal"))?;
        println!("rebuild-catalog: live catalog replaced by the rebuilt one");
        return Ok(());
    }
    Err("catalog differs from the journal".into())
}

fn run(cli: Cli) -> R {
    match cli.cmd {
        Cmd::Pki {
            cmd: Pki::Init { dir, name },
        } => vidlib_api::pki::init(&dir, &name)?,
        Cmd::Pki {
            cmd:
                Pki::Issue {
                    dir,
                    name,
                    role,
                    host,
                    out,
                },
        } => {
            let role = role
                .map(|r| {
                    Role::parse(&format!("{r}:x"))
                        .map(|x| x.0)
                        .ok_or("role: agent, verifier, reader or admin")
                })
                .transpose()?;
            vidlib_api::pki::issue(&dir, role, &name, &host, &out)?;
        }
        Cmd::RebuildCatalog { root, replace } => rebuild(&root, replace)?,
        Cmd::Verify { config, all } => {
            let cfg = server_cfg(&config)?;
            let mut a = vidlib_server::open_archive(&cfg)?;
            let r = vidlib_server::fixity::run(
                &mut a,
                &cfg.fixity,
                &vidlib_store::fixity::RunOptions {
                    seal_check: true,
                    full: true,
                    sample: true,
                    everything: all,
                },
            )?;
            print(&r);
            if !r.failed.is_empty() {
                return Err(format!("{} contents failed verification", r.failed.len()).into());
            }
        }
        Cmd::Whereis { root, content } => {
            let c = Catalog::open(&root.join("catalog/catalog.db"))?;
            let id = content.parse()?;
            let facts = c.facts(Some(&[id]))?;
            let now = jiff::Timestamp::now();
            print(&serde_json::json!({
                "occurrences": c.occurrences_of(id)?.into_iter().map(|(i, p)| format!("{i}: {}", String::from_utf8_lossy(&p))).collect::<Vec<_>>(),
                "bytes_at": c.holder(id)?.map(|h| format!("originals/{}/files/{}", h.dir, String::from_utf8_lossy(&h.path))),
                "current_copies": facts.current_copies(id, now).into_iter().map(|l| l.id.clone()).collect::<Vec<_>>(),
                "level": facts.level(id, vidlib_core::protection::Policy::default(), now),
            }));
        }
        Cmd::Hashlist { root } => {
            let c = Catalog::open(&root.join("catalog/catalog.db"))?;
            let rows = c.sealed_contents()?;
            let paths: Vec<(String, _)> = rows
                .iter()
                .map(|(id, h)| {
                    (
                        format!(
                            "originals/{}/files/{}",
                            h.dir,
                            String::from_utf8_lossy(&h.path)
                        ),
                        *id,
                    )
                })
                .collect();
            print!(
                "{}",
                vidlib_mhl::b3sum_list(paths.iter().map(|(p, c)| (p.as_str(), c)))
            );
        }
        Cmd::RestoreDrill {
            from,
            to,
            sample,
            location,
            server,
            tls_dir,
            identity,
        } => {
            let list = std::fs::read_to_string(from.join("fixity/hashlist.b3"))?;
            let tmp;
            let scratch = if let Some(t) = to {
                t
            } else {
                tmp = tempfile::tempdir()?;
                tmp.path().to_owned()
            };
            let r = restore_drill(&from, &list, &scratch, sample.max(1))?;
            print(
                &serde_json::json!({ "source": r.source, "restored": r.restored, "bytes": r.bytes, "failed": r.failed }),
            );
            if let (Some(loc), Some(url), Some(tls), Some(who)) =
                (location, server, tls_dir, identity)
            {
                let c = Client::new(
                    &url,
                    &tls.join("ca.pem"),
                    &tls.join(format!("{who}.pem")),
                    &tls.join(format!("{who}.key")),
                )?;
                c.report_verification(&Verification {
                    location: loc,
                    method: Method::Drill,
                    ok: r.ok.clone(),
                    failed: vec![],
                    tool: format!("vidlib {} restore-drill", env!("CARGO_PKG_VERSION")),
                    uncached: true,
                })?;
            }
            if !r.failed.is_empty() {
                return Err(format!("restore drill: {} files failed", r.failed.len()).into());
            }
        }
        Cmd::Import {
            config,
            path,
            assume_read_only,
        } => {
            let cfg = server_cfg(&config)?;
            let mut a = vidlib_server::open_archive(&cfg)?;
            let mut src = vidlib_source_folder::FolderSource::new(&path, "folder");
            if assume_read_only {
                src = src.assume_read_only();
            }
            let s = vidlib_ingest::ingest(
                &mut [&mut a as &mut dyn vidlib_ingest::Target],
                &src,
                &vidlib_core::event::AgentClock {
                    agent: "vidlib-cli".into(),
                    ..Default::default()
                },
            )?
            .remove(0);
            print(&s.report);
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vidlib: {e}");
            ExitCode::FAILURE
        }
    }
}
