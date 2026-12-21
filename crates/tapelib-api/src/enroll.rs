//! Single-artifact CSR-based mTLS certificate enrollment (`tapelib-enroll://v1/...`).
//!
//! Inspired by RFC 7030 (EST) with out-of-band CA fingerprint pinning:
//! 1. An admin creates a short-lived, single-use enrollment bundle (`tapelib-enroll://v1/...`)
//!    carrying the server URL(s), the CA's SHA-256 fingerprint (`ca_fp`), a 128-bit random token,
//!    and the assigned `(name, role)`. The server stores only `blake3(token)`.
//! 2. The enrolling device parses the artifact, generates a fresh ECDSA P-256 keypair + PKCS#10
//!    CSR locally (the private key never leaves the device), verifies the server's CA against
//!    `ca_fp` (zero TOFU), and redeems `{ token, csr_pem }` at `POST /v1/enroll/redeem`.
//! 3. The server validates `blake3(token)` in constant time, burns the token atomically, signs the
//!    CSR public key with `CN = <role>:<name>`, and returns `{ ca_pem, cert_pem }`.

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use ring::rand::{SecureRandom as _, SystemRandom};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;

use crate::{Role, pki};

pub const ENROLL_PREFIX: &str = "tapelib-enroll://v1/";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid enrollment URI: {0}")]
    Uri(String),
    #[error("CA fingerprint mismatch: expected {expected}, got {actual}")]
    FingerprintMismatch { expected: String, actual: String },
    #[error("pki: {0}")]
    Pki(#[from] pki::Error),
    #[error("http: {0}")]
    Http(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// The single trusted artifact handed to a new device (`tapelib-enroll://v1/<base64url>`).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentBundle {
    /// Direct mTLS server URL to use after enrollment (e.g. `https://10.0.10.209:7443`).
    pub server: String,
    /// Optional HTTPS reverse-proxy URL (e.g. `https://tape.erik.gdn`) for redemption over WebPKI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enroll_url: Option<String>,
    /// Lowercase hex SHA-256 fingerprint of the tapelib CA certificate DER.
    pub ca_fp: String,
    /// 128-bit cryptographically random single-use secret (base64url, unpadded).
    pub token: String,
    /// Client identity name (embedded in `CN = <role>:<name>`).
    pub name: String,
    /// Assigned role (enforced by server).
    pub role: Role,
    /// RFC 3339 UTC expiry timestamp.
    pub expires_at: String,
}

impl EnrollmentBundle {
    pub fn to_uri(&self) -> Result<String, Error> {
        let json = serde_json::to_vec(self).map_err(|e| Error::Uri(e.to_string()))?;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
        Ok(format!("{ENROLL_PREFIX}{b64}"))
    }

    pub fn from_uri(uri: &str) -> Result<Self, Error> {
        let trimmed = uri.trim();
        let b64 = trimmed
            .strip_prefix(ENROLL_PREFIX)
            .ok_or_else(|| Error::Uri(format!("must start with {ENROLL_PREFIX}")))?;
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(b64)
            .map_err(|e| Error::Uri(format!("base64url decode failed: {e}")))?;
        let bundle: Self =
            serde_json::from_slice(&json).map_err(|e| Error::Uri(format!("json invalid: {e}")))?;
        if bundle.ca_fp.len() != 64 || !bundle.ca_fp.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error::Uri("ca_fp must be 64 hex chars (SHA-256)".into()));
        }
        if bundle.token.len() < 16 {
            return Err(Error::Uri("token too short".into()));
        }
        if bundle.name.is_empty() || bundle.name.contains(':') {
            return Err(Error::Uri("invalid client name".into()));
        }
        Ok(bundle)
    }
}

/// `POST /v1/enroll/tokens` request body (Admin only).
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateTokenReq {
    pub name: String,
    pub role: Role,
    /// Direct mTLS server URL to embed in the bundle (e.g. `https://10.0.10.209:7443`).
    pub server: String,
    /// Optional reverse-proxy URL (e.g. `https://tape.erik.gdn`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enroll_url: Option<String>,
    /// Token lifetime in seconds (default 600, clamped to 60..=3600).
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

/// `POST /v1/enroll/tokens` response body.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateTokenResp {
    pub uri: String,
    pub bundle: EnrollmentBundle,
}

/// `POST /v1/enroll/redeem` request body.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedeemReq {
    pub token: String,
    pub csr_pem: String,
}

/// `POST /v1/enroll/redeem` response body.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedeemResp {
    pub ca_pem: String,
    pub cert_pem: String,
    pub name: String,
    pub role: Role,
}

/// Result of a completed local enrollment.
#[derive(Debug, Clone)]
pub struct Enrolled {
    pub server: String,
    pub name: String,
    pub role: Role,
    pub tls_dir: std::path::PathBuf,
}

/// Generates a 128-bit random token (base64url, unpadded).
pub fn random_token() -> Result<String, Error> {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Http("CSPRNG failure".into()))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// BLAKE3 digest of a raw enrollment token (stored server-side instead of plaintext).
#[must_use]
pub fn token_hash(token: &str) -> [u8; 32] {
    *blake3::hash(token.as_bytes()).as_bytes()
}

/// Constant-time equality check for two 32-byte token digests.
#[must_use]
pub fn hash_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    bool::from(a.ct_eq(b))
}

/// Executes the full client-side enrollment flow from a single `tapelib-enroll://v1/...` URI,
/// writing `ca.pem`, `<name>.pem`, and `<name>.key` (`0600`) into `out_dir`.
///
/// The private key is generated locally and never transmitted.
pub fn redeem_to_dir(uri: &str, out_dir: &Path) -> Result<Enrolled, Error> {
    let bundle = EnrollmentBundle::from_uri(uri)?;
    let (key_pem, csr_pem) = pki::generate_key_and_csr(&bundle.name)?;

    let req = RedeemReq {
        token: bundle.token.clone(),
        csr_pem,
    };

    let resp: RedeemResp = if let Some(proxy_base) = &bundle.enroll_url {
        // Redeem through the WebPKI HTTPS proxy, then verify the returned CA against ca_fp.
        let http = reqwest::blocking::Client::builder()
            .use_rustls_tls()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| Error::Http(e.to_string()))?;
        let url = format!("{}/v1/enroll/redeem", proxy_base.trim_end_matches('/'));
        let r = http
            .post(url)
            .json(&req)
            .send()
            .map_err(|e| Error::Http(e.to_string()))?;
        if !r.status().is_success() {
            let status = r.status();
            let text = r.text().unwrap_or_default();
            return Err(Error::Http(format!("{status}: {text}")));
        }
        r.json().map_err(|e| Error::Http(e.to_string()))?
    } else {
        // Direct bootstrap:
        // Step 1: fetch public CA cert (no secret sent), pin its SHA-256 against bundle.ca_fp.
        let bootstrap_http = reqwest::blocking::Client::builder()
            .use_rustls_tls()
            .danger_accept_invalid_certs(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| Error::Http(e.to_string()))?;
        let ca_url = format!("{}/v1/enroll/ca", bundle.server.trim_end_matches('/'));
        let ca_resp = bootstrap_http
            .get(ca_url)
            .send()
            .map_err(|e| Error::Http(e.to_string()))?;
        if !ca_resp.status().is_success() {
            return Err(Error::Http(format!(
                "GET /v1/enroll/ca: {}",
                ca_resp.status()
            )));
        }
        let ca_pem = ca_resp.text().map_err(|e| Error::Http(e.to_string()))?;
        let actual_fp = pki::cert_fingerprint_sha256(&ca_pem)?;
        if !actual_fp.eq_ignore_ascii_case(&bundle.ca_fp) {
            return Err(Error::FingerprintMismatch {
                expected: bundle.ca_fp.to_ascii_lowercase(),
                actual: actual_fp,
            });
        }

        // Step 2: build a strictly verified TLS client pinned ONLY to the verified CA, then redeem.
        let ca_cert = reqwest::Certificate::from_pem(ca_pem.as_bytes())
            .map_err(|e| Error::Http(e.to_string()))?;
        let pinned_http = reqwest::blocking::Client::builder()
            .use_rustls_tls()
            .tls_built_in_root_certs(false)
            .add_root_certificate(ca_cert)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| Error::Http(e.to_string()))?;
        let redeem_url = format!("{}/v1/enroll/redeem", bundle.server.trim_end_matches('/'));
        let r = pinned_http
            .post(redeem_url)
            .json(&req)
            .send()
            .map_err(|e| Error::Http(e.to_string()))?;
        if !r.status().is_success() {
            let status = r.status();
            let text = r.text().unwrap_or_default();
            return Err(Error::Http(format!("{status}: {text}")));
        }
        r.json().map_err(|e| Error::Http(e.to_string()))?
    };

    // Always verify the returned CA matches the pinned fingerprint from the trusted artifact.
    let actual_fp = pki::cert_fingerprint_sha256(&resp.ca_pem)?;
    if !actual_fp.eq_ignore_ascii_case(&bundle.ca_fp) {
        return Err(Error::FingerprintMismatch {
            expected: bundle.ca_fp.to_ascii_lowercase(),
            actual: actual_fp,
        });
    }

    std::fs::create_dir_all(out_dir)?;
    std::fs::write(out_dir.join("ca.pem"), &resp.ca_pem)?;
    std::fs::write(out_dir.join(format!("{}.pem", resp.name)), &resp.cert_pem)?;
    pki::write_private(&out_dir.join(format!("{}.key", resp.name)), &key_pem)?;

    Ok(Enrolled {
        server: bundle.server,
        name: resp.name,
        role: resp.role,
        tls_dir: out_dir.to_path_buf(),
    })
}
