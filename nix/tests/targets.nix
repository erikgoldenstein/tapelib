# Phase 2A/2C in the simulation: copies on targets without ZFS. nas (tapelib-server, local FS),
# smbnas (Samba share, its own verifier) and an offline USB disk plugged into the nas.
# Proves: a file copy counts only after the verifier on the target has re-hashed it (Inv. 3);
# a second machine in the house makes contents SafeToFormat, the offline disk (another failure
# domain) makes them Archived; Samba restarting and the USB disk being pulled mid-copy leave no
# copy that counts by mistake, and running the copy again completes it.
{ pkgs, tapelib }:

let
  pki = pkgs.runCommand "tapelib-targets-pki" { nativeBuildInputs = [ tapelib ]; } ''
    mkdir -p $out
    tapelib pki init --dir $out --name test
    tapelib pki issue --dir $out --name nas --host nas --out $out/server
    tapelib pki issue --dir $out --name me --role admin --out $out/admin
    tapelib pki issue --dir $out --name smbnas --role verifier --out $out/smbnas
    tapelib pki issue --dir $out --name offline-1 --role verifier --out $out/offline
    chmod a+r $out/*
  '';
  curl = "curl -sf --cacert ${pki}/ca.pem --cert ${pki}/admin.pem --key ${pki}/admin.key";
  verifier = cert: tree: location:
    "tapelib-verifier --tree ${tree} --location ${location} --server https://nas:7443"
    + " --ca ${pki}/ca.pem --cert ${pki}/${cert}.pem --key ${pki}/${cert}.key";
in
pkgs.testers.runNixOSTest {
  name = "targets";

  nodes.nas = { lib, ... }: {
    imports = [ ../modules/server.nix ];
    virtualisation.memorySize = 1536;
    virtualisation.diskSize = 2048;
    virtualisation.qemu.options = [ "-device qemu-xhci,id=xhci" ];
    boot.supportedFilesystems = [ "cifs" ];
    networking.firewall.allowedTCPPorts = [ 7443 ];
    environment.systemPackages = [ pkgs.curl pkgs.jq pkgs.cifs-utils pkgs.e2fsprogs pkgs.iproute2 ];
    services.tapelib-server = {
      enable = true;
      package = tapelib;
      settings = {
        listen = "0.0.0.0:7443";
        root = "/srv/tapelib";
        numcopies = 2;
        immutability = "none";
        location = { id = "nas"; device = "nas"; domain = "home"; max_age_days = 7; };
        locations = [
          { id = "smbnas"; device = "smbnas"; domain = "home"; max_age_days = 7; store = "smb"; }
          { id = "offline-1"; device = "usb-1"; domain = "offsite"; max_age_days = 90; store = "offline"; }
        ];
        tls = { ca = "${pki}/ca.pem"; cert = "${pki}/server.pem"; key = "${pki}/server.key"; };
        fixity = { interval_s = 0; };
      };
    };
    systemd.services.tapelib-server.wantedBy = lib.mkForce [ ];
  };

  nodes.smbnas = { ... }: {
    virtualisation.memorySize = 1024;
    environment.systemPackages = [ tapelib ];
    users.users.tapelib = { isSystemUser = true; group = "tapelib"; };
    users.groups.tapelib = { };
    services.samba = {
      enable = true;
      openFirewall = true;
      settings = {
        global = { "map to guest" = "Bad User"; "server min protocol" = "SMB3"; };
        archive = {
          path = "/srv/share";
          "read only" = "no";
          "guest ok" = "yes";
          "force user" = "tapelib";
        };
      };
    };
    systemd.tmpfiles.rules = [ "d /srv/share 0755 tapelib tapelib -" ];
  };

  testScript = ''
    import json, os

    def levels():
        m = nas.succeed("${curl} https://nas:7443/v1/metrics")
        return {l.split('"')[1]: float(l.split()[-1]) for l in m.splitlines() if l.startswith("tapelib_contents_by_level")}

    def replicate_in_background(to):
        nas.succeed("systemctl reset-failed rep.service 2>/dev/null || true")
        nas.succeed(f"systemd-run --unit=rep --remain-after-exit tapelib replicate --root /srv/tapelib --to {to}")

    def replicate_result():
        nas.wait_until_succeeds("[ $(systemctl show rep -p SubState --value) = exited ] || [ $(systemctl show rep -p SubState --value) = failed ]", timeout=300)
        r = nas.succeed("systemctl show rep -p ExecMainStatus --value").strip()
        nas.succeed("systemctl stop rep; systemctl reset-failed rep 2>/dev/null || true")
        return r

    usb = [0]
    img = os.path.join(os.environ.get("TMPDIR", "/tmp"), "usb-1.img")
    with open(img, "wb") as f:
        f.truncate(512 * 1024 * 1024)

    def plug():
        usb[0] += 1
        n = usb[0]
        # A slow disk (4 MiB/s writes), so the pull lands mid-copy.
        nas.send_monitor_command(f"drive_add 0 if=none,id=usbd{n},file={img},format=raw,bps_wr=4194304")
        nas.send_monitor_command(f"device_add usb-storage,id=usb{n},drive=usbd{n},bus=xhci.0,removable=on,serial=usbdisk{n}")
        nas.wait_until_succeeds(f"lsblk -o SERIAL | grep -q usbdisk{n}", timeout=30)
        return n, "/dev/" + nas.succeed(f"lsblk -ndo NAME,SERIAL | grep usbdisk{n} | cut -d' ' -f1").strip()

    def unplug(n):
        nas.send_monitor_command(f"device_del usb{n}")
        nas.wait_until_succeeds(f"! lsblk -o SERIAL | grep -q usbdisk{n}", timeout=30)

    start_all()
    nas.wait_for_unit("multi-user.target")
    smbnas.wait_for_unit("samba-smbd.service")

    with subtest("import at home: one copy, Ingested"):
        nas.succeed("mkdir -p /data/2019 && for i in 1 2 3; do head -c 33554432 /dev/urandom > /data/2019/clip$i.mov; done")
        nas.succeed("tapelib import run --config /etc/tapelib/server.toml --label old-drive --assume-read-only /data")
        nas.succeed("systemctl start tapelib-server")
        nas.wait_for_open_port(7443)
        lv = levels()
        assert lv["Ingested"] == 3 and lv["SafeToFormat"] == 0 and lv["Archived"] == 0, lv

    with subtest("Samba restarts mid-copy: nothing counts until a rerun completes and the verifier agrees"):
        nas.succeed("mkdir -p /mnt/smb && mount -t cifs //smbnas/archive /mnt/smb -o guest,vers=3.1.1")
        # 40 Mbit/s towards the share, so the restart lands mid-copy.
        nas.succeed("tc qdisc add dev eth1 root netem rate 40mbit")
        replicate_in_background("/mnt/smb/tapelib")
        smbnas.wait_until_succeeds("find /srv/share/tapelib -name '.*.part' -size +1M | grep -q .", timeout=120)
        smbnas.succeed("systemctl restart samba-smbd.service")
        print("replicate across the restart exited", replicate_result())
        lv = levels()
        assert lv["SafeToFormat"] == 0, lv
        nas.succeed("tc qdisc del dev eth1 root")
        out = json.loads(nas.succeed("tapelib replicate --root /srv/tapelib --to /mnt/smb/tapelib"))
        print(out)
        smbnas.succeed("! find /srv/share/tapelib -name '.*.part' | grep -q .")
        # The verifier runs on the machine that holds the disk, reading it directly.
        smbnas.succeed("${verifier "smbnas" "/srv/share/tapelib" "smbnas"}")
        lv = levels()
        assert lv["SafeToFormat"] == 3 and lv["Archived"] == 0, lv

    with subtest("offline USB disk pulled mid-copy: plugged back, the copy completes, Archived after verify"):
        n, dev = plug()
        nas.succeed(f"mkfs.ext4 -q -L offline-1 {dev} && mkdir -p /mnt/usb && mount {dev} /mnt/usb")
        replicate_in_background("/mnt/usb/tapelib")
        nas.wait_until_succeeds("find /mnt/usb/tapelib -name '.*.part' -size +1M | grep -q .", timeout=120)
        unplug(n)
        r = replicate_result()
        assert r != "0", "a copy to a pulled disk must not report success"
        nas.succeed("umount -l /mnt/usb")
        assert levels()["Archived"] == 0
        n, dev = plug()
        nas.succeed(f"e2fsck -fy {dev} || [ $? -le 1 ]")
        nas.succeed(f"mount {dev} /mnt/usb")
        out = json.loads(nas.succeed("tapelib replicate --root /srv/tapelib --to /mnt/usb/tapelib"))
        print(out)
        nas.succeed("! find /mnt/usb/tapelib -name '.*.part' | grep -q .")
        nas.succeed("sync && echo 3 > /proc/sys/vm/drop_caches")
        nas.succeed("${verifier "offline" "/mnt/usb/tapelib" "offline-1"}")
        lv = levels()
        assert lv["Archived"] == 3, lv
        nas.succeed("umount /mnt/usb")
        unplug(n)

    with subtest("a damaged file on the offline disk is reported, and the level drops"):
        n, dev = plug()
        nas.succeed(f"mount {dev} /mnt/usb")
        f = nas.succeed("find /mnt/usb/tapelib/originals -name clip2.mov").strip()
        nas.succeed(f"chmod u+w {f} && printf 'X' | dd of={f} bs=1 seek=5000 conv=notrunc")
        nas.succeed("sync && echo 3 > /proc/sys/vm/drop_caches")
        nas.fail("${verifier "offline" "/mnt/usb/tapelib" "offline-1"}")
        lv = levels()
        assert lv["Archived"] == 2 and lv["SafeToFormat"] == 1, lv

    with subtest("the verifier certificate of one target cannot report for another"):
        smbnas.fail("${verifier "smbnas" "/srv/share/tapelib" "offline-1"}")
  '';
}
