# Pure evaluation tests for apps (DESIGN.md §5–§10): manifest schema
# errors, placeholders, the port lock, wiring, and golden renderer output.
{ pkgs, jacquardLib }:
let
  inherit (pkgs) lib;
  systems = [
    "x86_64-linux"
    "aarch64-linux"
    "x86_64-darwin"
    "aarch64-darwin"
  ];
  # Every system maps to the host's pkgs: evaluation only, never built.
  fakeNixpkgs = {
    inherit lib;
    legacyPackages = lib.genAttrs systems (_: pkgs);
  };
  fails = x: !(builtins.tryEval (builtins.deepSeq x x)).success;
  hasInfix = lib.hasInfix;
  anyInfix = needle: lib.any (hasInfix needle);

  # The example app and deployments repo.
  helloManifest = import ../../examples/hello-app/jacquard.nix;
  helloFlake = (import ../../examples/hello-app/flake.nix).outputs { nixpkgs = fakeNixpkgs; };
  helloPkg = helloFlake.packages.x86_64-linux.hello-server;
  hello = jacquardLib.mkDeployments {
    inputs = {
      nixpkgs = fakeNixpkgs;
      hello = helloFlake;
    };
    root = ../../examples/deployments;
  };
  helloApp = hello.apps.hello;

  # Manifest schema errors.
  errorsOf = jacquardLib.validateManifest "t";
  base = {
    schema = 1;
    processes.p = {
      package = "x";
      listen.http.protocol = "http";
    };
    platforms = [ "linux" ];
  };
  edit = lib.recursiveUpdate base;
  rejects = needle: m: anyInfix needle (errorsOf m);

  # Two apps wired together across two machines (fixtures/multi).
  demo = {
    jacquardApps = {
      api = {
        schema = 1;
        processes.server = {
          package = "hello";
          command = [
            "hello"
            "--port"
            "{listen.http.port}"
          ];
          env.TOKEN = "Bearer {needs.token.value}";
          listen.http.protocol = "http";
          health.tcp = "http";
        };
        processes.cleanup = {
          package = "hello";
          command = [
            "hello"
            "--state"
            "{state}"
          ];
          schedule = "daily";
          after = [ "server" ];
        };
        needs.token.type = "secret";
        state = { };
        routes.http.endpoint = "server.http";
        platforms = [
          "linux"
          "darwin"
        ];
      };
      web = {
        schema = 1;
        processes.web = {
          package = "hello";
          env = {
            BACKEND = "{needs.backend.url}";
            SELF = "{route.web.url}{route.web.prefix}";
          };
          listen.http.protocol = "http";
        };
        needs.backend = {
          type = "app";
          app = "api";
          endpoint = "http";
        };
        routes.web.endpoint = "web.http";
        platforms = [
          "linux"
          "darwin"
        ];
      };
    };
    packages = lib.genAttrs systems (_: {
      inherit (pkgs) hello;
    });
  };
  multi =
    overrides:
    jacquardLib.mkDeployments {
      inputs = {
        nixpkgs = fakeNixpkgs;
        inherit demo;
      };
      root = ./fixtures/multi;
      inherit overrides;
    };
  m = multi { };
  placementWith = f: (multi { placement = f (builtins.fromTOML (builtins.readFile ./fixtures/multi/placement.toml)); }).errors;

  unit = app: name: m.apps.${app}.units.${name};
  lines = text: lib.splitString "\n" text;

  tests = {
    # --- schema ---------------------------------------------------------
    example_manifest_is_valid = {
      expr = jacquardLib.checkApps helloFlake.jacquardApps;
      expected = {
        hello = [ ];
      };
    };

    minimal_manifest_is_valid = {
      expr = errorsOf base;
      expected = [ ];
    };

    schema_errors = {
      expr = {
        schema = rejects "schema: expected 1" (base // { schema = 2; });
        unknownField = rejects "manifest.ports: unknown field" (base // { ports = 1; });
        noProcesses = rejects "at least one process" (base // { processes = { }; });
        packageAndImage = rejects "either package or image" (edit {
          processes.p.image = {
            ref = "x";
            digest = "sha256:0";
          };
        });
        neither = rejects "set package" (base // { processes.p.listen = { }; });
        badDigest = rejects "image: expected" {
          inherit (base) schema platforms;
          processes.p.image.ref = "x";
        };
        protocol = rejects "protocol: expected http, tcp" (edit { processes.p.listen.http.protocol = "udp"; });
        port = rejects "listen.http.port: unknown field" (edit { processes.p.listen.http.port = 80; });
        envName = rejects "env.1X: invalid variable name" (edit { processes.p.env."1X" = "y"; });
        healthEndpoint = rejects "endpoint `web` is not in listen" (edit {
          processes.p.health = {
            http = "/h";
            endpoint = "web";
          };
        });
        healthPath = rejects "health.http: expected a path" (edit {
          processes.p.health = {
            http = "h";
            endpoint = "http";
          };
        });
        schedule = rejects "schedule: expected null or one of" (edit { processes.p.schedule = "often"; });
        scheduledListens = rejects "a scheduled process can't listen" (edit { processes.p.schedule = "daily"; });
        afterUnknown = rejects "after: unknown process `q`" (edit { processes.p.after = [ "q" ]; });
        afterCycle = rejects "`after` has a cycle" (edit {
          processes.p.after = [ "q" ];
          processes.q = {
            package = "x";
            after = [ "p" ];
          };
        });
        postgres = rejects "postgres needs arrive in M5" (edit { needs.db.type = "postgres"; });
        needType = rejects "needs.x.type: expected" (edit { needs.x.type = "queue"; });
        appNeed = rejects "needs.b.endpoint" (edit {
          needs.b = {
            type = "app";
            app = "a";
          };
        });
        device = rejects "needs.d.device: expected gpu, kvm" (edit {
          needs.d = {
            type = "device";
            device = "tpu";
          };
        });
        state = rejects "state: expected null or" (edit { state.keep = true; });
        routeEndpoint = rejects "routes.r.endpoint: expected" (edit { routes.r.endpoint = "p.nope"; });
        routeTcp = rejects "routes need an http endpoint" (edit {
          processes.p.listen.raw.protocol = "tcp";
          routes.r.endpoint = "p.raw";
        });
        routePrefix = rejects "prefix: expected" (edit {
          routes.r = {
            endpoint = "p.http";
            prefix = "sometimes";
          };
        });
        platforms = rejects "platforms: expected" (base // { platforms = [ "windows" ]; });
        compose = rejects "compose runtime arrives in M5" (base // { compose = { }; });
        appName = anyInfix "invalid app name" (jacquardLib.validateManifest "Bad_Name" base);
        longName = anyInfix "longer than 22" (jacquardLib.validateManifest "a-very-long-app-name-xyz" base);
      };
      expected = lib.mapAttrs (_: _: true) tests.schema_errors.expr;
    };

    # --- placeholders ---------------------------------------------------
    placeholder_errors = {
      expr = {
        unknown = rejects "unknown placeholder {nope}" (edit { processes.p.command = [ "x" "{nope}" ]; });
        otherProcess = rejects "unknown placeholder {listen.web.port}" (edit {
          processes.p.env.A = "{listen.web.port}";
        });
        undeclaredNeed = rejects "unknown placeholder {needs.db.url}" (edit { processes.p.env.A = "{needs.db.url}"; });
        stateless = rejects "unknown placeholder {state}" (edit { processes.p.env.A = "{state}"; });
        valueInCommand = rejects "only allowed in env" (edit {
          needs.k.type = "secret";
          processes.p.command = [ "x" "{needs.k.value}" ];
        });
        routes = errorsOf (edit {
          routes.r.endpoint = "p.http";
          processes.p.env.A = "{route.r.url}{route.r.prefix}{app.name}{machine.name}";
        });
      };
      expected = {
        unknown = true;
        otherProcess = true;
        undeclaredNeed = true;
        stateless = true;
        valueInCommand = true;
        routes = [ ];
      };
    };

    placeholder_resolution = {
      expr =
        let
          tbl = jacquardLib.placeholders.table {
            manifest = helloManifest;
            procName = "web";
            ctx = {
              app = "hello";
              machine = "demo";
              host = "127.0.0.1";
              stateDir = "/var/lib/jacquard/hello";
              port = pe: if pe == "web.http" then 41000 else throw pe;
              secretPath = n: "/run/s/${n}";
              needUrl = throw "no app needs";
              routeUrl = r: "https://${r}.example";
              routePrefix = _: "";
            };
          };
          r = jacquardLib.placeholders.resolveString tbl;
        in
        {
          addr = r "{listen.http.addr}";
          mixed = r "x={listen.http.host}:{listen.http.port}/{state}";
          secret = r "{needs.greeting.path}";
          route = r "{route.web.url}{route.web.prefix}";
          ident = r "{app.name}@{machine.name}";
          literalBraces = r ''{"json": true}'';
          value = jacquardLib.placeholders.resolveParts tbl "k={needs.greeting.value}!";
          unknownThrows = fails (r "{nope}");
          valueThrows = fails (r "{needs.greeting.value}");
        };
      expected = {
        addr = "127.0.0.1:41000";
        mixed = "x=127.0.0.1:41000//var/lib/jacquard/hello";
        secret = "/run/s/greeting";
        route = "https://web.example";
        ident = "hello@demo";
        literalBraces = ''{"json": true}'';
        value = [
          "k="
          { secret = "greeting"; }
          "!"
        ];
        unknownThrows = true;
        valueThrows = true;
      };
    };

    # --- deployments: port lock ----------------------------------------
    example_deployments_are_valid = {
      expr = hello.errors;
      expected = [ ];
    };

    endpoints_need_no_lock = {
      expr = (multi { lock = { }; }).endpoints;
      expected = {
        box = [
          "api.server.http"
          "web.web.http"
        ];
        mac = [ "remote.web.http" ];
      };
    };

    missing_port_fails_clearly = {
      expr =
        let
          d = multi {
            lock.ports.box."api.server.http" = 41000;
          };
        in
        {
          errors = d.errors;
          machinesThrow = fails d.machines;
        };
      expected = {
        errors = [
          "jacquard.lock: no port for `remote.web.http` on mac; run `jacquard check --fix-lock`"
          "jacquard.lock: no port for `web.web.http` on box; run `jacquard check --fix-lock`"
        ];
        machinesThrow = true;
      };
    };

    duplicate_ports_rejected = {
      expr = (multi {
        lock.ports = {
          box = {
            "api.server.http" = 41000;
            "web.web.http" = 41000;
          };
          mac."remote.web.http" = 41000;
        };
      }).errors;
      expected = [ "jacquard.lock: box has duplicate ports" ];
    };

    # --- deployments: placement errors ---------------------------------
    placement_errors = {
      expr = {
        unknownInput = anyInfix "has no input `nope`" (placementWith (p: lib.recursiveUpdate p { apps.api.source = "nope"; }));
        noManifest = anyInfix "has no jacquardApps.nope" (placementWith (p: lib.recursiveUpdate p { apps.api.app = "nope"; }));
        container = anyInfix "container runtime arrives in M5" (placementWith (p: lib.recursiveUpdate p { apps.api.runtime = "container"; }));
        public = anyInfix "public routes (Funnel) arrive in M7" (placementWith (p: lib.recursiveUpdate p { apps.api.routes.http.expose = "public"; }));
        noDomain = anyInfix "need [tailnet] domain" (placementWith (p: removeAttrs p [ "tailnet" ]));
        unknownRoute = anyInfix "routes.nope: api has no such route" (placementWith (p: lib.recursiveUpdate p { apps.api.routes.nope.expose = "local"; }));
        unknownKey = anyInfix "apps.api.port: unknown field" (placementWith (p: lib.recursiveUpdate p { apps.api.port = 1; }));
        # remote (on mac) can't reach a loopback-only api on box.
        unreachable = anyInfix "isn't exposed to the tailnet" (placementWith (p: lib.recursiveUpdate p { apps.api.routes.http.expose = "local"; }));
        missingTarget = anyInfix "no placed app `search`" (placementWith (p: lib.recursiveUpdate p { apps.web.needs.backend.app = "search"; }));
        missingSecret = anyInfix "secrets/other.age doesn't exist" (placementWith (p: lib.recursiveUpdate p { apps.api.needs.token.secret = "other"; }));
        platform = anyInfix "api doesn't support darwin" (
          (multi {
            machines.machines.box.system = "aarch64-darwin";
            lock = { };
          }).errors
          ++ (jacquardLib.mkDeployments {
            inputs = {
              nixpkgs = fakeNixpkgs;
              demo = lib.recursiveUpdate demo { jacquardApps.api.platforms = [ "linux" ]; };
            };
            root = ./fixtures/multi;
            overrides.machines.machines.box.system = "aarch64-darwin";
          }).errors
        );
      };
      expected = lib.mapAttrs (_: _: true) tests.placement_errors.expr;
    };

    # machines.toml [builders]: every placed machine's system needs one.
    builder_availability = {
      expr =
        let
          withBuilders =
            builders:
            (multi {
              machines = {
                machines = (builtins.fromTOML (builtins.readFile ./fixtures/multi/machines.toml)).machines;
                inherit builders;
              };
            }).errors;
          missing = withBuilders { x86_64-linux = "local"; };
        in
        {
          missing = builtins.filter (lib.hasInfix "[builders]") missing;
          covered = builtins.filter (lib.hasInfix "[builders]") (withBuilders {
            x86_64-linux = "local";
            aarch64-darwin = "ssh-ng://mac";
          });
          # No [builders] table: no check.
          unchecked = builtins.filter (lib.hasInfix "[builders]") m.errors;
        };
      expected = {
        missing = [
          "placement apps.remote: mac is aarch64-darwin, and machines.toml [builders] has no builder for it (builders: x86_64-linux)"
        ];
        covered = [ ];
        unchecked = [ ];
      };
    };

    root_only_route_cannot_use_a_path = {
      expr = anyInfix "the route is root-only" (
        (jacquardLib.mkDeployments {
          inputs = {
            nixpkgs = fakeNixpkgs;
            demo = lib.recursiveUpdate demo { jacquardApps.api.routes.http.prefix = "root-only"; };
          };
          root = ./fixtures/multi;
        }).errors
      );
      expected = true;
    };

    # --- wiring ---------------------------------------------------------
    multi_is_valid = {
      expr = m.errors;
      expected = [ ];
    };

    app_need_same_machine_is_loopback_and_ordered = {
      expr =
        let
          text = unit "web" "jacquard-app-web-web.service";
        in
        {
          backend = lib.elem ''Environment="BACKEND=http://127.0.0.1:41000"'' (lines text);
          self = lib.elem ''Environment="SELF=http://127.0.0.1:41001"'' (lines text);
          after = lib.elem "After=network.target jacquard-app-api-server.service" (lines text);
          wants = lib.elem "Wants=jacquard-app-api-server.service" (lines text);
        };
      expected = {
        backend = true;
        self = true;
        after = true;
        wants = true;
      };
    };

    app_need_other_machine_is_the_tailnet_url = {
      expr = hasInfix "<string>https://box.tail.ts.net/api</string>" (
        m.apps.remote.units."org.jacquard.app.remote.web.plist"
      );
      expected = true;
    };

    plan_units = {
      expr = map (u: removeAttrs u [ "drvPath" ]) m.machines.box.units;
      expected = [
        {
          id = "app:api";
          kind = "app";
          runtime = "native";
          attr = "jacquard.apps.api.package";
          health = [ { tcp = "127.0.0.1:41000"; } ];
          routes = [
            {
              expose = "tailnet";
              path = "/api";
              target = "127.0.0.1:41000";
            }
          ];
        }
        {
          id = "app:web";
          kind = "app";
          runtime = "native";
          attr = "jacquard.apps.web.package";
          health = [ ];
          routes = [ ];
        }
      ];
    };

    drv_paths_are_derivations = {
      expr = lib.all (u: lib.hasSuffix ".drv" u.drvPath) (m.machines.box.units ++ m.machines.mac.units);
      expected = true;
    };

    # --- systemd renderer ----------------------------------------------
    timers_for_schedules = {
      expr = {
        units = builtins.attrNames m.apps.api.units;
        inherit (m.apps.api.meta) start;
        timer = unit "api" "jacquard-app-api-cleanup.timer";
        oneshot = lib.elem "Type=oneshot" (lines (unit "api" "jacquard-app-api-cleanup.service"));
        noRestart = !(hasInfix "Restart=" (unit "api" "jacquard-app-api-cleanup.service"));
        ordered = lib.elem "After=network.target jacquard-app-api-server.service" (
          lines (unit "api" "jacquard-app-api-cleanup.service")
        );
      };
      expected = {
        units = [
          "jacquard-app-api-cleanup.service"
          "jacquard-app-api-cleanup.timer"
          "jacquard-app-api-server.service"
        ];
        start = [
          "jacquard-app-api-server.service"
          "jacquard-app-api-cleanup.timer"
        ];
        timer = ''
          [Unit]
          Description=Jacquard app api: cleanup (daily)

          [Timer]
          OnCalendar=daily
          Persistent=true
        '';
        oneshot = true;
        noRestart = true;
        ordered = true;
      };
    };

    secret_values_use_a_wrapper = {
      expr =
        let
          exec = lib.findFirst (lib.hasPrefix "ExecStart=") "" (lines (unit "api" "jacquard-app-api-server.service"));
          wrapper = builtins.head (builtins.match ''ExecStart="([^"]*)".*'' exec);
        in
        {
          wrapped = hasInfix "jacquard-app-api-server-env" wrapper;
          args = lib.hasSuffix ''"${pkgs.hello}/bin/hello" "--port" "41000"'' exec;
          # The value is read at start, never written to the store.
          noTokenEnv = !(hasInfix "TOKEN" (unit "api" "jacquard-app-api-server.service"));
          credential = lib.elem "LoadCredential=token:/run/jacquard/secrets/api/token" (
            lines (unit "api" "jacquard-app-api-server.service")
          );
        };
      expected = {
        wrapped = true;
        args = true;
        noTokenEnv = true;
        credential = true;
      };
    };

    # Golden: the example app's unit, in full.
    golden_systemd_unit = {
      expr = helloApp.units."jacquard-app-hello-web.service";
      expected = ''
        [Unit]
        Description=Jacquard app hello: web
        After=network.target

        [Service]
        Type=simple
        ExecStart="${helloPkg}/bin/hello-server" "--listen" "127.0.0.1:41000"
        Environment="HELLO_GREETING_FILE=/run/credentials/jacquard-app-hello-web.service/greeting"
        Environment="HELLO_NAME=hello@demo"
        Environment="HELLO_STATE=/var/lib/jacquard/hello"
        Environment="HELLO_URL=https://hello.example.ts.net"
        DynamicUser=yes
        User=jacquard-hello
        StateDirectory=jacquard/hello
        StateDirectoryMode=0700
        WorkingDirectory=/var/lib/jacquard/hello
        LoadCredential=greeting:/run/jacquard/secrets/hello/greeting
        UMask=0077
        NoNewPrivileges=yes
        ProtectSystem=strict
        ProtectHome=yes
        PrivateTmp=yes
        ProtectKernelTunables=yes
        ProtectKernelModules=yes
        ProtectKernelLogs=yes
        ProtectControlGroups=yes
        ProtectClock=yes
        ProtectHostname=yes
        ProtectProc=invisible
        RestrictNamespaces=yes
        RestrictRealtime=yes
        RestrictSUIDSGID=yes
        RemoveIPC=yes
        LockPersonality=yes
        RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
        CapabilityBoundingSet=
        AmbientCapabilities=
        SystemCallArchitectures=native
        SystemCallFilter=@system-service
        PrivateDevices=yes
        SocketBindAllow=tcp:41000
        SocketBindDeny=any
        Restart=on-failure
        RestartSec=2
      '';
    };

    golden_meta = {
      expr = helloApp.meta;
      expected = {
        schema = 1;
        app = "hello";
        machine = "demo";
        init = "systemd";
        units = [ "jacquard-app-hello-web.service" ];
        start = [ "jacquard-app-hello-web.service" ];
        secrets = [
          {
            name = "greeting";
            file = "secrets/greeting.age";
          }
        ];
        age = "${pkgs.age}/bin/age";
        health = [ { http = "http://127.0.0.1:41000/healthz"; } ];
        probes = [
          [
            "${pkgs.curl}/bin/curl"
            "-fsS"
            "--max-time"
            "5"
            "-o"
            "/dev/null"
            "http://127.0.0.1:41000/healthz"
          ]
        ];
        routes = [
          {
            expose = "tailnet";
            service = "svc:hello";
            target = "127.0.0.1:41000";
          }
        ];
        ingress = [
          {
            route = "web";
            service = "svc:hello";
            target = "http://127.0.0.1:41000";
          }
        ];
      };
    };

    # --- launchd renderer ----------------------------------------------
    golden_launchd_plist = {
      expr =
        let
          d = jacquardLib.mkDeployments {
            inputs = {
              nixpkgs = fakeNixpkgs;
              hello = helloFlake;
            };
            root = ../../examples/deployments;
            overrides.machines.machines.demo.system = "aarch64-darwin";
          };
        in
        {
          names = builtins.attrNames d.apps.hello.units;
          inherit (d.apps.hello.meta) init start user;
          # Tabs shown as two spaces.
          plist = lib.replaceStrings [ "\t" ] [ "  " ] d.apps.hello.units."org.jacquard.app.hello.web.plist";
        };
      expected = {
        names = [ "org.jacquard.app.hello.web.plist" ];
        init = "launchd";
        start = [ "org.jacquard.app.hello.web" ];
        user = "_jacquard-hello";
        plist = ''
          <?xml version="1.0" encoding="UTF-8"?>
          <!DOCTYPE plist PUBLIC "-//Apple Computer//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
          <plist version="1.0">
          <dict>
            <key>EnvironmentVariables</key>
            <dict>
              <key>HELLO_GREETING_FILE</key>
              <string>/var/run/jacquard/secrets/hello/greeting</string>
              <key>HELLO_NAME</key>
              <string>hello@demo</string>
              <key>HELLO_STATE</key>
              <string>/Library/Application Support/jacquard/hello</string>
              <key>HELLO_URL</key>
              <string>https://hello.example.ts.net</string>
            </dict>
            <key>KeepAlive</key>
            <true/>
            <key>Label</key>
            <string>org.jacquard.app.hello.web</string>
            <key>ProgramArguments</key>
            <array>
              <string>${helloPkg}/bin/hello-server</string>
              <string>--listen</string>
              <string>127.0.0.1:41000</string>
            </array>
            <key>RunAtLoad</key>
            <true/>
            <key>StandardErrorPath</key>
            <string>/Library/Logs/jacquard/hello/web.log</string>
            <key>StandardOutPath</key>
            <string>/Library/Logs/jacquard/hello/web.log</string>
            <key>UserName</key>
            <string>_jacquard-hello</string>
            <key>WorkingDirectory</key>
            <string>/Library/Application Support/jacquard/hello</string>
          </dict>
          </plist>'';
      };
    };

    launchd_schedules = {
      expr = hasInfix "<key>StartCalendarInterval</key>" (
        (jacquardLib.mkDeployments {
          inputs = {
            nixpkgs = fakeNixpkgs;
            inherit demo;
          };
          root = ./fixtures/multi;
          overrides.machines.machines.box.system = "aarch64-darwin";
        }).apps.api.units."org.jacquard.app.api.cleanup.plist"
      );
      expected = true;
    };

    # --- dev renderer ---------------------------------------------------
    dev_render = {
      expr =
        let
          d = jacquardLib.renderDev {
            inherit pkgs;
            app = "hello";
            appManifest = helloManifest;
            packages = helloFlake.packages.x86_64-linux;
            ports."web.http" = 5555;
            stateDir = "/w/.jacquard/state/hello";
            secretsDir = "/w/.jacquard/secrets";
          };
          p = builtins.head d.processes;
        in
        {
          inherit (d) routes;
          inherit (p) name argv env;
          build = p.build == [ helloPkg.drvPath ];
          info = jacquardLib.devInfo "hello" helloManifest;
          missingWith = fails (
            jacquardLib.renderDev {
              inherit pkgs;
              app = "web";
              appManifest = demo.jacquardApps.web;
              packages.hello = pkgs.hello;
              ports."web.http" = 1;
              stateDir = "/s";
              secretsDir = "/x";
            }
          );
        };
      expected = {
        routes.web = "http://127.0.0.1:5555";
        name = "web";
        argv = [
          "${helloPkg}/bin/hello-server"
          "--listen"
          "127.0.0.1:5555"
        ];
        env = {
          HELLO_GREETING_FILE = "/w/.jacquard/secrets/greeting";
          HELLO_NAME = "hello@dev";
          HELLO_STATE = "/w/.jacquard/state/hello";
          HELLO_URL = "http://127.0.0.1:5555";
        };
        build = true;
        info = {
          endpoints = [ "web.http" ];
          secrets = [ "greeting" ];
          apps = [ ];
        };
        missingWith = true;
      };
    };
  };
in
import ./harness.nix { inherit pkgs; } "jacquard-app-tests" tests
