# tapelib

tapelib keeps everything you capture on cameras, audio recorders, drones, and other devices safe, searchable, and editable across Linux and macOS.

Plug in an SD card — at home or on the road — and tapelib copies it, independently verifies every file, tracks replicas across failure domains, and tells you when the card is **Safe to Format**. Everything lands in a single content-addressed library with plain, readable files, append-only custody journaling, resolution-independent proxies, AI speech & visual semantic search, Select reels, and direct NLE round-trips (DaVinci Resolve & Adobe Premiere Pro).

---

## Architecture at a glance

| Component | Role |
|---|---|
| `tapelib-server` (`s0`) | Archive custody journal, rebuildable SQLite catalog, mTLS API, HLS/scrub previews, search & editorial workbench |
| `tapelib-worker` / `tapelib-render` (`g0`) | Hardware-accelerated (NVENC / VA-API / VideoToolbox) proxy generation, quality analysis, and full-res LUT-aware renders |
| `tapelib-analyzer-{whisper,visual}` (`g0`) | Local GPU `faster-whisper` ASR transcription + OpenCLIP/SigLIP visual embeddings & live text-to-vector search |
| `tapelib-desktop` (Linux & macOS / Apple Silicon) | Native GPUI workstation app with local VideoToolbox/VA-API proxies, `/Volumes` + `udisks2` card detection, and NLE bridge |
| `tapelib-web` | Browser UI served over HTTPS reverse proxy with forward auth |
| `tapelib-verifier` | Independent offline/replica fixity verifier with signed hash-lists |

---

## Operator Quickstart

### 1. PKI & Offline-Root Intermediate CA

Keep your root CA private key offline and deploy only an intermediate CA on the online server for single-use device enrollment (`tapelib-enroll://v1/...`):

```bash
# 1. Create the offline root CA (keep root-ca/ca.key offline!)
tape pki init --dir ./root-ca --name home

# 2. Issue an online intermediate CA for s0 (creates ca.pem chain, ca.key, and root-ca.pem)
tape pki init-intermediate --dir ./root-ca --name s0-online --out ./s0-inter

# 3. Issue server and initial admin/worker certificates from the intermediate CA
tape pki issue --dir ./s0-inter --name s0 --host 10.0.10.209 --host tape.example.com --out ./s0-inter/server
tape pki issue --dir ./s0-inter --name admin --role admin --out ./s0-inter/admin
tape pki issue --dir ./s0-inter --name g0 --role worker --out ./s0-inter/worker

# 4. Create hash-list signing keys for independent replica verification
tape pki signing-key --dir ./s0-inter
```

In `server.toml`, point `tls.ca` to `root-ca.pem`, `tls.ca_cert` to the intermediate `ca.pem` chain, and `tls.ca_key` to the intermediate `ca.key`. Revoke stolen devices without restarting by adding their hex serial to `tls.revoked_file` (the server fails closed if `revoked_file` is missing or unreadable).

### 2. Enroll a Laptop (MacBook / Linux)

Mint a single-use pairing URI from the Web UI (**Settings → Pair Device**) or via `POST /v1/enroll/tokens`, then redeem it on your editing machine:

```bash
# macOS (Apple Silicon / Intel) or Linux — runs natively with VideoToolbox / VA-API
nix run github:<you>/tapelib#tapelib-desktop
```

Paste the `tapelib-enroll://v1/...` URI in **Settings → Pair Device** (the private key is generated locally and never leaves the laptop).

### 3. Connect DaVinci Resolve or Premiere Pro (macOS & Linux)

Install the NLE plugins while `tapelib-desktop` is running:

```bash
./tools/nle-plugins/install.sh
```

- **DaVinci Resolve**: Open **Workspace → Scripts → Utility → `tapelib_resolve`** to launch the native Resolve UIManager dialog (import shoots/selects with `__vl-<tag>` proxies & markers, search `said:"..."` / `visual:...`, push Resolve markers back, or submit the active timeline for full-res GPU render on `g0`).
- **Adobe Premiere Pro**: Open **Window → Extensions → Tapelib**.

### 4. First SD Card Ingest & Safe-to-Format Check

1. Insert a camera SD card (`udisks2` on Linux, `/Volumes` + `diskutil` on macOS).
2. Open **SD Cards** in `tapelib-desktop` (or run `tapelib-agent --config /etc/tapelib/agent.toml ingest /mnt/card`).
3. Tapelib hashes every file, checks deduplication, uploads new files resumably, independently re-hashes on the server, and seals the ingest.
4. Format the card only once its status reaches **Safe to Format** (verified on at least `numcopies` independent devices, including at least one copy in `home`; **Archived** additionally requires an offsite / non-`home`, non-`travel` failure domain).

### 5. First Replica Verification & Restore Drill

```bash
# Verify a replica copy independently and report verification results to s0 over mTLS
# (checking the signed hash list with --public)
tapelib-verifier \
  --tree /backup/tapelib \
  --location replica \
  --public /etc/tapelib/hashlist.pub \
  --server https://nas:7443 \
  --ca /etc/tapelib/ca.pem \
  --cert /etc/tapelib/replica.pem \
  --key /etc/tapelib/replica.key

# Run a real restore drill into scratch space against the signed hash list
tape restore-drill --from /backup/tapelib --sample 1

# Verify that the SQLite catalog is 100% rebuildable from the append-only journal
tape rebuild-catalog --root /srv/tapelib
```

### 6. GPU Semantic Search (`g0`)

`speech.whisper` and `visual.embed` are **opt-in** by default so servers without GPU workers do not accumulate unclaimed jobs. To schedule them automatically:

1. Enable them in `server.toml` on your NAS (`s0`):

```toml
[analysis]
enabled_analyzers = ["speech.whisper", "visual.embed"]
```

2. Enable the NixOS module `inputs.tapelib.nixosModules.analyzer` on your GPU host (`g0`) to run:

- **`speech.whisper`** (`faster-whisper` on CUDA, auto-skipping silent FPV `.ts` clips, idle VRAM unload).
- **`visual.embed`** (`open_clip` `ViT-B-16-SigLIP` keyframes + live `POST /encode-text` HTTP endpoint for real-time natural-language visual search like `visual:lake sunset` or `said:"takeoff"`).

---

## Command line

Run `tape --help` to list all commands (`pki`, `verify`, `rebuild-catalog`, `analyze`, `prepare-input`, `bench-proxies`, and more). The Nix package also provides `tapelib` as an alias.
