//! Pure-Rust DSP estimators for `clip-quality` v3:
#![allow(
    clippy::many_single_char_names,
    clippy::similar_names,
    clippy::manual_midpoint,
    clippy::needless_range_loop,
    clippy::cast_precision_loss
)]
//!
//! 1. **Native-resolution artifact detection** (sampled directly on native `Y`/`U`/`V` patches
//!    before downscaling, preserving exact 8×8/16×16 DCT block grids and interlacing combing):
//!    - Analog family: diagonal Haar MAD RF snow (with low-frequency structure & directional
//!      coherence discriminators), selective 8-neighbor impulse detection, horizontal scanline
//!      tearing, native interlace combing, rolling static bands & full signal loss, plus I420
//!      chroma noise and relative color dropout.
//!    - Digital family: split-patch cross-validated periodic blockiness (`B ∈ {8, 16}`),
//!      macroblock collapse, edge-normal ringing, and low-texture banding.
//! 2. **Artifact-decoupled scene measurements** (operating on cleaned/masked 320px luma):
//!    - Multiscale noise-compensated structural focus (`s1=0.85`, `s2=1.65` scale ratio `E1/E2`),
//!      immune to white noise, RF snow, OSD glyphs, and contrast scaling.
//!    - Negotiated-range exposure (`16..235` limited vs `0..255` full) with 4×4 block-mean
//!      `P90 - P10` contrast (4× noise suppression) and impulse-rejected clipping.
//!    - 8×5 patch truncated offset-compensated block flow with zero-tie preference, uniqueness,
//!      forward-backward consistency, and 4-parameter similarity RANSAC (pan + tilt + zoom + roll).

use tapelib_core::analysis::ArtifactBreakdown;

/// Linear ramp `clamp((x - a) / (b - a), 0, 1)`.
#[inline]
#[must_use]
pub fn ramp(x: f32, a: f32, b: f32) -> f32 {
    if b <= a {
        return if x >= b { 1.0 } else { 0.0 };
    }
    ((x - a) / (b - a)).clamp(0.0, 1.0)
}

/// Borrowed native-resolution video frame (`Y` plane required; `U`/`V` optional for I420).
#[derive(Debug, Clone, Copy)]
pub struct NativeFrame<'a> {
    pub y: &'a [u8],
    pub y_stride: usize,
    pub w: usize,
    pub h: usize,
    pub u: Option<&'a [u8]>,
    pub v: Option<&'a [u8]>,
    pub uv_stride: usize,
    pub uv_w: usize,
    pub uv_h: usize,
    /// True when source luma uses broadcast/limited range (`16..=235`).
    pub limited_range: bool,
}

impl<'a> NativeFrame<'a> {
    #[must_use]
    pub fn from_gray(y: &'a [u8], w: usize, h: usize) -> Self {
        Self {
            y,
            y_stride: w,
            w,
            h,
            u: None,
            v: None,
            uv_stride: 0,
            uv_w: 0,
            uv_h: 0,
            limited_range: false,
        }
    }

    #[inline]
    fn y_at(&self, x: usize, y: usize) -> f32 {
        let raw = f32::from(self.y[y * self.y_stride + x]);
        if self.limited_range {
            ((raw - 16.0) * (255.0 / 219.0)).clamp(0.0, 255.0)
        } else {
            raw
        }
    }

    /// Detects pure-black vertical pillarbox (e.g. 4:3 analog FPV inside 16:9 720p) and
    /// horizontal letterbox (e.g. 2.39:1 cinemascope) matte bars, returning the active rectangle
    /// `(x0, y0, active_w, active_h)` aligned to 8px boundaries (preserving I420 2×2 chroma
    /// alignment AND native 8×8 DCT phase!).
    #[must_use]
    pub fn detect_active_rect(&self) -> (usize, usize, usize, usize) {
        let w = self.w;
        let h = self.h;
        if w < 64 || h < 48 || self.y.len() < h.saturating_sub(1) * self.y_stride + w {
            return (0, 0, w, h);
        }
        let step_y = (h / 48).max(2);
        let step_x = (w / 64).max(2);

        let col_is_black = |x: usize| -> bool {
            let mut exceed = 0usize;
            let mut total = 0usize;
            let mut y = 0;
            while y < h {
                if self.y_at(x, y) > 22.0 {
                    exceed += 1;
                }
                total += 1;
                y += step_y;
            }
            total > 0 && exceed * 100 < total * 2
        };

        let mut x0 = 0usize;
        while x0 + 8 < w / 2 && col_is_black(x0) {
            x0 += 2;
        }
        let mut x1 = w;
        while x1 > w / 2 + 8 && col_is_black(x1 - 1) {
            x1 -= 2;
        }
        // Only crop pillarbox when at least 4% matte bar exists and >= 40% active width remains.
        if (x0 * 25 < w && (w - x1) * 25 < w) || x1 <= x0 || (x1 - x0) * 10 < w * 4 {
            x0 = 0;
            x1 = w;
        } else {
            x0 = (x0 + 7) & !7;
            x1 = (x1 & !7).max(x0 + 32).min(w);
        }

        let row_is_black = |y: usize| -> bool {
            let mut exceed = 0usize;
            let mut total = 0usize;
            let mut x = x0;
            while x < x1 {
                if self.y_at(x, y) > 22.0 {
                    exceed += 1;
                }
                total += 1;
                x += step_x;
            }
            total > 0 && exceed * 100 < total * 2
        };

        let mut y0 = 0usize;
        while y0 + 8 < h / 2 && row_is_black(y0) {
            y0 += 2;
        }
        let mut y1 = h;
        while y1 > h / 2 + 8 && row_is_black(y1 - 1) {
            y1 -= 2;
        }
        if (y0 * 25 < h && (h - y1) * 25 < h) || y1 <= y0 || (y1 - y0) * 10 < h * 4 {
            y0 = 0;
            y1 = h;
        } else {
            y0 = (y0 + 7) & !7;
            y1 = (y1 & !7).max(y0 + 24).min(h);
        }

        (x0, y0, x1 - x0, y1 - y0)
    }

    /// Returns a zero-copy sub-rect view aligned to even pixel coordinates (safe for I420 chroma).
    #[must_use]
    pub fn crop_rect(&self, x0: usize, y0: usize, cw: usize, ch: usize) -> Self {
        let rx0 = (x0 & !1).min(self.w.saturating_sub(2));
        let ry0 = (y0 & !1).min(self.h.saturating_sub(2));
        let rw = (cw & !1).min(self.w - rx0);
        let rh = (ch & !1).min(self.h - ry0);
        if rw < 16 || rh < 16 || (rx0 == 0 && ry0 == 0 && rw == self.w && rh == self.h) {
            return *self;
        }
        let y_off = ry0 * self.y_stride + rx0;
        let y_slice = self.y.get(y_off..).unwrap_or(self.y);
        let (u_slice, v_slice, uv_w, uv_h) = match (self.u, self.v) {
            (Some(u), Some(v)) if self.uv_stride > 0 => {
                let cx0 = rx0 / 2;
                let cy0 = ry0 / 2;
                let cuw = (rw / 2).min(self.uv_w.saturating_sub(cx0));
                let cuh = (rh / 2).min(self.uv_h.saturating_sub(cy0));
                let uv_off = cy0 * self.uv_stride + cx0;
                if cuw >= 8 && cuh >= 8 && uv_off < u.len() && uv_off < v.len() {
                    (Some(&u[uv_off..]), Some(&v[uv_off..]), cuw, cuh)
                } else {
                    (None, None, 0, 0)
                }
            }
            _ => (None, None, 0, 0),
        };
        Self {
            y: y_slice,
            y_stride: self.y_stride,
            w: rw,
            h: rh,
            u: u_slice,
            v: v_slice,
            uv_stride: self.uv_stride,
            uv_w,
            uv_h,
            limited_range: self.limited_range,
        }
    }
}

/// Outputs of Stage A (artifact estimation + corruption masks) for one frame.
#[derive(Debug, Clone)]
pub struct ArtifactReport {
    pub artifacts: f32,
    pub analog: f32,
    pub digital: f32,
    pub detail: ArtifactBreakdown,
    /// Estimated baseline additive noise standard deviation in 8-bit luma units.
    pub noise_sigma: f32,
    /// Fraction of pixels/rows usable for underlying scene measurements (`0..=1`).
    pub valid_fraction: f32,
    /// Per-row corruption mask on the analysis-sized (`aw × ah`) luma buffer (`true` = corrupt).
    pub corrupt_rows: Vec<bool>,
    /// Cleaned analysis-sized (`aw × ah`) luma buffer (normalized to full `0..=255` with isolated
    /// impulses replaced by neighbor medians).
    pub clean_y: Vec<u8>,
    /// Observed 75th-percentile chroma magnitude (if I420 chroma was present), for tracking
    /// relative color dropout across frames without penalizing monochrome clips.
    pub chroma_p75: Option<f32>,
}

/// Computes all native-resolution analog + digital artifact scores and produces the cleaned,
/// normalized analysis-resolution luma buffer (`aw × ah`) + row corruption mask.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]
pub fn analyze_artifacts(
    frame: &NativeFrame<'_>,
    aw: usize,
    ah: usize,
    chroma_baseline: Option<f32>,
    osd_mask: &[bool],
) -> ArtifactReport {
    let w = frame.w;
    let h = frame.h;
    if w < 8
        || h < 8
        || aw < 8
        || ah < 8
        || frame.y.len() < h.saturating_sub(1) * frame.y_stride + w
    {
        return ArtifactReport {
            artifacts: 0.0,
            analog: 0.0,
            digital: 0.0,
            detail: ArtifactBreakdown::default(),
            noise_sigma: 0.0,
            valid_fraction: 0.0,
            corrupt_rows: vec![true; ah.max(1)],
            clean_y: vec![0; aw * ah],
            chroma_p75: None,
        };
    }

    // 1. Sample up to 16 spatially distributed native patches (64×64, or smaller on small frames)
    //    keeping exact coded coordinates `(x0, y0)` so `x % 8` matches true DCT block boundaries!
    let patches = native_patch_rects(w, h, 64, 4, 4);

    // 2. Native-resolution noise floor first (so ringing can separate real Gibbs lobes from RF snow),
    //    then native digital detectors (blockiness, macroblock collapse, ringing, banding),
    //    combing, and line-tear.
    let (sigma_native, snow_native, struct_frac_native) =
        measure_haar_noise_native(frame, &patches);
    let blockiness = measure_native_blockiness(frame, &patches);
    let macroblock_collapse = measure_macroblock_collapse(frame, &patches);
    let ringing = measure_ringing(frame, &patches, sigma_native);
    let banding = measure_banding(frame, &patches);
    let combing = measure_native_combing(frame, &patches);
    let (line_tear, torn_rows_native) = measure_line_tear(frame);

    // 3. Downsample native Y -> analysis-resolution (`aw × ah`) normalized full-range luma.
    let raw_y = downsample_luma_normalized(frame, aw, ah);

    // 4. Selective 8-neighbor impulse detection + replacement on `aw × ah` luma (ignoring OSD glyphs!).
    let (clean_y, impulse_frac, row_imp_frac) = detect_and_clean_impulses(&raw_y, aw, ah, osd_mask);
    let impulse = ramp(impulse_frac, 0.002, 0.045);

    // 5. Broadband RF snow & noise floor via diagonal Haar MAD + low-freq structure & coherence
    //    discriminators (evaluated on both native patches and `aw × ah` to resist scaling blur).
    let (sigma_ana, snow_ana, struct_frac_ana, row_noise_ana) =
        measure_haar_noise_grid(&raw_y, aw, ah);
    // Use the higher reliable sigma for snow detection; use analysis-grid sigma (`sigma_ana`)
    // directly for downstream noise subtraction at analysis resolution (`aw × ah`) so native 4K
    // independent noise doesn't over-subtract fine detail after box downsampling!
    let snow = snow_native.max(snow_ana);
    let noise_sigma = sigma_ana;
    // When native-resolution snow is severe (including upscaled 480i->720p CVBS static), don't
    // let downsampled grid coherence or OSD tiles hide full RF signal loss.
    let struct_frac = if snow_native >= 0.72 {
        struct_frac_native.min(struct_frac_ana)
    } else {
        struct_frac_native.max(struct_frac_ana)
    };

    // 6. Rolling static bands (per-row noise/impulse outliers + absolute floor) + torn rows.
    let mut corrupt_rows = vec![false; ah];
    for (ny, &torn) in torn_rows_native.iter().enumerate() {
        if torn {
            let ay = (ny * ah / h).min(ah - 1);
            corrupt_rows[ay] = true;
            if ay > 0 {
                corrupt_rows[ay - 1] = true;
            }
            if ay + 1 < ah {
                corrupt_rows[ay + 1] = true;
            }
        }
    }
    let static_band = detect_static_bands(&row_noise_ana, &row_imp_frac, &mut corrupt_rows);
    let corrupt_row_frac = corrupt_rows.iter().filter(|&&c| c).count() as f32 / ah.max(1) as f32;

    // 7. Full RF signal loss: requires widespread broadband noise/corruption AND collapse of
    //    coherent image structure (so flyable noisy analog FPV DVR stays measurable while pure
    //    dead-RF static snow — including 480i->720p upscaled HEVC DVR snow! — collapses cleanly).
    let signal_loss = if snow >= 0.72 && struct_frac < 0.34 {
        ramp(snow, 0.68, 0.88) * ramp(0.36 - struct_frac, 0.0, 0.16)
    } else if corrupt_row_frac >= 0.75 && (snow >= 0.50 || impulse >= 0.50 || line_tear >= 0.65) {
        ramp(corrupt_row_frac, 0.68, 0.92)
    } else {
        0.0
    };

    // 8. Optional I420 chroma noise, horizontal rainbow analog chroma bands, & relative color
    //    dropout (never penalizes genuine monochrome or clean desaturated Log profiles!).
    let rf_evidence = snow.max(line_tear).max(impulse);
    let mean_luma_est =
        raw_y.iter().map(|&v| f32::from(v)).sum::<f32>() / (raw_y.len().max(1) as f32 * 255.0);
    let (chroma_p75, chroma_noise, color_dropout) = measure_chroma_artifacts(
        frame,
        chroma_baseline,
        signal_loss,
        rf_evidence,
        mean_luma_est,
    );

    // Multi-cue analog corroboration: when two or more independent analog detectors fire on the
    // same frame (e.g. RF snow + line tear + colorburst dropout + static bands), boost severity
    // decisively without affecting clean footage (where all cues are ~0).
    let analog_cues = [
        snow,
        impulse,
        line_tear,
        combing,
        static_band,
        signal_loss,
        chroma_noise.unwrap_or(0.0) * 0.75,
        color_dropout.unwrap_or(0.0) * 0.85,
    ];
    let mut a_top1 = 0.0_f32;
    let mut a_top2 = 0.0_f32;
    for c in analog_cues {
        if c > a_top1 {
            a_top2 = a_top1;
            a_top1 = c;
        } else if c > a_top2 {
            a_top2 = c;
        }
    }
    let analog = (a_top1 + if a_top2 >= 0.15 { 0.30 * a_top2 } else { 0.0 }).clamp(0.0, 1.0);

    // When analog RF breakup is active on a frame, H.264/HEVC DVR encoders inevitably emit
    // secondary DCT block edges and ringing while trying to compress the analog static; attenuate
    // `digital` smoothly so hard analog breakup is not misattributed to digital compression.
    let digital_raw = blockiness
        .max(macroblock_collapse)
        .max(ringing * 0.70)
        .max(banding * 0.75)
        .clamp(0.0, 1.0);
    let digital = if analog >= 0.22 {
        (digital_raw * (1.0 - ramp(analog, 0.22, 0.55) * 0.80)).clamp(0.0, 1.0)
    } else {
        digital_raw
    };

    let artifacts = analog.max(digital).clamp(0.0, 1.0);
    let valid_fraction = ((1.0 - corrupt_row_frac) * (1.0 - signal_loss)).clamp(0.0, 1.0);

    ArtifactReport {
        artifacts,
        analog,
        digital,
        detail: ArtifactBreakdown {
            snow: Some(snow),
            impulse: Some(impulse),
            line_tear: Some(line_tear),
            combing: Some(combing),
            static_band: Some(static_band),
            signal_loss: Some(signal_loss),
            blockiness: Some(blockiness),
            macroblock_collapse: Some(macroblock_collapse),
            ringing: Some(ringing),
            banding: Some(banding),
            chroma_noise,
            color_dropout,
        },
        noise_sigma,
        valid_fraction,
        corrupt_rows,
        clean_y,
        chroma_p75,
    }
}

/// Distributed native-resolution patch rectangles `(x0, y0, pw, ph)` staying inside an 8% OSD border.
fn native_patch_rects(
    w: usize,
    h: usize,
    max_patch: usize,
    cols: usize,
    rows: usize,
) -> Vec<(usize, usize, usize, usize)> {
    let mx = if w >= 128 { w / 14 } else { 2 };
    let my = if h >= 96 { h / 14 } else { 2 };
    let avail_w = w.saturating_sub(2 * mx);
    let avail_h = h.saturating_sub(2 * my);
    if avail_w < 16 || avail_h < 16 {
        return vec![(0, 0, w, h)];
    }
    let pw = max_patch.min(avail_w / cols.max(1)).max(16).min(avail_w);
    let ph = max_patch.min(avail_h / rows.max(1)).max(16).min(avail_h);
    let mut out = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        let y0 = if rows > 1 && avail_h > ph {
            my + r * (avail_h - ph) / (rows - 1)
        } else {
            my
        };
        for c in 0..cols {
            let x0 = if cols > 1 && avail_w > pw {
                mx + c * (avail_w - pw) / (cols - 1)
            } else {
                mx
            };
            out.push((x0, y0, pw, ph));
        }
    }
    out
}

/// Fast integer box downsample from native `Y` into `aw × ah` normalized `0..=255` luma.
/// Uses `u32` accumulation with stride subsampling on large native frames (1080p/4K) and applies
/// limited-range normalization once per output pixel instead of once per input pixel.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn downsample_luma_normalized(frame: &NativeFrame<'_>, aw: usize, ah: usize) -> Vec<u8> {
    let mut out = vec![0u8; aw * ah];
    if frame.w == aw && frame.h == ah && !frame.limited_range && frame.y_stride == aw {
        out.copy_from_slice(&frame.y[..aw * ah]);
        return out;
    }
    let sx = (frame.w / aw).max(1);
    let sy = (frame.h / ah).max(1);
    let x_step = if sx >= 8 { 3 } else if sx >= 4 { 2 } else { 1 };
    let y_step = if sy >= 8 { 3 } else if sy >= 4 { 2 } else { 1 };
    for ay in 0..ah {
        let y0 = ay * frame.h / ah;
        let y1 = ((ay + 1) * frame.h / ah).max(y0 + 1).min(frame.h);
        let dst_row = ay * aw;
        for ax in 0..aw {
            let x0 = ax * frame.w / aw;
            let x1 = ((ax + 1) * frame.w / aw).max(x0 + 1).min(frame.w);
            let mut sum = 0u32;
            let mut cnt = 0u32;
            let mut y = y0;
            while y < y1 {
                let row = y * frame.y_stride;
                let mut x = x0;
                while x < x1 {
                    sum += u32::from(frame.y[row + x]);
                    cnt += 1;
                    x += x_step;
                }
                y += y_step;
            }
            let mean = sum as f32 / cnt.max(1) as f32;
            let norm = if frame.limited_range {
                ((mean - 16.0) * (255.0 / 219.0)).clamp(0.0, 255.0)
            } else {
                mean
            };
            out[dst_row + ax] = norm.round() as u8;
        }
    }
    out
}

/// Selective 8-neighbor impulse detector + median replacement (preserves genuine edges and OSD!).
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn detect_and_clean_impulses(
    gray: &[u8],
    w: usize,
    h: usize,
    osd_mask: &[bool],
) -> (Vec<u8>, f32, Vec<f32>) {
    let mut clean = gray.to_vec();
    let mut row_imp = vec![0.0_f32; h];
    if w < 4 || h < 4 {
        return (clean, 0.0, row_imp);
    }
    let mut total_imp = 0usize;
    let total_px = (w - 2) * (h - 2);
    for y in 1..(h - 1) {
        let r0 = (y - 1) * w;
        let r1 = y * w;
        let r2 = (y + 1) * w;
        let mut r_cnt = 0usize;
        for x in 1..(w - 1) {
            if osd_mask.get(r1 + x).copied().unwrap_or(false) {
                continue;
            }
            let center = i32::from(gray[r1 + x]);
            let mut nb = [
                i32::from(gray[r0 + x - 1]),
                i32::from(gray[r0 + x]),
                i32::from(gray[r0 + x + 1]),
                i32::from(gray[r1 + x - 1]),
                i32::from(gray[r1 + x + 1]),
                i32::from(gray[r2 + x - 1]),
                i32::from(gray[r2 + x]),
                i32::from(gray[r2 + x + 1]),
            ];
            nb.sort_unstable();
            let med = (nb[3] + nb[4]) / 2;
            let mut devs = [0i32; 8];
            for i in 0..8 {
                devs[i] = (nb[i] - med).abs();
            }
            devs.sort_unstable();
            let scale = (devs[3] + devs[4]) / 2;
            let thresh = 28.max(6 * scale);
            if (center - med).abs() > thresh {
                let tight = 8.max(2 * scale);
                let agreed = nb.iter().filter(|&&v| (v - med).abs() <= tight).count();
                if agreed >= 7 {
                    clean[r1 + x] = med.clamp(0, 255) as u8;
                    r_cnt += 1;
                    total_imp += 1;
                }
            }
        }
        row_imp[y] = r_cnt as f32 / (w - 2) as f32;
    }
    (clean, total_imp as f32 / total_px.max(1) as f32, row_imp)
}

/// Diagonal Haar MAD noise estimation + low-frequency structure & directional coherence
/// discriminators over native patches.
#[allow(clippy::cast_precision_loss)]
fn measure_haar_noise_native(
    frame: &NativeFrame<'_>,
    patches: &[(usize, usize, usize, usize)],
) -> (f32, f32, f32) {
    let mut tile_stats: Vec<(f32, f32, f32)> = Vec::with_capacity(patches.len());
    let mut haar_vals: Vec<f32> = Vec::with_capacity(1024);
    let mut haar2_vals: Vec<f32> = Vec::with_capacity(256);

    for &(x0, y0, pw, ph) in patches {
        if pw < 8 || ph < 8 {
            continue;
        }
        haar_vals.clear();
        let mut y = y0;
        while y + 1 < y0 + ph {
            let mut x = x0;
            while x + 1 < x0 + pw {
                let a = frame.y_at(x, y);
                let b = frame.y_at(x + 1, y);
                let c = frame.y_at(x, y + 1);
                let d = frame.y_at(x + 1, y + 1);
                haar_vals.push((a - b - c + d) * 0.5);
                x += 2;
            }
            y += 2;
        }
        if haar_vals.len() < 16 {
            continue;
        }
        let sig1 = mad_sigma(&mut haar_vals);
        let (grad_smooth, coherence) = patch_smooth_structure_native(frame, x0, y0, pw, ph);
        // Also measure 2×2 coarse diagonal Haar so upscaled analog CVBS RF snow (480i -> 720p/1080p
        // DVR where 1px snow is attenuated by the scaler, even with horizontal scanline streaks!)
        // is caught when the band-limited upscale peak (`sig2 > sig1 * 1.25`) is present.
        let mut sigma = sig1;
        if pw >= 16 && ph >= 16 && coherence < 0.55 {
            haar2_vals.clear();
            let mut y2 = y0;
            while y2 + 3 < y0 + ph {
                let mut x2 = x0;
                while x2 + 3 < x0 + pw {
                    let a = 0.25
                        * (frame.y_at(x2, y2)
                            + frame.y_at(x2 + 1, y2)
                            + frame.y_at(x2, y2 + 1)
                            + frame.y_at(x2 + 1, y2 + 1));
                    let b = 0.25
                        * (frame.y_at(x2 + 2, y2)
                            + frame.y_at(x2 + 3, y2)
                            + frame.y_at(x2 + 2, y2 + 1)
                            + frame.y_at(x2 + 3, y2 + 1));
                    let c = 0.25
                        * (frame.y_at(x2, y2 + 2)
                            + frame.y_at(x2 + 1, y2 + 2)
                            + frame.y_at(x2, y2 + 3)
                            + frame.y_at(x2 + 1, y2 + 3));
                    let d = 0.25
                        * (frame.y_at(x2 + 2, y2 + 2)
                            + frame.y_at(x2 + 3, y2 + 2)
                            + frame.y_at(x2 + 2, y2 + 3)
                            + frame.y_at(x2 + 3, y2 + 3));
                    haar2_vals.push((a - b - c + d) * 0.5);
                    x2 += 4;
                }
                y2 += 4;
            }
            if haar2_vals.len() >= 12 {
                let sig2 = mad_sigma(&mut haar2_vals);
                if sig2 > sig1 * 1.25 && grad_smooth < 1.65 * sig2 + 10.0 {
                    sigma = sig1.max(sig2 * 0.90);
                }
            }
        }
        tile_stats.push((sigma, grad_smooth, coherence));
    }

    summarize_noise_tiles(&tile_stats)
}

/// Same Haar noise & structure estimator on the analysis grid, also returning per-row high-pass
/// noise for rolling static-band detection.
#[allow(clippy::cast_precision_loss)]
fn measure_haar_noise_grid(gray: &[u8], w: usize, h: usize) -> (f32, f32, f32, Vec<f32>) {
    let mut row_noise = vec![0.0_f32; h];
    let mut row_buf: Vec<f32> = Vec::with_capacity(w / 2);
    for y in 0..h.saturating_sub(1) {
        row_buf.clear();
        let r0 = y * w;
        let r1 = (y + 1) * w;
        let mut x = 0;
        while x + 1 < w {
            let v =
                (f32::from(gray[r0 + x]) - f32::from(gray[r0 + x + 1]) - f32::from(gray[r1 + x])
                    + f32::from(gray[r1 + x + 1]))
                    * 0.5;
            row_buf.push(v);
            x += 2;
        }
        if row_buf.len() >= 8 {
            row_noise[y] = mad_sigma(&mut row_buf);
        }
    }
    if h >= 2 {
        row_noise[h - 1] = row_noise[h - 2];
    }

    let nf = NativeFrame::from_gray(gray, w, h);
    let patches = native_patch_rects(w, h, 48, 6, 4);
    let (sigma, snow, struct_frac) = measure_haar_noise_native(&nf, &patches);
    (sigma, snow, struct_frac, row_noise)
}

/// Distinguishes real broadband RF noise from sharp natural textures (grass, foliage, brick).
///
/// Key properties:
/// - True RF snow elevates the **noise floor across low-structure / isotropic tiles** (`sigma`
///   high while `grad_smooth` is low and directional coherence `C_t` is low).
/// - Crisp foliage / sharp grass has high `grad_smooth` AND stronger structure relative to `sigma`.
#[allow(clippy::cast_precision_loss)]
fn summarize_noise_tiles(stats: &[(f32, f32, f32)]) -> (f32, f32, f32) {
    if stats.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    // Tiles with strong smoothed gradients & non-trivial directional coherence count as real scene structure.
    let mut structured = 0usize;
    let mut low_struct_sigmas: Vec<f32> = Vec::new();
    let mut all_sigmas: Vec<f32> = Vec::with_capacity(stats.len());
    let mut isotropic_noise_sigmas: Vec<f32> = Vec::new();

    for &(sigma, grad_smooth, coh) in stats {
        all_sigmas.push(sigma);
        // For independent white noise `sigma`, 2×2-averaged Sobel magnitude is ≈ 0.35 * sigma.
        // Real scene edges exceed `1.35 * sigma + 5.0` with directional coherence!
        let excess_struct = grad_smooth - (0.85 * sigma);
        if excess_struct > 7.5 && coh > 0.25 {
            structured += 1;
        }
        if grad_smooth < 18.0 || coh < 0.28 {
            low_struct_sigmas.push(sigma);
        }
        if coh < 0.50 && grad_smooth < 1.30 * sigma + 8.0 {
            isotropic_noise_sigmas.push(sigma);
        }
    }

    all_sigmas.sort_by(f32::total_cmp);
    low_struct_sigmas.sort_by(f32::total_cmp);
    isotropic_noise_sigmas.sort_by(f32::total_cmp);

    let floor_sigma = if low_struct_sigmas.len() >= 3 {
        percentile_sorted(&low_struct_sigmas, 0.25)
    } else {
        percentile_sorted(&all_sigmas, 0.20)
    };
    let iso_sigma = if isotropic_noise_sigmas.len() >= 3 {
        percentile_sorted(&isotropic_noise_sigmas, 0.50)
    } else {
        floor_sigma
    };

    // If the entire frame is structured natural texture (e.g. crisp grass/bricks), `iso_sigma`
    // stays low and `structured` is high; attenuate false-positive snow on strongly coherent tiles.
    let struct_frac = structured as f32 / stats.len() as f32;
    let effective_sigma = if isotropic_noise_sigmas.len() * 3 >= stats.len() {
        floor_sigma.max(iso_sigma * 0.85)
    } else {
        floor_sigma * (1.0 - 0.55 * struct_frac)
    };
    let snow = ramp(effective_sigma, 4.5, 22.0);
    (floor_sigma, snow, struct_frac)
}

/// Computes smoothed low-frequency gradient magnitude and structure-tensor directional coherence
/// `C = (λ1 - λ2) / (λ1 + λ2 + ε)` on a 2×2-block-averaged view of one patch.
#[allow(clippy::cast_precision_loss)]
fn patch_smooth_structure_native(
    frame: &NativeFrame<'_>,
    x0: usize,
    y0: usize,
    pw: usize,
    ph: usize,
) -> (f32, f32) {
    let bw = pw / 2;
    let bh = ph / 2;
    if bw < 4 || bh < 4 {
        return (0.0, 0.0);
    }
    let mut b = vec![0.0_f32; bw * bh];
    for by in 0..bh {
        let ny = y0 + by * 2;
        for bx in 0..bw {
            let nx = x0 + bx * 2;
            b[by * bw + bx] = (frame.y_at(nx, ny)
                + frame.y_at(nx + 1, ny)
                + frame.y_at(nx, ny + 1)
                + frame.y_at(nx + 1, ny + 1))
                * 0.25;
        }
    }
    let mut jxx = 0.0_f64;
    let mut jyy = 0.0_f64;
    let mut jxy = 0.0_f64;
    let mut grad_sum = 0.0_f64;
    let mut cnt = 0usize;
    for y in 1..(bh - 1) {
        let r0 = (y - 1) * bw;
        let r1 = y * bw;
        let r2 = (y + 1) * bw;
        for x in 1..(bw - 1) {
            let gx = (-b[r0 + x - 1] + b[r0 + x + 1] - 2.0 * b[r1 + x - 1] + 2.0 * b[r1 + x + 1]
                - b[r2 + x - 1]
                + b[r2 + x + 1])
                * 0.25;
            let gy = (-b[r0 + x - 1] - 2.0 * b[r0 + x] - b[r0 + x + 1]
                + b[r2 + x - 1]
                + 2.0 * b[r2 + x]
                + b[r2 + x + 1])
                * 0.25;
            let gx64 = f64::from(gx);
            let gy64 = f64::from(gy);
            jxx += gx64 * gx64;
            jyy += gy64 * gy64;
            jxy += gx64 * gy64;
            grad_sum += gx64.hypot(gy64);
            cnt += 1;
        }
    }
    if cnt == 0 {
        return (0.0, 0.0);
    }
    let trace = jxx + jyy;
    let disc = ((jxx - jyy).powi(2) + 4.0 * jxy * jxy).sqrt();
    let coherence = if trace > 1e-3 {
        (disc / (trace + 1e-3)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    #[allow(clippy::cast_possible_truncation)]
    ((grad_sum / cnt as f64) as f32, coherence as f32)
}

/// Horizontal scanline tearing / sync displacement detector on native resolution.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]
fn measure_line_tear(frame: &NativeFrame<'_>) -> (f32, Vec<bool>) {
    let w = frame.w;
    let h = frame.h;
    let mut torn = vec![false; h];
    if w < 64 || h < 24 {
        return (0.0, torn);
    }

    let step_y = (h / 72).max(1);
    let step_x = (w / 96).max(2);
    let max_d = 16isize.min((w / 8) as isize);
    let x_lo = max_d as usize + (w / 14);
    let x_hi = w.saturating_sub(max_d as usize + (w / 14));
    if x_hi <= x_lo + 16 {
        return (0.0, torn);
    }
    let x_mid = (x_lo + x_hi) / 2;

    let mut sample_rows: Vec<(usize, isize, f32, bool)> = Vec::new();
    let mut y = 2;
    let mut costs = Vec::with_capacity((2 * max_d + 1) as usize);
    while y < h {
        costs.clear();
        let mut best_d = 0isize;
        let mut best_cost = f32::MAX;
        let mut zero_cost = 0.0_f32;
        for d in -max_d..=max_d {
            let cost = row_shift_cost(frame, y, y - 2, x_lo, x_hi, step_x, d);
            costs.push((d, cost));
            if d == 0 {
                zero_cost = cost;
            }
            if cost < best_cost {
                best_cost = cost;
                best_d = d;
            }
        }
        // Uniqueness check: genuine HSYNC tears shift a non-periodic scene so `best_d` is a sharp
        // unique global minimum, whereas periodic textures (swaying leaves, blinds, brick, waves)
        // have multiple nearly-equal minima separated by the texture period!
        let second_best_cost = costs
            .iter()
            .filter(|&&(d, _)| (d - best_d).abs() >= 3)
            .map(|&(_, c)| c)
            .fold(f32::MAX, f32::min);
        let unique_minimum = second_best_cost > best_cost * 1.18 + 1.5;
        let gain = if unique_minimum
            && zero_cost > 3.5
            && best_cost < 12.0
            && best_cost < zero_cost * 0.68
        {
            ((zero_cost - best_cost) / (zero_cost + 1.0)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        // Require horizontal agreement across both left and right halves AND that the shifted
        // alignment actually yields a clean match in both halves (rejects random edge collisions!).
        let halves_agree = if best_d.abs() >= 2 && gain > 0.25 {
            let c_l0 = row_shift_cost(frame, y, y - 2, x_lo, x_mid, step_x, 0);
            let c_ld = row_shift_cost(frame, y, y - 2, x_lo, x_mid, step_x, best_d);
            let c_r0 = row_shift_cost(frame, y, y - 2, x_mid, x_hi, step_x, 0);
            let c_rd = row_shift_cost(frame, y, y - 2, x_mid, x_hi, step_x, best_d);
            c_ld < c_l0 * 0.72 && c_rd < c_r0 * 0.72 && c_ld < 12.0 && c_rd < 12.0
        } else {
            false
        };
        sample_rows.push((y, best_d, gain, halves_agree));
        y += step_y;
    }

    let mut tear_scores: Vec<f32> = Vec::with_capacity(sample_rows.len());
    for i in 0..sample_rows.len() {
        let (ry, d_cur, gain, agrees) = sample_rows[i];
        if !agrees {
            tear_scores.push(0.0);
            continue;
        }
        let lo = i.saturating_sub(4);
        let hi = (i + 5).min(sample_rows.len());
        let mut win: Vec<isize> = sample_rows[lo..hi].iter().map(|r| r.1).collect();
        win.sort_unstable();
        let med_d = win[win.len() / 2];
        let jump = (d_cur - med_d).abs() as f32;
        let t_y = ramp(jump, 2.0, 10.0) * ramp(gain, 0.15, 0.50);
        if t_y >= 0.30 {
            let y_end = (ry + step_y).min(h);
            for slot in &mut torn[ry..y_end] {
                *slot = true;
            }
        }
        tear_scores.push(t_y);
    }

    if tear_scores.is_empty() {
        return (0.0, torn);
    }
    tear_scores.sort_by(f32::total_cmp);
    // Real analog HSYNC tears displace a contiguous band of scanlines, so the relative row shear
    // concentrates at the 2–4 boundary rows entering/exiting the tear band!
    let max_t = *tear_scores.last().unwrap_or(&0.0);
    let top_n = 4usize.min(tear_scores.len());
    let top_mean = tear_scores[tear_scores.len() - top_n..].iter().sum::<f32>() / top_n as f32;
    let combined = 0.60 * max_t + 0.40 * top_mean;
    (ramp(combined, 0.10, 0.70), torn)
}

#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
fn row_shift_cost(
    frame: &NativeFrame<'_>,
    y: usize,
    y_ref: usize,
    x_lo: usize,
    x_hi: usize,
    step_x: usize,
    d: isize,
) -> f32 {
    let mut sum = 0.0_f32;
    let mut cnt = 0u32;
    let mut x = x_lo;
    while x < x_hi {
        let xr = (x as isize - d) as usize;
        let diff = (frame.y_at(x, y) - frame.y_at(xr, y_ref)).abs().min(32.0);
        sum += diff;
        cnt += 1;
        x += step_x;
    }
    sum / cnt.max(1) as f32
}

/// Detects rolling horizontal static/interference bands on analysis-resolution rows and marks
/// them in `corrupt_rows`.
#[allow(clippy::cast_precision_loss)]
fn detect_static_bands(row_noise: &[f32], row_imp: &[f32], corrupt_rows: &mut [bool]) -> f32 {
    let h = row_noise.len();
    if h < 12 {
        return 0.0;
    }
    let mut sorted = row_noise.to_vec();
    let med = median_in_place(&mut sorted);
    let mut devs: Vec<f32> = row_noise.iter().map(|&v| (v - med).abs()).collect();
    let mad = (1.4826 * median_in_place(&mut devs)).max(1.5);

    let mut band_rows = 0usize;
    let mut band_peak_noise = 0.0_f32;
    let mut cur_run = 0usize;
    let mut cur_peak = 0.0_f32;
    let mut max_run = 0usize;
    for y in 0..h {
        let z = (row_noise[y] - med) / mad;
        let is_band = (z > 3.8 && row_noise[y] > 11.0) || row_imp[y] > 0.05;
        if is_band {
            cur_run += 1;
            cur_peak = cur_peak.max(row_noise[y]);
        } else {
            if cur_run >= 3 {
                let start = y - cur_run;
                for slot in &mut corrupt_rows[start..y] {
                    *slot = true;
                }
                band_rows += cur_run;
                band_peak_noise = band_peak_noise.max(cur_peak);
                max_run = max_run.max(cur_run);
            }
            cur_run = 0;
            cur_peak = 0.0;
        }
    }
    if cur_run >= 3 {
        let start = h - cur_run;
        for slot in &mut corrupt_rows[start..h] {
            *slot = true;
        }
        band_rows += cur_run;
        band_peak_noise = band_peak_noise.max(cur_peak);
        max_run = max_run.max(cur_run);
    }

    if max_run < 3 {
        return 0.0;
    }
    let frac = band_rows as f32 / h as f32;
    // Combine spatial coverage and peak interference energy so even a narrow (~5% height)
    // high-contrast rolling RF static bar registers clearly as an analog artifact.
    let height_score = ramp(frac, 0.03, 0.25);
    let intense_bar = ramp(frac, 0.02, 0.07) * ramp(band_peak_noise, 11.0, 26.0) * 0.85;
    height_score.max(intense_bar).clamp(0.0, 1.0)
}

/// Native-resolution interlacing combing detector (requires alternating vertical persistence).
#[allow(clippy::cast_precision_loss)]
fn measure_native_combing(
    frame: &NativeFrame<'_>,
    patches: &[(usize, usize, usize, usize)],
) -> f32 {
    let mut comb_hits = 0usize;
    let mut total = 0usize;
    for &(x0, y0, pw, ph) in patches {
        if pw < 8 || ph < 8 {
            continue;
        }
        for y in (y0 + 2)..(y0 + ph - 2) {
            for x in (x0 + 1)..(x0 + pw - 1) {
                total += 1;
                let ym1 = frame.y_at(x, y - 1);
                let y0v = frame.y_at(x, y);
                let yp1 = frame.y_at(x, y + 1);
                let a = y0v - ym1;
                let b = y0v - yp1;
                if a * b > 0.0 {
                    let min_ab = a.abs().min(b.abs());
                    if min_ab > 14.0 && (ym1 - yp1).abs() < 0.5 * min_ab {
                        // Confirm opposing-sign alternation AND same-field consistency on the next
                        // row (bright-dark-bright-dark) so crisp horizontal lines or OSD text
                        // never falsely trigger combing!
                        let yp2 = frame.y_at(x, y + 2);
                        let a2 = yp1 - y0v;
                        let b2 = yp1 - yp2;
                        if a2 * b2 > 0.0
                            && a * a2 < 0.0
                            && a2.abs().min(b2.abs()) > 12.0
                            && (y0v - yp2).abs() < 0.5 * a2.abs().min(b2.abs())
                        {
                            comb_hits += 1;
                        }
                    }
                }
            }
        }
    }
    if total == 0 {
        return 0.0;
    }
    ramp(comb_hits as f32 / total as f32, 0.006, 0.08)
}

/// Split-patch cross-validated native-resolution periodic blockiness (`B ∈ {8, 16}`).
///
/// Estimates the winning grid phase `p*` on half the patches and evaluates excess boundary energy
/// on the disjoint other half (and vice versa), completely eliminating random-noise phase bias!
#[allow(clippy::cast_precision_loss)]
fn measure_native_blockiness(
    frame: &NativeFrame<'_>,
    patches: &[(usize, usize, usize, usize)],
) -> f32 {
    if patches.len() < 2 {
        return 0.0;
    }
    let mut best_score = 0.0_f32;
    for &block in &[8usize, 16usize] {
        let mut h_even_sum = vec![0.0_f64; block];
        let mut h_even_cnt = vec![0u64; block];
        let mut h_odd_sum = vec![0.0_f64; block];
        let mut h_odd_cnt = vec![0u64; block];

        let mut v_even_sum = vec![0.0_f64; block];
        let mut v_even_cnt = vec![0u64; block];
        let mut v_odd_sum = vec![0.0_f64; block];
        let mut v_odd_cnt = vec![0u64; block];

        for (pi, &(x0, y0, pw, ph)) in patches.iter().enumerate() {
            if pw < block + 4 || ph < block + 4 {
                continue;
            }
            let (h_sum, h_cnt, v_sum, v_cnt) = if pi % 2 == 0 {
                (
                    &mut h_even_sum,
                    &mut h_even_cnt,
                    &mut v_even_sum,
                    &mut v_even_cnt,
                )
            } else {
                (
                    &mut h_odd_sum,
                    &mut h_odd_cnt,
                    &mut v_odd_sum,
                    &mut v_odd_cnt,
                )
            };

            // Horizontal boundary excess along x (exclude strong natural scene edges `g0 > 28`
            // and cap excess at 10 so one architectural wall/window edge never mimics an 8×8 grid!).
            for y in (y0 + 1)..(y0 + ph - 1) {
                for x in (x0 + 2)..(x0 + pw - 2) {
                    let gm1 = (frame.y_at(x - 1, y) - frame.y_at(x - 2, y)).abs();
                    let g0 = (frame.y_at(x, y) - frame.y_at(x - 1, y)).abs();
                    let gp1 = (frame.y_at(x + 1, y) - frame.y_at(x, y)).abs();
                    let ex = if g0 <= 28.0 && gm1 <= 14.0 && gp1 <= 14.0 {
                        (g0 - 0.5 * (gm1 + gp1)).clamp(0.0, 10.0)
                    } else {
                        0.0
                    };
                    let phase = x % block;
                    h_sum[phase] += f64::from(ex);
                    h_cnt[phase] += 1;
                }
            }
            // Vertical boundary excess along y
            for y in (y0 + 2)..(y0 + ph - 2) {
                for x in (x0 + 1)..(x0 + pw - 1) {
                    let gm1 = (frame.y_at(x, y - 1) - frame.y_at(x, y - 2)).abs();
                    let g0 = (frame.y_at(x, y) - frame.y_at(x, y - 1)).abs();
                    let gp1 = (frame.y_at(x, y + 1) - frame.y_at(x, y)).abs();
                    let ex = if g0 <= 28.0 && gm1 <= 14.0 && gp1 <= 14.0 {
                        (g0 - 0.5 * (gm1 + gp1)).clamp(0.0, 10.0)
                    } else {
                        0.0
                    };
                    let phase = y % block;
                    v_sum[phase] += f64::from(ex);
                    v_cnt[phase] += 1;
                }
            }
        }

        let sh = cross_validated_phase_score(&h_even_sum, &h_even_cnt, &h_odd_sum, &h_odd_cnt);
        let sv = cross_validated_phase_score(&v_even_sum, &v_even_cnt, &v_odd_sum, &v_odd_cnt);
        // Require at least mild support in both axes for true 2D DCT blockiness (rejects 1D fences/blinds!).
        let combined = if sh > 0.05 && sv > 0.05 {
            0.5 * (sh + sv) + 0.35 * sh.min(sv)
        } else {
            sh.min(sv)
        };
        best_score = best_score.max(combined);
    }
    ramp(best_score, 0.14, 0.85)
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn cross_validated_phase_score(a_sum: &[f64], a_cnt: &[u64], b_sum: &[f64], b_cnt: &[u64]) -> f32 {
    let n = a_sum.len();
    if n < 4 {
        return 0.0;
    }
    let mean_vec = |sums: &[f64], cnts: &[u64]| -> Vec<f32> {
        sums.iter()
            .zip(cnts.iter())
            .map(|(&s, &c)| if c > 0 { (s / c as f64) as f32 } else { 0.0 })
            .collect()
    };
    let ma = mean_vec(a_sum, a_cnt);
    let mb = mean_vec(b_sum, b_cnt);

    let eval_dir = |train: &[f32], test: &[f32]| -> f32 {
        let (p_star, _) = train
            .iter()
            .enumerate()
            .max_by(|(_, x), (_, y)| x.total_cmp(y))
            .unwrap_or((0, &0.0));
        let mut sorted = test.to_vec();
        let med = median_in_place(&mut sorted);
        let diff = (test[p_star] - med).max(0.0);
        if diff < 0.75 {
            return 0.0;
        }
        diff / (med + 2.0)
    };

    0.5 * (eval_dir(&ma, &mb) + eval_dir(&mb, &ma))
}

/// Detects flat quantized 8×8 macroblocks separated by abrupt grid-aligned steps.
#[allow(clippy::cast_precision_loss)]
fn measure_macroblock_collapse(
    frame: &NativeFrame<'_>,
    patches: &[(usize, usize, usize, usize)],
) -> f32 {
    let mut collapsed = 0usize;
    let mut total_blocks = 0usize;
    for &(x0, y0, pw, ph) in patches {
        let bx0 = (x0 + 7) & !7;
        let by0 = (y0 + 7) & !7;
        let mut by = by0;
        while by + 8 < y0 + ph && by > 0 {
            let mut bx = bx0;
            while bx + 8 < x0 + pw && bx > 0 {
                total_blocks += 1;
                let mut int_grad = 0.0_f32;
                let mut int_cnt = 0u32;
                for y in (by + 1)..(by + 7) {
                    for x in (bx + 1)..(bx + 7) {
                        int_grad += (frame.y_at(x, y) - frame.y_at(x - 1, y)).abs()
                            + (frame.y_at(x, y) - frame.y_at(x, y - 1)).abs();
                        int_cnt += 2;
                    }
                }
                let mut bnd_grad = 0.0_f32;
                for i in 0..8 {
                    bnd_grad += (frame.y_at(bx, by + i) - frame.y_at(bx - 1, by + i)).abs();
                    bnd_grad += (frame.y_at(bx + i, by) - frame.y_at(bx + i, by - 1)).abs();
                }
                let m_int = int_grad / int_cnt.max(1) as f32;
                let m_bnd = bnd_grad / 16.0;
                if m_int < 1.2 && m_bnd > 7.5 && (m_bnd / (m_int + 1.5)) > 3.2 {
                    collapsed += 1;
                }
                bx += 8;
            }
            by += 8;
        }
    }
    if total_blocks == 0 {
        return 0.0;
    }
    ramp(collapsed as f32 / total_blocks as f32, 0.03, 0.30)
}

/// Lightweight ringing overshoot detector around strong edges bordering smooth flanks in native
/// patches (requiring flat far flanks, decaying lobe amplitude bounded below 42% of the step so
/// thin natural stripes/trunks never trigger false ringing, and subtracting the native noise floor
/// so analog RF snow never bleeds into digital ringing).
#[allow(clippy::cast_precision_loss)]
fn measure_ringing(
    frame: &NativeFrame<'_>,
    patches: &[(usize, usize, usize, usize)],
    sigma_native: f32,
) -> f32 {
    let noise_floor = (sigma_native * 2.5).max(2.0);
    let mut ring_sum = 0.0_f32;
    let mut edge_cnt = 0usize;
    for &(x0, y0, pw, ph) in patches {
        if pw < 18 || ph < 8 {
            continue;
        }
        let mut y = y0 + 2;
        while y < y0 + ph - 2 {
            let mut x = x0 + 6;
            while x < x0 + pw - 6 {
                let left = frame.y_at(x - 1, y);
                let right = frame.y_at(x + 1, y);
                let step = right - left;
                let step_abs = step.abs();
                if step_abs > 38.0 {
                    let l4 = frame.y_at(x - 4, y);
                    let l5 = frame.y_at(x - 5, y);
                    let l6 = frame.y_at(x - 6, y);
                    let r4 = frame.y_at(x + 4, y);
                    let r5 = frame.y_at(x + 5, y);
                    let r6 = frame.y_at(x + 6, y);
                    // Require at least one smooth/flat far flank so Gibbs overshoot is measured
                    // against a uniform region rather than periodic natural textures (trees/waves).
                    let left_flat = (l4 - l5).abs() <= 4.0 && (l5 - l6).abs() <= 4.0;
                    let right_flat = (r4 - r5).abs() <= 4.0 && (r5 - r6).abs() <= 4.0;
                    if left_flat || right_flat {
                        let l_far = 0.5 * (l4 + l5);
                        let r_far = 0.5 * (r4 + r5);
                        let l_near = frame.y_at(x - 2, y);
                        let l3 = frame.y_at(x - 3, y);
                        let r_near = frame.y_at(x + 2, y);
                        let r3 = frame.y_at(x + 3, y);
                        let sign = step.signum();

                        let under = if left_flat {
                            let u_raw = ((l_far - l_near) * sign).max(0.0);
                            let u3 = ((l_far - l3) * sign).max(0.0);
                            // True Gibbs undershoot is bounded (< 42% of step) and decays outward
                            // from ±2 to ±3; larger values are thin dark/bright objects, not ringing.
                            if u_raw <= 0.42 * step_abs && u3 <= u_raw + 1.5 {
                                (u_raw - noise_floor).max(0.0)
                            } else {
                                0.0
                            }
                        } else {
                            0.0
                        };
                        let over = if right_flat {
                            let o_raw = ((r_near - r_far) * sign).max(0.0);
                            let o3 = ((r3 - r_far) * sign).max(0.0);
                            if o_raw <= 0.42 * step_abs && o3 <= o_raw + 1.5 {
                                (o_raw - noise_floor).max(0.0)
                            } else {
                                0.0
                            }
                        } else {
                            0.0
                        };
                        let denom = if left_flat && right_flat { 1.0 } else { 0.5 };
                        let lobe = (under + over) / ((step_abs + 4.0) * denom);
                        if under.max(over) >= 5.5 {
                            ring_sum += ramp(lobe, 0.18, 0.42);
                        }
                        edge_cnt += 1;
                        x += 4;
                    }
                }
                x += 2;
            }
            y += 3;
        }
    }
    if edge_cnt < 8 {
        return 0.0;
    }
    (ring_sum / edge_cnt as f32).clamp(0.0, 1.0)
}

/// Orientation-independent shallow-gradient quantization banding detector on low-texture native
/// patches (checks BOTH horizontal and vertical raw 8-bit integer luma steps so vertical sunset
/// gradients with horizontal contour bands and horizontal sky gradients are caught equally well).
///
/// Skips clipped shadow / highlight pixels (`<= 18` or `>= 233`) so blown skies don't mimic
/// banding plateaus. True quantization banding exhibits wide midtone flat plateaus (`d == 0`)
/// broken by multi-LSB stair steps (`2..=14`) dominating over smooth single-LSB (`d == 1`) steps.
#[allow(clippy::cast_precision_loss)]
fn measure_banding(frame: &NativeFrame<'_>, patches: &[(usize, usize, usize, usize)]) -> f32 {
    let check_axis =
        |flat: usize, smooth1: usize, coarse: usize, large: usize, total: usize| -> (bool, bool) {
            if total < 48 {
                return (false, false);
            }
            let flat_f = flat as f32 / total as f32;
            let coarse_f = coarse as f32 / total as f32;
            let large_f = large as f32 / total as f32;
            let elig = large_f < 0.03 && flat_f > 0.55 && flat_f < 0.99;
            let banded = elig && flat_f > 0.72 && coarse_f >= 0.022 && coarse > smooth1 * 2;
            (elig, banded)
        };

    let mut band_patches = 0usize;
    let mut eligible = 0usize;
    for &(x0, y0, pw, ph) in patches {
        if pw < 16 || ph < 16 {
            continue;
        }
        // Horizontal pass (catches vertical contour bands across horizontal gradients).
        let (mut h_flat, mut h_s1, mut h_coarse, mut h_large, mut h_tot) = (0, 0, 0, 0, 0);
        let mut y = y0 + 1;
        while y < y0 + ph - 1 {
            let row = y * frame.y_stride;
            for x in (x0 + 1)..(x0 + pw - 1) {
                let p_cur = frame.y[row + x];
                let p_prev = frame.y[row + x - 1];
                if p_cur <= 18 || p_cur >= 233 || p_prev <= 18 || p_prev >= 233 {
                    continue;
                }
                let d_raw = p_cur.abs_diff(p_prev);
                h_tot += 1;
                if d_raw == 0 {
                    h_flat += 1;
                } else if d_raw == 1 {
                    h_s1 += 1;
                } else if (3..=14).contains(&d_raw) {
                    h_coarse += 1;
                } else if d_raw > 14 {
                    h_large += 1;
                }
            }
            y += 2;
        }

        // Vertical pass (catches horizontal contour bands across vertical sunset/sky gradients).
        let (mut v_flat, mut v_s1, mut v_coarse, mut v_large, mut v_tot) = (0, 0, 0, 0, 0);
        let mut x = x0 + 1;
        while x < x0 + pw - 1 {
            for yy in (y0 + 1)..(y0 + ph - 1) {
                let p_cur = frame.y[yy * frame.y_stride + x];
                let p_prev = frame.y[(yy - 1) * frame.y_stride + x];
                if p_cur <= 18 || p_cur >= 233 || p_prev <= 18 || p_prev >= 233 {
                    continue;
                }
                let d_raw = p_cur.abs_diff(p_prev);
                v_tot += 1;
                if d_raw == 0 {
                    v_flat += 1;
                } else if d_raw == 1 {
                    v_s1 += 1;
                } else if (3..=14).contains(&d_raw) {
                    v_coarse += 1;
                } else if d_raw > 14 {
                    v_large += 1;
                }
            }
            x += 2;
        }

        let (h_el, h_bn) = check_axis(h_flat, h_s1, h_coarse, h_large, h_tot);
        let (v_el, v_bn) = check_axis(v_flat, v_s1, v_coarse, v_large, v_tot);
        if h_el || v_el {
            eligible += 1;
            if h_bn || v_bn {
                band_patches += 1;
            }
        }
    }
    if eligible < 2 {
        return 0.0;
    }
    ramp(band_patches as f32 / eligible as f32, 0.25, 0.85)
}

/// Optional I420 chroma noise, horizontal NTSC/PAL rainbow chroma-band interference, & relative
/// colorburst-dropout estimator.
#[allow(clippy::cast_precision_loss)]
fn measure_chroma_artifacts(
    frame: &NativeFrame<'_>,
    chroma_baseline: Option<f32>,
    signal_loss: f32,
    rf_evidence: f32,
    mean_luma: f32,
) -> (Option<f32>, Option<f32>, Option<f32>) {
    let (Some(u), Some(v)) = (frame.u, frame.v) else {
        return (None, None, None);
    };
    let cw = frame.uv_w;
    let ch = frame.uv_h;
    if cw < 8
        || ch < 8
        || u.len() < (ch - 1) * frame.uv_stride + cw
        || v.len() < (ch - 1) * frame.uv_stride + cw
    {
        return (None, None, None);
    }

    let step_x = (cw / 48).max(1);
    let step_y = (ch / 32).max(1);
    let mut mags: Vec<f32> = Vec::with_capacity(48 * 32);
    let mut y = 0;
    while y < ch {
        let mut x = 0;
        while x < cw {
            let du = f32::from(u[y * frame.uv_stride + x]) - 128.0;
            let dv = f32::from(v[y * frame.uv_stride + x]) - 128.0;
            mags.push(du.hypot(dv));
            x += step_x;
        }
        y += step_y;
    }
    if mags.is_empty() {
        return (None, None, None);
    }
    mags.sort_by(f32::total_cmp);
    let p75 = percentile_sorted(&mags, 0.75);
    let p95 = percentile_sorted(&mags, 0.95);

    // Diagonal Haar MAD on U & V planes for pixel-level chroma noise.
    let mut c_haar: Vec<f32> = Vec::with_capacity(512);
    let mut cy = 0;
    while cy + 1 < ch {
        let mut cx = 0;
        while cx + 1 < cw {
            let idx00 = cy * frame.uv_stride + cx;
            let idx10 = idx00 + 1;
            let idx01 = (cy + 1) * frame.uv_stride + cx;
            let idx11 = idx01 + 1;
            let hu = (f32::from(u[idx00]) - f32::from(u[idx10]) - f32::from(u[idx01])
                + f32::from(u[idx11]))
                * 0.5;
            let hv = (f32::from(v[idx00]) - f32::from(v[idx10]) - f32::from(v[idx01])
                + f32::from(v[idx11]))
                * 0.5;
            c_haar.push(hu);
            c_haar.push(hv);
            cx += (step_x * 2).max(2);
        }
        cy += (step_y * 2).max(2);
    }
    let c_sigma = if c_haar.len() >= 16 {
        mad_sigma(&mut c_haar)
    } else {
        0.0
    };
    let c_noise_haar = ramp(c_sigma, 3.0, 14.0);

    // Horizontal rainbow / NTSC-PAL phase-unlock chroma bands:
    // Detect rows where vertical chroma jump `max(|ΔU|, |ΔV|) >= 12` occurs on luma-smooth pixels
    // (`|ΔY| <= 16`). Natural object edges shift luma & chroma together; analog phase-unlock
    // rainbow lines & neon bursts jump violently in chroma across smooth walls/ceilings!
    let mut row_glitch_rows = 0usize;
    let mut total_c_rows = 0usize;
    let mut row_p75_jumps: Vec<f32> = Vec::with_capacity(ch / step_y.max(1) + 1);
    let mut row_buf: Vec<f32> = Vec::with_capacity(48);
    let mut ry = 1;
    while ry < ch {
        let ly = (ry * 2).min(frame.h.saturating_sub(1));
        let ly_prev = ((ry - 1) * 2).min(frame.h.saturating_sub(1));
        row_buf.clear();
        let mut glitch_px = 0usize;
        let mut row_px = 0usize;
        let mut rx = 0;
        while rx < cw {
            let lx = (rx * 2).min(frame.w.saturating_sub(1));
            let y_vj = (frame.y_at(lx, ly) - frame.y_at(lx, ly_prev)).abs();
            let idx = ry * frame.uv_stride + rx;
            let pidx = (ry - 1) * frame.uv_stride + rx;
            let du = (f32::from(u[idx]) - f32::from(u[pidx])).abs();
            let dv = (f32::from(v[idx]) - f32::from(v[pidx])).abs();
            let c_vj = du.max(dv);
            if y_vj <= 16.0 {
                row_buf.push(c_vj);
                if c_vj >= 12.0 {
                    glitch_px += 1;
                }
            }
            row_px += 1;
            rx += step_x;
        }
        if row_px >= 8 {
            total_c_rows += 1;
            if glitch_px * 100 >= row_px * 16 {
                row_glitch_rows += 1;
            }
            if row_buf.len() >= 6 {
                row_buf.sort_by(f32::total_cmp);
                row_p75_jumps.push(percentile_sorted(&row_buf, 0.75));
            }
        }
        ry += step_y.max(1);
    }
    let c_band = if total_c_rows >= 4 && !row_p75_jumps.is_empty() {
        let glitch_frac = row_glitch_rows as f32 / total_c_rows as f32;
        row_p75_jumps.sort_by(f32::total_cmp);
        let peak_row_j = percentile_sorted(&row_p75_jumps, 0.95);
        ramp(glitch_frac, 0.04, 0.28)
            .max(ramp(peak_row_j, 10.0, 26.0) * ramp(glitch_frac, 0.015, 0.08))
            .clamp(0.0, 1.0)
    } else {
        0.0
    };

    let c_noise = c_noise_haar.max(c_band);
    let chroma_noise = Some(c_noise);

    // Relative color dropout:
    // 1. Partial desaturation requires concurrent analog RF evidence (`rf_gate`).
    // 2. Sudden total NTSC/PAL colorburst loss (clip has strong verified color `base >= 16.0`
    //    and drops cleanly to pure B&W `p75 < 3.5 && p95 < 8.5` at normal midtone exposure)
    //    registers directly even if upscaled luma snow is low!
    let rf_gate = ramp(rf_evidence.max(c_noise), 0.12, 0.35);
    let midtone_ok = (0.14..=0.86).contains(&mean_luma);
    let color_dropout = chroma_baseline.and_then(|base| {
        if base > 12.0 && signal_loss < 0.65 {
            let drop_ratio = (1.0 - p75 / (base + 1.0)).clamp(0.0, 1.0);
            let rf_drop = if rf_gate > 0.0 {
                (ramp(drop_ratio, 0.55, 0.90) * rf_gate).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let burst_loss = if base >= 22.0 && midtone_ok && p75 < 2.4 && p95 < 5.5 {
                ramp(drop_ratio, 0.78, 0.94)
            } else {
                0.0
            };
            let combined = rf_drop.max(burst_loss);
            if combined > 0.0 { Some(combined) } else { None }
        } else {
            None
        }
    });

    (Some(p75), chroma_noise, color_dropout)
}

// ── Stage B1: Multiscale Noise-Compensated Structural Focus ──────────────────────────────────

/// Multiscale structural focus (`0..=1`) + focus confidence (`0..=1`).
///
/// Computes noise-subtracted Sobel gradient energy at two Gaussian smoothing scales:
/// - `G1` (`3-tap [1,2,1]/4`, `σ ≈ 0.85 px`)
/// - `G2` (`5-tap [1,4,6,4,1]/16`, `σ ≈ 1.65 px`)
///
/// Because both energies subtract exact analytical white-noise expectation `σ_n² · ||K_s||₂²`
/// and focus is measured by the scale response ratio `R = sqrt(E1 / E2)`, white/RF noise cannot
/// inflate focus AND pure snow / flat walls drop `conf_sharpness` to `0.0`!
#[allow(clippy::cast_precision_loss)]
pub fn measure_structural_focus(
    clean_y: &[u8],
    w: usize,
    h: usize,
    corrupt_rows: &[bool],
    osd_mask: &[bool],
    noise_sigma: f32,
    signal_loss: f32,
) -> (f32, f32) {
    if w < 12 || h < 12 || signal_loss >= 0.85 {
        return (0.0, 0.0);
    }
    // 2:1 octave Gaussian scales:
    // - `g1`: 3-tap binomial `[1,2,1]/4` (σ₁ = √0.5 ≈ 0.71 px)
    // - `g2`: two passes of 5-tap binomial `[1,4,6,4,1]/16` (σ₂ = √2.0 ≈ 1.41 px)
    let g1 = blur_separable_3(clean_y, w, h);
    let g2_half = blur_separable_5(clean_y, w, h);
    let g2 = blur_separable_5_f32(&g2_half, w, h);

    // Exact analytical 2D combined squared norms `||Sx/4 * G||_2^2 + ||Sy/4 * G||_2^2`
    // (1400/4096 = 0.341797 for G1; 0.052287 for G2) with a modest 1.15× margin for residual
    // resampling correlation:
    let k1_norm_sq: f32 = 0.341_797 * 1.15;
    let k2_norm_sq: f32 = 0.052_287 * 1.15;
    let sigma_sq = noise_sigma * noise_sigma;
    let noise_e1 = sigma_sq * k1_norm_sq;
    let noise_e2 = sigma_sq * k2_norm_sq;

    let mx = if w >= 64 { w / 12 } else { 2 };
    let my = if h >= 48 { h / 12 } else { 2 };
    let x_start = mx.max(2);
    let x_end = (w - mx).min(w - 2);
    let y_start = my.max(2);
    let y_end = (h - my).min(h - 2);
    if x_end <= x_start + 4 || y_end <= y_start + 4 {
        return (0.0, 0.0);
    }

    let cols = if x_end - x_start >= 48 { 6 } else { 2 };
    let rows = if y_end - y_start >= 32 { 4 } else { 2 };
    let mut valid_scores: Vec<f32> = Vec::with_capacity(cols * rows);
    let mut uncorrupted_tiles = 0usize;

    for r in 0..rows {
        let ty0 = y_start + r * (y_end - y_start) / rows;
        let ty1 = y_start + (r + 1) * (y_end - y_start) / rows;
        for c in 0..cols {
            let tx0 = x_start + c * (x_end - x_start) / cols;
            let tx1 = x_start + (c + 1) * (x_end - x_start) / cols;
            let mut e1_sum = 0.0_f64;
            let mut e2_sum = 0.0_f64;
            let mut cnt = 0usize;
            let mut total_px = 0usize;

            for y in ty0..ty1 {
                if corrupt_rows.get(y).copied().unwrap_or(false) {
                    continue;
                }
                let r0 = (y - 1) * w;
                let r1 = y * w;
                let r2 = (y + 1) * w;
                for x in tx0..tx1 {
                    total_px += 1;
                    if osd_mask.get(r1 + x).copied().unwrap_or(false) {
                        continue;
                    }
                    let gx1 = (-g1[r0 + x - 1] + g1[r0 + x + 1] - 2.0 * g1[r1 + x - 1]
                        + 2.0 * g1[r1 + x + 1]
                        - g1[r2 + x - 1]
                        + g1[r2 + x + 1])
                        * 0.25;
                    let gy1 = (-g1[r0 + x - 1] - 2.0 * g1[r0 + x] - g1[r0 + x + 1]
                        + g1[r2 + x - 1]
                        + 2.0 * g1[r2 + x]
                        + g1[r2 + x + 1])
                        * 0.25;
                    let gx2 = (-g2[r0 + x - 1] + g2[r0 + x + 1] - 2.0 * g2[r1 + x - 1]
                        + 2.0 * g2[r1 + x + 1]
                        - g2[r2 + x - 1]
                        + g2[r2 + x + 1])
                        * 0.25;
                    let gy2 = (-g2[r0 + x - 1] - 2.0 * g2[r0 + x] - g2[r0 + x + 1]
                        + g2[r2 + x - 1]
                        + 2.0 * g2[r2 + x]
                        + g2[r2 + x + 1])
                        * 0.25;
                    e1_sum += f64::from(gx1 * gx1 + gy1 * gy1);
                    e2_sum += f64::from(gx2 * gx2 + gy2 * gy2);
                    cnt += 1;
                }
            }
            if cnt * 2 < total_px.max(1) || cnt < 16 {
                continue;
            }
            uncorrupted_tiles += 1;
            #[allow(clippy::cast_possible_truncation)]
            let e1_raw = (e1_sum / cnt as f64) as f32;
            #[allow(clippy::cast_possible_truncation)]
            let e2_raw = (e2_sum / cnt as f64) as f32;

            let e1 = (e1_raw - noise_e1).max(0.0);
            let e2 = (e2_raw - noise_e2).max(0.0);

            // Require reliable coarse-scale structural signal above the noise floor!
            let min_e2 = 10.0 + 0.45 * noise_e2;
            if e2 < min_e2 {
                continue;
            }
            // Scale response ratio `R = E1 / E2 ≈ sqrt((b² + s₂²) / (b² + s₁²))`:
            // sharp step edge ≈ 1.85..2.0+, soft ≈ 1.35, heavily blurred ≈ 1.05..1.15.
            let ratio = e1 / e2;
            let ratio_score = ramp(ratio, 1.12, 1.88);
            // Gentle structural strength factor so barely-above-floor micro-wiggles don't peg 1.0.
            let strength = (e1 / (e1 + 45.0)).clamp(0.0, 1.0);
            let tile_focus = (0.78 * ratio_score + 0.22 * strength).clamp(0.0, 1.0);
            valid_scores.push(tile_focus);
        }
    }

    if valid_scores.is_empty() || uncorrupted_tiles == 0 {
        return (0.0, 0.0);
    }
    valid_scores.sort_by(f32::total_cmp);
    // 75th percentile of valid textured tiles: subject-aware (ignores sky/bokeh) without chasing
    // single noisy outlier tiles!
    let focus = percentile_sorted(&valid_scores, 0.75);
    let tile_cov = (valid_scores.len() as f32 / (cols * rows) as f32 * 2.5).clamp(0.0, 1.0);
    let conf =
        (tile_cov * (1.0 - signal_loss) * ramp(34.0 - noise_sigma, 0.0, 18.0)).clamp(0.0, 1.0);
    (focus, conf)
}

/// Fast native-resolution (`1:1` pixel) multi-scale focus estimator with anisotropic directional
/// motion-blur separation (`< 0.15 ms/frame` even on 4K video!).
///
/// Picks the top 6 highest-structure interior tiles from the 320px analysis luma (avoiding OSD
/// and corrupt rows), maps them to native `48×48` patches in `native`, and computes the exact
/// noise-compensated Sobel scale ratio `E1 / E2` at native resolution. When `motion_dir` gives
/// a clean directional pan/tilt unit vector `(ux, uy)`, also evaluates gradients perpendicular to
/// motion (`g_perp = -gx * uy + gy * ux`) so crisp lenses panning with 180° shutter blur stay
/// sharp while genuine isotropic optical defocus is caught accurately.
#[must_use]
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation
)]
pub fn measure_native_focus_patches(
    native: &NativeFrame<'_>,
    clean_y: &[u8],
    aw: usize,
    ah: usize,
    corrupt_rows: &[bool],
    osd_mask: &[bool],
    noise_sigma: f32,
    signal_loss: f32,
    motion_dir: Option<(f32, f32)>,
) -> Option<(f32, f32)> {
    const PATCH: usize = 48;
    const MAX_PATCHES: usize = 6;
    if native.w < aw * 3 / 2
        || native.h < ah * 3 / 2
        || native.w < PATCH + 8
        || native.h < PATCH + 8
        || signal_loss >= 0.80
        || noise_sigma >= 26.0
        || aw < 32
        || ah < 24
    {
        return None;
    }

    // 1. Score 6×4 interior tiles on the 320px frame to find the 6 richest structural regions.
    let mx = (aw / 12).max(2);
    let my = (ah / 12).max(2);
    let x_start = mx;
    let x_end = aw.saturating_sub(mx).max(x_start + 6);
    let y_start = my;
    let y_end = ah.saturating_sub(my).max(y_start + 6);
    let cols = 6usize;
    let rows = 4usize;

    let mut tile_cands: Vec<(f32, usize, usize)> = Vec::with_capacity(cols * rows);
    for r in 0..rows {
        let ty0 = y_start + r * (y_end - y_start) / rows;
        let ty1 = y_start + (r + 1) * (y_end - y_start) / rows;
        for c in 0..cols {
            let tx0 = x_start + c * (x_end - x_start) / cols;
            let tx1 = x_start + (c + 1) * (x_end - x_start) / cols;
            let mut grad_sum = 0.0_f32;
            let mut cnt = 0usize;
            for y in (ty0..ty1).step_by(2) {
                if corrupt_rows.get(y).copied().unwrap_or(false) || y == 0 || y + 1 >= ah {
                    continue;
                }
                let row = y * aw;
                for x in (tx0..tx1).step_by(2) {
                    if x == 0 || x + 1 >= aw || osd_mask.get(row + x).copied().unwrap_or(false) {
                        continue;
                    }
                    let gx = f32::from(clean_y[row + x + 1]) - f32::from(clean_y[row + x - 1]);
                    let gy = f32::from(clean_y[row + aw + x]) - f32::from(clean_y[row - aw + x]);
                    grad_sum += gx.abs() + gy.abs();
                    cnt += 1;
                }
            }
            if cnt >= 6 {
                let score = grad_sum / cnt as f32;
                if score >= 6.0 {
                    tile_cands.push((score, (tx0 + tx1) / 2, (ty0 + ty1) / 2));
                }
            }
        }
    }
    if tile_cands.is_empty() {
        return None;
    }
    tile_cands.sort_by(|a, b| b.0.total_cmp(&a.0));
    tile_cands.truncate(MAX_PATCHES);

    let k1_norm_sq: f32 = 0.341_797 * 1.15;
    let k2_norm_sq: f32 = 0.052_287 * 1.15;
    let sigma_sq = noise_sigma * noise_sigma;
    let noise_e1 = sigma_sq * k1_norm_sq;
    let noise_e2 = sigma_sq * k2_norm_sq;

    let mut patch_buf = vec![0u8; PATCH * PATCH];
    let mut scores: Vec<f32> = Vec::with_capacity(tile_cands.len());

    for &(_, cx_a, cy_a) in &tile_cands {
        let cx_n = (cx_a * native.w) / aw;
        let cy_n = (cy_a * native.h) / ah;
        let x0 = cx_n
            .saturating_sub(PATCH / 2)
            .min(native.w.saturating_sub(PATCH));
        let y0 = cy_n
            .saturating_sub(PATCH / 2)
            .min(native.h.saturating_sub(PATCH));

        for py in 0..PATCH {
            let dst_row = py * PATCH;
            let ny = y0 + py;
            for px in 0..PATCH {
                #[allow(clippy::cast_sign_loss)]
                {
                    patch_buf[dst_row + px] =
                        native.y_at(x0 + px, ny).round().clamp(0.0, 255.0) as u8;
                }
            }
        }

        let g1 = blur_separable_3(&patch_buf, PATCH, PATCH);
        let g2_half = blur_separable_5(&patch_buf, PATCH, PATCH);
        let g2 = blur_separable_5_f32(&g2_half, PATCH, PATCH);

        let mut e1_sum = 0.0_f64;
        let mut e2_sum = 0.0_f64;
        let mut e1_perp_sum = 0.0_f64;
        let mut e2_perp_sum = 0.0_f64;
        let mut cnt = 0usize;

        for y in 2..(PATCH - 2) {
            let r0 = (y - 1) * PATCH;
            let r1 = y * PATCH;
            let r2 = (y + 1) * PATCH;
            for x in 2..(PATCH - 2) {
                let gx1 = (-g1[r0 + x - 1] + g1[r0 + x + 1] - 2.0 * g1[r1 + x - 1]
                    + 2.0 * g1[r1 + x + 1]
                    - g1[r2 + x - 1]
                    + g1[r2 + x + 1])
                    * 0.25;
                let gy1 = (-g1[r0 + x - 1] - 2.0 * g1[r0 + x] - g1[r0 + x + 1]
                    + g1[r2 + x - 1]
                    + 2.0 * g1[r2 + x]
                    + g1[r2 + x + 1])
                    * 0.25;
                let gx2 = (-g2[r0 + x - 1] + g2[r0 + x + 1] - 2.0 * g2[r1 + x - 1]
                    + 2.0 * g2[r1 + x + 1]
                    - g2[r2 + x - 1]
                    + g2[r2 + x + 1])
                    * 0.25;
                let gy2 = (-g2[r0 + x - 1] - 2.0 * g2[r0 + x] - g2[r0 + x + 1]
                    + g2[r2 + x - 1]
                    + 2.0 * g2[r2 + x]
                    + g2[r2 + x + 1])
                    * 0.25;
                e1_sum += f64::from(gx1 * gx1 + gy1 * gy1);
                e2_sum += f64::from(gx2 * gx2 + gy2 * gy2);
                if let Some((ux, uy)) = motion_dir {
                    let gp1 = -gx1 * uy + gy1 * ux;
                    let gp2 = -gx2 * uy + gy2 * ux;
                    e1_perp_sum += f64::from(gp1 * gp1);
                    e2_perp_sum += f64::from(gp2 * gp2);
                }
                cnt += 1;
            }
        }
        if cnt < 64 {
            continue;
        }
        let e1 = ((e1_sum / cnt as f64) as f32 - noise_e1).max(0.0);
        let e2 = ((e2_sum / cnt as f64) as f32 - noise_e2).max(0.0);
        let min_e2 = 8.0 + 0.45 * noise_e2;
        if e2 < min_e2 {
            continue;
        }
        let iso_ratio = ramp(e1 / e2, 1.12, 1.88);
        let iso_str = (e1 / (e1 + 40.0)).clamp(0.0, 1.0);
        let mut tile_focus = (0.78 * iso_ratio + 0.22 * iso_str).clamp(0.0, 1.0);

        // Anisotropic directional motion-blur separation: edges parallel to camera pan stay sharp
        // even under 180° shutter smear, while true optical defocus blurs both axes equally.
        if motion_dir.is_some() {
            let e1p = ((e1_perp_sum / cnt as f64) as f32 - 0.5 * noise_e1).max(0.0);
            let e2p = ((e2_perp_sum / cnt as f64) as f32 - 0.5 * noise_e2).max(0.0);
            if e2p >= 0.5 * min_e2 {
                let perp_ratio = ramp(e1p / e2p, 1.12, 1.88);
                let perp_str = (e1p / (e1p + 20.0)).clamp(0.0, 1.0);
                let perp_focus = (0.78 * perp_ratio + 0.22 * perp_str).clamp(0.0, 1.0);
                tile_focus = tile_focus.max(perp_focus);
            }
        }
        scores.push(tile_focus);
    }

    if scores.is_empty() {
        return None;
    }
    scores.sort_by(f32::total_cmp);
    let focus = percentile_sorted(&scores, 0.75);
    let conf = ((scores.len() as f32 / 3.0).clamp(0.35, 1.0)
        * (1.0 - signal_loss)
        * ramp(26.0 - noise_sigma, 0.0, 14.0))
    .clamp(0.0, 1.0);
    Some((focus, conf))
}

// ── Stage B2: Robust Exposure & 4×4 Block-Mean Contrast ──────────────────────────────────────

/// Robust exposure output: `(exposure, mean_luma, shadow_clip, highlight_clip, contrast, hist16, conf)`.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
pub fn measure_robust_exposure(
    clean_y: &[u8],
    w: usize,
    h: usize,
    corrupt_rows: &[bool],
    signal_loss: f32,
) -> (f32, f32, f32, f32, f32, [f32; 16], f32) {
    let mut sum = 0.0_f64;
    let mut dark = 0usize;
    let mut bright = 0usize;
    let mut n = 0usize;
    let mut hist16 = [0u32; 16];

    for y in 0..h {
        if corrupt_rows.get(y).copied().unwrap_or(false) {
            continue;
        }
        let row = &clean_y[y * w..(y + 1) * w];
        for &p in row {
            sum += f64::from(p);
            hist16[usize::from(p >> 4)] += 1;
            if p < 12 {
                dark += 1;
            } else if p > 244 {
                bright += 1;
            }
            n += 1;
        }
    }

    let valid_row_frac = n as f32 / (w * h).max(1) as f32;
    let conf = (valid_row_frac * (1.0 - signal_loss)).clamp(0.0, 1.0);
    if n < 32 || conf < 0.05 {
        return (0.0, 0.0, 0.0, 0.0, 0.0, [0.0; 16], 0.0);
    }

    let nf = n as f64;
    let mean_luma = ((sum / nf) / 255.0) as f32;
    let shadow_clip = (dark as f64 / nf) as f32;
    let highlight_clip = (bright as f64 / nf) as f32;

    let mut hist = [0.0_f32; 16];
    for i in 0..16 {
        hist[i] = hist16[i] as f32 / n as f32;
    }

    // 4×4 block-mean P90 - P10 spread: suppresses additive Gaussian noise σ by 4× so RF snow
    // cannot fabricate artificial contrast!
    let mut block_means: Vec<f32> = Vec::with_capacity((w / 4) * (h / 4));
    let mut by = 0;
    while by + 4 <= h {
        if (by..(by + 4)).any(|y| corrupt_rows.get(y).copied().unwrap_or(false)) {
            by += 4;
            continue;
        }
        let mut bx = 0;
        while bx + 4 <= w {
            let mut acc = 0u32;
            for dy in 0..4 {
                let row = (by + dy) * w + bx;
                acc += u32::from(clean_y[row])
                    + u32::from(clean_y[row + 1])
                    + u32::from(clean_y[row + 2])
                    + u32::from(clean_y[row + 3]);
            }
            block_means.push(acc as f32 / 16.0);
            bx += 4;
        }
        by += 4;
    }
    let contrast = if block_means.len() >= 8 {
        block_means.sort_by(f32::total_cmp);
        let p10 = percentile_sorted(&block_means, 0.10);
        let p90 = percentile_sorted(&block_means, 0.90);
        ((p90 - p10).max(0.0) / 145.0).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let luma_score = if mean_luma < 0.08 {
        (mean_luma / 0.08) * 0.25
    } else if mean_luma < 0.22 {
        0.25 + ((mean_luma - 0.08) / 0.14) * 0.70
    } else if mean_luma <= 0.76 {
        1.0
    } else if mean_luma < 0.92 {
        1.0 - ((mean_luma - 0.76) / 0.16) * 0.70
    } else {
        ((1.0 - mean_luma) / 0.08).max(0.0) * 0.30
    };
    let clip_penalty = (shadow_clip - 0.22).max(0.0) * 1.4 + (highlight_clip - 0.18).max(0.0) * 1.5;
    // Flat clean scenes can still be well exposed, so keep contrast contribution gentle (0.72..1.0).
    let contrast_factor = 0.72 + 0.28 * (contrast / 0.50).clamp(0.0, 1.0);
    let exposure = (luma_score * contrast_factor - clip_penalty).clamp(0.0, 1.0);

    (
        exposure,
        mean_luma,
        shadow_clip,
        highlight_clip,
        contrast,
        hist,
        conf,
    )
}

// ── Stage B3: Robust 8×5 Patch Block-Flow + 4-Parameter Similarity RANSAC ────────────────────

/// 4-parameter 2D similarity motion field:
/// `u(x, y) = tx + a * x - b * y`, `v(x, y) = ty + b * x + a * y`
/// where `(x, y)` are centered grid coordinates. Captures pan, tilt, forward FPV zoom, and roll.
#[derive(Debug, Clone, Copy, Default)]
pub struct SimilarityModel {
    pub tx: f32,
    pub ty: f32,
    pub a: f32,
    pub b: f32,
}

impl SimilarityModel {
    #[inline]
    #[must_use]
    pub fn predict(&self, cx: f32, cy: f32) -> (f32, f32) {
        (
            self.tx + self.a * cx - self.b * cy,
            self.ty + self.b * cx + self.a * cy,
        )
    }

    /// Exact similarity scale factor `s = sqrt((1 + a)^2 + b^2)`.
    /// Unlike first-order `1 + a`, pure rotation has exact unit scale (`s == 1.0`).
    #[inline]
    #[must_use]
    pub fn scale(&self) -> f32 {
        (1.0 + self.a).hypot(self.b)
    }

    /// Exact in-plane rotation angle `theta = atan2(b, 1 + a)` in radians.
    #[inline]
    #[must_use]
    pub fn rotation_rad(&self) -> f32 {
        self.b.atan2(1.0 + self.a)
    }
}

/// Output of robust patch optical flow + similarity RANSAC between two consecutive grids.
#[derive(Debug, Clone)]
pub struct FlowEstimate {
    pub model: SimilarityModel,
    /// Mean displacement residual (grid pixels) computed strictly over **RANSAC inliers**
    /// (measures genuine camera jello/rolling-shutter wobble without penalizing moving water
    /// ripples or passing foreground subjects!).
    pub incoherence_px: f32,
    /// Fraction of matched patches agreeing with the winning rigid similarity model (`0..=1`).
    pub inlier_frac: f32,
    /// Count of RANSAC inlier patches supporting `model`.
    pub inlier_count: usize,
    /// RMS normalized radial distance of inliers from frame center (`0..=0.6`), gating scale observability.
    pub radial_spread: f32,
    /// Mean reprojection error reduction (grid px) of 4-DOF similarity vs pure 3-DOF constant-scale
    /// rigid rotation+translation; prevents random-walk zoom drift on static/panning shots.
    pub rigid_res_gain: f32,
    /// Multi-depth parallax evidence (`0..=1`) measuring non-uniform radial expansion across tracks.
    pub parallax_score: f32,
    /// Overall tracking confidence (`0..=1`).
    pub confidence: f32,
    /// Normalized high-confidence non-OSD patch matches `(nx, ny, du_px, dv_px)` where
    /// `nx ∈ [-0.5, 0.5]` and `ny ∈ [-0.5, 0.5]` (used by downstream geometry estimators like
    /// `lens::LensVisualAccumulator` without re-running block matching).
    pub matches: Vec<(f32, f32, f32, f32)>,
}

// ── Separable Gaussian Blurs & Robust Statistics ─────────────────────────────────────────────

fn blur_separable_3(src: &[u8], w: usize, h: usize) -> Vec<f32> {
    let mut tmp = vec![0.0_f32; w * h];
    let mut out = vec![0.0_f32; w * h];
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let xl = x.saturating_sub(1);
            let xr = (x + 1).min(w - 1);
            tmp[row + x] = (f32::from(src[row + xl])
                + 2.0 * f32::from(src[row + x])
                + f32::from(src[row + xr]))
                * 0.25;
        }
    }
    for y in 0..h {
        let yt = y.saturating_sub(1) * w;
        let ym = y * w;
        let yb = (y + 1).min(h - 1) * w;
        for x in 0..w {
            out[ym + x] = (tmp[yt + x] + 2.0 * tmp[ym + x] + tmp[yb + x]) * 0.25;
        }
    }
    out
}

fn blur_separable_5(src: &[u8], w: usize, h: usize) -> Vec<f32> {
    let mut tmp = vec![0.0_f32; w * h];
    let mut out = vec![0.0_f32; w * h];
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let x0 = x.saturating_sub(2);
            let x1 = x.saturating_sub(1);
            let x3 = (x + 1).min(w - 1);
            let x4 = (x + 2).min(w - 1);
            tmp[row + x] = (f32::from(src[row + x0])
                + 4.0 * f32::from(src[row + x1])
                + 6.0 * f32::from(src[row + x])
                + 4.0 * f32::from(src[row + x3])
                + f32::from(src[row + x4]))
                * 0.0625;
        }
    }
    for y in 0..h {
        let y0 = y.saturating_sub(2) * w;
        let y1 = y.saturating_sub(1) * w;
        let y2 = y * w;
        let y3 = (y + 1).min(h - 1) * w;
        let y4 = (y + 2).min(h - 1) * w;
        for x in 0..w {
            out[y2 + x] = (tmp[y0 + x]
                + 4.0 * tmp[y1 + x]
                + 6.0 * tmp[y2 + x]
                + 4.0 * tmp[y3 + x]
                + tmp[y4 + x])
                * 0.0625;
        }
    }
    out
}

fn blur_separable_5_f32(src: &[f32], w: usize, h: usize) -> Vec<f32> {
    let mut tmp = vec![0.0_f32; w * h];
    let mut out = vec![0.0_f32; w * h];
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let x0 = x.saturating_sub(2);
            let x1 = x.saturating_sub(1);
            let x3 = (x + 1).min(w - 1);
            let x4 = (x + 2).min(w - 1);
            tmp[row + x] = (src[row + x0]
                + 4.0 * src[row + x1]
                + 6.0 * src[row + x]
                + 4.0 * src[row + x3]
                + src[row + x4])
                * 0.0625;
        }
    }
    for y in 0..h {
        let y0 = y.saturating_sub(2) * w;
        let y1 = y.saturating_sub(1) * w;
        let y2 = y * w;
        let y3 = (y + 1).min(h - 1) * w;
        let y4 = (y + 2).min(h - 1) * w;
        for x in 0..w {
            out[y2 + x] = (tmp[y0 + x]
                + 4.0 * tmp[y1 + x]
                + 6.0 * tmp[y2 + x]
                + 4.0 * tmp[y3 + x]
                + tmp[y4 + x])
                * 0.0625;
        }
    }
    out
}

fn mad_sigma(vals: &mut [f32]) -> f32 {
    if vals.is_empty() {
        return 0.0;
    }
    let med = median_in_place(vals);
    for v in vals.iter_mut() {
        *v = (*v - med).abs();
    }
    median_in_place(vals) / 0.67449
}

pub fn median_in_place(vals: &mut [f32]) -> f32 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.sort_by(f32::total_cmp);
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        0.5 * (vals[mid - 1] + vals[mid])
    }
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
pub fn percentile_sorted(sorted: &[f32], frac: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f32 * frac.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}
