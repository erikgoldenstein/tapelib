# probe-zfs — Phase 0.8: settle the ZFS design questions on the real pool (PLAN.md §Archive
# layout, D4): which immutability mechanisms hold, whether hardlinks or block clones work
# across datasets, and how snapshots and holds behave.
#
# It creates ONE scratch dataset <parent>/tapelib-probe-<UTC time>, works only inside it, and
# destroys exactly that dataset at the end (unless --keep). Nothing else on the pool is touched.
# Results: JSON on stdout.

usage() {
  echo "usage: probe-zfs --parent POOL/DATASET [--keep]" >&2
  echo "  creates and later destroys POOL/DATASET/tapelib-probe-<time>" >&2
  exit 64
}
parent="" keep=0
while [ $# -gt 0 ]; do
  case "$1" in
    --parent) parent="$2"; shift 2 ;;
    --keep) keep=1; shift ;;
    *) usage ;;
  esac
done
[ -n "$parent" ] || usage
[ "$(id -u)" -eq 0 ] || { echo "run as root (zfs create/destroy, chattr)" >&2; exit 77; }
zfs list -H -o name "$parent" >/dev/null || { echo "no dataset $parent" >&2; exit 66; }

pool=${parent%%/*}
probe="$parent/tapelib-probe-$(date -u +%Y%m%dT%H%M%SZ)"
created=0
mp=""
results="{}"
record() { results=$(jq --arg k "$1" --argjson v "$2" '. + {($k): $v}' <<<"$results"); }
# attempt NAME CMD...: run CMD, record {ok, error}.
attempt() {
  local name=$1; shift
  local err rc=0
  err=$("$@" 2>&1 >/dev/null) || rc=$?
  record "$name" "$(jq -n --argjson ok "$([ $rc = 0 ] && echo true || echo false)" --arg e "$err" \
    '{succeeded: $ok, error: (if $e == "" then null else $e end)}')"
}

# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
  set +e
  [ "$created" = 1 ] || return 0
  # Undo what this script set, so destroy can succeed.
  for f in "$mp"/originals/sealed.bin "$mp"/originals/immutable.bin; do
    [ -e "$f" ] && chattr -i "$f" 2>/dev/null
  done
  zfs release tapelib-probe "$probe/originals@sealed-1" 2>/dev/null
  if [ "$keep" = 1 ]; then
    echo "kept $probe (destroy with: zfs destroy -r $probe)" >&2
  else
    zfs destroy -r "$probe" && echo "destroyed $probe" >&2
  fi
}
trap cleanup EXIT

zfs create "$probe"; created=1
zfs create "$probe/originals"
zfs create "$probe/views"
mp=$(zfs get -H -o value mountpoint "$probe")
echo "probing in $probe ($mp)" >&2

record environment "$(jq -n \
  --arg zfs "$(zfs version 2>/dev/null | tr '\n' ' ')" \
  --arg kernel "$(uname -r)" \
  --arg bclone_param "$(cat /sys/module/zfs/parameters/zfs_bclone_enabled 2>/dev/null || echo absent)" \
  --arg feature "$(zpool get -H -o value feature@block_cloning "$pool" 2>/dev/null || echo unknown)" \
  --arg encryption "$(zfs get -H -o value encryption "$parent")" \
  '{zfs_version: $zfs, kernel: $kernel, zfs_bclone_enabled: $bclone_param,
    pool_feature_block_cloning: $feature, parent_encryption: $encryption}')"

head -c 4194304 /dev/urandom > "$mp/originals/sealed.bin"
head -c 1048576 /dev/urandom > "$mp/originals/immutable.bin"
sync
# Block cloning can only reference blocks already committed in a transaction group.
zpool sync "$pool"

# Hardlinks across datasets (the plan expects EXDEV).
attempt hardlink_across_datasets ln "$mp/originals/sealed.bin" "$mp/views/sealed.bin"

# Block cloning across datasets (D4 fallback for views).
before=$(zpool get -Hp -o value bcloneused "$pool" 2>/dev/null || echo 0)
attempt reflink_across_datasets cp --reflink=always "$mp/originals/sealed.bin" "$mp/views/clone.bin"
zpool sync "$pool"
after=$(zpool get -Hp -o value bcloneused "$pool" 2>/dev/null || echo 0)
record bcloneused_delta_bytes "$(jq -n --arg a "$after" --arg b "$before" '($a|tonumber? // 0) - ($b|tonumber? // 0)')"
if [ -e "$mp/views/clone.bin" ]; then
  record reflink_content_identical "$(cmp -s "$mp/originals/sealed.bin" "$mp/views/clone.bin" && echo true || echo false)"
fi

# copy_file_range across datasets: what plain `cp` and most tools use. OpenZFS can clone here
# even where FICLONE (--reflink=always) is refused across mounts.
before=$(zpool get -Hp -o value bcloneused "$pool" 2>/dev/null || echo 0)
attempt copy_file_range_across_datasets cp --reflink=auto "$mp/originals/sealed.bin" "$mp/views/cfr.bin"
zpool sync "$pool"
after=$(zpool get -Hp -o value bcloneused "$pool" 2>/dev/null || echo 0)
record copy_file_range_bcloneused_delta_bytes "$(jq -n --arg a "$after" --arg b "$before" '($a|tonumber? // 0) - ($b|tonumber? // 0)')"

# Relative symlink from views into originals (in-share links, D4).
ln -s ../originals/sealed.bin "$mp/views/link.bin"
record relative_symlink_resolves "$(cmp -s "$mp/originals/sealed.bin" "$mp/views/link.bin" && echo true || echo false)"

# D1 clone in: a legacy folder on the same pool is block-cloned into originals. The clone must
# stay intact when the legacy file is deleted, and must replicate as full data via zfs send.
zfs create "$probe/legacy"
head -c 2097152 /dev/urandom > "$mp/legacy/clip.mov"
legacy_hash=$(b3sum --no-names "$mp/legacy/clip.mov")
zpool sync "$pool"
cp --reflink=auto "$mp/legacy/clip.mov" "$mp/originals/imported.mov"
rm "$mp/legacy/clip.mov"
zpool sync "$pool"
record clone_survives_source_delete "$([ "$(b3sum --no-names "$mp/originals/imported.mov")" = "$legacy_hash" ] && echo true || echo false)"

# D5 seal check: after a seal snapshot, `zfs diff` and written@ must show "unchanged" even
# after reads (atime), and must show a change after a write.
zfs snapshot "$probe/originals@seal-2"
cat "$mp/originals/imported.mov" "$mp/originals/sealed.bin" > /dev/null
zpool sync "$pool"
record atime "$(jq -n --arg v "$(zfs get -H -o value atime "$probe/originals")" '$v')"
record seal_diff_after_reads "$(jq -n --arg v "$(zfs diff "$probe/originals@seal-2" 2>&1)" '$v')"
record seal_written_after_reads "$(zfs get -Hp -o value "written@seal-2" "$probe/originals")"
# Same with atime=off (the planned setting for originals): reads must leave written@ at 0.
zfs set atime=off "$probe/originals"
zfs snapshot "$probe/originals@seal-2b"
cat "$mp/originals/imported.mov" "$mp/originals/sealed.bin" > /dev/null
zpool sync "$pool"
record seal_written_after_reads_atime_off "$(zfs get -Hp -o value "written@seal-2b" "$probe/originals")"

# Replication of a dataset containing clones (D2: replicas get full data).
zfs send "$probe/originals@seal-2" | zfs receive "$probe/replica"
rmp=$(zfs get -H -o value mountpoint "$probe/replica")
record clone_replicates_via_send "$([ "$(b3sum --no-names "$rmp/imported.mov")" = "$legacy_hash" ] && echo true || echo false)"

head -c 4096 /dev/urandom > "$mp/originals/seal-test.bin"
zfs snapshot "$probe/originals@seal-3"
echo x >> "$mp/originals/seal-test.bin"
zpool sync "$pool"
record seal_diff_after_write "$(jq -n --arg v "$(zfs diff "$probe/originals@seal-3" 2>&1)" '$v')"
record seal_written_after_write "$(zfs get -Hp -o value "written@seal-3" "$probe/originals")"

# chattr +i on ZFS: blocks even root?
attempt chattr_immutable chattr +i "$mp/originals/immutable.bin"
attempt chattr_immutable_blocks_root_write sh -c "echo x >> '$mp/originals/immutable.bin'"
attempt chattr_immutable_blocks_root_unlink rm -f "$mp/originals/immutable.bin"

# Snapshot + hold: a held snapshot cannot be destroyed.
zfs snapshot "$probe/originals@sealed-1"
zfs hold tapelib-probe "$probe/originals@sealed-1"
attempt destroy_held_snapshot zfs destroy "$probe/originals@sealed-1"
record snapshot_dir_visible "$([ -r "$mp/originals/.zfs/snapshot/sealed-1/sealed.bin" ] && echo true || echo false)"
attempt write_into_snapshot_dir sh -c "echo x >> '$mp/originals/.zfs/snapshot/sealed-1/sealed.bin'"

# readonly=on: blocks root writes; reversible by an admin (so it is a guard, not immutability).
zfs set readonly=on "$probe/originals"
attempt readonly_blocks_root_write sh -c "echo x >> '$mp/originals/sealed.bin'"
attempt readonly_blocks_root_create sh -c "echo x > '$mp/originals/new.bin'"
attempt readonly_can_be_unset zfs set readonly=off "$probe/originals"

# Files stay byte-identical through all of the above.
record sealed_unchanged "$(cmp -s "$mp/originals/sealed.bin" "$mp/originals/.zfs/snapshot/sealed-1/sealed.bin" && echo true || echo false)"

# Interpretation: the blocking probes "succeed" when the operation FAILED.
results=$(jq '. + {interpretation: {
  hardlinks_across_datasets_possible: .hardlink_across_datasets.succeeded,
  ficlone_across_datasets_works: (.reflink_across_datasets.succeeded and (.bcloneused_delta_bytes > 0)),
  copy_file_range_clones_across_datasets: (.copy_file_range_across_datasets.succeeded and (.copy_file_range_bcloneused_delta_bytes > 0)),
  chattr_immutable_protects_against_root: (.chattr_immutable.succeeded
      and (.chattr_immutable_blocks_root_write.succeeded | not)
      and (.chattr_immutable_blocks_root_unlink.succeeded | not)),
  hold_prevents_snapshot_destroy: (.destroy_held_snapshot.succeeded | not),
  snapshot_dir_read_only: (.write_into_snapshot_dir.succeeded | not),
  readonly_blocks_writes: ((.readonly_blocks_root_write.succeeded | not) and (.readonly_blocks_root_create.succeeded | not)),
  readonly_reversible_by_admin: .readonly_can_be_unset.succeeded,
  clone_in_safe: (.clone_survives_source_delete and .clone_replicates_via_send),
  seal_diff_quiet_after_reads: (.seal_diff_after_reads == ""),
  atime_on_dirties_written: (.seal_written_after_reads > 0),
  seal_written_quiet_with_atime_off: (.seal_written_after_reads_atime_off == 0),
  seal_check_sees_writes: (.seal_diff_after_write != "" and .seal_written_after_write > 0)
}}' <<<"$results")
echo "$results"
