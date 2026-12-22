# ADR 0016 — Journal growth: constant-size sweeps, checkpoints, daily whole-chain verification

**Status:** accepted 2026-12-22. Spec: `docs/spec.md` (`Sweep` row, §S3.2).

**Context.** The scheduled seal check journaled one `verification` entry listing every content
ID, every hour. At 10⁵ originals that is megabytes per hour, and the journal (the truth, kept
forever, replayed and hash-verified at every start) would grow with time, not with footage.
Startup replayed and verified the whole chain every time. Fixity also held the archive lock
for the whole pass, which stalled the API.

**Decision.**
1. **`fixity.sweep`:** a seal check journals one entry of constant size: the location, how
   many contents it covered, a BLAKE3 digest of the sorted IDs, and only the exceptions. The
   catalog recomputes the sealed set at apply time and refuses a count or digest mismatch, so
   the entry is still checkable without trusting the writer. A per-content `verification`
   is journaled only where something was actually re-read or failed.
2. **Checkpoints:** the catalog stores the last applied (seq, hash, file, offset). Open
   resumes from there after checking that the bytes at that offset still hash to the
   checkpoint, and it refuses a catalog that belongs to another journal. Startup cost now
   follows new entries, not history.
3. **Daily whole-chain verification:** what startup stopped checking moves into the daily
   fixity run (`fixity.daily_s`, default 86400), which verifies every line's hash and the
   chain up to the entry being written and reports JOURNAL DAMAGE as a fixity failure.
4. **Off-lock fixity:** plan under the lock, hash without it, journal under it. Results for
   contents whose holder changed meanwhile are dropped, not written.

**Consequences.** Journal growth from fixity is O(runs), not O(runs × contents). Damage to old
journal lines is found within a day instead of at the next restart; a restart no longer finds
it, by design. Tests: `seal_check_journals_one_constant_size_sweep_and_rebuilds_identically`,
`open_resumes_from_the_checkpoint_and_the_seal_check_verifies_the_whole_chain`,
`a_catalog_from_another_journal_is_refused`.
