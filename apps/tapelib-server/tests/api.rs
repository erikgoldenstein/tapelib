//! The server end to end over mutual TLS: an agent ingests a card, roles are enforced, the
//! exported hash list checks with `b3sum -c`.
#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

use tapelib_api::{Client, Role, pki};
use tapelib_core::event::{AgentClock, Method, Verification};
use tapelib_core::id::ContentId;
use tapelib_core::protection::{FailureDomain, Level};
use tapelib_ingest::Target;
use tapelib_server::config::{Config, Fixity, LocationCfg, Tls};
use tapelib_source_folder::FolderSource;

struct Server {
    addr: std::net::SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn pki_dir(dir: &Path) -> PathBuf {
    let p = dir.join("pki");
    pki::init(&p, "test").unwrap();
    pki::issue(
        &p,
        None,
        "localhost",
        &["localhost".into(), "127.0.0.1".into()],
        &p.join("server"),
    )
    .unwrap();
    for (role, name) in [
        (Role::Agent, "laptop"),
        (Role::Admin, "me"),
        (Role::Reader, "tv"),
        (Role::Verifier, "replica"),
    ] {
        pki::issue(&p, Some(role), name, &[], &p.join(name)).unwrap();
    }
    p
}

fn start(dir: &Path, pki: &Path) -> Server {
    start_with(dir, pki, vec![])
}

fn start_with(dir: &Path, pki: &Path, revoked: Vec<String>) -> Server {
    let cfg = Config {
        listen: "127.0.0.1:0".into(),
        root: dir.join("archive"),
        location: LocationCfg {
            id: "nas".into(),
            device: "nas".into(),
            domain: FailureDomain::Home,
            max_age_days: 7,
            store: "local".into(),
        },
        numcopies: 2,
        tls: Tls {
            ca: pki.join("ca.pem"),
            ca_cert: None,
            ca_key: None,
            cert: pki.join("server.pem"),
            key: pki.join("server.key"),
            revoked,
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
        locations: vec![
            LocationCfg {
                id: "replica".into(),
                device: "replica".into(),
                domain: FailureDomain::Home,
                max_age_days: 7,
                store: "replica".into(),
            },
            LocationCfg {
                id: "laptop/travel".into(),
                device: "laptop".into(),
                domain: FailureDomain::Travel,
                max_age_days: 7,
                store: "travel".into(),
            },
        ],
    };
    let archive = tapelib_server::open_archive(&cfg).unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(async move {
                tapelib_server::serve(cfg, archive, tx, async {
                    let _ = stop_rx.await;
                })
                .await
                .unwrap();
            });
    });
    let addr = rx.blocking_recv().unwrap();
    Server {
        addr,
        stop: Some(stop_tx),
        thread: Some(thread),
    }
}

fn client(pki: &Path, who: &str, s: &Server) -> Client {
    Client::new(
        &format!("https://localhost:{}", s.addr.port()),
        &pki.join("ca.pem"),
        &pki.join(format!("{who}.pem")),
        &pki.join(format!("{who}.key")),
    )
    .unwrap()
}

fn card(dir: &Path) -> FolderSource {
    for (p, b) in [
        ("DCIM/100/C0001.MP4", &b"clip one"[..]),
        ("DCIM/100/C0001.XML", b"<x/>"),
        ("DCIM/100/C0002.MP4", &vec![7u8; 3 << 20][..]),
    ] {
        let f = dir.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, b).unwrap();
    }
    FolderSource::new(dir, "card").assume_read_only()
}

#[test]
fn agent_ingests_over_mtls_and_roles_hold() {
    let t = tempfile::tempdir().unwrap();
    let pki = pki_dir(t.path());
    let s = start(t.path(), &pki);
    let mut agent = client(&pki, "laptop", &s);
    assert_eq!(agent.health().unwrap().you, "agent:laptop");

    let src = card(&t.path().join("card"));
    let sealed = tapelib_ingest::ingest(
        &mut [&mut agent as &mut dyn Target],
        &src,
        &AgentClock::default(),
    )
    .unwrap()
    .remove(0);
    assert_eq!(
        (sealed.report.files, sealed.report.new_files, sealed.level),
        (3, 3, Level::Ingested)
    );
    assert_eq!(agent.status(sealed.ingest).unwrap().state, "sealed");

    // Again: zero new contents travel.
    let again = tapelib_ingest::ingest(
        &mut [&mut agent as &mut dyn Target],
        &src,
        &AgentClock::default(),
    )
    .unwrap()
    .remove(0);
    assert_eq!(again.report.new_files, 0);

    // The replica's verifier reports its copies: the card becomes safe to format.
    let ids: Vec<ContentId> = [&b"clip one"[..], b"<x/>", &vec![7u8; 3 << 20]]
        .iter()
        .map(|b| ContentId::of(b))
        .collect();
    let verifier = client(&pki, "replica", &s);
    verifier
        .report_verification(&Verification {
            location: "replica".into(),
            method: Method::Full,
            ok: ids.clone(),
            failed: vec![],
            tool: "t".into(),
            uncached: true,
            copy_id: None,
            generation: None,
        })
        .unwrap();
    assert_eq!(
        agent.status(sealed.ingest).unwrap().level,
        Some(Level::SafeToFormat)
    );

    // Inv. 10 and friends: agents cannot vouch for others or delete; readers only read.
    let e = agent.report_verification(&Verification {
        location: "replica".into(),
        method: Method::Full,
        ok: ids.clone(),
        failed: vec![],
        tool: "t".into(),
        uncached: true,
        copy_id: None,
        generation: None,
    });
    assert!(e.is_err(), "an agent cannot report for the replica");
    agent
        .report_verification(&Verification {
            location: "laptop/travel".into(),
            method: Method::Copy,
            ok: ids.clone(),
            failed: vec![],
            tool: "t".into(),
            uncached: true,
            copy_id: None,
            generation: None,
        })
        .unwrap();
    assert!(agent.delete(&format!("/v1/contents/{}", ids[0])).is_err());
    let reader = client(&pki, "tv", &s);
    assert!(reader.ingests().is_ok());
    assert!(
        reader
            .report_verification(&Verification {
                location: "tv".into(),
                method: Method::Full,
                ok: vec![],
                failed: vec![],
                tool: "t".into(),
                uncached: true,
                copy_id: None,
                generation: None,
            })
            .is_err()
    );

    // The exported hash list checks with b3sum from the archive root.
    let admin = client(&pki, "me", &s);
    let list = admin.get_text("/v1/hashlist").unwrap();
    assert_eq!(list.lines().count(), 3);
    std::fs::write(t.path().join("list.b3"), &list).unwrap();
    if let Ok(o) = Command::new("b3sum")
        .args(["-c", t.path().join("list.b3").to_str().unwrap()])
        .current_dir(t.path().join("archive"))
        .output()
    {
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    }
    // A fixity run re-hashes everything and finds nothing wrong.
    let r: tapelib_store::fixity::RunReport = admin
        .post_json(
            "/v1/fixity/run",
            &serde_json::json!({"seal_check": true, "everything": true, "full": true}),
        )
        .unwrap();
    assert_eq!((r.seal_checked, r.rehashed, r.failed.len()), (3, 3, 0));
    // Metrics: three originals, verified at home and on the replica: SafeToFormat.
    let metrics = admin.get_text("/v1/metrics").unwrap();
    assert!(metrics.contains("tapelib_contents 3\n"), "{metrics}");
    assert!(
        metrics.contains("tapelib_contents_by_level{level=\"SafeToFormat\"} 3\n"),
        "{metrics}"
    );
    assert!(
        metrics.contains("tapelib_location_current_contents{location=\"nas\"} 3\n"),
        "{metrics}"
    );
    assert!(metrics.contains("tapelib_pool_fill_ratio "), "{metrics}");
    // Every journaled event is streamed (SSE).
    let mut ev = client(&pki, "tv", &s).events().unwrap();
    // A rename is journaled and shown; agents cannot make shoot decisions.
    let shoots: Vec<serde_json::Value> = admin.get("/v1/shoots").unwrap();
    let id = shoots[0]["id"].clone();
    let _: serde_json::Value = admin
        .post_json(
            "/v1/shoot-decisions",
            &serde_json::json!({"decision": "rename", "shoot": id, "name": "Garden"}),
        )
        .unwrap();
    let shoots: Vec<serde_json::Value> = admin.get("/v1/shoots").unwrap();
    assert_eq!(shoots[0]["name"], "Garden");
    let (name, data) = ev.next().unwrap();
    assert_eq!(name, "journal");
    let e: serde_json::Value = serde_json::from_str(&data).unwrap();
    assert_eq!(e["kind"], "shoot.decision");
    assert_eq!(e["payload"]["name"], "Garden");
    assert!(
        client(&pki, "laptop", &s)
            .post_json::<_, serde_json::Value>(
                "/v1/shoot-decisions",
                &serde_json::json!({"decision": "rename", "shoot": id, "name": "x"})
            )
            .is_err()
    );
}
#[test]
fn certificates_from_another_ca_are_refused() {
    let t = tempfile::tempdir().unwrap();
    let pki = pki_dir(t.path());
    let s = start(t.path(), &pki);
    let other = t.path().join("other");
    pki::init(&other, "evil").unwrap();
    pki::issue(
        &other,
        Some(Role::Admin),
        "mallory",
        &[],
        &other.join("mallory"),
    )
    .unwrap();
    let c = Client::new(
        &format!("https://localhost:{}", s.addr.port()),
        &pki.join("ca.pem"),
        &other.join("mallory.pem"),
        &other.join("mallory.key"),
    )
    .unwrap();
    assert!(c.health().is_err());
}

#[test]
fn revoked_certificates_are_refused() {
    let t = tempfile::tempdir().unwrap();
    let pki = pki_dir(t.path());
    let pem = std::fs::read(pki.join("laptop.pem")).unwrap();
    let (_, p) = x509_parser::pem::parse_x509_pem(&pem).unwrap();
    let serial = p.parse_x509().unwrap().raw_serial_as_string(); // "0a:1b:…"
    let s = start_with(t.path(), &pki, vec![serial]);
    let e = client(&pki, "laptop", &s).health().unwrap_err().to_string();
    assert!(e.contains("revoked"), "{e}");
    client(&pki, "me", &s).health().unwrap();
}

#[test]
fn csr_enrollment_issues_working_mtls_cert_and_rejects_replay_and_unauth() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki_dir(dir.path());
    let cfg = Config {
        listen: "127.0.0.1:0".into(),
        root: dir.path().join("archive"),
        location: LocationCfg {
            id: "nas".into(),
            device: "nas".into(),
            domain: FailureDomain::Home,
            max_age_days: 7,
            store: "local".into(),
        },
        numcopies: 2,
        tls: Tls {
            ca: pki.join("ca.pem"),
            ca_cert: None,
            ca_key: Some(pki.join("ca.key")),
            cert: pki.join("server.pem"),
            key: pki.join("server.key"),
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
    let archive = tapelib_server::open_archive(&cfg).unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(tapelib_server::serve(cfg, archive, tx, async {
            let _ = stop_rx.await;
        }))
        .unwrap();
    });
    let srv = Server {
        addr: rx.blocking_recv().unwrap(),
        stop: Some(stop),
        thread: Some(thread),
    };
    let base = format!("https://127.0.0.1:{}", srv.addr.port());

    // Unauthenticated client cannot access normal endpoints even when enrollment is enabled.
    let unauth = Client::new_ca_only(&base, &pki.join("ca.pem")).unwrap();
    let err = unauth.health().unwrap_err().to_string();
    assert!(
        err.contains("401") || err.contains("no client certificate"),
        "{err}"
    );

    // Non-admin cannot create enrollment tokens.
    let reader = client(&pki, "tv", &srv);
    let req = tapelib_api::enroll::CreateTokenReq {
        name: "workstation".into(),
        role: Role::Agent,
        server: base.clone(),
        enroll_url: None,
        ttl_secs: Some(300),
    };
    assert!(
        reader
            .post_json::<_, tapelib_api::enroll::CreateTokenResp>("/v1/enroll/tokens", &req)
            .is_err()
    );

    // Admin creates a single-use enrollment bundle.
    let admin = client(&pki, "me", &srv);
    let created: tapelib_api::enroll::CreateTokenResp =
        admin.post_json("/v1/enroll/tokens", &req).unwrap();
    assert!(created.uri.starts_with(tapelib_api::enroll::ENROLL_PREFIX));

    // New device redeems the single artifact directly: private key stays local, CA is pinned.
    let out = dir.path().join("enrolled-pki");
    let enrolled = tapelib_api::enroll::redeem_to_dir(&created.uri, &out).unwrap();
    assert_eq!(enrolled.name, "workstation");
    assert_eq!(enrolled.role, Role::Agent);

    // Newly enrolled mTLS cert works immediately with the assigned role.
    let enrolled_client = Client::new(
        &enrolled.server,
        &out.join("ca.pem"),
        &out.join("workstation.pem"),
        &out.join("workstation.key"),
    )
    .unwrap();
    let health = enrolled_client.health().unwrap();
    assert_eq!(health.you, "agent:workstation");

    // Replay of the same token MUST fail (single-use).
    let out2 = dir.path().join("enrolled-pki-2");
    assert!(tapelib_api::enroll::redeem_to_dir(&created.uri, &out2).is_err());

    // Tampered CA fingerprint MUST be rejected before redeeming.
    let mut bad_bundle = created.bundle;
    bad_bundle.ca_fp = "0".repeat(64);
    let bad_uri = bad_bundle.to_uri().unwrap();
    assert!(tapelib_api::enroll::redeem_to_dir(&bad_uri, &out2).is_err());
}

#[test]
fn metadata_and_card_inference_endpoints() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki_dir(dir.path());
    let srv = start(dir.path(), &pki);
    let agent = client(&pki, "laptop", &srv);
    let reader = client(&pki, "tv", &srv);

    // Card 1, Read 1: initial HDZero clip.
    let card1_r1 = dir.path().join("card1_r1");
    std::fs::create_dir_all(&card1_r1).unwrap();
    std::fs::write(card1_r1.join("hdz_0179.ts"), b"hdzero-clip-one-bytes").unwrap();
    let mut target = client(&pki, "laptop", &srv);
    let src1 = FolderSource::new(&card1_r1, "sd").assume_read_only();
    tapelib_ingest::ingest(
        &mut [&mut target as &mut dyn Target],
        &src1,
        &AgentClock::default(),
    )
    .unwrap();

    let cid1 = ContentId::of(b"hdzero-clip-one-bytes");

    // Full metadata endpoint exposes identity, camera inference, card, occurrences, verifications.
    let meta: tapelib_server::media::ContentMetadata = reader
        .get(&format!("/v1/contents/{cid1}/metadata?inspect=false"))
        .unwrap();
    assert_eq!(meta.id, cid1);
    assert_eq!(meta.size, Some(21));
    assert!(meta.xxh64.is_some());
    assert!(meta.asset_tag.starts_with("__vl-"));
    assert_eq!(
        meta.camera.as_ref().map(|c| c.name.as_str()),
        Some("HDZero DVR")
    );
    assert!(meta.streamable);
    assert!(!meta.stream_presets.is_empty());
    assert_eq!(meta.occurrences.len(), 1);
    assert!(!meta.verifications.is_empty());
    assert_eq!(meta.card.as_ref().map(|c| c.ingests.len()), Some(1));

    // Pre-upload inference with old file + new file detects unformatted continuation.
    let cid2 = ContentId::of(b"hdzero-clip-two-bytes");
    let infer: tapelib_organize::cards::UploadCardInference = agent
        .post_json(
            "/v1/cards/infer",
            &tapelib_organize::cards::UploadInferRequest {
                files: vec![
                    tapelib_organize::cards::UploadFileCandidate {
                        path: "hdz_0179.ts".into(),
                        size: 21,
                        content: Some(cid1),
                    },
                    tapelib_organize::cards::UploadFileCandidate {
                        path: "hdz_0180.ts".into(),
                        size: 21,
                        content: Some(cid2),
                    },
                ],
                label: None,
                sd_cid: None,
                volume_serial: None,
            },
        )
        .unwrap();
    assert_eq!(
        infer.status,
        tapelib_organize::cards::CardReadStatus::UnformattedContinuation
    );
    assert_eq!(infer.old_files_still_on_card, 1);
    assert_eq!(infer.new_files, 1);
    assert_eq!(
        infer.camera.as_ref().map(|c| c.name.as_str()),
        Some("HDZero DVR")
    );

    // Card 1, Read 2: unformatted card still holds hdz_0179.ts + adds hdz_0180.ts.
    let card1_r2 = dir.path().join("card1_r2");
    std::fs::create_dir_all(&card1_r2).unwrap();
    std::fs::write(card1_r2.join("hdz_0179.ts"), b"hdzero-clip-one-bytes").unwrap();
    std::fs::write(card1_r2.join("hdz_0180.ts"), b"hdzero-clip-two-bytes").unwrap();
    let src2 = FolderSource::new(&card1_r2, "sd").assume_read_only();
    tapelib_ingest::ingest(
        &mut [&mut target as &mut dyn Target],
        &src2,
        &AgentClock::default(),
    )
    .unwrap();

    // Card 2 (formatted card): 0 old files remain, only brand-new clip -> starts new card session.
    let card2 = dir.path().join("card2_formatted");
    std::fs::create_dir_all(&card2).unwrap();
    std::fs::write(card2.join("hdz_0001.ts"), b"fresh-after-format-clip").unwrap();
    let src3 = FolderSource::new(&card2, "sd").assume_read_only();
    tapelib_ingest::ingest(
        &mut [&mut target as &mut dyn Target],
        &src3,
        &AgentClock::default(),
    )
    .unwrap();

    let sessions: Vec<tapelib_organize::cards::CardSession> = reader.get("/v1/cards").unwrap();
    assert_eq!(
        sessions.len(),
        2,
        "unformatted reads merge; formatted card is new"
    );
    let unformatted = sessions.iter().find(|c| c.ingests.len() == 2).unwrap();
    assert_eq!(unformatted.ingests[1].old_files_still_on_card, 1);
    assert_eq!(unformatted.ingests[1].new_files, 1);
    let formatted = sessions.iter().find(|c| c.ingests.len() == 1).unwrap();
    assert_eq!(formatted.ingests[0].old_files_still_on_card, 0);
}

#[test]
fn live_transcode_and_deep_inspect_stream_mp4() {
    if Command::new("gst-launch-1.0")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let bin = tapelib_server::media::tapelib_binary();
    if Command::new(&bin).arg("--version").output().is_err() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let pki = pki_dir(dir.path());
    let srv = start(dir.path(), &pki);
    let reader = client(&pki, "tv", &srv);

    let card = dir.path().join("ts_card");
    std::fs::create_dir_all(&card).unwrap();
    let ts_path = card.join("hdz_0179.ts");
    let status = Command::new("gst-launch-1.0")
        .args([
            "-q",
            "videotestsrc",
            "num-buffers=30",
            "!",
            "video/x-raw,width=320,height=180,framerate=30/1",
            "!",
            "openh264enc",
            "!",
            "h264parse",
            "!",
            "mpegtsmux",
            "!",
            "filesink",
            &format!("location={}", ts_path.display()),
        ])
        .status()
        .unwrap();
    assert!(status.success(), "gst-launch-1.0 failed");

    let bytes = std::fs::read(&ts_path).unwrap();
    let cid = ContentId::of(&bytes);

    let mut target = client(&pki, "laptop", &srv);
    let src = FolderSource::new(&card, "sd").assume_read_only();
    tapelib_ingest::ingest(
        &mut [&mut target as &mut dyn Target],
        &src,
        &AgentClock::default(),
    )
    .unwrap();

    // Deep GStreamer inspection populates container + video stream metadata.
    let meta: tapelib_server::media::ContentMetadata = reader
        .get(&format!("/v1/contents/{cid}/metadata?inspect=true"))
        .unwrap();
    let media = meta.media.expect("GStreamer MediaInspection");
    assert_eq!(media.container.as_deref(), Some("video/mpegts"));
    assert_eq!(media.video.len(), 1);
    assert_eq!(media.video[0].width, 320);
    assert_eq!(media.video[0].height, 180);

    // Live transcode stream produces fragmented MP4 bytes starting with ISO BMFF `ftyp`.
    let mp4 = reader
        .get_bytes(&format!("/v1/contents/{cid}/stream?quality=360p"))
        .unwrap();
    assert!(mp4.len() > 256, "expected non-empty fragmented MP4 stream");
    assert_eq!(&mp4[4..8], b"ftyp", "expected ISO BMFF ftyp box");

    // Poster endpoint returns a valid JPEG frame (SOI marker 0xFF 0xD8).
    let poster = reader
        .get_bytes(&format!("/v1/contents/{cid}/poster?width=320"))
        .unwrap();
    assert!(poster.len() > 128, "expected non-empty JPEG poster");
    assert_eq!(&poster[..2], &[0xff, 0xd8], "expected JPEG SOI header");

    // VOD HLS: master and media playlists, then a real MPEG-TS segment (sync byte 0x47).
    let master = reader
        .get_bytes(&format!("/v1/contents/{cid}/hls/master.m3u8"))
        .unwrap();
    let master = String::from_utf8(master).unwrap();
    assert!(master.starts_with("#EXTM3U"), "{master}");
    let index = reader
        .get_bytes(&format!("/v1/contents/{cid}/hls/index.m3u8?quality=360p"))
        .unwrap();
    let index = String::from_utf8(index).unwrap();
    assert!(index.contains("#EXT-X-ENDLIST"), "{index}");
    let seg = reader
        .get_bytes(&format!("/v1/contents/{cid}/hls/seg/0.ts?quality=360p"))
        .unwrap();
    assert!(
        seg.len() >= 188 && seg[0] == 0x47,
        "expected MPEG-TS, got {} bytes",
        seg.len()
    );
}

#[test]
fn hierarchical_project_tags_and_natural_language_search() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki_dir(dir.path());
    let srv = start(dir.path(), &pki);
    let admin = client(&pki, "me", &srv);
    let reader = client(&pki, "tv", &srv);

    let card = dir.path().join("dji_card");
    std::fs::create_dir_all(&card).unwrap();
    // Filename carries date 2026-12-19 and DJI signature.
    std::fs::write(card.join("DJI_20261219_101500.MP4"), b"dji-shot-one").unwrap();
    std::fs::write(card.join("DJI_20261219_102000.MP4"), b"dji-shot-two").unwrap();
    std::fs::write(card.join("hdz_0179.ts"), b"hdzero-shot-other").unwrap();

    let mut target = client(&pki, "laptop", &srv);
    let src = FolderSource::new(&card, "sd").assume_read_only();
    tapelib_ingest::ingest(
        &mut [&mut target as &mut dyn Target],
        &src,
        &AgentClock::default(),
    )
    .unwrap();

    let cid1 = ContentId::of(b"dji-shot-one");
    let cid2 = ContentId::of(b"dji-shot-two");

    // Clips start untagged (0 projects).
    let hits_untagged: Vec<tapelib_server::media::ClipSearchHit> =
        reader.get("/v1/clips/search?q=untagged").unwrap();
    assert_eq!(hits_untagged.len(), 3);

    // Search with European date + camera term ("all shots made on the 19.12.2026 by the dji").
    let hits_dji: Vec<tapelib_server::media::ClipSearchHit> = reader
        .get("/v1/clips/search?q=all+shots+made+on+the+19.12.2026+by+the+dji")
        .unwrap();
    assert_eq!(hits_dji.len(), 2);

    // Select all search results, deselect 1 clip (keep only cid1), add to animal-documentary-part-10
    // AND later also add cid1 to a second project (0..N projects per clip).
    let idx: tapelib_server::media::TagIndex = admin
        .post_json(
            "/v1/tags",
            &tapelib_core::event::TagChange {
                contents: vec![cid1],
                add: vec!["animal-documentary-part-10".into()],
                remove: vec![],
            },
        )
        .unwrap();
    assert!(idx.tags.iter().any(|t| t.tag == "animal-documentary"));
    assert!(
        idx.tags
            .iter()
            .any(|t| t.tag == "animal-documentary-part-10")
    );

    // Add cid1 to a second project and cid2 to part-11.
    admin
        .post_json::<_, tapelib_server::media::TagIndex>(
            "/v1/tags",
            &tapelib_core::event::TagChange {
                contents: vec![cid1],
                add: vec!["best-of-2026".into()],
                remove: vec![],
            },
        )
        .unwrap();
    admin
        .post_json::<_, tapelib_server::media::TagIndex>(
            "/v1/tags",
            &tapelib_core::event::TagChange {
                contents: vec![cid2],
                add: vec!["animal-documentary-part-11".into()],
                remove: vec![],
            },
        )
        .unwrap();

    // Agents may add tags but never remove them (Inv. 10).
    let agent = client(&pki, "laptop", &srv);
    agent
        .post_json::<_, tapelib_server::media::TagIndex>(
            "/v1/tags",
            &tapelib_core::event::TagChange {
                contents: vec![cid2],
                add: vec!["from-the-laptop".into()],
                remove: vec![],
            },
        )
        .unwrap();
    let refused = agent
        .post_json::<_, tapelib_server::media::TagIndex>(
            "/v1/tags",
            &tapelib_core::event::TagChange {
                contents: vec![cid1],
                add: vec![],
                remove: vec!["best-of-2026".into()],
            },
        )
        .unwrap_err()
        .to_string();
    assert!(refused.contains("403"), "{refused}");

    // Searching by parent project `animal-documentary` returns BOTH part-10 and part-11 clips!
    let hits_parent: Vec<tapelib_server::media::ClipSearchHit> = reader
        .get("/v1/clips/search?q=&tag=animal-documentary")
        .unwrap();
    assert_eq!(hits_parent.len(), 2);

    // Searching by `animal-documentary-part-10` returns only cid1 (which belongs to 2 projects).
    let hits_p10: Vec<tapelib_server::media::ClipSearchHit> = reader
        .get("/v1/clips/search?q=%23animal-documentary-part-10")
        .unwrap();
    assert_eq!(hits_p10.len(), 1);
    assert_eq!(hits_p10[0].clip.id, cid1);
    assert_eq!(hits_p10[0].tags.len(), 2);
}

/// Regression test: 30,000 verification IDs and >2 MiB project uploads must succeed (never 413).
#[test]
fn large_verifications_and_project_uploads_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki_dir(dir.path());
    let srv = start(dir.path(), &pki);
    let verifier = client(&pki, "replica", &srv);
    let admin = client(&pki, "me", &srv);

    // 30,000 content IDs exceeds axum's 2 MiB default limit (~2.3 MiB JSON):
    // both batched Client::report_verification and single-shot POST /v1/verifications succeed.
    let ids: Vec<ContentId> = (0u32..30_000)
        .map(|i| ContentId::of(&i.to_le_bytes()))
        .collect();
    let v = Verification {
        location: "replica".into(),
        method: Method::Full,
        ok: ids,
        failed: vec![],
        tool: "test".into(),
        uncached: true,
        copy_id: None,
        generation: None,
    };
    verifier.report_verification(&v).unwrap();
    verifier
        .post_json::<_, serde_json::Value>("/v1/verifications", &v)
        .unwrap();

    // 3 MiB project upload must NOT hit 413 Payload Too Large (may still fail OTIO parsing with 400).
    let big_project = vec![b' '; 3 * 1024 * 1024];
    let err = admin
        .post_bytes::<serde_json::Value>("/v1/projects?name=huge.otio", big_project)
        .unwrap_err()
        .to_string();
    assert!(
        !err.contains("413"),
        "3 MiB project upload must not return 413 Payload Too Large: {err}"
    );
}

/// Regression tests for least-privilege agent isolation and render failure reporting.
#[test]
fn agent_isolation_and_render_failure_reporting() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki_dir(dir.path());
    pki::issue(
        &pki,
        Some(Role::Agent),
        "laptop2",
        &[],
        &pki.join("laptop2"),
    )
    .unwrap();
    pki::issue(&pki, Some(Role::Worker), "gpu0", &[], &pki.join("gpu0")).unwrap();
    let srv = start(dir.path(), &pki);

    let mut laptop1 = client(&pki, "laptop", &srv);
    let laptop2 = client(&pki, "laptop2", &srv);
    let reader = client(&pki, "tv", &srv);
    let worker = client(&pki, "gpu0", &srv);

    // Ingest one small card from laptop1.
    let src = card(&dir.path().join("card"));
    let _sealed = tapelib_ingest::ingest(
        &mut [&mut laptop1 as &mut dyn Target],
        &src,
        &AgentClock::default(),
    )
    .unwrap()
    .remove(0);
    let cid = ContentId::of(b"clip one");

    // Least privilege: Role::Agent cannot bulk-read raw originals, while Role::Reader can.
    let agent_dl = laptop1
        .get_bytes(&format!("/v1/contents/{cid}"))
        .unwrap_err()
        .to_string();
    assert!(
        agent_dl.contains("403"),
        "expected 403 for agent GET original: {agent_dl}"
    );
    assert_eq!(
        reader.get_bytes(&format!("/v1/contents/{cid}")).unwrap(),
        b"clip one"
    );

    // Least privilege: laptop2 cannot mutate an ingest opened by laptop1.
    let opened: serde_json::Value = laptop1
        .post_json(
            "/v1/ingests",
            &tapelib_api::Begin {
                source_kind: "folder".into(),
                carrier: tapelib_core::ingest::CarrierFacts {
                    source_kind: "folder".into(),
                    filesystem: Some("ext4".into()),
                    label: Some("card2".into()),
                    volume_serial: None,
                    sd_cid: None,
                },
                agent: AgentClock::default(),
                read_only: true,
            },
        )
        .unwrap();
    let ingest_id = opened["id"].as_str().unwrap();
    let hijack = laptop2
        .post_json::<_, serde_json::Value>(
            &format!("/v1/ingests/{ingest_id}/fail"),
            &tapelib_core::ingest::Failure {
                reason: "hijack".into(),
                resumable: false,
                paths: vec![],
            },
        )
        .unwrap_err()
        .to_string();
    assert!(
        hijack.contains("403"),
        "expected 403 for cross-agent ingest mutation: {hijack}"
    );

    // Render worker reports a render failure -> surfaced in GET /v1/renders/failures.
    let failed: tapelib_server::RenderFailure = worker
        .post_json(
            &format!("/v1/renders/{cid}/fail"),
            &tapelib_server::RenderFailReq {
                error: "missing VA-API codec".into(),
                tool: "tapelib-render / gstreamer".into(),
            },
        )
        .unwrap();
    assert_eq!(failed.attempts, 1);
    let failures: Vec<tapelib_server::RenderFailure> = reader.get("/v1/renders/failures").unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].project, cid);
    assert_eq!(failures[0].error, "missing VA-API codec");
}

/// End-to-end test for Selects reels, timecode markers, OTIO/FCP7 XML export, and select-to-render.
#[test]
fn selects_markers_export_otio_fcp7_and_submit_render() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki_dir(dir.path());
    let srv = start(dir.path(), &pki);
    let mut agent = client(&pki, "laptop", &srv);
    let admin = client(&pki, "me", &srv);

    let src = card(&dir.path().join("card"));
    let _sealed = tapelib_ingest::ingest(
        &mut [&mut agent as &mut dyn Target],
        &src,
        &AgentClock::default(),
    )
    .unwrap()
    .remove(0);
    let cid = ContentId::of(b"clip one");

    // 1. Pin a timecode marker on the clip.
    let marker: tapelib_store::selects::ClipMarker = admin
        .post_json(
            &format!("/v1/contents/{cid}/markers"),
            &serde_json::json!({
                "start_s": 2.5,
                "duration_s": 0.0,
                "label": "Hero frame",
                "note": "Use as opening shot",
                "color": "GREEN"
            }),
        )
        .unwrap();
    assert_eq!(marker.color, "GREEN");
    let listed: Vec<tapelib_store::selects::ClipMarker> =
        admin.get(&format!("/v1/contents/{cid}/markers")).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].label, "Hero frame");

    // 2. Create a Select reel containing a trimmed range of cid.
    let reel: tapelib_store::selects::SelectReel = admin
        .post_json(
            "/v1/selects",
            &serde_json::json!({
                "name": "Morning Highlights",
                "fps": 25.0,
                "items": [{
                    "id": "",
                    "content_id": cid,
                    "start_s": 1.0,
                    "end_s": 5.0,
                    "label": "Intro pan"
                }]
            }),
        )
        .unwrap();
    assert_eq!(reel.items.len(), 1);

    // 3. Export as OTIO and FCP7 XML and verify both embed __vl-<tag> and the Hero frame marker.
    let tag = tapelib_edit::asset_tag(&cid);
    let otio_bytes = admin
        .get_bytes(&format!("/v1/selects/{}/export?format=otio", reel.id))
        .unwrap();
    let otio_str = String::from_utf8(otio_bytes).unwrap();
    assert!(
        otio_str.contains(&format!("__vl-{tag}")),
        "OTIO missing asset tag: {otio_str}"
    );
    assert!(
        otio_str.contains("Hero frame"),
        "OTIO missing marker: {otio_str}"
    );

    let xml_bytes = admin
        .get_bytes(&format!("/v1/selects/{}/export?format=fcp7", reel.id))
        .unwrap();
    let xml_str = String::from_utf8(xml_bytes).unwrap();
    assert!(
        xml_str.contains(&format!("__vl-{tag}")),
        "FCP7 XML missing asset tag: {xml_str}"
    );
    assert!(
        xml_str.contains("Hero frame"),
        "FCP7 XML missing marker: {xml_str}"
    );

    // 4. Submit select reel directly to full-res render queue!
    let sent: tapelib_core::event::ProjectSent = admin
        .post_json(
            &format!("/v1/selects/{}/render", reel.id),
            &serde_json::json!({}),
        )
        .unwrap();
    assert_eq!(sent.name, "Morning Highlights");
    assert_eq!(sent.assets, vec![cid]);
    let jobs: Vec<ContentId> = admin.get("/v1/jobs/renders").unwrap();
    assert!(
        jobs.contains(&sent.project),
        "select render must appear in /v1/jobs/renders"
    );

    // 5. Cleanup marker and reel.
    admin
        .delete(&format!("/v1/contents/{cid}/markers/{}", marker.id))
        .unwrap();
    admin.delete(&format!("/v1/selects/{}", reel.id)).unwrap();
}

/// Offline root CA -> online intermediate CA -> issued server/client certs & CSR enrollment
/// must all authenticate cleanly over mTLS when the trust store contains ONLY `root-ca.pem`.
#[test]
fn intermediate_ca_mtls_and_csr_enrollment_verify_against_offline_root() {
    let dir = tempfile::tempdir().unwrap();
    let root_pki = dir.path().join("root-ca");
    let inter_pki = dir.path().join("inter-ca");
    let certs = dir.path().join("certs");
    std::fs::create_dir_all(&certs).unwrap();

    pki::init(&root_pki, "offline-root").unwrap();
    pki::init_intermediate(&root_pki, "s0-online", &inter_pki).unwrap();

    // Server + admin certs issued by the intermediate CA (offline root key untouched after init_intermediate).
    pki::issue(
        &inter_pki,
        None,
        "srv",
        &["127.0.0.1".into()],
        &certs.join("server"),
    )
    .unwrap();
    pki::issue(&inter_pki, Some(Role::Admin), "me", &[], &certs.join("me")).unwrap();
    pki::issue(
        &inter_pki,
        Some(Role::Agent),
        "macbook",
        &[],
        &certs.join("macbook"),
    )
    .unwrap();

    // Server trusts ONLY root-ca.pem, while holding intermediate ca.pem + ca.key for online enrollment.
    let cfg = Config {
        listen: "127.0.0.1:0".into(),
        root: dir.path().join("archive"),
        location: LocationCfg {
            id: "nas".into(),
            device: "nas".into(),
            domain: FailureDomain::Home,
            max_age_days: 7,
            store: "local".into(),
        },
        numcopies: 2,
        tls: Tls {
            ca: inter_pki.join("root-ca.pem"),
            ca_cert: Some(inter_pki.join("ca.pem")),
            ca_key: Some(inter_pki.join("ca.key")),
            cert: certs.join("server.pem"),
            key: certs.join("server.key"),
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
    let archive = tapelib_server::open_archive(&cfg).unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let thread = std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(tapelib_server::serve(cfg, archive, tx, async {
                let _ = stop_rx.await;
            }))
            .unwrap();
    });
    let addr = rx.blocking_recv().unwrap();
    let url = format!("https://{addr}");

    // 1. Pre-issued intermediate client cert authenticates against offline-root trust store.
    let mac = Client::new(
        &url,
        &inter_pki.join("root-ca.pem"),
        &certs.join("macbook.pem"),
        &certs.join("macbook.key"),
    )
    .unwrap();
    assert!(mac.health().unwrap().read_only.is_none());

    // 2. Online CSR enrollment signs with the intermediate CA (offline root key untouched!),
    //    and the enrolled client authenticates cleanly against the offline root trust store!
    let admin = Client::new(
        &url,
        &inter_pki.join("root-ca.pem"),
        &certs.join("me.pem"),
        &certs.join("me.key"),
    )
    .unwrap();
    let tok: tapelib_api::enroll::CreateTokenResp = admin
        .post_json(
            "/v1/enroll/tokens",
            &tapelib_api::enroll::CreateTokenReq {
                role: Role::Worker,
                name: "g0-inter".into(),
                server: url.clone(),
                enroll_url: None,
                ttl_secs: Some(300),
            },
        )
        .unwrap();
    let enrolled_dir = dir.path().join("enrolled");
    let enrolled = tapelib_api::enroll::redeem_to_dir(&tok.uri, &enrolled_dir).unwrap();
    let enrolled_client = Client::new(
        &url,
        &inter_pki.join("root-ca.pem"),
        &enrolled.tls_dir.join(format!("{}.pem", enrolled.name)),
        &enrolled.tls_dir.join(format!("{}.key", enrolled.name)),
    )
    .unwrap();
    assert!(enrolled_client.health().unwrap().read_only.is_none());

    let _ = stop_tx.send(());
    let _ = thread.join();
}

/// Typed `POST /v1/reclaim`, delayed `Method::Full` post-retirement refusal, and generation
/// monotonicity (`409 stale-verification`) over live mTLS.
#[test]
fn typed_reclaim_post_retirement_and_generation_order_enforced_over_api() {
    let dir = tempfile::tempdir().unwrap();
    let pki = pki_dir(dir.path());
    let s = start(dir.path(), &pki);
    let mut agent = client(&pki, "laptop", &s);
    let verifier = client(&pki, "replica", &s);

    let card_dir = dir.path().join("card");
    let src = card(&card_dir);
    let sealed = tapelib_ingest::ingest(
        &mut [&mut agent as &mut dyn Target],
        &src,
        &AgentClock {
            agent: "laptop".into(),
            ..Default::default()
        },
    )
    .unwrap()
    .remove(0);
    let cid = ContentId::of(b"clip one");

    // Verify replica (gen 000001) + laptop/travel so we have 3 copies (SafeToFormat without laptop).
    let travel_copy_id = tapelib_core::id::CopyId::new(jiff::Timestamp::now());
    verifier
        .report_verification(&Verification {
            location: "replica".into(),
            method: Method::Full,
            ok: vec![cid],
            failed: vec![],
            tool: "tapelib-verifier".into(),
            uncached: true,
            copy_id: None,
            generation: Some("000001".into()),
        })
        .unwrap();
    agent
        .report_verification(&Verification {
            location: "laptop/travel".into(),
            method: Method::Full,
            ok: vec![cid],
            failed: vec![],
            tool: "tapelib-agent".into(),
            uncached: true,
            copy_id: Some(travel_copy_id),
            generation: None,
        })
        .unwrap();

    // Typed `POST /v1/reclaim` authorizes retiring laptop/travel (nas + replica remain >= SafeToFormat).
    let auth_id = tapelib_core::id::CopyId::new(jiff::Timestamp::now());
    let dec = agent
        .try_reclaim(&tapelib_core::wire::ReclaimBody {
            location: "laptop/travel".into(),
            contents: vec![cid],
            authorization_id: Some(auth_id),
            reason: "reclaim".into(),
            tool: "tapelib-agent".into(),
        })
        .unwrap()
        .expect("reclaim should be authorized with replica present");
    assert_eq!(dec.authorization_id, auth_id);
    assert!(!dec.already_retired);
    assert_eq!(dec.retired.len(), 1);
    assert_eq!(dec.retired[0].copy_id, travel_copy_id);

    // Delayed `Method::Full` without copy_id MUST be refused with 409 copy-retired!
    let err = agent
        .report_verification(&Verification {
            location: "laptop/travel".into(),
            method: Method::Full,
            ok: vec![cid],
            failed: vec![],
            tool: "tapelib-agent".into(),
            uncached: true,
            copy_id: None,
            generation: None,
        })
        .unwrap_err();
    assert!(
        err.to_string().contains("copy-retired") || err.to_string().contains("409"),
        "expected copy-retired 409, got {err}"
    );

    // Replica generation 000002 fails -> delayed gen 000001 ok MUST be refused with 409 stale-verification!
    verifier
        .report_verification(&Verification {
            location: "replica".into(),
            method: Method::Full,
            ok: vec![],
            failed: vec![cid],
            tool: "tapelib-verifier".into(),
            uncached: true,
            copy_id: None,
            generation: Some("000002".into()),
        })
        .unwrap();
    let stale_err = verifier
        .report_verification(&Verification {
            location: "replica".into(),
            method: Method::Full,
            ok: vec![cid],
            failed: vec![],
            tool: "tapelib-verifier".into(),
            uncached: true,
            copy_id: None,
            generation: Some("000001".into()),
        })
        .unwrap_err();
    assert!(
        stale_err.to_string().contains("stale-verification")
            || stale_err.to_string().contains("409"),
        "expected stale-verification 409, got {stale_err}"
    );
    let st = agent.status(sealed.ingest).unwrap();
    assert_eq!(st.level, Some(Level::Ingested));
}
