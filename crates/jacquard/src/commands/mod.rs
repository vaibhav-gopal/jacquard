//! One module per CLI command (DESIGN.md §18).
//!
//! tend: Jacquard / CLI

pub(crate) mod actions;
pub(crate) mod agent;
pub(crate) mod check;
pub(crate) mod controller;
pub(crate) mod deploy;
pub(crate) mod dev;
pub(crate) mod drift;
pub(crate) mod place;
pub(crate) mod plan;

/// Errors surface to `main`, which prints them and exits non-zero.
pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
