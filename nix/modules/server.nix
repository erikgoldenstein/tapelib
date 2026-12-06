# NixOS module: vidlib-server on the NAS.
{ config, lib, pkgs, ... }:

let
  cfg = config.services.vidlib-server;
  toml = pkgs.formats.toml { };
in
{
  options.services.vidlib-server = {
    enable = lib.mkEnableOption "vidlib-server";
    package = lib.mkOption { type = lib.types.package; };
    settings = lib.mkOption {
      type = toml.type;
      description = "server.toml (see apps/vidlib-server/src/config.rs).";
    };
    environment = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = "Extra environment (tests: VIDLIB_FAILPOINT).";
    };
  };

  config = lib.mkIf cfg.enable {
    users.users.vidlib = { isSystemUser = true; group = "vidlib"; };
    users.groups.vidlib = { };
    environment.etc."vidlib/server.toml".source = toml.generate "server.toml" cfg.settings;
    environment.systemPackages = [ cfg.package ];
    # The CLI opens the archive too (verify, import): same library path as the service.
    environment.variables.VIDLIB_LIBZFS_DIR = "${config.boot.zfs.package}/lib";

    systemd.services.vidlib-server = {
      description = "vidlib server";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" "zfs.target" ];
      wants = [ "network-online.target" ];
      environment = { RUST_LOG = "info"; VIDLIB_LIBZFS_DIR = "${config.boot.zfs.package}/lib"; } // cfg.environment;
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/vidlib-server --config /etc/vidlib/server.toml";
        # ZFS snapshots and holds need the dataset delegation or root; the archive tree is
        # the only writable path.
        User = "root";
        Restart = "always";
        RestartSec = 2;
        ProtectSystem = "strict";
        ReadWritePaths = [ (toString cfg.settings.root) "-/dev/zfs" ];
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        ProtectKernelTunables = true;
        ProtectControlGroups = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        LimitNOFILE = 65536;
      };
    };
  };
}
