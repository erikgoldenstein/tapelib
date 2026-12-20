use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use tapelib_io::durable::{create_dir_all_durable, write_durable};

use crate::read::read_chain;
use crate::{Entry, Error, c4_id};

/// Who wrote a generation.
#[derive(Debug, Clone)]
pub struct Creator {
    pub hostname: String,
    pub tool: String,
    pub tool_version: String,
}

impl Default for Creator {
    fn default() -> Self {
        Self {
            hostname: std::fs::read_to_string("/proc/sys/kernel/hostname")
                .map_or_else(|_| "localhost".into(), |s| s.trim().to_owned()),
            tool: "tapelib".into(),
            tool_version: env!("CARGO_PKG_VERSION").into(),
        }
    }
}

/// A written generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    pub sequence: u32,
    pub path: PathBuf,
    /// C4 ID of the generation file, as recorded in the chain.
    pub c4: String,
    /// BLAKE3 hex of the generation file (for the journal).
    pub blake3: String,
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        // XML parsers normalise a raw CR to LF; a character reference survives.
        .replace('\r', "&#13;")
}

fn xml_time(t: Timestamp) -> String {
    // xs:dateTime with offset; microseconds like ascmhl itself.
    t.strftime("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

/// Appends one generation to the MHL history rooted at `root` (files live below `root`, the
/// history in `root/ascmhl/`). `ignore` lists patterns `ascmhl verify` should not expect in
/// the history (tapelib's own report and seal marker).
pub fn write_generation(
    root: &Path,
    entries: &[Entry],
    ignore: &[&str],
    creator: &Creator,
    now: Timestamp,
) -> Result<Generation, Error> {
    let dir = root.join("ascmhl");
    create_dir_all_durable(&dir)?;
    let chain = read_chain(&dir)?;
    let sequence = chain.last().map_or(1, |c| c.sequence + 1);
    let root_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("root")
        .replace(
            |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
            "_",
        );
    let name = format!(
        "{sequence:04}_{root_name}_{}.mhl",
        now.strftime("%Y-%m-%d_%H%M%SZ")
    );

    let mut x = String::new();
    let _ = writeln!(x, r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    let _ = writeln!(x, r#"<hashlist version="2.0" xmlns="urn:ASC:MHL:v2.0">"#);
    let _ = writeln!(x, "  <creatorinfo>");
    let _ = writeln!(
        x,
        "    <creationdate>{}</creationdate>",
        now.strftime("%Y-%m-%dT%H:%M:%SZ")
    );
    let _ = writeln!(x, "    <hostname>{}</hostname>", esc(&creator.hostname));
    let _ = writeln!(
        x,
        r#"    <tool version="{}">{}</tool>"#,
        esc(&creator.tool_version),
        esc(&creator.tool)
    );
    let _ = writeln!(x, "  </creatorinfo>");
    let _ = writeln!(x, "  <processinfo>");
    let _ = writeln!(x, "    <process>in-place</process>");
    let _ = writeln!(x, "    <ignore>");
    for p in [".DS_Store", "ascmhl", "ascmhl/"].iter().chain(ignore) {
        let _ = writeln!(x, "      <pattern>{}</pattern>", esc(p));
    }
    let _ = writeln!(x, "    </ignore>");
    let _ = writeln!(x, "  </processinfo>");
    let _ = writeln!(x, "  <hashes>");
    for e in entries {
        let _ = writeln!(x, "    <hash>");
        match e.mtime {
            Some(m) => {
                let _ = writeln!(
                    x,
                    r#"      <path size="{}" lastmodificationdate="{}">{}</path>"#,
                    e.size,
                    m.strftime("%Y-%m-%dT%H:%M:%SZ"),
                    esc(&e.path)
                );
            }
            None => {
                let _ = writeln!(
                    x,
                    r#"      <path size="{}">{}</path>"#,
                    e.size,
                    esc(&e.path)
                );
            }
        }
        let _ = writeln!(
            x,
            r#"      <xxh64 action="{}" hashdate="{}">{:016x}</xxh64>"#,
            e.action.as_str(),
            xml_time(e.hashdate),
            e.xxh64
        );
        let _ = writeln!(x, "    </hash>");
    }
    let _ = writeln!(x, "  </hashes>");
    let _ = writeln!(x, "</hashlist>");

    let bytes = x.into_bytes();
    write_durable(&dir, &name, &bytes)?;
    let c4 = c4_id(&bytes);

    let mut c = String::new();
    let _ = writeln!(c, r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    let _ = writeln!(c, r#"<ascmhldirectory xmlns="urn:ASC:MHL:DIRECTORY:v2.0">"#);
    for e in &chain {
        let _ = writeln!(c, r#"  <hashlist sequencenr="{}">"#, e.sequence);
        let _ = writeln!(c, "    <path>{}</path>", esc(&e.path));
        let _ = writeln!(c, "    <c4>{}</c4>", e.c4);
        let _ = writeln!(c, "  </hashlist>");
    }
    let _ = writeln!(c, r#"  <hashlist sequencenr="{sequence}">"#);
    let _ = writeln!(c, "    <path>{}</path>", esc(&name));
    let _ = writeln!(c, "    <c4>{c4}</c4>");
    let _ = writeln!(c, "  </hashlist>");
    let _ = writeln!(c, "</ascmhldirectory>");
    write_durable(&dir, "ascmhl_chain.xml", c.as_bytes())?;

    Ok(Generation {
        sequence,
        path: dir.join(&name),
        c4,
        blake3: blake3::hash(&bytes).to_hex().to_string(),
    })
}
