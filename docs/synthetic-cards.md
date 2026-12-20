# Synthetic cards — a generic model of recording devices

tapelib must take custody of whatever a recorder writes: a camera, an audio recorder, FPV
goggles, a phone, a data logger, a device that doesn't exist yet. So its tests do not model
vendors. They model **traits**. Any real device is a combination of them; a new device is a new
combination (a TOML file), never new code in tapelib.

Tool: `tapelib-testkit card --out DIR SPEC.toml…` (crate `crates/tapelib-testkit`, specs in
`crates/tapelib-testkit/cards/`).

## Why synthetic first

| | Real card images | Synthetic cards |
|---|---|---|
| Covers | The devices you own | Every trait combination, including ones no device you own has |
| Ground truth | Unknown (that is the problem being solved) | Exact: which take, true time, device time, fault, for every file |
| Faults | Only those that happened | Any, on demand (power cut, zero-fill, 0-byte) |
| Size, privacy | Gigabytes of personal footage | A few KB per file, generated; nothing personal |
| In the repo | No | The specs (text); the output is reproducible byte for byte |

Real cards still have one job: checking that real devices *are* combinations of the modelled
traits. For that a listing of a card is enough (`docs/evidence-guide.md` 0.1).

## The model

A device writes files onto storage over time. Everything tapelib can observe follows from:

| Trait | Spec | Why tapelib cares (FMEA) |
|---|---|---|
| Storage | `storage.filesystem` (mtime resolution: FAT 2 s, exFAT 10 ms), `label`, volume serial (changes on format) | Provenance only (D7), time precision |
| Identity | `identity.make/model/serial`, written where the format has a field (EXIF, QuickTime keys, BWF originator) | Device attribution (C6, J9) |
| Naming | `naming.dir`/`file` patterns with `{n}`, `{dir}`, `{chapter}`, `{date}`, `{time}`, `{take}`; folder rollover; counter `on_format = reset/continue` | Recycled names (C4), never identity |
| Takes | Named kinds; each produces files: a primary and sidecars, any `kind` (video, audio, image, text, opaque, empty), each with its own folder or name pattern | Multi-file clips, sidecars (C13) |
| Chapters | `chapters = N` on a file: one take split into N files | Clip grouping (C5) |
| Clock | `offset_s`, `drift_ppm`, `utc_offset`, `records_zone`, `metadata_time` (utc / local-as-utc / absent), `resets_to` (no battery: restarts at every power-on) | Time model (C7, C8) |
| Card index | `index.path`: a card-level file rewritten after every complete take | Same name, new content between ingests (C14) |
| Faults | `fault` on a record step: `truncate` (power cut; the index is not updated), `zero-fill`, `zero-length` | Damaged media (C11) |
| Media details | `container` (mp4, mov, matroska, mpegts, avi), `codec`, `fps`, `vfr`, `timecode`, `audio`, `bext`, `exif` | Parser coverage (J5), VFR conform (E1) |
| Edge cases | `place` step: files at literal paths (odd names, case-only differences, hidden, deep, empty dirs) | Path handling (T12) |

Steps run in order: `record`, `format`, `wait`, `place`, `snapshot`. Each `snapshot` saves the
card as it is then, e.g. `1-asis`, `2-formatted`, `3-recorded`, `4-appended`.

## Output

```
<out>/<scenario>/<snapshot>/card/        the files, with device mtimes (FAT semantics:
                                         local time without zone, read as UTC)
<out>/<scenario>/<snapshot>/truth.json   per file: path, size, BLAKE3, role (primary,
                                         sidecar, index, placed), kind, take, chapter,
                                         true_start (UTC), device_local, embedded_time, fault;
                                         plus volume serial and directories
```

Same spec, same bytes: media comes from ffmpeg in bit-exact mode with per-file seeded noise
(two takes never have identical content, as with real sensors); EXIF, text and opaque bytes
are written by the testkit itself.

## The shipped specs

| Spec | Traits it combines |
|---|---|
| `photo-video-recycled` | Photo + video with thumbnail, metadata-XML (different stem) and proxy (other folder) sidecars, catalogue index, clock 37 min fast with drift, local time written as UTC, counter reset on format (same paths, new content) |
| `no-clock-chapters` | No battery clock (year 2000 after each power-on), no embedded time, VFR, 3 chapters per take with a telemetry sidecar each, power cut in the last take, counter continues across formats |
| `audio-multitrack` | One take = two WAV tracks, BWF time stamps, date-based names, clock 5 s slow |
| `data-logger` | Not media at all: CSV + opaque binary, only names and file times, a zero-filled region |
| `edge-cases` | Spaces, Unicode, case-only differences, hidden files, deep and empty directories, a 0-byte file, one file per container |

## How it is checked

`crates/tapelib-testkit/tests/cards.rs`, against tools that are not the testkit:
- every file on every card is in the truth and vice versa, and `b3sum -c` agrees on all hashes;
- media decodes with ffmpeg unless it is marked damaged, and truncated media does not;
- the embedded time in the truth is what ffprobe (video) and exiftool (EXIF, BWF) read;
- generation is reproducible (`truth.json` identical across runs);
- the promised behaviours hold: recycled paths with new content, index rewritten between
  ingests, continuing counters, year-2000 clocks, FAT 2-second mtimes, real VFR.

## Adding a device

Write a spec from the device's manual or from a listing of one of its cards. If it needs
something no trait expresses, add the trait to `spec.rs` (one field, documented), not a
device name. Keep each spec small: a few takes of one second are enough to show a behaviour.
