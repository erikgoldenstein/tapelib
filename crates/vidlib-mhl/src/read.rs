use std::path::Path;

use jiff::Timestamp;
use quick_xml::Reader;
use quick_xml::events::{BytesRef, Event};

use crate::{Action, Entry, Error};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainEntry {
    pub sequence: u32,
    pub path: String,
    pub c4: String,
}

#[allow(clippy::needless_pass_by_value)]
fn fmt_err(file: &Path, reason: impl ToString) -> Error {
    Error::Format {
        file: file.display().to_string(),
        reason: reason.to_string(),
    }
}

/// Resolves `&amp;`, `&#38;`, … (quick-xml reports them as separate events).
fn entity(r: &BytesRef<'_>) -> Option<char> {
    let name = r.decode().ok()?;
    match name.as_ref() {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        n => {
            let num = n.strip_prefix('#')?;
            let code = match num.strip_prefix('x') {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => num.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

/// (name, attributes, text) of one element.
type Element = (String, Vec<(String, String)>, String);

/// Elements with their attributes and text, flattened: (name, attributes, text) per element end.
fn elements(file: &Path, text: &str) -> Result<Vec<Element>, Error> {
    let mut r = Reader::from_str(text);
    let mut stack: Vec<Element> = Vec::new();
    let mut out = Vec::new();
    loop {
        match r.read_event().map_err(|e| fmt_err(file, e))? {
            Event::Start(s) => {
                let attrs = s
                    .attributes()
                    .map(|a| {
                        let a = a.map_err(|e| fmt_err(file, e))?;
                        let v = a
                            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            .map_err(|e| fmt_err(file, e))?
                            .into_owned();
                        Ok((String::from_utf8_lossy(a.key.as_ref()).into_owned(), v))
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                stack.push((
                    String::from_utf8_lossy(s.name().as_ref()).into_owned(),
                    attrs,
                    String::new(),
                ));
            }
            Event::Text(t) => {
                if let Some(top) = stack.last_mut() {
                    top.2.push_str(&t.decode().map_err(|e| fmt_err(file, e))?);
                }
            }
            Event::GeneralRef(g) => {
                let c = entity(&g).ok_or_else(|| fmt_err(file, "unknown entity"))?;
                if let Some(top) = stack.last_mut() {
                    top.2.push(c);
                }
            }
            Event::End(_) => {
                let (n, a, t) = stack.pop().ok_or_else(|| fmt_err(file, "unbalanced"))?;
                // A path is the file name byte for byte (leading/trailing spaces are legal
                // names); every other value is trimmed of formatting whitespace.
                let t = if n == "path" { t } else { t.trim().to_owned() };
                out.push((n, a, t));
            }
            Event::Eof => return Ok(out),
            _ => {}
        }
    }
}

/// The chain in `dir` (`ascmhl/`); empty when there is none yet.
pub fn read_chain(dir: &Path) -> Result<Vec<ChainEntry>, Error> {
    let file = dir.join("ascmhl_chain.xml");
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut out = Vec::new();
    let (mut path, mut c4) = (String::new(), String::new());
    for (name, attrs, text) in elements(&file, &text)? {
        match name.as_str() {
            "path" => path = text,
            "c4" => c4 = text,
            "hashlist" => {
                let sequence = attrs
                    .iter()
                    .find(|(k, _)| k == "sequencenr")
                    .and_then(|(_, v)| v.parse().ok())
                    .ok_or_else(|| fmt_err(&file, "hashlist without sequencenr"))?;
                out.push(ChainEntry {
                    sequence,
                    path: std::mem::take(&mut path),
                    c4: std::mem::take(&mut c4),
                });
            }
            _ => {}
        }
    }
    Ok(out)
}

/// The file entries (xxh64 only) of one generation.
pub fn read_generation(file: &Path) -> Result<Vec<Entry>, Error> {
    let text = std::fs::read_to_string(file)?;
    let mut out = Vec::new();
    let mut cur: Option<Entry> = None;
    let mut pending_path: Option<(String, u64, Option<Timestamp>)> = None;
    for (name, attrs, text) in elements(file, &text)? {
        let attr = |k: &str| attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        match name.as_str() {
            "path" => {
                let size = attr("size")
                    .map(str::parse)
                    .transpose()
                    .map_err(|_| fmt_err(file, "bad size"))?;
                pending_path = Some((
                    text,
                    size.unwrap_or(0),
                    attr("lastmodificationdate").and_then(|t| t.parse().ok()),
                ));
            }
            "xxh64" => {
                let action = match attr("action").unwrap_or("original") {
                    "original" => Action::Original,
                    "verified" => Action::Verified,
                    "failed" => Action::Failed,
                    other => return Err(fmt_err(file, format!("unknown action {other}"))),
                };
                cur = Some(Entry {
                    path: String::new(),
                    size: 0,
                    mtime: None,
                    xxh64: u64::from_str_radix(&text, 16)
                        .map_err(|_| fmt_err(file, "bad xxh64"))?,
                    action,
                    hashdate: attr("hashdate")
                        .and_then(|t| t.parse().ok())
                        .unwrap_or(Timestamp::UNIX_EPOCH),
                });
            }
            "hash" => {
                if let (Some(mut e), Some((path, size, mtime))) = (cur.take(), pending_path.take())
                {
                    e.path = path;
                    e.size = size;
                    e.mtime = mtime;
                    out.push(e);
                }
                pending_path = None;
            }
            "directoryhash" => pending_path = None,
            _ => {}
        }
    }
    Ok(out)
}
