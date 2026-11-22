//! `jacquard plan`: evaluate the deploy plan and print it (DESIGN.md §11, §18).
//!
//! Exit status: 0 when every machine evaluated, 2 when the plan is partial
//! (some machines failed; they're reported, the rest is printed), 1 on any
//! other error.
//!
//! tend: Jacquard / CLI / plan

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use indexmap::IndexMap;
use jacquard_nix::{Deployments, MachineSource, Nix, merge_apps};
use jacquard_plan::render_table;

use super::Result;
use crate::lib_flake;

/// Arguments for `jacquard plan`.
#[derive(Debug, clap::Args)]
pub(crate) struct PlanArgs {
    /// Machine source flake, e.g. `github:vaibhav-gopal/dotfiles?dir=nix`.
    #[arg(long, value_name = "FLAKEREF")]
    pub(crate) machines: String,

    /// Deployments repo flake (e.g. `github:vaibhav-gopal/vg-deployments`):
    /// adds each machine's `app:<name>` units.
    #[arg(long, value_name = "FLAKEREF")]
    pub(crate) deployments: Option<String>,

    /// Print the plan as JSON (schema 2) instead of a table.
    #[arg(long)]
    pub(crate) json: bool,

    /// JSON file of machine overrides:
    /// `{"machines": {"<m>": {"address": …, "exclude": …, "policy": {…}}}}`.
    #[arg(long, value_name = "FILE")]
    pub(crate) overrides: Option<PathBuf>,

    /// Compose the Jacquard layer onto nixos system units, as
    /// `jacquard deploy` does (`layered: true` units, different drvPaths).
    #[arg(long)]
    pub(crate) layered: bool,

    /// How many machines to evaluate at once.
    #[arg(long, default_value_t = 2, value_name = "N")]
    pub(crate) jobs: usize,

    /// Timeout for each `nix` call, in seconds.
    #[arg(long, default_value_t = 1800, value_name = "SECS")]
    pub(crate) timeout: u64,

    /// Jacquard flake providing the Nix library [default: the one this
    /// binary was built from].
    #[arg(long, env = "JACQUARD_FLAKE", value_name = "FLAKEREF")]
    pub(crate) jacquard_flake: Option<String>,
}

pub(crate) fn run(args: &PlanArgs) -> Result<ExitCode> {
    if cfg!(windows) {
        return Err(
            "`jacquard plan` evaluates Nix, which doesn't run natively on Windows. \
             Run it inside WSL (e.g. NixOS-WSL: `wsl -d NixOS -- jacquard plan …`) \
             or on a Linux/macOS machine."
                .into(),
        );
    }
    let lib_flake = args
        .jacquard_flake
        .clone()
        .or_else(lib_flake::default_lib_flake)
        .ok_or("can't locate Jacquard's Nix library; pass --jacquard-flake <FLAKEREF>")?;
    let overrides = match &args.overrides {
        None => serde_json::json!({}),
        Some(path) => {
            let text =
                fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?
        }
    };

    let nix = Nix::default().with_timeout(Duration::from_secs(args.timeout));
    let mut eval = MachineSource::new(nix.clone(), lib_flake.clone())
        .overrides(&overrides)
        .layered(args.layered)
        .jobs(args.jobs)
        .evaluate(&args.machines)
        .map_err(|e| format!("evaluating {}: {}", args.machines, e.detail()))?;
    if let Some(d) = &args.deployments {
        let machines = eval
            .plan
            .sources
            .machines
            .clone()
            .unwrap_or_else(|| args.machines.clone());
        let (locked, units) = Deployments::new(nix)
            .machine_source(lib_flake, machines)
            .units(d)
            .map_err(|e| format!("evaluating {d}: {}", e.detail()))?;
        let failures = merge_apps(&mut eval.plan, locked, units);
        eval.failures.extend(failures);
    }

    if args.json {
        println!("{}", eval.plan.to_json_pretty()?);
        report_failures(&eval.failures);
    } else {
        print!("{}", render_table(&eval.plan, &eval.failures));
    }
    Ok(if eval.failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

/// In JSON mode stdout is the plan alone; failures go to stderr in full.
fn report_failures(failures: &IndexMap<String, String>) {
    for (machine, err) in failures {
        eprintln!("warning: {machine}: evaluation failed:\n{err}\n");
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_points_at_wsl() {
        let args = PlanArgs {
            machines: "github:a/b".into(),
            deployments: None,
            json: false,
            overrides: None,
            layered: false,
            jobs: 1,
            timeout: 1,
            jacquard_flake: None,
        };
        let err = run(&args).unwrap_err().to_string();
        assert!(err.contains("WSL"), "{err}");
    }
}
