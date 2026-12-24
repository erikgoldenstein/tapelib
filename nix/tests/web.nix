# Phase 5.3: the web UI behind nginx with Authelia forward-auth. Proves: nothing (page or API)
# is reachable without signing in; a wrong password is refused; after sign-in the page loads
# and /v1 reaches tapelib-server with the web host's client certificate; journal events stream
# through the proxy unbuffered (SSE).
{ pkgs, tapelib, tapelib-web }:

let
  pki = pkgs.runCommand "tapelib-web-pki" { nativeBuildInputs = [ tapelib ]; } ''
    mkdir -p $out
    tape pki init --dir $out --name test
    tape pki issue --dir $out --name localhost --host localhost --out $out/server
    tape pki issue --dir $out --name web-tls --host tapelib.test --host auth.tapelib.test --out $out/https
    tape pki issue --dir $out --name web --role admin --out $out/web
    chmod a+r $out/*
  '';
  users = pkgs.runCommand "authelia-users.yml" { nativeBuildInputs = [ pkgs.authelia ]; } ''
    hash=$(authelia crypto hash generate argon2 --password tapelib-test | sed -n 's/^Digest: //p')
    cat > $out <<YML
    users:
      me:
        displayname: "Me"
        password: "$hash"
        groups:
          - tapelib.admins
      viewer:
        displayname: "Viewer"
        password: "$hash"
        groups:
          - tapelibXadmins
    YML
  '';
  tls = { onlySSL = true; sslCertificate = "${pki}/https.pem"; sslCertificateKey = "${pki}/https.key"; };
in
pkgs.testers.runNixOSTest {
  name = "web";

  nodes.machine = { ... }: {
    imports = [ ../modules/server.nix ../modules/web.nix ];
    virtualisation.memorySize = 1536;
    networking.hosts."127.0.0.1" = [ "tapelib.test" "auth.tapelib.test" ];
    security.pki.certificateFiles = [ "${pki}/ca.pem" ];
    environment.systemPackages = [ pkgs.curl pkgs.jq ];

    services.tapelib-server = {
      enable = true;
      package = tapelib;
      settings = {
        listen = "127.0.0.1:7443";
        root = "/srv/tapelib";
        numcopies = 2;
        immutability = "none";
        location = { id = "nas"; device = "nas"; domain = "home"; max_age_days = 7; };
        tls = { ca = "${pki}/ca.pem"; cert = "${pki}/server.pem"; key = "${pki}/server.key"; trusted_proxies = [ "web" ]; };
        fixity.interval_s = 0;
      };
    };
    systemd.tmpfiles.rules = [ "d /srv/tapelib 0755 root root -" ];

    services.tapelib-web = {
      enable = true;
      package = tapelib-web;
      hostName = "tapelib.test";
      server = { ca = "${pki}/ca.pem"; certificate = "${pki}/web.pem"; key = "${pki}/web.key"; };
      auth = {
        portal = "https://auth.tapelib.test/";
        adminGroup = "tapelib.admins";
      };
    };
    services.nginx.virtualHosts."tapelib.test" = tls;
    services.nginx.virtualHosts."auth.tapelib.test" = tls // {
      locations."/".proxyPass = "http://127.0.0.1:9091";
    };

    # Test secrets only (copied out of the store with owner and mode).
    environment.etc = builtins.listToAttrs (map (n: {
      name = "authelia/${n}";
      value = { text = "${n}-0123456789abcdefghijklmnopqrstuvwxyz"; mode = "0400"; user = "authelia-main"; };
    }) [ "jwt" "storage" "session" ]);
    services.authelia.instances.main = {
      enable = true;
      secrets = {
        jwtSecretFile = "/etc/authelia/jwt";
        storageEncryptionKeyFile = "/etc/authelia/storage";
        sessionSecretFile = "/etc/authelia/session";
      };
      settings = {
        server.address = "tcp://127.0.0.1:9091/";
        authentication_backend.file.path = "${users}";
        access_control.default_policy = "one_factor";
        session.cookies = [{
          domain = "tapelib.test";
          authelia_url = "https://auth.tapelib.test";
          default_redirection_url = "https://tapelib.test";
        }];
        storage.local.path = "/var/lib/authelia-main/db.sqlite3";
        notifier.filesystem.filename = "/var/lib/authelia-main/notifications.txt";
      };
    };
  };

  testScript = ''
    import json

    c = "curl -s"
    start_all()
    for u in ("tapelib-server.service", "authelia-main.service", "nginx.service"):
        machine.wait_for_unit(u)
    machine.wait_for_open_port(9091)
    machine.wait_for_open_port(7443)

    with subtest("signed out: the page redirects to sign-in and /v1 returns 401 JSON"):
        out = machine.succeed(f"{c} -o /dev/null -w '%{{http_code}} %{{redirect_url}}' https://tapelib.test/")
        assert out.startswith("302 https://auth.tapelib.test/?rd=https://tapelib.test"), out
        for path in ("/v1/health", "/v1/shoots"):
            code = machine.succeed(f"{c} -o /dev/null -w '%{{http_code}}' https://tapelib.test{path}")
            assert code.strip() == "401", (path, code)

    with subtest("a wrong password is refused"):
        code = machine.succeed(f"{c} -o /dev/null -w '%{{http_code}}' -H 'content-type: application/json' -d '{{\"username\":\"me\",\"password\":\"nope\"}}' https://auth.tapelib.test/api/firstfactor")
        assert code.strip() == "401", code
        out = machine.succeed(f"{c} -o /dev/null -w '%{{http_code}}' -c /tmp/bad -b /tmp/bad https://tapelib.test/v1/health")
        assert out.strip() == "401", out

    with subtest("signed in: page and API through the proxy, as the web host's certificate"):
        machine.succeed(f"{c} -f -c /tmp/jar -H 'content-type: application/json' -d '{{\"username\":\"me\",\"password\":\"tapelib-test\"}}' https://auth.tapelib.test/api/firstfactor")
        h = json.loads(machine.succeed(f"{c} -f -b /tmp/jar https://tapelib.test/v1/health"))
        assert h["you"] == "admin:web", h
        assert json.loads(machine.succeed(f"{c} -f -b /tmp/jar https://tapelib.test/v1/shoots")) == []
        # Client routes fall back to the app.
        page = machine.succeed(f"{c} -f -b /tmp/jar https://tapelib.test/devices")
        assert "_app/" in page, page[:300]
        spec = json.loads(machine.succeed(f"{c} -f -b /tmp/jar https://tapelib.test/v1/openapi.json"))
        assert "/v1/shoots" in spec["paths"]

    with subtest("journal events stream through unbuffered (SSE)"):
        machine.succeed(f"(timeout 30 {c} -N -b /tmp/jar https://tapelib.test/v1/events > /tmp/events &) ; sleep 1")
        body = json.dumps({"device": "cam-a", "from": "2026-07-14T09:00:00", "to": None, "offset": "PT5S", "tz": "UTC", "source": "user"})
        # A header the browser sends is replaced by nginx: the journal names the signed-in person.
        machine.succeed(f"{c} -f -b /tmp/jar -H 'X-Tapelib-User: mallory' -H 'content-type: application/json' -d '{body}' https://tapelib.test/v1/clock-periods")
        machine.wait_until_succeeds("grep -q 'event: journal' /tmp/events && grep -q cam-a /tmp/events", timeout=20)
        events = machine.succeed("cat /tmp/events")
        assert "for user:me via admin:web" in events and "mallory" not in events, events

    with subtest("adminGroup downgrades non-admin users to reader while keeping admins writable"):
        machine.succeed(f"{c} -f -c /tmp/viewer-jar -H 'content-type: application/json' -d '{{\"username\":\"viewer\",\"password\":\"tapelib-test\"}}' https://auth.tapelib.test/api/firstfactor")
        vh = json.loads(machine.succeed(f"{c} -f -b /tmp/viewer-jar https://tapelib.test/v1/health"))
        assert vh["you"] == "reader:web", vh
        assert json.loads(machine.succeed(f"{c} -f -b /tmp/viewer-jar https://tapelib.test/v1/shoots")) == []
        body = json.dumps({"device": "cam-b", "from": "2026-07-14T10:00:00", "to": None, "offset": "PT5S", "tz": "UTC", "source": "user"})
        code = machine.succeed(f"{c} -o /dev/null -w '%{{http_code}}' -b /tmp/viewer-jar -H 'content-type: application/json' -d '{body}' https://tapelib.test/v1/clock-periods")
        assert code.strip() == "403", f"non-admin must be denied writes (403), got {code}"
  '';
}
