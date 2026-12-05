# NixOS VM test for the Phase 0.8 ZFS probe: runs it on a throwaway pool, checks the facts it
# must report on any OpenZFS (EXDEV hardlinks, holds, read-only snapshots, readonly=on) and
# that it leaves nothing behind. Block cloning is reported, not asserted: that answer must come
# from the real pool.
{ pkgs, probeZfs }:

pkgs.testers.runNixOSTest {
  name = "probe-zfs";
  nodes.machine = { ... }: {
    boot.supportedFilesystems = [ "zfs" ];
    networking.hostId = "8425e349";
    environment.systemPackages = [ probeZfs pkgs.jq ];
    virtualisation.emptyDiskImages = [ 512 ];
    virtualisation.memorySize = 1536;
  };

  testScript = ''
    import json
    machine.wait_for_unit("multi-user.target")
    machine.succeed("zpool create -O mountpoint=/tank tank /dev/vdb")
    machine.succeed("zfs create tank/scratch && zfs create tank/footage")
    machine.succeed("echo keep > /tank/footage/untouched")

    machine.fail("probe-zfs --parent tank/nope")
    r = json.loads(machine.succeed("probe-zfs --parent tank/scratch"))
    print(json.dumps(r, indent=2))
    i = r["interpretation"]
    assert i["hardlinks_across_datasets_possible"] is False
    assert i["hold_prevents_snapshot_destroy"] is True
    assert i["snapshot_dir_read_only"] is True
    assert i["readonly_blocks_writes"] is True
    assert i["readonly_reversible_by_admin"] is True
    assert r["relative_symlink_resolves"] is True
    assert r["sealed_unchanged"] is True
    assert i["clone_in_safe"] is True, "D1 clone in"
    assert i["seal_check_sees_writes"] is True, "D5 seal check"
    assert i["seal_diff_quiet_after_reads"] is True, "D5: zfs diff must ignore reads"
    assert i["seal_written_quiet_with_atime_off"] is True, "D5: written@ is usable with atime=off"
    assert "zfs_version" in r["environment"]

    # Only its own dataset was created and it is gone again; the rest is untouched.
    machine.succeed("test \"$(zfs list -H -o name -r tank | sort | tr '\\n' ' ')\" = 'tank tank/footage tank/scratch '")
    machine.succeed("test \"$(cat /tank/footage/untouched)\" = keep")
    machine.succeed("test -z \"$(zfs list -H -t snapshot -o name)\"")
  '';
}
