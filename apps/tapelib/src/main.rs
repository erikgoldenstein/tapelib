//! `tape` — administration and checks. Commands that change the archive open it directly
//! and need the server stopped (single writer); read-only checks never take the lock.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tapelib_api::{Client, Role};
use tapelib_catalog::Catalog;
use tapelib_core::event::{Method, Verification};
use tapelib_store::drill::restore_drill;

mod clock;
mod notify;
use clock::ClockCmd;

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
    /// Repair a journal whose entries span out-of-order date files (verifying the full chain first).
    RepairJournal {
        #[arg(long)]
        root: PathBuf,
    },
    /// Verify and adopt unknown SEALED ingest directories on disk into the journal (server stopped).
    AdoptSealed {
        #[arg(long)]
        config: PathBuf,
    },
    /// Explicitly declare a content permanently lost so fresh backups of healthy footage can proceed (server stopped).
    DeclareLoss {
        #[arg(long)]
        config: PathBuf,
        /// Content ID (`blake3-s...`) whose bytes are permanently unrecoverable.
        #[arg(long)]
        content: String,
        /// Human-readable audit reason recorded in the journal.
        #[arg(long)]
        reason: String,
    },
    /// Where a content is, and its protection level (read-only, from the catalog).
    Whereis {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        config: Option<PathBuf>,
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
    /// Inv. 6: re-hash derivatives; missing or altered ones are removed and made again by the
    /// workers (`--all`: remove every derivative). Server stopped.
    RebuildDerived {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        all: bool,
    },
    /// Rebuild views (by-shoot, by-date, by-device, by-type) and XMP sidecars (server stopped;
    /// the server rebuilds them on `POST /v1/views`).
    Views {
        #[arg(long)]
        config: PathBuf,
        /// `links` (relative symlinks) or `clones` (block clones in another dataset).
        #[arg(long, default_value = "links")]
        mode: String,
        /// XMP beside every by-shoot entry (an Immich external library reads them).
        #[arg(long)]
        sidecars: bool,
    },
    /// D3: compare tapelib's dates with Immich's (three-way); push or suggest per the
    /// `mode` in the Immich config. Reads the catalog only; originals are never written.
    Immich {
        #[arg(long)]
        root: PathBuf,
        /// TOML: url, api_key, path_prefix, mode (independent | tapelib-to-immich |
        /// immich-to-tapelib), tolerance_s.
        #[arg(long)]
        immich: PathBuf,
    },
    /// Device clocks: the QR clock page and measurement from a photo or video of it.
    Clock {
        #[command(subcommand)]
        cmd: ClockCmd,
    },
    /// Copy sealed ingests and hash lists to a non-ZFS target (USB/offline disk, SMB share) as
    /// a transactionally published immutable generation. The target counts once
    /// `tapelib-verifier` (or `restore-drill --location`) has verified it.
    Replicate {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        to: PathBuf,
    },
    /// Operator-directed partial recovery: rescue intact SEALED ingests from a damaged archive
    /// into `<to>/salvage/originals/` without modifying any committed backup generation.
    Salvage {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        to: PathBuf,
    },
    /// Replace a damaged original with a good copy from another location (server stopped):
    /// the copy is hashed first, the result re-read and journaled.
    Repair {
        #[arg(long)]
        config: PathBuf,
        content: String,
        /// The good copy (e.g. `<replica>/originals/…/files/…`).
        #[arg(long)]
        from: PathBuf,
    },
    /// J0: inventory, import and release of an existing archive (Phase 3).
    Import {
        #[command(subcommand)]
        cmd: ImportCmd,
    },
    /// J4: proxies of a shoot or selection into a working folder, with manifest.json; works
    /// offline afterwards. Run again to switch proxy quality in place.
    Checkout {
        #[command(flatten)]
        remote: Remote,
        out: PathBuf,
        /// Shoot ID (from `/v1/shoots`).
        #[arg(long, conflicts_with = "contents")]
        shoot: Option<String>,
        /// Content IDs, comma-separated.
        #[arg(long)]
        contents: Option<String>,
        /// Resolution target (`auto-540p`, `auto-720p`, `auto-1080p`, or `fixed-full|half|quarter|eighth`).
        #[arg(long)]
        target: Option<String>,
        /// Recipes in preference order.
        #[arg(
            long,
            default_value = "h264-intra-quarter,h264-intra-half,h264-gop12-half,h264-gop12-quarter"
        )]
        recipes: String,
    },
    /// J5: send an edit (OTIO, FCP7 XML or CMX EDL) for rendering; refused with every
    /// unresolved reference.
    Send {
        #[command(flatten)]
        remote: Remote,
        project: PathBuf,
        #[arg(long)]
        name: Option<String>,
        /// Frame rate of an EDL (25, 29.97, …).
        #[arg(long)]
        edl_rate: Option<f64>,
    },
    /// Tell the person what happens to their footage (sealed, safe to format, failed, fixity
    /// failure, render ready): desktop notifications and/or webhooks. Runs until stopped; meant
    /// as a user service with a reader certificate.
    Notify {
        #[command(flatten)]
        remote: Remote,
        /// POST each notification as JSON to this URL (repeatable).
        #[arg(long)]
        webhook: Vec<String>,
        /// Webhooks only.
        #[arg(long)]
        no_desktop: bool,
    },
    /// Single-artifact CSR-based mTLS device pairing (`tapelib-enroll://v1/...`).
    Enroll {
        #[command(subcommand)]
        cmd: EnrollCmd,
    },
    /// Deep container, stream, and tag inspection via GStreamer (isolated subprocess for server).
    Inspect { path: PathBuf },
    /// Live remux/transcode a video file to fragmented MP4 on stdout (isolated subprocess for server).
    LiveStream {
        path: PathBuf,
        /// `auto`, `remux`, `1080p`, `720p`, `480p`, or `360p`.
        #[arg(long, default_value = "auto")]
        quality: String,
        /// Start offset in seconds.
        #[arg(long, default_value_t = 0.0)]
        start: f64,
    },
    /// Continuously write atomic MPEG-TS HLS segments to a directory (isolated subprocess for server).
    HlsStream {
        path: PathBuf,
        /// `auto`, `remux`, `1080p`, `720p`, `480p`, or `360p`.
        #[arg(long, default_value = "auto")]
        quality: String,
        /// First segment index to emit (0-based).
        #[arg(long, default_value_t = 0)]
        start_segment: u32,
        /// Target segment duration in seconds.
        #[arg(long, default_value_t = 4)]
        segment_secs: u32,
        /// Directory where `seg_XXXXXX.ts` files are published atomically.
        #[arg(long)]
        out_dir: PathBuf,
    },
    /// Extract a JPEG poster/preview frame to stdout (isolated subprocess for server).
    Poster {
        path: PathBuf,
        /// Timestamp in seconds (defaults to ~15% into the clip).
        #[arg(long)]
        at: Option<f64>,
        /// Maximum width in pixels (default 480).
        #[arg(long, default_value_t = 480)]
        width: u32,
    },
    /// Generate a compact JPEG preview sprite sheet to `--out` and print its JSON geometry
    /// on stdout (isolated subprocess for server).
    Sprite {
        path: PathBuf,
        /// Output JPEG path.
        #[arg(long)]
        out: PathBuf,
        /// Tile width in pixels (default 240).
        #[arg(long, default_value_t = 240)]
        width: u32,
        /// Maximum number of frames in the contact sheet (default 20 -> every 5%).
        #[arg(long, default_value_t = 20)]
        frames: u32,
    },
    /// Stream individual 5%-spaced scrub preview JPEG frames as NDJSON lines on stdout
    /// (progressive 25% -> 10% -> 5% order for long indexed clips, single-pass sequential stream
    /// for short clips and MPEG-TS streams).
    ScrubStream {
        path: PathBuf,
        /// Tile width in pixels (default 240).
        #[arg(long, default_value_t = 240)]
        width: u32,
        /// Number of frames across the clip (default 20 -> every 5%).
        #[arg(long, default_value_t = 20)]
        frames: u32,
    },
    /// Analyze a video clip for focus sharpness, exposure, stability, and scene cuts; writes
    /// either the legacy `ClipAnalysis` JSON (`--format json`) or generic `observations.jsonl`
    /// (`--format jsonl`) to `--out` and prints the summary/meta JSON on stdout.
    Analyze {
        path: PathBuf,
        /// Output path for the full `ClipAnalysis` JSON or `observations.jsonl`.
        #[arg(long)]
        out: PathBuf,
        /// Output format: `json` (legacy `ClipAnalysis`) or `jsonl` (modular `observations.jsonl`).
        #[arg(long, default_value = "json")]
        format: String,
    },
    /// Prepare isolated analyzer inputs (e.g. mono 16 kHz WAV audio or head/tail slices)
    /// using native GStreamer without spawning FFmpeg on the server.
    PrepareInput {
        /// Source media file path.
        #[arg(long)]
        source: PathBuf,
        /// Output directory for prepared input file(s).
        #[arg(long)]
        output: PathBuf,
        /// Requested rendition (`audio-only`).
        #[arg(long, default_value = "audio-only")]
        rendition: String,
        /// Target audio sample rate in Hz (for `audio-only`).
        #[arg(long)]
        sample_rate: Option<u32>,
        /// Target audio channel count (for `audio-only`).
        #[arg(long)]
        channels: Option<u8>,
        /// Optional head window in seconds (combined with `--tail-s` for head-tail selection).
        #[arg(long)]
        head_s: Option<u32>,
        /// Optional tail window in seconds.
        #[arg(long)]
        tail_s: Option<u32>,
        /// Target sampling rate in milli-Hz for `sampled-frames` (e.g. 500 = 0.5 fps).
        #[arg(long)]
        fps_milli: Option<u32>,
        /// Maximum frames to extract for `sampled-frames`.
        #[arg(long)]
        max_frames: Option<u32>,
    },
    /// Report the detected hardware/software H.264 video decoder and encoder backends.
    Hw,
    /// Run a quick (~2–4 s) local benchmark and recommend optimal proxy settings for this machine.
    Bench {
        /// Output full benchmark report as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum EnrollCmd {
    /// Admin: mint a short-lived, single-use `tapelib-enroll://v1/...` pairing URI.
    Token {
        #[command(flatten)]
        remote: Remote,
        /// Name for the new device (embedded in CN `<role>:<name>`).
        #[arg(long)]
        name: String,
        /// Role: reader, agent, verifier, worker, admin.
        #[arg(long, default_value = "admin")]
        role: String,
        /// Direct mTLS server URL to embed in the bundle (defaults to `--server`).
        #[arg(long)]
        direct_server: Option<String>,
        /// Optional HTTPS proxy URL (e.g. `https://tape.erik.gdn`) for redemption.
        #[arg(long)]
        enroll_url: Option<String>,
        /// Token TTL in seconds (60..=3600, default 600).
        #[arg(long, default_value_t = 600)]
        ttl: u64,
    },
    /// New device: redeem a `tapelib-enroll://v1/...` URI into a local PKI directory.
    Redeem {
        uri: String,
        /// Output directory for `ca.pem`, `<name>.pem`, and `<name>.key` (`0600`).
        #[arg(long)]
        out_dir: PathBuf,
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
    /// Intermediate CA signed by the offline root CA (`ca.pem` chain + `ca.key` + `root-ca.pem`).
    /// Deploy this on the online server for enrollment so the root CA key can stay offline.
    InitIntermediate {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value = "online")]
        name: String,
        #[arg(long)]
        out: PathBuf,
    },
    /// Hash-list signing key (`hashlist.key` + `hashlist.pub`); keep a copy of the `.pub`
    /// with every replica's verifier and offline-disk instructions.
    SigningKey {
        #[arg(long)]
        dir: PathBuf,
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

fn server_cfg(p: &Path) -> Result<tapelib_server::Config, Box<dyn std::error::Error>> {
    Ok(toml::from_str(&std::fs::read_to_string(p)?)?)
}

fn rebuild(root: &Path, replace: bool) -> R {
    let writer = if replace {
        Some(tapelib_store::custody::ArchiveWriter::acquire(root)?)
    } else {
        None
    };
    let catalog_dir = root.join("catalog");
    std::fs::create_dir_all(&catalog_dir)?;
    let author_jdir = if let Some(cg) = tapelib_store::generations::resolve_current(root)? {
        cg.verify_journal()?;
        cg.journal_dir()
    } else {
        root.join("journal")
    };
    let live_path = catalog_dir.join("catalog.db");
    let live = Catalog::open(&live_path)?;
    let tmp = tempfile::tempdir_in(&catalog_dir)?;
    let mut fresh = Catalog::open(&tmp.path().join("catalog.db"))?;
    let n = fresh.catch_up(&author_jdir)?;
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
    if let Some(w) = writer {
        drop(fresh);
        drop(live);
        w.rebuild_catalog(true)?;
        println!("rebuild-catalog: live catalog replaced by the rebuilt one");
        return Ok(());
    }
    Err("catalog differs from the journal".into())
}

fn run(cli: Cli) -> R {
    match cli.cmd {
        Cmd::Pki {
            cmd: Pki::Init { dir, name },
        } => tapelib_api::pki::init(&dir, &name)?,
        Cmd::Pki {
            cmd: Pki::InitIntermediate { dir, name, out },
        } => tapelib_api::pki::init_intermediate(&dir, &name, &out)?,
        Cmd::Pki {
            cmd: Pki::SigningKey { dir },
        } => println!("{}", tapelib_store::sign::generate(&dir)?.display()),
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
            tapelib_api::pki::issue(&dir, role, &name, &host, &out)?;
        }
        Cmd::RebuildCatalog { root, replace } => rebuild(&root, replace)?,
        Cmd::RepairJournal { root } => {
            let n = tapelib_store::repair_archive_journal(&root)?;
            if n == 0 {
                println!(
                    "repair-journal: journal in {} is already healthy; no changes made",
                    tapelib_store::Archive::journal_dir(&root).display()
                );
            } else {
                println!(
                    "repair-journal: verified and reordered {n} entries in {} (backups saved under repaired-backup-*)",
                    tapelib_store::Archive::journal_dir(&root).display()
                );
            }
        }
        Cmd::AdoptSealed { config } => {
            let cfg = server_cfg(&config)?;
            let r = tapelib_server::adopt_sealed_archive(&cfg)?;
            print(&r);
        }
        Cmd::DeclareLoss {
            config,
            content,
            reason,
        } => {
            let cfg = server_cfg(&config)?;
            let cid: tapelib_core::id::ContentId = content.parse()?;
            let mut a = tapelib_server::open_archive(&cfg)?;
            a.declare_loss(cid, &reason)?;
            print(&serde_json::json!({
                "declared_loss": cid.to_string(),
                "location": cfg.location.id,
                "reason": reason,
            }));
        }
        Cmd::Verify { config, all } => {
            let cfg = server_cfg(&config)?;
            let mut a = tapelib_server::open_archive(&cfg)?;
            let r = tapelib_server::fixity::run_offline(
                &mut a,
                &cfg.fixity,
                &tapelib_store::fixity::RunOptions {
                    seal_check: true,
                    full: true,
                    sample: true,
                    everything: all,
                },
            )?;
            let historical = if all {
                a.audit_historical_copies()?
            } else {
                Vec::new()
            };
            let mut out = serde_json::to_value(&r)?;
            if !historical.is_empty()
                && let Some(obj) = out.as_object_mut()
            {
                obj.insert(
                    "historical_failed".into(),
                    serde_json::to_value(&historical)?,
                );
            }
            print(&out);
            for (c, msg) in &historical {
                eprintln!("tape: {c}: {msg}");
            }
            if let Some(why) = &r.journal_damage {
                return Err(format!("the journal chain does not verify: {why}").into());
            }
            if !r.failed.is_empty() || !historical.is_empty() {
                // One content can fail several checks (seal check and re-hash).
                let n = r
                    .failed
                    .iter()
                    .chain(historical.iter())
                    .map(|f| f.0)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len();
                return Err(format!("{n} contents failed verification").into());
            }
        }
        Cmd::Whereis {
            root,
            config,
            content,
        } => {
            let id = content.parse()?;
            let (local_id, policy) = match resolve_offline_policy(&root, config.as_deref())? {
                Some(pair) => pair,
                None => {
                    let c = Catalog::open_read_only(&root.join("catalog/catalog.db"))?;
                    let inferred = c
                        .locations()?
                        .into_iter()
                        .next()
                        .map(|l| l.id)
                        .unwrap_or_default();
                    (inferred, tapelib_core::protection::Policy::default())
                }
            };
            let reader = tapelib_store::custody::ArchiveReader::open(&root, local_id, policy)?;
            let now = jiff::Timestamp::now();
            let assessed = reader.custody(now).assess_content(id)?;
            let c = reader.catalog();
            print(&serde_json::json!({
                "occurrences": c.occurrences_of(id)?.into_iter().map(|(i, p)| format!("{i}: {}", String::from_utf8_lossy(&p))).collect::<Vec<_>>(),
                "bytes_at": c.holder(id)?.map(|h| format!("originals/{}/files/{}", h.dir, String::from_utf8_lossy(&h.path))),
                "current_copies": assessed.current_copies,
                "active_copies": assessed.active_copies,
                "level": assessed.level,
            }));
        }
        Cmd::Hashlist { root } => {
            let c = Catalog::open(&root.join("catalog/catalog.db"))?;
            let mut rows = c.sealed_stored_paths()?;
            if rows.is_empty() {
                rows = c.sealed_contents()?;
            }
            print!("{}", tapelib_store::fixity::format_hash_list(&rows));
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
            let (generation, list, ids) = if from.join("CURRENT").is_file()
                || from.join("fixity/hashlist.ids").exists()
                || server.is_some()
            {
                let inv = tapelib_store::drill::resolve_inventory(&from)?;
                let list = String::from_utf8(inv.b3_bytes.clone())?;
                let ids = String::from_utf8(inv.ids_bytes.clone())?;
                tapelib_store::drill::validate_resolved_inventory(&from, &inv, &list, &ids)?;
                (inv.generation, list, ids)
            } else {
                let (gen_id, list) = tapelib_store::drill::resolve_b3_list(&from)?;
                tapelib_store::drill::check_b3_covers_tree(&from, &list)?;
                (gen_id, list, String::new())
            };
            let tmp;
            let scratch = if let Some(t) = to {
                t
            } else {
                tmp = tempfile::tempdir()?;
                tmp.path().to_owned()
            };
            let r = restore_drill(&from, &list, &scratch, sample.max(1))?;
            let failed = tapelib_store::drill::failed_ids(&ids, &r);
            print(&serde_json::json!({
                "source": r.source,
                "generation": generation,
                "restored": r.restored,
                "bytes": r.bytes,
                "failed": r.failed,
                "uncached": r.uncached,
            }));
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
                    failed,
                    tool: format!("tapelib {} restore-drill", env!("CARGO_PKG_VERSION")),
                    uncached: r.uncached,
                    copy_id: None,
                    generation,
                })?;
            }
            if !r.failed.is_empty() {
                return Err(format!("restore drill: {} files failed", r.failed.len()).into());
            }
        }
        Cmd::Import { cmd } => import(cmd)?,
        Cmd::RebuildDerived { config, all } => {
            let a = tapelib_server::open_archive(&server_cfg(&config)?)?;
            let (checked, removed) = a.rebuild_derived(all)?;
            println!(
                "{checked} derivatives checked, {removed} removed; the workers make them again"
            );
        }
        Cmd::Views {
            config,
            mode,
            sidecars,
        } => {
            let a = tapelib_server::open_archive(&server_cfg(&config)?)?;
            let mode: tapelib_store::views::Mode =
                serde_json::from_value(serde_json::Value::String(mode))?;
            print(&a.build_views(
                &tapelib_organize::Settings::default(),
                &tapelib_store::views::ViewSettings { mode, sidecars },
            )?);
        }
        Cmd::Immich { root, immich } => immich_dates(&root, &immich)?,
        Cmd::Clock { cmd } => clock::run(cmd)?,
        Cmd::Replicate { root, to } => print(&tapelib_store::replicate::replicate(&root, &to)?),
        Cmd::Salvage { root, to } => print(&tapelib_store::replicate::salvage(&root, &to)?),
        Cmd::Repair {
            config,
            content,
            from,
        } => {
            let cfg = server_cfg(&config)?;
            let mut a = tapelib_server::open_archive(&cfg)?;
            let p = a.repair(content.parse()?, &from)?;
            println!("repaired {}", p.display());
        }
        Cmd::Checkout {
            remote,
            out,
            shoot,
            contents,
            target,
            recipes,
        } => checkout(
            &remote.client()?,
            &out,
            shoot,
            contents,
            target.as_deref(),
            &recipes,
        )?,
        Cmd::Send {
            remote,
            project,
            name,
            edl_rate,
        } => {
            let format = match (
                project
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                edl_rate,
            ) {
                (Some("otio"), _) => "otio".to_owned(),
                (Some("xml"), _) => "fcp7".to_owned(),
                (Some("edl"), Some(r)) => format!("edl:{r}"),
                (Some("edl"), None) => {
                    return Err("an EDL does not state its frame rate: pass --edl-rate".into());
                }
                (e, _) => {
                    return Err(format!(
                        "unsupported project format {e:?} (.otio, FCP7 .xml, .edl)"
                    )
                    .into());
                }
            };
            let bytes = std::fs::read(&project)?;
            let name = name.unwrap_or_else(|| {
                project
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
            let sent: serde_json::Value = remote.client()?.post_bytes(
                &format!(
                    "/v1/projects?format={format}&name={}",
                    name.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "_")
                ),
                bytes,
            )?;
            print(&sent);
        }
        Cmd::Enroll { cmd } => match cmd {
            EnrollCmd::Token {
                remote,
                name,
                role,
                direct_server,
                enroll_url,
                ttl,
            } => {
                let role: Role = serde_json::from_value(serde_json::Value::String(role))?;
                let req = tapelib_api::enroll::CreateTokenReq {
                    name,
                    role,
                    server: direct_server.unwrap_or_else(|| remote.server.clone()),
                    enroll_url,
                    ttl_secs: Some(ttl),
                };
                let resp: tapelib_api::enroll::CreateTokenResp =
                    remote.client()?.post_json("/v1/enroll/tokens", &req)?;
                println!("{}", resp.uri);
            }
            EnrollCmd::Redeem { uri, out_dir } => {
                let enrolled = tapelib_api::enroll::redeem_to_dir(&uri, &out_dir)?;
                println!(
                    "Enrolled {:?}:{} for {} in {}",
                    enrolled.role,
                    enrolled.name,
                    enrolled.server,
                    enrolled.tls_dir.display()
                );
            }
        },
        Cmd::Notify {
            remote,
            webhook,
            no_desktop,
        } => notify::run(&remote.client()?, !no_desktop, &webhook)?,
        Cmd::Inspect { path } => {
            tapelib_media_gstreamer::init()?;
            let info = tapelib_media_gstreamer::inspect::inspect(&path)?;
            println!("{}", serde_json::to_string(&info)?);
        }
        Cmd::LiveStream {
            path,
            quality,
            start,
        } => {
            tapelib_media_gstreamer::init()?;
            let q = tapelib_media_gstreamer::live::LiveQuality::parse(&quality)?;
            let mut stdout = std::io::stdout().lock();
            tapelib_media_gstreamer::live::stream_to_writer(&path, q, start.max(0.0), &mut stdout)?;
        }
        Cmd::HlsStream {
            path,
            quality,
            start_segment,
            segment_secs,
            out_dir,
        } => {
            tapelib_media_gstreamer::init()?;
            let q = tapelib_media_gstreamer::live::LiveQuality::parse(&quality)?;
            tapelib_media_gstreamer::live::stream_hls_segments(
                &path,
                q,
                start_segment,
                segment_secs,
                &out_dir,
            )?;
        }
        Cmd::Poster { path, at, width } => {
            use std::io::Write as _;
            tapelib_media_gstreamer::init()?;
            let jpeg = tapelib_media_gstreamer::live::poster_jpeg(&path, at, width)?;
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&jpeg)?;
            stdout.flush()?;
        }
        Cmd::Sprite {
            path,
            out,
            width,
            frames,
        } => {
            tapelib_media_gstreamer::init()?;
            let meta = tapelib_media_gstreamer::derive::preview_sprite(&path, width, frames, &out)?;
            println!("{}", serde_json::to_string(&meta)?);
        }
        Cmd::ScrubStream {
            path,
            width,
            frames,
        } => {
            use std::io::Write as _;
            tapelib_media_gstreamer::init()?;
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            tapelib_media_gstreamer::derive::stream_scrub_frames(&path, width, frames, |frame| {
                let line = serde_json::json!({
                    "index": frame.index,
                    "total": frame.total,
                    "pct": frame.pct,
                    "time_s": frame.time_s,
                    "width": frame.width,
                    "height": frame.height,
                    "mode": frame.mode,
                    "jpeg_b64": encode_base64(&frame.jpeg),
                });
                if let Ok(s) = serde_json::to_string(&line) {
                    let _ = writeln!(lock, "{s}");
                    let _ = lock.flush();
                }
            })?;
        }
        Cmd::Analyze { path, out, format } => {
            tapelib_media_gstreamer::init()?;
            if format == "jsonl" {
                let meta = tapelib_media_gstreamer::analyze::analyze_clip_jsonl(&path, &out)?;
                println!("{}", serde_json::to_string(&meta)?);
            } else {
                let analysis = tapelib_media_gstreamer::analyze::analyze_clip(&path, &out)?;
                println!("{}", serde_json::to_string(&analysis.to_summary())?);
            }
        }
        Cmd::PrepareInput {
            source,
            output,
            rendition,
            sample_rate,
            channels,
            head_s,
            tail_s,
            fps_milli,
            max_frames,
        } => {
            tapelib_media_gstreamer::init()?;
            let rend = match rendition.as_str() {
                "audio-only" => tapelib_analysis::manifest::RenditionKind::AudioOnly,
                "proxy-preferred" => tapelib_analysis::manifest::RenditionKind::ProxyPreferred,
                "sampled-frames" => tapelib_analysis::manifest::RenditionKind::SampledFrames,
                _ => tapelib_analysis::manifest::RenditionKind::Original,
            };
            let selection = if rend == tapelib_analysis::manifest::RenditionKind::SampledFrames {
                tapelib_analysis::manifest::SelectionSpec::Sampled {
                    fps_milli: fps_milli.unwrap_or(500),
                    max_frames: max_frames.unwrap_or(32),
                }
            } else {
                match (head_s, tail_s) {
                    (Some(h), Some(t)) => tapelib_analysis::manifest::SelectionSpec::HeadTail {
                        head_s: h,
                        tail_s: t,
                    },
                    (Some(h), None) => tapelib_analysis::manifest::SelectionSpec::HeadTail {
                        head_s: h,
                        tail_s: 0,
                    },
                    (None, Some(t)) => tapelib_analysis::manifest::SelectionSpec::HeadTail {
                        head_s: 0,
                        tail_s: t,
                    },
                    (None, None) => tapelib_analysis::manifest::SelectionSpec::Full,
                }
            };
            let stream = if rend == tapelib_analysis::manifest::RenditionKind::SampledFrames {
                tapelib_analysis::manifest::StreamKind::Video
            } else {
                tapelib_analysis::manifest::StreamKind::Audio
            };
            let spec = tapelib_analysis::manifest::InputSpec {
                stream,
                rendition: rend,
                selection,
                sample_rate,
                channels,
                require_exact_pts: true,
            };
            let files = tapelib_media_gstreamer::inputs::prepare_input(&source, &spec, &output)?;
            println!("{}", serde_json::to_string(&files)?);
        }
        Cmd::Hw => {
            tapelib_media_gstreamer::init()?;
            let dec = tapelib_media_gstreamer::hw::detect_h264_decoder();
            let enc = tapelib_media_gstreamer::hw::detect_h264();
            println!(
                "h264_decoder={} hw_decode={} h264_encoder={} factory={} raw_format={} hardware={}",
                dec.label(),
                dec.is_hardware(),
                enc.label(),
                enc.factory_name(),
                enc.raw_format(),
                enc.is_hardware()
            );
        }
        Cmd::Bench { json } => {
            let report = tapelib_media_gstreamer::sysbench::run()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "System: {} ({} threads, {} GiB RAM)",
                    report.system.cpu_model, report.system.cpu_cores, report.system.ram_gib
                );
                println!(
                    "H.264 decode: {} | encode: {}",
                    report.system.h264_decoder, report.system.h264_encoder
                );
                for m in &report.measurements {
                    println!(
                        "  {:24} decode {:6.1} fps ({:4.1}x RT) · scrub {:5.1} ms · encode {:4.1}x RT",
                        m.label,
                        m.decode_fps,
                        m.decode_x_realtime,
                        m.scrub_median_ms,
                        m.encode_x_realtime
                    );
                }
                println!(
                    "Recommended: {} · {} (4K -> {}, 1080p -> {})",
                    report.recommended_target.label(),
                    report.recommended_spec.summary(),
                    report.example_4k_recipe,
                    report.example_1080p_recipe
                );
                println!("Why: {}", report.rationale);
                println!("Completed in {} ms", report.elapsed_ms);
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tape: {e}");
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
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

fn rules_of(p: Option<&Path>) -> Result<tapelib_import::Rules, Box<dyn std::error::Error>> {
    Ok(match p {
        Some(p) => toml::from_str(&std::fs::read_to_string(p)?)?,
        None => tapelib_import::Rules::default(),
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
            let records = tapelib_import::inventory(&source, &state, &rules)?;
            let catalog = root
                .map(|r| Catalog::open(&r.join("catalog/catalog.db")))
                .transpose()?;
            let have = |c| {
                catalog
                    .as_ref()
                    .is_some_and(|k| k.holder(c).ok().flatten().is_some())
            };
            let items = tapelib_import::classify(&records, &have, &rules);
            let list = b3sum.map(std::fs::read_to_string).transpose()?;
            let r = tapelib_import::reconcile(&items, list.as_deref());
            let mut out = String::new();
            for i in &items {
                out.push_str(&serde_json::to_string(i)?);
                out.push('\n');
            }
            tapelib_io::durable::write_durable(&state, "classified.jsonl", out.as_bytes())?;
            tapelib_io::durable::write_durable(
                &state,
                "reconciliation.json",
                &serde_json::to_vec_pretty(&r)?,
            )?;
            print!("{}", r.text());
            if !r.sums_up() {
                let _ = std::fs::remove_file(state.join(tapelib_import::FINALIZED));
                return Err("reconciliation does not sum up".into());
            }
            if r.external
                .as_ref()
                .is_some_and(|x| !x.differing.is_empty() || !x.missing.is_empty())
            {
                let _ = std::fs::remove_file(state.join(tapelib_import::FINALIZED));
                return Err("the source differs from its external listing".into());
            }
            let _ = tapelib_import::finalize_inventory_with_rules(
                &source, &state, &records, &items, &rules,
            )?;
        }
        ImportCmd::Run {
            source,
            config,
            label,
            rules,
            assume_read_only,
        } => {
            let cfg = server_cfg(&config)?;
            let mut a = tapelib_server::open_archive(&cfg)?;
            let mut inner = tapelib_source_folder::FolderSource::new(&source, "import").with_facts(
                tapelib_core::ingest::CarrierFacts {
                    source_kind: "import".into(),
                    label: Some(label),
                    ..Default::default()
                },
            );
            if assume_read_only {
                inner = inner.assume_read_only();
            }
            let src = tapelib_import::Filtered {
                inner,
                rules: rules_of(rules.as_deref())?,
            };
            let s = tapelib_ingest::ingest(
                &mut [&mut a as &mut dyn tapelib_ingest::Target],
                &src,
                &tapelib_core::event::AgentClock {
                    agent: "tapelib-cli".into(),
                    ..Default::default()
                },
            )?
            .remove(0);
            let _ = a.probe_new();
            print(&s.report);
        }
        ImportCmd::Release {
            state,
            root,
            config,
        } => {
            let Some((local_id, policy)) = resolve_offline_policy(&root, config.as_deref())? else {
                return Err(
                    "Keep the source: authoritative protection policy is unavailable for this root (pass --config <server.toml>)"
                        .into(),
                );
            };
            let fin = tapelib_import::load_finalized(&state).map_err(|e| {
                format!("Keep the source: finalized inventory invalid or missing ({e}; re-run `tape import inventory`)")
            })?;
            let source_drift = tapelib_import::verify_source_matches_finalized(&fin)?;
            let rel_inv = tapelib_store::custody::ReleaseInventory {
                inventory_id: fin.inventory_id.clone(),
                digest: fin.digest.clone(),
                entries: fin
                    .entries
                    .iter()
                    .map(|e| tapelib_store::custody::ReleaseEntry {
                        raw_path: e.raw_path(),
                        display_path: e.path.clone(),
                        size: e.size,
                        content: e.content,
                        excluded: matches!(e.class, tapelib_import::Class::Excluded { .. }),
                        unreadable: matches!(e.class, tapelib_import::Class::Unreadable { .. }),
                    })
                    .collect(),
            };
            let reader = tapelib_store::custody::ArchiveReader::open(&root, local_id, policy)?;
            let mut decision = reader
                .custody(jiff::Timestamp::now())
                .authorize_release(&rel_inv)?;
            if !source_drift.is_empty() {
                decision.allowed = false;
                decision.reasons.extend(source_drift);
            }
            if decision.allowed {
                println!(
                    "The source may be deleted: every file is in the archive at SafeToFormat or better (inventory {}).",
                    decision.inventory_id
                );
            } else {
                println!(
                    "Keep the source. {} reasons block release (inventory {}):",
                    decision.reasons.len(),
                    decision.inventory_id
                );
                for h in decision.reasons.iter().take(50) {
                    println!("  {h}");
                }
                return Err("not releasable".into());
            }
        }
    }
    Ok(())
}

fn canonical_or_clean(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn resolve_offline_policy(
    root: &Path,
    config: Option<&Path>,
) -> Result<Option<(String, tapelib_core::protection::Policy)>, Box<dyn std::error::Error>> {
    let saved = tapelib_store::load_runtime_policy(root)?;
    if let Some(cfg_path) = config {
        let cfg = server_cfg(cfg_path)?;
        if canonical_or_clean(&cfg.root) != canonical_or_clean(root) {
            return Err(format!(
                "config {} specifies root {}, which does not match --root {}",
                cfg_path.display(),
                cfg.root.display(),
                root.display()
            )
            .into());
        }
        if let Some(rp) = &saved
            && rp.location_id != cfg.location.id
        {
            return Err(format!(
                "config {} specifies location {:?}, which conflicts with archive location {:?}",
                cfg_path.display(),
                cfg.location.id,
                rp.location_id
            )
            .into());
        }
        return Ok(Some((
            cfg.location.id,
            tapelib_core::protection::Policy {
                numcopies: cfg.numcopies,
            },
        )));
    }
    Ok(saved.map(|rp| {
        let policy = rp.policy();
        (rp.location_id, policy)
    }))
}

/// The server and this client's identity (`<tls-dir>/<identity>.pem|.key`, `ca.pem`).
#[derive(clap::Args, Debug)]
pub struct Remote {
    #[arg(long)]
    server: String,
    #[arg(long)]
    tls_dir: PathBuf,
    #[arg(long)]
    identity: String,
}

impl Remote {
    pub fn client(&self) -> Result<Client, Box<dyn std::error::Error>> {
        let t = &self.tls_dir;
        Ok(Client::new(
            &self.server,
            &t.join("ca.pem"),
            &t.join(format!("{}.pem", self.identity)),
            &t.join(format!("{}.key", self.identity)),
        )?)
    }
}

fn checkout(
    c: &Client,
    out: &Path,
    shoot: Option<String>,
    contents: Option<String>,
    target: Option<&str>,
    recipes: &str,
) -> R {
    let contents = match (shoot, contents) {
        (Some(s), _) => {
            let shoots: Vec<serde_json::Value> = c.get("/v1/shoots")?;
            let sh = shoots
                .iter()
                .find(|x| x["id"].as_str() == Some(s.as_str()))
                .ok_or_else(|| format!("no shoot {s}"))?;
            sh["clips"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(",")
        }
        (None, Some(cs)) => cs,
        (None, None) => return Err("--shoot or --contents".into()),
    };
    let content_ids: Vec<tapelib_core::id::ContentId> = contents
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<tapelib_core::id::ContentId>()
                .map_err(|_| format!("bad content id: {s}"))
        })
        .collect::<std::result::Result<_, _>>()?;
    let recipe_list: Vec<String> = recipes
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let co: tapelib_store::projects::Checkout = c.post_json(
        "/v1/checkout",
        &serde_json::json!({
            "contents": content_ids,
            "target": target.filter(|t| !t.is_empty()),
            "recipes": (!recipe_list.is_empty()).then_some(recipe_list),
        }),
    )?;
    std::fs::create_dir_all(out)?;
    let old: Option<tapelib_store::projects::Checkout> = std::fs::read(out.join("manifest.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    for i in &co.items {
        let have = old.as_ref().is_some_and(|o| {
            o.items
                .iter()
                .any(|x| x.content == i.content && x.recipe == i.recipe)
        });
        let target = out.join(&i.file_name);
        if have && target.exists() {
            continue;
        }
        // Download beside, then replace: an editor holding the old proxy sees one file change.
        let part = out.join(format!(".{}.part", i.file_name));
        c.download(&format!("/v1/derived/{}/{}", i.content, i.recipe), &part)?;
        std::fs::rename(&part, &target)?;
    }
    tapelib_io::durable::write_durable(out, "manifest.json", &serde_json::to_vec_pretty(&co)?)?;
    println!("{} proxies in {}", co.items.len(), out.display());
    if !co.missing.is_empty() {
        println!(
            "{} selected clips have no proxy yet: {:?}",
            co.missing.len(),
            co.missing
        );
    }
    Ok(())
}

/// Content → its `views/by-shoot` entry (relative to the root), from the XMP beside each entry.
fn by_shoot_entries(
    root: &Path,
) -> Result<std::collections::BTreeMap<String, String>, Box<dyn std::error::Error>> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            if e.file_type()?.is_dir() {
                walk(&e.path(), out)?;
            } else if e.path().extension().is_some_and(|x| x == "xmp") {
                out.push(e.path());
            }
        }
        Ok(())
    }
    let base = root.join("views/by-shoot");
    let mut xmps = Vec::new();
    walk(&base, &mut xmps).map_err(|e| {
        format!(
            "{}: {e} (build the views with sidecars first: `tape views --sidecars`)",
            base.display()
        )
    })?;
    let mut links = 0;
    let mut map = std::collections::BTreeMap::new();
    for x in xmps {
        let text = std::fs::read_to_string(&x)?;
        let Some(id) = text
            .split("tapelib:ContentId=\"")
            .nth(1)
            .and_then(|r| r.split('"').next())
        else {
            continue;
        };
        let entry = x.with_extension("");
        if entry
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            links += 1;
        }
        if let Ok(rel) = entry.strip_prefix(root) {
            map.insert(id.to_owned(), rel.to_string_lossy().into_owned());
        }
    }
    if links > 0 {
        eprintln!(
            "tape: {links} by-shoot entries are symlinks, and Immich does not follow symlinks (its \
             scan finds nothing there): build the views as clones (`tape views --mode clones \
             --sidecars`)"
        );
    }
    Ok(map)
}

fn immich_dates(root: &Path, cfg: &Path) -> R {
    use tapelib_library_immich::{Immich, Item, Outcome};
    let cfg: tapelib_library_immich::Config = toml::from_str(&std::fs::read_to_string(cfg)?)?;
    let catalog = Catalog::open(&root.join("catalog/catalog.db"))?;
    let settings = tapelib_organize::Settings::default();
    let (clips, _) = tapelib_store::library::organize_catalog(&catalog, &settings)?;
    let tz = jiff::tz::TimeZone::get(&settings.default_tz)?;
    // Immich indexing the by-shoot views: each entry's XMP names its content.
    let views = match cfg.library {
        tapelib_library_immich::Library::Originals => None,
        tapelib_library_immich::Library::ByShoot => Some(by_shoot_entries(root)?),
    };
    let mut items = Vec::new();
    for c in &clips {
        let Some(h) = catalog.holder(c.id)? else {
            continue;
        };
        let path = match &views {
            None => format!(
                "originals/{}/files/{}",
                h.dir,
                String::from_utf8_lossy(&h.path)
            ),
            Some(v) => match v.get(&c.id.to_string()) {
                Some(p) => p.clone(),
                None => continue,
            },
        };
        let base = c.raw_time.as_ref().and_then(|r| match r.offset_min {
            Some(m) => jiff::tz::TimeZone::fixed(jiff::tz::Offset::from_seconds(m * 60).ok()?)
                .to_ambiguous_timestamp(r.civil)
                .compatible()
                .ok(),
            None => tz.to_ambiguous_timestamp(r.civil).compatible().ok(),
        });
        items.push(Item {
            content: c.id.to_string(),
            path,
            base,
            tapelib: c.time,
        });
    }
    let state_dir = root.join("derived/immich");
    std::fs::create_dir_all(&state_dir)?;
    let mut pushed = std::fs::read(state_dir.join("pushed.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let out = Immich::new(cfg)
        .map_err(|e| e.to_string())?
        .run(&items, &mut pushed)
        .map_err(|e| e.to_string())?;
    tapelib_io::durable::write_durable(
        &state_dir,
        "pushed.json",
        &serde_json::to_vec_pretty(&pushed)?,
    )?;
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    for (c, o) in &out {
        let k = match o {
            Outcome::Same => "same",
            Outcome::Differs {
                edited_in_immich: true,
                ..
            } => "edited in Immich (left alone)",
            Outcome::Differs { .. } => "differs",
            Outcome::Pushed { .. } => "pushed",
            Outcome::Suggested { immich } => {
                println!("suggestion: {c} -> {immich} (from Immich)");
                "suggested"
            }
            Outcome::NotInImmich => "not in Immich",
            Outcome::NoDate => "no tapelib date",
            Outcome::Reverted { .. } => "reverted by Immich",
        };
        *counts.entry(k).or_default() += 1;
    }
    if counts.contains_key("reverted by Immich") {
        eprintln!(
            "tape: Immich did not keep the pushed dates: it stores a date edit as a sidecar \
             beside the file, and this library is read-only to it. Index the by-shoot views \
             instead (`tape views --sidecars`, `library = \"by-shoot\"`): Immich then reads \
             tapelib's dates from tapelib's own sidecars."
        );
    }
    print(&counts);
    Ok(())
}

/// Minimal RFC 4648 standard base64 encoder (avoids extra crate dependency in the CLI binary).
fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}
