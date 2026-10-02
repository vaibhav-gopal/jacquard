# Evaluated by jacquard-nix (deployments.rs) with `nix eval --json --impure`.
# Constant text: inputs arrive through the environment.
#
#   JACQUARD_EVAL_DEPLOYMENTS  flake ref of the deployments repo (its
#                              `jacquard` output is mkDeployments)
#   JACQUARD_EVAL_WHAT         "units" (default) | "endpoints" | "errors"
let
  env = builtins.getEnv;
  d = (builtins.getFlake (env "JACQUARD_EVAL_DEPLOYMENTS")).jacquard;
  what = env "JACQUARD_EVAL_WHAT";
in
if what == "errors" then
  d.errors
else if what == "endpoints" then
  d.endpoints
else
  builtins.mapAttrs (_: m: m.units) d.machines
