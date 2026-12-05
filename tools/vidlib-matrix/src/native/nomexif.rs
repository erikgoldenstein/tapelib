//! `nom-exif` (pure Rust): EXIF for images, container metadata for tracks.

use std::path::Path;

use anyhow::{Result, anyhow};
use nom_exif::{EntryValue, ExifTag, Metadata, TrackInfoTag};

use crate::field::{Fields, TimeVal, Val, exif_orientation, parse_time, text};

pub fn read(path: &Path) -> Result<Fields> {
    let p = path.to_owned();
    // A panic in a parser is a finding, not a crash of the matrix run.
    let meta = std::panic::catch_unwind(move || nom_exif::read_metadata(&p))
        .map_err(|_| anyhow!("nom-exif panicked"))??;
    let mut out = Fields::new();
    match meta {
        Metadata::Exif(exif) => {
            if let Some(v) = exif.get(ExifTag::DateTimeOriginal).and_then(time) {
                out.insert("create_time".into(), v);
            }
            for (tag, field) in [(ExifTag::Make, "make"), (ExifTag::Model, "model")] {
                if let Some(v) = exif.get(tag).and_then(EntryValue::as_str).and_then(text) {
                    out.insert(field.into(), v);
                }
            }
            for (tags, field) in [
                ([ExifTag::ExifImageWidth, ExifTag::ImageWidth], "width"),
                ([ExifTag::ExifImageHeight, ExifTag::ImageHeight], "height"),
            ] {
                if let Some(n) = tags
                    .iter()
                    .find_map(|t| exif.get(*t).and_then(EntryValue::try_as_integer))
                {
                    #[allow(clippy::cast_precision_loss)]
                    out.insert(field.into(), Val::Num(n as f64));
                }
            }
            if let Some(v) = exif
                .get(ExifTag::Orientation)
                .and_then(EntryValue::try_as_integer)
                .and_then(|o| exif_orientation(u64::try_from(o).ok()?))
            {
                out.insert("rotation_cw".into(), v);
            }
            if let Some(g) = exif.gps_info() {
                gps(g.latitude_decimal(), g.longitude_decimal(), &mut out);
            }
        }
        Metadata::Track(track) => {
            if let Some(v) = track.get(TrackInfoTag::CreateDate).and_then(time) {
                out.insert("create_time".into(), v);
            }
            for (tag, field) in [(TrackInfoTag::Make, "make"), (TrackInfoTag::Model, "model")] {
                if let Some(v) = track.get(tag).and_then(EntryValue::as_str).and_then(text) {
                    out.insert(field.into(), v);
                }
            }
            if let Some(ms) = track
                .get(TrackInfoTag::DurationMs)
                .and_then(EntryValue::try_as_integer)
            {
                #[allow(clippy::cast_precision_loss)]
                out.insert("duration_s".into(), Val::Num(ms as f64 / 1000.0));
            }
            for (tag, field) in [
                (TrackInfoTag::Width, "width"),
                (TrackInfoTag::Height, "height"),
            ] {
                if let Some(n) = track.get(tag).and_then(EntryValue::try_as_integer) {
                    #[allow(clippy::cast_precision_loss)]
                    out.insert(field.into(), Val::Num(n as f64));
                }
            }
            if let Some(g) = track.gps_info() {
                gps(g.latitude_decimal(), g.longitude_decimal(), &mut out);
            }
        }
    }
    Ok(out)
}

fn time(v: &EntryValue) -> Option<Val> {
    let t = match v {
        EntryValue::DateTime(dt) => parse_time(&dt.to_rfc3339(), false)?,
        EntryValue::NaiveDateTime(n) => TimeVal {
            digits: n.format("%Y-%m-%dT%H:%M:%S").to_string(),
            offset_min: None,
        },
        EntryValue::Text(s) => parse_time(s, false)?,
        _ => return None,
    };
    Some(Val::Time(t))
}

fn gps(lat: Option<f64>, lon: Option<f64>, out: &mut Fields) {
    if let (Some(lat), Some(lon)) = (lat, lon) {
        out.insert("gps_lat".into(), Val::Num(lat));
        out.insert("gps_lon".into(), Val::Num(lon));
    }
}
