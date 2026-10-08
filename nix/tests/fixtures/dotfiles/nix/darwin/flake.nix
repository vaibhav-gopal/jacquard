# The darwin machines. A nix-darwin stand-in (no nix-darwin input offline):
# the attributes Jacquard reads, with a real (never built) derivation.
{
  outputs =
    { ... }:
    {
      darwinConfigurations.mac = {
        pkgs.stdenv.hostPlatform.system = "aarch64-darwin";
        config.system.build.toplevel = derivation {
          name = "darwin-system-mac";
          system = "aarch64-darwin";
          builder = "/bin/sh";
        };
      };
    };
}