# Pure evaluation tests for nix/lib. Each test is { expr; expected; };
# the check fails if any expr differs from its expected value.
{ pkgs, jacquardLib }:
let
  tests = {
    planSchemaIsTwo = {
      expr = jacquardLib.planSchema;
      expected = 2;
    };
  };
  failures = pkgs.lib.runTests (
    pkgs.lib.mapAttrs' (name: t: pkgs.lib.nameValuePair "test${name}" t) tests
  );
in
if failures == [ ] then
  pkgs.runCommand "jacquard-lib-tests" { } "touch $out"
else
  throw "jacquard nix/lib tests failed:\n${builtins.toJSON failures}"
