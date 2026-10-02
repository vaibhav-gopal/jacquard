# systemd renderer (DESIGN.md §8 native, §10.3): one placed app → hardened
# units plus meta.json, as one store path:
#   units/jacquard-app-<app>-<proc>.service   (+ .timer for `schedule`)
#   secrets/<need>.age                        (encrypted; decrypted by the activator)
#   meta.json                                 units to start, secrets, health, routes, ingress
# The app host links units/* into /run/systemd/system; the `app` activator
# reads meta.json.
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

  hardening = [
    "UMask=0077"
    "NoNewPrivileges=yes"
    "ProtectSystem=strict"
    "ProtectHome=yes"
    "PrivateTmp=yes"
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

  deviceAllow = {
    kvm = [ "DeviceAllow=/dev/kvm rw" ];
    gpu = [ "DeviceAllow=char-drm rw" ];
  };
in
{
  inherit unitBase;

  render =
    { pkgs, inst }:
    let
      inherit (inst) app;
      m = inst.manifest;
      user = "jacquard-${app}";
      hasState = (m.state or null) != null;
      secretsDir = "/run/jacquard/secrets/${app}";
      procNames = manifest.startOrder m;
      ctxFor =
        pn:
        inst.ctx
        // {
          host = "127.0.0.1";
          stateDir = "/var/lib/jacquard/${app}";
          # Where LoadCredential= puts the decrypted secret (%d).
          secretPath = n: "/run/credentials/${unitBase app pn}.service/${n}";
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

      devices = inst.devices or [ ];
      deviceLines =
        if devices == [ ] then
          [ "PrivateDevices=yes" ]
        else
          [ "DevicePolicy=closed" ] ++ lib.concatMap (d: deviceAllow.${d}) devices;

      service =
        pn:
        let
          p = procs.${pn};
          deps =
            map (d: "${unitBase app d}.service") (m.processes.${pn}.after or [ ])
            ++ map (d: "${unitBase d.app d.proc}.service") (inst.after.${pn} or [ ]);
          wrap = optional (p.secretEnv != { }) (
            toString (
              common.wrapper {
                inherit pkgs;
                name = "${unitBase app pn}-env";
                inherit (p) secretEnv;
                secretsDir = "\${CREDENTIALS_DIRECTORY}";
              }
            )
          );
          ports = map (e: inst.ctx.port "${pn}.${e}") (attrNames (m.processes.${pn}.listen or { }));
        in
        [
          "[Unit]"
          "Description=Jacquard app ${app}: ${pn}"
          "After=${concatStringsSep " " ([ "network.target" ] ++ deps)}"
        ]
        ++ optional (deps != [ ]) "Wants=${concatStringsSep " " deps}"
        ++ [
          ""
          "[Service]"
          "Type=${if scheduled pn then "oneshot" else "simple"}"
          "ExecStart=${concatMapStringsSep " " escExec (wrap ++ p.argv)}"
        ]
        ++ mapAttrsToList (k: v: "Environment=${escEnv "${k}=${v}"}") p.env
        ++ [
          "DynamicUser=yes"
          "User=${user}"
        ]
        ++ optionals hasState [
          "StateDirectory=jacquard/${app}"
          "StateDirectoryMode=0700"
          "WorkingDirectory=/var/lib/jacquard/${app}"
        ]
        ++ map (s: "LoadCredential=${s.name}:${secretsDir}/${s.name}") inst.secrets
        ++ hardening
        ++ deviceLines
        # Loopback-only by construction (processes bind {listen.*.host} =
        # 127.0.0.1); systemd additionally limits binds to assigned ports.
        ++ optionals (ports != [ ]) (
          map (port: "SocketBindAllow=tcp:${toString port}") ports ++ [ "SocketBindDeny=any" ]
        )
        ++ optionals (!scheduled pn) [
          "Restart=on-failure"
          "RestartSec=2"
        ];

      timer = pn: [
        "[Unit]"
        "Description=Jacquard app ${app}: ${pn} (${procs.${pn}.schedule})"
        ""
        "[Timer]"
        "OnCalendar=${procs.${pn}.schedule}"
        "Persistent=true"
      ];

      text = lines: concatStringsSep "\n" lines + "\n";
      units = lib.listToAttrs (
        lib.concatMap (
          pn:
          [ (lib.nameValuePair "${unitBase app pn}.service" (text (service pn))) ]
          ++ optional (scheduled pn) (lib.nameValuePair "${unitBase app pn}.timer" (text (timer pn)))
        ) procNames
      );
      start =
        map (pn: "${unitBase app pn}.service") (filter (pn: !scheduled pn) procNames)
        ++ map (pn: "${unitBase app pn}.timer") (filter scheduled procNames);

      checks = filter (h: h != null) (
        map (
          pn:
          common.health {
            inherit pkgs;
            proc = procs.${pn};
            host = "127.0.0.1";
            port = e: inst.ctx.port "${pn}.${e}";
            # Command probes run as the app's user, not as root.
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
            ++ [ "--" ];
          }
        ) procNames
      );

      meta = {
        schema = 1;
        inherit app;
        inherit (inst) machine routes ingress;
        init = "systemd";
        units = attrNames units;
        inherit start;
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
