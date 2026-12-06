# Phase 5.3: the web UI behind nginx with Authelia forward-auth. Proves: nothing (page or API)
# is reachable without signing in; a wrong password is refused; after sign-in the page loads
# and /v1 reaches vidlib-server with the web host's client certificate; journal events stream
# through the proxy unbuffered (SSE).
{ pkgs, vidlib, vidlib-web }:

let
  pki = pkgs.runCommand "vidlib-web-pki" { nativeBuildInputs = [ vidlib ]; } ''
    mkdir -p $out
    vidlib pki init --dir $out --name test
    vidlib pki issue --dir $out --name localhost --host localhost --out $out/server
    vidlib pki issue --dir $out --name web-tls --host vidlib.test --host auth.vidlib.test --out $out/https
    vidlib pki issue --dir $out --name web --role admin --out $out/web
    chmod a+r $out/*
  '';
  users = pkgs.runCommand "authelia-users.yml" { nativeBuildInputs = [ pkgs.authelia ]; } ''
    hash=$(authelia crypto hash generate argon2 --password vidlib-test | sed -n 's/^Digest: //p')
    cat > $out <<YML
    users:
      me:
        displayname: "Me"
        password: "$hash"
    YML
  '';
  tls = { onlySSL = true; sslCertificate = "${pki}/https.pem"; sslCertificateKey = "${pki}/https.key"; };
in
pkgs.testers.runNixOSTest {
  name = "web";

  nodes.machine = { ... }: {
    imports = [ ../modules/server.nix ../modules/web.nix ];
    virtualisation.memorySize = 1536;
    networking.hosts."127.0.0.1" = [ "vidlib.test" "auth.vidlib.test" ];
    security.pki.certificateFiles = [ "${pki}/ca.pem" ];
    environment.systemPackages = [ pkgs.curl pkgs.jq ];

    services.vidlib-server = {
      enable = true;
      package = vidlib;
      settings = {
        listen = "127.0.0.1:7443";
        root = "/srv/vidlib";
        numcopies = 2;
        immutability = "none";
        location = { id = "nas"; device = "nas"; domain = "home"; max_age_days = 7; };
        tls = { ca = "${pki}/ca.pem"; cert = "${pki}/server.pem"; key = "${pki}/server.key"; };
        fixity.interval_s = 0;
      };
    };
    systemd.tmpfiles.rules = [ "d /srv/vidlib 0755 root root -" ];

    services.vidlib-web = {
      enable = true;
      package = vidlib-web;
      hostName = "vidlib.test";
      server = { ca = "${pki}/ca.pem"; certificate = "${pki}/web.pem"; key = "${pki}/web.key"; };
      auth.portal = "https://auth.vidlib.test/";
    };
    services.nginx.virtualHosts."vidlib.test" = tls;
    services.nginx.virtualHosts."auth.vidlib.test" = tls // {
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
          domain = "vidlib.test";
          authelia_url = "https://auth.vidlib.test";
          default_redirection_url = "https://vidlib.test";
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
    for u in ("vidlib-server.service", "authelia-main.service", "nginx.service"):
        machine.wait_for_unit(u)
    machine.wait_for_open_port(9091)
    machine.wait_for_open_port(7443)

    with subtest("signed out: the page and the API send you to the sign-in portal"):
        for path in ("/", "/v1/health", "/v1/shoots"):
            out = machine.succeed(f"{c} -o /dev/null -w '%{{http_code}} %{{redirect_url}}' https://vidlib.test{path}")
            assert out.startswith("302 https://auth.vidlib.test/?rd=https://vidlib.test"), out

    with subtest("a wrong password is refused"):
        code = machine.succeed(f"{c} -o /dev/null -w '%{{http_code}}' -H 'content-type: application/json' -d '{{\"username\":\"me\",\"password\":\"nope\"}}' https://auth.vidlib.test/api/firstfactor")
        assert code.strip() == "401", code
        out = machine.succeed(f"{c} -o /dev/null -w '%{{http_code}}' -c /tmp/bad -b /tmp/bad https://vidlib.test/v1/health")
        assert out.strip() == "302", out

    with subtest("signed in: page and API through the proxy, as the web host's certificate"):
        machine.succeed(f"{c} -f -c /tmp/jar -H 'content-type: application/json' -d '{{\"username\":\"me\",\"password\":\"vidlib-test\"}}' https://auth.vidlib.test/api/firstfactor")
        h = json.loads(machine.succeed(f"{c} -f -b /tmp/jar https://vidlib.test/v1/health"))
        assert h["you"] == "admin:web", h
        assert json.loads(machine.succeed(f"{c} -f -b /tmp/jar https://vidlib.test/v1/shoots")) == []
        # Client routes fall back to the app.
        page = machine.succeed(f"{c} -f -b /tmp/jar https://vidlib.test/devices")
        assert "_app/" in page, page[:300]
        spec = json.loads(machine.succeed(f"{c} -f -b /tmp/jar https://vidlib.test/v1/openapi.json"))
        assert "/v1/shoots" in spec["paths"]

    with subtest("journal events stream through unbuffered (SSE)"):
        machine.succeed(f"(timeout 30 {c} -N -b /tmp/jar https://vidlib.test/v1/events > /tmp/events &) ; sleep 1")
        body = json.dumps({"device": "cam-a", "from": "2026-07-14T09:00:00", "to": None, "offset": "PT5S", "tz": "UTC", "source": "user"})
        machine.succeed(f"{c} -f -b /tmp/jar -H 'content-type: application/json' -d '{body}' https://vidlib.test/v1/clock-periods")
        machine.wait_until_succeeds("grep -q 'event: journal' /tmp/events && grep -q cam-a /tmp/events", timeout=20)
  '';
}
