//! A native, frame-accurate renderer for cut-and-trim edits (the render plan of
//! `tapelib-edit`): every output frame is chosen by the same rule the OTIO expectation states —
//! the last source frame whose timestamp is at or before `start + i · speed / rate` — and pushed
//! with an exact output timestamp. Gaps are black. Effects beyond speed are not rendered here
//! (a renderer adapter for the editor does that); the plan rejects nothing it cannot express.

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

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
    /// (pts seconds from the first frame, frame bytes)
    current: Option<(f64, gst::Buffer)>,
    next: Option<(f64, gst::Buffer)>,
    first_pts: Option<u64>,
}

impl Frames {
    fn open(path: &Path, w: u32, h: u32) -> Result<Self> {
        let desc = format!(
            "filesrc name=src ! decodebin ! videoconvert ! videoscale ! video/x-raw,format=I420,width={w},height={h},pixel-aspect-ratio=1/1 ! appsink name=sink sync=false max-buffers=8"
        );
        let pipeline = gst::parse::launch(&desc)?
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

    fn pull(&mut self) -> Option<(f64, gst::Buffer)> {
        let s = self
            .sink
            .try_pull_sample(gst::ClockTime::from_seconds(60))?;
        let b = s.buffer_owned()?;
        let pts = b.pts().map_or(0, gst::ClockTime::nseconds);
        let first = *self.first_pts.get_or_insert(pts);
        #[allow(clippy::cast_precision_loss)]
        Some(((pts.saturating_sub(first)) as f64 / 1e9, b))
    }

    /// The last frame at or before `t` (seconds from the first frame).
    fn at(&mut self, t: f64) -> Option<gst::Buffer> {
        if self.next.is_none() && self.current.is_none() {
            self.current = self.pull();
            self.next = self.pull();
        }
        while self.next.as_ref().is_some_and(|(p, _)| *p <= t) {
            self.current = self.next.take();
            self.next = self.pull();
        }
        self.current.as_ref().map(|(_, b)| b.clone())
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
            } => {
                let mut f = Frames::open(path, w, h)?;
                for k in 0..*frames {
                    #[allow(clippy::cast_precision_loss)]
                    let t = start_s + k as f64 * speed / rate + 1e-6;
                    let b = f
                        .at(t)
                        .ok_or_else(|| anyhow!("{}: no frame at {t:.3} s", path.display()))?;
                    push(b, &mut i)?;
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
