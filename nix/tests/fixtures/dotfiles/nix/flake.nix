# Fixture: the dotfiles layout (DESIGN.md §11.1, §19). The machine source's
# root flake lives in `nix/` (consumed as `…?dir=nix`) and composes one
# `path:` subflake per platform. Jacquard must read it as it is.
{
  description = "dotfiles-layout fixture";

  inputs = {
    nixpkgs.url = "nixpkgs";
    nixos = {
      url = "path:./nixos";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    darwin.url = "path:./darwin";
  };

  outputs =
    { nixos, darwin, ... }:
    {
      inherit (nixos) nixosConfigurations;
      inherit (darwin) darwinConfigurations;
      # Embedded in kraken's system config: listed, never evaluated.
      homeConfigurations."vg@kraken" = throw "embedded home configurations are never evaluated";
    };
}