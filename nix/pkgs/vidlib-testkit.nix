{ lib, rustPlatform, makeWrapper, ffmpeg, b3sum, exiftool }:

let
  fs = lib.fileset;
in
rustPlatform.buildRustPackage {
  pname = "vidlib-testkit";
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

  cargoBuildFlags = [ "-p" "vidlib-testkit" ];
  cargoTestFlags = [ "-p" "vidlib-testkit" ];
  nativeBuildInputs = [ makeWrapper ];
  # Oracles: b3sum, ffprobe and exiftool check the generated cards against their truth.
  nativeCheckInputs = [ ffmpeg b3sum exiftool ];

  # ffmpeg is the fixture generator (a test tool, never part of vidlib at runtime).
  postInstall = ''
    wrapProgram $out/bin/vidlib-testkit --prefix PATH : ${lib.makeBinPath [ ffmpeg ]}
  '';

  meta.mainProgram = "vidlib-testkit";
}
