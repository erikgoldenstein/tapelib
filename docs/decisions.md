# Decisions D1–D6 — options, trade-offs, reasoning

PLAN.md §Decisions lists D1–D6 in one line each. This document explains each one so it can be
reasoned about on its own: the question, what any answer must respect, the options, their
trade-offs, the current decision and why, what would change it, and the questions only the
user can answer. Recommendations marked **proposed** are not decided; the current decision
stands until the user confirms a change, and every change is logged at the end.

The constraints that recur:
- **Invariants** (PLAN.md): originals immutable (1), nothing counts until verified (2), content
  identity (4), the archive is the truth (5), every claim checkable without vidlib (7),
  protection levels computed (9), clients can only add (10), plain files (11).
- **Protection levels:** `SafeToFormat` = ≥ `numcopies` (2) verified copies on independent
  devices, at least one at home; `Archived` = that plus a verified copy in a second failure
  domain.
- **FMEA rows** referenced as C…, T…, A… (`docs/fmea.md`).

---

## D1 — How existing footage enters vidlib (J0 import mode)

**Question.** Footage already on the NAS and on old drives: copy it into vidlib's archive, or
let vidlib take custody of it where it lies?

**Must respect.** Sources are never modified (J0). Reconciliation is exact (L3). Originals are
immutable (Inv. 1) and plain files (Inv. 11). The import must not need double the space if the
archive is large.

| Option | How | For | Against |
|---|---|---|---|
| **A. Copy in** (current) | Copy every file into `originals/imports/<time>_<source>/`, verify, seal, journal | One layout and one immutability mechanism for everything; the source stays untouched as a second copy until the user deletes it; the import is an ordinary, tested ingest | Needs the space twice until the source is deleted; takes as long as reading and writing everything |
| **B. Clone in** (**proposed** refinement of A) | Same as A, but when the source is on the same ZFS pool, `copy_file_range` creates a block clone: same layout, near-zero space and time | All of A's uniformity without the double space; the probe already shows cross-dataset clones work through `copy_file_range` on OpenZFS 2.4 | Only for sources on the same pool; a clone shares blocks with the source, so it is not an extra copy (it never claims to be — the copy count comes from the replica and offline disk); depends on block cloning being enabled and trustworthy on the real pool (probe 0.8) |
| **C. Adopt in place** (current fallback) | Snapshot the source dataset, set `readonly`, register it as a location; no copy | No space, no time | Two layouts forever; `readonly` is reversible (A10) and the dataset may be shared or written by other tools; folders were never sealed by vidlib, so "immutable" rests on settings, not on design |
| D. Index only | Catalog the files, take no custody | Cheapest | No guarantee at all; contradicts the custody goal — rejected |
| E. Move in | Rename files into `originals` | No copy within one dataset | Modifies the source (forbidden); impossible across datasets — rejected |

**Current decision:** A, with C only for a source that does not fit. **Why:** uniformity is what
makes the custody rules simple and testable; the space cost is temporary.
**Proposed:** B as the default for same-pool sources, A for drives and other pools, C only if
neither fits. It removes A's main cost without giving up uniformity.

**What would change it:** the 0.3 inventory size against free space; probe 0.8 (block cloning
on the real pool: enabled, `copy_file_range` honoured, behaviour under snapshots and send).

**Questions for you:**
1. Roughly how large is the existing footage, and how full is the pool?
2. Should a legacy source remain as an extra copy after import, or be deleted once
   `SafeToFormat`-equivalent copies exist?

---

## D2 — Where the copies live (replica placement, offline copy)

**Question.** Which copies, on which devices, in which places — and which of them must exist
before a card may be formatted?

**Threats any answer must cover** (FMEA): a disk or pool fails (A2) · the house burns or is
burgled (A4) · ransomware or an admin mistake deletes or encrypts (A5, A6) · replication
carries the damage along (A11) · silent corruption (A1) · keys are lost (A13). Disk failure
rate for scale: about 1.5 % per drive and year (Backblaze 2024).

| Option | Covers | Gaps | Effort / cost |
|---|---|---|---|
| **A. Replica at home + rotated offline disk kept elsewhere** (current) | Disk and pool failure (replica, automatic); site loss, ransomware, admin error (offline disk, unreachable by software) | Footage newer than the last rotation exists only at home — up to 30 days at a 30-day rotation | A second machine at home; a disk swapped monthly by hand |
| B. Replica at another site (family, friend) over WireGuard, pulled | Everything A covers, automatically and within hours | A site disaster no longer has a gap; ransomware still needs the replica's own snapshots and holds (A11); depends on another household | A second site with power and upload bandwidth |
| C. Cloud object storage with object lock, client-side encrypted | Site loss, ransomware (lock), automatic | Monthly cost; restore speed bound by download; depends on a vendor; privacy rests on the encryption | Subscription; restore drills cost egress |
| D. Offline disks only (two, rotated) | Site loss, ransomware | No automatic second copy: between rotations a single disk failure loses footage — `SafeToFormat` would wait for a manual copy | Cheapest hardware; most manual work |
| E. Home replica only | Disk failure | Site loss, ransomware via the network | Cheapest automatic |

**The format rule** is the sharpest trade-off in D2:
- *Current:* `SafeToFormat` needs two verified copies on independent devices, one at home —
  so NAS + home replica allow formatting, before the offline disk has the footage. Between
  formatting and the next rotation, a house fire loses that footage.
- *Stricter alternative:* format only at `Archived` (a copy outside the house exists). Then the
  cards themselves are the off-site copy until the next rotation — cards are kept up to 30 days,
  so more cards are needed.

**Current decision:** A, with the current format rule; `Archived` shown openly as missing.
**Why:** it covers every threat with one extra machine and one manual habit, and NDSA's levels
(two copies in separate locations, rising to three facing different threats) are met once the
offline disk is current.
**Proposed** (from the FMEA): the home replica *pulls* and keeps its own snapshots and holds;
the NAS has no delete rights on it (A11). The offline disk is fully read back at every rotation
(A15).

**What would change it:** a second site becoming available (B makes `Archived` automatic); the
answer to the format-rule question; the WireGuard throughput probe (0.8) for B.

**Questions for you:**
1. Is there a second site (family or friend) that could host a small machine?
2. How many days of footage would you accept losing in a house fire: 0 (stricter format rule),
   up to the rotation period (current), or "cards are kept anyway"?
3. Is a cloud subscription acceptable as an offsite copy, or not?

---

## D3 — How Immich shows corrected dates

**Question.** Immich should show the library with corrected capture times and vidlib's
descriptive data, but originals are immutable and Immich reads metadata from files or XMP
sidecars next to them.

**Must respect.** Originals never altered (Inv. 1, J6 row); the gallery is external and
replaceable (scope); a rebuilt Immich must come back right without manual work.

| Option | How | For | Against |
|---|---|---|---|
| **A. Immich API adapter** (current) | Immich indexes the read-only originals as an external library; vidlib sets dates and descriptions through the Immich API, idempotently, and re-applies after an Immich rebuild | No extra files; originals untouched; corrections appear immediately | Coupled to Immich's API, which changes between releases (an adapter to maintain); edits made in Immich have to be either read back or overwritten — a conflict policy is needed |
| B. Generated view with XMP sidecars (current fallback) | vidlib builds a view (links or block clones) with an XMP sidecar beside each entry; Immich indexes the view | File-based and stateless: any tool reading XMP benefits; a rebuilt Immich just rescans | Depends on how Immich treats links or clones and sidecars in external libraries (probe 0.8); a second tree to keep consistent; rescans after each correction |
| C. Upload into Immich | Immich owns its own copy | Simplest for Immich | Double storage; Immich's copy is outside custody — rejected |
| D. No integration | Immich reads the originals as they are | Nothing to build | Dates wrong wherever camera clocks were wrong (C7) — the problem D3 exists to solve |

**Current decision:** A, with B as fallback, decided by probe 0.8. **Why:** A leaves no second
tree and no files to keep consistent; B is kept ready because the API is the less stable
interface.
**Proposed:** decide the conflict policy now — vidlib is the source of truth for dates
(Immich edits are overwritten and reported); descriptive edits made in Immich are imported into
the journal.

**What would change it:** probe 0.8 (does Immich accept dates through the API for external
library assets, and keep them across rescans? does it follow links and read sidecars in a
view?); how often the user edits in Immich.

**Questions for you:**
1. Do you edit dates or descriptions in Immich today, and should those edits win?
2. Is Immich the main way you browse, or one of several?

---

## D4 — How the library appears as folders (views)

**Question.** Browsable folders by shoot, date, device and type over SMB, without copying
originals and without touching the immutable `originals` dataset.

**Must respect.** Originals immutable and in their own dataset; hardlinks cannot cross datasets;
views are derived and rebuildable (Inv. 6) and never count as copies (X2).

| Option | How | For | Against |
|---|---|---|---|
| **A. Relative symlinks inside one SMB share** (current) | `views/by-shoot/…` → `../../originals/…`; Samba follows links that stay inside the share and shows them as files | No space; instant rebuild; obviously not copies (X2) | Every client sees them as files only through Samba; NFS clients resolve links themselves (mount layout must match); some tools (Immich, backup tools) treat links differently — probe 0.8 |
| B. ZFS block clones (current fallback) | Views are real files sharing blocks with originals (`copy_file_range`) | Every client and tool sees normal files | Look exactly like independent copies — the easiest way to make someone believe there is a backup (X2); per-file metadata cost; a rebuild rewrites every view file |
| C. Hardlinks | — | — | Impossible across datasets; would require views inside `originals` — rejected |
| D. Virtual filesystem (FUSE or a Samba VFS module) | vidlib serves the views on the fly | No files at all; always current | A vidlib service in the read path of every client; more code to trust and keep running |
| E. No folder views | UI and Immich only | Nothing to build | J3 promises plain folders over SMB |

**Current decision:** A, with B if probe 0.8 shows client problems. **Why:** links cannot be
mistaken for copies, cost nothing, and rebuild instantly.
**Proposed:** none.

**What would change it:** probe 0.8 from your actual clients (macOS Finder, Windows Explorer,
Linux, Immich): do in-share links open, play and stay read-only?

**Questions for you:**
1. Which clients browse the NAS (macOS, Windows, Linux, phones, TV/media players)?
2. Do any of them, or any backup tool, need to see real files rather than links?

---

## D5 — How often everything is re-checked (fixity and restore drills)

**Question.** How often every original is re-read and compared with its hash, and how often
restoring is actually practised.

**Why both:** `zpool scrub` finds blocks that no longer match their ZFS checksum on that pool.
It does not find a file changed through a legitimate write path (a bug, an application writing
through a share before it was read-only, an admin), a damaged replica that is not scrubbed, or
a restore procedure that no longer works. vidlib's fixity produces a per-asset event
(Inv. 8) and compares across copies; drills prove the copies are usable, not only present.

**Cost, for scale (assumed numbers):** a 20 TB archive read at 200 MB/s takes about 28 hours.
A full pass every 90 days is about 19 minutes of reading per day on average; every 30 days,
about an hour a day.

| Option | Detection time for silent damage | Cost | Notes |
|---|---|---|---|
| **A. Full pass every 90 days + a random sample daily** (current) | ≤ 90 days per file; a systematic problem (bad firmware, a bug) shows in the daily sample within days | Low, spread out | Short against disk lifetimes, so a second copy is very unlikely to fail in the same window |
| B. `zpool scrub` only | Physical damage on that pool only | Lowest | Misses logical changes and replicas; no per-asset evidence |
| C. Every 30 days | ≤ 30 days | 3× A's reads | Little gain while two independent copies exist |
| D. Yearly | ≤ a year | Lowest of the passes | A failing second copy in the same year becomes plausible |

**Drills — current:** a random sample restored and verified monthly, a full restore yearly.
**Proposed** (from the FMEA): (1) the offline disk is fully read back at every rotation, so the
yearly full drill is mostly already done (A15); (2) once a year a drill uses **only standard
tools** (`b3sum -c`, `ascmhl-debug verify`, no vidlib), proving the archive survives vidlib
(A14); (3) drills use the escrowed keys, not the ones cached on the machine (A13).

**Current decision:** A, monthly sample drill, yearly full. **Why:** at this archive size the
cost is small, and 90 days keeps the window for a double failure negligible.

**What would change it:** the archive size (0.3) and pool read speed (0.7) — if a full pass
took weeks, the period would grow and the sample would carry more weight.

**Questions for you:**
1. Is a background read of the whole pool every 90 days acceptable on your NAS (noise, other
   users)?
2. Are you willing to do a 30-minute manual drill once a year?

---

## D6 — How the travel SSD is protected

**Question.** The portable SSD holds the travel copies (J2). It can be lost or stolen — often
together with the laptop (S1, S6). How is it encrypted and unlocked?

**Must respect.** Zero required interactions for a known device (J1/J2); the copy must stay
readable when the laptop breaks on the road (S7); a thief with the bag must not read it.

| Option | Unlock | For | Against |
|---|---|---|---|
| **A. LUKS2, key in the laptop keyring, recovery key at home** (current) | Automatic on the laptop | No interaction | Protects against a thief with the bag only if the laptop disk is itself encrypted and the laptop is off or locked; with the laptop broken, the SSD is unreadable until home |
| B. LUKS2, passphrase at every mount | Typed | Independent of the laptop | One interaction per trip; a forgotten passphrase loses the travel copy |
| C. LUKS2 with TPM2 or FIDO2 enrolment (`systemd-cryptenroll`) + a recovery passphrase | Automatic on this laptop / with the key | No interaction; a stolen SSD alone is useless; the recovery passphrase opens it anywhere | Tied to the laptop's TPM; needs a recovery passphrase that is actually reachable on the road |
| D. No encryption | — | Readable anywhere | A lost SSD exposes everything — rejected for footage of people |
| E. Hardware-encrypted SSD | Vendor PIN or software | No setup | Closed implementation with a history of flawed vendor encryption; not checkable — rejected |
| F. VeraCrypt | Passphrase | Readable on Windows and macOS too | Extra software; usually a passphrase per mount |

**Current decision:** A. **Why:** LUKS is native, checkable and standard on NixOS; keyring
unlock keeps J2 interaction-free.
**Proposed:** keep LUKS2, but (1) make full-disk encryption of the laptop a stated
precondition (without it, A protects nothing when both are stolen); (2) keep the recovery
passphrase in a password manager reachable from the phone, not only at home (S7); (3) optional
TPM2 enrolment (C) instead of a keyfile in the keyring.

**What would change it:** whether the laptop disk is encrypted; whether the SSD must be read on
non-Linux machines.

**Questions for you:**
1. Is the laptop's disk encrypted today?
2. Would you ever need to read the travel SSD on a Mac or Windows machine?
3. Where do you keep recovery secrets today (password manager, paper)?

---

## Decision log

| Date | Decision | Change | Reason |
|---|---|---|---|
| 2026-12-05 | D1–D6 | Taken (PLAN.md §Decisions) | Plan rewrite |
| 2026-12-05 | D1–D6 | Options and trade-offs written up; refinements **proposed**, not applied: D1 clone-in for same-pool sources; D2 pull replica with own snapshots, offline disk read back at rotation; D3 conflict policy; D5 standard-tools drill and escrowed keys; D6 laptop FDE precondition and reachable recovery passphrase | First-principles review and the new FMEA rows (A11, A13–A15, S7, X2) |
