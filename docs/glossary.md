# Glossary

The library has several overlapping ways to group footage. Each answers a different question.

| Term | What it is | Who makes it | Answers |
|---|---|---|---|
| **Carrier** | A physical card, disk or folder that footage arrives on | the world | "Where did these bytes come from?" |
| **Ingest** | One verified transfer of one carrier into the archive, sealed as `originals/ingests/<time>_<id>/` | tapelib, on insert or upload | "Is this card safe to format?" |
| **Import** | An ingest of existing folders (J0), kept under `originals/imports/` | tapelib, from `tapelib import` | "Is the old archive in?" |
| **Card session** | Consecutive ingests of the same physical card, recognised by camera and file names (a card offloaded twice, partially) | derived, never stored | "Which offloads were the same card?" |
| **Content** | Unique bytes, identified by BLAKE3 (`ContentId`); stored once however often they arrive | tapelib | "Do we already have this?" |
| **Clip** | A content seen as footage: its primary file, sidecars, device and corrected time | derived (`tapelib-organize`) | "What was filmed, when, on what?" |
| **Shoot** | Clips grouped by corrected-time gaps, nameable, mergeable and splittable by decisions in the journal | derived + user decisions | "What happened on that day?" (the home screen) |
| **Tag / project tag** | A label on contents. `a-b-c` also counts as `a-b` and `a` (hierarchy by prefix) | users and agents (agents can only add) | "What is this footage for?" |
| **Project** | An edit sent back from an NLE (OTIO/FCP7/EDL), resolved to originals, rendered | user, via Send | "What was made from it?" |
| **Location** | A place copies live (`home`, `travel`, offsite), with a failure domain | configuration | "How many independent copies?" |
| **Pool** | The ZFS pool holding a location's archive; its fill level is shown in the protection panel | infrastructure | "Is there room?" |
| **Protection level** | `None` → `Ingested` → `TravelSafe` → `SafeToFormat` → `Archived`, computed from verified copies (spec §2.1) | computed | "Can I format the card?" |
| **Sweep** | One fixity seal check over a location, journaled at constant size (ADR 0016) | fixity scheduler | "Is every sealed file still there?" |

Rules of thumb: carriers, ingests and contents are **custody** (facts, never edited). Clips,
shoots and card sessions are **organization** (derived, recomputed, safe to change). Tags,
shoot decisions and projects are **user intent**, journaled so they survive a rebuild.
