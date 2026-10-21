//! Releases (DESIGN.md §13.1, §13.3–13.5): poll the machine source and the
//! deployments source, and when either's locked revision moves, evaluate
//! the layered plan (with the deployments' `app:<name>` units merged in),
//! build the affected units (drvPath diff against the previous release) and
//! record what every machine should run.
//!
//! - **Regression-only**: a machine whose evaluation or build fails keeps
//!   its previous desired state (and plan entry); the others proceed.
//! - **Builders** (§13.4): derivations go to the builder configured for the
//!   machine's system (`nix build --builders`). If that builder is
//!   unreachable, the release is **partial**: the machine keeps its previous
//!   state and is recorded as *waiting*, and the next poll retries it once
//!   the builder answers, even if no source moved.

use indexmap::IndexMap;
use jacquard_activate::StorePath;
use jacquard_api::{DesiredUnit, MachineDesired};
use jacquard_nix::{Deployments, MachineSource, Nix, merge_apps};
use jacquard_plan::{Machine, Plan, Policy, Runtime, Sources, Unit, UnitSpec, diff};

use crate::Error;
use crate::store::Store;

/// How long a builder has to answer the availability check.
const BUILDER_PING: std::time::Duration = std::time::Duration::from_secs(30);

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

/// Remote builders by Nix system (`aarch64-linux` → `ssh-ng://vgkraken`).
/// Systems without one build on the controller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Builders(pub IndexMap<String, String>);

impl Builders {
    /// Parse `system=store-uri` entries.
    pub fn parse<S: AsRef<str>>(entries: &[S]) -> Result<Self, String> {
        let mut map = IndexMap::new();
        for e in entries {
            let e = e.as_ref();
            let (system, uri) = e
                .split_once('=')
                .filter(|(s, u)| !s.is_empty() && !u.is_empty() && !u.contains(char::is_whitespace))
                .ok_or_else(|| format!("expected system=store-uri, got {e:?}"))?;
            map.insert(system.to_owned(), uri.to_owned());
        }
        Ok(Self(map))
    }

    /// The builder for `system`, if one is configured.
    pub fn get(&self, system: &str) -> Option<&str> {
        self.0.get(system).map(String::as_str)
    }

    /// The `--builders` value for `system` (`<uri> <system>`).
    pub fn spec(&self, system: &str) -> Option<String> {
        self.get(system).map(|uri| format!("{uri} {system}"))
    }
}

/// What `machine` should run: affected units (or ones without a previous
/// path) are built with `build` (drvPath → output path); the rest keep
/// their previous path. Units are in activation order.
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
    units.sort_by_key(|d| rank(&d.unit));
    Ok(MachineDesired {
        policy: machine.policy.clone(),
        units,
    })
}

/// The key a polled release is recorded under: both locked refs.
pub fn source_key(machines: &str, deployments: Option<&str>) -> String {
    match deployments {
        Some(d) => format!("{machines} + {d}"),
        None => machines.to_owned(),
    }
}

/// Machines whose system has a builder that `reachable` says is down
/// (machine → system). `reachable` is asked once per builder.
pub fn waiting_for_builders(
    plan: &Plan,
    builders: &Builders,
    reachable: &mut dyn FnMut(&str) -> bool,
) -> IndexMap<String, String> {
    let mut seen: IndexMap<String, bool> = IndexMap::new();
    let mut waiting = IndexMap::new();
    for (name, m) in &plan.machines {
        let Some(uri) = builders.get(&m.system) else {
            continue;
        };
        let up = *seen.entry(uri.to_owned()).or_insert_with(|| reachable(uri));
        if !up {
            waiting.insert(name.clone(), m.system.clone());
        }
    }
    waiting
}

/// The poller: sources, how to evaluate and where to build.
#[derive(Debug, Clone)]
pub struct Poller {
    /// `nix` for metadata and builds.
    pub nix: Nix,
    /// Evaluates the machine source (layered).
    pub source: MachineSource,
    /// Machine source flakeref.
    pub machines: String,
    /// Deployments source flakeref (adds `app:<name>` units).
    pub deployments: Option<String>,
    /// Remote builders by system.
    pub builders: Builders,
}

impl Poller {
    fn locked(&self, flakeref: &str) -> Result<String, Error> {
        let meta = self
            .nix
            .flake_metadata(flakeref)
            .map_err(|e| format!("nix flake metadata {flakeref}: {}", e.detail()))?;
        Ok(meta.locked_ref().unwrap_or(flakeref).to_owned())
    }

    fn build(&self, system: &str, drv: &str) -> Result<String, String> {
        let installable = format!("{drv}^out");
        let outs = match self.builders.spec(system) {
            Some(spec) => self.nix.build_with(&[&installable], &spec),
            None => self.nix.build(&[&installable]),
        }
        .map_err(|e| e.detail())?;
        let out = outs.into_iter().next().ok_or("nix build printed no path")?;
        StorePath::new(out.as_str()).map_err(|e| e.to_string())?;
        Ok(out)
    }

    /// Poll once: if a source's locked ref changed (or a waiting machine's
    /// builder is back), create a release. Returns the new release id.
    pub fn poll_once(&self, store: &mut Store) -> Result<Option<i64>, Error> {
        let machines = self.locked(&self.machines)?;
        let deployments = self
            .deployments
            .as_deref()
            .map(|d| self.locked(d))
            .transpose()?;
        let key = source_key(&machines, deployments.as_deref());
        let mut cache: IndexMap<String, bool> = IndexMap::new();
        let mut reachable = |uri: &str| -> bool {
            *cache
                .entry(uri.to_owned())
                .or_insert_with(|| self.nix.store_reachable(uri, BUILDER_PING))
        };
        if store.latest_source()?.as_deref() == Some(key.as_str()) {
            let waiting = store.waiting()?;
            let back = waiting
                .values()
                .any(|system| self.builders.get(system).is_none_or(&mut reachable));
            if !back {
                return Ok(None);
            }
        }

        let mut eval = self
            .source
            .evaluate(&machines)
            .map_err(|e| format!("evaluating {machines}: {}", e.detail()))?;
        if let Some(d) = &deployments {
            let (locked, units) = Deployments::new(self.nix.clone())
                .units(d)
                .map_err(|e| format!("evaluating {d}: {}", e.detail()))?;
            let unplaced = merge_apps(&mut eval.plan, locked, units);
            eval.failures.extend(unplaced);
        }
        for (m, e) in &eval.failures {
            store.event("eval", "controller", m, "failed", e)?;
        }

        let latest = store.latest()?;
        let (prev_plan, prev) = latest.map_or_else(
            || (Plan::new(Sources::default()), IndexMap::new()),
            |l| (l.plan, l.machines),
        );
        let affected = diff(&prev_plan, &eval.plan).affected_units();
        let waiting = waiting_for_builders(&eval.plan, &self.builders, &mut reachable);

        let mut plan = eval.plan.clone();
        let mut desired = prev.clone();
        let keep_previous = |plan: &mut Plan, name: &str| {
            match prev_plan.machines.get(name) {
                Some(old) => plan.machines.insert(name.to_owned(), old.clone()),
                None => plan.machines.shift_remove(name),
            };
        };
        for (name, machine) in &eval.plan.machines {
            if let Some(system) = waiting.get(name) {
                let uri = self.builders.get(system).unwrap_or_default();
                store.event(
                    "build",
                    "controller",
                    name,
                    "waiting",
                    &format!("builder {uri} for {system} is unreachable"),
                )?;
                keep_previous(&mut plan, name);
                continue;
            }
            let ids = affected.get(name).map_or(&[][..], Vec::as_slice);
            let mut build = |drv: &str| self.build(&machine.system, drv);
            match machine_desired(machine, ids, prev.get(name), &mut build) {
                Ok(d) => {
                    desired.insert(name.clone(), d);
                }
                Err(e) => {
                    store.event("build", "controller", name, "failed", &e)?;
                    // Keep its previous entry so a later release retries it.
                    keep_previous(&mut plan, name);
                }
            }
        }
        // Machines that failed to evaluate keep their previous plan entry too.
        for name in eval.failures.keys() {
            if let Some(old) = prev_plan.machines.get(name) {
                plan.machines.insert(name.clone(), old.clone());
            }
        }
        store.set_waiting(&waiting)?;
        let id = store.create_release("poll", "controller", Some(&key), &plan, &desired)?;
        Ok(Some(id))
    }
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
/// bootstrap, recovery and tests: no evaluation. Each named unit replaces
/// (or joins) that machine's desired units; everything else is carried
/// forward. The paths must already be in the controller's store (the cache
/// serves it).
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
    store.create_release("manual", "cli", None, &plan, &machines)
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
    fn builders_and_waiting_machines() {
        let b = Builders::parse(&[
            "aarch64-linux=ssh-ng://kraken",
            "aarch64-darwin=ssh-ng://mac",
        ])
        .unwrap();
        assert_eq!(b.get("aarch64-linux"), Some("ssh-ng://kraken"));
        assert_eq!(
            b.spec("aarch64-darwin").as_deref(),
            Some("ssh-ng://mac aarch64-darwin")
        );
        assert_eq!(b.spec("x86_64-linux"), None);
        for bad in ["x", "=u", "s=", "s=a b"] {
            assert!(Builders::parse(&[bad]).is_err(), "{bad}");
        }
        let plan = Plan::from_json(
            r#"{ "schema": 2, "machines": {
                 "pi": { "platform": "nixos", "system": "aarch64-linux", "address": "pi" },
                 "pi2": { "platform": "nixos", "system": "aarch64-linux", "address": "pi2" },
                 "box": { "platform": "nixos", "system": "x86_64-linux", "address": "box" },
                 "mac": { "platform": "darwin", "system": "aarch64-darwin", "address": "mac" } } }"#,
        )
        .unwrap();
        let mut asked = Vec::new();
        let waiting = waiting_for_builders(&plan, &b, &mut |uri| {
            asked.push(uri.to_owned());
            uri != "ssh-ng://kraken"
        });
        // The kraken-built machines wait; the rest proceed; one ping each.
        assert_eq!(
            waiting.into_iter().collect::<Vec<_>>(),
            [
                ("pi".to_owned(), "aarch64-linux".to_owned()),
                ("pi2".to_owned(), "aarch64-linux".to_owned())
            ]
        );
        assert_eq!(asked, ["ssh-ng://kraken", "ssh-ng://mac"]);
        assert_eq!(source_key("m", Some("d")), "m + d");
        assert_eq!(source_key("m", None), "m");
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
        assert!(manual_release(&mut s, &[e("a=/etc/passwd")]).is_err());
        assert!(manual_release(&mut s, &[e("a:home=/nix/store/h")]).is_err());
        assert!(parse_manual("a").is_err());
        assert!(parse_manual(":x=/nix/store/a").is_err());
        assert_eq!(e("a:agent=/nix/store/j").1, "agent");
    }
}
