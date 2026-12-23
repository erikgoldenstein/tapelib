//! Rendered multi-scenario edge-case benchmark & calibration suite for `clip-quality` v3.
//!
//! Synthesizes real H.264 `.mp4` videos (640×360 @ 24 fps, YUV420p) covering:
//! 1. **Dedicated Lake Clip (15 s)**: exact reproduction of filming a lake in one clip with
//!    calm rippling water, gusty water waves, stable slow zoom out, and one genuine handheld shake.
//! 2. **16-Chapter All-Categories Edge-Case Reel (48 s)**: tripod + rippling lake water,
//!    full-frame flowing water, stable slow zoom out (with ease-in/out), smooth pan (with ease-in/out),
//!    genuine handheld micro-shake, FPV hard impact/crash, moving foreground subject on tripod,
//!    smooth pan with static Betaflight OSD, heavy defocus blur, shallow-DoF sharp subject on bokeh,
//!    severe overexposure, severe underexposure, flat Log profile, analog RF snow + tearing + static
//!    band, heavy digital 8×8 macroblock compression + banding, and a clean hard scene cut.
//!
//! Set `TAPELIB_BENCHMARK_OUT_DIR=/path/to/dir` to keep the rendered `.mp4` videos on disk.
#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::many_single_char_names,
    clippy::too_many_lines
)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tapelib_core::analysis::{ClipAnalysis, SegmentObservation};
use tapelib_media_gstreamer::analyze::analyze_clip;

const W: usize = 640;
const H: usize = 360;
const FPS: usize = 24;

// Precomputed wide world canvas (`WORLD_W × WORLD_H`) so pan/zoom/roll/shake render at >500 fps
// even in unoptimized debug test builds!
const WORLD_W: usize = 1280;
const WORLD_H: usize = 720;

// ── Deterministic Procedural Scene & Camera Renderer ────────────────────────────────────────

#[inline]
fn hash2(ix: i32, iy: i32) -> f32 {
    let mut n = (ix.wrapping_mul(374_761_393)).wrapping_add(iy.wrapping_mul(668_265_263)) as u32;
    n = (n ^ (n >> 13)).wrapping_mul(1_274_126_177);
    n ^= n >> 16;
    (n & 0xFFFF) as f32 / 65535.0
}

#[inline]
fn value_noise(x: f32, y: f32) -> f32 {
    let ix = x.floor() as i32;
    let iy = y.floor() as i32;
    let fx = x - ix as f32;
    let fy = y - iy as f32;
    let ux = fx * fx * (3.0 - 2.0 * fx);
    let uy = fy * fy * (3.0 - 2.0 * fy);
    let a = hash2(ix, iy);
    let b = hash2(ix + 1, iy);
    let c = hash2(ix, iy + 1);
    let d = hash2(ix + 1, iy + 1);
    let ab = a + (b - a) * ux;
    let cd = c + (d - c) * ux;
    ab + (cd - ab) * uy
}

#[inline]
fn fbm(x: f32, y: f32) -> f32 {
    0.52 * value_noise(x, y)
        + 0.30 * value_noise(x * 2.13 + 7.1, y * 2.07 + 3.4)
        + 0.18 * value_noise(x * 4.31 + 19.3, y * 4.19 + 11.7)
}

#[inline]
fn smoothstep(t: f32) -> f32 {
    let u = t.clamp(0.0, 1.0);
    u * u * (3.0 - 2.0 * u)
}

struct WorldCanvas {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl WorldCanvas {
    fn landscape() -> Self {
        let mut y = vec![0u8; WORLD_W * WORLD_H];
        let mut u = vec![128u8; WORLD_W * WORLD_H];
        let mut v = vec![128u8; WORLD_W * WORLD_H];
        for py in 0..WORLD_H {
            let wy = py as f32 - (WORLD_H - H) as f32 * 0.5;
            let ny = wy / H as f32;
            let row = py * WORLD_W;
            for px in 0..WORLD_W {
                let wx = px as f32 - (WORLD_W - W) as f32 * 0.5;
                let nx = wx / W as f32;

                let ridge_far = 0.25 + 0.07 * (nx * 4.2).sin() + 0.035 * (nx * 11.3 + 1.1).cos();
                let ridge_near = 0.36 + 0.04 * (nx * 6.8 + 0.7).sin() + 0.02 * (nx * 19.0).sin();
                let treeline =
                    0.48 + 0.015 * (nx * 29.0).sin() + 0.012 * value_noise(wx * 0.1, 1.5);

                let (ly, lu, lv) = if ny < ridge_far {
                    let clouds = fbm(wx * 0.012, wy * 0.024);
                    (
                        (148.0 + 58.0 * clouds - 25.0 * ny).clamp(25.0, 232.0),
                        146.0 - 14.0 * clouds,
                        114.0,
                    )
                } else if ny < ridge_near {
                    let rock = fbm(wx * 0.05, wy * 0.06);
                    let fine = value_noise(wx * 0.28, wy * 0.28);
                    let strata = ((wy * 0.20 + rock * 6.0).sin() * 0.5 + 0.5) * 28.0;
                    (
                        (82.0 + 75.0 * rock + 34.0 * fine + strata).clamp(24.0, 228.0),
                        132.0,
                        124.0,
                    )
                } else if ny < treeline {
                    let trunks =
                        ((wx * 0.42 + value_noise(wx * 0.08, wy * 0.08) * 4.0).sin() * 0.5 + 0.5)
                            * 38.0;
                    let foliage = fbm(wx * 0.13, wy * 0.15);
                    let detail = value_noise(wx * 0.46, wy * 0.46);
                    (
                        (46.0 + 68.0 * foliage + trunks + 38.0 * detail).clamp(20.0, 224.0),
                        112.0,
                        116.0,
                    )
                } else {
                    let pebbles = fbm(wx * 0.11, wy * 0.13);
                    let grit = value_noise(wx * 0.48, wy * 0.48);
                    let bands = ((wx * 0.13 + wy * 0.08).sin() * 0.5 + 0.5) * 26.0;
                    (
                        (58.0 + 82.0 * pebbles + 42.0 * grit + bands).clamp(24.0, 226.0),
                        118.0,
                        134.0,
                    )
                };
                y[row + px] = ly as u8;
                u[row + px] = lu as u8;
                v[row + px] = lv as u8;
            }
        }
        Self { y, u, v }
    }

    fn interior() -> Self {
        let mut y = vec![0u8; WORLD_W * WORLD_H];
        let mut u = vec![112u8; WORLD_W * WORLD_H];
        let mut v = vec![146u8; WORLD_W * WORLD_H];
        for py in 0..WORLD_H {
            let wy = py as f32 - (WORLD_H - H) as f32 * 0.5;
            let row = py * WORLD_W;
            for px in 0..WORLD_W {
                let wx = px as f32 - (WORLD_W - W) as f32 * 0.5;
                let gx = ((wx as i32).div_euclid(37)) & 1;
                let gy = ((wy as i32).div_euclid(37)) & 1;
                let wall = if wy < H as f32 * 0.62 {
                    let wood = fbm(wx * 0.09, wy * 0.03);
                    let plank = if (wx as i32).rem_euclid(29) < 2 {
                        -28.0
                    } else {
                        0.0
                    };
                    58.0 + 42.0 * wood + plank
                } else {
                    let tile = if (gx ^ gy) == 0 { 116.0 } else { 58.0 };
                    tile + 20.0 * value_noise(wx * 0.3, wy * 0.3)
                };
                let in_window = wx > W as f32 * 0.58
                    && wx < W as f32 * 0.86
                    && wy > H as f32 * 0.14
                    && wy < H as f32 * 0.50;
                let ly = if in_window { 206.0 } else { wall }.clamp(20.0, 226.0);
                y[row + px] = ly as u8;
                u[row + px] = if in_window { 134 } else { 112 };
                v[row + px] = if in_window { 124 } else { 146 };
            }
        }
        Self { y, u, v }
    }

    /// Fast bilinear luma lookup in viewport coordinates `(wx, wy)`.
    #[inline]
    fn sample_y(&self, wx: f32, wy: f32) -> f32 {
        let cx = (wx + (WORLD_W - W) as f32 * 0.5).clamp(0.0, (WORLD_W - 2) as f32);
        let cy = (wy + (WORLD_H - H) as f32 * 0.5).clamp(0.0, (WORLD_H - 2) as f32);
        let ix = cx as usize;
        let iy = cy as usize;
        let fx = cx - ix as f32;
        let fy = cy - iy as f32;
        let r0 = iy * WORLD_W + ix;
        let r1 = r0 + WORLD_W;
        let a = f32::from(self.y[r0]);
        let b = f32::from(self.y[r0 + 1]);
        let c = f32::from(self.y[r1]);
        let d = f32::from(self.y[r1 + 1]);
        let ab = a + (b - a) * fx;
        let cd = c + (d - c) * fx;
        ab + (cd - ab) * fy
    }

    #[inline]
    fn sample_uv(&self, wx: f32, wy: f32) -> (u8, u8) {
        let ix = (wx + (WORLD_W - W) as f32 * 0.5).clamp(0.0, (WORLD_W - 1) as f32) as usize;
        let iy = (wy + (WORLD_H - H) as f32 * 0.5).clamp(0.0, (WORLD_H - 1) as f32) as usize;
        let idx = iy * WORLD_W + ix;
        (self.u[idx], self.v[idx])
    }
}

/// Fast animated lake water pixel: multi-directional traveling wind waves, capillary ripples,
/// and bright moving specular sparkles.
#[inline]
fn sample_water_y(wx: f32, wy: f32, t: f32, wave_speed: f32, glint_strength: f32) -> f32 {
    let ny = (wy / H as f32).clamp(0.0, 1.0);
    let depth = (ny - 0.35).max(0.14);
    let persp = (1.0 / depth).min(4.0);

    let w1 = (wx * 0.068 - t * 4.5 * wave_speed + wy * 0.16 * persp).sin();
    let w2 = (wx * 0.145 - t * 7.2 * wave_speed - wy * 0.26 * persp + 1.3).sin();
    let w3 = (wx * 0.25 + t * 3.4 * wave_speed + wy * 0.38 * persp).cos();
    let chop = value_noise(
        wx * 0.09 - t * 2.4 * wave_speed,
        wy * 0.17 + t * 0.9 * wave_speed,
    );

    let slope = 0.45 * w1 + 0.35 * w2 + 0.20 * w3;
    let base_y = 78.0 + 48.0 * chop + 36.0 * slope;
    let glint_raw = (w1 * w2 + 0.5 * w3).max(0.0);
    let glint = if glint_raw > 0.70 {
        ((glint_raw - 0.70) / 0.30).powi(2) * 120.0 * glint_strength
    } else {
        0.0
    };
    (base_y + glint).clamp(24.0, 244.0)
}

struct FrameBuf {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl FrameBuf {
    fn new() -> Self {
        Self {
            y: vec![128; W * H],
            u: vec![128; (W / 2) * (H / 2)],
            v: vec![128; (W / 2) * (H / 2)],
        }
    }

    fn write_yuv420p(&self, out: &mut impl Write) -> std::io::Result<()> {
        out.write_all(&self.y)?;
        out.write_all(&self.u)?;
        out.write_all(&self.v)
    }
}

#[inline]
fn screen_to_world(
    px: usize,
    py: usize,
    tx: f32,
    ty: f32,
    scale: f32,
    angle_rad: f32,
) -> (f32, f32) {
    let cx = px as f32 - W as f32 * 0.5;
    let cy = py as f32 - H as f32 * 0.5;
    let inv_s = 1.0 / scale.max(0.1);
    let (sa, ca) = angle_rad.sin_cos();
    let rx = (cx * ca - cy * sa) * inv_s;
    let ry = (cx * sa + cy * ca) * inv_s;
    (rx + W as f32 * 0.5 + tx, ry + H as f32 * 0.5 + ty)
}

fn render_canvas(
    buf: &mut FrameBuf,
    canvas: &WorldCanvas,
    tx: f32,
    ty: f32,
    scale: f32,
    roll: f32,
) {
    let uv_w = W / 2;
    let inv_s = 1.0 / scale.max(0.1);
    let (sa, ca) = roll.sin_cos();
    let half_w = W as f32 * 0.5;
    let half_h = H as f32 * 0.5;

    for py in 0..H {
        let cy = py as f32 - half_h;
        let row = py * W;
        let uv_row = (py / 2) * uv_w;
        for px in 0..W {
            let cx = px as f32 - half_w;
            let wx = (cx * ca - cy * sa) * inv_s + half_w + tx;
            let wy = (cx * sa + cy * ca) * inv_s + half_h + ty;
            buf.y[row + px] = canvas.sample_y(wx, wy) as u8;
            if (px & 1) == 0 && (py & 1) == 0 {
                let (u, v) = canvas.sample_uv(wx, wy);
                buf.u[uv_row + px / 2] = u;
                buf.v[uv_row + px / 2] = v;
            }
        }
    }
}

fn render_lake_frame(
    buf: &mut FrameBuf,
    landscape: &WorldCanvas,
    t: f32,
    tx: f32,
    ty: f32,
    scale: f32,
    roll: f32,
    wave_speed: f32,
    glint_strength: f32,
) {
    let shore_y = H as f32 * 0.48;
    let uv_w = W / 2;
    let inv_s = 1.0 / scale.max(0.1);
    let (sa, ca) = roll.sin_cos();
    let half_w = W as f32 * 0.5;
    let half_h = H as f32 * 0.5;

    for py in 0..H {
        let cy = py as f32 - half_h;
        let row = py * W;
        let uv_row = (py / 2) * uv_w;
        for px in 0..W {
            let cx = px as f32 - half_w;
            let wx = (cx * ca - cy * sa) * inv_s + half_w + tx;
            let wy = (cx * sa + cy * ca) * inv_s + half_h + ty;
            if wy < shore_y {
                buf.y[row + px] = landscape.sample_y(wx, wy) as u8;
                if (px & 1) == 0 && (py & 1) == 0 {
                    let (u, v) = landscape.sample_uv(wx, wy);
                    buf.u[uv_row + px / 2] = u;
                    buf.v[uv_row + px / 2] = v;
                }
            } else {
                buf.y[row + px] = sample_water_y(wx, wy, t, wave_speed, glint_strength) as u8;
                if (px & 1) == 0 && (py & 1) == 0 {
                    buf.u[uv_row + px / 2] = 142;
                    buf.v[uv_row + px / 2] = 114;
                }
            }
        }
    }
}

fn blur_luma(buf: &mut [u8], w: usize, h: usize, radius: usize) {
    if radius == 0 {
        return;
    }
    let mut tmp = vec![0u8; w * h];
    let diam = (2 * radius + 1) as u32;
    for _ in 0..3 {
        for y in 0..h {
            let row = y * w;
            let mut acc = 0u32;
            for dx in 0..=radius {
                acc += u32::from(buf[row + dx.min(w - 1)]);
            }
            acc += u32::from(buf[row]) * radius as u32;
            for x in 0..w {
                tmp[row + x] = (acc / diam) as u8;
                let add_x = (x + radius + 1).min(w - 1);
                let sub_x = x.saturating_sub(radius);
                acc = acc + u32::from(buf[row + add_x]) - u32::from(buf[row + sub_x]);
            }
        }
        for x in 0..w {
            let mut acc = 0u32;
            for dy in 0..=radius {
                acc += u32::from(tmp[dy.min(h - 1) * w + x]);
            }
            acc += u32::from(tmp[x]) * radius as u32;
            for y in 0..h {
                buf[y * w + x] = (acc / diam) as u8;
                let add_y = (y + radius + 1).min(h - 1);
                let sub_y = y.saturating_sub(radius);
                acc = acc + u32::from(tmp[add_y * w + x]) - u32::from(tmp[sub_y * w + x]);
            }
        }
    }
}

fn draw_betaflight_osd(buf: &mut FrameBuf) {
    let mut draw_rect = |x0: usize, y0: usize, rw: usize, rh: usize, val: u8| {
        for y in y0..(y0 + rh).min(H) {
            for x in x0..(x0 + rw).min(W) {
                buf.y[y * W + x] = val;
            }
        }
    };
    for &(bx, by, n) in &[(24, 18, 7), (480, 18, 6), (24, 320, 8), (490, 320, 6)] {
        for g in 0..n {
            let gx = bx + g * 14;
            draw_rect(gx, by, 10, 13, 12);
            draw_rect(gx + 1, by + 1, 8, 11, 248);
            draw_rect(gx + 3, by + 4, 4, 5, 16);
        }
    }
    draw_rect(W / 2 - 16, H / 2 - 2, 32, 4, 10);
    draw_rect(W / 2 - 14, H / 2 - 1, 28, 2, 250);
    draw_rect(W / 2 - 2, H / 2 - 10, 4, 20, 10);
    draw_rect(W / 2 - 1, H / 2 - 8, 2, 16, 250);
}

fn apply_analog_artifacts(buf: &mut FrameBuf, frame_idx: usize) {
    let mut s = (frame_idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA5A5_1234_5678_9ABC;
    let mut next_u32 = || -> u32 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        (s >> 16) as u32
    };
    let band_y = (frame_idx * 13) % H;
    let band_h = 32usize;
    let mut orig_row = vec![0u8; W];

    for y in 0..H {
        let in_band = y >= band_y && y < (band_y + band_h).min(H);
        let tear_shift: isize = if (next_u32() % 9) == 0 {
            ((next_u32() % 20) as isize) - 10
        } else {
            0
        };
        let row = y * W;
        orig_row.copy_from_slice(&buf.y[row..row + W]);
        for x in 0..W {
            let sx = (x as isize + tear_shift).clamp(0, (W - 1) as isize) as usize;
            let base = f32::from(orig_row[sx]);
            let u4 =
                ((next_u32() & 255) + (next_u32() & 255) + (next_u32() & 255) + (next_u32() & 255))
                    as f32
                    / 1020.0
                    - 0.5;
            let sigma = if in_band { 110.0 } else { 42.0 };
            let mut val = base + u4 * 2.0 * sigma;
            let r = next_u32() % 180;
            if r == 0 {
                val = 250.0;
            } else if r == 1 {
                val = 8.0;
            }
            buf.y[row + x] = val.clamp(0.0, 255.0) as u8;
        }
    }
}

fn apply_digital_macroblocks(buf: &mut FrameBuf) {
    for by in (0..H).step_by(8) {
        let y1 = (by + 8).min(H);
        for bx in (0..W).step_by(8) {
            let x1 = (bx + 8).min(W);
            let mut sum = 0u32;
            let mut cnt = 0u32;
            for y in by..y1 {
                let row = y * W;
                for x in bx..x1 {
                    sum += u32::from(buf.y[row + x]);
                    cnt += 1;
                }
            }
            let avg = (sum / cnt.max(1)) as u8;
            let q = ((avg / 24) * 24 + 12).min(244);
            for y in by..y1 {
                let row = y * W;
                for x in bx..x1 {
                    let mixed = (u16::from(q) * 5 + u16::from(buf.y[row + x])) / 6;
                    buf.y[row + x] = mixed as u8;
                }
            }
        }
    }
}

fn encode_mp4(
    out_path: &Path,
    total_frames: usize,
    mut render_frame: impl FnMut(usize, &mut FrameBuf),
) {
    let mut child = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "-s",
            &format!("{W}x{H}"),
            "-r",
            &FPS.to_string(),
            "-i",
            "pipe:0",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "17",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
            out_path.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("ffmpeg must be available in nix develop");

    let mut stdin = child.stdin.take().unwrap();
    let mut buf = FrameBuf::new();
    for f in 0..total_frames {
        render_frame(f, &mut buf);
        buf.write_yuv420p(&mut stdin).unwrap();
    }
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "ffmpeg encoding failed for {}",
        out_path.display()
    );
}

#[derive(Debug, Default)]
struct WindowStats {
    mean_sharp: f32,
    mean_exp: f32,
    mean_motion: f32,
    mean_shake: f32,
    max_shake: f32,
    max_jerk: f32,
    mean_art: f32,
    mean_analog: f32,
    mean_digital: f32,
    mean_blk: f32,
    mean_mbc: f32,
    mean_rng: f32,
    mean_bnd: f32,
    mean_hi_clip: f32,
    mean_sh_clip: f32,
    impacts: usize,
    cuts: usize,
    shaky_segs: usize,
}

fn stats_in_window(doc: &ClipAnalysis, t0: f64, t1: f64) -> WindowStats {
    let segs: Vec<&SegmentObservation> = doc
        .segments
        .iter()
        .filter(|s| {
            let mid = f64::midpoint(s.start_s, s.end_s);
            mid >= t0 && mid <= t1
        })
        .collect();
    if segs.is_empty() {
        return WindowStats::default();
    }
    let n = segs.len() as f32;
    let avg = |f: fn(&SegmentObservation) -> f32| segs.iter().map(|s| f(s)).sum::<f32>() / n;
    let max_of =
        |f: fn(&SegmentObservation) -> f32| segs.iter().map(|s| f(s)).fold(0.0_f32, f32::max);
    WindowStats {
        mean_sharp: avg(|s| s.sharpness),
        mean_exp: avg(|s| s.exposure),
        mean_motion: avg(|s| s.motion),
        mean_shake: avg(|s| s.shake),
        max_shake: max_of(|s| s.shake),
        max_jerk: max_of(|s| s.jerk),
        mean_art: avg(|s| s.artifacts.unwrap_or(0.0)),
        mean_analog: avg(|s| s.analog_artifacts.unwrap_or(0.0)),
        mean_digital: avg(|s| s.digital_artifacts.unwrap_or(0.0)),
        mean_blk: avg(|s| {
            s.artifact_detail
                .as_ref()
                .and_then(|d| d.blockiness)
                .unwrap_or(0.0)
        }),
        mean_mbc: avg(|s| {
            s.artifact_detail
                .as_ref()
                .and_then(|d| d.macroblock_collapse)
                .unwrap_or(0.0)
        }),
        mean_rng: avg(|s| {
            s.artifact_detail
                .as_ref()
                .and_then(|d| d.ringing)
                .unwrap_or(0.0)
        }),
        mean_bnd: avg(|s| {
            s.artifact_detail
                .as_ref()
                .and_then(|d| d.banding)
                .unwrap_or(0.0)
        }),
        mean_hi_clip: avg(|s| s.highlight_clip),
        mean_sh_clip: avg(|s| s.shadow_clip),
        impacts: segs.iter().filter(|s| s.impact).count(),
        cuts: segs.iter().filter(|s| s.scene_cut).count(),
        shaky_segs: segs.iter().filter(|s| s.shake >= 0.40).count(),
    }
}

fn output_dir() -> (Option<tempfile::TempDir>, PathBuf) {
    if let Ok(dir) = std::env::var("TAPELIB_BENCHMARK_OUT_DIR") {
        let p = PathBuf::from(dir);
        std::fs::create_dir_all(&p).unwrap();
        (None, p)
    } else {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().to_path_buf();
        (Some(tmp), p)
    }
}

/// Renders the exact user-reported **Lake Clip (15 s)**:
/// - `0.0–3.5s`: Tripod static filming rippling lake water + mountain shoreline
/// - `3.5–7.0s`: Wind gust — strong moving lake waves + glints on static tripod
/// - `7.0–10.5s`: Stable camera with a slow smooth zoom out (with smooth ease-in/out)
/// - `10.5–12.5s`: ONE genuine handheld shake (3–7 Hz tremor + roll jitter)
/// - `12.5–15.0s`: Settled calm lake shot again
#[test]
fn lake_clip_only_genuine_shake_is_detected() {
    tapelib_media_gstreamer::init().unwrap();
    let landscape = WorldCanvas::landscape();
    let (_tmp, dir) = output_dir();
    let mp4 = dir.join("lake_shake_edge_case.mp4");
    let json = dir.join("lake_shake_edge_case.json");

    encode_mp4(&mp4, 15 * FPS, |f, buf| {
        let t = f as f32 / FPS as f32;
        if t < 3.5 {
            render_lake_frame(buf, &landscape, t, 0.0, 0.0, 1.0, 0.0, 1.0, 0.8);
        } else if t < 7.0 {
            render_lake_frame(buf, &landscape, t, 0.0, 0.0, 1.0, 0.0, 2.4, 1.5);
        } else if t < 10.5 {
            let u = smoothstep((t - 7.0) / 3.5);
            let scale = 1.45 - 0.45 * u;
            render_lake_frame(buf, &landscape, t, 0.0, 0.0, scale, 0.0, 1.2, 0.9);
        } else if t < 12.5 {
            let lt = t - 10.5;
            let env = smoothstep((lt / 0.25).min((2.0 - lt) / 0.25));
            let tx = env * (14.0 * (lt * 21.0).sin() + 8.0 * (lt * 37.0).cos());
            let ty = env * (11.0 * (lt * 26.0 + 0.8).cos() + 6.5 * (lt * 43.0).sin());
            let roll = env * 0.032 * (lt * 29.0).sin();
            render_lake_frame(buf, &landscape, t, tx, ty, 1.0, roll, 1.1, 0.8);
        } else {
            render_lake_frame(buf, &landscape, t, 0.0, 0.0, 1.0, 0.0, 1.0, 0.8);
        }
    });

    let doc = analyze_clip(&mp4, &json).unwrap();

    let s_calm = stats_in_window(&doc, 0.4, 3.1);
    let s_waves = stats_in_window(&doc, 3.9, 6.6);
    let s_zoom = stats_in_window(&doc, 7.4, 10.1);
    let s_shake = stats_in_window(&doc, 10.7, 12.3);
    let s_after = stats_in_window(&doc, 13.0, 14.7);

    eprintln!("\n=== LAKE CLIP DIAGNOSTICS (15s) ===");
    for (name, st) in [
        ("0.4-3.1s  calm_water    ", &s_calm),
        ("3.9-6.6s  gusty_waves   ", &s_waves),
        ("7.4-10.1s slow_zoom_out ", &s_zoom),
        ("10.7-12.3s GENUINE_SHAKE", &s_shake),
        ("13.0-14.7s settled_after", &s_after),
    ] {
        eprintln!(
            "{name} | sharp={:.2} exp={:.2} mot={:.2} shake_mean={:.2} shake_max={:.2} jerk={:.2} art={:.2} shaky_segs={} imp={}",
            st.mean_sharp,
            st.mean_exp,
            st.mean_motion,
            st.mean_shake,
            st.max_shake,
            st.max_jerk,
            st.mean_art,
            st.shaky_segs,
            st.impacts
        );
    }

    assert!(
        s_calm.max_shake < 0.20,
        "calm rippling lake water must NOT trigger shake: {s_calm:?}"
    );
    assert!(
        s_waves.max_shake < 0.22,
        "gusty moving lake waves must NOT trigger shake: {s_waves:?}"
    );
    assert!(
        s_zoom.max_shake < 0.22,
        "stable slow zoom out must NOT trigger shake: {s_zoom:?}"
    );
    assert!(
        s_shake.max_shake >= 0.45,
        "genuine handheld shake MUST be strongly detected: {s_shake:?}"
    );
    assert!(
        s_after.max_shake < 0.20,
        "settled lake after shake must return to calm: {s_after:?}"
    );
}

/// Renders and evaluates the comprehensive **16-Chapter All-Categories Edge-Case Reel (48 s)**.
#[test]
fn all_categories_16_chapter_benchmark_reel() {
    tapelib_media_gstreamer::init().unwrap();
    let landscape = WorldCanvas::landscape();
    let interior = WorldCanvas::interior();
    let (_tmp, dir) = output_dir();
    let mp4 = dir.join("all_categories_edge_cases.mp4");
    let json = dir.join("all_categories_edge_cases.json");

    let chapters: &[&str] = &[
        "01_tripod_lake_water",
        "02_full_frame_water",
        "03_slow_zoom_out",
        "04_smooth_pan_ease",
        "05_genuine_shake",
        "06_fpv_crash_impact",
        "07_moving_subject",
        "08_smooth_pan_osd",
        "09_defocus_blur",
        "10_shallow_dof_bokeh",
        "11_overexposed",
        "12_underexposed",
        "13_flat_log_profile",
        "14_analog_rf_snow",
        "15_digital_8x8_blocks",
        "16_clean_hard_cut",
    ];
    let chap_frames = 3 * FPS;
    let total_frames = chapters.len() * chap_frames;

    encode_mp4(&mp4, total_frames, |f, buf| {
        let ch = f / chap_frames;
        let lf = f % chap_frames;
        let lt = lf as f32 / FPS as f32;
        let t = f as f32 / FPS as f32;

        match ch {
            0 => render_lake_frame(buf, &landscape, t, 0.0, 0.0, 1.0, 0.0, 1.8, 1.2),

            1 => {
                let uv_w = W / 2;
                for py in 0..H {
                    let row = py * W;
                    let uv_row = (py / 2) * uv_w;
                    for px in 0..W {
                        buf.y[row + px] =
                            sample_water_y(px as f32, py as f32 + 160.0, t, 2.2, 1.4) as u8;
                        if (px & 1) == 0 && (py & 1) == 0 {
                            buf.u[uv_row + px / 2] = 142;
                            buf.v[uv_row + px / 2] = 114;
                        }
                    }
                }
            }

            2 => {
                let u = smoothstep(lt / 3.0);
                let scale = 1.50 - 0.50 * u;
                render_canvas(buf, &landscape, 0.0, 0.0, scale, 0.0);
            }

            3 => {
                let u = smoothstep(lt / 3.0);
                let tx = -120.0 + 240.0 * u;
                render_canvas(buf, &landscape, tx, 0.0, 1.0, 0.0);
            }

            4 => {
                let env = smoothstep((lt / 0.25).min((3.0 - lt) / 0.25));
                let tx = env * (15.0 * (lt * 22.0).sin() + 9.0 * (lt * 39.0).cos());
                let ty = env * (12.0 * (lt * 27.0 + 0.5).cos() + 7.0 * (lt * 45.0).sin());
                let roll = env * 0.036 * (lt * 31.0).sin();
                render_lake_frame(buf, &landscape, t, tx, ty, 1.0, roll, 1.0, 0.8);
            }

            5 => {
                if lt < 1.2 {
                    let scale = 1.0 + 0.36 * lt;
                    render_canvas(buf, &landscape, 26.0 * lt, 0.0, scale, 0.04 * lt);
                } else {
                    let ct = lt - 1.2;
                    let tx = 31.0 + 48.0 * (ct * 28.0).sin() - 26.0 * (ct * 17.0).cos();
                    let ty = 38.0 * (ct * 33.0).cos() + 20.0 * (ct * 19.0).sin();
                    let roll = 0.05 + 0.44 * (ct * 23.0).sin();
                    render_canvas(buf, &landscape, tx, ty, 1.43, roll);
                }
            }

            6 => {
                render_canvas(buf, &landscape, 0.0, 0.0, 1.0, 0.0);
                let car_center_x = (lt / 3.0) * (W as f32 + 120.0) - 60.0;
                let car_center_y = H as f32 * 0.62;
                let x0 = (car_center_x - 76.0).max(0.0) as usize;
                let x1 = (car_center_x + 76.0).min(W as f32) as usize;
                let y0 = (car_center_y - 56.0).max(0.0) as usize;
                let y1 = (car_center_y + 56.0).min(H as f32) as usize;
                for py in y0..y1 {
                    let dy = py as f32 - car_center_y;
                    let row = py * W;
                    for px in x0..x1 {
                        let dx = px as f32 - car_center_x;
                        let stripe = if ((dx + 90.0) as i32 / 10) % 2 == 0 {
                            215u8
                        } else {
                            42u8
                        };
                        let win = if dy < -6.0 && dx.abs() < 50.0 {
                            32
                        } else {
                            stripe
                        };
                        buf.y[row + px] = win;
                    }
                }
            }

            7 => {
                let tx = -140.0 + 96.0 * lt;
                render_canvas(buf, &landscape, tx, 0.0, 1.0, 0.0);
                draw_betaflight_osd(buf);
            }

            8 => {
                render_canvas(buf, &landscape, 0.0, 0.0, 1.0, 0.0);
                blur_luma(&mut buf.y, W, H, 5);
            }

            9 => {
                let tx = -50.0 + 32.0 * lt;
                render_canvas(buf, &landscape, tx, 0.0, 1.0, 0.0);
                blur_luma(&mut buf.y, W, H, 6);
                // Real physical foreground subject in world space (moves smoothly with the camera pan!)
                let cx0 = W as f32 * 0.5 - tx;
                let cy0 = H as f32 * 0.5;
                for py in 0..H {
                    for px in 0..W {
                        let rx = (px as f32 - cx0) / 105.0;
                        let ry = (py as f32 - cy0) / 80.0;
                        if rx * rx + ry * ry <= 1.0 {
                            let (wx, wy) = screen_to_world(px, py, tx, 0.0, 1.0, 0.0);
                            let fine = value_noise(wx * 0.45, wy * 0.45);
                            let rings = ((wx * 0.30).sin() * (wy * 0.30).cos() * 0.5 + 0.5) * 95.0;
                            buf.y[py * W + px] =
                                (58.0 + 76.0 * fine + rings).clamp(24.0, 232.0) as u8;
                        }
                    }
                }
            }

            10 => {
                render_canvas(buf, &landscape, 0.0, 0.0, 1.0, 0.0);
                for v in &mut buf.y {
                    *v = (f32::from(*v) * 1.65 + 72.0).clamp(60.0, 255.0) as u8;
                }
            }

            11 => {
                render_canvas(buf, &landscape, 0.0, 0.0, 1.0, 0.0);
                for v in &mut buf.y {
                    *v = ((f32::from(*v) - 125.0) * 0.45).clamp(0.0, 110.0) as u8;
                }
            }

            12 => {
                render_canvas(buf, &landscape, 0.0, 0.0, 1.0, 0.0);
                for v in &mut buf.y {
                    *v = (74.0 + (f32::from(*v) / 255.0) * 98.0) as u8;
                }
                buf.u.fill(128);
                buf.v.fill(128);
            }

            13 => {
                let tx = -80.0 + 54.0 * lt;
                render_canvas(buf, &landscape, tx, 0.0, 1.0, 0.0);
                apply_analog_artifacts(buf, f);
            }

            14 => {
                render_canvas(buf, &landscape, 0.0, 0.0, 1.0, 0.0);
                apply_digital_macroblocks(buf);
            }

            _ => {
                if lt < 1.5 {
                    render_canvas(buf, &landscape, 0.0, 0.0, 1.0, 0.0);
                } else {
                    render_canvas(buf, &interior, 0.0, 0.0, 1.0, 0.0);
                }
            }
        }
    });

    let doc = analyze_clip(&mp4, &json).unwrap();

    eprintln!("\n=== 16-CHAPTER ALL-CATEGORIES BENCHMARK SCORECARD (48s) ===");
    eprintln!(
        "{:<24} | {:>5} {:>5} {:>5} {:>5} {:>5} {:>5} {:>5} {:>5} {:>5} ({:>4}/{:>4}/{:>4}/{:>4}) {:>4} {:>4} {:>3} {:>3}",
        "chapter",
        "sharp",
        "exp",
        "mot",
        "shkM",
        "shkX",
        "jerk",
        "art",
        "anlg",
        "dig",
        "blk",
        "mbc",
        "rng",
        "bnd",
        "hiC",
        "shC",
        "imp",
        "cut"
    );
    let mut chapter_stats = Vec::new();
    for (idx, name) in chapters.iter().enumerate() {
        let c0 = idx as f64 * 3.0;
        // Skip the first/last 0.6s of each chapter so cross-chapter boundary transitions never bleed
        // into the chapter's interior score (Ch16's mid-chapter hard cut sits cleanly at +1.5s).
        let st = stats_in_window(&doc, c0 + 0.60, c0 + 2.40);
        eprintln!(
            "{:<24} | {:>5.2} {:>5.2} {:>5.2} {:>5.2} {:>5.2} {:>5.2} {:>5.2} {:>5.2} {:>5.2} ({:>4.2}/{:>4.2}/{:>4.2}/{:>4.2}) {:>4.2} {:>4.2} {:>3} {:>3}",
            name,
            st.mean_sharp,
            st.mean_exp,
            st.mean_motion,
            st.mean_shake,
            st.max_shake,
            st.max_jerk,
            st.mean_art,
            st.mean_analog,
            st.mean_digital,
            st.mean_blk,
            st.mean_mbc,
            st.mean_rng,
            st.mean_bnd,
            st.mean_hi_clip,
            st.mean_sh_clip,
            st.impacts,
            st.cuts
        );
        chapter_stats.push(st);
    }

    assert!(
        chapter_stats[0].max_shake < 0.20,
        "Ch01 lake water false shake: {:?}",
        chapter_stats[0]
    );
    assert!(
        chapter_stats[1].max_shake < 0.25,
        "Ch02 full-frame water false shake: {:?}",
        chapter_stats[1]
    );
    assert!(
        chapter_stats[2].max_shake < 0.22,
        "Ch03 slow zoom out false shake: {:?}",
        chapter_stats[2]
    );
    assert!(
        chapter_stats[3].max_shake < 0.22,
        "Ch04 smooth pan ease false shake: {:?}",
        chapter_stats[3]
    );
    assert!(
        chapter_stats[6].max_shake < 0.20,
        "Ch07 moving foreground subject false shake: {:?}",
        chapter_stats[6]
    );
    assert!(
        chapter_stats[7].max_shake < 0.25,
        "Ch08 smooth pan + OSD false shake: {:?}",
        chapter_stats[7]
    );
    assert!(
        chapter_stats[9].max_shake < 0.22 && chapter_stats[9].impacts == 0,
        "Ch10 shallow DoF smooth pan false shake/impact: {:?}",
        chapter_stats[9]
    );
    assert!(
        chapter_stats[15].max_shake < 0.22,
        "Ch16 clean hard scene cut false shake: {:?}",
        chapter_stats[15]
    );
    assert!(
        chapter_stats[15].mean_art < 0.25,
        "Ch16 clean interior/cut false digital artifacts: {:?}",
        chapter_stats[15]
    );

    assert!(
        chapter_stats[4].max_shake >= 0.45,
        "Ch05 genuine shake missed: {:?}",
        chapter_stats[4]
    );
    assert!(
        chapter_stats[5].max_shake >= 0.50 && chapter_stats[5].impacts >= 1,
        "Ch06 crash/impact missed: {:?}",
        chapter_stats[5]
    );

    assert!(
        chapter_stats[3].mean_motion >= 0.12,
        "Ch04 smooth pan motion too low: {:?}",
        chapter_stats[3]
    );
    assert!(
        chapter_stats[7].mean_motion >= 0.14,
        "Ch08 smooth pan + OSD fooled into static: {:?}",
        chapter_stats[7]
    );

    assert!(
        chapter_stats[0].mean_sharp >= 0.55,
        "Ch01 sharp landscape rated too soft: {:?}",
        chapter_stats[0]
    );
    assert!(
        chapter_stats[8].mean_sharp < 0.30,
        "Ch09 defocus blur rated too sharp: {:?}",
        chapter_stats[8]
    );
    assert!(
        chapter_stats[9].mean_sharp >= 0.50,
        "Ch10 shallow DoF sharp subject rated too soft: {:?}",
        chapter_stats[9]
    );
    assert!(
        chapter_stats[8].mean_art < 0.25,
        "Ch09 clean blur misclassified as artifacts: {:?}",
        chapter_stats[8]
    );

    assert!(
        chapter_stats[0].mean_exp >= 0.70,
        "Ch01 good exposure rated too low: {:?}",
        chapter_stats[0]
    );
    assert!(
        chapter_stats[10].mean_hi_clip >= 0.25 && chapter_stats[10].mean_exp < 0.55,
        "Ch11 overexposed missed: {:?}",
        chapter_stats[10]
    );
    assert!(
        chapter_stats[11].mean_sh_clip >= 0.30 && chapter_stats[11].mean_exp < 0.55,
        "Ch12 underexposed missed: {:?}",
        chapter_stats[11]
    );
    assert!(
        chapter_stats[12].mean_exp >= 0.65,
        "Ch13 flat Log footage over-penalized: {:?}",
        chapter_stats[12]
    );

    assert!(
        chapter_stats[13].mean_analog >= 0.40 && chapter_stats[13].impacts == 0,
        "Ch14 analog RF snow failed: {:?}",
        chapter_stats[13]
    );
    assert!(
        chapter_stats[14].mean_digital >= 0.35
            && chapter_stats[14].mean_digital > chapter_stats[14].mean_analog,
        "Ch15 digital 8x8 blocks failed: {:?}",
        chapter_stats[14]
    );
    assert!(
        chapter_stats[0].mean_art < 0.22,
        "Ch01 clean lake footage has phantom artifacts: {:?}",
        chapter_stats[0]
    );

    assert!(
        chapter_stats[15].cuts >= 1 && chapter_stats[15].impacts == 0,
        "Ch16 hard scene cut missed or misread as impact: {:?}",
        chapter_stats[15]
    );
}
