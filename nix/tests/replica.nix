# Phase 2C in the simulation: nas (ZFS, vidlib-server, signed hash lists) and replica (ZFS,
# syncoid pull, vidlib-verifier). Proves: a copy counts only after the replica verified it
# (Ingested → Archived), the signed list checks with minisign on the replica, a bit flip at
# home is found by fixity and repaired from the replica, and the replica's certificate cannot
# change anything at home.
{ pkgs, vidlib }:

let
  pki = pkgs.runCommand "vidlib-replica-pki" { nativeBuildInputs = [ vidlib pkgs.openssh ]; } ''
    mkdir -p $out
    vidlib pki init --dir $out --name test
    vidlib pki issue --dir $out --name nas --host nas --out $out/server
    vidlib pki issue --dir $out --name me --role admin --out $out/admin
    vidlib pki issue --dir $out --name replica --role verifier --out $out/replica
    vidlib pki signing-key --dir $out/sign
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
    services.vidlib-server = {
      enable = true;
      package = vidlib;
      settings = {
        listen = "0.0.0.0:7443";
        root = "/srv/vidlib";
        numcopies = 2;
        immutability = "zfs";
        location = { id = "nas"; device = "nas"; domain = "home"; max_age_days = 7; };
        locations = [ { id = "replica"; device = "replica"; domain = "offsite"; max_age_days = 7; store = "replica"; } ];
        tls = { ca = "${pki}/ca.pem"; cert = "${pki}/server.pem"; key = "${pki}/server.key"; };
        fixity = { interval_s = 0; signing_key = "/etc/vidlib/hashlist.key"; };
      };
    };
    environment.etc."vidlib/hashlist.key" = { source = "${pki}/sign/hashlist.key"; mode = "0600"; };
    systemd.services.vidlib-server.wantedBy = lib.mkForce [ ];
  };

  nodes.replica = { lib, ... }: {
    imports = [ ../modules/replica.nix (zfsNode "9c1a7b02") ];
    environment.systemPackages = [ pkgs.minisign pkgs.b3sum ];
    services.vidlib-replica = {
      enable = true;
      package = vidlib;
      source = "root@nas:tank/vidlib";
      target = "backup/vidlib";
      sshKey = "${pki}/ssh";
      verifier = {
        server = "https://nas:7443";
        ca = "${pki}/ca.pem";
        cert = "${pki}/replica.pem";
        key = "${pki}/replica.key";
        public = "${pki}/sign/hashlist.pub";
      };
    };
    systemd.timers.vidlib-replica.wantedBy = lib.mkForce [ ];
  };

  testScript = ''
    import json

    def api(path):
        return json.loads(nas.succeed(f"${curl} https://nas:7443{path}"))

    def levels():
        m = nas.succeed("${curl} https://nas:7443/v1/metrics")
        return {l.split('"')[1]: float(l.split()[-1]) for l in m.splitlines() if l.startswith("vidlib_contents_by_level")}

    start_all()
    for n in (nas, replica):
        n.wait_for_unit("multi-user.target")
    nas.succeed("zpool create -O atime=off -O mountpoint=none tank /dev/vdb")
    nas.succeed("zfs create -o mountpoint=/srv/vidlib tank/vidlib && zfs create tank/vidlib/originals")
    replica.succeed("zpool create -O atime=off -O mountpoint=/backup backup /dev/vdb")

    with subtest("import a folder at home: one copy, Ingested"):
        nas.succeed("mkdir -p /data/2019 && for i in 1 2 3; do head -c 60000 /dev/urandom > /data/2019/clip$i.mov; done")
        nas.succeed("vidlib import run --config /etc/vidlib/server.toml --label old-drive --assume-read-only /data")
        nas.succeed("systemctl start vidlib-server")
        nas.wait_for_open_port(7443)
        lv = levels()
        assert lv["Ingested"] == 3 and lv["Archived"] == 0, lv

    with subtest("replica pulls and verifies: Archived only after the verifier"):
        nas.wait_for_open_port(22)
        replica.succeed("systemctl start vidlib-replica.service")
        replica.succeed("test -f /backup/vidlib/fixity/hashlist.b3")
        replica.succeed("[ $(zfs get -H -o value readonly backup/vidlib) = on ]")
        replica.succeed("cd /backup/vidlib && minisign -Vq -p ${pki}/sign/hashlist.pub -m fixity/hashlist.b3 && b3sum -c fixity/hashlist.b3")
        lv = levels()
        assert lv["Archived"] == 3, lv

    with subtest("the replica's certificate cannot change home"):
        r = "curl -s -o /dev/null -w '%{http_code}' --cacert ${pki}/ca.pem --cert ${pki}/replica.pem --key ${pki}/replica.key"
        code = replica.succeed(f"{r} -X POST https://nas:7443/v1/fixity/run -H 'content-type: application/json' -d '{{}}'")
        assert code == "403", code

    with subtest("bit flip at home: fixity finds it, repair from the replica"):
        nas.succeed("systemctl stop vidlib-server")
        f = nas.succeed("ls /srv/vidlib/originals/imports/*/files/2019/clip2.mov").strip()
        rel = f.removeprefix("/srv/vidlib/")
        nas.succeed(f"chmod u+w {f} && printf 'X' | dd of={f} bs=1 seek=1000 conv=notrunc && chmod a-w {f}")
        out = nas.fail("vidlib verify --config /etc/vidlib/server.toml --all")
        cid = nas.succeed(f"grep -F '{rel}' /srv/vidlib/fixity/hashlist.ids | cut -d' ' -f1").strip()
        # The nas holds no key for the replica: the good copy comes through the test driver.
        good = replica.succeed(f"base64 -w0 /backup/vidlib/{rel}").strip()
        nas.succeed(f"echo {good} | base64 -d > /tmp/good")
        nas.succeed(f"vidlib repair --config /etc/vidlib/server.toml {cid} --from /tmp/good")
        nas.succeed("vidlib verify --config /etc/vidlib/server.toml --all")
        nas.succeed("cd /srv/vidlib && b3sum -c fixity/hashlist.b3")
  '';
}
