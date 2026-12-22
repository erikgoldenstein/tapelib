//! Resolution-independent spatial geometry and clip transforms.
//!
//! All clip transforms in Tapelib's render plans are stored in **normalized coordinates**
//! relative to the clip's source frame (so 3840×2160 originals, 1920×1080 half proxies, and
//! 960×540 quarter proxies share identical framing, zoom, pan, anchor, rotation, crop, and
//! keyframe curves).

use serde::{Deserialize, Serialize};

/// Pixel dimensions of a media representation (original or proxy).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Dimensions {
    pub width: u32,
    pub height: u32,
}

impl Dimensions {
    #[must_use]
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.width > 0 && self.height > 0
    }

    #[must_use]
    pub fn aspect_ratio(self) -> f64 {
        if self.height == 0 {
            0.0
        } else {
            f64::from(self.width) / f64::from(self.height)
        }
    }

    /// `(dst.width / self.width, dst.height / self.height)` ratio for converting pixel-space
    /// coordinates from `self` into `dst`.
    #[must_use]
    pub fn scale_to(self, dst: Self) -> (f64, f64) {
        if !self.is_valid() || !dst.is_valid() {
            return (1.0, 1.0);
        }
        (
            f64::from(dst.width) / f64::from(self.width),
            f64::from(dst.height) / f64::from(self.height),
        )
    }
}

/// Normalized crop fractions (`0.0..1.0`) measured inward from each edge of the source frame.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Crop {
    pub left: f64,
    pub right: f64,
    pub top: f64,
    pub bottom: f64,
}

impl Crop {
    #[must_use]
    pub fn is_zero(self) -> bool {
        self.left.abs() < 1e-6
            && self.right.abs() < 1e-6
            && self.top.abs() < 1e-6
            && self.bottom.abs() < 1e-6
    }

    #[must_use]
    pub fn lerp(self, other: Self, t: f64) -> Self {
        Self {
            left: lerp(self.left, other.left, t),
            right: lerp(self.right, other.right, t),
            top: lerp(self.top, other.top, t),
            bottom: lerp(self.bottom, other.bottom, t),
        }
    }
}

/// A single keyframe on a clip's normalized transform at `time_s` seconds into the clip.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransformKeyframe {
    pub time_s: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<(f64, f64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<(f64, f64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<(f64, f64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_deg: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop: Option<Crop>,
}

/// Instantaneous sampled transform evaluated at a specific clip timestamp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SampledTransform {
    /// Normalized offset from frame center (`(0.0, 0.0)` = centered; `+0.5` = shift right/down by half frame).
    pub position: (f64, f64),
    /// Normalized pivot point in source coordinates (`(0.5, 0.5)` = frame center).
    pub anchor: (f64, f64),
    /// Resolution-independent scale relative to fill-frame (`(1.0, 1.0)` = 100%).
    pub scale: (f64, f64),
    /// Clockwise rotation in degrees around `anchor`.
    pub rotation_deg: f64,
    /// Normalized inward edge crop (`0.0..1.0`).
    pub crop: Crop,
}

impl Default for SampledTransform {
    fn default() -> Self {
        Self {
            position: (0.0, 0.0),
            anchor: (0.5, 0.5),
            scale: (1.0, 1.0),
            rotation_deg: 0.0,
            crop: Crop::default(),
        }
    }
}

impl SampledTransform {
    #[must_use]
    pub fn is_identity(self) -> bool {
        self.position.0.abs() < 1e-6
            && self.position.1.abs() < 1e-6
            && (self.anchor.0 - 0.5).abs() < 1e-6
            && (self.anchor.1 - 0.5).abs() < 1e-6
            && (self.scale.0 - 1.0).abs() < 1e-6
            && (self.scale.1 - 1.0).abs() < 1e-6
            && self.rotation_deg.abs() < 1e-6
            && self.crop.is_zero()
    }
}

/// Canonical resolution-independent clip transform (static values + optional keyframes).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipTransform {
    /// Normalized offset from frame center (`(0.0, 0.0)` = centered).
    pub position: (f64, f64),
    /// Normalized anchor / pivot point in source frame (`(0.5, 0.5)` = center).
    pub anchor: (f64, f64),
    /// Resolution-independent scale (`(1.0, 1.0)` = 100% fill).
    pub scale: (f64, f64),
    /// Clockwise rotation in degrees.
    pub rotation_deg: f64,
    /// Normalized inward edge crop (`0.0..1.0`).
    pub crop: Crop,
    /// Optional animated keyframes sorted by `time_s`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keyframes: Vec<TransformKeyframe>,
}

impl Default for ClipTransform {
    fn default() -> Self {
        Self {
            position: (0.0, 0.0),
            anchor: (0.5, 0.5),
            scale: (1.0, 1.0),
            rotation_deg: 0.0,
            crop: Crop::default(),
            keyframes: Vec::new(),
        }
    }
}

impl ClipTransform {
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.keyframes.is_empty() && self.base_sampled().is_identity()
    }

    #[must_use]
    pub const fn base_sampled(&self) -> SampledTransform {
        SampledTransform {
            position: self.position,
            anchor: self.anchor,
            scale: self.scale,
            rotation_deg: self.rotation_deg,
            crop: self.crop,
        }
    }

    /// Evaluates the transform at `time_s` seconds into the clip, linearly interpolating
    /// any keyframed channels.
    #[must_use]
    pub fn sample_at(&self, time_s: f64) -> SampledTransform {
        if self.keyframes.is_empty() {
            return self.base_sampled();
        }
        let mut sorted: Vec<&TransformKeyframe> = self.keyframes.iter().collect();
        sorted.sort_by(|a, b| a.time_s.total_cmp(&b.time_s));

        SampledTransform {
            position: sample_pair(&sorted, time_s, |k| k.position).unwrap_or(self.position),
            anchor: sample_pair(&sorted, time_s, |k| k.anchor).unwrap_or(self.anchor),
            scale: sample_pair(&sorted, time_s, |k| k.scale).unwrap_or(self.scale),
            rotation_deg: sample_scalar(&sorted, time_s, |k| k.rotation_deg)
                .unwrap_or(self.rotation_deg),
            crop: sample_crop(&sorted, time_s).unwrap_or(self.crop),
        }
    }
}

/// Converts a source-pixel point `(px, py)` in `dims` into normalized `(0..1, 0..1)` coordinates.
#[must_use]
pub fn pixel_to_normalized(pt: (f64, f64), dims: Dimensions) -> (f64, f64) {
    if !dims.is_valid() {
        return pt;
    }
    (pt.0 / f64::from(dims.width), pt.1 / f64::from(dims.height))
}

/// Converts a normalized `(0..1, 0..1)` point into pixel coordinates in `dims`.
#[must_use]
pub fn normalized_to_pixel(pt: (f64, f64), dims: Dimensions) -> (f64, f64) {
    if !dims.is_valid() {
        return pt;
    }
    (pt.0 * f64::from(dims.width), pt.1 * f64::from(dims.height))
}

/// Converts a pixel-space point directly from `from` resolution to `to` resolution.
#[must_use]
pub fn rescale_point(pt: (f64, f64), from: Dimensions, to: Dimensions) -> (f64, f64) {
    let (sx, sy) = from.scale_to(to);
    (pt.0 * sx, pt.1 * sy)
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn sample_scalar(
    kfs: &[&TransformKeyframe],
    time_s: f64,
    get: impl Fn(&TransformKeyframe) -> Option<f64>,
) -> Option<f64> {
    let pts: Vec<(f64, f64)> = kfs
        .iter()
        .filter_map(|k| Some((k.time_s, get(k)?)))
        .collect();
    if pts.is_empty() {
        return None;
    }
    if time_s <= pts[0].0 {
        return Some(pts[0].1);
    }
    for w in pts.windows(2) {
        let ((t0, v0), (t1, v1)) = (w[0], w[1]);
        if time_s <= t1 {
            let span = (t1 - t0).max(1e-9);
            return Some(lerp(v0, v1, ((time_s - t0) / span).clamp(0.0, 1.0)));
        }
    }
    pts.last().map(|&(_, v)| v)
}

fn sample_pair(
    kfs: &[&TransformKeyframe],
    time_s: f64,
    get: impl Fn(&TransformKeyframe) -> Option<(f64, f64)>,
) -> Option<(f64, f64)> {
    let pts: Vec<(f64, (f64, f64))> = kfs
        .iter()
        .filter_map(|k| Some((k.time_s, get(k)?)))
        .collect();
    if pts.is_empty() {
        return None;
    }
    if time_s <= pts[0].0 {
        return Some(pts[0].1);
    }
    for w in pts.windows(2) {
        let ((t0, v0), (t1, v1)) = (w[0], w[1]);
        if time_s <= t1 {
            let span = (t1 - t0).max(1e-9);
            let f = ((time_s - t0) / span).clamp(0.0, 1.0);
            return Some((lerp(v0.0, v1.0, f), lerp(v0.1, v1.1, f)));
        }
    }
    pts.last().map(|&(_, v)| v)
}

fn sample_crop(kfs: &[&TransformKeyframe], time_s: f64) -> Option<Crop> {
    let pts: Vec<(f64, Crop)> = kfs
        .iter()
        .filter_map(|k| Some((k.time_s, k.crop?)))
        .collect();
    if pts.is_empty() {
        return None;
    }
    if time_s <= pts[0].0 {
        return Some(pts[0].1);
    }
    for w in pts.windows(2) {
        let ((t0, v0), (t1, v1)) = (w[0], w[1]);
        if time_s <= t1 {
            let span = (t1 - t0).max(1e-9);
            return Some(v0.lerp(v1, ((time_s - t0) / span).clamp(0.0, 1.0)));
        }
    }
    pts.last().map(|&(_, v)| v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centered_anchor_is_invariant_across_proxy_and_original_resolutions() {
        let orig = Dimensions::new(3840, 2160);
        let half = Dimensions::new(1920, 1080);
        let quarter = Dimensions::new(960, 540);

        assert_eq!(pixel_to_normalized((1920.0, 1080.0), orig), (0.5, 0.5));
        assert_eq!(pixel_to_normalized((960.0, 540.0), half), (0.5, 0.5));
        assert_eq!(pixel_to_normalized((480.0, 270.0), quarter), (0.5, 0.5));

        // Quarter -> Half -> Original preserves exact pixel coordinates.
        let p_q = (300.0, 180.0);
        let p_h = rescale_point(p_q, quarter, half);
        let p_o = rescale_point(p_h, half, orig);
        let p_o_direct = rescale_point(p_q, quarter, orig);
        assert_eq!(p_h, (600.0, 360.0));
        assert_eq!(p_o, (1200.0, 720.0));
        assert_eq!(p_o, p_o_direct);
    }

    #[test]
    fn keyframe_interpolation_evaluates_smoothly() {
        let tf = ClipTransform {
            keyframes: vec![
                TransformKeyframe {
                    time_s: 0.0,
                    position: Some((0.0, 0.0)),
                    anchor: None,
                    scale: Some((1.0, 1.0)),
                    rotation_deg: Some(0.0),
                    crop: Some(Crop {
                        left: 0.0,
                        right: 0.0,
                        top: 0.0,
                        bottom: 0.0,
                    }),
                },
                TransformKeyframe {
                    time_s: 2.0,
                    position: Some((0.2, -0.1)),
                    anchor: None,
                    scale: Some((2.0, 2.0)),
                    rotation_deg: Some(90.0),
                    crop: Some(Crop {
                        left: 0.1,
                        right: 0.1,
                        top: 0.0,
                        bottom: 0.0,
                    }),
                },
            ],
            ..Default::default()
        };
        let mid = tf.sample_at(1.0);
        assert!((mid.position.0 - 0.1).abs() < 1e-6);
        assert!((mid.position.1 + 0.05).abs() < 1e-6);
        assert!((mid.scale.0 - 1.5).abs() < 1e-6);
        assert!((mid.rotation_deg - 45.0).abs() < 1e-6);
        assert!((mid.crop.left - 0.05).abs() < 1e-6);
    }
}
