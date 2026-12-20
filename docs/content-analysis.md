# Content analysis — data from what the files show and sound like

**Status:** design (2026-12-05). The analyzers themselves are extensions; Phase 1 builds only
the seams listed at the end, so that adding one later is a new worker plus a schema, not a
change to the core.

**Goal:** turn what is *in* the footage into data: a marker app on a phone that shows a QR code
or plays a sound carrying the true time, GPS position, project name or a note, filmed or
recorded at the start of a take; and later faces, speech, scenes, audio-based multi-device sync.
The first instance already exists: the Phase 0 clock page (`tapelib-fixtures clock`) shows
`TAPELIB-CLOCK:1:<unix ms>` as a QR code and `clock measure` decodes it from photos.

## Principles

1. **Originals are never touched.** Results are derived data or journaled decisions (Inv. 1, 5).
2. **Three separate stages**, each versioned and replaceable:
   **analyze** (content → *observations*) → **interpret** (observations → *proposals*) →
   **decide** (proposals → *facts*, journaled).
3. **Facts carry their source.** Every value (time, location, project, person) is a candidate
   with source, confidence and the evidence behind it. File metadata is never overwritten;
   when sources disagree, the conflict is shown.
4. **Analyzers are out-of-process jobs**: any language, crash-isolated (J4), GPU optional,
   idempotent by (content ID, analyzer, version, parameters).
5. **Scope is explicit.** A proposal says what it applies to (this clip, this clock session,
   this time window, this shoot) and why.

```
originals / proxies ──► Analyzer (worker job) ──► Observations   (derived, regenerable)
                                                      │
                                Interpreter (rule) ◄──┘
                                      │
                                      ▼
                                  Proposals ──► policy: suggest | fill-missing | auto
                                      │                         │
                                user accepts ◄──────────────────┘
                                      ▼
                         journal: annotation.accepted → Facts (field candidates with source)
```

## Data model

- **Observation**: content ID, analyzer + version + parameter hash, media time range (from the
  clip's own timestamps, so VFR is handled), kind, typed payload (a versioned schema per kind),
  confidence. Stored in `derived/<id>/analysis/<analyzer>-v<N>.jsonl` plus a catalog index.
  Regenerable; a new analyzer version re-runs only that analyzer.
- **Proposal**: kind (`clock-offset`, `location`, `project`, `tag`, `person`, …), target scope,
  value, the observations it rests on, interpreter + version, confidence.
- **Decision**: journal events `annotation.accepted` / `annotation.rejected` (by the user or by
  a named auto-apply policy). Rebuilding the catalog replays them (Inv. 5).
- **Field candidates**: each time and descriptive field holds several candidates; the effective
  value follows one precedence rule — user decision > measured (marker) > file metadata >
  inferred — and the UI shows the others.

Per-kind setting `analysis.<kind>.apply`: `suggest` (default), `fill-missing` (only where the
field is empty), `auto`. Default exception: `clock-offset` from tapelib markers is `auto`, because
it adds a *measurement* to the device's clock model and never replaces a raw time.

## Markers (the marker app)

**Payload** — one format for every carrier; version 1 is today's clock page:
- `TAPELIB-CLOCK:1:<unix ms>` — time only (exists).
- Version 2 adds optional fields: time uncertainty, latitude/longitude/altitude and accuracy,
  project, note, a random marker ID, and an optional signature (HMAC with a household key) so
  codes from other people or old screenshots can be rejected. Parsers accept both versions.

**Carriers:**
- *Visual*: a QR code redrawn every display frame (the clock page already does this).
- *Audio*: a robust data-over-sound modem with a checksum, so audio recorders and camera
  microphones capture the same payload.
- Anything else later (e.g. light flashes) is another analyzer emitting the same observation.

**Clock offset:** a marker seen at media time *m* in a clip gives
`offset = (clip's raw device time + m) − marker time`. It applies to the clip's **clock
session**: the run of clips from the same device whose clock ran continuously (no power-cycle
reset, no manual clock change). That covers a device whose offset is random at every power-on
but stable while it runs. Sessions are derived from the device times along the ingest manifest
(a new session where device time jumps backwards or disagrees with the true elapsed-time
bounds). Two markers in one session also measure drift.

**Location, project, notes:** scope by default from the marker until the next marker or the
end of the clock session, across devices via corrected times, within a configurable window.
They fill missing fields; where a clip has its own GPS, both are kept and a disagreement is
shown.

## Other analyzers in the same shape

| Analyzer | Observation | Interpreter → proposal |
|---|---|---|
| QR / audio marker | payload at media time | clock offset, location, project, note |
| Audio fingerprint (two devices recorded the same sound) | fingerprint per time window | clock offset between devices — the same path as markers |
| Faces | boxes + embeddings per sampled frame | clusters → `person` proposals; the user names clusters |
| Speech | words with times | tags, search terms |
| Scene / shot changes | cut times | chapters, thumbnails |

## Cost, scheduling, privacy

- Analyzers declare what they read (frames at N fps, an audio track, the first and last N
  seconds — where markers usually are), preferably from proxies; jobs are prioritized,
  resumable, and skipped when a result for the same content and version exists.
- Everything runs locally. Biometric analyzers (faces) are opt-in; their observations are
  derived data and can be deleted.

## The seams Phase 1 builds (so this stays a small addition later)

1. Field candidates with source, confidence and precedence (the time model already has sources;
   generalised to descriptive fields).
2. **Clock sessions** in the time model.
3. Job kind `analyze` in the job queue with the generic analyzer contract (input selection,
   output schema registry, version, idempotence key).
4. The observation store in `derived`, keyed by (content ID, analyzer, version).
5. Proposal → decision flow with journal events and per-kind apply policies.
6. A `tapelib-testkit` trait for takes that show or play a marker, with ground truth.

Adding an analysis afterwards = an analyzer worker + an observation schema + optionally an
interpreter rule. No change to custody, the journal format or the catalog structure.
