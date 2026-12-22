# Security model (summary)

Detailed enrollment cryptography: `docs/enrollment.md`. This page is the whole picture.

**Who can reach the server.** Only clients with a certificate from the tapelib CA (mTLS),
over WireGuard. The CN is `<role>:<name>`, with role ∈ `admin`, `reader`, `verifier`,
`worker`, `agent`. Unauthenticated, only `GET /v1/enroll/ca` and `POST /v1/enroll/redeem`
answer.

**What each role may do.** Reads (GET/HEAD) are open to every role. Writes are allowed per
*matched route template*, never by path prefix, from the table in
`apps/tapelib-server/src/access.rs`. A test proves that table covers every write route in the
OpenAPI document, so a new route without an entry fails CI. Agents may add tags but never
remove them; removal is admin-only (Invariant 10: clients can only add).

**Revocation.** By certificate serial: `tls.revoked` (static) plus `tls.revoked_file`, one serial per
line (`#` comments), re-read when it changes, with no restart needed. If the file becomes unreadable, the last good
list stays in force and the error is logged; it never fails open.

**Who did it.** Every journal entry names its actor. The web UI's nginx authenticates people
(Authelia) and connects with one `admin:web` certificate. It forwards the signed-in user as
`X-Tapelib-User`, and the server accepts that header **only** from certificates whose name
(the `<name>` of `<role>:<name>`) is listed in `tls.trusted_proxies`, sanitizes it, and records `user:<name> via admin:web`. From any other
client the header is ignored, so a client cannot claim to be someone else.

**What the server takes on trust.** It is a custody system for one household or small team,
not a multi-tenant service. Accepted residual risks:
- A client with a valid certificate can claim an upload was read `uncached` (T11). The claim
  is journaled with the actor, so it is attributable. A compromised agent key can therefore
  lie about how it read a card, but cannot alter stored bytes, which the server re-hashes.
- An `admin` certificate is all-powerful within the API. Keep admin keys on few devices and
  revoke through the file.
- The journal is hash-chained, which detects edits; it is not signed. Someone with write access
  to the archive dataset can rewrite it and its chain. ZFS snapshots, holds and the offsite
  replica (ADR 0008) are what defend against that, not the chain.
