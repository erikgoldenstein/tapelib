//! vidlib-worker: pull-based derivative jobs (PLAN 2D). Runs on the GPU node (or anywhere):
//! asks the server which originals lack a proxy for each configured recipe, fetches the
//! original into scratch, checks decode health, encodes under the proxy contract, uploads,
//! and the server hashes and places the result. A file that fails to decode is reported once
//! (quarantine: not offered again to the same tool version) and never blocks the queue.

use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use vidlib_api::Client;
use vidlib_core::event::Health;
use vidlib_core::id::ContentId;
use vidlib_media_gstreamer::proxy::{self, RECIPES_VERSION, Recipe};

pub const TOOL: &str = concat!("vidlib-worker ", env!("CARGO_PKG_VERSION"));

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
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub url: String,
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

fn default_recipes() -> Vec<String> {
    vec![proxy::DEFAULT.into()]
}
fn default_interval() -> u64 {
    30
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
        vidlib_media_gstreamer::init()?;
        let s = &cfg.server;
        let client = Client::new(&s.url, &s.ca, &s.cert, &s.key)?;
        std::fs::create_dir_all(&cfg.scratch)?;
        Ok(Self { cfg, client })
    }

    /// One pass over every recipe's queue.
    pub fn pass(&self) -> Res<Pass> {
        let mut p = Pass::default();
        for name in &self.cfg.recipes {
            let recipe = Recipe::find(name).ok_or_else(|| format!("unknown recipe {name}"))?;
            let jobs: Vec<ContentId> = self.client.get(&format!(
                "/v1/jobs/proxies?recipe={name}&version={RECIPES_VERSION}&tool={}",
                TOOL.replace(' ', "%20")
            ))?;
            for c in jobs {
                match self.job(c, &recipe) {
                    Ok(true) => p.made += 1,
                    Ok(false) => p.quarantined += 1,
                    Err(e) => p.errors.push(format!("{c} {name}: {e}")),
                }
            }
        }
        Ok(p)
    }

    /// Ok(false): the original does not decode (reported, quarantined).
    fn job(&self, c: ContentId, recipe: &Recipe) -> Res<bool> {
        let dir = tempfile_dir(&self.cfg.scratch, &c)?;
        let src = dir.join("original");
        self.client.download(&format!("/v1/contents/{c}"), &src)?;
        let h = vidlib_media_gstreamer::health(&src, Duration::from_secs(3600));
        self.client.post_json::<_, serde_json::Value>(
            "/v1/health-reports",
            &Health {
                content: c,
                ok: h.ok,
                frames: h.frames,
                error: h.error.clone(),
                tool: TOOL.into(),
            },
        )?;
        if !h.ok {
            let _ = std::fs::remove_dir_all(&dir);
            return Ok(false);
        }
        let (_, ext) = recipe.container();
        let out = dir.join(format!("proxy.{ext}"));
        let made = proxy::make(&src, recipe, &c.to_string(), &out)?;
        self.client
            .put_file(&format!("/v1/derived/{c}/{}", recipe.name), &out)?;
        self.client.post_json::<_, serde_json::Value>(
            &format!("/v1/derived/{c}/{}", recipe.name),
            &serde_json::json!({ "kind": "proxy", "recipes_version": RECIPES_VERSION, "ext": ext, "made": made, "tool": TOOL }),
        )?;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(true)
    }

    /// Runs forever (or `max_passes` times).
    pub fn run(&self, max_passes: Option<usize>) -> Res<()> {
        let mut n = 0;
        loop {
            match self.pass() {
                Ok(p) if p.made + p.quarantined + p.errors.len() > 0 => eprintln!(
                    "vidlib-worker: {}",
                    serde_json::to_string(&p).unwrap_or_default()
                ),
                Ok(_) => {}
                Err(e) => eprintln!("vidlib-worker: {e}"),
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
