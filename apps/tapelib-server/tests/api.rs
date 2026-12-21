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
            ca_key: None,
            cert: pki.join("server.pem"),
            key: pki.join("server.key"),
            revoked,
        },
        immutability: "none".into(),
        fixity: Fixity {
            interval_s: 0,
            ..Fixity::default()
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
                uncached: true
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
            ca_key: Some(pki.join("ca.key")),
            cert: pki.join("server.pem"),
            key: pki.join("server.key"),
            revoked: vec![],
        },
        immutability: "none".into(),
        fixity: Fixity {
            interval_s: 0,
            ..Fixity::default()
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
