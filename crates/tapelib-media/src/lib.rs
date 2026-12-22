//! Metadata readers that tapelib links (MediaProbe port, metadata half). Pure Rust, permissive:
//! own parsers for ISO BMFF (MP4/MOV), BWF/iXML and XMP, `nom-exif` for EXIF and QuickTime
//! keys. Every reader maps to the same normalized [`field::Fields`] (Phase 0.9 matrix rows).
//!
//! Decode health and frame scans are the worker's job (GStreamer); this crate never decodes.

pub mod bwf;
pub mod color_profile;
pub mod field;
pub mod mp4;
pub mod nomexif;
pub mod xmp;

pub use color_profile::ColorProfileInfo;

use std::collections::BTreeMap;
use std::path::Path;

use field::{Fields, TimeVal, Val};
use serde::{Deserialize, Serialize};

/// Deep container and stream metadata discovered by an isolated GStreamer subprocess.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MediaInspection {
    pub container: Option<String>,
    pub duration_s: Option<f64>,
    pub seekable: bool,
    pub tags: BTreeMap<String, String>,
    pub video: Vec<VideoStreamInfo>,
    pub audio: Vec<AudioStreamInfo>,
    pub subtitles: Vec<SubtitleStreamInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct VideoStreamInfo {
    pub codec: String,
    pub caps: String,
    pub width: u32,
    pub height: u32,
    pub fps_num: i32,
    pub fps_den: i32,
    pub fps: f64,
    pub par_num: i32,
    pub par_den: i32,
    pub bitrate: Option<u32>,
    pub max_bitrate: Option<u32>,
    pub depth: Option<u32>,
    pub interlaced: bool,
    pub is_image: bool,
    pub tags: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AudioStreamInfo {
    pub codec: String,
    pub caps: String,
    pub channels: u32,
    pub sample_rate: u32,
    pub bitrate: Option<u32>,
    pub max_bitrate: Option<u32>,
    pub depth: Option<u32>,
    pub language: Option<String>,
    pub tags: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SubtitleStreamInfo {
    pub codec: String,
    pub language: Option<String>,
    pub tags: BTreeMap<String, String>,
}

/// What a file says about itself, from whichever readers understood it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Probe {
    pub fields: Fields,
    /// Readers that contributed (first one wins per field).
    pub readers: Vec<String>,
    /// Readers that failed, with their error (the file is still archived; Inv. 4).
    pub errors: Vec<(String, String)>,
}

impl Probe {
    #[must_use]
    /// The recording start: container/EXIF creation time, else the BWF origination.
    pub fn create_time(&self) -> Option<&TimeVal> {
        match self
            .fields
            .get("create_time")
            .or_else(|| self.fields.get("bwf_origination"))
        {
            Some(Val::Time(t)) => Some(t),
            _ => None,
        }
    }

    #[must_use]
    pub fn text(&self, k: &str) -> Option<&str> {
        match self.fields.get(k) {
            Some(Val::Text(t)) => Some(t),
            _ => None,
        }
    }

    #[must_use]
    pub fn num(&self, k: &str) -> Option<f64> {
        match self.fields.get(k) {
            Some(Val::Num(n)) => Some(*n),
            _ => None,
        }
    }

    fn merge(&mut self, name: &str, r: anyhow::Result<Option<Fields>>) {
        match r {
            Ok(Some(f)) if !f.is_empty() => {
                self.readers.push(name.to_owned());
                for (k, v) in f {
                    if let Val::Time(t) = &v
                        && epoch_zero(t)
                    {
                        continue;
                    }
                    self.fields.entry(k).or_insert(v);
                }
            }
            Ok(_) => {}
            Err(e) => self.errors.push((name.to_owned(), e.to_string())),
        }
    }
}

/// Reads what the own readers can. Readers decide by content, not by extension; the order
/// only sets precedence (container-specific readers before generic EXIF).
#[must_use]
pub fn probe(path: &Path) -> Probe {
    let mut p = Probe::default();
    p.merge("tapelib-bmff", mp4::read(path));
    p.merge("tapelib-bwf", bwf::read(path));
    p.merge("tapelib-xmp", xmp::read(path));
    if p.readers.is_empty() || p.create_time().is_none() {
        p.merge("nom-exif", nomexif::read(path).map(Some));
    }
    if !p.fields.contains_key("color_profile")
        && let Some(cp) = color_profile::extract_from_file(path, &[])
    {
        let mut f = Fields::new();
        color_profile::write_to_fields(&cp, &mut f);
        p.merge("tapelib-color-profile", Ok(Some(f)));
    }
    p
}

/// A clock that was never set reads as its format's epoch (QuickTime 1904, Unix 1970, FAT/DOS
/// 1980): absent, not a time.
fn epoch_zero(t: &TimeVal) -> bool {
    matches!(
        t.digits.as_str(),
        "1904-01-01T00:00:00" | "1970-01-01T00:00:00" | "1980-01-01T00:00:00"
    )
}
