//! A private CA for the homelab (no OpenSSL): `tape pki init` and `tape pki issue`.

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

/// Splits a PEM bundle into individual `-----BEGIN CERTIFICATE-----...-----END CERTIFICATE-----`
/// blocks in order.
fn split_pem_certs(pem: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut cur = String::new();
    let mut in_block = false;
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed == "-----BEGIN CERTIFICATE-----" {
            in_block = true;
            cur.clear();
            cur.push_str(trimmed);
            cur.push('\n');
        } else if in_block {
            cur.push_str(trimmed);
            cur.push('\n');
            if trimmed == "-----END CERTIFICATE-----" {
                blocks.push(cur.clone());
                in_block = false;
            }
        }
    }
    blocks
}

/// Verifies a client's PKCS#10 CSR signature and signs its public key with the tapelib CA
/// (root or intermediate), strictly enforcing `CN = <role>:<name>`, `NoCa`, and `ClientAuth` EKU
/// (ignoring untrusted fields from the CSR). When `ca_cert_pem` is an intermediate CA chain
/// (`[intermediate, root, ...]`), the intermediate CA certificate is appended to the returned
/// certificate PEM so TLS clients present the full chain automatically.
pub fn sign_csr(
    ca_cert_pem: &str,
    ca_key_pem: &str,
    csr_pem: &str,
    role: Role,
    name: &str,
) -> Result<String, Error> {
    let ca_blocks = split_pem_certs(ca_cert_pem);
    let signing_ca_pem = ca_blocks.first().map_or(ca_cert_pem, String::as_str);
    let ca_key = KeyPair::from_pem(ca_key_pem)?;
    let issuer = Issuer::from_ca_cert_pem(signing_ca_pem, ca_key)?;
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
    let mut out_pem = cert.pem();
    if ca_blocks.len() > 1 {
        for inter in &ca_blocks[..ca_blocks.len() - 1] {
            if !out_pem.ends_with('\n') {
                out_pem.push('\n');
            }
            out_pem.push_str(inter);
        }
    }
    Ok(out_pem)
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

/// Creates an intermediate CA (`ca.pem` chain, `ca.key`, and `root-ca.pem` trust anchor) in
/// `out_dir`, signed by the offline root CA in `root_dir`.
///
/// Deploy `out_dir/ca.pem` + `out_dir/ca.key` on the online server for enrollment (`--ca-key`),
/// while keeping `root_dir/ca.key` offline and configuring TLS trust stores with `root-ca.pem`.
pub fn init_intermediate(root_dir: &Path, name: &str, out_dir: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(out_dir)?;
    let root_cert_pem = std::fs::read_to_string(root_dir.join("ca.pem"))?;
    let root_blocks = split_pem_certs(&root_cert_pem);
    let root_leaf = root_blocks
        .first()
        .map_or(root_cert_pem.as_str(), String::as_str);
    let root_key = KeyPair::from_pem(&std::fs::read_to_string(root_dir.join("ca.key"))?)?;
    let root_issuer = Issuer::from_ca_cert_pem(root_leaf, root_key)?;

    let mut p = CertificateParams::new(Vec::<String>::new())?;
    p.distinguished_name.push(
        DnType::CommonName,
        format!("tapelib Intermediate CA {name}"),
    );
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.not_after = rcgen::date_time_ymd(2100, 1, 1);
    let inter_key = KeyPair::generate()?;
    let inter_cert = p.signed_by(&inter_key, &root_issuer)?;

    let mut chain = inter_cert.pem();
    if !chain.ends_with('\n') {
        chain.push('\n');
    }
    chain.push_str(&root_cert_pem);

    std::fs::write(out_dir.join("ca.pem"), chain)?;
    write_private(&out_dir.join("ca.key"), &inter_key.serialize_pem())?;
    std::fs::write(
        out_dir.join("root-ca.pem"),
        root_blocks
            .last()
            .map_or(root_cert_pem.as_str(), String::as_str),
    )?;
    Ok(())
}

/// Issues `<out>.pem` / `<out>.key`: a server certificate (`hosts` as SANs) when `role` is
/// `None`, else a client certificate with CN `<role>:<name>`.
///
/// Works seamlessly with either a root CA directory or an intermediate CA directory created by
/// [`init_intermediate`]; intermediate certificates are appended to `<out>.pem` automatically.
pub fn issue(
    ca_dir: &Path,
    role: Option<Role>,
    name: &str,
    hosts: &[String],
    out: &Path,
) -> Result<(), Error> {
    let ca_cert_pem = std::fs::read_to_string(ca_dir.join("ca.pem"))?;
    let ca_blocks = split_pem_certs(&ca_cert_pem);
    let signing_ca_pem = ca_blocks
        .first()
        .map_or(ca_cert_pem.as_str(), String::as_str);
    let ca_key = KeyPair::from_pem(&std::fs::read_to_string(ca_dir.join("ca.key"))?)?;
    let issuer = Issuer::from_ca_cert_pem(signing_ca_pem, ca_key)?;
    let mut p = CertificateParams::new(hosts.to_vec())?;
    for h in hosts {
        if let Ok(ip) = h.parse::<std::net::IpAddr>() {
            p.subject_alt_names.push(SanType::IpAddress(ip));
        }
    }
    let cn = match role {
        None => name.to_owned(),
        Some(r) => role_cn(r, name),
    };
    p.distinguished_name.push(DnType::CommonName, cn);
    p.is_ca = IsCa::NoCa;
    p.extended_key_usages = vec![if role.is_none() {
        ExtendedKeyUsagePurpose::ServerAuth
    } else {
        ExtendedKeyUsagePurpose::ClientAuth
    }];
    p.not_after = rcgen::date_time_ymd(2100, 1, 1);
    let key = KeyPair::generate()?;
    let cert = p.signed_by(&key, &issuer)?;
    let mut out_pem = cert.pem();
    if ca_blocks.len() > 1 {
        for inter in &ca_blocks[..ca_blocks.len() - 1] {
            if !out_pem.ends_with('\n') {
                out_pem.push('\n');
            }
            out_pem.push_str(inter);
        }
    }
    std::fs::write(out.with_extension("pem"), out_pem)?;
    write_private(&out.with_extension("key"), &key.serialize_pem())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn intermediate_ca_issues_chained_certs_with_root_trust_anchor() {
        let base = std::env::temp_dir().join(format!("tapelib-pki-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root_dir = base.join("root");
        let inter_dir = base.join("inter");
        let out_dir = base.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        init(&root_dir, "offline-root").unwrap();
        init_intermediate(&root_dir, "s0-online", &inter_dir).unwrap();

        let inter_ca_pem = std::fs::read_to_string(inter_dir.join("ca.pem")).unwrap();
        assert_eq!(split_pem_certs(&inter_ca_pem).len(), 2);
        let root_anchor = std::fs::read_to_string(inter_dir.join("root-ca.pem")).unwrap();
        assert_eq!(split_pem_certs(&root_anchor).len(), 1);

        issue(
            &inter_dir,
            Some(Role::Agent),
            "macbook",
            &[],
            &out_dir.join("macbook"),
        )
        .unwrap();
        let issued = std::fs::read_to_string(out_dir.join("macbook.pem")).unwrap();
        assert_eq!(split_pem_certs(&issued).len(), 2);

        let (_k, csr) = generate_key_and_csr("macbook").unwrap();
        let inter_key = std::fs::read_to_string(inter_dir.join("ca.key")).unwrap();
        let enrolled = sign_csr(&inter_ca_pem, &inter_key, &csr, Role::Worker, "g0").unwrap();
        assert_eq!(split_pem_certs(&enrolled).len(), 2);

        let _ = std::fs::remove_dir_all(&base);
    }
}
