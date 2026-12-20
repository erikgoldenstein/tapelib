//! Run every reader on one file and compare native values with the oracles, field by field.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::field::{Cmp, FIELDS, Fields, Val, compare};
use crate::{native, oracle};

/// Native readers; `exiv2` is the optional external fallback (a separate GPL program, never linked).
pub const NATIVE: &[&str] = &[
    "gstreamer",
    "nom-exif",
    "tapelib-bwf",
    "tapelib-mp4",
    "tapelib-xmp",
    "exiv2",
];
pub const ORACLES: &[&str] = &["exiftool", "ffprobe", "mediainfo"];

#[derive(Debug, Serialize, Deserialize)]
pub struct Record {
    pub v: u32,
    pub label: String,
    pub path: String,
    pub size: u64,
    pub mime: Option<String>,
    pub readers: BTreeMap<String, ReaderRun>,
    pub fields: BTreeMap<String, FieldResult>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ReaderRun {
    pub native: bool,
    pub errors: Vec<String>,
    pub ms: u64,
    pub fields: Fields,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// A native reader agrees with every oracle that has the field.
    Match,
    /// A native reader agrees with some oracles only, or only weakly (offset lost).
    Partial,
    /// Native and oracles both have the field and no native value agrees.
    Differs,
    /// Only oracles have the field.
    Missing,
    /// Only native readers have the field (unverified).
    NativeOnly,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FieldResult {
    pub status: Status,
    /// The native reader whose value is credited.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    pub native: BTreeMap<String, Val>,
    pub oracle: BTreeMap<String, Val>,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub frames: bool,
    pub timeout: Duration,
    /// Path of the `exiv2` program, if the external fallback is wanted.
    pub exiv2: Option<PathBuf>,
}

fn timed<T>(f: impl FnOnce() -> Result<T>) -> (Result<T>, u64) {
    let t = Instant::now();
    let r = f();
    (
        r,
        u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX),
    )
}

pub fn probe(label: &str, path: &Path, opt: &Options) -> Result<Record> {
    let size = std::fs::metadata(path)?.len();
    let mut readers: BTreeMap<String, ReaderRun> = BTreeMap::new();

    // Oracles first: exiftool's MIME type tells images from media.
    let (ex, ms) = timed(|| oracle::exiftool(path));
    let (mut mime, mut run) = (
        None,
        ReaderRun {
            ms,
            ..ReaderRun::default()
        },
    );
    match ex {
        Ok((f, m)) => (run.fields, mime) = (f, m),
        Err(e) => run.errors.push(format!("{e:#}")),
    }
    readers.insert("exiftool".into(), run);
    let is_image = mime.as_deref().is_some_and(|m| m.starts_with("image/"));

    let (r, ms) = timed(|| oracle::ffprobe(path, is_image));
    let mut run = finish(r, ms, false);
    if opt.frames && !is_image && run.fields.contains_key("video_codec") {
        match oracle::ffprobe_frames(path) {
            Ok(f) => run.fields.extend(f),
            Err(e) => run.errors.push(format!("frames: {e:#}")),
        }
    }
    readers.insert("ffprobe".into(), run);
    let (r, ms) = timed(|| oracle::mediainfo(path));
    readers.insert("mediainfo".into(), finish(r, ms, false));

    // Native readers.
    let (r, ms) = timed(|| native::gst::discover(path, opt.timeout));
    let mut run = ReaderRun {
        native: true,
        ms,
        ..ReaderRun::default()
    };
    match r {
        Ok(info) => {
            run.fields = info.fields;
            if opt.frames && info.has_video {
                let (r, ms) = timed(|| native::gst::scan_frames(path, opt.timeout));
                run.ms += ms;
                match r {
                    Ok(f) => run.fields.extend(f),
                    Err(e) => run.errors.push(format!("frames: {e:#}")),
                }
            }
        }
        Err(e) => run.errors.push(format!("{e:#}")),
    }
    readers.insert("gstreamer".into(), run);
    let (r, ms) = timed(|| native::nomexif::read(path));
    readers.insert("nom-exif".into(), finish(r, ms, true));
    let (r, ms) = timed(|| native::bwf::read(path));
    match r {
        Ok(None) => {}
        Ok(Some(f)) => drop(readers.insert("tapelib-bwf".into(), finish(Ok(f), ms, true))),
        Err(e) => drop(readers.insert("tapelib-bwf".into(), finish(Err(e), ms, true))),
    }
    // Own parsers return `None` for files they do not apply to (no empty reader rows).
    for (name, read) in [
        (
            "tapelib-mp4",
            native::mp4::read as fn(&Path) -> Result<Option<Fields>>,
        ),
        ("tapelib-xmp", native::xmp::read),
    ] {
        let (r, ms) = timed(|| read(path));
        if let Some(r) = r.transpose() {
            readers.insert(name.into(), finish(r, ms, true));
        }
    }
    if let Some(bin) = &opt.exiv2 {
        let (r, ms) = timed(|| native::exiv2::read(bin, path));
        readers.insert("exiv2".into(), finish(r, ms, true));
    }

    let fields = FIELDS
        .iter()
        .filter_map(|&f| compare_field(f, &readers).map(|r| (f.to_owned(), r)))
        .collect();
    Ok(Record {
        v: 1,
        label: label.to_owned(),
        path: path.to_string_lossy().into_owned(),
        size,
        mime,
        readers,
        fields,
    })
}

fn finish(r: Result<Fields>, ms: u64, native: bool) -> ReaderRun {
    match r {
        Ok(fields) => ReaderRun {
            native,
            errors: vec![],
            ms,
            fields,
        },
        Err(e) => ReaderRun {
            native,
            errors: vec![format!("{e:#}")],
            ms,
            fields: Fields::new(),
        },
    }
}

fn compare_field(field: &str, readers: &BTreeMap<String, ReaderRun>) -> Option<FieldResult> {
    let pick = |native: bool| -> BTreeMap<String, Val> {
        readers
            .iter()
            .filter(|(_, r)| r.native == native)
            .filter_map(|(n, r)| r.fields.get(field).map(|v| (n.clone(), v.clone())))
            .collect()
    };
    let (nat, ora) = (pick(true), pick(false));
    let (status, by) = match (nat.is_empty(), ora.is_empty()) {
        (true, true) => return None,
        (true, false) => (Status::Missing, None),
        (false, true) => (Status::NativeOnly, None),
        (false, false) => {
            // Best native reader: agrees with all oracles > some/weakly > none.
            let score = |v: &Val| {
                let cmps: Vec<Cmp> = ora.values().map(|o| compare(field, v, o)).collect();
                if cmps.iter().all(|c| *c == Cmp::Equal) {
                    2
                } else {
                    u8::from(cmps.iter().any(|c| *c != Cmp::Differs))
                }
            };
            let (name, s) = nat
                .iter()
                .map(|(n, v)| (n, score(v)))
                .max_by_key(|(_, s)| *s)
                .expect("non-empty");
            match s {
                2 => (Status::Match, Some(name.clone())),
                1 => (Status::Partial, Some(name.clone())),
                _ => (Status::Differs, None),
            }
        }
    };
    Some(FieldResult {
        status,
        by,
        native: nat,
        oracle: ora,
    })
}
