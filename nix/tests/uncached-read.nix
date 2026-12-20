# NixOS VM test for spec S1.1 / FMEA T11: verification reads come from the medium.
# A file's blocks are overwritten underneath the filesystem (direct write to the block device)
# while its old content is still in the page cache: a normal read returns the stale cached
# bytes, `tapelib-io hash` must return the new bytes from the disk. On ext4 and vfat (cards).
{ pkgs, tapelibIo }:

pkgs.testers.runNixOSTest {
  name = "uncached-read";
  nodes.machine = { ... }: {
    environment.systemPackages = [ tapelibIo pkgs.b3sum pkgs.e2fsprogs pkgs.dosfstools ];
    virtualisation.emptyDiskImages = [ 64 64 ];
  };

  testScript = ''
    machine.wait_for_unit("multi-user.target")

    def prove(dev, mkfs, mnt):
        machine.succeed(f"{mkfs} {dev} && mkdir -p {mnt} && mount {dev} {mnt}")
        machine.succeed(f"head -c 1048576 /dev/urandom > {mnt}/clip.mp4 && sync")
        old = machine.succeed(f"b3sum --no-names {mnt}/clip.mp4").strip()
        # Physical location of the first block, in 512-byte units.
        frag = machine.succeed(f"filefrag -v -b512 {mnt}/clip.mp4")
        print(frag)
        line = [l for l in frag.splitlines() if l.strip().startswith("0:")][0]
        phys = int(line.split(":")[2].split("..")[0].strip())
        # Overwrite 4 KiB on the disk, bypassing every cache.
        machine.succeed(f"dd if=/dev/urandom of={dev} bs=512 seek={phys} count=8 oflag=direct conv=notrunc status=none")
        cached = machine.succeed(f"b3sum --no-names {mnt}/clip.mp4").strip()
        assert cached == old, "the page cache should still hold the old bytes"
        out = machine.succeed(f"tapelib-io hash {mnt}/clip.mp4")
        print(out)
        assert "Direct guaranteed" in out, out
        assert old not in out, "tapelib-io must see the bytes on the disk, not the cache"
        # After dropping caches, everyone sees the disk.
        machine.succeed("sync && echo 3 > /proc/sys/vm/drop_caches")
        fresh = machine.succeed(f"b3sum --no-names {mnt}/clip.mp4").strip()
        assert fresh in out, "tapelib-io's hash equals the disk content"
        machine.succeed(f"umount {mnt}")

    prove("/dev/vdb", "mkfs.ext4 -q", "/mnt/ext4")
    prove("/dev/vdc", "mkfs.vfat", "/mnt/vfat")

    # tmpfs: accepted, but reported as reduced.
    machine.succeed("mkdir -p /mnt/t && mount -t tmpfs none /mnt/t && echo x > /mnt/t/f")
    out = machine.succeed("tapelib-io hash /mnt/t/f")
    assert "reduced" in out, out
  '';
}
