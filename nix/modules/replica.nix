# NixOS module: a ZFS replica that pulls the archive with syncoid and then verifies it with
# vidlib-verifier (PLAN 2C). The copy counts only after the verifier reports (Inv. 3); the
# received datasets are read-only, and the replica holds no credential that can change home.
{ config, lib, pkgs, ... }:

let
  cfg = config.services.vidlib-replica;
  v = cfg.verifier;
in
{
  options.services.vidlib-replica = {
    enable = lib.mkEnableOption "vidlib ZFS replica (syncoid pull + vidlib-verifier)";
    package = lib.mkOption { type = lib.types.package; };
    source = lib.mkOption { type = lib.types.str; example = "root@nas:tank/vidlib"; };
    target = lib.mkOption { type = lib.types.str; example = "backup/vidlib"; };
    sshKey = lib.mkOption { type = lib.types.path; description = "Private key for the pull (copied 0600)."; };
    startAt = lib.mkOption { type = lib.types.str; default = "hourly"; };
    verifier = {
      server = lib.mkOption { type = lib.types.str; };
      location = lib.mkOption { type = lib.types.str; default = "replica"; };
      ca = lib.mkOption { type = lib.types.path; };
      cert = lib.mkOption { type = lib.types.path; };
      key = lib.mkOption { type = lib.types.path; };
      public = lib.mkOption { type = lib.types.nullOr lib.types.path; default = null; description = "Hash-list public key kept from setup."; };
      sample = lib.mkOption { type = lib.types.int; default = 1; description = "Verify every n-th file (1 = all)."; };
    };
  };

  config = lib.mkIf cfg.enable {
    environment.etc."vidlib/replica-ssh-key" = { source = cfg.sshKey; mode = "0600"; };
    environment.systemPackages = [ cfg.package pkgs.sanoid ];
    systemd.services.vidlib-replica = {
      description = "vidlib replica: pull with syncoid, then verify";
      after = [ "network-online.target" "zfs.target" ];
      wants = [ "network-online.target" ];
      startAt = cfg.startAt;
      path = [ config.boot.zfs.package pkgs.sanoid pkgs.openssh pkgs.mbuffer pkgs.lzop pkgs.pv ];
      serviceConfig = { Type = "oneshot"; User = "root"; };
      script = ''
        set -eu
        syncoid --recursive --no-privilege-elevation \
          --sshkey /etc/vidlib/replica-ssh-key --sshoption StrictHostKeyChecking=accept-new \
          ${lib.escapeShellArg cfg.source} ${lib.escapeShellArg cfg.target}
        zfs set readonly=on ${lib.escapeShellArg cfg.target}
        tree=$(zfs get -H -o value mountpoint ${lib.escapeShellArg cfg.target})
        exec ${cfg.package}/bin/vidlib-verifier --tree "$tree" --location ${v.location} \
          --sample ${toString v.sample} ${lib.optionalString (v.public != null) "--public ${v.public}"} \
          --server ${v.server} --ca ${v.ca} --cert ${v.cert} --key ${v.key}
      '';
    };
  };
}
