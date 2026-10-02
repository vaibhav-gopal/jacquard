//! Nix command wrappers (argv only, with timeouts) and `flake.lock`
//! reading, editing and splicing (DESIGN.md §13.2, §14, §19).
//!
//! - [`process`]: the one process runner Jacquard uses (argv arrays, never
//!   shell strings; timeout + kill; captured output).
//! - [`Nix`]: typed `nix eval` / `nix build` / `nix flake metadata`.
//! - [`FlakeLock`]: the lock model, queries and [`FlakeLock::splice_input`].
//! - [`MachineSource`]: runs `nix/lib`'s machine-source derivation and
//!   collects per-machine results into a plan.

mod lock;
mod machine_source;
mod nix;
pub mod process;

pub use lock::{FlakeLock, InputRef, LOCK_VERSION, LockError, Node, SpliceReport};
pub use machine_source::{MachineSource, SourceEval};
pub use nix::{DEFAULT_TIMEOUT, Eval, FlakeMetadata, Nix, NixError};
