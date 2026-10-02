# machinesFromFlake against real nixpkgs.lib.nixosSystem configurations:
# proves drvPath instantiation and NixOS-WSL detection on the real module
# system. Slower than default.nix (a few seconds), hence its own check.
{
  pkgs,
  nixpkgs,
  jacquardLib,
}:
let
  system = pkgs.stdenv.hostPlatform.system;

  mkSystem =
    extra:
    nixpkgs.lib.nixosSystem {
      modules = [
        {
          boot.isContainer = true;
          nixpkgs.hostPlatform = system;
          system.stateVersion = "26.05";
        }
        extra
      ];
    };

  # Stand-in for the NixOS-WSL module: declares and enables wsl.enable.
  wslStub =
    { lib, ... }:
    {
      options.wsl.enable = lib.mkEnableOption "the NixOS-WSL stand-in";
      config.wsl.enable = true;
    };

  flake.nixosConfigurations = {
    box = mkSystem { };
    wslbox = mkSystem wslStub;
  };

  machines = jacquardLib.machinesFromFlake { inherit flake; };
  boxUnit = builtins.head machines.box.units;

  # The real layer module, with a stand-in package so this stays an eval.
  layer = {
    imports = [ ../modules/layer.nix ];
    services.jacquard.package = pkgs.hello;
  };
  layeredBox = builtins.head (jacquardLib.machinesFromFlake { inherit flake layer; }).box.units;
  layeredCfg = (flake.nixosConfigurations.box.extendModules { modules = [ layer ]; }).config;

  tests = {
    platforms = {
      expr = {
        box = machines.box.platform;
        wslbox = machines.wslbox.platform;
      };
      expected = {
        box = "nixos";
        wslbox = "nixos-wsl";
      };
    };

    system_double = {
      expr = machines.box.system;
      expected = system;
    };

    drv_path_is_the_toplevel = {
      expr = boxUnit.drvPath == flake.nixosConfigurations.box.config.system.build.toplevel.drvPath;
      expected = true;
    };

    drv_path_shape = {
      expr = {
        store = pkgs.lib.hasPrefix "/nix/store/" boxUnit.drvPath;
        drv = pkgs.lib.hasSuffix ".drv" boxUnit.drvPath;
      };
      expected = {
        store = true;
        drv = true;
      };
    };

    layered_unit = {
      expr = {
        inherit (layeredBox) layered;
        changed = layeredBox.drvPath != boxUnit.drvPath;
        isLayeredToplevel = layeredBox.drvPath == layeredCfg.system.build.toplevel.drvPath;
        agent = layeredCfg.systemd.services.jacquard-agent.serviceConfig.ExecStart;
        apphost = layeredCfg.systemd.services.jacquard-apphost.serviceConfig.Type;
      };
      expected = {
        layered = true;
        changed = true;
        isLayeredToplevel = true;
        agent = "${pkgs.hello}/bin/hello agent";
        apphost = "oneshot";
      };
    };

    serializes_to_json = {
      expr = builtins.isString (builtins.toJSON machines);
      expected = true;
    };
  };
in
import ./harness.nix { inherit pkgs; } "jacquard-lib-tests-nixos" tests
