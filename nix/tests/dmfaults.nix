# Phase 2A fault knobs at the block layer (device-mapper), on one machine:
# - dm-error under the card: one file's sectors fail to read mid-ingest;
# - dm-flakey drop_writes under staging/archive: the disk acknowledges writes it never keeps
#   (a lying disk or controller cache);
# - dm-error under a sealed file in the archive.
# Proves: nothing is sealed that was not read back from the device itself (uncached), an
# unreadable source is never archived as good, read errors at home are reported as failures,
# and once the device is healthy a rerun completes the same work exactly once.
{ pkgs, tapelib }:

pkgs.testers.runNixOSTest {
  name = "dmfaults";

  nodes.nas = { ... }: {
    virtualisation.memorySize = 1536;
    virtualisation.emptyDiskImages = [ 768 256 ];
    environment.systemPackages = [ tapelib pkgs.b3sum pkgs.e2fsprogs pkgs.lvm2 pkgs.jq ];
    environment.etc."tapelib/server.toml".text = ''
      listen = "127.0.0.1:7443"
      root = "/srv/tapelib"
      numcopies = 2
      immutability = "none"
      [location]
      id = "nas"
      device = "nas"
      domain = "home"
      max_age_days = 7
      [fixity]
      interval_s = 0
      # Only the CLI runs here (import, verify); it never loads the certificates.
      [tls]
      ca = "/etc/tapelib/unused"
      cert = "/etc/tapelib/unused"
      key = "/etc/tapelib/unused"
    '';
  };

  testScript = ''
    import json

    def sectors(dev):
        return int(nas.succeed(f"blockdev --getsz {dev}").strip())

    def table(name, lines):
        nas.succeed(f"dmsetup suspend {name}")
        nas.succeed(f"printf '%s\\n' {' '.join(repr(l) for l in lines)} | dmsetup load {name}")
        nas.succeed(f"dmsetup resume {name}")

    def healthy(name, dev):
        table(name, [f"0 {sectors(dev)} linear {dev} 0"])

    def failing(name, dev, start, length):
        n = sectors(dev)
        table(name, [
            f"0 {start} linear {dev} 0",
            f"{start} {length} error",
            f"{start + length} {n - start - length} linear {dev} {start + length}",
        ])

    def extent(path):
        # First extent of a file, in 512-byte sectors of its filesystem's device.
        line = [l for l in nas.succeed(f"filefrag -v -b512 {path}").splitlines() if l.strip()[:1].isdigit()][0]
        f = line.replace("..", " ").replace(":", " ").split()
        return int(f[3]), int(f[4]) - int(f[3]) + 1

    def drop_caches():
        nas.succeed("sync; echo 3 > /proc/sys/vm/drop_caches")

    def imports_sealed():
        return int(nas.succeed("find /srv/tapelib/originals -name SEALED 2>/dev/null | wc -l").strip())

    def verify_ok():
        out = json.loads(nas.succeed("tapelib verify --config /etc/tapelib/server.toml --all"))
        assert out["failed"] == [], out
        nas.succeed("cd /srv/tapelib && b3sum -c fixity/hashlist.b3")

    def run_import(src, label):
        return nas.execute(f"tapelib import run --config /etc/tapelib/server.toml --label {label} --assume-read-only {src}")

    nas.wait_for_unit("multi-user.target")
    for name, dev in (("arch", "/dev/vdb"), ("card", "/dev/vdc")):
        nas.succeed(f"dmsetup create {name} --table '0 {sectors(dev)} linear {dev} 0'")
    nas.succeed("mkfs.ext4 -q /dev/mapper/arch && mkdir -p /srv/tapelib && mount /dev/mapper/arch /srv/tapelib")
    nas.succeed("mkfs.ext4 -q /dev/mapper/card && mkdir -p /card && mount /dev/mapper/card /card")
    nas.succeed("mkdir -p /card/DCIM && for i in 1 2 3; do head -c 16777216 /dev/urandom > /card/DCIM/clip$i.mov; done")
    nas.succeed("b3sum /card/DCIM/* > /root/card.b3 && mount -o remount,ro /card")

    with subtest("card: one file's sectors fail to read: named as unreadable, never archived, card not safe"):
        start, length = extent("/card/DCIM/clip2.mov")
        failing("card", "/dev/vdc", start + length // 2, 64)
        drop_caches()
        rc, out = run_import("/card", "card-a")
        assert rc == 0, out
        r = json.loads(out)
        assert len(r["unreadable"]) == 1 and r["unreadable"][0].startswith("DCIM/clip2.mov: Input/output error"), r
        assert r["new_files"] == 2 and r["level"] == "None", r
        bad = nas.succeed("grep clip2 /root/card.b3 | cut -d' ' -f1").strip()
        nas.fail(f"grep -q '^{bad} ' /srv/tapelib/fixity/hashlist.b3")
        verify_ok()

    with subtest("card healthy again: the rerun adds only the missing file; every byte checks"):
        healthy("card", "/dev/vdc")
        drop_caches()
        rc, out = run_import("/card", "card-a")
        assert rc == 0, out
        r = json.loads(out)
        assert r["unreadable"] == [] and r["new_files"] == 1 and r["already_archived_files"] == 2, r
        verify_ok()
        # The archive holds exactly the card's bytes.
        for l in nas.succeed("cat /root/card.b3").splitlines():
            h = l.split()[0]
            nas.succeed(f"grep -q '^{h} ' /srv/tapelib/fixity/hashlist.b3")

    with subtest("the archive disk drops writes: the seal reads back and refuses"):
        nas.succeed("mkdir -p /data2 && for i in 1 2; do head -c 8388608 /dev/urandom > /data2/take$i.mov; done")
        n = sectors("/dev/vdb")
        sealed_before = imports_sealed()
        table("arch", [f"0 {n} flakey /dev/vdb 0 0 3600 1 drop_writes"])
        rc, out = run_import("/data2", "drive-b")
        print(rc, out)
        assert rc != 0, "a copy the disk never kept must not be sealed"
        assert imports_sealed() == sealed_before

    with subtest("healthy, fsck'd and remounted: the rerun completes once; the archive checks"):
        healthy("arch", "/dev/vdb")
        nas.succeed("umount /srv/tapelib")
        nas.succeed("e2fsck -fy /dev/mapper/arch || [ $? -le 1 ]")
        nas.succeed("mount /dev/mapper/arch /srv/tapelib")
        rc, out = run_import("/data2", "drive-b")
        assert rc == 0, out
        assert imports_sealed() == sealed_before + 1
        verify_ok()
        nas.succeed("tapelib rebuild-catalog --root /srv/tapelib")

    with subtest("read errors under a sealed file: reported as failed, never as good"):
        f = nas.succeed("find /srv/tapelib/originals -name take1.mov").strip()
        rel = f.removeprefix("/srv/tapelib/")
        content = nas.succeed(f"grep -F '{rel}' /srv/tapelib/fixity/hashlist.ids | cut -d' ' -f1").strip()
        start, length = extent(f)
        failing("arch", "/dev/vdb", start + length // 2, 64)
        drop_caches()
        rc, out = nas.execute("tapelib verify --config /etc/tapelib/server.toml --all")
        assert rc == 1, (rc, out)
        out = json.loads(out)
        assert [x[0] for x in out["failed"]] == [content], out
        healthy("arch", "/dev/vdb")
        drop_caches()
        verify_ok()
  '';
}
