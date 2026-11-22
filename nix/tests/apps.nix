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
  # The same app with a start-up grace (a first start that downloads).
  helloSlow =
    (jacquardLib.mkDeployments {
      inputs = {
        nixpkgs = fakeNixpkgs;
        hello = helloFlake // {
          jacquardApps.hello = lib.recursiveUpdate helloFlake.jacquardApps.hello {
            processes.web.health = {
              grace = 120;
              firstGrace = 3600;
            };
          };
        };
      };
      root = ../../examples/deployments;
    }).apps.hello;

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
  composeApp = c: {
    inherit (base) schema platforms;
    compose = {
      file = "compose.yml";
    }
    // c;
  };

  # Containers, compose, Postgres and backups (fixtures/deployments.nix).
  fixtures = import ./fixtures/deployments.nix {
    inherit pkgs jacquardLib;
    nixpkgs = fakeNixpkgs;
  };
  ct = fixtures.containers { };
  needs = fixtures.needs { };
  ctErrors = edit: (fixtures.containers { inherit edit; }).errors;
  onDarwin = {
    machines.demo = {
      system = "aarch64-darwin";
    };
  };
  # The line of `text` that starts with `prefix`.
  lineOf = prefix: text: lib.findFirst (lib.hasPrefix prefix) "" (lib.splitString "\n" text);
  # The quoted words of a unit's Exec line.
  words = line: map builtins.head (lib.filter lib.isList (builtins.split ''"([^"]*)"'' line));
  podman = "${pkgs.podman}/bin/podman";
  ctHello = ct.apps.hello.units."jacquard-app-hello-web.service";
  ctLoader = builtins.head (words (lineOf "ExecStartPre=" ctHello));
  ctRef = lib.last (words (lineOf "ExecStart=" ctHello));

  needsPlacement = builtins.fromTOML (builtins.readFile ./fixtures/needs/placement.toml);
  notesFlake = import ./fixtures/needs/notes.nix { inherit pkgs; };
  # The needs fixture with notes' manifest edited.
  needsWith =
    edit: overrides:
    jacquardLib.mkDeployments {
      inputs = {
        nixpkgs = fakeNixpkgs;
        notes = notesFlake // {
          jacquardApps.notes = lib.recursiveUpdate notesFlake.jacquardApps.notes edit;
        };
      };
      root = ./fixtures/needs;
      inherit overrides;
    };
  notesUnit = needs.apps.notes.units."jacquard-app-notes-web.service";
  pgUnit = needs.postgres.demo.units."jacquard-app-jacquard-postgres-server.service";

  # A pinned third-party image.
  grafDigest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
  image =
    {
      hash ? lib.fakeHash,
      env ? { },
      needs ? { },
      darwin ? false,
    }:
    jacquardLib.mkDeployments {
      inputs = {
        nixpkgs = fakeNixpkgs;
        graf.jacquardApps.graf = {
          schema = 1;
          processes.server = {
            image = {
              ref = "docker.io/grafana/grafana";
              digest = "sha256:${grafDigest}";
              inherit hash;
            };
            env = {
              GF_SERVER_HTTP_PORT = "{listen.http.port}";
              GF_PATHS_DATA = "{state}";
            }
            // env;
            listen.http.protocol = "http";
          };
          inherit needs;
          state = { };
          platforms = [
            "linux"
            "darwin"
          ];
        };
      };
      root = ./fixtures/multi;
      overrides = {
        placement.apps.graf = {
          source = "graf";
          machine = "box";
        }
        // lib.optionalAttrs (needs ? token) { needs.token.secret = "api-token"; };
        lock.ports.box."graf.server.http" = 41000;
      }
      // lib.optionalAttrs darwin { machines.machines.box.system = "aarch64-darwin"; };
    };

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
        healthGrace = rejects "health.grace: expected a positive number of seconds" (edit {
          processes.p.health = {
            tcp = "http";
            grace = 0;
          };
        });
        healthFirstGrace = rejects "health.firstGrace: expected a positive number of seconds" (edit {
          processes.p.health = {
            tcp = "http";
            firstGrace = "1h";
          };
        });
        paramDefault = rejects "params.ctx.default: expected a string" (edit { params.ctx.default = 4096; });
        paramName = rejects "params.n-1: invalid name" (edit { params."n-1".default = "x"; });
        paramUnknownPlaceholder = rejects "unknown placeholder {param.ctx}" (edit {
          processes.p.env.CTX = "{param.ctx}";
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
        postgresKeys = rejects "needs.db.size: unknown field" (edit {
          needs.db = {
            type = "postgres";
            size = 1;
          };
        });
        postgresUrlInCommand = rejects "{needs.db.url} holds a secret" (edit {
          needs.db.type = "postgres";
          processes.p.command = [ "x" "{needs.db.url}" ];
        });
        imageHash = rejects "image: expected" (base // {
          processes.p.image = {
            ref = "x";
            digest = "sha256:0";
            hash = 1;
          };
        });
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
        composeAndProcesses = rejects "a compose app has no processes" (
          base // { compose.file = "c.yml"; }
        );
        composeFile = rejects "compose.file: expected a path relative" (composeApp { file = "../c.yml"; });
        composePort = rejects "compose.listen.web.port: expected" (composeApp {
          listen.web = {
            service = "s";
            port = "80";
            protocol = "http";
          };
        });
        composeCommandHealth = rejects "no command probes for compose" (composeApp {
          health.command = [ "true" ];
        });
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
        runtime = anyInfix "expected native, container, image or compose" (placementWith (p: lib.recursiveUpdate p { apps.api.runtime = "vm"; }));
        notCompose = anyInfix "api can only run as native, container" (placementWith (p: lib.recursiveUpdate p { apps.api.runtime = "compose"; }));
        # remote runs on mac (darwin): containers need Linux.
        darwinContainer = anyInfix "the container runtime needs Linux" (placementWith (p: lib.recursiveUpdate p { apps.remote.runtime = "container"; }));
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

    # Placement sets a declared param per machine (manyhands' graft
    # 01a10e59-e49c); the default applies otherwise; undeclared ones fail.
    params = {
      expr =
        let
          tuned = helloFlake // {
            jacquardApps.hello = lib.recursiveUpdate helloFlake.jacquardApps.hello {
              params.style = {
                default = "plain";
                description = "How to greet";
              };
              processes.web.env.HELLO_STYLE = "{param.style}";
            };
          };
          placementToml = builtins.fromTOML (builtins.readFile ../../examples/deployments/placement.toml);
          deploy =
            params:
            jacquardLib.mkDeployments {
              inputs = {
                nixpkgs = fakeNixpkgs;
                hello = tuned;
              };
              root = ../../examples/deployments;
              overrides.placement = lib.recursiveUpdate placementToml {
                apps.hello = lib.optionalAttrs (params != null) { inherit params; };
              };
            };
          envOf = d: lineOf "Environment=\"HELLO_STYLE=" d.apps.hello.units."jacquard-app-hello-web.service";
        in
        {
          set = envOf (deploy { style = "loud"; });
          default = envOf (deploy null);
          undeclared = anyInfix "the manifest declares no param `volume`" (deploy { volume = "11"; }).errors;
          notString = anyInfix "params.style: expected a string" (deploy { style = 3; }).errors;
        };
      expected = {
        set = ''Environment="HELLO_STYLE=loud"'';
        default = ''Environment="HELLO_STYLE=plain"'';
        undeclared = true;
        notString = true;
      };
    };

    # Placement names machines the machine source must define (vg-paradigms'
    # graft 01a16a18-44a6; `jacquard check --machines`).
    machine_names = {
      expr = {
        known = hello.machineErrors [
          "demo"
          "other"
        ];
        unknown = hello.machineErrors [ "other" ];
      };
      expected = {
        known = [ ];
        unknown = [
          "placement apps.hello.machine: the machine source defines no machine `demo` (it has other)"
        ];
      };
    };

    health_grace_reaches_meta = {
      expr = {
        inherit (helloSlow.meta) healthGrace healthFirstGrace health;
      };
      expected = {
        healthGrace = 120;
        healthFirstGrace = 3600;
        # The plan's health check stays { http } only.
        health = [ { http = "http://127.0.0.1:41000/healthz"; } ];
      };
    };

    golden_meta = {
      expr = helloApp.meta;
      expected = {
        schema = 1;
        app = "hello";
        runtime = "native";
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
        healthGrace = 60;
        healthFirstGrace = 60;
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

    launchd_after_and_activation = {
      expr =
        let
          d = multi { machines.machines.box.system = "aarch64-darwin"; };
          meta = d.apps.api.meta;
        in
        {
          # Within the app (cleanup after server) and across apps (web needs api).
          cleanupWaits = hasInfix "jacquard-app-api-cleanup-after" d.apps.api.units."org.jacquard.app.api.cleanup.plist";
          serverDoesnt = !(hasInfix "-after" d.apps.api.units."org.jacquard.app.api.server.plist");
          webWaits = hasInfix "jacquard-app-web-web-after" d.apps.web.units."org.jacquard.app.web.web.plist";
          scripts = map (k: hasInfix "jacquard-app-api-${k}" (builtins.head meta.${k})) [
            "setup"
            "activate"
            "deactivate"
          ];
        };
      expected = {
        cleanupWaits = true;
        serverDoesnt = true;
        webWaits = true;
        scripts = [
          true
          true
          true
        ];
      };
    };

    # --- containers -----------------------------------------------------
    containers_are_valid = {
      expr = {
        inherit (ct) errors;
        runtimes = map (u: "${u.id} ${u.runtime}") ct.machines.demo.units;
      };
      expected = {
        errors = [ ];
        runtimes = [
          "app:hello container"
          "app:site compose"
        ];
      };
    };

    # Golden: the example app as a container.
    golden_container_unit = {
      expr = ctHello;
      expected = ''
        [Unit]
        Description=Jacquard app hello: web
        After=network.target

        [Service]
        Type=simple
        ExecStartPre="${ctLoader}"
        ExecStart="${podman}" "run" "--rm" "--name=jacquard-app-hello-web" "--pull=never" "--read-only" "--tmpfs=/tmp" "--cap-drop=all" "--security-opt=no-new-privileges" "--network=bridge" "--publish=127.0.0.1:41000:41000" "--volume=/var/lib/jacquard/hello:/var/lib/jacquard/hello" "--volume=/run/credentials/jacquard-app-hello-web.service:/run/secrets:ro" "${ctRef}"
        ExecStop="${podman}" "stop" "--time=10" "jacquard-app-hello-web"
        StateDirectory=jacquard/hello
        StateDirectoryMode=0700
        LoadCredential=greeting:/run/jacquard/secrets/hello/greeting
        KillMode=mixed
        TimeoutStartSec=600
        Restart=on-failure
        RestartSec=2
      '';
    };

    container_image_is_local_and_probed_from_the_host = {
      expr = {
        ref = lib.hasPrefix "localhost/jacquard-hello-web:" ctRef;
        inherit (ct.apps.hello.meta) health;
        docker = lib.hasPrefix "jacquard-hello-web:" (
          lib.last (words (lineOf "ExecStart=" (fixtures.containers { edit.containers.engine = "docker"; }).apps.hello.units."jacquard-app-hello-web.service"))
        );
      };
      expected = {
        ref = true;
        health = [ { http = "http://127.0.0.1:41000/healthz"; } ];
        docker = true;
      };
    };

    image_runtime = {
      expr =
        let
          d = image { };
          start = words (lineOf "ExecStart=" d.apps.graf.units."jacquard-app-graf-server.service");
        in
        {
          inherit (d) errors;
          inherit (d.apps.graf.unit) runtime;
          ref = lib.last start;
          envFile = lib.any (lib.hasPrefix "--env-file=/nix/store/") start;
          workdir = lib.elem "--workdir=/var/lib/jacquard/graf" start;
          notReadOnly = !(lib.elem "--read-only" start);
          noHash = anyInfix "image.hash is needed" (image { hash = ""; }).errors;
          secretEnv = anyInfix "an image can't take secret values" (
            image {
              env.TOKEN = "{needs.token.value}";
              needs.token.type = "secret";
            }
          ).errors;
          darwin = anyInfix "the image runtime needs Linux" (image { darwin = true; }).errors;
        };
      expected = {
        errors = [ ];
        runtime = "image";
        ref = "docker.io/grafana/grafana:jacquard-${lib.substring 0 12 grafDigest}";
        envFile = true;
        workdir = true;
        notReadOnly = true;
        noHash = true;
        secretEnv = true;
        darwin = true;
      };
    };

    compose_unit = {
      expr =
        let
          u = ct.apps.site.units."jacquard-app-site-compose.service";
          start = words (lineOf "ExecStart=" u);
          stop = words (lineOf "ExecStop=" u);
        in
        {
          head = lib.take 4 start;
          file = lib.hasSuffix "/compose.yml" (lib.elemAt start 5);
          overrides = [
            (lib.elemAt start 7)
            (lib.hasSuffix "-ports.yml" (lib.elemAt start 9))
            (lib.elemAt start 11)
          ];
          up = lib.last start;
          down = lib.last stop;
          lines = lib.filter (l: lib.elem l (lines u)) [
            "RuntimeDirectory=jacquard-app-site-compose"
            "StateDirectory=jacquard/site"
            "LoadCredential=greeting:/run/jacquard/secrets/site/greeting"
          ];
          inherit (ct.apps.site.meta) start health;
        };
      expected = {
        head = [
          podman
          "compose"
          "--project-name"
          "site"
        ];
        file = true;
        overrides = [
          "/run/jacquard-app-site-compose/reset.yml"
          true
          "/run/jacquard-app-site-compose/env"
        ];
        up = "up";
        down = "down";
        lines = [
          "RuntimeDirectory=jacquard-app-site-compose"
          "StateDirectory=jacquard/site"
          "LoadCredential=greeting:/run/jacquard/secrets/site/greeting"
        ];
        start = [ "jacquard-app-site-compose.service" ];
        health = [ { http = "http://127.0.0.1:41001/greeting.txt"; } ];
      };
    };

    containers_rejected_on_darwin = {
      expr =
        let
          errs = (fixtures.containers { machines = onDarwin; }).errors;
        in
        {
          container = anyInfix "apps.hello.runtime: the container runtime needs Linux" errs;
          compose = anyInfix "apps.site.runtime: the compose runtime needs Linux" errs;
        };
      expected = {
        container = true;
        compose = true;
      };
    };

    compose_cannot_reach_host_loopback = {
      expr = anyInfix "a compose app can't reach Postgres" (
        (jacquardLib.mkDeployments {
          inputs = {
            nixpkgs = fakeNixpkgs;
            site = lib.recursiveUpdate (import ./fixtures/site) { jacquardApps.site.needs.db.type = "postgres"; };
          };
          root = ./fixtures/needs;
          overrides.placement.apps.site = {
            source = "site";
            machine = "demo";
            needs.greeting.secret = "backup-password";
            needs.db.secret = "notes-db";
          };
        }).errors
      );
      expected = true;
    };

    # --- Postgres ---------------------------------------------------------
    postgres_need = {
      expr = {
        inherit (needs) errors endpoints generate;
        units = map (u: u.id) needs.machines.demo.units;
        env = lib.filter (lib.hasPrefix "Environment=") (lines notesUnit);
        urlIsWrapped = !(hasInfix "DATABASE_URL" notesUnit) && hasInfix "jacquard-app-notes-web-env" (lineOf "ExecStart=" notesUnit);
        ordered = lib.elem "After=network.target jacquard-app-jacquard-postgres-server.service" (lines notesUnit);
        credential = lib.elem "LoadCredential=db:/run/jacquard/secrets/notes/db" (lines notesUnit);
        pg = lib.filter (l: lib.elem l (lines pgUnit)) [
          "Type=notify"
          "LoadCredential=notes-db:/run/jacquard/secrets/jacquard-postgres/notes-db"
          "RuntimeDirectory=jacquard-postgres"
          "StateDirectory=jacquard/jacquard-postgres"
          "SocketBindAllow=tcp:41000"
        ];
        pgArgs = lib.drop 1 (words (lineOf "ExecStart=" pgUnit));
        pgHooks = map (k: lib.hasPrefix "${k}=\"/nix/store/" (lineOf "${k}=" pgUnit)) [
          "ExecStartPre"
          "ExecStartPost"
        ];
        inherit (needs.postgres.demo.meta) secrets health;
      };
      expected = {
        errors = [ ];
        endpoints.demo = [ "jacquard-postgres.server.pg" ];
        generate = [ ];
        units = [
          "app:jacquard-postgres"
          "app:notes"
        ];
        env = [
          ''Environment="NOTES_DB_HOST=127.0.0.1"''
          ''Environment="NOTES_DB_NAME=notes"''
          ''Environment="NOTES_DB_PORT=41000"''
          ''Environment="NOTES_DB_USER=notes"''
          ''Environment="NOTES_PASSWORD_FILE=/run/credentials/jacquard-app-notes-web.service/db"''
          ''Environment="NOTES_STATE=/var/lib/jacquard/notes"''
        ];
        urlIsWrapped = true;
        ordered = true;
        credential = true;
        pg = [
          "Type=notify"
          "LoadCredential=notes-db:/run/jacquard/secrets/jacquard-postgres/notes-db"
          "RuntimeDirectory=jacquard-postgres"
          "StateDirectory=jacquard/jacquard-postgres"
          "SocketBindAllow=tcp:41000"
        ];
        pgArgs = [
          "-D"
          "/var/lib/jacquard/jacquard-postgres/data"
          "-c"
          "listen_addresses=127.0.0.1"
          "-c"
          "port=41000"
          "-c"
          "unix_socket_directories=/run/jacquard-postgres"
        ];
        pgHooks = [
          true
          true
        ];
        secrets = [
          {
            name = "notes-db";
            file = "secrets/notes-db.age";
          }
        ];
        health = [ { tcp = "127.0.0.1:41000"; } ];
      };
    };

    postgres_errors_and_generation = {
      expr =
        let
          other = fixtures.needs { overrides.placement = lib.recursiveUpdate needsPlacement { apps.notes.needs.db.secret = "other-db"; }; };
        in
        {
          missing = anyInfix "secrets/other-db.age (its generated password) doesn't exist" other.errors;
          inherit (other) generate;
          noPort = anyInfix "no port for `jacquard-postgres.server.pg` on demo" (fixtures.needs { overrides.lock = { }; }).errors;
          reserved = anyInfix "`jacquard-postgres` is reserved" (
            fixtures.needs { overrides.placement = lib.recursiveUpdate needsPlacement { apps.jacquard-postgres = { source = "notes"; app = "notes"; machine = "demo"; }; }; }
          ).errors;
          darwin = anyInfix "the built-in Postgres runs on Linux only" (
            (needsWith { platforms = [ "linux" "darwin" ]; } { machines.machines.demo.system = "aarch64-darwin"; }).errors
          );
          # A container with a Postgres need shares the host network.
          hostNetwork =
            let
              start = words (lineOf "ExecStart=" (needsWith { } { placement = lib.recursiveUpdate needsPlacement { apps.notes.runtime = "container"; }; }).apps.notes.units."jacquard-app-notes-web.service");
            in
            lib.elem "--network=host" start && !(lib.any (lib.hasPrefix "--publish") start);
        };
      expected = {
        missing = true;
        generate = [
          {
            file = "secrets/other-db.age";
            recipients = [ "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDPQXmEVMVLmeFRyafKMVWgPDkv8/uRBTwmcEDatZzMD snakeoil" ];
          }
        ];
        noPort = true;
        reserved = true;
        darwin = true;
        hostNetwork = true;
      };
    };

    # --- devices ----------------------------------------------------------
    devices = {
      expr =
        let
          kvm = {
            needs.vm = {
              type = "device";
              device = "kvm";
            };
          };
          kvmApp = needsWith kvm { };
          native = kvmApp.apps.notes.units."jacquard-app-notes-web.service";
          # What the machine source states, as jacquard.lib.machineCapabilities
          # reads it from its estate export.
          stating =
            caps:
            kvmApp.capabilityErrors (
              jacquardLib.machineCapabilities { estate.demo.capabilities = caps; }
            );
          inContainer = (needsWith kvm { placement = lib.recursiveUpdate needsPlacement { apps.notes.runtime = "container"; }; }).apps.notes.units."jacquard-app-notes-web.service";
          # A machine that reports a GPU (manyhands' graft 01a10e59-e48c).
          withGpu = lib.recursiveUpdate (builtins.fromTOML (builtins.readFile ./fixtures/needs/machines.toml)) {
            machines.demo.capabilities = [ "gpu" ];
          };
          gpu =
            (needsWith {
              needs.card = {
                type = "device";
                device = "gpu";
              };
            } { machines = withGpu; }).apps.notes.units."jacquard-app-notes-web.service";
          deviceLines =
            unit:
            lib.filter (
              l: lib.hasPrefix "Device" l || lib.hasPrefix "SupplementaryGroups" l || l == "PrivateDevices=yes"
            ) (lines unit);
        in
        {
          native = deviceLines native;
          gpu = deviceLines gpu;
          container = lib.elem "--device=/dev/kvm" (words (lineOf "ExecStart=" inContainer));
          missing = anyInfix "demo doesn't report device `gpu`" (
            needsWith {
              needs.vm = {
                type = "device";
                device = "gpu";
              };
            } { }
          ).errors;
          # kvm: the machine source's capabilities, not machines.toml (which
          # has none), so placement alone has no error for it.
          kvmPlacementErrors = kvmApp.errors;
          kvmStated = stating [
            "kvm"
            "vulkan"
          ];
          kvmNotStated = stating [ "vulkan" ];
          kvmNothingStated = kvmApp.capabilityErrors (jacquardLib.machineCapabilities { });
        };
      expected = {
        kvmPlacementErrors = [ ];
        kvmStated = [ ];
        kvmNotStated = [
          "placement apps.notes.needs.vm: demo doesn't state the capability `kvm` in the machine source (estate.demo.capabilities: vulkan)"
        ];
        kvmNothingStated = [
          "placement apps.notes.needs.vm: demo doesn't state the capability `kvm` in the machine source (estate.demo.capabilities: none)"
        ];
        native = [
          "DevicePolicy=closed"
          "DeviceAllow=/dev/kvm rw"
          "SupplementaryGroups=kvm"
        ];
        gpu = [
          "DevicePolicy=closed"
          "DeviceAllow=char-drm rw"
          "DeviceAllow=/dev/kfd rw"
          "DeviceAllow=/dev/dxg rw"
          "SupplementaryGroups=render video"
        ];
        container = true;
        missing = true;
      };
    };

    # --- backups ----------------------------------------------------------
    backup_job = {
      expr =
        let
          b = needs.apps.notes.units."jacquard-app-notes-backup.service";
        in
        {
          inherit (needs.apps.notes.meta) start secrets;
          lines = lib.filter (l: lib.elem l (lines b)) [
            "Type=oneshot"
            ''Environment="RESTIC_REPOSITORY=/var/backup/restic"''
            "LoadCredential=_backup:/run/jacquard/secrets/notes/_backup"
            "CacheDirectory=jacquard-backup/notes"
          ];
          timer = needs.apps.notes.units."jacquard-app-notes-backup.timer";
          # The app itself never sees the backup password.
          appBlind = !(hasInfix "_backup" notesUnit);
          noRepo = anyInfix "state.backup needs [backup] repository" (
            fixtures.needs { overrides.placement = removeAttrs needsPlacement [ "backup" ]; }
          ).errors;
        };
      expected = {
        start = [
          "jacquard-app-notes-web.service"
          "jacquard-app-notes-backup.timer"
        ];
        secrets = [
          {
            name = "db";
            file = "secrets/db.age";
          }
          {
            name = "_backup";
            file = "secrets/_backup.age";
          }
        ];
        lines = [
          "Type=oneshot"
          ''Environment="RESTIC_REPOSITORY=/var/backup/restic"''
          "LoadCredential=_backup:/run/jacquard/secrets/notes/_backup"
          "CacheDirectory=jacquard-backup/notes"
        ];
        timer = ''
          [Unit]
          Description=Jacquard app notes: backup (daily)

          [Timer]
          OnCalendar=daily
          Persistent=true
        '';
        appBlind = true;
        noRepo = true;
      };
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

    dev_container = {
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
            container = true;
          };
          p = builtins.head d.processes;
        in
        {
          head = lib.take 5 p.argv;
          mounts = lib.filter (a: lib.hasPrefix "--publish" a || lib.hasPrefix "--volume" a) p.argv;
          defaultNetwork = !(lib.any (lib.hasPrefix "--network") p.argv);
          ref = lib.hasPrefix "localhost/jacquard-hello-web:" (lib.last p.argv);
          load = lib.hasSuffix "-load" (builtins.head p.load);
          inherit (p) cleanup env;
          builds = builtins.length p.build;
        };
      expected = {
        head = [
          "podman"
          "run"
          "--rm"
          "--name=jacquard-dev-hello-web"
          "--pull=never"
        ];
        mounts = [
          "--publish=127.0.0.1:5555:5555"
          "--volume=/w/.jacquard/state/hello:/w/.jacquard/state/hello"
          "--volume=/w/.jacquard/secrets:/run/secrets:ro"
        ];
        defaultNetwork = true;
        ref = true;
        load = true;
        cleanup = [
          "podman"
          "rm"
          "--force"
          "jacquard-dev-hello-web"
        ];
        env = { };
        builds = 2;
      };
    };
  };
in
import ./harness.nix { inherit pkgs; } "jacquard-app-tests" tests
