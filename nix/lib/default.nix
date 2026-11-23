# Jacquard's Nix library: the one implementation of the app manifest's
# schema and validation, port allocation and the renderers. Takes only
# nixpkgs' lib; a renderer gets a target's pkgs from its caller.
#
# tend: Jacquard / Nix library
{ lib }:
let
  manifest = import ./manifest.nix { inherit lib; };
  ports = import ./ports.nix { inherit lib manifest; };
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

  # Port allocation (pending Clan exports: nix/lib/ports.nix).
  allocatePorts = ports.allocate;
  inherit (ports) appEndpoints;

  # Renderers (DESIGN.md §10.3), exposed for tests and `jacquard dev`.
  inherit renderers;
  devInfo = renderers.dev.info;
  renderDev = renderers.dev.render;
}
