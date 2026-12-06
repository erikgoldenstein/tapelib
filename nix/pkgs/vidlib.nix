# The vidlib programs (apps/): server, agent, verifier, worker, CLI. Tests of the custody crates
# run with the external oracles they compare against (b3sum, ascmhl).
{ lib, rustPlatform, pkg-config, makeWrapper, gst_all_1, b3sum, ascmhl, sqlite, minisign }:

let
  fs = lib.fileset;
  apps = [ "vidlib" "vidlib-server" "vidlib-agent" "vidlib-verifier" "vidlib-worker" "vidlib-render" ];
  tested = [ "vidlib-core" "vidlib-journal" "vidlib-io" "vidlib-mhl" "vidlib-catalog" "vidlib-store" "vidlib-ingest" "vidlib-server" "vidlib-agent" "vidlib-source-folder" ];
  present = builtins.filter (a: builtins.pathExists (../../apps + "/${a}")) apps;
  # The worker's media stack (LGPL GStreamer; gst-libav for ProRes/DNxHR, openh264 in -bad).
  gstPlugins = with gst_all_1; [ gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav ];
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
  nativeBuildInputs = [ pkg-config makeWrapper ];
  # libsqlite3-sys links the system library in the sandbox despite `bundled`.
  buildInputs = [ sqlite ] ++ gstPlugins;
  nativeCheckInputs = [ b3sum ascmhl minisign ];

  postInstall = lib.concatMapStrings (b: lib.optionalString (builtins.elem b present) ''
    wrapProgram $out/bin/${b} \
      --prefix GST_PLUGIN_SYSTEM_PATH_1_0 : ${lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" gstPlugins}
  '') [ "vidlib" "vidlib-worker" "vidlib-render" ];

  meta.mainProgram = "vidlib";
}
