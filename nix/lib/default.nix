# Jacquard's Nix library. The single implementation of manifest validation,
# placement, wiring and rendering (DESIGN.md §10.3). Takes only nixpkgs' lib;
# renderers get a target's pkgs from the deployments flake's nixpkgs.
#
# tend: Jacquard / Nix library
{ lib }:
let
  machines = import ./machines.nix { inherit lib; };
  manifest = import ./manifest.nix { inherit lib; };
  common = import ../renderers/common.nix { inherit lib manifest; };
  container = import ../renderers/container.nix { inherit lib common; };
  compose = import ../renderers/compose.nix {
    inherit
      lib
      manifest
      common
      container
      ;
  };
  renderers = {
    inherit container compose;
    systemd = import ../renderers/systemd.nix {
      inherit
        lib
        manifest
        common
        container
        compose
        ;
    };
    launchd = import ../renderers/launchd.nix { inherit lib manifest common; };
    dev = import ../renderers/dev.nix {
      inherit
        lib
        manifest
        common
        container
        ;
    };
  };
in
{
  # Version of the plan schema this library emits (DESIGN.md §11).
  planSchema = 2;

  # Machine source → plan machines (DESIGN.md §11.1).
  inherit (machines)
    machinesFromFlake
    machineNames
    machineCapabilities
    parseHomeName
    ;

  # App manifests (DESIGN.md §5): schema v1, validation, placeholders.
  manifestSchema = manifest.schemaVersion;
  validateManifest = manifest.validate;
  inherit (manifest) checkApps;
  placeholders = {
    inherit (manifest)
      table
      resolveParts
      resolveString
      placeholdersIn
      ;
  };

  # The deployments repo (DESIGN.md §6): `jacquard = mkDeployments { inherit inputs; root = ./.; }`.
  mkDeployments = import ./deployments.nix { inherit lib manifest renderers; };

  # Renderers (DESIGN.md §10.3), exposed for tests and `jacquard dev`.
  inherit renderers;
  devInfo = renderers.dev.info;
  renderDev = renderers.dev.render;
}
