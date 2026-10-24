//! Serde model of plan schema v2 (DESIGN.md §11).
//!
//! tend: Jacquard / Libraries / Plan

use std::fmt;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// The plan schema version this crate reads and writes.
pub const SCHEMA_VERSION: u32 = 2;

/// The deploy IR: every machine with its units and policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Plan {
    /// Always [`SCHEMA_VERSION`]; checked by [`Plan::validate`].
    pub schema: u32,
    /// The (locked) flake references the plan was evaluated from.
    #[serde(default)]
    pub sources: Sources,
    /// Machines by name, in evaluation order.
    #[serde(default)]
    pub machines: IndexMap<String, Machine>,
}

impl Plan {
    /// An empty plan at the current schema version.
    pub fn new(sources: Sources) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            sources,
            machines: IndexMap::new(),
        }
    }

    /// Parse a plan from JSON. Does not validate; see [`Plan::validate`].
    pub fn from_json(json: &str) -> Result<Self, PlanError> {
        Ok(serde_json::from_str(json)?)
    }

    /// Serialize as pretty-printed JSON.
    pub fn to_json_pretty(&self) -> Result<String, PlanError> {
        Ok(serde_json::to_string_pretty(self)?)
    }
}

/// Errors reading or writing a plan.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    /// The JSON didn't match the schema.
    #[error("invalid plan JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Where the plan came from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Sources {
    /// The machine source (dotfiles), as a locked flake reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machines: Option<String>,
    /// The deployments repo, as a locked flake reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployments: Option<String>,
}

/// One machine in the fleet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Machine {
    /// What kind of OS the machine runs (DESIGN.md §4.2).
    pub platform: Platform,
    /// The Nix system double, e.g. `x86_64-linux`.
    pub system: String,
    /// How to reach it on the tailnet (MagicDNS name by default).
    pub address: String,
    /// Activatable units, in activation-relevant order.
    #[serde(default)]
    pub units: Vec<Unit>,
    /// Rollout policy; every field has a default.
    #[serde(default)]
    pub policy: Policy,
}

impl Machine {
    /// The unit with this id, if any.
    pub fn unit(&self, id: &str) -> Option<&Unit> {
        self.units.iter().find(|u| u.id == id)
    }
}

/// Target platform (DESIGN.md §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Platform {
    /// NixOS: full system unit.
    Nixos,
    /// NixOS-WSL: full system unit, systemd in WSL.
    NixosWsl,
    /// macOS with nix-darwin: full system unit.
    Darwin,
    /// Any Linux/macOS with only Nix: `home` unit and apps, no system unit.
    Standalone,
}

impl Platform {
    /// The name used in the plan JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nixos => "nixos",
            Self::NixosWsl => "nixos-wsl",
            Self::Darwin => "darwin",
            Self::Standalone => "standalone",
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Per-machine rollout policy (DESIGN.md §13.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Policy {
    /// `auto`, `approve` or `manual`.
    #[serde(default)]
    pub mode: PolicyMode,
    /// Rollout wave; a wave starts once the previous one is healthy.
    #[serde(default = "default_wave")]
    pub wave: u32,
    /// Whether a failed activation rolls back automatically.
    #[serde(default)]
    pub rollback: RollbackPolicy,
    /// Seconds a `system` activation has to reach the controller again.
    #[serde(default = "default_connectivity_timeout")]
    pub connectivity_timeout: u64,
}

fn default_wave() -> u32 {
    1
}

fn default_connectivity_timeout() -> u64 {
    90
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            mode: PolicyMode::default(),
            wave: default_wave(),
            rollback: RollbackPolicy::default(),
            connectivity_timeout: default_connectivity_timeout(),
        }
    }
}

/// How a release reaches a machine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PolicyMode {
    /// Roll out in waves without asking.
    #[default]
    Auto,
    /// Wait in the approval queue.
    Approve,
    /// Never move until told to.
    Manual,
}

/// What happens when activation or health verification fails.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RollbackPolicy {
    /// Reactivate the previous generation.
    #[default]
    OnFailure,
    /// Leave the failed generation in place.
    Never,
}

/// One activatable thing on a machine (DESIGN.md §10.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Unit {
    /// `system`, `home` (or `home:<user>`), `agent` or `app:<name>`.
    pub id: String,
    /// The derivation to build and activate. Absent only for embedded units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drv_path: Option<String>,
    /// Attribute path in its source flake, for humans and re-evaluation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attr: Option<String>,
    /// Activation kind and its kind-specific fields.
    #[serde(flatten)]
    pub spec: UnitSpec,
}

impl Unit {
    /// The kind's name as it appears in the plan JSON.
    pub fn kind(&self) -> &'static str {
        self.spec.kind()
    }

    /// Embedded units are part of another unit's build and never activated.
    pub fn is_embedded(&self) -> bool {
        matches!(self.spec, UnitSpec::HomeManager { embedded: true, .. })
    }
}

/// Activation kind (DESIGN.md §11.2), tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum UnitSpec {
    /// A NixOS (or NixOS-WSL) system configuration.
    #[serde(rename_all = "camelCase")]
    Nixos {
        /// Whether the Jacquard layer is composed in via `extendModules`.
        #[serde(default)]
        layered: bool,
    },
    /// A nix-darwin system configuration.
    Darwin {},
    /// A home-manager generation.
    #[serde(rename_all = "camelCase")]
    HomeManager {
        /// The user it activates as.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
        /// Part of the system config already; listed for visibility only.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        embedded: bool,
    },
    /// The Jacquard agent and app host.
    Agent {},
    /// One app's rendered units.
    #[serde(rename_all = "camelCase")]
    App {
        /// How the app's processes execute.
        runtime: Runtime,
        /// Probes run after activation.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        health: Vec<HealthCheck>,
        /// Ingress routes to reconcile.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        routes: Vec<Route>,
    },
}

impl UnitSpec {
    /// The kind's name as it appears in the plan JSON.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Nixos { .. } => "nixos",
            Self::Darwin {} => "darwin",
            Self::HomeManager { .. } => "home-manager",
            Self::Agent {} => "agent",
            Self::App { .. } => "app",
        }
    }
}

/// How an app process executes (DESIGN.md §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Runtime {
    /// A hardened systemd service or launchd daemon.
    Native,
    /// An OCI image built from the package closure.
    Container,
    /// A pinned image fetched by digest.
    Image,
    /// The app's own compose file.
    Compose,
}

impl Runtime {
    /// The name used in the plan JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Container => "container",
            Self::Image => "image",
            Self::Compose => "compose",
        }
    }

    /// Whether this runtime needs a container engine (Linux only).
    pub fn is_containerized(self) -> bool {
        !matches!(self, Self::Native)
    }
}

/// A resolved health probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum HealthCheck {
    /// GET this URL and expect 2xx.
    Http(String),
    /// Connect to `host:port`.
    Tcp(String),
    /// Run this argv and expect exit 0.
    Command(Vec<String>),
}

/// A resolved ingress route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Route {
    /// Reachability level.
    pub expose: Exposure,
    /// Tailscale Service name, e.g. `svc:alfred`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Path on the machine's own name (fallback for `prefix = "supported"`
    /// routes), e.g. `/alfred`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Loopback `host:port` the ingress forwards to.
    pub target: String,
}

/// How a route is reachable (DESIGN.md §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Exposure {
    /// Loopback only.
    Local,
    /// Tailnet via Tailscale Services.
    Tailnet,
    /// Public via Funnel.
    Public,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The example from DESIGN.md §11, with concrete drvPaths.
    pub(crate) const DESIGN_EXAMPLE: &str = r#"{
      "schema": 2,
      "sources": { "machines": "github:vaibhav-gopal/dotfiles?dir=nix@abc",
                   "deployments": "github:vaibhav-gopal/vg-deployments@def" },
      "machines": {
        "vgnixmini": {
          "platform": "nixos", "system": "x86_64-linux", "address": "vgnixmini",
          "units": [
            { "id": "system", "kind": "nixos", "drvPath": "/nix/store/aaaa-nixos-system.drv", "layered": true },
            { "id": "app:alfred", "kind": "app", "runtime": "native", "drvPath": "/nix/store/bbbb-alfred.drv",
              "health": [ { "http": "http://127.0.0.1:41003/api/health" } ],
              "routes": [ { "expose": "tailnet", "service": "svc:alfred", "target": "127.0.0.1:41003" } ] }
          ],
          "policy": { "mode": "auto", "wave": 1, "rollback": "on-failure", "connectivityTimeout": 90 }
        },
        "vgmacbook": {
          "platform": "darwin", "system": "aarch64-darwin", "address": "vgmacbook",
          "units": [ { "id": "system", "kind": "darwin", "drvPath": "/nix/store/cccc-darwin-system.drv" },
                     { "id": "agent", "kind": "agent", "drvPath": "/nix/store/dddd-agent.drv" } ],
          "policy": { "mode": "approve", "wave": 2 }
        }
      }
    }"#;

    #[test]
    fn parses_design_example() {
        let plan = Plan::from_json(DESIGN_EXAMPLE).unwrap();
        assert_eq!(plan.schema, 2);
        assert_eq!(
            plan.machines.keys().collect::<Vec<_>>(),
            ["vgnixmini", "vgmacbook"]
        );
        let mini = &plan.machines["vgnixmini"];
        assert_eq!(mini.platform, Platform::Nixos);
        assert_eq!(mini.units[0].spec, UnitSpec::Nixos { layered: true });
        let UnitSpec::App {
            runtime,
            health,
            routes,
        } = &mini.units[1].spec
        else {
            panic!("expected app unit");
        };
        assert_eq!(*runtime, Runtime::Native);
        assert_eq!(
            health[0],
            HealthCheck::Http("http://127.0.0.1:41003/api/health".into())
        );
        assert_eq!(routes[0].expose, Exposure::Tailnet);

        let mac = &plan.machines["vgmacbook"];
        assert_eq!(mac.platform, Platform::Darwin);
        assert_eq!(mac.policy.mode, PolicyMode::Approve);
        assert_eq!(mac.policy.wave, 2);
        // Unset policy fields take their defaults.
        assert_eq!(mac.policy.rollback, RollbackPolicy::OnFailure);
        assert_eq!(mac.policy.connectivity_timeout, 90);
    }

    #[test]
    fn round_trips() {
        let plan = Plan::from_json(DESIGN_EXAMPLE).unwrap();
        let json = plan.to_json_pretty().unwrap();
        assert_eq!(Plan::from_json(&json).unwrap(), plan);
    }

    #[test]
    fn serializes_camel_case_and_kind_tag() {
        let unit = Unit {
            id: "home".into(),
            drv_path: None,
            attr: Some("homeConfigurations.vgkraken.activationPackage".into()),
            spec: UnitSpec::HomeManager {
                user: None,
                embedded: true,
            },
        };
        let v = serde_json::to_value(&unit).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "id": "home",
                "attr": "homeConfigurations.vgkraken.activationPackage",
                "kind": "home-manager",
                "embedded": true
            })
        );
        let policy = serde_json::to_value(Policy::default()).unwrap();
        assert_eq!(
            policy,
            serde_json::json!({ "mode": "auto", "wave": 1, "rollback": "on-failure", "connectivityTimeout": 90 })
        );
    }

    #[test]
    fn missing_policy_is_default() {
        let m: Machine = serde_json::from_str(
            r#"{ "platform": "nixos-wsl", "system": "x86_64-linux", "address": "vgwsl2" }"#,
        )
        .unwrap();
        assert_eq!(m.platform, Platform::NixosWsl);
        assert!(m.units.is_empty());
        assert_eq!(m.policy, Policy::default());
    }

    #[test]
    fn rejects_unknown_kind() {
        let err = serde_json::from_str::<Unit>(r#"{ "id": "x", "kind": "kubernetes" }"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("kubernetes"), "{err}");
    }

    #[test]
    fn rejects_unknown_platform_and_fields() {
        assert!(
            serde_json::from_str::<Machine>(
                r#"{ "platform": "windows", "system": "x86_64-windows", "address": "x" }"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<Machine>(
                r#"{ "platform": "nixos", "system": "x86_64-linux", "address": "x", "bogus": 1 }"#
            )
            .is_err()
        );
        assert!(Plan::from_json(r#"{ "schema": 2, "machinez": {} }"#).is_err());
    }

    #[test]
    fn app_requires_runtime() {
        assert!(
            serde_json::from_str::<Unit>(
                r#"{ "id": "app:a", "kind": "app", "drvPath": "/nix/store/x.drv" }"#
            )
            .is_err()
        );
    }
}
