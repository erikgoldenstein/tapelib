# J2 in the simulation: ingest on the go. laptop (tapelib-agent CLI; travel stores on the laptop
# disk and in a gocryptfs vault on a hot-plugged USB SSD) and nas (tapelib-server, unreachable
# until the laptop comes home). Proves: without the SSD a card is Ingested, never TravelSafe;
# the SSD pulled mid-ingest gives no TravelSafe and leaves both stores consistent; plugged back,
# the same card becomes TravelSafe; at home the travel ingests go home once, the travel copies
# count as verified copies, and they are removed only after home reports SafeToFormat.
{ pkgs, tapelib }:

let
  pki = pkgs.runCommand "tapelib-travel-pki" { nativeBuildInputs = [ tapelib ]; } ''
    mkdir -p $out
    tape pki init --dir $out --name test
    tape pki issue --dir $out --name nas --host nas --out $out/server
    tape pki issue --dir $out --name laptop --role agent --out $out/laptop
    tape pki issue --dir $out --name replica --role verifier --out $out/replica
    tape pki issue --dir $out --name me --role admin --out $out/admin
    chmod a+r $out/*
  '';
  curl = "curl -sf --cacert ${pki}/ca.pem --cert ${pki}/admin.pem --key ${pki}/admin.key";
  travelLocations = [
    { id = "laptop/disk"; device = "laptop"; domain = "travel"; max_age_days = 30; store = "travel"; }
    { id = "laptop/ssd"; device = "ssd-1"; domain = "travel"; max_age_days = 30; store = "travel"; }
    { id = "replica"; device = "replica"; domain = "offsite"; max_age_days = 30; store = "replica"; }
  ];
in
pkgs.testers.runNixOSTest {
  name = "travel";

  nodes.nas = { lib, ... }: {
    imports = [ ../modules/server.nix ];
    virtualisation.memorySize = 1024;
    networking.firewall.allowedTCPPorts = [ 7443 ];
    environment.systemPackages = [ pkgs.curl pkgs.jq ];
    # The module never creates the archive root (on a real nas it is a dataset that must be
    # mounted); here it is a plain directory.
    systemd.tmpfiles.rules = [ "d /srv/tapelib 0755 root root -" ];
    services.tapelib-server = {
      enable = true;
      package = tapelib;
      settings = {
        listen = "0.0.0.0:7443";
        root = "/srv/tapelib";
        numcopies = 2;
        immutability = "none";
        location = { id = "nas"; device = "nas"; domain = "home"; max_age_days = 7; };
        locations = travelLocations;
        tls = { ca = "${pki}/ca.pem"; cert = "${pki}/server.pem"; key = "${pki}/server.key"; };
        fixity = { interval_s = 0; };
      };
    };
  };

  nodes.laptop = { ... }: {
    virtualisation.memorySize = 1536;
    virtualisation.qemu.options = [ "-device qemu-xhci,id=xhci" ];
    boot.kernelModules = [ "fuse" ];
    environment.systemPackages = [ tapelib pkgs.gocryptfs pkgs.e2fsprogs pkgs.b3sum ];
    environment.etc."tapelib/agent.toml".text = ''
      name = "laptop"
      state_dir = "/var/lib/tapelib-agent"
      numcopies = 2
      [server]
      url = "https://nas:7443"
      ca = "${pki}/ca.pem"
      cert = "${pki}/laptop.pem"
      key = "${pki}/laptop.key"
      [[travel]]
      id = "laptop/disk"
      device = "laptop"
      root = "/var/lib/tapelib-travel"
      encryption = "none"
      [[travel]]
      id = "laptop/ssd"
      device = "ssd-1"
      root = "/mnt/vault/tapelib"
      encryption = "gocryptfs"
    '';
    environment.etc."tapelib/vault.pass".text = "correct horse battery staple";
  };

  testScript = ''
    import json, os

    agent = "tapelib-agent --config /etc/tapelib/agent.toml"
    stores = {"laptop/disk": "/var/lib/tapelib-travel", "laptop/ssd": "/mnt/vault/tapelib"}

    def levels():
        m = nas.succeed("${curl} https://nas:7443/v1/metrics")
        return {l.split('"')[1]: float(l.split()[-1]) for l in m.splitlines() if l.startswith("tapelib_contents_by_level")}

    usb = [0]
    img = os.path.join(os.environ.get("TMPDIR", "/tmp"), "ssd-1.img")
    with open(img, "wb") as f:
        f.truncate(384 * 1024 * 1024)

    def plug():
        usb[0] += 1
        n = usb[0]
        # A slow SSD (4 MiB/s writes), so the pull lands mid-ingest.
        laptop.send_monitor_command(f"drive_add 0 if=none,id=ssdd{n},file={img},format=raw,bps_wr=4194304")
        laptop.send_monitor_command(f"device_add usb-storage,id=usb{n},drive=ssdd{n},bus=xhci.0,removable=on,serial=ssd{n}")
        laptop.wait_until_succeeds(f"lsblk -o SERIAL | grep -q ssd{n}", timeout=30)
        return n, "/dev/" + laptop.succeed(f"lsblk -ndo NAME,SERIAL | grep ssd{n} | cut -d' ' -f1").strip()

    def unplug(n):
        laptop.send_monitor_command(f"device_del usb{n}")
        laptop.wait_until_succeeds(f"! lsblk -o SERIAL | grep -q ssd{n}", timeout=30)

    def open_vault(dev):
        laptop.succeed(f"e2fsck -fy {dev} || [ $? -le 1 ]")
        laptop.succeed(f"mkdir -p /mnt/ssd /mnt/vault && mount {dev} /mnt/ssd")
        laptop.succeed("gocryptfs -q -passfile /etc/tapelib/vault.pass /mnt/ssd/vault /mnt/vault")

    def card(name, n):
        laptop.succeed(f"mkdir -p /srv/{name}/DCIM && for i in $(seq {n}); do head -c 12582912 /dev/urandom > /srv/{name}/DCIM/{name}_$i.mov; done")
        laptop.succeed(f"b3sum /srv/{name}/DCIM/* | cut -d' ' -f1 > /root/{name}.b3")
        laptop.succeed(f"mkdir -p /media/{name} && mount --bind /srv/{name} /media/{name} && mount -o remount,bind,ro /media/{name}")
        return f"/media/{name}"

    def ingest(path):
        return json.loads(laptop.succeed(f"{agent} ingest {path}"))

    def store_holds(store, name):
        # Every byte of the card is in the store's hash list, and the store checks.
        root = stores[store]
        laptop.succeed(f"cd {root} && b3sum -c fixity/hashlist.b3")
        for h in laptop.succeed(f"cat /root/{name}.b3").split():
            laptop.succeed(f"grep -q '^{h} ' {root}/fixity/hashlist.b3")

    def open_ingests(store):
        root = stores[store]
        out = laptop.succeed(f"for d in {root}/originals/ingests/*/; do [ -f $d/SEALED ] || echo $d; done 2>/dev/null; ls {root}/staging/objects 2>/dev/null | grep -c . || true")
        return out

    start_all()
    nas.wait_for_open_port(7443)
    laptop.wait_for_unit("multi-user.target")

    with subtest("away from home, SSD not plugged in: one copy, Ingested, never TravelSafe"):
        laptop.succeed("ip link set eth1 down")
        assert json.loads(laptop.succeed(f"{agent} status"))["home_reachable"] is False
        o = ingest(card("a", 2))
        print(o)
        assert o["mode"] == "travel" and o["level"] == "Ingested", o
        assert o["sealed_at"] == ["laptop/disk"], o
        assert any(p.startswith("laptop/ssd") for p in o["problems"]), o
        store_holds("laptop/disk", "a")

    with subtest("SSD vault set up and plugged in: the same card becomes TravelSafe"):
        n, dev = plug()
        laptop.succeed(f"mkfs.ext4 -q -L ssd-1 {dev} && mkdir -p /mnt/ssd && mount {dev} /mnt/ssd")
        laptop.succeed("mkdir /mnt/ssd/vault && gocryptfs -q -init -passfile /etc/tapelib/vault.pass /mnt/ssd/vault")
        laptop.succeed("umount /mnt/ssd")
        open_vault(dev)
        o = ingest("/media/a")
        print(o)
        assert o["level"] == "TravelSafe" and sorted(o["sealed_at"]) == ["laptop/disk", "laptop/ssd"], o
        store_holds("laptop/ssd", "a")
        # Ciphertext only on the SSD itself.
        laptop.fail("grep -rqa DCIM /mnt/ssd/vault")

    with subtest("SSD pulled mid-ingest: not TravelSafe; plugged back, the card becomes TravelSafe"):
        b = card("b", 3)
        laptop.succeed(f"systemd-run --unit=ing --remain-after-exit {agent} ingest {b}")
        laptop.wait_until_succeeds("find /mnt/vault/tapelib/staging -name '*.part' -size +1M | grep -q .", timeout=120)
        unplug(n)
        laptop.wait_until_succeeds("[ $(systemctl show ing -p SubState --value) = exited ] || [ $(systemctl show ing -p SubState --value) = failed ]", timeout=300)
        ing_log = laptop.succeed("journalctl -u ing -o cat")
        print(ing_log)
        assert '"TravelSafe"' not in ing_log, "no TravelSafe with the SSD gone"
        laptop.succeed("systemctl stop ing; systemctl reset-failed ing 2>/dev/null || true")
        laptop.succeed("umount -l /mnt/vault; umount -l /mnt/ssd")
        n, dev = plug()
        open_vault(dev)
        o = ingest(b)
        print(o)
        assert o["level"] == "TravelSafe" and sorted(o["sealed_at"]) == ["laptop/disk", "laptop/ssd"], o
        for s in stores:
            store_holds(s, "b")
        left = {s: open_ingests(s).strip() for s in stores}
        assert all(v == "0" for v in left.values()), f"nothing left behind by the cut-short ingest: {left}"

    with subtest("home again: travel ingests go home once; reclaimed only after SafeToFormat"):
        laptop.succeed("ip link set eth1 up")
        laptop.wait_until_succeeds(f"{agent} status | grep -q '\"home_reachable\": true'", timeout=60)
        before = levels()
        assert sum(before.values()) == 0, before
        # Not sent yet: nothing may be removed.
        assert json.loads(laptop.succeed(f"{agent} reclaim")) == []
        sent = json.loads(laptop.succeed(f"{agent} sync"))
        print("sent", sent)
        assert len(sent) == 2, "card a and card b, once each, whatever the travel ingests were"
        assert json.loads(laptop.succeed(f"{agent} sync")) == [], "a second sync sends nothing"
        lv = levels()
        assert lv["SafeToFormat"] == 5, lv
        # Without a verified replica, reclaiming both travel stores would leave only 1 copy on nas.
        # Reclaim may remove laptop/disk (leaving nas + laptop/ssd = SafeToFormat), but must keep
        # laptop/ssd until another independent verified copy exists.
        gone = json.loads(laptop.succeed(f"{agent} reclaim"))
        print("reclaimed without replica", gone)
        assert gone and all(x.startswith("laptop/disk:") for x in gone), gone
        assert laptop.succeed("find /var/lib/tapelib-travel/originals -type f -name '*.mov' | wc -l").strip() == "0"
        assert laptop.succeed("find /mnt/vault/tapelib/originals -type f -name '*.mov' | wc -l").strip() == "5"
        assert levels()["SafeToFormat"] == 5, levels()
        # Once a replica copy is replicated and independently verified, laptop/ssd is also reclaimed.
        nas.succeed("tape replicate --root /srv/tapelib --to /srv/replica")
        nas.succeed("tapelib-verifier --tree /srv/replica --location replica --server https://nas:7443 --ca ${pki}/ca.pem --cert ${pki}/replica.pem --key ${pki}/replica.key")
        assert levels()["Archived"] == 5, levels()
        gone2 = json.loads(laptop.succeed(f"{agent} reclaim"))
        print("reclaimed after replica", gone2)
        assert gone2 and all(x.startswith("laptop/ssd:") for x in gone2), gone2
        for s, root in stores.items():
            left = laptop.succeed(f"find {root}/originals -type f -name '*.mov' | wc -l").strip()
            assert left == "0", (s, left)
        # Home holds every byte of both cards.
        for name in ("a", "b"):
            for h in laptop.succeed(f"cat /root/{name}.b3").split():
                nas.succeed(f"grep -q '^{h} ' /srv/tapelib/fixity/hashlist.b3")
  '';
}
