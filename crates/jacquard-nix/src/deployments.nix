# Evaluated by jacquard-nix (deployments.rs) with `nix eval --json --impure`.
# Constant text: inputs arrive through the environment.
#
#   JACQUARD_EVAL_DEPLOYMENTS  flake ref of the deployments repo (its
#                              `jacquard` output is mkDeployments)
#   JACQUARD_EVAL_WHAT         "units" (default) | "endpoints" | "errors" |
#                              "generate" (secrets to generate) |
#                              "overrides" (its jacquard.toml, or {})
#   JACQUARD_EVAL_MACHINES     optional: the locked machine source evaluated
#                              with it (a release's pair); device needs are
#                              then checked against the capabilities it
#                              states (estate.<host>.capabilities): added
#                              to "errors", and "units" refuses to evaluate
#                              while any fails
#   JACQUARD_EVAL_LIB_FLAKE    Jacquard itself (its lib.machineCapabilities
#                              reads them); needed with JACQUARD_EVAL_MACHINES
let
  env = builtins.getEnv;
  flake = builtins.getFlake (env "JACQUARD_EVAL_DEPLOYMENTS");
  d = flake.jacquard;
  what = env "JACQUARD_EVAL_WHAT";
  toml = flake.outPath + "/jacquard.toml";
  machinesRef = env "JACQUARD_EVAL_MACHINES";
  # A Jacquard input older than capabilityErrors still checks every device
  # need against machines.toml in `errors`.
  capabilityErrors =
    if machinesRef == "" then
      [ ]
    else
      (d.capabilityErrors or (_: [ ])) (
        (builtins.getFlake (env "JACQUARD_EVAL_LIB_FLAKE")).lib.machineCapabilities (
          builtins.getFlake machinesRef
        )
      );
in
if what == "errors" then
  d.errors ++ capabilityErrors
else if what == "endpoints" then
  d.endpoints
else if what == "generate" then
  d.generate or [ ]
else if what == "overrides" then
  (if builtins.pathExists toml then builtins.fromTOML (builtins.readFile toml) else { })
else if capabilityErrors != [ ] then
  throw ("jacquard: deployments:\n  " + builtins.concatStringsSep "\n  " capabilityErrors)
else
  builtins.mapAttrs (_: m: m.units) d.machines
