//! Frame-numbered originals, their proxies and the manifest a checkout would carry
//! (PLAN.md §The edit → render loop). ffmpeg is the fixture generator here.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::strip::geq_filter;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Asset {
    /// Asset ID as embedded in the proxy (file-name suffix and container comment).
    pub id: String,
    /// Strip clip number.
    pub clip: u32,
    pub original: PathBuf,
    pub proxy: PathBuf,
    pub fps: f64,
    /// Start timecode, if the original carries one.
    pub timecode: Option<String>,
    pub vfr: bool,
    pub frames: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub v: u32,
    pub assets: Vec<Asset>,
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
}

fn ffmpeg(args: &[&str]) -> Result<()> {
    let out = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-y"])
        .args(args)
        .output()?;
    if !out.status.success() {
        bail!("ffmpeg {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

struct Spec {
    stem: &'static str,
    clip: u32,
    ext: &'static str,
    timecode: Option<&'static str>,
    vfr: bool,
}

const SPECS: &[Spec] = &[
    Spec {
        stem: "A001",
        clip: 1,
        ext: "mov",
        timecode: Some("01:00:00:00"),
        vfr: false,
    },
    Spec {
        stem: "B002",
        clip: 2,
        ext: "mov",
        timecode: Some("02:00:00:00"),
        vfr: false,
    },
    Spec {
        stem: "PXL_C003",
        clip: 3,
        ext: "mp4",
        timecode: None,
        vfr: true,
    },
];

/// Writes `originals/`, `proxies/` and `manifest.json` into `out` (which must not exist).
pub fn generate(out: &Path, seconds: u32) -> Result<Manifest> {
    std::fs::create_dir(out).with_context(|| format!("creating {}", out.display()))?;
    let (orig_dir, proxy_dir) = (out.join("originals"), out.join("proxies"));
    std::fs::create_dir(&orig_dir)?;
    std::fs::create_dir(&proxy_dir)?;
    let secs = seconds.to_string();
    let mut assets = Vec::new();
    for s in SPECS {
        let original = orig_dir.join(format!("{}.{}", s.stem, s.ext));
        let o = original.to_str().context("non-UTF-8 path")?;
        let strip = geq_filter(s.clip);
        let (rate, vf) = if s.vfr {
            // 30 fps for the first half, then 15 fps: a phone that lowers its rate in low light.
            let half = seconds * 15;
            (
                "30",
                format!(
                    "{strip},setpts=if(lt(N\\,{half})\\,N/30\\,{h2}+(N-{half})/15)/TB",
                    h2 = f64::from(seconds) / 2.0
                ),
            )
        } else {
            ("25", strip)
        };
        let src = format!("testsrc2=size=1920x1080:rate={rate}");
        let mut args: Vec<&str> = vec!["-f", "lavfi", "-i", &src];
        args.extend(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"]);
        args.extend([
            "-t", &secs, "-vf", &vf, "-c:v", "libx264", "-crf", "14", "-g", "25",
        ]);
        args.extend(["-c:a", "pcm_s16le", "-ac", "2"]);
        if s.vfr {
            args.extend(["-fps_mode", "passthrough", "-c:a", "aac"]);
        }
        if let Some(tc) = s.timecode {
            args.extend(["-timecode", tc]);
        }
        args.push(o);
        ffmpeg(&args)?;

        let hash = blake3::hash(&std::fs::read(&original)?);
        let id = format!("b3-{}", &hash.to_hex()[..16]);
        let proxy = proxy_dir.join(format!("{}__vl-{id}.mov", s.stem));
        let p = proxy.to_str().context("non-UTF-8 path")?;
        let comment = format!("tapelib-asset={id}");
        let mut pargs: Vec<&str> = vec!["-i", o, "-map", "0:v", "-map", "0:a"];
        pargs.extend([
            "-vf",
            "scale=960:540",
            "-c:v",
            "prores_ks",
            "-profile:v",
            "0",
        ]);
        pargs.extend(["-c:a", "pcm_s16le", "-fps_mode", "passthrough"]);
        pargs.extend(["-metadata", &comment, "-movflags", "+use_metadata_tags"]);
        if let Some(tc) = s.timecode {
            pargs.extend(["-timecode", tc]);
        }
        pargs.push(p);
        ffmpeg(&pargs)?;

        let frames = u32::try_from(crate::strip::decode_video(&original)?.len())?;
        assets.push(Asset {
            id,
            clip: s.clip,
            original,
            proxy,
            fps: if s.vfr { 30.0 } else { 25.0 },
            timecode: s.timecode.map(str::to_owned),
            vfr: s.vfr,
            frames,
        });
    }
    let m = Manifest { v: 1, assets };
    std::fs::write(out.join("manifest.json"), serde_json::to_vec_pretty(&m)?)?;
    Ok(m)
}
