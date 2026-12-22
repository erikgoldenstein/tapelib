//! Clock measurement (PLAN time model): a page shows the true time as a QR code that changes
//! every 100 ms; a device photographs or films it; reading the QR from the recording and
//! comparing with the device's own timestamp for that frame gives the device clock's offset —
//! a QR decode has no reading errors, unlike reading digits off a photo.
//!
//! The page draws QR matrices computed here (no QR code in the browser) for the instants its
//! own clock (NTP-synced laptop or phone) says, and shows how far that clock is from the
//! server's, so a badly synced display is noticed before it is used.

use jiff::civil::DateTime;
use jiff::tz::{Offset, TimeZone};
use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use tapelib_core::event::ClockPeriod;

pub const PREFIX: &str = "tapelib-clock:";
/// Display step of the page.
pub const STEP_MS: i64 = 100;

/// One QR frame for the page: the instant it shows and its modules, row by row.
#[derive(Debug, Clone, Serialize)]
pub struct Frame {
    pub ms: i64,
    pub size: usize,
    pub bits: String,
}

/// QR modules for `ms` (Unix milliseconds).
#[must_use]
pub fn encode(ms: i64) -> Option<Frame> {
    let code =
        qrcode::QrCode::with_error_correction_level(format!("{PREFIX}{ms}"), qrcode::EcLevel::M)
            .ok()?;
    let size = code.width();
    let bits = code
        .to_colors()
        .iter()
        .map(|c| if *c == qrcode::Color::Dark { '1' } else { '0' })
        .collect();
    Some(Frame { ms, size, bits })
}

/// Frames for `[from, from + count·STEP)`, aligned to the step.
#[must_use]
pub fn frames(from_ms: i64, count: usize) -> Vec<Frame> {
    let start = from_ms - from_ms.rem_euclid(STEP_MS);
    (0..count)
        .filter_map(|i| encode(start + i64::try_from(i).unwrap_or(0) * STEP_MS))
        .collect()
}

/// The instant a QR in a grey image shows, if one is found.
#[must_use]
pub fn decode_gray(w: usize, h: usize, px: &[u8]) -> Option<i64> {
    if px.len() < w * h {
        return None;
    }
    let mut img = rqrr::PreparedImage::prepare_from_greyscale(w, h, |x, y| px[y * w + x]);
    img.detect_grids().into_iter().find_map(|g| {
        let (_, text) = g.decode().ok()?;
        tapelib_analysis::marker::MarkerCodec::parse(&text).map(|m| m.unix_ms)
    })
}

/// The device's reading as an instant, interpreted as the organizer does: with the offset the
/// file states, else in the zone the device clock was set to.
#[must_use]
pub fn device_instant(
    civil: DateTime,
    offset_min: Option<i32>,
    tz: &TimeZone,
) -> Option<Timestamp> {
    let zone = match offset_min {
        Some(m) => TimeZone::fixed(Offset::from_seconds(m * 60).ok()?),
        None => tz.clone(),
    };
    zone.to_ambiguous_timestamp(civil).compatible().ok()
}

/// One reading: the device said `device` while the QR showed `truth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Reading {
    pub device: Timestamp,
    pub truth: Timestamp,
}

/// The clock period from readings: the median offset (device − truth), valid from `from`.
#[must_use]
pub fn period(device: &str, tz: &str, from: DateTime, readings: &[Reading]) -> Option<ClockPeriod> {
    let mut offs: Vec<SignedDuration> = readings
        .iter()
        .map(|r| r.device.duration_since(r.truth))
        .collect();
    offs.sort();
    let offset = *offs.get(offs.len() / 2)?;
    Some(ClockPeriod {
        device: device.to_owned(),
        from,
        to: None,
        offset,
        tz: tz.to_owned(),
        source: "qr".into(),
    })
}

/// The clock page: fetches frames from `/frames?from=<ms>` and draws the one for "now".
pub const PAGE: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>tapelib clock</title>
<style>
 html,body{margin:0;height:100%;background:#fff;color:#111;font:16px system-ui,sans-serif}
 main{display:flex;flex-direction:column;align-items:center;justify-content:center;height:100%;gap:1rem}
 canvas{image-rendering:pixelated;width:min(80vw,70vh);height:min(80vw,70vh)}
 #t{font:700 clamp(2rem,8vw,5rem) ui-monospace,monospace;letter-spacing:.02em}
 #s{color:#555}
 .bad{color:#b00020!important;font-weight:700}
</style></head>
<body><main>
<canvas id="c" width="1" height="1" aria-label="QR code of the current time"></canvas>
<div id="t">--:--:--.-</div>
<div id="s">Photograph or film this screen with each device.</div>
</main>
<script>
const c=document.getElementById('c'),x=c.getContext('2d'),t=document.getElementById('t'),s=document.getElementById('s');
let frames=new Map(),skew=0;
async function load(){
  const now=Date.now(),t0=performance.now();
  const r=await fetch('frames?from='+now);
  const server=Number(r.headers.get('x-server-ms')),rtt=performance.now()-t0;
  skew=now+rtt/2-server;
  for(const f of await r.json())frames.set(f.ms,f);
  for(const k of frames.keys())if(k<now-2000)frames.delete(k);
  s.textContent=Math.abs(skew)>200?`This display's clock is ${Math.round(skew)} ms off the server's: sync it before measuring.`:`Display clock within ${Math.round(Math.abs(skew))} ms of the server. Photograph or film this screen with each device.`;
  s.className=Math.abs(skew)>200?'bad':'';
}
function draw(){
  const now=Date.now(),k=now-(now%100),f=frames.get(k);
  if(f){const q=4,n=f.size+2*q;if(c.width!==n){c.width=n;c.height=n}
    x.fillStyle='#fff';x.fillRect(0,0,n,n);x.fillStyle='#000';
    for(let i=0;i<f.bits.length;i++)if(f.bits[i]==='1')x.fillRect(q+i%f.size,q+Math.floor(i/f.size),1,1);}
  const d=new Date(k);t.textContent=d.toISOString().slice(11,21)+' UTC';
  requestAnimationFrame(draw);
}
load();setInterval(load,20000);requestAnimationFrame(draw);
</script></body></html>
"#;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// Renders a frame as grey pixels (`scale` px per module, quiet zone 4).
    fn render(f: &Frame, scale: usize) -> (usize, Vec<u8>) {
        let n = (f.size + 8) * scale;
        let mut px = vec![255u8; n * n];
        for (i, b) in f.bits.bytes().enumerate() {
            if b == b'1' {
                let (mx, my) = (i % f.size + 4, i / f.size + 4);
                for dy in 0..scale {
                    for dx in 0..scale {
                        px[(my * scale + dy) * n + mx * scale + dx] = 0;
                    }
                }
            }
        }
        (n, px)
    }

    #[test]
    fn qr_round_trip_and_period() {
        let f = encode(1_733_480_000_123).unwrap();
        let (n, px) = render(&f, 6);
        assert_eq!(decode_gray(n, n, &px), Some(1_733_480_000_123));
        let fs = frames(1_733_480_000_123, 3);
        assert_eq!(
            fs.iter().map(|f| f.ms).collect::<Vec<_>>(),
            vec![1_733_480_000_100, 1_733_480_000_200, 1_733_480_000_300]
        );
        let truth: Timestamp = "2026-12-06T10:00:00Z".parse().unwrap();
        let civil: DateTime = "2026-12-06T11:00:05".parse().unwrap();
        let tz = TimeZone::get("Europe/Berlin").unwrap();
        let dev = device_instant(civil, None, &tz).unwrap();
        let p = period(
            "cam",
            "Europe/Berlin",
            civil,
            &[Reading { device: dev, truth }],
        )
        .unwrap();
        assert_eq!(p.offset, SignedDuration::from_secs(5), "device 5 s ahead");
    }
}
