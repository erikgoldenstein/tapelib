//! `tapelib-roundtrip` — Phase 0.11 evidence tool (PLAN.md §Phase 0, §The edit → render loop):
//! frame-numbered originals and proxies, inspection of the OTIO an editor exports, conform
//! (proxy → original by embedded asset ID), and a frame-by-frame check of a render.

use tapelib_roundtrip::{fixtures, otio, strip};

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "tapelib-roundtrip",
    about = "Editor round-trip probe (Phase 0.11)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Generate frame-numbered originals, ½-res proxies and manifest.json into a new directory.
    Fixtures {
        out: PathBuf,
        #[arg(long, default_value_t = 8)]
        seconds: u32,
    },
    /// Print the strip stamp (clip, frame) of every frame of a video as JSON lines.
    Frames { video: PathBuf },
    /// List what each item of an OTIO file carries (JSON).
    Inspect { otio: PathBuf },
    /// Rewrite every proxy reference to its original; refuses unresolved or ambiguous ones.
    Conform {
        otio: PathBuf,
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Render the OTIO with an independent ffmpeg graph (the reference renderer, J5).
    Reference {
        otio: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Compare a render frame by frame with what the OTIO says it must show.
    Verify {
        otio: PathBuf,
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        render: PathBuf,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Fixtures { out, seconds } => {
            let m = fixtures::generate(&out, seconds)?;
            println!("{}", serde_json::to_string_pretty(&m)?);
        }
        Cmd::Frames { video } => {
            for s in strip::decode_video(&video)? {
                println!("{}", serde_json::to_string(&s)?);
            }
        }
        Cmd::Inspect { otio } => {
            let items = otio::items(&otio::load(&otio)?)?;
            println!("{}", serde_json::to_string_pretty(&items)?);
        }
        Cmd::Conform {
            otio,
            manifest,
            out,
        } => {
            let m = fixtures::Manifest::load(&manifest)?;
            let mut t = otio::load(&otio)?;
            let n = otio::conform(&mut t, &m)?;
            std::fs::write(&out, serde_json::to_vec_pretty(&t)?)?;
            eprintln!("{n} references conformed → {}", out.display());
        }
        Cmd::Reference { otio, out } => {
            otio::reference_render(&otio::items(&otio::load(&otio)?)?, &out)?;
        }
        Cmd::Verify {
            otio,
            manifest,
            render,
        } => {
            let m = fixtures::Manifest::load(&manifest)?;
            let items = otio::items(&otio::load(&otio)?)?;
            let exp = otio::expected(&items, &m, &|a| otio::frame_times(&a.original))?;
            let got = strip::decode_video(&render)?;
            let v = otio::verify(&exp.frames, &got);
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &serde_json::json!({"notes": exp.notes, "result": v})
                )?
            );
            if v.matching != v.expected || v.rendered != v.expected {
                bail!("render does not match the edit frame for frame");
            }
        }
    }
    Ok(())
}
