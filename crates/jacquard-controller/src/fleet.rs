//! Evaluating and building the fleet (DESIGN.md §13.2–13.4), behind a trait
//! so the pipeline can be tested without Nix.
//!
//! tend: Jacquard / Daemons / Controller

use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use jacquard_nix::{Deployments, MachineSource, Nix, NixError, SourceEval, merge_apps};
use jacquard_plan::{Machine, Plan, Sources, Unit};
use serde_json::{Value, json};

/// Why a unit didn't build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    /// It failed: subject to regression-only gating.
    Failed(String),
    /// No builder for its system is available: the machine waits and the
    /// rest of the release proceeds (DESIGN.md §13.4, partial releases).
    Unavailable(String),
}

impl BuildError {
    /// Rewrite the message, keeping the kind.
    pub fn map(self, f: impl FnOnce(String) -> String) -> Self {
        match self {
            Self::Failed(m) => Self::Failed(f(m)),
            Self::Unavailable(m) => Self::Unavailable(f(m)),
        }
    }

    /// Classify a failed `nix build` by its message.
    pub fn classify(detail: String) -> Self {
        const UNAVAILABLE: [&str; 3] = [
            "is required to build",
            "Failed to find a machine for remote build",
            "cannot build on",
        ];
        if UNAVAILABLE.iter().any(|m| detail.contains(m)) {
            Self::Unavailable(detail)
        } else {
            Self::Failed(detail)
        }
    }
}

/// What the pipeline needs from Nix.
pub trait Fleet: Send + std::fmt::Debug {
    /// The locked ref of a flake (`nix flake metadata`).
    fn locked(&self, flakeref: &str) -> Result<String, String>;

    /// Evaluate the plan: the machine source at `machines` (if any) plus
    /// the deployments repo at `deployments` (if any). With `only`, just
    /// those machines (the regression recheck). An error means nothing
    /// could be evaluated; per-machine problems are in the failures.
    fn evaluate(
        &self,
        machines: Option<&str>,
        deployments: Option<&str>,
        only: Option<&[String]>,
    ) -> Result<SourceEval, String>;

    /// Build a derivation's `out` for a machine of `system`.
    fn build(&self, system: &str, drv: &str) -> Result<String, BuildError>;

    /// `nix flake update <input>` in the flake at `dir`.
    fn update_input(&self, dir: &Path, input: &str) -> Result<(), String>;
}

/// Remote builders by Nix system (`aarch64-linux` → `ssh-ng://vgkraken`).
/// Systems without one build on the controller (or through its
/// `nix.conf` builders).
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

/// How long a builder has to answer the availability check.
const BUILDER_PING: Duration = Duration::from_secs(30);

/// How long an availability answer is reused, so one poll pings each
/// builder once rather than once per unit.
const BUILDER_PING_TTL: Duration = Duration::from_secs(60);

/// The real thing: `nix` on the controller, dispatching each machine's
/// derivations to the builder configured for its system (DESIGN.md §13.4).
#[derive(Debug)]
pub struct NixFleet {
    nix: Nix,
    lib_flake: Option<String>,
    source: Option<MachineSource>,
    deployments: Deployments,
    builders: Builders,
    reachable: Mutex<IndexMap<String, (Instant, bool)>>,
}

impl NixFleet {
    /// `lib_flake` (Jacquard's own flake) is needed to evaluate a machine
    /// source; a deployments-only controller can do without.
    pub fn new(nix: Nix, lib_flake: Option<String>, builders: Builders) -> Self {
        Self {
            source: lib_flake
                .clone()
                .map(|l| MachineSource::new(nix.clone(), l).layered(true)),
            lib_flake,
            deployments: Deployments::new(nix.clone()),
            nix,
            builders,
            reachable: Mutex::new(IndexMap::new()),
        }
    }

    /// Whether the builder at `uri` answers (`nix store info`), cached for
    /// [`BUILDER_PING_TTL`].
    fn builder_up(&self, uri: &str) -> bool {
        let mut cache = self
            .reachable
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((at, up)) = cache.get(uri)
            && at.elapsed() < BUILDER_PING_TTL
        {
            return *up;
        }
        let up = self.nix.store_reachable(uri, BUILDER_PING);
        cache.insert(uri.to_owned(), (Instant::now(), up));
        up
    }
}

/// A machine known only from the deployments repo (no machine source):
/// it runs app units, with address, platform, system and policy from
/// `jacquard.toml`.
fn bare_machine(name: &str, overrides: &Value) -> Result<Machine, String> {
    let o = overrides.pointer(&format!("/machines/{name}"));
    let get = |k: &str, d: Value| o.and_then(|o| o.get(k)).cloned().unwrap_or(d);
    serde_json::from_value(json!({
        "platform": get("platform", json!("nixos")),
        "system": get("system", json!("x86_64-linux")),
        "address": get("address", json!(name)),
        "policy": get("policy", json!({})),
    }))
    .map_err(|e| format!("jacquard.toml machines.{name}: {e}"))
}

fn nix_err(what: &str) -> impl Fn(NixError) -> String + '_ {
    move |e| format!("{what}: {}", e.detail())
}

impl Fleet for NixFleet {
    fn locked(&self, flakeref: &str) -> Result<String, String> {
        let meta = self
            .nix
            .flake_metadata(flakeref)
            .map_err(nix_err(flakeref))?;
        Ok(meta.locked_ref().unwrap_or(flakeref).to_owned())
    }

    fn evaluate(
        &self,
        machines: Option<&str>,
        deployments: Option<&str>,
        only: Option<&[String]>,
    ) -> Result<SourceEval, String> {
        let overrides = match deployments {
            Some(d) => self
                .deployments
                .overrides(d)
                .map_err(nix_err("reading jacquard.toml"))?,
            None => json!({}),
        };
        let wanted = |m: &str| only.is_none_or(|o| o.iter().any(|x| x == m));
        let mut eval = match (machines, &self.source) {
            (Some(m), Some(src)) => {
                let src = src.clone().overrides(&overrides);
                match only {
                    None => src.evaluate(m).map_err(nix_err(m))?,
                    Some(names) => {
                        let mut plan = Plan::new(Sources::default());
                        let mut failures = IndexMap::new();
                        for name in names {
                            match src.evaluate_machine(m, name) {
                                Ok((locked, machine)) => {
                                    plan.sources.machines = Some(locked);
                                    plan.machines.insert(name.clone(), machine);
                                }
                                Err(e) => {
                                    failures.insert(name.clone(), e.detail());
                                }
                            }
                        }
                        SourceEval { plan, failures }
                    }
                }
            }
            (Some(_), None) => {
                return Err("evaluating a machine source needs the Jacquard flake".into());
            }
            (None, _) => SourceEval {
                plan: Plan::new(Sources::default()),
                failures: IndexMap::new(),
            },
        };
        if let Some(d) = deployments {
            // A release is the pair: placement is evaluated with the machine
            // source, so a device need its machine doesn't state refuses it.
            let deployments = match (machines, &self.lib_flake) {
                (Some(m), Some(lib)) => self.deployments.clone().machine_source(lib, m),
                _ => self.deployments.clone(),
            };
            let (locked, units) = deployments
                .units(d)
                .map_err(nix_err("evaluating the deployments repo"))?;
            let units: IndexMap<String, Vec<Unit>> =
                units.into_iter().filter(|(m, _)| wanted(m)).collect();
            if machines.is_none() {
                for name in units.keys() {
                    match bare_machine(name, &overrides) {
                        Ok(m) => {
                            eval.plan.machines.insert(name.clone(), m);
                        }
                        Err(e) => {
                            eval.failures.insert(name.clone(), e);
                        }
                    }
                }
            }
            for (m, e) in merge_apps(&mut eval.plan, locked, units) {
                eval.failures.insert(m, e);
            }
        }
        Ok(eval)
    }

    fn build(&self, system: &str, drv: &str) -> Result<String, BuildError> {
        let installable = format!("{drv}^out");
        let outs = match (self.builders.get(system), self.builders.spec(system)) {
            (Some(uri), Some(spec)) => {
                if !self.builder_up(uri) {
                    return Err(BuildError::Unavailable(format!(
                        "builder {uri} for {system} is unreachable"
                    )));
                }
                self.nix.build_with(&[&installable], &spec)
            }
            _ => self.nix.build(&[&installable]),
        }
        .map_err(|e| BuildError::classify(e.detail()))?;
        let out = outs
            .into_iter()
            .next()
            .ok_or_else(|| BuildError::Failed("nix build printed no path".into()))?;
        jacquard_activate::StorePath::new(out.as_str())
            .map_err(|e| BuildError::Failed(e.to_string()))?;
        Ok(out)
    }

    fn update_input(&self, dir: &Path, input: &str) -> Result<(), String> {
        self.nix
            .flake_update(dir, &[input])
            .map_err(nix_err(&format!("nix flake update {input}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_missing_builders() {
        assert!(matches!(
            BuildError::classify(
                "error: a 'aarch64-darwin' with features {} is required to build '/nix/store/x.drv', but I am a 'x86_64-linux'".into()
            ),
            BuildError::Unavailable(_)
        ));
        assert!(matches!(
            BuildError::classify("builder for '/nix/store/x.drv' failed with exit code 1".into()),
            BuildError::Failed(_)
        ));
        assert_eq!(
            BuildError::Failed("x".into()).map(|m| format!("{m}!")),
            BuildError::Failed("x!".into())
        );
    }

    #[test]
    fn builders_parse() {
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
    }

    #[test]
    fn an_unreachable_builder_makes_its_machines_wait() {
        let nix = Nix::default().with_program("jacquard-no-such-nix");
        let fleet = NixFleet::new(
            nix,
            None,
            Builders::parse(&["aarch64-linux=ssh-ng://kraken"]).unwrap(),
        );
        assert!(matches!(
            fleet.build("aarch64-linux", "/nix/store/x.drv"),
            Err(BuildError::Unavailable(m)) if m.contains("ssh-ng://kraken")
        ));
        // Systems without a configured builder build locally (and fail
        // here, since there is no nix): an ordinary failure, not waiting.
        assert!(matches!(
            fleet.build("x86_64-linux", "/nix/store/x.drv"),
            Err(BuildError::Failed(_))
        ));
    }

    #[test]
    fn bare_machines_take_jacquard_toml() {
        let o = json!({ "machines": { "a2": { "policy": { "mode": "approve", "wave": 2 }, "address": "a2.ts.net" } } });
        let m = bare_machine("a2", &o).unwrap();
        assert_eq!(m.address, "a2.ts.net");
        assert_eq!(m.policy.wave, 2);
        assert_eq!(m.policy.mode, jacquard_plan::PolicyMode::Approve);
        let m = bare_machine("a1", &o).unwrap();
        assert_eq!((m.address.as_str(), m.policy.wave), ("a1", 1));
        let bad = json!({ "machines": { "x": { "policy": { "mode": "sometimes" } } } });
        assert!(bare_machine("x", &bad).is_err());
    }
}
