# The web UI (apps/vidlib-web) as static files: serve them and forward /v1 (nix/modules/web.nix).
{ lib, buildNpmPackage, nodejs_22 }:

buildNpmPackage {
  pname = "vidlib-web";
  version = "0.0.0";
  nodejs = nodejs_22;
  src = lib.fileset.toSource {
    root = ../../apps/vidlib-web;
    fileset = lib.fileset.unions [
      ../../apps/vidlib-web/package.json
      ../../apps/vidlib-web/package-lock.json
      ../../apps/vidlib-web/.npmrc
      ../../apps/vidlib-web/vite.config.ts
      ../../apps/vidlib-web/tsconfig.json
      ../../apps/vidlib-web/src
      ../../apps/vidlib-web/static
    ];
  };
  # After changing package-lock.json: nix run nixpkgs#prefetch-npm-deps apps/vidlib-web/package-lock.json
  npmDepsHash = "sha256-5RTvVWzc+i3XNj36aD6W7xqCSztK7+IqQfAlgzQ0Be4=";
  # Browsers come from the dev shell for e2e tests; the build needs none.
  env.PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD = "1";
  installPhase = ''
    runHook preInstall
    cp -r build $out
    runHook postInstall
  '';
  meta.description = "vidlib web UI (static single-page app)";
}
