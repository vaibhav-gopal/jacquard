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
  renderers = {
    systemd = import ../renderers/systemd.nix { inherit lib manifest common; };
    dev = import ../renderers/dev.nix { inherit lib manifest common; };
  };
  clan = import ./clan.nix {
    inherit lib manifest ports;
    inherit (renderers) systemd;
  };
in
{
  # App manifests (DESIGN.md §3): schema v1, validation, placeholders.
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

  # Renderers (DESIGN.md §4): systemd (the core of the Clan service) and
  # dev (`jacquard dev`).
  inherit renderers;
  devInfo = renderers.dev.info;
  renderDev = renderers.dev.render;

  # The Clan service (DESIGN.md §6): `{ flake; app; }` → a clan.service
  # module, and the NixOS options its instances share on a machine.
  inherit (clan) mkClanService;
  clanMachineModule = clan.machineModule;
}
