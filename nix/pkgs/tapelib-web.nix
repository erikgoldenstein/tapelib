# The web UI (apps/tapelib-web) as static files: serve them and forward /v1 (nix/modules/web.nix).
{ lib, buildNpmPackage, nodejs_22, gitRev ? "dev" }:

buildNpmPackage {
  pname = "tapelib-web";
  version = "0.0.0";
  nodejs = nodejs_22;
  src = lib.fileset.toSource {
    root = ../../apps/tapelib-web;
    fileset = lib.fileset.unions [
      ../../apps/tapelib-web/package.json
      ../../apps/tapelib-web/package-lock.json
      ../../apps/tapelib-web/.npmrc
      ../../apps/tapelib-web/vite.config.ts
      ../../apps/tapelib-web/tsconfig.json
      ../../apps/tapelib-web/src
      ../../apps/tapelib-web/static
    ];
  };
  # After changing package-lock.json: nix run nixpkgs#prefetch-npm-deps apps/tapelib-web/package-lock.json
  npmDepsHash = "sha256-UM9BdGkdQeS4abzmoR/6AHn1YOa93uWlQ8i2nVIYhd8=";
  # Browsers come from the dev shell for e2e tests; the build needs none.
  env = {
    PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD = "1";
    VITE_TAPELIB_GIT_REV = gitRev;
  };
  installPhase = ''
    runHook preInstall
    cp -r build $out
    runHook postInstall
  '';
  meta.description = "tapelib web UI (static single-page app)";
}
