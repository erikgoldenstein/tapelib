//! J2 in process: a trip without home, two travel stores, sync home, replica, reclaim.
#![allow(clippy::unwrap_used)]

use std::path::Path;

use vidlib_agent::Agent;
use vidlib_agent::config::{Config, Server, TravelStore};
use vidlib_api::{Client, Role, pki};
use vidlib_core::event::{Method, Verification};
use vidlib_core::protection::{FailureDomain, Level};
use vidlib_server::config::{Config as ServerCfg, Fixity, LocationCfg, Tls};
use vidlib_source_folder::FolderSource;

fn card(dir: &Path, n: u8) -> FolderSource {
    for (p, b) in [
        (format!("DCIM/100/C{n:04}.MP4"), vec![n; 100_000]),
        (format!("DCIM/100/C{n:04}.XML"), vec![b'x', n]),
    ] {
        let f = dir.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, b).unwrap();
    }
    FolderSource::new(dir, "card").assume_read_only()
}

fn agent_cfg(t: &Path, port: u16) -> Config {
    Config {
        name: "laptop".into(),
        state_dir: t.join("agent-state"),
        server: Some(Server {
            url: format!("https://localhost:{port}"),
            ca: t.join("pki/ca.pem"),
            cert: t.join("pki/laptop.pem"),
            key: t.join("pki/laptop.key"),
        }),
        travel: vec![
            TravelStore {
                id: "laptop/disk".into(),
                device: "laptop".into(),
                root: t.join("travel-disk"),
                encryption: "none".into(),
                max_age_days: 30,
            },
            TravelStore {
                id: "laptop/ssd".into(),
                device: "ssd-1".into(),
                root: t.join("travel-ssd"),
                encryption: "none".into(),
                max_age_days: 30,
            },
        ],
        numcopies: 2,
        send: None,
    }
}

#[test]
fn travel_then_sync_then_reclaim() {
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
    pki::issue(&p, Some(Role::Agent), "laptop", &[], &p.join("laptop")).unwrap();
    pki::issue(&p, Some(Role::Verifier), "replica", &[], &p.join("replica")).unwrap();

    // A port nobody listens on: home is unreachable during the trip.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let trip = Agent::new(agent_cfg(t.path(), dead_port));
    let o1 = trip.ingest(&card(&t.path().join("card1"), 1)).unwrap();
    assert_eq!((o1.mode.as_str(), o1.level), ("travel", Level::TravelSafe));
    let o2 = trip.ingest(&card(&t.path().join("card2"), 2)).unwrap();
    assert_eq!(o2.sealed_at.len(), 2);

    // Home again.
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
            cert: p.join("server.pem"),
            key: p.join("server.key"),
            revoked: vec![],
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
                id: "laptop/disk".into(),
                device: "laptop".into(),
                domain: FailureDomain::Travel,
                max_age_days: 30,
                store: "travel".into(),
            },
            LocationCfg {
                id: "laptop/ssd".into(),
                device: "ssd-1".into(),
                domain: FailureDomain::Travel,
                max_age_days: 30,
                store: "travel".into(),
            },
        ],
    };
    let archive = vidlib_server::open_archive(&cfg).unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let th = std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(vidlib_server::serve(cfg, archive, tx, async {
                let _ = stop_rx.await;
            }))
            .unwrap();
    });
    let port = rx.blocking_recv().unwrap().port();
    let home = Agent::new(agent_cfg(t.path(), port));
    let synced = home.sync().unwrap();
    assert_eq!(synced.len(), 2, "both travel ingests went home");
    assert!(home.sync().unwrap().is_empty(), "sync is idempotent");

    // The travel copies count at home: the NAS + the laptop = SafeToFormat already.
    let c = Client::new(
        &format!("https://localhost:{port}"),
        &p.join("ca.pem"),
        &p.join("replica.pem"),
        &p.join("replica.key"),
    )
    .unwrap();
    let statuses = c.ingests().unwrap();
    assert!(
        statuses
            .iter()
            .all(|s| s.level == Some(Level::SafeToFormat)),
        "{statuses:?}"
    );

    // Replica verifies; reclaiming the travel stores keeps home at SafeToFormat.
    let ids: Vec<_> = (1u8..=2)
        .flat_map(|n| {
            [
                vidlib_core::id::ContentId::of(&vec![n; 100_000]),
                vidlib_core::id::ContentId::of(&[b'x', n]),
            ]
        })
        .collect();
    c.report_verification(&Verification {
        location: "replica".into(),
        method: Method::Full,
        ok: ids,
        failed: vec![],
        tool: "t".into(),
        uncached: true,
    })
    .unwrap();
    let reclaimed = home.reclaim().unwrap();
    assert_eq!(
        reclaimed.len(),
        4,
        "two ingests in two stores: {reclaimed:?}"
    );
    assert!(
        c.ingests()
            .unwrap()
            .iter()
            .all(|s| s.level == Some(Level::SafeToFormat))
    );
    assert!(
        !std::fs::read_dir(t.path().join("travel-disk/originals/ingests"))
            .unwrap()
            .any(|_| true)
    );

    let _ = stop.send(());
    th.join().unwrap();
}
