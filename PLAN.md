# tapelib — Plan

**tapelib is the custody and organization layer for everything captured on external devices.**
It proves that every byte that left a card (or an old drive) is safe, keeps proving it for
years, and turns those bytes into an automatically organized library you can work with: edit on
a weak laptop with proxies, send the project home, render from the originals on the GPU server.

Two jobs, in this order of importance:
1. **Custody** — chain of custody and fixity, like a DIT on set and an archivist afterwards:
   nothing is lost, nothing is silently altered, and every claim ("safe to format", "intact",
   "restorable") can be checked by tools that are not tapelib.
2. **Organization** — shoots, corrected times, proxies, views, editing, without manual work.

How this plan works:
- **Evidence first.** Real cards, real clocks, the real existing archive and the real laptop
  are measured before anything is designed in detail. Assumptions that the evidence breaks are
  fixed in this plan, not worked around in code.
- **Failure-driven.** A failure-mode analysis (`docs/fmea.md`) drives the spec and the test
  suite. Every failure row names its detection and the test that proves it.
- **Thin end to end, then deep.** A walking skeleton through every journey comes early, in a
  minimal simulation; the full simulation and fault matrix grow around it.
- **Simulation before real infrastructure**, and **read-only before read-write** on real data.
- **No phase starts until the previous gate passes.** Gates are judged by checks that do not
  depend on tapelib's own code (§Evidence of correctness), not by "tests green" alone.

What changed from the previous plan is listed at the end (§Changes from the previous plan).

---

## Product

### Journeys
| # | Journey | Acceptance criteria |
|---|---|---|
| J0 | **Bring in what already exists** — footage already on the NAS and on old drives | A read-only **inventory** first: every file hashed and classified (new / duplicate of / already in tapelib / unreadable / excluded with reason). Then import with provenance (original path, folder names, time source). **Reconciliation is exact:** imported + duplicates + excluded = 100 % of source files, by count and bytes. Sources are never modified; deleting them is the user's decision, offered only when `numcopies` is met. |
| J1 | **Ingest at home** — plug in the card | Known device (recognised from its files, not from the card, D7): **zero required interactions**. New device: one optional prompt (name it). Progress, a transfer report, and a **"safe to format"** notification. Total time ≤ 2.2× the card's raw read time (copy + source re-read), measured in Phase 0. |
| J2 | **Ingest on the go** — no home network or a bad one | Same as J1, fully offline, to laptop disk + portable SSD (encrypted), each verified: **travel-safe**. Syncs home automatically (resumable, prioritized, over WireGuard) when possible; the home copy is re-verified before it counts. |
| J3 | **Library without organizing** | Every asset lands in an automatic **shoot** (grouped by corrected capture time across devices and cards), with proxies and thumbnails. Browsable by shoot, date, device and type in the tapelib UI, in Immich (correct dates) and as plain folders over SMB. Corrected times carry a **confidence**. Renaming, merging, tags and ratings are optional. |
| J4 | **Edit on the weak laptop** | Check out a shoot or selection in one action; proxies play and scrub in real time on the actual laptop (measured); works offline after checkout. |
| J5 | **Render at home** | Send the project in one action; the GPU node renders **from the originals**, frame-accurate to the proxy edit; the result is a library asset with lineage; the laptop is notified. |
| J6 | **Years later** | Every original is re-verified on a schedule; every copy's state is known; a restore drill runs on a schedule and is logged; the catalog, including every user decision, can be rebuilt from the archive alone. The UI says plainly what is not yet protected. |

### Protection levels (what the user is told, per asset, shoot and card)
| Level | Meaning |
|---|---|
| `Ingested` | ≥ 1 verified copy in a tapelib store. Card **not** safe to format. |
| `TravelSafe` | ≥ `numcopies` verified copies on independent devices, but none at home (e.g. all in the travel bag). |
| `SafeToFormat` | ≥ `numcopies` verified copies on independent devices, at least one at home. |
| `Archived` | `SafeToFormat` **and** ≥ 1 verified copy in a second **failure domain** (another site, or an offline disk kept elsewhere). Shown openly as missing until that copy exists. |

Each location records a **device** and a **failure domain** (`home`, `travel`, `offsite`,
`offline`). Two datasets on one machine count once; the NAS and a replica in the same house are
two devices but one failure domain.

### Scope
- **Now:** removable cards (cameras, audio recorders, action cams) and **folder sources**
  (existing NAS datasets, old drives, scanner and DVR export folders). Folder sources are core,
  because J0 needs them.
- **Extensions (ports allow them, not in the phases):** MTP/PTP devices (`gphoto2`), live
  watched folders for scanners/DVRs, native SMB client, S3 targets, more editors and renderers,
  Tailscale/Headscale overlay.
- **Content analysis (designed, analyzers are extensions):** data read from what files show
  and sound like — marker codes (QR on a phone screen or a sound) carrying true time, GPS,
  project, notes; later faces, speech, scenes, audio-based multi-device sync. Phase 1 builds
  the seams (field candidates with source, clock sessions, `analyze` jobs, observation store,
  proposal → decision flow), so an analyzer is a worker + a schema. `docs/content-analysis.md`.
- **Not goals:** a gallery (Immich), an editor (FilmCraft or others), a general backup tool.

---

## Ground rules

### Invariants (non-negotiable, every phase)
1. **Originals are immutable.** Once sealed, an original's bytes and path never change.
2. **Nothing counts until verified.** A copy counts only after the receiving store has
   re-hashed it independently and the hash matches the source-side hash. A card ingest also
   requires an independent re-read of the source and a match with camera-written checksums
   where present. "Independent" means from the medium, never from a cache (page cache, ZFS
   ARC): a cached re-read compares RAM with RAM (FMEA T11).
3. **Every crash leaves a recoverable state.** Kill -9 or power loss at any point → restart →
   resume or clean rollback. Never a complete-looking partial ingest, import, sync or render.
4. **Identity is content, not path.** Assets are keyed by a self-describing ID
   `blake3-s<size>-<hash>`; MHL manifests also carry XXH64/XXH3 for interoperability. Card and
   source paths are provenance metadata only (cards get reformatted, names recycle).
5. **The archive is the source of truth, the catalog is a projection.** Everything that is
   not regenerable — ingests, imports, verifications, replications, deletions **and every user
   decision** (device names, clock periods, shoot renames/merges, ratings) — is written to an
   **append-only, hash-chained journal in the archive** before it is acknowledged. The SQLite
   catalog can be rebuilt from originals + MHL + journal and must come out identical.
6. **Derived data is disposable.** Proxies, thumbnails, waveforms, HLS, views, XMP, indexes
   are rebuilt from originals + journal, keyed by `asset ID + recipe version`.
7. **Every claim is independently checkable.** Seal-time ASC MHL in every ingest, and a plain
   `b3sum`-format hash list of the whole archive exported to every copy location, so
   `ascmhl-debug verify`, `b3sum -c` or `xxhsum` can verify the archive without tapelib.
   (ascmhl 1.2 ships its read-only `verify` in the `ascmhl-debug` binary; `ascmhl create`
   also verifies but writes a new generation, so it is never run on originals. Pinned by the
   `ascmhl-oracle` flake check.)
8. **Every verification is an event.** Each fixity check, replication verify and restore
   drill is a journal event (who, what, when, result, tool version) — a preservation history
   per asset (PREMIS-style), not only a current status.
9. **Protection levels are computed, never asserted.** `SafeToFormat` and `Archived` follow
   only from verified copies on independent devices and failure domains (§Protection levels).
   A manual "format anyway" is recorded in the journal and the transfer report and warns until
   the copies exist.
10. **Clients can only add.** Agent and import credentials cannot delete or overwrite. Deletion
    is an admin operation that respects `numcopies`, leaves a tombstone event, and is
    reversible until the next snapshot expiry.
11. **Originals are plain files in plain directories.** No symlinks, no containers in the
    originals tree. Generated views may use relative links (§Archive layout).
12. **Organization is derived, never imposed on originals.** Shoots, names, tags and corrected
    times live in the journal/catalog and generated outputs, never in the originals.
13. **Never fail silently.** Anything that breaks an invariant or reduces a guarantee is
    surfaced (log + metric + UI + report), never quietly worked around.
14. **Native at runtime.** No external programs at runtime. tapelib's own binary may run as an
    isolated child (`tapelib inspect|poster|hls-stream|live-stream`) so untrusted media parsing
    cannot crash or hang the custody process: with a timeout, killed with its parent, returning
    data only (ADR 0015). External tools (exiftool, ffprobe,
    MediaInfo, ascmhl, b3sum, xxhsum, ffmpeg) only in tests, as oracles and fixture
    generators. External applications (renderer, zrepl, Immich) are integrated through
    documented APIs/protocols as supervised services. One opt-in exception, off by default:
    the `exiv2` program as a fallback metadata reader — GPL, so it runs as a separate process,
    is never linked or bundled, and every value it supplies is recorded as coming from it.
15. **Modular by ports, not by product.** The core knows no specific editor, renderer, gallery,
    GPU vendor, storage product or network overlay.
16. **Open-source dependencies only** (`cargo-deny`, UI licence check). Exceptions: NVIDIA
    user-space driver, Apple toolchain for iOS.
17. **Simulation first; read-only first.** Every feature is proven in the Nix simulation
    (same NixOS modules as production) before real infrastructure; on real infrastructure,
    every feature runs read-only or against `tapelib-staging` before production.

### Evidence of correctness (judges every gate; none of it is tapelib's own code or opinion)
| Journey | External check |
|---|---|
| J0 | Reconciliation: an independent `b3sum` listing of each source (taken in Phase 0) vs tapelib's import report — every source hash is accounted for; counts and bytes sum to 100 %. |
| J1, J2 | `ascmhl-debug verify` on every ingest and travel store; an independent `b3sum` of the card (a raw image, or the synthetic truth in simulation) equals the ingest manifest; under fault injection (`dm-flakey`, yank, kill -9, power cut) a false `SafeToFormat` never occurs (property test + simulation matrix). |
| J3 | Corrected times vs the **photographed NTP clock** per device (within the tolerance set in Phase 0); shoot grouping vs **shoots the user labelled by hand** on real past cards (precision/recall reported); Immich shows the corrected dates. |
| J4 | Dropped-frame counter during playback and scrubbing on the actual laptop. |
| J5 | Frame numbers decoded from every output frame of frame-numbered media; `ffmpeg -f framemd5` of tapelib's render vs a **reference render** of the same edit made by an independent ffmpeg script from the originals; downscaled PSNR/SSIM proxy-vs-original. |
| J6 | Restore drill: a random sample (scheduled) and a full restore (yearly, and at Gate R) from the replica, checked with `b3sum -c` against the exported hash list held outside the NAS. Catalog rebuild from the archive is byte-identical to the live catalog (after canonical dump). |
| All | Transfer report and verification UX compared against Hedge, OffShoot, Silverstack and ShotPut Pro (feature table, `docs/prior-art.md`): every item they report, tapelib reports or explicitly declines. |

---

## Infrastructure
| Node | OS / storage | Role | Failure domain |
|---|---|---|---|
| Laptop (weak) | Linux | `tapelib-agent` (home and travel mode); travel store on internal disk + encrypted portable SSD; checked-out proxies; editor (FilmCraft) | `travel` while away |
| NAS | NixOS + ZFS, datasets with mixed share methods | `tapelib-server` as a NixOS module on local ZFS (preferred); originals exported read-only (SMB for viewing, NFS for workers) | `home` |
| NAS (alternative) | any SMB server | `tapelib-server` elsewhere, writing to an SMB share with reduced, openly reported guarantees | `home` |
| GPU node | NixOS, NVIDIA | `tapelib-worker` (probe, proxies, sprites, waveforms, HLS), `tapelib-render` (renderer adapter; first FilmCraft) | — |
| Replica | NixOS + ZFS | ZFS replication target (syncoid or zrepl, pulled) + `tapelib-verifier`; counts once verified | `home` (D2) |
| Offline disk (D2) | any FS, encrypted (gocryptfs or LUKS), kept outside the house | file-copy replica, rotated; gives `Archived` | `offline` / `offsite` |
| Immich | — | Read-only external library; dates per D3 (`immich.dates`, default independent) | — |

Networking: native WireGuard only (NixOS `networking.wireguard` / systemd-networkd), mTLS on
top; tapelib is overlay-agnostic (`services.tapelib.network.overlay`); tunnel-down mid-transfer is
a simulation fault. Auth: Authelia (OIDC). Licence: deferred; private repository in the first
phase; `cargo-deny` keeps every licence option open.

---

## Architecture: modular by ports

```
     laptop                                    homelab
 ┌───────────────────────────┐          ┌───────────────────────────────────────────────────┐
 │ tapelib-agent              │ WireGuard│ tapelib-server (NAS)                               │
 │  card / folder source ────┼── mTLS ──┼─► verify, seal, journal, catalog, shoots, API     │
 │  travel store (disk+SSD), │          │        ├─► tapelib-worker (GPU): probe, proxies    │
 │   travel proxies ─ sync ──┼─────────►│        ├─► tapelib-render (GPU): renderer adapter  │
 │ checkout: proxies ◄───────┼──────────┼────────┤                                          │
 │ editor ── project ─ send ─┼─────────►│        ├─► fixity scheduler, hash-list export     │
 └───────────────────────────┘          │        └─► syncoid ─► replica + tapelib-verifier   │
                                        └───────────────────────────────────────────────────┘
 Out-of-process clients of the API (OpenAPI v1, SSE): web UI · GPUI desktop app · editor/renderer
 adapters · Immich adapter · import CLI · scripts.
```

In-process ports (traits; adapters selected by configuration / cargo features):
```
Source           UDisks2 removable volume (zbus) · folder (read-only; J0, scanner/DVR exports) · image file (tests) · [ext: gphoto2, live watched folder, network share]
Transport        HTTPS/mTLS (axum/hyper/rustls) · in-memory (tests)
ArchiveStore     local FS (ZFS-aware) · SMB share (kernel cifs) · travel store · in-memory (tests) · [ext: native SMB, S3]
Journal          append-only hash-chained JSONL in the archive · in-memory (tests)
Immutability     ZFS snapshot/hold · chattr · server-side only (SMB) · no-op (tests, flagged)
Replicator       external-ZFS (verify + count) · file copy (incl. travel → home, offline disk) · [ext: S3]
LocationVerifier local MHL/hash-list verify · remote verifier service
Catalog          SQLite (rusqlite), a projection of the journal
Organizer        shoot grouping by corrected-time gaps (+ provenance hints for imports) · [ext: GPS, smarter grouping]
MediaProbe       GStreamer · nom-exif · own parsers (BWF/iXML, MP4/QuickTime boxes, XMP) · [opt-in: exiv2 program, external]
Analyzer         out-of-process `analyze` jobs → observations · [ext: QR/audio markers, faces, speech, audio sync]
Interpreter      rules: observations → proposals (clock offset, location, project, …), versioned
DerivedEncoder   GStreamer software · GStreamer NVENC
ProjectFormat    OTIO · FCP7 XML · CMX EDL
Renderer         FilmCraft (control protocol or engine crate — ADR) · fake (tests)
GalleryExport    Immich (API and/or sidecars — decided by probe 0.8) · XMP files
Notifier         log · desktop notification · webhook
Clock            system · fake (tests)
```

### Extension model
- Ports in `tapelib-ports` (versioned traits, no adapter dependencies); each adapter its own
  crate under `adapters/`, enabled by a feature, selected by configuration.
- Every port has a conformance kit in `tapelib-testkit`, including fault injection; an adapter
  is accepted when it passes it.
- **Capabilities, not assumptions:** adapters declare atomic rename, durable fsync, hardlinks,
  block cloning, immutability, server-side hashing, offline operation; the core adapts and
  reports reduced guarantees.
- Out-of-process extensions use the API: domain events (SSE/webhooks), the pull-based job
  queue (proxy, render, later analysis), interchange formats.
- No dynamic plugin loading for now.

### The journal (Invariant 5, 8)
- Files `journal/<YYYY>/<YYYY-MM-DD>.jsonl` in their own append-only dataset; each entry has a
  schema version, monotonic sequence number, timestamp, actor, payload, and the BLAKE3 of the
  previous entry (tamper-evident chain). Fsynced before the API acknowledges.
- Event kinds: `ingest.*`, `import.*`, `seal`, `verify` (with tool and version), `replicate`,
  `location.verified`, `restore_drill`, `device.*`, `clock_period.*`, `shoot.*` (rename,
  merge, split), `descriptive.*` (tags, ratings), `annotation.*` (accepted/rejected proposals
  from content analysis), `override.format_anyway`, `delete` (tombstone).
- Replicated with the originals; included in the exported hash list.
- `tapelib rebuild-catalog` = replay journal over originals + MHL.

### What belongs together: ingests, occurrences, clips
Recycled names make "same name" meaningless across formats, and the have-list (D1) means an
ingest folder holds only the bytes that were new. So relations are stored as facts, not
inferred from folders or names:
- **Ingest** (a transfer): one read of one carrier, with a time-sortable ID, journaled.
- **Ingest manifest**: *every* file on the carrier — card path, size, mtime, content ID, and
  where its bytes are (this ingest, or the earlier ingest that already had them). Written into
  the ingest folder and sealed with it, so it is checkable without tapelib (Inv. 7).
- **Occurrence** = (ingest, card path, content ID). One asset can have many (re-ingest of an
  unformatted card, the same file on several old drives).
- **Clip** = primary file + chapters + sidecars, **grouped within one ingest manifest**. Inside
  one read of one card a path is unique, so `0001.MP4` + `0001.XML` from before a format and
  the new pair after it can never mix: they are in different ingests. A clip is identified by
  its primary file's content ID, so re-ingesting an unformatted card finds the same clip; a
  sidecar whose bytes changed since (rewritten by the device) becomes a second version on the
  same clip, both kept.
- **Across ingests** only by content and metadata, never by name: a chapter continued on the
  next card (same device, consecutive counter, end time = start time, C5).
- Grouping rules are versioned and re-run over the manifests (the facts); user corrections
  are journaled decisions. Rejected: relying on folder co-location (breaks with deduplication
  and multi-card clips), renaming files or writing IDs into them (alters originals, Inv. 1),
  carrier identity (D7).

### Time model
- `raw_time` per asset with its **source** (EXIF/QuickTime, BWF `OriginationDate/Time` +
  `TimeReference`, filename pattern, folder name, FAT mtime — local time without zone, file
  mtime) and a **confidence** (`measured`, `metadata`, `inferred`, `upper-bound`).
- Per-device `clock_periods`: offset, drift (ppm, if measured twice), IANA time zone, validity
  range, measurement source (NTP-clock photo, GPS, user entry).
- **Clock sessions**: runs of a device's clips with a continuously running clock (split where
  device time jumps back or disagrees with true elapsed-time bounds); a measured offset (QR
  marker, audio sync) applies to its session — covers clocks that are random after each
  power-on but stable while running (`docs/content-analysis.md`).
- `corrected_time` = f(raw_time, clock period); `ingest_time` (trusted server clock) is always
  stored and serves as an **upper bound** when nothing better exists.
- Measurement helper: a page on the laptop/phone shows a large NTP-synced clock + QR code;
  photographing or filming it with a device yields its offset (QR decode = no reading errors).

### Archive layout (versioned, mapped to ZFS datasets)
```
tank/tapelib/originals   # only tapelib-server writes; exported read-only (SMB, NFS)
│ ├── ingests/<YYYYMMDD-HHMMSS>_<ingest-id>/{new files in card layout, manifest.jsonl, ascmhl/, report.*, SEALED}
│ └── imports/<YYYYMMDD-HHMMSS>_<import-id>/{files/<source tree…>, manifest.jsonl, ascmhl/, report.*, SEALED}  (label in report.*, ADR 0012)
tank/tapelib/renders     # render outputs, sealed like originals
tank/tapelib/journal     # append-only journal (Invariant 5)
tank/tapelib/fixity      # later MHL generations, verification reports, exported hash lists
tank/tapelib/catalog     # SQLite + WAL (projection; snapshotted with originals)
tank/tapelib/staging     # never exported
tank/tapelib/derived     # <id-prefix>/<id>/<recipe>-v<N>/…
tank/tapelib/views       # by-shoot / by-date / by-device / by-type; Immich view if needed
```
- **The seal-time MHL generation is frozen inside the ingest.** Later verifications never write
  into `originals` (that would break Invariant 1); they write new MHL generations and reports
  to `fixity`, and an `ascmhl`-compatible full history can be assembled from both.
- **Views cannot hardlink across datasets.** Views are relative symlinks inside one SMB share
  rooted above `originals` and `views` (Samba follows in-share links) by default, or ZFS block
  clones in a separate dataset — a per-view setting (D4); the probe decides the default.
  Simulation finding (OpenZFS 2.4.4, `probe-zfs` VM test): clones across datasets work only
  through `copy_file_range`, not `FICLONE` (`cp --reflink=always` gets EXDEV); hardlinks get
  EXDEV as expected. The real pool is probed with `nix run .#probe-zfs`.
- Carriers are anonymous (D7): custody decisions are per file content; volume serial, label and
  SD CID are journaled as provenance only. Device identity comes from the files.

### Immich
Immich needs XMP sidecars **next to** the file it indexes, but originals are read-only and
immutable, so `tank/tapelib/sidecars` (old plan) would never be read. Options, decided by
probe 0.8 (D3):
1. **Setting `immich.dates`** (decided, `docs/decisions.md`): default `independent` — Immich
   indexes the read-only originals and shows its own dates, tapelib shows its own and flags
   differences (read-only API). Optional `tapelib-to-immich` pushes corrected dates through the
   API only where Immich was not edited (three-way comparison); `immich-to-tapelib` turns Immich
   edits into suggested corrections. Originals untouched in every mode.
2. **Immich view** (fallback for the push mode): an external library pointed at a generated view (block clones or links)
   with sidecars beside each entry.
XMP files are still exported to `derived` for other tools.

### The edit → render loop (J4, J5)
1. **Proxy contract (editor-neutral):** same frame rate and frame count (duration within one
   frame), same start timecode, same audio channel layout; resolution/codec per recipe; the
   **asset ID embedded** (container metadata + filename suffix). **Variable-frame-rate
   sources** (phones, some action cams, found in Phase 0) get an explicit rule: the proxy and
   the render conform to a declared constant timebase, recorded in lineage; an edit on a VFR
   source without that rule is rejected.
2. **Checkout:** shoot/selection → proxies + manifest (asset IDs, timecodes, timebase) in a
   working folder; optional starter project; offline afterwards.
3. **Edit** in any editor on the proxies.
4. **Send** OTIO (or FCP7 XML / EDL) via app, CLI or drop folder; every reference resolves to
   an asset ID (embedded ID, manifest, fingerprint); ambiguous or unresolved references are
   **rejected loudly**.
5. **Conform + render** on the GPU node from originals (read-only NFS), scratch → atomic move.
6. **Result:** a `render` asset with lineage (project hash, asset IDs, renderer + version,
   recipe, timebase rules); laptop notified.
7. **Correctness:** §Evidence of correctness, J5.

### Prior art
| Project / standard | Take | Don't take |
|---|---|---|
| ASC MHL | Generations, chain file, ignore patterns, nested histories; reference tool as external verifier | Writing generations into immutable folders |
| OAIS / PREMIS / BagIt | Ingest vs archival package thinking, per-object event history, fixity as events; BagIt as an optional export | Full OAIS bureaucracy |
| git-annex | Location tracking, `numcopies`, self-describing keys, incremental time-limited fsck, metadata views | Embedding it (Haskell, symlinks, git log scaling) |
| restic / borg | Store is truth, rebuildable index, append-only clients, random-subset checks, stale locks | Content-defined chunking |
| Hedge / OffShoot / Silverstack / ShotPut Pro / Kyno | Source re-verification, multi-destination copy, transfer reports, "safe to format" UX, review UX — **as the checklist tapelib's reports must meet** | Being a dependency (closed source) |
| Rapid Photo Downloader | Per-device handling, embedded previews, timezone lessons | Renaming originals |
| Immich / DAMs | Separate workers, per-queue concurrency, technical vs descriptive metadata | Generic configurable-everything schemas; phone as ingest device |
| Tdarr / FileFlows | Decode health checks, pull-based workers, local scratch, recipe-driven regeneration | — |
| Classic offline/online editing | Edit on proxies, conform by identity + timecode | Editor-specific proxy mechanisms in the core |
| FilmCraft | First editor/renderer adapter and test target (OTIO, `filmcraft-cli`) | Runtime dependency of the core |

---

## Repository layout (target)
Libraries in `crates/`, user-facing programs in `apps/`, port implementations in `adapters/`,
dev-only evidence tools in `tools/` (the common split for multi-binary Rust workspaces).
```
tapelib/
├── flake.nix  flake.lock  Cargo.toml  deny.toml
├── PLAN.md  README.md
├── docs/
│   ├── evidence-report.md  fmea.md  prior-art.md  spec.md  simulation.md  runbooks/
│   └── adr/
├── evidence/                     # Phase 0 outputs: inventories, oracle dumps (no media)
├── apps/                         # what users and operators run
│   ├── tapelib-agent/             # laptop client: cards and folders in, travel store, sync home, checkout
│   ├── tapelib-server/            # NAS: API, verify, seal, journal, catalog, fixity scheduler
│   ├── tapelib-worker/            # GPU node: probe, health check, proxies
│   ├── tapelib-render/            # GPU node: render jobs through a Renderer adapter
│   ├── tapelib-verifier/          # every other location (replica, offline disk): verify and report
│   └── tapelib/                   # CLI: import, verify, whereis, restore-drill, rebuild-*, checkout, send
├── crates/                       # libraries
│   ├── tapelib-ports/  tapelib-core/  tapelib-journal/  tapelib-catalog/  tapelib-io/  tapelib-mhl/
│   ├── tapelib-store/  tapelib-api/  tapelib-import/  tapelib-organizer/
│   └── tapelib-testkit/           # conformance suites, fault injection, fakes, synthetic media
├── adapters/                     # source-udisks, source-folder, immutability-zfs, mediaprobe-*,
│                                 # encoder-gstreamer, projectformat-*, renderer-*, gallery-immich
├── tools/                        # Phase 0: tapelib-fixtures, -matrix, -proxybench, -roundtrip
├── nix/{modules,sim,pkgs,tests,scripts}/
└── ui/                           # Phase 5
```

---

## Phase 0 — Evidence and failure analysis (read-only, small tools only)

**Goal:** design from raw material, not from assumptions. Nothing here writes to the NAS
except into a scratch dataset; nothing touches a card except read-only imaging.

### 0A. Minimal dev environment
- [x] `flake.nix` dev shell: pinned Rust, `cargo-deny`, `cargo-nextest`, oracles (`exiftool`,
      `ffmpeg`/`ffprobe`, MediaInfo, `b3sum`, `xxhash`, `ascmhl`, `ddrescue`), `deny.toml`.
- [x] CI on GitHub Actions: fmt, clippy, tests, `cargo deny check`.

### 0B. Raw evidence (collected by the user with scripts/tools from this phase)
- [x] **0.1 Card corpus:** synthetic and device-agnostic — `tapelib-testkit` generates card
      trees with ground truth from generic trait specs (`docs/synthetic-cards.md`), including
      before/after-format states. *Changed 2026-12-05 (user):* real card images are no longer
      required; optionally, a read-only *listing* of a real card checks that real devices are
      combinations of the modelled traits. Full images (`image-card`) only for failing cards.
- [ ] **0.2 Clock evidence:** each device films/photographs the QR NTP clock (start and end of a
      few days, to estimate drift); note the device's time-zone and DST settings.
- [ ] **0.3 Existing archive inventory:** read-only `b3sum` + size + mtime + path listing of
      every NAS dataset and old drive that holds footage (`tapelib-fixtures inventory`, resumable,
      low priority, ZFS snapshot as the source so the listing is consistent). Stored in
      `evidence/` and **kept outside tapelib as the reference for J0 reconciliation**. Design
      and rationale: `docs/inventory.md` (walk accounting, sealed output, single-copy and
      diverging-copy reports across sources).
- [ ] **0.4 Incident history:** the user's past losses, near-misses, misdated or duplicated
      footage, wrongly formatted cards — each becomes an FMEA row.
- [ ] **0.5 Device facts:** per device the user owns, a trait spec in
      `crates/tapelib-testkit/cards/` (from the manual or a card listing): naming, wraparound,
      chapters, sidecars, camera checksums, timecode, VFR, what reformat does. Optional; tapelib
      itself stays device-agnostic.
- [ ] **0.6 Shoot labels and log:** the user labels the shoots on 3–5 real past cards (ground
      truth for grouping) and keeps a log for the next 2–3 shoots (what they did, searched for,
      how shoots should be named).

### 0C. Measurements
- [ ] **0.7 Throughput baseline:** card reader raw read speed per card, laptop→NAS over LAN and
      over WireGuard, laptop disk and SSD write speed → sets the J1/J2 time budgets.
- [ ] **0.8 Infra probes** (in a scratch dataset / throwaway VM first): card re-read
      consistency; ZFS immutability options
      (`readonly`, snapshot + hold, `chattr +i`); **block cloning across datasets** on this pool;
      Samba in-share symlink behaviour from the user's clients; *Simulated 2026-12-05:* `probe-zfs-vm`
      (clone in, seal check: `atime=off` needed for `written@`) and `probe-samba-vm` (links
      resolved server-side, escapes refused); the real pool and client apps remain; **Immich**: external library +
      sidecar placement and the API for setting dates; WireGuard throughput on a hotspot.
- [ ] **0.9 Native-vs-oracle matrix:** GStreamer, `nom-exif` and own parsers (BWF/iXML,
      MP4/QuickTime, XMP) vs exiftool/ffprobe/MediaInfo on real files per device (a read-only card or an
      archive sample) and the synthetic corpus → ✅/⚠/❌ per device and field. Tool: `tapelib-matrix`. *Decided:* stay
      permissive — no `rexiv2`/gexiv2/Exiv2 (GPL) linking. The gaps they would have filled
      are small dependency-free parsers instead: MP4 start timecode (`tmcd`), location
      (`©xyz`, 3GPP `loci`, Apple `mdta` keys), make/model, the `mvhd` date (zero = absent,
      not 1904) and XMP (JPEG `APP1`, `.xmp` sidecars, MP4 `XMP_`/`uuid`). `--exiv2` runs the
      `exiv2` program as an opt-in external fallback (Invariant 14 exception). Fixture
      findings: GStreamer reports the nominal frame rate on VFR files (frame rate must come
      from a timestamp scan) and no MP4 location; nom-exif reports a zero `QuickTime` date as
      1904-01-01; ffmpeg writes MP4 location as `loci`, not `©xyz`. The XMP reader matches
      properties by their customary prefixes, not by namespace URI.
- [ ] **0.10 Laptop proxy benchmark:** real-time playback and scrubbing of candidate recipes
      (ProRes Proxy, DNxHR LB, H.264 all-intra/short-GOP at ¼ and ½ res) in FilmCraft, with
      dropped-frame counts → default proxy recipe; software travel-proxy speed. Tool:
      `tapelib-proxybench` (editor-neutral measurements; the in-editor check stays manual).
      Findings: H.264 must use openh264 (BSD) — x264 is GPL; GStreamer's DNxHR encoder takes
      only 1920×1080/1280×720 and `qtmux` cannot carry DNxHD, so DNxHR proxies are MXF and
      size-limited.
- [x] **0.11 FilmCraft round-trip probe:** edit on proxies, export OTIO, conform, render with
      `filmcraft-cli` headless; what survives (cuts, speed, effects, grades, scaling, timecode,
      VFR). Tool: `nix run .#filmcraft-roundtrip` (FilmCraft 0.21, synthetic frame-numbered
      fixtures). Findings: cuts, gaps, timecode-based source starts (`available_range` carries
      the start timecode) and speed (`LinearTimeWarp`) survive in plain OTIO and render
      frame-exact (proxy edit, conformed originals, ffmpeg reference: 70/70 frames). VFR
      sources are cut by time, not frame index — `expected` and the reference renderer sample
      real timestamps. Motion and grade live only in FilmCraft's private `metadata.filmcraft`;
      the Motion **anchor is in source pixels**, so a plain conform to larger originals shifts
      the picture (15/70: only the gaps match) — the FilmCraft adapter must rescale the anchor
      by original ÷ proxy size (then 70/70). FCP7 XML drops Lumetri curves and uses absolute
      `pathurl`s; EDL drops the grade and truncates reel names to 8 characters (`A001__VL`),
      so reel names are never an identity.

### 0D. Analysis
- [ ] **`docs/evidence-report.md`**: devices, layouts, collisions, clock offsets and drift,
      metadata coverage, archive inventory statistics (size, duplicates, file types, time
      sources available), throughput budgets, proxy recipe, FilmCraft findings, probe results.
- [~] **`docs/fmea.md`**: every way footage can be lost, corrupted, misdated, duplicated or
      made unfindable — from capture to year 10. Columns: stage, failure, cause, effect,
      severity, likelihood, detection, mitigation, test. Derived from first principles
      (property × stage × cause, coverage matrix), 84 rows scored and decided, with a decision
      log; still to add: every incident from 0.4, and likelihoods from the evidence.
- [x] **`docs/prior-art.md`**: Hedge / OffShoot / Silverstack / ShotPut Pro feature and report
      table → tapelib report requirements, from vendor docs, manuals and blog posts (no trial
      versions, by decision); plus photo ingest tools and preservation practice (NDSA,
      git-annex, hashdeep). Key finding: duplicate detection in these tools is metadata-based
      (name + size + date), never content-based.
- [ ] Decisions D1–D7 (§Decisions) re-checked against the evidence; revised where it disagrees.

**FMEA seed:** card read returns wrong bytes once · reader drops off mid-copy · card yanked ·
reformatted card with recycled names · camera chaptering split across cards · two devices with
identical filenames · camera clock wrong / wrong zone / DST jump / battery reset · FAT mtime
without zone · destination silent corruption · ENOSPC · power loss mid-seal · SMB write
reported but not durable · laptop + SSD lost together · ransomware via client credentials ·
admin mistake deletes · ZFS pool loss · replica silently stale · Immich rewrites or moves
files · catalog lost or corrupt · user decisions lost with the catalog · parser crash on
corrupt media · VFR source conformed wrong · proxy mapped to wrong original · legacy file
duplicated under a new name · legacy timestamps rewritten by old copies · hash list itself
corrupt · bit rot in a rarely read file · software bug marks unverified copy as verified.

### Gate 0
*2026-12-06: the user started Phase 1 before Gate 0 passed. Evidence-dependent values in the
spec (time budgets, throughput, tolerances, real-pool and Immich probes) are marked
**provisional** there and re-checked when the evidence arrives; the gate items stay open.*
- [ ] Evidence report, FMEA, prior-art table exist and the user has reviewed them.
- [ ] Every ❌ in the oracle matrix and every FMEA row has a decision (mitigate / accept /
      escalate) and, if mitigated, a named test.
- [ ] Every probe in 0.8 has a result that settles its design question.
- [x] Decisions D1–D7 confirmed or revised (with the user, 2026-12-05; `docs/decisions.md`).

---

## Phase 1 — Safety core: spec and walking skeleton (minimal simulation)

**Goal:** the custody core specified and running end to end, early, in a small simulation.

### 1A. Spec (`docs/spec.md`), short and testable; every statement maps to an FMEA row and a test
*2026-12-06: first version of every item written (`docs/spec.md`, `docs/adr/`); [~] until the user
has reviewed it (Gate 1).*
- [~] **1.1 Invariants** refined with Phase 0.
- [~] **1.2 Ingest/import state machine** (card, folder and travel share one machine with
      different sources and stores):
  ```
  Detected ─► Staging ─► Transferred ─► Verified ─► Sealed ─► (Replicated ─► Verified@loc)* 
      └──────────┴────────────┴─────────────┴──────────┴──► Failed{reason, resumable}
  Protection level = f(verified locations, devices, failure domains)  — computed, never stored as truth
  ```
  One SQLite transaction + journal entry + required fsyncs per transition; Rust typestate;
  resume rules.
- [~] **1.3 Journal format**, chain, fsync rules, replay semantics, schema evolution.
- [~] **1.4 Durability protocol** per backend (write/fsync/rename/dir-fsync, capability probe).
- [~] **1.5 Asset model:** `Asset`, `Location` (device, failure domain), `AssetLocation`
      (verified when, by what), `Clip` (chapters + sidecars, grouped per ingest manifest), `Occurrence`, `Device`, `Ingest`,
      `Import` (provenance), `Shoot`, time model, technical vs descriptive metadata, `Render`.
      Plus the content-analysis seams: field candidates (source, confidence, precedence),
      `ClockSession`, `Observation`, `Proposal`, the `analyze` job contract
      (`docs/content-analysis.md`).
- [~] **1.6 Archive layout** (§Archive layout, with probe results).
- [~] **1.7 Transfer report** content (from `prior-art.md`), human-readable + JSON.
- [~] **1.8 Ports** and conformance contracts for Source, ArchiveStore, Journal, Catalog,
      Transport.
- [~] **1.9 ADRs:** Rust; transport; hashes; own store vs git-annex; journal + projection
      catalog; ports and capabilities; archive backends; ZFS immutability; protection levels and
      failure domains; views and Immich integration; simulation-first.

### 1B. Minimal simulation (`nix/sim/`, NixOS VM tests)
- [x] VMs: `laptop` (UDisks2, QEMU `usb-storage` hot-plug) and `nas` (ZFS, `tapelib-server`),
      WireGuard between them. Card images built in the VM from `tapelib-testkit` snapshots (FAT/exFAT
      written from the generated trees) and, opt-in, real card images (outside the repo).
- [~] Fault knobs needed by the skeleton: yank card, kill -9, cut link.

### 1C. Walking skeleton
Card hot-plugged into `laptop` → streamed with hash → verified + source re-read → sealed with
MHL + journal → hash list exported → `ascmhl-debug verify` and `b3sum -c` pass → one proxy (software)
→ a shoot → checkout of that proxy → an OTIO edit → sent → rendered by a fake renderer →
`render` asset with lineage. Plus: a folder source imports a small synthetic tree with
reconciliation. Every later phase deepens one part of this.

### Gate 1
- [ ] Spec reviewed by the user; every invariant and FMEA row names a test.
- [ ] Skeleton green in CI; its outputs pass `ascmhl-debug verify`, `b3sum -c`, and reconciliation.
- [ ] `rebuild-catalog` from the archive is identical to the live catalog.

---

## Phase 2 — Ingest, custody and library (full simulation)

### 2A. Full simulation
- [~] Add VMs: `gpunode` (worker, software encoder; FilmCraft headless), `replica` (ZFS, zrepl,
      `tapelib-verifier`), `offline` (USB disk target), `smbnas` (Samba), `immich`.
      *Simulated 2026-12-07:* `gpunode-vm` (worker module), `replica-vm` (syncoid per D2),
      `targets-vm` (smbnas + offline USB disk), `travel-vm`, `immich-vm` (real Immich; found the
      D3 update). Open: FilmCraft headless on the gpunode.
- [x] Fault knobs: power cut (QEMU `system_reset` without sync), `dm-flakey`/`dm-error` under
      card, staging and archive, ENOSPC, clock skew, unplug the SSD, degrade/cut WireGuard,
      Samba restart, single-bit corruption in an archived file (bit-rot simulation).
      *Simulated 2026-12-07:* `faults-link-vm`, `faults-nas-vm`, `dmfaults-vm`, `targets-vm`,
      `travel-vm` (power cut = `crash()`, an immediate VM kill).
- [ ] Synthetic media with frame-number + timecode encoding; multi-day trip images; reformat
      scenario; a synthetic **legacy tree** shaped like the 0.3 inventory (duplicates, renamed
      copies, missing metadata, rewritten mtimes).
- [ ] Fast loop without VMs: `nix run .#dev` with fake adapters. Optional persistent lab with
      microvm.nix.

### 2B. Core, server, agent
- [x] `tapelib-core`, `-journal`, `-catalog`, `-ports`: streaming multi-hasher (BLAKE3 +
      XXH64/XXH3), MHL reader/writer, journal, catalog projection + migrations, durable-write
      helpers with failpoints, protection-level computation.
- [~] `tapelib-server`: mTLS API; manifest → missing IDs → resumable upload; independent
      re-hash; seal (MHL, fsync, `SEALED`, journal, ZFS snapshot + hold); append-only
      credentials; single-writer lock; transfer reports; OpenAPI (utoipa), SSE, job API;
      ArchiveStore local FS and SMB with capability probe.
- [~] `tapelib-agent`: UDisks2 source, read-only mount, zero-prompt known devices; home mode with
      source re-verification and camera checksums; **travel mode** (automatic when home is
      unreachable): laptop disk + **encrypted** SSD (gocryptfs vault by default, D6), each verified, local MHL + journal;
      **sync home**: manifests and journal first, then originals oldest-first, resumable at byte
      offsets, bandwidth-limited, survives sleep and tunnel drops; travel store reclaimable only
      after `SafeToFormat` at home; desktop notifications with protection levels.

### 2C. Fixity and replication (J6)
- [x] Fixity scheduler: incremental, time-limited, every original re-hashed within a
      configured period (default 90 days) plus a random sample daily; results as journal events
      and new MHL generations in `fixity`; complements `zpool scrub`.
- [x] Hash-list export (`b3sum` format, signed with a server key) after every seal and fixity
      pass, replicated to every location.
- [x] Replication: syncoid/zrepl config (pull from the replica) in the modules + `tapelib-verifier` (counts only after verify);
      file-copy replicator for USB/offline/SMB targets with rotation tracking ("offline disk
      last verified N days ago").
- [x] Restore drill command: restore a sample or everything from a location to scratch, verify
      against the hash list, journal the result.
- [x] Repair: a bad copy found by fixity is restored from a good location, verified, journaled.

### 2D. Library
- [~] `tapelib-worker`: MediaProbe adapters, decode health check, proxy contract (incl. VFR
      rule), default and travel recipes, sprites, waveforms, HLS, photo thumbnails; versioned
      recipes; pull-based queue; per-queue concurrency; quarantine; scratch → atomic move.
- [x] Organizer: shoot grouping on every seal/import; regroup on clock-period change;
      provenance hints (legacy folder names) as suggested shoot names.
- [x] Clock periods + measurement helper (QR NTP clock).
- [x] Views (symlinks or block clones per probe); Immich date comparison + optional push (D3); XMP export.
- [~] Operations: NixOS modules with systemd hardening and watchdog; `tracing`; Prometheus
      metrics (sync backlog, fixity coverage and age, copies per level, pool fill with alert
      at 80 %, travel store usage); `tapelib verify | whereis | rebuild-derived |
      rebuild-catalog | restore-drill`.
- [x] `docs/runbooks/`: NAS lost, replica lost, catalog corrupt, laptop stolen while
      travelling, card reported bad, fixity failure.

### Simulation test suite (all in `nix flake check`; soak nightly)
| Scenario | Proves |
|---|---|
| Known card, no interaction → sealed, shoot, proxies; `SafeToFormat` only after replica verifies | J1, J3, Inv. 9 |
| Travel: tunnel down → laptop + SSD → `TravelSafe`; tunnel back (lossy, throttled) → home-verified → `SafeToFormat`; travel store reclaimable | J2 |
| Laptop sleeps / tunnel drops mid-sync repeatedly | Resumes, no duplicates, no loss |
| SSD unplugged during travel ingest | Not travel-safe; clear error; resumes |
| Failpoint matrix + power cut at every failpoint | Inv. 3 |
| Card yanked mid-copy; `dm-flakey`/`dm-error` under card, staging, archive | Resume; EIO surfaced; nothing marked complete |
| Bad read injected on the source | Source re-verification catches it |
| ENOSPC on server and travel store | Clean `Failed{resumable}` |
| Reformatted card with recycled names; two devices with identical names | No overwrite, no loss |
| Re-ingest same card (home; after travel) | Zero new assets |
| Multi-day trip, two devices | Shoots grouped across cards and devices |
| Clock period change (zone + DST) | Corrected times and shoots update; journaled |
| Bit flip in an archived original | Fixity detects; repair from replica; journaled |
| Replica stale (replication stopped) | Protection levels drop; alert |
| Delete catalog → `rebuild-catalog` | Identical, including shoot renames and clock periods (Inv. 5) |
| Truncate journal tail / break a chain link | Detected, reported, no silent replay |
| `rebuild-derived` | Inv. 6 |
| `ascmhl-debug verify`, `b3sum -c`, `xxhsum` on archive, travel store, replica | Inv. 7 |
| Restore drill from replica and offline disk | J6 |
| Agent credentials try delete/overwrite | Rejected (Inv. 10) |
| Admin delete below `numcopies` | Refused; above: tombstone, reversible |
| SMB backend runs the ingest suite incl. Samba restart mid-write | SMB path as safe as declared |
| Symlink/writable-original scan of `originals` | Inv. 1, 11 |
| Native metadata vs oracles on fixtures | Coverage as reported |
| Corrected times vs synthetic NTP-clock frames | Time model |
| Immich shows corrected dates | Immich integration |
| Truncated/corrupt media; recipe bump | Health check flags; only affected outputs regenerate |
| Proxy contract on frame-numbered media (software, travel recipe, VFR source) | Proxies conform |
| Every adapter passes its conformance suite | Modularity |
| `proptest` sequences: ingest/crash/resume/sync/fixity/delete | No false protection level, ever |
| `cargo-fuzz`: MHL, journal, metadata parsers | No panics |
| Soak 72 h: ingests, syncs, fixity, drills | Flat RSS and fd count |
| `cargo deny check` | Inv. 16 |

### Gate 2
- [ ] Every row green; soak graphs and an external-check log (`ascmhl`, `b3sum`, restore
      drill) in `docs/gate2-report.md`.
- [ ] Transfer report meets the `prior-art.md` checklist.

---

## Phase 3 — Existing archive import (J0, in the simulation, then read-only on real data)

- [x] **3.1 Inventory** (`tapelib import inventory <source>`): reads from a ZFS snapshot of the
      source (or a read-only mount for drives); hashes; classifies each file: new · exact
      duplicate (within source or of an existing asset) · probable derivative (same name/
      duration, different hash — reported, not merged) · unreadable · excluded by rule (system
      files, caches, sidecars handled with their parent). Writes nothing to the archive.
- [x] **3.2 Time sources** per file with confidence (metadata > filename pattern > folder date
      > mtime, flagged when mtime looks rewritten, e.g. many files with one copy time).
- [x] **3.3 Import:** copy-in into `originals/imports/…` with the same verify/seal/journal as a
      card; provenance (source label, original path, folder names) recorded; duplicates become
      additional provenance of the existing asset, not new assets.
- [x] **3.4 Reconciliation report:** per source, counts and bytes per class sum to 100 %;
      checked against the Phase 0 `b3sum` inventory (external). "Source may be deleted" is
      offered only at `SafeToFormat` level and only by an admin.
- [x] **3.5 Organizer on imports:** shoots from corrected times, with legacy folder names as
      suggested names; grouping accuracy against the user's labels (0.6).
- [~] Simulation tests on the synthetic legacy tree: interrupted inventory and import resume;
      reconciliation exact; re-import is a no-op; derivatives reported not merged.

### Gate 3
- [ ] Simulation green; real **inventory** (read-only) of one real source matches the
      Phase 0 listing exactly. The real import itself runs in Phase R.

---

## Phase 4 — Edit and render loop (in the simulation)

- [x] **4.1 Checkout:** shoot/selection → proxies + manifest; offline afterwards; switches from
      travel to standard proxies transparently.
- [x] **4.2 ProjectFormat:** OTIO first, then FCP7 XML and CMX EDL; resolution to asset IDs;
      loud rejection of unresolved, ambiguous, or VFR-without-rule references.
- [~] **4.3 Send:** app/CLI/drop folder; project stored with its hash and journaled.
- [~] **4.4 `tapelib-render` + `renderer-filmcraft`:** render jobs on the GPU node from
      originals; NVENC where supported; scratch → atomic move; `render` asset with lineage;
      notification.
- [x] **4.5 Reference renderer** (test-only ffmpeg script from the same edit) and fake
      renderer; conformance suite for future renderers.

| Scenario | Proves |
|---|---|
| Frame-numbered shoot → checkout → OTIO with cuts and trims → send → render; decode every output frame number | Frame-accurate conform |
| `framemd5` tapelib render vs reference render | Independent conform check |
| Proxy-render vs original-render, downscaled PSNR/SSIM | Framing and scale |
| VFR source with and without timebase rule | Conformed correctly / rejected |
| Non-tapelib or ambiguous reference | Rejected with a clear message |
| Render worker killed; GPU node rebooted | Retried; no partial render in the library |
| Offline checkout after travel ingest | J4 on the go |

### Gate 4
- [ ] All rows green.

---

## Phase R — Real infrastructure (after Gate 2; extended after Gates 3 and 4)

- [ ] Deploy the same NixOS modules to `tank/tapelib-staging` (production datasets untouched).
- [ ] Laptop with real cards at home and on a simulated trip (phone hotspot); time budgets from
      0.7 met.
- [ ] Non-destructive faults on real hardware: yank, tunnel cut, kill -9, re-ingest, reformat
      card (after `SafeToFormat`), bad-reader check.
- [ ] Corrected times vs the real NTP-clock evidence; shoot grouping vs the user's labels.
- [ ] GPU node: NVENC proxy recipe conformance; FilmCraft render on real originals with the
      J5 external checks (after Gate 4).
- [ ] **Real J0 import** of one source into staging, reconciled against the Phase 0 listing;
      then the rest, source by source, with the user deciding each.
- [ ] **Full restore drill** from the replica to scratch, `b3sum -c` against the exported list.
- [ ] Divergence between simulation and reality → fix the simulation first, then the code.

### Gate R
- [ ] J0–J6 each performed for real once, with their external checks recorded in
      `docs/gateR-report.md`.
- [ ] User sign-off to move from `tapelib-staging` to production.

---

## Phase 5 — Library interface and apps

Built from the shoot log (0.6). Thin client of the v1 API.

- [x] **5.1** SvelteKit + TypeScript, generated API client, SSE; UI licence check in CI.
- [~] **5.2 Views** (order from the shoot log):
  - **Shoots** (home screen): automatic shoots, rename/merge/split, review.
  - **Protection** (always visible): per card/shoot/asset level (`Ingested` → `Archived`),
    what is missing, sync backlog, last restore drill, fixity coverage and age, offline disk
    last seen.
  - Ingest & import: progress, transfer and reconciliation reports.
  - Review: hover-scrub, waveforms, proxy/HLS playback, JKL, markers, subclips, ratings.
  - Edit: checkout, send project, render jobs and results.
  - Devices: clock periods with the QR measurement helper; time confidence per asset.
  - Deep links into Immich.
- [~] **5.3** Auth via Authelia (OIDC) over WireGuard.
- [~] **5.4** Native GPUI desktop workbench (ADR 0013; was: Tauri 2). The web UI stays the reference
  client; mobile review through the responsive web UI, no native mobile app.
- [~] **5.5** Playwright e2e against the simulation, then real infrastructure.

### Gate 5
- [ ] Playwright green; J0–J6 performed through the web UI, and through the desktop app where it
  offers the journey (ADR 0013).

---

## Ongoing operations (from Gate R on)
- Fixity: full pass every 90 days (configurable), daily random sample; alert on any mismatch.
- Restore drill: sample monthly, full yearly; journaled and shown in the UI.
- Offline/offsite disk rotation reminders; `Archived` coverage report.
- Capacity forecast from ingest history; alert at 80 % pool fill.
- Dependency and codec watch: yearly check that every stored format still decodes with the
  current stack (health-check sample) — the preservation risk of formats like AVCHD.

---

## Decisions D1–D7 (taken 2026-12-05, revised with the user the same day; re-checked against the evidence at Gate 0)
Options, trade-offs, proposed refinements and open questions for each: `docs/decisions.md`.

| # | Decision | Taken |
|---|---|---|
| D1 | J0 import mode | **Clone in** (ZFS block clone into `originals/imports`) for sources on the same pool; **copy in** otherwise; adopt in place only if neither fits. All transfers use the **have-list exchange**: only contents the server holds unverified or not at all travel. |
| D2 | Copy locations | **Locations are options** (ZFS replica, offline disk, later S3), each with a failure domain and a verifier. Replication by standard tools (syncoid/zrepl, pull from the replica); tapelib verifies and counts. Format level a setting (default `SafeToFormat`). |
| D3 | Immich dates | Setting `immich.dates`: **`independent`** (default: each shows its own date, tapelib shows where they differ), `tapelib-to-immich`, `immich-to-tapelib`; three-way comparison, never overwrites an edit made on the other side. |
| D4 | Views | Per-view setting: **relative symlinks** in one SMB share (default; Samba resolves them server-side) or ZFS block clones in a separate dataset. |
| D5 | Fixity and drills | Tiered, all intervals settings: daily ZFS seal check (held snapshot, empty `zfs diff`, clean scrub) + daily 0.1 % sample; full re-hash yearly on ZFS, 90 days elsewhere and at each offline-disk rotation; drills monthly sample, yearly full with standard tools only. |
| D6 | Travel store encryption | Setting: **gocryptfs vault folder** (default; Plasma-Vault compatible), `luks` or `none`; password in the laptop keyring, recovery in a password manager. Laptop disk encryption not required. |
| D7 | Carrier identity | **None needed.** Carriers are anonymous; "safe to format" is per file content; device identity from the files; host-OS files copied and protected, only hidden from the library. |
| — | Licence | Deferred (private repo); `cargo-deny` keeps options open. |

**Boundary** (`docs/decisions.md` §The boundary): tapelib moves bytes only where no standard
tool gives custody's guarantees (card, travel store, legacy import). Replication, snapshots and
scrubs are left to standard tools (syncoid/zrepl, rclone, ZFS); tapelib verifies and counts.

**Settings** (user's principle: behaviour that is a preference is a setting with a safe
default, never hard-coded; custody guarantees themselves are not settings):

| Setting | Default | From |
|---|---|---|
| `numcopies` | 2 on independent devices, one at home | Inv. 9 |
| Level required before "safe to format" | `SafeToFormat` (alternative: `Archived`) | D2 |
| Copy locations (ZFS replica, offline disk, later S3) | none until configured | D2 |
| Offline disk rotation reminder | 30 days | D2 |
| `immich.dates` | `independent` (also `tapelib-to-immich`, `immich-to-tapelib`) | D3 |
| `views.<name>.materialize` | `symlink` (or `clone`) | D4 |
| Seal check / sample re-hash | daily / daily, 0.1 % of files | D5 |
| Full re-hash | 365 days on ZFS, 90 days elsewhere and at each rotation | D5 |
| Restore drills | sample monthly, full yearly (standard tools only) | D5 |
| `travel.encryption` | `gocryptfs` (or `luks`, `none`) | D6 |
| Host-OS file list (hidden from the library, still copied and protected) | `.DS_Store`, `._*`, `.Trashes`, `.Spotlight-V100`, `.fseventsd`, `System Volume Information`, `$RECYCLE.BIN` | D7 |
| Legacy source grace period before deletion is offered | 90 days | D1 |
| `analysis.<kind>.apply` | `suggest` (`clock-offset` from tapelib markers: `auto`, it adds a measurement and never replaces a raw time) | content analysis |

Already decided (carried over): Rust; own store on git-annex's model; BLAKE3 IDs + xxHash for
MHL; `numcopies` = 2 on independent devices with a recorded override; ZFS replication by standard tools
(syncoid or zrepl) to a NixOS + ZFS replica, counted via `tapelib-verifier` + native file replication for non-ZFS targets; ZFS
snapshot + hold after each seal; Authelia; native WireGuard; GStreamer + nom-exif + own
parsers behind ports (no GPL linking; exiv2 only as an opt-in external program); FilmCraft
only as first adapter and test target; SvelteKit + a native GPUI desktop app (ADR 0013; was Tauri 2); NixOS VM tests + optional
microvm.nix; CI on GitHub (VM tests with KVM or a self-hosted NixOS runner).

---

## Risks
| Risk | Mitigation |
|---|---|
| A bug marks an unverified copy as verified | Protection levels computed from events; `proptest`; external `ascmhl`/`b3sum` checks at every gate |
| Catalog lost with user decisions | Journal in the archive is the truth; rebuild tested in CI |
| Whole home lost (fire, theft) | Failure domains; `Archived` level and offline/offsite disk; shown as missing until present |
| Silent corruption in rarely read files | Scheduled fixity + repair from another copy; `zpool scrub` |
| Legacy import duplicates or misdates footage | Inventory first, exact reconciliation, derivatives reported not merged, time confidence |
| Legacy archive too large to copy | D1 clone-in on the same pool; adopt in place as last resort; source-by-source import |
| Phase 0 evidence takes the user too long | Tools make each step one command; minimum set: 0.2, 0.3 for one source (0.1 is synthetic) |
| Immich and tapelib show different dates | D3: `immich.dates` setting, default independent with differences shown; push mode only after probe 0.8 |
| Laptop too weak for proxies | 0.10 benchmark; travel proxies optional |
| Conform not frame-accurate; VFR | Proxy contract with timebase rule, reference renderer, frame-numbered tests |
| FilmCraft alpha; OTIO losses | 0.11 probe; adapters; fake and reference renderers |
| Travel sync never finishes | Prioritized, resumable; travel copies keep data safe; backlog shown |
| Laptop and SSD lost together | `TravelSafe` ≠ `SafeToFormat`; encrypted SSD; optional third travel copy |
| Shoot grouping wrong | Measured against user labels; tunable; merge/split; descriptive only |
| Native metadata libs miss fields | 0.9 matrix; targeted parsers; documented gaps |
| GStreamer crash on corrupt files | Worker isolation, quarantine, fuzzing |
| Simulation diverges from hardware | Generic synthetic corpus checked by oracles; optional real card listings and images; Phase R comparison |
| No GPU in the simulation | Encoder-neutral recipes; NVENC in Phase R |
| SMB backend weaker | Capability probe, read-back verify, shown openly |
| Client compromise (ransomware) | Append-only credentials; snapshots + holds; replica; offline disk |
| Scope creep | Future-work list; Immich and editors stay external |
| Licence constrained by dependencies | `cargo-deny` from day one |

---

## Changes from the previous plan

**Kept:** product vision and J1–J5; invariants on immutability, verification, crash safety,
content identity, native runtime, ports, plain files, open source, simulation first; travel
mode; protection by `numcopies`; replication design; ports/adapter/capability model;
edit→render loop and proxy contract; prior-art lessons; the simulation and its fault matrix;
the UI plan; all prior decisions.

**Replaced (was wrong or would not have worked):**
- **Catalog was not really rebuildable**: user decisions (shoot renames, clock periods, device
  names) lived only in SQLite. → Append-only journal in the archive; catalog is a projection.
- **MHL history would have written into immutable originals** (later `ascmhl` generations). →
  Seal generation frozen; later generations in `fixity`.
- **XMP sidecars in a separate dataset are never read by Immich**, and **hardlinked views
  cannot cross ZFS datasets.** → Probed in Phase 0; Immich dates per D3 (independent by default); views
  as in-share links or block clones (D4).
- **"Independent devices" treated NAS + replica in the same house as fully safe.** → Failure
  domains and an explicit `Archived` level.
- **Phase order**: six VMs, card builder and a full spec before any real evidence or running
  code. → Evidence + FMEA first, minimal simulation + walking skeleton in Phase 1, full
  simulation in Phase 2.
- **Gates judged by our own tests and user review.** → External checks per journey
  (`ascmhl`, independent `b3sum` of cards, NTP-clock evidence, user-labelled shoots,
  `framemd5` against a reference render, restore drills).
- **Failure catalogue derived from the spec (Phase 1.11).** → FMEA in Phase 0 drives the spec.
- **Proxy contract assumed constant frame rate.** → Explicit VFR rule.

**Added:**
- **J0 existing archive import** (inventory, classification, provenance, exact reconciliation)
  and folder sources as core.
- **J6 years later:** scheduled fixity with events, hash-list export, repair, restore drills,
  runbooks, ongoing operations.
- Protection levels (`Ingested`, `TravelSafe`, `SafeToFormat`, `Archived`).
- Time sources with confidence, drift, and a QR NTP-clock measurement helper.
- Throughput budgets from a measured baseline.
- Prior-art report checklist (Hedge, OffShoot, Silverstack, ShotPut Pro); OAIS/PREMIS/BagIt.
- Encrypted travel SSD; tombstoned, reversible admin deletes; capacity and codec-decay watch.
- Decisions D1–D7 (§Decisions).
