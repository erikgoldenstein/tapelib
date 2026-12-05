//! Frame-number strip: the top 1/18 of every original frame carries 16 cells, white = 1.
//! Bits 0–11 are the frame number, 12–14 the clip number, 15 even parity over 0–14. Survives
//! scaling, compression and moderate grading; decoded without OCR.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde::Serialize;

pub const FRAME_BITS: u32 = 12;
pub const MAX_FRAME: u32 = (1 << FRAME_BITS) - 1;

/// ffmpeg `geq` filter that draws the strip for clip `clip` (frame number from `N`).
#[must_use]
pub fn geq_filter(clip: u32) -> String {
    let v = format!("({clip}*4096+N)");
    let bit = |i: u32| format!("mod(floor({v}/{}),2)", 1u32 << i);
    let parity = format!("mod({},2)", (0..15).map(bit).collect::<Vec<_>>().join("+"));
    let idx = "floor(X*16/W)";
    let lum = format!(
        "if(lt(Y,H/18),if(if(lt({idx},15),mod(floor({v}/pow(2,{idx})),2),{parity}),235,16),lum(X,Y))"
    );
    format!(
        "format=yuv420p,geq=lum='{lum}':cb='if(lt(Y,H/18),128,cb(X,Y))':cr='if(lt(Y,H/18),128,cr(X,Y))'"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Stamp {
    pub clip: u32,
    pub frame: u32,
}

/// Decoding size: every frame is scaled to this before reading the strip.
const DW: usize = 640;
#[allow(clippy::cast_precision_loss)] // small constants
const DW_F: f64 = DW as f64;
const DH: usize = 360;
#[allow(clippy::cast_precision_loss)]
const DH_F: f64 = DH as f64;

/// Where to look for a strip: (x0, width, y) as fractions of the frame. The picture full frame,
/// scaled to 50 % and to 25 % around the centre (a half-size proxy at 100 % or 50 % scale).
const LAYOUTS: &[(f64, f64, f64)] = &[
    (0.0, 1.0, 1.0 / 36.0),
    (0.25, 0.5, 0.25 + 1.0 / 72.0),
    (0.375, 0.25, 0.375 + 1.0 / 144.0),
];

fn decode_at(img: &[u8], (x0, w, y): (f64, f64, f64)) -> Option<Stamp> {
    let mut v = 0u32;
    let mut ones = 0u32;
    for b in 0..16u32 {
        let cx = (x0 + (f64::from(b) + 0.5) * w / 16.0) * DW_F;
        let cy = y * DH_F;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let (cx, cy) = (cx as usize, cy as usize);
        let mut sum = 0u32;
        let mut n = 0u32;
        for dy in cy.saturating_sub(1)..=(cy + 1).min(DH - 1) {
            for dx in cx.saturating_sub(1)..=(cx + 1).min(DW - 1) {
                sum += u32::from(img[dy * DW + dx]);
                n += 1;
            }
        }
        let mean = sum / n;
        // Reject cells that are neither clearly black nor clearly white (not a strip).
        if (70..=180).contains(&mean) {
            return None;
        }
        if mean > 128 {
            v |= 1 << b;
            if b < 15 {
                ones += 1;
            }
        }
    }
    let parity = (v >> 15) & 1;
    // Clip numbers start at 1: an all-black strip (gap, fade) is not a stamp.
    let clip = (v >> FRAME_BITS) & 7;
    (ones % 2 == parity && clip != 0).then_some(Stamp {
        clip,
        frame: v & MAX_FRAME,
    })
}

/// The stamp of every frame of `video`, in presentation order (`None`: no strip found).
pub fn decode_video(video: &Path) -> Result<Vec<Option<Stamp>>> {
    let mut child = Command::new("ffmpeg")
        .args(["-loglevel", "error", "-i"])
        .arg(video)
        .args(["-map", "0:v:0", "-fps_mode", "passthrough"])
        .args([
            "-vf",
            &format!("scale={DW}:{DH},format=gray"),
            "-f",
            "rawvideo",
            "-",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .context("running ffmpeg")?;
    let mut out = child.stdout.take().context("ffmpeg stdout")?;
    let mut frames = Vec::new();
    let mut buf = vec![0u8; DW * DH];
    loop {
        match out.read_exact(&mut buf) {
            Ok(()) => frames.push(LAYOUTS.iter().find_map(|l| decode_at(&buf, *l))),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
    }
    if !child.wait()?.success() {
        bail!("ffmpeg failed decoding {}", video.display());
    }
    Ok(frames)
}
