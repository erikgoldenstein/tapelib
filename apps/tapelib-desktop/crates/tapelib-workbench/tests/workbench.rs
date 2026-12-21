#![allow(clippy::unwrap_used)]

use std::sync::{Arc, RwLock};

use tapelib_ports::Source as _;
use tapelib_workbench::config::DesktopConfig;
use tapelib_workbench::ingest::LocalSelectionSource;
use tapelib_workbench::proxy::list_local_proxies;
use tapelib_workbench::session::parse_metrics;

#[test]
fn parses_prometheus_metrics() {
    let text = r#"
# HELP tapelib_contents Total sealed originals
tapelib_contents 3
tapelib_contents_by_level{level="Ingested"} 2
tapelib_contents_by_level{level="SafeToFormat"} 1
tapelib_location_current_contents{location="s0"} 3
tapelib_location_failed_contents{location="s0"} 0
tapelib_location_oldest_verification_seconds{location="s0"} 180
tapelib_pool_fill_ratio 0.12
tapelib_read_only 0
tapelib_open_ingests 1
tapelib_render_jobs 2
"#;
    let m = parse_metrics(text);
    assert_eq!(m.contents, 3);
    assert_eq!(m.by_level.get("Ingested"), Some(&2));
    assert_eq!(m.by_level.get("SafeToFormat"), Some(&1));
    assert_eq!(m.locations.len(), 1);
    assert_eq!(m.locations[0].id, "s0");
    assert_eq!(m.locations[0].current, 3);
    assert_eq!(m.open_ingests, 1);
    assert_eq!(m.render_jobs, 2);
    assert!(!m.read_only);
}

#[test]
fn local_selection_source_walks_files_and_folders() {
    let tmp = tempfile::tempdir().unwrap();
    let sub = tmp.path().join("CardA");
    std::fs::create_dir_all(sub.join("DCIM")).unwrap();
    let f1 = sub.join("DCIM/C0001.MP4");
    let f2 = tmp.path().join("loose.mov");
    std::fs::write(&f1, b"clip-one").unwrap();
    std::fs::write(&f2, b"clip-two-bytes").unwrap();

    let src = LocalSelectionSource::from_paths(&[sub, f2], Some("shoot-1".into()), true).unwrap();
    let w = src.walk().unwrap();
    assert_eq!(w.files.len(), 2);
    let paths: Vec<String> = w
        .files
        .iter()
        .map(|f| String::from_utf8_lossy(&f.path).into_owned())
        .collect();
    assert!(paths.contains(&"CardA/DCIM/C0001.MP4".to_owned()));
    assert!(paths.contains(&"loose.mov".to_owned()));

    // Uncached re-read works on every selected entry.
    let r = src.reread_uncached(b"loose.mov").unwrap();
    assert_eq!(r.digests.id.size, 14);
}

#[test]
fn local_proxies_lists_tagged_files() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("C0001__vl-0123456789abcdef.mov"), b"proxy").unwrap();
    std::fs::write(tmp.path().join("unrelated.txt"), b"ignore").unwrap();
    let items = list_local_proxies(tmp.path());
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].file_name, "C0001__vl-0123456789abcdef.mov");
    assert_eq!(items[0].bytes, 5);
}

#[test]
fn nle_bridge_starts_writes_discovery_and_enforces_bearer_token() {
    let cfg = Arc::new(RwLock::new(DesktopConfig {
        bridge_tcp_port: Some(0),
        ..DesktopConfig::default()
    }));
    let handle = tapelib_workbench::bridge::start(cfg).unwrap();
    assert!(handle.discovery.unix_socket.exists());
    assert!(handle.discovery_path.exists());
    let http_url = handle.discovery.http_url.as_ref().unwrap();

    // Unauthenticated request must be rejected.
    let no_auth = std::process::Command::new("curl")
        .args([
            "-s",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            &format!("{http_url}/v1/status"),
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&no_auth.stdout), "401");

    // Authenticated request succeeds with bridge status JSON.
    let authed = std::process::Command::new("curl")
        .args([
            "-s",
            "-H",
            &format!("Authorization: Bearer {}", handle.discovery.token),
            &format!("{http_url}/v1/status"),
        ])
        .output()
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&authed.stdout).unwrap();
    assert_eq!(body["bridge_version"], 1);
}
