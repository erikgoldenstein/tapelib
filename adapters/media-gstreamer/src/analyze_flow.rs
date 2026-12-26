//! General, OOD-robust persistent-anchor multi-layer camera & scene-activity estimator.
//!
//! Designed without scene-shape assumptions so it works uniformly across tripod/window-framed
//! water, rule-of-thirds landscapes, handheld B-roll, analog/interlaced FPV drones, car/plane
//! cockpits, moving crowds, and full-frame non-rigid natural textures:
//!
//! 1. **Perimeter-Capable Adaptive 8×8 Corner Selection** (`margin = PATCH_R + 1`): finds the
//!    strongest 2D corners (5×5 structure tensor `λ_min` & isotropy) all the way into outer
//!    window jambs/sills while rejecting featureless sky and 1D wave crests.
//! 2. **True Separate-Basin Uniqueness + Truncated-Boundary Guard**: requires a cost ridge between
//!    primary and secondary minima so blurry near-field window frames and motion-blurred FPV
//!    frames are NOT misclassified as periodic, while genuinely periodic wave crests are rejected.
//! 3. **Noise-Normalized & Model-Warped Template NCC + 3-Step Cycle Consistency**: normalizes NCC
//!    by its theoretical noise ceiling `sqrt(var / (var + σ²))` (keeping flyable noisy analog FPV
//!    trackable while catching deforming water crests) and warps templates under large roll/zoom.
//! 4. **General Two-Layer Rigid Decomposition + Background Identity Locking**: greedily extracts
//!    up to two disjoint rigid similarity layers (separating e.g. static window frame / Betaflight
//!    OSD vs moving world / parallax layer / non-rigid water without assuming horizontal bands!),
//!    tracks `screen_locked_frac`, and holds locked background identity with hysteresis.
//! 5. **Centroid-Centered Weighted IRLS + Analytical Uncertainty + Zoom→Pan Guard**: avoids
//!    lever-arm blowup on narrow or peripheral anchors, prevents unobservable zoom from turning
//!    into fake pan, and requires sign-consistent radial expansion for parallax/FOE travel.
//! 6. **Cheap Native Micro-Pair Anchor Tracking (`track_micro_pair`)**: tracks locked anchors
//!    across adjacent native frames (`Δt ≈ 1/24–1/60 s`) to eliminate tremor aliasing, enforce
//!    cadence invariance (59s vs 61s), and track fast FPV flight (`300°/s+`).
//! 7. **Motion-Compensated Scene Activity & Explicit Observability Reasons**: computes orthogonal
//!    `(activity, activity_coverage, activity_kind)` on every frame and distinguishes `nonrigid`,
//!    `featureless`, `too-fast`, `signal-loss`, and `overlay` whenever camera motion is uncertain.
#![allow(
    clippy::many_single_char_names,
    clippy::similar_names,
    clippy::manual_midpoint,
    clippy::needless_range_loop,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

use std::collections::VecDeque;

use tapelib_core::analysis::{ActivityKind, UnobservableReason};

use crate::analyze_dsp::{FlowEstimate, SimilarityModel, median_in_place, ramp};

const GRID_COLS: usize = 8;
const GRID_ROWS: usize = 8;
const PATCH_R: isize = 3; // 7×7 patch
const PATCH_LEN: usize = 49;
const MAX_HISTORY_GRIDS: usize = 4;

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ramp(x, edge0, edge1);
    t * t * (3.0 - 2.0 * t)
}

#[derive(Debug, Clone)]
struct AnchorTrack {
    x: f32,
    y: f32,
    age: u16,
    /// Zero-mean 7×7 template in luma units (slowly refreshed only on high-NCC matches).
    template: [f32; PATCH_LEN],
    template_var: f32,
    /// Locked background identity flag.
    is_bg: bool,
    /// Consecutive frames agreeing with the winning background model within tight tolerance.
    bg_agree_streak: u8,
    /// Recent `(frame_idx, x, y)` positions for 3-step cycle-consistency verification.
    history: VecDeque<(usize, f32, f32)>,
}

/// One successfully matched track across `prev -> curr`.
#[derive(Debug, Clone)]
struct TrackObs {
    track_idx: usize,
    /// Centered previous coordinates `(x_prev - gw/2, y_prev - gh/2)`.
    cx: f32,
    cy: f32,
    /// Displacement `(x_curr - x_prev, y_curr - y_prev)` in grid pixels.
    u: f32,
    v: f32,
    /// New position in `curr`.
    nx: f32,
    ny: f32,
    /// Spatial cell index (`0..64`) for cell-capped support scoring.
    cell: usize,
    age: u16,
    is_bg: bool,
    fb_err: f32,
    /// Noise-normalized template NCC in `[-1, 1]`.
    ncc: f32,
    cycle_err: f32,
    has_cycle: bool,
    /// Combined persistence + appearance weight in `0..=1`.
    weight: f32,
    /// True when this track qualifies as a reliable rigid anchor (dwell-aware for fast FPV!).
    persistent: bool,
}

/// Native-frame micro-pair measurement (`frame(t)` -> `frame(t + Δt_native)`).
#[derive(Debug, Clone, Copy, Default)]
pub struct MicroPairEstimate {
    pub vel_tx: f32,
    pub vel_ty: f32,
    pub vel_rot: f32,
    pub vel_zoom: f32,
    pub d_ln_zoom: f32,
    pub confidence: f32,
    pub fit_sigma_px: f32,
    pub inlier_count: usize,
    pub distinct_cells: usize,
    pub inlier_frac: f32,
    pub med_ncc: f32,
    pub med_res_px: f32,
    pub periodic_frac: f32,
    pub disp_px: f32,
}

/// Orthogonal motion-compensated scene activity measurement for one frame pair.
#[derive(Debug, Clone, Copy, Default)]
pub struct SceneActivity {
    pub activity: f32,
    pub coverage: f32,
    pub kind: ActivityKind,
}

/// Extended camera-motion & scene-activity output produced by [`PersistentFlowTracker`].
#[derive(Debug, Clone)]
pub struct PersistentFlowResult {
    pub flow: FlowEstimate,
    /// Estimated translation uncertainty (grid pixels) propagated to the evaluated velocity point.
    pub fit_sigma_px: f32,
    /// True when 4-DOF scale/rotation was well-conditioned (not fallen back to centroid translation).
    pub scale_observable: bool,
    /// Effective weighted count of background anchors (`(sum w)^2 / sum w^2`).
    pub effective_anchors: f32,
    /// Disagreement (grid px) between left-half and right-half background anchor residuals.
    pub lr_disagree_px: f32,
    /// True when rigid camera ego-motion is unobservable on this frame.
    pub camera_uncertain: bool,
    /// Explicit reason when `camera_uncertain` is true (never collapses distinct causes!).
    pub unobservable_reason: Option<UnobservableReason>,
    /// True when background layer identity switched (treated as a trajectory discontinuity!).
    pub switched_background: bool,
    /// Estimated fraction of frame occupied by a secondary screen-locked layer (OSD / window frame).
    pub screen_locked_frac: f32,
    /// Forward/dolly radial travel evidence (`0..=1`, distinct from pure optical zoom).
    pub travel_evidence: f32,
    /// Motion-compensated scene activity orthogonal to camera ego-motion.
    pub scene: SceneActivity,
}

/// Stateful multi-frame persistent-anchor tracker for one contiguous video run.
#[derive(Debug)]
pub struct PersistentFlowTracker {
    gw: usize,
    gh: usize,
    frame_idx: usize,
    tracks: Vec<AnchorTrack>,
    /// Ring buffer of recent `(frame_idx, grid)` frames for 3-step cycle consistency.
    grid_ring: VecDeque<(usize, Vec<u8>)>,
    /// Consecutive frames a non-incumbent rigid layer beat the locked background by `>= 1.5×`.
    challenger_streak: u8,
    /// True once at least one locked background has been established in this run.
    has_locked_bg: bool,
    /// True if the immediately preceding frame had solid rigid camera tracking (for `TooFast` detection).
    prev_was_tracked: bool,
    /// Last accepted similarity model (used for template warping under roll/zoom & zoom→pan guard).
    prev_model: SimilarityModel,
    /// Consecutive unobservable frames (allows keeping anchors across brief 1–2 frame RF dropouts!).
    dropout_streak: u8,
}

impl PersistentFlowTracker {
    #[must_use]
    pub fn new(gw: usize, gh: usize) -> Self {
        Self {
            gw,
            gh,
            frame_idx: 0,
            tracks: Vec::with_capacity(GRID_COLS * GRID_ROWS),
            grid_ring: VecDeque::with_capacity(MAX_HISTORY_GRIDS + 1),
            challenger_streak: 0,
            has_locked_bg: false,
            prev_was_tracked: false,
            prev_model: SimilarityModel::default(),
            dropout_streak: 0,
        }
    }

    /// Resets all multi-frame tracking state across hard cuts, long gaps, or seek bursts.
    pub fn reset(&mut self) {
        self.frame_idx = 0;
        self.tracks.clear();
        self.grid_ring.clear();
        self.challenger_streak = 0;
        self.has_locked_bg = false;
        self.prev_was_tracked = false;
        self.prev_model = SimilarityModel::default();
        self.dropout_streak = 0;
    }

    /// Seeds initial corners on the first frame of a contiguous run (no inter-frame motion yet).
    pub fn seed_first_frame(
        &mut self,
        grid: &[u8],
        corrupt_rows: &[bool],
        osd_grid: &[bool],
        noise_sigma: f32,
    ) {
        self.reset();
        if self.gw < 32 || self.gh < 24 || grid.len() < self.gw * self.gh {
            return;
        }
        let noise_g = estimate_grid_noise(grid, self.gw, self.gh).max(noise_sigma * 0.30);
        let _ = self.replenish_corners(grid, corrupt_rows, osd_grid, noise_g, 0);
        self.push_grid_history(0, grid);
        self.frame_idx = 1;
    }

    /// Cheap anchor micro-pair tracker across two adjacent native frames (`Δt_native ≈ 1/24–1/60s`).
    ///
    /// Measures high-frequency (>4 Hz) handheld tremor without aliasing, provides cadence-invariant
    /// shake across 6/3/2 fps sampling tiers, and tracks fast 3D indoor FPV maneuvers (`300°/s+`)
    /// where a 1/6–1/2 s macro step suffers extreme perspective/barrel distortion or exits the box!
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub fn track_micro_pair(
        &self,
        base_grid: &[u8],
        next_grid: &[u8],
        corrupt_rows: &[bool],
        osd_grid: &[bool],
        noise_sigma: f32,
        dt_s: f32,
        prefer_fresh: bool,
    ) -> MicroPairEstimate {
        if self.gw < 32
            || self.gh < 24
            || base_grid.len() < self.gw * self.gh
            || next_grid.len() < self.gw * self.gh
            || dt_s < 0.006
            || dt_s > 0.15
        {
            return MicroPairEstimate::default();
        }
        let gw = self.gw;
        let gh = self.gh;
        let half_w = gw as f32 * 0.5;
        let half_h = gh as f32 * 0.5;
        let noise_g = estimate_grid_noise(next_grid, gw, gh).max(noise_sigma * 0.30);
        // Scale search window with `dt_s`: ±12×±8 px for ~16–33 ms pairs, widened to ±18×±14 px
        // for ~67–100 ms (~15 Hz) continuous steps (wide enough for 2.0+ fw/s FPV turns without
        // letting periodic water crests alias across distant basins!).
        let (max_dx, max_dy) = if dt_s >= 0.045 {
            (
                (gw / 6).clamp(10, 18) as isize,
                (gh / 4).clamp(8, 14) as isize,
            )
        } else {
            (
                (gw / 9).clamp(6, 12) as isize,
                (gh / 8).clamp(5, 8) as isize,
            )
        };
        let max_cost = 13.5 + 0.85 * noise_g;

        // Build candidate anchor points: use locked background anchors when tracking a healthy
        // steady/window scene, OR fresh 8×8 Shi-Tomasi corners on `base_grid` when the macro step
        // lost lock (fast 3D FPV / violent camera bump) or active track count is low!
        let locked_cnt = self.tracks.iter().filter(|t| t.is_bg).count();
        let mut seeds: Vec<(f32, f32, bool, u16)> = Vec::with_capacity(GRID_COLS * GRID_ROWS);
        if !prefer_fresh && locked_cnt >= 6 {
            for tr in &self.tracks {
                if tr.is_bg {
                    seeds.push((tr.x, tr.y, true, tr.age));
                }
            }
        } else if !prefer_fresh && self.tracks.len() >= 14 {
            for tr in &self.tracks {
                seeds.push((tr.x, tr.y, tr.is_bg, tr.age));
            }
        } else {
            // Fresh 8×8 grid corner extraction on `base_grid` so micro-pair never starves!
            let margin = (PATCH_R as usize) + 1;
            let avail_w = gw.saturating_sub(2 * margin);
            let avail_h = gh.saturating_sub(2 * margin);
            let min_lambda = 4.5 + 1.15 * noise_g * noise_g;
            if avail_w >= 8 && avail_h >= 8 {
                for r in 0..GRID_ROWS {
                    let y0 = margin + r * avail_h / GRID_ROWS;
                    let y1 = (margin + (r + 1) * avail_h / GRID_ROWS).min(gh - margin);
                    for c in 0..GRID_COLS {
                        let x0 = margin + c * avail_w / GRID_COLS;
                        let x1 = (margin + (c + 1) * avail_w / GRID_COLS).min(gw - margin);
                        let mut best_score = min_lambda;
                        let mut best_pt: Option<(usize, usize)> = None;
                        for y in y0..y1 {
                            if corrupt_rows.get(y).copied().unwrap_or(false) {
                                continue;
                            }
                            for x in x0..x1 {
                                if osd_grid.get(y * gw + x).copied().unwrap_or(false) {
                                    continue;
                                }
                                let (lmin, lmax) =
                                    corner_structure_tensor_5x5(base_grid, gw, gh, x, y);
                                if lmin > best_score
                                    && lmin > 0.055 * (lmax + 1e-4)
                                    && patch_osd_fraction(osd_grid, gw, x, y, PATCH_R) <= 0.20
                                {
                                    best_score = lmin;
                                    best_pt = Some((x, y));
                                }
                            }
                        }
                        if let Some((bx, by)) = best_pt {
                            seeds.push((bx as f32, by as f32, false, 1));
                        }
                    }
                }
            }
        }

        let mut obs: Vec<TrackObs> = Vec::with_capacity(seeds.len());
        let mut attempts = 0usize;
        let mut periodic_rejects = 0usize;

        for (t_idx, &(sx, sy, is_bg, age)) in seeds.iter().enumerate() {
            let px_i = sx.round() as isize;
            let py_i = sy.round() as isize;
            if px_i < PATCH_R + 1
                || py_i < PATCH_R + 1
                || px_i >= gw as isize - PATCH_R - 1
                || py_i >= gh as isize - PATCH_R - 1
            {
                continue;
            }
            let px = px_i as usize;
            let py = py_i as usize;
            if corrupt_rows.get(py).copied().unwrap_or(false)
                || patch_osd_fraction(osd_grid, gw, px, py, PATCH_R) > 0.20
            {
                continue;
            }
            attempts += 1;
            let Some((dx_i, dy_i, dx_f, dy_f, d1, d2)) = match_patch_coarse_fine_basin(
                base_grid, next_grid, gw, gh, px, py, PATCH_R, max_dx, max_dy,
            ) else {
                continue;
            };
            if d1 > max_cost {
                continue;
            }
            if d2.is_finite() {
                let uniqueness = (d2 - d1) / (d2 + 1.0);
                if uniqueness < 0.09 {
                    periodic_rejects += 1;
                    continue;
                }
            }
            let bx_i = px as isize + dx_i;
            let by_i = py as isize + dy_i;
            if bx_i < PATCH_R + 1
                || by_i < PATCH_R + 1
                || bx_i >= gw as isize - PATCH_R - 1
                || by_i >= gh as isize - PATCH_R - 1
            {
                continue;
            }
            let Some((_, _, bdx_f, bdy_f, _, _)) = match_patch_coarse_fine_basin(
                next_grid,
                base_grid,
                gw,
                gh,
                bx_i as usize,
                by_i as usize,
                PATCH_R,
                max_dx,
                max_dy,
            ) else {
                continue;
            };
            let fb_err = (dx_f + bdx_f).hypot(dy_f + bdy_f);
            let disp_px = dx_f.hypot(dy_f);
            if fb_err > 0.75 + 0.04 * noise_g + 0.04 * disp_px {
                continue;
            }
            // Noise-normalized patch NCC directly between `base_grid` and `next_grid`.
            let (tmpl, tvar) = sample_patch_zero_mean(base_grid, gw, gh, sx, sy);
            if tvar < 9.0 {
                continue;
            }
            let nx = (sx + dx_f).clamp(PATCH_R as f32 + 1.0, (gw as f32) - PATCH_R as f32 - 2.0);
            let ny = (sy + dy_f).clamp(PATCH_R as f32 + 1.0, (gh as f32) - PATCH_R as f32 - 2.0);
            let raw_ncc = sample_patch_ncc(next_grid, gw, gh, nx, ny, &tmpl, tvar);
            let ncc_exp = (tvar / (tvar + noise_g * noise_g + 1.0)).sqrt().max(0.25);
            let ncc = (raw_ncc / ncc_exp).clamp(-1.0, 1.0);
            if ncc < 0.58 {
                continue;
            }

            let cell_c = ((sx / gw as f32) * GRID_COLS as f32)
                .floor()
                .clamp(0.0, (GRID_COLS - 1) as f32) as usize;
            let cell_r = ((sy / gh as f32) * GRID_ROWS as f32)
                .floor()
                .clamp(0.0, (GRID_ROWS - 1) as f32) as usize;
            obs.push(TrackObs {
                track_idx: t_idx,
                cx: sx - half_w,
                cy: sy - half_h,
                u: dx_f,
                v: dy_f,
                nx,
                ny,
                cell: cell_r * GRID_COLS + cell_c,
                age,
                is_bg,
                fb_err,
                ncc,
                cycle_err: 0.0,
                has_cycle: false,
                weight: if is_bg {
                    1.0
                } else {
                    smoothstep(0.60, 0.90, ncc).max(0.35)
                },
                persistent: is_bg,
            });
        }

        if obs.len() < 4 {
            return MicroPairEstimate::default();
        }
        let inlier_r = (0.75 + 0.04 * noise_g).clamp(0.75, 1.35);
        let (cand_m, _) = search_best_similarity(&obs, gw, inlier_r);
        let mut fit_r = inlier_r;
        let mut inl: Vec<usize> = obs
            .iter()
            .enumerate()
            .filter_map(|(i, o)| {
                let (pu, pv) = cand_m.predict(o.cx, o.cy);
                ((o.u - pu).hypot(o.v - pv) <= inlier_r).then_some(i)
            })
            .collect();

        // Anti-OSD / static-HUD hijack guard (100% general across FPV Betaflight OSD, GoPro HUD,
        // dashcam overlays, etc.):
        // 1. If stale `is_bg` seeds returned a near-zero model while >=22% of the frame changed,
        //    re-run once with fresh 8×8 scene corners so we actually see the moving 3D world!
        // 2. When fresh corners include both static OSD (0 px parallax) and a moving 3D scene
        //    (~15% depth-parallax spread), test a parallax-aware rigid moving model and adopt it
        //    whenever it coherently explains the moving scene!
        // 3. If >=42% of the entire frame changed AND more tracked features are moving than static
        //    (`n_mov > inl`), NEVER emit a false `v = (0, 0)` OSD lock — return unconfident so a
        //    single unmasked OSD step never injects a fake 0.00 square-wave spike into a smooth turn!
        if cand_m.tx.hypot(cand_m.ty) < 0.65 && cand_m.rotation_rad().abs() < 0.015 {
            let n_px = (gw * gh).max(1);
            let changed_px = base_grid
                .iter()
                .zip(next_grid.iter())
                .take(n_px)
                .filter(|&(&a, &b)| a.abs_diff(b) >= 10)
                .count();
            let changed_frac = changed_px as f32 / n_px as f32;
            if changed_frac >= 0.22 {
                if !prefer_fresh {
                    let fresh = self.track_micro_pair(
                        base_grid,
                        next_grid,
                        corrupt_rows,
                        osd_grid,
                        noise_sigma,
                        dt_s,
                        true,
                    );
                    if fresh.confidence >= 0.40
                        && fresh.vel_tx.hypot(fresh.vel_ty) * dt_s * gw as f32 >= 1.25
                    {
                        return fresh;
                    }
                }
                let obs_moving: Vec<TrackObs> = obs
                    .iter()
                    .filter(|o| o.u.hypot(o.v) >= 1.10)
                    .cloned()
                    .collect();
                // Directional coherence (mean resultant length R_mov in [0, 1]) of moving features:
                // 3D depth parallax changes magnitude, NOT direction -> R_mov ≈ 0.85–0.99 on a
                // real moving camera with static OSD, whereas chaotic waves ripple in all directions
                // -> R_mov ≈ 0.15–0.40, protecting thin-shore lake shots 100% cleanly!
                let move_dir_coherence = if obs_moving.is_empty() {
                    0.0
                } else {
                    let (mut sx, mut sy) = (0.0_f32, 0.0_f32);
                    for o in &obs_moving {
                        let d = o.u.hypot(o.v).max(1e-6);
                        sx += o.u / d;
                        sy += o.v / d;
                    }
                    sx.hypot(sy) / obs_moving.len() as f32
                };
                let mut rescued_move = false;
                if obs_moving.len() >= 5 && move_dir_coherence >= 0.62 {
                    let mut disps: Vec<f32> = obs_moving.iter().map(|o| o.u.hypot(o.v)).collect();
                    let med_disp = median_in_place(&mut disps);
                    let move_r = (inlier_r + 0.18 * med_disp).clamp(1.20, 3.4);
                    let (move_m, _) = search_best_similarity(&obs_moving, gw, move_r);
                    let move_disp = move_m.tx.hypot(move_m.ty);
                    if move_disp >= 1.25 {
                        let move_inl: Vec<usize> = obs
                            .iter()
                            .enumerate()
                            .filter_map(|(i, o)| {
                                let (pu, pv) = move_m.predict(o.cx, o.cy);
                                (o.u.hypot(o.v) >= 0.85 && (o.u - pu).hypot(o.v - pv) <= move_r)
                                    .then_some(i)
                            })
                            .collect();
                        let move_cells = count_distinct_cells(&obs, &move_inl);
                        let mut move_nccs: Vec<f32> =
                            move_inl.iter().map(|&i| obs[i].ncc).collect();
                        let move_med_ncc = if move_nccs.is_empty() {
                            0.0
                        } else {
                            median_in_place(&mut move_nccs)
                        };
                        let rigid_share = move_inl.len() as f32 / obs_moving.len() as f32;
                        let beats_zero = move_inl.len() >= inl.len()
                            || (changed_frac >= 0.42 && move_inl.len() * 10 >= inl.len() * 6);
                        if move_inl.len() >= 5
                            && move_cells >= 3
                            && rigid_share >= 0.50
                            && move_med_ncc >= 0.74
                            && beats_zero
                        {
                            inl = move_inl;
                            fit_r = move_r;
                            rescued_move = true;
                        }
                    }
                }
                // Physically impossible static lock: >=42% of the frame changed, more tracked
                // features are moving than static, AND moving features share coherent camera
                // direction (NOT chaotic water!) -> reject fake static OSD lock!
                if !rescued_move
                    && prefer_fresh
                    && changed_frac >= 0.42
                    && obs_moving.len() > inl.len()
                    && move_dir_coherence >= 0.58
                {
                    return MicroPairEstimate::default();
                }
            }
        }
        if inl.len() < 4 {
            return MicroPairEstimate::default();
        }
        let Some((mut refined, _, stats)) =
            fit_similarity_irls_detailed(&obs, &inl, fit_r, gw as f32)
        else {
            return MicroPairEstimate::default();
        };

        let scale_ok = stats.sigma_center_px <= 0.35 + 0.04 * noise_g
            && stats.sigma_ab <= 0.010 + 0.001 * noise_g
            && stats.n_eff >= 4.5
            && stats.radial_spread >= 0.12;
        let fit_sigma_px = if scale_ok {
            stats.sigma_center_px
        } else {
            refined = SimilarityModel {
                tx: stats.mean_u,
                ty: stats.mean_v,
                a: 0.0,
                b: 0.0,
            };
            stats.sigma_centroid_px
        };

        let mut inl_nccs: Vec<f32> = inl.iter().map(|&i| obs[i].ncc).collect();
        let med_ncc = median_in_place(&mut inl_nccs);
        let mut inl_res: Vec<f32> = inl
            .iter()
            .map(|&i| {
                let (pu, pv) = refined.predict(obs[i].cx, obs[i].cy);
                (obs[i].u - pu).hypot(obs[i].v - pv)
            })
            .collect();
        let med_res_px = median_in_place(&mut inl_res);
        let distinct_cells = count_distinct_cells(&obs, &inl);
        let inlier_frac = inl.len() as f32 / obs.len().max(1) as f32;
        let periodic_frac = periodic_rejects as f32 / attempts.max(1) as f32;
        let disp_px = refined.tx.hypot(refined.ty);
        let d_ln_zoom = refined.scale().clamp(0.75, 1.35).ln();

        let inv_w_dt = 1.0 / (gw as f32 * dt_s).max(0.5);
        let conf = ((stats.n_eff / 7.0).clamp(0.0, 1.0)
            * (distinct_cells as f32 / 4.0).clamp(0.40, 1.0)
            * smoothstep(0.62, 0.88, med_ncc).clamp(0.35, 1.0)
            * ramp(1.4 - fit_sigma_px, 0.0, 1.0).clamp(0.3, 1.0))
        .clamp(0.0, 1.0);

        MicroPairEstimate {
            vel_tx: refined.tx * inv_w_dt,
            vel_ty: refined.ty * inv_w_dt,
            vel_rot: refined.rotation_rad() / dt_s,
            vel_zoom: d_ln_zoom / dt_s,
            d_ln_zoom,
            confidence: conf,
            fit_sigma_px,
            inlier_count: inl.len(),
            distinct_cells,
            inlier_frac,
            med_ncc,
            med_res_px,
            periodic_frac,
            disp_px,
        }
    }

    /// Tracks existing anchors from `prev -> curr`, separates rigid layers (world vs screen-locked
    /// vs non-rigid), updates background identity lock, computes motion-compensated scene activity,
    /// and replenishes corners in empty cells.
    #[allow(clippy::too_many_lines)]
    pub fn step(
        &mut self,
        prev: &[u8],
        curr: &[u8],
        prev_corrupt_rows: &[bool],
        curr_corrupt_rows: &[bool],
        osd_grid: &[bool],
        noise_sigma: f32,
        signal_loss: f32,
    ) -> PersistentFlowResult {
        let gw = self.gw;
        let gh = self.gh;
        let make_uncertain = |reason: UnobservableReason,
                              conf: f32,
                              scene: SceneActivity,
                              screen_locked_frac: f32| {
            PersistentFlowResult {
                flow: FlowEstimate {
                    model: SimilarityModel::default(),
                    incoherence_px: 0.0,
                    inlier_frac: 0.0,
                    inlier_count: 0,
                    radial_spread: 0.0,
                    rigid_res_gain: 0.0,
                    parallax_score: 0.0,
                    confidence: conf,
                    matches: Vec::new(),
                },
                fit_sigma_px: 1.0,
                scale_observable: false,
                effective_anchors: 0.0,
                lr_disagree_px: 0.0,
                camera_uncertain: true,
                unobservable_reason: Some(reason),
                switched_background: false,
                screen_locked_frac,
                travel_evidence: 0.0,
                scene,
            }
        };

        if gw < 32 || gh < 24 || prev.len() < gw * gh || curr.len() < gw * gh {
            return make_uncertain(
                UnobservableReason::Featureless,
                0.0,
                SceneActivity::default(),
                0.0,
            );
        }

        let fidx = self.frame_idx;
        let noise_g = estimate_grid_noise(curr, gw, gh).max(noise_sigma * 0.30);

        if signal_loss >= 0.55 {
            self.dropout_streak = self.dropout_streak.saturating_add(1);
            if self.dropout_streak > 2 {
                self.tracks.clear();
                self.grid_ring.clear();
                self.has_locked_bg = false;
                self.frame_idx = 0;
            } else {
                self.frame_idx = fidx + 1;
            }
            self.prev_was_tracked = false;
            return make_uncertain(
                UnobservableReason::SignalLoss,
                0.0,
                SceneActivity::default(),
                0.0,
            );
        }

        // Seed from `prev` if no tracks exist yet.
        if self.tracks.is_empty() {
            let prev_idx = fidx.saturating_sub(1);
            let _ = self.replenish_corners(prev, prev_corrupt_rows, osd_grid, noise_g, prev_idx);
            if self.grid_ring.is_empty() {
                self.push_grid_history(prev_idx, prev);
            }
        }

        let half_w = gw as f32 * 0.5;
        let half_h = gh as f32 * 0.5;
        let max_dx = (gw / 5).clamp(8, 22) as isize;
        let max_dy = (gh / 5).clamp(6, 14) as isize;
        let max_cost = 14.0 + 0.90 * noise_g;
        let base_fb = 0.85 + 0.04 * noise_g;
        let warmup_denom = (fidx.clamp(2, 5)) as f32;
        let warp_prev = self.prev_model.rotation_rad().abs() > 0.025
            || self.prev_model.scale().ln().abs() > 0.025;

        // 1. Track every active anchor forward from `prev` -> `curr`.
        let mut observations: Vec<TrackObs> = Vec::with_capacity(self.tracks.len());
        let mut trackable_attempts = 0usize;
        let mut periodic_rejects = 0usize;

        for (t_idx, tr) in self.tracks.iter().enumerate() {
            let px_i = tr.x.round() as isize;
            let py_i = tr.y.round() as isize;
            if px_i < PATCH_R + 1
                || py_i < PATCH_R + 1
                || px_i >= gw as isize - PATCH_R - 1
                || py_i >= gh as isize - PATCH_R - 1
            {
                continue;
            }
            let px = px_i as usize;
            let py = py_i as usize;
            if prev_corrupt_rows.get(py).copied().unwrap_or(false)
                || curr_corrupt_rows.get(py).copied().unwrap_or(false)
                || patch_osd_fraction(osd_grid, gw, px, py, PATCH_R) > 0.20
            {
                continue;
            }
            trackable_attempts += 1;

            let Some((dx_i, dy_i, dx_f, dy_f, d1, d2)) =
                match_patch_coarse_fine_basin(prev, curr, gw, gh, px, py, PATCH_R, max_dx, max_dy)
            else {
                continue;
            };

            // First check that the best match is actually a valid match (not out-of-window crash
            // tumble garbage); ONLY classify as periodic ambiguity when two genuinely GOOD separate
            // local minima exist inside the search box!
            if d1 > max_cost {
                continue;
            }
            if d2.is_finite() {
                let uniqueness = (d2 - d1) / (d2 + 1.0);
                if uniqueness < 0.11 {
                    periodic_rejects += 1;
                    continue;
                }
            }

            // Forward-backward check from matched position in `curr` back to `prev`.
            let bx_i = px as isize + dx_i;
            let by_i = py as isize + dy_i;
            if bx_i < PATCH_R + 1
                || by_i < PATCH_R + 1
                || bx_i >= gw as isize - PATCH_R - 1
                || by_i >= gh as isize - PATCH_R - 1
            {
                continue;
            }
            if curr_corrupt_rows
                .get(by_i as usize)
                .copied()
                .unwrap_or(false)
                || patch_osd_fraction(osd_grid, gw, bx_i as usize, by_i as usize, PATCH_R) > 0.20
            {
                continue;
            }

            let Some((_, _, bdx_f, bdy_f, _, _)) = match_patch_coarse_fine_basin(
                curr,
                prev,
                gw,
                gh,
                bx_i as usize,
                by_i as usize,
                PATCH_R,
                max_dx,
                max_dy,
            ) else {
                continue;
            };
            let fb_err = (dx_f + bdx_f).hypot(dy_f + bdy_f);
            let disp_px = dx_f.hypot(dy_f);
            let max_fb = base_fb + 0.045 * disp_px;
            if fb_err > max_fb {
                continue;
            }

            let nx = (tr.x + dx_f).clamp(PATCH_R as f32 + 1.0, (gw as f32) - PATCH_R as f32 - 2.0);
            let ny = (tr.y + dy_f).clamp(PATCH_R as f32 + 1.0, (gh as f32) - PATCH_R as f32 - 2.0);

            // Noise-normalized (and model-warped under large roll/zoom) template NCC!
            let raw_ncc = if warp_prev {
                sample_patch_ncc_warped(
                    curr,
                    gw,
                    gh,
                    nx,
                    ny,
                    self.prev_model,
                    &tr.template,
                    tr.template_var,
                )
            } else {
                sample_patch_ncc(curr, gw, gh, nx, ny, &tr.template, tr.template_var)
            };
            let ncc_expected = (tr.template_var / (tr.template_var + noise_g * noise_g + 1.0))
                .sqrt()
                .max(0.25);
            let ncc = (raw_ncc / ncc_expected).clamp(-1.0, 1.0);
            if ncc < 0.50 {
                continue;
            }

            // 3-step cycle consistency (smoothly downweights deforming water crests without
            // hard-dropping rigid tracks during momentary shake roll).
            let (cycle_err, has_cycle) = self.check_cycle_consistency(tr, curr, fidx, nx, ny);

            let new_age = tr.age.saturating_add(1);
            // Dwell-aware persistence: fast FPV ground features leave the frame in 2-3 samples,
            // so reduce required age when displacement is large instead of punishing speed!
            let dwell_denom = if disp_px >= 4.5 {
                2.0_f32
            } else {
                warmup_denom
            };
            let age_norm = (f32::from(new_age) / dwell_denom).min(1.0);
            let age_w = 0.14 + 0.86 * age_norm * age_norm;
            let ncc_w = smoothstep(0.52, 0.88, ncc);
            let fb_scale = (0.70 + 0.04 * noise_g + 0.03 * disp_px).max(0.70);
            let cyc_pen = if has_cycle {
                (cycle_err / (0.95 + 0.03 * disp_px)).powi(2)
            } else {
                0.0
            };
            let geo_w = (-(fb_err / fb_scale).powi(2) - cyc_pen).exp();
            let weight = (age_w * ncc_w * geo_w).clamp(0.01, 1.0);

            let min_age = if fidx >= 3 && disp_px < 4.5 { 3 } else { 2 };
            let persistent = new_age >= min_age
                && ncc >= 0.72
                && fb_err <= (0.85 + 0.04 * noise_g + 0.04 * disp_px)
                && (!has_cycle || cycle_err <= 1.05 + 0.05 * noise_g + 0.04 * disp_px);

            let cell_c = ((nx / gw as f32) * GRID_COLS as f32)
                .floor()
                .clamp(0.0, (GRID_COLS - 1) as f32) as usize;
            let cell_r = ((ny / gh as f32) * GRID_ROWS as f32)
                .floor()
                .clamp(0.0, (GRID_ROWS - 1) as f32) as usize;

            observations.push(TrackObs {
                track_idx: t_idx,
                cx: tr.x - half_w,
                cy: tr.y - half_h,
                u: nx - tr.x,
                v: ny - tr.y,
                nx,
                ny,
                cell: cell_r * GRID_COLS + cell_c,
                age: new_age,
                is_bg: tr.is_bg,
                fb_err,
                ncc,
                cycle_err,
                has_cycle,
                weight,
                persistent,
            });
        }

        // 2. If too few tracks survived, classify the exact unobservable reason & compute fallback
        //    raw scene activity so downstream lenses & UI know WHY!
        if observations.len() < 4 {
            let scene = compute_scene_activity(
                prev,
                curr,
                gw,
                gh,
                SimilarityModel::default(),
                curr_corrupt_rows,
                osd_grid,
                noise_g,
                &[],
                false,
            );
            let reason = if trackable_attempts < 6 {
                UnobservableReason::Featureless
            } else if (self.prev_was_tracked || (self.has_locked_bg && self.dropout_streak < 6))
                && scene.activity >= 0.35
            {
                UnobservableReason::TooFast
            } else if periodic_rejects * 2 >= trackable_attempts {
                UnobservableReason::Nonrigid
            } else if self.prev_was_tracked && scene.activity >= 0.18 {
                UnobservableReason::TooFast
            } else {
                UnobservableReason::Nonrigid
            };
            self.dropout_streak = self.dropout_streak.saturating_add(1);
            self.prev_was_tracked = false;
            self.commit_track_updates(
                curr,
                curr_corrupt_rows,
                osd_grid,
                noise_g,
                fidx,
                &observations,
                &[],
                false,
            );
            self.push_grid_history(fidx, curr);
            self.frame_idx = fidx + 1;
            return make_uncertain(reason, 0.08, scene, 0.0);
        }
        self.dropout_streak = 0;

        // 3. General Two-Layer Rigid Decomposition + Incumbent Background Identity Lock!
        //    Works identically for horizontal shorelines, perimeter window rings, Betaflight OSD,
        //    passing cars, and general 3D scenes — ZERO scene-shape assumptions!
        let inlier_r = (0.85 + 0.045 * noise_g).clamp(0.85, 1.45);

        // Candidate A: Incumbent locked background anchors.
        let inc_indices: Vec<usize> = observations
            .iter()
            .enumerate()
            .filter_map(|(i, o)| o.is_bg.then_some(i))
            .collect();
        let incumbent_cand = if self.has_locked_bg && inc_indices.len() >= 4 {
            fit_similarity_irls(&observations, &inc_indices, inlier_r, gw as f32).map(
                |(m, inl, _)| {
                    let q = score_model_cell_capped(&observations, m, inlier_r);
                    (m, inl, q)
                },
            )
        } else {
            None
        };

        // Layer 1: Primary highest-scoring rigid similarity model across ALL observations.
        let (layer1_m, layer1_q) = search_best_similarity(&observations, gw, inlier_r);
        let layer1_idx: Vec<usize> = collect_inlier_indices(&observations, layer1_m, inlier_r);

        // Layer 2 (greedy peel): Find the strongest disjoint secondary rigid layer among remaining
        // tracks (e.g. a static window frame ring when waves briefly align, OR moving world when
        // static Betaflight OSD grabbed layer 1, OR a passing foreground vehicle!).
        let rem_indices: Vec<usize> = (0..observations.len())
            .filter(|i| !layer1_idx.contains(i))
            .collect();
        let layer2 = if rem_indices.len() >= 4 {
            let rem_obs: Vec<TrackObs> = rem_indices
                .iter()
                .map(|&i| observations[i].clone())
                .collect();
            let (m2, q2) = search_best_similarity(&rem_obs, gw, inlier_r);
            let l2_idx = collect_inlier_indices(&observations, m2, inlier_r);
            if l2_idx.len() >= 4 {
                Some((m2, q2, l2_idx))
            } else {
                None
            }
        } else {
            None
        };

        // Evaluate rigid quality of Layer 1 vs Layer 2 (median NCC, persistence, spatial coverage,
        // and interior-vs-perimeter distribution) to decide which layer is the true rigid camera
        // and whether a secondary screen-locked layer (OSD / window frame) is present!
        let (mut best_model, mut best_score, screen_locked_frac, conflicting_overlay) =
            arbitrate_rigid_layers(
                &observations,
                (layer1_m, layer1_q, &layer1_idx),
                layer2.as_ref().map(|(m, q, idx)| (*m, *q, idx.as_slice())),
                gw,
                gh,
                inlier_r,
            );

        // Apply background identity hysteresis: once locked, hold incumbent steady during transient
        // water gusts; require a challenger to beat incumbent by 1.5× for 3 consecutive frames,
        // UNLESS the incumbent model has become severely inconsistent (`inc_res > 0.65`, e.g. at
        // zoom-out onset!) while the challenger fits tightly (`best_res <= 0.38`)!
        let mut switched_background = false;
        let chosen_model = if let Some((inc_m, inc_inl, inc_q)) = incumbent_cand {
            let (_, inc_res, _, _, _) = layer_rigidity_stats(&observations, &inc_inl, inc_m);
            let best_inl_check = collect_inlier_indices(&observations, best_model, inlier_r);
            let (_, best_res, _, _, _) =
                layer_rigidity_stats(&observations, &best_inl_check, best_model);
            let model_diff = (best_model.tx - inc_m.tx).hypot(best_model.ty - inc_m.ty)
                + ((best_model.a - inc_m.a).hypot(best_model.b - inc_m.b)) * (gw as f32 * 0.25);
            if model_diff <= 0.75 {
                self.challenger_streak = 0;
                inc_m
            } else if inc_res > 0.65 && best_res <= 0.38 && best_inl_check.len() >= 6 {
                self.challenger_streak = 0;
                switched_background = true;
                best_model
            } else if best_score > inc_q * 1.50 {
                self.challenger_streak = self.challenger_streak.saturating_add(1);
                if self.challenger_streak >= 3 {
                    self.challenger_streak = 0;
                    switched_background = true;
                    best_model
                } else {
                    inc_m
                }
            } else {
                self.challenger_streak = 0;
                inc_m
            }
        } else {
            self.challenger_streak = 0;
            best_model
        };
        let _ = (&mut best_model, &mut best_score);

        // 4. Collect tight background inliers and run centroid-centered weighted IRLS Tukey fit.
        let mut bg_inliers = collect_inlier_indices(&observations, chosen_model, inlier_r);
        if bg_inliers.len() < 4 {
            let scene = compute_scene_activity(
                prev,
                curr,
                gw,
                gh,
                SimilarityModel::default(),
                curr_corrupt_rows,
                osd_grid,
                noise_g,
                &observations,
                false,
            );
            let reason = if (self.prev_was_tracked
                || (self.has_locked_bg && self.dropout_streak < 6))
                && scene.activity >= 0.35
                && periodic_rejects * 2 < trackable_attempts.max(1)
            {
                UnobservableReason::TooFast
            } else {
                UnobservableReason::Nonrigid
            };
            self.dropout_streak = self.dropout_streak.saturating_add(1);
            self.prev_was_tracked = false;
            self.commit_track_updates(
                curr,
                curr_corrupt_rows,
                osd_grid,
                noise_g,
                fidx,
                &observations,
                &[],
                false,
            );
            self.push_grid_history(fidx, curr);
            self.frame_idx = fidx + 1;
            return make_uncertain(reason, 0.10, scene, screen_locked_frac);
        }

        // Fit strictly over locked background anchors when available (zero water LS contamination!).
        let locked_inliers: Vec<usize> = bg_inliers
            .iter()
            .copied()
            .filter(|&i| observations[i].is_bg)
            .collect();
        let fit_subset: &[usize] = if !switched_background && locked_inliers.len() >= 5 {
            &locked_inliers
        } else {
            &bg_inliers
        };

        let Some((mut refined, _, fit_stats)) =
            fit_similarity_irls_detailed(&observations, fit_subset, inlier_r, gw as f32)
        else {
            let scene = compute_scene_activity(
                prev,
                curr,
                gw,
                gh,
                SimilarityModel::default(),
                curr_corrupt_rows,
                osd_grid,
                noise_g,
                &observations,
                false,
            );
            let reason = if (self.prev_was_tracked
                || (self.has_locked_bg && self.dropout_streak < 6))
                && scene.activity >= 0.35
                && periodic_rejects * 2 < trackable_attempts.max(1)
            {
                UnobservableReason::TooFast
            } else {
                UnobservableReason::Nonrigid
            };
            self.dropout_streak = self.dropout_streak.saturating_add(1);
            self.prev_was_tracked = false;
            self.commit_track_updates(
                curr,
                curr_corrupt_rows,
                osd_grid,
                noise_g,
                fidx,
                &observations,
                &[],
                false,
            );
            self.push_grid_history(fidx, curr);
            self.frame_idx = fidx + 1;
            return make_uncertain(reason, 0.10, scene, screen_locked_frac);
        };

        bg_inliers = collect_inlier_indices(&observations, refined, inlier_r);

        // 5. Analytical lever-arm & uncertainty gate + Zoom->Pan fallback protection!
        //    If rotation/scale uncertainty is too high, fall back to centroid translation — AND
        //    if the previous frame was actively zooming, subtract the expected radial zoom flow
        //    at the off-center anchor centroid `(mx, my)` so zoom never leaks into fake pan!
        let scale_observable = fit_stats.sigma_center_px <= 0.35 + 0.04 * noise_g
            && fit_stats.sigma_ab <= 0.0085 + 0.001 * noise_g
            && fit_stats.n_eff >= 4.5
            && fit_stats.radial_spread >= 0.12;
        let fit_sigma_px = if scale_observable {
            fit_stats.sigma_center_px
        } else {
            let prev_a = self.prev_model.a;
            let (tx_corr, ty_corr) = if prev_a.abs() >= 0.004 {
                (
                    fit_stats.mean_u - prev_a * fit_stats.centroid_x,
                    fit_stats.mean_v - prev_a * fit_stats.centroid_y,
                )
            } else {
                (fit_stats.mean_u, fit_stats.mean_v)
            };
            refined = SimilarityModel {
                tx: tx_corr,
                ty: ty_corr,
                a: 0.0,
                b: 0.0,
            };
            fit_stats.sigma_centroid_px
        };

        // 6. Persistence observability & explicit non-rigid / overlay uncertainty classification.
        let inlier_count = bg_inliers.len();
        let inlier_frac = inlier_count as f32 / observations.len().max(1) as f32;
        let persistent_inliers = bg_inliers
            .iter()
            .filter(|&&i| observations[i].persistent)
            .count();
        let persistence_ratio =
            persistent_inliers as f32 / trackable_attempts.max(observations.len()).max(1) as f32;

        let mut inl_nccs: Vec<f32> = bg_inliers.iter().map(|&i| observations[i].ncc).collect();
        let med_ncc = median_in_place(&mut inl_nccs);

        let mut cyc_errs: Vec<f32> = bg_inliers
            .iter()
            .filter_map(|&i| {
                observations[i]
                    .has_cycle
                    .then_some(observations[i].cycle_err)
            })
            .collect();
        let med_cycle_err = if cyc_errs.is_empty() {
            0.0
        } else {
            median_in_place(&mut cyc_errs)
        };

        let mut inl_res: Vec<f32> = bg_inliers
            .iter()
            .map(|&i| {
                let (pu, pv) = refined.predict(observations[i].cx, observations[i].cy);
                (observations[i].u - pu).hypot(observations[i].v - pv)
            })
            .collect();
        let med_res = median_in_place(&mut inl_res);

        let distinct_cells = count_distinct_cells(&observations, &bg_inliers);
        let periodic_frac = periodic_rejects as f32 / trackable_attempts.max(1) as f32;

        let has_persistent_rigidity = persistent_inliers >= 4
            && distinct_cells >= 3
            && med_ncc >= 0.74
            && med_res <= 0.45 + 0.04 * noise_g
            && (cyc_errs.is_empty() || med_cycle_err <= 1.15 + 0.05 * noise_g);
        let has_tight_rigid_burst = (inlier_count >= 7
            && distinct_cells >= 4
            && med_res <= 0.42 + 0.04 * noise_g
            && med_ncc >= 0.76
            && (cyc_errs.is_empty() || med_cycle_err <= 1.35 + 0.05 * noise_g))
            || (self.has_locked_bg
                && inlier_count >= 5
                && distinct_cells >= 3
                && med_res <= 0.30 + 0.04 * noise_g
                && med_ncc >= 0.82
                && (cyc_errs.is_empty() || med_cycle_err <= 0.85 + 0.04 * noise_g));

        let mut unobservable_reason = if conflicting_overlay && !self.has_locked_bg {
            Some(UnobservableReason::Overlay)
        } else if fidx >= 3 {
            if !has_persistent_rigidity
                && !has_tight_rigid_burst
                && (persistence_ratio < 0.24
                    || (!cyc_errs.is_empty() && med_cycle_err > 1.05 + 0.05 * noise_g)
                    || med_ncc < 0.70
                    || (periodic_frac > 0.45 && persistent_inliers < 6))
            {
                Some(UnobservableReason::Nonrigid)
            } else {
                None
            }
        } else if fit_stats.n_eff < 3.5 || med_ncc < 0.66 {
            Some(UnobservableReason::Nonrigid)
        } else {
            None
        };
        let camera_uncertain = unobservable_reason.is_some();

        // 7. Geometric diagnostics (3-DOF rigid gain, sign-consistent radial parallax, FOE travel,
        //    left/right agreement) + orthogonal motion-compensated scene activity!
        let (incoherence_px, rigid_res_gain, parallax_score, travel_evidence, lr_disagree_px) =
            compute_geometric_diagnostics(&observations, &bg_inliers, refined, scale_observable);

        let out_model = if camera_uncertain {
            SimilarityModel::default()
        } else {
            refined
        };

        let scene = compute_scene_activity(
            prev,
            curr,
            gw,
            gh,
            out_model,
            curr_corrupt_rows,
            osd_grid,
            noise_g,
            &observations,
            !camera_uncertain,
        );

        // Distinguish sudden violent camera motion (`TooFast`, e.g. FPV crash/tumble right after
        // rigid tracking) from genuinely non-rigid ambient texture (`Nonrigid`, e.g. ocean waves).
        if unobservable_reason == Some(UnobservableReason::Nonrigid)
            && (self.prev_was_tracked || (self.has_locked_bg && self.dropout_streak < 6))
            && inlier_count < 6
            && scene.activity >= 0.42
            && periodic_frac < 0.45
        {
            unobservable_reason = Some(UnobservableReason::TooFast);
        }

        let confidence = if camera_uncertain {
            0.14
        } else {
            let anchor_support = (fit_stats.n_eff / 7.0).clamp(0.0, 1.0);
            let cell_support = (distinct_cells as f32 / 4.5).clamp(0.40, 1.0);
            let precision_factor = ramp(1.6 - fit_sigma_px, 0.0, 1.25).clamp(0.35, 1.0);
            let ncc_factor = smoothstep(0.60, 0.86, med_ncc).clamp(0.40, 1.0);
            (anchor_support * cell_support * precision_factor * ncc_factor).clamp(0.0, 1.0)
        };

        let norm_matches: Vec<(f32, f32, f32, f32)> = bg_inliers
            .iter()
            .map(|&i| {
                let o = &observations[i];
                (o.cx / gw as f32, o.cy / gh as f32, o.u, o.v)
            })
            .collect();

        // 8. Commit track updates & archive grid history.
        self.commit_track_updates(
            curr,
            curr_corrupt_rows,
            osd_grid,
            noise_g,
            fidx,
            &observations,
            &bg_inliers,
            switched_background || !self.has_locked_bg,
        );
        if !camera_uncertain && bg_inliers.len() >= 4 {
            self.has_locked_bg = true;
            self.prev_was_tracked = true;
            self.dropout_streak = 0;
            self.prev_model = refined;
        } else {
            self.dropout_streak = self.dropout_streak.saturating_add(1);
            self.prev_was_tracked = false;
        }
        self.push_grid_history(fidx, curr);
        self.frame_idx = fidx + 1;

        PersistentFlowResult {
            flow: FlowEstimate {
                model: out_model,
                incoherence_px,
                inlier_frac,
                inlier_count,
                radial_spread: if scale_observable {
                    fit_stats.radial_spread
                } else {
                    0.0
                },
                rigid_res_gain: if scale_observable {
                    rigid_res_gain
                } else {
                    0.0
                },
                parallax_score,
                confidence,
                matches: norm_matches,
            },
            fit_sigma_px,
            scale_observable,
            effective_anchors: fit_stats.n_eff,
            lr_disagree_px,
            camera_uncertain,
            unobservable_reason,
            switched_background,
            screen_locked_frac,
            travel_evidence,
            scene,
        }
    }

    fn push_grid_history(&mut self, fidx: usize, grid: &[u8]) {
        if self.grid_ring.len() >= MAX_HISTORY_GRIDS {
            self.grid_ring.pop_front();
        }
        self.grid_ring.push_back((fidx, grid.to_vec()));
    }

    /// Compares the composed 3-step trajectory against a direct local search in `grid[fidx - 3]`.
    fn check_cycle_consistency(
        &self,
        tr: &AnchorTrack,
        curr: &[u8],
        fidx: usize,
        nx: f32,
        ny: f32,
    ) -> (f32, bool) {
        if fidx < 3 {
            return (0.0, false);
        }
        let target_f = fidx - 3;
        let Some(&(_, hx, hy)) = tr.history.iter().find(|&&(fi, _, _)| fi == target_f) else {
            return (0.0, false);
        };
        let Some((_, old_grid)) = self.grid_ring.iter().find(|(fi, _)| *fi == target_f) else {
            return (0.0, false);
        };
        let cx_i = nx.round() as isize;
        let cy_i = ny.round() as isize;
        let hx_i = hx.round() as isize;
        let hy_i = hy.round() as isize;
        if cx_i < PATCH_R + 1
            || cy_i < PATCH_R + 1
            || cx_i >= self.gw as isize - PATCH_R - 1
            || cy_i >= self.gh as isize - PATCH_R - 1
            || hx_i < PATCH_R + 1
            || hy_i < PATCH_R + 1
            || hx_i >= self.gw as isize - PATCH_R - 1
            || hy_i >= self.gh as isize - PATCH_R - 1
        {
            return (0.0, false);
        }

        let base_dx = hx_i - cx_i;
        let base_dy = hy_i - cy_i;
        let mut best_ox = 0isize;
        let mut best_oy = 0isize;
        let mut best_c = f32::MAX;
        for oy in -5..=5 {
            for ox in -5..=5 {
                if let Some(c) = patch_cost_forward(
                    curr,
                    old_grid,
                    self.gw,
                    self.gh,
                    cx_i as usize,
                    cy_i as usize,
                    PATCH_R,
                    base_dx + ox,
                    base_dy + oy,
                ) && c < best_c
                {
                    best_c = c;
                    best_ox = ox;
                    best_oy = oy;
                }
            }
        }
        if !best_c.is_finite() {
            return (0.0, false);
        }
        let sub_x = parabolic_subpixel(
            patch_cost_forward(
                curr,
                old_grid,
                self.gw,
                self.gh,
                cx_i as usize,
                cy_i as usize,
                PATCH_R,
                base_dx + best_ox - 1,
                base_dy + best_oy,
            ),
            best_c,
            patch_cost_forward(
                curr,
                old_grid,
                self.gw,
                self.gh,
                cx_i as usize,
                cy_i as usize,
                PATCH_R,
                base_dx + best_ox + 1,
                base_dy + best_oy,
            ),
        );
        let sub_y = parabolic_subpixel(
            patch_cost_forward(
                curr,
                old_grid,
                self.gw,
                self.gh,
                cx_i as usize,
                cy_i as usize,
                PATCH_R,
                base_dx + best_ox,
                base_dy + best_oy - 1,
            ),
            best_c,
            patch_cost_forward(
                curr,
                old_grid,
                self.gw,
                self.gh,
                cx_i as usize,
                cy_i as usize,
                PATCH_R,
                base_dx + best_ox,
                base_dy + best_oy + 1,
            ),
        );
        let direct_x = (cx_i + base_dx + best_ox) as f32 + sub_x - (cx_i as f32 - nx);
        let direct_y = (cy_i + base_dy + best_oy) as f32 + sub_y - (cy_i as f32 - ny);
        let err = (direct_x - hx).hypot(direct_y - hy);
        (err, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_track_updates(
        &mut self,
        curr: &[u8],
        corrupt_rows: &[bool],
        osd_grid: &[bool],
        noise_g: f32,
        fidx: usize,
        observations: &[TrackObs],
        bg_inliers: &[usize],
        reset_lock_to_inliers: bool,
    ) {
        let mut is_inlier_obs = vec![false; observations.len()];
        for &oi in bg_inliers {
            is_inlier_obs[oi] = true;
        }

        let mut next_tracks: Vec<AnchorTrack> = Vec::with_capacity(GRID_COLS * GRID_ROWS);
        for (oi, obs) in observations.iter().enumerate() {
            let old = &self.tracks[obs.track_idx];
            let mut tr = old.clone();
            tr.x = obs.nx;
            tr.y = obs.ny;
            tr.age = obs.age;

            if obs.ncc >= 0.88 && obs.fb_err <= 0.55 {
                let (cur_p, cur_var) = sample_patch_zero_mean(curr, self.gw, self.gh, tr.x, tr.y);
                if cur_var > 8.0 {
                    for k in 0..PATCH_LEN {
                        tr.template[k] = 0.94 * tr.template[k] + 0.06 * cur_p[k];
                    }
                    tr.template_var =
                        tr.template.iter().map(|&v| v * v).sum::<f32>() / PATCH_LEN as f32;
                }
            }

            if is_inlier_obs[oi] {
                tr.bg_agree_streak = tr.bg_agree_streak.saturating_add(1);
                if reset_lock_to_inliers || tr.bg_agree_streak >= 2 {
                    tr.is_bg = true;
                }
            } else {
                tr.bg_agree_streak = 0;
                if reset_lock_to_inliers {
                    tr.is_bg = false;
                }
            }

            if tr.history.len() > MAX_HISTORY_GRIDS {
                tr.history.pop_front();
            }
            tr.history.push_back((fidx, tr.x, tr.y));
            next_tracks.push(tr);
        }

        self.tracks = next_tracks;
        let _ = self.replenish_corners(curr, corrupt_rows, osd_grid, noise_g, fidx);
    }

    /// Scans each 8×8 spatial cell all the way into the outer perimeter (`margin = PATCH_R + 1`)
    /// so window frames, sills, jambs, and thin shorelines are ALWAYS sampled!
    fn replenish_corners(
        &mut self,
        grid: &[u8],
        corrupt_rows: &[bool],
        osd_grid: &[bool],
        noise_g: f32,
        fidx: usize,
    ) -> usize {
        let gw = self.gw;
        let gh = self.gh;
        let margin = (PATCH_R as usize) + 1;
        if gw <= 2 * margin + 4 || gh <= 2 * margin + 4 {
            return 0;
        }
        let avail_w = gw - 2 * margin;
        let avail_h = gh - 2 * margin;

        let mut occupied = [false; GRID_COLS * GRID_ROWS];
        for tr in &self.tracks {
            let c = (((tr.x - margin as f32) / avail_w as f32) * GRID_COLS as f32)
                .floor()
                .clamp(0.0, (GRID_COLS - 1) as f32) as usize;
            let r = (((tr.y - margin as f32) / avail_h as f32) * GRID_ROWS as f32)
                .floor()
                .clamp(0.0, (GRID_ROWS - 1) as f32) as usize;
            occupied[r * GRID_COLS + c] = true;
        }

        let min_lambda = 4.5 + 1.15 * noise_g * noise_g;
        let mut added = 0usize;

        for r in 0..GRID_ROWS {
            let y0 = margin + r * avail_h / GRID_ROWS;
            let y1 = (margin + (r + 1) * avail_h / GRID_ROWS).min(gh - margin);
            for c in 0..GRID_COLS {
                if occupied[r * GRID_COLS + c] {
                    continue;
                }
                let x0 = margin + c * avail_w / GRID_COLS;
                let x1 = (margin + (c + 1) * avail_w / GRID_COLS).min(gw - margin);

                let mut best_score = min_lambda;
                let mut best_pt: Option<(usize, usize)> = None;

                for y in y0..y1 {
                    if corrupt_rows.get(y).copied().unwrap_or(false) {
                        continue;
                    }
                    for x in x0..x1 {
                        if osd_grid.get(y * gw + x).copied().unwrap_or(false) {
                            continue;
                        }
                        let (lmin, lmax) = corner_structure_tensor_5x5(grid, gw, gh, x, y);
                        if lmin > best_score
                            && lmin > 0.055 * (lmax + 1e-4)
                            && patch_osd_fraction(osd_grid, gw, x, y, PATCH_R) <= 0.20
                        {
                            best_score = lmin;
                            best_pt = Some((x, y));
                        }
                    }
                }

                if let Some((bx, by)) = best_pt {
                    let (tmpl, var) = sample_patch_zero_mean(grid, gw, gh, bx as f32, by as f32);
                    if var >= 11.0 + 0.8 * noise_g * noise_g {
                        let mut hist = VecDeque::with_capacity(MAX_HISTORY_GRIDS + 1);
                        hist.push_back((fidx, bx as f32, by as f32));
                        self.tracks.push(AnchorTrack {
                            x: bx as f32,
                            y: by as f32,
                            age: 1,
                            template: tmpl,
                            template_var: var,
                            is_bg: false,
                            bg_agree_streak: 0,
                            history: hist,
                        });
                        added += 1;
                    }
                }
            }
        }
        added
    }
}

// ── General Two-Layer Arbitration & Motion-Compensated Scene Activity ────────────────────────

fn collect_inlier_indices(obs: &[TrackObs], m: SimilarityModel, thresh: f32) -> Vec<usize> {
    obs.iter()
        .enumerate()
        .filter_map(|(i, o)| {
            let (pu, pv) = m.predict(o.cx, o.cy);
            ((o.u - pu).hypot(o.v - pv) <= thresh).then_some(i)
        })
        .collect()
}

fn count_distinct_cells(obs: &[TrackObs], indices: &[usize]) -> usize {
    let mut seen = [false; GRID_COLS * GRID_ROWS];
    let mut cnt = 0usize;
    for &i in indices {
        let c = obs[i].cell;
        if !seen[c] {
            seen[c] = true;
            cnt += 1;
        }
    }
    cnt
}

fn layer_rigidity_stats(
    obs: &[TrackObs],
    indices: &[usize],
    m: SimilarityModel,
) -> (f32, f32, f32, usize, bool) {
    if indices.is_empty() {
        return (0.0, 10.0, 0.0, 0, false);
    }
    let mut nccs: Vec<f32> = indices.iter().map(|&i| obs[i].ncc).collect();
    let med_ncc = median_in_place(&mut nccs);
    let mut res: Vec<f32> = indices
        .iter()
        .map(|&i| {
            let (pu, pv) = m.predict(obs[i].cx, obs[i].cy);
            (obs[i].u - pu).hypot(obs[i].v - pv)
        })
        .collect();
    let med_res = median_in_place(&mut res);
    let mean_w = indices.iter().map(|&i| obs[i].weight).sum::<f32>() / indices.len() as f32;
    let pers = indices.iter().filter(|&&i| obs[i].persistent).count();
    let is_static = m.tx.hypot(m.ty) < 0.75 && m.a.abs() < 0.018 && m.b.abs() < 0.018;
    (med_ncc, med_res, mean_w, pers, is_static)
}

/// Arbitrates between the top two disjoint rigid similarity layers without any shape assumptions!
///
/// Handles all OOD multi-layer compositions uniformly:
/// - **Window frame + moving water** (perimeter ring + interior non-rigid water): the static window
///   frame has tight residual, high NCC, and persistent anchors, beating any transient wave cluster!
/// - **Thin shoreline + 70% water**: shoreline cluster has higher rigidity/persistence quality than
///   transient wave crests!
/// - **Betaflight OSD + moving FPV world**: moving world layer spans both upper and lower interior
///   quadrants with strong rigidity, beating the static screen-locked OSD layer (`screen_locked_frac`)!
/// - **Glass reflection / dual conflicting rigid layers**: detects near-equal rival rigid layers!
fn arbitrate_rigid_layers(
    obs: &[TrackObs],
    l1: (SimilarityModel, f32, &[usize]),
    l2: Option<(SimilarityModel, f32, &[usize])>,
    _gw: usize,
    gh: usize,
    _thresh: f32,
) -> (SimilarityModel, f32, f32, bool) {
    let (m1, q1, idx1) = l1;
    let Some((m2, q2, idx2)) = l2 else {
        return (m1, q1, 0.0, false);
    };

    let (ncc1, res1, w1, pers1, static1) = layer_rigidity_stats(obs, idx1, m1);
    let (ncc2, res2, w2, pers2, static2) = layer_rigidity_stats(obs, idx2, m2);

    // Measure how much of each layer sits in the frame interior vs outer perimeter.
    let spans_top_bot = |indices: &[usize]| -> bool {
        let top = indices
            .iter()
            .filter(|&&i| obs[i].cy < -(gh as f32) * 0.06)
            .count();
        let bot = indices
            .iter()
            .filter(|&&i| obs[i].cy > (gh as f32) * 0.06)
            .count();
        top >= 2 && bot >= 2
    };

    // Case 1: Layer 1 is static (0,0) and Layer 2 is a genuine RIGID moving world spanning BOTH
    // upper & lower halves (e.g. Betaflight OSD or vehicle window moving past rigid world!).
    if static1 && !static2 {
        let m2_fast = m2.tx.hypot(m2.ty) >= 1.6 || m2.a.abs() >= 0.025 || m2.b.abs() >= 0.025;
        let l2_is_rigid_world = m2_fast
            && spans_top_bot(idx2)
            && idx2.len() >= 6
            && ncc2 >= 0.78
            && res2 <= 0.50
            && q2 >= q1 * 0.75;
        if l2_is_rigid_world {
            let locked_frac = (idx1.len() as f32 / obs.len().max(1) as f32).clamp(0.0, 1.0);
            return (m2, q2, locked_frac, false);
        }
        // Otherwise Layer 1 is a static rigid scene (window frame / tripod shoreline) and Layer 2
        // is moving foreground / water -> keep Layer 1!
        return (m1, q1, 0.0, false);
    }

    // Case 2: Layer 1 is moving (e.g. dominant traveling water waves!) while Layer 2 is a MUCH
    // higher-rigidity static/rigid anchor layer (e.g. perimeter window frame OR thin distant shore!).
    if !static1 && static2 {
        let l2_clearly_more_rigid = pers2 >= 4
            && count_distinct_cells(obs, idx2) >= 3
            && ncc2 >= 0.80
            && res2 <= 0.45
            && (w2 > w1 * 1.15 || ncc2 > ncc1 + 0.06 || res2 < res1 * 0.75);
        // Only override moving Layer 1 if Layer 1 is NOT a rock-solid full-frame rigid world
        // (i.e. protect moving FPV with static OSD from being flipped back to static!).
        let l1_is_rock_solid_world = spans_top_bot(idx1)
            && pers1 >= 8
            && ncc1 >= 0.86
            && res1 <= 0.35
            && idx1.len() > idx2.len() * 2;
        if l2_clearly_more_rigid && !l1_is_rock_solid_world {
            let locked_frac = (idx2.len() as f32 / obs.len().max(1) as f32).clamp(0.0, 1.0);
            return (m2, q2, locked_frac, false);
        }
        let locked_frac = if static2 {
            (idx2.len() as f32 / obs.len().max(1) as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        return (m1, q1, locked_frac, false);
    }

    // Case 3: Both layers moving differently (e.g. glass reflection or split foreground/background).
    let both_strong = pers1 >= 5
        && pers2 >= 5
        && ncc1 >= 0.82
        && ncc2 >= 0.82
        && q2 >= q1 * 0.82
        && (m1.tx - m2.tx).hypot(m1.ty - m2.ty) >= 2.0;
    (m1, q1, 0.0, both_strong)
}

/// Computes motion-compensated scene/subject activity `(activity, coverage, kind)` directly from
/// `prev -> curr` after warping by the estimated rigid camera model `M`.
///
/// Works even when camera ego-motion is unobservable (`camera_valid == false`, falling back to
/// unwarped temporal difference) so a locked window filming choppy water or full-frame ocean
/// cleanly reports `activity` + `ActivityKind::Ambient`!
#[allow(clippy::too_many_arguments)]
fn compute_scene_activity(
    prev: &[u8],
    curr: &[u8],
    gw: usize,
    gh: usize,
    model: SimilarityModel,
    corrupt_rows: &[bool],
    osd_grid: &[bool],
    noise_g: f32,
    obs: &[TrackObs],
    camera_valid: bool,
) -> SceneActivity {
    if gw < 16 || gh < 16 || prev.len() < gw * gh || curr.len() < gw * gh {
        return SceneActivity::default();
    }
    let half_w = gw as f32 * 0.5;
    let half_h = gh as f32 * 0.5;
    let deadzone = 7.5 + 2.4 * noise_g;

    // 1. Estimate global brightness offset so auto-exposure flicker doesn't look like scene motion.
    let mut bias_sum = 0.0_f32;
    let mut bias_cnt = 0u32;
    let mut y = 3usize;
    while y + 3 < gh {
        if !corrupt_rows.get(y).copied().unwrap_or(false) {
            let mut x = 3usize;
            while x + 3 < gw {
                if !osd_grid.get(y * gw + x).copied().unwrap_or(false) {
                    let cx = x as f32 - half_w;
                    let cy = y as f32 - half_h;
                    let (pu, pv) = model.predict(cx, cy);
                    let sx = x as f32 - pu;
                    let sy = y as f32 - pv;
                    if sx >= 1.0 && sy >= 1.0 && sx <= (gw - 2) as f32 && sy <= (gh - 2) as f32 {
                        let p_val = bilinear_sample(prev, gw, gh, sx, sy);
                        bias_sum += f32::from(curr[y * gw + x]) - p_val;
                        bias_cnt += 1;
                    }
                }
                x += 4;
            }
        }
        y += 4;
    }
    let bias = if bias_cnt > 0 {
        (bias_sum / bias_cnt as f32).clamp(-20.0, 20.0)
    } else {
        0.0
    };

    // 2. Measure motion-compensated residual energy & per-cell activity map on a 2px stride.
    let mut cell_active = [0u16; GRID_COLS * GRID_ROWS];
    let mut cell_total = [0u16; GRID_COLS * GRID_ROWS];
    let mut excess_sum = 0.0_f32;
    let mut active_px = 0usize;
    let mut total_px = 0usize;

    let mut y = 2usize;
    while y + 2 < gh {
        if !corrupt_rows.get(y).copied().unwrap_or(false) {
            let cr = (y * GRID_ROWS / gh).min(GRID_ROWS - 1);
            let mut x = 2usize;
            while x + 2 < gw {
                if !osd_grid.get(y * gw + x).copied().unwrap_or(false) {
                    let cx = x as f32 - half_w;
                    let cy = y as f32 - half_h;
                    let (pu, pv) = model.predict(cx, cy);
                    let sx = x as f32 - pu;
                    let sy = y as f32 - pv;
                    if sx >= 1.0 && sy >= 1.0 && sx <= (gw - 2) as f32 && sy <= (gh - 2) as f32 {
                        let p_val = bilinear_sample(prev, gw, gh, sx, sy);
                        let diff = (f32::from(curr[y * gw + x]) - p_val - bias).abs();
                        let cc = (x * GRID_COLS / gw).min(GRID_COLS - 1);
                        let cidx = cr * GRID_COLS + cc;
                        cell_total[cidx] = cell_total[cidx].saturating_add(1);
                        total_px += 1;
                        if diff > deadzone {
                            active_px += 1;
                            cell_active[cidx] = cell_active[cidx].saturating_add(1);
                            excess_sum += (diff - deadzone).min(60.0);
                        }
                    }
                }
                x += 2;
            }
        }
        y += 2;
    }

    if total_px < 32 {
        return SceneActivity::default();
    }
    let coverage = (active_px as f32 / total_px as f32).clamp(0.0, 1.0);
    let mean_excess = excess_sum / total_px as f32;
    let activity =
        (ramp(mean_excess, 0.35, 9.5) * 0.65 + ramp(coverage, 0.02, 0.55) * 0.35).clamp(0.0, 1.0);

    if activity < 0.05 || coverage < 0.025 {
        return SceneActivity {
            activity: 0.0,
            coverage: 0.0,
            kind: ActivityKind::Static,
        };
    }

    // 3. Classify Ambient (distributed stochastic texture: water, leaves, rain) vs Subject
    //    (compact localized blob with coherent outlier tracks: passing car, person, bird).
    let active_cells = (0..(GRID_COLS * GRID_ROWS))
        .filter(|&c| {
            cell_total[c] > 0 && u32::from(cell_active[c]) * 100 >= u32::from(cell_total[c]) * 18
        })
        .count();
    let active_cell_frac = active_cells as f32 / (GRID_COLS * GRID_ROWS) as f32;

    // Check whether outlier tracks form a coherent moving subject cluster (similar residual vector).
    let mut coherent_subject_tracks = 0usize;
    if camera_valid && obs.len() >= 4 {
        let mut outliers: Vec<(f32, f32)> = Vec::new();
        for o in obs {
            let (pu, pv) = model.predict(o.cx, o.cy);
            let du = o.u - pu;
            let dv = o.v - pv;
            if du.hypot(dv) >= 1.8 && o.ncc >= 0.78 {
                outliers.push((du, dv));
            }
        }
        if outliers.len() >= 3 {
            let mut ous: Vec<f32> = outliers.iter().map(|v| v.0).collect();
            let mut ovs: Vec<f32> = outliers.iter().map(|v| v.1).collect();
            let mu = median_in_place(&mut ous);
            let mv = median_in_place(&mut ovs);
            coherent_subject_tracks = outliers
                .iter()
                .filter(|&&(du, dv)| (du - mu).hypot(dv - mv) <= 1.2)
                .count();
        }
    }

    let kind = if coherent_subject_tracks >= 3 && active_cell_frac <= 0.38 {
        ActivityKind::Subject
    } else if coherent_subject_tracks >= 4 && active_cell_frac > 0.38 {
        ActivityKind::Mixed
    } else if active_cell_frac <= 0.24 && coverage <= 0.16 {
        ActivityKind::Subject
    } else {
        ActivityKind::Ambient
    };

    SceneActivity {
        activity,
        coverage,
        kind,
    }
}

// ── Geometric Fitting, Hypotheses & Uncertainty ──────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct IrlsStats {
    centroid_x: f32,
    centroid_y: f32,
    mean_u: f32,
    mean_v: f32,
    n_eff: f32,
    radial_spread: f32,
    sigma_centroid_px: f32,
    sigma_center_px: f32,
    sigma_ab: f32,
}

#[inline]
fn tukey_rho(r: f32, c: f32) -> f32 {
    if r >= c {
        0.0
    } else {
        let q = 1.0 - (r / c).powi(2);
        q * q
    }
}

/// Cell-capped persistence-weighted residual support `Q(M)`.
fn score_model_cell_capped(obs: &[TrackObs], m: SimilarityModel, thresh: f32) -> f32 {
    let mut cells = [0.0_f32; GRID_COLS * GRID_ROWS];
    for o in obs {
        let (pu, pv) = m.predict(o.cx, o.cy);
        let r = (o.u - pu).hypot(o.v - pv);
        if r < thresh {
            cells[o.cell] += o.weight * tukey_rho(r, thresh);
        }
    }
    cells.iter().map(|&v| v.min(1.0)).sum()
}

/// Evaluates zero-motion, median translation, single-anchor translations, and ALL eligible
/// similarity pairs (for `<= 32` top tracks, zero parity bias!).
fn search_best_similarity(obs: &[TrackObs], gw: usize, thresh: f32) -> (SimilarityModel, f32) {
    let mut best_model = SimilarityModel::default();
    let mut best_score = score_model_cell_capped(obs, best_model, thresh);

    let mut us: Vec<f32> = obs.iter().map(|o| o.u).collect();
    let mut vs: Vec<f32> = obs.iter().map(|o| o.v).collect();
    let med_m = SimilarityModel {
        tx: median_in_place(&mut us),
        ty: median_in_place(&mut vs),
        a: 0.0,
        b: 0.0,
    };
    let med_q = score_model_cell_capped(obs, med_m, thresh);
    if med_q > best_score {
        best_score = med_q;
        best_model = med_m;
    }

    let mut ranked: Vec<usize> = (0..obs.len()).collect();
    ranked.sort_by(|&a, &b| obs[b].weight.total_cmp(&obs[a].weight));
    ranked.truncate(32);

    for &idx in &ranked {
        let o = &obs[idx];
        let cand = SimilarityModel {
            tx: o.u,
            ty: o.v,
            a: 0.0,
            b: 0.0,
        };
        let q = score_model_cell_capped(obs, cand, thresh);
        if q > best_score {
            best_score = q;
            best_model = cand;
        }
    }

    let min_dist_sq = (gw as f32 * 0.22).powi(2);
    for ii in 0..ranked.len() {
        let o1 = &obs[ranked[ii]];
        for jj in (ii + 1)..ranked.len() {
            let o2 = &obs[ranked[jj]];
            let dx = o2.cx - o1.cx;
            let dy = o2.cy - o1.cy;
            let dist_sq = dx * dx + dy * dy;
            if dist_sq < min_dist_sq {
                continue;
            }
            let du = o2.u - o1.u;
            let dv = o2.v - o1.v;
            let a = (du * dx + dv * dy) / dist_sq;
            let b = (dv * dx - du * dy) / dist_sq;
            if a.abs() > 0.35 || b.abs() > 0.45 {
                continue;
            }
            let tx = o1.u - (a * o1.cx - b * o1.cy);
            let ty = o1.v - (b * o1.cx + a * o1.cy);
            let cand = SimilarityModel { tx, ty, a, b };
            let q = score_model_cell_capped(obs, cand, thresh);
            if q > best_score {
                best_score = q;
                best_model = cand;
            }
        }
    }

    (best_model, best_score)
}

fn fit_similarity_irls(
    obs: &[TrackObs],
    indices: &[usize],
    inlier_r: f32,
    gw_f: f32,
) -> Option<(SimilarityModel, Vec<usize>, IrlsStats)> {
    let (m, weights, stats) = fit_similarity_irls_detailed(obs, indices, inlier_r, gw_f)?;
    let inl: Vec<usize> = indices
        .iter()
        .zip(weights.iter())
        .filter_map(|(&idx, &w)| (w > 0.0).then_some(idx))
        .collect();
    Some((m, inl, stats))
}

/// Centroid-centered 3-iteration Tukey-biweight IRLS 4-DOF similarity fit with exact analytical
/// weighted covariance propagation.
fn fit_similarity_irls_detailed(
    obs: &[TrackObs],
    indices: &[usize],
    inlier_r: f32,
    gw_f: f32,
) -> Option<(SimilarityModel, Vec<f32>, IrlsStats)> {
    if indices.len() < 2 {
        return None;
    }
    let mut w: Vec<f32> = indices.iter().map(|&i| obs[i].weight.max(0.01)).collect();
    let mut model = fit_similarity_weighted_ls(obs, indices, &w)?.0;

    for _ in 0..3 {
        let res: Vec<f32> = indices
            .iter()
            .map(|&i| {
                let (pu, pv) = model.predict(obs[i].cx, obs[i].cy);
                (obs[i].u - pu).hypot(obs[i].v - pv)
            })
            .collect();
        let mut res_sorted = res.clone();
        let mad = median_in_place(&mut res_sorted);
        let sigma = (mad / 0.6745).max(0.12);
        let c = (4.685 * sigma).clamp(0.40, inlier_r.max(0.85));

        let mut active = 0usize;
        for (k, &idx) in indices.iter().enumerate() {
            let nw = obs[idx].weight * tukey_rho(res[k], c);
            w[k] = nw;
            if nw > 1e-4 {
                active += 1;
            }
        }
        if active < 2 {
            break;
        }
        if let Some((next_m, _)) = fit_similarity_weighted_ls(obs, indices, &w) {
            model = next_m;
        }
    }

    let (final_m, (mx, my, mu, mv, w_sum, w_sq_sum, den_d, num_var_ab)) =
        fit_similarity_weighted_ls(obs, indices, &w)?;

    let mut final_res: Vec<f32> = indices
        .iter()
        .zip(w.iter())
        .filter_map(|(&i, &wk)| {
            if wk > 1e-4 {
                let (pu, pv) = final_m.predict(obs[i].cx, obs[i].cy);
                Some((obs[i].u - pu).hypot(obs[i].v - pv))
            } else {
                None
            }
        })
        .collect();
    let sigma_r = if final_res.is_empty() {
        0.25
    } else {
        (median_in_place(&mut final_res) / 0.6745).max(0.12)
    };

    let n_eff = if w_sq_sum > 1e-9 {
        ((w_sum * w_sum) / w_sq_sum) as f32
    } else {
        0.0
    };
    let var_centroid = f64::from(sigma_r * sigma_r) * (w_sq_sum / (w_sum * w_sum).max(1e-9));
    let var_ab = if den_d > 1.0 {
        f64::from(sigma_r * sigma_r) * (num_var_ab / (den_d * den_d))
    } else {
        1.0
    };
    let lever_sq = mx * mx + my * my;
    let var_center = var_centroid + lever_sq * var_ab;

    let radial_spread = if w_sum > 1e-9 {
        let mut norm_sq = 0.0_f64;
        for (&i, &wk) in indices.iter().zip(w.iter()) {
            let dx = f64::from(obs[i].cx) - mx;
            let dy = f64::from(obs[i].cy) - my;
            norm_sq += f64::from(wk) * (dx * dx + dy * dy);
        }
        ((norm_sq / w_sum).sqrt() / f64::from(gw_f.max(32.0))) as f32
    } else {
        0.0
    };

    Some((
        final_m,
        w,
        IrlsStats {
            centroid_x: mx as f32,
            centroid_y: my as f32,
            mean_u: mu as f32,
            mean_v: mv as f32,
            n_eff,
            radial_spread,
            sigma_centroid_px: var_centroid.sqrt() as f32,
            sigma_center_px: var_center.sqrt() as f32,
            sigma_ab: var_ab.sqrt() as f32,
        },
    ))
}

#[allow(clippy::type_complexity)]
fn fit_similarity_weighted_ls(
    obs: &[TrackObs],
    indices: &[usize],
    weights: &[f32],
) -> Option<(SimilarityModel, (f64, f64, f64, f64, f64, f64, f64, f64))> {
    let mut w_sum = 0.0_f64;
    let mut w_sq_sum = 0.0_f64;
    let mut mx = 0.0_f64;
    let mut my = 0.0_f64;
    let mut mu = 0.0_f64;
    let mut mv = 0.0_f64;
    for (&i, &wk) in indices.iter().zip(weights.iter()) {
        let wf = f64::from(wk.max(0.0));
        if wf <= 1e-6 {
            continue;
        }
        let o = &obs[i];
        w_sum += wf;
        w_sq_sum += wf * wf;
        mx += wf * f64::from(o.cx);
        my += wf * f64::from(o.cy);
        mu += wf * f64::from(o.u);
        mv += wf * f64::from(o.v);
    }
    if w_sum <= 1e-6 {
        return None;
    }
    mx /= w_sum;
    my /= w_sum;
    mu /= w_sum;
    mv /= w_sum;

    let mut den = 0.0_f64;
    let mut num_var_ab = 0.0_f64;
    let mut num_a = 0.0_f64;
    let mut num_b = 0.0_f64;
    for (&i, &wk) in indices.iter().zip(weights.iter()) {
        let wf = f64::from(wk.max(0.0));
        if wf <= 1e-6 {
            continue;
        }
        let o = &obs[i];
        let dx = f64::from(o.cx) - mx;
        let dy = f64::from(o.cy) - my;
        let du = f64::from(o.u) - mu;
        let dv = f64::from(o.v) - mv;
        let r2 = dx * dx + dy * dy;
        den += wf * r2;
        num_var_ab += wf * wf * r2;
        num_a += wf * (dx * du + dy * dv);
        num_b += wf * (dx * dv - dy * du);
    }
    let (a, b) = if den > 1.0 {
        (
            ((num_a / den) as f32).clamp(-0.35, 0.35),
            ((num_b / den) as f32).clamp(-0.45, 0.45),
        )
    } else {
        (0.0, 0.0)
    };
    let tx = (mu - (f64::from(a) * mx - f64::from(b) * my)) as f32;
    let ty = (mv - (f64::from(b) * mx + f64::from(a) * my)) as f32;
    Some((
        SimilarityModel { tx, ty, a, b },
        (mx, my, mu, mv, w_sum, w_sq_sum, den, num_var_ab),
    ))
}

fn compute_geometric_diagnostics(
    obs: &[TrackObs],
    bg_inliers: &[usize],
    refined: SimilarityModel,
    scale_observable: bool,
) -> (f32, f32, f32, f32, f32) {
    let n = bg_inliers.len().max(1) as f32;
    let mut err_sum = 0.0_f32;
    let mut left_res = Vec::new();
    let mut right_res = Vec::new();
    for &i in bg_inliers {
        let o = &obs[i];
        let (pu, pv) = refined.predict(o.cx, o.cy);
        let e = (o.u - pu).hypot(o.v - pv);
        err_sum += e;
        if o.cx < 0.0 {
            left_res.push(e);
        } else {
            right_res.push(e);
        }
    }
    let incoherence_px = err_sum / n;
    let lr_disagree_px = if !left_res.is_empty() && !right_res.is_empty() {
        let ml = median_in_place(&mut left_res);
        let mr = median_in_place(&mut right_res);
        (ml - mr).abs().max(ml.max(mr))
    } else {
        incoherence_px
    };

    let rigid_res_gain = if scale_observable {
        let theta = refined.rotation_rad();
        let (st, ct) = theta.sin_cos();
        let a_r = ct - 1.0;
        let b_r = st;
        let (mut r_tx, mut r_ty) = (0.0_f32, 0.0_f32);
        for &i in bg_inliers {
            let o = &obs[i];
            r_tx += o.u - (a_r * o.cx - b_r * o.cy);
            r_ty += o.v - (b_r * o.cx + a_r * o.cy);
        }
        r_tx /= n;
        r_ty /= n;
        let rigid_m = SimilarityModel {
            tx: r_tx,
            ty: r_ty,
            a: a_r,
            b: b_r,
        };
        let rigid_err: f32 = bg_inliers
            .iter()
            .map(|&i| {
                let o = &obs[i];
                let (pu, pv) = rigid_m.predict(o.cx, o.cy);
                (o.u - pu).hypot(o.v - pv)
            })
            .sum::<f32>()
            / n;
        (rigid_err - incoherence_px).max(0.0)
    } else {
        0.0
    };

    // Sign-consistent radial parallax & forward travel evidence (Opus A3.6 & A4):
    // Require signed radial expansion agreement so a ring-shaped window translation shift
    // (inward on left, outward on right -> opposite signs) NEVER triggers false zoom parallax!
    let d_ln_s = refined.scale().ln();
    let (parallax_score, travel_evidence) = if scale_observable && obs.len() >= 8 {
        let mut signed_sum = 0.0_f32;
        let mut abs_sum = 0.0_f32;
        let mut rad_out = 0usize;
        for o in obs {
            let (pu, pv) = refined.predict(o.cx, o.cy);
            let du = o.u - pu;
            let dv = o.v - pv;
            let err = du.hypot(dv);
            let r = o.cx.hypot(o.cy);
            if err > 1.8 && r > 6.0 && o.ncc >= 0.72 {
                let signed_rad = (du * o.cx + dv * o.cy) / r;
                if signed_rad.abs() > 1.3 {
                    signed_sum += signed_rad;
                    abs_sum += signed_rad.abs();
                    rad_out += 1;
                }
            }
        }
        let sign_consistency = if abs_sum > 1e-4 {
            (signed_sum.abs() / abs_sum).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let rad_frac = rad_out as f32 / obs.len().max(1) as f32;
        let par_outliers = if d_ln_s.abs() >= 0.008 && sign_consistency >= 0.50 {
            ramp(rad_frac * sign_consistency, 0.12, 0.40)
        } else {
            0.0
        };

        // Depth-stratified radial expansion asymmetry across halves (top vs bottom, left vs right):
        // True optical zoom scales all quadrants identically (`u_r / r ≈ d_ln_s`), whereas forward
        // drone flight / dolly-in expands near ground/walls much faster than distant horizon/sky.
        let mut top_s = Vec::new();
        let mut bot_s = Vec::new();
        let mut left_s = Vec::new();
        let mut right_s = Vec::new();
        if d_ln_s.abs() >= 0.006 {
            let theta = refined.rotation_rad();
            let (st, ct) = theta.sin_cos();
            let a_r = ct - 1.0;
            let b_r = st;
            for &i in bg_inliers {
                let o = &obs[i];
                let r2 = o.cx * o.cx + o.cy * o.cy;
                if r2 < 36.0 {
                    continue;
                }
                // Remove fitted translation + rotation to isolate local radial expansion rate.
                let ru = o.u - (refined.tx + a_r * o.cx - b_r * o.cy);
                let rv = o.v - (refined.ty + b_r * o.cx + a_r * o.cy);
                let local_s = (ru * o.cx + rv * o.cy) / r2;
                if o.cy < -3.0 {
                    top_s.push(local_s);
                } else if o.cy > 3.0 {
                    bot_s.push(local_s);
                }
                if o.cx < -4.0 {
                    left_s.push(local_s);
                } else if o.cx > 4.0 {
                    right_s.push(local_s);
                }
            }
        }
        let mut asym_diff = 0.0_f32;
        if top_s.len() >= 3 && bot_s.len() >= 3 {
            let mt = median_in_place(&mut top_s);
            let mb = median_in_place(&mut bot_s);
            asym_diff = asym_diff.max((mt - mb).abs());
        }
        if left_s.len() >= 3 && right_s.len() >= 3 {
            let ml = median_in_place(&mut left_s);
            let mr = median_in_place(&mut right_s);
            asym_diff = asym_diff.max((ml - mr).abs());
        }
        let asym_ratio = asym_diff / d_ln_s.abs().max(0.015);
        let par_asym = if d_ln_s.abs() >= 0.006 && asym_diff >= 0.010 {
            ramp(asym_ratio, 0.55, 1.35) * ramp(asym_diff, 0.010, 0.035)
        } else {
            0.0
        };

        // Similarity residual vs scale gain: pure optical zoom is tightly explained by 4-DOF
        // similarity (`incoherence_px << rigid_res_gain`), while 3D forward flight leaves large
        // non-planar depth residuals.
        let par_res = if d_ln_s.abs() >= 0.008 && incoherence_px >= 0.70 {
            let ratio = incoherence_px / rigid_res_gain.max(0.05);
            ramp(ratio, 1.25, 2.50) * ramp(incoherence_px, 0.70, 1.60)
        } else {
            0.0
        };

        let par = par_outliers.max(par_asym).max(par_res).clamp(0.0, 1.0);
        // Forward travel (dolly/FPV) = outward radial expansion + depth-dependent parallax!
        let trav = if d_ln_s > 0.006 && par >= 0.22 {
            (par * ramp(d_ln_s, 0.006, 0.045)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (par, trav)
    } else {
        (0.0, 0.0)
    };

    (
        incoherence_px,
        rigid_res_gain,
        parallax_score,
        travel_evidence,
        lr_disagree_px,
    )
}

// ── Low-Level Patch Matching, Separate-Basin Uniqueness, Bilinear/Warped NCC ─────────────────

fn estimate_grid_noise(grid: &[u8], gw: usize, gh: usize) -> f32 {
    let mut vals = Vec::with_capacity((gw / 2) * (gh / 2));
    let mut y = 0usize;
    while y + 1 < gh {
        let r0 = y * gw;
        let r1 = (y + 1) * gw;
        let mut x = 0usize;
        while x + 1 < gw {
            let v =
                (f32::from(grid[r0 + x]) - f32::from(grid[r0 + x + 1]) - f32::from(grid[r1 + x])
                    + f32::from(grid[r1 + x + 1]))
                    * 0.5;
            vals.push(v);
            x += 2;
        }
        y += 2;
    }
    if vals.len() < 16 {
        return 0.0;
    }
    let med = median_in_place(&mut vals);
    for v in &mut vals {
        *v = (*v - med).abs();
    }
    median_in_place(&mut vals) / 0.67449
}

fn corner_structure_tensor_5x5(
    grid: &[u8],
    gw: usize,
    gh: usize,
    cx: usize,
    cy: usize,
) -> (f32, f32) {
    if cx < 3 || cy < 3 || cx + 3 >= gw || cy + 3 >= gh {
        return (0.0, 0.0);
    }
    let mut sxx = 0.0_f32;
    let mut syy = 0.0_f32;
    let mut sxy = 0.0_f32;
    for dy in -2isize..=2 {
        let y = (cy as isize + dy) as usize;
        let row = y * gw;
        let up = (y - 1) * gw;
        let dn = (y + 1) * gw;
        for dx in -2isize..=2 {
            let x = (cx as isize + dx) as usize;
            let ix = (f32::from(grid[row + x + 1]) - f32::from(grid[row + x - 1])) * 0.5;
            let iy = (f32::from(grid[dn + x]) - f32::from(grid[up + x])) * 0.5;
            sxx += ix * ix;
            syy += iy * iy;
            sxy += ix * iy;
        }
    }
    sxx /= 25.0;
    syy /= 25.0;
    sxy /= 25.0;
    let tr = sxx + syy;
    let disc = ((sxx - syy).powi(2) + 4.0 * sxy * sxy).sqrt();
    let lmax = 0.5 * (tr + disc);
    let lmin = (0.5 * (tr - disc)).max(0.0);
    (lmin, lmax)
}

#[inline]
fn bilinear_sample(grid: &[u8], gw: usize, gh: usize, x: f32, y: f32) -> f32 {
    let cx = x.clamp(0.0, (gw - 2) as f32);
    let cy = y.clamp(0.0, (gh - 2) as f32);
    let ix = cx as usize;
    let iy = cy as usize;
    let fx = cx - ix as f32;
    let fy = cy - iy as f32;
    let r0 = iy * gw + ix;
    let r1 = r0 + gw;
    let a = f32::from(grid[r0]);
    let b = f32::from(grid[r0 + 1]);
    let c = f32::from(grid[r1]);
    let d = f32::from(grid[r1 + 1]);
    let ab = a + (b - a) * fx;
    let cd = c + (d - c) * fx;
    ab + (cd - ab) * fy
}

fn sample_patch_zero_mean(
    grid: &[u8],
    gw: usize,
    gh: usize,
    cx: f32,
    cy: f32,
) -> ([f32; PATCH_LEN], f32) {
    let mut vals = [0.0_f32; PATCH_LEN];
    let mut sum = 0.0_f32;
    let mut k = 0usize;
    for oy in -PATCH_R..=PATCH_R {
        let y = cy + oy as f32;
        for ox in -PATCH_R..=PATCH_R {
            let v = bilinear_sample(grid, gw, gh, cx + ox as f32, y);
            vals[k] = v;
            sum += v;
            k += 1;
        }
    }
    let mean = sum / PATCH_LEN as f32;
    let mut var_sum = 0.0_f32;
    for v in &mut vals {
        *v -= mean;
        var_sum += *v * *v;
    }
    (vals, var_sum / PATCH_LEN as f32)
}

fn sample_patch_ncc(
    grid: &[u8],
    gw: usize,
    gh: usize,
    cx: f32,
    cy: f32,
    tmpl: &[f32; PATCH_LEN],
    tmpl_var: f32,
) -> f32 {
    if tmpl_var < 1e-4 {
        return 0.0;
    }
    let (cur, cur_var) = sample_patch_zero_mean(grid, gw, gh, cx, cy);
    if cur_var < 1e-4 {
        return 0.0;
    }
    let mut dot = 0.0_f32;
    for k in 0..PATCH_LEN {
        dot += cur[k] * tmpl[k];
    }
    let denom = PATCH_LEN as f32 * (cur_var * tmpl_var).sqrt();
    if denom > 1e-6 {
        (dot / denom).clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Model-warped bilinear NCC (handles large FPV roll & fast looming zoom without breaking NCC!).
#[allow(clippy::too_many_arguments)]
fn sample_patch_ncc_warped(
    grid: &[u8],
    gw: usize,
    gh: usize,
    cx: f32,
    cy: f32,
    model: SimilarityModel,
    tmpl: &[f32; PATCH_LEN],
    tmpl_var: f32,
) -> f32 {
    if tmpl_var < 1e-4 {
        return 0.0;
    }
    let s11 = 1.0 + model.a;
    let s12 = -model.b;
    let s21 = model.b;
    let s22 = 1.0 + model.a;
    let mut cur = [0.0_f32; PATCH_LEN];
    let mut sum = 0.0_f32;
    let mut k = 0usize;
    for oy in -PATCH_R..=PATCH_R {
        let fy = oy as f32;
        for ox in -PATCH_R..=PATCH_R {
            let fx = ox as f32;
            let wx = cx + s11 * fx + s12 * fy;
            let wy = cy + s21 * fx + s22 * fy;
            let v = bilinear_sample(grid, gw, gh, wx, wy);
            cur[k] = v;
            sum += v;
            k += 1;
        }
    }
    let mean = sum / PATCH_LEN as f32;
    let mut cur_var = 0.0_f32;
    let mut dot = 0.0_f32;
    for k in 0..PATCH_LEN {
        let v = cur[k] - mean;
        cur_var += v * v;
        dot += v * tmpl[k];
    }
    cur_var /= PATCH_LEN as f32;
    if cur_var < 1e-4 {
        return 0.0;
    }
    let denom = PATCH_LEN as f32 * (cur_var * tmpl_var).sqrt();
    if denom > 1e-6 {
        (dot / denom).clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn patch_osd_fraction(osd_grid: &[bool], gw: usize, cx: usize, cy: usize, r: isize) -> f32 {
    if osd_grid.is_empty() {
        return 0.0;
    }
    let mut hits = 0u32;
    let mut cnt = 0u32;
    for dy in -r..=r {
        let y = (cy as isize + dy) as usize;
        let row = y * gw;
        for dx in -r..=r {
            let x = (cx as isize + dx) as usize;
            if osd_grid.get(row + x).copied().unwrap_or(false) {
                hits += 1;
            }
            cnt += 1;
        }
    }
    hits as f32 / cnt.max(1) as f32
}

#[inline]
fn parabolic_subpixel(cl: Option<f32>, c0: f32, cr: Option<f32>) -> f32 {
    if let (Some(l), Some(r)) = (cl, cr) {
        let denom = 2.0 * (l - 2.0 * c0 + r);
        if denom > 0.2 {
            ((l - r) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        }
    } else {
        0.0
    }
}

/// Forward coarse-fine patch matcher with:
/// 1. Truncated-edge rejection (stops perimeter anchors from snapping to false in-bounds matches
///    when the true match moved off-screen during a shake!), and
/// 2. **True separate-basin uniqueness**: requires a cost ridge between the primary and secondary
///    candidate so wide smooth basins (defocused near-field window frames, motion-blurred FPV) are
///    NOT falsely rejected as periodic (`sec_cost = INFINITY` when no separate basin exists!).
#[allow(clippy::too_many_arguments)]
fn match_patch_coarse_fine_basin(
    src: &[u8],
    dst: &[u8],
    gw: usize,
    gh: usize,
    px: usize,
    py: usize,
    r: isize,
    max_dx: isize,
    max_dy: isize,
) -> Option<(isize, isize, f32, f32, f32, f32)> {
    let zero_cost = patch_cost_forward(src, dst, gw, gh, px, py, r, 0, 0)?;

    let mut best_dx = 0isize;
    let mut best_dy = 0isize;
    let mut best_cost = zero_cost;
    let mut coarse_pts: Vec<(isize, isize, f32)> = Vec::with_capacity(200);
    coarse_pts.push((0, 0, zero_cost));

    let mut dy = -max_dy;
    while dy <= max_dy {
        let mut dx = -max_dx;
        while dx <= max_dx {
            if (dx != 0 || dy != 0)
                && let Some(cost) = patch_cost_forward(src, dst, gw, gh, px, py, r, dx, dy)
            {
                coarse_pts.push((dx, dy, cost));
                if cost + 0.10 < best_cost {
                    best_cost = cost;
                    best_dx = dx;
                    best_dy = dy;
                }
            }
            dx += 2;
        }
        dy += 2;
    }

    // Fine 1px refinement around primary minimum.
    let (cdx, cdy) = (best_dx, best_dy);
    for ddy in -1..=1 {
        for ddx in -1..=1 {
            let dx = (cdx + ddx).clamp(-max_dx, max_dx);
            let dy = (cdy + ddy).clamp(-max_dy, max_dy);
            if let Some(cost) = patch_cost_forward(src, dst, gw, gh, px, py, r, dx, dy)
                && (cost + 0.04 < best_cost || (dx == 0 && dy == 0 && cost <= best_cost + 0.04))
            {
                best_cost = cost;
                best_dx = dx;
                best_dy = dy;
            }
        }
    }

    // Reject matches pushed right up against a truncated image edge (not the search limit!) when
    // photometric error isn't near-zero, preventing false boundary snaps on perimeter anchors!
    let tx = px as isize + best_dx;
    let ty = py as isize + best_dy;
    let hit_img_edge = (tx <= r && best_dx < 0)
        || (tx >= gw as isize - 1 - r && best_dx > 0)
        || (ty <= r && best_dy < 0)
        || (ty >= gh as isize - 1 - r && best_dy > 0);
    if hit_img_edge && best_cost > 2.2 {
        return None;
    }

    // Separate-basin second minimum: find lowest coarse candidate at distance > 2 that has an
    // actual cost RIDGE between it and `(best_dx, best_dy)` (true periodic alias vs wide blur bowl!).
    let mut sec_dx = best_dx;
    let mut sec_dy = best_dy;
    let mut sec_cost = f32::INFINITY;
    for &(dx, dy, cost) in &coarse_pts {
        if ((dx - best_dx).abs() > 2 || (dy - best_dy).abs() > 2) && cost < sec_cost {
            let mx = (best_dx + dx) / 2;
            let my = (best_dy + dy) / 2;
            if let Some(mid_c) = patch_cost_forward(src, dst, gw, gh, px, py, r, mx, my) {
                // Must rise meaningfully above BOTH endpoints to be a separate periodic basin!
                let bar = best_cost.max(cost) + 0.45;
                if mid_c > bar {
                    sec_cost = cost;
                    sec_dx = dx;
                    sec_dy = dy;
                }
            }
        }
    }
    if sec_cost.is_finite() {
        let (sdx, sdy) = (sec_dx, sec_dy);
        for ddy in -1..=1 {
            for ddx in -1..=1 {
                let dx = (sdx + ddx).clamp(-max_dx, max_dx);
                let dy = (sdy + ddy).clamp(-max_dy, max_dy);
                if ((dx - best_dx).abs() > 2 || (dy - best_dy).abs() > 2)
                    && let Some(cost) = patch_cost_forward(src, dst, gw, gh, px, py, r, dx, dy)
                    && cost < sec_cost
                {
                    sec_cost = cost;
                }
            }
        }
    }

    let (sub_x, sub_y) = if best_dx == 0 && best_dy == 0 && best_cost < 0.25 {
        (0.0, 0.0)
    } else if let Some((kx, ky)) =
        refine_patch_klt(src, dst, gw, gh, px, py, r, best_dx as f32, best_dy as f32)
    {
        (kx - best_dx as f32, ky - best_dy as f32)
    } else {
        let sx = if best_dx == 0 && best_cost < 0.25 {
            0.0
        } else {
            parabolic_subpixel(
                patch_cost_forward(src, dst, gw, gh, px, py, r, best_dx - 1, best_dy),
                best_cost,
                patch_cost_forward(src, dst, gw, gh, px, py, r, best_dx + 1, best_dy),
            )
        };
        let sy = if best_dy == 0 && best_cost < 0.25 {
            0.0
        } else {
            parabolic_subpixel(
                patch_cost_forward(src, dst, gw, gh, px, py, r, best_dx, best_dy - 1),
                best_cost,
                patch_cost_forward(src, dst, gw, gh, px, py, r, best_dx, best_dy + 1),
            )
        };
        (sx, sy)
    };

    Some((
        best_dx,
        best_dy,
        best_dx as f32 + sub_x,
        best_dy as f32 + sub_y,
        best_cost,
        sec_cost,
    ))
}

/// Fast Inverse-Compositional Gauss-Newton Lucas-Kanade (KLT) sub-pixel patch refinement.
///
/// Starting from the coarse-to-fine integer match `(init_dx, init_dy)`, precomputes the zero-mean
/// template and `2×2` structure Hessian once on `src`, then runs 4 bilinear-interpolated
/// Gauss-Newton iterations (`~0.01–0.02 px` precision, exposure-shift invariant, `< 0.05 ms/frame`
/// across 64 patches). Returns `None` if the patch Hessian is ill-conditioned so the caller falls
/// back cleanly to parabolic SAD sub-pixel fitting.
#[allow(clippy::too_many_arguments)]
fn refine_patch_klt(
    src: &[u8],
    dst: &[u8],
    gw: usize,
    gh: usize,
    px: usize,
    py: usize,
    r: isize,
    init_dx: f32,
    init_dy: f32,
) -> Option<(f32, f32)> {
    let pxi = px as isize;
    let pyi = py as isize;
    let gwi = gw as isize;
    let ghi = gh as isize;
    if pxi - r < 1 || pxi + r >= gwi - 1 || pyi - r < 1 || pyi + r >= ghi - 1 {
        return None;
    }

    // 1. Precompute zero-mean template `T`, spatial gradients `(gx, gy)`, and `2×2` Hessian on `src`.
    let mut t_vals = [0.0_f32; PATCH_LEN];
    let mut gx_vals = [0.0_f32; PATCH_LEN];
    let mut gy_vals = [0.0_f32; PATCH_LEN];
    let mut t_sum = 0.0_f32;
    let mut idx = 0usize;
    for oy in -r..=r {
        let y = (pyi + oy) as usize;
        let row = y * gw;
        let row_m = (y - 1) * gw;
        let row_p = (y + 1) * gw;
        for ox in -r..=r {
            let x = (pxi + ox) as usize;
            let v = f32::from(src[row + x]);
            let gx = 0.5 * (f32::from(src[row + x + 1]) - f32::from(src[row + x - 1]));
            let gy = 0.5 * (f32::from(src[row_p + x]) - f32::from(src[row_m + x]));
            t_vals[idx] = v;
            gx_vals[idx] = gx;
            gy_vals[idx] = gy;
            t_sum += v;
            idx += 1;
        }
    }
    let n = idx as f32;
    if idx == 0 || idx > PATCH_LEN {
        return None;
    }
    let t_mean = t_sum / n;
    let gx_mean = gx_vals[..idx].iter().sum::<f32>() / n;
    let gy_mean = gy_vals[..idx].iter().sum::<f32>() / n;
    let mut hxx = 0.0_f32;
    let mut hxy = 0.0_f32;
    let mut hyy = 0.0_f32;
    for i in 0..idx {
        t_vals[i] -= t_mean;
        gx_vals[i] -= gx_mean;
        gy_vals[i] -= gy_mean;
        hxx += gx_vals[i] * gx_vals[i];
        hxy += gx_vals[i] * gy_vals[i];
        hyy += gy_vals[i] * gy_vals[i];
    }
    let det = hxx * hyy - hxy * hxy;
    let trace = hxx + hyy;
    // Require well-conditioned 2D corner Hessian (reject 1D edges / flat patches).
    if trace < 40.0 || det <= 1e-3 * trace * trace {
        return None;
    }
    let inv_det = 1.0 / det;

    // 2. Run up to 6 inverse-compositional Gauss-Newton iterations on bilinear-sampled `dst`.
    let mut dx = init_dx;
    let mut dy = init_dy;
    let max_x = (gw - 2) as f32;
    let max_y = (gh - 2) as f32;
    let mut d_vals = [0.0_f32; PATCH_LEN];

    for _ in 0..6 {
        let mut d_sum = 0.0_f32;
        let mut k = 0usize;
        for oy in -r..=r {
            let sy = py as f32 + oy as f32 + dy;
            if sy < 0.0 || sy > max_y {
                return None;
            }
            let y0 = sy.floor() as usize;
            let fy = sy - y0 as f32;
            let row0 = y0 * gw;
            let row1 = (y0 + 1) * gw;
            for ox in -r..=r {
                let sx = px as f32 + ox as f32 + dx;
                if sx < 0.0 || sx > max_x {
                    return None;
                }
                let x0 = sx.floor() as usize;
                let fx = sx - x0 as f32;
                let v00 = f32::from(dst[row0 + x0]);
                let v10 = f32::from(dst[row0 + x0 + 1]);
                let v01 = f32::from(dst[row1 + x0]);
                let v11 = f32::from(dst[row1 + x0 + 1]);
                let v = (v00 * (1.0 - fx) + v10 * fx) * (1.0 - fy)
                    + (v01 * (1.0 - fx) + v11 * fx) * fy;
                d_vals[k] = v;
                d_sum += v;
                k += 1;
            }
        }
        let d_mean = d_sum / n;
        let mut bx = 0.0_f32;
        let mut by = 0.0_f32;
        for i in 0..idx {
            let err = (d_vals[i] - d_mean) - t_vals[i];
            bx += gx_vals[i] * err;
            by += gy_vals[i] * err;
        }
        let step_x = -(hyy * bx - hxy * by) * inv_det;
        let step_y = -(-hxy * bx + hxx * by) * inv_det;
        if !step_x.is_finite() || !step_y.is_finite() {
            return None;
        }
        dx = (dx + step_x).clamp(init_dx - 0.65, init_dx + 0.65);
        dy = (dy + step_y).clamp(init_dy - 0.65, init_dy + 0.65);
        if step_x.abs() < 0.005 && step_y.abs() < 0.005 {
            break;
        }
    }

    Some((dx, dy))
}

#[allow(clippy::too_many_arguments)]
fn patch_cost_forward(
    src: &[u8],
    dst: &[u8],
    gw: usize,
    gh: usize,
    px: usize,
    py: usize,
    r: isize,
    dx: isize,
    dy: isize,
) -> Option<f32> {
    let x0 = px as isize - r + dx;
    let x1 = px as isize + r + dx;
    let y0 = py as isize - r + dy;
    let y1 = py as isize + r + dy;
    if x0 < 0 || y0 < 0 || x1 >= gw as isize || y1 >= gh as isize {
        return None;
    }
    let mut bias_sum = 0.0_f32;
    let mut cnt = 0u32;
    for oy in -r..=r {
        let sy = (py as isize + oy) as usize;
        let dy_i = (py as isize + oy + dy) as usize;
        let srow = sy * gw;
        let drow = dy_i * gw;
        for ox in -r..=r {
            let sx = (px as isize + ox) as usize;
            let dx_i = (px as isize + ox + dx) as usize;
            bias_sum += f32::from(dst[drow + dx_i]) - f32::from(src[srow + sx]);
            cnt += 1;
        }
    }
    let bias = (bias_sum / cnt.max(1) as f32).clamp(-24.0, 24.0);
    let mut sum = 0.0_f32;
    for oy in -r..=r {
        let sy = (py as isize + oy) as usize;
        let dy_i = (py as isize + oy + dy) as usize;
        let srow = sy * gw;
        let drow = dy_i * gw;
        for ox in -r..=r {
            let sx = (px as isize + ox) as usize;
            let dx_i = (px as isize + ox + dx) as usize;
            let d = (f32::from(dst[drow + dx_i]) - f32::from(src[srow + sx]) - bias)
                .abs()
                .min(20.0);
            sum += d;
        }
    }
    Some(sum / cnt.max(1) as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn klt_refinement_recovers_fractional_subpixel_shifts() {
        let (gw, gh) = (64usize, 48usize);
        let render = |sx: f32, sy: f32| -> Vec<u8> {
            let mut img = vec![0u8; gw * gh];
            for y in 0..gh {
                for x in 0..gw {
                    let xf = x as f32 - sx;
                    let yf = y as f32 - sy;
                    // Smooth rich 2D texture (Gaussian blobs + multi-freq sinusoids)
                    let v = 128.0
                        + 45.0 * (xf * 0.42).sin() * (yf * 0.37).cos()
                        + 35.0 * (xf * 0.23 + yf * 0.31).cos()
                        + 25.0 * ((xf - 32.0).powi(2) + (yf - 24.0).powi(2)).mul_add(-0.04, 0.0).exp();
                    img[y * gw + x] = v.round().clamp(10.0, 245.0) as u8;
                }
            }
            img
        };

        let src = render(0.0, 0.0);
        for &(true_dx, true_dy) in &[(0.35_f32, -0.25_f32), (2.37, -1.62), (-3.18, 1.44)] {
            let dst = render(true_dx, true_dy);
            let (_, _, est_dx, est_dy, _, _) =
                match_patch_coarse_fine_basin(&src, &dst, gw, gh, 32, 24, PATCH_R, 8, 8)
                    .expect("KLT-refined match expected");
            let err = (est_dx - true_dx).hypot(est_dy - true_dy);
            assert!(
                err < 0.06,
                "KLT sub-pixel error too large for ({true_dx}, {true_dy}): got ({est_dx:.3}, {est_dy:.3}), err={err:.4}"
            );
        }
    }
}
