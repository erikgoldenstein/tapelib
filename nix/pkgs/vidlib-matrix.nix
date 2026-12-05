{ lib, rustPlatform, pkg-config, makeWrapper, gst_all_1, ffmpeg, exiftool, mediainfo }:

let
  fs = lib.fileset;
  gstPlugins = with gst_all_1; [ gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad ];
  # The matrix runs the oracles itself (evidence tool, PLAN.md Invariant 14).
  oracles = [ ffmpeg exiftool mediainfo ];
in
rustPlatform.buildRustPackage {
  pname = "vidlib-matrix";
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

  cargoBuildFlags = [ "-p" "vidlib-matrix" ];
  cargoTestFlags = [ "-p" "vidlib-matrix" ];

  nativeBuildInputs = [ pkg-config makeWrapper ];
  buildInputs = gstPlugins;
  nativeCheckInputs = oracles;

  postInstall = ''
    wrapProgram $out/bin/vidlib-matrix \
      --prefix GST_PLUGIN_SYSTEM_PATH_1_0 : ${lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" gstPlugins} \
      --prefix PATH : ${lib.makeBinPath oracles}
  '';

  meta.mainProgram = "vidlib-matrix";
}
