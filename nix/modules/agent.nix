# NixOS module: vidlib-agent watching for cards on the laptop.
{ config, lib, pkgs, ... }:

let
  cfg = config.services.vidlib-agent;
  toml = pkgs.formats.toml { };
in
{
  options.services.vidlib-agent = {
    enable = lib.mkEnableOption "vidlib-agent (watch mode)";
    package = lib.mkOption { type = lib.types.package; };
    settings = lib.mkOption { type = toml.type; description = "agent.toml"; };
  };

  config = lib.mkIf cfg.enable {
    services.udisks2.enable = true;
    users.users.vidlib-agent = { isSystemUser = true; group = "vidlib-agent"; extraGroups = [ "storage" ]; };
    users.groups.vidlib-agent = { };
    # Mount removable media through UDisks without a session (read-only is enforced by vidlib).
    security.polkit.enable = true;
    security.polkit.extraConfig = ''
      polkit.addRule(function(action, subject) {
        if (subject.user == "vidlib-agent" &&
            (action.id.indexOf("org.freedesktop.udisks2.filesystem-mount") == 0 ||
             action.id == "org.freedesktop.udisks2.filesystem-unmount-others")) {
          return polkit.Result.YES;
        }
      });
    '';
    environment.etc."vidlib/agent.toml".source = toml.generate "agent.toml" cfg.settings;
    environment.systemPackages = [ cfg.package ];
    systemd.services.vidlib-agent = {
      description = "vidlib agent (cards in, protection levels out)";
      wantedBy = [ "multi-user.target" ];
      after = [ "udisks2.service" "network-online.target" ];
      wants = [ "udisks2.service" ];
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/vidlib-agent --config /etc/vidlib/agent.toml watch";
        User = "vidlib-agent";
        StateDirectory = "vidlib-agent";
        Restart = "always";
        RestartSec = 2;
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        # The send drop folder (projects are moved to sent/ or rejected/ after sending).
        ReadWritePaths = [ "/var/lib/vidlib-agent" ] ++ lib.optional (cfg.settings ? send) cfg.settings.send.drop;
        PrivateTmp = true;
      };
    };
  };
}
