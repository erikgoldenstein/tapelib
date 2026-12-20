# image-card — Phase 0.1 evidence: raw image of a card, read-only.
#
# Writes <out>/<label>-<UTC time>/:
#   card.img, card.img.map    ddrescue image and map (media stays out of the repo)
#   card.img.b3sum            BLAKE3 of the whole image
#   reread.json               (--reread) second direct read of the device, compared
#   device/                   lsblk, udev properties, SD CID if the reader exposes it
#   files-<partition>/        tapelib-fixtures inventory of each filesystem in the image
#   card.json                 summary
#
# The card is never written to: the block device is set read-only for the duration, the image
# is attached with a read-only loop device and mounted ro,noexec,nosuid,nodev.

usage() {
  cat <<EOF
usage: image-card --device /dev/sdX --out DIR --label NAME [--reread] [--force-non-removable]

  --device   whole card device (e.g. /dev/sdb or /dev/mmcblk0), not a partition
  --out      directory for the evidence (must not be on the card)
  --label    short device name, e.g. a7iv, zoomf3, gopro11
  --reread   read the card a second time and compare (probe 0.8: re-read consistency)
EOF
  exit 64
}

device="" out="" label="" reread=0 force=0
while [ $# -gt 0 ]; do
  case "$1" in
    --device) device="$2"; shift 2 ;;
    --out) out="$2"; shift 2 ;;
    --label) label="$2"; shift 2 ;;
    --reread) reread=1; shift ;;
    --force-non-removable) force=1; shift ;;
    -h|--help) usage ;;
    *) echo "unknown argument: $1" >&2; usage ;;
  esac
done
[ -n "$device" ] && [ -n "$out" ] && [ -n "$label" ] || usage
case "$label" in *[!A-Za-z0-9._-]*) echo "label may only contain A-Z a-z 0-9 . _ -" >&2; exit 64 ;; esac
[ "$(id -u)" -eq 0 ] || { echo "run as root (reads the block device, uses losetup)" >&2; exit 77; }

dev=$(readlink -f "$device")
[ -b "$dev" ] || { echo "$dev is not a block device" >&2; exit 66; }
[ "$(lsblk -dno TYPE "$dev")" = disk ] || { echo "$dev is not a whole disk; pass the card, not a partition" >&2; exit 64; }
name=$(basename "$dev")
removable=$(cat "/sys/block/$name/removable" 2>/dev/null || echo 0)
tran=$(lsblk -dno TRAN "$dev" | tr -d ' ')
if [ "$removable" != 1 ] && [ "$tran" != usb ] && [ "${name#mmcblk}" = "$name" ] && [ "$force" != 1 ]; then
  echo "$dev is not removable, USB or MMC; refusing (pass --force-non-removable if you are sure)" >&2
  exit 64
fi

# Refuse when any filesystem on the card is mounted read-write: it could change while imaged.
while read -r part; do
  opts=$(findmnt -rno OPTIONS -S "$part" 2>/dev/null || true)
  for o in $opts; do
    case ",$o," in *,rw,*) echo "$part is mounted read-write; unmount it first" >&2; exit 75 ;; esac
  done
done < <(lsblk -lnpo NAME "$dev")

mkdir -p "$out"
out_src=$(findmnt -no SOURCE -T "$out")
if lsblk -lnpo NAME "$dev" | grep -qxF "$out_src"; then
  echo "output directory is on the card itself" >&2; exit 64
fi

stamp=$(date -u +%Y%m%dT%H%M%SZ)
dir="$out/$label-$stamp"
mkdir -p "$dir/device"
echo "evidence directory: $dir"

# Kernel-level read-only for the duration; restore the previous state on exit.
mapfile -t parts < <(lsblk -lnpo NAME "$dev")
declare -A was_ro
for p in "${parts[@]}"; do was_ro[$p]=$(blockdev --getro "$p"); blockdev --setro "$p"; done
loop=""; mnt=""
# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
  [ -n "$mnt" ] && mountpoint -q "$mnt" && umount "$mnt"
  [ -n "$mnt" ] && rmdir "$mnt" 2>/dev/null
  [ -n "$loop" ] && losetup -d "$loop" 2>/dev/null
  for p in "${parts[@]}"; do [ "${was_ro[$p]}" = 0 ] && blockdev --setrw "$p"; done
  return 0
}
trap cleanup EXIT

lsblk -J -O "$dev" > "$dir/device/lsblk.json"
udevadm info --query=property --name="$dev" > "$dir/device/udev.txt" || true
cid="not exposed by this reader"
for f in "/sys/block/$name/device/cid" "/sys/block/$name/device/device/cid"; do
  if [ -r "$f" ]; then cid=$(cat "$f"); cp "$f" "$dir/device/cid"; break; fi
done
size=$(blockdev --getsize64 "$dev")

echo "imaging $dev ($size bytes) …"
t0=$(date +%s.%N)
ddrescue --idirect --retry-passes=3 "$dev" "$dir/card.img" "$dir/card.img.map"
t1=$(date +%s.%N)
complete=true
ddrescuelog --done-status "$dir/card.img.map" >/dev/null 2>&1 || complete=false
ddrescuelog --show-status "$dir/card.img.map" > "$dir/card.img.status.txt" 2>&1 || true

echo "hashing image …"
image_hash=$(b3sum --no-names "$dir/card.img")
echo "$image_hash  card.img" > "$dir/card.img.b3sum"

reread_json=null
if [ "$reread" = 1 ]; then
  echo "re-reading the card for consistency …"
  r0=$(date +%s.%N)
  second=$(dd if="$dev" bs=4M iflag=direct status=none | b3sum --no-names)
  r1=$(date +%s.%N)
  reread_json=$(jq -n --arg first "$image_hash" --arg second "$second" \
    --argjson secs "$(echo "$r1 - $r0" | bc)" \
    '{first: $first, second: $second, identical: ($first == $second), read_seconds: $secs}')
  echo "$reread_json" > "$dir/reread.json"
fi

echo "listing files in the image …"
loop=$(losetup --find --show --read-only --partscan "$dir/card.img")
udevadm settle || true
fs_json="[]"
inventory_failed=false
while read -r lpart fstype; do
  [ -n "$fstype" ] || continue
  pname=$(basename "$lpart")
  mnt=$(mktemp -d)
  mount -o ro,noexec,nosuid,nodev "$lpart" "$mnt"
  fsinfo=$(blkid -p -o export "$lpart" | jq -R -s 'split("\n") | map(select(length>0) | split("=") | {(.[0]): (.[1:] | join("="))}) | add')
  inv_rc=0
  tapelib-fixtures inventory "$mnt" --out "$dir/files-$pname" --allow-live --normal-priority --quiet > "$dir/files-$pname.run.json" || inv_rc=$?
  [ "$inv_rc" = 0 ] || inventory_failed=true
  umount "$mnt"; rmdir "$mnt"; mnt=""
  fs_json=$(jq --arg p "$pname" --argjson info "$fsinfo" --argjson rc "$inv_rc" \
    '. + [{partition: $p, blkid: $info, inventory_dir: ("files-" + $p), inventory_exit: $rc}]' <<<"$fs_json")
done < <(lsblk -lnpo NAME,FSTYPE "$loop")
losetup -d "$loop"; loop=""

jq -n \
  --arg label "$label" --arg device "$dev" --arg stamp "$stamp" --arg tran "$tran" \
  --arg cid "$cid" --argjson size "$size" --arg hash "$image_hash" \
  --argjson complete "$complete" \
  --argjson secs "$(echo "$t1 - $t0" | bc)" \
  --argjson reread "$reread_json" --argjson filesystems "$fs_json" \
  --arg ddrescue "$(ddrescue --version | head -1)" --arg b3sum "$(b3sum --version)" \
  '{label: $label, device: $device, imaged_at_utc: $stamp, transport: $tran, sd_cid: $cid,
    size_bytes: $size, image_blake3: $hash, image_complete: $complete,
    read_seconds: $secs, read_mib_per_s: (if $secs > 0 then ($size / 1048576 / $secs) else null end),
    reread: $reread, filesystems: $filesystems, tools: {ddrescue: $ddrescue, b3sum: $b3sum}}' \
  > "$dir/card.json"

cat "$dir/card.json"
status=0
if [ "$complete" != true ]; then echo "WARNING: image incomplete — the card has unreadable areas (see card.img.map)" >&2; status=3; fi
if [ "$reread" = 1 ] && [ "$(jq -r .identical <<<"$reread_json")" != true ]; then echo "WARNING: second read differs from the first" >&2; status=3; fi
if [ "$inventory_failed" = true ]; then echo "WARNING: some files in the image could not be read (see files-*/inventory.jsonl)" >&2; status=3; fi
exit "$status"
