{
  description = "Jacquard example app: a tiny HTTP greeter";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs =
    { nixpkgs, ... }:
    let
      forAllSystems = nixpkgs.lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
    in
    {
      # How to build it: plain Nix, nothing about deployment.
      packages = forAllSystems (system: rec {
        hello-server = nixpkgs.legacyPackages.${system}.callPackage ./package.nix { };
        default = hello-server;
      });

      # How it runs: the manifest (DESIGN.md §3).
      jacquardApps.hello = import ./jacquard.nix;
    };
}
