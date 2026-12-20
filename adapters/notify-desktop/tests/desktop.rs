//! Against a real D-Bus daemon (dbus-daemon, tests only) with a stand-in notification server.
#![allow(clippy::unwrap_used, clippy::used_underscore_binding)] // the D-Bus signature names every argument

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;

use zbus::zvariant::OwnedValue;

struct Fake(mpsc::Sender<(String, String, u8, i32)>);

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Fake {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app_name: &str,
        _replaces_id: u32,
        _app_icon: &str,
        summary: &str,
        body: &str,
        _actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let urgency = hints
            .get("urgency")
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(9);
        let _ = self
            .0
            .send((summary.into(), body.into(), urgency, expire_timeout));
        7
    }
}

#[test]
fn notifications_reach_the_desktop_with_their_urgency() {
    let t = tempfile::tempdir().unwrap();
    let mut daemon = Command::new("dbus-daemon")
        .args(["--session", "--nofork", "--print-address=1"])
        .arg(format!(
            "--address=unix:path={}",
            t.path().join("bus").display()
        ))
        .stdout(Stdio::piped())
        .spawn()
        .expect("dbus-daemon");
    let mut addr = String::new();
    BufReader::new(daemon.stdout.take().unwrap())
        .read_line(&mut addr)
        .unwrap();
    let addr = addr.trim().to_owned();

    let (tx, rx) = mpsc::channel();
    let _server = zbus::blocking::connection::Builder::address(addr.as_str())
        .unwrap()
        .name("org.freedesktop.Notifications")
        .unwrap()
        .serve_at("/org/freedesktop/Notifications", Fake(tx))
        .unwrap()
        .build()
        .unwrap();

    let d = tapelib_notify_desktop::Desktop::at(&addr).unwrap();
    assert_eq!(
        d.send("Safe to format", "A001 has enough verified copies", false)
            .unwrap(),
        7
    );
    assert_eq!(
        rx.recv().unwrap(),
        (
            "Safe to format".into(),
            "A001 has enough verified copies".into(),
            1,
            -1
        )
    );
    d.send(
        "Ingest failed — do not format the card",
        "source removed",
        true,
    )
    .unwrap();
    let (s, _, urgency, expire) = rx.recv().unwrap();
    assert_eq!(
        (s.as_str(), urgency, expire),
        ("Ingest failed — do not format the card", 2, 0)
    );

    let _ = daemon.kill();
    let _ = daemon.wait();
}

#[test]
fn an_unreachable_bus_is_an_error() {
    let d = tapelib_notify_desktop::Desktop::at("unix:path=/nonexistent/bus");
    assert!(d.is_err());
}
