//! Plan invariants that the serde model alone can't express.
//!
//! tend: Jacquard / Libraries / Plan

use std::fmt;

use indexmap::IndexSet;

use crate::model::{Machine, Plan, Platform, SCHEMA_VERSION, Unit, UnitSpec};

/// One violated invariant.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValidationError {
    /// The plan uses a schema version this build doesn't understand.
    #[error("unsupported plan schema {found} (expected {SCHEMA_VERSION})")]
    Schema {
        /// The version found.
        found: u32,
    },
    /// A machine field is empty or malformed.
    #[error("{machine}: {message}")]
    Machine {
        /// Machine name.
        machine: String,
        /// What's wrong.
        message: String,
    },
    /// The machine's `system` doesn't fit its platform.
    #[error("{machine}: platform {platform} can't run system {system}")]
    PlatformSystem {
        /// Machine name.
        machine: String,
        /// Its platform.
        platform: Platform,
        /// Its system double.
        system: String,
    },
    /// Two units on one machine share an id.
    #[error("{machine}: duplicate unit id {unit:?}")]
    DuplicateUnit {
        /// Machine name.
        machine: String,
        /// The repeated id.
        unit: String,
    },
    /// A unit violates a per-unit rule.
    #[error("{machine}:{unit}: {message}")]
    Unit {
        /// Machine name.
        machine: String,
        /// Unit id.
        unit: String,
        /// What's wrong.
        message: String,
    },
}

impl ValidationError {
    /// The machine the problem is on (`None` for plan-level problems).
    pub fn machine(&self) -> Option<&str> {
        match self {
            Self::Schema { .. } => None,
            Self::Machine { machine, .. }
            | Self::PlatformSystem { machine, .. }
            | Self::DuplicateUnit { machine, .. }
            | Self::Unit { machine, .. } => Some(machine),
        }
    }
}

/// Every invariant a plan violates, in plan order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationErrors(pub Vec<ValidationError>);

impl fmt::Display for ValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid plan ({} problem(s))", self.0.len())?;
        for e in &self.0 {
            write!(f, "\n  - {e}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ValidationErrors {}

impl Plan {
    /// Check every invariant, collecting all violations.
    pub fn validate(&self) -> Result<(), ValidationErrors> {
        let mut errors = Vec::new();
        if self.schema != SCHEMA_VERSION {
            errors.push(ValidationError::Schema { found: self.schema });
        }
        for (name, machine) in &self.machines {
            validate_machine(name, machine, &mut errors);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ValidationErrors(errors))
        }
    }
}

fn validate_machine(name: &str, m: &Machine, errors: &mut Vec<ValidationError>) {
    let machine_err = |message: String| ValidationError::Machine {
        machine: name.to_owned(),
        message,
    };
    if name.is_empty() {
        errors.push(machine_err("machine name is empty".into()));
    }
    if m.address.trim().is_empty() {
        errors.push(machine_err("address is empty".into()));
    }
    match system_os(&m.system) {
        None => errors.push(machine_err(format!(
            "system {:?} is not of the form <arch>-linux or <arch>-darwin",
            m.system
        ))),
        Some(os) => {
            let ok = match m.platform {
                Platform::Nixos | Platform::NixosWsl => os == "linux",
                Platform::Darwin => os == "darwin",
                Platform::Standalone => true,
            };
            if !ok {
                errors.push(ValidationError::PlatformSystem {
                    machine: name.to_owned(),
                    platform: m.platform,
                    system: m.system.clone(),
                });
            }
        }
    }
    if m.policy.connectivity_timeout == 0 {
        errors.push(machine_err("policy.connectivityTimeout must be > 0".into()));
    }

    let mut seen = IndexSet::new();
    for unit in &m.units {
        if !seen.insert(unit.id.as_str()) {
            errors.push(ValidationError::DuplicateUnit {
                machine: name.to_owned(),
                unit: unit.id.clone(),
            });
        }
    }
    let has_system = m.unit("system").is_some();
    for unit in &m.units {
        for message in unit_problems(m, unit, has_system) {
            errors.push(ValidationError::Unit {
                machine: name.to_owned(),
                unit: unit.id.clone(),
                message,
            });
        }
    }
}

/// `x86_64-linux` → `linux`; `None` unless the double is `<arch>-{linux,darwin}`.
fn system_os(system: &str) -> Option<&str> {
    let (arch, os) = system.split_once('-')?;
    (!arch.is_empty() && (os == "linux" || os == "darwin")).then_some(os)
}

/// The kind an id implies, or `None` for an id outside the known scheme.
fn expected_kind(id: &str) -> Option<&'static str> {
    match id {
        "system" => None, // nixos or darwin; checked against the platform instead
        "home" => Some("home-manager"),
        "agent" => Some("agent"),
        _ => {
            if id.strip_prefix("home:").is_some_and(|u| !u.is_empty()) {
                Some("home-manager")
            } else if id.strip_prefix("app:").is_some_and(|a| !a.is_empty()) {
                Some("app")
            } else {
                Some("")
            }
        }
    }
}

fn unit_problems(m: &Machine, unit: &Unit, has_system: bool) -> Vec<String> {
    let mut problems = Vec::new();
    let kind = unit.kind();

    match expected_kind(&unit.id) {
        Some("") => problems.push(format!(
            "unknown unit id {:?} (expected system, home, home:<user>, agent or app:<name>)",
            unit.id
        )),
        Some(expected) if expected != kind => {
            problems.push(format!(
                "unit id {:?} must have kind {expected}, not {kind}",
                unit.id
            ));
        }
        Some(_) => {}
        None => {
            if !matches!(unit.spec, UnitSpec::Nixos { .. } | UnitSpec::Darwin {}) {
                problems.push(format!(
                    "the system unit must be nixos or darwin, not {kind}"
                ));
            }
        }
    }

    match (&unit.spec, m.platform) {
        (UnitSpec::Nixos { .. }, Platform::Nixos | Platform::NixosWsl)
        | (UnitSpec::Darwin {}, Platform::Darwin) => {}
        (UnitSpec::Nixos { .. } | UnitSpec::Darwin {}, platform) => {
            problems.push(format!("a {kind} unit can't run on platform {platform}"));
        }
        (UnitSpec::App { runtime, .. }, Platform::Darwin | Platform::Standalone)
            if runtime.is_containerized() && m.system.ends_with("-darwin") =>
        {
            problems.push(format!(
                "runtime {} isn't available on macOS",
                runtime.as_str()
            ));
        }
        _ => {}
    }

    if unit.is_embedded() {
        if !has_system {
            problems.push("embedded units need a system unit on the same machine".into());
        }
    } else if unit.drv_path.is_none() {
        problems.push("drvPath is required".into());
    }
    if let Some(drv) = &unit.drv_path {
        if !(drv.starts_with("/nix/store/") && drv.ends_with(".drv")) {
            problems.push(format!("drvPath {drv:?} is not a /nix/store/….drv path"));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Policy, Runtime, Sources};

    fn unit(id: &str, spec: UnitSpec) -> Unit {
        Unit {
            id: id.into(),
            drv_path: Some(format!("/nix/store/0000-{}.drv", id.replace(':', "-"))),
            attr: None,
            spec,
        }
    }

    fn nixos(units: Vec<Unit>) -> Machine {
        Machine {
            platform: Platform::Nixos,
            system: "x86_64-linux".into(),
            address: "box".into(),
            units,
            policy: Policy::default(),
        }
    }

    fn plan(machines: Vec<(&str, Machine)>) -> Plan {
        let mut p = Plan::new(Sources::default());
        for (n, m) in machines {
            p.machines.insert(n.into(), m);
        }
        p
    }

    fn errors(p: &Plan) -> Vec<String> {
        match p.validate() {
            Ok(()) => vec![],
            Err(e) => e.0.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn design_example_is_valid() {
        let p = Plan::from_json(crate::model::tests::DESIGN_EXAMPLE).unwrap();
        assert_eq!(errors(&p), Vec::<String>::new());
    }

    #[test]
    fn duplicate_unit_ids() {
        let p = plan(vec![(
            "box",
            nixos(vec![
                unit("system", UnitSpec::Nixos { layered: false }),
                unit("system", UnitSpec::Nixos { layered: false }),
            ]),
        )]);
        assert_eq!(errors(&p), ["box: duplicate unit id \"system\""]);
    }

    #[test]
    fn same_unit_id_on_two_machines_is_fine() {
        let sys = || unit("system", UnitSpec::Nixos { layered: false });
        let p = plan(vec![("a", nixos(vec![sys()])), ("b", nixos(vec![sys()]))]);
        assert!(p.validate().is_ok());
    }

    #[test]
    fn platform_system_compatibility() {
        let mut darwin_on_linux = nixos(vec![]);
        darwin_on_linux.platform = Platform::Darwin;
        let mut nixos_on_darwin = nixos(vec![]);
        nixos_on_darwin.system = "aarch64-darwin".into();
        let mut wsl_on_darwin = nixos(vec![]);
        wsl_on_darwin.platform = Platform::NixosWsl;
        wsl_on_darwin.system = "x86_64-darwin".into();
        let mut standalone_mac = nixos(vec![]);
        standalone_mac.platform = Platform::Standalone;
        standalone_mac.system = "aarch64-darwin".into();
        let mut garbage = nixos(vec![]);
        garbage.system = "linux".into();

        let p = plan(vec![
            ("d", darwin_on_linux),
            ("n", nixos_on_darwin),
            ("w", wsl_on_darwin),
            ("s", standalone_mac),
            ("g", garbage),
        ]);
        assert_eq!(
            errors(&p),
            [
                "d: platform darwin can't run system x86_64-linux",
                "n: platform nixos can't run system aarch64-darwin",
                "w: platform nixos-wsl can't run system x86_64-darwin",
                "g: system \"linux\" is not of the form <arch>-linux or <arch>-darwin",
            ]
        );
    }

    #[test]
    fn unit_kind_must_match_platform_and_id() {
        let mut mac = nixos(vec![
            unit("system", UnitSpec::Nixos { layered: false }),
            unit("agent", UnitSpec::Darwin {}),
            unit("frobnicate", UnitSpec::Agent {}),
            unit("app:", UnitSpec::Agent {}),
        ]);
        mac.platform = Platform::Darwin;
        mac.system = "aarch64-darwin".into();
        let p = plan(vec![("mac", mac)]);
        assert_eq!(
            errors(&p),
            [
                "mac:system: a nixos unit can't run on platform darwin",
                "mac:agent: unit id \"agent\" must have kind agent, not darwin",
                "mac:frobnicate: unknown unit id \"frobnicate\" (expected system, home, home:<user>, agent or app:<name>)",
                "mac:app:: unknown unit id \"app:\" (expected system, home, home:<user>, agent or app:<name>)",
            ]
        );
    }

    #[test]
    fn standalone_has_no_system_unit() {
        let mut m = nixos(vec![unit("system", UnitSpec::Nixos { layered: false })]);
        m.platform = Platform::Standalone;
        let p = plan(vec![("pi", m)]);
        assert_eq!(
            errors(&p),
            ["pi:system: a nixos unit can't run on platform standalone"]
        );
    }

    #[test]
    fn system_unit_must_be_a_system_kind() {
        let p = plan(vec![(
            "box",
            nixos(vec![unit("system", UnitSpec::Agent {})]),
        )]);
        assert_eq!(
            errors(&p),
            ["box:system: the system unit must be nixos or darwin, not agent"]
        );
    }

    #[test]
    fn drv_path_rules() {
        let mut no_drv = unit("system", UnitSpec::Nixos { layered: false });
        no_drv.drv_path = None;
        let mut bad_drv = unit("agent", UnitSpec::Agent {});
        bad_drv.drv_path = Some("/tmp/agent".into());
        let p = plan(vec![("box", nixos(vec![no_drv, bad_drv]))]);
        assert_eq!(
            errors(&p),
            [
                "box:system: drvPath is required",
                "box:agent: drvPath \"/tmp/agent\" is not a /nix/store/….drv path",
            ]
        );
    }

    #[test]
    fn embedded_home_needs_system_but_not_drv() {
        let mut home = unit(
            "home",
            UnitSpec::HomeManager {
                user: None,
                embedded: true,
            },
        );
        home.drv_path = None;
        let ok = plan(vec![(
            "box",
            nixos(vec![
                unit("system", UnitSpec::Nixos { layered: false }),
                home.clone(),
            ]),
        )]);
        assert!(ok.validate().is_ok());

        let mut standalone = nixos(vec![home]);
        standalone.platform = Platform::Standalone;
        let bad = plan(vec![("pi", standalone)]);
        assert_eq!(
            errors(&bad),
            ["pi:home: embedded units need a system unit on the same machine"]
        );
    }

    #[test]
    fn standalone_home_units() {
        let mut m = nixos(vec![
            unit(
                "home",
                UnitSpec::HomeManager {
                    user: Some("vg".into()),
                    embedded: false,
                },
            ),
            unit(
                "home:root",
                UnitSpec::HomeManager {
                    user: Some("root".into()),
                    embedded: false,
                },
            ),
        ]);
        m.platform = Platform::Standalone;
        assert!(plan(vec![("pi", m)]).validate().is_ok());
    }

    #[test]
    fn no_containers_on_macos() {
        let app = |runtime| {
            unit(
                "app:a",
                UnitSpec::App {
                    runtime,
                    health: vec![],
                    routes: vec![],
                },
            )
        };
        let mut mac = nixos(vec![app(Runtime::Container)]);
        mac.platform = Platform::Darwin;
        mac.system = "aarch64-darwin".into();
        let mut mac_native = mac.clone();
        mac_native.units = vec![app(Runtime::Native)];
        let linux = nixos(vec![app(Runtime::Compose)]);
        let p = plan(vec![("mac", mac), ("mac2", mac_native), ("linux", linux)]);
        assert_eq!(
            errors(&p),
            ["mac:app:a: runtime container isn't available on macOS"]
        );
    }

    #[test]
    fn schema_and_empty_fields() {
        let mut m = nixos(vec![]);
        m.address = " ".into();
        m.policy.connectivity_timeout = 0;
        let mut p = plan(vec![("box", m)]);
        p.schema = 1;
        assert_eq!(
            errors(&p),
            [
                "unsupported plan schema 1 (expected 2)",
                "box: address is empty",
                "box: policy.connectivityTimeout must be > 0",
            ]
        );
        let shown = p.validate().unwrap_err().to_string();
        assert!(shown.starts_with("invalid plan (3 problem(s))\n  - unsupported"));
    }
}
