{ lib, rustPlatform, pkg-config, makeWrapper, gst_all_1, ffmpeg, exiftool, mediainfo, exiv2 }:

let
  fs = lib.fileset;
  gstPlugins = with gst_all_1; [ gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad ];
  # The matrix runs the oracles itself (evidence tool, PLAN.md Invariant 14).
  oracles = [ ffmpeg exiftool mediainfo ];
in
rustPlatform.buildRustPackage {
  pname = "tapelib-matrix";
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

  cargoBuildFlags = [ "-p" "tapelib-matrix" ];
  cargoTestFlags = [ "-p" "tapelib-matrix" ];

  nativeBuildInputs = [ pkg-config makeWrapper ];
  buildInputs = gstPlugins;
  # exiv2 (GPL) only for testing the optional `--exiv2` fallback: it is run as a separate
  # program, never linked, and deliberately not put on the wrapped PATH.
  nativeCheckInputs = oracles ++ [ exiv2 ];

  postInstall = ''
    wrapProgram $out/bin/tapelib-matrix \
      --prefix GST_PLUGIN_SYSTEM_PATH_1_0 : ${lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" gstPlugins} \
      --prefix PATH : ${lib.makeBinPath oracles}
  '';

  meta.mainProgram = "tapelib-matrix";
}
