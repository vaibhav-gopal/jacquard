# Evaluated by jacquard-nix (machine_source.rs) with `nix eval --json --impure`.
# This text is constant: every input arrives through the environment and is
# read with builtins.getEnv, so nothing is ever spliced into Nix source.
#
#   JACQUARD_EVAL_LIB_FLAKE  flake ref of Jacquard itself (provides .lib)
#   JACQUARD_EVAL_MACHINES   locked flake ref of the machine source
#   JACQUARD_EVAL_OVERRIDES  JSON overrides for machinesFromFlake ("" = none)
#   JACQUARD_EVAL_MACHINE    "" → list machine names; else that machine
#   JACQUARD_EVAL_LAYERED    "1" → compose jacquard.nixosModules.layer onto
#                            nixos system units, and give darwin/standalone
#                            machines an `agent` unit (unset = as in the source)
let
  env = builtins.getEnv;
  jacquard = builtins.getFlake (env "JACQUARD_EVAL_LIB_FLAKE");
  overrides = env "JACQUARD_EVAL_OVERRIDES";
  layered = env "JACQUARD_EVAL_LAYERED" == "1";
  machines = jacquard.lib.machinesFromFlake {
    flake = builtins.getFlake (env "JACQUARD_EVAL_MACHINES");
    overrides = if overrides == "" then { } else builtins.fromJSON overrides;
    layer = if layered then jacquard.nixosModules.layer else null;
    agentPackages = if layered then jacquard.packages else null;
  };
  machine = env "JACQUARD_EVAL_MACHINE";
in
if machine == "" then builtins.attrNames machines else machines.${machine}
