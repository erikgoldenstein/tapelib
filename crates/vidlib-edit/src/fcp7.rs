//! Final Cut Pro 7 XML (`xmeml`), as Premiere, Resolve and others export it: the clip items of
//! the first video track of the first sequence, as [`Item`]s. `in`/`out` count frames from the
//! media's first frame (not timecode); gaps are implied by `start`.

use crate::otio::Item;

fn child<'a>(n: roxmltree::Node<'a, 'a>, name: &str) -> Option<roxmltree::Node<'a, 'a>> {
    n.children().find(|c| c.has_tag_name(name))
}

fn num(n: roxmltree::Node<'_, '_>, name: &str) -> Option<f64> {
    child(n, name)?.text()?.trim().parse().ok()
}

fn rate_of(n: roxmltree::Node<'_, '_>) -> Option<f64> {
    let r = child(n, "rate")?;
    let tb = num(r, "timebase")?;
    let ntsc = child(r, "ntsc")
        .and_then(|x| x.text())
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("true"));
    Some(if ntsc { tb * 1000.0 / 1001.0 } else { tb })
}

/// Items of the first video track; `file` elements referenced by `id` only are resolved.
pub fn items(xml: &str) -> Result<Vec<Item>, String> {
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .map_err(|e| format!("not FCP7 XML: {e}"))?;
    let seq = doc
        .descendants()
        .find(|n| n.has_tag_name("sequence"))
        .ok_or("no <sequence>")?;
    let seq_rate = rate_of(seq).unwrap_or(25.0);
    let track = seq
        .descendants()
        .find(|n| n.has_tag_name("video"))
        .and_then(|v| child(v, "track"))
        .ok_or("no video track")?;
    let files: std::collections::BTreeMap<&str, roxmltree::Node<'_, '_>> = doc
        .descendants()
        .filter(|n| {
            n.has_tag_name("file") && n.attribute("id").is_some() && child(*n, "pathurl").is_some()
        })
        .filter_map(|n| Some((n.attribute("id")?, n)))
        .collect();
    let mut out = Vec::new();
    let mut pos = 0.0;
    for ci in track.children().filter(|c| c.has_tag_name("clipitem")) {
        let rate = rate_of(ci).unwrap_or(seq_rate);
        let (start, end) = (
            num(ci, "start").ok_or("clipitem without start")?,
            num(ci, "end").ok_or("clipitem without end")?,
        );
        let (inp, outp) = (num(ci, "in").unwrap_or(0.0), num(ci, "out").unwrap_or(0.0));
        // Transitions leave start/end at -1; such clips are not supported (refused below).
        if start < 0.0 || end < 0.0 {
            return Err(
                "clipitem with a transition (start/end -1): flatten transitions before sending"
                    .into(),
            );
        }
        if start > pos {
            out.push(gap(pos, start - pos, rate));
        }
        let file = child(ci, "file").map(|f| {
            f.attribute("id")
                .and_then(|id| files.get(id).copied())
                .unwrap_or(f)
        });
        let url = file
            .and_then(|f| child(f, "pathurl"))
            .and_then(|p| p.text())
            .map(str::to_owned);
        let dur = end - start;
        // Speed from a Time Remap / speed effect, else from the source span.
        let speed = if dur > 0.0 && outp > inp {
            ((outp - inp) / dur * 1e6).round() / 1e6
        } else {
            1.0
        };
        out.push(Item {
            track: 0,
            kind: "Video".into(),
            schema: "Clip.2".into(),
            name: child(ci, "name").and_then(|n| n.text()).map(str::to_owned),
            record_start: start,
            duration: dur,
            rate,
            source_start: Some(inp),
            available_start: Some(0.0),
            available_duration: None,
            target_url: url,
            effects: if (speed - 1.0).abs() > 1e-6 {
                vec![serde_json::json!({"schema": "LinearTimeWarp.1", "time_scalar": speed})]
            } else {
                vec![]
            },
            metadata_keys: vec![],
        });
        pos = end;
    }
    Ok(out)
}

pub(crate) fn gap(at: f64, frames: f64, rate: f64) -> Item {
    Item {
        track: 0,
        kind: "Video".into(),
        schema: "Gap.1".into(),
        name: None,
        record_start: at,
        duration: frames,
        rate,
        source_start: None,
        available_start: None,
        available_duration: None,
        target_url: None,
        effects: vec![],
        metadata_keys: vec![],
    }
}
