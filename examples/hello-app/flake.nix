{
  description = "Jacquard example app: a tiny HTTP greeter";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    # Jacquard itself, here from this repository; in your own app's flake,
    # "github:vaibhav-gopal/jacquard".
    jacquard.url = "path:../..";
    jacquard.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      jacquard,
      ...
    }:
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

      # The same app as a Clan service (DESIGN.md §6), for a clan's
      # inventory to place: module = { input = "<this flake>"; name = "hello"; }.
      clan.modules.hello = jacquard.lib.mkClanService {
        flake = self;
        app = "hello";
      };
    };
}
