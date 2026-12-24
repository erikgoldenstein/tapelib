//! In-memory single-use enrollment token store (`tapelib-enroll://v1/...`).
//!
//! Only BLAKE3 hashes of pending tokens are stored; every token is single-use and short-lived.

use std::sync::Mutex;

use jiff::{SignedDuration, Timestamp};
use tapelib_api::Role;
use tapelib_api::enroll::{
    CreateTokenReq, CreateTokenResp, EnrollmentBundle, RedeemReq, RedeemResp, hash_eq,
    random_token, token_hash,
};
use tapelib_api::pki;

const MAX_PENDING: usize = 64;

#[derive(Debug)]
struct PendingToken {
    hash: [u8; 32],
    name: String,
    role: Role,
    expires_at: Timestamp,
}

#[derive(Debug, Default)]
pub struct EnrollmentStore {
    pending: Mutex<Vec<PendingToken>>,
}

impl EnrollmentStore {
    pub fn create(
        &self,
        ca_cert_pem: &str,
        req: CreateTokenReq,
    ) -> Result<CreateTokenResp, String> {
        let name = req.name.trim().to_owned();
        if name.is_empty()
            || name.len() > 64
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err("device name must be 1..=64 ASCII letters, digits, '-', '_' or '.'".into());
        }
        let server = req.server.trim().trim_end_matches('/').to_owned();
        if !server.starts_with("https://") {
            return Err("server URL must start with https://".into());
        }
        let enroll_url = req
            .enroll_url
            .map(|u| u.trim().trim_end_matches('/').to_owned())
            .filter(|u| !u.is_empty());
        if let Some(u) = &enroll_url
            && !u.starts_with("https://")
        {
            return Err("enroll_url must start with https://".into());
        }

        let ca_fp = pki::cert_fingerprint_sha256(ca_cert_pem).map_err(|e| e.to_string())?;
        let ttl = req.ttl_secs.unwrap_or(600).clamp(60, 3600);
        let now = Timestamp::now();
        let expires_at = now
            .checked_add(SignedDuration::from_secs(ttl.cast_signed()))
            .map_err(|e| e.to_string())?;

        let token = random_token().map_err(|e| e.to_string())?;
        let hash = token_hash(&token);

        {
            let mut g = self
                .pending
                .lock()
                .map_err(|_| "enrollment lock poisoned".to_owned())?;
            g.retain(|t| t.expires_at > now);
            if g.len() >= MAX_PENDING {
                return Err("too many pending enrollment tokens; wait for expiry".into());
            }
            g.push(PendingToken {
                hash,
                name: name.clone(),
                role: req.role,
                expires_at,
            });
        }

        let bundle = EnrollmentBundle {
            server,
            enroll_url,
            ca_fp,
            token,
            name,
            role: req.role,
            expires_at: expires_at.to_string(),
        };
        let uri = bundle.to_uri().map_err(|e| e.to_string())?;
        Ok(CreateTokenResp { uri, bundle })
    }

    pub fn redeem(
        &self,
        trust_ca_pem: &str,
        signing_ca_pem: &str,
        ca_key_pem: &str,
        req: RedeemReq,
    ) -> Result<RedeemResp, String> {
        let now = Timestamp::now();
        let cand = token_hash(&req.token);

        let matched = {
            let mut g = self
                .pending
                .lock()
                .map_err(|_| "enrollment lock poisoned".to_owned())?;
            g.retain(|t| t.expires_at > now);
            let mut found_idx = None;
            for (i, t) in g.iter().enumerate() {
                if hash_eq(&t.hash, &cand) {
                    found_idx = Some(i);
                }
            }
            found_idx.map(|i| g.remove(i))
        };

        let Some(tok) = matched else {
            return Err("invalid, expired, or already-used enrollment token".into());
        };

        let cert_pem = pki::sign_csr(
            signing_ca_pem,
            ca_key_pem,
            &req.csr_pem,
            tok.role,
            &tok.name,
        )
        .map_err(|e| format!("invalid CSR: {e}"))?;

        Ok(RedeemResp {
            ca_pem: trust_ca_pem.to_owned(),
            cert_pem,
            name: tok.name,
            role: tok.role,
        })
    }
}
