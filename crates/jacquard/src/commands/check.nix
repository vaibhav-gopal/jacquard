# Evaluated by `jacquard check` with `nix eval --json --impure`. Constant
# text: inputs arrive through the environment.
#
#   JACQUARD_EVAL_LIB_FLAKE  flake ref of Jacquard itself (provides .lib)
#   JACQUARD_EVAL_TARGET     the flake to check
#   JACQUARD_EVAL_MACHINES   optional: the machine source; a deployments
#                            repo's machine names, and its device needs
#                            against the capabilities the source states
#                            (estate.<host>.capabilities), are checked
#                            against it
#
# A project's jacquardApps are checked with this Jacquard's library; a
# deployments repo's `jacquard` output (mkDeployments) with its own.
let
  env = builtins.getEnv;
  jacquard = builtins.getFlake (env "JACQUARD_EVAL_LIB_FLAKE");
  target = builtins.getFlake (env "JACQUARD_EVAL_TARGET");
  machinesRef = env "JACQUARD_EVAL_MACHINES";
  source = builtins.getFlake machinesRef;
  outdated = what: _: [
    ("--machines: this deployments repo's Jacquard input predates " + what + "; update it")
  ];
  sourceErrors =
    if machinesRef == "" then
      [ ]
    else
      (target.jacquard.machineErrors or (outdated "machine-name checks")) (
        jacquard.lib.machineNames source
      )
      ++ (target.jacquard.capabilityErrors or (outdated "capability checks")) (
        jacquard.lib.machineCapabilities source
      );
in
{
  apps = jacquard.lib.checkApps (target.jacquardApps or { });
  deployments = if target ? jacquard then target.jacquard.errors ++ sourceErrors else null;
}
