//! Releases (DESIGN.md §13.3–13.5, §14): from an evaluated plan, build the
//! affected units (drvPath diff against the previous release) and record
//! what every machine should run.
//!
//! Regression-only: a machine whose evaluation or build fails keeps its
//! previous desired state (and plan entry); the others proceed. A machine
//! whose builder is unavailable waits the same way (a partial release).
//!
//! tend: Jacquard / Daemons / Controller / Releases

use indexmap::IndexMap;
use jacquard_activate::StorePath;
use jacquard_api::{DesiredUnit, MachineDesired, UnitOutcome};
use jacquard_nix::SourceEval;
use jacquard_plan::{Machine, Plan, Policy, Runtime, Sources, Unit, UnitSpec, diff};

use crate::Error;
use crate::fleet::BuildError;
use crate::rollout::Gate;
use crate::store::{Latest, Store};

/// Activation order on the agent (§13.6): agent, system, home, apps.
fn rank(unit: &Unit) -> u8 {
    match unit.spec {
        UnitSpec::Agent {} => 0,
        UnitSpec::Nixos { .. } | UnitSpec::Darwin {} => 1,
        UnitSpec::HomeManager { .. } => 2,
        UnitSpec::App { .. } => 3,
    }
}

/// Units an agent activates: everything built, except embedded homes.
fn deliverable(unit: &Unit) -> bool {
    !unit.is_embedded() && unit.drv_path.is_some()
}

/// What `machine` should run: affected units (or ones without a previous
/// path) are built with `build` (drvPath → output path); the rest keep
/// their previous path. Units are in activation order.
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
    units.sort_by_key(|d| rank(&d.unit));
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
/// entry of every machine that failed (DESIGN.md §13.3–13.4). `build`
/// takes the machine's system and a drvPath.
pub fn compose(
    prev: Option<&Latest>,
    eval: SourceEval,
    build: &mut dyn FnMut(&str, &str) -> Result<String, BuildError>,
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
        let mut build = |drv: &str| build(&machine.system, drv);
        match machine_desired(machine, ids, prev.get(name), &mut build) {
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

/// One entry of a manual release: `machine[:unit]=path`, `unit` defaulting
/// to `system` (`agent`, `app:<name>` also work).
pub fn parse_manual(entry: &str) -> Result<(String, String, String), String> {
    let (target, path) = entry
        .split_once('=')
        .ok_or_else(|| format!("expected machine[:unit]=path, got {entry:?}"))?;
    let (machine, unit) = target.split_once(':').unwrap_or((target, "system"));
    if machine.is_empty() || unit.is_empty() {
        return Err(format!("expected machine[:unit]=path, got {entry:?}"));
    }
    Ok((machine.to_owned(), unit.to_owned(), path.to_owned()))
}

fn manual_unit(id: &str) -> Result<Unit, Error> {
    let spec = match id {
        "system" => UnitSpec::Nixos { layered: true },
        "agent" => UnitSpec::Agent {},
        app if app.strip_prefix("app:").is_some_and(|n| !n.is_empty()) => UnitSpec::App {
            runtime: Runtime::Native,
            health: Vec::new(),
            routes: Vec::new(),
        },
        other => {
            return Err(
                format!("manual releases take system, agent or app:<name>, not {other}").into(),
            );
        }
    };
    Ok(Unit {
        id: id.to_owned(),
        drv_path: None,
        attr: None,
        spec,
    })
}

/// A manual release of prebuilt closures (`(machine, unit, path)`), for
/// bootstrap, recovery and tests: no evaluation, and it is released at
/// once. Each named unit replaces (or joins) that machine's desired units;
/// everything else is carried forward, a path a machine failed on included
/// ([`warn_carried_failures`] says so). The paths must already be in the
/// controller's store (the cache serves it).
pub fn manual_release(
    store: &mut Store,
    entries: &[(String, String, String)],
) -> Result<i64, Error> {
    let latest = store.latest()?;
    let (plan, mut machines) = latest.map_or_else(
        || (Plan::new(Sources::default()), IndexMap::new()),
        |l| (l.plan, l.machines),
    );
    for (machine, id, path) in entries {
        StorePath::new(path.as_str())?;
        let unit = manual_unit(id)?;
        let entry = machines
            .entry(machine.clone())
            .or_insert_with(|| MachineDesired {
                policy: Policy::default(),
                units: Vec::new(),
            });
        entry.units.retain(|d| d.unit.id != *id);
        entry.units.push(DesiredUnit {
            unit,
            path: path.clone(),
        });
        entry.units.sort_by_key(|d| rank(&d.unit));
    }
    store.create_release("manual", "cli", None, &plan, &machines, Gate::Immediate)
}

/// What release `id` keeps on a path its machine last reported rolled back,
/// failed or skipped, one line each, each also recorded as a `release`
/// event (outcome `warning`) by `actor`. A release, manual or the
/// pipeline's, carries forward every unit it doesn't name (or doesn't
/// rebuild), failed paths included; the agent skips a path that failed
/// before, so that machine reads unhealthy on every release until a newer
/// path or a `jacquard rollback` arrives (DESIGN.md §13.7). This only says
/// so: what the release holds doesn't change.
pub fn warn_carried_failures(store: &Store, id: i64, actor: &str) -> Result<Vec<String>, Error> {
    let Some(release) = store.release(id)? else {
        return Ok(Vec::new());
    };
    let reports = store.reports()?;
    let mut lines = Vec::new();
    for (machine, desired) in &release.machines {
        let Some((_, report)) = reports.get(machine) else {
            continue;
        };
        for unit in &desired.units {
            let Some(failed) = report.units.iter().find(|u| {
                u.id == unit.unit.id
                    && u.path == unit.path
                    && matches!(
                        u.outcome,
                        UnitOutcome::RolledBack | UnitOutcome::Failed | UnitOutcome::Skipped
                    )
            }) else {
                continue;
            };
            let outcome = failed.outcome.as_wire();
            lines.push(format!(
                "release {id} keeps {machine}'s {} on {}, which {machine} last reported {outcome} \
                 (release {}); its agent skips a path that failed, so {machine} reads unhealthy \
                 until a newer path arrives or `jacquard rollback --release <a release it ran \
                 healthy> --machine {machine}`",
                unit.unit.id, unit.path, report.release
            ));
        }
    }
    for line in &lines {
        store.event("release", actor, &id.to_string(), "warning", line)?;
    }
    Ok(lines)
}

/// Rollback of a release (DESIGN.md §14), `jacquard rollback --release R
/// [--machine M]`: a new release in which `machine` (or every machine of
/// release `R`) runs what `R` had, while the others keep their newest
/// desired state. It is gated like any release (waves for `auto`
/// machines); the rollback is `actor`'s decision, so the `approve` and
/// `manual` machines it names are approved by them. It records no source,
/// so the pipeline doesn't take it for a moved source.
pub fn rollback_release(
    store: &mut Store,
    id: i64,
    machine: Option<&str>,
    actor: &str,
) -> Result<i64, Error> {
    let refuse = |store: &Store, why: String| -> Result<i64, Error> {
        store.event("rollback", actor, &id.to_string(), "refused", &why)?;
        Err(why.into())
    };
    let Some(old) = store.release(id)? else {
        return refuse(store, format!("no release {id}"));
    };
    let Some(latest) = store.latest()? else {
        return refuse(store, "no releases".into());
    };
    let (mut plan, mut machines) = (latest.plan, latest.machines);
    let names: Vec<String> = match machine {
        Some(m) => vec![m.to_owned()],
        None => old.machines.keys().cloned().collect(),
    };
    for name in &names {
        let Some(desired) = old.machines.get(name) else {
            return refuse(store, format!("release {id} has nothing for {name}"));
        };
        machines.insert(name.clone(), desired.clone());
        match old.plan.machines.get(name) {
            Some(p) => plan.machines.insert(name.clone(), p.clone()),
            None => plan.machines.shift_remove(name),
        };
    }
    let new = store.create_release("rollback", actor, None, &plan, &machines, Gate::Policy)?;
    let pending: Vec<String> = store
        .pending(new)?
        .into_iter()
        .filter(|m| names.contains(m))
        .collect();
    if !pending.is_empty() {
        store.approve(new, &pending, actor)?;
    }
    store.event(
        "rollback",
        actor,
        &new.to_string(),
        "ok",
        &format!(
            "release {new} puts {} back on release {id}",
            machine.unwrap_or("every machine")
        ),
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
        let composed = compose(Some(&prev), eval, &mut |_, drv| match drv {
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
    fn delivers_apps_and_agents_in_activation_order() {
        let m: Machine = serde_json::from_value(serde_json::json!({
            "platform": "darwin", "system": "aarch64-darwin", "address": "mac",
            "units": [
                { "id": "system", "kind": "darwin", "drvPath": "/nix/store/s.drv" },
                { "id": "app:b", "kind": "app", "runtime": "native", "drvPath": "/nix/store/b.drv" },
                { "id": "agent", "kind": "agent", "drvPath": "/nix/store/j.drv" }
            ]
        }))
        .unwrap();
        let d = machine_desired(&m, &[], None, &mut |drv| Ok(drv.replace(".drv", ""))).unwrap();
        let ids: Vec<&str> = d.units.iter().map(|u| u.unit.id.as_str()).collect();
        assert_eq!(ids, ["agent", "system", "app:b"]);
    }

    #[test]
    fn compose_builds_with_the_machine_system() {
        let mut p = Plan::new(Sources::default());
        let mut pi = machine("/nix/store/p.drv");
        pi.system = "aarch64-linux".into();
        p.machines.insert("pi".into(), pi);
        p.machines.insert("box".into(), machine("/nix/store/b.drv"));
        let eval = SourceEval {
            plan: p,
            failures: IndexMap::new(),
        };
        let mut seen = Vec::new();
        compose(None, eval, &mut |system, drv| {
            seen.push((system.to_owned(), drv.to_owned()));
            Ok(drv.replace(".drv", ""))
        });
        assert!(seen.contains(&("aarch64-linux".into(), "/nix/store/p.drv".into())));
        assert!(seen.contains(&("x86_64-linux".into(), "/nix/store/b.drv".into())));
    }

    #[test]
    fn manual_releases_carry_other_machines_and_units_forward() {
        let db = temp_db("manual");
        let mut s = Store::open(&db).unwrap();
        let e = |x: &str| parse_manual(x).unwrap();
        manual_release(&mut s, &[e("a=/nix/store/a1"), e("b=/nix/store/b1")]).unwrap();
        let r2 = manual_release(
            &mut s,
            &[e("a=/nix/store/a2"), e("a:app:hello=/nix/store/h1")],
        )
        .unwrap();
        let latest = s.latest().unwrap().unwrap();
        assert_eq!(latest.id, r2);
        let a: Vec<(&str, &str)> = latest.machines["a"]
            .units
            .iter()
            .map(|d| (d.unit.id.as_str(), d.path.as_str()))
            .collect();
        assert_eq!(
            a,
            [("system", "/nix/store/a2"), ("app:hello", "/nix/store/h1")]
        );
        assert_eq!(latest.machines["b"].units[0].path, "/nix/store/b1");
        assert_eq!(latest.machines["a"].units[1].unit.kind(), "app");
        // An app-only release keeps the last released system path, even one
        // a machine's guard rolled back (the pull-deploy VM test names the
        // running system beside the app for that reason).
        manual_release(&mut s, &[e("a:app:hello=/nix/store/h2")]).unwrap();
        let a = &s.latest().unwrap().unwrap().machines["a"].units;
        assert_eq!(
            a.iter()
                .map(|d| (d.unit.id.as_str(), d.path.as_str()))
                .collect::<Vec<_>>(),
            [("system", "/nix/store/a2"), ("app:hello", "/nix/store/h2")]
        );
        assert!(manual_release(&mut s, &[e("a=/etc/passwd")]).is_err());
        assert!(manual_release(&mut s, &[e("a:home=/nix/store/h")]).is_err());
        assert!(parse_manual("a").is_err());
        assert!(parse_manual(":x=/nix/store/a").is_err());
        assert_eq!(e("a:agent=/nix/store/j").1, "agent");
    }

    #[test]
    fn a_release_that_keeps_a_failed_path_warns() {
        use jacquard_api::{Report, UnitReport};
        let mut s = Store::open(&temp_db("carried-failure")).unwrap();
        let e = |x: &str| parse_manual(x).unwrap();
        let r1 = manual_release(&mut s, &[e("a=/nix/store/a1"), e("b=/nix/store/b1")]).unwrap();
        // a's guard rolled its system back; b took its system.
        let report = |machine: &str, path: &str, outcome| Report {
            machine: machine.into(),
            release: r1,
            healthy: outcome == UnitOutcome::Activated,
            generation: None,
            units: vec![UnitReport {
                id: "system".into(),
                path: path.into(),
                outcome,
                detail: String::new(),
            }],
            log: String::new(),
        };
        s.record_report(&report("a", "/nix/store/a1", UnitOutcome::RolledBack))
            .unwrap();
        s.record_report(&report("b", "/nix/store/b1", UnitOutcome::Activated))
            .unwrap();
        // An app-only release carries a's system forward: one warning, for
        // a, pointing at a rollback; what the release holds is unchanged.
        let r2 = manual_release(&mut s, &[e("a:app:hello=/nix/store/h1")]).unwrap();
        let lines = warn_carried_failures(&s, r2, "cli").unwrap();
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(
            lines[0].starts_with(&format!(
                "release {r2} keeps a's system on /nix/store/a1, which a last reported rolled-back (release {r1})"
            )) && lines[0].contains("jacquard rollback --release")
                && lines[0].contains("--machine a`"),
            "{}",
            lines[0]
        );
        assert_eq!(
            s.latest().unwrap().unwrap().machines["a"].units[0].path,
            "/nix/store/a1"
        );
        assert!(
            s.status()
                .unwrap()
                .events
                .iter()
                .any(|ev| ev.kind == "release"
                    && ev.outcome == "warning"
                    && ev.target == r2.to_string()
                    && ev.actor == "cli")
        );
        // Failed and skipped count too; a newer path clears it.
        for outcome in [UnitOutcome::Failed, UnitOutcome::Skipped] {
            s.record_report(&report("a", "/nix/store/a1", outcome))
                .unwrap();
            let r = manual_release(&mut s, &[e("b=/nix/store/b2")]).unwrap();
            let lines = warn_carried_failures(&s, r, "cli").unwrap();
            assert!(
                lines.len() == 1 && lines[0].contains(outcome.as_wire()),
                "{lines:#?}"
            );
        }
        let r = manual_release(&mut s, &[e("a=/nix/store/a2")]).unwrap();
        assert!(warn_carried_failures(&s, r, "cli").unwrap().is_empty());
    }

    #[test]
    fn release_rollback_marks_an_older_release_desired() {
        let mut s = Store::open(&temp_db("rollback-release")).unwrap();
        let e = |x: &str| parse_manual(x).unwrap();
        let r1 = manual_release(&mut s, &[e("a=/nix/store/a1")]).unwrap();
        manual_release(&mut s, &[e("a=/nix/store/a2")]).unwrap();
        let r3 = rollback_release(&mut s, r1, None, "cli").unwrap();
        let d = s.desired("a", None).unwrap().unwrap();
        assert_eq!(
            (d.release, d.desired.units[0].path.as_str()),
            (r3, "/nix/store/a1")
        );
        assert!(rollback_release(&mut s, 99, None, "cli").is_err());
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
        // A rollback records no source, so polling doesn't re-release.
        assert_eq!(s.release_info(r3).unwrap().unwrap().source, None);
    }

    #[test]
    fn rolling_one_machine_back_leaves_the_others() {
        let mut s = Store::open(&temp_db("rollback-machine")).unwrap();
        let e = |x: &str| parse_manual(x).unwrap();
        let r1 = manual_release(&mut s, &[e("a=/nix/store/a1"), e("b=/nix/store/b1")]).unwrap();
        manual_release(&mut s, &[e("a=/nix/store/a2"), e("b=/nix/store/b2")]).unwrap();
        let r3 = rollback_release(&mut s, r1, Some("a"), "alice").unwrap();
        let latest = s.latest().unwrap().unwrap();
        assert_eq!(latest.id, r3);
        assert_eq!(latest.machines["a"].units[0].path, "/nix/store/a1");
        assert_eq!(latest.machines["b"].units[0].path, "/nix/store/b2");
        assert_eq!(s.release_info(r3).unwrap().unwrap().trigger, "rollback");
        assert!(rollback_release(&mut s, r1, Some("zzz"), "alice").is_err());
    }

    #[test]
    fn a_rollback_approves_the_gated_machines_it_names() {
        let mut s = Store::open(&temp_db("rollback-gated")).unwrap();
        let e = |x: &str| parse_manual(x).unwrap();
        let r1 = manual_release(&mut s, &[e("a=/nix/store/a1")]).unwrap();
        manual_release(&mut s, &[e("a=/nix/store/a2")]).unwrap();
        // `a` becomes an `approve` machine: a rollback still lands, approved
        // by whoever asked for it.
        let mut latest = s.latest().unwrap().unwrap();
        latest.machines["a"].policy.mode = jacquard_plan::PolicyMode::Approve;
        let mut old = s.release(r1).unwrap().unwrap();
        old.machines["a"].policy.mode = jacquard_plan::PolicyMode::Approve;
        let r3 = s
            .create_release(
                "manual",
                "cli",
                None,
                &latest.plan,
                &latest.machines,
                Gate::Immediate,
            )
            .unwrap();
        let r4 = s
            .create_release(
                "manual",
                "cli",
                None,
                &old.plan,
                &old.machines,
                Gate::Immediate,
            )
            .unwrap();
        let r5 = rollback_release(&mut s, r3, Some("a"), "alice").unwrap();
        assert!(r5 > r4);
        let d = s.desired("a", None).unwrap().unwrap();
        assert_eq!(
            (d.release, d.desired.units[0].path.as_str()),
            (r5, "/nix/store/a2")
        );
        assert!(
            s.status()
                .unwrap()
                .events
                .iter()
                .any(|e| e.kind == "approve" && e.actor == "alice" && e.outcome == "ok")
        );
    }
}
