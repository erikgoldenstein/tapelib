# NixOS module: tapelib-agent watching for cards on the laptop.
{ config, lib, pkgs, ... }:

let
  cfg = config.services.tapelib-agent;
  toml = pkgs.formats.toml { };
  localTravelRoots = lib.filter
    (r: !(lib.hasPrefix "/mnt/" r || lib.hasPrefix "/media/" r || lib.hasPrefix "/run/media/" r))
    (map (t: t.root) (cfg.settings.travel or [ ]));
in
{
  options.services.tapelib-agent = {
    enable = lib.mkEnableOption "tapelib-agent (watch mode)";
    package = lib.mkOption { type = lib.types.package; };
    settings = lib.mkOption { type = toml.type; description = "agent.toml"; };
  };

  config = lib.mkIf cfg.enable {
    services.udisks2.enable = true;
    users.users.tapelib-agent = { isSystemUser = true; group = "tapelib-agent"; extraGroups = [ "storage" ]; };
    users.groups.tapelib-agent = { };
    # Create non-removable local travel roots at boot so ReadWritePaths binds them writable
    # on first start (removable /mnt, /media, /run/media roots stay optional via `-`).
    systemd.tmpfiles.rules =
      map (r: "d ${r} 0750 tapelib-agent tapelib-agent -") localTravelRoots;
    # Mount removable media through UDisks without a session (read-only is enforced by tapelib).
    security.polkit.enable = true;
    security.polkit.extraConfig = ''
      polkit.addRule(function(action, subject) {
        if (subject.user == "tapelib-agent" &&
            (action.id.indexOf("org.freedesktop.udisks2.filesystem-mount") == 0 ||
             action.id == "org.freedesktop.udisks2.filesystem-unmount-others")) {
          return polkit.Result.YES;
        }
      });
    '';
    environment.etc."tapelib/agent.toml".source = toml.generate "agent.toml" cfg.settings;
    environment.systemPackages = [ cfg.package ];
    systemd.services.tapelib-agent = {
      description = "tapelib agent (cards in, protection levels out)";
      wantedBy = [ "multi-user.target" ];
      after = [ "udisks2.service" "network-online.target" ];
      wants = [ "udisks2.service" ];
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/tapelib-agent --config /etc/tapelib/agent.toml watch";
        User = "tapelib-agent";
        StateDirectory = "tapelib-agent";
        Restart = "always";
        RestartSec = 2;
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        # The send drop folder and any configured travel store roots (optional `-` prefix lets
        # removable/unmounted travel paths stay absent at service start without failing the unit).
        ReadWritePaths = [ "/var/lib/tapelib-agent" ]
          ++ lib.optional (cfg.settings ? send) cfg.settings.send.drop
          ++ map (t: "-${t.root}") (cfg.settings.travel or [ ]);
        PrivateTmp = true;
      };
    };
  };
}
