//! Evaluate a deployments repo (DESIGN.md §6) through its `jacquard`
//! output (`jacquard.lib.mkDeployments`). All wiring lives in `nix/lib`;
//! this module runs it and merges the resulting `app:<name>` units into a
//! machine-source plan.
//!
//! tend: Jacquard / Libraries / Nix

use indexmap::IndexMap;
use jacquard_plan::{Plan, Unit};
use serde::Deserialize;

use crate::nix::{Eval, Nix, NixError};

/// A secret `jacquard check --fix-lock` generates (a built-in Postgres
/// role's password): the file to write and whom to encrypt it to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GeneratedSecret {
    /// Path in the deployments repo (`secrets/<name>.age`).
    pub file: String,
    /// age recipients (the machine's host key); empty if `machines.toml`
    /// has none yet.
    pub recipients: Vec<String>,
}

const EXPR: &str = include_str!("deployments.nix");

/// Runs a deployments repo's `mkDeployments`.
#[derive(Debug, Clone)]
pub struct Deployments {
    nix: Nix,
    /// (Jacquard's flake, the locked machine source) to check device needs
    /// against.
    source: Option<(String, String)>,
}

impl Deployments {
    /// Evaluate with `nix`.
    pub fn new(nix: Nix) -> Self {
        Self { nix, source: None }
    }

    /// Evaluate placement together with the machine source `machines` (a
    /// locked ref: the other half of a release), so device needs are checked
    /// against the capabilities it states (`estate.<host>.capabilities`,
    /// read by `lib_flake`'s `lib.machineCapabilities`): [`Deployments::errors`]
    /// lists the failures and [`Deployments::units`] refuses while any fails.
    pub fn machine_source(
        mut self,
        lib_flake: impl Into<String>,
        machines: impl Into<String>,
    ) -> Self {
        self.source = Some((lib_flake.into(), machines.into()));
        self
    }

    fn eval(&self, flakeref: &str, what: &str) -> Eval {
        let eval = Eval::expr(EXPR)
            .impure()
            .env("JACQUARD_EVAL_DEPLOYMENTS", flakeref)
            .env("JACQUARD_EVAL_WHAT", what);
        match &self.source {
            Some((lib, machines)) => eval
                .env("JACQUARD_EVAL_LIB_FLAKE", lib)
                .env("JACQUARD_EVAL_MACHINES", machines),
            None => eval,
        }
    }

    /// The locked ref and every machine's app units (drvPaths only).
    pub fn units(&self, flakeref: &str) -> Result<(String, IndexMap<String, Vec<Unit>>), NixError> {
        let meta = self.nix.flake_metadata(flakeref)?;
        let locked = meta.locked_ref().unwrap_or(flakeref).to_owned();
        let units = self.nix.eval_json(&self.eval(&locked, "units"))?;
        Ok((locked, units))
    }

    /// machine → endpoint keys needing ports (independent of the lock).
    pub fn endpoints(&self, flakeref: &str) -> Result<IndexMap<String, Vec<String>>, NixError> {
        self.nix.eval_json(&self.eval(flakeref, "endpoints"))
    }

    /// Secrets that don't exist yet and Jacquard generates.
    pub fn generate(&self, flakeref: &str) -> Result<Vec<GeneratedSecret>, NixError> {
        self.nix.eval_json(&self.eval(flakeref, "generate"))
    }

    /// The repo's `jacquard.toml` (machine-source overrides: address,
    /// exclude, policy; DESIGN.md §11.1), or `{}`.
    pub fn overrides(&self, flakeref: &str) -> Result<serde_json::Value, NixError> {
        self.nix.eval_json(&self.eval(flakeref, "overrides"))
    }

    /// Everything `mkDeployments` finds wrong (empty = deployable).
    pub fn errors(&self, flakeref: &str) -> Result<Vec<String>, NixError> {
        self.nix.eval_json(&self.eval(flakeref, "errors"))
    }
}

/// Add app units to `plan`'s machines. Apps placed on a machine the plan
/// doesn't have are returned as failures (machine → message).
pub fn merge_apps(
    plan: &mut Plan,
    locked: String,
    units: IndexMap<String, Vec<Unit>>,
) -> IndexMap<String, String> {
    plan.sources.deployments = Some(locked);
    let mut failures = IndexMap::new();
    for (machine, us) in units {
        match plan.machines.get_mut(&machine) {
            Some(m) => m.units.extend(us),
            None => {
                let ids: Vec<String> = us.into_iter().map(|u| u.id).collect();
                failures.insert(
                    machine,
                    format!(
                        "{} placed here, but the machine source has no such machine",
                        ids.join(", ")
                    ),
                );
            }
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expression_is_constant() {
        assert!(!EXPR.contains("${"));
        let cmd = Nix::default()
            .eval_command(&Deployments::new(Nix::default()).eval("path:/d", "errors"));
        let envs: Vec<(String, String)> = cmd
            .get_envs()
            .iter()
            .map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()))
            .collect();
        assert_eq!(
            envs,
            [
                ("JACQUARD_EVAL_DEPLOYMENTS".into(), "path:/d".into()),
                ("JACQUARD_EVAL_WHAT".into(), "errors".into()),
            ]
        );
    }

    #[test]
    fn passes_the_machine_source_for_capability_checks() {
        let d = Deployments::new(Nix::default()).machine_source("path:/j", "github:a/b/rev");
        let cmd = Nix::default().eval_command(&d.eval("path:/d", "units"));
        let envs: Vec<(String, String)> = cmd
            .get_envs()
            .iter()
            .map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()))
            .collect();
        assert_eq!(
            envs,
            [
                ("JACQUARD_EVAL_DEPLOYMENTS".into(), "path:/d".into()),
                ("JACQUARD_EVAL_WHAT".into(), "units".into()),
                ("JACQUARD_EVAL_LIB_FLAKE".into(), "path:/j".into()),
                ("JACQUARD_EVAL_MACHINES".into(), "github:a/b/rev".into()),
            ]
        );
    }

    #[test]
    fn merges_units_and_reports_unknown_machines() {
        let mut plan = Plan::from_json(
            r#"{ "schema": 2, "machines": { "box": { "platform": "nixos", "system": "x86_64-linux",
                 "address": "box", "units": [ { "id": "system", "kind": "nixos", "drvPath": "/nix/store/s.drv" } ] } } }"#,
        )
        .unwrap();
        let units: IndexMap<String, Vec<Unit>> = serde_json::from_str(
            r#"{ "box": [ { "id": "app:hello", "kind": "app", "runtime": "native", "drvPath": "/nix/store/h.drv" } ],
                 "ghost": [ { "id": "app:x", "kind": "app", "runtime": "native", "drvPath": "/nix/store/x.drv" } ] }"#,
        )
        .unwrap();
        let failures = merge_apps(&mut plan, "path:/d?rev=1".into(), units);
        assert_eq!(plan.sources.deployments.as_deref(), Some("path:/d?rev=1"));
        let ids: Vec<&str> = plan.machines["box"]
            .units
            .iter()
            .map(|u| u.id.as_str())
            .collect();
        assert_eq!(ids, ["system", "app:hello"]);
        assert!(plan.validate().is_ok());
        assert_eq!(
            failures["ghost"],
            "app:x placed here, but the machine source has no such machine"
        );
    }
}
