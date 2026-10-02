# Jacquard's Nix library. The single implementation of manifest validation,
# placement, wiring and rendering (DESIGN.md §10.3). Takes only nixpkgs' lib.
{ lib }:
let
  machines = import ./machines.nix { inherit lib; };
in
{
  # Version of the plan schema this library emits (DESIGN.md §11).
  planSchema = 2;

  # Machine source → plan machines (DESIGN.md §11.1).
  inherit (machines) machinesFromFlake parseHomeName;
}
