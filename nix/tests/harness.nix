# Turns { <name> = { expr; expected; }; } into a check derivation that
# fails evaluation (listing every mismatch) if any expr differs.
{ pkgs }:
name: tests:
let
  failures = pkgs.lib.runTests (
    pkgs.lib.mapAttrs' (n: t: pkgs.lib.nameValuePair "test${n}" t) tests
  );
in
if failures == [ ] then
  pkgs.runCommand name { } "touch $out"
else
  throw "${name} failed:\n${builtins.toJSON failures}"
