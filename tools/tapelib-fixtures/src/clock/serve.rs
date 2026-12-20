//! The clock page: `tapelib-fixtures clock serve`, then open it on a laptop or phone and point
//! each device at it. Time comes from this host (whose kernel NTP state is shown on the page);
//! the browser only estimates its offset to the host, NTP-style, and picks the QR to show.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use serde::Serialize;
use tiny_http::{Header, Response, Server};

use super::{SLOT_MS, payload, qr_modules};
use crate::sys;

const PAGE: &str = include_str!("page.html");
const MAX_BATCH: i64 = 100;

#[derive(Debug, Serialize)]
struct Now {
    unix_ms: i64,
    sync: Option<sys::ClockSync>,
}

#[derive(Debug, Serialize)]
struct Qr {
    t: i64,
    /// Side length in modules, including a 4-module quiet zone.
    w: usize,
    /// SVG path data of the dark modules.
    d: String,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn qr(t: i64) -> Qr {
    let (modules, w) = qr_modules(&payload(t));
    let mut d = String::new();
    for y in 0..w {
        for x in 0..w {
            if modules[y * w + x] {
                let _ = write!(d, "M{} {}h1v1h-1z", x + 4, y + 4);
            }
        }
    }
    Qr { t, w: w + 8, d }
}

fn query_i64(url: &str, key: &str) -> Option<i64> {
    let q = url.split_once('?')?.1;
    q.split('&')
        .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('=')?.parse().ok())
}

fn json_header() -> Header {
    Header::from_bytes("Content-Type", "application/json").expect("static header")
}

fn handle(req: tiny_http::Request) -> std::io::Result<()> {
    let url = req.url().to_owned();
    let no_store = Header::from_bytes("Cache-Control", "no-store").expect("static header");
    let path = url.split('?').next().unwrap_or("");
    match path {
        "/" => req.respond(
            Response::from_string(PAGE)
                .with_header(
                    Header::from_bytes("Content-Type", "text/html; charset=utf-8")
                        .expect("static header"),
                )
                .with_header(no_store),
        ),
        "/now" => {
            let body = serde_json::to_string(&Now {
                unix_ms: now_ms(),
                sync: sys::kernel_clock_sync(),
            })
            .unwrap_or_default();
            req.respond(
                Response::from_string(body)
                    .with_header(json_header())
                    .with_header(no_store),
            )
        }
        "/qr-batch" => {
            let (Some(from), Some(n)) = (query_i64(&url, "from"), query_i64(&url, "n")) else {
                return req
                    .respond(Response::from_string("from and n required").with_status_code(400));
            };
            let from = from - from.rem_euclid(SLOT_MS);
            let batch: Vec<Qr> = (0..n.clamp(1, MAX_BATCH))
                .map(|i| qr(from + i * SLOT_MS))
                .collect();
            let body = serde_json::to_string(&batch).unwrap_or_default();
            req.respond(Response::from_string(body).with_header(json_header()))
        }
        _ => req.respond(Response::from_string("not found").with_status_code(404)),
    }
}

/// Serve the clock page until killed.
pub fn run(listen: &str) -> Result<()> {
    let server = Arc::new(Server::http(listen).map_err(|e| anyhow!("listen on {listen}: {e}"))?);
    match sys::kernel_clock_sync() {
        Some(s) if s.synchronized => {
            eprintln!(
                "host clock synchronized (kernel estimated error {} µs, maximum error {} µs)",
                s.est_error_us, s.max_error_us
            );
        }
        Some(_) => eprintln!(
            "WARNING: the kernel reports this host's clock as NOT synchronized; measurements \
             will be relative to a wrong clock. Start chrony/timesyncd first."
        ),
        None => eprintln!("WARNING: could not read the kernel clock state"),
    }
    eprintln!("clock page on http://{listen}/ — open it full-screen, then photograph or film it");
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let server = Arc::clone(&server);
            std::thread::spawn(move || {
                while let Ok(req) = server.recv() {
                    if let Err(e) = handle(req) {
                        eprintln!("request failed: {e}");
                    }
                }
            })
        })
        .collect();
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_parsing() {
        assert_eq!(query_i64("/qr-batch?from=1200&n=5", "from"), Some(1200));
        assert_eq!(query_i64("/qr-batch?from=1200&n=5", "n"), Some(5));
        assert_eq!(query_i64("/qr-batch?nn=5", "n"), None);
    }

    #[test]
    fn svg_path_has_quiet_zone() {
        let q = qr(1_000);
        assert!(q.w >= 21 + 8);
        assert!(
            q.d.starts_with("M4 4h1v1h-1z"),
            "finder pattern starts at the quiet zone"
        );
    }
}
