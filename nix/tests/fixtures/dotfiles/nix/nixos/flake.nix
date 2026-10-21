# The NixOS machines: real nixosSystem configurations.
{
  inputs.nixpkgs.url = "nixpkgs";

  outputs =
    { nixpkgs, ... }:
    let
      mk =
        extra:
        nixpkgs.lib.nixosSystem {
          modules = [
            {
              boot.isContainer = true;
              nixpkgs.hostPlatform = "x86_64-linux";
              system.stateVersion = "26.05";
            }
            extra
          ];
        };
    in
    {
      nixosConfigurations = {
        kraken = mk { networking.hostName = "kraken"; };
        # Stand-in for the NixOS-WSL module (declares and sets wsl.enable).
        wsl = mk (
          { lib, ... }:
          {
            options.wsl.enable = lib.mkEnableOption "NixOS-WSL";
            config.wsl.enable = true;
          }
        );
      };
    };
}