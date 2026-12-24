//! CMX 3600 EDL: video cut events in record order. Reels are too short for identity, so each
//! event's `* FROM CLIP NAME:` (or `* SOURCE FILE:`) comment must carry the proxy file name
//! with its asset tag. Source timecodes are converted with the asset's start timecode at plan
//! time (`available_start` stays unknown here). Dissolves and wipes are refused.

use crate::fcp7::gap;
use crate::otio::Item;
use crate::tc;

/// Items of the video events; `rate` is the EDL's frame rate (EDLs do not state it reliably).
pub fn items(text: &str, rate: f64) -> Result<Vec<Item>, String> {
    let mut out: Vec<Item> = Vec::new();
    let mut pos: Option<f64> = None;
    for raw in text.lines() {
        let line = raw.trim_end();
        if let Some(rest) = line.strip_prefix("M2") {
            // M2   REEL       050.0                01:00:00:00  (speed in fps)
            let f: Vec<&str> = rest.split_whitespace().collect();
            // The motion line follows its event and names the same reel.
            if let (Some(s), Some(last)) =
                (f.get(1).and_then(|s| s.parse::<f64>().ok()), out.last_mut())
                && last.name.as_deref() == f.first().copied()
            {
                let speed = s / rate;
                last.effects = if (speed - 1.0).abs() > 1e-6 {
                    vec![serde_json::json!({"schema": "LinearTimeWarp.1", "time_scalar": speed})]
                } else {
                    vec![]
                };
            }
            continue;
        }
        if let Some(c) = line.strip_prefix('*') {
            let c = c.trim();
            let name = c
                .strip_prefix("FROM CLIP NAME:")
                .or_else(|| c.strip_prefix("SOURCE FILE:"));
            if let (Some(n), Some(last)) = (name, out.last_mut())
                && last.target_url.is_none()
                && last.schema.starts_with("Clip")
            {
                last.target_url = Some(n.trim().to_owned());
            }
            continue;
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 8 || f[0].parse::<u32>().is_err() {
            continue;
        }
        let (track, trans) = (f[2], f[3]);
        if !track.starts_with('V') {
            continue;
        }
        if trans != "C" {
            return Err(format!(
                "event {}: transition {trans} is not supported; flatten transitions before sending",
                f[0]
            ));
        }
        let n = f.len();
        let p = |i: usize| {
            tc::frames(f[i], rate).ok_or_else(|| format!("event {}: bad timecode {}", f[0], f[i]))
        };
        let (src_in, _src_out, rec_in, rec_out) = (p(n - 4)?, p(n - 3)?, p(n - 2)?, p(n - 1)?);
        if let Some(p0) = pos
            && rec_in > p0
        {
            out.push(gap(p0, rec_in - p0, rate));
        }
        out.push(Item {
            track: 0,
            kind: "Video".into(),
            schema: "Clip.2".into(),
            name: Some(f[1].to_owned()),
            record_start: rec_in,
            duration: rec_out - rec_in,
            rate,
            source_start: Some(src_in),
            available_start: None,
            available_duration: None,
            target_url: None,
            effects: vec![],
            metadata_keys: vec![],
            proxy_dims: None,
            transform: None,
            lut_id: None,
        });
        pos = Some(rec_out);
    }
    if out.is_empty() {
        return Err("no video events".into());
    }
    Ok(out)
}
