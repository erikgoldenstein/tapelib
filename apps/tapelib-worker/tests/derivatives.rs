//! Every derivative kind through the server: a clip with sound gets a proxy, a sprite sheet,
//! a waveform and HLS; a photo gets a thumbnail; an unreadable "HEIC" is quarantined. The
//! HLS playlist and byte-range requests are then played by independent clients (curl and
//! ffprobe, tests only).
#![allow(clippy::unwrap_used, clippy::many_single_char_names)]

use std::process::Command;

use tapelib_api::{Role, pki};
use tapelib_core::protection::FailureDomain;
use tapelib_server::config::{Config as ServerCfg, Fixity, LocationCfg, Tls};

fn ffmpeg(args: &[&str]) {
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y"])
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok);
}

#[test]
fn every_kind_is_made_and_served() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("pki");
    pki::init(&p, "test").unwrap();
    pki::issue(
        &p,
        None,
        "localhost",
        &["localhost".into()],
        &p.join("server"),
    )
    .unwrap();
    pki::issue(&p, Some(Role::Worker), "gpu", &[], &p.join("gpu")).unwrap();
    pki::issue(&p, Some(Role::Reader), "viewer", &[], &p.join("viewer")).unwrap();

    let card = t.path().join("card/DCIM");
    std::fs::create_dir_all(&card).unwrap();
    let s = |n: &str| card.join(n).to_str().unwrap().to_owned();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=25:duration=10",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=10",
        "-c:v",
        "mpeg4",
        "-c:a",
        "pcm_s16le",
        &s("C0001.MOV"),
    ]);
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=1600x1200",
        "-frames:v",
        "1",
        &s("IMG_0001.JPG"),
    ]);
    std::fs::write(
        card.join("IMG_0002.HEIC"),
        b"\0\0\0\x18ftypheic not really a picture",
    )
    .unwrap();

    let cfg = ServerCfg {
        listen: "127.0.0.1:0".into(),
        root: t.path().join("nas"),
        location: LocationCfg {
            id: "nas".into(),
            device: "nas".into(),
            domain: FailureDomain::Home,
            max_age_days: 7,
            store: "local".into(),
        },
        numcopies: 2,
        tls: Tls {
            ca: p.join("ca.pem"),
            ca_cert: None,
            ca_key: None,
            cert: p.join("server.pem"),
            key: p.join("server.key"),
            revoked: vec![],
            revoked_file: None,
            trusted_proxies: vec![],
        },
        immutability: "none".into(),
        fixity: Fixity {
            interval_s: 0,
            ..Fixity::default()
        },
        analysis: tapelib_server::config::Analysis {
            interval_s: 0,
            ..Default::default()
        },
        locations: vec![],
    };
    let mut archive = tapelib_server::open_archive(&cfg).unwrap();
    let src =
        tapelib_source_folder::FolderSource::new(t.path().join("card"), "card").assume_read_only();
    tapelib_ingest::ingest(
        &mut [&mut archive as &mut dyn tapelib_ingest::Target],
        &src,
        &tapelib_core::event::AgentClock::default(),
    )
    .unwrap();
    archive.probe_new().unwrap();
    let root = cfg.root.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let th = std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(tapelib_server::serve(cfg, archive, tx, async {
                let _ = stop_rx.await;
            }))
            .unwrap();
    });
    let port = rx.blocking_recv().unwrap().port();
    let w = tapelib_worker::Worker::new(tapelib_worker::Config {
        server: tapelib_worker::Server {
            url: format!("https://localhost:{port}"),
            ca: p.join("ca.pem"),
            cert: p.join("gpu.pem"),
            key: p.join("gpu.key"),
        },
        scratch: t.path().join("scratch"),
        recipes: tapelib_worker::default_recipes(),
        interval_s: 0,
        concurrency: tapelib_worker::Concurrency::default(),
    })
    .unwrap();
    let pass = w.pass().unwrap();
    assert!(pass.errors.is_empty(), "{pass:?}");
    assert_eq!((pass.made, pass.quarantined), (6, 1), "{pass:?}");
    assert_eq!(
        w.pass().unwrap(),
        tapelib_worker::Pass::default(),
        "nothing left"
    );
    for kind in ["proxy", "sprite", "waveform", "hls", "thumb", "analysis"] {
        assert_eq!(
            std::fs::read_dir(root.join("derived").join(kind))
                .unwrap()
                .count(),
            1,
            "{kind}"
        );
    }

    // The server's /v1/workers endpoint reports the worker node that just ran.
    let viewer = tapelib_api::Client::new(
        &format!("https://localhost:{port}"),
        &p.join("ca.pem"),
        &p.join("viewer.pem"),
        &p.join("viewer.key"),
    )
    .unwrap();
    let workers_json: serde_json::Value = viewer.get("/v1/workers").unwrap();
    let w_list = workers_json["workers"].as_array().unwrap();
    assert_eq!(w_list.len(), 1, "{workers_json}");
    assert_eq!(w_list[0]["name"], "gpu");
    assert_eq!(w_list[0]["online"], true);
    assert!(w_list[0]["encoder"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(w_list[0]["derivatives_uploaded"], 5);
    assert!(
        w_list[0]["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "analysis"),
        "expected worker analysis capability: {workers_json}"
    );
    let analysis_overview: serde_json::Value = viewer.get("/v1/analysis").unwrap();
    assert_eq!(
        analysis_overview["clips"].as_object().unwrap().len(),
        1,
        "expected clip-quality v2 summary via modular analysis store: {analysis_overview}"
    );

    // /v1/jobs/overview reports zero waiting jobs now, 1 quarantined HEIC, and durable work logs.
    let overview: serde_json::Value = viewer.get("/v1/jobs/overview").unwrap();
    assert_eq!(overview["total_waiting"], 0, "{overview}");
    assert_eq!(overview["quarantined"], 1, "{overview}");
    let logs = overview["logs"].as_array().unwrap();
    assert!(
        logs.iter()
            .any(|l| l["kind"] == "derivative.created" && l["level"] == "ok"),
        "expected durable derived work logs: {overview}"
    );
    assert!(
        logs.iter().any(|l| l["kind"] == "worker"),
        "expected live worker connection log: {overview}"
    );

    // A reader plays the clip through the generated playlist (byte ranges into one file).
    let hls_dir = std::fs::read_dir(root.join("derived/hls"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let cid = hls_dir.file_name().into_string().unwrap();
    let base = format!("https://localhost:{port}/v1/derived/{cid}/hls-720");
    let curl = |extra: &[&str], url: &str| {
        let o = Command::new("curl")
            .args(["-sS", "--fail", "--cacert"])
            .arg(p.join("ca.pem"))
            .arg("--cert")
            .arg(p.join("viewer.pem"))
            .arg("--key")
            .arg(p.join("viewer.key"))
            .args(extra)
            .arg(url)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        o.stdout
    };
    let m3u8 = String::from_utf8(curl(&[], &format!("{base}/index.m3u8"))).unwrap();
    assert!(
        m3u8.starts_with("#EXTM3U\n") && m3u8.contains("#EXT-X-BYTERANGE:"),
        "{m3u8}"
    );
    // Range: the first segment, then a suffix, each with 206 and the right bytes.
    let whole = std::fs::read(hls_dir.path().join("hls-720.ts")).unwrap();
    let head = curl(&["-D", "-", "-r", "0-187"], &base);
    let text = String::from_utf8_lossy(&head);
    assert!(
        text.starts_with("HTTP/2 206") || text.starts_with("HTTP/1.1 206"),
        "{text}"
    );
    assert!(
        text.to_ascii_lowercase()
            .contains(&format!("content-range: bytes 0-187/{}", whole.len())),
        "{text}"
    );
    assert!(head.ends_with(&whole[..188]));
    assert_eq!(curl(&["-r", "-100"], &base), whole[whole.len() - 100..]);
    // ffprobe follows the same playlist (pointed at the file): every frame decodes.
    let pl = t.path().join("index.m3u8");
    let local = m3u8.replace(
        &format!("/v1/derived/{cid}/hls-720"),
        hls_dir.path().join("hls-720.ts").to_str().unwrap(),
    );
    std::fs::write(&pl, local).unwrap();
    let o = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-count_frames",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=nb_read_frames",
            "-of",
            "csv=p=0",
        ])
        .arg(&pl)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).split_whitespace().next(),
        Some("250")
    );

    let _ = stop.send(());
    th.join().unwrap();
}
