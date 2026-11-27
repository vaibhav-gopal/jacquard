# Evaluation tests for jacquard.lib.mkClanService without Clan itself:
# each app's service is placed the way Clan's inventory does it (the role's
# interface evaluated with the operator's settings, then perInstance), and
# its NixOS module evaluated in a real NixOS configuration beside a stub of
# the two Clan options it writes (vars generators, state). Clan's own
# evaluation of the same services is nix/tests/clan/flake.nix.
#
# tend: Jacquard / Testing
{
  pkgs,
  jacquardLib,
  nixosSystem,
}:
let
  inherit (pkgs) lib;
  system = pkgs.stdenv.hostPlatform.system;
  fails = x: !(builtins.tryEval (builtins.deepSeq x x)).success;

  fakeNixpkgs = {
    inherit lib;
    legacyPackages = lib.genAttrs [
      "x86_64-linux"
      "aarch64-linux"
      "x86_64-darwin"
      "aarch64-darwin"
    ] (_: pkgs);
  };
  helloFlake = (import ../../examples/hello-app/flake.nix).outputs {
    self = helloFlake;
    nixpkgs = fakeNixpkgs;
    jacquard.lib = jacquardLib;
  };

  # A second app, so ports are allocated across apps on one machine.
  echoFlake = {
    packages.${system}.echo-server = pkgs.hello;
    jacquardApps.echo = {
      schema = 1;
      processes.main = {
        package = "echo-server";
        command = [
          "echo-server"
          "{listen.http.port}"
        ];
        listen.http.protocol = "http";
      };
      platforms = [ "linux" ];
    };
  };

  # Alfred's real manifest; its package stands in (evaluation only).
  alfredFlake = {
    packages.${system}.alfred-server = pkgs.hello;
    jacquardApps.alfred = import ./fixtures/alfred.nix;
  };

  # What Clan does for one instance on one machine.
  place =
    {
      service,
      instanceName,
      settings ? { },
    }:
    let
      role = service.roles.default;
      evaluated = lib.evalModules {
        modules = [
          role.interface
          { config = settings; }
        ];
      };
    in
    role.perInstance {
      inherit instanceName;
      settings = evaluated.config;
      mkExports = x: x;
      roles = { };
    };

  # The options of Clan's that the services write, with Clan's paths.
  clanStub =
    { lib, ... }:
    {
      options.clan.core.vars.generators = lib.mkOption {
        default = { };
        type = lib.types.attrsOf (
          lib.types.submodule (
            { name, ... }:
            let
              generator = name;
            in
            {
              freeformType = lib.types.attrsOf lib.types.anything;
              options.files = lib.mkOption {
                default = { };
                type = lib.types.attrsOf (
                  lib.types.submodule (
                    { name, ... }:
                    {
                      freeformType = lib.types.attrsOf lib.types.anything;
                      options.path = lib.mkOption {
                        type = lib.types.str;
                        default = "/run/secrets/vars/${generator}/${name}";
                      };
                    }
                  )
                );
              };
            }
          )
        );
      };
      options.clan.core.state = lib.mkOption {
        type = lib.types.attrsOf lib.types.anything;
        default = { };
      };
    };

  machine =
    placed:
    (nixosSystem {
      modules = [
        clanStub
        {
          nixpkgs.hostPlatform = system;
          boot.isContainer = true;
          networking.hostName = "box";
          system.stateVersion = "26.05";
        }
      ]
      ++ map (p: p.nixosModule) placed;
    }).config;

  # The example's own export, as a newcomer's flake would write it.
  helloService = helloFlake.clan.modules.hello;
  echoService = jacquardLib.mkClanService {
    flake = echoFlake;
    app = "echo";
  };
  alfredService = jacquardLib.mkClanService {
    flake = alfredFlake;
    app = "alfred";
  };

  hello = place {
    service = helloService;
    instanceName = "hello";
    settings.routes.web.host = "hello.example.org";
  };
  echo = place {
    service = echoService;
    instanceName = "echo";
  };
  alfred = place {
    service = alfredService;
    instanceName = "alfred";
    settings.routes.web.host = "alfred.example.org";
  };

  box = machine [ hello ];
  both = machine [
    hello
    echo
  ];
  alfredBox = machine [ alfred ];

  lines = text: lib.splitString "\n" text;
  hasLine = line: text: lib.elem line (lines text);
  lineOf = prefix: text: lib.findFirst (lib.hasPrefix prefix) "" (lines text);
  unitText = cfg: name: cfg.systemd.units.${name}.text;
  jacquardUnits = cfg: lib.filter (lib.hasPrefix "jacquard-app-") (builtins.attrNames cfg.systemd.units);
  helloUnit = unitText box "jacquard-app-hello-web.service";

  # hello with a need on another app's route.
  searchingHello = jacquardLib.mkClanService {
    flake = helloFlake // {
      jacquardApps.hello = lib.recursiveUpdate helloFlake.jacquardApps.hello {
        needs.search = {
          type = "app";
          app = "search";
          endpoint = "api";
        };
        processes.web.env.SEARCH = "{needs.search.url}";
      };
    };
    app = "hello";
  };
  searchingUnit =
    {
      settings ? { },
      others ? [ ],
    }:
    let
      cfg = machine (
        [
          (place {
            service = searchingHello;
            instanceName = "hello";
            inherit settings;
          })
        ]
        ++ others
      );
    in
    {
      inherit (cfg.jacquard) ports;
      search = lineOf "Environment=\"SEARCH=" (unitText cfg "jacquard-app-hello-web.service");
    };

  # The app hello needs, with the route `api`.
  search = place {
    service = jacquardLib.mkClanService {
      flake = {
        packages.${system}.search-server = pkgs.hello;
        jacquardApps.search = {
          schema = 1;
          processes.main = {
            package = "search-server";
            command = [
              "search-server"
              "{listen.http.port}"
            ];
            listen.http.protocol = "http";
          };
          routes.api.endpoint = "main.http";
          platforms = [ "linux" ];
        };
      };
      app = "search";
    };
    instanceName = "search";
  };
  alfredUnit = unitText alfredBox "jacquard-app-alfred-server.service";

  tests = {
    # The service module Clan loads.
    clanServiceShape = {
      expr = {
        inherit (helloService) _class;
        inherit (helloService.manifest) name;
        exportsOut = helloService.manifest.exports.out;
        roles = builtins.attrNames helloService.roles;
      };
      expected = {
        _class = "clan.service";
        name = "hello";
        exportsOut = [ "endpoints" ];
        roles = [ "default" ];
      };
    };
    # The interface is the manifest's: a route it doesn't declare is refused.
    clanUnknownRoute = {
      expr = fails (place {
        service = helloService;
        instanceName = "hello";
        settings.routes.nope.host = "x.example.org";
      }).exports;
      expected = true;
    };
    # Another app's URL: given by the placement (an app elsewhere), else
    # read from the app placed on this machine; an error with neither.
    clanAppNeed = {
      expr = {
        given =
          (searchingUnit {
            settings.needs.search.url = "https://search.example.org";
          }).search;
        missing = fails (searchingUnit { }).search;
        # The target's route on this machine, through its own placement.
        local = (searchingUnit { others = [ search ]; }).search;
      };
      expected = {
        given = ''Environment="SEARCH=https://search.example.org"'';
        missing = true;
        local = ''Environment="SEARCH=http://127.0.0.1:41001"'';
      };
    };
    # Placing another app renumbers the target (echo sorts first), and the
    # need follows it instead of reaching whatever now holds the old port.
    clanAppNeedFollowsRenumbering = {
      expr =
        let
          before = searchingUnit { others = [ search ]; };
          after = searchingUnit {
            others = [
              search
              echo
            ];
          };
        in
        {
          before = before.ports."search.main.http";
          after = after.ports."search.main.http";
          follows = after.search == ''Environment="SEARCH=http://127.0.0.1:${toString after.ports."search.main.http"}"'';
        };
      expected = {
        before = 41001;
        after = 41002;
        follows = true;
      };
    };
    clanInvalidManifest = {
      expr = fails (jacquardLib.mkClanService {
        flake = helloFlake // {
          jacquardApps.hello = helloFlake.jacquardApps.hello // {
            where = "box";
          };
        };
        app = "hello";
      }).manifest.name;
      expected = true;
    };

    # The renderer's unit, in the machine's configuration.
    clanUnits = {
      expr = {
        units = jacquardUnits box;
        wantedBy = box.systemd.units."jacquard-app-hello-web.service".wantedBy;
        hardened = hasLine "DynamicUser=yes" helloUnit && hasLine "ProtectSystem=strict" helloUnit;
      };
      expected = {
        units = [ "jacquard-app-hello-web.service" ];
        wantedBy = [ "multi-user.target" ];
        hardened = true;
      };
    };
    clanPlaceholders = {
      expr = {
        listen = lib.hasInfix ''"--listen" "127.0.0.1:41000"'' (lineOf "ExecStart=" helloUnit);
        name = hasLine ''Environment="HELLO_NAME=hello@box"'' helloUnit;
        url = hasLine ''Environment="HELLO_URL=https://hello.example.org"'' helloUnit;
      };
      expected = {
        listen = true;
        name = true;
        url = true;
      };
    };
    # A route without a hostname stays on loopback.
    clanRouteWithoutHost = {
      expr =
        hasLine ''Environment="HELLO_URL=http://127.0.0.1:41000"'' (
          unitText (machine [
            (place {
              service = helloService;
              instanceName = "hello";
            })
          ]) "jacquard-app-hello-web.service"
        );
      expected = true;
    };

    # Ports: allocated over every Jacquard app on the machine.
    clanPortsAcrossApps = {
      expr = {
        inherit (both.jacquard) ports;
        hello = lib.hasInfix "127.0.0.1:41001" (lineOf "ExecStart=" (unitText both "jacquard-app-hello-web.service"));
        echo = lib.hasInfix ''"41000"'' (lineOf "ExecStart=" (unitText both "jacquard-app-echo-main.service"));
      };
      expected = {
        ports = {
          "echo.main.http" = 41000;
          "hello.web.http" = 41001;
        };
        hello = true;
        echo = true;
      };
    };
    clanPortPin = {
      expr =
        (machine [
          (place {
            service = helloService;
            instanceName = "hello";
            settings.ports."web.http" = 41500;
          })
          echo
        ]).jacquard.ports;
      expected = {
        "echo.main.http" = 41000;
        "hello.web.http" = 41500;
      };
    };

    # Secrets: one vars generator per secret need, its file loaded by the unit.
    clanSecretGenerator = {
      expr =
        let
          g = box.clan.core.vars.generators.jacquard-hello_greeting;
        in
        {
          generators = builtins.attrNames box.clan.core.vars.generators;
          prompt = g.prompts.value.type;
          secret = g.files.value.secret;
          script = g.script;
          load = hasLine "LoadCredential=greeting:/run/secrets/vars/jacquard-hello_greeting/value" helloUnit;
          # A new value restarts the services that load it.
          restart = g.files.value.restartUnits;
        };
      expected = {
        generators = [ "jacquard-hello_greeting" ];
        prompt = "hidden";
        secret = true;
        script = ''cat "$prompts/value" > "$out/value"'';
        load = true;
        restart = [ "jacquard-app-hello-web.service" ];
      };
    };

    # Generator names can't meet across apps: app a-b's need c and app a's
    # need b-c would both be jacquard-a-b-c with `-` as the separator.
    clanGeneratorNamesDistinct = {
      expr =
        let
          secretApp =
            name: need:
            place {
              service = jacquardLib.mkClanService {
                flake = {
                  packages.${system}.server = pkgs.hello;
                  jacquardApps.${name} = {
                    schema = 1;
                    processes.main = {
                      package = "server";
                      env.SECRET = "{needs.${need}.path}";
                    };
                    needs.${need}.type = "secret";
                    platforms = [ "linux" ];
                  };
                };
                app = name;
              };
              instanceName = name;
            };
        in
        lib.filter (lib.hasPrefix "jacquard-") (
          builtins.attrNames
            (machine [
              (secretApp "a-b" "c")
              (secretApp "a" "b-c")
            ]).clan.core.vars.generators
        );
      expected = [
        "jacquard-a-b_c"
        "jacquard-a_b-c"
      ];
    };

    # A pin below 1024 is refused at evaluation: the app's dynamic user has
    # no capabilities, so it would only fail at start.
    clanLowPortPin = {
      expr = {
        low = fails (
          machine [
            (place {
              service = helloService;
              instanceName = "hello";
              settings.ports."web.http" = 80;
            })
          ]
        ).jacquard.ports;
        lowest = (
          machine [
            (place {
              service = helloService;
              instanceName = "hello";
              settings.ports."web.http" = 1024;
            })
          ]
        ).jacquard.ports;
      };
      expected = {
        low = true;
        lowest."hello.web.http" = 1024;
      };
    };

    # A scheduled job's service is left out: its timer starts it, and a
    # restart would run it off-schedule.
    clanRestartSkipsScheduled = {
      expr =
        let
          cfg = machine [
            (place {
              service = jacquardLib.mkClanService {
                flake = helloFlake // {
                  jacquardApps.hello = lib.recursiveUpdate helloFlake.jacquardApps.hello {
                    processes.sweep = {
                      package = "hello-server";
                      command = [
                        "hello-server"
                        "--sweep"
                      ];
                      schedule = "daily";
                    };
                  };
                };
                app = "hello";
              };
              instanceName = "hello";
            })
          ];
        in
        {
          units = jacquardUnits cfg;
          restart = cfg.clan.core.vars.generators.jacquard-hello_greeting.files.value.restartUnits;
        };
      expected = {
        units = [
          "jacquard-app-hello-sweep.service"
          "jacquard-app-hello-sweep.timer"
          "jacquard-app-hello-web.service"
        ];
        restart = [ "jacquard-app-hello-web.service" ];
      };
    };

    # State: backed up only where the manifest asks (hello says backup = false).
    clanNoStateWithoutBackup = {
      expr = box.clan.core.state;
      expected = { };
    };

    # {cache}: the unit's CacheDirectory, kept across deploys and left out of
    # clan.core.state, so a backed-up app's backups skip it.
    clanCacheNotBackedUp = {
      expr =
        let
          cfg = machine [
            (place {
              service = jacquardLib.mkClanService {
                flake = helloFlake // {
                  jacquardApps.hello = lib.recursiveUpdate helloFlake.jacquardApps.hello {
                    processes.web.env.XDG_CACHE_HOME = "{cache}";
                    state.backup = true;
                  };
                };
                app = "hello";
              };
              instanceName = "hello";
            })
          ];
          unit = unitText cfg "jacquard-app-hello-web.service";
        in
        {
          env = hasLine ''Environment="XDG_CACHE_HOME=/var/cache/jacquard/hello"'' unit;
          dir = hasLine "CacheDirectory=jacquard/hello" unit;
          state = cfg.clan.core.state;
        };
      expected = {
        env = true;
        dir = true;
        state.jacquard-hello.folders = [ "/var/lib/private/jacquard/hello" ];
      };
    };

    # Routes: exported as endpoints.hosts, and published on the machine.
    clanExports = {
      expr = hello.exports;
      expected.endpoints.hosts = [ "hello.example.org" ];
    };
    clanRouteForProxies = {
      expr = box.jacquard.apps.hello.routes.web;
      expected = {
        host = "hello.example.org";
        address = "127.0.0.1:41000";
        url = "https://hello.example.org";
        prefix = "supported";
        websockets = false;
      };
    };

    # Alfred's real manifest through the same path.
    alfredIsValid = {
      expr = jacquardLib.checkApps { alfred = alfredFlake.jacquardApps.alfred; };
      expected.alfred = [ ];
    };
    alfredUnit = {
      expr = {
        units = jacquardUnits alfredBox;
        auth = lib.hasInfix ''"--bind" "127.0.0.1" "--auth" "tailnet"'' (lineOf "ExecStart=" alfredUnit);
        # Secret values go through the wrapper, never into the unit.
        wrapper = lib.hasInfix "jacquard-app-alfred-server-env" (lineOf "ExecStart=" alfredUnit);
        port = hasLine ''Environment="ALFRED_PORT=41000"'' alfredUnit;
        cache = hasLine ''Environment="XDG_CACHE_HOME=/var/lib/jacquard/alfred/cache"'' alfredUnit;
        loads = map (l: hasLine l alfredUnit) [
          "LoadCredential=key:/run/secrets/vars/jacquard-alfred_key/value"
          "LoadCredential=owner:/run/secrets/vars/jacquard-alfred_owner/value"
        ];
      };
      expected = {
        units = [ "jacquard-app-alfred-server.service" ];
        auth = true;
        wrapper = true;
        port = true;
        cache = true;
        loads = [
          true
          true
        ];
      };
    };
    alfredPairing = {
      expr = lib.hasInfix ''"--auth" "pairing"'' (
        lineOf "ExecStart=" (
          unitText (machine [
            (place {
              service = alfredService;
              instanceName = "alfred";
              settings.params.auth = "pairing";
            })
          ]) "jacquard-app-alfred-server.service"
        )
      );
      expected = true;
    };
    # Optional needs (Alfred's graft 01a20667): Alfred reads `owner` only
    # under tailnet auth. Provided unless the placement turns it off; off,
    # no generator, no credential, and its placeholders are empty.
    clanOptionalSecret =
      let
        service = jacquardLib.mkClanService {
          flake = alfredFlake // {
            jacquardApps.alfred = lib.recursiveUpdate alfredFlake.jacquardApps.alfred {
              needs.owner.optional = true;
            };
          };
          app = "alfred";
        };
        on = machine [
          (place {
            inherit service;
            instanceName = "alfred";
          })
        ];
        off = machine [
          (place {
            inherit service;
            instanceName = "alfred";
            settings = {
              params.auth = "pairing";
              needs.owner.enable = false;
            };
          })
        ];
        unit = cfg: unitText cfg "jacquard-app-alfred-server.service";
      in
      {
        expr = {
          on = builtins.attrNames on.clan.core.vars.generators;
          off = builtins.attrNames off.clan.core.vars.generators;
          offLoads = lib.filter (lib.hasPrefix "LoadCredential=") (lines (unit off));
          offEnv = hasLine ''Environment="ALFRED_ALLOW_LOGIN="'' (unit off);
          # The key is still read at start, through the wrapper.
          offWrapper = lib.hasInfix "jacquard-app-alfred-server-env" (lineOf "ExecStart=" (unit off));
        };
        expected = {
          on = [
            "jacquard-alfred_key"
            "jacquard-alfred_owner"
          ];
          off = [ "jacquard-alfred_key" ];
          offLoads = [ "LoadCredential=key:/run/secrets/vars/jacquard-alfred_key/value" ];
          offEnv = true;
          offWrapper = true;
        };
      };
    # A required secret has no switch: the setting doesn't exist.
    clanRequiredSecretHasNoSwitch = {
      expr = fails (place {
        service = alfredService;
        instanceName = "alfred";
        settings.needs.owner.enable = false;
      }).exports;
      expected = true;
    };
    # An optional app need with no URL, its app not on this machine: empty
    # instead of an evaluation error; placed here, it resolves as usual.
    clanOptionalAppNeed =
      let
        optionalSearch = jacquardLib.mkClanService {
          flake = helloFlake // {
            jacquardApps.hello = lib.recursiveUpdate helloFlake.jacquardApps.hello {
              needs.search = {
                type = "app";
                app = "search";
                endpoint = "api";
                optional = true;
              };
              processes.web.env.SEARCH = "{needs.search.url}";
            };
          };
          app = "hello";
        };
        search' =
          others:
          lineOf "Environment=\"SEARCH=" (
            unitText (machine (
              [
                (place {
                  service = optionalSearch;
                  instanceName = "hello";
                })
              ]
              ++ others
            )) "jacquard-app-hello-web.service"
          );
      in
      {
        expr = {
          alone = search' [ ];
          withSearch = search' [ search ];
        };
        expected = {
          alone = ''Environment="SEARCH="'';
          withSearch = ''Environment="SEARCH=http://127.0.0.1:41001"'';
        };
      };
    alfredClan = {
      expr = {
        generators = builtins.attrNames alfredBox.clan.core.vars.generators;
        state = alfredBox.clan.core.state;
        exports = alfred.exports;
      };
      expected = {
        generators = [
          "jacquard-alfred_key"
          "jacquard-alfred_owner"
        ];
        state.jacquard-alfred.folders = [ "/var/lib/private/jacquard/alfred" ];
        exports.endpoints.hosts = [ "alfred.example.org" ];
      };
    };
  };
in
import ./harness.nix { inherit pkgs; } "jacquard-clan-service-tests" tests
