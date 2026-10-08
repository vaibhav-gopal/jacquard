//! Releases (DESIGN.md §13.3–13.5, §14): from an evaluated plan, build the
//! affected units (drvPath diff against the previous release) and record
//! what every machine should run.
//!
//! Regression-only: a machine whose evaluation or build fails keeps its
//! previous desired state (and plan entry); the others proceed. A machine
//! whose builder is unavailable waits the same way (a partial release).

use indexmap::IndexMap;
use jacquard_activate::StorePath;
use jacquard_api::{DesiredUnit, MachineDesired};
use jacquard_nix::SourceEval;
use jacquard_plan::{Machine, Plan, Policy, Runtime, Sources, Unit, UnitSpec, diff};

use crate::Error;
use crate::fleet::BuildError;
use crate::rollout::Gate;
use crate::store::{Latest, Store};

/// Units an agent activates: system, standalone home-manager and native
/// app units.
fn deliverable(unit: &Unit) -> bool {
    matches!(
        unit.spec,
        UnitSpec::Nixos { .. }
            | UnitSpec::Darwin {}
            | UnitSpec::HomeManager { .. }
            | UnitSpec::App {
                runtime: Runtime::Native,
                ..
            }
    ) && !unit.is_embedded()
        && unit.drv_path.is_some()
}

/// What `machine` should run: affected units (or ones without a previous
/// path) are built with `build` (drvPath → output path); the rest keep
/// their previous path.
pub fn machine_desired(
    machine: &Machine,
    affected: &[String],
    previous: Option<&MachineDesired>,
    build: &mut dyn FnMut(&str) -> Result<String, BuildError>,
) -> Result<MachineDesired, BuildError> {
    let mut units = Vec::new();
    for unit in machine.units.iter().filter(|u| deliverable(u)) {
        let old = previous
            .and_then(|p| p.units.iter().find(|d| d.unit.id == unit.id))
            .map(|d| d.path.clone());
        let path = match old {
            Some(p) if !affected.contains(&unit.id) => p,
            _ => {
                let drv = unit.drv_path.as_deref().unwrap_or_default();
                build(drv).map_err(|e| e.map(|m| format!("building {} ({drv}): {m}", unit.id)))?
            }
        };
        units.push(DesiredUnit {
            unit: unit.clone(),
            path,
        });
    }
    Ok(MachineDesired {
        policy: machine.policy.clone(),
        units,
    })
}

/// A plan turned into a release's content.
#[derive(Debug, Clone)]
pub struct Composed {
    /// The plan to record (failed machines keep their previous entry).
    pub plan: Plan,
    /// Every machine's desired state.
    pub machines: IndexMap<String, MachineDesired>,
    /// Machines that failed to evaluate: why.
    pub eval_failures: IndexMap<String, String>,
    /// Machines whose build failed: why.
    pub build_failures: IndexMap<String, String>,
    /// Machines whose builder is unavailable: they wait, the rest proceed.
    pub waiting: IndexMap<String, String>,
}

impl Composed {
    /// Evaluation and build failures together (what regression gating
    /// rechecks).
    pub fn failures(&self) -> IndexMap<String, String> {
        let mut all = self.eval_failures.clone();
        for (m, e) in &self.build_failures {
            all.insert(m.clone(), e.clone());
        }
        all
    }
}

/// Build what changed between `prev` and `eval`, keeping the previous
/// entry of every machine that failed (DESIGN.md §13.3–13.4).
pub fn compose(
    prev: Option<&Latest>,
    eval: SourceEval,
    build: &mut dyn FnMut(&str) -> Result<String, BuildError>,
) -> Composed {
    let (prev_plan, prev) = prev.map_or_else(
        || (Plan::new(Sources::default()), IndexMap::new()),
        |l| (l.plan.clone(), l.machines.clone()),
    );
    let affected = diff(&prev_plan, &eval.plan).affected_units();
    let mut plan = eval.plan.clone();
    let mut machines = prev.clone();
    let mut build_failures = IndexMap::new();
    let mut waiting = IndexMap::new();
    let keep_old = |plan: &mut Plan, name: &str| {
        match prev_plan.machines.get(name) {
            Some(old) => plan.machines.insert(name.to_owned(), old.clone()),
            None => plan.machines.shift_remove(name),
        };
    };
    for (name, machine) in &eval.plan.machines {
        let ids = affected.get(name).map_or(&[][..], Vec::as_slice);
        match machine_desired(machine, ids, prev.get(name), build) {
            Ok(d) => {
                machines.insert(name.clone(), d);
            }
            Err(BuildError::Failed(e)) => {
                build_failures.insert(name.clone(), e);
                keep_old(&mut plan, name);
            }
            Err(BuildError::Unavailable(e)) => {
                waiting.insert(name.clone(), e);
                keep_old(&mut plan, name);
            }
        }
    }
    for name in eval.failures.keys() {
        if let Some(old) = prev_plan.machines.get(name) {
            plan.machines.insert(name.clone(), old.clone());
        }
    }
    Composed {
        plan,
        machines,
        eval_failures: eval.failures,
        build_failures,
        waiting,
    }
}

/// Audit a composition's failures and waiting machines.
pub(crate) fn audit(store: &Store, actor: &str, composed: &Composed) -> Result<(), Error> {
    for (m, e) in &composed.eval_failures {
        store.event("eval", actor, m, "failed", e)?;
    }
    for (m, e) in &composed.build_failures {
        store.event("build", actor, m, "failed", e)?;
    }
    for (m, e) in &composed.waiting {
        store.event("build", actor, m, "waiting", e)?;
    }
    Ok(())
}

/// A manual release of prebuilt system closures (`machine` → store path),
/// for bootstrap, recovery and tests: no evaluation, every other machine
/// keeps its desired state, and it is released at once. The paths must
/// already be in the controller's store (the cache serves it).
pub fn manual_release(store: &mut Store, paths: &IndexMap<String, String>) -> Result<i64, Error> {
    let latest = store.latest()?;
    let (plan, mut machines) = latest.map_or_else(
        || (Plan::new(Sources::default()), IndexMap::new()),
        |l| (l.plan, l.machines),
    );
    for (machine, path) in paths {
        StorePath::new(path.as_str())?;
        let policy = machines
            .get(machine)
            .map_or_else(Policy::default, |d| d.policy.clone());
        machines.insert(
            machine.clone(),
            MachineDesired {
                policy,
                units: vec![DesiredUnit {
                    unit: Unit {
                        id: "system".into(),
                        drv_path: None,
                        attr: None,
                        spec: UnitSpec::Nixos { layered: true },
                    },
                    path: path.clone(),
                }],
            },
        );
    }
    store.create_release("manual", "cli", None, &plan, &machines, Gate::Immediate)
}

/// `jacquard rollback --release R` (DESIGN.md §14): a new release with
/// release `R`'s plan and desired state, gated like any other release.
pub fn rollback_release(store: &mut Store, id: i64, actor: &str) -> Result<i64, Error> {
    let Some(old) = store.release(id)? else {
        store.event(
            "rollback",
            actor,
            &id.to_string(),
            "refused",
            "no such release",
        )?;
        return Err(format!("no release {id}").into());
    };
    let source = old.plan.sources.machines.clone();
    let new = store.create_release(
        "rollback",
        actor,
        source.as_deref(),
        &old.plan,
        &old.machines,
        Gate::Policy,
    )?;
    store.event(
        "rollback",
        actor,
        &new.to_string(),
        "ok",
        &format!("release {new} restores release {id}"),
    )?;
    Ok(new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{desired, temp_db};

    fn machine(drv: &str) -> Machine {
        serde_json::from_value(serde_json::json!({
            "platform": "nixos", "system": "x86_64-linux", "address": "box",
            "units": [
                { "id": "system", "kind": "nixos", "drvPath": drv, "layered": true },
                { "id": "home", "kind": "home-manager", "embedded": true },
                { "id": "app:hello", "kind": "app", "runtime": "native", "drvPath": "/nix/store/h.drv" }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn builds_only_affected_units() {
        let mut built = Vec::new();
        let mut build = |drv: &str| {
            built.push(drv.to_owned());
            Ok(format!("{}-out", drv.trim_end_matches(".drv")))
        };
        // Nothing before: build.
        let d = machine_desired(&machine("/nix/store/s1.drv"), &[], None, &mut build).unwrap();
        let ids: Vec<&str> = d.units.iter().map(|u| u.unit.id.as_str()).collect();
        assert_eq!(
            ids,
            ["system", "app:hello"],
            "embedded units are not delivered"
        );
        assert_eq!(d.units[0].path, "/nix/store/s1-out");
        // Unaffected: reuse.
        let prev = desired("/nix/store/old");
        let d =
            machine_desired(&machine("/nix/store/s1.drv"), &[], Some(&prev), &mut build).unwrap();
        assert_eq!(d.units[0].path, "/nix/store/old");
        // Affected: rebuild.
        let d = machine_desired(
            &machine("/nix/store/s2.drv"),
            &["system".into()],
            Some(&prev),
            &mut build,
        )
        .unwrap();
        assert_eq!(d.units[0].path, "/nix/store/s2-out");
        assert_eq!(
            built,
            [
                "/nix/store/s1.drv",
                "/nix/store/h.drv",
                "/nix/store/h.drv",
                "/nix/store/s2.drv",
                "/nix/store/h.drv"
            ]
        );
        let err = machine_desired(&machine("/nix/store/s3.drv"), &[], None, &mut |_| {
            Err(BuildError::Failed("boom".into()))
        })
        .unwrap_err();
        match err {
            BuildError::Failed(e) => {
                assert!(e.contains("building system") && e.contains("boom"), "{e}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn compose_keeps_failed_and_waiting_machines() {
        let plan = |a: &str, b: &str, c: &str| {
            let mut p = Plan::new(Sources::default());
            for (name, drv) in [("a", a), ("b", b), ("c", c)] {
                p.machines.insert(name.into(), machine(drv));
            }
            p
        };
        let prev = Latest {
            id: 1,
            plan: plan(
                "/nix/store/a1.drv",
                "/nix/store/b1.drv",
                "/nix/store/c1.drv",
            ),
            machines: ["a", "b", "c"]
                .into_iter()
                .map(|m| (m.to_owned(), desired(&format!("/nix/store/{m}1"))))
                .collect(),
        };
        let mut eval_plan = plan(
            "/nix/store/a2.drv",
            "/nix/store/b2.drv",
            "/nix/store/c2.drv",
        );
        eval_plan.machines.shift_remove("c");
        let mut failures = IndexMap::new();
        failures.insert("c".to_owned(), "eval error".to_owned());
        let eval = SourceEval {
            plan: eval_plan,
            failures,
        };
        let composed = compose(Some(&prev), eval, &mut |drv| match drv {
            "/nix/store/a2.drv" => Ok("/nix/store/a2".into()),
            "/nix/store/b2.drv" => Err(BuildError::Unavailable("no aarch64 builder".into())),
            _ => Ok("/nix/store/h".into()),
        });
        assert_eq!(composed.machines["a"].units[0].path, "/nix/store/a2");
        // b waits for its builder, c failed to evaluate: both keep their entry.
        assert_eq!(composed.machines["b"], prev.machines["b"]);
        assert_eq!(composed.machines["c"], prev.machines["c"]);
        assert_eq!(composed.plan.machines["b"], prev.plan.machines["b"]);
        assert_eq!(composed.plan.machines["c"], prev.plan.machines["c"]);
        assert!(composed.waiting["b"].contains("no aarch64 builder"));
        assert_eq!(composed.failures().keys().collect::<Vec<_>>(), ["c"]);
    }

    #[test]
    fn manual_releases_carry_other_machines_forward() {
        let db = temp_db("manual");
        let mut s = Store::open(&db).unwrap();
        let mut a = IndexMap::new();
        a.insert("a".to_owned(), "/nix/store/a1".to_owned());
        a.insert("b".to_owned(), "/nix/store/b1".to_owned());
        manual_release(&mut s, &a).unwrap();
        let mut b = IndexMap::new();
        b.insert("a".to_owned(), "/nix/store/a2".to_owned());
        let r2 = manual_release(&mut s, &b).unwrap();
        let latest = s.latest().unwrap().unwrap();
        assert_eq!(latest.id, r2);
        assert_eq!(latest.machines["a"].units[0].path, "/nix/store/a2");
        assert_eq!(latest.machines["b"].units[0].path, "/nix/store/b1");
        let mut bad = IndexMap::new();
        bad.insert("a".to_owned(), "/etc/passwd".to_owned());
        assert!(manual_release(&mut s, &bad).is_err());
    }

    #[test]
    fn release_rollback_marks_an_older_release_desired() {
        let mut s = Store::open(&temp_db("rollback-release")).unwrap();
        let mut a = IndexMap::new();
        a.insert("a".to_owned(), "/nix/store/a1".to_owned());
        let r1 = manual_release(&mut s, &a).unwrap();
        a.insert("a".to_owned(), "/nix/store/a2".to_owned());
        manual_release(&mut s, &a).unwrap();
        let r3 = rollback_release(&mut s, r1, "cli").unwrap();
        let d = s.desired("a", None).unwrap().unwrap();
        assert_eq!(
            (d.release, d.desired.units[0].path.as_str()),
            (r3, "/nix/store/a1")
        );
        assert!(rollback_release(&mut s, 99, "cli").is_err());
        let events = s.status().unwrap().events;
        assert!(
            events
                .iter()
                .any(|e| e.kind == "rollback" && e.outcome == "ok")
        );
        assert!(
            events
                .iter()
                .any(|e| e.kind == "rollback" && e.outcome == "refused")
        );
    }
}
