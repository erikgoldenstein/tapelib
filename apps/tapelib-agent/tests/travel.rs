//! J2 in process: a trip without home, two travel stores, sync home, replica, reclaim.
#![allow(clippy::unwrap_used)]

use std::path::Path;

use tapelib_agent::Agent;
use tapelib_agent::config::{Config, Server, TravelStore};
use tapelib_api::{Client, Role, pki};
use tapelib_core::event::{Method, Verification};
use tapelib_core::protection::{FailureDomain, Level};
use tapelib_server::config::{Config as ServerCfg, Fixity, LocationCfg, Tls};
use tapelib_source_folder::FolderSource;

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
            url: format!("https://127.0.0.1:{port}"),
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
        &["localhost".into(), "127.0.0.1".into()],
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
    let card1 = card(&t.path().join("card1"), 1);
    let o1 = trip.ingest(&card1).unwrap();
    assert_eq!((o1.mode.as_str(), o1.level), ("travel", Level::TravelSafe));
    let o2 = trip.ingest(&card(&t.path().join("card2"), 2)).unwrap();
    assert_eq!(o2.sealed_at.len(), 2);
    // The same card plugged in again: a second ingest per store that refers to the first's
    // contents (reclaim must take it first, or nothing is reclaimed).
    let again = trip.ingest(&card1).unwrap();
    assert_eq!((again.new_files, again.sealed_at.len()), (0, 2));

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
    let archive = tapelib_server::open_archive(&cfg).unwrap();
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
    let home = Agent::new(agent_cfg(t.path(), port));
    let synced = home.sync().unwrap();
    assert_eq!(synced.len(), 2, "both cards went home, card 1 once");
    assert!(home.sync().unwrap().is_empty(), "sync is idempotent");

    // The travel copies count at home: the NAS + the laptop = SafeToFormat already.
    let c = Client::new(
        &format!("https://127.0.0.1:{port}"),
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
                tapelib_core::id::ContentId::of(&vec![n; 100_000]),
                tapelib_core::id::ContentId::of(&[b'x', n]),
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
        copy_id: None,
        generation: None,
    })
    .unwrap();
    let reclaimed = home.reclaim().unwrap();
    assert_eq!(
        reclaimed.len(),
        6,
        "three ingests in two stores: {reclaimed:?}"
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

fn open_store(t: &TravelStore) -> tapelib_store::Archive {
    tapelib_store::Archive::open(
        tapelib_store::Config {
            root: t.root.clone(),
            location: tapelib_core::protection::Location {
                id: t.id.clone(),
                device: t.device.clone(),
                domain: FailureDomain::Travel,
                max_age: jiff::SignedDuration::from_hours(24 * t.max_age_days),
            },
            store_kind: "travel".into(),
            actor: "test".into(),
            policy: tapelib_core::protection::Policy { numcopies: 2 },
        },
        Box::new(tapelib_ports::NoImmutability),
        std::sync::Arc::new(tapelib_ports::SystemClock),
    )
    .unwrap()
}

/// The SSD pulled mid-upload leaves an open ingest with staged bytes on it. The next ingest of
/// the same card resumes it there instead of leaving it (and its staging) behind for good.
#[test]
fn a_travel_ingest_cut_short_is_resumed_not_left_behind() {
    let t = tempfile::tempdir().unwrap();
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let ssd = agent_cfg(t.path(), dead_port).travel[1].clone();
    let src = card(&t.path().join("card1"), 1);
    {
        let mut a = open_store(&ssd);
        a.failpoints.arm("receive.before_rename");
        let r = tapelib_ingest::ingest(
            &mut [&mut a as &mut dyn tapelib_ingest::Target],
            &src,
            &tapelib_core::event::AgentClock::default(),
        );
        assert!(r.is_err());
        assert_eq!(a.open_ingests().len(), 1, "the cut-short ingest stays open");
    }
    let o = Agent::new(agent_cfg(t.path(), dead_port))
        .ingest(&src)
        .unwrap();
    assert_eq!(
        (o.level, o.sealed_at.len()),
        (Level::TravelSafe, 2),
        "{o:?}"
    );
    let a = open_store(&ssd);
    assert!(a.open_ingests().is_empty(), "{:?}", a.open_ingests());
    let sealed = a
        .catalog()
        .ingests()
        .unwrap()
        .into_iter()
        .filter(|r| r.state == "sealed")
        .count();
    assert_eq!(sealed, 1, "resumed, not a second ingest beside an orphan");
    let staged = std::fs::read_dir(ssd.root.join("staging/objects")).map_or(0, Iterator::count);
    assert_eq!(staged, 0, "no staged bytes left behind");
}

/// Regression test: without a replica, reclaiming travel stores MUST NEVER drop any ingest below
/// `SafeToFormat` (down to a single copy on the NAS).
#[test]
fn reclaim_refuses_to_leave_only_one_copy_without_replica() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("pki");
    pki::init(&p, "test").unwrap();
    pki::issue(
        &p,
        None,
        "localhost",
        &["localhost".into(), "127.0.0.1".into()],
        &p.join("server"),
    )
    .unwrap();
    pki::issue(&p, Some(Role::Agent), "laptop", &[], &p.join("laptop")).unwrap();
    pki::issue(&p, Some(Role::Verifier), "replica", &[], &p.join("replica")).unwrap();

    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let trip = Agent::new(agent_cfg(t.path(), dead_port));
    let card1 = card(&t.path().join("card1"), 1);
    trip.ingest(&card1).unwrap();
    trip.ingest(&card(&t.path().join("card2"), 2)).unwrap();
    trip.ingest(&card1).unwrap();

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
        locations: vec![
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
    let archive = tapelib_server::open_archive(&cfg).unwrap();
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
    let home = Agent::new(agent_cfg(t.path(), port));
    home.sync().unwrap();

    let c = Client::new(
        &format!("https://127.0.0.1:{port}"),
        &p.join("ca.pem"),
        &p.join("replica.pem"),
        &p.join("replica.key"),
    )
    .unwrap();
    assert!(
        c.ingests()
            .unwrap()
            .iter()
            .all(|s| s.level == Some(Level::SafeToFormat)),
        "NAS + travel stores = SafeToFormat"
    );

    // Reclaim without any replica: at most the redundant first travel copy (laptop/disk) may go;
    // the second travel copy (laptop/ssd) MUST be kept so both cards remain SafeToFormat (2 copies).
    let reclaimed = home.reclaim().unwrap();
    assert_eq!(
        reclaimed.len(),
        3,
        "only the redundant travel store may be reclaimed: {reclaimed:?}"
    );
    let after = c.ingests().unwrap();
    assert!(
        after.iter().all(|s| s.level == Some(Level::SafeToFormat)),
        "cards must stay SafeToFormat after reclaim without replica: {after:?}"
    );
    assert!(
        std::fs::read_dir(t.path().join("travel-ssd/originals/ingests"))
            .unwrap()
            .any(|_| true),
        "travel-ssd must keep its sealed copies as the second copy"
    );
    // A second reclaim removes nothing.
    assert_eq!(home.reclaim().unwrap(), Vec::<String>::new());

    let _ = stop.send(());
    th.join().unwrap();
}

fn remove_mp4s(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                remove_mp4s(&path);
            } else if path
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("MP4"))
            {
                let mut file_perms = std::fs::metadata(&path).unwrap().permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                file_perms.set_readonly(false);
                let _ = std::fs::set_permissions(&path, file_perms);
                if let Some(parent) = path.parent() {
                    let mut dir_perms = std::fs::metadata(parent).unwrap().permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    dir_perms.set_readonly(false);
                    let _ = std::fs::set_permissions(parent, dir_perms);
                }
                std::fs::remove_file(&path).unwrap();
            }
        }
    }
}

/// Regression test: if travel files are deleted/corrupted on disk, `sync()` MUST NOT vouch for
/// them with fresh verifications; home must drop the missing travel copy.
#[test]
fn sync_does_not_vouch_for_deleted_travel_files() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("pki");
    pki::init(&p, "test").unwrap();
    pki::issue(
        &p,
        None,
        "localhost",
        &["localhost".into(), "127.0.0.1".into()],
        &p.join("server"),
    )
    .unwrap();
    pki::issue(&p, Some(Role::Agent), "laptop", &[], &p.join("laptop")).unwrap();
    pki::issue(&p, Some(Role::Verifier), "replica", &[], &p.join("replica")).unwrap();

    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let mut cfg_agent = agent_cfg(t.path(), dead_port);
    cfg_agent.travel.truncate(1); // single travel store (laptop/disk)
    cfg_agent.numcopies = 1;
    let trip = Agent::new(cfg_agent.clone());
    trip.ingest(&card(&t.path().join("card1"), 1)).unwrap();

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
        locations: vec![LocationCfg {
            id: "laptop/disk".into(),
            device: "laptop".into(),
            domain: FailureDomain::Travel,
            max_age_days: 30,
            store: "travel".into(),
        }],
    };
    let archive = tapelib_server::open_archive(&cfg).unwrap();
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
    cfg_agent.server.as_mut().unwrap().url = format!("https://127.0.0.1:{port}");
    let home = Agent::new(cfg_agent);
    home.sync().unwrap();

    let c = Client::new(
        &format!("https://127.0.0.1:{port}"),
        &p.join("ca.pem"),
        &p.join("replica.pem"),
        &p.join("replica.key"),
    )
    .unwrap();
    assert_eq!(c.ingests().unwrap()[0].level, Some(Level::SafeToFormat));

    // Delete the sealed travel original files on disk!
    remove_mp4s(&t.path().join("travel-disk/originals"));

    // Sync again: the agent must re-read disk, detect the missing file, report failure,
    // and home must drop the card from SafeToFormat to Ingested.
    home.sync().unwrap();
    let statuses = c.ingests().unwrap();
    assert_eq!(
        statuses[0].level,
        Some(Level::Ingested),
        "deleted travel file must drop card from SafeToFormat to Ingested: {statuses:?}"
    );

    let _ = stop.send(());
    th.join().unwrap();
}

/// Review 1 #1 (Critical): if a first travel store was already reclaimed locally before home
/// acknowledged its withdrawal (simulating a crash/disconnect mid-reclaim), a subsequent
/// `reclaim()` run MUST reconcile that pending withdrawal at home FIRST so it NEVER deletes
/// the second travel store and leaves only a single copy on the NAS.
#[test]
fn interrupted_reclaim_reconciles_home_before_second_travel_store() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("pki");
    pki::init(&p, "test").unwrap();
    pki::issue(
        &p,
        None,
        "localhost",
        &["localhost".into(), "127.0.0.1".into()],
        &p.join("server"),
    )
    .unwrap();
    pki::issue(&p, Some(Role::Agent), "laptop", &[], &p.join("laptop")).unwrap();
    pki::issue(&p, Some(Role::Verifier), "replica", &[], &p.join("replica")).unwrap();

    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let trip = Agent::new(agent_cfg(t.path(), dead_port));
    trip.ingest(&card(&t.path().join("card1"), 1)).unwrap();
    trip.ingest(&card(&t.path().join("card2"), 2)).unwrap();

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
        locations: vec![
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
    let archive = tapelib_server::open_archive(&cfg).unwrap();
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
    let home = Agent::new(agent_cfg(t.path(), port));
    home.sync().unwrap();

    // Simulate a crash right after locally reclaiming every ingest on `laptop/disk` BEFORE
    // home received the withdrawal notification (so home still thinks `laptop/disk` holds copies).
    {
        let disk_cfg = &agent_cfg(t.path(), port).travel[0];
        let mut disk_arch = open_store(disk_cfg);
        let mut rows: Vec<_> = disk_arch
            .catalog()
            .ingests()
            .unwrap()
            .into_iter()
            .filter(|r| r.state == "sealed")
            .collect();
        rows.sort_by(|a, b| b.id.cmp(&a.id));
        for r in rows {
            let id = r.id.parse().unwrap();
            disk_arch.reclaim(id, None, Level::SafeToFormat).unwrap();
        }
    }

    // Now run `reclaim()`: Pass 1 must reconcile `laptop/disk`'s unacknowledged withdrawals at
    // home FIRST, so `laptop/ssd` is NOT deleted (since NAS + `laptop/ssd` is the last 2 copies).
    let gone = home.reclaim().unwrap();
    assert!(
        gone.is_empty(),
        "reclaim must NOT delete laptop/ssd after reconciling unacknowledged laptop/disk reclaims: {gone:?}"
    );
    let ssd_arch = open_store(&agent_cfg(t.path(), port).travel[1]);
    let ssd_sealed = ssd_arch
        .catalog()
        .ingests()
        .unwrap()
        .into_iter()
        .filter(|r| r.state == "sealed")
        .count();
    assert_eq!(ssd_sealed, 2, "all laptop/ssd copies must be preserved");

    let c = Client::new(
        &format!("https://127.0.0.1:{port}"),
        &p.join("ca.pem"),
        &p.join("replica.pem"),
        &p.join("replica.key"),
    )
    .unwrap();
    for ing in c.ingests().unwrap() {
        assert_eq!(ing.level, Some(Level::SafeToFormat), "{ing:?}");
    }

    let _ = stop.send(());
    th.join().unwrap();
}
