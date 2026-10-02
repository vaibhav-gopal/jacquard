# Jacquard task runner. `just` with no arguments lists recipes.

default:
    @just --list --unsorted

# Build the workspace
build:
    cargo build --workspace

# Run all Rust tests (uses nextest when installed)
test:
    cargo nextest run --workspace || cargo test --workspace

# Format and lint checks (what CI runs)
lint:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings

# Format the code
fmt:
    cargo fmt --all

# Nix-side checks (needs Nix; on Windows run inside NixOS-WSL)
nix-check:
    nix flake check

# Everything CI checks
ci: lint test
