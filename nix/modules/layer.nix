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
  };

  config = {
    environment.systemPackages = [ cfg.package ];

    systemd.services.jacquard-agent = {
      description = "Jacquard agent";
      wantedBy = [ "multi-user.target" ];
      after = [ "network.target" ];
      serviceConfig = {
        ExecStart = "${lib.getExe cfg.package} agent";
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
