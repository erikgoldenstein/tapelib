//! Native Broadcast Wave reader: RIFF / RF64 / BW64 chunks `fmt `, `bext`, `iXML`, `data`.
//!
//! Reads only chunk headers and the small metadata chunks; audio data is skipped with a seek.
//! Candidate for tapelib's own `MediaProbe` parser (PLAN.md: native parsers for BWF/iXML).

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::field::{Fields, Val, text};

const MAX_META_CHUNK: u64 = 4 << 20;

/// `Ok(None)` if the file is not a RIFF/RF64/BW64 WAVE file.
pub fn read(path: &Path) -> Result<Option<Fields>> {
    let mut f = BufReader::new(File::open(path)?);
    let file_len = f.get_ref().metadata()?.len();
    let mut hdr = [0u8; 12];
    if f.read_exact(&mut hdr).is_err() {
        return Ok(None);
    }
    let rf64 = match &hdr[0..4] {
        b"RIFF" => false,
        b"RF64" | b"BW64" => true,
        _ => return Ok(None),
    };
    if &hdr[8..12] != b"WAVE" {
        return Ok(None);
    }

    let mut out = Fields::new();
    let mut data_size_64: Option<u64> = None;
    let mut data_size: Option<u64> = None;
    let mut block_align = 0u64;
    let mut sample_rate = 0u64;
    let mut pos = 12u64;
    while pos + 8 <= file_len {
        f.seek(SeekFrom::Start(pos))?;
        let mut ch = [0u8; 8];
        f.read_exact(&mut ch)?;
        let id = [ch[0], ch[1], ch[2], ch[3]];
        let mut size = u64::from(u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]));
        if &id == b"data" && rf64 && size == 0xFFFF_FFFF {
            size = data_size_64.context("RF64 data chunk without ds64 size")?;
        }
        let body = pos + 8;
        match &id {
            b"ds64" | b"fmt " | b"bext" | b"iXML" => {
                if size > MAX_META_CHUNK {
                    bail!(
                        "{} chunk of {size} bytes is implausibly large",
                        String::from_utf8_lossy(&id)
                    );
                }
                let mut buf = vec![0u8; usize::try_from(size)?];
                f.read_exact(&mut buf)
                    .with_context(|| format!("truncated {} chunk", String::from_utf8_lossy(&id)))?;
                match &id {
                    b"ds64" if buf.len() >= 16 => {
                        data_size_64 = Some(u64::from_le_bytes(buf[8..16].try_into()?));
                    }
                    b"fmt " if buf.len() >= 16 => {
                        let channels = u16::from_le_bytes([buf[2], buf[3]]);
                        sample_rate = u64::from(u32::from_le_bytes(buf[4..8].try_into()?));
                        block_align = u64::from(u16::from_le_bytes([buf[12], buf[13]]));
                        out.insert("audio_channels".into(), Val::Num(f64::from(channels)));
                        #[allow(clippy::cast_precision_loss)]
                        out.insert("audio_sample_rate".into(), Val::Num(sample_rate as f64));
                    }
                    b"bext" => bext(&buf, &mut out),
                    b"iXML" => ixml(&String::from_utf8_lossy(&buf), &mut out),
                    _ => {}
                }
            }
            b"data" => data_size = Some(size),
            _ => {}
        }
        pos = body + size + (size & 1);
    }
    if let Some(ds) = data_size
        && block_align > 0
        && sample_rate > 0
    {
        #[allow(clippy::cast_precision_loss)]
        out.insert(
            "duration_s".into(),
            Val::Num((ds / block_align) as f64 / sample_rate as f64),
        );
    }
    Ok(Some(out))
}

/// EBU Tech 3285 `bext`: Description 256, Originator 32, `OriginatorReference` 32,
/// `OriginationDate` 10, `OriginationTime` 8, `TimeReference` u64 (low, high).
fn bext(b: &[u8], out: &mut Fields) {
    if b.len() < 346 {
        return;
    }
    let s = |r: std::ops::Range<usize>| String::from_utf8_lossy(&b[r]).into_owned();
    if let Some(v) = text(&s(256..288)) {
        out.insert("bwf_originator".into(), v);
    }
    let date = s(320..330);
    let time = s(330..338);
    // The spec allows any separator in date and time ("2024-05-01", "2024:05:01", "2024/05/01").
    let digits = |x: &str| x.chars().filter(char::is_ascii_digit).collect::<String>();
    let (d, t) = (digits(&date), digits(&time));
    if d.len() == 8 && t.len() == 6 && d != "00000000" {
        out.insert(
            "bwf_origination".into(),
            Val::Time(crate::field::TimeVal {
                digits: format!(
                    "{}-{}-{}T{}:{}:{}",
                    &d[0..4],
                    &d[4..6],
                    &d[6..8],
                    &t[0..2],
                    &t[2..4],
                    &t[4..6]
                ),
                offset_min: None,
            }),
        );
    }
    let lo = u64::from(u32::from_le_bytes([b[338], b[339], b[340], b[341]]));
    let hi = u64::from(u32::from_le_bytes([b[342], b[343], b[344], b[345]]));
    #[allow(clippy::cast_precision_loss)]
    out.insert(
        "bwf_time_reference".into(),
        Val::Num(((hi << 32) | lo) as f64),
    );
}

/// iXML: the first PROJECT, SCENE, TAKE and TAPE elements.
fn ixml(x: &str, out: &mut Fields) {
    for (tag, field) in [
        ("PROJECT", "ixml_project"),
        ("SCENE", "ixml_scene"),
        ("TAKE", "ixml_take"),
        ("TAPE", "ixml_tape"),
    ] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        if let Some(i) = x.find(&open)
            && let Some(j) = x[i + open.len()..].find(&close)
            && let Some(v) = text(&x[i + open.len()..i + open.len() + j])
        {
            out.insert(field.into(), v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn chunk(id: [u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
        v.extend(body);
        if body.len() % 2 == 1 {
            v.push(0);
        }
        v
    }

    #[test]
    fn parses_bext_ixml_and_odd_chunks() {
        let mut fmt = vec![1, 0, 2, 0];
        fmt.extend(48_000u32.to_le_bytes());
        fmt.extend((48_000u32 * 6).to_le_bytes());
        fmt.extend(6u16.to_le_bytes());
        fmt.extend(24u16.to_le_bytes());
        let mut bext = vec![0u8; 602];
        bext[256..263].copy_from_slice(b"Zoom F3");
        bext[320..330].copy_from_slice(b"2024:05:01");
        bext[330..338].copy_from_slice(b"12-34-56");
        bext[338..342].copy_from_slice(&5u32.to_le_bytes());
        bext[342..346].copy_from_slice(&1u32.to_le_bytes());
        let ixml = b"<BWFXML><PROJECT>Doc</PROJECT><SCENE>12A</SCENE><TAKE>3</TAKE></BWFXML>";
        let mut body = b"WAVE".to_vec();
        body.extend(chunk(*b"fmt ", &fmt));
        body.extend(chunk(*b"junk", b"odd")); // odd size, padded
        body.extend(chunk(*b"bext", &bext));
        body.extend(chunk(*b"iXML", ixml));
        body.extend(chunk(*b"data", &vec![0u8; 6 * 48_000]));
        let mut file = b"RIFF".to_vec();
        file.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
        file.extend(body);
        let mut t = tempfile::NamedTempFile::new().unwrap();
        t.write_all(&file).unwrap();

        let f = read(t.path()).unwrap().unwrap();
        assert_eq!(f["audio_channels"], Val::Num(2.0));
        assert_eq!(f["duration_s"], Val::Num(1.0));
        assert_eq!(f["bwf_originator"], Val::Text("Zoom F3".into()));
        let Val::Time(t) = &f["bwf_origination"] else {
            panic!()
        };
        assert_eq!(t.digits, "2024-05-01T12:34:56");
        #[allow(clippy::cast_precision_loss)]
        let tr = ((1u64 << 32) + 5) as f64;
        assert_eq!(f["bwf_time_reference"], Val::Num(tr));
        assert_eq!(f["ixml_scene"], Val::Text("12A".into()));
        assert_eq!(f["ixml_take"], Val::Text("3".into()));
        assert!(!f.contains_key("ixml_tape"));
    }

    #[test]
    fn not_wave_and_truncated() {
        let mut t = tempfile::NamedTempFile::new().unwrap();
        t.write_all(b"\xff\xd8\xff\xe0 not a wav").unwrap();
        assert!(read(t.path()).unwrap().is_none());
        let mut u = tempfile::NamedTempFile::new().unwrap();
        let mut file = b"RIFF\0\0\0\0WAVEbext".to_vec();
        file.extend(602u32.to_le_bytes());
        file.extend([0u8; 10]);
        u.write_all(&file).unwrap();
        assert!(read(u.path()).is_err());
    }
}
