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
    /// J0: inventory, import and release of an existing archive (Phase 3).
    Import {
        #[command(subcommand)]
        cmd: ImportCmd,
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
        Cmd::Import { cmd } => import(cmd)?,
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

#[derive(Subcommand)]
enum ImportCmd {
    /// Read-only: hash and classify every file of the source; resumable (state outside the
    /// source); optionally reconciled against the Phase 0 `b3sum` listing.
    Inventory {
        source: PathBuf,
        #[arg(long)]
        state: PathBuf,
        /// Archive root: duplicates of existing assets are recognized (catalog read only).
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        b3sum: Option<PathBuf>,
        /// Exclusion rules (TOML); the defaults leave out system files and caches.
        #[arg(long)]
        rules: Option<PathBuf>,
    },
    /// Copy the source into originals/imports with the same verify/seal/journal as a card
    /// (server stopped). Excluded files are counted, not copied.
    Run {
        source: PathBuf,
        #[arg(long)]
        config: PathBuf,
        /// Source label recorded as provenance (e.g. "old-nas", "drive-2014").
        #[arg(long)]
        label: String,
        #[arg(long)]
        rules: Option<PathBuf>,
        /// Accept a writable folder (only for trees nothing else writes to; reported).
        #[arg(long)]
        assume_read_only: bool,
    },
    /// Whether the source may be deleted: every imported file at SafeToFormat or better, and
    /// nothing unreadable. Lists what holds it back.
    Release {
        #[arg(long)]
        state: PathBuf,
        #[arg(long)]
        root: PathBuf,
    },
}

fn rules_of(p: Option<&Path>) -> Result<vidlib_import::Rules, Box<dyn std::error::Error>> {
    Ok(match p {
        Some(p) => toml::from_str(&std::fs::read_to_string(p)?)?,
        None => vidlib_import::Rules::default(),
    })
}

fn import(cmd: ImportCmd) -> R {
    match cmd {
        ImportCmd::Inventory {
            source,
            state,
            root,
            b3sum,
            rules,
        } => {
            let rules = rules_of(rules.as_deref())?;
            let records = vidlib_import::inventory(&source, &state, &rules)?;
            let catalog = root
                .map(|r| Catalog::open(&r.join("catalog/catalog.db")))
                .transpose()?;
            let have = |c| {
                catalog
                    .as_ref()
                    .is_some_and(|k| k.holder(c).ok().flatten().is_some())
            };
            let items = vidlib_import::classify(&records, &have, &rules);
            let list = b3sum.map(std::fs::read_to_string).transpose()?;
            let r = vidlib_import::reconcile(&items, list.as_deref());
            let mut out = String::new();
            for i in &items {
                out.push_str(&serde_json::to_string(i)?);
                out.push('\n');
            }
            vidlib_io::durable::write_durable(&state, "classified.jsonl", out.as_bytes())?;
            vidlib_io::durable::write_durable(
                &state,
                "reconciliation.json",
                &serde_json::to_vec_pretty(&r)?,
            )?;
            print!("{}", r.text());
            if !r.sums_up() {
                return Err("reconciliation does not sum up".into());
            }
            if r.external
                .as_ref()
                .is_some_and(|x| !x.differing.is_empty() || !x.missing.is_empty())
            {
                return Err("the source differs from its external listing".into());
            }
        }
        ImportCmd::Run {
            source,
            config,
            label,
            rules,
            assume_read_only,
        } => {
            let cfg = server_cfg(&config)?;
            let mut a = vidlib_server::open_archive(&cfg)?;
            let mut inner = vidlib_source_folder::FolderSource::new(&source, "import").with_facts(
                vidlib_core::ingest::CarrierFacts {
                    source_kind: "import".into(),
                    label: Some(label),
                    ..Default::default()
                },
            );
            if assume_read_only {
                inner = inner.assume_read_only();
            }
            let src = vidlib_import::Filtered {
                inner,
                rules: rules_of(rules.as_deref())?,
            };
            let s = vidlib_ingest::ingest(
                &mut [&mut a as &mut dyn vidlib_ingest::Target],
                &src,
                &vidlib_core::event::AgentClock {
                    agent: "vidlib-cli".into(),
                    ..Default::default()
                },
            )?
            .remove(0);
            let _ = a.probe_new();
            print(&s.report);
        }
        ImportCmd::Release { state, root } => {
            let c = Catalog::open(&root.join("catalog/catalog.db"))?;
            let now = jiff::Timestamp::now();
            let facts = c.facts(None)?;
            let mut held = Vec::new();
            for line in std::fs::read_to_string(state.join("classified.jsonl"))?.lines() {
                let i: vidlib_import::Classified = serde_json::from_str(line)?;
                match (&i.class, i.content) {
                    (vidlib_import::Class::Excluded { .. }, _) => {}
                    (vidlib_import::Class::Unreadable { error }, _) => held.push(format!(
                        "{}: unreadable ({error}): not in the archive",
                        i.path
                    )),
                    (_, Some(id)) => {
                        let level =
                            facts.level(id, vidlib_core::protection::Policy::default(), now);
                        if level < vidlib_core::protection::Level::SafeToFormat {
                            held.push(format!("{}: {level:?}", i.path));
                        }
                    }
                    (_, None) => held.push(format!("{}: no content", i.path)),
                }
            }
            if held.is_empty() {
                println!(
                    "The source may be deleted: every file is in the archive at SafeToFormat or better."
                );
            } else {
                println!("Keep the source. {} files are not safe yet:", held.len());
                for h in held.iter().take(50) {
                    println!("  {h}");
                }
                return Err("not releasable".into());
            }
        }
    }
    Ok(())
}
