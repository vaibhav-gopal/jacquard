# systemd renderer (DESIGN.md §8, §10.3): one placed app → units plus
# meta.json, as one store path:
#   units/jacquard-app-<app>-<proc>.service   (+ .timer for `schedule`)
#   units/jacquard-app-<app>-compose.service  (compose apps)
#   units/jacquard-app-<app>-backup.{service,timer}   (state.backup)
#   secrets/<need>.age                        (encrypted; decrypted by the activator)
#   meta.json                                 units to start, secrets, health, routes, ingress
# The app host links units/* into /run/systemd/system; the `app` activator
# reads meta.json.
#
# Runtimes: `native` is a hardened service with a dynamic user;
# `container`/`image` run the process's image under the container engine
# (container.nix); `compose` runs the app's compose file (compose.nix).
#
# tend: Jacquard / Nix library / Renderers / systemd
{
  lib,
  manifest,
  common,
  container,
  compose,
}:
let
  inherit (lib)
    attrNames
    concatMapStringsSep
    concatStrings
    concatStringsSep
    elem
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

  # What a hardened native unit needs to reach each device (manyhands'
  # graft 01a10e59-e48c): the device nodes, and the groups that own them
  # (the unit's dynamic user is in none). A path missing on a machine is
  # skipped by systemd, so one list serves every platform:
  #   - gpu: DRM (/dev/dri/card*, renderD*: Vulkan, VA-API), AMD compute
  #     (/dev/kfd: ROCm) and WSL's GPU paravirtualization (/dev/dxg: CUDA,
  #     D3D12 on NixOS-WSL). Driver libraries are the machine's
  #     (/run/opengl-driver on NixOS, /usr/lib/wsl/lib on WSL), readable
  #     under ProtectSystem=strict.
  deviceAllow = {
    kvm = [
      "DeviceAllow=/dev/kvm rw"
      "SupplementaryGroups=kvm"
    ];
    gpu = [
      "DeviceAllow=char-drm rw"
      "DeviceAllow=/dev/kfd rw"
      "DeviceAllow=/dev/dxg rw"
      "SupplementaryGroups=render video"
    ];
  };

  text = lines: concatStringsSep "\n" lines + "\n";
in
{
  inherit unitBase;

  render =
    { pkgs, inst }:
    let
      inherit (inst) app;
      m = inst.manifest;
      runtime = inst.runtime or "native";
      containerized = elem runtime [
        "container"
        "image"
      ];
      user = "jacquard-${app}";
      hasState = (m.state or null) != null;
      stateDir = "/var/lib/jacquard/${app}";
      secretsDir = "/run/jacquard/secrets/${app}";
      engine = inst.engine or "podman";
      enginePath = container.engineBin { inherit pkgs engine; };
      network = inst.network or "bridge";
      procNames = manifest.startOrder m;
      unitOf = pn: "${unitBase app pn}.service";
      credDir = pn: "/run/credentials/${unitOf pn}";
      ctxFor =
        pn:
        inst.ctx
        // {
          inherit stateDir;
          host = if containerized && network != "host" then "0.0.0.0" else "127.0.0.1";
          # Natively, where LoadCredential= puts the decrypted secret (%d);
          # in a container, where that directory is mounted.
          secretPath = n: if containerized then "${container.secretsDir}/${n}" else "${credDir pn}/${n}";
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
      extra = pn: (inst.extra or { }).${pn} or { };
      portsOf = pn: map (e: inst.ctx.port "${pn}.${e}") (attrNames (m.processes.${pn}.listen or { }));
      containerName = pn: unitBase app pn;
      images = genAttrs (if containerized then procNames else [ ]) (
        pn:
        container.image {
          inherit
            pkgs
            engine
            enginePath
            app
            ;
          name = containerName pn;
          procName = pn;
          proc = procs.${pn};
          stateDir = if hasState then stateDir else null;
        }
      );

      devices = inst.devices or [ ];
      deviceLines =
        if devices == [ ] then
          [ "PrivateDevices=yes" ]
        else
          [ "DevicePolicy=closed" ] ++ lib.concatMap (d: deviceAllow.${d}) devices;
      credentials = map (s: "LoadCredential=${s.name}:${secretsDir}/${s.name}") inst.secrets;
      stateLines = optionals hasState [
        "StateDirectory=jacquard/${app}"
        "StateDirectoryMode=0700"
      ];
      restart = [
        "Restart=on-failure"
        "RestartSec=2"
      ];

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
        ++ map (d: "${unitBase d.app d.proc}.service") (inst.after.${pn} or [ ]);

      nativeService =
        pn:
        let
          p = procs.${pn};
          x = extra pn;
          wrap = optional (p.secretEnv != { }) (common.wrapper {
            inherit pkgs;
            name = "${unitBase app pn}-env";
            inherit (p) secretEnv;
            secretsDir = "\${CREDENTIALS_DIRECTORY}";
          });
          ports = portsOf pn;
        in
        [ "Type=${x.type or (if scheduled pn then "oneshot" else "simple")}" ]
        ++ map (s: exec "ExecStartPre" [ s ]) (x.pre or [ ])
        ++ [ (exec "ExecStart" (wrap ++ p.argv)) ]
        ++ map (s: exec "ExecStartPost" [ s ]) (x.post or [ ])
        ++ mapAttrsToList (k: v: "Environment=${escEnv "${k}=${v}"}") p.env
        ++ [
          "DynamicUser=yes"
          "User=${user}"
        ]
        ++ optionals hasState (stateLines ++ [ "WorkingDirectory=${stateDir}" ])
        ++ (x.lines or [ ])
        ++ credentials
        ++ hardening
        ++ deviceLines
        # Loopback-only by construction (processes bind {listen.*.host} =
        # 127.0.0.1); systemd additionally limits binds to assigned ports.
        ++ optionals (ports != [ ]) (
          map (port: "SocketBindAllow=tcp:${toString port}") ports ++ [ "SocketBindDeny=any" ]
        )
        ++ optionals (!scheduled pn) restart;

      # The engine runs as root; isolation is the container's (container.nix).
      containerService =
        pn:
        [
          "Type=${if scheduled pn then "oneshot" else "simple"}"
          (exec "ExecStartPre" [ images.${pn}.loader ])
          (exec "ExecStart" (
            container.runArgs {
              inherit enginePath network devices;
              name = containerName pn;
              img = images.${pn};
              ports = portsOf pn;
              stateDir = if hasState then stateDir else null;
              credentials = if inst.secrets == [ ] then null else credDir pn;
            }
          ))
        ]
        ++ optional (!scheduled pn) (exec "ExecStop" [
          enginePath
          "stop"
          "--time=10"
          (containerName pn)
        ])
        ++ stateLines
        ++ credentials
        ++ [
          "KillMode=mixed"
          "TimeoutStartSec=600"
        ]
        ++ optionals (!scheduled pn) restart;

      service =
        pn:
        header pn (depsOf pn) ++ (if containerized then containerService pn else nativeService pn);

      timer = desc: calendar: [
        "[Unit]"
        "Description=Jacquard app ${app}: ${desc} (${calendar})"
        ""
        "[Timer]"
        "OnCalendar=${calendar}"
        "Persistent=true"
      ];

      # compose: one service for the whole file.
      composeUnit = "${unitBase app manifest.composeProc}.service";
      composed = compose.service {
        inherit
          pkgs
          inst
          engine
          enginePath
          ;
        ctx = ctxFor manifest.composeProc // {
          host = "127.0.0.1";
          secretPath = n: "${credDir manifest.composeProc}/${n}";
        };
        unit = unitBase app manifest.composeProc;
      };
      composeService =
        header "compose" (map (d: "${unitBase d.app d.proc}.service") (inst.after.${manifest.composeProc} or [ ]))
        ++ [ "Type=${composed.lines.type}" ]
        ++ map (s: exec "ExecStartPre" s) composed.lines.pre
        ++ [
          (exec "ExecStart" composed.lines.start)
          (exec "ExecStop" composed.lines.stop)
        ]
        ++ stateLines
        ++ credentials
        ++ composed.lines.extra
        ++ restart;

      # Backups (DESIGN.md §9): restic, as root (it reads the app's state).
      backup = inst.backup or null;
      backupUnit = "${unitBase app "backup"}.service";
      backupScript = pkgs.writeShellScript "jacquard-app-${app}-backup" ''
        set -euo pipefail
        export RESTIC_PASSWORD_FILE="$CREDENTIALS_DIRECTORY/${backup.secret.name}"
        restic=${pkgs.restic}/bin/restic
        "$restic" cat config >/dev/null 2>&1 || "$restic" init
        "$restic" backup --host ${lib.escapeShellArg inst.machine} --tag jacquard-app-${app} \
          "$(${pkgs.coreutils}/bin/readlink -f ${stateDir})"
      '';
      backupService = [
        "[Unit]"
        "Description=Jacquard app ${app}: backup"
        "After=network-online.target"
        "Wants=network-online.target"
        ""
        "[Service]"
        "Type=oneshot"
        (exec "ExecStart" [ backupScript ])
        "Environment=${escEnv "RESTIC_REPOSITORY=${backup.repository}"}"
        "Environment=${escEnv "RESTIC_CACHE_DIR=/var/cache/jacquard-backup/${app}"}"
        "CacheDirectory=jacquard-backup/${app}"
        "LoadCredential=${backup.secret.name}:${secretsDir}/${backup.secret.name}"
        "UMask=0077"
        "NoNewPrivileges=yes"
        "PrivateTmp=yes"
        "ProtectHome=yes"
      ];

      isCompose = runtime == "compose";
      units = lib.listToAttrs (
        lib.concatMap (
          pn:
          [ (lib.nameValuePair (unitOf pn) (text (service pn))) ]
          ++ optional (scheduled pn) (
            lib.nameValuePair "${unitBase app pn}.timer" (text (timer pn procs.${pn}.schedule))
          )
        ) procNames
        ++ optional isCompose (lib.nameValuePair composeUnit (text composeService))
        ++ optionals (backup != null) [
          (lib.nameValuePair backupUnit (text backupService))
          (lib.nameValuePair "${unitBase app "backup"}.timer" (text (timer "backup" "daily")))
        ]
      );
      start =
        map unitOf (filter (pn: !scheduled pn) procNames)
        ++ optional isCompose composeUnit
        ++ map (pn: "${unitBase app pn}.timer") (filter scheduled procNames)
        ++ optional (backup != null) "${unitBase app "backup"}.timer";

      checks = filter (h: h != null) (
        if isCompose then
          composed.checks
        else
          map (
            pn:
            common.health {
              inherit pkgs;
              proc = procs.${pn};
              host = "127.0.0.1";
              port = e: inst.ctx.port "${pn}.${e}";
              # Command probes run as the app's user (natively) or inside
              # the container, never as root on the host.
              commandPrefix =
                if containerized then
                  [
                    enginePath
                    "exec"
                    (containerName pn)
                  ]
                else
                  [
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

      secrets = inst.secrets ++ optional (backup != null) backup.secret;
      meta = {
        schema = 1;
        inherit app runtime;
        inherit (inst) machine routes ingress;
        init = "systemd";
        units = attrNames units;
        inherit start;
        secrets = map (s: {
          inherit (s) name;
          file = "secrets/${s.name}.age";
        }) secrets;
        age = if secrets == [ ] then null else "${pkgs.age}/bin/age";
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
        ${concatStrings (map (s: "cp ${s.src} $out/secrets/${s.name}.age\n") secrets)}
        cp ${pkgs.writeText "meta.json" (builtins.toJSON meta)} $out/meta.json
      '';
    };
}
