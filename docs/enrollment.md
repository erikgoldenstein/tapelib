# Device Enrollment (`tapelib-enroll://v1/`)

User-friendly, zero-TOFU mTLS certificate provisioning using a **single trusted artifact** (a copyable URI or QR code).

## Threat model and cryptographic properties

- **Private keys never leave the enrolling device.** Unlike copying pre-issued `.key` files over SSH/chat/USB, the new workstation generates its own ECDSA P-256 keypair and PKCS#10 Certificate Signing Request (CSR) locally (`tapelib_api::pki::generate_key_and_csr`).
- **Zero TOFU / MITM protection.** The single artifact carries `ca_fp`, the 256-bit SHA-256 fingerprint of the tapelib CA certificate DER. Before transmitting any token or CSR, the client verifies that the server's CA matches `ca_fp`.
- **Single-use, short-lived secret.** The server mints a 128-bit random token via `ring::rand::SystemRandom`, stores only `blake3(token)` in memory, compares in constant time (`subtle::ConstantTimeEq`), and atomically consumes the token upon first redemption (default TTL: 10 minutes, clamped to 60–3600 s).
- **Server-enforced identity and role.** When signing the CSR (`tapelib_api::pki::sign_csr`), the server overwrites all CSR extensions and subject fields with `CN = <role>:<name>`, `IsCa::NoCa`, `KeyUsage::DigitalSignature`, and `ExtendedKeyUsage::ClientAuth`. An enrolling client cannot escalate its role or forge a CA cert.
- **Opt-in on `tapelib-server`.** Online enrollment is inactive unless `tls.ca_key` is set in `server.toml`. Even when enabled, `authorize()` restricts unauthenticated TLS connections strictly to `GET /v1/enroll/ca` (public CA PEM) and `POST /v1/enroll/redeem` (requires valid single-use token); every other route still returns `401 Unauthorized`.

## Artifact format

```text
tapelib-enroll://v1/<base64url-no-pad(JSON)>
```

Payload JSON:

```json
{
  "server": "https://10.0.10.209:7443",
  "enroll_url": "https://tape.erik.gdn",
  "ca_fp": "<64 lowercase hex SHA-256 of CA DER>",
  "token": "<base64url 128-bit secret>",
  "name": "workstation",
  "role": "admin",
  "expires_at": "2026-12-21T11:30:00Z"
}
```

## Protocol flow

1. **Admin mints the artifact** (`POST /v1/enroll/tokens`, `Role::Admin` only — via `tapelib-desktop` → *Settings & Pairing* or `tapelib enroll token`).
2. **User transfers the single URI** (clipboard, AirDrop/KDE Connect, QR code, password manager, or message) to the new device.
3. **New device redeems it** (`tapelib-desktop` → *Settings & Pairing* or `tapelib enroll redeem <uri> --out-dir ~/.config/tapelib/pki`):
   - Parses and validates the URI.
   - Generates an ECDSA P-256 keypair and PKCS#10 CSR locally.
   - If `enroll_url` is present (e.g. `https://tape.erik.gdn`), posts `{ token, csr_pem }` over standard WebPKI HTTPS; otherwise fetches `GET /v1/enroll/ca`, verifies `sha256(ca_der) == ca_fp`, and then posts `{ token, csr_pem }` over a strict rustls connection pinned exclusively to that CA.
   - Verifies `sha256(resp.ca_pem) == ca_fp`.
   - Writes `ca.pem`, `<name>.pem`, and `<name>.key` (`0600`) to `~/.config/tapelib/pki` and switches the client to direct mTLS.
4. **Revocation:** To revoke a lost device, add its certificate serial to `tls.revoked_file` (one serial per line, `#` comments; re-read on change, no restart) or to `tls.revoked` in `server.toml` (needs a restart). Enforced before any route runs; see `docs/security.md`.

## Enabling on `s0`

In `private-services/tapelib.nix`, add `ca_key = "${pkiDir}/ca.key";` under `services.tapelib-server.settings.tls`.
