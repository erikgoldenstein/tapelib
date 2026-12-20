# Phase 2C in the simulation: nas (ZFS, tapelib-server, signed hash lists) and replica (ZFS,
# syncoid pull, tapelib-verifier). Proves: a copy counts only after the replica verified it
# (Ingested → Archived), the signed list checks with minisign on the replica, a bit flip at
# home is found by fixity and repaired from the replica, and the replica's certificate cannot
# change anything at home.
{ pkgs, tapelib }:

let
  pki = pkgs.runCommand "tapelib-replica-pki" { nativeBuildInputs = [ tapelib pkgs.openssh ]; } ''
    mkdir -p $out
    tapelib pki init --dir $out --name test
    tapelib pki issue --dir $out --name nas --host nas --out $out/server
    tapelib pki issue --dir $out --name me --role admin --out $out/admin
    tapelib pki issue --dir $out --name replica --role verifier --out $out/replica
    tapelib pki signing-key --dir $out/sign
    ssh-keygen -q -t ed25519 -N "" -f $out/ssh
    chmod a+r $out/* $out/sign/*
  '';
  curl = "curl -sf --cacert ${pki}/ca.pem --cert ${pki}/admin.pem --key ${pki}/admin.key";
  zfsNode = hostId: {
    boot.supportedFilesystems = [ "zfs" ];
    networking.hostId = hostId;
    virtualisation.emptyDiskImages = [ 1024 ];
    virtualisation.memorySize = 1536;
  };
in
pkgs.testers.runNixOSTest {
  name = "replica";

  nodes.nas = { lib, ... }: {
    imports = [ ../modules/server.nix (zfsNode "8425e349") ];
    networking.firewall.allowedTCPPorts = [ 7443 22 ];
    services.openssh = { enable = true; settings.PermitRootLogin = "prohibit-password"; };
    users.users.root.openssh.authorizedKeys.keyFiles = [ "${pki}/ssh.pub" ];
    environment.systemPackages = [ pkgs.b3sum pkgs.curl pkgs.jq pkgs.mbuffer pkgs.lzop pkgs.pv ];
    services.tapelib-server = {
      enable = true;
      package = tapelib;
      settings = {
        listen = "0.0.0.0:7443";
        root = "/srv/tapelib";
        numcopies = 2;
        immutability = "zfs";
        location = { id = "nas"; device = "nas"; domain = "home"; max_age_days = 7; };
        locations = [ { id = "replica"; device = "replica"; domain = "offsite"; max_age_days = 7; store = "replica"; } ];
        tls = { ca = "${pki}/ca.pem"; cert = "${pki}/server.pem"; key = "${pki}/server.key"; };
        fixity = { interval_s = 0; signing_key = "/etc/tapelib/hashlist.key"; };
      };
    };
    environment.etc."tapelib/hashlist.key" = { source = "${pki}/sign/hashlist.key"; mode = "0600"; };
    systemd.services.tapelib-server.wantedBy = lib.mkForce [ ];
  };

  nodes.replica = { lib, ... }: {
    imports = [ ../modules/replica.nix (zfsNode "9c1a7b02") ];
    environment.systemPackages = [ pkgs.minisign pkgs.b3sum ];
    services.tapelib-replica = {
      enable = true;
      package = tapelib;
      source = "root@nas:tank/tapelib";
      target = "backup/tapelib";
      sshKey = "${pki}/ssh";
      verifier = {
        server = "https://nas:7443";
        ca = "${pki}/ca.pem";
        cert = "${pki}/replica.pem";
        key = "${pki}/replica.key";
        public = "${pki}/sign/hashlist.pub";
      };
    };
    systemd.timers.tapelib-replica.wantedBy = lib.mkForce [ ];
  };

  testScript = ''
    import json

    def api(path):
        return json.loads(nas.succeed(f"${curl} https://nas:7443{path}"))

    def levels():
        m = nas.succeed("${curl} https://nas:7443/v1/metrics")
        return {l.split('"')[1]: float(l.split()[-1]) for l in m.splitlines() if l.startswith("tapelib_contents_by_level")}

    start_all()
    for n in (nas, replica):
        n.wait_for_unit("multi-user.target")
    nas.succeed("zpool create -O atime=off -O mountpoint=none tank /dev/vdb")
    nas.succeed("zfs create -o mountpoint=/srv/tapelib tank/tapelib && zfs create tank/tapelib/originals")
    replica.succeed("zpool create -O atime=off -O mountpoint=/backup backup /dev/vdb")

    with subtest("import a folder at home: one copy, Ingested"):
        nas.succeed("mkdir -p /data/2019 && for i in 1 2 3; do head -c 60000 /dev/urandom > /data/2019/clip$i.mov; done")
        nas.succeed("tapelib import run --config /etc/tapelib/server.toml --label old-drive --assume-read-only /data")
        nas.succeed("systemctl start tapelib-server")
        nas.wait_for_open_port(7443)
        lv = levels()
        assert lv["Ingested"] == 3 and lv["Archived"] == 0, lv

    with subtest("replica pulls and verifies: Archived only after the verifier"):
        nas.wait_for_open_port(22)
        replica.succeed("systemctl start tapelib-replica.service")
        replica.succeed("test -f /backup/tapelib/fixity/hashlist.b3")
        replica.succeed("[ $(zfs get -H -o value readonly backup/tapelib) = on ]")
        replica.succeed("cd /backup/tapelib && minisign -Vq -p ${pki}/sign/hashlist.pub -m fixity/hashlist.b3 && b3sum -c fixity/hashlist.b3")
        lv = levels()
        assert lv["Archived"] == 3, lv

    with subtest("the replica's certificate cannot change home"):
        r = "curl -s -o /dev/null -w '%{http_code}' --cacert ${pki}/ca.pem --cert ${pki}/replica.pem --key ${pki}/replica.key"
        code = replica.succeed(f"{r} -X POST https://nas:7443/v1/fixity/run -H 'content-type: application/json' -d '{{}}'")
        assert code == "403", code

    with subtest("bit flip at home: fixity finds it, repair from the replica"):
        nas.succeed("systemctl stop tapelib-server")
        f = nas.succeed("ls /srv/tapelib/originals/imports/*/files/2019/clip2.mov").strip()
        rel = f.removeprefix("/srv/tapelib/")
        nas.succeed(f"chmod u+w {f} && printf 'X' | dd of={f} bs=1 seek=1000 conv=notrunc && chmod a-w {f}")
        out = nas.fail("tapelib verify --config /etc/tapelib/server.toml --all")
        cid = nas.succeed(f"grep -F '{rel}' /srv/tapelib/fixity/hashlist.ids | cut -d' ' -f1").strip()
        # The nas holds no key for the replica: the good copy comes through the test driver.
        good = replica.succeed(f"base64 -w0 /backup/tapelib/{rel}").strip()
        nas.succeed(f"echo {good} | base64 -d > /tmp/good")
        nas.succeed(f"tapelib repair --config /etc/tapelib/server.toml {cid} --from /tmp/good")
        nas.succeed("tapelib verify --config /etc/tapelib/server.toml --all")
        nas.succeed("cd /srv/tapelib && b3sum -c fixity/hashlist.b3")
  '';
}
