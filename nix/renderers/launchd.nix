# launchd renderer (DESIGN.md §8 native on macOS): one placed app → a
# LaunchDaemon plist per process plus meta.json, as one store path:
#   units/org.jacquard.app.<app>.<proc>.plist
#   secrets/<need>.age, meta.json   (as for systemd)
# Each daemon runs as the dedicated user `_jacquard-<app>`. Pure-eval
# tested only: no darwin machine runs it yet.
{
  lib,
  manifest,
  common,
}:
let
  inherit (lib)
    attrNames
    concatStrings
    filter
    filterAttrs
    genAttrs
    mapAttrsToList
    optional
    optionalAttrs
    ;
in
{
  render =
    { pkgs, inst }:
    let
      inherit (inst) app;
      m = inst.manifest;
      user = "_jacquard-${app}";
      hasState = (m.state or null) != null;
      stateDir = "/Library/Application Support/jacquard/${app}";
      secretsDir = "/var/run/jacquard/secrets/${app}";
      label = pn: "org.jacquard.app.${app}.${pn}";
      procNames = manifest.startOrder m;
      ctx = inst.ctx // {
        host = "127.0.0.1";
        inherit stateDir;
        secretPath = n: "${secretsDir}/${n}";
      };
      procs = genAttrs procNames (
        pn:
        common.process {
          inherit inst ctx;
          procName = pn;
        }
      );

      plist =
        pn:
        let
          p = procs.${pn};
          scheduled = p.schedule != null;
          wrap = optional (p.secretEnv != { }) (
            toString (
              common.wrapper {
                inherit pkgs;
                name = "jacquard-app-${app}-${pn}-env";
                inherit (p) secretEnv;
                inherit secretsDir;
              }
            )
          );
        in
        filterAttrs (_: v: v != null) (
          {
            Label = label pn;
            ProgramArguments = wrap ++ p.argv;
            UserName = user;
            RunAtLoad = !scheduled;
            KeepAlive = !scheduled;
            StandardOutPath = "/Library/Logs/jacquard/${app}/${pn}.log";
            StandardErrorPath = "/Library/Logs/jacquard/${app}/${pn}.log";
          }
          // optionalAttrs (p.env != { }) { EnvironmentVariables = p.env; }
          // optionalAttrs hasState { WorkingDirectory = stateDir; }
          // optionalAttrs scheduled { StartCalendarInterval = common.calendar.${p.schedule}; }
        );

      units = lib.listToAttrs (
        map (
          pn: lib.nameValuePair "${label pn}.plist" (lib.generators.toPlist { escape = true; } (plist pn))
        ) procNames
      );

      checks = filter (h: h != null) (
        map (
          pn:
          common.health {
            inherit pkgs;
            proc = procs.${pn};
            host = "127.0.0.1";
            port = e: inst.ctx.port "${pn}.${e}";
            commandPrefix = [
              "/usr/bin/sudo"
              "-u"
              user
              "--"
            ];
          }
        ) procNames
      );

      meta = {
        schema = 1;
        inherit app;
        inherit (inst) machine routes ingress;
        init = "launchd";
        inherit user;
        units = attrNames units;
        start = map label procNames;
        secrets = map (s: {
          inherit (s) name;
          file = "secrets/${s.name}.age";
        }) inst.secrets;
        age = if inst.secrets == [ ] then null else "${pkgs.age}/bin/age";
        health = map (c: c.check) checks;
        probes = map (c: c.probe) checks;
      };
    in
    {
      inherit units meta;
      drv = pkgs.runCommand "jacquard-app-${app}" { } ''
        mkdir -p $out/units $out/secrets
        ${concatStrings (mapAttrsToList (n: t: "cp ${pkgs.writeText n t} $out/units/${n}\n") units)}
        ${concatStrings (map (s: "cp ${s.src} $out/secrets/${s.name}.age\n") inst.secrets)}
        cp ${pkgs.writeText "meta.json" (builtins.toJSON meta)} $out/meta.json
      '';
    };
}
