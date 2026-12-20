{ lib, rustPlatform, b3sum, ffmpeg, exiftool }:

let
  fs = lib.fileset;
in
rustPlatform.buildRustPackage {
  pname = "tapelib-fixtures";
  version = "0.0.0";

  src = fs.toSource {
    root = ../..;
    fileset = fs.unions [
      ../../Cargo.toml
      ../../Cargo.lock
      ../../crates
      (fs.maybeMissing ../../apps)
      (fs.maybeMissing ../../adapters)
      (fs.maybeMissing ../../tools)
    ];
  };
  cargoLock.lockFile = ../../Cargo.lock;

  cargoBuildFlags = [ "-p" "tapelib-fixtures" ];
  cargoTestFlags = [ "-p" "tapelib-fixtures" ];
  # Integration tests use the oracles: b3sum checks inventories, ffmpeg and exiftool build
  # clock-evidence fixtures.
  nativeCheckInputs = [ b3sum ffmpeg exiftool ];

  meta.mainProgram = "tapelib-fixtures";
}
