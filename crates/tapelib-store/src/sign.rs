//! Signed hash lists (PLAN 2C): every exported `hashlist.b3` / `hashlist.ids` gets a minisign
//! signature beside it, so any copy (replica, offline disk, a restore years later) can be
//! checked with the stock `minisign -V -p hashlist.pub -m hashlist.b3` — no tapelib needed.
//! The secret key stays outside the archive tree; the public key is exported into `fixity/`
//! for convenience, but a verifier should trust the copy it was given at setup, not that one.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use minisign::{KeyPair, PublicKeyBox, SecretKeyBox, SignatureBox};
use tapelib_io::durable::write_durable;

use crate::{Error, Result, io_at};

fn e(x: impl std::fmt::Display) -> Error {
    Error::BadPath(format!("signing: {x}"))
}

/// Creates `hashlist.key` (0600) and `hashlist.pub` in `dir`; refuses to replace a key.
pub fn generate(dir: &Path) -> Result<PathBuf> {
    let sk_path = dir.join("hashlist.key");
    if sk_path.exists() {
        return Err(e(format!("{} exists", sk_path.display())));
    }
    tapelib_io::durable::create_dir_all_durable(dir).map_err(io_at(dir))?;
    let kp = KeyPair::generate_unencrypted_keypair().map_err(e)?;
    let sk = kp
        .sk
        .to_box(Some("tapelib hash-list signing key"))
        .map_err(e)?
        .into_string();
    let pk = kp.pk.to_box().map_err(e)?.into_string();
    write_durable(dir, "hashlist.key", sk.as_bytes()).map_err(io_at(dir))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&sk_path, fs::Permissions::from_mode(0o600))
            .map_err(io_at(&sk_path))?;
    }
    write_durable(dir, "hashlist.pub", pk.as_bytes()).map_err(io_at(dir))?;
    Ok(sk_path)
}

/// The public key (minisign `.pub` format) of a secret key file.
pub fn public_of(sk_path: &Path) -> Result<String> {
    let sk = load_sk(sk_path)?;
    Ok(minisign::PublicKey::from_secret_key(&sk)
        .and_then(|p| p.to_box())
        .map_err(e)?
        .into_string())
}

fn load_sk(sk_path: &Path) -> Result<minisign::SecretKey> {
    let s = fs::read_to_string(sk_path).map_err(io_at(sk_path))?;
    SecretKeyBox::from_string(&s)
        .and_then(SecretKeyBox::into_unencrypted_secret_key)
        .map_err(e)
}

/// Writes `<file>.minisig`; the trusted comment names the file and what it covers.
pub fn sign_file(sk_path: &Path, file: &Path, comment: &str) -> Result<PathBuf> {
    let sk = load_sk(sk_path)?;
    let data = fs::read(file).map_err(io_at(file))?;
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let sig = minisign::sign(
        None,
        &sk,
        Cursor::new(data),
        Some(&format!("{name} {comment}")),
        Some("tapelib hash-list signature"),
    )
    .map_err(e)?;
    let dir = file.parent().unwrap_or(Path::new("."));
    write_durable(
        dir,
        &format!("{name}.minisig"),
        sig.into_string().as_bytes(),
    )
    .map_err(io_at(dir))?;
    Ok(dir.join(format!("{name}.minisig")))
}

/// Checks `<sig_path>` against exact in-memory `data` bytes and a public key (minisign `.pub`).
pub fn verify_bytes(public: &str, data: &[u8], sig_path: &Path) -> Result<String> {
    let pk = PublicKeyBox::from_string(public)
        .and_then(PublicKeyBox::into_public_key)
        .map_err(e)?;
    let sig = SignatureBox::from_string(&fs::read_to_string(sig_path).map_err(io_at(sig_path))?)
        .map_err(e)?;
    let comment = sig.trusted_comment().map_err(e)?;
    minisign::verify(&pk, &sig, Cursor::new(data), true, false, false).map_err(e)?;
    Ok(comment)
}

/// Checks `<file>.minisig` against a public key (minisign `.pub` contents).
pub fn verify_file(public: &str, file: &Path) -> Result<String> {
    let sig_path = PathBuf::from(format!("{}.minisig", file.display()));
    let data = fs::read(file).map_err(io_at(file))?;
    verify_bytes(public, &data, &sig_path)
}
