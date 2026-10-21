# Deployments shared by the pure tests (apps.nix) and the VM tests
# (containers.nix, needs.nix). `nixpkgs` is { lib; legacyPackages; }.
{
  pkgs,
  nixpkgs,
  jacquardLib,
}:
let
  inherit (pkgs) lib;
  helloFlake = (import ../../../examples/hello-app/flake.nix).outputs { inherit nixpkgs; };
  examplePlacement = builtins.fromTOML (builtins.readFile ../../../examples/deployments/placement.toml);
in
{
  inherit helloFlake;

  # The example app as a `container`, plus a compose app (fixtures/site),
  # on the example repo's machine. `edit` changes the placement.
  containers =
    {
      edit ? { },
      machines ? null,
    }:
    jacquardLib.mkDeployments {
      inputs = {
        inherit nixpkgs;
        hello = helloFlake;
        site = import ./site;
      };
      root = ../../../examples/deployments;
      overrides = {
        placement = lib.recursiveUpdate (lib.recursiveUpdate examplePlacement {
          apps.hello.runtime = "container";
          apps.site = {
            source = "site";
            machine = "demo";
            needs.greeting.secret = "hello-greeting";
          };
        }) edit;
        lock.ports.demo = {
          "hello.web.http" = 41000;
          "site.compose.web" = 41001;
        };
      }
      // lib.optionalAttrs (machines != null) { inherit machines; };
    };

  # notes (fixtures/needs/notes.nix): a Postgres need and a backup.
  needs =
    {
      overrides ? { },
    }:
    jacquardLib.mkDeployments {
      inputs = {
        inherit nixpkgs;
        notes = import ./needs/notes.nix { inherit pkgs; };
      };
      root = ./needs;
      inherit overrides;
    };
}
