//! Worker against an in-process server: one proxy made and placed under derived/, a broken
//! original quarantined, nothing left to do on the next pass.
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
fn proxies_are_made_and_broken_files_quarantined() {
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

    let card = t.path().join("card/DCIM");
    std::fs::create_dir_all(&card).unwrap();
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=25:duration=2",
        "-c:v",
        "mpeg4",
        card.join("C0001.MOV").to_str().unwrap(),
    ]);
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=320x180:rate=25:duration=2",
        "-c:v",
        "mpeg4",
        "-movflags",
        "+faststart",
        card.join("C0002.MOV").to_str().unwrap(),
    ]);
    // C0002: header intact (probe sees a video), picture data cut off.
    let f = card.join("C0002.MOV");
    let mut b = std::fs::read(&f).unwrap();
    let keep = b.len() / 6;
    b.truncate(keep);
    std::fs::write(&f, &b).unwrap();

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
    assert_eq!(archive.probe_new().unwrap(), 2);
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
        recipes: vec!["h264-gop12-half".into()],
        interval_s: 0,
        concurrency: tapelib_worker::Concurrency::default(),
    })
    .unwrap();
    let pass = w.pass().unwrap();
    assert_eq!((pass.made, pass.quarantined), (1, 1), "{pass:?}");
    assert_eq!(
        w.pass().unwrap(),
        tapelib_worker::Pass::default(),
        "nothing left; the broken file is not retried"
    );
    let proxies: Vec<_> = std::fs::read_dir(root.join("derived/proxy"))
        .unwrap()
        .collect();
    assert_eq!(proxies.len(), 1);
    // Inv. 6: a lost derivative is made again from the original.
    let lost = proxies[0].as_ref().unwrap().path();
    std::fs::remove_dir_all(&lost).unwrap();
    assert_eq!(w.pass().unwrap().made, 1);
    // The worker may not touch anything else (Inv. 10).
    let c = tapelib_api::Client::new(
        &format!("https://localhost:{port}"),
        &p.join("ca.pem"),
        &p.join("gpu.pem"),
        &p.join("gpu.key"),
    )
    .unwrap();
    assert!(
        c.post_json::<_, serde_json::Value>("/v1/ingests/x/seal", &serde_json::json!({}))
            .is_err()
    );
    let _ = stop.send(());
    th.join().unwrap();
}
