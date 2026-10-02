# Evaluated by jacquard-nix (machine_source.rs) with `nix eval --json --impure`.
# This text is constant: every input arrives through the environment and is
# read with builtins.getEnv, so nothing is ever spliced into Nix source.
#
#   JACQUARD_EVAL_LIB_FLAKE  flake ref of Jacquard itself (provides .lib)
#   JACQUARD_EVAL_MACHINES   locked flake ref of the machine source
#   JACQUARD_EVAL_OVERRIDES  JSON overrides for machinesFromFlake ("" = none)
#   JACQUARD_EVAL_MACHINE    "" → list machine names; else that machine
let
  env = builtins.getEnv;
  jacquard = builtins.getFlake (env "JACQUARD_EVAL_LIB_FLAKE");
  overrides = env "JACQUARD_EVAL_OVERRIDES";
  machines = jacquard.lib.machinesFromFlake {
    flake = builtins.getFlake (env "JACQUARD_EVAL_MACHINES");
    overrides = if overrides == "" then { } else builtins.fromJSON overrides;
  };
  machine = env "JACQUARD_EVAL_MACHINE";
in
if machine == "" then builtins.attrNames machines else machines.${machine}
