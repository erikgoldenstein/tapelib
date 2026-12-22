//! Camera color profile extraction for Sony ZV-1, Panasonic Lumix S9, and DJI Osmo Nano
//! (photos, videos, and accompanying XML sidecars).
//!
//! Pure Rust, header/box-only reads (never scans `mdat` media payloads):
//! - **Sony ZV-1**:
//!   - Photos: EXIF MakerNotes `PictureProfile` (`PP7` = S-Log2, `PP8`/`PP9` = S-Log3, `PP10` = HLG2).
//!   - Videos: embedded Sony `NonRealTimeMeta` XML in MP4 boxes and accompanying `*.XML` sidecars
//!     (`CaptureGammaEquation`, `CaptureColorPrimaries`, `PictureProfile`).
//! - **Panasonic Lumix S9**:
//!   - Photos: Panasonic MakerNotes & XMP (`PhotoStyle`, `LUT1Name`, `LUT1Opacity`).
//!   - Videos: embedded `PanasonicSemiProMetadataXml` (`CaptureGamma` for V-Log, plus `PhotoStyle` /
//!     `LUT1Name` / `LUT1Opacity` to distinguish ungraded V-Log from baked-in Real Time LUTs).
//! - **DJI Osmo Nano**:
//!   - Videos: proprietary embedded DJI `ColorMode` metadata (`19` = D-Log M; BT.709 alone is
//!     intentionally ignored because it is unreliable on DJI cameras).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::field::{Fields, Val};

const MAX_BOX_SCAN: u64 = 64 << 20;
const MAX_XML_BYTES: u64 = 4 << 20;
const MAX_IMAGE_HEAD: u64 = 2 << 20;

/// Normalized camera color profile & baked-LUT metadata extracted from a clip or photo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ColorProfileInfo {
    /// Canonical slug used by LUT rules (e.g. `"s-log2"`, `"s-log3"`, `"hlg2"`, `"v-log"`,
    /// `"v-log-rtl"`, `"d-log-m"`, `"normal"`).
    pub profile: String,
    /// Human-readable label shown in the UI (e.g. `"S-Log3 (PP8)"`, `"V-Log (ungraded)"`,
    /// `"V-Log + Real Time LUT (CineTeal, 100%)"`, `"D-Log M"`).
    pub label: String,
    /// Color gamut / primaries when reported (e.g. `"S-Gamut3.Cine"`, `"V-Gamut"`, `"D-Gamut"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primaries: Option<String>,
    /// True when the clip is ungraded Log/flat footage expecting a viewing/conversion LUT.
    pub is_log: bool,
    /// True when the camera already baked a Real Time LUT into the image (so an ungraded Log LUT
    /// should not be double-applied).
    #[serde(default)]
    pub baked_lut: bool,
    /// Name of the baked-in camera LUT if present (e.g. Lumix `LUT1Name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baked_lut_name: Option<String>,
    /// Opacity percentage (0–100) of the baked-in camera LUT if present (e.g. Lumix `LUT1Opacity`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baked_lut_opacity: Option<u8>,
    /// Transparent vendor tag / source evidence.
    pub evidence: String,
}

/// Persists extracted color profile metadata into normalized [`Fields`].
pub fn write_to_fields(info: &ColorProfileInfo, out: &mut Fields) {
    out.insert("color_profile".into(), Val::Text(info.profile.clone()));
    out.insert("color_profile_label".into(), Val::Text(info.label.clone()));
    if let Some(p) = &info.primaries {
        out.insert("color_primaries".into(), Val::Text(p.clone()));
    }
    out.insert("color_is_log".into(), Val::Bool(info.is_log));
    out.insert("color_baked_lut".into(), Val::Bool(info.baked_lut));
    if let Some(name) = &info.baked_lut_name {
        out.insert("color_baked_lut_name".into(), Val::Text(name.clone()));
    }
    if let Some(op) = info.baked_lut_opacity {
        out.insert("color_baked_lut_opacity".into(), Val::Num(f64::from(op)));
    }
    out.insert(
        "color_profile_evidence".into(),
        Val::Text(info.evidence.clone()),
    );
}

/// Reconstructs [`ColorProfileInfo`] from previously probed [`Fields`].
#[must_use]
pub fn from_fields(fields: &Fields) -> Option<ColorProfileInfo> {
    let profile = match fields.get("color_profile") {
        Some(Val::Text(t)) if !t.trim().is_empty() => t.trim().to_owned(),
        _ => return None,
    };
    let label = match fields.get("color_profile_label") {
        Some(Val::Text(t)) if !t.trim().is_empty() => t.trim().to_owned(),
        _ => profile.clone(),
    };
    let primaries = match fields.get("color_primaries") {
        Some(Val::Text(t)) if !t.trim().is_empty() => Some(t.trim().to_owned()),
        _ => None,
    };
    let is_log = matches!(fields.get("color_is_log"), Some(Val::Bool(true)));
    let baked_lut = matches!(fields.get("color_baked_lut"), Some(Val::Bool(true)));
    let baked_lut_name = match fields.get("color_baked_lut_name") {
        Some(Val::Text(t)) if !t.trim().is_empty() => Some(t.trim().to_owned()),
        _ => None,
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let baked_lut_opacity = match fields.get("color_baked_lut_opacity") {
        Some(Val::Num(n)) if n.is_finite() => Some(n.clamp(0.0, 100.0).round() as u8),
        _ => None,
    };
    let evidence = match fields.get("color_profile_evidence") {
        Some(Val::Text(t)) => t.clone(),
        _ => "probe".into(),
    };
    Some(ColorProfileInfo {
        profile,
        label,
        primaries,
        is_log,
        baked_lut,
        baked_lut_name,
        baked_lut_opacity,
        evidence,
    })
}

/// Inspects a media file (MP4/MOV/JPEG/TIFF/RAW) plus optional accompanying sidecar files (such as
/// Sony `C0001M01.XML`) to identify the camera's color profile and baked-LUT status.
#[must_use]
pub fn extract_from_file(path: &Path, sidecars: &[&Path]) -> Option<ColorProfileInfo> {
    // 1. Check accompanying XML sidecars first (e.g. Sony ZV-1 NonRealTimeMeta XML).
    for sc in sidecars {
        if sc
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("xml") || e.eq_ignore_ascii_case("xmp"))
            && let Ok(text) = read_text_bounded(sc, MAX_XML_BYTES)
            && let Some(info) = parse_xml_color_profile(&text, "sidecar XML")
        {
            return Some(info);
        }
    }

    // 2. Inspect the primary file by magic header (never trusting extension alone).
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 16];
    let n = f.read(&mut head).ok()?;
    if n < 8 {
        return None;
    }

    // ISO BMFF / QuickTime (MP4, MOV, M4V)
    let top: &[&[u8; 4]] = &[
        b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"pnot", b"uuid",
    ];
    if top.iter().any(|k| &head[4..8] == *k) {
        return extract_from_bmff(&mut f);
    }

    // JPEG (SOI `FF D8`) -> scan APP1 EXIF MakerNotes + APP1 XMP
    if head[0] == 0xFF && head[1] == 0xD8 {
        return extract_from_jpeg(&mut f);
    }

    // TIFF / Sony ARW / Panasonic RW2 (`II*\0`, `MM\0*`, or Panasonic RW2 `IIU\0`)
    if (&head[0..4] == b"II*\0") || (&head[0..4] == b"MM\0*") || (&head[0..4] == b"IIU\0") {
        let mut buf = Vec::new();
        f.seek(SeekFrom::Start(0)).ok()?;
        f.take(MAX_IMAGE_HEAD).read_to_end(&mut buf).ok()?;
        return extract_from_tiff(&buf);
    }

    None
}

fn read_text_bounded(path: &Path, max: u64) -> std::io::Result<String> {
    let f = File::open(path)?;
    let mut s = String::new();
    f.take(max).read_to_string(&mut s)?;
    Ok(s)
}

// ---------------------------------------------------------------------------
// MP4 / QuickTime BMFF extraction (Sony XML, Lumix PanasonicSemiProMetadataXml, DJI ColorMode)
// ---------------------------------------------------------------------------

fn extract_from_bmff(f: &mut File) -> Option<ColorProfileInfo> {
    let len = f.metadata().ok()?.len();
    let mut pos = 0u64;
    let mut moov: Option<Vec<u8>> = None;
    let mut extra_payloads: Vec<Vec<u8>> = Vec::new();

    while pos + 8 <= len {
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut h = [0u8; 16];
        let n = f.read(&mut h).ok()?;
        if n < 8 {
            break;
        }
        let kind: [u8; 4] = h[4..8].try_into().ok()?;
        let (size, hdr) = match u32::from_be_bytes(h[..4].try_into().ok()?) {
            0 => (len - pos, 8u64),
            1 if n >= 16 => (u64::from_be_bytes(h[8..16].try_into().ok()?), 16u64),
            s => (u64::from(s), 8u64),
        };
        if size < hdr || pos.checked_add(size).is_none_or(|end| end > len) {
            break;
        }
        let body = size - hdr;
        if &kind == b"moov" && body <= MAX_BOX_SCAN {
            let mut b = Vec::new();
            f.seek(SeekFrom::Start(pos + hdr)).ok()?;
            f.take(body).read_to_end(&mut b).ok()?;
            moov = Some(b);
        } else if (&kind == b"uuid" || &kind == b"meta" || &kind == b"udta")
            && body <= MAX_XML_BYTES
        {
            let mut b = Vec::new();
            f.seek(SeekFrom::Start(pos + hdr)).ok()?;
            f.take(body).read_to_end(&mut b).ok()?;
            extra_payloads.push(b);
        }
        pos += size;
    }

    if let Some(ref m) = moov
        && let Some(info) = extract_from_moov_bytes(m)
    {
        return Some(info);
    }
    for payload in &extra_payloads {
        if let Some(info) = parse_embedded_blob(payload, "embedded MP4 box") {
            return Some(info);
        }
    }
    None
}

/// Extracts camera color profile metadata from a raw `moov` box body (also called by `mp4::read`).
#[must_use]
pub fn extract_from_moov_bytes(moov: &[u8]) -> Option<ColorProfileInfo> {
    // 1. Check Apple/QuickTime `mdta` keys (`ColorMode`, `com.dji.*`, `PictureProfile`, `PhotoStyle`, etc.)
    if let Some(info) = extract_from_mdta_box(moov) {
        return Some(info);
    }
    // 2. Scan `moov` for embedded XML / vendor boxes:
    //    - Sony `NonRealTimeMeta` (`CaptureGammaEquation` / `CaptureColorPrimaries`)
    //    - Panasonic `PanasonicSemiProMetadataXml` (`CaptureGamma`, `PhotoStyle`, `LUT1Name`, `LUT1Opacity`)
    //    - DJI proprietary metadata (`ColorMode` = 19 -> D-Log M)
    parse_embedded_blob(moov, "embedded MP4 metadata")
}

fn bmff_children(mut b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    while b.len() >= 8 {
        let kind: [u8; 4] = [b[4], b[5], b[6], b[7]];
        let raw_size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        let (size, hdr) = match raw_size {
            0 => (b.len(), 8),
            1 if b.len() >= 16 => {
                let s = u64::from_be_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]);
                match usize::try_from(s) {
                    Ok(v) => (v, 16),
                    Err(_) => break,
                }
            }
            s => (s as usize, 8),
        };
        if size < hdr || size > b.len() {
            break;
        }
        out.push((kind, &b[hdr..size]));
        b = &b[size..];
    }
    out
}

fn bmff_find<'a>(b: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    let (first, rest) = path.split_first()?;
    let (_, body) = bmff_children(b).into_iter().find(|(k, _)| k == *first)?;
    if rest.is_empty() {
        Some(body)
    } else {
        bmff_find(body, rest)
    }
}

fn extract_from_mdta_box(moov: &[u8]) -> Option<ColorProfileInfo> {
    let meta = bmff_find(moov, &[b"meta"])?;
    let meta = if meta.get(4..8) == Some(b"hdlr") {
        meta
    } else {
        &meta[4.min(meta.len())..]
    };
    let keys = bmff_find(meta, &[b"keys"])?;
    let ilst = bmff_find(meta, &[b"ilst"])?;

    let mut names = Vec::new();
    let mut k = keys.get(8..).unwrap_or_default();
    while k.len() >= 8 {
        let size = u32::from_be_bytes([k[0], k[1], k[2], k[3]]) as usize;
        if size < 8 || size > k.len() {
            break;
        }
        names.push(String::from_utf8_lossy(&k[8..size]).into_owned());
        k = &k[size..];
    }

    let mut dji_color_mode: Option<i64> = None;
    let mut dji_color_text: Option<String> = None;
    let mut sony_pp: Option<String> = None;
    let mut panasonic_xml: Option<String> = None;

    for (idx, item) in bmff_children(ilst) {
        let i = u32::from_be_bytes(idx) as usize;
        let Some(name) = i.checked_sub(1).and_then(|i| names.get(i)) else {
            continue;
        };
        let Some(data) = bmff_find(item, &[b"data"]) else {
            continue;
        };
        if data.len() < 8 {
            continue;
        }
        let dtype = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        let val = &data[8..];
        let low_name = name.to_ascii_lowercase();

        if low_name.contains("colormode") || low_name.contains("color_mode") {
            if dtype == 1 {
                let s = String::from_utf8_lossy(val).trim().to_owned();
                if let Ok(n) = s.parse::<i64>() {
                    dji_color_mode = Some(n);
                } else if !s.is_empty() {
                    dji_color_text = Some(s);
                }
            } else if matches!(dtype, 21 | 22 | 65 | 66 | 67) {
                dji_color_mode = decode_be_int(val);
            }
        } else if low_name.contains("pictureprofile") || low_name.contains("picture_profile") {
            if dtype == 1 {
                sony_pp = Some(String::from_utf8_lossy(val).trim().to_owned());
            }
        } else if low_name.contains("panasonicsemiprometadataxml")
            || (low_name.contains("panasonic") && dtype == 1)
        {
            panasonic_xml = Some(String::from_utf8_lossy(val).into_owned());
        }
    }

    if let Some(xml) = panasonic_xml
        && let Some(info) = parse_panasonic_xml(&xml, "MP4 mdta PanasonicSemiProMetadataXml")
    {
        return Some(info);
    }
    if let Some(code) = dji_color_mode
        && let Some(info) = map_dji_color_mode_int(code, "MP4 mdta ColorMode")
    {
        return Some(info);
    }
    if let Some(txt) = dji_color_text
        && let Some(info) = map_dji_color_mode_str(&txt, "MP4 mdta ColorMode")
    {
        return Some(info);
    }
    if let Some(pp) = sony_pp
        && let Some(info) = map_sony_picture_profile(&pp, "MP4 mdta PictureProfile")
    {
        return Some(info);
    }
    None
}

fn decode_be_int(b: &[u8]) -> Option<i64> {
    match b.len() {
        1 => Some(i64::from(b[0])),
        2 => Some(i64::from(u16::from_be_bytes([b[0], b[1]]))),
        4 => Some(i64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))),
        8 => i64::try_from(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
        .ok(),
        _ => None,
    }
}

/// Scans an arbitrary binary metadata blob (MP4 `moov`, `udta`, `uuid`, `meta`, etc.) for
/// Sony XML, Panasonic `PanasonicSemiProMetadataXml`, or DJI `ColorMode` markers.
fn parse_embedded_blob(bytes: &[u8], source: &str) -> Option<ColorProfileInfo> {
    let text = String::from_utf8_lossy(bytes);

    // 1. Sony NonRealTimeMeta XML or Panasonic SemiPro XML embedded inside MP4/MOV boxes.
    if let Some(info) = parse_xml_color_profile(&text, source) {
        return Some(info);
    }

    // 2. DJI proprietary embedded `ColorMode` metadata (e.g. `ColorMode=19`, `"ColorMode":19`,
    //    `color_mode: 19`, or binary key followed by integer value in `djmd`/`dbgi` atoms).
    if let Some(info) = parse_dji_color_mode_in_text(&text, source) {
        return Some(info);
    }

    None
}

// ---------------------------------------------------------------------------
// XML parsers (Sony NonRealTimeMeta & PanasonicSemiProMetadataXml & DJI XMP)
// ---------------------------------------------------------------------------

/// Parses Sony XML (`CaptureGammaEquation` / `CaptureColorPrimaries` / `PictureProfile`),
/// Panasonic `PanasonicSemiProMetadataXml` (`CaptureGamma`, `PhotoStyle`, `LUT1Name`, `LUT1Opacity`),
/// or DJI XMP/XML (`ColorMode`).
#[must_use]
pub fn parse_xml_color_profile(xml: &str, source: &str) -> Option<ColorProfileInfo> {
    // 1. Panasonic SemiProMetadataXml / Lumix S9 XML
    if (xml.contains("PanasonicSemiProMetadataXml")
        || xml.contains("CaptureGamma>")
        || xml.contains("LUT1Name")
        || xml.contains("PhotoStyle"))
        && let Some(info) = parse_panasonic_xml(xml, source)
    {
        return Some(info);
    }

    // 2. Sony NonRealTimeMeta XML (`CaptureGammaEquation`, `CaptureColorPrimaries`, `PictureProfile`)
    let gamma = extract_sony_item(xml, "CaptureGammaEquation")
        .or_else(|| extract_xml_tag_or_attr(xml, "CaptureGammaEquation"));
    let primaries = extract_sony_item(xml, "CaptureColorPrimaries")
        .or_else(|| extract_xml_tag_or_attr(xml, "CaptureColorPrimaries"));
    let pp = extract_sony_item(xml, "PictureProfile")
        .or_else(|| extract_xml_tag_or_attr(xml, "PictureProfile"));

    if gamma.is_some() || pp.is_some() {
        return build_sony_profile(
            gamma.as_deref(),
            primaries.as_deref(),
            pp.as_deref(),
            source,
        );
    }

    // 3. DJI XML/XMP `ColorMode`
    if let Some(cm) = extract_xml_tag_or_attr(xml, "ColorMode")
        .or_else(|| extract_xml_tag_or_attr(xml, "drone-dji:ColorMode"))
        .or_else(|| extract_xml_tag_or_attr(xml, "dji:ColorMode"))
    {
        if let Ok(n) = cm.trim().parse::<i64>() {
            if let Some(info) = map_dji_color_mode_int(n, source) {
                return Some(info);
            }
        } else if let Some(info) = map_dji_color_mode_str(&cm, source) {
            return Some(info);
        }
    }

    None
}

fn parse_panasonic_xml(xml: &str, source: &str) -> Option<ColorProfileInfo> {
    let capture_gamma = extract_xml_tag_or_attr(xml, "CaptureGamma")
        .or_else(|| extract_xml_tag_or_attr(xml, "Gamma"));
    let photo_style = extract_xml_tag_or_attr(xml, "PhotoStyle")
        .or_else(|| extract_xml_tag_or_attr(xml, "Panasonic:PhotoStyle"));
    let lut1_name = extract_xml_tag_or_attr(xml, "LUT1Name")
        .or_else(|| extract_xml_tag_or_attr(xml, "LutName"))
        .or_else(|| extract_xml_tag_or_attr(xml, "RealTimeLUTName"))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none") && s != "-" && s != "Off");
    let lut1_opacity = extract_xml_tag_or_attr(xml, "LUT1Opacity")
        .or_else(|| extract_xml_tag_or_attr(xml, "LutOpacity"))
        .and_then(|s| s.trim().trim_end_matches('%').parse::<u8>().ok())
        .map(|v| v.min(100));

    build_panasonic_profile(
        capture_gamma.as_deref(),
        photo_style.as_deref(),
        lut1_name.as_deref(),
        lut1_opacity,
        source,
    )
}

fn build_panasonic_profile(
    capture_gamma: Option<&str>,
    photo_style: Option<&str>,
    lut1_name: Option<&str>,
    lut1_opacity: Option<u8>,
    source: &str,
) -> Option<ColorProfileInfo> {
    let gamma_low = capture_gamma.map(str::to_ascii_lowercase);
    let style_low = photo_style.map(str::to_ascii_lowercase);

    let is_vlog = gamma_low
        .as_deref()
        .is_some_and(|g| g.contains("v-log") || g.contains("vlog"))
        || style_low
            .as_deref()
            .is_some_and(|s| s.contains("v-log") || s.contains("vlog"));

    let style_is_rtl = style_low
        .as_deref()
        .is_some_and(|s| s.contains("real time lut") || s.contains("realtime lut") || s == "rtl");
    let has_active_lut = lut1_name.is_some() && lut1_opacity.unwrap_or(100) > 0;
    let baked_lut = has_active_lut || style_is_rtl;

    if !is_vlog && !baked_lut && photo_style.is_none() && capture_gamma.is_none() {
        return None;
    }

    let mut ev_parts = Vec::new();
    if let Some(g) = capture_gamma {
        ev_parts.push(format!("CaptureGamma={g}"));
    }
    if let Some(s) = photo_style {
        ev_parts.push(format!("PhotoStyle={s}"));
    }
    if let Some(l) = lut1_name {
        ev_parts.push(format!("LUT1Name={l}"));
    }
    if let Some(op) = lut1_opacity {
        ev_parts.push(format!("LUT1Opacity={op}%"));
    }
    let evidence = format!("{source}: {}", ev_parts.join(", "));

    if baked_lut {
        let lut_desc = match (lut1_name, lut1_opacity) {
            (Some(n), Some(op)) => format!("{n}, {op}%"),
            (Some(n), None) => n.to_owned(),
            (None, Some(op)) => format!("{op}%"),
            (None, None) => "baked".to_owned(),
        };
        let (profile, label) = if is_vlog {
            (
                "v-log-rtl".to_owned(),
                format!("V-Log + Real Time LUT ({lut_desc})"),
            )
        } else {
            (
                "real-time-lut".to_owned(),
                format!("Real Time LUT ({lut_desc})"),
            )
        };
        return Some(ColorProfileInfo {
            profile,
            label,
            primaries: is_vlog.then(|| "V-Gamut".to_owned()),
            is_log: false,
            baked_lut: true,
            baked_lut_name: lut1_name.map(str::to_owned),
            baked_lut_opacity: lut1_opacity,
            evidence,
        });
    }

    if is_vlog {
        return Some(ColorProfileInfo {
            profile: "v-log".to_owned(),
            label: "V-Log (ungraded)".to_owned(),
            primaries: Some("V-Gamut".to_owned()),
            is_log: true,
            baked_lut: false,
            baked_lut_name: None,
            baked_lut_opacity: lut1_opacity,
            evidence,
        });
    }

    // Non-Log Panasonic profile (e.g. Standard, Cinelike D2, Like709, Flat)
    let raw = capture_gamma.or(photo_style)?;
    let slug = slugify_profile(raw);
    if slug.is_empty() {
        return None;
    }
    Some(ColorProfileInfo {
        profile: slug,
        label: raw.trim().to_owned(),
        primaries: None,
        is_log: false,
        baked_lut: false,
        baked_lut_name: None,
        baked_lut_opacity: lut1_opacity,
        evidence,
    })
}

fn build_sony_profile(
    gamma: Option<&str>,
    primaries_raw: Option<&str>,
    pp_raw: Option<&str>,
    source: &str,
) -> Option<ColorProfileInfo> {
    let primaries = primaries_raw.and_then(normalize_sony_primaries);
    let mut ev_parts = Vec::new();
    if let Some(g) = gamma {
        ev_parts.push(format!("CaptureGammaEquation={g}"));
    }
    if let Some(p) = primaries_raw {
        ev_parts.push(format!("CaptureColorPrimaries={p}"));
    }
    if let Some(pp) = pp_raw {
        ev_parts.push(format!("PictureProfile={pp}"));
    }
    let evidence = format!("{source}: {}", ev_parts.join(", "));

    if let Some(g) = gamma {
        let low = g.trim().to_ascii_lowercase();
        let (profile, label, is_log, default_prim) =
            if low.contains("s-log3") || low.contains("slog3") {
                (
                    "s-log3".to_owned(),
                    if let Some(pp) = pp_raw {
                        format!("S-Log3 ({pp})")
                    } else {
                        "S-Log3".to_owned()
                    },
                    true,
                    if low.contains("cine") {
                        Some("S-Gamut3.Cine".to_owned())
                    } else {
                        Some("S-Gamut3".to_owned())
                    },
                )
            } else if low.contains("s-log2") || low.contains("slog2") {
                (
                    "s-log2".to_owned(),
                    if let Some(pp) = pp_raw {
                        format!("S-Log2 ({pp})")
                    } else {
                        "S-Log2".to_owned()
                    },
                    true,
                    Some("S-Gamut".to_owned()),
                )
            } else if low.contains("hlg2") || low.contains("rec2100-hlg") || low.contains("hlg") {
                (
                    "hlg2".to_owned(),
                    if let Some(pp) = pp_raw {
                        format!("HLG2 ({pp})")
                    } else {
                        "HLG2".to_owned()
                    },
                    true,
                    Some("BT.2020".to_owned()),
                )
            } else {
                (slugify_profile(g), g.trim().to_owned(), false, None)
            };
        return Some(ColorProfileInfo {
            profile,
            label,
            primaries: primaries.or(default_prim),
            is_log,
            baked_lut: false,
            baked_lut_name: None,
            baked_lut_opacity: None,
            evidence,
        });
    }

    if let Some(pp) = pp_raw {
        let mut info = map_sony_picture_profile(pp, source)?;
        if primaries.is_some() {
            info.primaries = primaries;
        }
        info.evidence = evidence;
        return Some(info);
    }
    None
}

fn normalize_sony_primaries(raw: &str) -> Option<String> {
    let low = raw.trim().to_ascii_lowercase();
    if low.is_empty() {
        return None;
    }
    if low.contains("s-gamut3-cine") || low.contains("s-gamut3.cine") || low.contains("sgamut3cine")
    {
        Some("S-Gamut3.Cine".into())
    } else if low.contains("s-gamut3") || low.contains("sgamut3") {
        Some("S-Gamut3".into())
    } else if low.contains("s-gamut") || low.contains("sgamut") {
        Some("S-Gamut".into())
    } else if low.contains("2020") {
        Some("BT.2020".into())
    } else if low.contains("709") {
        Some("BT.709".into())
    } else {
        Some(raw.trim().to_owned())
    }
}

/// Maps Sony ZV-1 `PictureProfile` factory defaults (`PP7` = S-Log2, `PP8`/`PP9` = S-Log3,
/// `PP10` = HLG2).
#[must_use]
pub fn map_sony_picture_profile(raw: &str, source: &str) -> Option<ColorProfileInfo> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") || trimmed == "0" {
        return None;
    }
    let up = trimmed.to_ascii_uppercase();
    let num: Option<u8> = up
        .strip_prefix("PP")
        .or_else(|| up.strip_prefix("PICTURE PROFILE "))
        .and_then(|r| r.trim().parse::<u8>().ok())
        .or_else(|| up.parse::<u8>().ok());

    let (profile, label, primaries, is_log) = match num {
        Some(7) => ("s-log2", "S-Log2 (PP7)".to_owned(), Some("S-Gamut"), true),
        Some(8) => (
            "s-log3",
            "S-Log3 (PP8)".to_owned(),
            Some("S-Gamut3.Cine"),
            true,
        ),
        Some(9) => ("s-log3", "S-Log3 (PP9)".to_owned(), Some("S-Gamut3"), true),
        Some(10) => ("hlg2", "HLG2 (PP10)".to_owned(), Some("BT.2020"), true),
        Some(n) if (1..=11).contains(&n) => {
            return Some(ColorProfileInfo {
                profile: format!("pp{n}"),
                label: format!("PP{n}"),
                primaries: None,
                is_log: false,
                baked_lut: false,
                baked_lut_name: None,
                baked_lut_opacity: None,
                evidence: format!("{source}: PictureProfile=PP{n}"),
            });
        }
        _ => {
            if up.contains("S-LOG3") || up.contains("SLOG3") {
                ("s-log3", "S-Log3".to_owned(), Some("S-Gamut3.Cine"), true)
            } else if up.contains("S-LOG2") || up.contains("SLOG2") {
                ("s-log2", "S-Log2".to_owned(), Some("S-Gamut"), true)
            } else if up.contains("HLG2") || up.contains("HLG") {
                ("hlg2", "HLG2".to_owned(), Some("BT.2020"), true)
            } else {
                return None;
            }
        }
    };

    Some(ColorProfileInfo {
        profile: profile.to_owned(),
        label,
        primaries: primaries.map(str::to_owned),
        is_log,
        baked_lut: false,
        baked_lut_name: None,
        baked_lut_opacity: None,
        evidence: format!("{source}: PictureProfile={trimmed}"),
    })
}

fn map_dji_color_mode_int(code: i64, source: &str) -> Option<ColorProfileInfo> {
    let (profile, label, primaries, is_log) = match code {
        19 => ("d-log-m", "D-Log M", Some("D-Gamut"), true),
        3 => ("d-log", "D-Log", Some("D-Gamut"), true),
        2 => ("d-cinelike", "D-Cinelike", None, true),
        0 | 1 => ("normal", "Normal", None, false),
        _ => return None,
    };
    Some(ColorProfileInfo {
        profile: profile.to_owned(),
        label: label.to_owned(),
        primaries: primaries.map(str::to_owned),
        is_log,
        baked_lut: false,
        baked_lut_name: None,
        baked_lut_opacity: None,
        evidence: format!("{source}: ColorMode={code}"),
    })
}

fn map_dji_color_mode_str(raw: &str, source: &str) -> Option<ColorProfileInfo> {
    let low = raw.trim().to_ascii_lowercase();
    if low.contains("d-log m")
        || low.contains("d-log-m")
        || low.contains("dlog-m")
        || low == "dlogm"
    {
        return Some(ColorProfileInfo {
            profile: "d-log-m".to_owned(),
            label: "D-Log M".to_owned(),
            primaries: Some("D-Gamut".to_owned()),
            is_log: true,
            baked_lut: false,
            baked_lut_name: None,
            baked_lut_opacity: None,
            evidence: format!("{source}: ColorMode={}", raw.trim()),
        });
    }
    if low.contains("d-log") || low == "dlog" {
        return Some(ColorProfileInfo {
            profile: "d-log".to_owned(),
            label: "D-Log".to_owned(),
            primaries: Some("D-Gamut".to_owned()),
            is_log: true,
            baked_lut: false,
            baked_lut_name: None,
            baked_lut_opacity: None,
            evidence: format!("{source}: ColorMode={}", raw.trim()),
        });
    }
    if low.contains("cinelike") {
        return Some(ColorProfileInfo {
            profile: "d-cinelike".to_owned(),
            label: "D-Cinelike".to_owned(),
            primaries: None,
            is_log: true,
            baked_lut: false,
            baked_lut_name: None,
            baked_lut_opacity: None,
            evidence: format!("{source}: ColorMode={}", raw.trim()),
        });
    }
    None
}

fn parse_dji_color_mode_in_text(text: &str, source: &str) -> Option<ColorProfileInfo> {
    // Look for `ColorMode` or `color_mode` followed by `=`, `:`, or whitespace and an integer/string.
    for needle in ["ColorMode", "color_mode"] {
        let mut from = 0;
        while let Some(pos) = text[from..].find(needle).map(|i| i + from) {
            from = pos + needle.len();
            let rest = &text[from..text.len().min(from + 48)];
            let trimmed = rest.trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, '=' | ':' | '"' | '\'' | '\0')
            });
            let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
            if !digits.is_empty()
                && let Ok(code) = digits.parse::<i64>()
                && let Some(info) = map_dji_color_mode_int(code, source)
            {
                return Some(info);
            }
            let word: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == ' ')
                .collect();
            if !word.is_empty()
                && let Some(info) = map_dji_color_mode_str(&word, source)
            {
                return Some(info);
            }
        }
    }
    None
}

/// Extracts Sony `<Item name="KEY" value="VAL"/>` (attribute order independent).
fn extract_sony_item(xml: &str, item_name: &str) -> Option<String> {
    let pat_double = format!("name=\"{item_name}\"");
    let pat_single = format!("name='{item_name}'");
    let mut from = 0;
    while let Some(idx) = xml[from..]
        .find(&pat_double)
        .or_else(|| xml[from..].find(&pat_single))
        .map(|i| i + from)
    {
        from = idx + item_name.len();
        let start = xml[..idx].rfind('<')?;
        let end = xml[idx..].find('>')? + idx;
        let tag = &xml[start..=end];
        if let Some(val) = extract_attr(tag, "value") {
            return Some(val);
        }
    }
    None
}

fn extract_attr(tag: &str, attr: &str) -> Option<String> {
    for q in ['"', '\''] {
        let pat = format!("{attr}={q}");
        let mut from = 0;
        while let Some(i) = tag[from..].find(&pat).map(|p| p + from) {
            from = i + pat.len();
            if i == 0 || tag[..i].ends_with(|c: char| c.is_whitespace()) {
                let end = tag[from..].find(q)? + from;
                return Some(tag[from..end].trim().to_owned());
            }
        }
    }
    None
}

fn extract_xml_tag_or_attr(xml: &str, name: &str) -> Option<String> {
    if let Some(v) = extract_attr(xml, name) {
        return Some(v);
    }
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut from = 0;
    while let Some(i) = xml[from..].find(&open).map(|p| p + from) {
        from = i + open.len();
        let next = xml[from..].chars().next()?;
        if next != '>' && !next.is_whitespace() && next != '/' {
            continue;
        }
        let gt = xml[from..].find('>')? + from;
        if xml.as_bytes().get(gt.saturating_sub(1)) == Some(&b'/') {
            continue;
        }
        let body_start = gt + 1;
        let body_end = xml[body_start..].find(&close)? + body_start;
        let val = xml[body_start..body_end].trim();
        if !val.is_empty() {
            return Some(val.to_owned());
        }
    }
    None
}

fn slugify_profile(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_owned()
}

// ---------------------------------------------------------------------------
// JPEG APP1 (EXIF MakerNotes + XMP) and TIFF / RAW MakerNote extraction
// ---------------------------------------------------------------------------

fn extract_from_jpeg(f: &mut File) -> Option<ColorProfileInfo> {
    f.seek(SeekFrom::Start(2)).ok()?;
    let mut exif_bytes: Option<Vec<u8>> = None;
    let mut xmp_text: Option<String> = None;

    loop {
        let mut m = [0u8; 4];
        if f.read_exact(&mut m).is_err() || m[0] != 0xFF {
            break;
        }
        if m[1] == 0xDA || m[1] == 0xD9 {
            break;
        }
        let len = u64::from(u16::from_be_bytes([m[2], m[3]])).saturating_sub(2);
        if len > MAX_IMAGE_HEAD {
            f.seek(SeekFrom::Current(i64::try_from(len).ok()?)).ok()?;
            continue;
        }
        let mut seg = Vec::new();
        f.by_ref().take(len).read_to_end(&mut seg).ok()?;
        if m[1] == 0xE1 {
            if seg.starts_with(b"Exif\0\0") && exif_bytes.is_none() {
                exif_bytes = Some(seg[6..].to_vec());
            } else if seg.starts_with(b"http://ns.adobe.com/xap/1.0/\0") && xmp_text.is_none() {
                xmp_text = Some(
                    String::from_utf8_lossy(&seg[b"http://ns.adobe.com/xap/1.0/\0".len()..])
                        .into_owned(),
                );
            }
        }
    }

    if let Some(tiff) = exif_bytes
        && let Some(info) = extract_from_tiff(&tiff)
    {
        return Some(info);
    }
    if let Some(xml) = xmp_text
        && let Some(info) = parse_xml_color_profile(&xml, "JPEG XMP")
    {
        return Some(info);
    }
    None
}

#[derive(Clone, Copy)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn u16(self, b: &[u8], off: usize) -> Option<u16> {
        let s: [u8; 2] = b.get(off..off + 2)?.try_into().ok()?;
        Some(match self {
            Self::Little => u16::from_le_bytes(s),
            Self::Big => u16::from_be_bytes(s),
        })
    }

    fn u32(self, b: &[u8], off: usize) -> Option<u32> {
        let s: [u8; 4] = b.get(off..off + 4)?.try_into().ok()?;
        Some(match self {
            Self::Little => u32::from_le_bytes(s),
            Self::Big => u32::from_be_bytes(s),
        })
    }
}

struct IfdEntry<'a> {
    tag: u16,
    typ: u16,
    count: u32,
    raw_val: [u8; 4],
    data: &'a [u8],
}

fn read_ifd(tiff: &[u8], ifd_off: usize, endian: Endian) -> Vec<IfdEntry<'_>> {
    let mut out = Vec::new();
    let Some(n) = endian.u16(tiff, ifd_off).map(usize::from) else {
        return out;
    };
    let mut pos = ifd_off + 2;
    for _ in 0..n.min(512) {
        if pos + 12 > tiff.len() {
            break;
        }
        let Some(tag) = endian.u16(tiff, pos) else {
            break;
        };
        let Some(typ) = endian.u16(tiff, pos + 2) else {
            break;
        };
        let Some(count) = endian.u32(tiff, pos + 4) else {
            break;
        };
        let raw_val: [u8; 4] = [tiff[pos + 8], tiff[pos + 9], tiff[pos + 10], tiff[pos + 11]];
        let unit = match typ {
            3 | 8 => 2usize,
            4 | 9 | 11 => 4,
            5 | 10 | 12 => 8,
            _ => 1,
        };
        let byte_len = usize::try_from(count).unwrap_or(0).saturating_mul(unit);
        let data = if byte_len <= 4 {
            &tiff[pos + 8..pos + 8 + byte_len]
        } else if let Some(off) = endian.u32(tiff, pos + 8).map(|v| v as usize)
            && off
                .checked_add(byte_len)
                .is_some_and(|end| end <= tiff.len())
        {
            &tiff[off..off + byte_len]
        } else {
            &[]
        };
        out.push(IfdEntry {
            tag,
            typ,
            count,
            raw_val,
            data,
        });
        pos += 12;
    }
    out
}

fn entry_as_str(e: &IfdEntry<'_>) -> Option<String> {
    if e.data.is_empty() {
        return None;
    }
    let s = String::from_utf8_lossy(e.data);
    let trimmed = s.trim_end_matches('\0').trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn entry_as_u32(e: &IfdEntry<'_>, endian: Endian) -> Option<u32> {
    match e.typ {
        1 => e.data.first().copied().map(u32::from),
        3 => endian.u16(e.data, 0).map(u32::from),
        4 => endian.u32(e.data, 0),
        _ if e.count == 1 => endian.u32(&e.raw_val, 0),
        _ => None,
    }
}

/// Parses EXIF TIFF IFD0 -> ExifIFD -> MakerNotes (Sony `PictureProfile`, Panasonic `PhotoStyle`
/// + `LUT1Name` + `LUT1Opacity`) and embedded XMP (tag `0x02BC`).
#[must_use]
pub fn extract_from_tiff(tiff: &[u8]) -> Option<ColorProfileInfo> {
    if tiff.len() < 8 {
        return None;
    }
    let endian = match &tiff[0..2] {
        b"II" => Endian::Little,
        b"MM" => Endian::Big,
        _ => return None,
    };
    let ifd0_off = endian.u32(tiff, 4)? as usize;
    let ifd0 = read_ifd(tiff, ifd0_off, endian);

    let make = ifd0
        .iter()
        .find(|e| e.tag == 0x010F)
        .and_then(entry_as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    // Check embedded TIFF XMP packet (tag 0x02BC)
    let xmp_entry = ifd0
        .iter()
        .find(|e| e.tag == 0x02BC)
        .map(|e| String::from_utf8_lossy(e.data).into_owned());

    let exif_ifd_off = ifd0
        .iter()
        .find(|e| e.tag == 0x8769)
        .and_then(|e| entry_as_u32(e, endian))
        .map(|v| v as usize);

    if let Some(off) = exif_ifd_off {
        let exif_ifd = read_ifd(tiff, off, endian);
        if let Some(mn) = exif_ifd.iter().find(|e| e.tag == 0x927C) {
            let mn_off = endian.u32(&mn.raw_val, 0).map(|v| v as usize);
            if let Some(mn_off) = mn_off
                && mn_off < tiff.len()
            {
                // Panasonic MakerNote (`Panasonic\0\0\0` + little-endian IFD)
                if mn.data.starts_with(b"Panasonic\0\0\0") || make.contains("panasonic") {
                    let sub_off = if mn.data.starts_with(b"Panasonic\0\0\0") {
                        mn_off + 12
                    } else {
                        mn_off
                    };
                    if let Some(info) = parse_panasonic_makernote(tiff, sub_off, Endian::Little) {
                        return Some(info);
                    }
                }
                // Sony MakerNote (`SONY DSC \0\0\0` + IFD, or raw IFD at mn_off)
                if mn.data.starts_with(b"SONY DSC \0\0\0")
                    || mn.data.starts_with(b"SONY CAM \0\0\0")
                    || make.contains("sony")
                {
                    let sub_off = if mn.data.starts_with(b"SONY ") && mn.data.len() >= 12 {
                        mn_off + 12
                    } else {
                        mn_off
                    };
                    if let Some(info) = parse_sony_makernote(tiff, sub_off, endian) {
                        return Some(info);
                    }
                }
            }
        }
    }

    if let Some(xml) = xmp_entry
        && let Some(info) = parse_xml_color_profile(&xml, "EXIF XMP")
    {
        return Some(info);
    }

    None
}

fn parse_sony_makernote(tiff: &[u8], sub_off: usize, endian: Endian) -> Option<ColorProfileInfo> {
    let entries = read_ifd(tiff, sub_off, endian);
    // Sony MakerNote PictureProfile tags:
    // - 0x2010 / 0xB02B / 0x2026: ASCII `"PP7"`, `"PP8"`, `"PP9"`, `"PP10"` or integer code 1..=11
    for tag in [0x2026u16, 0x2010, 0xB02B] {
        if let Some(e) = entries.iter().find(|e| e.tag == tag) {
            if e.typ == 2
                && let Some(s) = entry_as_str(e)
                && let Some(info) = map_sony_picture_profile(&s, "Sony MakerNote")
            {
                return Some(info);
            }
            if let Some(n) = entry_as_u32(e, endian)
                && (1..=11).contains(&n)
                && let Some(info) = map_sony_picture_profile(&format!("PP{n}"), "Sony MakerNote")
            {
                return Some(info);
            }
        }
    }
    None
}

fn parse_panasonic_makernote(
    tiff: &[u8],
    sub_off: usize,
    endian: Endian,
) -> Option<ColorProfileInfo> {
    let entries = read_ifd(tiff, sub_off, endian);
    let mut photo_style: Option<String> = None;
    let mut lut1_name: Option<String> = None;
    let mut lut1_opacity: Option<u8> = None;

    for e in &entries {
        match e.tag {
            // Panasonic PhotoStyle (0x0089)
            0x0089 => {
                if e.typ == 2 {
                    photo_style = entry_as_str(e);
                } else if let Some(code) = entry_as_u32(e, endian) {
                    photo_style = map_panasonic_photo_style_code(code).map(str::to_owned);
                }
            }
            // Panasonic LUT1Name (0x00FB / 0x00E4)
            0x00FB | 0x00E4 => {
                lut1_name = entry_as_str(e)
                    .filter(|s| !s.eq_ignore_ascii_case("none") && s != "-" && s != "Off");
            }
            // Panasonic LUT1Opacity (0x00FC / 0x00E5)
            0x00FC | 0x00E5 => {
                if let Some(v) = entry_as_u32(e, endian) {
                    lut1_opacity = Some(u8::try_from(v.min(100)).unwrap_or(100));
                }
            }
            _ => {}
        }
    }

    build_panasonic_profile(
        None,
        photo_style.as_deref(),
        lut1_name.as_deref(),
        lut1_opacity,
        "Panasonic MakerNote",
    )
}

fn map_panasonic_photo_style_code(code: u32) -> Option<&'static str> {
    match code {
        0 => Some("Auto"),
        1 => Some("Standard"),
        2 => Some("Vivid"),
        3 => Some("Natural"),
        4 => Some("Monochrome"),
        5 => Some("Scenery"),
        6 => Some("Portrait"),
        8 => Some("Custom"),
        9 => Some("Cinelike D"),
        10 => Some("Cinelike V"),
        11 => Some("L.Monochrome"),
        12 => Some("Like709"),
        15 => Some("L.Monochrome D"),
        16 => Some("V-Log"),
        17 => Some("Cinelike D2"),
        18 => Some("Cinelike V2"),
        19 => Some("Flat"),
        22 => Some("Real Time LUT"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sony_zv1_xml_and_picture_profile_defaults_parse() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <NonRealTimeMeta xmlns="urn:schemas-professionalDisc:nonRealTimeMeta:ver.2.00">
          <AcquisitionRecord>
            <Group name="CameraUnitMetadataSet">
              <Item name="CaptureGammaEquation" value="s-log3-cine"/>
              <Item name="CaptureColorPrimaries" value="s-gamut3-cine"/>
            </Group>
          </AcquisitionRecord>
        </NonRealTimeMeta>"#;
        let info = parse_xml_color_profile(xml, "Sony XML").unwrap();
        assert_eq!(info.profile, "s-log3");
        assert_eq!(info.primaries.as_deref(), Some("S-Gamut3.Cine"));
        assert!(info.is_log);
        assert!(!info.baked_lut);

        assert_eq!(
            map_sony_picture_profile("PP7", "MakerNote")
                .unwrap()
                .profile,
            "s-log2"
        );
        assert_eq!(
            map_sony_picture_profile("PP8", "MakerNote")
                .unwrap()
                .profile,
            "s-log3"
        );
        assert_eq!(
            map_sony_picture_profile("PP9", "MakerNote")
                .unwrap()
                .profile,
            "s-log3"
        );
        assert_eq!(
            map_sony_picture_profile("PP10", "MakerNote")
                .unwrap()
                .profile,
            "hlg2"
        );
    }

    #[test]
    fn lumix_s9_distinguishes_ungraded_vlog_from_baked_real_time_lut() {
        let ungraded_xml = r"<PanasonicSemiProMetadataXml>
            <ClipMain>
                <CaptureGamma>V-Log</CaptureGamma>
                <PhotoStyle>V-Log</PhotoStyle>
            </ClipMain>
        </PanasonicSemiProMetadataXml>";
        let ungraded = parse_xml_color_profile(ungraded_xml, "MP4").unwrap();
        assert_eq!(ungraded.profile, "v-log");
        assert!(ungraded.is_log);
        assert!(!ungraded.baked_lut);

        let rtl_xml = r"<PanasonicSemiProMetadataXml>
            <ClipMain>
                <CaptureGamma>V-Log</CaptureGamma>
                <PhotoStyle>Real Time LUT</PhotoStyle>
                <LUT1Name>CineTeal.cube</LUT1Name>
                <LUT1Opacity>80</LUT1Opacity>
            </ClipMain>
        </PanasonicSemiProMetadataXml>";
        let rtl = parse_xml_color_profile(rtl_xml, "MP4").unwrap();
        assert_eq!(rtl.profile, "v-log-rtl");
        assert!(!rtl.is_log);
        assert!(rtl.baked_lut);
        assert_eq!(rtl.baked_lut_name.as_deref(), Some("CineTeal.cube"));
        assert_eq!(rtl.baked_lut_opacity, Some(80));
    }

    #[test]
    fn dji_osmo_nano_colormode_19_identifies_dlog_m_and_ignores_bare_bt709() {
        let dji_blob = b"djmd\x00\x00ColorMode=19\x00other=bt709";
        let info = parse_embedded_blob(dji_blob, "DJI udta").unwrap();
        assert_eq!(info.profile, "d-log-m");
        assert_eq!(info.label, "D-Log M");
        assert_eq!(info.primaries.as_deref(), Some("D-Gamut"));
        assert!(info.is_log);

        // BT.709 alone must NOT be misclassified as D-Log M.
        let bare_709 = b"colr\x00nclx\x00\x01\x00\x01\x00\x01bt709";
        assert!(parse_embedded_blob(bare_709, "MP4").is_none());
    }

    #[allow(clippy::cast_possible_truncation)]
    fn build_test_tiff_with_makernote(
        make: &str,
        mn_header: &[u8],
        mn_tags: &[(u16, u16, &[u8])],
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"II*\0");
        buf.extend_from_slice(&8u32.to_le_bytes()); // IFD0 at 8
        // IFD0: 2 entries (Make 0x010F, ExifIFD 0x8769) -> 2 + 24 + 4 = 30 bytes -> ends at 38
        let make_off = 38u32;
        let make_bytes = format!("{make}\0");
        let exif_off = make_off + make_bytes.len() as u32;
        // ExifIFD: 1 entry (MakerNote 0x927C) -> 2 + 12 + 4 = 18 bytes
        let mn_off = exif_off + 18;
        let mn_ifd_off = mn_off + mn_header.len() as u32;
        let mn_data_off = mn_ifd_off + 2 + (mn_tags.len() as u32) * 12 + 4;

        // Write IFD0
        buf.extend_from_slice(&2u16.to_le_bytes());
        // Make
        buf.extend_from_slice(&0x010Fu16.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&(make_bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(&make_off.to_le_bytes());
        // ExifIFD
        buf.extend_from_slice(&0x8769u16.to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&exif_off.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // next IFD

        // Make string
        buf.extend_from_slice(make_bytes.as_bytes());
        assert_eq!(buf.len(), exif_off as usize);

        // Compute total MakerNote length
        let mut extra_data = Vec::new();
        let mut entry_vals = Vec::new();
        for &(tag, typ, val) in mn_tags {
            if val.len() <= 4 {
                let mut raw = [0u8; 4];
                raw[..val.len()].copy_from_slice(val);
                entry_vals.push((tag, typ, val.len() as u32, raw));
            } else {
                let off = mn_data_off + extra_data.len() as u32;
                extra_data.extend_from_slice(val);
                entry_vals.push((tag, typ, val.len() as u32, off.to_le_bytes()));
            }
        }
        let mn_total = (mn_data_off - mn_off) + extra_data.len() as u32;

        // Write ExifIFD
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&0x927Cu16.to_le_bytes());
        buf.extend_from_slice(&7u16.to_le_bytes());
        buf.extend_from_slice(&mn_total.to_le_bytes());
        buf.extend_from_slice(&mn_off.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(buf.len(), mn_off as usize);

        // Write MakerNote header + IFD + extra data
        buf.extend_from_slice(mn_header);
        assert_eq!(buf.len(), mn_ifd_off as usize);
        buf.extend_from_slice(&(entry_vals.len() as u16).to_le_bytes());
        for (tag, typ, count, raw) in entry_vals {
            let cnt = if typ == 3 { count / 2 } else { count };
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&typ.to_le_bytes());
            buf.extend_from_slice(&cnt.to_le_bytes());
            buf.extend_from_slice(&raw);
        }
        buf.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(buf.len(), mn_data_off as usize);
        buf.extend_from_slice(&extra_data);
        buf
    }

    #[test]
    fn sony_and_panasonic_photo_makernotes_parse() {
        let sony_tiff =
            build_test_tiff_with_makernote("SONY", b"SONY DSC \0\0\0", &[(0x2010, 2, b"PP8\0")]);
        let sony = extract_from_tiff(&sony_tiff).unwrap();
        assert_eq!(sony.profile, "s-log3");
        assert!(sony.is_log);

        let lumix_ungraded = build_test_tiff_with_makernote(
            "Panasonic",
            b"Panasonic\0\0\0",
            &[(0x0089, 3, &16u16.to_le_bytes())],
        );
        let lu = extract_from_tiff(&lumix_ungraded).unwrap();
        assert_eq!(lu.profile, "v-log");
        assert!(lu.is_log);
        assert!(!lu.baked_lut);

        let lumix_rtl = build_test_tiff_with_makernote(
            "Panasonic",
            b"Panasonic\0\0\0",
            &[
                (0x0089, 3, &16u16.to_le_bytes()),
                (0x00FB, 2, b"FujiWarm.cube\0"),
                (0x00FC, 3, &75u16.to_le_bytes()),
            ],
        );
        let lr = extract_from_tiff(&lumix_rtl).unwrap();
        assert_eq!(lr.profile, "v-log-rtl");
        assert!(!lr.is_log);
        assert!(lr.baked_lut);
        assert_eq!(lr.baked_lut_name.as_deref(), Some("FujiWarm.cube"));
        assert_eq!(lr.baked_lut_opacity, Some(75));
    }
}
