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
    deployments = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "github:vaibhav-gopal/vg-deployments";
      description = "Deployments source flake to poll too: its app units join each release. Needs `machines`.";
    };
    builders = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = {
        aarch64-linux = "ssh-ng://vgkraken";
      };
      description = ''
        Remote builders by Nix system (store URIs). Builds for other systems
        run here. A machine whose builder is unreachable waits; the rest of
        the release proceeds.
      '';
    };
    agentTags = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ "tag:jacquard" ];
      description = "Tailscale tags an agent's node must carry (any one of them). Ignored with `allow`.";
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
        # ssh-ng:// builders.
        pkgs.openssh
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
          ]
          ++ lib.optionals (cfg.machines != null) [
            "--machines"
            cfg.machines
          ]
          ++ lib.optionals (cfg.deployments != null) [
            "--deployments"
            cfg.deployments
          ]
          ++ lib.concatMap (s: [
            "--builder"
            "${s}=${cfg.builders.${s}}"
          ]) (lib.attrNames cfg.builders)
          ++ lib.concatMap (t: [
            "--agent-tag"
            t
          ]) cfg.agentTags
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
