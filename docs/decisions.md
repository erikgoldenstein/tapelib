# Decisions D1–D7 — options, trade-offs, reasoning

PLAN.md §Decisions lists D1–D7 in one line each. This document explains each one so it can be
reasoned about on its own: the question, what any answer must respect, the options, their
trade-offs, the decision and why, what would change it, and what is still open. Every change is
logged at the end; nothing is changed silently.

The constraints that recur:
- **Invariants** (PLAN.md): originals immutable (1), nothing counts until verified (2), content
  identity (4), the archive is the truth (5), every claim checkable without tapelib (7),
  protection levels computed (9), clients can only add (10), plain files (11).
- **Protection levels:** `SafeToFormat` = ≥ `numcopies` (2) verified copies on independent
  devices, at least one at home; `Archived` = that plus a verified copy in a second failure
  domain.
- **FMEA rows** referenced as C…, T…, A… (`docs/fmea.md`).

## The boundary: what tapelib does and what it leaves to other tools

(Added 2026-12-05 after the D2 discussion: "where is the line between tapelib and the fs?")

**tapelib moves bytes only where no standard tool does it with the guarantees custody needs.
Everywhere else it observes, verifies and counts.**

| Job | Who | Why there |
|---|---|---|
| Card → server, travel store → server, legacy import | **tapelib** | Needs uncached re-reads (T11), recycled-name handling (C4), resumable verified transfer and the computed "safe to format" — no standard tool does all of it |
| Pool → home replica, nightly | **ZFS tools** (syncoid/sanoid or zrepl) | Block-level, incremental, checksummed on receive, far better tested than anything tapelib would write |
| Copy to an offline disk, S3, another server | **standard tools** first (syncoid, `rclone`, `restic`); a tapelib replicator only where none fits | Same reason; tapelib adds no value by re-implementing sync |
| "Is this copy really there and intact?" | **tapelib verifier** at each location | The protection level must rest on reads tapelib made, not on another tool's exit code (Inv. 2) |
| Snapshots, holds, scrub, `readonly` | **ZFS**, configured by the NixOS module | Filesystem features; tapelib checks they are in place (A10) |

So a nightly syncoid replica *counts as a copy* as soon as the tapelib verifier on that machine
has read and hashed the files; tapelib does not need to run the replication. A location is a
configured entry (path or endpoint, failure domain, verifier); replication is just how bytes
arrive there.

---

## D1 — How footage that already exists enters tapelib (J0)

**The question, sharpened** (2026-12-05). Two situations look alike but are different:

1. *A client has files, the server may already have them* (card ingest, travel sync, an old
   drive plugged into the laptop). Your model is exactly right here: the client sends the
   hashes, the server answers which contents it already holds **verified**, only the missing
   bytes travel. This is not a D1 option — it is how every tapelib transfer works (content IDs,
   Inv. 4), now written down as the **have-list exchange** below.
2. *The files are already on the server*, in some folder on the pool (e.g. `/tank/videos/2019`),
   outside tapelib's archive. Nothing has to travel — but those files are not sealed, not
   immutable and not in tapelib's layout. **D1 is only about this case:** how they get into
   custody. "Files that grow" play no part: the issue is not change over time but that they sit
   in a folder tapelib does not control.

**Have-list exchange (decided, from your answer).** The client hashes each file from an
uncached read (T11), sends the list of content IDs, and the server answers with the IDs it holds
as *sealed and verified* — not merely "known to the catalog" (FMEA T15). Known contents are
recorded as provenance ("this card also held X"); only unknown ones are transferred. The card's
`SafeToFormat` is computed per content from the server's verification events, whether the bytes
came from this card or an earlier one.

**Must respect** (for case 2). Sources never modified (J0). Exact reconciliation (L3). Originals
immutable (Inv. 1) and plain files (Inv. 11). No doubling of space for a large archive.

| Option | How | For | Against |
|---|---|---|---|
| A. Copy in | Copy into `originals/imports/<time>_<import-id>/` (label in the report, ADR 0012), verify, seal | One layout and one immutability mechanism; source stays as an extra copy | Double space until the source is deleted; reads and writes everything |
| **B. Clone in** | As A, but `copy_file_range` makes a ZFS block clone: same layout, almost no space or time | A's uniformity at near-zero cost; the 0.8 VM probe shows cross-dataset clones work on OpenZFS 2.4 | Same pool only; a clone shares blocks with the source, so it is never counted as an extra copy (it doesn't claim to be); needs block cloning enabled and trusted on the real pool (probe 0.8) |
| C. Adopt in place | Snapshot + `readonly`, register as a location | No space, no time | Two layouts forever; immutability rests on a reversible setting (A10) |
| D. Index only | Catalog, no custody | Cheapest | No guarantees — rejected |
| E. Move in | Rename into `originals` | No copy in one dataset | Modifies the source; impossible across datasets — rejected |

**Decision (2026-12-05):** **B** for sources on the same pool, **A** for everything else (old
drives go through the have-list exchange, so only contents the server lacks travel), **C** only
if neither fits. **Why:** it matches your intent — content already on the server is never moved
or duplicated — while keeping one layout and one immutability mechanism.

**What would change it:** probe 0.8 on the real pool (block cloning enabled, `copy_file_range`
honoured, clones surviving snapshots and `zfs send`). If cloning is off or untrusted, B falls
back to A for sources that fit in free space, C for the rest.

**After the import: what happens to the legacy source** (decided 2026-12-05).

| | Keep it | Delete it |
|---|---|---|
| Same-pool folder (cloned in) | Pro: a fallback if the import had a bug. Con: it is **not** an extra copy (same blocks, same pool), so it protects only against tapelib mistakes, not against disk or pool loss; it stays writable and shared, so people keep using and sorting the old tree; Immich and other tools index the footage twice | Pro: one tree, no duplicates in Immich, nothing to confuse. Con: frees almost no space (the clone still references the blocks); an import bug found later has no fallback |
| Old drive (copied in) | Pro: a real extra copy on separate hardware. Con: an old, unmonitored drive of unknown health; it counts for nothing unless registered and verified | Pro: the drive can be reused. Con: one fewer physical copy |

**Decision:** tapelib never deletes a source by itself (J0). Once every content of a source is
`SafeToFormat`, it offers a three-step **retirement**:
1. **Retire:** the source is unshared and set read-only, so nobody keeps working in the old
   tree (a same-pool folder is snapshotted first).
2. **Grace period:** default 90 days (setting). The user works only with the tapelib library; an
   import bug found now can still be repaired from the snapshot.
3. **Delete:** offered after the grace period, admin-confirmed, journaled. Same-pool: destroy
   the folder and its snapshot. Old drive: "may be wiped or reused" — or, if the user prefers,
   register it as an *offline location*: then it counts as a copy, but only while it passes
   verification at each rotation like any offline disk.

**Why:** keeping a same-pool folder only protects against tapelib's own import bugs, and the
snapshot during the grace period buys exactly that without two live trees. The VM probe
confirms a clone stays intact when its source is deleted (`clone_survives_source_delete`). An
old drive is worth keeping only if it is verified, so it becomes a location by choice, not by
neglect.

---

## D2 — Where the copies live

**Question.** Which copies, on which devices, in which places — and which must exist before a
card may be formatted?

**Threats** (FMEA): disk or pool failure (A2) · house lost (A4) · ransomware or admin mistake
(A5, A6) · replication carrying damage along (A11) · silent corruption (A1) · lost keys (A13).
Disk failure ≈ 1.5 % per drive and year (Backblaze 2024).

| Option | Covers | Gaps |
|---|---|---|
| Replica at home (e.g. nightly syncoid) | Disk and pool failure | Site loss; ransomware if the NAS can delete on it |
| Offline disk, rotated, kept elsewhere | Site loss, ransomware | Footage newer than the last rotation |
| Replica at another site | Site loss, automatic | Needs another household |
| Cloud object storage (S3-compatible, object lock, client-side encryption) | Site loss, ransomware (lock), automatic | Cost, restore speed, vendor |
| Offline disks only | Site loss, ransomware | No automatic second copy |

**Decision (2026-12-05, from your answer):** these are **all options, not one choice**. tapelib
knows *locations*, each with a type, a failure domain and a verifier, and computes protection
levels from what is verified where (see §The boundary). Replication is done by standard tools —
your nightly syncoid replica is simply a location. Built first: ZFS replica locations (verified
by `tapelib-verifier` on the replica) and file-copy locations (offline disk). **Later:** an
S3-compatible location type (a second endpoint as cloud backup); its verifier needs a read-back
strategy that respects egress costs, designed when it is built.

**Settings, with defaults:**
- `numcopies` = 2; the level required before formatting = `SafeToFormat` (2 verified copies on
  independent devices, one at home). Can be raised to `Archived` (keep cards until a copy exists
  outside the house).
- Offline disk rotation reminder: 30 days.

**Recommendation for your syncoid setup** (not enforced by tapelib, but checked): run it as a
**pull** from the replica (`syncoid` on the replica host), with the replica's own sanoid
retention, so the NAS has no rights to delete there (A11). tapelib warns when a replica's
snapshots disappear faster than its retention allows.

**What would change it:** a second site or an S3 provider becoming the main off-site copy.

---

## D3 — Dates in Immich vs dates in tapelib

**Your requirement (2026-12-05):** if tapelib and Immich disagree, Immich shows its date and
tapelib shows its own; the behaviour is a user setting.

**Design.** Treat it as a three-way comparison, the way version control merges:
- **base** — the date in the file's own metadata (what Immich reads when indexing),
- **tapelib** — the corrected date (clock periods, user decisions),
- **Immich** — what Immich currently shows.

From these, each side's change is visible: Immich ≠ base means someone edited in Immich;
tapelib ≠ base means tapelib corrected it. Nothing is ever overwritten that the other side's user
edited.

Setting `immich.dates`, per library:

| Value | Behaviour | Writes to Immich |
|---|---|---|
| **`independent`** (default, your choice) | Each shows its own date. tapelib reads Immich's date (read-only API) and shows "Immich shows a different date" where they differ | Never |
| `tapelib-to-immich` | tapelib pushes its corrected date — only where Immich still shows the base date (or the date tapelib pushed last); an Immich edit is left alone and reported | Dates only, never files |
| `immich-to-tapelib` | An Immich edit becomes a *suggested* correction in tapelib; accepting it journals a decision | Never |

Immich indexes the originals as a read-only external library in every mode (J6). In the default
mode tapelib needs only a read-only Immich token, so a changed Immich API cannot damage anything
— at worst the "differs" hint disappears until the adapter is updated.

**Options considered and why they lost:** pushing always (overwrites Immich edits — rejected);
a generated view with XMP sidecars (a second tree to keep consistent; kept only as a fallback if
the push mode cannot work through the API, probe 0.8); uploading into Immich (Immich's copy is
outside custody — rejected).

**Decision (2026-12-05):** as above, default `independent`.

**What would change it:** probe 0.8 — whether Immich keeps API-set dates for external-library
assets across rescans (needed only for `tapelib-to-immich`).

**Update (2026-12-07, `immich-vm`, Immich 3.4.2):** Immich does **not** keep a date set through
the API (or by hand) on a read-only external library: it stores the edit as an XMP sidecar
beside the file, that write fails, and it re-reads the file and shows the camera date again
within seconds. It also does not follow symlinks (a links view is empty to it). Your decision:
- `independent` stays the default; push mode re-reads what it pushed (`verify_after_s`) and
  reports dates Immich did not keep as *reverted*, never as pushed, and does not remember them;
- corrected dates reach Immich through tapelib's own sidecars: Immich indexes
  `views/by-shoot` built as **clones** with sidecars (`tapelib views --mode clones --sidecars`,
  adapter `library = "by-shoot"`); a correction reaches Immich when the views are rebuilt and
  Immich rescans. On ZFS, clones cost no space with block cloning; elsewhere they are copies.
- Edits made in Immich cannot persist on the read-only library in any mode.

---

## D4 — How the library appears as folders (views)

**Question.** Browsable folders by shoot, date, device and type, without copying originals and
without touching the immutable `originals` dataset.

**Your answer (2026-12-05):** all kinds of clients (Linux, macOS, iOS, Android; Windows
possibly later); both options sound reasonable.

**Why symlinks can work for every platform:** Samba resolves a symlink **on the server** and
hands the client a normal file, as long as the link stays inside the share (`follow symlinks =
yes`, `wide links = no`). Windows, macOS and phone file apps therefore see ordinary files. The
exceptions are clients that resolve links themselves: NFS clients, and Linux SMB clients mounted
with SMB 3.1.1 POSIX extensions. For them the links are *relative and inside one share*, so they
resolve correctly whenever the share root is mounted.

| Option | For | Against |
|---|---|---|
| **A. Relative symlinks in one SMB share** | No space; instant rebuild; cannot be mistaken for copies (X2) | Clients that resolve links themselves need the share root mounted; some tools (backup, Immich) may follow or skip links — probe 0.8 |
| **B. ZFS block clones** | Real files for every client and tool | Look exactly like independent copies (X2 — someone may believe they have a backup, or delete "duplicates"); a rebuild rewrites every file |
| C. Hardlinks | — | Impossible across datasets — rejected |
| D. Virtual filesystem (FUSE / Samba VFS) | No files, always current | A tapelib service in every client's read path — rejected for now |

**Decision (2026-12-05):** both, as a **per-view setting**: `views.<name>.materialize =
symlink` (default) or `clone`. Clone views live in a separate, clearly named dataset
(`views-files/`), are excluded from copy counting and from backups by default.

**VM probe result (2026-12-05, `probe-samba-vm`):** with `follow symlinks = yes`, `wide links =
no`, `read only = yes`, a pure SMB client (smbclient, as Windows and macOS speak it) and the
Linux kernel client (SMB 3.1.1) both get the in-share link as a **regular file** with the
original's bytes; links leaving the share (absolute or `..`) are refused; writes and deletes
are refused.

**What would change it:** probe 0.8 from real clients (macOS Finder, Linux, iOS/Android file
apps; Windows when it arrives): do in-share links open, play and stay read-only? The VM settles the server side; only the real client apps remain.

---

## D5 — Re-checking copies (fixity) and restore drills

**What fixity is:** re-reading every file of every copy and comparing its BLAKE3 hash with the
hash recorded at ingest — yes, re-checking all hashes. Your question "is it necessary, with
ZFS?" is the right one. What ZFS already does, and what it cannot:

| Damage | `zpool scrub` | tapelib fixity |
|---|---|---|
| Bits rot on a disk of the pool | finds and repairs (if redundant) | finds |
| Wrong bytes written in the first place (bad RAM before write, a bug, an app writing through a share before it was read-only) | **no** — ZFS checksums whatever it was given | finds: the reference is the hash taken from the card |
| A file deleted or replaced by a legitimate write | **no** — scrub doesn't know which files should exist | finds |
| Copies not on ZFS (offline ext4 disk, S3, travel SSD) | **no** | finds |
| A replica silently stale or broken | **no** | finds — and copies count only while recently verified (A3) |

**Making it cheap on ZFS** (new, first principles): an originals dataset is never written after
seal. So on a ZFS location, "nothing changed logically since the seal" can be proven without
reading the data: the seal snapshot still exists and is held, and **`zfs diff <seal-snapshot>`
is empty** (and the dataset's `written@<seal-snapshot>` is 0).

VM probe result (2026-12-05, OpenZFS 2.4): `zfs diff` stays empty after reads and shows a
written file; but with `atime=on`, merely *reading* files makes `written@` non-zero (13 KB of
access-time metadata). So originals datasets get **`atime=off`** (also less wear), and the seal
check uses both: empty `zfs diff` and `written@` = 0. Replicas received with `zfs send`
contain cloned files as full data (`clone_replicates_via_send`). Together with a clean scrub,
that covers the table above for ZFS locations at near-zero cost. The full hash re-read then only
guards against ZFS itself being wrong, which justifies a long interval.

**Decision (2026-12-05), all intervals are settings:**

| Check | Where | Default | Cost |
|---|---|---|---|
| Seal check (snapshot held, `zfs diff` empty, last scrub clean) | ZFS locations | daily | seconds |
| Random sample re-hash | every location | daily, ~0.1 % of files | minutes |
| Full re-hash | ZFS locations | 365 days | 20 TB at 200 MB/s ≈ 28 h, spread out |
| Full re-hash | non-ZFS locations | 90 days, and at every rotation for offline disks | as above |
| Restore drill | sample monthly; full yearly, **with standard tools only** (`b3sum -c`, `ascmhl-debug verify`) and the escrowed keys | — | ~30 min of your time per year |

The daily sample is there for *systematic* problems (a firmware bug, a broken replica): with
0.1 % a day, a problem affecting 1 % of files is found within days, not after a full interval.
The drill checks something fixity cannot: that a restore actually works — the procedure, the
tools, the keys.

**What would change it:** the archive size (0.3) and read speed (0.7); probe 0.8 confirming
`zfs diff` and holds behave as expected on the replica after syncoid receives.

---

## D6 — How the travel SSD is protected

**Your proposal (2026-12-05):** an encrypted *folder* on a normal drive (as in KDE Plasma
Vault), instead of encrypting the whole drive with LUKS; do not require laptop disk encryption.

**Is it a fair approach? Yes.** Plasma Vault is a front end for **gocryptfs** (or CryFS): every
file is encrypted on its own and stored as an ordinary file in a folder. Compared with LUKS:

| | Encrypted folder (gocryptfs) | LUKS (whole drive) |
|---|---|---|
| Drive stays normal, usable for other things | **yes** | no |
| Readable on other systems | Linux; macOS via macFUSE; Windows via cppcryptfs (same format) | Linux only in practice |
| Hides contents and names | yes | yes |
| Hides file count, approximate sizes, folder shape, timestamps | no | yes |
| Corruption detected on read | yes (authenticated encryption: a damaged file gives a read error, never wrong bytes) | no (ZFS/ext4 above would have to) |
| Speed | FUSE overhead; well above a USB SSD's needs | native |
| Licence / how tapelib uses it | MIT, run as an external program (as with exiv2) | kernel |

What leaks — how many clips, roughly how big, when written — does not matter for footage. The
read-time integrity check is a bonus for custody.

**The real risk is the filesystem underneath, not the encryption.** "A normal drive" usually
means **exFAT**, which has no journal: unplugging during a write can damage the directory
structure, not just the file being written (FMEA S8). Mitigations: tapelib never counts a travel
copy before it has been read back (Inv. 2), and the travel store is re-verified after every
reconnect. Recommendation: **ext4** if the drive is only used with Linux machines, exFAT only if
it must be read on macOS/Windows without extra software.

**Laptop disk encryption is not required:** the vault password sits in the laptop's keyring
(KWallet / GNOME Keyring), which is itself encrypted with your login password. A thief with the
switched-off laptop needs that password. Without disk encryption this protection is only as
strong as the login password — documented, not enforced.

Rejected: EncFS (known weaknesses, Plasma Vault itself warns about it); hardware-encrypted SSDs
(closed, with a history of broken implementations); no encryption at all as a default (footage of
people) — but available as a setting.

**Decision (2026-12-05):** setting `travel.encryption = gocryptfs` (default) | `luks` | `none`.
Default: a gocryptfs vault folder on the travel drive, password in the laptop keyring, recovery
password in your password manager (reachable from the phone, S7). A vault created by Plasma
Vault (gocryptfs backend) can be used as is.

**What would change it:** a practical problem with FUSE on the laptop; needing the travel copy on
Windows without cppcryptfs.

---

## D7 — Does tapelib need to know which card (data carrier) it is?

**Question** (user, 2026-12-05): is it enough to check whether every file is already backed
up, and which files matter, instead of remembering carriers?

**What carrier identity could be for, and why each fails or is not needed:**

| Use | Needs carrier identity? |
|---|---|
| "Is this card backed up?" / safe to format | **No.** Hash every file (it must be read anyway, T11) and ask the have-list (D1): a card is safe when *every file on it* has enough verified copies. This is exact; carrier identity would only be a shortcut, and the shortcut is the dangerous rule (name + size + date, prior art). |
| Skip re-reading a known card | **Must not.** Names recycle (C4) and files change (C14); only reading the bytes proves anything. |
| Which *device* recorded (clock correction, shoots) | **The wrong key.** Cards move between devices and devices use many cards. Device identity comes from the files: embedded make/model/serial; else the layout (naming pattern, file kinds) as a learned hint; else "unknown device" — custody never waits for it. |
| History ("this card was ingested before") | **No.** Derived from content: "all 120 files already archived, first on …". |
| Provenance | Kept, not used: volume serial, label and SD CID (when the reader exposes it) are journaled with each ingest as facts, never as a decision input. |

**Which files matter:** all of them by default — tapelib copies the whole tree byte for byte
(C13); it cannot know which bytes a device or a person will need. One generic exception: files
written by *host operating systems*, not by the device (`.DS_Store`, `._*`, `.Trashes`,
`.Spotlight-V100`, `.fseventsd`, `System Volume Information`, `$RECYCLE.BIN`, …). They are
copied and protected like every other file (the card is read-only mounted and copied in one
pass, so they never need an exemption from "safe to format"); they are only kept out of the
library view (no assets, proxies or shoots) and counted separately in the report. The list is a
small, documented, user-editable setting — no device-specific rules. Nothing is ever excluded
from custody by a list.

**Fingerprinting card layouts to skip "unneeded" files** (user question, 2026-12-05, e.g.
per-clip XML sidecars):

| | Skip by layout fingerprint | Keep everything |
|---|---|---|
| Space saved | Sidecars, catalogues, thumbnails are KB next to GB of video: well under 0.1 % | — |
| If the guess is wrong | Irreversible once the card is formatted: e.g. a sidecar that holds the only copy of capture frame rate, gamma/colour settings, time-zone offset or timecode changes, which grading and conform tools read | Nothing lost |
| Maintenance | A table per vendor and firmware; a firmware change silently misclassifies files | None |
| Agnostic | No | Yes |

Rejected for custody: everything is kept. Layout knowledge is still useful, but only for
*presentation*: grouping a sidecar, thumbnail or proxy with its clip, hiding it in the library,
and reading metadata from it. Clutter is solved by the view, not by deleting bytes. Grouping is
generic first (shared counter and stem, same folder or a parallel one, recorded together); a
small optional table of layout hints only improves grouping and can never drop a file.

**Decision (2026-12-05):** carriers are anonymous. Every custody decision is per file content;
carrier facts are provenance only. J1's "known device → zero interactions" means a device
recognised from its files, not a recognised card.

**What would change it:** nothing in custody; a device without any identifying content and an
ambiguous layout only lowers the time-correction confidence.

---

## Decision log

| Date | Decision | Change | Reason |
|---|---|---|---|
| 2026-12-05 | D1–D6 | Taken (PLAN.md §Decisions) | Plan rewrite |
| 2026-12-05 | D1–D6 | Options and trade-offs written up; refinements proposed | First-principles review, new FMEA rows |
| 2026-12-05 | — | §The boundary added: tapelib moves bytes only where no standard tool gives custody's guarantees; elsewhere it verifies and counts | User's D2 question |
| 2026-12-05 | D1 | Copy in → **clone in** (same pool), copy in otherwise, adopt as last resort; **have-list exchange** written down for all transfers | User: "only send the files that are not on the server yet" |
| 2026-12-05 | D2 | One placement → **locations as options**; replication by standard tools (syncoid); S3 location later; format level a setting | User: "they should be options … add a second S3 endpoint later" |
| 2026-12-05 | D3 | API push → **`immich.dates` setting, default `independent`** (each shows its own date, differences shown in tapelib); three-way comparison for the push/pull modes | User: "show the immich date in immich and the tapelib date in tapelib … a setting" |
| 2026-12-05 | D4 | Symlinks with clones as fallback → **per-view setting**, symlinks default | User: all platforms, both options reasonable |
| 2026-12-05 | D5 | 90-day full pass → **tiered**: daily ZFS seal check + daily sample; full re-hash yearly on ZFS, 90 days elsewhere and at rotation; all intervals settings | User asked whether a full re-hash is needed on ZFS; `zfs diff` against the held seal snapshot proves "no logical change" cheaply |
| 2026-12-05 | D6 | LUKS → **gocryptfs vault folder** (setting: gocryptfs / luks / none); laptop FDE not required | User: "an encrypted folder … keeps the drive very normal"; "do not necessitate disk encryption" |
| 2026-12-05 | D1 | Legacy sources after import: **retire → grace period (90 days, setting) → delete**, never automatic; an old drive may instead be registered as an offline location | Open question closed; pros and cons in §D1 |
| 2026-12-05 | D5 | Originals datasets get `atime=off`; seal check = empty `zfs diff` **and** `written@` = 0 | `probe-zfs-vm`: with `atime=on`, reads make `written@` non-zero |
| 2026-12-07 | D3 | Push alone → **reverted-check on push; corrected dates via by-shoot clone views with tapelib sidecars** | `immich-vm`: Immich reverts edits on a read-only library and does not follow symlinks; user chose "read-only + tapelib XMP" |
| 2026-12-05 | D4 | Server-side link resolution confirmed in a VM (smbclient and kernel cifs); only real client apps remain to check | `probe-samba-vm` |
| 2026-12-05 | D7 | Added: carriers are anonymous; custody per file content; device identity from content; host-OS artifacts copied and protected, hidden from the library | User: "do you need to remember if a data carrier is the same?" |
| 2026-12-05 | D7 | Layout fingerprints may only group and hide files, never skip them | User asked whether common card layouts could be fingerprinted to skip XML sidecars |
