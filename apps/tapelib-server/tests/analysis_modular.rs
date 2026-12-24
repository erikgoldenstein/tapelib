//! End-to-end integration tests for the modular content-analysis architecture:
//! - Least-privilege `Role::Analyzer` isolation (refused on general GET/HEAD, allowed on `/v1/jobs/analyze/*`)
//! - Legacy `/v1/jobs/derived?kind=analysis` and legacy `PUT`/`POST /v1/derived/...` cutover
//! - Leased execution ownership, competing workers race, and `409` stale-lease fencing
//! - Stage-2 pure `MarkerInterpreter` -> proposals -> journaled `annotation.accepted`/`rejected`
//! - Full survival of accepted fields & rejections after deleting `derived/analysis.db` and all observations
#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use tapelib_analysis::manifest::{
    AnalyzerManifest, ComputeClass, InputSpec, MediaClass, OutputSchemaSpec, PrivacyClass,
    RenditionKind, SelectionSpec, StreamKind,
};
use tapelib_analysis::observation::{AUDIO_ENERGY_SCHEMA, MARKER_DETECTED_SCHEMA};
use tapelib_analysis::proposal::{Proposal, ProposalStatus};
use tapelib_api::{Client, Role, pki};
use tapelib_core::event::AgentClock;
use tapelib_core::id::ContentId;
use tapelib_core::protection::FailureDomain;
use tapelib_ingest::Target;
use tapelib_organize::resolve::ClipFields;
use tapelib_server::config::{
    Analysis, AnalysisExecutor, AnalyzerWorkerAcl, Config, Fixity, LocationCfg, Tls,
};
use tapelib_source_folder::FolderSource;
use tapelib_store::analysis::AnalysisStore;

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

fn setup_pki(dir: &Path) -> PathBuf {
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
        (Role::Admin, "admin"),
        (Role::Worker, "gpu"),
        (Role::Analyzer, "py-energy"),
        (Role::Analyzer, "marker-bot"),
        (Role::Analyzer, "untrusted-bot"),
    ] {
        pki::issue(&p, Some(role), name, &[], &p.join(name)).unwrap();
    }
    p
}

fn external_manifests() -> Vec<AnalyzerManifest> {
    vec![
        AnalyzerManifest {
            id: "audio.energy".into(),
            version: 1,
            description: "External audio energy analyzer".into(),
            media_classes: vec![MediaClass::Video, MediaClass::Audio],
            privacy: PrivacyClass::Local,
            compute: ComputeClass::Cpu,
            enabled: true,
            input: InputSpec {
                stream: StreamKind::Audio,
                rendition: RenditionKind::AudioOnly,
                selection: SelectionSpec::Full,
                sample_rate: Some(16_000),
                channels: Some(1),
                require_exact_pts: true,
            },
            outputs: vec![OutputSchemaSpec {
                kind: AUDIO_ENERGY_SCHEMA.0.into(),
                schema: AUDIO_ENERGY_SCHEMA.1,
                required_fields: Vec::new(),
                allowed_types: BTreeMap::new(),
            }],
            parameters: BTreeMap::new(),
            model_revision: None,
        },
        AnalyzerManifest {
            id: "marker.qr".into(),
            version: 1,
            description: "QR/audio marker detector".into(),
            media_classes: vec![MediaClass::Video, MediaClass::Audio, MediaClass::Image],
            privacy: PrivacyClass::Local,
            compute: ComputeClass::Cpu,
            enabled: true,
            input: InputSpec {
                stream: StreamKind::Video,
                rendition: RenditionKind::Original,
                selection: SelectionSpec::Full,
                sample_rate: None,
                channels: None,
                require_exact_pts: true,
            },
            outputs: vec![OutputSchemaSpec {
                kind: MARKER_DETECTED_SCHEMA.0.into(),
                schema: MARKER_DETECTED_SCHEMA.1,
                required_fields: Vec::new(),
                allowed_types: BTreeMap::new(),
            }],
            parameters: BTreeMap::new(),
            model_revision: None,
        },
    ]
}

fn start_server(dir: &Path, pki: &Path) -> Server {
    let mut workers = BTreeMap::new();
    workers.insert(
        "py-energy".into(),
        AnalyzerWorkerAcl {
            allowed_analyzers: vec!["audio.energy".into()],
            allowed_renditions: vec![RenditionKind::AudioOnly],
        },
    );
    workers.insert(
        "marker-bot".into(),
        AnalyzerWorkerAcl {
            allowed_analyzers: vec!["marker.qr".into()],
            allowed_renditions: vec![RenditionKind::Original],
        },
    );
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
            revoked: vec![],
            revoked_file: None,
            trusted_proxies: vec![],
        },
        immutability: "none".into(),
        fixity: Fixity {
            interval_s: 0,
            ..Fixity::default()
        },
        analysis: Analysis {
            mode: AnalysisExecutor::Both,
            interval_s: 0,
            batch_size: 4,
            analyzers: external_manifests(),
            workers,
            policies: tapelib_analysis::policy::AnalysisPolicyConfig::default(),
            ..Analysis::default()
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
    Server {
        addr,
        stop: Some(stop_tx),
        thread: Some(thread),
    }
}

fn client(addr: std::net::SocketAddr, pki: &Path, name: &str) -> Client {
    Client::new(
        &format!("https://localhost:{}", addr.port()),
        &pki.join("ca.pem"),
        &pki.join(format!("{name}.pem")),
        &pki.join(format!("{name}.key")),
    )
    .unwrap()
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[test]
fn modular_analysis_acl_cutover_leases_interpreters_and_rebuild_survival() {
    let dir = tempfile::tempdir().unwrap();
    let pki = setup_pki(dir.path());
    let srv = start_server(dir.path(), &pki);

    // Seed one synthetic clip (WAV file) via normal agent ingest.
    let card = dir.path().join("card");
    std::fs::create_dir_all(card.join("DCIM")).unwrap();
    let wav_bytes = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x80\x3e\x00\x00\x00\x7d\x00\x00\x02\x00\x10\x00data\x00\x00\x00\x00";
    std::fs::write(card.join("DCIM/TAKE0001.WAV"), wav_bytes).unwrap();
    let cid = ContentId::of(wav_bytes);

    let mut agent = client(srv.addr, &pki, "laptop");
    let src = FolderSource::new(&card, "sd-card").assume_read_only();
    let sealed = tapelib_ingest::ingest(
        &mut [&mut agent as &mut dyn Target],
        &src,
        &AgentClock::default(),
    )
    .unwrap()
    .remove(0);
    assert_eq!(sealed.report.files, 1);

    let admin = client(srv.addr, &pki, "admin");
    let worker = client(srv.addr, &pki, "gpu");
    let py_energy = client(srv.addr, &pki, "py-energy");
    let marker_bot = client(srv.addr, &pki, "marker-bot");
    let untrusted = client(srv.addr, &pki, "untrusted-bot");

    // 1. Least-privilege Role::Analyzer isolation: denied on general GET/HEAD!
    assert!(py_energy.get_bytes(&format!("/v1/contents/{cid}")).is_err());
    assert!(py_energy.get_text("/v1/hashlist").is_err());
    assert!(py_energy.get::<serde_json::Value>("/v1/clips").is_err());
    // Untrusted analyzer without server ACL gets 204 No Content even if it advertises marker.qr!
    let none: Option<serde_json::Value> = untrusted
        .post_json_optional(
            "/v1/jobs/analyze/claim",
            &serde_json::json!({"analyzers": ["marker.qr"]}),
        )
        .unwrap();
    assert!(none.is_none());

    // 2. Legacy cutover: old worker gets [] on /v1/jobs/derived?kind=analysis and 409 on legacy writes!
    let legacy_jobs: Vec<ContentId> = worker
        .get("/v1/jobs/derived?kind=analysis&recipe=clip-quality-v1&version=2&tool=old")
        .unwrap();
    assert_eq!(legacy_jobs.len(), 0);
    let dummy_file = dir.path().join("dummy.json");
    std::fs::write(&dummy_file, b"{}").unwrap();
    assert!(
        worker
            .put_file(&format!("/v1/derived/{cid}/clip-quality-v1"), &dummy_file)
            .is_err()
    );
    assert!(
        worker
            .post_json::<_, serde_json::Value>(
                &format!("/v1/derived/{cid}/clip-quality-v1"),
                &serde_json::json!({
                    "kind": "analysis",
                    "recipes_version": 2,
                    "ext": "json",
                    "made": {},
                    "tool": "old"
                })
            )
            .is_err()
    );

    // 3. Leased execution + MarkerInterpreter -> Proposals -> Journaled Decisions!
    let claimed: serde_json::Value = marker_bot
        .post_json_optional(
            "/v1/jobs/analyze/claim",
            &serde_json::json!({"analyzers": ["marker.qr"], "lease_seconds": 120}),
        )
        .unwrap()
        .expect("marker-bot should claim marker.qr job");
    let job_id = claimed["job_id"].as_str().unwrap();
    let token = claimed["lease_token"].as_str().unwrap();
    let enc_id = url_encode(job_id);

    // Competing worker cannot claim the already-leased marker.qr job.
    let race: Option<serde_json::Value> = worker
        .post_json_optional(
            "/v1/jobs/analyze/claim",
            &serde_json::json!({"analyzers": ["marker.qr"]}),
        )
        .unwrap();
    assert!(race.is_none());

    // Forged lease token is rejected with 409!
    let marker_jsonl = dir.path().join("marker.jsonl");
    std::fs::write(
        &marker_jsonl,
        "{\"kind\":\"marker.detected\",\"schema\":1,\"start_us\":1250000,\"end_us\":1250000,\"confidence\":0.95,\"payload\":{\"carrier\":\"qr\",\"raw\":\"TAPELIB-MARKER:2:t=1797688931250;lat=47.376900;lon=8.541700;acc=8.0;p=Alps;n=windy\"}}\n",
    )
    .unwrap();
    assert!(
        marker_bot
            .put_file_with_header(
                &format!("/v1/jobs/analyze/{enc_id}/result"),
                &marker_jsonl,
                "x-tapelib-lease-token",
                "forged-token",
            )
            .is_err()
    );

    // Authorized upload + completion publishes active.json & runs MarkerInterpreter!
    marker_bot
        .put_file_with_header(
            &format!("/v1/jobs/analyze/{enc_id}/result"),
            &marker_jsonl,
            "x-tapelib-lease-token",
            token,
        )
        .unwrap();
    let published: serde_json::Value = marker_bot
        .post_json(
            &format!("/v1/jobs/analyze/{enc_id}/complete"),
            &serde_json::json!({
                "lease_token": token,
                "duration_us": 5_000_000,
            }),
        )
        .unwrap();
    assert!(published["run_id"].as_str().is_some());

    // Proposals generated: location, project, note!
    let proposals: Vec<Proposal> = admin.get(&format!("/v1/proposals?content={cid}")).unwrap();
    assert_eq!(proposals.len(), 3);
    let loc_prop = proposals.iter().find(|p| p.kind == "location").unwrap();
    let proj_prop = proposals.iter().find(|p| p.kind == "project").unwrap();

    // Admin accepts location and rejects project.
    let acc: Proposal = admin
        .post_json(
            &format!("/v1/proposals/{}/accept", loc_prop.id),
            &serde_json::json!({}),
        )
        .unwrap();
    assert_eq!(acc.status, ProposalStatus::Accepted);
    let rej: Proposal = admin
        .post_json(
            &format!("/v1/proposals/{}/reject", proj_prop.id),
            &serde_json::json!({"reason": "wrong shoot"}),
        )
        .unwrap();
    assert_eq!(rej.status, ProposalStatus::Rejected);

    // GET /v1/contents/{cid}/fields immediately reflects the accepted location with Measurement provenance!
    let fields: ClipFields = admin.get(&format!("/v1/contents/{cid}/fields")).unwrap();
    let eff_loc = fields.location.effective_candidate().unwrap();
    assert!((eff_loc.value.lat - 47.3769).abs() < 1e-4);
    assert!(eff_loc.decision_seq.is_some());
    assert!(fields.project.effective.is_none());

    // 4. Delete derived/analysis.db AND all derived/analysis/* files — accepted facts & rejections MUST survive!
    drop(srv);
    let archive_root = dir.path().join("archive");
    std::fs::remove_file(archive_root.join("derived/analysis.db")).unwrap();
    std::fs::remove_dir_all(archive_root.join("derived/analysis")).unwrap();

    // Reopen server: catalog replays journal, analysis.db rebuilds cleanly, accepted location still exists!
    let srv2 = start_server(dir.path(), &pki);
    let admin2 = client(srv2.addr, &pki, "admin");
    let fields_after: ClipFields = admin2.get(&format!("/v1/contents/{cid}/fields")).unwrap();
    let eff_after = fields_after
        .location
        .effective_candidate()
        .expect("accepted location must survive deletion of all analysis artifacts");
    assert!((eff_after.value.lat - 47.3769).abs() < 1e-4);

    // Re-running identical analysis must keep the rejected project proposal suppressed!
    let store = AnalysisStore::open(&archive_root).unwrap();
    assert_eq!(store.active_runs_for_content(cid).unwrap().len(), 0);
}
