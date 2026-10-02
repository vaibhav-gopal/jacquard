# Evaluated by `jacquard check` with `nix eval --json --impure`. Constant
# text: inputs arrive through the environment.
#
#   JACQUARD_EVAL_LIB_FLAKE  flake ref of Jacquard itself (provides .lib)
#   JACQUARD_EVAL_TARGET     the flake to check
#
# A project's jacquardApps are checked with this Jacquard's library; a
# deployments repo's `jacquard` output (mkDeployments) with its own.
let
  env = builtins.getEnv;
  jacquard = builtins.getFlake (env "JACQUARD_EVAL_LIB_FLAKE");
  target = builtins.getFlake (env "JACQUARD_EVAL_TARGET");
in
{
  apps = jacquard.lib.checkApps (target.jacquardApps or { });
  deployments = if target ? jacquard then target.jacquard.errors else null;
}
