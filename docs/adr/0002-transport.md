# ADR 0002 — Transport: HTTPS with mutual TLS over WireGuard
**Status:** accepted. **Context:** laptop ↔ NAS at home and from travel; resumable, authenticated.
**Decision:** axum/hyper/rustls with client certificates, over native WireGuard; uploads
addressed by content ID with byte-offset resume. **Alternatives:** SSH/rsync (no content
addressing, shells out), SMB from the laptop (no durability guarantees, T4), Tailscale
(proprietary control plane; overlay stays pluggable). **Consequences:** the server re-hashes
every upload (Inv. 2); the tunnel is a simulation fault (S4).
