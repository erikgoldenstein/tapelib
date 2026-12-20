#!/usr/bin/env bash
# Starts a real tapelib-server on a fresh archive (three imported clips) and the built UI in
# front of it (vite preview forwards /v1 with an admin certificate). Used by Playwright.
set -euo pipefail
bin=${TAPELIB_BIN:?directory with the tapelib and tapelib-server binaries}
port=${E2E_SERVER_PORT:-17443}
d=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null; rm -rf "$d"' EXIT
"$bin/tapelib" pki init --dir "$d/pki" --name e2e >/dev/null
"$bin/tapelib" pki issue --dir "$d/pki" --name localhost --host localhost --host 127.0.0.1 --out "$d/pki/server" >/dev/null
"$bin/tapelib" pki issue --dir "$d/pki" --name me --role admin --out "$d/pki/me" >/dev/null
cat > "$d/server.toml" <<TOML
listen = "127.0.0.1:$port"
root = "$d/archive"
numcopies = 2
immutability = "none"
[location]
id = "nas"
device = "nas"
domain = "home"
[tls]
ca = "$d/pki/ca.pem"
cert = "$d/pki/server.pem"
key = "$d/pki/server.key"
[fixity]
interval_s = 0
TOML
mkdir -p "$d/old/2019 Garden"
for i in 1 2 3; do head -c 20000 /dev/urandom > "$d/old/2019 Garden/C000$i.MOV"; done
touch -d '2019-07-14 10:00:00' "$d/old/2019 Garden/"*
"$bin/tapelib" import run --config "$d/server.toml" --label old-drive --assume-read-only "$d/old" >/dev/null
"$bin/tapelib-server" --config "$d/server.toml" &
for _ in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break; sleep 0.1; done
export TAPELIB_SERVER="https://localhost:$port" TAPELIB_TLS_DIR="$d/pki" TAPELIB_IDENTITY=me
npx vite preview --port "${E2E_UI_PORT:-4173}" --strictPort
