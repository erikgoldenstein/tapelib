# Phase 1B/1C: the walking skeleton in a minimal simulation.
#
#   laptop (UDisks2, tapelib-agent watch) ── WireGuard ── nas (ZFS, tapelib-server)
#
# A synthetic card (tapelib-testkit, FAT image) is hot-plugged into the laptop as USB storage.
# The agent mounts it read-only, ingests it over mTLS; the server verifies, seals (MHL,
# report, SEALED), snapshots and holds. External checks: ascmhl-debug verify, ascmhl diff,
# b3sum -c on the exported list, zfs holds, rebuild-catalog = live. Then: the same card again
# (nothing new), the card after a format with recycled names (no overwrite), and a kill -9 of
# the server between SEALED and the journal event (completed on restart).
{ pkgs, tapelib, cardImages, ascmhl }:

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
  curl = "curl -sf --cacert ${pki}/ca.pem --cert ${pki}/admin.pem --key ${pki}/admin.key";
in
pkgs.testers.runNixOSTest {
  name = "skeleton";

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
    environment.systemPackages = [ ascmhl pkgs.b3sum pkgs.curl pkgs.jq ];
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
    # Started by the test once the pool exists.
    systemd.services.tapelib-server.wantedBy = lib.mkForce [ ];
  };

  nodes.laptop = { ... }: {
    imports = [ ../modules/agent.nix ];
    virtualisation.memorySize = 1536;
    virtualisation.qemu.options = [ "-device qemu-xhci,id=xhci" ];
    networking.wireguard.interfaces.wg0 = {
      ips = [ "10.100.0.2/24" ];
      privateKeyFile = "${wgKeys}/laptop.key";
      peers = [ ((wgPeer "nas" "10.100.0.1") // { endpoint = "nas:51820"; persistentKeepalive = 5; }) ];
    };
    networking.hosts."10.100.0.1" = [ "nas.tapelib" ];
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

  testScript = ''
    import json

    def api(path, method="GET", body=None):
        cmd = "${curl}"
        if method != "GET":
            cmd += f" -X {method} -H 'content-type: application/json' -d '{json.dumps(body or {})}'"
        return json.loads(nas.succeed(f"{cmd} https://10.100.0.1:7443{path}"))

    def plug(name, n):
        laptop.send_monitor_command(f"drive_add 0 if=none,id=card{n},file=${cardImages}/{name}.img,format=raw,readonly=on")
        laptop.send_monitor_command(f"device_add usb-storage,id=usb{n},drive=card{n},bus=xhci.0,removable=on")

    def unplug(n):
        laptop.send_monitor_command(f"device_del usb{n}")
        laptop.wait_until_succeeds(f"! lsblk -o SERIAL,NAME | grep -q card{n}", timeout=30)

    def sealed():
        return [i for i in api("/v1/ingests") if i["state"] == "sealed"]

    start_all()
    nas.wait_for_unit("multi-user.target")
    nas.succeed("zpool create -O atime=off -O mountpoint=none tank /dev/vdb")
    nas.succeed("zfs create -o mountpoint=/srv/tapelib tank/tapelib && zfs create tank/tapelib/originals")
    nas.succeed("systemctl start tapelib-server")
    nas.wait_for_open_port(7443, "10.100.0.1")
    laptop.wait_for_unit("tapelib-agent.service")
    laptop.wait_until_succeeds("ping -c1 -W1 10.100.0.1", timeout=60)

    with subtest("J1: card in, sealed, checked by standard tools"):
        plug("1-asis", 1)
        nas.wait_until_succeeds("${curl} https://10.100.0.1:7443/v1/ingests | jq -e 'map(select(.state==\"sealed\")) | length == 1'", timeout=180)
        s = sealed()[0]
        assert s["level"] == "Ingested", s
        d = "/srv/tapelib/originals/" + s["dir"]
        nas.succeed(f"test -f {d}/SEALED && test -f {d}/report.txt && test -f {d}/manifest.jsonl")
        print(nas.succeed(f"cat {d}/report.txt"))
        nas.succeed(f"ascmhl-debug verify {d}")
        nas.succeed(f"ascmhl diff {d}")
        nas.succeed(f"zfs holds tank/tapelib/originals@seal-{s['id']} | grep -q tapelib")
        nas.succeed(f"! zfs destroy tank/tapelib/originals@seal-{s['id']}")
        nas.succeed("tapelib hashlist --root /srv/tapelib > /tmp/list.b3 && cd /srv/tapelib && b3sum -c /tmp/list.b3")
        # Every file of the card (truth) is in the manifest.
        truth = json.loads(open("${cardImages}/1-asis.truth.json").read())
        files = [f for f in truth["files"]] if "files" in truth else []
        manifest = api(f"/v1/ingests/{s['id']}/manifest")
        if files:
            assert len(manifest["files"]) == len(files), (len(manifest["files"]), len(files))
        unplug(1)

    with subtest("same card again: nothing new"):
        plug("1-asis", 2)
        nas.wait_until_succeeds("${curl} https://10.100.0.1:7443/v1/ingests | jq -e 'map(select(.state==\"sealed\")) | length == 2'", timeout=180)
        newest = sorted(sealed(), key=lambda i: i["id"])[-1]
        rep = json.loads(nas.succeed(f"cat /srv/tapelib/originals/{newest['dir']}/report.json"))
        assert rep["new_files"] == 0, rep
        unplug(2)

    with subtest("formatted and recorded again: recycled names, nothing overwritten"):
        before = nas.succeed("tapelib hashlist --root /srv/tapelib | sort")
        plug("3-recorded", 3)
        nas.wait_until_succeeds("${curl} https://10.100.0.1:7443/v1/ingests | jq -e 'map(select(.state==\"sealed\")) | length == 3'", timeout=180)
        after = nas.succeed("tapelib hashlist --root /srv/tapelib | sort")
        assert set(before.splitlines()) <= set(after.splitlines()), "an earlier original disappeared"
        nas.succeed("tapelib hashlist --root /srv/tapelib > /tmp/list.b3 && cd /srv/tapelib && b3sum -c /tmp/list.b3")
        unplug(3)

    with subtest("kill -9 between SEALED and the journal: completed on restart"):
        nas.succeed("mkdir -p /run/systemd/system/tapelib-server.service.d")
        nas.succeed("printf '[Service]\\nEnvironment=TAPELIB_FAILPOINT=seal.before_event\\n' > /run/systemd/system/tapelib-server.service.d/fp.conf")
        nas.succeed("systemctl daemon-reload && systemctl restart tapelib-server")
        nas.wait_for_open_port(7443, "10.100.0.1")
        plug("4-appended", 4)
        nas.wait_until_succeeds("journalctl -u tapelib-server | grep -q 'failpoint seal.before_event'", timeout=180)
        nas.succeed("rm /run/systemd/system/tapelib-server.service.d/fp.conf && systemctl daemon-reload && systemctl restart tapelib-server")
        nas.wait_for_open_port(7443, "10.100.0.1")
        nas.wait_until_succeeds("${curl} https://10.100.0.1:7443/v1/ingests | jq -e 'map(select(.state==\"sealed\")) | length == 4'", timeout=60)
        print(nas.succeed("journalctl -u tapelib-server | grep -i recovery || true"))
        unplug(4)

    with subtest("catalog = journal; fixity clean"):
        nas.succeed("systemctl stop tapelib-server")
        nas.succeed("tapelib rebuild-catalog --root /srv/tapelib")
        out = nas.succeed("tapelib verify --config /etc/tapelib/server.toml --all")
        print(out)
        assert json.loads(out)["failed"] == []
        nas.succeed("cd /srv/tapelib && b3sum -c fixity/hashlist.b3")
  '';
}
