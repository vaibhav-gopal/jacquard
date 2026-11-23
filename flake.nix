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
          # Cargo sources plus what the crates embed (*.nix via include_str!,
          # the dashboard: web/dist is checked in, so no JavaScript tooling
          # here) and their test fixtures.
          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter =
              path: type:
              craneLib.filterCargoSources path type
              || builtins.match ".*/crates/.*\\.nix" path != null
              || builtins.match ".*/crates/.*/tests/fixtures(/.*)?" path != null
              || builtins.match ".*/web(/dist(/app\\.js)?|/index\\.html|/style\\.css)?" path != null;
          };
          # The flake as seen by `builtins.getFlake`: the binary evaluates
          # Jacquard's Nix library from here. It includes the Rust sources
          # because `nixosModules.layer` installs this same Jacquard package.
          libFlake = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./flake.nix
              ./flake.lock
              ./nix
              ./Cargo.toml
              ./Cargo.lock
              ./crates
              ./web/index.html
              ./web/style.css
              ./web/dist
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
              # jacquard-git's tests drive git on temporary repos.
              nativeCheckInputs = [ pkgs.git ];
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
          # Apps: manifest schema, placeholders, port lock, wiring, golden renderers.
          lib-tests-apps = import ./nix/tests/apps.nix { inherit pkgs; jacquardLib = self.lib; };
        }
        # Real nixosSystem evaluations: slower, and NixOS needs a Linux host platform.
        // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          lib-tests-nixos = import ./nix/tests/nixos.nix {
            inherit pkgs nixpkgs;
            jacquardLib = self.lib;
          };
        }
        # NixOS VM test (needs KVM).
        // nixpkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux") {
          # `jacquard plan` on a dotfiles-layout machine source (path: subflakes).
          dotfiles-plan = import ./nix/tests/dotfiles-plan.nix {
            inherit pkgs nixpkgs;
            inherit (j) jacquard;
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
