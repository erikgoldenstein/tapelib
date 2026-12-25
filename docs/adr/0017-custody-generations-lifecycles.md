# ADR 0017 — Custody authority, physical copy lifecycles, and immutable replication generations

**Status:** accepted 2026-12-25.

**Context.** Four rounds of custody review exposed recurring defects that shared four structural
causes rather than isolated bugs:

1. **In-place mutable replication:** copying into live destination directories and updating
   `journal/` and `fixity/` progressively meant interrupted runs, damaged source ingests,
   concurrent writers, or concurrent imports could overwrite good backup payloads, strip
   signatures, roll back history, or leave `originals/` and `fixity/hashlist.{b3,ids}` out of
   sync.
2. **No physical copy incarnation identity:** verification state was keyed only by
   `(content, location)`. Retiring a travel copy deleted or overloaded a row, so delayed
   positive reports or repeated reclaim calls had to be distinguished with string heuristics.
3. **Distributed custody evaluation:** CLI commands, server routes, card caches, and travel
   agents evaluated protection levels and deletion eligibility through separate code paths,
   allowing one surface to report `Ingested` while another authorized source deletion.
4. **Convention-only write locking:** offline maintenance (`repair-journal`, `rebuild-catalog`)
   and replication relied on callers remembering to take locks instead of enforcing ownership
   through Rust types.

**Decision.** Keep the existing core foundations (Rust, BLAKE3 content IDs, plain readable
`originals/{ingests,imports}` per ADR 0012, ASC MHL, append-only journal, rebuildable SQLite
catalog, independent verification, failure-domain protection levels, ZFS preferred). Redesign
the custody and publication boundary around five structural mechanisms:

1. **One authoritative `CustodyEngine`:** every client (CLI, server, web, desktop, agent)
   evaluates protection and destructive eligibility through `tapelib_store::custody`. Read-only
   `ContentAssessment` / `CarrierAssessment` (suitable for UI display with live protection
   refresh) is separated from destructive `ReleaseDecision` and `ReclaimDecision` (never cached;
   rejects uncertain, read-only, unreadable, or stat-diverged evidence).
2. **Immutable finalized inventories (`FinalizedInventory`):** `tapelib-import` preserves raw
   byte paths losslessly (`path_hex`), records unstatable entries as unreadable, validates
   complete coverage and external reconciliation before finalizing, and writes a digest-verified
   `finalized.json` capturing active exclusion rules. `tape import release` rescans the live
   source against `finalized.json` and authorizes deletion strictly through `CustodyEngine`.
3. **Explicit physical copy lifecycles (`CopyId`, `copy.retired`, `POST /v1/reclaim`):** every
   physical copy incarnation carries a durable `CopyId` (`present`, `verified`, `damaged`,
   `retired`). Travel agents persist per-content `CopyId`s and call typed `POST /v1/reclaim`
   (which journals `copy.retired` carrying an `authorization_id` and the retired
   `(content, copy_id)` pairs). A retired `CopyId` is terminal, and anonymous (`copy_id: None`)
   positive reports cannot reactivate a retired location regardless of verification method;
   genuine re-acquisition requires a fresh explicit `CopyId` and uncached verification (`Full`,
   `Drill`, or `ReadBack`). Verification reports also enforce generation monotonicity: a report
   naming an older generation than already recorded for `(content, location)` is refused.
4. **Transactional immutable replication generations, primary promotion, and separate `tape salvage`:**
   - Normal `tape replicate` acquires an exclusive `DestinationWriter` (`&mut self`) lock on
     `<dst>/.tapelib-replicate.lock`, stages new payloads under `<dst>/originals/.staging-gen-*`
     and metadata under `<dst>/generations/.staging-gen-*` (so every directory rename stays
     same-filesystem across mount/dataset boundaries), verifies new/modified/writable payloads
     (counting unchanged read-only destination files in `metadata_skipped`; independent
     `tapelib-verifier` still re-hashes uncached), publishes an immutable `<dst>/generations/<seq>/`
     directory containing `generation.json`, the verified `journal/` prefix, `hashlist.b3`,
     `hashlist.ids`, and matching signatures (never publishing an unsigned generation for a signed
     source), and atomically flips `<dst>/CURRENT` only after every referenced file is durable.
     Zero-change re-runs are idempotent and old generations are pruned (`MAX_RETAINED_GENERATIONS = 3`).
   - Opening a restored backup target as a writable primary (`Archive::open` / `ArchiveWriter::promote`)
     verifies `CURRENT`'s journal, syncs it into `<root>/journal/` and `<root>/fixity/`, and
     atomically retires `CURRENT` to `<root>/generations/PROMOTED_FROM`, leaving one authoritative
     writable journal head.
   - Any failure leaves `<dst>/CURRENT` and the previous committed generation untouched and
     fully restorable. If an original is permanently unrecoverable, an operator may explicitly
     record `tape declare-loss` (`content.lost`), allowing future generations to acknowledge the
     loss explicitly so backups of healthy footage can proceed.
   - Partial recovery from a damaged archive is separated into `tape salvage`, which preserves
     the longest verified journal prefix under `salvage/journal/`, copies intact full ingests to
     `salvage/originals/`, and rescues intact files from partially damaged ingests into
     `salvage/partial/` with a `loss.json` manifest for non-blocking `tape adopt-sealed` adoption.
   - `tapelib-verifier`, `tape restore-drill`, `tape rebuild-catalog`, and `ArchiveReader` resolve
     `<tree>/CURRENT -> generations/<id>/` authoritatively when present (verifying the committed
     journal and `generation.json` digests once, refusing unpromoted divergence, and falling back
     to `<tree>/journal/` + `<tree>/fixity/` on primary/ZFS trees without `CURRENT`).
5. **Type-enforced single-writer ownership:** `Archive`, `ArchiveWriter` (holding `<root>/lock`
   for `repair_journal` and `rebuild_catalog`), and `DestinationWriter` (holding
   `<dst>/.tapelib-replicate.lock` for generation publication) make exclusive ownership a
   compile-time prerequisite for authoritative mutations.

**Invariants (I1–I12).**
- **I1:** An unsuccessful operation cannot destroy the last known-good copy.
- **I2:** Every committed backup generation is independently restorable.
- **I3:** An interrupted replication preserves the previous committed generation.
- **I4:** Incomplete or ambiguous inventories cannot authorize deletion.
- **I5:** A retired copy cannot be resurrected by an old verification report.
- **I6:** A voluntary reclaim cannot reduce protection below policy at authorization time.
- **I7:** All authoritative mutations require the appropriate writer ownership.
- **I8:** Every acknowledged custody event survives restart and deterministic replay.
- **I9:** A verification applies only to the copy and generation it actually examined.
- **I10:** Missing or contradictory evidence blocks destructive authorization.
- **I11:** Salvage cannot invalidate a committed backup.
- **I12:** Every client receives equivalent safety decisions for identical authoritative evidence.

**Consequences.** Catalog projection bumps to v7 (`copies` lifecycle table + `declared_losses`
table for explicit `content.lost` acknowledgements). Backwards compatibility with pre-redesign test
journals is intentionally not carried; existing readable `originals/` directories remain unchanged
and exitable via `b3sum -c` and ASC MHL. Verified by an independent physical-reality `proptest`
oracle (`crates/tapelib-store/tests/custody_oracle.rs`) alongside deterministic regression suites.
