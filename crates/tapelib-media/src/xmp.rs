//! Own XMP reader (no dependencies), replacing what `rexiv2`/Exiv2 (GPL) would add: XMP packets
//! in JPEG `APP1`, in `.xmp` sidecars and (via `mp4`) in video files. Not an XML parser: it
//! reads the handful of properties tapelib needs, as attribute or element, by their customary
//! prefixes (`exif:`, `tiff:`, `xmp:`, `photoshop:`). A packet that binds these namespaces to
//! other prefixes reads as empty — the matrix shows that as a gap, and the external `exiv2`
//! fallback covers it.

use std::io::Read;
use std::path::Path;

use anyhow::Result;

use crate::field::{Fields, Val, exif_orientation, parse_time, text};

const JPEG_XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
/// Larger packets are not metadata a camera writes.
const MAX_PACKET: u64 = 16 << 20;

/// XMP of a JPEG or a `.xmp` sidecar; `None` for other files or a JPEG without XMP.
pub fn read(path: &Path) -> Result<Option<Fields>> {
    let sidecar = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("xmp"));
    let mut f = std::fs::File::open(path)?;
    if sidecar {
        let mut s = String::new();
        f.take(MAX_PACKET).read_to_string(&mut s)?;
        return Ok(Some(fields(&s)));
    }
    let mut head = [0u8; 2];
    if f.read_exact(&mut head).is_err() || head != [0xFF, 0xD8] {
        return Ok(None);
    }
    Ok(jpeg_packet(&mut f)?.map(|x| fields(&x)))
}

/// The first standard XMP packet in the JPEG marker segments before the image data.
fn jpeg_packet(f: &mut impl Read) -> Result<Option<String>> {
    loop {
        let mut m = [0u8; 4];
        if f.read_exact(&mut m).is_err() || m[0] != 0xFF {
            return Ok(None);
        }
        // Start of scan or end of image: no more metadata segments.
        if m[1] == 0xDA || m[1] == 0xD9 {
            return Ok(None);
        }
        let len = u64::from(u16::from_be_bytes([m[2], m[3]])).saturating_sub(2);
        let mut seg = Vec::new();
        f.by_ref().take(len).read_to_end(&mut seg)?;
        if m[1] == 0xE1 && seg.starts_with(JPEG_XMP) {
            return Ok(Some(
                String::from_utf8_lossy(&seg[JPEG_XMP.len()..]).into_owned(),
            ));
        }
    }
}

/// The fields tapelib reads from an XMP packet.
#[must_use]
pub fn fields(xml: &str) -> Fields {
    let mut out = Fields::new();
    if let Some(t) = [
        "exif:DateTimeOriginal",
        "photoshop:DateCreated",
        "xmp:CreateDate",
    ]
    .iter()
    .find_map(|p| parse_time(&prop(xml, p)?, false))
    {
        out.insert("create_time".into(), Val::Time(t));
    }
    for (p, field) in [("tiff:Make", "make"), ("tiff:Model", "model")] {
        if let Some(v) = prop(xml, p).as_deref().and_then(text) {
            out.insert(field.into(), v);
        }
    }
    if let Some(v) = prop(xml, "tiff:Orientation")
        .and_then(|o| o.parse().ok())
        .and_then(exif_orientation)
    {
        out.insert("rotation_cw".into(), v);
    }
    if let (Some(lat), Some(lon)) = (
        prop(xml, "exif:GPSLatitude").and_then(|s| coord(&s)),
        prop(xml, "exif:GPSLongitude").and_then(|s| coord(&s)),
    ) {
        out.insert("gps_lat".into(), Val::Num(lat));
        out.insert("gps_lon".into(), Val::Num(lon));
    }
    out
}

/// A simple property's value, written as attribute (`p="v"`) or element (`<p>v</p>`, or the
/// first `rdf:li` of an `rdf:Seq`/`rdf:Alt` inside it).
#[must_use]
pub fn prop(xml: &str, p: &str) -> Option<String> {
    for q in ['"', '\''] {
        let pat = format!("{p}={q}");
        let mut from = 0;
        while let Some(i) = xml[from..].find(&pat).map(|i| i + from) {
            from = i + pat.len();
            // Whole name only (not `exif:DateTimeOriginalX` or `xyexif:…`).
            if xml[..i].ends_with(|c: char| c.is_whitespace()) {
                let end = xml[from..].find(q)? + from;
                return Some(unescape(&xml[from..end]));
            }
        }
    }
    let open = format!("<{p}");
    let mut from = 0;
    while let Some(i) = xml[from..].find(&open).map(|i| i + from) {
        from = i + open.len();
        let next = xml[from..].chars().next()?;
        if next != '>' && !next.is_whitespace() {
            continue;
        }
        let body_start = xml[from..].find('>')? + from + 1;
        let body_end = xml[body_start..].find(&format!("</{p}>"))? + body_start;
        let body = &xml[body_start..body_end];
        let v = match body.find("<rdf:li") {
            Some(li) => {
                let s = body[li..].find('>')? + li + 1;
                &body[s..s + body[s..].find("</rdf:li>")?]
            }
            None => body,
        };
        return Some(unescape(v.trim()));
    }
    None
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// XMP GPS coordinate: `DDD,MM.mmk` or `DDD,MM,SSk` (k = N/S/E/W), or a plain signed decimal.
#[must_use]
pub fn coord(s: &str) -> Option<f64> {
    let s = s.trim();
    let sign = match s.chars().last()? {
        'N' | 'E' | 'n' | 'e' => 1.0,
        'S' | 'W' | 's' | 'w' => -1.0,
        _ => return s.parse().ok(),
    };
    let parts: Vec<f64> = s[..s.len() - 1]
        .split(',')
        .map(|p| p.trim().parse().ok())
        .collect::<Option<_>>()?;
    let v = match parts.as_slice() {
        [d] => *d,
        [d, m] => d + m / 60.0,
        [d, m, sec] => d + m / 60.0 + sec / 3600.0,
        _ => return None,
    };
    Some(sign * v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
 <rdf:Description rdf:about="" xmlns:tiff="http://ns.adobe.com/tiff/1.0/" xmlns:exif="http://ns.adobe.com/exif/1.0/"
   tiff:Make="Test &amp; Cam" tiff:Orientation="6" exif:GPSLatitude="48,6.0N" exif:GPSLongitude="11,30,0W">
  <exif:DateTimeOriginal>2024-05-01T12:00:00+02:00</exif:DateTimeOriginal>
  <tiff:Model><rdf:Alt><rdf:li xml:lang="x-default">X1</rdf:li></rdf:Alt></tiff:Model>
 </rdf:Description></rdf:RDF></x:xmpmeta>"#;

    #[test]
    fn reads_attributes_elements_and_lists() {
        let f = fields(PACKET);
        assert_eq!(f["make"], Val::Text("Test & Cam".into()));
        assert_eq!(f["model"], Val::Text("X1".into()));
        assert_eq!(f["rotation_cw"], Val::Num(90.0));
        let Val::Time(t) = &f["create_time"] else {
            panic!()
        };
        assert_eq!(
            (t.digits.as_str(), t.offset_min),
            ("2024-05-01T12:00:00", Some(120))
        );
        assert_eq!(f["gps_lat"], Val::Num(48.1));
        assert_eq!(f["gps_lon"], Val::Num(-11.5));
    }

    #[test]
    fn whole_property_names_only() {
        assert_eq!(
            prop(r#"<a xexif:Foo="1" exif:Foo="2"/>"#, "exif:Foo"),
            Some("2".into())
        );
        assert_eq!(prop("<exif:FooBar>1</exif:FooBar>", "exif:Foo"), None);
    }

    #[test]
    fn jpeg_segments() {
        let mut j = vec![0xFF, 0xE0, 0, 4, 0, 0];
        let payload = [JPEG_XMP, b"<x tiff:Make=\"A\"/>"].concat();
        j.extend([0xFF, 0xE1]);
        j.extend(u16::try_from(payload.len() + 2).unwrap().to_be_bytes());
        j.extend(&payload);
        j.extend([0xFF, 0xDA]);
        let x = jpeg_packet(&mut j.as_slice()).unwrap().unwrap();
        assert_eq!(fields(&x)["make"], Val::Text("A".into()));
    }
}
