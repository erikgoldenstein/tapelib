//! Own ISO BMFF / `QuickTime` reader (no dependencies) for what `GStreamer` and nom-exif miss:
//! start timecode (`tmcd` track), location (`©xyz`, 3GPP `loci`, Apple `mdta` keys), make/model, the `mvhd`
//! date (a zero date is absent, not 1904) and embedded XMP (`udta/XMP_`, XMP `uuid` box).
//! Reads box headers, `moov` and one 4-byte timecode sample; never the media data.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Result, bail};

use crate::field::{Fields, Val, iso6709, parse_time, text, unix_time};
use crate::xmp;

/// A `moov` larger than this is not a camera file's index.
const MAX_MOOV: u64 = 64 << 20;
const XMP_UUID: [u8; 16] = [
    0xBE, 0x7A, 0xCF, 0xCB, 0x97, 0xA9, 0x42, 0xE8, 0x9C, 0x71, 0x99, 0x94, 0x91, 0xE3, 0xAF, 0xAC,
];
/// Seconds from 1904-01-01 (`QuickTime` epoch) to 1970-01-01.
const QT_EPOCH: i64 = 2_082_844_800;
const TOP_LEVEL: &[&[u8; 4]] = &[
    b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"pnot", b"uuid",
];

/// `None` if the file is not ISO BMFF / `QuickTime`.
pub fn read(path: &Path) -> Result<Option<Fields>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let (mut pos, mut moov, mut xmp_packet) = (0u64, None, None);
    while pos + 8 <= len {
        f.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 16];
        let n = f.read(&mut h)?;
        let kind: [u8; 4] = h[4..8].try_into()?;
        if pos == 0 && !TOP_LEVEL.contains(&&kind) {
            return Ok(None);
        }
        let (size, hdr) = match u32::from_be_bytes(h[..4].try_into()?) {
            0 => (len - pos, 8),
            1 if n >= 16 => (u64::from_be_bytes(h[8..16].try_into()?), 16),
            s => (u64::from(s), 8),
        };
        if size < hdr || pos.checked_add(size).is_none_or(|end| end > len) {
            break; // truncated file: use what was read
        }
        let body = size - hdr;
        if &kind == b"moov" && body <= MAX_MOOV {
            moov = Some(read_at(&mut f, pos + hdr, body)?);
        } else if &kind == b"uuid" && body > 16 && body <= MAX_MOOV {
            let b = read_at(&mut f, pos + hdr, body)?;
            if b[..16] == XMP_UUID {
                xmp_packet = Some(String::from_utf8_lossy(&b[16..]).into_owned());
            }
        }
        pos += size;
    }
    let Some(moov) = moov else {
        bail!("no moov box");
    };
    let mut out = Fields::new();
    // XMP first: the container's own boxes override it.
    if let Some(x) = xmp_packet.or_else(|| {
        find(&moov, &[b"udta", b"XMP_"]).map(|b| String::from_utf8_lossy(b).into_owned())
    }) {
        out.extend(xmp::fields(&x));
    }
    mvhd(&moov, &mut out);
    video_size(&moov, &mut out);
    udta(&moov, &mut out);
    mdta(&moov, &mut out);
    if let Some(cp) = crate::color_profile::extract_from_moov_bytes(&moov) {
        crate::color_profile::write_to_fields(&cp, &mut out);
    }
    if let Some(tc) = timecode(&moov, &mut f)? {
        out.insert("timecode".into(), Val::Text(tc));
    }
    Ok(Some(out))
}

fn read_at(f: &mut File, at: u64, n: u64) -> Result<Vec<u8>> {
    f.seek(SeekFrom::Start(at))?;
    let mut b = Vec::new();
    f.take(n).read_to_end(&mut b)?;
    Ok(b)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Child boxes of a box body: (type, body).
fn children(mut b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut v = Vec::new();
    while b.len() >= 8 {
        let kind: [u8; 4] = b[4..8].try_into().expect("4 bytes");
        let (size, hdr) = match be32(b, 0).unwrap_or(0) {
            0 => (b.len(), 8),
            1 => match be64(b, 8).and_then(|s| usize::try_from(s).ok()) {
                Some(s) => (s, 16),
                None => break,
            },
            s => (s as usize, 8),
        };
        if size < hdr || size > b.len() {
            break;
        }
        v.push((kind, &b[hdr..size]));
        b = &b[size..];
    }
    v
}

/// The first box along a path of types.
fn find<'a>(b: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    let (first, rest) = path.split_first()?;
    let (_, body) = children(b).into_iter().find(|(k, _)| k == *first)?;
    if rest.is_empty() {
        Some(body)
    } else {
        find(body, rest)
    }
}

fn mvhd(moov: &[u8], out: &mut Fields) {
    let Some(b) = find(moov, &[b"mvhd"]) else {
        return;
    };
    let (created, scale, dur) = if b.first() == Some(&1) {
        (be64(b, 4), be32(b, 20), be64(b, 24))
    } else {
        (
            be32(b, 4).map(u64::from),
            be32(b, 12),
            be32(b, 16).map(u64::from),
        )
    };
    // Zero means "not set", not 1904-01-01.
    if let Some(c) = created
        .filter(|c| *c != 0)
        .and_then(|c| i64::try_from(c).ok())
    {
        out.insert("create_time".into(), Val::Time(unix_time(c - QT_EPOCH)));
    }
    if let (Some(s), Some(d)) = (scale.filter(|s| *s > 0), dur) {
        #[allow(clippy::cast_precision_loss)]
        out.insert("duration_s".into(), Val::Num(d as f64 / f64::from(s)));
    }
}

/// Classic `QuickTime` user data strings (`©xyz`, `©mak`, `©mod`): u16 length, u16 language.
fn udta(moov: &[u8], out: &mut Fields) {
    let Some(u) = find(moov, &[b"udta"]) else {
        return;
    };
    for (kind, b) in children(u) {
        let s = || {
            let n = usize::from(u16::from_be_bytes(b.get(..2)?.try_into().ok()?));
            Some(String::from_utf8_lossy(b.get(4..4 + n)?).into_owned())
        };
        match &kind {
            b"\xA9xyz" => location(s().as_deref(), out),
            b"\xA9mak" => put_text(out, "make", s().as_deref()),
            b"\xA9mod" => put_text(out, "model", s().as_deref()),
            b"loci" => loci(b, out),
            _ => {}
        }
    }
}

/// Apple `mdta` metadata: `meta` with `keys` (names) and `ilst` (1-based index → `data`).
fn mdta(moov: &[u8], out: &mut Fields) {
    let Some(meta) = find(moov, &[b"meta"]) else {
        return;
    };
    // ISO `meta` is a full box (4 bytes version/flags); `QuickTime`'s is not.
    let meta = if meta.get(4..8) == Some(b"hdlr") {
        meta
    } else {
        &meta[4.min(meta.len())..]
    };
    let (Some(keys), Some(ilst)) = (find(meta, &[b"keys"]), find(meta, &[b"ilst"])) else {
        return;
    };
    let mut names = Vec::new();
    let mut k = keys.get(8..).unwrap_or_default();
    while let Some(size) = be32(k, 0).map(|s| s as usize) {
        if size < 8 || size > k.len() {
            break;
        }
        names.push(String::from_utf8_lossy(&k[8..size]).into_owned());
        k = &k[size..];
    }
    for (idx, item) in children(ilst) {
        let i = u32::from_be_bytes(idx) as usize;
        let Some(name) = i.checked_sub(1).and_then(|i| names.get(i)) else {
            continue;
        };
        // `data`: u32 type (1 = UTF-8), u32 locale, value.
        let Some(v) = find(item, &[b"data"])
            .filter(|d| be32(d, 0) == Some(1))
            .and_then(|d| d.get(8..))
            .map(String::from_utf8_lossy)
        else {
            continue;
        };
        match name.as_str() {
            "com.apple.quicktime.location.ISO6709" => location(Some(&v), out),
            "com.apple.quicktime.make" => put_text(out, "make", Some(&v)),
            "com.apple.quicktime.model" => put_text(out, "model", Some(&v)),
            // Local time with offset: more than the UTC `mvhd` date says.
            "com.apple.quicktime.creationdate" => {
                if let Some(t) = parse_time(&v, false) {
                    out.insert("create_time".into(), Val::Time(t));
                }
            }
            _ => {}
        }
    }
}

/// 3GPP `loci`: version/flags, language, NUL-terminated name, role, then longitude, latitude
/// and altitude as signed 16.16 fixed point.
fn loci(b: &[u8], out: &mut Fields) {
    let Some(name_len) = b.get(6..).and_then(|n| n.iter().position(|c| *c == 0)) else {
        return;
    };
    let at = 6 + name_len + 2;
    let fixed = |i: usize| be32(b, i).map(|v| f64::from(v.cast_signed()) / 65_536.0);
    if let (Some(lon), Some(lat)) = (fixed(at), fixed(at + 4)) {
        out.insert("gps_lat".into(), Val::Num(lat));
        out.insert("gps_lon".into(), Val::Num(lon));
    }
}

fn location(s: Option<&str>, out: &mut Fields) {
    if let Some((lat, lon)) = s.and_then(iso6709) {
        out.insert("gps_lat".into(), Val::Num(lat));
        out.insert("gps_lon".into(), Val::Num(lon));
    }
}

fn put_text(out: &mut Fields, field: &str, s: Option<&str>) {
    if let Some(v) = s.and_then(text) {
        out.insert(field.into(), v);
    }
}

/// Width and height (pixels, before rotation) from the first video track's `tkhd`.
fn video_size(moov: &[u8], out: &mut Fields) {
    for (kind, trak) in children(moov) {
        if &kind != b"trak"
            || find(trak, &[b"mdia", b"hdlr"]).and_then(|h| h.get(8..12)) != Some(b"vide")
        {
            continue;
        }
        let Some(t) = find(trak, &[b"tkhd"]) else {
            continue;
        };
        let at = if t.first() == Some(&1) { 88 } else { 76 };
        if let (Some(w), Some(h)) = (be32(t, at), be32(t, at + 4))
            && w >> 16 > 0
            && h >> 16 > 0
        {
            out.insert("width".into(), Val::Num(f64::from(w >> 16)));
            out.insert("height".into(), Val::Num(f64::from(h >> 16)));
            return;
        }
    }
}

/// Start timecode: the first sample of the first `tmcd` track, a frame count, formatted with
/// the track's frame rate and drop-frame flag.
fn timecode(moov: &[u8], f: &mut File) -> Result<Option<String>> {
    for (kind, trak) in children(moov) {
        if &kind != b"trak"
            || find(trak, &[b"mdia", b"hdlr"]).and_then(|h| h.get(8..12)) != Some(b"tmcd")
        {
            continue;
        }
        let Some(stbl) = find(trak, &[b"mdia", b"minf", b"stbl"]) else {
            continue;
        };
        // stsd: version/flags, count, then the entry: size 0, 'tmcd' 4, reserved 8, data ref
        // 14, reserved 16, flags 20, timescale 24, frame duration 28, frames per second 32.
        let Some(e) = find(stbl, &[b"stsd"]).and_then(|s| s.get(8..)) else {
            continue;
        };
        let (Some(flags), Some(fps)) = (be32(e, 20), e.get(32).copied()) else {
            continue;
        };
        let offset = match (find(stbl, &[b"stco"]), find(stbl, &[b"co64"])) {
            (Some(s), _) => be32(s, 8).map(u64::from),
            (None, Some(c)) => be64(c, 8),
            _ => None,
        };
        let Some(offset) = offset else { continue };
        let b = read_at(f, offset, 4)?;
        let Some(frame) = be32(&b, 0) else { continue };
        if fps == 0 {
            continue;
        }
        return Ok(Some(format_tc(frame, u32::from(fps), flags & 1 == 1)));
    }
    Ok(None)
}

/// SMPTE timecode of a frame count; drop-frame (29.97/59.94) skips frame numbers 0 and 1
/// (0–3 at 60) every minute except every tenth.
#[must_use]
pub fn format_tc(mut n: u32, fps: u32, drop: bool) -> String {
    let drop = drop && fps.is_multiple_of(30);
    if drop {
        let d = fps / 15;
        let per_min = fps * 60 - d;
        let per_10 = per_min * 10 + d;
        let (tens, rem) = (n / per_10, n % per_10);
        n += 9 * d * tens
            + if rem > d {
                d * ((rem - d) / per_min)
            } else {
                0
            };
    }
    let (ff, s) = (n % fps, n / fps);
    let sep = if drop { ';' } else { ':' };
    format!(
        "{:02}:{:02}:{:02}{sep}{ff:02}",
        s / 3600 % 24,
        s / 60 % 60,
        s % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timecodes() {
        assert_eq!(format_tc(93_079, 25, false), "01:02:03:04");
        // 29.97 DF: 00:01:00;02 is frame 1800; 00:10:00;00 is frame 17982.
        assert_eq!(format_tc(1800, 30, true), "00:01:00;02");
        assert_eq!(format_tc(17_982, 30, true), "00:10:00;00");
        assert_eq!(format_tc(1799, 30, true), "00:00:59;29");
    }

    #[test]
    fn boxes() {
        let mut b = Vec::new();
        for (k, body) in [(b"free", &b"x"[..]), (b"udta", &b"\0\0\0\x0cXMP_abcd"[..])] {
            b.extend(u32::try_from(8 + body.len()).unwrap().to_be_bytes());
            b.extend(k);
            b.extend(body);
        }
        assert_eq!(find(&b, &[b"udta", b"XMP_"]), Some(&b"abcd"[..]));
        // A truncated child ends the list instead of reading past the body.
        assert_eq!(children(&b[..b.len() - 1]).len(), 1);
    }

    #[test]
    fn huge_box_size_is_truncation_not_overflow() {
        // Fuzz find: a 64-bit box size near u64::MAX after the first box overflowed `pos + size`.
        let mut b = b"\0\0\0\x10ftypqt  \0\0\0\0".to_vec();
        b.extend(1u32.to_be_bytes());
        b.extend(b"free");
        b.extend(u64::MAX.to_be_bytes());
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("x.mov");
        std::fs::write(&f, b).unwrap();
        assert!(read(&f).unwrap_err().to_string().contains("no moov"));
    }

    #[test]
    fn user_data_locations() {
        let mut out = Fields::new();
        let xyz = [&[0, 18, 0x15, 0xC7][..], b"+48.1000+011.5000/"].concat();
        udta(
            &[
                &[0, 0, 0, 8 + 30],
                &b"udta"[..],
                &[0, 0, 0, 30],
                b"\xA9xyz",
                &xyz,
            ]
            .concat(),
            &mut out,
        );
        assert_eq!(out["gps_lat"], Val::Num(48.1));
        let mut l = vec![0, 0, 0, 0, 0x15, 0xC7, b'x', 0, 0];
        l.extend((23 * 32_768_i32).to_be_bytes());
        l.extend((-97 * 32_768_i32).to_be_bytes());
        loci(&l, &mut out);
        assert_eq!(
            (out["gps_lat"].clone(), out["gps_lon"].clone()),
            (Val::Num(-48.5), Val::Num(11.5))
        );
    }
}
