# Layout assessment (docs/layout-assessment.md): the same originals in three layouts on ZFS,
# measured where the layout can matter.
#
#   per-ingest  originals/ingests/<time>_<id>/files/<card path>   (tapelib today)
#   flat        objects/<sha256>                                   (one directory, content-addressed)
#   sharded     objects/<h0h1>/<h2h3>/<sha256>                     (git-annex / OCFL hashed n-tuple style)
#
# Each layout is its own dataset, shared read-only by Samba. Measured: full SMB listing
# (smbclient) and a kernel cifs walk with cold client caches; "open the last card"; size of
# `zfs send -i` and length of `zfs diff` after one more ingest; a cold-cache fixity pass
# (`b3sum -c`, pool exported and imported before each run); space used. Results go to $out.
# Not a pass/fail test except for sanity checks: the numbers feed the assessment.
{ pkgs, ingests ? 300, filesPerIngest ? 100, fileSize ? 4096 }:

let
  gen = pkgs.writers.writePython3 "gen-layouts" { flakeIgnore = [ "E501" ]; } ''
    import hashlib
    import os
    import random
    import sys

    root, first, count, per, size = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5])
    for i in range(first, first + count):
        rnd = random.Random(i)
        ing = f"{root}/per/originals/ingests/2026{(i // 28) % 12 + 1:02d}{i % 28 + 1:02d}-120000_ING{i:06d}"
        os.makedirs(f"{ing}/files/DCIM/100_SYN", exist_ok=True)
        man = []
        for n in range(per):
            b = rnd.randbytes(size)
            h = hashlib.sha256(b).hexdigest()
            rel = f"files/DCIM/100_SYN/SYN_{n:04d}.MP4"
            for p in (f"{ing}/{rel}", f"{root}/flat/objects/{h}", f"{root}/sharded/objects/{h[:2]}/{h[2:4]}/{h}"):
                os.makedirs(os.path.dirname(p), exist_ok=True)
                with open(p, "wb") as f:
                    f.write(b)
            man.append(f'{{"path":"DCIM/100_SYN/SYN_{n:04d}.MP4","size":{size},"sha256":"{h}"}}')
        with open(f"{ing}/manifest.jsonl", "w") as f:
            f.write("\n".join(man) + "\n")
  '';
  bench = pkgs.writeShellScript "layout-bench" ''
    set -euo pipefail
    export PATH=${pkgs.lib.makeBinPath (with pkgs; [ coreutils findutils hyperfine samba b3sum zfs util-linux gnugrep jq gawk ])}:$PATH
    out=/tmp/bench; mkdir -p $out
    hf() { name=$1; shift; hyperfine --shell=default --style none --runs 5 --warmup 1 --export-json $out/$name.json "$@" >/dev/null; }
    hfc() { name=$1; prep=$2; shift 2; hyperfine --shell=default --style none --runs 3 --prepare "$prep" --export-json $out/$name.json "$@" >/dev/null; }
    last=$(ls /tank/per/originals/ingests | tail -1)
    for l in per flat sharded; do
      hf smb-list-$l "smbclient -N //localhost/$l -m SMB3 -c 'recurse; ls' >/dev/null"
      hfc cifs-walk-$l "sync; echo 3 > /proc/sys/vm/drop_caches; umount /mnt/$l 2>/dev/null || true; mount -t cifs //localhost/$l /mnt/$l -o guest,ro,vers=3.1.1,actimeo=0" "find /mnt/$l -type f | wc -l"
    done
    hf smb-open-card-per "smbclient -N //localhost/per -m SMB3 -c 'ls originals/ingests/$last/files/DCIM/100_SYN/*' >/dev/null"
    hf smb-open-card-flat "smbclient -N //localhost/flat -m SMB3 -c 'ls objects/*' >/dev/null"
    # Fixity with cold ARC: export + import the pool before each run; list in each layout's path order.
    # Nothing may hold the pool: unmount the cifs walks, stop Samba.
    umount /mnt/per /mnt/flat /mnt/sharded 2>/dev/null || true
    systemctl stop samba-smbd.service samba-nmbd.service samba-winbindd.service 2>/dev/null || true
    for l in per flat sharded; do
      hfc fixity-$l "cd /; zpool export tank && zpool import -d /dev tank" "cd /tank/$l && b3sum -c --quiet /root/$l.b3sum"
    done
    zfs get -Hp -o name,property,value used,logicalused,usedbydataset tank/per tank/flat tank/sharded > $out/space.tsv
    for f in $out/*.json; do jq -r --arg n "$(basename $f .json)" '.results[0].measurements | map(.time_wall_clock.value) | sort | [$n, (.[length/2|floor]*1000|round), (.[0]*1000|round), (.[-1]*1000|round)] | @tsv' $f; done > $out/summary.tsv
  '';
in
pkgs.testers.runNixOSTest {
  name = "layout-bench";
  nodes.nas = { ... }: {
    boot.supportedFilesystems = [ "zfs" "cifs" ];
    networking.hostId = "8425e349";
    virtualisation.emptyDiskImages = [ 4096 ];
    virtualisation.memorySize = 2048;
    virtualisation.cores = 2;
    environment.systemPackages = with pkgs; [ hyperfine samba cifs-utils b3sum jq ];
    services.samba = {
      enable = true;
      settings = {
        global = { "map to guest" = "Bad User"; "server min protocol" = "SMB3"; };
      } // pkgs.lib.genAttrs [ "per" "flat" "sharded" ] (l: {
        path = "/tank/${l}";
        "read only" = "yes";
        "guest ok" = "yes";
      });
    };
  };

  testScript = ''
    nas.wait_for_unit("multi-user.target")
    nas.succeed(
      "zpool create -O compression=off -O atime=off -O mountpoint=/tank tank /dev/vdb",
      "for l in per flat sharded; do zfs create tank/$l; mkdir -p /mnt/$l; done",
    )
    nas.succeed("${gen} /tank 0 ${toString ingests} ${toString filesPerIngest} ${toString fileSize}")
    for l in ["per", "flat", "sharded"]:
        nas.succeed(f"cd /tank/{l} && find . -type f ! -name manifest.jsonl -print0 | sort -z | xargs -0 b3sum > /root/{l}.b3sum")
    n = int(nas.succeed("wc -l < /root/flat.b3sum"))
    assert n == ${toString (ingests * filesPerIngest)}, n
    nas.systemctl("restart samba-smbd.service")
    nas.wait_for_unit("samba-smbd.service")
    nas.wait_until_succeeds("smbclient -N -L //localhost -m SMB3")

    # One more ingest (a sealed card): incremental send size and zfs diff per layout.
    nas.succeed("for l in per flat sharded; do zfs snapshot tank/$l@s0; done")
    nas.succeed("${gen} /tank ${toString ingests} 1 ${toString filesPerIngest} ${toString fileSize}")
    nas.succeed("for l in per flat sharded; do zfs snapshot tank/$l@s1; done")
    rows = []
    for l in ["per", "flat", "sharded"]:
        send = nas.succeed(f"zfs send -i @s0 tank/{l}@s1 | wc -c").strip()
        diff = nas.succeed(f"zfs diff tank/{l}@s0 tank/{l}@s1 | wc -l").strip()
        mod = nas.succeed(f"zfs diff tank/{l}@s0 tank/{l}@s1 | grep -c '^M' || true").strip()
        rows.append(f"{l}\t{send}\t{diff}\t{mod}")
    nas.succeed("printf 'layout\\tsend_i_bytes\\tdiff_lines\\tdirs_modified\\n%s\\n' '" + chr(10).join(rows) + "' > /tmp/incremental.tsv")

    nas.succeed("${bench}")
    nas.succeed("cp /tmp/incremental.tsv /tmp/bench/")
    print(nas.succeed("cat /tmp/bench/summary.tsv /tmp/bench/incremental.tsv /tmp/bench/space.tsv"))
    nas.copy_from_machine("/tmp/bench", "")
  '';
}
