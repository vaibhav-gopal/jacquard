//! Nix command wrappers (argv only, with timeouts) and `flake.lock`
//! reading, editing and splicing (DESIGN.md §13.2, §14, §19).
//!
//! - [`process`]: the one process runner Jacquard uses (argv arrays, never
//!   shell strings; timeout + kill; captured output).
//! - [`Nix`]: typed `nix eval` / `nix build` / `nix flake metadata`.
//! - [`FlakeLock`]: the lock model, queries and [`FlakeLock::splice_input`].
//! - [`MachineSource`]: runs `nix/lib`'s machine-source derivation and
//!   collects per-machine results into a plan.
//! - [`Deployments`]: runs a deployments repo's `mkDeployments` (app units,
//!   endpoints, errors); [`PortLock`]: `jacquard.lock`.
//!
//! tend: Jacquard / Libraries / Nix

mod deployments;
mod lock;
mod machine_source;
mod nix;
pub mod ports;
pub mod process;

pub use deployments::{Deployments, GeneratedSecret, merge_apps};
pub use lock::{FlakeLock, InputRef, LOCK_VERSION, LockError, Node, SpliceReport, Upstream};
pub use machine_source::{MachineSource, SourceEval};
pub use nix::{DEFAULT_TIMEOUT, Eval, FlakeMetadata, Nix, NixError};
pub use ports::{Allocation, PortChange, PortLock, PortLockError};
