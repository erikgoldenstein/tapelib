# The vidlib programs (apps/): server, agent, CLI. Tests of the custody crates run with the
# external oracles they compare against (b3sum, ascmhl).
{ lib, rustPlatform, b3sum, ascmhl, sqlite }:

let
  fs = lib.fileset;
  apps = [ "vidlib" "vidlib-server" "vidlib-agent" "vidlib-verifier" "vidlib-worker" "vidlib-render" ];
  tested = [ "vidlib-core" "vidlib-journal" "vidlib-io" "vidlib-mhl" "vidlib-catalog" "vidlib-store" "vidlib-ingest" "vidlib-server" "vidlib-agent" "vidlib-source-folder" ];
  present = builtins.filter (a: builtins.pathExists (../../apps + "/${a}")) apps;
in
rustPlatform.buildRustPackage {
  pname = "vidlib";
  version = "0.0.0";

  src = fs.toSource {
    root = ../..;
    fileset = fs.unions [
      ../../Cargo.toml
      ../../Cargo.lock
      ../../crates
      ../../apps
      ../../adapters
      ../../tools
    ];
  };
  cargoLock.lockFile = ../../Cargo.lock;

  cargoBuildFlags = lib.concatMap (a: [ "-p" a ]) present;
  cargoTestFlags = lib.concatMap (a: [ "-p" a ]) tested;
  # libsqlite3-sys links the system library in the sandbox despite `bundled`.
  buildInputs = [ sqlite ];
  nativeCheckInputs = [ b3sum ascmhl ];
  # The tests bind 127.0.0.1 ports and use /dev/shm.
  __darwinAllowLocalNetworking = true;

  meta.mainProgram = "vidlib";
}
