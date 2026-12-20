//! `tapelib clock serve | measure`: the QR clock page (plain HTTP on the LAN; it serves nothing
//! but the time) and the offset of a device's clock from a recording of it.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;

use clap::Subcommand;
use tapelib_clock::{Reading, device_instant, period};

#[derive(Subcommand)]
pub enum ClockCmd {
    /// Serve the clock page (open it on an NTP-synced laptop or phone, full screen).
    Serve {
        #[arg(long, default_value = "0.0.0.0:8070")]
        listen: String,
    },
    /// Read the QR clock in a photo or video and print the device's clock period.
    Measure {
        file: PathBuf,
        /// The device name the organizer uses for this camera or recorder.
        #[arg(long)]
        device: String,
        /// IANA zone the device clock is set to (used when the file states no offset).
        #[arg(long, default_value = "UTC")]
        tz: String,
        /// Device wall-clock time from which the period applies (default: the measurement).
        #[arg(long)]
        from: Option<jiff::civil::DateTime>,
        /// Send it to the server (admin certificate in `--tls-dir`).
        #[arg(long, requires_all = ["tls_dir", "identity"])]
        server: Option<String>,
        #[arg(long)]
        tls_dir: Option<PathBuf>,
        #[arg(long)]
        identity: Option<String>,
    },
}

pub fn run(cmd: ClockCmd) -> Result<(), Box<dyn std::error::Error>> {
    match cmd {
        ClockCmd::Serve { listen } => serve(&listen),
        ClockCmd::Measure {
            file,
            device,
            tz,
            from,
            server,
            tls_dir,
            identity,
        } => {
            let zone = jiff::tz::TimeZone::get(&tz)?;
            let probe = tapelib_media::probe(&file);
            let t = probe
                .create_time()
                .ok_or("the file states no recording time")?;
            let civil: jiff::civil::DateTime = t.digits.parse()?;
            let start =
                device_instant(civil, t.offset_min, &zone).ok_or("time not representable")?;
            tapelib_media_gstreamer::init()?;
            let mut readings = Vec::new();
            for (pts, w, h, px) in tapelib_media_gstreamer::gray_frames(&file, 3, 400)? {
                if let Some(ms) = tapelib_clock::decode_gray(w, h, &px) {
                    let dev = start + jiff::SignedDuration::from_secs_f64(pts);
                    readings.push(Reading {
                        device: dev,
                        truth: jiff::Timestamp::from_millisecond(ms)?,
                    });
                    if readings.len() >= 15 {
                        break;
                    }
                }
            }
            if readings.is_empty() {
                return Err("no QR clock found in the recording".into());
            }
            let p = period(&device, &tz, from.unwrap_or(civil), &readings).ok_or("no readings")?;
            eprintln!(
                "{} readings; device clock is {} ahead of true time (metadata has {} s resolution)",
                readings.len(),
                p.offset,
                if t.digits.contains('.') { "sub" } else { "1" }
            );
            println!("{}", serde_json::to_string_pretty(&p)?);
            if let (Some(server), Some(tls_dir), Some(identity)) = (server, tls_dir, identity) {
                let r = crate::Remote {
                    server,
                    tls_dir,
                    identity,
                };
                let _: serde_json::Value = r.client()?.post_json("/v1/clock-periods", &p)?;
                eprintln!("sent to the server; corrected times and shoots follow");
            }
            Ok(())
        }
    }
}

fn serve(listen: &str) -> Result<(), Box<dyn std::error::Error>> {
    let l = TcpListener::bind(listen)?;
    eprintln!("clock page on http://{}/ (Ctrl-C to stop)", l.local_addr()?);
    for s in l.incoming() {
        let Ok(mut s) = s else { continue };
        std::thread::spawn(move || {
            let mut line = String::new();
            if BufReader::new(&s).read_line(&mut line).is_err() {
                return;
            }
            let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let now = jiff::Timestamp::now().as_millisecond();
            let (ctype, body) = if let Some(q) = path.strip_prefix("/frames?from=") {
                let from: i64 = q.parse().unwrap_or(now);
                // 25 s ahead of what the page asked for; it reloads every 20 s.
                (
                    "application/json",
                    serde_json::to_string(&tapelib_clock::frames(from, 250)).unwrap_or_default(),
                )
            } else if path == "/" {
                ("text/html; charset=utf-8", tapelib_clock::PAGE.to_owned())
            } else {
                let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n");
                return;
            };
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\ncache-control: no-store\r\nx-server-ms: {now}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        });
    }
    Ok(())
}
