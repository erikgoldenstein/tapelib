//! Web streaming derivative (HLS v4): one MPEG-TS file and its segment index; the playlist is
//! generated from the index with byte ranges into that file, so a derivative stays one file.

use serde::{Deserialize, Serialize};

/// One segment inside the `.ts` file.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub offset: u64,
    pub length: u64,
    pub duration_s: f64,
}

/// What the worker records as the derivative's `made`.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Index {
    pub version: u32,
    pub width: u32,
    pub height: u32,
    pub segments: Vec<Segment>,
}

/// The media playlist for the file served at `uri`.
#[must_use]
pub fn playlist(h: &Index, uri: &str) -> String {
    use std::fmt::Write as _;
    let target = h
        .segments
        .iter()
        .map(|s| s.duration_s)
        .fold(0.0f64, f64::max)
        .ceil();
    let mut p = format!(
        "#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n"
    );
    for s in &h.segments {
        let _ = write!(
            p,
            "#EXTINF:{:.3},\n#EXT-X-BYTERANGE:{}@{}\n{uri}\n",
            s.duration_s, s.length, s.offset
        );
    }
    p.push_str("#EXT-X-ENDLIST\n");
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_range_playlist() {
        let h = Index {
            version: 1,
            width: 2,
            height: 2,
            segments: vec![
                Segment {
                    offset: 0,
                    length: 188,
                    duration_s: 4.0,
                },
                Segment {
                    offset: 188,
                    length: 376,
                    duration_s: 1.5,
                },
            ],
        };
        let p = playlist(&h, "/v1/derived/c/hls-720");
        assert!(p.contains("#EXT-X-TARGETDURATION:4\n"));
        assert!(p.contains("#EXTINF:1.500,\n#EXT-X-BYTERANGE:376@188\n/v1/derived/c/hls-720\n"));
        assert!(p.ends_with("#EXT-X-ENDLIST\n"));
    }
}
