# The tapelib programs (apps/): server, agent, verifier, worker, CLI. Tests of the custody crates
# run with the external oracles they compare against (b3sum, ascmhl).
{ lib, rustPlatform, pkg-config, makeWrapper, gst_all_1, b3sum, ascmhl, sqlite, minisign }:

let
  fs = lib.fileset;
  apps = [ "tapelib" "tapelib-server" "tapelib-agent" "tapelib-verifier" "tapelib-worker" "tapelib-render" ];
  tested = [ "tapelib-core" "tapelib-journal" "tapelib-io" "tapelib-mhl" "tapelib-catalog" "tapelib-store" "tapelib-ingest" "tapelib-server" "tapelib-agent" "tapelib-source-folder" ];
  present = builtins.filter (a: builtins.pathExists (../../apps + "/${a}")) apps;
  # The worker's media stack (LGPL GStreamer; gst-libav for ProRes/DNxHR, openh264 in -bad).
  gstPlugins = with gst_all_1; [ gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav ];
in
rustPlatform.buildRustPackage {
  pname = "tapelib";
  version = "0.0.0";

  src = fs.toSource {
    root = ../..;
    fileset = fs.difference (fs.unions [
      ../../Cargo.toml
      ../../Cargo.lock
      ../../crates
      ../../apps
      ../../adapters
      ../../tools
    ]) (fs.unions [
      ../../apps/tapelib-desktop
    ]);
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
  '') [ "tapelib" "tapelib-worker" "tapelib-render" ];

  meta.mainProgram = "tapelib";
}
