{
  description = "Jacquard: continuous deployment for Nix machines and apps over Tailscale";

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
          src = craneLib.cleanCargoSource ./.;
          commonArgs = {
            inherit src;
            pname = "jacquard";
            version = "0.0.0";
            strictDeps = true;
          };
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
        in
        {
          jacquard = craneLib.buildPackage (
            commonArgs
            // {
              inherit cargoArtifacts;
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
      # Pure Nix library: manifest schema, placement, renderers, machine-source
      # default derivation (DESIGN.md §10.3, §11.1). Takes only nixpkgs' lib.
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
          lib-tests = import ./nix/tests { inherit pkgs; jacquardLib = self.lib; };
        }
        # Real nixosSystem evaluations: slower, and NixOS needs a Linux host platform.
        // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          lib-tests-nixos = import ./nix/tests/nixos.nix {
            inherit pkgs nixpkgs;
            jacquardLib = self.lib;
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
