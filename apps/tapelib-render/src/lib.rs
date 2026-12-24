//! tapelib-render: pull-based render jobs (PLAN 4.4). Asks the server for projects without a
//! render, fetches the resolved plan and the originals it uses into scratch, renders with the
//! configured [`Renderer`], and uploads; the server hashes, moves into place and journals the
//! render with its lineage. A worker killed mid-job leaves only a partial upload in
//! `derived/.incoming/`, which the next pass overwrites: no partial render reaches the library.
//!
//! Renderers are a port. `native` (GStreamer, frame-accurate cuts, trims, speed and gaps) and
//! `fake` (writes the expanded plan: the reference for the conformance suite and the cheapest
//! end-to-end check) ship here; an editor-specific renderer is an adapter behind the same trait.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tapelib_api::Client;
use tapelib_core::id::ContentId;
use tapelib_edit::{Plan, Segment};

pub const TOOL: &str = concat!("tapelib-render ", env!("CARGO_PKG_VERSION"));

type Res<T> = Result<T, Box<dyn std::error::Error>>;

/// A renderer: the plan over local originals into `out`. Returns its report (lineage facts).
pub trait Renderer: Send + Sync {
    fn name(&self) -> String;
    fn ext(&self) -> &'static str;
    fn render(
        &self,
        plan: &Plan,
        originals: &BTreeMap<ContentId, PathBuf>,
        out: &Path,
    ) -> Res<serde_json::Value>;

    /// Renders `plan` with optional local `.cube` 3D LUT files keyed by `lut_id`.
    fn render_with_luts(
        &self,
        plan: &Plan,
        originals: &BTreeMap<ContentId, PathBuf>,
        _luts: &BTreeMap<String, PathBuf>,
        out: &Path,
    ) -> Res<serde_json::Value> {
        self.render(plan, originals, out)
    }
}

/// Writes the expanded plan: per output frame, the content and the source time it shows.
#[derive(Debug, Clone, Copy, Default)]
pub struct Fake;

/// One output frame of a plan: `None` is black (a gap).
pub type FrameRef = Option<(ContentId, f64)>;

/// Every output frame of a plan with the source time the OTIO rule selects (before snapping to
/// a real source frame, which needs the file).
#[must_use]
pub fn expand(plan: &Plan) -> Vec<FrameRef> {
    let mut v = Vec::new();
    for s in &plan.segments {
        match s {
            Segment::Gap { frames } => v.extend((0..*frames).map(|_| None)),
            Segment::Clip {
                content,
                start_s,
                frames,
                speed,
                ..
            } => {
                #[allow(clippy::cast_precision_loss)]
                v.extend(
                    (0..*frames).map(|i| Some((*content, start_s + i as f64 * speed / plan.rate))),
                );
            }
        }
    }
    v
}

impl Renderer for Fake {
    fn name(&self) -> String {
        format!("fake {}", env!("CARGO_PKG_VERSION"))
    }
    fn ext(&self) -> &'static str {
        "json"
    }
    fn render(
        &self,
        plan: &Plan,
        originals: &BTreeMap<ContentId, PathBuf>,
        out: &Path,
    ) -> Res<serde_json::Value> {
        for c in &plan.assets {
            if !originals.contains_key(c) {
                return Err(format!("original {c} missing").into());
            }
        }
        let frames = expand(plan);
        std::fs::write(
            out,
            serde_json::to_vec(&serde_json::json!({ "rate": plan.rate, "frames": frames }))?,
        )?;
        Ok(serde_json::json!({ "frames": frames.len(), "rate": plan.rate }))
    }
}

/// Frame-accurate render with GStreamer: codec and container of `recipe`, at `width`×`height`.
#[derive(Debug, Clone)]
pub struct Native {
    pub recipe: String,
    pub width: u32,
    pub height: u32,
}

impl Renderer for Native {
    fn name(&self) -> String {
        format!(
            "native-gstreamer {} {}",
            env!("CARGO_PKG_VERSION"),
            self.recipe
        )
    }
    fn ext(&self) -> &'static str {
        tapelib_media_gstreamer::proxy::Recipe::find(&self.recipe)
            .map_or("mov", |r| r.container().1)
    }
    fn render(
        &self,
        plan: &Plan,
        originals: &BTreeMap<ContentId, PathBuf>,
        out: &Path,
    ) -> Res<serde_json::Value> {
        self.render_with_luts(plan, originals, &BTreeMap::new(), out)
    }

    fn render_with_luts(
        &self,
        plan: &Plan,
        originals: &BTreeMap<ContentId, PathBuf>,
        luts: &BTreeMap<String, PathBuf>,
        out: &Path,
    ) -> Res<serde_json::Value> {
        use tapelib_media_gstreamer::render::{Step, render};
        let recipe = tapelib_media_gstreamer::proxy::Recipe::find(&self.recipe)
            .ok_or_else(|| format!("unknown recipe {}", self.recipe))?;
        let mut steps = Vec::new();
        let mut applied_luts: Vec<String> = Vec::new();
        for s in &plan.segments {
            steps.push(match s {
                Segment::Gap { frames } => Step::Gap(*frames),
                Segment::Clip {
                    content,
                    start_s,
                    frames,
                    speed,
                    transform,
                    lut_id,
                } => {
                    let lut_path = lut_id.as_deref().and_then(|id| {
                        let p = luts.get(id)?;
                        if !applied_luts.iter().any(|x| x == id) {
                            applied_luts.push(id.to_owned());
                        }
                        Some(p.as_path())
                    });
                    Step::Clip {
                        path: originals
                            .get(content)
                            .ok_or_else(|| format!("original {content} missing"))?,
                        start_s: *start_s,
                        frames: *frames,
                        speed: *speed,
                        transform: transform.clone(),
                        lut_path,
                    }
                }
            });
        }
        let n = render(&steps, plan.rate, self.width, self.height, &recipe, out)?;
        Ok(
            serde_json::json!({ "frames": n, "rate": plan.rate, "width": self.width, "height": self.height, "recipe": self.recipe, "luts": applied_luts, "timebase_rule": "last source frame at or before start + i·speed/rate" }),
        )
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    pub scratch: PathBuf,
    /// `native` or `fake`.
    #[serde(default = "default_renderer")]
    pub renderer: String,
    #[serde(default = "default_recipe")]
    pub recipe: String,
    #[serde(default = "default_w")]
    pub width: u32,
    #[serde(default = "default_h")]
    pub height: u32,
    #[serde(default = "default_interval")]
    pub interval_s: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub url: String,
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

fn default_renderer() -> String {
    "native".into()
}
fn default_recipe() -> String {
    "h264-intra-half".into()
}
fn default_w() -> u32 {
    1920
}
fn default_h() -> u32 {
    1080
}
fn default_interval() -> u64 {
    30
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Pass {
    pub rendered: usize,
    pub errors: Vec<String>,
}

pub struct Worker {
    cfg: Config,
    client: Client,
    renderer: Box<dyn Renderer>,
    used_compute_ms: AtomicU64,
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker")
            .field("server", &self.cfg.server.url)
            .field("renderer", &self.renderer.name())
            .finish_non_exhaustive()
    }
}

impl Worker {
    pub fn new(cfg: Config) -> Res<Self> {
        let (renderer, owned_headers): (Box<dyn Renderer>, Vec<(&'static str, String)>) =
            match cfg.renderer.as_str() {
                "fake" => (
                    Box::new(Fake),
                    vec![
                        ("x-tapelib-hw", "fake".to_owned()),
                        ("x-tapelib-worker-driver", "Fake Renderer (Test)".to_owned()),
                        (
                            "x-tapelib-worker-compute",
                            format!(
                                "{} CPU threads",
                                std::thread::available_parallelism()
                                    .map_or(1, std::num::NonZeroUsize::get)
                            ),
                        ),
                    ],
                ),
                "native" => {
                    tapelib_media_gstreamer::init()?;
                    let profile = tapelib_media_gstreamer::hw::detect_worker_hardware();
                    (
                        Box::new(Native {
                            recipe: cfg.recipe.clone(),
                            width: cfg.width,
                            height: cfg.height,
                        }),
                        profile.telemetry_headers(),
                    )
                }
                r => return Err(format!("unknown renderer {r:?} (native, fake)").into()),
            };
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
            renderer,
            used_compute_ms: AtomicU64::new(0),
        })
    }

    pub fn pass(&self) -> Res<Pass> {
        let mut p = Pass::default();
        let jobs: Vec<ContentId> = self.client.get("/v1/jobs/renders")?;
        for id in jobs {
            match self.job(id) {
                Ok(()) => p.rendered += 1,
                Err(e) => {
                    let msg = e.to_string();
                    let _ = self.client.post_json::<_, serde_json::Value>(
                        &format!("/v1/renders/{id}/fail"),
                        &serde_json::json!({
                            "error": msg,
                            "tool": format!("{TOOL} / {}", self.renderer.name()),
                        }),
                    );
                    p.errors.push(format!("{id}: {msg}"));
                }
            }
        }
        Ok(p)
    }

    fn job(&self, id: ContentId) -> Res<()> {
        let plan: Plan = self.client.get(&format!("/v1/projects/{id}/plan"))?;
        let dir = self.cfg.scratch.join(id.to_string());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let res = (|| -> Res<()> {
            let mut originals = BTreeMap::new();
            for c in &plan.assets {
                let p = dir.join(c.to_string());
                self.client.download(&format!("/v1/contents/{c}"), &p)?;
                originals.insert(*c, p);
            }
            let mut luts = BTreeMap::new();
            for seg in &plan.segments {
                if let Segment::Clip {
                    lut_id: Some(lut_id),
                    ..
                } = seg
                    && !luts.contains_key(lut_id)
                {
                    let lp = dir.join(format!("lut-{lut_id}.cube"));
                    self.client.download(&format!("/v1/luts/{lut_id}"), &lp)?;
                    luts.insert(lut_id.clone(), lp);
                }
            }
            let out = dir.join(format!("render.{}", self.renderer.ext()));
            let started = Instant::now();
            let mut made = self
                .renderer
                .render_with_luts(&plan, &originals, &luts, &out)?;
            let job_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(0);
            let total_ms = self.used_compute_ms.fetch_add(job_ms, Ordering::Relaxed) + job_ms;
            let job_ms_s = job_ms.to_string();
            let total_ms_s = total_ms.to_string();
            made["project"] = serde_json::json!(id);
            made["assets"] = serde_json::json!(plan.assets);
            self.client.put_file(&format!("/v1/renders/{id}"), &out)?;
            self.client.post_json_with_headers::<_, serde_json::Value>(
                &format!("/v1/renders/{id}"),
                &serde_json::json!({ "ext": self.renderer.ext(), "made": made, "tool": format!("{TOOL} / {}", self.renderer.name()) }),
                &[
                    ("x-tapelib-job-ms", &job_ms_s),
                    ("x-tapelib-worker-used-ms", &total_ms_s),
                ],
            )?;
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&dir);
        res
    }

    pub fn run(&self, max_passes: Option<usize>) -> Res<()> {
        let mut n = 0;
        loop {
            match self.pass() {
                Ok(p) if p.rendered + p.errors.len() > 0 => eprintln!(
                    "tapelib-render: {}",
                    serde_json::to_string(&p).unwrap_or_default()
                ),
                Ok(_) => {}
                Err(e) => eprintln!("tapelib-render: {e}"),
            }
            n += 1;
            if max_passes.is_some_and(|m| n >= m) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_secs(self.cfg.interval_s));
        }
    }
}
