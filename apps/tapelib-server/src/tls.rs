//! Mutual TLS server configuration, client certificate identity extraction, and live
//! certificate revocation list (fail-closed at startup, live-reloaded on change).

use std::path::Path;
use std::sync::{Arc, Mutex};

use tapelib_api::Role;

use crate::Peer;
use crate::config::{Config, Tls};

fn load_certs(p: &Path) -> std::io::Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    use rustls::pki_types::pem::PemObject as _;
    rustls::pki_types::CertificateDer::pem_file_iter(p)
        .map_err(std::io::Error::other)?
        .collect::<Result<_, _>>()
        .map_err(std::io::Error::other)
}

#[allow(
    deprecated,
    reason = "ring keeps the build free of C toolchains; the link runs inside WireGuard"
)]
pub fn tls_config(
    cfg: &Config,
) -> Result<Arc<rustls::ServerConfig>, Box<dyn std::error::Error + Send + Sync>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    for c in load_certs(&cfg.tls.ca)? {
        roots.add(c)?;
    }
    let builder = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    );
    let verifier = if cfg.tls.ca_key.is_some() {
        builder.allow_unauthenticated().build()?
    } else {
        builder.build()?
    };
    let key = {
        use rustls::pki_types::pem::PemObject as _;
        rustls::pki_types::PrivateKeyDer::from_pem_file(&cfg.tls.key)?
    };
    let mut sc = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(verifier)
        .with_single_cert(load_certs(&cfg.tls.cert)?, key)?;
    sc.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(sc))
}

#[must_use]
pub fn peer_of(certs: Option<&[rustls::pki_types::CertificateDer<'_>]>) -> Option<Peer> {
    let der = certs?.first()?;
    let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref()).ok()?;
    let cn = cert.subject().iter_common_name().next()?.as_str().ok()?;
    let (role, name) = Role::parse(cn)?;
    let serial = cert.raw_serial().iter().fold(String::new(), |mut s, b| {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
        s
    });
    Some(Peer { role, name, serial })
}

fn norm_serial(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_hexdigit)
        .collect::<String>()
        .to_ascii_lowercase()
        .trim_start_matches('0')
        .to_owned()
}

/// Revoked serials: `tls.revoked` plus `tls.revoked_file`, which is re-read whenever it
/// changes, so revoking a stolen laptop's certificate needs no restart.
#[derive(Debug, Default)]
pub struct Revocations(Mutex<(Option<std::time::SystemTime>, Vec<String>)>);

impl Revocations {
    /// Eagerly loads `tls.revoked_file` at startup; fails closed (`Err`) if configured and
    /// unreadable so the server never starts accepting revoked certificates.
    pub fn load(tls: &Tls) -> std::io::Result<Self> {
        let Some(path) = &tls.revoked_file else {
            return Ok(Self::default());
        };
        let meta = std::fs::metadata(path)?;
        let mtime = meta.modified().ok();
        let text = std::fs::read_to_string(path)?;
        let list: Vec<String> = text
            .lines()
            .map(|l| l.split('#').next().unwrap_or("").trim())
            .filter(|l| !l.is_empty())
            .map(norm_serial)
            .collect();
        tracing::info!(
            "revocation list {} loaded at startup: {} serials",
            path.display(),
            list.len()
        );
        Ok(Self(Mutex::new((mtime, list))))
    }

    pub fn is_revoked(&self, tls: &Tls, serial: &str) -> bool {
        let s = norm_serial(serial);
        if tls.revoked.iter().any(|r| norm_serial(r) == s) {
            return true;
        }
        let Some(path) = &tls.revoked_file else {
            return false;
        };
        let mut g = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if mtime.is_some() && mtime != g.0 {
            match std::fs::read_to_string(path) {
                Ok(text) => {
                    g.1 = text
                        .lines()
                        .map(|l| l.split('#').next().unwrap_or("").trim())
                        .filter(|l| !l.is_empty())
                        .map(norm_serial)
                        .collect();
                    g.0 = mtime;
                    tracing::info!("revocation list {}: {} serials", path.display(), g.1.len());
                }
                // Keep the last list read: never forget a revocation because of a bad read.
                Err(e) => tracing::error!("revocation list {}: {e}", path.display()),
            }
        } else if mtime.is_none() && g.0.is_some() {
            tracing::error!(
                "revocation list {} is gone; keeping the last one read",
                path.display()
            );
        }
        g.1.contains(&s)
    }
}

#[cfg(test)]
mod revocation_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_revocation_file_is_reread_when_it_changes() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("revoked");
        let tls = Tls {
            ca: "/ca".into(),
            ca_cert: None,
            ca_key: None,
            cert: "/c".into(),
            key: "/k".into(),
            revoked: vec!["0A".into()],
            revoked_file: Some(file.clone()),
            trusted_proxies: vec![],
        };
        let r = Revocations::default();
        assert!(r.is_revoked(&tls, "0a"));
        assert!(!r.is_revoked(&tls, "1b"));
        std::fs::write(&file, "# stolen laptop\n1B:00\n").unwrap();
        assert!(!r.is_revoked(&tls, "1b"));
        assert!(r.is_revoked(&tls, "1b00"));
        std::fs::remove_file(&file).unwrap();
        assert!(
            r.is_revoked(&tls, "1b00"),
            "a vanished list keeps its revocations"
        );
    }

    #[test]
    fn missing_revocation_file_fails_closed_at_startup() {
        let t = tempfile::tempdir().unwrap();
        let missing = t.path().join("does-not-exist.revoked");
        let tls = Tls {
            ca: "/ca".into(),
            ca_cert: None,
            ca_key: None,
            cert: "/c".into(),
            key: "/k".into(),
            revoked: vec![],
            revoked_file: Some(missing),
            trusted_proxies: vec![],
        };
        assert!(
            Revocations::load(&tls).is_err(),
            "unreadable configured revocation file must refuse startup (fail closed)"
        );
    }
}
