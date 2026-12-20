# ADR 0007 — Archive backends: local ZFS preferred, SMB with reduced guarantees
**Status:** accepted. **Decision:** tapelib-server on the NAS writing local ZFS; an SMB target is
supported with read-back verification and openly reduced guarantees (T4). **Alternatives:**
SMB only (no fsync guarantee, no snapshots), object storage as primary (later as a location,
D2). **Consequences:** two backends in the durability table (spec §4).
