# NixOS module: the web UI behind nginx. Every request (the page and /v1) first passes a
# forward-auth check (nginx `auth_request`; Authelia's `/api/authz/auth-request` by default,
# any compatible service works). /v1 is forwarded to tapelib-server with this host's client
# certificate, so the certificate's role is what every signed-in person can do; the person
# (forward auth's `Remote-User`) is passed as `X-Tapelib-User` and named in the journal when the
# server lists this certificate in `tls.trusted_proxies`.
{ config, lib, pkgs, ... }:

let
  cfg = config.services.tapelib-web;
  authz = "/internal/tapelib-authz";
in
{
  options.services.tapelib-web = {
    enable = lib.mkEnableOption "the tapelib web UI";
    package = lib.mkOption { type = lib.types.package; description = "Static UI (tapelib-web)."; };
    hostName = lib.mkOption { type = lib.types.str; example = "tapelib.home.arpa"; };
    server = {
      url = lib.mkOption { type = lib.types.str; default = "https://127.0.0.1:7443"; };
      name = lib.mkOption {
        type = lib.types.str;
        default = "localhost";
        description = "Name on the server's certificate (checked).";
      };
      ca = lib.mkOption { type = lib.types.path; description = "CA of the tapelib PKI."; };
      certificate = lib.mkOption {
        type = lib.types.str;
        description = "Client certificate (`tape pki issue --role admin|reader`), readable by nginx.";
      };
      key = lib.mkOption { type = lib.types.str; description = "Its key, readable by nginx only."; };
    };
    auth = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Require the forward-auth check. Off only on a host nobody else can reach.";
      };
      url = lib.mkOption {
        type = lib.types.str;
        default = "http://127.0.0.1:9091/api/authz/auth-request";
        description = "Forward-auth endpoint: 2xx lets the request through, 401 sends it to `portal`.";
      };
      portal = lib.mkOption {
        type = lib.types.str;
        example = "https://auth.home.arpa/";
        description = "Sign-in page; gets `rd=<the requested URL>`.";
      };
      adminGroup = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional forward-auth Remote-Groups entry required for admin writes; signed-in users outside this group are downgraded to `X-Tapelib-Role: reader` (view-only).";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    services.nginx = {
      enable = true;
      recommendedProxySettings = true;
      # Evaluate adminGroup via an http-level `map` (lazily evaluated at proxy_set_header time,
      # AFTER `auth_request_set $tapelib_groups` runs in the access phase — unlike rewrite-phase `if`).
      # Escape PCRE metacharacters first, then escape backslashes/quotes for nginx's quoted key.
      appendHttpConfig = lib.optionalString (cfg.auth.enable && cfg.auth.adminGroup != null) (
        let
          escapedGroup = lib.replaceStrings [ "\\" "\"" ] [ "\\\\" "\\\"" ] (lib.escapeRegex cfg.auth.adminGroup);
        in
        ''
          map $tapelib_groups $tapelib_role {
            default "reader";
            "~*(^|,)\\s*${escapedGroup}\\s*(,|$)" "";
          }
        ''
      );
      virtualHosts.${cfg.hostName} = {
        root = cfg.package;
        extraConfig = ''
          # The signed-in person, for tapelib-server's journal (`tls.trusted_proxies` there must
          # name this host's certificate). Empty without forward auth; never what the client sent.
          set $tapelib_user "";
        '' + lib.optionalString (!(cfg.auth.enable && cfg.auth.adminGroup != null)) ''
          set $tapelib_role "";
        '' + lib.optionalString cfg.auth.enable ''
          auth_request ${authz};
          auth_request_set $tapelib_user $upstream_http_remote_user;
          auth_request_set $tapelib_groups $upstream_http_remote_groups;
          error_page 401 =302 ${cfg.auth.portal}?rd=$scheme://$http_host$request_uri;
        '';
        locations = {
          # Single-page app: unknown paths are client routes.
          "/".tryFiles = "$uri /index.html";
          "@api_unauthorized" = lib.mkIf cfg.auth.enable {
            extraConfig = ''
              default_type application/json;
              return 401 '{"code":"unauthorized","message":"Session expired — please sign in again."}';
            '';
          };
          "/v1/" = {
            proxyPass = cfg.server.url;
            extraConfig = (lib.optionalString cfg.auth.enable ''
              error_page 401 = @api_unauthorized;
            '') + ''
              proxy_ssl_certificate ${cfg.server.certificate};
              proxy_ssl_certificate_key ${cfg.server.key};
              proxy_ssl_trusted_certificate ${cfg.server.ca};
              proxy_ssl_verify on;
              proxy_ssl_verify_depth 2;
              proxy_ssl_server_name on;
              proxy_ssl_name ${cfg.server.name};
              proxy_set_header X-Tapelib-User $tapelib_user;
              proxy_set_header X-Tapelib-Role $tapelib_role;
              # Uploads (project files) stream through; SSE must not be buffered.
              client_max_body_size 0;
              proxy_request_buffering off;
              proxy_buffering off;
              proxy_read_timeout 1h;
            '';
          };
          ${authz} = lib.mkIf cfg.auth.enable {
            proxyPass = cfg.auth.url;
            extraConfig = ''
              internal;
              proxy_pass_request_body off;
              proxy_set_header Content-Length "";
              proxy_set_header X-Original-Method $request_method;
              proxy_set_header X-Original-URL $scheme://$http_host$request_uri;
              proxy_set_header X-Forwarded-For $remote_addr;
            '';
          };
        };
      };
    };
  };
}
