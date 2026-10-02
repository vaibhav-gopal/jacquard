# The Jacquard layer for NixOS (DESIGN.md §10.2). Jacquard composes it onto a
# machine-source configuration with
#   nixosConfigurations.<m>.extendModules { modules = [ jacquard.nixosModules.layer ]; }
# so the machine source never has to mention Jacquard. It adds:
#   - jacquard-agent: the agent daemon (`jacquard agent`);
#   - jacquard-apphost: links the current app units
#     (/nix/var/nix/profiles/jacquard/apps/<app>/units/*) into
#     /run/systemd/system at boot and whenever the layer changes, then
#     reloads systemd. With no apps installed it does nothing.
#
# The flake's `nixosModules.layer` sets `services.jacquard.package` to the
# Jacquard of the same revision; this file alone needs it set explicitly.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.jacquard;
in
{
  options.services.jacquard = {
    package = lib.mkOption {
      type = lib.types.package;
      description = "The Jacquard package (provides `bin/jacquard`).";
    };
    appsProfileDir = lib.mkOption {
      type = lib.types.str;
      default = "/nix/var/nix/profiles/jacquard/apps";
      readOnly = true;
      description = "Where app activations keep one Nix profile per app.";
    };
    agent = {
      controllerUrl = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        example = "http://vgnixmini:7840";
        description = "The controller to pull from. Unset: push-only, the agent idles.";
      };
      machine = lib.mkOption {
        type = lib.types.str;
        default = config.networking.hostName;
        defaultText = lib.literalExpression "config.networking.hostName";
        description = "This machine's name in the fleet (its identity must match).";
      };
      guardTimeout = lib.mkOption {
        type = lib.types.nullOr lib.types.ints.positive;
        default = null;
        description = ''
          Seconds a system switch has to reach the controller again before
          the connectivity guard rolls it back. Unset: the machine's
          `policy.connectivityTimeout`.
        '';
      };
      cache = lib.mkOption {
        type = lib.types.nullOr (
          lib.types.submodule {
            options = {
              url = lib.mkOption {
                type = lib.types.str;
                example = "http://vgnixmini:5000";
                description = "The fleet binary cache.";
              };
              publicKey = lib.mkOption {
                type = lib.types.str;
                description = "Its signing key's public half (`name:base64`).";
              };
            };
          }
        );
        default = null;
        description = ''
          The controller's signed binary cache. Added as a substituter with
          its key trusted; the Nix daemon checks signatures on every path
          the agent realises.
        '';
      };
    };
  };

  config = {
    environment.systemPackages = [ cfg.package ];

    nix.settings = lib.mkIf (cfg.agent.cache != null) {
      extra-substituters = [ cfg.agent.cache.url ];
      extra-trusted-public-keys = [ cfg.agent.cache.publicKey ];
    };

    systemd.services.jacquard-agent = {
      description = "Jacquard agent";
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      path = [
        config.nix.package
        pkgs.coreutils
        config.systemd.package
      ];
      # A switch must not restart the agent mid-guard: it exits by itself
      # after a successful switch and systemd restarts it from the new
      # generation.
      restartIfChanged = false;
      serviceConfig = {
        ExecStart = lib.escapeShellArgs (
          [
            (lib.getExe cfg.package)
            "agent"
          ]
          ++ lib.optionals (cfg.agent.controllerUrl != null) (
            [
              "--controller"
              cfg.agent.controllerUrl
              "--machine"
              cfg.agent.machine
            ]
            ++ lib.optionals (cfg.agent.guardTimeout != null) [
              "--guard-timeout"
              (toString cfg.agent.guardTimeout)
            ]
          )
        );
        StateDirectory = "jacquard-agent";
        Restart = "always";
        RestartSec = 5;
      };
    };

    systemd.services.jacquard-apphost = {
      description = "Link Jacquard app units into /run/systemd/system";
      wantedBy = [ "multi-user.target" ];
      before = [ "jacquard-agent.service" ];
      path = [
        pkgs.coreutils
        config.systemd.package
      ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      script = ''
        shopt -s nullglob
        mkdir -p /run/systemd/system
        changed=0
        for unit in ${cfg.appsProfileDir}/*/units/*; do
          link=/run/systemd/system/$(basename "$unit")
          if [ "$(readlink "$link" || true)" != "$unit" ]; then
            ln -sfn "$unit" "$link"
            changed=1
          fi
        done
        if [ "$changed" = 1 ]; then
          systemctl daemon-reload
        fi
      '';
    };
  };
}
