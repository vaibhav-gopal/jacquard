//! The controller's HTTP API (DESIGN.md §17), as serde types shared by the
//! controller and the agent. Hand-written until Weft's service layer lands.
//!
//! | Route | |
//! |-------|---|
//! | `GET /api/v1/desired/<machine>?since=<release>&wait=<secs>` | long-poll: [`Desired`] (200) once a release newer than `since` exists, else 204 after `wait` |
//! | `POST /api/v1/report` | [`Report`] from an agent |
//! | `GET /api/v1/ping` | an agent checks it can reach the controller (the connectivity guard) |
//! | `GET /api/v1/status` | [`Status`], with the newest release's desired state ([`Latest`]) |
//! | `POST /api/v1/approve` | [`ApproveRequest`] → [`ApproveResponse`] (loopback only until people have identities) |
//! | `POST /api/v1/rollback` | [`RollbackRequest`] → [`RollbackResponse`] (loopback only) |

use indexmap::IndexMap;
use jacquard_plan::{Policy, Unit};
use serde::{Deserialize, Serialize};

/// Path prefix of every route.
pub const PREFIX: &str = "/api/v1";

/// One unit as delivered: its plan entry plus the built store path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredUnit {
    /// The plan unit (id, kind, kind-specific fields).
    pub unit: Unit,
    /// Its output in the fleet cache.
    pub path: String,
}

/// What one machine should run, as recorded in a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineDesired {
    /// Rollout and rollback policy.
    #[serde(default)]
    pub policy: Policy,
    /// Units in activation order.
    pub units: Vec<DesiredUnit>,
}

/// Response of `GET /api/v1/desired/<machine>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Desired {
    /// The release this comes from (the newest one).
    pub release: i64,
    /// The machine.
    pub machine: String,
    /// Its units.
    #[serde(flatten)]
    pub desired: MachineDesired,
}

/// How one unit fared on the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnitOutcome {
    /// Already active; nothing done.
    Unchanged,
    /// Activated and healthy.
    Activated,
    /// Failed; the previous generation is active again.
    RolledBack,
    /// Failed and left in place (policy `rollback = never`).
    Failed,
    /// Not attempted: this path failed before.
    Skipped,
}

/// One unit in a [`Report`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitReport {
    /// Unit id.
    pub id: String,
    /// The desired path.
    pub path: String,
    /// What happened.
    pub outcome: UnitOutcome,
    /// Error or health detail.
    #[serde(default)]
    pub detail: String,
}

/// Body of `POST /api/v1/report`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The reporting machine (must match its identity).
    pub machine: String,
    /// The release applied.
    pub release: i64,
    /// Every unit converged and is healthy.
    pub healthy: bool,
    /// The active system generation afterwards.
    #[serde(default)]
    pub generation: Option<String>,
    /// Per-unit outcomes.
    pub units: Vec<UnitReport>,
    /// Log excerpt (activation output, errors), truncated.
    #[serde(default)]
    pub log: String,
}

/// A release, as listed by [`Status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    /// Release id (monotonic).
    pub id: i64,
    /// Seconds since the epoch.
    pub created_at: i64,
    /// `poll` or `manual`.
    pub trigger: String,
    /// The locked machine-source ref, for polled releases.
    pub source: Option<String>,
}

/// Last report of one machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineState {
    /// The machine.
    pub machine: String,
    /// The release it last reported on.
    pub release: i64,
    /// Whether that report was healthy.
    pub healthy: bool,
    /// Its active system generation.
    pub generation: Option<String>,
    /// Seconds since the epoch.
    pub reported_at: i64,
}

/// One audit-log entry (append-only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Sequence number.
    pub id: i64,
    /// Seconds since the epoch.
    pub at: i64,
    /// `release`, `report`, `build`, `eval`, `poll`, `denied`.
    pub kind: String,
    /// Who: a machine, `controller` or `cli`.
    pub actor: String,
    /// What it concerns (a release id, a machine, a unit).
    pub target: String,
    /// `ok` or a failure word.
    pub outcome: String,
    /// Free text.
    pub detail: String,
}

/// The newest release, as `jacquard drift` and the dashboard compare it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Latest {
    /// Release id.
    pub release: i64,
    /// Per machine, what it should run.
    pub machines: IndexMap<String, MachineDesired>,
    /// Per machine, how to reach it (the plan's `address`).
    #[serde(default)]
    pub addresses: IndexMap<String, String>,
}

/// Where a release stands on one machine (DESIGN.md §13.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutInfo {
    /// The release.
    pub release: i64,
    /// The machine.
    pub machine: String,
    /// `released`, `waiting` (for an earlier wave), `pending` (approval or
    /// `manual`), or `superseded` (a newer release replaced it).
    pub state: String,
    /// The policy mode applied: `auto`, `approve` or `manual`.
    pub mode: String,
    /// Rollout wave.
    pub wave: u32,
}

/// Response of `GET /api/v1/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// The newest release's desired state, if there is a release.
    #[serde(default)]
    pub latest: Option<Latest>,
    /// Newest release first.
    pub releases: Vec<ReleaseInfo>,
    /// Per machine, its last report.
    pub machines: Vec<MachineState>,
    /// Recent audit events, newest first.
    pub events: Vec<Event>,
    /// Rollout state of the recent releases, newest first.
    #[serde(default)]
    pub rollouts: Vec<RolloutInfo>,
}

/// Body of `POST /api/v1/approve` (`jacquard approve`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApproveRequest {
    /// The release.
    pub release: i64,
    /// Machines to approve; empty = every pending machine of the release.
    #[serde(default)]
    pub machines: Vec<String>,
}

/// Response of `POST /api/v1/approve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApproveResponse {
    /// Machines released by this approval.
    pub approved: Vec<String>,
}

/// Body of `POST /api/v1/rollback` (`jacquard rollback`): exactly one of
/// the two scopes (DESIGN.md §14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackRequest {
    /// Lock-splice this deployments-repo input back to its previous pin.
    #[serde(default)]
    pub input: Option<String>,
    /// Make this older release desired again.
    #[serde(default)]
    pub release: Option<i64>,
}

/// Response of `POST /api/v1/rollback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackResponse {
    /// `released`, `up-to-date`, `blocked` or `abandoned`.
    pub outcome: String,
    /// The new release, if one was made.
    #[serde(default)]
    pub release: Option<i64>,
    /// Why, for anything but `released`.
    #[serde(default)]
    pub detail: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desired_round_trips_with_a_flat_shape() {
        let json = serde_json::json!({
            "release": 3,
            "machine": "box",
            "policy": { "connectivityTimeout": 30 },
            "units": [ { "unit": { "id": "system", "kind": "nixos", "layered": true },
                         "path": "/nix/store/a-nixos-system" } ]
        });
        let d: Desired = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(d.desired.policy.connectivity_timeout, 30);
        assert_eq!(d.desired.units[0].unit.kind(), "nixos");
        let back = serde_json::to_value(&d).unwrap();
        assert_eq!(back["units"], json["units"]);
        assert_eq!(back["release"], 3);
    }

    #[test]
    fn outcomes_are_kebab_case() {
        assert_eq!(
            serde_json::to_string(&UnitOutcome::RolledBack).unwrap(),
            r#""rolled-back""#
        );
    }
}
