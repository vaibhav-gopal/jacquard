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
#
# tend: Jacquard / Modules / Layer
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
    hostKey = lib.mkOption {
      type = lib.types.str;
      default = "/etc/ssh/ssh_host_ed25519_key";
      readOnly = true;
      description = "The SSH host key app secrets are encrypted to (age identity).";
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
      ]
      # App ingress is reconciled with `tailscale serve`.
      ++ lib.optional config.services.tailscale.enable config.services.tailscale.package;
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
        pkgs.jq
        config.systemd.package
      ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      # Links go through the profile (…/apps/<app>/units/<unit>), so a new
      # generation of an app changes them without relinking. Links whose
      # unit is gone are removed. Then each app's `start` units are started
      # (at boot; the `app` activator restarts them itself).
      script = ''
        shopt -s nullglob
        mkdir -p /run/systemd/system
        changed=0
        for link in /run/systemd/system/*; do
          case "$(readlink "$link" || true)" in
            ${cfg.appsProfileDir}/*)
              if [ ! -e "$link" ]; then
                rm -f "$link"
                changed=1
              fi
              ;;
          esac
        done
        apps=()
        for app in ${cfg.appsProfileDir}/*; do
          # Skip the profiles' generation links (<app>-<n>-link).
          [[ "$(basename "$app")" =~ -[0-9]+-link$ ]] && continue
          apps+=("$app")
          for unit in "$app"/units/*; do
            link=/run/systemd/system/$(basename "$unit")
            if [ "$(readlink "$link" || true)" != "$unit" ]; then
              ln -sfn "$unit" "$link"
              changed=1
            fi
          done
        done
        if [ "$changed" = 1 ]; then
          systemctl daemon-reload
        fi
        for app in "''${apps[@]}"; do
          meta=$app/meta.json
          # /run is tmpfs: after a reboot, decrypt secrets again (as the
          # `app` activator does) before the units' LoadCredential= reads them.
          dir=/run/jacquard/secrets/$(basename "$app")
          age=$(jq -r '.age // empty' "$meta")
          if [ -n "$age" ]; then
            install -d -m 0700 "$dir"
            jq -r '.secrets[] | "\(.name) \(.file)"' "$meta" | while read -r name file; do
              if [ ! -e "$dir/$name" ]; then
                "$age" --decrypt -i ${cfg.hostKey} -o "$dir/$name" "$app/$file" \
                  || echo "jacquard-apphost: can't decrypt $app/$file" >&2
                chmod 0400 "$dir/$name" 2>/dev/null || true
              fi
            done
          fi
          jq -r '.start[]' "$meta" | while read -r unit; do
            systemctl start --no-block "$unit"
          done
        done
      '';
    };
  };
}
