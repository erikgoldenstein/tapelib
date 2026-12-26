# NixOS module: tapelib-server on the NAS.
{ config, lib, pkgs, ... }:

let
  cfg = config.services.tapelib-server;
  toml = pkgs.formats.toml { };
in
{
  options.services.tapelib-server = {
    enable = lib.mkEnableOption "tapelib-server";
    package = lib.mkOption { type = lib.types.package; };
    settings = lib.mkOption {
      type = toml.type;
      description = "server.toml (see apps/tapelib-server/src/config.rs).";
    };
    environment = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = "Extra environment (tests: TAPELIB_FAILPOINT).";
    };
  };

  config = lib.mkIf cfg.enable (let
    useZfs = (cfg.settings.immutability or "none") == "zfs";
    hasGraphics = config.hardware.graphics.enable or false;
  in {
    users.users.tapelib = {
      isSystemUser = true;
      group = "tapelib";
      extraGroups = [ "video" "render" ];
    };
    users.groups.tapelib = { };
    environment.etc."tapelib/server.toml".source = toml.generate "server.toml" cfg.settings;
    environment.systemPackages = [ cfg.package ];
    # The CLI opens the archive too (verify, import): same library path as the service.
    environment.variables = lib.optionalAttrs useZfs {
      TAPELIB_LIBZFS_DIR = "${config.boot.zfs.package}/lib";
    };

    systemd.services.tapelib-server = {
      description = "tapelib server";
      wantedBy = [ "multi-user.target" ];
      after = [ "network-online.target" ] ++ lib.optional useZfs "zfs.target";
      wants = [ "network-online.target" ];
      environment = { RUST_LOG = "info"; }
        // lib.optionalAttrs useZfs { TAPELIB_LIBZFS_DIR = "${config.boot.zfs.package}/lib"; }
        // lib.optionalAttrs hasGraphics {
          LIBVA_DRIVERS_PATH = "/run/opengl-driver/lib/dri";
          LD_LIBRARY_PATH = "/run/opengl-driver/lib";
        }
        // cfg.environment;
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/tapelib-server --config /etc/tapelib/server.toml";
        # Runs as root (systemd's default) for ZFS snapshot/hold management; the archive tree is
        # the only writable path, and child `tape` media subprocesses drop privileges to `tapelib`.
        # Do NOT set `User = "root"` explicitly alongside `NoNewPrivileges = true`: systemd 256+
        # strips `CAP_SETUID` from `CapEff`/`CapPrm` when both are set, causing child `setuid`
        # to fail with EPERM.
        SupplementaryGroups = [ "video" "render" ];
        Restart = "always";
        RestartSec = 2;
        ProtectSystem = "strict";
        ReadWritePaths = [ (toString cfg.settings.root) "-/dev/zfs" "-/dev/dri" ];
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        ProtectKernelTunables = true;
        ProtectControlGroups = true;
        RestrictSUIDSGID = true;
        LockPersonality = true;
        # Child `tape` media subprocesses use GStreamer codecs (liborc/openh264/libav).
        LimitNOFILE = 65536;
      };
    };
  });
}
