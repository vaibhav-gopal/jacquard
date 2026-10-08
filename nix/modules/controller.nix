# The Jacquard controller for NixOS (DESIGN.md §12, §16): the
# `jacquard controller` daemon plus the signed fleet binary cache (harmonia,
# which serves this machine's store and signs paths on the fly).
#
# Agents point at it with the layer options
#   services.jacquard.agent.controllerUrl = "http://<controller>:7840";
#   services.jacquard.agent.cache = { url = "http://<controller>:5000"; publicKey = "…"; };
#
# The flake's `nixosModules.controller` sets `package` to the Jacquard of the
# same revision; this file alone needs it set explicitly.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.jacquard.controller;
in
{
  options.services.jacquard.controller = {
    enable = lib.mkEnableOption "the Jacquard controller";
    package = lib.mkOption {
      type = lib.types.package;
      description = "The Jacquard package (provides `bin/jacquard`).";
    };
    machines = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "github:vaibhav-gopal/dotfiles?dir=nix";
      description = "Machine source flake to poll. Unset: manual releases only.";
    };
    pollInterval = lib.mkOption {
      type = lib.types.ints.positive;
      default = 60;
      description = "Seconds between polls of the machine source.";
    };
    address = lib.mkOption {
      type = lib.types.str;
      default = "0.0.0.0";
      description = "Address the API listens on (keep it on the tailnet).";
    };
    port = lib.mkOption {
      type = lib.types.port;
      default = 7840;
      description = "API port.";
    };
    allow = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = {
        vgkraken = "192.168.1.20";
      };
      description = ''
        Identify agents by source IP (machine → IP) instead of Tailscale
        `WhoIs`. Only for networks without a tailnet.
      '';
    };
    admins = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "vaibhav@github" ];
      description = ''
        Tailnet logins allowed to run typed actions (release, approve,
        rollback, restart, health, logs) from the dashboard or API. Everyone
        else is denied. Serve the dashboard with
        `tailscale serve --bg http://127.0.0.1:<port>`, which identifies the
        user (`Tailscale-User-Login`).
      '';
    };
    actionTimeout = lib.mkOption {
      type = lib.types.ints.positive;
      default = 120;
      description = "Default and longest timeout of a typed action, in seconds.";
    };
    notify = {
      ntfy = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        example = [ "https://ntfy.sh/my-fleet" ];
        description = "ntfy topic URLs told about failures, pending approvals and rollbacks.";
      };
      webhook = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [ ];
        description = "URLs that get a JSON POST for failures, pending approvals and rollbacks.";
      };
    };
    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Open the API and cache ports.";
    };
    cache = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Serve this machine's store as the signed fleet cache (harmonia).";
      };
      port = lib.mkOption {
        type = lib.types.port;
        default = 5000;
        description = "Cache port.";
      };
      signKeyFile = lib.mkOption {
        type = lib.types.str;
        example = "/var/lib/jacquard/cache-key.sec";
        description = ''
          Secret signing key (`nix-store --generate-binary-cache-key`). A
          string path, so the key never enters the Nix store.
        '';
      };
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];

    systemd.services.jacquard-controller = {
      description = "Jacquard controller";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      path = [
        config.nix.package
        pkgs.git
        pkgs.curl
      ];
      serviceConfig = {
        ExecStart = lib.escapeShellArgs (
          [
            (lib.getExe cfg.package)
            "controller"
            "--listen"
            "${cfg.address}:${toString cfg.port}"
            "--poll-interval"
            (toString cfg.pollInterval)
            "--state-dir"
            "/var/lib/jacquard"
            "--action-timeout"
            (toString cfg.actionTimeout)
          ]
          ++ lib.concatMap (a: [
            "--admin"
            a
          ]) cfg.admins
          ++ lib.concatMap (u: [
            "--ntfy"
            u
          ]) cfg.notify.ntfy
          ++ lib.concatMap (u: [
            "--webhook"
            u
          ]) cfg.notify.webhook
          ++ lib.optionals (cfg.machines != null) [
            "--machines"
            cfg.machines
          ]
          ++ lib.concatMap (m: [
            "--allow"
            "${m}=${cfg.allow.${m}}"
          ]) (lib.attrNames cfg.allow)
        );
        StateDirectory = "jacquard";
        Restart = "always";
        RestartSec = 5;
      };
    };

    services.harmonia.cache = lib.mkIf cfg.cache.enable {
      enable = true;
      signKeyPaths = [ cfg.cache.signKeyFile ];
      settings.bind = "[::]:${toString cfg.cache.port}";
    };

    networking.firewall.allowedTCPPorts = lib.mkIf cfg.openFirewall (
      [ cfg.port ] ++ lib.optional cfg.cache.enable cfg.cache.port
    );
  };
}
