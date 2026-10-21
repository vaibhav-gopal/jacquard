# Evaluated by jacquard-nix (deployments.rs) with `nix eval --json --impure`.
# Constant text: inputs arrive through the environment.
#
#   JACQUARD_EVAL_DEPLOYMENTS  flake ref of the deployments repo (its
#                              `jacquard` output is mkDeployments)
#   JACQUARD_EVAL_WHAT         "units" (default) | "endpoints" | "errors" |
#                              "generate" (secrets to generate) |
#                              "overrides" (its jacquard.toml, or {})
let
  env = builtins.getEnv;
  flake = builtins.getFlake (env "JACQUARD_EVAL_DEPLOYMENTS");
  d = flake.jacquard;
  what = env "JACQUARD_EVAL_WHAT";
  toml = flake.outPath + "/jacquard.toml";
in
if what == "errors" then
  d.errors
else if what == "endpoints" then
  d.endpoints
else if what == "generate" then
  d.generate or [ ]
else if what == "overrides" then
  (if builtins.pathExists toml then builtins.fromTOML (builtins.readFile toml) else { })
else
  builtins.mapAttrs (_: m: m.units) d.machines
