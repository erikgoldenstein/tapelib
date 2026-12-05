{ lib, rustPlatform, b3sum }:

let
  fs = lib.fileset;
in
rustPlatform.buildRustPackage {
  pname = "vidlib-fixtures";
  version = "0.0.0";

  src = fs.toSource {
    root = ../..;
    fileset = fs.unions [
      ../../Cargo.toml
      ../../Cargo.lock
      ../../crates
    ];
  };
  cargoLock.lockFile = ../../Cargo.lock;

  cargoBuildFlags = [ "-p" "vidlib-fixtures" ];
  cargoTestFlags = [ "-p" "vidlib-fixtures" ];
  # Integration tests check the inventory with the external b3sum.
  nativeCheckInputs = [ b3sum ];

  meta.mainProgram = "vidlib-fixtures";
}
