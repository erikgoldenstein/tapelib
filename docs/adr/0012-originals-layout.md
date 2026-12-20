# ADR 0012 — Originals stay in per-ingest folders; seal by rename; a map at the root

**Status:** accepted 2026-12-07, pending the user's review at Gate 1. Assessment, evidence and
scores: `docs/layout-assessment.md`.

**Context.** Originals live in `originals/{ingests,imports}/<YYYYMMDD-HHMMSS>_<id>/files/<card
path>`, sealed with `manifest.jsonl`, a seal-time ASC MHL generation, `report.*` and `SEALED`;
bytes already archived are not stored again, and the manifest names the ingest that holds them.
Compared: a flat content-addressed store (one folder or hashed n-tuple shards, as git-annex) and
the preservation standards OCFL 1.1 (an object per ingest) and BagIt (a bag per ingest).

**Decision.** Keep per-ingest folders, with four changes:
1. **Seal by rename (T16).** Build the folder in `originals/.sealing/<name>` (same dataset, so
   `rename(2)` is atomic; dot folders vetoed in the Samba shares) and rename it into place
   after `SEALED`. Today it is built in place: a crash leaves an unsealed folder visible on
   the read-only share until the server restarts.
2. **A map at the root (A14, A19).** tapelib writes `README.txt` at the archive root: the layout
   version, what each file is, and the restore recipe the exit test runs (whole-archive
   `b3sum -c`, `ascmhl-debug verify` per ingest, rebuilding a carrier from `manifest.jsonl`).
3. **Folder names stay `<time>_<id>`.** Carrier labels are user-chosen, recyclable and not
   identity (D7); manifests reference ingests by ID. PLAN.md's `<source-label>` for imports is
   corrected to match; the label stays in `report.*`.
4. **BagIt and OCFL as exports, not as the store.** `nix/scripts/map-bagit-ocfl.py` shows the
   mapping: every ingest becomes a valid bag with no payload bytes written (hard links; bytes
   held elsewhere through `fetch.txt`), and a valid OCFL object (copied bytes). A `tapelib
   export --bagit|--ocfl` command can follow when someone needs to hand footage to an
   institution.

**Where it departs from the standards, and why.**
- *Not BagIt natively:* the payload folder is `files/`, not `data/`; manifests use BLAKE3 and
  xxh64, not the SHA-512 tools must support; and a deduplicated ingest would be a holey bag,
  which a validator calls invalid until fetched. A successor would see "invalid" on healthy
  ingests.
- *Not OCFL natively:* OCFL forbids hard links, cannot share bytes across objects, and wants
  SHA-512 in the inventory; an object per ingest loses deduplication across ingests (+19 % in
  the synthetic archive) or does not describe the whole card. An object per asset loses the card
  layout that keeps sidecars beside clips.
- *Kept from both:* one self-describing folder per transfer, a manifest inside it, fixity
  checkable with standard tools, rebuildable without tapelib (exit test).

**Rejected: a flat content-addressed store.** It makes every human view depend on tapelib's
records. MHL could only cover it as one ever-growing history, because a manifest may not hash
files outside its scope (ASC MHL §5.2). In the benchmark (`layout-bench-vm`, 30 000 files),
flat lists the whole archive 2× faster. But opening one card is 18× slower and impossible
without the catalog. An incremental `zfs send` of one ingest is 3.4× larger, and hashed
two-level shards use 2.9× the space and list 11–19× slower over SMB (`docs/layout-assessment.md`
§4.4).

**Accepted residuals.** Empty card directories are not recorded (manifests list files).
Duplicates within one card are hard links (a restore with `cp -r` stores them twice). An
ingest folder shows only the bytes that were new, and the full card comes from its manifest.

**Evidence.** `exit-test` flake check; `layout-bench-vm`; `crates/tapelib-store/tests/layout.rs`;
`bagit.py --validate` and `ocfl-validate.py` on the mapped archive.
