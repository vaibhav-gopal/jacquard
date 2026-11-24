{
  # mkClanService through Clan itself: a minimal clan with one machine that
  # places the example app (hello) and Alfred's manifest (the fixture) from
  # this flake's own clan.modules, the way an app's flake exports them.
  # A flake of its own so Jacquard's flake keeps taking only nixpkgs and
  # crane. Run from the repo root:
  #
  #   nix flake check ./nix/tests/clan -L
  #
  # (Nix before 2.26 can't resolve the relative `jacquard` input: add
  # `--override-input jacquard "path:$PWD"`.)
  description = "Jacquard's Clan service, evaluated in a minimal clan";

  inputs = {
    jacquard.url = "path:../../..";
    clan-core.url = "https://git.clan.lol/clan/clan-core/archive/main.tar.gz";
    nixpkgs.follows = "clan-core/nixpkgs";
  };

  outputs =
    {
      self,
      jacquard,
      clan-core,
      nixpkgs,
      ...
    }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      inherit (nixpkgs) lib;

      # The example app's flake, its jacquard input this one.
      helloApp = (import "${jacquard}/examples/hello-app/flake.nix").outputs {
        self = helloApp;
        inherit nixpkgs jacquard;
      };
      # Alfred's manifest; its package stands in (evaluation only).
      alfredApp = {
        packages.${system}.alfred-server = pkgs.hello;
        jacquardApps.alfred = import "${jacquard}/nix/tests/fixtures/alfred.nix";
      };

      clan = clan-core.lib.clan {
        inherit self;
        meta.name = "jacquard-test";

        # What each app's flake exports, here in the clan's own flake.
        modules = {
          hello = helloApp.clan.modules.hello;
          alfred = jacquard.lib.mkClanService {
            flake = alfredApp;
            app = "alfred";
          };
        };

        inventory.machines.box = { };
        inventory.instances = {
          hello = {
            module = {
              input = "self";
              name = "hello";
            };
            roles.default.machines.box.settings.routes.web.host = "hello.example.org";
          };
          alfred = {
            module = {
              input = "self";
              name = "alfred";
            };
            roles.default.machines.box.settings = {
              routes.web.host = "alfred.example.org";
              ports."server.http" = 41500;
            };
          };
        };

        machines.box = {
          nixpkgs.hostPlatform = system;
          boot.isContainer = true;
          system.stateVersion = "26.05";
        };
      };

      cfg = clan.config.nixosConfigurations.box.config;
      unit = name: cfg.systemd.units.${name}.text;
      hasLine = line: text: lib.elem line (lib.splitString "\n" text);
      harness = import "${jacquard}/nix/tests/harness.nix" { inherit pkgs; };
    in
    {
      inherit (clan.config) nixosConfigurations clanInternals;
      clan = clan.config;

      checks.${system} = {
        # The machine's configuration: units, ports, vars, state.
        clan-machine = harness "jacquard-clan-machine" {
          units = {
            expr = lib.filter (lib.hasPrefix "jacquard-app-") (builtins.attrNames cfg.systemd.units);
            expected = [
              "jacquard-app-alfred-server.service"
              "jacquard-app-hello-web.service"
            ];
          };
          # Allocated across both apps, Alfred's endpoint pinned.
          ports = {
            expr = cfg.jacquard.ports;
            expected = {
              "alfred.server.http" = 41500;
              "hello.web.http" = 41000;
            };
          };
          generators = {
            expr = lib.filter (lib.hasPrefix "jacquard-") (builtins.attrNames cfg.clan.core.vars.generators);
            expected = [
              "jacquard-alfred_key"
              "jacquard-alfred_owner"
              "jacquard-hello_greeting"
            ];
          };
          # The unit loads the secret from wherever Clan's vars put it.
          credential = {
            expr = hasLine "LoadCredential=greeting:${cfg.clan.core.vars.generators.jacquard-hello_greeting.files.value.path}" (
              unit "jacquard-app-hello-web.service"
            );
            expected = true;
          };
          # Clan's vars restart the services when a secret changes.
          restart = {
            expr = cfg.clan.core.vars.generators.jacquard-alfred_key.files.value.restartUnits;
            expected = [ "jacquard-app-alfred-server.service" ];
          };
          state = {
            expr = cfg.clan.core.state.jacquard-alfred.folders;
            expected = [ "/var/lib/private/jacquard/alfred" ];
          };
          routeUrl = {
            expr = hasLine ''Environment="HELLO_URL=https://hello.example.org"'' (unit "jacquard-app-hello-web.service");
            expected = true;
          };
        };

        # The exports, apart: where Clan keeps an instance's exports is
        # read from its own evaluation (clan.config.exports), so a change
        # there fails only this check.
        clan-exports = harness "jacquard-clan-exports" {
          hosts = {
            expr = lib.sort (a: b: a < b) (
              lib.concatMap (e: e.endpoints.hosts or [ ]) (builtins.attrValues clan.config.exports)
            );
            expected = [
              "alfred.example.org"
              "hello.example.org"
            ];
          };
        };
      };
    };
}
