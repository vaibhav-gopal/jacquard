# Evaluated by `jacquard dev` with `nix eval --json --impure`. Constant
# text: inputs arrive through the environment.
#
#   JACQUARD_EVAL_LIB_FLAKE  flake ref of Jacquard itself (provides .lib)
#   JACQUARD_EVAL_TARGET     the project flake (jacquardApps, packages)
#   JACQUARD_EVAL_MODE       "names" | "info" | "render"
#   JACQUARD_EVAL_APP        the app (info, render)
#   JACQUARD_EVAL_ARGS       JSON { ports; stateDir; cacheDir; secretsDir; bindings; unbound; } (render)
let
  env = builtins.getEnv;
  jacquard = builtins.getFlake (env "JACQUARD_EVAL_LIB_FLAKE");
  target = builtins.getFlake (env "JACQUARD_EVAL_TARGET");
  apps = target.jacquardApps or { };
  app = env "JACQUARD_EVAL_APP";
  mode = env "JACQUARD_EVAL_MODE";
  system = builtins.currentSystem;
in
if mode == "names" then
  builtins.attrNames apps
else if mode == "info" then
  jacquard.lib.devInfo app apps.${app}
else
  jacquard.lib.renderDev (
    {
      pkgs = jacquard.inputs.nixpkgs.legacyPackages.${system};
      inherit app;
      appManifest = apps.${app};
      packages = target.packages.${system} or { };
    }
    // builtins.fromJSON (env "JACQUARD_EVAL_ARGS")
  )
