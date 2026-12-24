# Native GPUI desktop workbench for tapelib (`apps/tapelib-desktop`).
# Kept in its own workspace and Nix package so headless server/worker builds stay lean.
{
  lib,
  stdenv,
  rustPlatform,
  pkg-config,
  makeWrapper,
  gst_all_1,
  fontconfig ? null,
  freetype ? null,
  libxkbcommon ? null,
  wayland ? null,
  libxcb ? null,
  libx11 ? null,
  vulkan-loader ? null,
  openssl,
}:

let
  fs = lib.fileset;
  isLinux = stdenv.hostPlatform.isLinux;
  gstPlugins = with gst_all_1; [
    gstreamer
    gst-plugins-base
    gst-plugins-good
    gst-plugins-bad
    gst-libav
  ];
  runtimeLibs = lib.optionals isLinux [
    wayland
    libxkbcommon
    vulkan-loader
    fontconfig
    freetype
    libxcb
    libx11
  ];
in
rustPlatform.buildRustPackage {
  pname = "tapelib-desktop";
  version = "0.0.0";

  src = fs.toSource {
    root = ../..;
    fileset = fs.difference (fs.unions [
      ../../Cargo.toml
      ../../crates
      ../../adapters
      ../../apps
      ../../tools
    ]) (fs.unions [
      ../../apps/tapelib-web
    ]);
  };

  sourceRoot = "source/apps/tapelib-desktop";
  cargoLock.lockFile = ../../apps/tapelib-desktop/Cargo.lock;

  cargoBuildFlags = [ "-p" "tapelib-desktop" ];
  cargoTestFlags = [ "-p" "tapelib-workbench" ];

  nativeBuildInputs = [
    pkg-config
    makeWrapper
  ];

  buildInputs = [
    openssl
  ] ++ runtimeLibs ++ gstPlugins;

  # Bridge test uses curl; workbench tests don't need GPU.
  doCheck = false;

  postInstall = ''
    wrapProgram $out/bin/tapelib-desktop \
      ${lib.optionalString isLinux "--prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath runtimeLibs} \\"}
      --prefix GST_PLUGIN_SYSTEM_PATH_1_0 : ${lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" gstPlugins}
  '';

  meta = {
    description = "Native GPUI desktop app and NLE bridge for tapelib";
    mainProgram = "tapelib-desktop";
  };
}
