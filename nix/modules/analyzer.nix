# NixOS module: local GPU/CPU semantic analyzer workers for Tapelib
# (`speech.whisper` ASR + `visual.embed` CLIP/SigLIP + live text-to-vector encoder).
#
# Note: `speech.whisper` and `visual.embed` are opt-in on tapelib-server. Add
# `analysis.enabled_analyzers = [ "speech.whisper" "visual.embed" ];` to
# `services.tapelib-server.settings` on the NAS so jobs are scheduled for these workers.
{ config, lib, pkgs, ... }:

let
  cfg = config.services.tapelib-analyzer;
  serverOpts = {
    url = lib.mkOption { type = lib.types.str; example = "https://10.0.10.209:7443"; };
    ca = lib.mkOption { type = lib.types.str; };
    cert = lib.mkOption { type = lib.types.str; };
    key = lib.mkOption { type = lib.types.str; };
  };
in
{
  options.services.tapelib-analyzer = {
    package = lib.mkOption {
      type = lib.types.package;
      description = "tapelib-analyzers package containing whisper_worker.py and visual_embed_worker.py.";
    };
    user = lib.mkOption {
      type = lib.types.str;
      default = "tapelib-worker";
      description = "System user running the analyzer workers (shares PKI group with tapelib-worker by default).";
    };
    group = lib.mkOption {
      type = lib.types.str;
      default = "tapelib-worker";
    };
    cacheDir = lib.mkOption {
      type = lib.types.str;
      default = "/var/lib/tapelib-analyzer/cache";
      description = "Persistent model cache directory (HuggingFace / CTranslate2 / open_clip weights).";
    };

    whisper = {
      enable = lib.mkEnableOption "Tapelib local Whisper speech transcription analyzer (speech.whisper)";
      server = serverOpts;
      python = lib.mkOption {
        type = lib.types.package;
        default = pkgs.python3.withPackages (ps: [ ps.faster-whisper ]);
        description = "Python interpreter with faster-whisper installed.";
      };
      backend = lib.mkOption {
        type = lib.types.enum [ "auto" "faster-whisper" "whisper-cli" "whisper" ];
        default = "faster-whisper";
      };
      model = lib.mkOption {
        type = lib.types.str;
        default = "small";
        description = "Whisper model size (tiny, base, small, medium, large-v3).";
      };
      device = lib.mkOption {
        type = lib.types.str;
        default = "cuda";
      };
      language = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
      };
      intervalSeconds = lib.mkOption { type = lib.types.ints.positive; default = 20; };
      idleUnloadSeconds = lib.mkOption { type = lib.types.ints.unsigned; default = 600; };
    };

    visual = {
      enable = lib.mkEnableOption "Tapelib local CLIP/SigLIP visual embedding analyzer + live text query encoder (visual.embed)";
      server = serverOpts;
      python = lib.mkOption {
        type = lib.types.package;
        default = pkgs.python3.withPackages (ps: [ ps.pillow ps.torch ps.open-clip-torch ]);
        description = "Python interpreter with open_clip + torch + pillow installed.";
      };
      backend = lib.mkOption {
        type = lib.types.enum [ "auto" "open-clip" "color-hist" ];
        default = "open-clip";
      };
      model = lib.mkOption {
        type = lib.types.str;
        default = "ViT-B-16-SigLIP";
      };
      pretrained = lib.mkOption {
        type = lib.types.str;
        default = "webli";
      };
      device = lib.mkOption {
        type = lib.types.str;
        default = "cuda";
      };
      textEncoderListen = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = "0.0.0.0:18443";
        description = "Optional host:port to serve live POST /encode-text queries for tapelib-server.";
      };
      intervalSeconds = lib.mkOption { type = lib.types.ints.positive; default = 20; };
      idleUnloadSeconds = lib.mkOption { type = lib.types.ints.unsigned; default = 600; };
    };
  };

  config = lib.mkIf (cfg.whisper.enable || cfg.visual.enable) (let
    hasGraphics = config.hardware.graphics.enable or false;
    commonEnv = {
      HF_HOME = "${cfg.cacheDir}/hf";
      XDG_CACHE_HOME = cfg.cacheDir;
      TORCH_HOME = "${cfg.cacheDir}/torch";
    } // lib.optionalAttrs hasGraphics {
      LD_LIBRARY_PATH = "/run/opengl-driver/lib";
    };
  in {
    users.users.${cfg.user} = lib.mkDefault {
      isSystemUser = true;
      group = cfg.group;
      extraGroups = [ "video" "render" ];
    };
    users.groups.${cfg.group} = lib.mkDefault { };

    systemd.tmpfiles.rules = [
      "d ${cfg.cacheDir} 0750 ${cfg.user} ${cfg.group} - -"
    ];

    systemd.services.tapelib-analyzer-whisper = lib.mkIf cfg.whisper.enable {
      description = "Tapelib local Whisper speech transcription analyzer (speech.whisper)";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      wantedBy = [ "multi-user.target" ];
      environment = commonEnv;
      unitConfig.ConditionPathExists = cfg.whisper.server.cert;
      serviceConfig = {
        ExecStart = lib.escapeShellArgs (
          [
            "${cfg.whisper.python}/bin/python3"
            "${cfg.package}/share/tapelib-analyzers/whisper_worker.py"
            "--server" cfg.whisper.server.url
            "--ca" cfg.whisper.server.ca
            "--cert" cfg.whisper.server.cert
            "--key" cfg.whisper.server.key
            "--backend" cfg.whisper.backend
            "--model" cfg.whisper.model
            "--device" cfg.whisper.device
            "--interval" (toString cfg.whisper.intervalSeconds)
            "--idle-unload-s" (toString cfg.whisper.idleUnloadSeconds)
            "--daemon"
          ] ++ lib.optionals (cfg.whisper.language != null) [ "--language" cfg.whisper.language ]
        );
        User = cfg.user;
        Group = cfg.group;
        SupplementaryGroups = [ "video" "render" ];
        Restart = "always";
        RestartSec = 10;
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        ReadWritePaths = [ cfg.cacheDir ];
        PrivateTmp = true;
        Nice = 12;
        IOSchedulingClass = "idle";
      };
    };

    systemd.services.tapelib-analyzer-visual = lib.mkIf cfg.visual.enable {
      description = "Tapelib local CLIP/SigLIP visual embedding analyzer & live text encoder (visual.embed)";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      wantedBy = [ "multi-user.target" ];
      environment = commonEnv;
      unitConfig.ConditionPathExists = cfg.visual.server.cert;
      serviceConfig = {
        ExecStart = lib.escapeShellArgs (
          [
            "${cfg.visual.python}/bin/python3"
            "${cfg.package}/share/tapelib-analyzers/visual_embed_worker.py"
            "--server" cfg.visual.server.url
            "--ca" cfg.visual.server.ca
            "--cert" cfg.visual.server.cert
            "--key" cfg.visual.server.key
            "--backend" cfg.visual.backend
            "--model" cfg.visual.model
            "--pretrained" cfg.visual.pretrained
            "--device" cfg.visual.device
            "--interval" (toString cfg.visual.intervalSeconds)
            "--idle-unload-s" (toString cfg.visual.idleUnloadSeconds)
            "--daemon"
          ] ++ lib.optionals (cfg.visual.textEncoderListen != null) [
            "--serve-text-encoder" cfg.visual.textEncoderListen
          ]
        );
        User = cfg.user;
        Group = cfg.group;
        SupplementaryGroups = [ "video" "render" ];
        Restart = "always";
        RestartSec = 10;
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        ReadWritePaths = [ cfg.cacheDir ];
        PrivateTmp = true;
        Nice = 12;
        IOSchedulingClass = "idle";
      };
    };
  });
}
