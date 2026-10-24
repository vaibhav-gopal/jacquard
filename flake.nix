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
              # jacquard-git's tests drive git on temporary repos; the
              # notification tests post to a local receiver with curl.
              nativeCheckInputs = [
                pkgs.git
                pkgs.curl
              ];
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

      # The Jacquard layer (agent + app host), composed onto machine-source
      # NixOS configurations with extendModules (DESIGN.md §10.2).
      nixosModules.layer =
        { lib, pkgs, ... }:
        {
          imports = [ ./nix/modules/layer.nix ];
          services.jacquard.package =
            lib.mkDefault
              self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        };

      # The controller daemon + signed binary cache (DESIGN.md §12, §16).
      nixosModules.controller =
        { lib, pkgs, ... }:
        {
          imports = [ ./nix/modules/controller.nix ];
          services.jacquard.controller.package =
            lib.mkDefault
              self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        };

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
        # NixOS VM test (needs KVM): push deploy + connectivity guard.
        // nixpkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux") {
          push-deploy = import ./nix/tests/push-deploy.nix {
            inherit pkgs;
            inherit (j) jacquard;
            layer = ./nix/modules/layer.nix;
          };
          # Controller + agent: releases converge (system and app units), guard
          # rollback, offline catch-up, drift and a missing layer.
          pull-deploy = import ./nix/tests/pull-deploy.nix {
            inherit pkgs;
            inherit (j) jacquard;
            layer = ./nix/modules/layer.nix;
            controller = ./nix/modules/controller.nix;
            jacquardLib = self.lib;
          };
          # `jacquard plan` on a dotfiles-layout machine source (path: subflakes).
          dotfiles-plan = import ./nix/tests/dotfiles-plan.nix {
            inherit pkgs nixpkgs;
            inherit (j) jacquard;
          };
          # The embedded dashboard; the API denies a forged non-admin.
          dashboard = import ./nix/tests/dashboard.nix {
            inherit pkgs;
            inherit (j) jacquard;
            controller = ./nix/modules/controller.nix;
          };
          # The example app as an `app` unit: hardened, state, secret, health,
          # ingress, rollback.
          app-deploy = import ./nix/tests/app-deploy.nix {
            inherit pkgs;
            inherit (j) jacquard;
            layer = ./nix/modules/layer.nix;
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
