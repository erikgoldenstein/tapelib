//! Visual 35mm full-frame equivalent focal length estimator from decoded video frames & flow.
//!
//! Operates directly on the clean luma frames and 8×5 patch optical flow already computed during
//! clip analysis (zero extra decode cost):
//!
//! 1. **Rotational Pan / Tilt Quadratic Flow Geometry** (primary physical cue):
//!    During a pure horizontal pan of angular rate `ω_y`, a pinhole camera with normalized focal
//!    length `f_n = f_px / W = f_35mm / 36` produces horizontal optical flow:
//!    `u(x) = a + b * x^2`, where `x ∈ [-0.5, 0.5]` is normalized horizontal position and
//!    `f_n = sqrt(a / b)` (with `a` and `b` having the same sign!).
//!    Symmetrically, a clean vertical tilt produces `v(y) = a + b * y^2` with `y` scaled by
//!    frame width `W`, again giving `f_n = sqrt(a / b)`.
//! 2. **Spatial DoF Sharpness Isolation** (supporting cue):
//!    Compares center vs outer-border gradient sharpness; shallow-DoF background separation
//!    correlates with standard/telephoto lenses, while uniform corner-to-corner focus supports
//!    wide-angle lenses.
//! 3. **Outer-Corner Perspective Convergence** (supporting cue):
//!    Measures diagonal edge orientation concentration in the outer frame corners.

#![allow(clippy::cast_precision_loss, clippy::similar_names)]

use tapelib_analysis::lens::VisualLensSignal;

use crate::analyze_dsp::{FlowEstimate, percentile_sorted};

const FULL_FRAME_WIDTH_MM: f32 = 36.0;

/// Streaming accumulator fed once per sampled frame during video analysis.
#[derive(Debug, Default)]
pub struct LensVisualAccumulator {
    /// Individual 35mm FF equivalent focal estimates (mm) from clean pan/tilt quadratic fits.
    pan_focals_mm: Vec<f32>,
    /// Per-frame center-vs-periphery sharpness isolation ratios (`0..=1`, higher = shallower DoF).
    dof_samples: Vec<f32>,
    /// Per-frame corner diagonal perspective convergence scores (`0..=1`, higher = wider FoV).
    perspective_samples: Vec<f32>,
}

impl LensVisualAccumulator {
    /// Observes one clean analysis frame (`w × h`) plus optional optical flow from the previous frame.
    pub fn observe_frame(
        &mut self,
        clean_y: &[u8],
        w: usize,
        h: usize,
        corrupt_rows: &[bool],
        osd_mask: &[bool],
        signal_loss: f32,
        flow: Option<&FlowEstimate>,
        gw: usize,
        gh: usize,
    ) {
        if signal_loss >= 0.45 || w < 48 || h < 32 || clean_y.len() < w * h {
            return;
        }

        // 1. Primary cue: quadratic pan/tilt perspective flow fit (skip active zoom frames so
        //    linear radial expansion `c * x` does not bias the quadratic focal fit!)
        if let Some(fl) = flow
            && fl.confidence >= 0.50
            && fl.incoherence_px <= 1.8
            && fl.model.scale().ln().abs() < 0.015
            && fl.matches.len() >= 10
            && let Some(f_mm) = fit_pan_tilt_focal_mm_ff(&fl.matches, gw, gh)
        {
            self.pan_focals_mm.push(f_mm);
        }

        // 2. Supporting cues: spatial DoF isolation & outer-corner perspective convergence
        if let Some((dof, persp)) = measure_spatial_lens_cues(clean_y, w, h, corrupt_rows, osd_mask)
        {
            self.dof_samples.push(dof);
            self.perspective_samples.push(persp);
        }
    }

    /// Finalizes the accumulated video observations into a [`VisualLensSignal`], if enough visual
    /// evidence was observed.
    #[must_use]
    pub fn finish(&self) -> Option<VisualLensSignal> {
        let pan_n = self.pan_focals_mm.len();
        let spatial_n = self.dof_samples.len();
        if pan_n == 0 && spatial_n < 3 {
            return None;
        }

        let dof_med = if self.dof_samples.is_empty() {
            0.35
        } else {
            let mut d = self.dof_samples.clone();
            d.sort_by(f32::total_cmp);
            percentile_sorted(&d, 0.5)
        };
        let persp_med = if self.perspective_samples.is_empty() {
            0.35
        } else {
            let mut p = self.perspective_samples.clone();
            p.sort_by(f32::total_cmp);
            percentile_sorted(&p, 0.5)
        };

        // Weak spatial prior from DoF + corner perspective (maps to ~18mm..110mm FF eq.):
        // High perspective + low DoF -> wide (~20-28mm); high DoF + low perspective -> standard/tele (~55-95mm).
        let spatial_score = (0.55 * dof_med + 0.45 * (1.0 - persp_med)).clamp(0.0, 1.0);
        let spatial_mm = (18.0_f32.ln() + spatial_score * (110.0_f32.ln() - 18.0_f32.ln())).exp();

        if pan_n >= 2 {
            let mut sorted = self.pan_focals_mm.clone();
            sorted.sort_by(f32::total_cmp);
            let med = percentile_sorted(&sorted, 0.5);
            let q25 = percentile_sorted(&sorted, 0.25);
            let q75 = percentile_sorted(&sorted, 0.75);
            let spread = ((q75 / q25.max(1.0)).ln()).abs();
            // Consistency across pan frames drives confidence (tighter IQR + more samples -> higher conf)
            #[allow(clippy::cast_possible_truncation)]
            let count_factor = (pan_n as f32 / 12.0).clamp(0.25, 1.0);
            let consistency = (1.0 - (spread / 1.4).clamp(0.0, 0.75)).clamp(0.25, 1.0);
            let pan_conf = (0.35 + 0.48 * count_factor * consistency).clamp(0.30, 0.84);

            // Blend 85% geometric pan estimate + 15% spatial cue in log space for stability
            let blended = (0.85 * med.ln() + 0.15 * spatial_mm.ln())
                .exp()
                .clamp(12.0, 350.0);
            let half_band = (0.22 + 0.28 * (1.0 - pan_conf)).clamp(0.18, 0.48);
            let f_min = (blended.ln() - half_band)
                .exp()
                .min(q25)
                .clamp(10.0, blended);
            let f_max = (blended.ln() + half_band)
                .exp()
                .max(q75)
                .clamp(blended, 450.0);

            return Some(VisualLensSignal {
                focal_mm_ff: round1(blended),
                focal_min_mm_ff: round1(f_min),
                focal_max_mm_ff: round1(f_max),
                confidence: round2(pan_conf),
                pan_samples: u32::try_from(pan_n).unwrap_or(u32::MAX),
                dof_gradient: round2(dof_med),
                perspective_cue: round2(persp_med),
                method: "pan-quadratic+dof+perspective".into(),
            });
        }

        // Single pan sample or static tripod shot -> low-confidence spatial estimate with wide bounds
        let (est_mm, conf, method) = if pan_n == 1 {
            let p0 = self.pan_focals_mm[0];
            let blended = (0.55 * p0.ln() + 0.45 * spatial_mm.ln())
                .exp()
                .clamp(12.0, 300.0);
            (blended, 0.34, "single-pan+spatial")
        } else {
            (
                spatial_mm.clamp(16.0, 140.0),
                0.22,
                "spatial-dof-perspective",
            )
        };

        let f_min = (est_mm * 0.62).clamp(10.0, est_mm);
        let f_max = (est_mm * 1.65).clamp(est_mm, 350.0);
        Some(VisualLensSignal {
            focal_mm_ff: round1(est_mm),
            focal_min_mm_ff: round1(f_min),
            focal_max_mm_ff: round1(f_max),
            confidence: round2(conf),
            pan_samples: u32::try_from(pan_n).unwrap_or(u32::MAX),
            dof_gradient: round2(dof_med),
            perspective_cue: round2(persp_med),
            method: method.into(),
        })
    }
}

/// Fits `u(x) = a + b * x^2` on clean horizontal pans (or `v(y) = a + b * y^2` on clean vertical
/// tilts) from normalized patch flow vectors `(nx, ny, du_px, dv_px)` where `nx ∈ [-0.5, 0.5]`
/// and `ny ∈ [-0.5, 0.5]`, returning the estimated 35mm full-frame equivalent focal length in mm.
#[must_use]
pub fn fit_pan_tilt_focal_mm_ff(
    matches: &[(f32, f32, f32, f32)],
    gw: usize,
    gh: usize,
) -> Option<f32> {
    if matches.len() < 8 || gw == 0 || gh == 0 {
        return None;
    }
    let aspect = gh as f32 / gw as f32;

    // Mean displacement to decide if this frame is a clean horizontal pan or vertical tilt
    let n = matches.len() as f32;
    let mean_u = matches.iter().map(|m| m.2).sum::<f32>() / n;
    let mean_v = matches.iter().map(|m| m.3).sum::<f32>() / n;

    // Require strong dominant axis pan/tilt (suppresses pure forward zoom or static frames)
    let is_h_pan = mean_u.abs() >= 1.6 && mean_u.abs() >= 2.2 * mean_v.abs();
    let is_v_tilt = mean_v.abs() >= 1.4 && mean_v.abs() >= 2.2 * mean_u.abs();
    if !is_h_pan && !is_v_tilt {
        return None;
    }

    // Ordinary least squares for `flow = a + b * coord_sq` (coord in units of sensor width W!)
    let mut s_1 = 0.0_f64;
    let mut s_x = 0.0_f64;
    let mut s_xx = 0.0_f64;
    let mut s_y = 0.0_f64;
    let mut s_xy = 0.0_f64;

    for &(nx, ny, du, dv) in matches {
        // Horizontal coordinate in sensor-width units is `nx`; vertical coordinate in sensor-width
        // units is `ny * (H / W) = ny * aspect`.
        let (coord, val) = if is_h_pan {
            (f64::from(nx), f64::from(du))
        } else {
            (f64::from(ny * aspect), f64::from(dv))
        };
        let x2 = coord * coord;
        s_1 += 1.0;
        s_x += x2;
        s_xx += x2 * x2;
        s_y += val;
        s_xy += x2 * val;
    }

    let det = s_1 * s_xx - s_x * s_x;
    if det.abs() < 1e-9 {
        return None;
    }
    let a = (s_xx * s_y - s_x * s_xy) / det;
    let b = (s_1 * s_xy - s_x * s_y) / det;

    // Pinhole geometry: `a` and `b` MUST have the same sign (edges move faster than center in the
    // same direction as the pan!). Opposite sign indicates foreground parallax rather than rotation.
    if a.abs() < 1.2 || a * b <= 0.0 {
        return None;
    }
    let ratio = a / b;
    if !ratio.is_finite() || ratio <= 0.02 {
        return None;
    }
    // `f_n = sqrt(a / b)`, `f_35mm = 36 * f_n`
    #[allow(clippy::cast_possible_truncation)]
    let f_mm = (f64::from(FULL_FRAME_WIDTH_MM) * ratio.sqrt()) as f32;
    if !(10.0..=400.0).contains(&f_mm) {
        return None;
    }

    // Verify residual fit quality so chaotic / parallax scenes don't pollute the estimate
    let mut sse = 0.0_f64;
    for &(nx, ny, du, dv) in matches {
        let (coord, val) = if is_h_pan {
            (f64::from(nx), f64::from(du))
        } else {
            (f64::from(ny * aspect), f64::from(dv))
        };
        let pred = a + b * coord * coord;
        let err = val - pred;
        sse += err * err;
    }
    let rmse = (sse / s_1).sqrt();
    if rmse > 0.35 * a.abs() + 0.65 {
        return None;
    }

    Some(f_mm)
}

/// Computes `(dof_gradient, perspective_cue)` both in `0..=1` from clean luma without OSD/corrupt rows.
fn measure_spatial_lens_cues(
    y: &[u8],
    w: usize,
    h: usize,
    corrupt_rows: &[bool],
    osd_mask: &[bool],
) -> Option<(f32, f32)> {
    let mut center_e = 0.0_f64;
    let mut center_n = 0usize;
    let mut border_e = 0.0_f64;
    let mut border_n = 0usize;

    let mut corner_diag = 0.0_f64;
    let mut corner_axis = 0.0_f64;
    let mut corner_n = 0usize;

    let cx0 = w / 4;
    let cx1 = (w * 3) / 4;
    let cy0 = h / 4;
    let cy1 = (h * 3) / 4;

    for row in 2..(h - 2) {
        if corrupt_rows.get(row).copied().unwrap_or(false) {
            continue;
        }
        let r0 = (row - 1) * w;
        let r1 = row * w;
        let r2 = (row + 1) * w;
        for col in (2..(w - 2)).step_by(2) {
            if osd_mask.get(r1 + col).copied().unwrap_or(false) {
                continue;
            }
            let gx = f64::from(y[r1 + col + 1]) - f64::from(y[r1 + col - 1]);
            let gy = f64::from(y[r2 + col]) - f64::from(y[r0 + col]);
            let mag = (gx * gx + gy * gy).sqrt();

            let in_center = col >= cx0 && col < cx1 && row >= cy0 && row < cy1;
            if in_center {
                center_e += mag;
                center_n += 1;
            } else {
                border_e += mag;
                border_n += 1;
                // Outer corners (excluding middle strips) for diagonal perspective convergence
                let in_corner = (col < cx0 || col >= cx1) && (row < cy0 || row >= cy1);
                if in_corner && mag > 10.0 {
                    let ax = gx.abs();
                    let ay = gy.abs();
                    let diag = ax.min(ay) * 1.414;
                    let axis = (ax - ay).abs();
                    corner_diag += diag;
                    corner_axis += axis;
                    corner_n += 1;
                }
            }
        }
    }

    if center_n < 32 || border_n < 32 {
        return None;
    }
    let c_mean = center_e / center_n as f64;
    let b_mean = border_e / border_n as f64;
    if c_mean < 4.0 && b_mean < 4.0 {
        return None;
    }

    // Center-vs-border sharpness isolation: ratio > 1.8 suggests strong subject isolation (shallower DoF)
    let ratio = c_mean / b_mean.max(1.5);
    #[allow(clippy::cast_possible_truncation)]
    let dof = ((ratio - 0.85) / 1.45).clamp(0.0, 1.0) as f32;

    // Corner diagonal edge concentration: wide-angle converging lines produce stronger diagonals in corners
    let persp = if corner_n >= 12 {
        #[allow(clippy::cast_possible_truncation)]
        let frac = (corner_diag / (corner_diag + corner_axis + 1e-6)) as f32;
        ((frac - 0.25) / 0.45).clamp(0.0, 1.0)
    } else {
        0.35
    };

    Some((dof, persp))
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f32) -> f32 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_pan_matches(focal_mm_ff: f32, omega_px: f32) -> Vec<(f32, f32, f32, f32)> {
        let f_n = focal_mm_ff / FULL_FRAME_WIDTH_MM;
        let mut out = Vec::new();
        for r in 0..5 {
            let ny = -0.36 + (r as f32) * 0.18;
            for c in 0..8 {
                let nx = -0.42 + (c as f32) * 0.12;
                let du = omega_px * (1.0 + (nx * nx) / (f_n * f_n));
                let dv = omega_px * (nx * ny) / (f_n * f_n);
                out.push((nx, ny, du, dv));
            }
        }
        out
    }

    #[test]
    fn pinhole_quadratic_pan_recovers_wide_standard_and_telephoto_ff_focal_lengths() {
        for expected in [18.0_f32, 35.0, 85.0, 150.0] {
            let matches = synthetic_pan_matches(expected, 4.0);
            let got = fit_pan_tilt_focal_mm_ff(&matches, 112, 64)
                .unwrap_or_else(|| panic!("expected focal estimate for {expected}mm"));
            let rel_err = ((got - expected) / expected).abs();
            assert!(
                rel_err < 0.05,
                "expected ~{expected}mm FF eq., got {got:.2}mm (rel err {rel_err:.3})"
            );
        }
    }

    #[test]
    fn rejects_static_or_opposite_sign_parallax_frames() {
        let static_m: Vec<_> = (0..16)
            .map(|i| (-0.4 + i as f32 * 0.05, 0.0, 0.1, 0.0))
            .collect();
        assert!(fit_pan_tilt_focal_mm_ff(&static_m, 112, 64).is_none());

        // Opposite sign quadratic term (edges slower than center = foreground parallax)
        let parallax: Vec<_> = (0..16)
            .map(|i| {
                let nx = -0.4 + i as f32 * 0.05;
                (nx, 0.0, 5.0 - 4.0 * nx * nx, 0.0)
            })
            .collect();
        assert!(fit_pan_tilt_focal_mm_ff(&parallax, 112, 64).is_none());
    }
}
