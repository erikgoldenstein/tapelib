//! `GStreamer`: `Discoverer` for container/stream facts and tags, and a demux-only timestamp scan
//! (`filesrc ! parsebin ! appsink`) for frame count and variable frame rate.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_pbutils as pbutils;
use pbutils::prelude::*;

use crate::field::{Fields, Val, codec_family, frame_stats, parse_time, text};

pub fn init() -> Result<()> {
    gst::init().context("initialising GStreamer")
}

/// Whether the file has a (non-image) video stream, as far as Discoverer knows.
pub struct Info {
    pub fields: Fields,
    pub has_video: bool,
}

pub fn discover(path: &Path, timeout: Duration) -> Result<Info> {
    let abs = std::fs::canonicalize(path)?;
    let uri = gst::glib::filename_to_uri(&abs, None).context("file URI")?;
    let disc = pbutils::Discoverer::new(gst::ClockTime::from_nseconds(
        u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX),
    ))?;
    let info = disc.discover_uri(&uri)?;
    let mut out = Fields::new();
    let video = info.video_streams();
    let v = video.first();
    let is_image = v.is_some_and(pbutils::DiscovererVideoInfo::is_image);
    if !is_image
        && let Some(d) = info.duration()
        && d.nseconds() > 0
    {
        #[allow(clippy::cast_precision_loss)]
        out.insert("duration_s".into(), Val::Num(d.nseconds() as f64 / 1e9));
    }
    if let Some(v) = v {
        out.insert("width".into(), Val::Num(f64::from(v.width())));
        out.insert("height".into(), Val::Num(f64::from(v.height())));
        if !is_image {
            let fr = v.framerate();
            if fr.numer() > 0 && fr.denom() > 0 {
                out.insert(
                    "frame_rate".into(),
                    Val::Num(f64::from(fr.numer()) / f64::from(fr.denom())),
                );
            }
            if let Some(c) = v.caps()
                && let Some(s) = c.structure(0)
                && let Some(fam) = codec_family(s.name())
            {
                out.insert("video_codec".into(), Val::Text(fam.into()));
            }
        }
    }
    if let Some(a) = info.audio_streams().first() {
        out.insert(
            "audio_sample_rate".into(),
            Val::Num(f64::from(a.sample_rate())),
        );
        out.insert("audio_channels".into(), Val::Num(f64::from(a.channels())));
    }
    if let Some(tags) = info.tags() {
        tag_fields(&tags, &mut out);
    }
    // qtdemux tags an orientation only when the display matrix is not the identity.
    if v.is_some() && !is_image {
        out.entry("rotation_cw".into()).or_insert(Val::Num(0.0));
    }
    Ok(Info {
        fields: out,
        has_video: v.is_some() && !is_image,
    })
}

fn tag_fields(tags: &gst::TagList, out: &mut Fields) {
    if let Some(dt) = tags.get::<gst::tags::DateTime>()
        && let Ok(s) = dt.get().to_iso8601_string()
        && let Some(t) = parse_time(&s, false)
    {
        out.insert("create_time".into(), Val::Time(t));
    }
    if let Some(v) = tags
        .get::<gst::tags::DeviceManufacturer>()
        .and_then(|m| text(m.get()))
    {
        out.insert("make".into(), v);
    }
    if let Some(v) = tags
        .get::<gst::tags::DeviceModel>()
        .and_then(|m| text(m.get()))
    {
        out.insert("model".into(), v);
    }
    if let (Some(lat), Some(lon)) = (
        tags.get::<gst::tags::GeoLocationLatitude>(),
        tags.get::<gst::tags::GeoLocationLongitude>(),
    ) {
        out.insert("gps_lat".into(), Val::Num(lat.get()));
        out.insert("gps_lon".into(), Val::Num(lon.get()));
    }
    if let Some(o) = tags.get::<gst::tags::ImageOrientation>() {
        let o = o.get();
        let v = o
            .strip_prefix("rotate-")
            .and_then(|d| d.parse::<f64>().ok())
            .map_or_else(|| Val::Text(o.to_owned()), Val::Num);
        out.insert("rotation_cw".into(), v);
    }
}

/// Demux the first video stream without decoding and collect every buffer's timestamp.
pub fn scan_frames(path: &Path, timeout: Duration) -> Result<Fields> {
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc")
        .property("location", path)
        .build()?;
    let parse = gst::ElementFactory::make("parsebin").build()?;
    pipeline.add_many([&src, &parse])?;
    src.link(&parse)?;

    let pts: Arc<Mutex<Vec<i64>>> = Arc::default();
    let linked = Arc::new(Mutex::new(false));
    let weak = pipeline.downgrade();
    let pts_cb = Arc::clone(&pts);
    parse.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
        let name = caps
            .structure(0)
            .map(|s| s.name().to_string())
            .unwrap_or_default();
        let video = name.starts_with("video/") || name == "image/jpeg";
        let mut l = linked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sink: gst::Element = if video && !*l {
            *l = true;
            let pts = Arc::clone(&pts_cb);
            gst_app::AppSink::builder()
                .sync(false)
                // One demuxer thread feeds every sink: a sink waiting for preroll would block the
                // others (deadlock on files with several streams).
                .async_(false)
                .callbacks(
                    gst_app::AppSinkCallbacks::builder()
                        .new_sample(move |s| {
                            let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                            if let Some(t) =
                                sample.buffer().and_then(|b| b.pts().or_else(|| b.dts()))
                            {
                                let ns = i64::try_from(t.nseconds()).unwrap_or(i64::MAX);
                                pts.lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .push(ns);
                            }
                            Ok(gst::FlowSuccess::Ok)
                        })
                        .build(),
                )
                .build()
                .upcast()
        } else {
            match gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
            {
                Ok(e) => e,
                Err(_) => return,
            }
        };
        if pipeline.add(&sink).is_err() {
            return;
        }
        let _ = sink.sync_state_with_parent();
        if let Some(sp) = sink.static_pad("sink") {
            let _ = pad.link(&sp);
        }
    });

    pipeline.set_state(gst::State::Playing)?;
    let bus = pipeline
        .bus()
        .ok_or_else(|| anyhow!("pipeline without bus"))?;
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_nseconds(u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX)),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    let _ = pipeline.set_state(gst::State::Null);
    match msg.as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Eos(_)) => {}
        Some(gst::MessageView::Error(e)) => bail!("frame scan: {}", e.error()),
        _ => bail!("frame scan timed out after {timeout:?}"),
    }
    let pts = std::mem::take(
        &mut *pts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    if pts.is_empty() {
        bail!("frame scan found no video buffers");
    }
    let mut out = Fields::new();
    frame_stats(pts, &mut out);
    Ok(out)
}
