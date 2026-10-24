//! The deploy plan: for each machine, its units as derivations plus
//! activation kind and policy (DESIGN.md §11).
//!
//! - [`Plan`] and friends are the serde model of plan schema v2.
//! - [`Plan::validate`] checks the invariants serde can't express.
//! - [`diff()`] compares two plans and yields the affected units (§13.3).
//! - [`render_table`] and [`render_diff`] produce human-readable text.
//!
//! All maps are [`indexmap::IndexMap`], so iteration (and therefore every
//! rendering and diff) follows the plan's own order and is deterministic.
//!
//! tend: Jacquard / Libraries / Plan

mod diff;
mod model;
mod render;
mod validate;

pub use diff::{
    MachineDiff, MachineStatus, MetaChange, PlanDiff, UnitChange, UnitChangeKind, diff,
};
pub use model::{
    Exposure, HealthCheck, Machine, Plan, PlanError, Platform, Policy, PolicyMode, RollbackPolicy,
    Route, Runtime, SCHEMA_VERSION, Sources, Unit, UnitSpec,
};
pub use render::{render_diff, render_table};
pub use validate::{ValidationError, ValidationErrors};
