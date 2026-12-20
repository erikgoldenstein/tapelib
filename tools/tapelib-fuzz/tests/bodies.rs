//! Stable-toolchain fuzzing: every body on random bytes and on byte-mutated valid seeds.
//! `PROPTEST_CASES` scales the run (CI default 256 per target; the nightly soak raises it).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::many_single_char_names,
    clippy::trivially_copy_pass_by_ref
)]

use std::fs;

use jiff::Timestamp;
use proptest::prelude::*;
use tapelib_fuzz as fz;
use tapelib_mhl::{Action, Creator, Entry};

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn mhl_entries() -> Vec<Entry> {
    vec![
        Entry {
            path: "A001/C0001.MP4".into(),
            size: 1234,
            mtime: Some(ts("2024-05-01T10:00:00Z")),
            xxh64: 0x0123_4567_89ab_cdef,
            action: Action::Original,
            hashdate: ts("2024-05-01T11:00:00Z"),
        },
        Entry {
            path: "A001/<odd & name>.WAV".into(),
            size: 0,
            mtime: None,
            xxh64: 7,
            action: Action::Verified,
            hashdate: ts("2024-05-01T11:00:01Z"),
        },
    ]
}

/// A real generation and chain written by tapelib's own writer.
fn mhl_seeds() -> (Vec<u8>, Vec<u8>) {
    let d = tempfile::tempdir().unwrap();
    let g = tapelib_mhl::write_generation(
        d.path(),
        &mhl_entries(),
        &[],
        &Creator::default(),
        ts("2024-05-01T12:00:00Z"),
    )
    .unwrap();
    let gen_bytes = fs::read(&g.path).unwrap();
    let chain = fs::read(d.path().join("ascmhl").join("ascmhl_chain.xml")).unwrap();
    (gen_bytes, chain)
}

/// A real three-entry journal file.
fn journal_seed() -> Vec<u8> {
    let d = tempfile::tempdir().unwrap();
    let (mut j, _) = tapelib_journal::Journal::open(d.path()).unwrap();
    for i in 0..3 {
        j.append_at(
            ts("2024-01-01T10:00:00Z"),
            "seed",
            "seed.event",
            &serde_json::json!({ "i": i, "s": "x\ny" }),
        )
        .unwrap();
    }
    drop(j);
    fs::read(d.path().join("2024").join("2024-01-01.jsonl")).unwrap()
}

fn mp4_seed() -> Vec<u8> {
    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = u32::try_from(body.len() + 8)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }
    let mut mvhd = vec![0u8; 100];
    mvhd[4..8].copy_from_slice(&3_800_000_000u32.to_be_bytes());
    mvhd[12..16].copy_from_slice(&25u32.to_be_bytes());
    let xyz = {
        let s = b"+48.8577+002.2950/";
        let mut b = u16::try_from(s.len()).unwrap().to_be_bytes().to_vec();
        b.extend_from_slice(&[0x15, 0xc7]);
        b.extend_from_slice(s);
        b
    };
    let udta = bx(b"udta", &bx(b"\xa9xyz", &xyz));
    let mut moov_body = bx(b"mvhd", &mvhd);
    moov_body.extend(udta);
    let mut out = bx(b"ftyp", b"qt  \0\0\0\0qt  ");
    out.extend(bx(b"moov", &moov_body));
    out.extend(bx(b"mdat", &[0u8; 16]));
    out
}

fn bwf_seed() -> Vec<u8> {
    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend_from_slice(&u32::try_from(body.len()).unwrap().to_le_bytes());
        v.extend_from_slice(body);
        if body.len() % 2 == 1 {
            v.push(0);
        }
        v
    }
    let mut fmt = Vec::new();
    for (x, n) in [
        (1u32, 2),
        (2, 2),
        (48_000, 4),
        (288_000, 4),
        (6, 2),
        (24, 2),
    ] {
        fmt.extend_from_slice(&x.to_le_bytes()[..n]);
    }
    let mut bext = vec![0u8; 602];
    bext[320..330].copy_from_slice(b"2024-05-01");
    bext[330..338].copy_from_slice(b"10:00:00");
    bext[338..346].copy_from_slice(&172_800_000u64.to_le_bytes());
    let ixml = b"<BWFXML><PROJECT>p</PROJECT><SCENE>1</SCENE><TAKE>2</TAKE></BWFXML>";
    let mut body = b"WAVE".to_vec();
    body.extend(chunk(b"fmt ", &fmt));
    body.extend(chunk(b"bext", &bext));
    body.extend(chunk(b"iXML", ixml));
    body.extend(chunk(b"data", &[0u8; 12]));
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&u32::try_from(body.len()).unwrap().to_le_bytes());
    out.extend(body);
    out
}

const XMP: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description exif:DateTimeOriginal="2024-05-01T10:00:00+02:00" tiff:Make="Cam" tiff:Model="X1" tiff:Orientation="6">
<exif:GPSLatitude>48,51.46N</exif:GPSLatitude></rdf:Description></rdf:RDF></x:xmpmeta>"#;

fn jpeg_seed() -> Vec<u8> {
    let mut app1 = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
    app1.extend_from_slice(XMP.as_bytes());
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE1];
    out.extend_from_slice(&u16::try_from(app1.len() + 2).unwrap().to_be_bytes());
    out.extend(app1);
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

const EDL: &str = "TITLE: edit\nFCM: NON-DROP FRAME\n\n\
001  A001     V     C        01:00:00:10 01:00:01:15 01:00:00:00 01:00:01:05\n* FROM CLIP NAME: a.mov\n\n\
002  B002     V     C        00:00:02:00 00:00:03:15 01:00:01:10 01:00:02:05\nM2   B002       050.0                00:00:02:00\n";

const FCP7: &str = r#"<?xml version="1.0"?><xmeml version="4"><sequence><rate><timebase>25</timebase></rate><media><video><track>
<clipitem id="c1"><rate><timebase>25</timebase></rate><start>0</start><end>30</end><in>10</in><out>40</out>
<file id="f1"><pathurl>file:///w/a.mov</pathurl></file></clipitem></track></video></media></sequence></xmeml>"#;

const OTIO: &str = r#"{"OTIO_SCHEMA":"Timeline.1","tracks":{"OTIO_SCHEMA":"Stack.1","children":[{"OTIO_SCHEMA":"Track.1","kind":"Video","children":[
{"OTIO_SCHEMA":"Clip.2","source_range":{"start_time":{"value":10,"rate":25},"duration":{"value":30,"rate":25}},
"media_references":{"DEFAULT_MEDIA":{"OTIO_SCHEMA":"ExternalReference.1","target_url":"file:///w/a.mov"}},"active_media_reference_key":"DEFAULT_MEDIA"},
{"OTIO_SCHEMA":"Gap.1","source_range":{"start_time":{"value":0,"rate":25},"duration":{"value":5,"rate":25}}}]}]}}"#;

/// Seeds per target, all valid inputs the parsers accept.
fn seeds(target: &str) -> Vec<Vec<u8>> {
    match target {
        "mhl_generation" => vec![mhl_seeds().0],
        "mhl_chain" => vec![mhl_seeds().1],
        "journal" => vec![journal_seed()],
        "media_probe" => vec![mp4_seed(), bwf_seed(), jpeg_seed()],
        "xmp_sidecar" => vec![XMP.into()],
        "edit_formats" => vec![EDL.into(), FCP7.into(), OTIO.into()],
        _ => unreachable!("{target}"),
    }
}

fn body(target: &str) -> fn(&[u8]) {
    fz::TARGETS
        .iter()
        .find(|(n, _)| *n == target)
        .map(|(_, f)| *f)
        .unwrap()
}

/// Mutations a fuzzer starts with: flip, overwrite with a boundary value, truncate, splice.
#[derive(Debug, Clone)]
enum Mutation {
    Flip(usize, u8),
    Set(usize, u8),
    Truncate(usize),
    Insert(usize, Vec<u8>),
    Remove(usize, usize),
}

fn mutation() -> impl Strategy<Value = Mutation> {
    prop_oneof![
        (any::<usize>(), 0u8..8).prop_map(|(i, b)| Mutation::Flip(i, b)),
        (
            any::<usize>(),
            prop::sample::select(vec![0u8, 0xFF, 0x7F, 0x80, b'<', b'"', b'\n', b'9'])
        )
            .prop_map(|(i, b)| Mutation::Set(i, b)),
        any::<usize>().prop_map(Mutation::Truncate),
        (any::<usize>(), prop::collection::vec(any::<u8>(), 1..16))
            .prop_map(|(i, v)| Mutation::Insert(i, v)),
        (any::<usize>(), 1usize..64).prop_map(|(i, n)| Mutation::Remove(i, n)),
    ]
}

fn apply(mut data: Vec<u8>, ms: &[Mutation]) -> Vec<u8> {
    for m in ms {
        let len = data.len().max(1);
        match m {
            Mutation::Flip(i, b) => {
                if let Some(x) = data.get_mut(i % len) {
                    *x ^= 1 << b;
                }
            }
            Mutation::Set(i, b) => {
                if let Some(x) = data.get_mut(i % len) {
                    *x = *b;
                }
            }
            Mutation::Truncate(i) => data.truncate(i % len),
            Mutation::Insert(i, v) => {
                let at = (i % len).min(data.len());
                data.splice(at..at, v.iter().copied());
            }
            Mutation::Remove(i, n) => {
                let at = (i % len).min(data.len());
                let end = (at + n).min(data.len());
                data.drain(at..end);
            }
        }
    }
    data
}

#[test]
fn seeds_are_accepted() {
    // The seeds must be valid, or mutating them tests only the error paths.
    let (g, _) = mhl_seeds();
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("g.mhl");
    fs::write(&f, g).unwrap();
    let back = tapelib_mhl::read_generation(&f).unwrap();
    assert_eq!(back.len(), 2);
    assert_eq!(back[1].path, "A001/<odd & name>.WAV");

    let j = tempfile::tempdir().unwrap();
    let p = j.path().join("2024");
    fs::create_dir_all(&p).unwrap();
    fs::write(p.join("2024-01-01.jsonl"), journal_seed()).unwrap();
    assert_eq!(tapelib_journal::replay(j.path(), |_| Ok(())).unwrap(), 3);

    for (seed, reader) in [
        (mp4_seed(), "tapelib-bmff"),
        (bwf_seed(), "tapelib-bwf"),
        (jpeg_seed(), "tapelib-xmp"),
    ] {
        let f = d.path().join("clip");
        fs::write(&f, seed).unwrap();
        let probe = tapelib_media::probe(&f);
        assert!(
            probe.readers.iter().any(|r| r == reader),
            "{reader}: {probe:?}"
        );
    }

    assert_eq!(
        tapelib_edit::items("edl:25", EDL.as_bytes()).unwrap().len(),
        3
    );
    assert_eq!(
        tapelib_edit::items("fcp7", FCP7.as_bytes()).unwrap().len(),
        1
    );
    assert_eq!(
        tapelib_edit::items("otio", OTIO.as_bytes()).unwrap().len(),
        2
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn random_bytes(
        target in prop::sample::select(fz::TARGETS.iter().map(|(n, _)| *n).collect::<Vec<_>>()),
        data in prop::collection::vec(any::<u8>(), 0..512),
    ) {
        body(target)(&data);
    }

    #[test]
    fn mutated_seeds(
        target in prop::sample::select(fz::TARGETS.iter().map(|(n, _)| *n).collect::<Vec<_>>()),
        pick in any::<usize>(),
        ms in prop::collection::vec(mutation(), 1..6),
    ) {
        let s = seeds(target);
        let seed = s[pick % s.len()].clone();
        body(target)(&apply(seed, &ms));
    }

    /// Whatever tapelib writes into an MHL generation it reads back unchanged (paths with
    /// markup characters, any size and hash).
    #[test]
    fn mhl_round_trip(
        paths in prop::collection::btree_set("[a-zA-Z0-9 _.&<>'\"é\r\t-]{1,12}(/[a-zA-Z0-9 _.&<>\t-]{1,12}){0,2}", 1..6),
        size in any::<u64>(),
        xxh in any::<u64>(),
    ) {
        let entries: Vec<Entry> = paths
            .into_iter()
            .filter(|p| !p.starts_with("ascmhl"))
            .map(|path| Entry {
                path,
                size,
                mtime: Some(ts("2024-05-01T10:00:00Z")),
                xxh64: xxh,
                action: Action::Original,
                hashdate: ts("2024-05-01T11:00:00Z"),
            })
            .collect();
        let d = tempfile::tempdir().unwrap();
        let g = tapelib_mhl::write_generation(d.path(), &entries, &[], &Creator::default(), ts("2024-05-01T12:00:00Z")).unwrap();
        let mut back = tapelib_mhl::read_generation(&g.path).unwrap();
        let mut want = entries;
        back.sort_by(|a, b| a.path.cmp(&b.path));
        want.sort_by(|a, b| a.path.cmp(&b.path));
        prop_assert_eq!(back, want);
    }
}

/// Seed corpora for `cargo fuzz` (`fuzz/corpus/<target>/`), written on request:
/// `TAPELIB_WRITE_CORPUS=fuzz/corpus cargo test -p tapelib-fuzz --test bodies corpus`.
#[test]
fn corpus() {
    let Ok(root) = std::env::var("TAPELIB_WRITE_CORPUS") else {
        return;
    };
    let root = std::path::Path::new(&root);
    for (name, _) in fz::TARGETS {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        for (i, s) in seeds(name).into_iter().enumerate() {
            fs::write(dir.join(format!("seed-{i}")), s).unwrap();
        }
    }
}
