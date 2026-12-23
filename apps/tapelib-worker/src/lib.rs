//! tapelib-worker: pull-based derivative jobs (PLAN 2D). Runs on the GPU node (or anywhere):
//! asks the server which originals lack each configured derivative (proxies, sprite sheets,
//! waveforms, HLS, photo thumbnails), fetches each original once into scratch, checks decode
//! health (video), makes every missing derivative, uploads, and the server hashes and places
//! the results. A file that fails to decode is reported once (quarantine: not offered again
//! to the same tool version) and never blocks the queue.

pub mod analysis;
pub mod thumb;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tapelib_api::Client;
use tapelib_core::event::Health;
use tapelib_core::id::ContentId;
use tapelib_media_gstreamer::derive;
use tapelib_media_gstreamer::proxy::{self, RECIPES_VERSION};

pub const TOOL: &str = concat!("tapelib-worker ", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    /// Scratch space for originals and proxies in flight (emptied per job).
    pub scratch: PathBuf,
    #[serde(default = "default_recipes")]
    pub recipes: Vec<String>,
    #[serde(default = "default_interval")]
    pub interval_s: u64,
    #[serde(default)]
    pub concurrency: Concurrency,
}

/// Originals worked on at once, per queue: `video` (decode and encode: heavy on the GPU and
/// CPU) and `light` (photo thumbnails, audio waveforms).
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Concurrency {
    pub video: usize,
    pub light: usize,
}

impl Default for Concurrency {
    fn default() -> Self {
        Self { video: 1, light: 4 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub url: String,
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// Everything the worker can make by default: the default proxy, sprite sheets, waveforms,
/// HLS and photo thumbnails.
#[must_use]
pub fn default_recipes() -> Vec<String> {
    let mut r = vec![proxy::DEFAULT.to_owned()];
    r.extend(derive::ALL.iter().map(|d| d.name.to_owned()));
    r.push(thumb::RECIPE.to_owned());
    r
}
fn default_interval() -> u64 {
    30
}

/// One configured recipe, resolved to the module that makes it.
#[derive(Debug, Clone, Copy)]
enum Job {
    Proxy(proxy::Recipe),
    Derive(derive::Recipe),
    Thumb,
}

impl Job {
    fn find(name: &str) -> Option<Self> {
        if let Some(r) = proxy::Recipe::find(name) {
            return Some(Self::Proxy(r));
        }
        if let Some(r) = derive::Recipe::find(name) {
            return Some(Self::Derive(r));
        }
        (name == thumb::RECIPE).then_some(Self::Thumb)
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Proxy(r) => r.name,
            Self::Derive(r) => r.name,
            Self::Thumb => thumb::RECIPE,
        }
    }

    /// (kind, version, extension)
    fn kind(&self) -> (&'static str, u32, &'static str) {
        match self {
            Self::Proxy(r) => ("proxy", RECIPES_VERSION, r.container().1),
            Self::Derive(r) => {
                let (k, e) = r.kind_ext();
                (k, r.version(), e)
            }
            Self::Thumb => ("thumb", thumb::VERSION, "jpg"),
        }
    }

    /// Needs the video stream to decode (checked once per original first).
    fn video(&self) -> bool {
        matches!(self.kind().0, "proxy" | "sprite" | "hls" | "analysis")
    }

    fn make(&self, c: ContentId, src: &Path, out: &Path) -> Res<serde_json::Value> {
        Ok(match self {
            Self::Proxy(r) => serde_json::to_value(proxy::make(src, r, &c.to_string(), out)?)?,
            Self::Derive(r) => r.make(src, out)?,
            Self::Thumb => serde_json::to_value(thumb::make(src, out).map_err(|e| e.to_string())?)?,
        })
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Pass {
    pub made: usize,
    pub quarantined: usize,
    pub errors: Vec<String>,
}

pub struct Worker {
    cfg: Config,
    client: Client,
    used_compute_ms: AtomicU64,
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker")
            .field("server", &self.cfg.server.url)
            .finish_non_exhaustive()
    }
}

type Res<T> = Result<T, Box<dyn std::error::Error>>;

impl Worker {
    pub fn new(cfg: Config) -> Res<Self> {
        tapelib_media_gstreamer::init()?;
        let profile = tapelib_media_gstreamer::hw::detect_worker_hardware();
        let owned_headers = profile.telemetry_headers();
        let headers: Vec<(&str, &str)> = owned_headers
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();
        let s = &cfg.server;
        let client = Client::new_with_headers(&s.url, &s.ca, &s.cert, &s.key, &headers)?;
        std::fs::create_dir_all(&cfg.scratch)?;
        Ok(Self {
            cfg,
            client,
            used_compute_ms: AtomicU64::new(0),
        })
    }

    /// One pass: every recipe's queue, grouped per original (fetched and checked once).
    pub fn pass(&self) -> Res<Pass> {
        let mut todo: BTreeMap<ContentId, Vec<Job>> = BTreeMap::new();
        let mut run_clip_quality = false;
        for name in &self.cfg.recipes {
            if name == tapelib_core::analysis::CLIP_QUALITY_RECIPE
                || name == tapelib_analysis::quality::QUALITY_ANALYZER_ID
            {
                run_clip_quality = true;
                continue;
            }
            let job = Job::find(name).ok_or_else(|| format!("unknown recipe {name}"))?;
            let (kind, version, _) = job.kind();
            if kind == "analysis" {
                run_clip_quality = true;
                continue;
            }
            let jobs: Vec<ContentId> = self.client.get(&format!(
                "/v1/jobs/derived?kind={kind}&recipe={name}&version={version}&tool={}",
                TOOL.replace(' ', "%20")
            ))?;
            for c in jobs {
                todo.entry(c).or_default().push(job);
            }
        }
        let (video, light): (Vec<_>, Vec<_>) = todo
            .into_iter()
            .partition(|(_, j)| j.iter().any(Job::video));
        let k = self.cfg.concurrency;
        let queues = [
            (Mutex::new(video.into_iter()), k.video.max(1)),
            (Mutex::new(light.into_iter()), k.light.max(1)),
        ];
        let total = Mutex::new(Pass::default());
        std::thread::scope(|s| {
            for (q, n) in &queues {
                for _ in 0..*n {
                    s.spawn(|| {
                        loop {
                            let Some((c, jobs)) = lock(q).next() else {
                                break;
                            };
                            let mut mine = Pass::default();
                            if let Err(e) = self.original(c, &jobs, &mut mine) {
                                mine.errors.push(format!("{c}: {e}"));
                            }
                            let mut t = lock(&total);
                            t.made += mine.made;
                            t.quarantined += mine.quarantined;
                            t.errors.extend(mine.errors);
                        }
                    });
                }
            }
        });
        let mut p = total
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if run_clip_quality {
            let (a_made, a_errs) =
                analysis::run_analysis_pass(&self.client, &self.cfg.scratch, &self.used_compute_ms);
            p.made += a_made;
            p.errors.extend(a_errs);
        }
        p.errors.sort();
        Ok(p)
    }

    fn report(&self, c: ContentId, ok: bool, frames: u64, error: Option<String>) -> Res<()> {
        self.client.post_json::<_, serde_json::Value>(
            "/v1/health-reports",
            &Health {
                content: c,
                ok,
                frames,
                error,
                tool: TOOL.into(),
            },
        )?;
        Ok(())
    }

    /// Every missing derivative of one original. A video that does not decode, or a file whose
    /// only derivatives (thumbnail, waveform) cannot be made, is reported and quarantined.
    fn original(&self, c: ContentId, jobs: &[Job], p: &mut Pass) -> Res<()> {
        let dir = tempfile_dir(&self.cfg.scratch, &c)?;
        let r = (|| -> Res<()> {
            let src = dir.join("original");
            self.client.download(&format!("/v1/contents/{c}"), &src)?;
            let video = jobs.iter().any(Job::video);
            if video {
                let h = tapelib_media_gstreamer::health(&src, Duration::from_secs(3600));
                self.report(c, h.ok, h.frames, h.error.clone())?;
                if !h.ok {
                    p.quarantined += 1;
                    return Ok(());
                }
            }
            for job in jobs {
                let (kind, version, ext) = job.kind();
                let out = dir.join(format!("{}.{ext}", job.name()));
                let started = Instant::now();
                match job.make(c, &src, &out) {
                    Ok(made) => {
                        let job_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
                        let total_ms =
                            self.used_compute_ms.fetch_add(job_ms, Ordering::Relaxed) + job_ms;
                        let job_ms_s = job_ms.to_string();
                        let total_ms_s = total_ms.to_string();
                        self.client
                            .put_file(&format!("/v1/derived/{c}/{}", job.name()), &out)?;
                        self.client.post_json_with_headers::<_, serde_json::Value>(
                            &format!("/v1/derived/{c}/{}", job.name()),
                            &serde_json::json!({ "kind": kind, "recipes_version": version, "ext": ext, "made": made, "tool": TOOL }),
                            &[
                                ("x-tapelib-job-ms", &job_ms_s),
                                ("x-tapelib-worker-used-ms", &total_ms_s),
                            ],
                        )?;
                        p.made += 1;
                    }
                    // Nothing vouched for the decode: this file cannot be read by this tool.
                    Err(e) if !video => {
                        self.report(c, false, 0, Some(format!("{}: {e}", job.name())))?;
                        p.quarantined += 1;
                        return Ok(());
                    }
                    Err(e) => p.errors.push(format!("{c} {}: {e}", job.name())),
                }
            }
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&dir);
        r
    }

    /// Runs forever (or `max_passes` times).
    pub fn run(&self, max_passes: Option<usize>) -> Res<()> {
        let mut n = 0;
        loop {
            match self.pass() {
                Ok(p) if p.made + p.quarantined + p.errors.len() > 0 => eprintln!(
                    "tapelib-worker: {}",
                    serde_json::to_string(&p).unwrap_or_default()
                ),
                Ok(_) => {}
                Err(e) => eprintln!("tapelib-worker: {e}"),
            }
            n += 1;
            if max_passes.is_some_and(|m| n >= m) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_secs(self.cfg.interval_s));
        }
    }
}

fn tempfile_dir(scratch: &std::path::Path, c: &ContentId) -> std::io::Result<PathBuf> {
    let d = scratch.join(c.to_string());
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d)?;
    Ok(d)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
