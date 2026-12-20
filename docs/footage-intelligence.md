# Tapelib footage search, selects and multicamera sync

**Status — Product proposal.** This document describes a possible workflow and
implementation sequence. See [Content analysis](content-analysis.md) for the
underlying design and [the project plan](../PLAN.md) for the archive and editing workflow.

## From import to edit

An editor imports two cameras, a phone and an external recorder from an interview.
Later they search for “how we funded the first prototype”. Tapelib finds the
relevant sentence even though the speaker said “we paid for it ourselves”.
Opening the result cues up the matching camera angles and recorder audio. The
editor can review sync, pick an angle, find steady shots of the prototype on a
workbench and export a rough timeline linked to the originals.

The shared unit is **a time range within a recording**. A long clip can contain
several conversations, camera moves and usable takes. Search results, technical
scores and sync matches should all lead to the relevant moment.

## Bring media into one library

- Accept batches of footage, photos, audio and sidecars from cards, folders and
  existing drives. Add browser folder uploads with progress, pause, resume and
  retry through the same verified ingest process.
- Preserve originals, source paths and recording metadata. Group media into
  shoots using corrected capture times, with optional projects, tags and ratings.
- Generate editing proxies, thumbnails, waveforms and streaming previews in the
  background. Show which results are ready while other jobs are still running.
  Analysis failures must never block archive verification.

## Search what was said and shown

| Editor's question | Evidence to index |
| --- | --- |
| Where did someone say “delivery date”? | Timestamped transcription and exact text search |
| When did we discuss delays? | Semantic similarity across transcript passages |
| Which shots show a red car in snow? | Visual embeddings from sampled frames and photos |
| Where is the clapperboard visible? | Object detections and text recognized in frames |
| When does the second speaker respond? | Speaker turns, with optional user-assigned names |

Show a thumbnail, transcript excerpt where available, source and timecode.
Clicking a result plays the surrounding context. Merge adjacent hits so a single
long shot does not fill the results page. Allow filters by shoot, device, date,
media type, duration and technical quality. Keep exact phrase search available
alongside approximate matches.

## Find usable sections automatically

Following the [Cutdown](https://cutdown.app/) approach, sample frames once and
store separate measurements for sharpness, exposure and motion. Let editors
adjust thresholds and minimum duration without decoding the footage again.
Join passing samples into ranges, tolerate brief dips and show the reasons
behind each suggestion on a scrubbable timeline.

Start with simple measurements. Later distinguish shake from deliberate pans,
tilts and zooms, add audio quality checks and offer presets for interviews,
action and B-roll. Low light or soft focus may be intentional. Editors can
override suggestions, and scores never trigger deletion.

## Match perspectives and synchronize recordings

Finding recordings of the same event and aligning them precisely are separate
steps. Two shots of the same stage may come from different performances.

1. **Find candidates.** Use timecode, corrected recording times and audio
   fingerprints to narrow the search. Allow a wider search when clocks are wrong.
2. **Measure alignment.** Correlate matching audio windows to refine the offset.
   Check several points across long overlaps to detect clock drift. Handle
   split files, camera restarts and partial overlaps as separate ranges.
3. **Use visual cues when needed.** Start with distinct flashes, clapper closures
   or shared lighting changes. Treat matching action across widely different
   perspectives as research. Leave ambiguous clips unaligned.
4. **Review and save.** Show stacked tracks, a reference recording, overlap,
   offsets, drift, confidence and supporting cues. Let editors audition audio,
   nudge tracks, set manual sync points and reject matches. Preserve corrections
   across reanalysis.

Keep sync mappings separate from source timestamps. A search hit on recorder
audio should reveal only camera angles covering that moment, including gaps
where a camera stopped.

## Combine results and hand off to an editor

Support queries such as “steady skiing shots longer than three seconds” or
“all angles during the answer about funding”. Let editors preview, trim,
reorder and save selects, then check out proxies for offline editing.

Start with a timecoded report and one timeline export tested in a target editor.
Evaluate OTIO, XML and EDL against actual requirements for markers, audio,
multicam tracks and relinking. Test mixed frame rates, source timecodes and
proxy-to-original alignment before promising compatibility with Resolve,
Premiere, Final Cut or Avid.

## Implementation principles

- Follow the existing observation → proposal → decision design. Store measurements
  by content ID, source time range, analyzer version and parameters. Record the
  input rendition and its mapping to original time. Keep user decisions durable.
- Run resumable local workers, optionally on a separate GPU host. Reuse proxies
  for inexpensive analysis where suitable. Validate focus scores against originals
  and use source audio for precise sync. Avoid duplicate work across imports.
- Possible starting points include Whisper for transcription, SQLite FTS5 for
  exact search and CLIP or SigLIP for visual search. Keep models replaceable.
  Rebuild derived indexes independently of the archive.
- Keep media and analysis local by default. Make biometric identification opt-in
  and allow sensitive derived data and index entries to be removed.

## Suggested delivery order

| Stage | What an editor should be able to verify |
| --- | --- |
| 1. Searchable footage | Find a spoken phrase or visual subject and jump to the right moment. |
| 2. Audio sync | Align two cameras and a recorder, review the offset and recover a saved correction. |
| 3. Technical selects | Tune thresholds live and preview matching ranges inside long clips. |
| 4. Editing handoff | Combine searches and selects, export a sequence and relink it to originals. |
| 5. Advanced matching | Add drift handling, visual cues, camera movement filters, OCR and speaker grouping. |

Use a small reference shoot with known sync points, repeated dialogue, silent
footage, intentional camera movement and a long drifting recording. Track search
misses, false matches, alignment error at both ends, processing time per hour of
media and storage overhead before scaling to the whole library.
