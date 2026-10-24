# compose renderer (DESIGN.md §8 compose, §10.3): an app's own compose file
# run by `<engine> compose` from one systemd service. Jacquard adds only
#   - the project name `<app>`;
#   - a generated env file (`compose.env` with placeholders resolved; secret
#     values are read when the service starts, never written to the store);
#   - two override files: every service's `ports` reset (`!reset []`, the
#     service list comes from `compose config --services`), then the
#     declared `listen` ports published on 127.0.0.1.
# It never reads or writes networks.
#
# tend: Jacquard / Nix library / Renderers / compose
{
  lib,
  manifest,
  common,
  container,
}:
let
  inherit (lib)
    attrValues
    escapeShellArgs
    groupBy
    mapAttrs
    ;
in
{
  # The [Service] lines (after the header) and the health checks.
  service =
    {
      pkgs,
      inst,
      engine,
      enginePath,
      ctx,
      unit,
    }:
    let
      app = inst.app;
      c = inst.manifest.compose;
      runDir = "/run/${unit}";
      file = "${inst.src}/${c.file}";
      proc = common.process {
        inherit inst ctx;
        procName = manifest.composeProc;
      };
      published = mapAttrs (e: l: l // { port = ctx.port "${manifest.composeProc}.${e}"; }) (c.listen or { });
      portsFile = pkgs.writeText "jacquard-app-${app}-ports.yml" (
        builtins.toJSON {
          services = mapAttrs (_: ls: {
            ports = map (l: "127.0.0.1:${toString l.port}:${toString (c.listen.${l.e}.port)}") ls;
          }) (groupBy (l: l.service) (attrValues (mapAttrs (e: l: l // { inherit e; }) published)));
        }
      );
      compose = [
        enginePath
        "compose"
        "--project-name"
        app
        "--file"
        file
      ];
      overridden = compose ++ [
        "--file"
        "${runDir}/reset.yml"
        "--file"
        portsFile
        "--env-file"
        "${runDir}/env"
      ];
      prep = pkgs.writeShellScript "jacquard-app-${app}-compose-prep" ''
        set -euo pipefail
        umask 077
        cd ${runDir}
        {
        :
        ${container.envLines {
          inherit (proc) env secretEnv;
          secretsDir = "$CREDENTIALS_DIRECTORY";
        }}} > env
        services=$(${escapeShellArgs compose} --env-file ${runDir}/env config --services)
        {
          echo 'services:'
          for s in $services; do
            case "$s" in
              *[!A-Za-z0-9._-]*) ;;
              *) printf '  %s:\n    ports: !reset []\n' "$s" ;;
            esac
          done
        } > reset.yml
      '';
      provider = if engine == "docker" then [ ] else [ "${pkgs.podman-compose}/bin" ];
      health = c.health or null;
      checks =
        if health != null then
          [
            (common.health {
              inherit pkgs;
              proc = proc // { inherit health; };
              host = "127.0.0.1";
              port = e: ctx.port "${manifest.composeProc}.${e}";
            })
          ]
        else
          map (
            e:
            common.health {
              inherit pkgs;
              proc = proc // { health.tcp = e; };
              host = "127.0.0.1";
              port = e: ctx.port "${manifest.composeProc}.${e}";
            }
          ) (builtins.attrNames (c.listen or { }));
    in
    {
      inherit checks;
      lines = {
        type = "simple";
        pre = [ [ prep ] ];
        start = overridden ++ [ "up" ];
        stop = overridden ++ [ "down" ];
        extra = [
          "RuntimeDirectory=${unit}"
          "RuntimeDirectoryMode=0700"
          ''Environment="PATH=${lib.concatStringsSep ":" ([ (builtins.dirOf enginePath) ] ++ provider ++ [ "${pkgs.coreutils}/bin" ])}"''
          "KillMode=mixed"
          "TimeoutStartSec=600"
        ];
      };
    };
}
