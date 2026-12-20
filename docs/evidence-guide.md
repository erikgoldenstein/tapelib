# Phase 0 evidence — how to collect it

Phase 0 designs tapelib from real material (PLAN.md §Phase 0). This guide is the checklist for
the parts only you can do, with the exact commands. Every tool is **read-only on sources**:
cards are imaged, never mounted read-write; datasets are listed from snapshots; probes work in
a scratch dataset they create and destroy themselves.

**Minimum set** if time is short (PLAN.md §Risks): 0.1 for two devices, 0.2, and 0.3 for one
source.

Where things go:
- **Media** (card images, clock photos/videos) stays on the NAS, e.g. in a scratch dataset
  `tank/tapelib-evidence`. It never enters the repository (`.gitignore` blocks media types).
- **Listings and results** (JSON, `.b3sum`, notes) go into `evidence/` in this repository, one
  folder per step, e.g. `evidence/0.1-cards/a7iv/`.

All commands run from the repository root. `nix run .#<tool> -- …` works anywhere; inside
`nix develop` the oracle tools (exiftool, ffprobe, b3sum, ascmhl, …) are on `PATH`.

---

## 0.1 Card corpus (synthetic first; real cards optional)

tapelib must work with any recorder — cameras, audio recorders, goggles, phones, data loggers —
so its test corpus is **synthetic and generic**: `tapelib-testkit` generates card trees from
device specs made only of generic traits (naming, takes, clock, format behaviour, faults), with
a ground truth for every file. See `docs/synthetic-cards.md`.

```sh
nix run .#tapelib-testkit -- card --out /tmp/cards crates/tapelib-testkit/cards/*.toml
```

**What you can add (optional, small, no footage):** a *listing* of a real card, to check that
your devices are combinations of the traits the specs already cover. Mount the card read-only
and inventory it — names, sizes, times and hashes only, no media:

```sh
lsblk -o NAME,SIZE,FSTYPE,LABEL,UUID,MODEL     # e.g. /dev/sdb1; note FSTYPE, LABEL, UUID
udisksctl mount -b /dev/sdb1 -o ro              # or: sudo mount -o ro /dev/sdb1 /mnt/card
nix run .#tapelib-fixtures -- inventory --allow-live --out evidence/0.1-cards/<label>-<state> <mountpoint>
```

Do it for the states that tell something (`asis`, and after an in-device format + a few new
clips). If a listing shows something no spec covers (a new sidecar, a naming rule, an index
file), it becomes a new trait or a new spec in `crates/tapelib-testkit/cards/` — not device
code in tapelib.

A **full image** (`nix run .#image-card`, see `--help`) is only worth it for a card that is
failing or behaves strangely: then the exact bytes are the evidence. It stays outside the repo.

## 0.2 Clock evidence

On a computer whose clock is NTP-synchronized (the NAS or the laptop at home):

```sh
nix run .#tapelib-fixtures -- clock serve --listen 0.0.0.0:8080
```

Open `http://<host>:8080/` full-screen on a laptop or phone screen. The status line must say
**synchronized** and the round trip should be a few milliseconds; a red banner means do not
use the measurement.

For **each device**, at the **start and end of a few days** (two points in time give drift):
- photograph the screen (cameras), and/or
- film it for ~5 s (anything that records video; start filming while the QR is visible).

Note for each device: the time zone and DST setting configured in the device, and whether it
gets time from a phone/GPS. Then measure:

```sh
nix develop -c tapelib-fixtures clock measure --tz Europe/Berlin /tank/tapelib-evidence/clock/a7iv/* \
  > evidence/0.2-clock/a7iv.jsonl
```

Use the zone the device is set to for `--tz`. Each line has the decoded true time, the raw
device time tags, and the offset under each interpretation (`using_written_offset`, `as_utc`,
`as_device_zone`; positive = device ahead). Which interpretation is right differs by device —
that is part of the evidence.

## 0.3 Existing archive inventory

For each NAS dataset that holds footage, snapshot it and list the snapshot (consistent, and
the source is never touched). Low CPU/IO priority is the default; resumable — run the same
command again after an interruption.

```sh
sudo zfs snapshot tank/footage@tapelib-inventory-2026-12
nix run .#tapelib-fixtures -- inventory /tank/footage/.zfs/snapshot/tapelib-inventory-2026-12 \
  --out evidence/0.3-inventory/tank-footage --jobs 2
nix run .#tapelib-fixtures -- stats evidence/0.3-inventory/tank-footage > evidence/0.3-inventory/tank-footage/stats.txt
```

For an old drive: mount it read-only (`mount -o ro …`) and pass `--allow-live`. A drive that
shows read errors: image it with `ddrescue` first and inventory the image.

Do one inventory per source (each dataset, each old drive), then run `stats` over **all of them
together** — that is what shows footage that exists in only one place, and copies that
disagree:

```sh
nix run .#tapelib-fixtures -- stats evidence/0.3-inventory/* > evidence/0.3-inventory/stats.txt
```

What the report means, and why the inventory works the way it does: `docs/inventory.md`.

Keep the snapshot until Phase 3 (or note its name): the listing is the reference that J0
reconciliation is checked against, and `cd <snapshot> && b3sum -c inventory.b3sum` re-checks
it at any time without tapelib.

The listings contain your folder and file names. If you don't want those in the repository,
keep `evidence/0.3-inventory/` elsewhere and commit only `stats.txt`.

## 0.4 Incident history

Write `evidence/0.4-incidents.md`: every loss, near-miss, misdated or duplicated footage,
wrongly formatted card, broken drive you remember. One entry each: what happened, how it was
noticed, what it cost, what would have caught it. Each becomes an FMEA row.

## 0.5 Device facts

Per device, `evidence/0.5-devices/<label>.md`, from the manual and the 0.1 images: folder and
file naming, number wraparound, chapter splitting (file size/length limit), sidecar files,
camera checksums (if any), timecode, VFR or CFR, what an in-camera reformat changes. Much of
this can be read off `files-*/inventory.jsonl` and `exiftool -G1 -a -s <file>`.

## 0.6 Shoot labels and log

- Pick 3–5 real past cards (or folders). In `evidence/0.6-shoots/<card>.csv` give each file a
  shoot label: `path,shoot`. This is the ground truth automatic grouping is measured against.
- For your next 2–3 shoots, keep `evidence/0.6-shoots/log.md`: what you did, what you later
  searched for, how you would name the shoot.

## 0.7 Throughput baseline

- **Card read speed** (raw, per card and reader; reads only):
  `sudo dd if=/dev/sdX of=/dev/null bs=4M iflag=direct status=progress` — note MiB/s.
- **Laptop disk and travel SSD** (write, then read, 4 GiB, direct I/O):
  ```sh
  nix develop -c fio --name=w --filename=/path/on/disk/fio.tmp --size=4G --bs=4M --rw=write --direct=1 --ioengine=libaio --iodepth=8
  nix develop -c fio --name=r --filename=/path/on/disk/fio.tmp --size=4G --bs=4M --rw=read  --direct=1 --ioengine=libaio --iodepth=8
  rm /path/on/disk/fio.tmp
  ```
- **Laptop → NAS** over the LAN and over WireGuard (from home, and once on a phone hotspot):
  `iperf3 -s` on the NAS, `nix develop -c iperf3 -c <nas> -t 20` and `-R` on the laptop.

Write the numbers into `evidence/0.7-throughput.md`.

## 0.8 Infrastructure probes

- **Card re-read consistency** (and SD CID, provenance only, D7): from `image-card --reread`. Try
  each card reader you own; built-in SD slots often expose the CID, USB readers usually don't.
- **ZFS** (on the NAS, needs root; works only inside a scratch dataset it creates and destroys):
  ```sh
  sudo nix run .#probe-zfs -- --parent tank > evidence/0.8-probes/zfs.json
  ```
  It answers: hardlinks and block clones across datasets (FICLONE and `copy_file_range`),
  `chattr +i`, snapshot holds, read-only snapshot dirs, `readonly=on`; whether a clone survives
  deleting its source and replicates via `zfs send` (D1 clone in); whether `zfs diff` and
  `written@` detect writes but ignore reads, with `atime` on and off (D5 seal check). The same
  probe passes in a VM (`probe-zfs-vm`); the real pool answers whether block cloning is enabled
  there (`environment.pool_feature_block_cloning`).
- **Samba in-share symlinks** (D4): the server side is settled in a VM (`probe-samba-vm`: with
  `follow symlinks = yes`, `wide links = no`, `read only = yes` links arrive as regular files,
  links leaving the share are refused). What remains is your client apps: on the NAS, make a
  read-only test share with those three settings, a folder with a video and a second folder
  holding a relative symlink to it (`ln -s ../a/clip.mp4 b/clip.mp4`). From each device
  (macOS Finder, iOS Files, Android file app, Linux file manager, Windows later) note: does
  `b/clip.mp4` show as a file, play, and refuse rename/delete?
- **Immich** (D3): with a throwaway album/library, check (a) whether an external library
  picks up an XMP sidecar placed next to a file, (b) whether `PUT /api/assets/{id}` with
  `dateTimeOriginal` changes the shown date, and whether it survives a library rescan.
  Note the Immich version.
- **WireGuard on a hotspot**: the iperf3 numbers from 0.7.

## 0.9 Native-vs-oracle matrix

The synthetic corpus (`docs/synthetic-cards.md`) is covered by the test suite. Real files add
what synthetic ones cannot: the fields real firmware writes. For each device, probe a folder of
its real files — a card mounted read-only, or a sample from the 0.3 archive (any tree works;
the tool only reads):

```sh
udisksctl mount -b /dev/sdb1 -o ro          # a card; or point at any folder of real files
nix run .#tapelib-matrix -- probe --label g7x --out evidence/0.9-matrix/g7x.jsonl <folder>
```

Then the matrix for all devices at once:

```sh
nix run .#tapelib-matrix -- report evidence/0.9-matrix/*.jsonl > evidence/0.9-matrix/matrix.md
```

- Each file goes through the native readers (GStreamer, nom-exif, and tapelib's own BWF/iXML,
  MP4/QuickTime and XMP parsers) and the oracles (exiftool, ffprobe, MediaInfo). A cell is ✅ when a native reader agrees
  with every oracle on every file, ⚠ when only partly, ❌ when it disagrees or never has the
  field. The JSONL keeps every reader's value per file, so each ⚠ and ❌ can be looked up.
- Frame count and VFR come from a scan of every frame timestamp (no decoding) — slow on
  long clips. `--no-frames` skips it; use it for a large archive sample, not for the cards.
- `--exiv2` adds the external `exiv2` program as a fallback reader (column `exiv2`). It is GPL,
  so tapelib runs it as a separate program and never links or bundles it: install it yourself
  (`nix shell nixpkgs#exiv2`, or it is in the dev shell). Use it to check whether it fills a
  gap the own parsers leave; if it does, report it so the own parsers can be extended.
- The JSONL holds file paths; the same privacy note as 0.3 applies.

## 0.10 Laptop proxy benchmark

**On the weak laptop**, on mains power, nothing else running. Pick one typical clip per
device from your footage (copy them to the laptop's disk first; the tool only reads them),
ideally including a long one and, if you have it, a variable-frame-rate phone clip:

```sh
nix run .#tapelib-proxybench -- run --out ~/proxybench ~/clips/a7iv.MP4 ~/clips/pixel8.mp4 \
  > evidence/0.10-proxies/results.jsonl
nix run .#tapelib-proxybench -- report evidence/0.10-proxies/results.jsonl > evidence/0.10-proxies/report.md
```

For each clip and each recipe (`tapelib-proxybench recipes`: ProRes Proxy, DNxHR LB, H.264
all-intra and GOP 12, each at ½ and ¼ resolution) it measures:
- **encode ×RT** — software proxy creation speed on this machine (the travel-proxy budget);
- **decode ×RT** — how much faster than real time the proxy decodes (headroom);
- **playback dropped** — frames lost during real-time playback (decode side, no screen);
- **seek median / p95** — accurate-seek latency in a paused player (scrubbing);
- **contract** — the proxy has the source's frame count.

Then the **in-editor check** (the part the tool cannot do): open the proxies it left in
`~/proxybench/` in FilmCraft (or your editor) and note for the two or three best candidates
whether playback stutters and scrubbing feels immediate. Write that, and the recipe you would
choose, into `evidence/0.10-proxies/notes.md`.

Known limit: GStreamer's DNxHR encoder takes only 1920×1080 and 1280×720 frames, so DNxHR
recipes work only where the scaled size lands on one of those (e.g. ½ of UHD).

## 0.11 FilmCraft round-trip probe

Headless and self-contained: it generates frame-numbered originals (a 16-cell strip at the top
of every frame encodes clip and frame number) and ½-res proxies carrying the asset ID, then
drives `filmcraft-cli`. You only need FilmCraft built from source
(`cargo build --release -p filmcraft-cli` in a checkout of github.com/storytold/filmcraft):

```sh
nix run .#filmcraft-roundtrip -- --filmcraft ~/src/filmcraft/target/release/filmcraft-cli \
  --out ~/fcrt
mkdir -p evidence/0.11-roundtrip
cp ~/fcrt/results.json ~/fcrt/edit.otio ~/fcrt/edit.xml ~/fcrt/edit.edl evidence/0.11-roundtrip/
```

The edit, on a 25 fps 1080p sequence: A001 (timecode 01:00:00:00) from frame 10 for 20
frames; a 5-frame gap; B002 from frame 30 at 50 % speed; the variable-frame-rate phone clip
from frame 40 scaled to 50 %; a grade on A001; all clips set to scale to frame size. FilmCraft
exports OTIO, FCP7 XML and EDL and renders the proxy edit; `tapelib-roundtrip conform` maps
every proxy to its original by the `__vl-<id>` in its name; FilmCraft imports the conformed
OTIO and renders from the originals; `tapelib-roundtrip reference` renders it independently with
ffmpeg. Every render is checked frame by frame against what the OTIO says
(`renders.*.matching` must equal `expected`).

To probe your own footage, edit the `tapelib-roundtrip fixtures` output in the FilmCraft GUI
instead and run `tapelib-roundtrip conform` / `verify` by hand; note anything that did not
survive in `evidence/0.11-roundtrip/notes.md`.

---

When a step is done, tick it in PLAN.md §Phase 0 and commit the `evidence/` files.
