//! A synthetic recording device, described only by generic traits: how it names files, what
//! one take produces, how its clock behaves, what a format does, which faults happen. Any real
//! recorder — camera, audio recorder, FPV goggles, phone, data logger — is a combination of
//! these traits; no vendor is modelled.

use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// Scenario name; also the output directory.
    pub name: String,
    /// What this scenario is for (free text).
    #[serde(default)]
    pub description: String,
    /// True (UTC) time of the first step, RFC 3339.
    pub start: jiff::Timestamp,
    /// Seed for all generated content: same spec, same bytes.
    #[serde(default)]
    pub seed: String,
    #[serde(default)]
    pub storage: Storage,
    #[serde(default)]
    pub identity: Identity,
    #[serde(default)]
    pub clock: Clock,
    #[serde(default)]
    pub naming: Naming,
    /// Card-level file rewritten after every complete take (catalogue, database, index).
    #[serde(default)]
    pub index: Option<Index>,
    /// Directories a format creates.
    #[serde(default)]
    pub skeleton: Vec<String>,
    /// Kinds of take by name (e.g. "video", "photo"), each producing one or more files.
    #[serde(default)]
    pub takes: BTreeMap<String, Take>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    /// Recorded in the ground truth; the tree itself is filesystem-neutral.
    #[serde(default = "default_fs")]
    pub filesystem: String,
    #[serde(default)]
    pub label: String,
}

fn default_fs() -> String {
    "fat32".into()
}

/// Written into the files wherever the format has a place for it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    #[serde(default)]
    pub make: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub serial: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Clock {
    /// Device clock minus true time at the start, in seconds.
    #[serde(default)]
    pub offset_s: f64,
    /// Drift in parts per million (positive: the device clock runs fast).
    #[serde(default)]
    pub drift_ppm: f64,
    /// The UTC offset of the device's local time, e.g. "+02:00".
    #[serde(default = "default_utc_offset")]
    pub utc_offset: String,
    /// Whether the device writes its UTC offset into metadata.
    #[serde(default)]
    pub records_zone: bool,
    /// How the device fills UTC-typed metadata fields (MP4 `creation_time`).
    #[serde(default)]
    pub metadata_time: MetadataTime,
    /// No battery-backed clock: at every power-on (each `record` step) the clock restarts at
    /// this local time, e.g. "2000-01-01T00:00:00".
    #[serde(default)]
    pub resets_to: Option<jiff::civil::DateTime>,
}

impl Default for Clock {
    fn default() -> Self {
        Self {
            offset_s: 0.0,
            drift_ppm: 0.0,
            utc_offset: default_utc_offset(),
            records_zone: false,
            metadata_time: MetadataTime::default(),
            resets_to: None,
        }
    }
}

fn default_utc_offset() -> String {
    "+00:00".into()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetadataTime {
    /// Correct UTC.
    Utc,
    /// Local time written as if it were UTC (a common device bug).
    #[default]
    LocalAsUtc,
    /// No embedded time; only the file system time remains.
    Absent,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Naming {
    /// Directory pattern. Tokens: `{dir}`, `{n}`, `{chapter}`, `{date}` (local YYYYMMDD),
    /// `{time}` (local HHMMSS), `{take}`; `{n:04}` pads with zeros.
    pub dir: String,
    /// File stem pattern, same tokens. Extensions come from each file.
    pub file: String,
    #[serde(default = "one")]
    pub counter_start: u32,
    /// Files per directory before the directory counter advances.
    #[serde(default = "per_dir")]
    pub per_dir: u32,
    #[serde(default = "dir_start")]
    pub dir_start: u32,
    #[serde(default)]
    pub on_format: OnFormat,
}

impl Default for Naming {
    fn default() -> Self {
        Self {
            dir: String::new(),
            file: "{n:04}".into(),
            counter_start: 1,
            per_dir: per_dir(),
            dir_start: dir_start(),
            on_format: OnFormat::Reset,
        }
    }
}

fn one() -> u32 {
    1
}
fn per_dir() -> u32 {
    9999
}
fn dir_start() -> u32 {
    100
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnFormat {
    /// Counters restart: the same names come back (recycled names).
    #[default]
    Reset,
    /// The device remembers its counter across formats.
    Continue,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Index {
    pub path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Take {
    /// Length of one take (and of each chapter), seconds.
    #[serde(default = "default_duration")]
    pub duration_s: f64,
    pub files: Vec<FileSpec>,
    /// Optional visual (QR) or audio markers embedded during this take (`docs/content-analysis.md`).
    #[serde(default)]
    pub markers: Vec<crate::markers::MarkerSpec>,
}

fn default_duration() -> f64 {
    1.0
}

/// One file of a take (the first one is the primary; the rest are sidecars).
/// The bools are independent switches of a declarative spec, not a state machine.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSpec {
    pub kind: Kind,
    /// Extension (ignored for placed files, whose path carries it).
    #[serde(default)]
    pub ext: String,
    /// Directory pattern overriding `naming.dir` (sidecars stored elsewhere).
    #[serde(default)]
    pub dir: Option<String>,
    /// File stem pattern overriding `naming.file`.
    #[serde(default)]
    pub file: Option<String>,
    /// Chapters: one take split into this many files (the pattern must contain `{chapter}`).
    #[serde(default = "one")]
    pub chapters: u32,
    /// Video container for ffmpeg: mp4, mov, matroska, mpegts, avi.
    #[serde(default)]
    pub container: Option<String>,
    #[serde(default)]
    pub codec: Option<String>,
    /// Frame rate, e.g. "25" or "30000/1001".
    #[serde(default = "default_fps")]
    pub fps: String,
    #[serde(default = "default_size")]
    pub size: String,
    #[serde(default)]
    pub audio: bool,
    #[serde(default)]
    pub timecode: bool,
    /// Variable frame rate (irregular frame timestamps).
    #[serde(default)]
    pub vfr: bool,
    /// WAV: write a `bext` chunk (origination date/time, time reference).
    #[serde(default)]
    pub bext: bool,
    /// JPEG: write EXIF (time, identity).
    #[serde(default)]
    pub exif: bool,
    /// `opaque`: number of bytes.
    #[serde(default)]
    pub bytes: Option<u64>,
}

fn default_fps() -> String {
    "25".into()
}
fn default_size() -> String {
    "160x90".into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Video,
    Audio,
    Image,
    /// Text that carries device timestamps (logs, telemetry, subtitles, XML sidecars).
    Text,
    /// Bytes of an unknown format.
    Opaque,
    Empty,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Step {
    /// Record `count` takes of one kind, `gap_s` apart (true time).
    Record {
        take: String,
        #[serde(default = "one")]
        count: u32,
        #[serde(default = "default_gap")]
        gap_s: f64,
        /// Damage to the last take's primary file; a fault also stops the index update.
        #[serde(default)]
        fault: Option<Fault>,
    },
    /// In-device format: all files gone, skeleton recreated, new volume serial.
    Format,
    /// True time passes.
    Wait {
        #[serde(default)]
        s: f64,
        #[serde(default)]
        days: f64,
    },
    /// Files placed by hand (edge cases: odd names, hidden files, deep paths).
    Place { files: Vec<Placed> },
    /// Save the card as it is now.
    Snapshot { name: String },
}

fn default_gap() -> f64 {
    30.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fault {
    /// Power cut while recording: the file ends early (no index at the end of the container).
    Truncate,
    /// The file exists but has no bytes.
    ZeroLength,
    /// A region in the middle reads as zeros.
    ZeroFill,
}

#[derive(Debug, Deserialize)]
pub struct Placed {
    pub path: String,
    #[serde(flatten)]
    pub file: FileSpec,
}
