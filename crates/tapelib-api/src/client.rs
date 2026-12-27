//! A blocking client of the v1 API; implements [`tapelib_ingest::Target`].

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use reqwest::blocking::{Body, Client as Http, Response};
use reqwest::{Certificate, Identity, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tapelib_core::event::{AgentClock, Verification};
use tapelib_core::id::{ContentId, IngestId};
use tapelib_core::ingest::{CarrierFacts, WalkAccounting};
use tapelib_core::wire::{Offered, Sealed, SourceEvidence};
use tapelib_ingest::{Error, Result, Target};

use crate::{ApiError, Begin, Health, IngestStatus, ScannedBody};

#[derive(Debug, Clone)]
pub struct Client {
    base: String,
    http: Http,
}

fn err(e: impl std::fmt::Display) -> Error {
    Error::Target(e.to_string())
}

fn encode_query_component(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

impl Client {
    /// `base` like `https://nas.tapelib:7443`; PEM files for the CA and this client's identity.
    pub fn new(base: &str, ca: &Path, cert: &Path, key: &Path) -> Result<Self> {
        Self::new_with_headers(base, ca, cert, key, &[])
    }

    /// Like [`Client::new`], attaching extra default HTTP headers to every request (e.g.
    /// `x-tapelib-hw` from a worker node).
    pub fn new_with_headers(
        base: &str,
        ca: &Path,
        cert: &Path,
        key: &Path,
        headers: &[(&str, &str)],
    ) -> Result<Self> {
        let read = |p: &Path| std::fs::read(p).map_err(|e| err(format!("{}: {e}", p.display())));
        let ca = Certificate::from_pem(&read(ca)?).map_err(err)?;
        let mut pem = read(cert)?;
        pem.extend_from_slice(&read(key)?);
        let id = Identity::from_pem(&pem).map_err(err)?;
        let mut default_headers = reqwest::header::HeaderMap::new();
        for (k, v) in headers {
            if let (Ok(name), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(k.as_bytes()),
                reqwest::header::HeaderValue::from_str(v),
            ) {
                default_headers.insert(name, val);
            }
        }
        let http = Http::builder()
            .use_rustls_tls()
            .tls_built_in_root_certs(false)
            .add_root_certificate(ca)
            .identity(id)
            .default_headers(default_headers)
            .connect_timeout(Duration::from_secs(10))
            // No overall timeout (a seal or a large upload may take long), but a dead link
            // must fail the request instead of hanging it for the kernel's ~15 minutes of
            // retransmissions: unacknowledged data for 60 s, or 3 lost keepalives while waiting
            // for an answer, ends the connection and the agent retries (resuming).
            .timeout(None)
            .tcp_user_timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(15))
            .tcp_keepalive_interval(Duration::from_secs(5))
            .tcp_keepalive_retries(3)
            .build()
            .map_err(err)?;
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            http,
        })
    }

    /// Standard HTTPS client using system root certificates (for reverse-proxied deployments
    /// such as `https://tape.erik.gdn` where the proxy terminates TLS and injects mTLS).
    pub fn new_https(base: &str) -> Result<Self> {
        let http = Http::builder()
            .use_rustls_tls()
            .connect_timeout(Duration::from_secs(10))
            .timeout(None)
            .tcp_user_timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(15))
            .tcp_keepalive_interval(Duration::from_secs(5))
            .tcp_keepalive_retries(3)
            .build()
            .map_err(err)?;
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            http,
        })
    }

    /// HTTPS client pinned to a private CA without a client certificate (used for testing
    /// unauthenticated rejection and public enrollment endpoints).
    pub fn new_ca_only(base: &str, ca: &Path) -> Result<Self> {
        let ca = Certificate::from_pem(
            &std::fs::read(ca).map_err(|e| err(format!("{}: {e}", ca.display())))?,
        )
        .map_err(err)?;
        let http = Http::builder()
            .use_rustls_tls()
            .tls_built_in_root_certs(false)
            .add_root_certificate(ca)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Some(Duration::from_secs(30)))
            .build()
            .map_err(err)?;
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            http,
        })
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Fetches a binary response body (e.g. a thumbnail or sprite sheet).
    pub fn get_bytes(&self, p: &str) -> Result<Vec<u8>> {
        let r = Self::check(self.http.get(self.url(p)).send().map_err(err)?)?;
        r.bytes().map(|b| b.to_vec()).map_err(err)
    }

    /// Fetches a binary response body along with lowercase response headers (e.g. sprite sheet
    /// `x-sprite-*` grid geometry).
    pub fn get_bytes_with_headers(
        &self,
        p: &str,
    ) -> Result<(Vec<u8>, std::collections::BTreeMap<String, String>)> {
        let r = Self::check(self.http.get(self.url(p)).send().map_err(err)?)?;
        let headers = r
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|val| (k.as_str().to_ascii_lowercase(), val.to_owned()))
            })
            .collect();
        let bytes = r.bytes().map(|b| b.to_vec()).map_err(err)?;
        Ok((bytes, headers))
    }

    /// Opens a streaming GET response as a blocking `Read` (e.g. live fragmented-MP4 preview).
    pub fn open_stream(&self, p: &str) -> Result<Box<dyn std::io::Read + Send>> {
        let r = Self::check(self.http.get(self.url(p)).send().map_err(err)?)?;
        Ok(Box::new(r))
    }

    fn url(&self, p: &str) -> String {
        format!("{}{p}", self.base)
    }

    fn check(r: Response) -> Result<Response> {
        if r.status().is_success() {
            return Ok(r);
        }
        let status = r.status();
        let body: Option<ApiError> = r.json().ok();
        Err(match body {
            Some(ApiError {
                failure: Some(f), ..
            }) => Error::Failed(f),
            Some(ApiError { have: Some(h), .. }) => Error::Offset(h),
            Some(e) => Error::Target(format!("{status}: {} ({})", e.message, e.code)),
            None => Error::Target(format!("{status}")),
        })
    }

    fn post<B: Serialize + ?Sized, T: DeserializeOwned>(&self, p: &str, body: &B) -> Result<T> {
        let r = self.http.post(self.url(p)).json(body).send().map_err(err)?;
        Self::check(r)?.json().map_err(err)
    }

    /// POSTs JSON and returns `Ok(None)` on `204 No Content`, otherwise parses `T`.
    pub fn post_json_optional<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        p: &str,
        body: &B,
    ) -> Result<Option<T>> {
        let r = self.http.post(self.url(p)).json(body).send().map_err(err)?;
        if r.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        Self::check(r)?.json().map(Some).map_err(err)
    }

    /// Streams a local file to `PUT p` with an extra request header (e.g. `x-tapelib-lease-token`).
    pub fn put_file_with_header(
        &self,
        p: &str,
        file: &Path,
        header_name: &str,
        header_val: &str,
    ) -> Result<()> {
        let f = std::fs::File::open(file).map_err(err)?;
        let len = f.metadata().map_err(err)?.len();
        let r = self
            .http
            .put(self.url(p))
            .header(header_name, header_val)
            .header("content-type", "application/octet-stream")
            .body(Body::sized(f, len))
            .send()
            .map_err(err)?;
        Self::check(r)?;
        Ok(())
    }

    /// Downloads `GET p` with an extra request header into `dest`.
    pub fn download_with_header(
        &self,
        p: &str,
        dest: &Path,
        header_name: &str,
        header_val: &str,
    ) -> Result<u64> {
        let mut r = Self::check(
            self.http
                .get(self.url(p))
                .header(header_name, header_val)
                .send()
                .map_err(err)?,
        )?;
        let mut out = std::fs::File::create(dest).map_err(err)?;
        std::io::copy(&mut r, &mut out).map_err(err)
    }

    /// POSTs raw bytes (a project file as sent, hashed by the server as is).
    pub fn post_bytes<T: DeserializeOwned>(&self, p: &str, body: Vec<u8>) -> Result<T> {
        let r = self
            .http
            .post(self.url(p))
            .header("content-type", "application/octet-stream")
            .body(body)
            .send()
            .map_err(err)?;
        Self::check(r)?.json().map_err(err)
    }

    pub fn get<T: DeserializeOwned>(&self, p: &str) -> Result<T> {
        let r = self.http.get(self.url(p)).send().map_err(err)?;
        Self::check(r)?.json().map_err(err)
    }

    pub fn get_text(&self, p: &str) -> Result<String> {
        let r = self.http.get(self.url(p)).send().map_err(err)?;
        Self::check(r)?.text().map_err(err)
    }

    pub fn health(&self) -> Result<Health> {
        let r = self
            .http
            .get(self.url("/v1/health"))
            .timeout(Duration::from_secs(10))
            .send()
            .map_err(err)?;
        Self::check(r)?.json().map_err(err)
    }

    pub fn status(&self, id: IngestId) -> Result<IngestStatus> {
        self.get(&format!("/v1/ingests/{id}"))
    }

    /// Like [`Client::status`], asking the server to compute the protection level without
    /// counting `exclude_location` (used before reclaiming a travel store).
    pub fn status_excluding(&self, id: IngestId, exclude_location: &str) -> Result<IngestStatus> {
        let encoded = encode_query_component(exclude_location);
        self.get(&format!("/v1/ingests/{id}?exclude_location={encoded}"))
    }

    pub fn ingests(&self) -> Result<Vec<IngestStatus>> {
        self.get("/v1/ingests")
    }

    /// Reports verification results of a location the caller checked (agent, verifier).
    /// Large ID lists are automatically chunked to stay well within HTTP body limits.
    pub fn report_verification(&self, v: &Verification) -> Result<()> {
        const CHUNK: usize = 5_000;
        if v.ok.len() <= CHUNK && v.failed.len() <= CHUNK {
            return self
                .post::<_, serde_json::Value>("/v1/verifications", v)
                .map(|_| ());
        }
        for ok_chunk in v.ok.chunks(CHUNK) {
            let part = Verification {
                location: v.location.clone(),
                method: v.method,
                ok: ok_chunk.to_vec(),
                failed: vec![],
                tool: v.tool.clone(),
                uncached: v.uncached,
                copy_id: v.copy_id,
                generation: v.generation.clone(),
            };
            self.post::<_, serde_json::Value>("/v1/verifications", &part)?;
        }
        for fail_chunk in v.failed.chunks(CHUNK) {
            let part = Verification {
                location: v.location.clone(),
                method: v.method,
                ok: vec![],
                failed: fail_chunk.to_vec(),
                tool: v.tool.clone(),
                uncached: v.uncached,
                copy_id: v.copy_id,
                generation: v.generation.clone(),
            };
            self.post::<_, serde_json::Value>("/v1/verifications", &part)?;
        }
        Ok(())
    }

    /// Typed voluntary travel-copy retirement (`POST /v1/reclaim`, ADR 0017).
    /// Returns `Ok(Some(decision))` when authorized (or idempotently already retired), or
    /// `Ok(None)` if home refused with `409 Conflict` because removing this copy would drop a
    /// content below `SafeToFormat`.
    pub fn try_reclaim(
        &self,
        req: &tapelib_core::wire::ReclaimBody,
    ) -> Result<Option<tapelib_core::wire::ReclaimResponse>> {
        let r = self
            .http
            .post(self.url("/v1/reclaim"))
            .json(req)
            .send()
            .map_err(err)?;
        if r.status() == StatusCode::CONFLICT {
            return Ok(None);
        }
        let resp = Self::check(r)?
            .json::<tapelib_core::wire::ReclaimResponse>()
            .map_err(err)?;
        Ok(Some(resp))
    }

    /// Requests atomic voluntary travel-copy withdrawal at home (`POST /v1/verifications` with a
    /// `... reclaim` tool). Returns `Ok(true)` if home authorized and recorded the withdrawal
    /// (including idempotent retries), `Ok(false)` if home refused with `409 Conflict` because
    /// removing this copy would drop a content below `SafeToFormat`.
    pub fn try_reclaim_verification(&self, v: &Verification) -> Result<bool> {
        let r = self
            .http
            .post(self.url("/v1/verifications"))
            .json(v)
            .send()
            .map_err(err)?;
        if r.status() == StatusCode::CONFLICT {
            return Ok(false);
        }
        Self::check(r)?;
        Ok(true)
    }

    /// Generic POST for admin calls.
    pub fn post_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        p: &str,
        body: &B,
    ) -> Result<T> {
        self.post(p, body)
    }

    /// POSTs JSON with additional per-request headers (e.g. worker compute-time telemetry).
    pub fn post_json_with_headers<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        p: &str,
        body: &B,
        headers: &[(&str, &str)],
    ) -> Result<T> {
        let mut req = self.http.post(self.url(p)).json(body);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let r = req.send().map_err(err)?;
        Self::check(r)?.json().map_err(err)
    }

    /// Downloads a resource to a file (synced), e.g. `/v1/contents/{id}`.
    pub fn download(&self, p: &str, out: &Path) -> Result<u64> {
        let mut r = Self::check(self.http.get(self.url(p)).send().map_err(err)?)?;
        let mut f = std::fs::File::create(out).map_err(err)?;
        let n = std::io::copy(&mut r, &mut f).map_err(err)?;
        f.sync_all().map_err(err)?;
        Ok(n)
    }

    /// `PUT`s a file as the request body (streamed).
    pub fn put_file(&self, p: &str, file: &Path) -> Result<serde_json::Value> {
        let f = std::fs::File::open(file).map_err(err)?;
        let len = f.metadata().map_err(err)?.len();
        let body = Body::sized(ReadBody(Box::new(f)), len);
        let r = self.http.put(self.url(p)).body(body).send().map_err(err)?;
        Self::check(r)?.json().map_err(err)
    }

    /// `PUT`s a JSON body and decodes the JSON response.
    pub fn put_json<B: serde::Serialize + ?Sized, T: serde::de::DeserializeOwned>(
        &self,
        p: &str,
        body: &B,
    ) -> Result<T> {
        let r = self.http.put(self.url(p)).json(body).send().map_err(err)?;
        Self::check(r)?.json().map_err(err)
    }

    /// `DELETE` (admin; refused for agents).
    pub fn delete(&self, p: &str) -> Result<serde_json::Value> {
        let r = self.http.delete(self.url(p)).send().map_err(err)?;
        Self::check(r)?.json().map_err(err)
    }
}

/// Streams a reader as the request body without buffering it all.
struct ReadBody(Box<dyn Read + Send>);

impl Read for ReadBody {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Target for Client {
    fn name(&self) -> String {
        self.base.clone()
    }
    fn begin(
        &mut self,
        source_kind: &str,
        carrier: CarrierFacts,
        agent: AgentClock,
        read_only: bool,
    ) -> Result<IngestId> {
        let b = Begin {
            source_kind: source_kind.to_owned(),
            carrier,
            agent,
            read_only,
        };
        let v: serde_json::Value = self.post("/v1/ingests", &b)?;
        v["id"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| err("no id in response"))
    }
    fn scanned(
        &mut self,
        id: IngestId,
        walk: WalkAccounting,
        collisions: Vec<Vec<Vec<u8>>>,
    ) -> Result<()> {
        self.post::<_, serde_json::Value>(
            &format!("/v1/ingests/{id}/scanned"),
            &ScannedBody { walk, collisions },
        )
        .map(|_| ())
    }
    fn offer(&mut self, id: IngestId, files: Vec<Offered>) -> Result<Vec<ContentId>> {
        const CHUNK: usize = 2_500;
        if files.len() <= CHUNK {
            return self.post(&format!("/v1/ingests/{id}/offer"), &files);
        }
        let mut missing = std::collections::BTreeSet::new();
        for (idx, chunk) in files.chunks(CHUNK).enumerate() {
            let path = if idx == 0 {
                format!("/v1/ingests/{id}/offer")
            } else {
                format!("/v1/ingests/{id}/offer?append=true")
            };
            let part: Vec<ContentId> = self.post(&path, chunk)?;
            missing.extend(part);
        }
        Ok(missing.into_iter().collect())
    }
    fn staged_len(&mut self, c: ContentId) -> Result<u64> {
        let v: serde_json::Value = self.get(&format!("/v1/contents/{c}/staged"))?;
        v["len"].as_u64().ok_or_else(|| err("no len"))
    }
    fn receive(&mut self, c: ContentId, offset: u64, body: &mut dyn Read) -> Result<u64> {
        // The body must be 'static + Send: read it in chunks of up to 64 MiB per request.
        const CHUNK: u64 = 64 << 20;
        let mut off = offset;
        loop {
            let mut buf = Vec::new();
            let n = Read::take(&mut *body, CHUNK)
                .read_to_end(&mut buf)
                .map_err(Error::Source)?;
            if n == 0 && off >= c.size {
                return Ok(off);
            }
            let len = buf.len() as u64;
            let r = self
                .http
                .put(self.url(&format!("/v1/contents/{c}?offset={off}")))
                .body(Body::sized(
                    ReadBody(Box::new(std::io::Cursor::new(buf))),
                    len,
                ))
                .send()
                .map_err(err)?;
            let v: serde_json::Value = Self::check(r)?.json().map_err(err)?;
            off = v["len"].as_u64().ok_or_else(|| err("no len"))?;
            if off >= c.size || n == 0 {
                return Ok(off);
            }
        }
    }
    fn staged(&mut self, id: IngestId) -> Result<()> {
        self.post::<_, serde_json::Value>(&format!("/v1/ingests/{id}/staged"), &())
            .map(|_| ())
    }
    fn verify(&mut self, id: IngestId, ev: &SourceEvidence) -> Result<Option<String>> {
        let v: serde_json::Value = self.post(&format!("/v1/ingests/{id}/verify"), ev)?;
        Ok(v["reduced_guarantee"].as_str().map(str::to_owned))
    }
    fn seal(&mut self, id: IngestId) -> Result<Sealed> {
        self.post(&format!("/v1/ingests/{id}/seal"), &())
    }
    fn state(&mut self, id: IngestId) -> Result<Option<String>> {
        match self
            .http
            .get(self.url(&format!("/v1/ingests/{id}")))
            .send()
            .map_err(err)?
        {
            r if r.status() == StatusCode::NOT_FOUND => Ok(None),
            r => Ok(Some(
                Self::check(r)?.json::<IngestStatus>().map_err(err)?.state,
            )),
        }
    }
}

/// Server-sent events from `GET /v1/events`: (event name, data) pairs, blocking.
pub struct Events(std::io::BufReader<reqwest::blocking::Response>);

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Events")
    }
}

impl Iterator for Events {
    type Item = (String, String);
    fn next(&mut self) -> Option<Self::Item> {
        use std::io::BufRead as _;
        let (mut event, mut data) = (String::from("message"), String::new());
        loop {
            let mut line = String::new();
            if self.0.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if data.is_empty() {
                    continue;
                }
                return Some((event, data));
            }
            if let Some(v) = line.strip_prefix("event:") {
                v.trim().clone_into(&mut event);
            } else if let Some(v) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(v.strip_prefix(' ').unwrap_or(v));
            }
        }
    }
}

impl Client {
    /// Subscribes to journal events (no read timeout applies to the stream).
    pub fn events(&self) -> Result<Events> {
        let r = self
            .http
            .get(self.url("/v1/events"))
            .timeout(std::time::Duration::from_hours(365 * 24))
            .send()
            .map_err(err)?;
        Ok(Events(std::io::BufReader::new(Self::check(r)?)))
    }
}
