{
  description = "tapelib — custody and organization layer for footage captured on external devices";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" "x86_64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system (import nixpkgs { inherit system; }));
    in
    {
      packages = forAllSystems (system: pkgs:
        let
          gitRev = self.shortRev or self.dirtyShortRev or "dev";
        in
        {
        ascmhl = pkgs.callPackage ./nix/pkgs/ascmhl.nix { };
        tapelib-fixtures = pkgs.callPackage ./nix/pkgs/tapelib-fixtures.nix { };
        tapelib-testkit = pkgs.callPackage ./nix/pkgs/tapelib-testkit.nix { };
        tapelib-io = pkgs.callPackage ./nix/pkgs/tapelib-io.nix { };
        tapelib-matrix = pkgs.callPackage ./nix/pkgs/tapelib-matrix.nix { };
        tapelib-proxybench = pkgs.callPackage ./nix/pkgs/tapelib-proxybench.nix { };
        tapelib-roundtrip = pkgs.callPackage ./nix/pkgs/tapelib-roundtrip.nix { };
        tapelib = pkgs.callPackage ./nix/pkgs/tapelib.nix {
          inherit (self.packages.${system}) ascmhl;
          inherit gitRev;
        };
        tapelib-analyzers = pkgs.callPackage ./nix/pkgs/tapelib-analyzers.nix { };
        tapelib-web = pkgs.callPackage ./nix/pkgs/tapelib-web.nix { inherit gitRev; };
        tapelib-desktop = pkgs.callPackage ./nix/pkgs/tapelib-desktop.nix { };
        card-images = pkgs.callPackage ./nix/pkgs/card-images.nix {
          inherit (self.packages.${system}) tapelib-testkit;
          spec = ./crates/tapelib-testkit/cards/photo-video-recycled.toml;
        };

        # Phase 0.11: needs a filmcraft-cli built from source (not in nixpkgs), passed by path.
        filmcraft-roundtrip = pkgs.writeShellApplication {
          name = "filmcraft-roundtrip";
          runtimeInputs = with pkgs; [ jq gawk coreutils self.packages.${system}.tapelib-roundtrip ];
          text = builtins.readFile ./nix/scripts/filmcraft-roundtrip.sh;
        };
      } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        # Phase 0 evidence scripts (run by the user on real Linux hardware, read-only on sources).
        image-card = pkgs.writeShellApplication {
          name = "image-card";
          runtimeInputs = with pkgs; [
            ddrescue
            b3sum
            util-linux
            jq
            bc
            coreutils
            gnugrep
            systemd
            self.packages.${system}.tapelib-fixtures
          ];
          text = builtins.readFile ./nix/scripts/image-card.sh;
        };

        probe-zfs = pkgs.writeShellApplication {
          name = "probe-zfs";
          runtimeInputs = with pkgs; [ jq coreutils gawk diffutils e2fsprogs b3sum ];
          text = builtins.readFile ./nix/scripts/probe-zfs.sh;
        };
      });

      apps = forAllSystems (system: pkgs:
        nixpkgs.lib.genAttrs (
          [ "filmcraft-roundtrip" "tapelib-fixtures" "tapelib-testkit" "tapelib-matrix" "tapelib-proxybench" "tapelib-roundtrip" ]
          ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ "image-card" "probe-zfs" ]
        ) (name: {
          type = "app";
          program = nixpkgs.lib.getExe self.packages.${system}.${name};
          meta.description = "tapelib Phase 0 evidence tool: ${name}";
        }) // {
          tapelib = {
            type = "app";
            program = nixpkgs.lib.getExe self.packages.${system}.tapelib;
            meta.description = "tapelib CLI, ingest, proxy, and render tool";
          };
          tapelib-desktop = {
            type = "app";
            program = nixpkgs.lib.getExe self.packages.${system}.tapelib-desktop;
            meta.description = "Native GPUI desktop workbench and NLE bridge for tapelib";
          };
        });

      checks = forAllSystems (system: pkgs: {
        inherit (self.packages.${system}) tapelib-fixtures tapelib-testkit tapelib card-images tapelib-matrix tapelib-proxybench tapelib-roundtrip;
      } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        inherit (self.packages.${system}) image-card;
        image-card-vm = import ./nix/tests/image-card.nix {
          inherit pkgs;
          imageCard = self.packages.${system}.image-card;
        };
        # Phase 1B/1C walking skeleton: laptop + NAS, USB hot-plug, WireGuard, mTLS, ZFS.
        skeleton-vm = import ./nix/tests/skeleton.nix {
          inherit pkgs;
          inherit (self.packages.${system}) tapelib ascmhl;
          cardImages = self.packages.${system}.card-images;
        };
        # Phase 5.3: web UI behind nginx + Authelia forward-auth, /v1 with a client certificate.
        web-vm = import ./nix/tests/web.nix {
          inherit pkgs;
          inherit (self.packages.${system}) tapelib tapelib-web;
        };
        # Phase 2C: ZFS replica pulls with syncoid, verifies; repair from it.
        replica-vm = import ./nix/tests/replica.nix {
          inherit pkgs;
          inherit (self.packages.${system}) tapelib;
        };
        # File-copy targets without ZFS: Samba share and offline USB disk, with their faults.
        targets-vm = import ./nix/tests/targets.nix {
          inherit pkgs;
          inherit (self.packages.${system}) tapelib;
        };
        # Block-layer faults (dm-error, dm-flakey drop_writes) under card, staging and archive.
        dmfaults-vm = import ./nix/tests/dmfaults.nix {
          inherit pkgs;
          inherit (self.packages.${system}) tapelib;
        };
        # J2: travel stores (laptop disk + gocryptfs vault on a USB SSD), SSD pulled, sync, reclaim.
        travel-vm = import ./nix/tests/travel.nix {
          inherit pkgs;
          inherit (self.packages.${system}) tapelib;
        };
        # D3: a real Immich indexing the originals; three-way dates, push never over a hand edit.
        immich-vm = import ./nix/tests/immich.nix {
          inherit pkgs;
          inherit (self.packages.${system}) tapelib;
        };
        gpunode-vm = import ./nix/tests/gpunode.nix {
          inherit pkgs;
          inherit (self.packages.${system}) tapelib;
        };
        # Phase 2A fault knobs: link (netem, cut, yank, kill -9, clock skew) and nas (power cut,
        # ENOSPC, bit rot + repair, zinject read errors).
        faults-link-vm = import ./nix/tests/faults.nix {
          inherit pkgs;
          inherit (self.packages.${system}) tapelib ascmhl;
          cardImages = self.packages.${system}.card-images;
          part = "link";
        };
        faults-nas-vm = import ./nix/tests/faults.nix {
          inherit pkgs;
          inherit (self.packages.${system}) tapelib ascmhl;
          cardImages = self.packages.${system}.card-images;
          part = "nas";
        };
        probe-samba-vm = import ./nix/tests/probe-samba.nix { inherit pkgs; };
        layout-bench-vm = import ./nix/tests/layout-bench.nix { inherit pkgs; };
        uncached-read-vm = import ./nix/tests/uncached-read.nix {
          inherit pkgs;
          tapelibIo = self.packages.${system}.tapelib-io;
        };
        probe-zfs-vm = import ./nix/tests/probe-zfs.nix {
          inherit pkgs;
          probeZfs = self.packages.${system}.probe-zfs;
        };

        # Exit test (FMEA A14, docs/layout-assessment.md): an archive made by tapelib from every
        # synthetic card snapshot, then checked and every carrier rebuilt byte for byte with
        # standard tools only (bash, coreutils, jq, b3sum, ascmhl) and no tapelib on PATH.
        exit-test = pkgs.runCommand "tapelib-exit-test"
          { nativeBuildInputs = [ self.packages.${system}.tapelib self.packages.${system}.tapelib-testkit ]; } ''
          tapelib-testkit card --out cards ${./crates/tapelib-testkit/cards}/*.toml > /dev/null
          cat > server.toml <<EOF
          root = "$PWD/archive"
          numcopies = 2
          immutability = "none"
          listen = "127.0.0.1:7443"
          [location]
          id = "nas"
          device = "nas"
          domain = "home"
          max_age_days = 7
          [tls]
          ca = "/nonexistent"
          cert = "/nonexistent"
          key = "/nonexistent"
          EOF
          for d in $(find cards -mindepth 2 -maxdepth 2 -type d -name '[0-9]*' | sort); do
            tape import run --config server.toml --assume-read-only \
              --label "$(basename "$(dirname "$d")")-$(basename "$d")" "$d/card" > /dev/null
          done
          env -i PATH=${pkgs.lib.makeBinPath (with pkgs; [ bash coreutils findutils diffutils gnugrep jq b3sum self.packages.${system}.ascmhl ])} \
            bash ${./nix/scripts/exit-test.sh} "$PWD/archive" "$PWD/cards" "$PWD/work" > $out || { cat $out; exit 1; }
          cat $out
        '';

        # The oracle behaves as the plan relies on: `ascmhl-debug verify` checks a read-only
        # tree without writing to it, and fails (exit 11) on a single changed byte.
        ascmhl-oracle = pkgs.runCommand "ascmhl-oracle-check"
          { nativeBuildInputs = [ self.packages.${system}.ascmhl ]; } ''
          mkdir -p card/DCIM && echo frame > card/DCIM/C0001.MP4
          ascmhl create -h xxh64 card > /dev/null
          chmod -R a-w card
          ascmhl-debug verify card
          (cd ${self.packages.${system}.ascmhl}/share/ascmhl && ascmhl-debug xsd-schema-check "$OLDPWD"/card/ascmhl/0001_*.mhl)
          chmod u+w card/DCIM card/DCIM/C0001.MP4 && echo frome > card/DCIM/C0001.MP4
          rc=0; ascmhl-debug verify card || rc=$?
          test "$rc" -eq 11
          touch $out
        '';
      });

      devShells = forAllSystems (system: pkgs:
        let
          # Native media stack (PLAN.md MediaProbe port): libraries tapelib links against.
          gstLibs = with pkgs.gst_all_1; [
            gstreamer
            gst-plugins-base
            gst-plugins-good
            gst-plugins-bad
            gst-libav # LGPL ffmpeg codecs: ProRes/DNxHR encoders, software decoders
          ];
          # External tools: oracles and fixture generators for tests and Phase 0 evidence only
          # (PLAN.md Invariant 14). tapelib never shells out to them at runtime.
          oracles = with pkgs; [
            exiftool
            ffmpeg
            mediainfo
            exiv2 # optional external fallback reader (`tapelib-matrix --exiv2`); GPL, never linked
            b3sum
            xxhash
            minisign
            ddrescue
            zbar # QR decoding oracle for the clock-measurement helper
            fio # throughput baseline (Phase 0.7)
            iperf3
            self.packages.${system}.ascmhl
          ];
        in
        {
          default = pkgs.mkShell ({
            packages = with pkgs; [
              # Rust toolchain, pinned through flake.lock
              cargo
              rustc
              clippy
              rustfmt
              rust-analyzer
              cargo-deny
              cargo-fuzz
              cargo-nextest
              cargo-sweep # prune stale artifacts: target/ otherwise only grows
              pkg-config
              jq
              # Web UI (apps/tapelib-web) and its Playwright e2e tests
              nodejs_22
            ] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.dbus ] ++ gstLibs ++ oracles;
            RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
          } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            PLAYWRIGHT_BROWSERS_PATH = "${pkgs.playwright-driver.browsers}";
            PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS = "true";
          });

          desktop = let
            isLinux = pkgs.stdenv.hostPlatform.isLinux;
            guiLibs = pkgs.lib.optionals isLinux (with pkgs; [
              fontconfig
              freetype
              libxkbcommon
              wayland
              libxcb
              libx11
              vulkan-loader
            ]) ++ [ pkgs.openssl ];
          in pkgs.mkShell ({
            packages = with pkgs; [
              cargo
              rustc
              clippy
              rustfmt
              rust-analyzer
              cargo-deny
              pkg-config
              jq
            ] ++ pkgs.lib.optionals isLinux [ pkgs.dbus ] ++ gstLibs ++ guiLibs;
            GST_PLUGIN_SYSTEM_PATH_1_0 = pkgs.lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" gstLibs;
            RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
          } // pkgs.lib.optionalAttrs isLinux {
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath guiLibs;
          });
        });

      nixosModules = {
        server = ./nix/modules/server.nix;
        agent = ./nix/modules/agent.nix;
        replica = ./nix/modules/replica.nix;
        worker = ./nix/modules/worker.nix;
        analyzer = ./nix/modules/analyzer.nix;
        web = ./nix/modules/web.nix;
      };

      formatter = forAllSystems (system: pkgs: pkgs.nixpkgs-fmt);
    };
}
