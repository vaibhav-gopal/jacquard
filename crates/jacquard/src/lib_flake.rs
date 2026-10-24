//! Where the binary finds Jacquard's Nix library (`nix/lib`, exposed as the
//! flake's `lib` output).
//!
//! In order:
//! 1. `--jacquard-flake` / `$JACQUARD_FLAKE` at run time;
//! 2. `JACQUARD_FLAKE` at build time: the Nix package sets it to a store
//!    path holding this revision's flake.nix, flake.lock and nix/, so an
//!    installed binary always evaluates with the library it shipped with;
//! 3. for `cargo build` from a checkout, the checkout itself as
//!    `git+file://` (Nix then sees only git-tracked files).
//!
//! tend: Jacquard / CLI

use std::path::Path;

/// The Jacquard flake ref to evaluate the library from, if one is known.
pub(crate) fn default_lib_flake() -> Option<String> {
    if let Some(built_in) = option_env!("JACQUARD_FLAKE") {
        return Some(built_in.to_owned());
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .ok()?;
    root.join("flake.nix")
        .is_file()
        .then(|| format!("git+file://{}", root.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_checkout_when_not_built_by_nix() {
        if option_env!("JACQUARD_FLAKE").is_some() {
            return;
        }
        let flake = default_lib_flake().unwrap();
        assert!(flake.starts_with("git+file://"), "{flake}");
    }
}
