# Card reported bad (read errors, ingest failed, files unreadable)

**At risk:** the unreadable files. The card is never declared safe while any file is
unreadable (C9), so nothing is lost by waiting.

1. Do not format, and do not write to the card. Stop using it in the camera.
2. Read the ingest report: it lists every unreadable path and whether the ingest is
   resumable.
3. Retry once in another reader (bad contacts and readers cause most errors). The ingest
   resumes; files already verified are not read again.
4. Still failing: image the card read-only with `image-card` (ddrescue, from the Phase 0
   tools) and ingest the image as a folder source. Record which files stayed unreadable.
5. Only then, decide about the card. A file that cannot be read from the card or its image
   is lost; "format anyway" requires an admin override, which is journaled.

**Done when:** the card's report is `SafeToFormat`, or the override is journaled with the
list of lost files.
