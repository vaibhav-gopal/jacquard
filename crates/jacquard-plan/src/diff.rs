//! Plan diffing (DESIGN.md §13.3): affected units are exactly those whose
//! drvPath changed.
//!
//! tend: Jacquard / Libraries / Plan

use indexmap::IndexMap;

use crate::model::{Machine, Plan, Unit};

/// What happened to a machine between two plans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineStatus {
    /// Only in the new plan.
    Added,
    /// Only in the old plan.
    Removed,
    /// In both, with differences.
    Changed,
}

/// A changed machine-level field (platform, system, address, policy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaChange {
    /// The plan JSON field name.
    pub field: &'static str,
    /// Old value, rendered.
    pub from: String,
    /// New value, rendered.
    pub to: String,
}

/// How one unit changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitChangeKind {
    /// New unit.
    Added {
        /// Its drvPath.
        drv: Option<String>,
    },
    /// Unit no longer planned.
    Removed {
        /// Its old drvPath.
        drv: Option<String>,
    },
    /// Same id, different derivation (or kind).
    Changed {
        /// Old drvPath.
        from: Option<String>,
        /// New drvPath.
        to: Option<String>,
    },
}

/// One unit's change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitChange {
    /// Unit id.
    pub id: String,
    /// Unit kind (the new one, unless removed).
    pub kind: &'static str,
    /// Embedded units are reported but never affected.
    pub embedded: bool,
    /// What changed.
    pub change: UnitChangeKind,
}

impl UnitChange {
    /// Whether this change requires activating the unit.
    pub fn is_affected(&self) -> bool {
        !self.embedded && !matches!(self.change, UnitChangeKind::Removed { .. })
    }
}

/// Differences for one machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineDiff {
    /// Added, removed or changed.
    pub status: MachineStatus,
    /// Machine-level field changes (only for [`MachineStatus::Changed`]).
    pub meta: Vec<MetaChange>,
    /// Unit changes, in new-plan order followed by removals in old order.
    pub units: Vec<UnitChange>,
}

/// Differences between two plans; unchanged machines are omitted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanDiff {
    /// Machines that differ, in new-plan order followed by removals.
    pub machines: IndexMap<String, MachineDiff>,
}

impl PlanDiff {
    /// No differences at all.
    pub fn is_empty(&self) -> bool {
        self.machines.is_empty()
    }

    /// Per machine, the ids of units to (re)activate: added or changed,
    /// never embedded, never on removed machines. Machines with nothing to
    /// activate are omitted.
    pub fn affected_units(&self) -> IndexMap<String, Vec<String>> {
        self.machines
            .iter()
            .filter(|(_, d)| d.status != MachineStatus::Removed)
            .filter_map(|(name, d)| {
                let ids: Vec<String> = d
                    .units
                    .iter()
                    .filter(|u| u.is_affected())
                    .map(|u| u.id.clone())
                    .collect();
                (!ids.is_empty()).then(|| (name.clone(), ids))
            })
            .collect()
    }
}

/// Compare `old` (e.g. the current release) with `new`.
pub fn diff(old: &Plan, new: &Plan) -> PlanDiff {
    let mut machines = IndexMap::new();
    for (name, n) in &new.machines {
        let d = match old.machines.get(name) {
            None => MachineDiff {
                status: MachineStatus::Added,
                meta: vec![],
                units: n.units.iter().map(added).collect(),
            },
            Some(o) => {
                let d = diff_machine(o, n);
                if d.meta.is_empty() && d.units.is_empty() {
                    continue;
                }
                d
            }
        };
        machines.insert(name.clone(), d);
    }
    for (name, o) in &old.machines {
        if !new.machines.contains_key(name) {
            machines.insert(
                name.clone(),
                MachineDiff {
                    status: MachineStatus::Removed,
                    meta: vec![],
                    units: o.units.iter().map(removed).collect(),
                },
            );
        }
    }
    PlanDiff { machines }
}

fn added(u: &Unit) -> UnitChange {
    UnitChange {
        id: u.id.clone(),
        kind: u.kind(),
        embedded: u.is_embedded(),
        change: UnitChangeKind::Added {
            drv: u.drv_path.clone(),
        },
    }
}

fn removed(u: &Unit) -> UnitChange {
    UnitChange {
        id: u.id.clone(),
        kind: u.kind(),
        embedded: u.is_embedded(),
        change: UnitChangeKind::Removed {
            drv: u.drv_path.clone(),
        },
    }
}

fn diff_machine(o: &Machine, n: &Machine) -> MachineDiff {
    let mut meta = Vec::new();
    let mut field = |field: &'static str, from: String, to: String| {
        if from != to {
            meta.push(MetaChange { field, from, to });
        }
    };
    field("platform", o.platform.to_string(), n.platform.to_string());
    field("system", o.system.clone(), n.system.clone());
    field("address", o.address.clone(), n.address.clone());
    field(
        "policy",
        serde_json::to_string(&o.policy).unwrap_or_default(),
        serde_json::to_string(&n.policy).unwrap_or_default(),
    );

    let mut units = Vec::new();
    for nu in &n.units {
        match o.unit(&nu.id) {
            None => units.push(added(nu)),
            Some(ou) if ou.drv_path != nu.drv_path || ou.kind() != nu.kind() => {
                units.push(UnitChange {
                    id: nu.id.clone(),
                    kind: nu.kind(),
                    embedded: nu.is_embedded(),
                    change: UnitChangeKind::Changed {
                        from: ou.drv_path.clone(),
                        to: nu.drv_path.clone(),
                    },
                });
            }
            Some(_) => {}
        }
    }
    for ou in &o.units {
        if n.unit(&ou.id).is_none() {
            units.push(removed(ou));
        }
    }
    MachineDiff {
        status: MachineStatus::Changed,
        meta,
        units,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Platform, Policy, PolicyMode, Sources, UnitSpec};

    fn unit(id: &str, drv: &str) -> Unit {
        Unit {
            id: id.into(),
            drv_path: Some(format!("/nix/store/{drv}.drv")),
            attr: None,
            spec: if id == "system" {
                UnitSpec::Nixos { layered: false }
            } else {
                UnitSpec::Agent {}
            },
        }
    }

    fn embedded_home() -> Unit {
        Unit {
            id: "home".into(),
            drv_path: None,
            attr: None,
            spec: UnitSpec::HomeManager {
                user: None,
                embedded: true,
            },
        }
    }

    fn machine(units: Vec<Unit>) -> Machine {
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

    #[test]
    fn identical_plans_have_no_diff() {
        let p = plan(vec![("a", machine(vec![unit("system", "s1")]))]);
        let d = diff(&p, &p.clone());
        assert!(d.is_empty());
        assert!(d.affected_units().is_empty());
    }

    #[test]
    fn affected_units_are_added_and_changed() {
        let old = plan(vec![(
            "a",
            machine(vec![
                unit("system", "s1"),
                unit("agent", "g1"),
                unit("app:x", "x1"),
            ]),
        )]);
        let new = plan(vec![(
            "a",
            machine(vec![
                unit("system", "s2"),
                unit("agent", "g1"),
                unit("app:y", "y1"),
            ]),
        )]);
        let d = diff(&old, &new);
        let a = &d.machines["a"];
        assert_eq!(a.status, MachineStatus::Changed);
        assert_eq!(
            a.units.iter().map(|u| u.id.as_str()).collect::<Vec<_>>(),
            ["system", "app:y", "app:x"]
        );
        assert_eq!(
            a.units[0].change,
            UnitChangeKind::Changed {
                from: Some("/nix/store/s1.drv".into()),
                to: Some("/nix/store/s2.drv".into()),
            }
        );
        assert!(matches!(a.units[2].change, UnitChangeKind::Removed { .. }));
        assert_eq!(
            d.affected_units(),
            IndexMap::from([(
                "a".to_string(),
                vec!["system".to_string(), "app:y".to_string()]
            )])
        );
    }

    #[test]
    fn added_and_removed_machines() {
        let old = plan(vec![
            ("keep", machine(vec![unit("system", "k")])),
            ("gone", machine(vec![unit("system", "g")])),
        ]);
        let new = plan(vec![
            ("fresh", machine(vec![unit("system", "f"), embedded_home()])),
            ("keep", machine(vec![unit("system", "k")])),
        ]);
        let d = diff(&old, &new);
        assert_eq!(d.machines.keys().collect::<Vec<_>>(), ["fresh", "gone"]);
        assert_eq!(d.machines["fresh"].status, MachineStatus::Added);
        assert_eq!(d.machines["gone"].status, MachineStatus::Removed);
        // Embedded units show up in the diff but are never affected.
        assert_eq!(d.machines["fresh"].units.len(), 2);
        assert_eq!(
            d.affected_units(),
            IndexMap::from([("fresh".to_string(), vec!["system".to_string()])])
        );
    }

    #[test]
    fn metadata_changes_without_unit_changes() {
        let old = plan(vec![("a", machine(vec![unit("system", "s")]))]);
        let mut m = machine(vec![unit("system", "s")]);
        m.address = "a.tailnet.ts.net".into();
        m.policy.mode = PolicyMode::Approve;
        let new = plan(vec![("a", m)]);
        let d = diff(&old, &new);
        let a = &d.machines["a"];
        assert_eq!(
            a.meta.iter().map(|c| c.field).collect::<Vec<_>>(),
            ["address", "policy"]
        );
        assert!(a.units.is_empty());
        assert!(d.affected_units().is_empty());
    }

    #[test]
    fn kind_change_with_same_drv_is_a_change() {
        let old = plan(vec![("a", machine(vec![unit("agent", "z")]))]);
        let mut u = unit("agent", "z");
        u.spec = UnitSpec::Darwin {};
        let new = plan(vec![("a", machine(vec![u]))]);
        assert_eq!(diff(&old, &new).affected_units()["a"], ["agent"]);
    }

    #[test]
    fn embedded_change_is_not_affected() {
        let mut h1 = embedded_home();
        h1.drv_path = Some("/nix/store/h1.drv".into());
        let mut h2 = embedded_home();
        h2.drv_path = Some("/nix/store/h2.drv".into());
        let old = plan(vec![("a", machine(vec![unit("system", "s"), h1]))]);
        let new = plan(vec![("a", machine(vec![unit("system", "s"), h2]))]);
        let d = diff(&old, &new);
        assert_eq!(d.machines["a"].units.len(), 1);
        assert!(d.affected_units().is_empty());
    }
}
