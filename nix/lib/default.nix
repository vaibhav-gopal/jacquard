# Jacquard's Nix library. The single implementation of manifest validation,
# placement, wiring and rendering (DESIGN.md §10.3). Takes only nixpkgs' lib.
{ lib }:
{
  # Version of the plan schema this library emits (DESIGN.md §11).
  planSchema = 2;
}
