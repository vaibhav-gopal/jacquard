//! Nix command wrappers (argv only, with timeouts), for the CLI's
//! `check` and `dev`.
//!
//! - [`process`]: the one process runner Jacquard uses (argv arrays, never
//!   shell strings; timeout + kill; captured output).
//! - [`Nix`]: typed `nix eval` / `nix build`.
//!
//! tend: Jacquard / Libraries / Nix

mod nix;
pub mod process;

pub use nix::{DEFAULT_TIMEOUT, Eval, Nix, NixError};
