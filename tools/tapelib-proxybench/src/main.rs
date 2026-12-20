//! `tapelib-proxybench` — Phase 0.10 evidence tool (PLAN.md §Phase 0): on the laptop, encode
//! each candidate proxy recipe from real source clips and measure software encode speed,
//! decode headroom, real-time playback drops, scrubbing (accurate-seek) latency and the proxy
//! contract (same frame count). Editor-neutral; the in-editor check (`FilmCraft`) is a manual
//! step on the proxies this tool leaves behind. Sources are only read.

mod bench;

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};

use tapelib_media_gstreamer::proxy::{ALL, Recipe};

#[derive(Parser)]
#[command(
    name = "tapelib-proxybench",
    about = "Proxy recipe benchmark (Phase 0.10)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Encode and measure every recipe for each source; results as JSON lines on stdout.
    Run {
        /// Directory for the proxies (one subdirectory per source); must not exist.
        #[arg(long)]
        out: PathBuf,
        /// Comma-separated recipe names (default: all). See `recipes`.
        #[arg(long, value_delimiter = ',')]
        recipes: Vec<String>,
        /// Seconds of real-time playback per proxy.
        #[arg(long, default_value_t = 20.0)]
        play_secs: f64,
        /// Accurate seeks per proxy.
        #[arg(long, default_value_t = 30)]
        seeks: usize,
        /// Play video only (by default audio plays along, as in an editor).
        #[arg(long)]
        no_audio: bool,
        #[arg(required = true)]
        sources: Vec<PathBuf>,
    },
    /// List the candidate recipes.
    Recipes,
    /// Markdown summary from `run` output.
    Report {
        #[arg(required = true)]
        jsonl: Vec<PathBuf>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct Row {
    v: u32,
    source: String,
    recipe: String,
    machine: Machine,
    src: Option<bench::Source>,
    src_scan: Option<bench::Scan>,
    /// The source decoded in software as fast as possible (travel-proxy input side).
    src_decode: Option<bench::Decode>,
    encode: Option<bench::Encode>,
    proxy: Option<String>,
    proxy_scan: Option<bench::Scan>,
    decode: Option<bench::Decode>,
    playback: Option<bench::Playback>,
    seeks: Option<bench::Seeks>,
    /// Proxy contract: same number of frames as the source.
    frame_count_equal: Option<bool>,
    errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Machine {
    cpu: String,
    threads: usize,
    kernel: String,
    gstreamer: String,
}

fn machine() -> Machine {
    let cpu = std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|c| {
            c.lines()
                .find(|l| l.starts_with("model name"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, v)| v.trim().to_owned())
        })
        .unwrap_or_default();
    Machine {
        cpu,
        threads: std::thread::available_parallelism().map_or(0, std::num::NonZero::get),
        kernel: std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        gstreamer: gstreamer::version_string().to_string(),
    }
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Recipes => {
            for r in ALL {
                println!("{}", r.name);
            }
        }
        Cmd::Run {
            out,
            recipes,
            play_secs,
            seeks,
            no_audio,
            sources,
        } => {
            gstreamer::init()?;
            let chosen: Vec<Recipe> = if recipes.is_empty() {
                ALL.to_vec()
            } else {
                recipes
                    .iter()
                    .map(|n| Recipe::find(n).with_context(|| format!("unknown recipe {n}")))
                    .collect::<Result<_>>()?
            };
            std::fs::create_dir(&out).with_context(|| format!("creating {}", out.display()))?;
            let m = machine();
            let mut stdout = std::io::stdout().lock();
            for (i, src) in sources.iter().enumerate() {
                let dir = out.join(format!("{i:02}"));
                std::fs::create_dir(&dir)?;
                for row in run_source(src, &dir, &chosen, &m, play_secs, seeks, !no_audio) {
                    serde_json::to_writer(&mut stdout, &row)?;
                    stdout.write_all(b"\n")?;
                    stdout.flush()?;
                }
            }
        }
        Cmd::Report { jsonl } => {
            let mut rows: Vec<Row> = Vec::new();
            for p in &jsonl {
                for (i, l) in BufReader::new(File::open(p)?).lines().enumerate() {
                    let l = l?;
                    if !l.trim().is_empty() {
                        rows.push(
                            serde_json::from_str(&l)
                                .with_context(|| format!("{}:{}", p.display(), i + 1))?,
                        );
                    }
                }
            }
            if rows.is_empty() {
                bail!("no rows");
            }
            print!("{}", report(&rows));
        }
    }
    Ok(())
}

fn run_source(
    src: &Path,
    dir: &Path,
    recipes: &[Recipe],
    m: &Machine,
    play_secs: f64,
    n_seeks: usize,
    audio: bool,
) -> Vec<Row> {
    let row = |recipe: &str| Row {
        v: 1,
        source: src.to_string_lossy().into_owned(),
        recipe: recipe.to_owned(),
        machine: m.clone(),
        src: None,
        src_scan: None,
        src_decode: None,
        encode: None,
        proxy: None,
        proxy_scan: None,
        decode: None,
        playback: None,
        seeks: None,
        frame_count_equal: None,
        errors: vec![],
    };
    eprintln!("source {}", src.display());
    let info = match bench::discover(src) {
        Ok(i) => i,
        Err(e) => {
            let mut r = row("-");
            r.errors.push(format!("discover: {e:#}"));
            return vec![r];
        }
    };
    let long = Duration::from_secs_f64((info.duration_s * 30.0).max(120.0));
    let src_scan = bench::scan(src, long);
    let src_decode = bench::decode(src, info.fps, long);
    let mut rows = Vec::new();
    for recipe in recipes {
        eprintln!("  {}", recipe.name);
        let mut r = row(recipe.name);
        r.src = Some(info.clone());
        match &src_scan {
            Ok(s) => r.src_scan = Some(s.clone()),
            Err(e) => r.errors.push(format!("source scan: {e:#}")),
        }
        match &src_decode {
            Ok(d) => r.src_decode = Some(d.clone()),
            Err(e) => r.errors.push(format!("source decode: {e:#}")),
        }
        let proxy = dir.join(format!("{}.{}", recipe.name, recipe.container().1));
        match bench::encode(src, &info, recipe, &proxy) {
            Ok(e) => r.encode = Some(e),
            Err(e) => {
                r.errors.push(format!("encode: {e:#}"));
                rows.push(r);
                continue;
            }
        }
        r.proxy = Some(proxy.to_string_lossy().into_owned());
        match bench::scan(&proxy, long) {
            Ok(s) => {
                if let Ok(ss) = &src_scan {
                    r.frame_count_equal = Some(ss.frames == s.frames);
                }
                match bench::playback(&proxy, &s, play_secs, audio && info.has_audio) {
                    Ok(p) => r.playback = Some(p),
                    Err(e) => r.errors.push(format!("playback: {e:#}")),
                }
                match bench::seeks(&proxy, &s, n_seeks) {
                    Ok(x) => r.seeks = Some(x),
                    Err(e) => r.errors.push(format!("seeks: {e:#}")),
                }
                r.proxy_scan = Some(s);
            }
            Err(e) => r.errors.push(format!("proxy scan: {e:#}")),
        }
        match bench::decode(&proxy, info.fps, long) {
            Ok(d) => r.decode = Some(d),
            Err(e) => r.errors.push(format!("decode: {e:#}")),
        }
        rows.push(r);
    }
    rows
}

fn report(rows: &[Row]) -> String {
    let mut md = String::from("# Proxy benchmark (Phase 0.10)\n\n");
    let m = &rows[0].machine;
    let _ = writeln!(
        md,
        "Machine: {} ({} threads), kernel {}, {}.\n",
        m.cpu, m.threads, m.kernel, m.gstreamer
    );
    let _ = writeln!(
        md,
        "×RT = times real time (above 1 is faster than playback). Playback counts frames that \
         reached a clock-synchronised sink (decode side only, no screen). Seeks are accurate \
         seeks in a paused pipeline (scrubbing). Contract: proxy has the source's frame count.\n"
    );
    let mut sources: Vec<&str> = rows.iter().map(|r| r.source.as_str()).collect();
    sources.dedup();
    for s in sources {
        let rs: Vec<&Row> = rows.iter().filter(|r| r.source == s).collect();
        let _ = writeln!(md, "## `{s}`\n");
        if let Some(src) = rs.iter().find_map(|r| r.src.as_ref()) {
            let vfr = rs.iter().find_map(|r| r.src_scan.as_ref()).map(|x| x.vfr);
            let dec = rs.iter().find_map(|r| r.src_decode.as_ref());
            let _ = writeln!(
                md,
                "{}×{} @ {:.3} fps, {:.1} s, {}{}; software decode of the source: {}\n",
                src.width,
                src.height,
                src.fps,
                src.duration_s,
                src.codec,
                if vfr == Some(true) { ", **VFR**" } else { "" },
                dec.map_or("—".into(), |d| format!(
                    "{:.0} fps ({:.2}×RT)",
                    d.fps, d.x_realtime
                )),
            );
        }
        md.push_str(
            "| recipe | size | Mbit/s | encode ×RT | CPU s | decode ×RT | playback dropped | \
             seek median / p95 ms | inaccurate seeks | contract | errors |\n\
             |---|---|---|---|---|---|---|---|---|---|---|\n",
        );
        for r in rs {
            let e = r.encode.as_ref();
            let _ = writeln!(
                md,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                r.recipe,
                e.map_or("—".into(), |e| format!("{}×{}", e.width, e.height)),
                e.map_or("—".into(), |e| format!("{:.1}", e.mbit_s)),
                e.map_or("—".into(), |e| format!("{:.2}", e.x_realtime)),
                e.map_or("—".into(), |e| format!("{:.1}", e.cpu_s)),
                r.decode
                    .as_ref()
                    .map_or("—".into(), |d| format!("{:.1}", d.x_realtime)),
                r.playback
                    .as_ref()
                    .map_or("—".into(), |p| format!("{} / {}", p.dropped, p.expected)),
                r.seeks.as_ref().map_or("—".into(), |x| format!(
                    "{:.0} / {:.0}",
                    x.median_ms, x.p95_ms
                )),
                r.seeks
                    .as_ref()
                    .map_or("—".into(), |x| format!("{}/{}", x.inaccurate, x.n)),
                match r.frame_count_equal {
                    Some(true) => "✅",
                    Some(false) => "❌",
                    None => "—",
                },
                r.errors.join("; ").replace('|', "\\|").replace('\n', " "),
            );
        }
        md.push('\n');
    }
    md
}
