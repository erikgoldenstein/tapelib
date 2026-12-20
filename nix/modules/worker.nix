# NixOS module: tapelib-worker on the GPU node (or any machine), pulling derivative jobs from
# the server (PLAN 2D). It holds a worker certificate only: it can read originals and upload
# derivatives, never change an original (Inv. 10). Scratch lives in the state directory.
{ config, lib, pkgs, ... }:

let
  cfg = config.services.tapelib-worker;
  toml = pkgs.formats.toml { };
  conf = toml.generate "worker.toml" ({
    server = { inherit (cfg.server) url ca cert key; };
    scratch = cfg.scratch;
    interval_s = cfg.intervalSeconds;
    concurrency = cfg.concurrency;
  } // lib.optionalAttrs (cfg.recipes != null) { inherit (cfg) recipes; });
in
{
  options.services.tapelib-worker = {
    enable = lib.mkEnableOption "tapelib derivative worker (proxies, sprites, waveforms, HLS, thumbnails)";
    package = lib.mkOption { type = lib.types.package; };
    scratch = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/tapelib-worker/scratch";
      description = "Scratch directory for derivative transcoding.";
    };
    server = {
      url = lib.mkOption { type = lib.types.str; example = "https://nas:7443"; };
      ca = lib.mkOption { type = lib.types.path; };
      cert = lib.mkOption { type = lib.types.path; };
      key = lib.mkOption { type = lib.types.path; };
    };
    recipes = lib.mkOption {
      type = lib.types.nullOr (lib.types.listOf lib.types.str);
      default = null;
      description = "Recipes to make; null makes everything the worker knows (the default proxy, sprite-160, waveform, hls-720, thumb-512).";
    };
    intervalSeconds = lib.mkOption { type = lib.types.ints.positive; default = 30; };
    concurrency = {
      video = lib.mkOption { type = lib.types.ints.positive; default = 1; description = "Video originals at once."; };
      light = lib.mkOption { type = lib.types.ints.positive; default = 4; description = "Photos and audio at once."; };
    };
  };

  config = lib.mkIf cfg.enable {
    users.users.tapelib-worker = { isSystemUser = true; group = "tapelib-worker"; extraGroups = [ "video" "render" ]; };
    users.groups.tapelib-worker = { };
    systemd.services.tapelib-worker = {
      description = "tapelib derivative worker";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/tapelib-worker --config ${conf}";
        User = "tapelib-worker";
        StateDirectory = "tapelib-worker";
        Restart = "always";
        RestartSec = 5;
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        ReadWritePaths = [ "/var/lib/tapelib-worker" cfg.scratch ];
        PrivateTmp = true;
        Nice = 10;
        IOSchedulingClass = "idle";
      };
    };
  };
}
