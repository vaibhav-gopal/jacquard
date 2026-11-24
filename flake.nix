{
  description = "Jacquard: an app manifest for Nix, its validator and renderers, for deploying apps through Clan";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    { self, nixpkgs, crane, ... }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      mkJacquard =
        pkgs:
        let
          craneLib = crane.mkLib pkgs;
          # Cargo sources plus what the crates embed (*.nix via include_str!).
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter =
              path: type:
              craneLib.filterCargoSources path type
              || builtins.match ".*/crates/.*\\.nix" path != null;
          };
          # The flake as seen by `builtins.getFlake`: the binary evaluates
          # Jacquard's Nix library from here. `packages` reads Cargo's
          # sources, so they are in it too.
          libFlake = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./flake.nix
              ./flake.lock
              ./nix
              ./Cargo.toml
              ./Cargo.lock
              ./crates
            ];
          };
          commonArgs = {
            inherit src;
            pname = "jacquard";
            # Kept equal to the workspace version in Cargo.toml.
            version = "0.1.0";
            strictDeps = true;
          };
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
        in
        {
          jacquard = craneLib.buildPackage (
            commonArgs
            // {
              inherit cargoArtifacts;
              JACQUARD_FLAKE = "path:${libFlake}";
              meta.mainProgram = "jacquard";
            }
          );
          clippy = craneLib.cargoClippy (
            commonArgs
            // {
              inherit cargoArtifacts;
              cargoClippyExtraArgs = "--workspace --all-targets -- -D warnings";
            }
          );
          fmt = craneLib.cargoFmt { inherit src; };
        };
    in
    {
      # Pure Nix library: the app manifest's schema and validation, port
      # allocation and the renderers. Takes only nixpkgs' lib.
      lib = import ./nix/lib { inherit (nixpkgs) lib; };

      packages = forAllSystems (pkgs: {
        default = (mkJacquard pkgs).jacquard;
      });

      checks = forAllSystems (
        pkgs:
        let
          j = mkJacquard pkgs;
        in
        {
          inherit (j) jacquard clippy fmt;
          # Apps: manifest schema and placeholders, port allocation, renderers.
          lib-tests-apps = import ./nix/tests/apps.nix { inherit pkgs; jacquardLib = self.lib; };
        }
        # The Clan service, evaluated in a NixOS configuration (Linux only).
        // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          lib-tests-clan = import ./nix/tests/clan-service.nix {
            inherit pkgs;
            jacquardLib = self.lib;
            inherit (nixpkgs.lib) nixosSystem;
          };
        }
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            rustup
            just
            cargo-nextest
            nixfmt-rfc-style
          ];
        };
      });
    };
}
