//! A native, frame-accurate renderer for cut-and-trim edits (the render plan of
//! `tapelib-edit`): every output frame is chosen by the same rule the OTIO expectation states —
//! the last source frame whose timestamp is at or before `start + i · speed / rate` — and pushed
//! with an exact output timestamp. Gaps are black. Effects beyond speed are not rendered here
//! (a renderer adapter for the editor does that); the plan rejects nothing it cannot express.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use tapelib_edit::{ClipTransform, SampledTransform};

use crate::proxy::Recipe;

/// One step of the output, in frames.
#[derive(Debug, Clone, PartialEq)]
pub enum Step<'a> {
    Gap(u64),
    Clip {
        path: &'a Path,
        start_s: f64,
        frames: u64,
        speed: f64,
        /// Optional resolution-independent normalized spatial transform (zoom, pan, anchor, rotation, crop, keyframes).
        transform: Option<ClipTransform>,
        /// Optional path to a `.cube` 3D LUT applied to every rendered frame of this clip.
        lut_path: Option<&'a Path>,
    },
}

/// Output frame rate as a fraction for caps (25 → 25/1, 29.97 → 30000/1001).
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn fraction(rate: f64) -> (i32, i32) {
    let r = rate.round() as i32;
    if (rate - f64::from(r)).abs() < 1e-3 {
        (r, 1)
    } else {
        ((rate * 1001.0).round() as i32, 1001)
    }
}

struct Frames {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    /// (pts seconds from the first frame, width, height, frame bytes)
    current: Option<(f64, u32, u32, gst::Buffer)>,
    next: Option<(f64, u32, u32, gst::Buffer)>,
    first_pts: Option<u64>,
}

impl Frames {
    fn open(path: &Path, w: u32, h: u32) -> Result<Self> {
        let desc = format!(
            "filesrc name=src ! decodebin ! videoconvert ! videoscale ! video/x-raw,format=I420,width={w},height={h},pixel-aspect-ratio=1/1 ! appsink name=sink sync=false max-buffers=8"
        );
        Self::launch(path, &desc)
    }

    /// Decodes at native source resolution (no pre-scale) so zooming into a 4K original samples
    /// native high-resolution pixels before writing the output frame.
    fn open_native(path: &Path) -> Result<Self> {
        let desc = "filesrc name=src ! decodebin ! videoconvert ! video/x-raw,format=I420 ! appsink name=sink sync=false max-buffers=4";
        Self::launch(path, desc)
    }

    fn launch(path: &Path, desc: &str) -> Result<Self> {
        let pipeline = gst::parse::launch(desc)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("pipeline"))?;
        pipeline
            .by_name("src")
            .ok_or_else(|| anyhow!("src"))?
            .set_property("location", path);
        let sink = pipeline
            .by_name("sink")
            .ok_or_else(|| anyhow!("sink"))?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("appsink"))?;
        pipeline.set_state(gst::State::Playing)?;
        Ok(Self {
            pipeline,
            sink,
            current: None,
            next: None,
            first_pts: None,
        })
    }

    fn pull(&mut self) -> Option<(f64, u32, u32, gst::Buffer)> {
        let s = self
            .sink
            .try_pull_sample(gst::ClockTime::from_seconds(60))?;
        let st = s.caps()?.structure(0)?;
        let w = u32::try_from(st.get::<i32>("width").ok()?).ok()?;
        let h = u32::try_from(st.get::<i32>("height").ok()?).ok()?;
        let b = s.buffer_owned()?;
        let pts = b.pts().map_or(0, gst::ClockTime::nseconds);
        let first = *self.first_pts.get_or_insert(pts);
        #[allow(clippy::cast_precision_loss)]
        Some(((pts.saturating_sub(first)) as f64 / 1e9, w, h, b))
    }

    /// The last frame at or before `t` (seconds from the first frame).
    fn at(&mut self, t: f64) -> Option<(u32, u32, gst::Buffer)> {
        if self.next.is_none() && self.current.is_none() {
            self.current = self.pull();
            self.next = self.pull();
        }
        while self.next.as_ref().is_some_and(|(p, _, _, _)| *p <= t) {
            self.current = self.next.take();
            self.next = self.pull();
        }
        self.current
            .as_ref()
            .map(|(_, w, h, b)| (*w, *h, b.clone()))
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Renders the steps at `rate` and `w`×`h` with `recipe`'s codec and container into `out`
/// (the caller writes to scratch and moves the result into place).
#[allow(clippy::many_single_char_names)]
pub fn render(
    steps: &[Step<'_>],
    rate: f64,
    w: u32,
    h: u32,
    recipe: &Recipe,
    out: &Path,
) -> Result<u64> {
    let (n, d) = fraction(rate);
    let enc = recipe.encoder(w, h, rate);
    let desc = format!(
        "appsrc name=src format=time ! videoconvert ! video/x-raw,format={fmt} ! {enc} ! queue ! {mux} ! filesink name=sink",
        fmt = recipe.format(),
        mux = recipe.container().0
    );
    let pipeline = gst::parse::launch(&desc)?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("pipeline"))?;
    pipeline
        .by_name("sink")
        .ok_or_else(|| anyhow!("sink"))?
        .set_property("location", out);
    let src = pipeline
        .by_name("src")
        .ok_or_else(|| anyhow!("src"))?
        .downcast::<gst_app::AppSrc>()
        .map_err(|_| anyhow!("appsrc"))?;
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "I420")
        .field("width", i32::try_from(w)?)
        .field("height", i32::try_from(h)?)
        .field("framerate", gst::Fraction::new(n, d))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    src.set_caps(Some(&caps));
    src.set_property("block", true);
    pipeline.set_state(gst::State::Playing)?;
    let frame_ns = |i: u64| -> u64 {
        #[allow(clippy::cast_sign_loss)]
        let (n, d) = (n as u64, d as u64);
        i * 1_000_000_000 * d / n
    };
    let black = {
        let (ys, cs) = ((w * h) as usize, ((w / 2) * (h / 2)) as usize);
        let mut v = vec![16u8; ys];
        v.extend(std::iter::repeat_n(128u8, 2 * cs));
        gst::Buffer::from_slice(v)
    };
    let mut i = 0u64;
    let push = |b: gst::Buffer, i: &mut u64| -> Result<()> {
        let mut b = b.copy();
        {
            let bm = b.get_mut().ok_or_else(|| anyhow!("buffer"))?;
            bm.set_pts(gst::ClockTime::from_nseconds(frame_ns(*i)));
            bm.set_duration(gst::ClockTime::from_nseconds(
                frame_ns(*i + 1) - frame_ns(*i),
            ));
        }
        src.push_buffer(b).map_err(|e| anyhow!("push: {e:?}"))?;
        *i += 1;
        Ok(())
    };
    let mut lut_cache: HashMap<PathBuf, CubeLut> = HashMap::new();
    for s in steps {
        match s {
            Step::Gap(frames) => {
                for _ in 0..*frames {
                    push(black.clone(), &mut i)?;
                }
            }
            Step::Clip {
                path,
                start_s,
                frames,
                speed,
                transform,
                lut_path,
            } => {
                let active_lut = if let Some(lp) = lut_path {
                    if !lut_cache.contains_key(*lp) {
                        let text = std::fs::read_to_string(lp)
                            .map_err(|e| anyhow!("read LUT {}: {e}", lp.display()))?;
                        let parsed = CubeLut::parse(&text)
                            .map_err(|e| anyhow!("parse LUT {}: {e}", lp.display()))?;
                        lut_cache.insert((*lp).to_path_buf(), parsed);
                    }
                    lut_cache.get(*lp)
                } else {
                    None
                };
                let active_tf = transform.as_ref().filter(|tf| !tf.is_identity());
                let mut f = if active_tf.is_some() {
                    Frames::open_native(path)?
                } else {
                    Frames::open(path, w, h)?
                };
                for k in 0..*frames {
                    #[allow(clippy::cast_precision_loss)]
                    let clip_t = k as f64 / rate;
                    #[allow(clippy::cast_precision_loss)]
                    let t = start_s + k as f64 * speed / rate + 1e-6;
                    let (sw, sh, b) = f
                        .at(t)
                        .ok_or_else(|| anyhow!("{}: no frame at {t:.3} s", path.display()))?;
                    let out_buf = if let Some(tf) = active_tf {
                        let sampled = tf.sample_at(clip_t);
                        let map = b.map_readable().map_err(|e| anyhow!("map frame: {e}"))?;
                        let mut bytes = transform_i420(&map, sw, sh, w, h, sampled);
                        if let Some(lut) = active_lut {
                            apply_lut_i420(&mut bytes, w, h, lut);
                        }
                        gst::Buffer::from_slice(bytes)
                    } else if let Some(lut) = active_lut {
                        let map = b.map_readable().map_err(|e| anyhow!("map frame: {e}"))?;
                        let mut bytes = repack_i420(&map, sw, sh);
                        apply_lut_i420(&mut bytes, sw, sh, lut);
                        gst::Buffer::from_slice(bytes)
                    } else {
                        b
                    };
                    push(out_buf, &mut i)?;
                }
            }
        }
    }
    src.end_of_stream().map_err(|e| anyhow!("eos: {e:?}"))?;
    let bus = pipeline.bus().ok_or_else(|| anyhow!("bus"))?;
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(600),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    let _ = pipeline.set_state(gst::State::Null);
    match msg.as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Eos(_)) => Ok(i),
        Some(gst::MessageView::Error(e)) => bail!("render: {}", e.error()),
        _ => bail!("render timed out after {:?}", Duration::from_secs(600)),
    }
}

/// Applies a resolution-independent [`SampledTransform`] (zoom/scale, position, anchor,
/// clockwise rotation, and normalized edge crop) directly from a tightly-packed or GStreamer
/// 4-byte-aligned I420 source frame (`src_w × src_h`) into a tightly-packed I420 output frame
/// (`out_w × out_h`).
#[must_use]
#[allow(
    clippy::many_single_char_names,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
pub fn transform_i420(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    tf: SampledTransform,
) -> Vec<u8> {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let ow = out_w as usize;
    let oh = out_h as usize;

    // GStreamer default I420 plane strides are rounded up to 4 bytes; tight buffers match `sw`.
    let y_stride = if src.len() >= sw * sh + (sw / 2) * (sh / 2) * 2
        && src.len() == sw * sh + (sw / 2) * (sh / 2) * 2
    {
        sw
    } else {
        (sw + 3) & !3
    };
    let uv_w = sw.div_ceil(2);
    let uv_h = sh.div_ceil(2);
    let uv_stride = if y_stride == sw {
        uv_w
    } else {
        (uv_w + 3) & !3
    };
    let y_off = 0;
    let u_off = y_stride * sh;
    let v_off = u_off + uv_stride * uv_h;

    let out_y_len = ow * oh;
    let out_uv_w = ow / 2;
    let out_uv_h = oh / 2;
    let out_uv_len = out_uv_w * out_uv_h;
    let mut out = vec![16u8; out_y_len + 2 * out_uv_len];
    out[out_y_len..].fill(128);

    let sx = if tf.scale.0.abs() > 1e-6 {
        tf.scale.0
    } else {
        1e-6
    };
    let sy = if tf.scale.1.abs() > 1e-6 {
        tf.scale.1
    } else {
        1e-6
    };
    let rad = -tf.rotation_deg.to_radians();
    let cos_r = rad.cos();
    let sin_r = rad.sin();
    let aspect = f64::from(out_w) / f64::from(out_h.max(1));

    let map_uv = |nx: f64, ny: f64| -> Option<(f64, f64)> {
        let dx = (nx - 0.5) - tf.position.0;
        let dy = (ny - 0.5) - tf.position.1;
        let rx = (dx * aspect * cos_r - dy * sin_r) / aspect;
        let ry = dx * aspect * sin_r + dy * cos_r;
        let su = tf.anchor.0 + rx / sx;
        let sv = tf.anchor.1 + ry / sy;
        if su < tf.crop.left
            || su > 1.0 - tf.crop.right
            || sv < tf.crop.top
            || sv > 1.0 - tf.crop.bottom
            || !(0.0..=1.0).contains(&su)
            || !(0.0..=1.0).contains(&sv)
        {
            None
        } else {
            Some((su, sv))
        }
    };

    // Sample Y plane.
    for oy in 0..oh {
        #[allow(clippy::cast_precision_loss)]
        let ny = (oy as f64 + 0.5) / oh as f64;
        let row_off = oy * ow;
        for ox in 0..ow {
            #[allow(clippy::cast_precision_loss)]
            let nx = (ox as f64 + 0.5) / ow as f64;
            if let Some((su, sv)) = map_uv(nx, ny) {
                out[row_off + ox] = sample_plane(src, y_off, y_stride, sw, sh, su, sv, 16);
            }
        }
    }

    // Sample U and V planes.
    let blue_chroma_off = out_y_len;
    let red_chroma_off = out_y_len + out_uv_len;
    for oy in 0..out_uv_h {
        #[allow(clippy::cast_precision_loss)]
        let ny = (oy as f64 + 0.5) / out_uv_h as f64;
        let row_off = oy * out_uv_w;
        for ox in 0..out_uv_w {
            #[allow(clippy::cast_precision_loss)]
            let nx = (ox as f64 + 0.5) / out_uv_w as f64;
            if let Some((su, sv)) = map_uv(nx, ny) {
                out[blue_chroma_off + row_off + ox] =
                    sample_plane(src, u_off, uv_stride, uv_w, uv_h, su, sv, 128);
                out[red_chroma_off + row_off + ox] =
                    sample_plane(src, v_off, uv_stride, uv_w, uv_h, su, sv, 128);
            }
        }
    }

    out
}

#[allow(
    clippy::too_many_arguments,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn sample_plane(
    buf: &[u8],
    offset: usize,
    stride: usize,
    w: usize,
    h: usize,
    u: f64,
    v: f64,
    fallback: u8,
) -> u8 {
    if w == 0 || h == 0 {
        return fallback;
    }
    let fx = (u * w as f64 - 0.5).clamp(0.0, (w - 1) as f64);
    let fy = (v * h as f64 - 0.5).clamp(0.0, (h - 1) as f64);
    let x0 = fx.floor() as usize;
    let y0 = fy.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let tx = fx - x0 as f64;
    let ty = fy - y0 as f64;
    let at = |x: usize, y: usize| -> f64 {
        f64::from(
            buf.get(offset + y * stride + x)
                .copied()
                .unwrap_or(fallback),
        )
    };
    let top = at(x0, y0) * (1.0 - tx) + at(x1, y0) * tx;
    let bot = at(x0, y1) * (1.0 - tx) + at(x1, y1) * tx;
    (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8
}

/// Parsed Adobe `.cube` 3D LUT for resolution-independent trilinear color grading during renders.
#[derive(Debug, Clone)]
pub struct CubeLut {
    pub size: usize,
    pub domain_min: [f32; 3],
    pub domain_max: [f32; 3],
    /// `size^3` RGB triples ordered with Red varying fastest, then Green, then Blue (Adobe `.cube` spec).
    pub data: Vec<[f32; 3]>,
}

impl CubeLut {
    pub fn parse(text: &str) -> Result<Self> {
        let mut size: Option<usize> = None;
        let mut domain_min = [0.0f32; 3];
        let mut domain_max = [1.0f32; 3];
        let mut data = Vec::new();
        for raw in text.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(first) = parts.next() else {
                continue;
            };
            match first {
                "TITLE" => {}
                "LUT_3D_SIZE" => {
                    let n: usize = parts
                        .next()
                        .ok_or_else(|| anyhow!("missing LUT_3D_SIZE value"))?
                        .parse()?;
                    if !(2..=129).contains(&n) {
                        bail!("unsupported LUT_3D_SIZE {n}");
                    }
                    size = Some(n);
                    data.reserve(n * n * n);
                }
                "DOMAIN_MIN" => {
                    let vals: Vec<f32> = parts
                        .take(3)
                        .map(str::parse)
                        .collect::<std::result::Result<_, _>>()?;
                    if vals.len() == 3 {
                        domain_min = [vals[0], vals[1], vals[2]];
                    }
                }
                "DOMAIN_MAX" => {
                    let vals: Vec<f32> = parts
                        .take(3)
                        .map(str::parse)
                        .collect::<std::result::Result<_, _>>()?;
                    if vals.len() == 3 {
                        domain_max = [vals[0], vals[1], vals[2]];
                    }
                }
                _ => {
                    if let (Ok(r), Some(Ok(g)), Some(Ok(b))) = (
                        first.parse::<f32>(),
                        parts.next().map(str::parse::<f32>),
                        parts.next().map(str::parse::<f32>),
                    ) {
                        data.push([r, g, b]);
                    }
                }
            }
        }
        let size = size.ok_or_else(|| anyhow!("missing LUT_3D_SIZE header"))?;
        let expected = size * size * size;
        if data.len() != expected {
            bail!(
                "expected {expected} LUT entries for size {size}, found {}",
                data.len()
            );
        }
        Ok(Self {
            size,
            domain_min,
            domain_max,
            data,
        })
    }

    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    pub fn apply_rgb(&self, r: f32, g: f32, b: f32) -> (f32, f32, f32) {
        let norm = |v: f32, lo: f32, hi: f32| -> f32 {
            let span = (hi - lo).max(1e-6);
            ((v - lo) / span).clamp(0.0, 1.0)
        };
        let s = (self.size - 1) as f32;
        let rf = norm(r, self.domain_min[0], self.domain_max[0]) * s;
        let gf = norm(g, self.domain_min[1], self.domain_max[1]) * s;
        let bf = norm(b, self.domain_min[2], self.domain_max[2]) * s;

        let r0 = (rf.floor() as usize).min(self.size - 1);
        let g0 = (gf.floor() as usize).min(self.size - 1);
        let b0 = (bf.floor() as usize).min(self.size - 1);
        let r1 = (r0 + 1).min(self.size - 1);
        let g1 = (g0 + 1).min(self.size - 1);
        let b1 = (b0 + 1).min(self.size - 1);
        let dr = rf - r0 as f32;
        let dg = gf - g0 as f32;
        let db = bf - b0 as f32;

        let at = |ri: usize, gi: usize, bi: usize| -> [f32; 3] {
            self.data[(bi * self.size + gi) * self.size + ri]
        };
        let lerp3 = |a: [f32; 3], c: [f32; 3], t: f32| -> [f32; 3] {
            [
                a[0] + (c[0] - a[0]) * t,
                a[1] + (c[1] - a[1]) * t,
                a[2] + (c[2] - a[2]) * t,
            ]
        };
        let c00 = lerp3(at(r0, g0, b0), at(r1, g0, b0), dr);
        let c10 = lerp3(at(r0, g1, b0), at(r1, g1, b0), dr);
        let c01 = lerp3(at(r0, g0, b1), at(r1, g0, b1), dr);
        let c11 = lerp3(at(r0, g1, b1), at(r1, g1, b1), dr);
        let c0 = lerp3(c00, c10, dg);
        let c1 = lerp3(c01, c11, dg);
        let out = lerp3(c0, c1, db);
        (
            out[0].clamp(0.0, 1.0),
            out[1].clamp(0.0, 1.0),
            out[2].clamp(0.0, 1.0),
        )
    }
}

/// Repacks a possibly 4-byte-stride-padded GStreamer I420 frame into tightly packed I420.
fn repack_i420(src: &[u8], w: u32, h: u32) -> Vec<u8> {
    let wu = w as usize;
    let hu = h as usize;
    let cw = wu / 2;
    let ch = hu / 2;
    let y_tight = wu * hu;
    let c_tight = cw * ch;
    if src.len() == y_tight + 2 * c_tight {
        return src.to_vec();
    }
    let y_stride = (wu + 3) & !3;
    let c_stride = (cw + 3) & !3;
    let mut out = vec![0u8; y_tight + 2 * c_tight];
    let src_u = y_stride * hu;
    let src_v = src_u + c_stride * ch;
    for y in 0..hu {
        let s0 = y * y_stride;
        if s0 + wu <= src.len() {
            out[y * wu..(y + 1) * wu].copy_from_slice(&src[s0..s0 + wu]);
        }
    }
    let out_u = y_tight;
    let out_v = out_u + c_tight;
    for y in 0..ch {
        let su = src_u + y * c_stride;
        let sv = src_v + y * c_stride;
        if su + cw <= src.len() {
            out[out_u + y * cw..out_u + (y + 1) * cw].copy_from_slice(&src[su..su + cw]);
        }
        if sv + cw <= src.len() {
            out[out_v + y * cw..out_v + (y + 1) * cw].copy_from_slice(&src[sv..sv + cw]);
        }
    }
    out
}

/// Applies a [`CubeLut`] in-place to a tightly-packed BT.709 limited-range I420 frame.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::many_single_char_names
)]
pub fn apply_lut_i420(frame: &mut [u8], w: u32, h: u32, lut: &CubeLut) {
    let wu = w as usize;
    let hu = h as usize;
    let cw = wu / 2;
    let ch = hu / 2;
    let y_len = wu * hu;
    let c_len = cw * ch;
    if frame.len() < y_len + 2 * c_len || cw == 0 || ch == 0 {
        return;
    }
    let (y_plane, uv) = frame.split_at_mut(y_len);
    let (u_plane, v_rest) = uv.split_at_mut(c_len);
    let v_plane = &mut v_rest[..c_len];

    for cy in 0..ch {
        for cx in 0..cw {
            let cidx = cy * cw + cx;
            let cb = (f32::from(u_plane[cidx]) - 128.0) / 224.0;
            let cr = (f32::from(v_plane[cidx]) - 128.0) / 224.0;
            let mut u_sum = 0.0f32;
            let mut v_sum = 0.0f32;
            for dy in 0..2 {
                let py = cy * 2 + dy;
                for dx in 0..2 {
                    let px = cx * 2 + dx;
                    let yidx = py * wu + px;
                    let yv = (f32::from(y_plane[yidx]) - 16.0) / 219.0;
                    let r = (yv + 1.5748 * cr).clamp(0.0, 1.0);
                    let g = (yv - 0.1873 * cb - 0.4681 * cr).clamp(0.0, 1.0);
                    let b = (yv + 1.8556 * cb).clamp(0.0, 1.0);
                    let (lr, lg, lb) = lut.apply_rgb(r, g, b);
                    let oy = 0.2126 * lr + 0.7152 * lg + 0.0722 * lb;
                    let ocb = (lb - oy) / 1.8556;
                    let ocr = (lr - oy) / 1.5748;
                    y_plane[yidx] = (16.0 + oy * 219.0).round().clamp(16.0, 235.0) as u8;
                    u_sum += ocb;
                    v_sum += ocr;
                }
            }
            u_plane[cidx] = (128.0 + (u_sum * 0.25) * 224.0)
                .round()
                .clamp(16.0, 240.0) as u8;
            v_plane[cidx] = (128.0 + (v_sum * 0.25) * 224.0)
                .round()
                .clamp(16.0, 240.0) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tapelib_edit::Crop;

    /// Builds a resolution-independent synthetic I420 test pattern (bright top-left quadrant,
    /// mid-bright center box, dark elsewhere) at any resolution.
    fn make_pattern(w: u32, h: u32) -> Vec<u8> {
        let (wu, hu) = (w as usize, h as usize);
        let mut buf = vec![32u8; wu * hu + (wu / 2) * (hu / 2) * 2];
        buf[wu * hu..].fill(128);
        for y in 0..hu {
            for x in 0..wu {
                #[allow(clippy::cast_precision_loss)]
                let nx = (x as f64 + 0.5) / wu as f64;
                #[allow(clippy::cast_precision_loss)]
                let ny = (y as f64 + 0.5) / hu as f64;
                let v = if (0.35..0.65).contains(&nx) && (0.35..0.65).contains(&ny) {
                    220
                } else if nx < 0.5 && ny < 0.5 {
                    150
                } else {
                    40
                };
                buf[y * wu + x] = v;
            }
        }
        buf
    }

    #[test]
    fn normalized_transform_produces_identical_framing_across_proxy_and_original_resolutions() {
        let tf = SampledTransform {
            position: (0.08, -0.05),
            anchor: (0.45, 0.55),
            scale: (1.5, 1.5),
            rotation_deg: 15.0,
            crop: Crop {
                left: 0.05,
                right: 0.05,
                top: 0.05,
                bottom: 0.05,
            },
        };
        let orig = make_pattern(640, 360);
        let half = make_pattern(320, 180);
        let quarter = make_pattern(160, 90);

        let out_orig = transform_i420(&orig, 640, 360, 160, 90, tf);
        let out_half = transform_i420(&half, 320, 180, 160, 90, tf);
        let out_quarter = transform_i420(&quarter, 160, 90, 160, 90, tf);

        let y_len = 160 * 90;
        let mae = |a: &[u8], b: &[u8]| -> f64 {
            let sum: u64 = a[..y_len]
                .iter()
                .zip(&b[..y_len])
                .map(|(&x, &y)| u64::from(x.abs_diff(y)))
                .sum();
            #[allow(clippy::cast_precision_loss)]
            {
                sum as f64 / y_len as f64
            }
        };
        assert!(
            mae(&out_orig, &out_half) < 2.0,
            "half proxy vs original framing diverged"
        );
        assert!(
            mae(&out_orig, &out_quarter) < 3.0,
            "quarter proxy vs original framing diverged"
        );
    }

    #[test]
    fn cube_lut_parses_interpolates_and_grades_i420() {
        let cube = "\
TITLE \"Invert\"
LUT_3D_SIZE 2
DOMAIN_MIN 0.0 0.0 0.0
DOMAIN_MAX 1.0 1.0 1.0
1.0 1.0 1.0
0.0 1.0 1.0
1.0 0.0 1.0
0.0 0.0 1.0
1.0 1.0 0.0
0.0 1.0 0.0
1.0 0.0 0.0
0.0 0.0 0.0
";
        let lut = CubeLut::parse(cube).expect("valid 2x2x2 cube");
        let (r, g, b) = lut.apply_rgb(0.25, 0.5, 0.75);
        assert!((r - 0.75).abs() < 1e-4);
        assert!((g - 0.5).abs() < 1e-4);
        assert!((b - 0.25).abs() < 1e-4);

        let (width, height) = (8u32, 8u32);
        let mut frame = vec![38u8; (width * height) as usize];
        frame.extend(std::iter::repeat_n(
            128u8,
            2 * ((width / 2) * (height / 2)) as usize,
        ));
        apply_lut_i420(&mut frame, width, height, &lut);
        assert!(frame[0] > 200, "expected inverted bright luma, got {}", frame[0]);
    }
}
