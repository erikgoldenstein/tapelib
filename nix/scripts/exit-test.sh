#!/usr/bin/env bash
# Exit test: what a successor can do with a tapelib archive using only standard tools
# (bash, coreutils, findutils, diffutils, jq, b3sum, ascmhl). No tapelib on PATH.
# Usage: exit-test.sh ARCHIVE CARDS_DIR WORK
set -uo pipefail
A=$1; CARDS=$2; W=$3
rm -rf "$W"; mkdir -p "$W"
command -v tapelib >/dev/null && { echo "FAIL: tapelib is on PATH"; exit 2; }
fail=0
step() { printf '\n== %s\n' "$*"; }

step "1. Whole archive against the exported hash list (b3sum -c)"
( cd "$A" && b3sum -c --quiet fixity/hashlist.b3 ) && echo "ok: $(wc -l < "$A/fixity/hashlist.b3") files" || fail=1

step "2. Every ingest folder with its own seal-time MHL (ascmhl-debug verify)"
n=0
for d in "$A"/originals/*/*/; do
  if ascmhl-debug verify "$d" >"$W/mhl.log" 2>&1; then n=$((n+1)); else echo "FAIL: $d"; cat "$W/mhl.log"; fail=1; fi
done
echo "ok: $n ingest folders"

# Where is content C? In the holder ingest named by the manifest, at the path that
# holder's own manifest records for C.
holder_dir() { ls -d "$1"/originals/*/*_"$2" 2>/dev/null | head -1; }
locate() { # root holder content -> absolute path or empty
  local h; h=$(holder_dir "$1" "$2"); [ -n "$h" ] || return 1
  local p; p=$(jq -r --arg c "$3" --arg id "$2" 'select(.content==$c and .stored==$id) | .path' "$h/manifest.jsonl" | head -1)
  [ -n "$p" ] && [ -f "$h/files/$p" ] && echo "$h/files/$p"
}
reassemble() { # root ingest-dir out -> rebuilds the whole carrier as read, counts missing
  local root=$1 dir=$2 out=$3 miss=0
  mkdir -p "$out"
  while IFS=$'\t' read -r path content stored; do
    [ "$content" = null ] && continue
    src=$(locate "$root" "$stored" "$content") || { echo "  missing: $path (bytes in ingest $stored)"; miss=$((miss+1)); continue; }
    mkdir -p "$out/$(dirname "$path")"; cp "$src" "$out/$path"
  done < <(jq -r '[.path, (.content // "null"), (.stored // "null")] | @tsv' "$dir/manifest.jsonl")
  return $miss
}

step "3. Reassemble every carrier exactly as it was read, compare with the source cards"
for d in "$A"/originals/imports/*/; do
  label=$(jq -r .carrier.label "$d/report.json")        # e.g. photo-video-recycled-4-appended
  card="$CARDS/${label%-*-*}/${label#"${label%-*-*}"-}/card"
  reassemble "$A" "$d" "$W/re/$label" || { echo "FAIL: $label incomplete"; fail=1; continue; }
  # Same set of files, byte-identical (empty directories are not recorded: listed apart).
  if diff <(cd "$card" && find . -type f | sort) <(cd "$W/re/$label" && find . -type f | sort) >/dev/null \
     && (cd "$card" && find . -type f -print0 | xargs -0 -I{} cmp -s {} "$W/re/$label/{}"); then
    stored_here=$(find "$d/files" -type f | wc -l); total=$(find "$card" -type f | wc -l)
    echo "ok: $label: $total files identical ($stored_here stored in its own folder)"
  else echo "FAIL: $label differs"; fail=1; fi
  ed=$(cd "$card" && find . -mindepth 1 -type d -empty | wc -l); [ "$ed" -gt 0 ] && echo "  note: $ed empty directories on the card are not in the manifest"
done

step "4. Selective restore: one ingest folder alone, then with its holders"
last=$(ls -d "$A"/originals/imports/* | while read -r d; do
  n=$(jq -r '.stored // empty' "$d/manifest.jsonl" | sort -u | grep -vc "${d##*_}"); [ "$n" -gt 0 ] && echo "$d"; done | tail -1)
mkdir -p "$W/partial/originals/imports"; cp -a "$last" "$W/partial/originals/imports/"
if reassemble "$W/partial" "$last" "$W/re-partial"; then echo "UNEXPECTED: complete without holders"; fail=1
else echo "expected: the folder alone is incomplete; the manifest names the holders"; fi
for h in $(jq -r '.stored // empty' "$last/manifest.jsonl" | sort -u); do cp -a "$(holder_dir "$A" "$h")" "$W/partial/originals/imports/" 2>/dev/null; done
command rm -rf "$W/re-partial"
reassemble "$W/partial" "$last" "$W/re-partial" && echo "ok: complete with its $(jq -r ".stored // empty" "$last/manifest.jsonl" | sort -u | grep -vc "${last##*_}") holder ingest(s) added (closure computed from manifest.jsonl alone)" || { echo FAIL; fail=1; }

step "5. Hard links inside originals (a plain 'cp -r' restore duplicates them)"
echo "files with link count > 1: $(find "$A/originals" -type f -links +1 | wc -l)"

step "6. Without the catalog and journal: what the originals tree alone still says"
echo "ingests: $(ls -d "$A"/originals/*/* | wc -l); carrier listings (manifest lines): $(cat "$A"/originals/*/*/manifest.jsonl | wc -l); distinct contents: $(jq -r '.content // empty' "$A"/originals/*/*/manifest.jsonl | sort -u | wc -l); labels/carrier facts: report.json"
echo "README at the archive root: $([ -e "$A/README.txt" ] || [ -e "$A/README.md" ] && echo present || echo ABSENT)"

echo; [ $fail = 0 ] && echo "EXIT TEST: PASS" || echo "EXIT TEST: FAIL"
exit $fail
