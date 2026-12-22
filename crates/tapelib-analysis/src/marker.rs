//! Unified marker payload codec (`docs/content-analysis.md`).
//!
//! Decodes both deployed v1 QR clock formats AND the extensible v2 marker format:
//! - Legacy fixtures v1: `TAPELIB-CLOCK:1:<unix_ms>`
//! - Legacy clock crate v1: `tapelib-clock:<unix_ms>`
//! - Marker v2: `TAPELIB-MARKER:2:t=<unix_ms>[;u=<ms>][;lat=<f>;lon=<f>][;alt=<f>][;acc=<f>][;p=<pct>][;n=<pct>][;id=<id>][;sig=<hex>]`

use serde::{Deserialize, Serialize};

use crate::candidate::LocationValue;

pub const PREFIX_V1_FIXTURES: &str = "TAPELIB-CLOCK:1:";
pub const PREFIX_V1_CLOCK: &str = "tapelib-clock:";
pub const PREFIX_V2_MARKER: &str = "TAPELIB-MARKER:2:";

/// Which wire format a parsed marker used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum MarkerFormat {
    ClockV1Fixtures,
    ClockV1Legacy,
    MarkerV2,
}

/// Trust evaluation result for a parsed marker (authenticity & freshness are separate checks!).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum MarkerTrust {
    /// Valid HMAC signature under household key.
    SignedVerified,
    /// Unsigned marker (e.g. v1 QR clock or v2 without signature).
    Unsigned,
    /// Signature present but invalid or verifier unavailable.
    SignatureInvalid,
}

/// Decoded marker payload shared by QR, audio modem, and future carriers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MarkerPayload {
    pub format: MarkerFormat,
    /// True UTC time in Unix milliseconds.
    pub unix_ms: i64,
    /// Optional clock uncertainty reported by the marker emitter (milliseconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncertainty_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<LocationValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Canonical unsigned payload bytes over which `signature` is computed (for v2 verification).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_body: Option<String>,
}

/// Pluggable household signature verifier (keeps signing keys out of `tapelib-analysis`).
pub trait MarkerVerifier: Send + Sync {
    fn verify(&self, signed_body: &str, signature: &str) -> bool;
}

/// Stateless marker syntax codec.
#[derive(Debug, Clone, Copy, Default)]
pub struct MarkerCodec;

impl MarkerCodec {
    /// Parses any supported marker payload (`TAPELIB-CLOCK:1:...`, `tapelib-clock:...`,
    /// or `TAPELIB-MARKER:2:...`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<MarkerPayload> {
        let s = raw.trim();
        if let Some(rest) = s.strip_prefix(PREFIX_V1_FIXTURES) {
            let ms = rest.trim().parse::<i64>().ok()?;
            return Some(MarkerPayload {
                format: MarkerFormat::ClockV1Fixtures,
                unix_ms: ms,
                uncertainty_ms: None,
                location: None,
                project: None,
                note: None,
                marker_id: None,
                signature: None,
                signed_body: None,
            });
        }
        if let Some(rest) = s.strip_prefix(PREFIX_V1_CLOCK) {
            let ms = rest.trim().parse::<i64>().ok()?;
            return Some(MarkerPayload {
                format: MarkerFormat::ClockV1Legacy,
                unix_ms: ms,
                uncertainty_ms: None,
                location: None,
                project: None,
                note: None,
                marker_id: None,
                signature: None,
                signed_body: None,
            });
        }
        if let Some(rest) = s.strip_prefix(PREFIX_V2_MARKER) {
            return parse_v2(rest);
        }
        None
    }

    /// Encodes a Marker v2 payload string. If `signature` is provided it is appended as `;sig=...`.
    #[must_use]
    pub fn encode_v2(payload: &MarkerPayload) -> String {
        let mut parts = vec![format!("t={}", payload.unix_ms)];
        if let Some(u) = payload.uncertainty_ms {
            parts.push(format!("u={u}"));
        }
        if let Some(loc) = payload.location {
            parts.push(format!("lat={:.6}", loc.lat));
            parts.push(format!("lon={:.6}", loc.lon));
            if let Some(alt) = loc.alt_m {
                parts.push(format!("alt={alt:.1}"));
            }
            if let Some(acc) = loc.accuracy_m {
                parts.push(format!("acc={acc:.1}"));
            }
        }
        if let Some(p) = &payload.project {
            parts.push(format!("p={}", pct_encode(p)));
        }
        if let Some(n) = &payload.note {
            parts.push(format!("n={}", pct_encode(n)));
        }
        if let Some(id) = &payload.marker_id {
            parts.push(format!("id={}", pct_encode(id)));
        }
        let body = format!("{PREFIX_V2_MARKER}{}", parts.join(";"));
        if let Some(sig) = &payload.signature {
            format!("{body};sig={sig}")
        } else {
            body
        }
    }

    /// Evaluates signature trust using an optional [`MarkerVerifier`].
    #[must_use]
    pub fn verify_trust(
        payload: &MarkerPayload,
        verifier: Option<&dyn MarkerVerifier>,
    ) -> MarkerTrust {
        match (&payload.signature, &payload.signed_body, verifier) {
            (None, _, _) => MarkerTrust::Unsigned,
            (Some(sig), Some(body), Some(v)) if v.verify(body, sig) => MarkerTrust::SignedVerified,
            (Some(_), _, _) => MarkerTrust::SignatureInvalid,
        }
    }
}

fn parse_v2(rest: &str) -> Option<MarkerPayload> {
    let mut unix_ms: Option<i64> = None;
    let mut uncertainty_ms: Option<u64> = None;
    let mut lat: Option<f64> = None;
    let mut lon: Option<f64> = None;
    let mut alt_m: Option<f64> = None;
    let mut accuracy_m: Option<f64> = None;
    let mut project: Option<String> = None;
    let mut note: Option<String> = None;
    let mut marker_id: Option<String> = None;
    let mut signature: Option<String> = None;
    let mut unsigned_parts = Vec::new();

    for part in rest.split(';') {
        if part.is_empty() {
            continue;
        }
        let (k, v) = part.split_once('=')?;
        if k != "sig" {
            unsigned_parts.push(part);
        }
        match k {
            "t" => unix_ms = Some(v.parse().ok()?),
            "u" => uncertainty_ms = Some(v.parse().ok()?),
            "lat" => {
                let x: f64 = v.parse().ok()?;
                if !x.is_finite() || !(-90.0..=90.0).contains(&x) {
                    return None;
                }
                lat = Some(x);
            }
            "lon" => {
                let x: f64 = v.parse().ok()?;
                if !x.is_finite() || !(-180.0..=180.0).contains(&x) {
                    return None;
                }
                lon = Some(x);
            }
            "alt" => {
                let x: f64 = v.parse().ok()?;
                if !x.is_finite() {
                    return None;
                }
                alt_m = Some(x);
            }
            "acc" => {
                let x: f64 = v.parse().ok()?;
                if !x.is_finite() || x < 0.0 {
                    return None;
                }
                accuracy_m = Some(x);
            }
            "p" => project = Some(pct_decode(v)?),
            "n" => note = Some(pct_decode(v)?),
            "id" => marker_id = Some(pct_decode(v)?),
            "sig" => {
                if v.is_empty() || v.len() > 128 {
                    return None;
                }
                signature = Some(v.to_owned());
            }
            _ => {}
        }
    }

    let unix_ms = unix_ms?;
    let location = match (lat, lon) {
        (Some(lat), Some(lon)) => Some(LocationValue {
            lat,
            lon,
            alt_m,
            accuracy_m,
        }),
        (None, None) => None,
        _ => return None, // Reject half-specified coordinates!
    };
    let signed_body = Some(format!("{PREFIX_V2_MARKER}{}", unsigned_parts.join(";")));
    Some(MarkerPayload {
        format: MarkerFormat::MarkerV2,
        unix_ms,
        uncertainty_ms,
        location,
        project,
        note,
        marker_id,
        signature,
        signed_body,
    })
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn pct_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let v = u8::from_str_radix(hex, 16).ok()?;
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_vectors_decode_both_legacy_v1_formats_and_v2() {
        let a = MarkerCodec::parse("TAPELIB-CLOCK:1:1797688931250").unwrap();
        assert_eq!(a.format, MarkerFormat::ClockV1Fixtures);
        assert_eq!(a.unix_ms, 1_797_688_931_250);

        let b = MarkerCodec::parse("tapelib-clock:1797688931250").unwrap();
        assert_eq!(b.format, MarkerFormat::ClockV1Legacy);
        assert_eq!(b.unix_ms, 1_797_688_931_250);

        let v2_in = MarkerPayload {
            format: MarkerFormat::MarkerV2,
            unix_ms: 1_797_688_931_250,
            uncertainty_ms: Some(120),
            location: Some(LocationValue {
                lat: 47.3769,
                lon: 8.5417,
                alt_m: Some(408.0),
                accuracy_m: Some(8.5),
            }),
            project: Some("Alps FPV; Day 1".into()),
            note: Some("take 3 = windy".into()),
            marker_id: Some("mk-01".into()),
            signature: Some("deadbeef".into()),
            signed_body: None,
        };
        let encoded = MarkerCodec::encode_v2(&v2_in);
        let parsed = MarkerCodec::parse(&encoded).unwrap();
        assert_eq!(parsed.format, MarkerFormat::MarkerV2);
        assert_eq!(parsed.unix_ms, v2_in.unix_ms);
        assert_eq!(parsed.uncertainty_ms, Some(120));
        assert_eq!(parsed.project.as_deref(), Some("Alps FPV; Day 1"));
        assert_eq!(parsed.note.as_deref(), Some("take 3 = windy"));
        assert_eq!(parsed.marker_id.as_deref(), Some("mk-01"));
        assert_eq!(parsed.signature.as_deref(), Some("deadbeef"));
        assert!((parsed.location.unwrap().lat - 47.3769).abs() < 1e-6);

        // Reject half-specified coordinates.
        assert!(MarkerCodec::parse("TAPELIB-MARKER:2:t=1000;lat=47.0").is_none());
    }
}
