//! Evaluate a machine source (e.g. the dotfiles flake) into plan machines
//! through `jacquard.lib.machinesFromFlake` (DESIGN.md §11.1).
//!
//! The derivation logic lives only in `nix/lib`; this module just runs it:
//!
//! 1. `nix flake metadata` pins the source to a locked ref, so every later
//!    call sees the same revision.
//! 2. One eval lists the machine names (touches no configuration).
//! 3. One eval per machine (in parallel) produces its plan entry, so a
//!    machine that fails to evaluate is reported on its own instead of
//!    sinking the whole plan.
//!
//! tend: Jacquard / Libraries / Nix

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;

use indexmap::IndexMap;
use jacquard_plan::{Machine, Plan, Sources};

use crate::nix::{Eval, Nix, NixError};

const EXPR: &str = include_str!("machines.nix");

/// Runs the machine-source derivation.
#[derive(Debug, Clone)]
pub struct MachineSource {
    nix: Nix,
    lib_flake: String,
    overrides: String,
    jobs: usize,
    layered: bool,
}

/// The result: the machines that evaluated (and validated), and why the
/// others didn't.
#[derive(Debug, Clone)]
pub struct SourceEval {
    /// A plan holding the machines that evaluated and validated.
    pub plan: Plan,
    /// Machine name → error, for the ones that didn't.
    pub failures: IndexMap<String, String>,
}

impl MachineSource {
    /// `lib_flake` is a flake ref to Jacquard itself, whose `lib` output is
    /// the Nix library (e.g. `path:/nix/store/…-source` or `git+file:///…`).
    pub fn new(nix: Nix, lib_flake: impl Into<String>) -> Self {
        Self {
            nix,
            lib_flake: lib_flake.into(),
            overrides: String::new(),
            jobs: 2,
            layered: false,
        }
    }

    /// Overrides for `machinesFromFlake` (address, exclude, policy).
    pub fn overrides(mut self, overrides: &serde_json::Value) -> Self {
        self.overrides = overrides.to_string();
        self
    }

    /// How many machines to evaluate at once (at least 1).
    pub fn jobs(mut self, jobs: usize) -> Self {
        self.jobs = jobs.max(1);
        self
    }

    /// Compose `jacquard.nixosModules.layer` onto nixos system units
    /// (`layered = true`, DESIGN.md §10.2). This is what gets deployed.
    pub fn layered(mut self, layered: bool) -> Self {
        self.layered = layered;
        self
    }

    fn eval(&self, locked: &str, machine: &str) -> Eval {
        let eval = Eval::expr(EXPR)
            .impure()
            .env("JACQUARD_EVAL_LIB_FLAKE", &self.lib_flake)
            .env("JACQUARD_EVAL_MACHINES", locked)
            .env("JACQUARD_EVAL_OVERRIDES", &self.overrides)
            .env("JACQUARD_EVAL_MACHINE", machine);
        if self.layered {
            eval.env("JACQUARD_EVAL_LAYERED", "1")
        } else {
            eval
        }
    }

    /// Evaluate one machine of `flakeref` (pinned first, like
    /// [`MachineSource::evaluate`]): the locked ref and its plan entry.
    pub fn evaluate_machine(
        &self,
        flakeref: &str,
        machine: &str,
    ) -> Result<(String, Machine), NixError> {
        let meta = self.nix.flake_metadata(flakeref)?;
        let locked = meta.locked_ref().unwrap_or(flakeref).to_owned();
        let m = self.nix.eval_json(&self.eval(&locked, machine))?;
        Ok((locked, m))
    }

    /// Evaluate `flakeref`. Errors only if the source can't be resolved
    /// or listed; per-machine problems land in [`SourceEval::failures`].
    pub fn evaluate(&self, flakeref: &str) -> Result<SourceEval, NixError> {
        let meta = self.nix.flake_metadata(flakeref)?;
        let locked = meta.locked_ref().unwrap_or(flakeref).to_owned();
        let names: Vec<String> = self.nix.eval_json(&self.eval(&locked, ""))?;

        let results = self.evaluate_each(&locked, &names);

        let mut plan = Plan::new(Sources {
            machines: Some(locked),
            deployments: None,
        });
        let mut failures = IndexMap::new();
        for (name, result) in names.into_iter().zip(results) {
            match result {
                Ok(machine) => {
                    plan.machines.insert(name, machine);
                }
                Err(e) => {
                    failures.insert(name, e);
                }
            }
        }
        // A machine that evaluates but breaks a plan invariant is a failure
        // of that machine too.
        if let Err(errors) = plan.validate() {
            let mut by_machine: IndexMap<String, Vec<String>> = IndexMap::new();
            for e in &errors.0 {
                let key = e.machine().unwrap_or("").to_owned();
                by_machine.entry(key).or_default().push(e.to_string());
            }
            for (name, msgs) in by_machine {
                plan.machines.shift_remove(&name);
                failures.insert(
                    if name.is_empty() {
                        "<plan>".into()
                    } else {
                        name
                    },
                    format!("invalid plan entry: {}", msgs.join("; ")),
                );
            }
        }
        Ok(SourceEval { plan, failures })
    }

    /// Evaluate every machine with up to `jobs` concurrent `nix eval`s;
    /// results are in `names` order.
    fn evaluate_each(&self, locked: &str, names: &[String]) -> Vec<Result<Machine, String>> {
        let next = AtomicUsize::new(0);
        let (tx, rx) = mpsc::channel();
        thread::scope(|s| {
            for _ in 0..self.jobs.min(names.len()) {
                let tx = tx.clone();
                let next = &next;
                s.spawn(move || {
                    loop {
                        let i = next.fetch_add(1, Ordering::SeqCst);
                        let Some(name) = names.get(i) else { break };
                        let result = self
                            .nix
                            .eval_json::<Machine>(&self.eval(locked, name))
                            .map_err(|e| e.detail());
                        if tx.send((i, result)).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        drop(tx);
        let mut results: Vec<Result<Machine, String>> = names
            .iter()
            .map(|_| Err("evaluation did not run".to_owned()))
            .collect();
        for (i, r) in rx {
            if let Some(slot) = results.get_mut(i) {
                *slot = r;
            }
        }
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expression_is_constant_and_reads_env() {
        // The expression must never be templated: it has no interpolation
        // markers other than the attribute lookup on the machine name.
        assert_eq!(EXPR.matches("${").count(), 1);
        assert!(EXPR.contains("machines.${machine}"));
        let src = MachineSource::new(Nix::default(), "path:/x")
            .overrides(&serde_json::json!({ "machines": { "a": { "exclude": true } } }));
        let cmd = Nix::default().eval_command(&src.eval("github:a/b/rev", "vgkraken"));
        let envs: Vec<(String, String)> = cmd
            .get_envs()
            .iter()
            .map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()))
            .collect();
        assert_eq!(
            envs,
            [
                ("JACQUARD_EVAL_LIB_FLAKE".into(), "path:/x".into()),
                ("JACQUARD_EVAL_MACHINES".into(), "github:a/b/rev".into()),
                (
                    "JACQUARD_EVAL_OVERRIDES".into(),
                    r#"{"machines":{"a":{"exclude":true}}}"#.into()
                ),
                ("JACQUARD_EVAL_MACHINE".into(), "vgkraken".into()),
            ]
        );
    }

    #[test]
    fn layered_sets_its_variable() {
        let src = MachineSource::new(Nix::default(), "path:/x").layered(true);
        let cmd = Nix::default().eval_command(&src.eval("r", "m"));
        assert_eq!(
            cmd.get_envs()
                .last()
                .map(|(k, v)| (k.to_string_lossy(), v.to_string_lossy())),
            Some(("JACQUARD_EVAL_LAYERED".into(), "1".into()))
        );
    }

    #[test]
    fn jobs_is_at_least_one() {
        assert_eq!(MachineSource::new(Nix::default(), "x").jobs(0).jobs, 1);
    }

    #[test]
    fn missing_nix_fails_the_whole_evaluation() {
        let src = MachineSource::new(Nix::default().with_program("jacquard-no-such-nix"), "x");
        assert!(matches!(
            src.evaluate("github:a/b"),
            Err(NixError::NotInstalled)
        ));
    }
}
