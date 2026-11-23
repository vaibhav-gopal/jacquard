//! Nix command wrappers (argv only, with timeouts).
//!
//! - [`process`]: the one process runner Jacquard uses (argv arrays, never
//!   shell strings; timeout + kill; captured output).
//! - [`Nix`]: typed `nix eval` / `nix build` / `nix flake metadata`.
//! - [`MachineSource`]: runs `nix/lib`'s machine-source derivation and
//!   collects per-machine results into a plan.
//! - [`Deployments`]: runs a deployments repo's `mkDeployments` (app units,
//!   endpoints, errors); [`PortLock`]: `jacquard.lock`.
//!
//! tend: Jacquard / Libraries / Nix

mod deployments;
mod machine_source;
mod nix;
pub mod ports;
pub mod process;

pub use deployments::{Deployments, GeneratedSecret, merge_apps};
pub use machine_source::{MachineSource, SourceEval};
pub use nix::{DEFAULT_TIMEOUT, Eval, FlakeMetadata, Nix, NixError};
pub use ports::{Allocation, PortChange, PortLock, PortLockError};
