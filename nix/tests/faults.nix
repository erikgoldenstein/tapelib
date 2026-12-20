# Phase 2A fault knobs on the laptop ── WireGuard ── nas simulation (the skeleton's topology).
#
#   part = "link": degraded link (netem: rate, delay, loss), WireGuard underlay cut mid-upload, card
#                  yanked mid-copy, agent kill -9 mid-upload, laptop clock two days ahead.
#   part = "nas":  power cut mid-upload, pool out of space, bit rot in an archived file
#                  (found by fixity, repaired from the seal snapshot), injected read errors (zinject).
#
# Every fault ends the same way: the carrier is sealed exactly once (no second ingest, nothing
# overwritten), and the archive passes `tapelib verify --all`, `b3sum -c` and `ascmhl-debug verify`.
{ pkgs, tapelib, ascmhl, cardImages, part }:

let
  pki = pkgs.runCommand "tapelib-test-pki" { nativeBuildInputs = [ tapelib ]; } ''
    mkdir -p $out
    tapelib pki init --dir $out --name test
    tapelib pki issue --dir $out --name nas --host nas --host 10.100.0.1 --out $out/server
    tapelib pki issue --dir $out --name laptop --role agent --out $out/laptop
    tapelib pki issue --dir $out --name me --role admin --out $out/admin
    chmod a+r $out/*
  '';
  wgKeys = pkgs.runCommand "wg-keys" { nativeBuildInputs = [ pkgs.wireguard-tools ]; } ''
    mkdir -p $out
    for h in nas laptop; do wg genkey > $out/$h.key; wg pubkey < $out/$h.key > $out/$h.pub; done
  '';
  wgPeer = host: ip: {
    publicKey = builtins.readFile "${wgKeys}/${host}.pub";
    allowedIPs = [ "${ip}/32" ];
  };
  # Cards large enough that a fault lands mid-upload on a shaped link: 3 × 8 MiB of distinct,
  # deterministic bytes each, own FAT volume serial (the carrier identity the agent resumes by).
  cards = pkgs.runCommand "fault-cards" { nativeBuildInputs = [ pkgs.dosfstools pkgs.mtools ]; } ''
    mkdir -p $out
    for n in 1 2 3 4 5 6; do
      d=tree$n/DCIM/100MEDIA
      mkdir -p $d
      for i in 1 2 3; do
        { seq $((n * 1000 + i)) 7 999999999 || true; } | head -c 8388608 > $d/C000$i.MP4
        touch -d "2024-05-0$n 10:0$i:00" $d/C000$i.MP4
      done
      mkfs.vfat -C -n CARD$n -i 2024000$n $out/card$n.img 32768 > /dev/null
      mcopy -m -s -i $out/card$n.img tree$n/* ::/
    done
  '';
  curl = "curl -sf --cacert ${pki}/ca.pem --cert ${pki}/admin.pem --key ${pki}/admin.key";

  common = ''
    import json

    def verify_finds_damage():
        # Damage makes verify exit 1 (cron/systemd see it); the report still goes to stdout.
        rc, out = nas.execute("tapelib verify --config /etc/tapelib/server.toml --all")
        assert rc == 1, (rc, out)
        return json.loads(out)

    def api(path):
        return json.loads(nas.succeed(f"${curl} https://10.100.0.1:7443{path}"))

    usb = [0]
    def plug(img):
        usb[0] += 1
        n = usb[0]
        laptop.send_monitor_command(f"drive_add 0 if=none,id=card{n},file={img},format=raw,readonly=on")
        laptop.send_monitor_command(f"device_add usb-storage,id=usb{n},drive=card{n},bus=xhci.0,removable=on")
        return n

    def unplug(n):
        laptop.send_monitor_command(f"device_del usb{n}")
        laptop.wait_until_succeeds(f"! lsblk -o SERIAL | grep -q card{n}", timeout=30)

    def card(n):
        return f"${cards}/card{n}.img"

    def sealed_count(n, timeout=300):
        nas.wait_until_succeeds(
            f"${curl} https://10.100.0.1:7443/v1/ingests | jq -e 'map(select(.state==\"sealed\")) | length == {n}'",
            timeout=timeout)

    def ingest_count():
        return len(api("/v1/ingests"))

    def uploading():
        # Some content is partly staged: the fault lands mid-upload.
        nas.wait_until_succeeds("find /srv/tapelib/staging/objects -name '*.part' -size +1M | grep -q .", timeout=120)

    def start_server():
        nas.succeed("systemctl start tapelib-server")
        nas.wait_for_open_port(7443, "10.100.0.1")

    def archive_checks():
        nas.succeed("systemctl stop tapelib-server")
        out = json.loads(nas.succeed("tapelib verify --config /etc/tapelib/server.toml --all"))
        assert out["failed"] == [], out
        nas.succeed("cd /srv/tapelib && b3sum -c fixity/hashlist.b3")
        for d in nas.succeed("ls -d /srv/tapelib/originals/ingests/*/").split():
            nas.succeed(f"ascmhl-debug verify {d}")
        nas.succeed("tapelib rebuild-catalog --root /srv/tapelib")
        start_server()

    start_all()
    nas.wait_for_unit("multi-user.target")
    nas.succeed("zpool create -O atime=off -O mountpoint=none tank /dev/vdb")
    nas.succeed("zfs create -o mountpoint=/srv/tapelib tank/tapelib && zfs create tank/tapelib/originals")
    # The journal never shares the pool's last bytes: a full pool fails uploads, not the record.
    nas.succeed("zfs create -o refreservation=64M tank/tapelib/journal")
    start_server()
    laptop.wait_for_unit("tapelib-agent.service")
    laptop.wait_until_succeeds("ping -c1 -W1 10.100.0.1", timeout=60)
  '';

  scripts.link = ''
    # The home link for the whole run: 8 Mbit/s, 20 ms, 1 % loss (WireGuard runs over eth1).
    laptop.succeed("tc qdisc add dev eth1 root netem rate 8mbit delay 20ms loss 1%")

    with subtest("degraded link: sealed"):
        n = plug(card(1))
        sealed_count(1)
        unplug(n)

    with subtest("WireGuard cut mid-upload: resumes the same ingest once the link is back"):
        n = plug(card(2))
        uploading()
        # The tunnel's underlay goes dark both ways (no netfilter involved on the laptop). Cut
        # the endpoint WireGuard actually uses: "nas" may resolve to IPv6, which an IPv4-only
        # cut leaves up.
        ep = laptop.succeed("wg show wg0 endpoints | cut -f2").strip()
        nas_ip = ep.rsplit(":", 1)[0].strip("[]")
        fam, plen = ("-6", 128) if ":" in nas_ip else ("-4", 32)
        cut = f"ip {fam} route {{}} blackhole {nas_ip}/{plen}"
        laptop.succeed(cut.format("add"))
        for t in ("iptables", "ip6tables"):
            nas.succeed(f"{t} -I INPUT -p udp --dport 51820 -j DROP")
        laptop.fail("ping -c1 -W2 10.100.0.1")
        laptop.wait_until_succeeds("journalctl -u tapelib-agent | grep -q 'retrying in'", timeout=180)
        assert len([i for i in api("/v1/ingests") if i["state"] == "sealed"]) == 1
        laptop.succeed(cut.format("del"))
        for t in ("iptables", "ip6tables"):
            nas.succeed(f"{t} -D INPUT -p udp --dport 51820 -j DROP")
        sealed_count(2, timeout=420)
        assert ingest_count() == 2, api("/v1/ingests")
        unplug(n)

    with subtest("card yanked mid-copy, put back: the same ingest continues"):
        n = plug(card(3))
        uploading()
        unplug(n)
        laptop.wait_until_succeeds("journalctl -u tapelib-agent | grep -q 'source removed\\|card3\\|FAILED'", timeout=180)
        assert len([i for i in api("/v1/ingests") if i["state"] == "sealed"]) == 2
        n = plug(card(3))
        sealed_count(3, timeout=420)
        assert ingest_count() == 3, api("/v1/ingests")
        unplug(n)

    with subtest("agent killed mid-upload: restarted by systemd, resumes"):
        n = plug(card(4))
        uploading()
        laptop.succeed("systemctl kill -s KILL tapelib-agent")
        sealed_count(4, timeout=420)
        assert ingest_count() == 4, api("/v1/ingests")
        unplug(n)

    with subtest("laptop clock two days ahead: still sealed"):
        laptop.succeed("date -s '+2 days'")
        n = plug("${cardImages}/1-asis.img")
        sealed_count(5)
        unplug(n)
        laptop.succeed("date -s '-2 days'")

    with subtest("archive intact"):
        archive_checks()
  '';

  scripts.nas = ''
    laptop.succeed("tc qdisc add dev eth1 root netem rate 16mbit delay 10ms")

    with subtest("power cut on the nas mid-upload: recovered, resumed, sealed once"):
        n = plug(card(5))
        uploading()
        nas.crash()
        nas.start()
        nas.wait_for_unit("multi-user.target")
        nas.succeed("zpool import -f tank")
        start_server()
        print(nas.succeed("journalctl -b -u tapelib-server | grep -i 'recover\\|resumed\\|torn' || true"))
        sealed_count(1, timeout=420)
        assert ingest_count() == 1, api("/v1/ingests")
        unplug(n)

    with subtest("pool out of space: the upload fails resumably, completes once there is room"):
        used = int(nas.succeed("zfs get -Hp -o value used tank/tapelib").strip())
        nas.succeed(f"zfs set quota={used + 12 * 1024 * 1024} tank/tapelib")
        n = plug(card(6))
        laptop.wait_until_succeeds("journalctl -u tapelib-agent | grep -q 'retrying in'", timeout=300)
        print(nas.succeed("journalctl -u tapelib-server | grep -i 'space\\|quota' | tail -5 || true"))
        assert len([i for i in api("/v1/ingests") if i["state"] == "sealed"]) == 1
        nas.succeed("zfs set quota=none tank/tapelib")
        sealed_count(2, timeout=420)
        assert ingest_count() == 2, api("/v1/ingests")
        unplug(n)

    with subtest("bit rot in an archived file: fixity finds it, repair from the seal snapshot"):
        nas.succeed("systemctl stop tapelib-server")
        content, rel = nas.succeed("head -n1 /srv/tapelib/fixity/hashlist.ids").strip().split("  ", 1)
        f = f"/srv/tapelib/{rel}"
        nas.succeed(f"chmod u+w {f} && printf '\\xff' | dd of={f} bs=1 seek=4096 conv=notrunc && chmod a-w {f}")
        out = verify_finds_damage()
        assert any(x[0] == content for x in out["failed"]), out
        ingest_dir = rel.split("/")[2]
        snap = nas.succeed(f"ls -d /srv/tapelib/originals/.zfs/snapshot/seal-*/ingests/{ingest_dir}").split()[0]
        good = snap + "/" + "/".join(rel.split("/")[3:])
        nas.succeed(f"tapelib repair --config /etc/tapelib/server.toml {content} --from {good}")
        out = json.loads(nas.succeed("tapelib verify --config /etc/tapelib/server.toml --all"))
        assert out["failed"] == [], out
        start_server()

    with subtest("read errors from the pool (zinject): surfaced as failures, never as good copies"):
        nas.succeed("systemctl stop tapelib-server")
        content, rel = nas.succeed("sed -n 2p /srv/tapelib/fixity/hashlist.ids").strip().split("  ", 1)
        nas.succeed("zfs set primarycache=metadata tank/tapelib/originals")
        nas.succeed(f"zinject -t data -e io -f 100 /srv/tapelib/{rel}")
        out = verify_finds_damage()
        print(out)
        assert any(x[0] == content for x in out["failed"]), out
        nas.succeed("zinject -c all")
        out = json.loads(nas.succeed("tapelib verify --config /etc/tapelib/server.toml --all"))
        assert out["failed"] == [], out
        nas.succeed("zfs inherit primarycache tank/tapelib/originals")
        start_server()

    with subtest("archive intact"):
        archive_checks()
  '';
in
pkgs.testers.runNixOSTest {
  name = "faults-${part}";

  nodes.nas = { lib, ... }: {
    imports = [ ../modules/server.nix ];
    boot.supportedFilesystems = [ "zfs" ];
    networking.hostId = "8425e349";
    virtualisation.emptyDiskImages = [ 1024 ];
    virtualisation.memorySize = 2048;
    networking.firewall.allowedUDPPorts = [ 51820 ];
    networking.wireguard.interfaces.wg0 = {
      ips = [ "10.100.0.1/24" ];
      listenPort = 51820;
      privateKeyFile = "${wgKeys}/nas.key";
      peers = [ (wgPeer "laptop" "10.100.0.2") ];
    };
    networking.firewall.interfaces.wg0.allowedTCPPorts = [ 7443 ];
    environment.systemPackages = [ ascmhl pkgs.b3sum pkgs.curl pkgs.iptables pkgs.jq ];
    services.tapelib-server = {
      enable = true;
      package = tapelib;
      settings = {
        listen = "10.100.0.1:7443";
        root = "/srv/tapelib";
        numcopies = 2;
        immutability = "zfs";
        location = { id = "nas"; device = "nas"; domain = "home"; max_age_days = 7; };
        tls = { ca = "${pki}/ca.pem"; cert = "${pki}/server.pem"; key = "${pki}/server.key"; };
        fixity = { interval_s = 0; };
      };
    };
    # Started by the test once the pool exists (and again after a power cut).
    systemd.services.tapelib-server.wantedBy = lib.mkForce [ ];
  };

  nodes.laptop = { ... }: {
    imports = [ ../modules/agent.nix ];
    virtualisation.memorySize = 1536;
    virtualisation.qemu.options = [ "-device qemu-xhci,id=xhci" ];
    environment.systemPackages = [ pkgs.iproute2 pkgs.iptables ];
    networking.wireguard.interfaces.wg0 = {
      ips = [ "10.100.0.2/24" ];
      privateKeyFile = "${wgKeys}/laptop.key";
      peers = [ ((wgPeer "nas" "10.100.0.1") // { endpoint = "nas:51820"; persistentKeepalive = 5; }) ];
    };
    services.tapelib-agent = {
      enable = true;
      package = tapelib;
      settings = {
        name = "laptop";
        state_dir = "/var/lib/tapelib-agent";
        numcopies = 2;
        server = { url = "https://10.100.0.1:7443"; ca = "${pki}/ca.pem"; cert = "${pki}/laptop.pem"; key = "${pki}/laptop.key"; };
        travel = [ ];
      };
    };
  };

  testScript = common + scripts.${part};
}
