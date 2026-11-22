# Jacquard task runner. `just` with no arguments lists recipes.

default:
    @just --list --unsorted

# Build the workspace
build:
    cargo build --workspace

# Run all Rust tests (uses nextest when installed)
test:
    cargo nextest run --workspace || cargo test --workspace

# Format and lint checks (as the git hooks run them)
lint:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings

# Format the code
fmt:
    cargo fmt --all

# Nix-side checks (needs Nix; on Windows run inside NixOS-WSL)
nix-check:
    nix flake check

# Lint and test, the Rust checks the git hooks run (there is no CI: rule ci.closed)
ci: lint test

# Dashboard: typecheck, test and rebuild web/dist (needs bun)
web:
    cd web && bun install --frozen-lockfile && bun run typecheck && bun test && bun run build

# Regenerate the API types from schema/jacquard.weft (needs weft)
gen:
    cd schema && weft gen
