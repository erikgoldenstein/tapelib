//! A private CA for the homelab (no OpenSSL): `tapelib pki init` and `tapelib pki issue`.

use std::path::Path;

use base64::Engine as _;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType,
};

use crate::Role;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("pki: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("pki: {0}")]
    Io(#[from] std::io::Error),
    #[error("pki: {0}")]
    Invalid(String),
}

/// Writes sensitive key material with `0600` permissions and fsyncs it.
pub fn write_private(path: &Path, pem: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    std::io::Write::write_all(&mut f, pem.as_bytes())?;
    f.sync_all()
}

/// Computes the lowercase hex SHA-256 fingerprint of the first PEM certificate block's DER bytes.
pub fn cert_fingerprint_sha256(cert_pem: &str) -> Result<String, Error> {
    let mut in_block = false;
    let mut b64 = String::new();
    for line in cert_pem.lines() {
        let l = line.trim();
        if l == "-----BEGIN CERTIFICATE-----" {
            in_block = true;
            continue;
        }
        if l == "-----END CERTIFICATE-----" {
            break;
        }
        if in_block {
            b64.push_str(l);
        }
    }
    if b64.is_empty() {
        return Err(Error::Invalid("no PEM certificate block found".into()));
    }
    let der = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| Error::Invalid(format!("invalid PEM base64: {e}")))?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &der);
    let mut hex = String::with_capacity(64);
    for b in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

/// Generates a fresh ECDSA P-256 keypair and PKCS#10 CSR locally. The private key stays local.
pub fn generate_key_and_csr(hint_cn: &str) -> Result<(String, String), Error> {
    let key = KeyPair::generate()?;
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params.distinguished_name.push(DnType::CommonName, hint_cn);
    let csr = params.serialize_request(&key)?;
    Ok((key.serialize_pem(), csr.pem()?))
}

/// Verifies a client's PKCS#10 CSR signature and signs its public key with the tapelib CA,
/// strictly enforcing `CN = <role>:<name>`, `NoCa`, and `ClientAuth` EKU (ignoring untrusted
/// fields from the CSR).
pub fn sign_csr(
    ca_cert_pem: &str,
    ca_key_pem: &str,
    csr_pem: &str,
    role: Role,
    name: &str,
) -> Result<String, Error> {
    let ca_key = KeyPair::from_pem(ca_key_pem)?;
    let issuer = Issuer::from_ca_cert_pem(ca_cert_pem, ca_key)?;
    let mut csr = CertificateSigningRequestParams::from_pem(csr_pem)?;
    let cn = role_cn(role, name);
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    params.distinguished_name.push(DnType::CommonName, cn);
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    params.not_after = rcgen::date_time_ymd(2100, 1, 1);
    csr.params = params;
    let cert = csr.signed_by(&issuer)?;
    Ok(cert.pem())
}

fn role_cn(role: Role, name: &str) -> String {
    let r = serde_json::to_value(role)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    format!("{r}:{name}")
}

/// Creates `ca.pem` and `ca.key` in `dir`.
pub fn init(dir: &Path, name: &str) -> Result<(), Error> {
    std::fs::create_dir_all(dir)?;
    let mut p = CertificateParams::new(Vec::<String>::new())?;
    p.distinguished_name
        .push(DnType::CommonName, format!("tapelib CA {name}"));
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.not_after = rcgen::date_time_ymd(2100, 1, 1);
    let key = KeyPair::generate()?;
    let cert = p.self_signed(&key)?;
    std::fs::write(dir.join("ca.pem"), cert.pem())?;
    write_private(&dir.join("ca.key"), &key.serialize_pem())?;
    Ok(())
}

/// Issues `<out>.pem` / `<out>.key`: a server certificate (`hosts` as SANs) when `role` is
/// `None`, else a client certificate with CN `<role>:<name>`.
pub fn issue(
    ca_dir: &Path,
    role: Option<Role>,
    name: &str,
    hosts: &[String],
    out: &Path,
) -> Result<(), Error> {
    let ca_key = KeyPair::from_pem(&std::fs::read_to_string(ca_dir.join("ca.key"))?)?;
    let issuer =
        Issuer::from_ca_cert_pem(&std::fs::read_to_string(ca_dir.join("ca.pem"))?, ca_key)?;
    let mut p = CertificateParams::new(hosts.to_vec())?;
    for h in hosts {
        if let Ok(ip) = h.parse::<std::net::IpAddr>() {
            p.subject_alt_names.push(SanType::IpAddress(ip));
        }
    }
    let cn = match role {
        None => name.to_owned(),
        Some(r) => format!(
            "{}:{name}",
            serde_json::to_value(r)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default()
        ),
    };
    p.distinguished_name.push(DnType::CommonName, cn);
    p.extended_key_usages = vec![if role.is_none() {
        ExtendedKeyUsagePurpose::ServerAuth
    } else {
        ExtendedKeyUsagePurpose::ClientAuth
    }];
    p.not_after = rcgen::date_time_ymd(2100, 1, 1);
    let key = KeyPair::generate()?;
    let cert = p.signed_by(&key, &issuer)?;
    std::fs::write(out.with_extension("pem"), cert.pem())?;
    write_private(&out.with_extension("key"), &key.serialize_pem())?;
    Ok(())
}
