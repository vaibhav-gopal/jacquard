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
#
# tend: Jacquard / Modules / Controller module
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
      description = "Seconds between polls (sources, watched inputs, schedules).";
    };
    deployments = {
      url = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "git@github.com:vaibhav-gopal/vg-deployments.git";
        description = ''
          The deployments repo (git URL). The controller clones it, releases
          its apps, and bumps its inputs (committing only `flake.lock`).
        '';
      };
      branch = lib.mkOption {
        type = lib.types.str;
        default = "main";
        description = "The branch releases come from.";
      };
      deployKeyFile = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "SSH deploy key with write access to the deployments repo only (a string path, kept out of the store).";
      };
    };
    watch = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [
        "alfred:checks"
        "hello"
      ];
      description = ''
        Deployments-repo inputs to bump when their upstream moves
        (`INPUT`, or `INPUT:checks` to wait for GitHub checks).
      '';
    };
    schedule = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = {
        nixpkgs = "1w";
      };
      description = ''
        Inputs bumped on a timer (`EVERY[:auto|approve]`); their releases
        wait for approval unless `:auto`.
      '';
    };
    githubHeadersFile = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Request headers for the GitHub checks gate (e.g. a read-only token).";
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
    allowHosts = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ ".tail.example.org" ];
      description = ''
        Host names the API answers to besides IPs, localhost, MagicDNS short
        names and *.ts.net (requests for any other Host are refused, against
        DNS rebinding): exact names, or suffixes starting with a dot, e.g. a
        headscale base domain.
      '';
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
        # ssh-ng:// builders and the deployments repo's deploy key.
        pkgs.openssh
        # The GitHub checks gate and the notification sinks.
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
          ++ lib.concatMap (h: [
            "--allow-host"
            h
          ]) cfg.allowHosts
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
          ++ lib.optionals (cfg.deployments.url != null) [
            "--deployments"
            cfg.deployments.url
            "--deployments-branch"
            cfg.deployments.branch
          ]
          ++ lib.optionals (cfg.deployments.deployKeyFile != null) [
            "--deploy-key"
            cfg.deployments.deployKeyFile
          ]
          ++ lib.concatMap (w: [
            "--watch"
            w
          ]) cfg.watch
          ++ lib.concatMap (i: [
            "--schedule"
            "${i}=${cfg.schedule.${i}}"
          ]) (lib.attrNames cfg.schedule)
          ++ lib.optionals (cfg.githubHeadersFile != null) [
            "--github-headers"
            cfg.githubHeadersFile
          ]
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
