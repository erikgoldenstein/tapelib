# ADR 0005 — Append-only journal is truth; SQLite catalog is a projection
**Status:** accepted. **Decision:** hash-chained JSONL journal in the archive (spec §3); the
catalog is rebuilt by replay and must be identical (S3.5). **Alternatives:** database as truth
with backups (catalog loss = decision loss, J2), event store service (another thing to run).
**Consequences:** every user decision is an event; replay must be deterministic.
