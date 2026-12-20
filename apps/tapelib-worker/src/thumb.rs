//! Photo thumbnails (PLAN 2D): JPEG, PNG, TIFF, WebP, GIF and BMP are decoded directly; camera
//! RAW files (CR2, NEF, ARW, DNG, …) by their largest embedded JPEG preview, which every
//! common RAW format carries. The EXIF orientation is applied, so the thumbnail stands upright.
//! Formats neither path reads (HEIC) fail, and the worker quarantines them for this version.

use std::io::Cursor;
use std::path::Path;

use image::{DynamicImage, ImageDecoder, ImageReader, metadata::Orientation};
use serde::{Deserialize, Serialize};

/// Bumped when a thumbnail's output changes.
pub const VERSION: u32 = 1;
pub const RECIPE: &str = "thumb-512";
const MAX: u32 = 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thumb {
    pub version: u32,
    pub width: u32,
    pub height: u32,
    /// `image` (decoded) or `embedded-preview` (a RAW file's own JPEG).
    pub from: String,
}

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn decode(bytes: &[u8]) -> Res<(DynamicImage, Orientation)> {
    let mut d = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()?
        .into_decoder()?;
    let o = d.orientation().unwrap_or(Orientation::NoTransforms);
    Ok((DynamicImage::from_decoder(d)?, o))
}

/// The thumbnail of the photo `src`, written to `out` as JPEG (long side at most 512 px).
pub fn make(src: &Path, out: &Path) -> Res<Thumb> {
    let bytes = std::fs::read(src)?;
    let (mut img, from) = match decode(&bytes) {
        Ok((img, o)) => (oriented(img, o), "image"),
        Err(direct) => {
            let jpeg = largest_jpeg(&bytes).ok_or_else(|| {
                format!("not a readable picture ({direct}) and no embedded preview")
            })?;
            let (img, o) = decode(jpeg)?;
            // A RAW's preview rarely carries the orientation; the RAW's own EXIF does.
            let o = if o == Orientation::NoTransforms {
                raw_orientation(src)
            } else {
                o
            };
            (oriented(img, o), "embedded-preview")
        }
    };
    if img.width() > MAX || img.height() > MAX {
        img = img.thumbnail(MAX, MAX);
    }
    let rgb = img.to_rgb8();
    let mut f = std::io::BufWriter::new(std::fs::File::create(out)?);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut f, 85).encode_image(&rgb)?;
    std::io::Write::flush(&mut f)?;
    f.get_ref().sync_all()?;
    Ok(Thumb {
        version: VERSION,
        width: rgb.width(),
        height: rgb.height(),
        from: from.into(),
    })
}

fn oriented(mut img: DynamicImage, o: Orientation) -> DynamicImage {
    img.apply_orientation(o);
    img
}

fn raw_orientation(src: &Path) -> Orientation {
    let p = tapelib_media::probe(src);
    match p.num("rotation_cw").map(f64::round) {
        Some(90.0) => Orientation::Rotate90,
        Some(180.0) => Orientation::Rotate180,
        Some(270.0) => Orientation::Rotate270,
        _ => Orientation::NoTransforms,
    }
}

/// The largest well-formed JPEG stream inside `b` (SOI … EOI, markers walked by their lengths,
/// entropy-coded data scanned to the next marker).
#[must_use]
pub fn largest_jpeg(b: &[u8]) -> Option<&[u8]> {
    let mut best: Option<&[u8]> = None;
    let mut i = 0;
    while let Some(off) = find(&b[i..], &[0xFF, 0xD8, 0xFF]) {
        let start = i + off;
        if let Some(end) = jpeg_end(b, start)
            && best.is_none_or(|x| end - start > x.len())
        {
            best = Some(&b[start..end]);
        }
        i = start + 2;
    }
    best
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// End (exclusive) of the JPEG starting at `s`, if it is well formed.
#[allow(clippy::many_single_char_names)] // a byte walker
fn jpeg_end(b: &[u8], s: usize) -> Option<usize> {
    let mut p = s + 2;
    let mut frame = false;
    loop {
        // Fill bytes before a marker are allowed.
        while *b.get(p)? == 0xFF && *b.get(p + 1)? == 0xFF {
            p += 1;
        }
        if *b.get(p)? != 0xFF {
            return None;
        }
        let m = *b.get(p + 1)?;
        p += 2;
        match m {
            0xD9 => return frame.then_some(p),
            0x01 | 0xD0..=0xD7 => {}
            _ => {
                let len = usize::from(u16::from_be_bytes([*b.get(p)?, *b.get(p + 1)?]));
                if len < 2 {
                    return None;
                }
                frame |= matches!(m, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF);
                p += len;
                if m == 0xDA {
                    // Entropy-coded data: up to a marker that is not a stuffed 0x00 or a restart.
                    loop {
                        let q = p + b.get(p..)?.iter().position(|&x| x == 0xFF)?;
                        let n = *b.get(q + 1)?;
                        if n == 0x00 || (0xD0..=0xD7).contains(&n) || n == 0xFF {
                            p = q + 1;
                        } else {
                            p = q;
                            break;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([x.to_le_bytes()[0], y.to_le_bytes()[0], 128])
        });
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80)
            .encode_image(&img)
            .unwrap();
        out
    }

    #[test]
    fn the_largest_embedded_jpeg_is_found() {
        // A RAW-like container: header bytes, a small thumbnail, sensor bytes, the big preview.
        let (small, big) = (jpeg(160, 120), jpeg(1200, 800));
        let mut raw = b"II*\0fake raw header".to_vec();
        raw.extend(&small);
        raw.extend([0xFF, 0xD8, 0x12, 0x34]); // a stray SOI-like pair
        raw.extend(vec![0x5Au8; 4096]);
        raw.extend(&big);
        raw.extend(b"trailer");
        assert_eq!(largest_jpeg(&raw), Some(&big[..]));
        assert_eq!(largest_jpeg(b"no jpeg here"), None);
    }

    #[test]
    fn photos_and_raw_previews_become_upright_thumbnails() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("p.jpg");
        std::fs::write(&src, jpeg(2000, 1000)).unwrap();
        let out = t.path().join("t.jpg");
        let th = make(&src, &out).unwrap();
        assert_eq!((th.width, th.height, th.from.as_str()), (512, 256, "image"));
        let back = image::open(&out).unwrap();
        assert_eq!((back.width(), back.height()), (512, 256));

        let raw = t.path().join("p.nef");
        let mut b = b"MM\0*raw".to_vec();
        b.extend(jpeg(900, 600));
        std::fs::write(&raw, b).unwrap();
        let th = make(&raw, &out).unwrap();
        assert_eq!(
            (th.width, th.height, th.from.as_str()),
            (512, 341, "embedded-preview")
        );

        std::fs::write(&raw, b"not a picture at all").unwrap();
        assert!(make(&raw, &out).is_err());
    }
}
