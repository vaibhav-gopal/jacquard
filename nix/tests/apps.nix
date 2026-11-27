# Pure evaluation tests for the app manifest (schema, validation,
# placeholders), port allocation and the systemd and dev renderers.
#
# tend: Jacquard / Testing
{ pkgs, jacquardLib }:
let
  inherit (pkgs) lib;
  system = pkgs.stdenv.hostPlatform.system;
  fails = x: !(builtins.tryEval (builtins.deepSeq x x)).success;
  anyInfix = needle: lib.any (lib.hasInfix needle);

  # Every system maps to the host's pkgs: evaluation only, never built.
  fakeNixpkgs = {
    inherit lib;
    legacyPackages = lib.genAttrs [
      "x86_64-linux"
      "aarch64-linux"
      "x86_64-darwin"
      "aarch64-darwin"
    ] (_: pkgs);
  };

  helloManifest = import ../../examples/hello-app/jacquard.nix;
  helloFlake = (import ../../examples/hello-app/flake.nix).outputs {
    self = helloFlake;
    nixpkgs = fakeNixpkgs;
    jacquard.lib = jacquardLib;
  };
  helloPackages = helloFlake.packages.${system};

  # The example app rendered for systemd on a machine `box`.
  renderHello =
    {
      appManifest ? helloManifest,
    }:
    let
      ports = jacquardLib.allocatePorts {
        endpoints = jacquardLib.appEndpoints { hello = appManifest; };
      };
    in
    jacquardLib.renderers.systemd.render {
      inherit pkgs;
      inst = {
        app = "hello";
        machine = "box";
        manifest = appManifest;
        packages = helloPackages;
        ctx = {
          app = "hello";
          machine = "box";
          port = pe: ports."hello.${pe}";
          needUrl = n: throw "no app need `${n}`";
          routeUrl = _: "https://hello.example";
          routePrefix = _: "";
        };
        secrets = lib.optional (appManifest.needs ? greeting) {
          name = "greeting";
          path = "/run/secrets/hello-greeting";
        };
        routes.web = "https://hello.example";
      };
    };
  hello = renderHello { };
  helloService = hello.units."jacquard-app-hello-web.service";
  hasLine = line: text: lib.elem line (lib.splitString "\n" text);
  lineOf = prefix: text: lib.findFirst (lib.hasPrefix prefix) "" (lib.splitString "\n" text);

  helloDev = jacquardLib.renderDev {
    inherit pkgs;
    app = "hello";
    appManifest = helloManifest;
    packages = helloPackages;
    ports."web.http" = 5000;
    stateDir = "/tmp/state";
    cacheDir = "/tmp/cache";
    secretsDir = "/tmp/secrets";
  };

  # hello keeping a download cache in {cache} (Alfred's XDG_CACHE_HOME).
  cachingHello = lib.recursiveUpdate helloManifest {
    processes.web.env.XDG_CACHE_HOME = "{cache}";
  };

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

  allocate = jacquardLib.allocatePorts;

  tests = {
    # The example app's manifest is valid as written.
    exampleIsValid = {
      expr = jacquardLib.checkApps { hello = helloManifest; };
      expected.hello = [ ];
    };
    baseIsValid = {
      expr = errorsOf base;
      expected = [ ];
    };

    schemaVersion = {
      expr = rejects "schema: expected 1" (base // { schema = 2; });
      expected = true;
    };
    unknownField = {
      expr = rejects "manifest.where: unknown field" (base // { where = "box"; });
      expected = true;
    };
    noProcesses = {
      expr = rejects "processes: expected at least one process" (removeAttrs base [ "processes" ]);
      expected = true;
    };
    badAppName = {
      expr = anyInfix "invalid app name" (jacquardLib.validateManifest "Bad_Name" base);
      expected = true;
    };
    longAppName = {
      expr = anyInfix "longer than 22" (jacquardLib.validateManifest "a-very-long-app-name-indeed" base);
      expected = true;
    };
    portsAreNotTheManifests = {
      expr = rejects "processes.p.listen.http.port: unknown field" (edit {
        processes.p.listen.http.port = 8080;
      });
      expected = true;
    };
    healthNeedsAnHttpEndpoint = {
      expr = rejects "is not an http endpoint" (edit {
        processes.p.listen.raw.protocol = "tcp";
        processes.p.health = {
          http = "/";
          endpoint = "raw";
        };
      });
      expected = true;
    };
    afterCycle = {
      expr = rejects "`after` has a cycle" (edit {
        processes.p.after = [ "q" ];
        processes.q = {
          package = "y";
          after = [ "p" ];
        };
      });
      expected = true;
    };
    scheduledCantListen = {
      expr = rejects "a scheduled process can't listen" (edit { processes.p.schedule = "daily"; });
      expected = true;
    };
    unknownPlaceholder = {
      expr = rejects "unknown placeholder {listen.nope.port}" (edit {
        processes.p.command = [
          "x"
          "{listen.nope.port}"
        ];
      });
      expected = true;
    };
    # A secret's value reaches env only, never argv (it would be in ps).
    secretValueOnlyInEnv = {
      expr = rejects "use {needs.key.path} in commands" (edit {
        needs.key.type = "secret";
        processes.p.command = [
          "x"
          "{needs.key.value}"
        ];
      });
      expected = true;
    };
    secretValueInEnv = {
      expr = errorsOf (edit {
        needs.key.type = "secret";
        processes.p.env.KEY = "{needs.key.value}";
      });
      expected = [ ];
    };
    optionalNeeds = {
      expr = errorsOf (edit {
        needs.key = {
          type = "secret";
          optional = true;
        };
        needs.search = {
          type = "app";
          app = "search";
          endpoint = "api";
          optional = false;
        };
        processes.p.env.KEY = "{needs.key.value}";
      });
      expected = [ ];
    };
    optionalIsABool = {
      expr = rejects "needs.key.optional: expected a boolean" (edit {
        needs.key = {
          type = "secret";
          optional = "yes";
        };
      });
      expected = true;
    };
    # Optional or not, a secret's value stays out of argv.
    optionalSecretValueOnlyInEnv = {
      expr = rejects "use {needs.key.path} in commands" (edit {
        needs.key = {
          type = "secret";
          optional = true;
        };
        processes.p.command = [
          "x"
          "{needs.key.value}"
        ];
      });
      expected = true;
    };
    routeNeedsAnHttpEndpoint = {
      expr = rejects "routes.web.endpoint" (edit { routes.web.endpoint = "p.nope"; });
      expected = true;
    };
    params = {
      expr = errorsOf (edit {
        params.MODE.default = "a";
        processes.p.env.MODE = "{param.MODE}";
      });
      expected = [ ];
    };
    # {cache} is every app's, stateful or not.
    cacheWithoutState = {
      expr = errorsOf (edit {
        processes.p.env.XDG_CACHE_HOME = "{cache}";
        processes.p.health.command = [
          "test"
          "-d"
          "{cache}"
        ];
      });
      expected = [ ];
    };
    stateBackupIsABool = {
      expr = rejects "state: expected null or { backup = <bool>; }" (edit { state.backup = "yes"; });
      expected = true;
    };

    # Port allocation: sorted, lowest free first, per machine.
    portsFromTheRange = {
      expr = allocate {
        endpoints = [
          "b.web.http"
          "a.web.http"
        ];
      };
      expected = {
        "a.web.http" = 41000;
        "b.web.http" = 41001;
      };
    };
    # A pinned endpoint keeps its port; a new one takes the lowest free.
    portsKeepPins = {
      expr = allocate {
        endpoints = [
          "a.web.http"
          "b.web.http"
        ];
        lock."b.web.http" = 41000;
      };
      expected = {
        "a.web.http" = 41001;
        "b.web.http" = 41000;
      };
    };
    # A pin for an endpoint that's gone frees its port.
    portsDropGonePins = {
      expr = allocate {
        endpoints = [ "a.web.http" ];
        lock."gone.web.http" = 41000;
      };
      expected."a.web.http" = 41000;
    };
    portsAreDeterministic = {
      expr =
        allocate {
          endpoints = [
            "x.p.e"
            "y.p.e"
          ];
        } == allocate {
          endpoints = [
            "y.p.e"
            "x.p.e"
            "x.p.e"
          ];
        };
      expected = true;
    };
    portsRunOut = {
      expr = fails (allocate {
        endpoints = [
          "a.p.e"
          "b.p.e"
        ];
        range = {
          start = 41000;
          end = 41000;
        };
      });
      expected = true;
    };
    portsRefuseADuplicatePin = {
      expr = fails (allocate {
        endpoints = [
          "a.p.e"
          "b.p.e"
        ];
        lock = {
          "a.p.e" = 41000;
          "b.p.e" = 41000;
        };
      });
      expected = true;
    };
    appEndpoints = {
      expr = jacquardLib.appEndpoints { hello = helloManifest; };
      expected = [ "hello.web.http" ];
    };

    # What the remodel took out of the schema is refused, not ignored.
    noCompose = {
      expr = rejects "manifest.compose: unknown field" (base // { compose.file = "compose.yml"; });
      expected = true;
    };
    noImages = {
      expr = rejects "processes.p.image: unknown field" (edit {
        processes.p.image = {
          ref = "docker.io/x";
          digest = "sha256:0";
        };
      });
      expected = true;
    };
    aPackageIsRequired = {
      expr = rejects "processes.q.package: expected a package name" (edit { processes.q = { }; });
      expected = true;
    };
    noPostgres = {
      expr = rejects "needs.db.type: expected secret or app" (edit { needs.db.type = "postgres"; });
      expected = true;
    };
    noDevices = {
      expr = rejects "needs.gpu.type: expected secret or app" (edit {
        needs.gpu = {
          type = "device";
          device = "gpu";
        };
      });
      expected = true;
    };

    # systemd: one hardened service per process.
    systemdUnits = {
      expr = builtins.attrNames hello.units;
      expected = [ "jacquard-app-hello-web.service" ];
    };
    systemdHardened = {
      expr = map (l: hasLine l helloService) [
        "DynamicUser=yes"
        "User=jacquard-hello"
        "StateDirectory=jacquard/hello"
        "ProtectSystem=strict"
        "PrivateDevices=yes"
        "SocketBindAllow=tcp:41000"
        "SocketBindDeny=any"
        "Restart=on-failure"
      ];
      expected = lib.genList (_: true) 8;
    };
    # A secret is read where the machine keeps it, through LoadCredential,
    # and the app sees the credential's path.
    systemdSecret = {
      expr = {
        load = hasLine "LoadCredential=greeting:/run/secrets/hello-greeting" helloService;
        env = hasLine ''Environment="HELLO_GREETING_FILE=/run/credentials/jacquard-app-hello-web.service/greeting"'' helloService;
      };
      expected = {
        load = true;
        env = true;
      };
    };
    systemdPlaceholders = {
      expr = {
        name = hasLine ''Environment="HELLO_NAME=hello@box"'' helloService;
        url = hasLine ''Environment="HELLO_URL=https://hello.example"'' helloService;
        listen = lib.hasInfix ''"--listen" "127.0.0.1:41000"'' (lineOf "ExecStart=" helloService);
        exe = lib.hasInfix "/bin/hello-server" (lineOf "ExecStart=" helloService);
      };
      expected = {
        name = true;
        url = true;
        listen = true;
        exe = true;
      };
    };
    systemdMeta = {
      expr = {
        inherit (hello.meta)
          app
          machine
          start
          health
          routes
          ;
      };
      expected = {
        app = "hello";
        machine = "box";
        start = [ "jacquard-app-hello-web.service" ];
        health = [ { http = "http://127.0.0.1:41000/healthz"; } ];
        routes.web = "https://hello.example";
      };
    };
    # A secret's value goes through a wrapper that reads it at start.
    systemdSecretValueWrapper = {
      expr = lib.hasInfix "jacquard-app-hello-web-env" (
        lineOf "ExecStart=" (renderHello {
          appManifest = lib.recursiveUpdate helloManifest {
            processes.web.env.HELLO_GREETING = "{needs.greeting.value}";
          };
        }).units."jacquard-app-hello-web.service"
      );
      expected = true;
    };
    # {cache}: a CacheDirectory (kept across restarts and deploys, not
    # state), also for command probes, which run as the app's user.
    systemdCache =
      let
        r = renderHello {
          appManifest = cachingHello // {
            processes.web = cachingHello.processes.web // {
              health.command = [
                "test"
                "-d"
                "{cache}"
              ];
            };
          };
        };
        unit = r.units."jacquard-app-hello-web.service";
      in
      {
        expr = {
          env = hasLine ''Environment="XDG_CACHE_HOME=/var/cache/jacquard/hello"'' unit;
          dir = hasLine "CacheDirectory=jacquard/hello" unit;
          mode = hasLine "CacheDirectoryMode=0700" unit;
          probe = lib.elem "--property=CacheDirectory=jacquard/hello" (builtins.head r.meta.probes);
          checked = lib.last (builtins.head r.meta.probes);
        };
        expected = {
          env = true;
          dir = true;
          mode = true;
          probe = true;
          checked = "/var/cache/jacquard/hello";
        };
      };
    systemdSchedule = {
      expr =
        let
          r = renderHello {
            appManifest = removeAttrs helloManifest [ "routes" ] // {
              processes.web = {
                package = "hello-server";
                command = [ "hello-server" ];
                env.HELLO_STATE = "{state}";
                schedule = "daily";
              };
            };
          };
        in
        {
          units = builtins.attrNames r.units;
          inherit (r.meta) start;
          oneshot = hasLine "Type=oneshot" r.units."jacquard-app-hello-web.service";
          calendar = hasLine "OnCalendar=daily" r.units."jacquard-app-hello-web.timer";
        };
      expected = {
        units = [
          "jacquard-app-hello-web.service"
          "jacquard-app-hello-web.timer"
        ];
        start = [ "jacquard-app-hello-web.timer" ];
        oneshot = true;
        calendar = true;
      };
    };

    # dev: the same manifest, run locally.
    devInfo = {
      expr = jacquardLib.devInfo "hello" helloManifest;
      expected = {
        endpoints = [ "web.http" ];
        secrets = [ "greeting" ];
        optionalSecrets = [ ];
        apps = [ ];
      };
    };
    # Optional needs: a secret the binary found no file for, and an app
    # need without --with, are empty; bound ones resolve as usual.
    devOptionalNeeds =
      let
        m = lib.recursiveUpdate helloManifest {
          needs.greeting.optional = true;
          needs.search = {
            type = "app";
            app = "search";
            endpoint = "api";
            optional = true;
          };
          processes.web.env = {
            SEARCH = "{needs.search.url}";
            GREETING = "{needs.greeting.value}";
          };
        };
        render =
          args:
          (builtins.head
            (jacquardLib.renderDev (
              {
                inherit pkgs;
                app = "hello";
                appManifest = m;
                packages = helloPackages;
                ports."web.http" = 5000;
                stateDir = "/tmp/state";
                cacheDir = "/tmp/cache";
                secretsDir = "/tmp/secrets";
              }
              // args
            )).processes
          );
        unbound = render { unbound = [ "greeting" ]; };
        bound = render { bindings.search = "http://127.0.0.1:7700"; };
      in
      {
        expr = {
          info = (jacquardLib.devInfo "hello" m).optionalSecrets;
          unbound = {
            inherit (unbound.env) HELLO_GREETING_FILE GREETING SEARCH;
            wrapped = lib.any (lib.hasInfix "jacquard-dev-hello-web-env") unbound.argv;
          };
          bound = {
            inherit (bound.env) HELLO_GREETING_FILE SEARCH;
            # The value is read at start, through the wrapper.
            wrapped = lib.any (lib.hasInfix "jacquard-dev-hello-web-env") bound.argv;
          };
        };
        expected = {
          info = [ "greeting" ];
          unbound = {
            HELLO_GREETING_FILE = "";
            GREETING = "";
            SEARCH = "";
            wrapped = false;
          };
          bound = {
            HELLO_GREETING_FILE = "/tmp/secrets/greeting";
            SEARCH = "http://127.0.0.1:7700";
            wrapped = true;
          };
        };
      };
    devRender = {
      expr =
        let
          p = builtins.head helloDev.processes;
        in
        {
          inherit (p) name;
          listen = lib.elem "127.0.0.1:5000" p.argv;
          inherit (p.env) HELLO_GREETING_FILE HELLO_STATE HELLO_NAME;
          inherit (helloDev) routes;
        };
      expected = {
        name = "web";
        listen = true;
        HELLO_GREETING_FILE = "/tmp/secrets/greeting";
        HELLO_STATE = "/tmp/state";
        HELLO_NAME = "hello@dev";
        routes.web = "http://127.0.0.1:5000";
      };
    };
    devCache = {
      expr =
        (builtins.head
          (jacquardLib.renderDev {
            inherit pkgs;
            app = "hello";
            appManifest = cachingHello;
            packages = helloPackages;
            ports."web.http" = 5000;
            stateDir = "/tmp/state";
            cacheDir = "/tmp/cache";
            secretsDir = "/tmp/secrets";
          }).processes
        ).env.XDG_CACHE_HOME;
      expected = "/tmp/cache";
    };
    devNeedsBindings = {
      expr = fails (
        jacquardLib.renderDev {
          inherit pkgs;
          app = "hello";
          appManifest = lib.recursiveUpdate helloManifest {
            needs.search = {
              type = "app";
              app = "search";
              endpoint = "api";
            };
            processes.web.env.SEARCH = "{needs.search.url}";
          };
          packages = helloPackages;
          ports."web.http" = 5000;
          stateDir = "/tmp/state";
          cacheDir = "/tmp/cache";
          secretsDir = "/tmp/secrets";
        }
      ).processes;
      expected = true;
    };
  };
in
import ./harness.nix { inherit pkgs; } "jacquard-app-tests" tests
