# Pure evaluation tests for the app manifest (schema, validation,
# placeholders) and port allocation.
#
# tend: Jacquard / Testing
{ pkgs, jacquardLib }:
let
  inherit (pkgs) lib;
  fails = x: !(builtins.tryEval (builtins.deepSeq x x)).success;
  anyInfix = needle: lib.any (lib.hasInfix needle);

  helloManifest = import ../../examples/hello-app/jacquard.nix;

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
  };
in
import ./harness.nix { inherit pkgs; } "jacquard-app-tests" tests
