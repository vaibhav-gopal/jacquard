//! Releases (DESIGN.md §13.1, §13.3–13.5): poll the machine source, and
//! when its locked revision moves, evaluate the layered plan, build the
//! affected units (drvPath diff against the previous release) and record
//! what every machine should run.
//!
//! Regression-only: a machine whose evaluation or build fails keeps its
//! previous desired state (and plan entry, so the next poll retries it);
//! the others proceed.

use indexmap::IndexMap;
use jacquard_activate::StorePath;
use jacquard_api::{DesiredUnit, MachineDesired};
use jacquard_nix::{MachineSource, Nix};
use jacquard_plan::{Machine, Plan, Policy, Sources, Unit, UnitSpec, diff};

use crate::Error;
use crate::store::Store;

/// Units an agent activates: system and standalone home-manager units.
fn deliverable(unit: &Unit) -> bool {
    matches!(
        unit.spec,
        UnitSpec::Nixos { .. } | UnitSpec::Darwin {} | UnitSpec::HomeManager { .. }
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
    build: &mut dyn FnMut(&str) -> Result<String, String>,
) -> Result<MachineDesired, String> {
    let mut units = Vec::new();
    for unit in machine.units.iter().filter(|u| deliverable(u)) {
        let old = previous
            .and_then(|p| p.units.iter().find(|d| d.unit.id == unit.id))
            .map(|d| d.path.clone());
        let path = match old {
            Some(p) if !affected.contains(&unit.id) => p,
            _ => {
                let drv = unit.drv_path.as_deref().unwrap_or_default();
                build(drv).map_err(|e| format!("building {} ({drv}): {e}", unit.id))?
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

/// Poll once: if the machine source's locked ref changed, create a release.
/// Returns the new release id.
pub fn poll_once(
    store: &mut Store,
    nix: &Nix,
    source: &MachineSource,
    flakeref: &str,
) -> Result<Option<i64>, Error> {
    let meta = nix
        .flake_metadata(flakeref)
        .map_err(|e| format!("nix flake metadata {flakeref}: {}", e.detail()))?;
    let locked = meta.locked_ref().unwrap_or(flakeref).to_owned();
    if store.latest_source()?.as_deref() == Some(locked.as_str()) {
        return Ok(None);
    }
    let eval = source
        .evaluate(&locked)
        .map_err(|e| format!("evaluating {locked}: {}", e.detail()))?;
    for (m, e) in &eval.failures {
        store.event("eval", "controller", m, "failed", e)?;
    }

    let latest = store.latest()?;
    let (prev_plan, prev) = latest.map_or_else(
        || (Plan::new(Sources::default()), IndexMap::new()),
        |l| (l.plan, l.machines),
    );
    let affected = diff(&prev_plan, &eval.plan).affected_units();

    let mut plan = eval.plan.clone();
    let mut machines = prev.clone();
    for (name, machine) in &eval.plan.machines {
        let ids = affected.get(name).map_or(&[][..], Vec::as_slice);
        let mut build = |drv: &str| -> Result<String, String> {
            let outs = nix
                .build(&[&format!("{drv}^out")])
                .map_err(|e| e.detail())?;
            let out = outs.into_iter().next().ok_or("nix build printed no path")?;
            StorePath::new(out.as_str()).map_err(|e| e.to_string())?;
            Ok(out)
        };
        match machine_desired(machine, ids, prev.get(name), &mut build) {
            Ok(d) => {
                machines.insert(name.clone(), d);
            }
            Err(e) => {
                store.event("build", "controller", name, "failed", &e)?;
                // Keep its previous entry so the next poll retries it.
                match prev_plan.machines.get(name) {
                    Some(old) => plan.machines.insert(name.clone(), old.clone()),
                    None => plan.machines.shift_remove(name),
                };
            }
        }
    }
    // Machines that failed to evaluate keep their previous plan entry too.
    for name in eval.failures.keys() {
        if let Some(old) = prev_plan.machines.get(name) {
            plan.machines.insert(name.clone(), old.clone());
        }
    }
    let id = store.create_release("poll", "controller", Some(&locked), &plan, &machines)?;
    Ok(Some(id))
}

/// A manual release of prebuilt system closures (`machine` → store path),
/// for bootstrap, recovery and tests: no evaluation, and every other
/// machine keeps its desired state. The paths must already be in the
/// controller's store (the cache serves it).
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
    store.create_release("manual", "cli", None, &plan, &machines)
}

/// Rollback of a release (DESIGN.md §14): a new release in which `machine`
/// (or every machine of `release`) runs what `release` had; the others
/// keep their newest desired state. The actor's decision approves it.
pub fn rollback(
    store: &mut Store,
    release: i64,
    machine: Option<&str>,
    actor: &str,
) -> Result<i64, Error> {
    let old_plan = store
        .release_plan(release)?
        .ok_or_else(|| format!("no release {release}"))?;
    let old = store.release_machines(release)?;
    let latest = store.latest()?.ok_or("no releases")?;
    let (mut plan, mut machines) = (latest.plan, latest.machines);
    let names: Vec<String> = match machine {
        Some(m) => vec![m.to_owned()],
        None => old.keys().cloned().collect(),
    };
    for name in names {
        let desired = old
            .get(&name)
            .cloned()
            .ok_or_else(|| format!("release {release} has nothing for {name}"))?;
        machines.insert(name.clone(), desired);
        match old_plan.machines.get(&name) {
            Some(p) => plan.machines.insert(name, p.clone()),
            None => plan.machines.shift_remove(&name),
        };
    }
    store.create_release("rollback", actor, None, &plan, &machines)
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
                { "id": "home", "kind": "home-manager", "embedded": true }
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
        assert_eq!(d.units.len(), 1, "embedded units are not delivered");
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
        assert_eq!(built, ["/nix/store/s1.drv", "/nix/store/s2.drv"]);
        let err = machine_desired(&machine("/nix/store/s3.drv"), &[], None, &mut |_| {
            Err("boom".into())
        })
        .unwrap_err();
        assert!(
            err.contains("building system") && err.contains("boom"),
            "{err}"
        );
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

        // Rolling `a` back to the first release leaves `b` alone.
        let r3 = rollback(&mut s, r2 - 1, Some("a"), "alice").unwrap();
        let latest = s.latest().unwrap().unwrap();
        assert_eq!(latest.id, r3);
        assert_eq!(latest.machines["a"].units[0].path, "/nix/store/a1");
        assert_eq!(latest.machines["b"].units[0].path, "/nix/store/b1");
        assert_eq!(s.release_info(r3).unwrap().unwrap().trigger, "rollback");
        assert!(rollback(&mut s, r2, Some("zzz"), "alice").is_err());
        assert!(rollback(&mut s, 99, None, "alice").is_err());
    }
}
