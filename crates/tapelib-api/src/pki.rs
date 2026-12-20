//! A private CA for the homelab (no OpenSSL): `tapelib pki init` and `tapelib pki issue`.

use std::path::Path;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};

use crate::Role;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("pki: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("pki: {0}")]
    Io(#[from] std::io::Error),
}

fn write_private(path: &Path, pem: &str) -> std::io::Result<()> {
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
