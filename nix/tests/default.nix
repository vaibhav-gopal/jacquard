# Pure evaluation tests for nix/lib. Each test is { expr; expected; };
# the check fails if any expr differs from its expected value. These use
# small fake configurations so they evaluate in well under a second; see
# nixos.nix for tests against a real nixosSystem.
{ pkgs, jacquardLib }:
let
  inherit (pkgs) lib;
  inherit (jacquardLib) machinesFromFlake;

  # The parts of a nixosSystem / darwinSystem result the library reads.
  fakeSystem =
    {
      name,
      system ? "x86_64-linux",
      wsl ? null,
    }@args:
    {
      # Stand-in for extendModules: records that a module was composed in.
      extendModules =
        { modules }:
        fakeSystem (
          args
          // {
            name = "${name}-layered${toString (builtins.length modules)}";
          }
        );
      pkgs.stdenv.hostPlatform.system = system;
      config = {
        system.build.toplevel.drvPath = "/nix/store/0000-${name}-system.drv";
      }
      // lib.optionalAttrs (wsl != null) { wsl.enable = wsl; };
    };

  # The parts of a homeManagerConfiguration result the library reads.
  fakeHome =
    {
      name,
      user,
      system ? "x86_64-linux",
    }:
    {
      pkgs.stdenv.hostPlatform.system = system;
      config.home.username = user;
      activationPackage.drvPath = "/nix/store/0000-${name}-home.drv";
    };

  flake = {
    nixosConfigurations = {
      box = fakeSystem { name = "box"; };
      wsl = fakeSystem {
        name = "wsl";
        wsl = true;
      };
      nowsl = fakeSystem {
        name = "nowsl";
        wsl = false;
      };
    };
    darwinConfigurations.mac = fakeSystem {
      name = "mac";
      system = "aarch64-darwin";
    };
    homeConfigurations = {
      # Embedded: the machines have system configs. Never evaluated.
      box = throw "embedded home configurations must not be evaluated";
      "vg@mac" = throw "embedded home configurations must not be evaluated";
      # Standalone: only a home config.
      pi = fakeHome {
        name = "pi";
        user = "vg";
        system = "aarch64-linux";
      };
      "root@pi" = fakeHome {
        name = "root-pi";
        user = "root";
        system = "aarch64-linux";
      };
    };
  };

  machines = machinesFromFlake { inherit flake; };

  # A flake whose configurations explode when evaluated beyond their names.
  explosive = {
    nixosConfigurations.boom = {
      pkgs = throw "pkgs forced";
      config = throw "config forced";
    };
    homeConfigurations.lonely = throw "home forced";
  };

  fails = x: !(builtins.tryEval (builtins.deepSeq x x)).success;

  tests = {
    planSchemaIsTwo = {
      expr = jacquardLib.planSchema;
      expected = 2;
    };

    # Names only, without evaluating a configuration: the embedded homes
    # throw when evaluated, and `pi` comes from `pi` and `root@pi`.
    machine_names_evaluate_nothing = {
      expr = jacquardLib.machineNames flake;
      expected = [
        "box"
        "nowsl"
        "wsl"
        "mac"
        "pi"
      ];
    };

    # The machine source's estate export, read without evaluating a
    # configuration (`explosive`'s throw when forced); a host with no
    # capabilities entry, or no `estate` output at all, states none.
    machine_capabilities_from_the_estate_export = {
      expr = {
        stated = jacquardLib.machineCapabilities (
          explosive
          // {
            estate = {
              boom.capabilities = [
                "kvm"
                "vulkan"
              ];
              quiet.services = [ ];
            };
          }
        );
        noExport = jacquardLib.machineCapabilities explosive;
      };
      expected = {
        stated = {
          boom = [
            "kvm"
            "vulkan"
          ];
          quiet = [ ];
        };
        noExport = { };
      };
    };

    lists_every_machine = {
      expr = builtins.attrNames machines;
      expected = [
        "box"
        "mac"
        "nowsl"
        "pi"
        "wsl"
      ];
    };

    nixos_machine = {
      expr = machines.box;
      expected = {
        platform = "nixos";
        system = "x86_64-linux";
        address = "box";
        policy = { };
        units = [
          {
            id = "system";
            kind = "nixos";
            attr = "nixosConfigurations.box.config.system.build.toplevel";
            drvPath = "/nix/store/0000-box-system.drv";
            layered = false;
          }
          {
            id = "home";
            kind = "home-manager";
            attr = "homeConfigurations.box.activationPackage";
            embedded = true;
          }
        ];
      };
    };

    wsl_detection = {
      expr = map (m: machines.${m}.platform) [
        "box"
        "wsl"
        "nowsl"
      ];
      expected = [
        "nixos"
        "nixos-wsl"
        "nixos"
      ];
    };

    darwin_machine = {
      expr = machines.mac;
      expected = {
        platform = "darwin";
        system = "aarch64-darwin";
        address = "mac";
        policy = { };
        units = [
          {
            id = "system";
            kind = "darwin";
            attr = "darwinConfigurations.mac.config.system.build.toplevel";
            drvPath = "/nix/store/0000-mac-system.drv";
          }
          {
            id = "home:vg";
            kind = "home-manager";
            attr = ''homeConfigurations."vg@mac".activationPackage'';
            embedded = true;
            user = "vg";
          }
        ];
      };
    };

    standalone_machine = {
      expr = machines.pi;
      expected = {
        platform = "standalone";
        system = "aarch64-linux";
        address = "pi";
        policy = { };
        units = [
          {
            id = "home";
            kind = "home-manager";
            attr = "homeConfigurations.pi.activationPackage";
            user = "vg";
            drvPath = "/nix/store/0000-pi-home.drv";
          }
          {
            id = "home:root";
            kind = "home-manager";
            attr = ''homeConfigurations."root@pi".activationPackage'';
            user = "root";
            drvPath = "/nix/store/0000-root-pi-home.drv";
          }
        ];
      };
    };

    overrides = {
      expr =
        let
          ms = machinesFromFlake {
            inherit flake;
            overrides.machines = {
              box.address = "box.tail1234.ts.net";
              mac.policy = {
                mode = "approve";
                wave = 2;
              };
              wsl.exclude = true;
              nowsl.exclude = false;
            };
          };
        in
        {
          names = builtins.attrNames ms;
          boxAddress = ms.box.address;
          macPolicy = ms.mac.policy;
        };
      expected = {
        names = [
          "box"
          "mac"
          "nowsl"
          "pi"
        ];
        boxAddress = "box.tail1234.ts.net";
        macPolicy = {
          mode = "approve";
          wave = 2;
        };
      };
    };

    override_for_unknown_machine_throws = {
      expr = fails (
        builtins.attrNames (
          machinesFromFlake {
            inherit flake;
            overrides.machines.typo.exclude = true;
          }
        )
      );
      expected = true;
    };

    unknown_override_key_throws = {
      expr = fails (
        builtins.attrNames (
          machinesFromFlake {
            inherit flake;
            overrides.machines.box.adress = "x";
          }
        )
      );
      expected = true;
    };

    nixos_and_darwin_clash_throws = {
      expr = fails (
        builtins.attrNames (machinesFromFlake {
          flake = {
            nixosConfigurations.x = fakeSystem { name = "x"; };
            darwinConfigurations.x = fakeSystem { name = "x"; };
          };
        })
      );
      expected = true;
    };

    # Only nixos system units get the layer; darwin (launchd plists, M2)
    # and home units are untouched.
    layered = {
      expr =
        let
          ms = machinesFromFlake {
            inherit flake;
            layer = { };
          };
        in
        {
          box = builtins.head ms.box.units;
          macDrv = (builtins.head ms.mac.units).drvPath;
          piDrv = (builtins.head ms.pi.units).drvPath;
        };
      expected = {
        box = {
          id = "system";
          kind = "nixos";
          attr = "nixosConfigurations.box.config.system.build.toplevel";
          drvPath = "/nix/store/0000-box-layered1-system.drv";
          layered = true;
        };
        macDrv = "/nix/store/0000-mac-system.drv";
        piDrv = "/nix/store/0000-pi-home.drv";
      };
    };

    # With Jacquard's packages, darwin and standalone machines get an
    # `agent` unit; NixOS machines carry the agent in the layer instead.
    agent_units = {
      expr =
        let
          ms = machinesFromFlake {
            inherit flake;
            layer = { };
            agentPackages = {
              aarch64-darwin.default.drvPath = "/nix/store/0000-jacquard-darwin.drv";
              aarch64-linux.default.drvPath = "/nix/store/0000-jacquard-arm.drv";
            };
          };
          agents = m: builtins.filter (u: u.kind == "agent") ms.${m}.units;
        in
        {
          mac = agents "mac";
          pi = map (u: u.drvPath) (agents "pi");
          box = agents "box";
          plain = builtins.filter (u: u.kind == "agent") machines.mac.units;
        };
      expected = {
        mac = [
          {
            id = "agent";
            kind = "agent";
            attr = "packages.aarch64-darwin.default";
            drvPath = "/nix/store/0000-jacquard-darwin.drv";
          }
        ];
        pi = [ "/nix/store/0000-jacquard-arm.drv" ];
        box = [ ];
        plain = [ ];
      };
    };

    empty_flake = {
      expr = machinesFromFlake { flake = { }; };
      expected = { };
    };

    listing_is_lazy = {
      expr = builtins.attrNames (machinesFromFlake { flake = explosive; });
      expected = [
        "boom"
        "lonely"
      ];
    };

    fields_are_lazy = {
      expr =
        let
          ms = machinesFromFlake { flake = explosive; };
        in
        {
          address = ms.boom.address;
          unitIds = map (u: u.id) ms.boom.units;
          platformFails = fails ms.boom.platform;
          drvFails = fails (builtins.head ms.boom.units).drvPath;
        };
      expected = {
        address = "boom";
        unitIds = [ "system" ];
        platformFails = true;
        drvFails = true;
      };
    };

    parse_home_name = {
      expr = map jacquardLib.parseHomeName [
        "vgkraken"
        "vg@vgkraken"
      ];
      expected = [
        {
          user = null;
          host = "vgkraken";
        }
        {
          user = "vg";
          host = "vgkraken";
        }
      ];
    };
  };
in
import ./harness.nix { inherit pkgs; } "jacquard-lib-tests" tests
