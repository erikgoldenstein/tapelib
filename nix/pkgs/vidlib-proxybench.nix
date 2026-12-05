{ lib, rustPlatform, pkg-config, makeWrapper, gst_all_1, ffmpeg }:

let
  fs = lib.fileset;
  gstPlugins = with gst_all_1; [ gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav ];
  # ffmpeg only generates test fixtures; the benchmark itself is GStreamer.
  oracles = [ ffmpeg ];
in
rustPlatform.buildRustPackage {
  pname = "vidlib-proxybench";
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

  cargoBuildFlags = [ "-p" "vidlib-proxybench" ];
  cargoTestFlags = [ "-p" "vidlib-proxybench" ];

  nativeBuildInputs = [ pkg-config makeWrapper ];
  buildInputs = gstPlugins;
  nativeCheckInputs = oracles;

  postInstall = ''
    wrapProgram $out/bin/vidlib-proxybench \
      --prefix GST_PLUGIN_SYSTEM_PATH_1_0 : ${lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" gstPlugins}
  '';

  meta.mainProgram = "vidlib-proxybench";
}
