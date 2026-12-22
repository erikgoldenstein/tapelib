//! Marker take trait, renderer abstraction, and ground-truth records (`docs/content-analysis.md` seam 6).

use std::path::Path;

use anyhow::{Context, Result};
use jiff::Timestamp;
use jiff::civil::DateTime;
use serde::{Deserialize, Serialize};
use tapelib_analysis::candidate::LocationValue;
use tapelib_analysis::marker::{MarkerCodec, MarkerFormat, MarkerPayload};

/// Carrier through which a marker is embedded in a synthetic take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MarkerCarrier {
    Qr,
    Audio,
}

/// Declarative marker payload in a testkit TOML spec.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkerPayloadSpec {
    /// 1 = `TAPELIB-CLOCK:1:<ms>`, 2 = `TAPELIB-MARKER:2:...`.
    #[serde(default = "default_marker_version")]
    pub version: u8,
    /// Optional explicit UTC timestamp override (default: fixture's independent true clock).
    #[serde(default)]
    pub override_time: Option<Timestamp>,
    #[serde(default)]
    pub uncertainty_ms: Option<u64>,
    #[serde(default)]
    pub lat: Option<f64>,
    #[serde(default)]
    pub lon: Option<f64>,
    #[serde(default)]
    pub alt_m: Option<f64>,
    #[serde(default)]
    pub accuracy_m: Option<f64>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub marker_id: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
}

const fn default_marker_version() -> u8 {
    2
}

/// One marker shown or played during a synthetic take.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkerSpec {
    pub carrier: MarkerCarrier,
    /// Original-relative media time when the marker starts (seconds).
    pub at_s: f64,
    /// Duration the marker remains visible / audible (seconds).
    #[serde(default = "default_marker_duration")]
    pub duration_s: f64,
    pub payload: MarkerPayloadSpec,
}

const fn default_marker_duration() -> f64 {
    0.75
}

/// Independent ground-truth entry emitted into `truth.json` beside the generated card.
#[derive(Debug, Clone, Serialize)]
pub struct MarkerTruth {
    pub carrier: MarkerCarrier,
    pub media_us: i64,
    pub duration_us: i64,
    pub true_time: Timestamp,
    pub device_local: DateTime,
    /// Expected `device_time - true_time` in microseconds (positive = device ahead).
    pub expected_offset_us: i64,
    pub raw_payload: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_location: Option<LocationValue>,
}

/// Rendered marker asset ready to embed into video/image/audio media.
#[derive(Debug, Clone)]
pub enum RenderedMarker {
    /// Greyscale PGM bitmap bytes (written to a temp file and overlaid by FFmpeg).
    QrPgm {
        at_s: f64,
        duration_s: f64,
        pgm_bytes: Vec<u8>,
    },
    /// Deterministic audio FSK/tone burst frequency + window.
    AudioTone {
        at_s: f64,
        duration_s: f64,
        freq_hz: u32,
    },
}

/// Extensible trait for rendering synthetic markers into test media (`docs/content-analysis.md` seam 6).
pub trait MarkerRenderer {
    fn render(&self, spec: &MarkerSpec, raw_payload: &str) -> Result<RenderedMarker>;
}

/// Default QR + deterministic audio tone renderer.
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultMarkerRenderer;

impl MarkerRenderer for DefaultMarkerRenderer {
    fn render(&self, spec: &MarkerSpec, raw_payload: &str) -> Result<RenderedMarker> {
        match spec.carrier {
            MarkerCarrier::Qr => {
                let code =
                    qrcode::QrCode::with_error_correction_level(raw_payload, qrcode::EcLevel::M)
                        .context("encoding marker QR")?;
                let w = code.width();
                let scale = 4usize;
                let border = 4usize;
                let side = (w + border * 2) * scale;
                let mut pgm = format!("P5\n{side} {side}\n255\n").into_bytes();
                let colors = code.to_colors();
                let mut px = vec![255u8; side * side];
                for y in 0..w {
                    for x in 0..w {
                        if colors[y * w + x] == qrcode::Color::Dark {
                            for dy in 0..scale {
                                for dx in 0..scale {
                                    let py = (y + border) * scale + dy;
                                    let px_x = (x + border) * scale + dx;
                                    px[py * side + px_x] = 0;
                                }
                            }
                        }
                    }
                }
                pgm.extend_from_slice(&px);
                Ok(RenderedMarker::QrPgm {
                    at_s: spec.at_s,
                    duration_s: spec.duration_s,
                    pgm_bytes: pgm,
                })
            }
            MarkerCarrier::Audio => {
                let h = blake3::hash(raw_payload.as_bytes());
                let freq = 1200 + u32::from(h.as_bytes()[0]) * 4;
                Ok(RenderedMarker::AudioTone {
                    at_s: spec.at_s,
                    duration_s: spec.duration_s,
                    freq_hz: freq,
                })
            }
        }
    }
}

/// Encodes a [`MarkerSpec`] into its wire string using the fixture's independent true clock.
#[must_use]
pub fn encode_marker_payload(
    spec: &MarkerPayloadSpec,
    true_time: Timestamp,
) -> (String, Option<LocationValue>) {
    let t = spec.override_time.unwrap_or(true_time);
    let unix_ms = t.as_millisecond();
    let location = match (spec.lat, spec.lon) {
        (Some(lat), Some(lon)) => Some(LocationValue {
            lat,
            lon,
            alt_m: spec.alt_m,
            accuracy_m: spec.accuracy_m,
        }),
        _ => None,
    };
    let raw = if spec.version <= 1 {
        format!("TAPELIB-CLOCK:1:{unix_ms}")
    } else {
        MarkerCodec::encode_v2(&MarkerPayload {
            format: MarkerFormat::MarkerV2,
            unix_ms,
            uncertainty_ms: spec.uncertainty_ms,
            location,
            project: spec.project.clone(),
            note: spec.note.clone(),
            marker_id: spec.marker_id.clone(),
            signature: spec.signature.clone(),
            signed_body: None,
        })
    };
    (raw, location)
}

/// Helper writing a rendered QR PGM bitmap into `dir` and returning its path.
pub fn write_qr_pgm(dir: &Path, name: &str, pgm: &[u8]) -> Result<std::path::PathBuf> {
    let p = dir.join(name);
    std::fs::write(&p, pgm).with_context(|| format!("writing {}", p.display()))?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_v2_spec_encodes_and_roundtrips_through_codec() {
        let spec = MarkerPayloadSpec {
            version: 2,
            override_time: None,
            uncertainty_ms: Some(100),
            lat: Some(47.3769),
            lon: Some(8.5417),
            alt_m: Some(408.0),
            accuracy_m: Some(5.0),
            project: Some("Alps".into()),
            note: Some("take 1".into()),
            marker_id: Some("m1".into()),
            signature: None,
        };
        let t: Timestamp = "2026-12-19T14:02:11.250Z".parse().unwrap();
        let (raw, loc) = encode_marker_payload(&spec, t);
        assert!(loc.is_some());
        let parsed = MarkerCodec::parse(&raw).unwrap();
        assert_eq!(parsed.unix_ms, t.as_millisecond());
        assert_eq!(parsed.project.as_deref(), Some("Alps"));
        assert_eq!(parsed.note.as_deref(), Some("take 1"));
    }
}
