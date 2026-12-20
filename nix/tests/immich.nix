# D3 in the simulation, against a real Immich (NixOS module, machine learning off).
#
# Immich keeps a date edit only by writing an XMP sidecar beside the file; on tapelib's read-only
# archive that write fails and Immich reverts the date within seconds (found here first). So:
# - the recommended library is `views/by-shoot` with tapelib's own sidecars, built as clones
#   (Immich does not follow symlinks: its crawl finds nothing in a links view): Immich shows
#   tapelib's dates, and a clock correction reaches Immich by rebuilding the views;
# - push mode re-reads what it pushed and reports dates Immich did not keep as reverted, never
#   as pushed, and does not remember them;
# - no original is ever written.
{ pkgs, tapelib }:

let
  pki = pkgs.runCommand "tapelib-immich-pki" { nativeBuildInputs = [ tapelib ]; } ''
    mkdir -p $out
    tapelib pki init --dir $out --name test
    tapelib pki issue --dir $out --name nas --host nas --host localhost --out $out/server
    tapelib pki issue --dir $out --name me --role admin --out $out/admin
    chmod a+r $out/*
  '';
  photos = pkgs.runCommand "immich-photos" { nativeBuildInputs = [ pkgs.ffmpeg-headless pkgs.exiftool ]; } ''
    mkdir -p $out/2023/trip
    for i in 1 2 3; do
      ffmpeg -v error -f lavfi -i testsrc2=size=640x480 -frames:v 1 $out/2023/trip/IMG_000$i.JPG
      exiftool -q -overwrite_original -Make=TestCam -Model=X1 -SerialNumber=4711 \
        -DateTimeOriginal="2023:07:14 10:0$i:00" -OffsetTimeOriginal=+00:00 $out/2023/trip/IMG_000$i.JPG
    done
  '';
  curl = "curl -sf --cacert ${pki}/ca.pem --cert ${pki}/admin.pem --key ${pki}/admin.key";
  immichCfg = name: mode: library: pkgs.writeText "immich-${name}.toml" ''
    url = "http://localhost:2283"
    api_key = "@KEY@"
    path_prefix = "/srv/tapelib"
    mode = "${mode}"
    library = "${library}"
    verify_after_s = 15
  '';
  cfgs = {
    views = immichCfg "views" "independent" "by-shoot";
    push = immichCfg "push" "tapelib-to-immich" "originals";
  };
in
pkgs.testers.runNixOSTest {
  name = "immich";

  nodes.nas = { lib, ... }: {
    imports = [ ../modules/server.nix ];
    virtualisation.memorySize = 4096;
    virtualisation.cores = 2;
    virtualisation.diskSize = 4096;
    environment.systemPackages = [ pkgs.curl pkgs.jq pkgs.b3sum ];
    systemd.tmpfiles.rules = [ "d /srv/tapelib 0755 root root -" ];
    services.tapelib-server = {
      enable = true;
      package = tapelib;
      settings = {
        listen = "127.0.0.1:7443";
        root = "/srv/tapelib";
        numcopies = 2;
        immutability = "none";
        location = { id = "nas"; device = "nas"; domain = "home"; max_age_days = 7; };
        tls = { ca = "${pki}/ca.pem"; cert = "${pki}/server.pem"; key = "${pki}/server.key"; };
        fixity = { interval_s = 0; };
      };
    };
    systemd.services.tapelib-server.wantedBy = lib.mkForce [ ];
    services.immich = {
      enable = true;
      machine-learning.enable = false;
    };
  };

  testScript = ''
    import json

    immich = "http://localhost:2283/api"

    def api(method, path, body=None):
        d = f"-X {method} -H 'content-type: application/json' -d {json.dumps(json.dumps(body))}" if body is not None else ""
        out = nas.succeed(f"${curl} {d} https://localhost:7443{path}")
        return json.loads(out) if out.strip() else None

    def call(method, path, body=None, token=None, key=None):
        h = "-H 'content-type: application/json'"
        if token:
            h += f" -H 'authorization: Bearer {token}'"
        if key:
            h += f" -H 'x-api-key: {key}'"
        d = f"-d '{json.dumps(body)}'" if body is not None else ""
        out = nas.succeed(f"curl -sf -X {method} {h} {d} {immich}{path}")
        return json.loads(out) if out.strip() else None

    def dates(key, under):
        # Immich's date per path, for assets under a folder of the archive.
        r = call("POST", "/search/metadata", {"withExif": True, "size": 1000}, key=key)
        return {a["originalPath"]: (a["exifInfo"] or {}).get("dateTimeOriginal")
                for a in r["assets"]["items"] if a["originalPath"].startswith(under) and not a.get("isOffline")}

    def tapelib_immich(name, key):
        nas.succeed(f"sed 's/@KEY@/{key}/' {cfgs[name]} > /tmp/{name}.toml")
        rc, out = nas.execute(f"tapelib immich --root /srv/tapelib --immich /tmp/{name}.toml 2>/tmp/{name}.err")
        assert rc == 0, (rc, out, nas.succeed(f"cat /tmp/{name}.err"))
        return json.loads(out)

    cfgs = {"views": "${cfgs.views}", "push": "${cfgs.push}"}

    nas.wait_for_unit("multi-user.target")
    nas.succeed("tapelib import run --config /etc/tapelib/server.toml --label phone --assume-read-only ${photos}")
    nas.succeed("cd /srv/tapelib && b3sum -c fixity/hashlist.b3")
    nas.succeed("systemctl start tapelib-server")
    nas.wait_for_open_port(7443)

    nas.wait_for_unit("immich-server.service")
    nas.wait_until_succeeds("curl -sf http://localhost:2283/api/server/ping | grep -q pong", timeout=600)
    call("POST", "/auth/admin-sign-up", {"email": "admin@example.org", "password": "correct-horse-1", "name": "admin"})
    token = call("POST", "/auth/login", {"email": "admin@example.org", "password": "correct-horse-1"})["accessToken"]
    key = call("POST", "/api-keys", {"name": "tapelib", "permissions": ["all"]}, token=token)["secret"]
    me = call("GET", "/users/me", token=token)["id"]

    def library(path):
        lib = call("POST", "/libraries", {"ownerId": me, "name": path, "importPaths": [path]}, token=token)["id"]
        call("POST", f"/libraries/{lib}/scan", {}, token=token)
        return lib

    with subtest("Immich indexes the by-shoot views and reads tapelib's sidecars"):
        r = api("POST", "/v1/views", {"sidecars": True, "mode": "clones"})
        assert r["xmp"] == 3, r
        views = library("/srv/tapelib/views/by-shoot")
        nas.wait_until_succeeds(
            f"curl -sf -X POST -H 'content-type: application/json' -H 'x-api-key: {key}' "
            f"-d '{{\"withExif\": true}}' {immich}/search/metadata "
            "| jq -e '[.assets.items[] | select(.originalPath | startswith(\"/srv/tapelib/views/\")) "
            "| select(.exifInfo.dateTimeOriginal != null)] | length == 3'",
            timeout=600,
        )
        print(dates(key, "/srv/tapelib/views/"))
        assert tapelib_immich("views", key) == {"same": 3}

    with subtest("a clock correction reaches Immich by rebuilding the views"):
        device = [c for c in api("GET", "/v1/clips") if c["primary"].endswith("IMG_0001.JPG")][0]["device"]
        api("POST", "/v1/clock-periods", {"device": device, "from": "2023-07-01T00:00:00", "to": None,
                                          "offset": "PT3600S", "tz": "UTC", "source": "user"})
        out = tapelib_immich("views", key)
        assert out == {"differs": 3}, out
        api("POST", "/v1/views", {"sidecars": True, "mode": "clones"})
        call("POST", f"/libraries/{views}/scan", {}, token=token)
        nas.wait_until_succeeds(
            f"sed 's/@KEY@/{key}/' {cfgs['views']} > /tmp/views.toml && "
            "tapelib immich --root /srv/tapelib --immich /tmp/views.toml | jq -e '. == {\"same\": 3}'",
            timeout=600,
        )
        current = nas.succeed("find /srv/tapelib/views/by-shoot -name '*.JPG'").splitlines()
        now = dates(key, "/srv/tapelib/views/")
        print(now)
        got = sorted((now.get(p) or "")[:16] for p in current)
        assert got == ["2023-07-14T09:01", "2023-07-14T09:02", "2023-07-14T09:03"], (current, now)

    with subtest("push mode on the read-only originals: reported as reverted, never as pushed"):
        library("/srv/tapelib/originals")
        nas.wait_until_succeeds(
            f"curl -sf -X POST -H 'content-type: application/json' -H 'x-api-key: {key}' "
            f"-d '{{\"withExif\": true}}' {immich}/search/metadata "
            "| jq -e '[.assets.items[] | select(.originalPath | startswith(\"/srv/tapelib/originals/\")) "
            "| select(.exifInfo.dateTimeOriginal != null)] | length == 3'",
            timeout=600,
        )
        out = tapelib_immich("push", key)
        assert out == {"reverted by Immich": 3}, out
        nas.succeed("grep -q 'did not keep the pushed dates' /tmp/push.err")
        assert json.loads(nas.succeed("cat /srv/tapelib/derived/immich/pushed.json")) == {}
        assert all(v.startswith("2023-07-14T10:0") for v in dates(key, "/srv/tapelib/originals/").values())

    with subtest("no original was written"):
        nas.succeed("cd /srv/tapelib && b3sum -c fixity/hashlist.b3")
        nas.fail("find /srv/tapelib/originals -name '*.xmp' | grep -q .")
  '';
}
