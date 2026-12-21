# Local NLE Extension Architecture (`tapelib-workbench` + `tapelib-bridge-v1`)

`tapelib-desktop` is split into two crates inside `apps/tapelib-desktop/`:

1. **`tapelib-workbench`** — pure Rust headless library (zero GPUI / windowing dependencies).
2. **`tapelib-desktop`** — native GPUI 0.3 UI layered over `tapelib-workbench`.

This split gives future NLE extensions two clean integration paths without duplicating mTLS, BLAKE3/XXH64 verified ingest, `UDisks2` SD card mounting, GStreamer proxy encoding, or `__vl-<tag>` resolution:

## Path A: Direct Rust crate (`Filmcraft` / native Rust plugins)

Link `tapelib-workbench` directly:

- `tapelib_workbench::Session` — talks to `https://tape.erik.gdn` or direct mTLS `https://...:7443`.
- `tapelib_workbench::proxy::{checkout_from_server, generate_for_local_files, generate_for_archived_clip, list_local_proxies}`.
- `tapelib_workbench::ingest::ingest_local_paths`.
- `tapelib_workbench::cards::{list_cards, check_card, ingest_card, eject_card}`.

## Path B: Local NLE Bridge (`Premiere Pro UXP/CEP`, `DaVinci Resolve Python/Lua`, `Electron`)

While `tapelib-desktop` is running, `tapelib_workbench::bridge` automatically serves a per-session Bearer-authenticated JSON API on:

- **Unix domain socket:** `$XDG_RUNTIME_DIR/tapelib-bridge.sock` (mode `0600`)
- **Loopback HTTP:** `http://127.0.0.1:17443` (configurable; bound strictly to `127.0.0.1`)

### Discovery

Plugins read `$XDG_RUNTIME_DIR/tapelib-bridge.json` (mode `0600`):

```json
{
  "version": 1,
  "unix_socket": "/run/user/1000/tapelib-bridge.sock",
  "http_url": "http://127.0.0.1:17443",
  "token": "<256-bit base64url secret>",
  "pid": 12345
}
```

Every request MUST pass `Authorization: Bearer <token>`.

### Endpoints (`tapelib-bridge-v1`)

| Method & Path | Purpose |
|---|---|
| `GET /v1/status` | Bridge version, server URL, connection health, default `proxy_dir` & `proxy_recipe` |
| `GET /v1/shoots` | List shoots from the archive |
| `GET /v1/clips` | List clips with durations, devices, and `ContentId`s |
| `GET /v1/proxies/local` | List `__vl-` proxies currently on disk in the local edit folder |
| `POST /v1/checkout` | `{ shoot_id?, contents?, out_dir?, recipes? }` → downloads proxies & returns absolute local paths ready to import into an NLE bin |
| `POST /v1/proxies/generate` | `{ paths, out_dir?, recipe?, upload_to_server? }` → encodes tagged `__vl-` proxies locally via GStreamer |
| `POST /v1/projects/send` | `{ path, name?, edl_rate? }` → validates `.otio` / FCP7 `.xml` / CMX `.edl` against archive originals and queues a full-quality render on `g0` |
| `GET /v1/cards` | List detected removable media (SD cards, CFexpress, USB drives) |
| `POST /v1/cards/check` | `{ object }` → read-only custody audit (`SafeToFormat` vs `One copy` vs `New`) |
| `POST /v1/ingest` | `{ paths, label?, also_proxy? }` → verified local ingest (`O_DIRECT` re-read) |

### Minimal DaVinci Resolve / Premiere adaptation sketch

1. Read `$XDG_RUNTIME_DIR/tapelib-bridge.json` to obtain `http_url` and `token`.
2. Call `GET /v1/shoots` to populate a panel bin list.
3. Call `POST /v1/checkout` with `{ "shoot_id": "..." }`; import the returned `items[].path` files directly into the NLE media pool (filenames already include `__vl-<16-hex>`).
4. On "Render on tapelib", export the current timeline to a temporary `.otio` / `.xml` and call `POST /v1/projects/send` with `{ "path": "/tmp/cut.otio" }`.
