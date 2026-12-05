{
  description = "vidlib — custody and organization layer for footage captured on external devices";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f system (import nixpkgs { inherit system; }));
    in
    {
      packages = forAllSystems (system: pkgs: {
        ascmhl = pkgs.callPackage ./nix/pkgs/ascmhl.nix { };
      });

      checks = forAllSystems (system: pkgs: {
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
          # External tools: oracles and fixture generators for tests and Phase 0 evidence only
          # (PLAN.md Invariant 14). vidlib never shells out to them at runtime.
          oracles = with pkgs; [
            exiftool
            ffmpeg
            mediainfo
            b3sum
            xxHash
            ddrescue
            zbar # QR decoding oracle for the clock-measurement helper
            self.packages.${system}.ascmhl
          ];
        in
        {
          default = pkgs.mkShell {
            packages = with pkgs; [
              # Rust toolchain, pinned through flake.lock
              cargo
              rustc
              clippy
              rustfmt
              rust-analyzer
              cargo-deny
              cargo-nextest
              pkg-config
              jq
            ] ++ oracles;

            RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
          };
        });

      formatter = forAllSystems (system: pkgs: pkgs.nixpkgs-fmt);
    };
}
