//! A carrier that fails mid-copy (yanked card, dropped link) is retried as the same ingest:
//! the upload continues at the bytes the server has, and no second ingest is begun.
#![allow(clippy::unwrap_used)]

use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tapelib_agent::Agent;
use tapelib_agent::config::{Config, Server};
use tapelib_api::{Client, Role, pki};
use tapelib_core::ingest::CarrierFacts;
use tapelib_core::protection::FailureDomain;
use tapelib_io::UncachedRead;
use tapelib_ports::{Source, Walk};
use tapelib_server::config::{Config as ServerCfg, Fixity, LocationCfg, Tls};
use tapelib_source_folder::FolderSource;

const BIG: usize = 3 << 20;

/// A card whose big file breaks off after 1 MiB on the first read, like a card pulled out.
struct Yanked {
    inner: FolderSource,
    armed: AtomicBool,
    removed: Arc<AtomicBool>,
}

struct Breaks<R> {
    inner: R,
    left: usize,
    removed: Arc<AtomicBool>,
}

impl<R: Read> Read for Breaks<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            self.removed.store(true, Ordering::SeqCst);
            return Err(io::Error::other("card removed"));
        }
        let n = buf.len().min(self.left);
        let n = self.inner.read(&mut buf[..n])?;
        self.left -= n;
        Ok(n)
    }
}

impl Source for Yanked {
    fn kind(&self) -> &str {
        self.inner.kind()
    }
    fn facts(&self) -> CarrierFacts {
        self.inner.facts()
    }
    fn read_only(&self) -> bool {
        self.inner.read_only()
    }
    fn present(&self) -> bool {
        !self.removed.load(Ordering::SeqCst) && self.inner.present()
    }
    fn walk(&self) -> io::Result<Walk> {
        self.inner.walk()
    }
    fn open(&self, path: &[u8]) -> io::Result<Box<dyn Read + Send>> {
        let r = self.inner.open(path)?;
        if path.ends_with(b".MP4") && self.armed.swap(false, Ordering::SeqCst) {
            return Ok(Box::new(Breaks {
                inner: r,
                left: 1 << 20,
                removed: self.removed.clone(),
            }));
        }
        Ok(r)
    }
    fn reread_uncached(&self, path: &[u8]) -> io::Result<UncachedRead> {
        self.inner.reread_uncached(path)
    }
}

fn card(dir: &Path) -> FolderSource {
    let big: Vec<u8> = (0..BIG)
        .map(|i| u8::try_from(i * 7 % 251).unwrap())
        .collect();
    for (p, b) in [
        ("DCIM/100/C0001.MP4", big),
        ("DCIM/100/C0001.XML", b"<x/>".to_vec()),
    ] {
        let f = dir.join(p);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, b).unwrap();
    }
    FolderSource::new(dir, "card").assume_read_only()
}

#[test]
fn a_card_that_breaks_off_resumes_the_same_ingest() {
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
    pki::issue(&p, Some(Role::Admin), "me", &[], &p.join("me")).unwrap();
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
    let agent = Agent::new(Config {
        name: "laptop".into(),
        state_dir: t.path().join("agent-state"),
        server: Some(Server {
            url: format!("https://127.0.0.1:{port}"),
            ca: p.join("ca.pem"),
            cert: p.join("laptop.pem"),
            key: p.join("laptop.key"),
        }),
        travel: vec![],
        numcopies: 2,
        send: None,
    });
    let admin = Client::new(
        &format!("https://127.0.0.1:{port}"),
        &p.join("ca.pem"),
        &p.join("me.pem"),
        &p.join("me.key"),
    )
    .unwrap();
    admin.health().unwrap();

    let src = Yanked {
        inner: card(&t.path().join("card")),
        armed: AtomicBool::new(true),
        removed: Arc::new(AtomicBool::new(false)),
    };
    let err = agent.ingest(&src).unwrap_err();
    assert!(err.to_string().contains("source removed"), "{err}");
    let ingests = admin.ingests().unwrap();
    assert_eq!(ingests.len(), 1);
    let id = ingests[0].id.clone();
    assert_ne!(ingests[0].state, "sealed");

    // Put back in: the same ingest continues and seals.
    src.removed.store(false, Ordering::SeqCst);
    let o = agent.ingest(&src).unwrap();
    assert_eq!(o.ingests, vec![id]);
    let ingests = admin.ingests().unwrap();
    assert_eq!(ingests.len(), 1, "no second ingest: {ingests:?}");
    assert_eq!(ingests[0].state, "sealed");
    let inflight = std::fs::read_to_string(t.path().join("agent-state/inflight.json")).unwrap();
    assert_eq!(inflight.trim(), "{}");

    let _ = stop.send(());
    th.join().unwrap();
}
