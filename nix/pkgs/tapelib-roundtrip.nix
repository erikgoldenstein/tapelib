{ lib, rustPlatform, makeWrapper, ffmpeg }:

let
  fs = lib.fileset;
in
rustPlatform.buildRustPackage {
  pname = "tapelib-roundtrip";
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

  cargoBuildFlags = [ "-p" "tapelib-roundtrip" ];
  cargoTestFlags = [ "-p" "tapelib-roundtrip" ];

  nativeBuildInputs = [ makeWrapper ];
  # ffmpeg generates the fixtures, renders the reference and decodes renders (evidence tool,
  # PLAN.md Invariant 14).
  nativeCheckInputs = [ ffmpeg ];

  postInstall = ''
    wrapProgram $out/bin/tapelib-roundtrip --prefix PATH : ${lib.makeBinPath [ ffmpeg ]}
  '';

  meta.mainProgram = "tapelib-roundtrip";
}
