# Phase 2A/2D in the simulation: nas (tapelib-server) and gpunode (the tapelib-worker NixOS
# module, software encoders). Proves: an imported clip gets a proxy, sprite sheet, waveform and
# HLS; a photo gets a thumbnail; an unreadable file is quarantined once; the worker survives a
# server restart mid-queue; a reader plays the HLS playlist over byte ranges; the worker's
# certificate cannot change an original (Inv. 10).
{ pkgs, tapelib }:

let
  pki = pkgs.runCommand "tapelib-gpunode-pki" { nativeBuildInputs = [ tapelib ]; } ''
    mkdir -p $out
    tapelib pki init --dir $out --name test
    tapelib pki issue --dir $out --name nas --host nas --out $out/server
    tapelib pki issue --dir $out --name me --role admin --out $out/admin
    tapelib pki issue --dir $out --name gpu --role worker --out $out/gpu
    tapelib pki issue --dir $out --name viewer --role reader --out $out/viewer
    chmod a+r $out/*
  '';
  media = pkgs.runCommand "gpunode-media" { nativeBuildInputs = [ pkgs.ffmpeg-headless ]; } ''
    mkdir -p $out/2023/trip
    ff() { ffmpeg -v error -y "$@"; }
    for i in 1 2; do
      ff -f lavfi -i testsrc2=size=1280x720:rate=25:duration=30 \
         -f lavfi -i sine=frequency=$((300 * i)):sample_rate=48000:duration=30 \
         -c:v mpeg4 -q:v 6 -c:a pcm_s16le $out/2023/trip/clip$i.mov
    done
    ff -f lavfi -i testsrc2=size=1600x1200 -frames:v 1 $out/2023/trip/IMG_0001.JPG
    printf '\0\0\0\x18ftypheic not a picture' > $out/2023/trip/IMG_0002.HEIC
  '';
  curl = "curl -sf --cacert ${pki}/ca.pem --cert ${pki}/admin.pem --key ${pki}/admin.key";
in
pkgs.testers.runNixOSTest {
  name = "gpunode";

  nodes.nas = { lib, ... }: {
    imports = [ ../modules/server.nix ];
    virtualisation.memorySize = 1024;
    networking.firewall.allowedTCPPorts = [ 7443 ];
    environment.systemPackages = [ pkgs.curl pkgs.jq ];
    services.tapelib-server = {
      enable = true;
      package = tapelib;
      settings = {
        listen = "0.0.0.0:7443";
        root = "/srv/tapelib";
        numcopies = 2;
        immutability = "none";
        location = { id = "nas"; device = "nas"; domain = "home"; max_age_days = 7; };
        tls = { ca = "${pki}/ca.pem"; cert = "${pki}/server.pem"; key = "${pki}/server.key"; };
        fixity = { interval_s = 0; };
      };
    };
    systemd.services.tapelib-server.wantedBy = lib.mkForce [ ];
  };

  nodes.gpunode = { lib, ... }: {
    imports = [ ../modules/worker.nix ];
    virtualisation.memorySize = 2048;
    virtualisation.cores = 2;
    environment.systemPackages = [ pkgs.curl pkgs.ffmpeg-headless ];
    services.tapelib-worker = {
      enable = true;
      package = tapelib;
      server = { url = "https://nas:7443"; ca = "${pki}/ca.pem"; cert = "${pki}/gpu.pem"; key = "${pki}/gpu.key"; };
      intervalSeconds = 2;
    };
    systemd.services.tapelib-worker.wantedBy = lib.mkForce [ ];
  };

  testScript = ''
    import json

    def api(path):
        return json.loads(nas.succeed(f"${curl} https://nas:7443{path}"))

    def derived(kind):
        return int(nas.succeed(f"ls /srv/tapelib/derived/{kind} 2>/dev/null | wc -l").strip())

    start_all()
    nas.wait_for_unit("multi-user.target")
    nas.succeed("tapelib import run --config /etc/tapelib/server.toml --label old-drive --assume-read-only ${media}")
    nas.succeed("systemctl start tapelib-server")
    nas.wait_for_open_port(7443)

    with subtest("the worker makes every derivative; the broken file is quarantined"):
        gpunode.succeed("systemctl start tapelib-worker")
        # The server goes away mid-queue (first proxy in, the second video still queued) and stays
        # away until the worker has run into it; the worker keeps running and finishes afterwards.
        nas.wait_until_succeeds("[ $(ls /srv/tapelib/derived/proxy 2>/dev/null | wc -l) -ge 1 ]", timeout=600)
        nas.succeed("systemctl stop tapelib-server")
        assert derived("proxy") == 1, derived("proxy")
        gpunode.wait_until_succeeds(
            "journalctl -u tapelib-worker -o cat | grep '^tapelib-worker: ' | grep -qv '\"errors\":\\[\\]'",
            timeout=600,
        )
        nas.succeed("systemctl start tapelib-server")
        nas.wait_for_open_port(7443)
        nas.wait_until_succeeds(
            "[ $(ls /srv/tapelib/derived/proxy | wc -l) = 2 ] && [ $(ls /srv/tapelib/derived/hls | wc -l) = 2 ]"
            " && [ $(ls /srv/tapelib/derived/sprite | wc -l) = 2 ] && [ $(ls /srv/tapelib/derived/waveform | wc -l) = 2 ]"
            " && [ $(ls /srv/tapelib/derived/thumb | wc -l) = 1 ]",
            timeout=900,
        )
        gpunode.succeed("systemctl is-active tapelib-worker")
        passes = [
            json.loads(l.split("tapelib-worker: ", 1)[1])
            for l in gpunode.succeed("journalctl -u tapelib-worker -o cat").splitlines()
            if l.startswith("tapelib-worker: {")
        ]
        assert sum(p["quarantined"] for p in passes) == 1, passes
        assert sum(p["made"] for p in passes) == 9, passes

    with subtest("nothing is made twice"):
        before = gpunode.succeed("journalctl -u tapelib-worker | grep -c made || true").strip()
        gpunode.sleep(10)
        after = gpunode.succeed("journalctl -u tapelib-worker | grep -c made || true").strip()
        assert before == after, (before, after)

    with subtest("a reader plays HLS over byte ranges"):
        cid = nas.succeed("ls /srv/tapelib/derived/hls | head -1").strip()
        v = "curl -sf --cacert ${pki}/ca.pem --cert ${pki}/viewer.pem --key ${pki}/viewer.key"
        base = f"https://nas:7443/v1/derived/{cid}/hls-720"
        gpunode.succeed(f"{v} {base}/index.m3u8 > /tmp/index.m3u8 && grep -q EXT-X-BYTERANGE /tmp/index.m3u8")
        gpunode.succeed(f"{v} -D - -o /dev/null -r 0-187 {base} | grep -qi '^content-range: bytes 0-187/'")
        # Play it as a player would: every playlist range in order, as the reader. The pieces
        # add up to the whole file, and that decodes cleanly.
        gpunode.succeed(
            "grep '^#EXT-X-BYTERANGE:' /tmp/index.m3u8 | cut -d: -f2 | while IFS=@ read n o; do "
            f"{v} -r $o-$((o + n - 1)) {base}; done > /tmp/ranges.ts"
        )
        gpunode.succeed(f"{v} {base} > /tmp/whole.ts && cmp /tmp/ranges.ts /tmp/whole.ts")
        gpunode.succeed("ffmpeg -v error -i /tmp/ranges.ts -f null - 2> /tmp/play.err; ! grep -q . /tmp/play.err")

    with subtest("the worker's certificate cannot change an original"):
        cid = api("/v1/clips")[0]["id"]
        w = "curl -s -o /dev/null -w '%{http_code}' --cacert ${pki}/ca.pem --cert ${pki}/gpu.pem --key ${pki}/gpu.key"
        for m in ("PUT", "DELETE"):
            code = gpunode.succeed(f"{w} -X {m} https://nas:7443/v1/contents/{cid} --data-binary x")
            assert code == "403", (m, code)
  '';
}
