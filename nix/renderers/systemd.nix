# systemd renderer (DESIGN.md §4.1): one app's manifest, placed on a
# machine, → its systemd units, plus meta (units to start, health probes,
# routes):
#   jacquard-app-<app>-<proc>.service   (+ .timer for `schedule`)
# The core of phase 2's Clan service (jacquard.lib.mkClanService), which
# turns these into the machine's NixOS configuration.
#
# Each process is a hardened service with a dynamic user, its state under
# StateDirectory, its cache under CacheDirectory, secrets through
# LoadCredential, loopback-only binds.
#
# tend: Jacquard / Nix library / Renderers / systemd
{
  lib,
  manifest,
  common,
}:
let
  inherit (lib)
    attrNames
    concatMapStringsSep
    concatStrings
    concatStringsSep
    filter
    genAttrs
    mapAttrsToList
    optional
    optionals
    replaceStrings
    ;

  unitBase = app: pn: "jacquard-app-${app}-${pn}";

  # systemd quoting: ExecStart= also expands $VAR, Environment= doesn't;
  # both expand %-specifiers.
  escExec = s: ''"${replaceStrings [ "\\" "\"" "%" "$" ] [ "\\\\" "\\\"" "%%" "$$" ] s}"'';
  escEnv = s: ''"${replaceStrings [ "\\" "\"" "%" ] [ "\\\\" "\\\"" "%%" ] s}"'';
  exec = key: argv: "${key}=${concatMapStringsSep " " (a: escExec (toString a)) argv}";

  hardening = [
    "UMask=0077"
    "NoNewPrivileges=yes"
    "ProtectSystem=strict"
    "ProtectHome=yes"
    "PrivateTmp=yes"
    "PrivateDevices=yes"
    "ProtectKernelTunables=yes"
    "ProtectKernelModules=yes"
    "ProtectKernelLogs=yes"
    "ProtectControlGroups=yes"
    "ProtectClock=yes"
    "ProtectHostname=yes"
    "ProtectProc=invisible"
    "RestrictNamespaces=yes"
    "RestrictRealtime=yes"
    "RestrictSUIDSGID=yes"
    "RemoveIPC=yes"
    "LockPersonality=yes"
    "RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX"
    "CapabilityBoundingSet="
    "AmbientCapabilities="
    "SystemCallArchitectures=native"
    "SystemCallFilter=@system-service"
  ];

  text = lines: concatStringsSep "\n" lines + "\n";
in
{
  inherit unitBase;

  # `inst` (an *instance*, see common.nix): { app; machine; manifest;
  #   packages; ctx; secrets = [ { name; path; } ]; after?; routes?; }
  # A secret's `path` is where the machine keeps it (phase 2: the Clan
  # vars file); the unit reads it with LoadCredential.
  render =
    { pkgs, inst }:
    let
      inherit (inst) app;
      m = inst.manifest;
      user = "jacquard-${app}";
      hasState = (m.state or null) != null;
      stateDir = "/var/lib/jacquard/${app}";
      # CacheDirectory=: kept across restarts and deploys, never backed up
      # (with DynamicUser it lives under /var/cache/private, like state).
      cacheDir = "/var/cache/jacquard/${app}";
      procNames = manifest.startOrder m;
      unitOf = pn: "${unitBase app pn}.service";
      ctxFor =
        pn:
        inst.ctx
        // {
          inherit stateDir cacheDir;
          host = "127.0.0.1";
          # Where LoadCredential= puts the secret (%d).
          secretPath = n: "/run/credentials/${unitOf pn}/${n}";
        };
      procs = genAttrs procNames (
        pn:
        common.process {
          inherit inst;
          procName = pn;
          ctx = ctxFor pn;
        }
      );
      scheduled = pn: procs.${pn}.schedule != null;
      portsOf = pn: map (e: inst.ctx.port "${pn}.${e}") (attrNames (m.processes.${pn}.listen or { }));
      credentials = map (s: "LoadCredential=${s.name}:${s.path}") (inst.secrets or [ ]);

      header =
        desc: deps:
        [
          "[Unit]"
          "Description=Jacquard app ${app}: ${desc}"
          "After=${concatStringsSep " " ([ "network.target" ] ++ deps)}"
        ]
        ++ optional (deps != [ ]) "Wants=${concatStringsSep " " deps}"
        ++ [
          ""
          "[Service]"
        ];
      depsOf =
        pn:
        map (d: "${unitBase app d}.service") (m.processes.${pn}.after or [ ])
        ++ map (d: "${unitBase d.app d.proc}.service") ((inst.after or { }).${pn} or [ ]);

      service =
        pn:
        let
          p = procs.${pn};
          wrap = optional (p.secretEnv != { }) (common.wrapper {
            inherit pkgs;
            name = "${unitBase app pn}-env";
            inherit (p) secretEnv;
            secretsDir = "\${CREDENTIALS_DIRECTORY}";
          });
          ports = portsOf pn;
        in
        header pn (depsOf pn)
        ++ [
          "Type=${if scheduled pn then "oneshot" else "simple"}"
          (exec "ExecStart" (wrap ++ p.argv))
        ]
        ++ mapAttrsToList (k: v: "Environment=${escEnv "${k}=${v}"}") p.env
        ++ [
          "DynamicUser=yes"
          "User=${user}"
        ]
        ++ optionals hasState [
          "StateDirectory=jacquard/${app}"
          "StateDirectoryMode=0700"
          "WorkingDirectory=${stateDir}"
        ]
        ++ [
          "CacheDirectory=jacquard/${app}"
          "CacheDirectoryMode=0700"
        ]
        ++ credentials
        ++ hardening
        # Loopback-only by construction (processes bind {listen.*.host} =
        # 127.0.0.1); systemd additionally limits binds to assigned ports.
        ++ optionals (ports != [ ]) (
          map (port: "SocketBindAllow=tcp:${toString port}") ports ++ [ "SocketBindDeny=any" ]
        )
        ++ optionals (!scheduled pn) [
          "Restart=on-failure"
          "RestartSec=2"
        ];

      timer = desc: calendar: [
        "[Unit]"
        "Description=Jacquard app ${app}: ${desc} (${calendar})"
        ""
        "[Timer]"
        "OnCalendar=${calendar}"
        "Persistent=true"
      ];

      units = lib.listToAttrs (
        lib.concatMap (
          pn:
          [ (lib.nameValuePair (unitOf pn) (text (service pn))) ]
          ++ optional (scheduled pn) (
            lib.nameValuePair "${unitBase app pn}.timer" (text (timer pn procs.${pn}.schedule))
          )
        ) procNames
      );
      start =
        map unitOf (filter (pn: !scheduled pn) procNames)
        ++ map (pn: "${unitBase app pn}.timer") (filter scheduled procNames);

      checks = filter (h: h != null) (
        map (
          pn:
          common.health {
            inherit pkgs;
            proc = procs.${pn};
            host = "127.0.0.1";
            port = e: inst.ctx.port "${pn}.${e}";
            # Command probes run as the app's user, never as root.
            commandPrefix = [
              "systemd-run"
              "--quiet"
              "--pipe"
              "--wait"
              "--collect"
              "--property=DynamicUser=yes"
              "--property=User=${user}"
            ]
            ++ optional hasState "--property=StateDirectory=jacquard/${app}"
            ++ [
              "--property=CacheDirectory=jacquard/${app}"
              "--"
            ];
          }
        ) procNames
      );

      meta = {
        schema = 2;
        inherit app;
        inherit (inst) machine;
        routes = inst.routes or { };
        init = "systemd";
        units = attrNames units;
        inherit start;
        health = map (c: c.check) checks;
        probes = map (c: c.probe) checks;
      }
      // common.graces checks;
    in
    {
      inherit units meta;
      drv = pkgs.runCommand "jacquard-app-${app}" { } ''
        mkdir -p $out/units
        ${concatStrings (mapAttrsToList (n: t: "cp ${pkgs.writeText n t} $out/units/${n}\n") units)}
        cp ${pkgs.writeText "meta.json" (builtins.toJSON meta)} $out/meta.json
      '';
    };
}
