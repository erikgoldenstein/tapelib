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
    zoom_min: f32,
    zoom_max: f32,
    zoom_rate_min: f32,
    zoom_rate_max: f32,
    mean_conf_sharp: f32,
    mean_conf_motion: f32,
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
        zoom_min: segs
            .iter()
            .filter_map(|s| s.zoom_level)
            .fold(f32::INFINITY, f32::min),
        zoom_max: segs
            .iter()
            .filter_map(|s| s.zoom_level)
            .fold(0.0_f32, f32::max),
        zoom_rate_min: segs
            .iter()
            .filter_map(|s| s.zoom_rate)
            .fold(0.0_f32, f32::min),
        zoom_rate_max: segs
            .iter()
            .filter_map(|s| s.zoom_rate)
            .fold(0.0_f32, f32::max),
        mean_conf_sharp: avg(|s| s.confidence.map_or(1.0, |c| c.sharpness)),
        mean_conf_motion: avg(|s| s.confidence.map_or(1.0, |c| c.motion)),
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
            "{name} | sharp={:.2} exp={:.2} mot={:.2} shake_mean={:.2} shake_max={:.2} jerk={:.2} art={:.2} zoom={:.2}..{:.2}x (rate {:.2}..{:.2}) shaky_segs={} imp={}",
            st.mean_sharp,
            st.mean_exp,
            st.mean_motion,
            st.mean_shake,
            st.max_shake,
            st.max_jerk,
            st.mean_art,
            if st.zoom_min.is_finite() {
                st.zoom_min
            } else {
                1.0
            },
            st.zoom_max,
            st.zoom_rate_min,
            st.zoom_rate_max,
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
    assert!(
        s_zoom.zoom_rate_min <= -0.05 && s_zoom.zoom_max >= 1.25,
        "slow zoom-out must be tracked in zoom_level/zoom_rate: {s_zoom:?}"
    );
    assert!(
        s_calm.zoom_rate_max.abs() < 0.06 && s_calm.zoom_rate_min.abs() < 0.06,
        "calm water fabricated spurious zoom rate: {s_calm:?}"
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

/// Generates a real heavily-compressed low-bitrate H.264 clip (`CRF 44`) and decodes its raw
/// YUV420p frames back so we test our digital artifact detectors against genuine x264 compression!
fn render_real_crf44_frames(landscape: &WorldCanvas, n_frames: usize) -> Vec<Vec<u8>> {
    let tmp_dir = tempfile::tempdir().unwrap();
    let crf_path = tmp_dir.path().join("crf44.mp4");
    let mut enc = Command::new("ffmpeg")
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
            "44",
            "-pix_fmt",
            "yuv420p",
            crf_path.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("ffmpeg encode crf44");
    {
        let mut stdin = enc.stdin.take().unwrap();
        let mut buf = FrameBuf::new();
        for f in 0..n_frames {
            let t = f as f32 / FPS as f32;
            render_canvas(&mut buf, landscape, (t - 1.75) * 18.0, 0.0, 1.0, 0.0);
            buf.write_yuv420p(&mut stdin).unwrap();
        }
    }
    assert!(enc.wait().unwrap().success());

    let out = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-i",
            crf_path.to_str().unwrap(),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "pipe:1",
        ])
        .output()
        .expect("ffmpeg decode crf44");
    assert!(out.status.success());
    let frame_bytes = W * H + (W / 2) * (H / 2) * 2;
    out.stdout
        .chunks_exact(frame_bytes)
        .map(<[u8]>::to_vec)
        .collect()
}

/// Round-3 Adversarial 19-Chapter Torture Benchmark Reel (66.5s):
/// Deliberately tries to break every detector with real-world hard camera & scene phenomena:
///   01. Fast smooth S-curve whip pan (high motion, zero shake/impact)
///   02. Gimbal parallax orbit + simultaneous slow zoom-in (foreground depth parallax + zoom)
///   03. Tripod rack focus: sharp -> deep blur -> sharp (zero motion/shake/cut)
///   04. Tripod auto-exposure iris ramp from dark shade to bright sun (zero motion/shake/cut)
///   05. Windy swaying trees/foliage oscillating at 3.5Hz on locked tripod (zero shake, zero tear!)
///   06. Handheld walking bounce (rhythmic vertical footsteps + slight roll, zero impact)
///   07. Telephoto 200mm micro-jitter (high-freq small-amplitude tremor, zero impact)
///   08. Real x264 CRF-44 heavy compression (must score high digital artifacts, low analog)
///   09. Interlaced 1080i odd/even field combing during smooth pan (high analog combing)
///   10. Analog FPV smooth turn + Betaflight OSD + RF snow + rolling static band
///   11. Camera flash / lightning 2-frame strobe on locked tripod (no false scene cut/impact)
///   12. Optical zoom-in -> telephoto hold -> zoom-out (`1.0x -> 2.1x -> 1.0x`, zero shake)
///   13. Falling rain / snow streaks on locked tripod (no false shake, motion, or RF impulse)
///   14. Smooth pan past periodic 8px/16px brick wall / vertical slats (no false DCT blockiness!)
///   15. 2.39:1 CinemaScope black letterbox bars during smooth pan (no false underexposure/clip!)
///   16. VFR / DVR dropped & duplicated frames during smooth pan (no false shake or impact!)
///   17. Hand-over-lens dark blackout mid-pan (not RF signal_loss, not crash impact!)
///   18. Smooth vertical tilt + intentional smooth Dutch-angle roll (motion, zero shake!)
///   19. Fast intentional snap/crash-zoom `1.0x -> 2.2x` on locked tripod (zero shake/impact!)
#[test]
#[allow(clippy::too_many_lines, clippy::similar_names)]
fn hard_adversarial_19_chapter_benchmark_reel() {
    tapelib_media_gstreamer::init().unwrap();
    let (_tmp, dir) = output_dir();
    let mp4 = dir.join("hard_adversarial_edge_cases.mp4");
    let json = dir.join("hard_adversarial_edge_cases.json");

    let ch_dur_s = 3.5_f64;
    let ch_frames = (ch_dur_s * FPS as f64).round() as usize;
    let chapters = [
        "01_whip_pan_smooth",
        "02_parallax_orbit_zoom",
        "03_rack_focus_tripod",
        "04_auto_exposure_ramp",
        "05_windy_swaying_trees",
        "06_handheld_walking",
        "07_telephoto_jitter",
        "08_real_crf44_h264",
        "09_interlaced_combing",
        "10_analog_fpv_osd_band",
        "11_camera_flash_strobe",
        "12_zoom_in_hold_out",
        "13_rain_snow_tripod",
        "14_brick_slats_pan",
        "15_letterbox_239_pan",
        "16_vfr_dup_frames_pan",
        "17_lens_blackout_pan",
        "18_smooth_roll_tilt",
        "19_fast_crash_zoom",
    ];
    let total_frames = chapters.len() * ch_frames;

    let landscape = WorldCanvas::landscape();
    let crf44_yuv = render_real_crf44_frames(&landscape, ch_frames);
    let mut sharp_tripod = FrameBuf::new();
    render_canvas(&mut sharp_tripod, &landscape, 0.0, 0.0, 1.0, 0.0);
    let mut blur_tripod = FrameBuf::new();
    blur_tripod.y.copy_from_slice(&sharp_tripod.y);
    blur_tripod.u.copy_from_slice(&sharp_tripod.u);
    blur_tripod.v.copy_from_slice(&sharp_tripod.v);
    blur_luma(&mut blur_tripod.y, W, H, 6);
    let mut prev_pan_buf = FrameBuf::new();

    encode_mp4(&mp4, total_frames, |f, buf| {
        let ch = f / ch_frames;
        let lf = f % ch_frames;
        let lt = lf as f32 / FPS as f32;
        let frac = lt / ch_dur_s as f32;

        match ch {
            // 01: Fast smooth S-curve whip pan (240px across 2.4s)
            0 => {
                let s = ((lt - 0.35) / 2.6).clamp(0.0, 1.0);
                let ease = s * s * (3.0 - 2.0 * s);
                let tx = -120.0 + 240.0 * ease;
                render_canvas(buf, &landscape, tx, 0.0, 1.05, 0.0);
            }
            // 02: Gimbal parallax orbit + simultaneous slow zoom-in + foreground vertical pole
            1 => {
                let ease = frac * frac * (3.0 - 2.0 * frac);
                let tx = -55.0 + 110.0 * ease;
                let zoom = 1.0 + 0.50 * ease;
                render_canvas(buf, &landscape, tx, -6.0 * ease, zoom, 0.0);
                let pole_x = (W as f32 * 0.72 - 190.0 * ease) as i32;
                for py in 0..H {
                    let row = py * W;
                    for dx in -14..=14 {
                        let px = pole_x + dx;
                        if px >= 0 && (px as usize) < W {
                            buf.y[row + px as usize] = if dx.abs() < 6 { 58u8 } else { 36u8 };
                        }
                    }
                }
            }
            // 03: Tripod rack focus (sharp -> heavy blur -> sharp)
            2 => {
                let blur_amt = if lt < 0.8 {
                    0.0
                } else if lt < 1.3 {
                    (lt - 0.8) / 0.5
                } else if lt < 2.2 {
                    1.0
                } else if lt < 2.7 {
                    1.0 - (lt - 2.2) / 0.5
                } else {
                    0.0
                };
                buf.u.copy_from_slice(&sharp_tripod.u);
                buf.v.copy_from_slice(&sharp_tripod.v);
                for i in 0..(W * H) {
                    buf.y[i] = (f32::from(sharp_tripod.y[i]) * (1.0 - blur_amt)
                        + f32::from(blur_tripod.y[i]) * blur_amt)
                        .clamp(0.0, 255.0) as u8;
                }
            }
            // 04: Auto-exposure iris ramp on locked tripod (dark shade -> bright sun)
            3 => {
                render_canvas(buf, &landscape, 0.0, 0.0, 1.0, 0.0);
                let gain = 0.42 + 0.95 * frac;
                let bias = -22.0 + 48.0 * frac;
                for p in &mut buf.y {
                    *p = (f32::from(*p) * gain + bias).clamp(16.0, 240.0) as u8;
                }
            }
            // 05: Windy swaying foliage on locked tripod (top-half canopy oscillates at 3.5Hz!)
            4 => {
                render_canvas(buf, &landscape, 0.0, 0.0, 1.0, 0.0);
                let sway_x = (lt * 22.0).sin() * 9.0 + (lt * 13.0).cos() * 4.0;
                let canopy_h = (H as f32 * 0.52) as usize;
                for py in 0..canopy_h {
                    let row = py * W;
                    let bend = sway_x * (1.0 - py as f32 / canopy_h as f32).max(0.25);
                    for px in 0..W {
                        let sx = px as f32 + bend;
                        let sy = py as f32;
                        let crown = ((sx * 0.035).sin() + (sy * 0.045).cos()) > -0.35;
                        if crown {
                            let leaf = f32::midpoint(
                                (sx * 0.27).sin() * (sy * 0.31).cos(),
                                0.5 * (sx * 0.61 + sy * 0.43).sin(),
                            );
                            buf.y[row + px] = (72.0 + 48.0 * leaf).clamp(24.0, 145.0) as u8;
                        }
                    }
                }
            }
            // 06: Handheld walking bounce (slow push + 2.2Hz rhythmic footsteps + subtle roll)
            5 => {
                let tx = (lt - 1.75) * 14.0 + 5.5 * (lt * 9.5).sin();
                let ty = 9.0 * (lt * 13.8).sin() + 4.5 * (lt * 27.6).cos();
                let roll = 0.028 * (lt * 13.8).cos();
                let zoom = 1.0 + 0.08 * frac;
                render_canvas(buf, &landscape, tx, ty, zoom, roll);
            }
            // 07: Telephoto 200mm handheld micro-jitter (high-freq small-amplitude tremor)
            6 => {
                let tx = 6.0 * (lt * 37.0).sin() + 4.0 * (lt * 23.0).cos();
                let ty = 5.5 * (lt * 43.0).cos() + 3.5 * (lt * 29.0).sin();
                let roll = 0.015 * (lt * 31.0).sin();
                render_canvas(buf, &landscape, tx, ty, 1.5, roll);
            }
            // 08: Real x264 CRF-44 decoded YUV420p frames directly copied into FrameBuf
            7 => {
                let yuv = &crf44_yuv[lf.min(crf44_yuv.len().saturating_sub(1))];
                let y_len = W * H;
                let uv_len = (W / 2) * (H / 2);
                buf.y.copy_from_slice(&yuv[..y_len]);
                buf.u.copy_from_slice(&yuv[y_len..y_len + uv_len]);
                buf.v
                    .copy_from_slice(&yuv[y_len + uv_len..y_len + 2 * uv_len]);
            }
            // 09: Interlaced 1080i combing (odd rows from t, even rows from t - 1/60s during pan)
            8 => {
                let tx_cur = -80.0 + 160.0 * frac;
                let tx_prev = tx_cur - 6.0;
                render_canvas(&mut prev_pan_buf, &landscape, tx_prev, 0.0, 1.0, 0.0);
                render_canvas(buf, &landscape, tx_cur, 0.0, 1.0, 0.0);
                for py in (1..H).step_by(2) {
                    let row = py * W;
                    buf.y[row..row + W].copy_from_slice(&prev_pan_buf.y[row..row + W]);
                }
            }
            // 10: Analog FPV smooth banked turn + Betaflight OSD + mild RF snow + rolling static band
            9 => {
                let tx = -75.0 + 150.0 * frac;
                let ty = 12.0 * (frac * std::f32::consts::PI).sin();
                let roll = 0.14 * (frac * std::f32::consts::PI).sin();
                render_canvas(buf, &landscape, tx, ty, 1.12, roll);
                let mut rng = (f as u64 + 91).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let band_y = ((lt * 140.0) as usize) % (H - 22);
                for py in 0..H {
                    let in_band = py >= band_y && py < band_y + 20;
                    let row = py * W;
                    for px in 0..W {
                        let idx = row + px;
                        rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                        let n = ((rng >> 40) as f32 / 16_777_216.0) - 0.5;
                        let amp = if in_band { 160.0 } else { 32.0 };
                        buf.y[idx] = (f32::from(buf.y[idx]) + n * amp).clamp(0.0, 255.0) as u8;
                    }
                }
                draw_betaflight_osd(buf);
            }
            // 11: Camera flash / lightning 2-frame strobe on locked tripod
            10 => {
                render_canvas(buf, &landscape, 0.0, 0.0, 1.0, 0.0);
                if lf == 42 || lf == 43 {
                    for p in &mut buf.y {
                        *p = p.saturating_add(175);
                    }
                }
            }
            // 12: Smooth optical zoom-in (1.0x -> 2.1x) -> telephoto hold -> smooth zoom-out (2.1x -> 1.0x)
            11 => {
                let zoom = if lt < 1.2 {
                    let s = lt / 1.2;
                    let e = s * s * (3.0 - 2.0 * s);
                    1.0 + 1.1 * e
                } else if lt < 2.2 {
                    2.1
                } else {
                    let s = ((lt - 2.2) / 1.3).clamp(0.0, 1.0);
                    let e = s * s * (3.0 - 2.0 * s);
                    2.1 - 1.1 * e
                };
                render_canvas(buf, &landscape, 0.0, 0.0, zoom, 0.0);
            }
            // 13: Falling rain / snowflakes across whole frame on locked tripod
            12 => {
                render_canvas(buf, &landscape, 0.0, 0.0, 1.0, 0.0);
                for i in 0..140usize {
                    let seed = (i as u32).wrapping_mul(2_654_435_761);
                    let base_x = (seed % W as u32) as f32;
                    let base_y = ((seed >> 11) % H as u32) as f32;
                    let speed = 130.0 + ((seed >> 20) % 90) as f32;
                    let x0 = ((base_x + lt * 35.0) % W as f32) as usize;
                    let y0 = ((base_y + lt * speed) % H as f32) as usize;
                    // Diagonal 7px rain streak (2px wide)
                    for step in 0..7usize {
                        let px = (x0 + step / 3).min(W - 1);
                        let py = (y0 + step).min(H - 1);
                        buf.y[py * W + px] = buf.y[py * W + px].saturating_add(85).min(235);
                        if px + 1 < W {
                            buf.y[py * W + px + 1] =
                                buf.y[py * W + px + 1].saturating_add(45).min(230);
                        }
                    }
                }
            }
            // 14: Smooth pan past periodic architectural brick wall / 8px-16px slats (anti-blockiness test!)
            13 => {
                let pan_x = (lt * 42.0) as i32;
                buf.u.fill(118);
                buf.v.fill(142);
                for py in 0..H {
                    let row = py * W;
                    let brick_row = py / 12;
                    let in_h_mortar = (py % 12) == 0;
                    let offset = if (brick_row & 1) == 0 { 0 } else { 12 };
                    for px in 0..W {
                        let wx = px as i32 + pan_x + offset;
                        let in_v_mortar = wx.rem_euclid(24) == 0;
                        let tex = value_noise(wx as f32 * 0.25, py as f32 * 0.25) * 18.0;
                        let val = if in_h_mortar || in_v_mortar {
                            168.0
                        } else {
                            92.0 + tex + ((brick_row % 3) as f32) * 8.0
                        };
                        buf.y[row + px] = val.clamp(24.0, 224.0) as u8;
                    }
                }
            }
            // 15: 2.39:1 CinemaScope black letterbox bars baked into 16:9 frame during smooth pan
            14 => {
                let tx = -70.0 + 140.0 * frac;
                render_canvas(buf, &landscape, tx, 0.0, 1.0, 0.0);
                let bar_h = 48usize; // ~27% total frame height is pure black letterbox bars!
                for py in 0..bar_h {
                    buf.y[py * W..(py + 1) * W].fill(16);
                    buf.y[(H - 1 - py) * W..(H - py) * W].fill(16);
                }
                for py in 0..(bar_h / 2) {
                    let r_top = py * (W / 2);
                    let r_bot = (H / 2 - 1 - py) * (W / 2);
                    buf.u[r_top..r_top + W / 2].fill(128);
                    buf.v[r_top..r_top + W / 2].fill(128);
                    buf.u[r_bot..r_bot + W / 2].fill(128);
                    buf.v[r_bot..r_bot + W / 2].fill(128);
                }
            }
            // 16: VFR / DVR dropped & duplicated frames during smooth pan (cadence glitches!)
            15 => {
                // Every 4th frame holds the previous frame (classic 18fps-in-24fps / DVR drop!)
                let eff_lf = if lf % 4 == 3 { lf - 1 } else { lf };
                let eff_frac = eff_lf as f32 / ch_frames as f32;
                let tx = -85.0 + 170.0 * eff_frac;
                render_canvas(buf, &landscape, tx, 0.0, 1.0, 0.0);
            }
            // 17: Hand-over-lens dark blackout mid-pan (0.7s occlusion then resumes pan)
            16 => {
                let tx = -75.0 + 150.0 * frac;
                render_canvas(buf, &landscape, tx, 0.0, 1.0, 0.0);
                if (1.3..=2.0).contains(&lt) {
                    let env = if lt < 1.45 {
                        (lt - 1.3) / 0.15
                    } else if lt > 1.85 {
                        (2.0 - lt) / 0.15
                    } else {
                        1.0
                    };
                    let keep = 1.0 - 0.94 * env;
                    for p in &mut buf.y {
                        *p = (18.0 + f32::from(*p) * keep).clamp(16.0, 235.0) as u8;
                    }
                }
            }
            // 18: Smooth vertical tilt + intentional smooth Dutch-angle roll (0° -> +16° -> 0°)
            17 => {
                let ty = -42.0 + 84.0 * frac;
                let roll = 0.28 * (frac * std::f32::consts::PI).sin();
                render_canvas(buf, &landscape, 0.0, ty, 1.15, roll);
            }
            // 19: Fast intentional snap/crash-zoom (1.0x -> 2.2x in 0.6s) on locked tripod!
            _ => {
                let s = ((lt - 1.1) / 0.65).clamp(0.0, 1.0);
                let e = s * s * (3.0 - 2.0 * s);
                let zoom = 1.0 + 1.2 * e;
                render_canvas(buf, &landscape, 0.0, 0.0, zoom, 0.0);
            }
        }
    });

    let doc = analyze_clip(&mp4, &json).expect("analyze adversarial 19-chapter reel");

    println!("\n=== ADVERSARIAL 19-CHAPTER TORTURE SCORECARD (66.5s) ===");
    println!(
        "{:<24} | {:>5} {:>5} {:>5} {:>5} {:>5} {:>5} {:>5} {:>5} {:>5} ({:>4}/{:>4}/{:>4}/{:>4}) {:>4} {:>3} {:>3}",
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
        "shC",
        "imp",
        "cut"
    );
    let mut stats = Vec::new();
    for (idx, name) in chapters.iter().enumerate() {
        let t0 = idx as f64 * ch_dur_s + 0.35;
        let t1 = (idx + 1) as f64 * ch_dur_s - 0.35;
        let st = stats_in_window(&doc, t0, t1);
        println!(
            "{name:<24} | {:>5.2} {:>5.2} {:>5.2} {:>5.2} {:>5.2} {:>5.2} {:>5.2} {:>5.2} {:>5.2} ({:>4.2}/{:>4.2}/{:>4.2}/{:>4.2}) {:>4.2} {:>3} {:>3}",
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
            st.mean_sh_clip,
            st.impacts,
            st.cuts
        );
        stats.push(st);
    }

    // Assertions for Round-3 adversarial 19-chapter torture suite:
    // 01: Whip pan -> strong smooth motion, low shake, no false impact or cut
    assert!(
        stats[0].mean_motion >= 0.16 && stats[0].max_shake < 0.20 && stats[0].impacts == 0,
        "Adv01 whip pan failed: {:?}",
        stats[0]
    );
    // 02: Parallax orbit + zoom -> smooth motion, zero/low shake
    assert!(
        stats[1].mean_motion >= 0.10 && stats[1].max_shake < 0.20 && stats[1].impacts == 0,
        "Adv02 parallax+zoom failed: {:?}",
        stats[1]
    );
    // 03: Rack focus -> zero shake, zero false scene cut, sharpness dips cleanly in middle
    let rack_mid = stats_in_window(&doc, 2.0 * ch_dur_s + 1.3, 2.0 * ch_dur_s + 2.1);
    assert!(
        stats[2].max_shake < 0.12 && stats[2].cuts == 0 && rack_mid.mean_sharp < 0.35,
        "Adv03 rack focus failed: full={:?}, mid={rack_mid:?}",
        stats[2]
    );
    // 04: Auto-exposure ramp -> zero motion/shake/cut
    assert!(
        stats[3].max_shake < 0.12 && stats[3].mean_motion < 0.10 && stats[3].cuts == 0,
        "Adv04 auto-exposure ramp failed: {:?}",
        stats[3]
    );
    // 05: Windy swaying foliage on tripod -> zero/minimal shake AND zero false line_tear!
    assert!(
        stats[4].max_shake < 0.18 && stats[4].mean_analog < 0.20 && stats[4].impacts == 0,
        "Adv05 swaying trees false shake or tear: {:?}",
        stats[4]
    );
    // 06: Handheld walking bounce -> genuine shake, zero false impact
    assert!(
        stats[5].max_shake >= 0.18 && stats[5].impacts == 0,
        "Adv06 handheld walking missed or false impact: {:?}",
        stats[5]
    );
    // 07: Telephoto micro-jitter -> genuine shake detected, zero false impact
    assert!(
        stats[6].max_shake >= 0.22 && stats[6].impacts == 0,
        "Adv07 telephoto jitter missed or false impact: {:?}",
        stats[6]
    );
    // 08: Real x264 CRF-44 heavy compression -> high digital artifacts, low analog
    assert!(
        stats[7].mean_digital >= 0.35 && stats[7].mean_digital > stats[7].mean_analog + 0.15,
        "Adv08 real CRF-44 compression missed: {:?}",
        stats[7]
    );
    // 09: Interlaced combing -> high analog artifacts, low shake
    assert!(
        stats[8].mean_analog >= 0.35 && stats[8].max_shake < 0.20,
        "Adv09 interlaced combing failed: {:?}",
        stats[8]
    );
    // 10: Analog FPV + OSD + rolling band -> high analog, real motion, low shake, no false impact
    assert!(
        stats[9].mean_analog >= 0.35
            && stats[9].mean_motion >= 0.10
            && stats[9].max_shake < 0.25
            && stats[9].impacts == 0,
        "Adv10 analog FPV+OSD+band failed: {:?}",
        stats[9]
    );
    // 11: 2-frame camera flash strobe -> zero false scene cut or impact
    assert!(
        stats[10].cuts == 0 && stats[10].impacts == 0 && stats[10].max_shake < 0.18,
        "Adv11 camera flash strobe false alarm: {:?}",
        stats[10]
    );
    // 12: Optical zoom-in -> hold -> zoom-out -> zero shake
    assert!(
        stats[11].max_shake < 0.15 && stats[11].impacts == 0,
        "Adv12 zoom in/hold/out false shake: {:?}",
        stats[11]
    );
    // 13: Rain/snow on tripod -> low shake, low motion, low analog impulse
    assert!(
        stats[12].max_shake < 0.15 && stats[12].mean_motion < 0.10 && stats[12].mean_analog < 0.25,
        "Adv13 rain/snow false shake/artifacts: {:?}",
        stats[12]
    );
    // 14: Periodic brick wall / slats pan -> low digital blockiness, zero shake
    assert!(
        stats[13].mean_digital < 0.22 && stats[13].max_shake < 0.15,
        "Adv14 brick wall false blockiness/shake: {:?}",
        stats[13]
    );
    // 15: 2.39:1 letterbox black bars -> no false underexposure, no false shake/ringing
    assert!(
        stats[14].mean_exp >= 0.65 && stats[14].max_shake < 0.15 && stats[14].mean_art < 0.20,
        "Adv15 letterbox 2.39:1 failed: {:?}",
        stats[14]
    );
    // 16: VFR / DVR duplicated frames during smooth pan -> no false shake or impact!
    assert!(
        stats[15].max_shake < 0.22 && stats[15].impacts == 0,
        "Adv16 VFR dup frames false shake: {:?}",
        stats[15]
    );
    // 17: Hand-over-lens dark blackout -> not RF signal_loss, not impact
    assert!(
        stats[16].mean_analog < 0.20 && stats[16].impacts == 0,
        "Adv17 lens blackout false RF/impact: {:?}",
        stats[16]
    );
    // 18: Smooth vertical tilt + intentional smooth Dutch roll -> real motion, zero shake, no impact
    assert!(
        stats[17].mean_motion >= 0.06 && stats[17].max_shake < 0.18 && stats[17].impacts == 0,
        "Adv18 smooth roll+tilt failed: {:?}",
        stats[17]
    );
    // 19: Fast crash/snap zoom on locked tripod -> zero shake/impact!
    assert!(
        stats[18].max_shake < 0.18 && stats[18].impacts == 0,
        "Adv19 fast crash-zoom false shake/impact: {:?}",
        stats[18]
    );
}

/// Round-4 Zoom Trajectory & Astra-Identified Edge-Case Suite (20s @ 24fps):
///   01 (0–5s):     Optical zoom-in (1.0x -> 2.1x) -> telephoto hold -> zoom-out (2.1x -> 1.0x)
///   02 (5–9s):     Zoom-in (1.0x -> 1.95x) WITH simultaneous handheld tremor (decoupled zoom + shake!)
///   03 (9–13s):    Pure ±18° smooth Dutch roll at constant 1.0x focal length (must NOT drift zoom!)
///   04 (13–16.5s): Vertical sunset gradient with 7-LSB horizontal contour banding (orientation-independent!)
///   05 (16.5–20s): Featureless blank sky / white fog (low confidence, ZERO fabricated RF loss/shake!)
#[test]
#[allow(clippy::too_many_lines, clippy::similar_names)]
fn zoom_trajectory_and_astra_edge_cases() {
    tapelib_media_gstreamer::init().unwrap();
    let (_tmp, dir) = output_dir();
    let mp4 = dir.join("zoom_and_astra_edge_cases.mp4");
    let json = dir.join("zoom_and_astra_edge_cases.json");

    let total_s = 20.0_f64;
    let total_frames = (total_s * FPS as f64).round() as usize;
    let landscape = WorldCanvas::landscape();

    encode_mp4(&mp4, total_frames, |f, buf| {
        let t = f as f32 / FPS as f32;
        if t < 5.0 {
            let zoom = if t < 1.6 {
                let s = smoothstep(t / 1.6);
                1.0 + 1.1 * s
            } else if t < 3.2 {
                2.1
            } else {
                let s = smoothstep((t - 3.2) / 1.6);
                2.1 - 1.1 * s
            };
            render_canvas(buf, &landscape, 0.0, 0.0, zoom, 0.0);
        } else if t < 9.0 {
            let lt = t - 5.0;
            let zoom = 1.0 + 0.95 * smoothstep(lt / 3.5);
            let tx = 14.0 * (lt * 19.0).sin() + 7.0 * (lt * 31.0).cos();
            let ty = 10.0 * (lt * 23.0).cos();
            let roll = 0.03 * (lt * 17.0).sin();
            render_canvas(buf, &landscape, tx, ty, zoom, roll);
        } else if t < 13.0 {
            let lt = t - 9.0;
            let roll = 0.31 * (lt * std::f32::consts::PI / 2.0).sin();
            render_canvas(buf, &landscape, 0.0, 0.0, 1.15, roll);
        } else if t < 16.5 {
            buf.u.fill(118);
            buf.v.fill(152);
            for py in 0..H {
                let raw = 58.0 + (py as f32 / H as f32) * 148.0;
                let banded = ((raw / 7.0).floor() * 7.0).clamp(24.0, 224.0) as u8;
                buf.y[py * W..(py + 1) * W].fill(banded);
            }
        } else {
            buf.u.fill(144);
            buf.v.fill(118);
            for py in 0..H {
                let val = (165.0 + (py as f32 / H as f32) * 18.0).clamp(150.0, 200.0) as u8;
                buf.y[py * W..(py + 1) * W].fill(val);
            }
        }
    });

    let doc = analyze_clip(&mp4, &json).expect("analyze zoom & astra edge cases");

    let z_start = stats_in_window(&doc, 0.1, 0.45);
    let z_hold = stats_in_window(&doc, 1.8, 3.0);
    let z_end = stats_in_window(&doc, 4.5, 4.9);
    let z_shake = stats_in_window(&doc, 5.4, 8.6);
    let pure_roll = stats_in_window(&doc, 9.4, 12.6);
    let v_band = stats_in_window(&doc, 13.4, 16.1);
    let fog = stats_in_window(&doc, 16.9, 19.6);

    println!("\n=== ZOOM TRAJECTORY & ASTRA EDGE-CASE SCORECARD (20s) ===");
    println!(
        "01_zoom_start(0.1-0.45)  | z={:.2}..{:.2}x rate={:.2}..{:.2} shkX={:.2}",
        z_start.zoom_min,
        z_start.zoom_max,
        z_start.zoom_rate_min,
        z_start.zoom_rate_max,
        z_start.max_shake
    );
    println!(
        "01_zoom_hold (1.8-3.0)   | z={:.2}..{:.2}x rate={:.2}..{:.2} shkX={:.2}",
        z_hold.zoom_min,
        z_hold.zoom_max,
        z_hold.zoom_rate_min,
        z_hold.zoom_rate_max,
        z_hold.max_shake
    );
    println!(
        "01_zoom_end  (4.5-4.9)   | z={:.2}..{:.2}x rate={:.2}..{:.2} shkX={:.2}",
        z_end.zoom_min, z_end.zoom_max, z_end.zoom_rate_min, z_end.zoom_rate_max, z_end.max_shake
    );
    println!(
        "02_zoom+shake(5.4-8.6)   | z={:.2}..{:.2}x rate={:.2}..{:.2} shkX={:.2}",
        z_shake.zoom_min,
        z_shake.zoom_max,
        z_shake.zoom_rate_min,
        z_shake.zoom_rate_max,
        z_shake.max_shake
    );
    println!(
        "03_pure_roll (9.4-12.6)  | z={:.2}..{:.2}x rate={:.2}..{:.2} shkX={:.2}",
        pure_roll.zoom_min,
        pure_roll.zoom_max,
        pure_roll.zoom_rate_min,
        pure_roll.zoom_rate_max,
        pure_roll.max_shake
    );
    println!(
        "04_vert_band (13.4-16.1) | dig={:.2} bnd={:.2} anlg={:.2}",
        v_band.mean_digital, v_band.mean_bnd, v_band.mean_analog
    );
    println!(
        "05_fog_sky   (16.9-19.6) | confSharp={:.2} confMot={:.2} anlg={:.2} shkX={:.2}",
        fog.mean_conf_sharp, fog.mean_conf_motion, fog.mean_analog, fog.max_shake
    );

    assert!(
        z_hold.zoom_max >= 1.65
            && z_start.zoom_min <= 1.25
            && z_end.zoom_min <= 1.30
            && z_hold.max_shake < 0.12,
        "01 zoom-in/hold/out tracking failed: start={z_start:?}, hold={z_hold:?}, end={z_end:?}"
    );
    assert!(
        z_shake.zoom_max / z_shake.zoom_min.max(0.5) >= 1.40 && z_shake.max_shake >= 0.40,
        "02 zoom+shake decoupling failed: {z_shake:?}"
    );
    let roll_span = pure_roll.zoom_max / pure_roll.zoom_min.max(0.5);
    assert!(
        roll_span <= 1.12 && pure_roll.max_shake < 0.15,
        "03 pure roll invented fake zoom drift (span={roll_span:.2}): {pure_roll:?}"
    );
    assert!(
        v_band.mean_bnd >= 0.40 && v_band.mean_digital >= 0.30,
        "04 vertical sunset banding missed: {v_band:?}"
    );
    assert!(
        fog.mean_conf_sharp < 0.25
            && fog.mean_conf_motion < 0.25
            && fog.mean_analog < 0.15
            && fog.max_shake < 0.10,
        "05 featureless fog/sky fabricated confidence or artifacts: {fog:?}"
    );
}
