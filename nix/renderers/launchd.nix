# launchd renderer (DESIGN.md §8 native on macOS): one placed app → a
# LaunchDaemon plist per process plus meta.json, as one store path:
#   units/org.jacquard.app.<app>.<proc>.plist
#   secrets/<need>.age, meta.json   (as for systemd)
# Each daemon runs as the dedicated user `_jacquard-<app>`. Pure-eval
# tested only: no darwin machine runs it yet.
#
# tend: Jacquard / Nix library / Renderers / launchd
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

      # launchd has no ordering: a process with `after` (or an app need on
      # this machine) waits until its dependencies' ports accept connections.
      waitPorts =
        pn:
        lib.concatMap (d: map (e: inst.ctx.port "${d}.${e}") (attrNames (m.processes.${d}.listen or { }))) (
          m.processes.${pn}.after or [ ]
        )
        ++ lib.concatMap (d: d.ports or [ ]) (inst.after.${pn} or [ ]);

      plist =
        pn:
        let
          p = procs.${pn};
          scheduled = p.schedule != null;
          wrap =
            optional (waitPorts pn != [ ]) (
              toString (
                common.waitFor {
                  inherit pkgs;
                  name = "jacquard-app-${app}-${pn}-after";
                  ports = waitPorts pn;
                }
              )
            )
            ++ optional (p.secretEnv != { }) (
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

      # Darwin activation, rendered here and run by the `app` activator
      # (DESIGN.md §10.2): `setup` creates the service user and its
      # directories; `activate` installs this generation's plists (from the
      # app's profile, which the activator has just set) and (re)loads
      # them; `deactivate` unloads and removes them. Structural only: no
      # Mac runs it yet.
      plists = attrNames units;
      setup = pkgs.writeShellScript "jacquard-app-${app}-setup" ''
        set -euo pipefail
        user=${user}
        if ! /usr/bin/dscl . -read "/Users/$user" >/dev/null 2>&1; then
          id=420
          while /usr/bin/dscl . -search /Users UniqueID "$id" | /usr/bin/grep -q . \
            || /usr/bin/dscl . -search /Groups PrimaryGroupID "$id" | /usr/bin/grep -q .; do
            id=$((id + 1))
          done
          /usr/bin/dscl . -create "/Groups/$user" PrimaryGroupID "$id"
          /usr/bin/dscl . -create "/Users/$user" UniqueID "$id"
          /usr/bin/dscl . -create "/Users/$user" PrimaryGroupID "$id"
          /usr/bin/dscl . -create "/Users/$user" UserShell /usr/bin/false
          /usr/bin/dscl . -create "/Users/$user" NFSHomeDirectory /var/empty
          /usr/bin/dscl . -create "/Users/$user" IsHidden 1
        fi
        /usr/bin/install -d -o "$user" ${lib.escapeShellArg "/Library/Logs/jacquard/${app}"}
        ${lib.optionalString hasState ''/usr/bin/install -d -m 0700 -o "$user" ${lib.escapeShellArg stateDir}''}
      '';
      activate = pkgs.writeShellScript "jacquard-app-${app}-activate" (
        concatStrings (
          map (n: ''
            /usr/bin/install -m 0644 -o root -g wheel /nix/var/nix/profiles/jacquard/apps/${app}/units/${n} /Library/LaunchDaemons/${n}
            /bin/launchctl bootout system/${lib.removeSuffix ".plist" n} 2>/dev/null || true
            /bin/launchctl bootstrap system /Library/LaunchDaemons/${n}
          '') plists
        )
      );
      deactivate = pkgs.writeShellScript "jacquard-app-${app}-deactivate" (
        concatStrings (
          map (n: ''
            /bin/launchctl bootout system/${lib.removeSuffix ".plist" n} 2>/dev/null || true
            /bin/rm -f /Library/LaunchDaemons/${n}
          '') plists
        )
      );

      meta = {
        schema = 1;
        inherit app;
        runtime = "native";
        inherit (inst) machine routes ingress;
        init = "launchd";
        inherit user;
        setup = [ "${setup}" ];
        activate = [ "${activate}" ];
        deactivate = [ "${deactivate}" ];
        units = plists;
        start = map label procNames;
        secrets = map (s: {
          inherit (s) name;
          file = "secrets/${s.name}.age";
        }) inst.secrets;
        age = if inst.secrets == [ ] then null else "${pkgs.age}/bin/age";
        health = map (c: c.check) checks;
        probes = map (c: c.probe) checks;
      }
      // common.graces checks;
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
