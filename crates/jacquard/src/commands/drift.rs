//! `jacquard drift`: active vs desired generations per unit, and a missing
//! Jacquard layer (DESIGN.md §10.2, §18).
//!
//! Desired comes from the controller (`GET /api/v1/status`: the newest
//! release). Active is read on each machine with the unit's own activator
//! (`current()`: `/run/current-system`, the unit's profile, …), over SSH as
//! in push mode, or on this machine with `--local`. On a machine whose
//! system unit is layered, the layer must also be in the *active*
//! generation: a plain `nixos-rebuild switch` from the machine source drops
//! it, and the agent with it.
//!
//! Exit status: 0 when everything matches, 2 when anything drifted or
//! couldn't be read, 1 on other errors.

use std::fmt::Write as _;
use std::process::ExitCode;
use std::time::Duration;

use jacquard_activate::agent::{AgentUnit, layer_installed, layer_marker};
use jacquard_activate::{Activator, Executor, Local, Ssh, StorePath, activator_for};
use jacquard_agent::Client;
use jacquard_api::{DesiredUnit, MachineDesired};
use jacquard_plan::UnitSpec;

use super::Result;

/// Arguments for `jacquard drift`.
#[derive(Debug, clap::Args)]
pub(crate) struct DriftArgs {
    /// Machines to check [default: every machine in the newest release].
    pub(crate) machines: Vec<String>,

    /// Controller base URL, e.g. `http://vgnixmini:7840` (status is open
    /// to loopback and fleet machines).
    #[arg(long, value_name = "URL")]
    pub(crate) controller: String,

    /// Read this machine's active generations directly instead of over SSH.
    #[arg(long, conflicts_with = "target")]
    pub(crate) local: bool,

    /// SSH destination `[user@]host` for a single machine [default:
    /// `root@<address>`, or `<user>@<address>` for home-manager units].
    #[arg(long, value_name = "DEST")]
    pub(crate) target: Option<String>,

    /// Timeout for each remote command, in seconds.
    #[arg(long, default_value_t = 60, value_name = "SECS")]
    pub(crate) timeout: u64,
}

/// One unit's comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum State {
    /// Active is desired.
    InSync,
    /// Active differs (or nothing is active).
    Drift(Option<String>),
    /// Active couldn't be read.
    Unknown(String),
}

pub(crate) fn compare(desired: &str, active: std::result::Result<Option<String>, String>) -> State {
    match active {
        Ok(Some(a)) if a == desired => State::InSync,
        Ok(a) => State::Drift(a),
        Err(e) => State::Unknown(e),
    }
}

/// Which layer marker a machine's desired units call for: `Some(false)`
/// for a layered NixOS system, `Some(true)` for darwin with an agent unit.
pub(crate) fn layer_check(desired: &MachineDesired) -> Option<bool> {
    let has = |f: &dyn Fn(&UnitSpec) -> bool| desired.units.iter().any(|d| f(&d.unit.spec));
    if has(&|s| matches!(s, UnitSpec::Nixos { layered: true })) {
        Some(false)
    } else if has(&|s| matches!(s, UnitSpec::Darwin {}))
        && has(&|s| matches!(s, UnitSpec::Agent {}))
    {
        Some(true)
    } else {
        None
    }
}

fn active(
    du: &DesiredUnit,
    exec: &dyn Executor,
    timeout: Duration,
) -> std::result::Result<Option<String>, String> {
    let activator: Box<dyn Activator> = match du.unit.spec {
        UnitSpec::Agent {} => Box::new(AgentUnit::new(exec, timeout)),
        _ => activator_for(&du.unit, exec, timeout).map_err(|e| e.to_string())?,
    };
    activator
        .current(&du.unit)
        .map(|p| p.map(|p: StorePath| p.to_string()))
        .map_err(|e| e.to_string())
}

/// Check one machine; returns its report and whether it is all in sync.
fn machine(
    args: &DriftArgs,
    name: &str,
    address: &str,
    desired: &MachineDesired,
    timeout: Duration,
) -> (String, bool) {
    let mut out = String::new();
    let mut ok = true;
    let mut row = |id: &str, state: &State, want: &str| {
        let line = match state {
            State::InSync => format!("  {id:<14} in sync   {want}"),
            State::Drift(a) => {
                ok = false;
                format!(
                    "  {id:<14} DRIFT     desired {want}\n  {:<14}           active  {}",
                    "",
                    a.as_deref().unwrap_or("(none)")
                )
            }
            State::Unknown(e) => {
                ok = false;
                format!("  {id:<14} UNKNOWN   {e}")
            }
        };
        let _ = writeln!(out, "{line}");
    };
    let ssh_for = |user: Option<&str>| -> std::result::Result<Ssh, String> {
        let dest = args
            .target
            .clone()
            .unwrap_or_else(|| format!("{}@{address}", user.unwrap_or("root")));
        Ssh::new(dest).map_err(|e| e.to_string())
    };
    let root: std::result::Result<Box<dyn Executor>, String> = if args.local {
        Ok(Box::new(Local))
    } else {
        ssh_for(None).map(|s| Box::new(s) as Box<dyn Executor>)
    };
    for du in &desired.units {
        let state = match (&du.unit.spec, &root) {
            (UnitSpec::HomeManager { user, .. }, _) if !args.local => {
                match ssh_for(user.as_deref()) {
                    Ok(ssh) => compare(&du.path, active(du, &ssh, timeout)),
                    Err(e) => State::Unknown(e),
                }
            }
            (_, Ok(exec)) => compare(&du.path, active(du, exec.as_ref(), timeout)),
            (_, Err(e)) => State::Unknown(e.clone()),
        };
        row(&du.unit.id, &state, &du.path);
    }
    if let (Some(darwin), Ok(exec)) = (layer_check(desired), &root) {
        let marker = layer_marker(darwin);
        let line = match layer_installed(exec.as_ref(), darwin, timeout) {
            Ok(true) => format!("  {:<14} present   {marker}", "layer"),
            Ok(false) => {
                ok = false;
                format!(
                    "  {:<14} MISSING   {marker} is absent: the Jacquard layer (and its agent) is gone; redeploy with `jacquard deploy`",
                    "layer"
                )
            }
            Err(e) => {
                ok = false;
                format!("  {:<14} UNKNOWN   {e}", "layer")
            }
        };
        let _ = writeln!(out, "{line}");
    }
    (format!("{name}\n{out}"), ok)
}

pub(crate) fn run(args: &DriftArgs) -> Result<ExitCode> {
    let status = Client::new(&args.controller, "").status()?;
    let latest = status
        .latest
        .ok_or("the controller has no release yet: nothing is desired")?;
    let names: Vec<String> = if args.machines.is_empty() {
        latest.machines.keys().cloned().collect()
    } else {
        args.machines.clone()
    };
    if args.target.is_some() && names.len() != 1 {
        return Err("--target needs exactly one machine".into());
    }
    if args.local && names.len() != 1 {
        return Err("--local checks exactly one machine (this one)".into());
    }
    println!("jacquard drift (release {})", latest.release);
    let timeout = Duration::from_secs(args.timeout);
    let mut all_ok = true;
    for name in &names {
        let Some(desired) = latest.machines.get(name) else {
            println!("{name}\n  not in release {}", latest.release);
            all_ok = false;
            continue;
        };
        let address = latest.addresses.get(name).unwrap_or(name);
        let (text, ok) = machine(args, name, address, desired, timeout);
        print!("{text}");
        all_ok &= ok;
    }
    Ok(if all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desired(units: serde_json::Value) -> MachineDesired {
        serde_json::from_value(serde_json::json!({ "units": units })).unwrap()
    }

    #[test]
    fn compares_generations() {
        assert_eq!(
            compare("/nix/store/a", Ok(Some("/nix/store/a".into()))),
            State::InSync
        );
        assert_eq!(
            compare("/nix/store/a", Ok(Some("/nix/store/b".into()))),
            State::Drift(Some("/nix/store/b".into()))
        );
        assert_eq!(compare("/nix/store/a", Ok(None)), State::Drift(None));
        assert_eq!(
            compare("/nix/store/a", Err("unreachable".into())),
            State::Unknown("unreachable".into())
        );
    }

    #[test]
    fn layer_checks_by_platform() {
        let layered = desired(serde_json::json!([
            { "unit": { "id": "system", "kind": "nixos", "layered": true }, "path": "/nix/store/s" }
        ]));
        assert_eq!(layer_check(&layered), Some(false));
        let plain = desired(serde_json::json!([
            { "unit": { "id": "system", "kind": "nixos" }, "path": "/nix/store/s" }
        ]));
        assert_eq!(layer_check(&plain), None);
        let mac = desired(serde_json::json!([
            { "unit": { "id": "agent", "kind": "agent" }, "path": "/nix/store/j" },
            { "unit": { "id": "system", "kind": "darwin" }, "path": "/nix/store/d" }
        ]));
        assert_eq!(layer_check(&mac), Some(true));
    }

    #[test]
    fn local_reads_and_reports() {
        // On this machine nothing is active: every unit drifts, and a
        // layered system has no layer.
        let args = DriftArgs {
            machines: vec![],
            controller: "http://127.0.0.1:1".into(),
            local: true,
            target: None,
            timeout: 5,
        };
        let d = desired(serde_json::json!([
            { "unit": { "id": "app:hello", "kind": "app", "runtime": "native" }, "path": "/nix/store/h" }
        ]));
        let (text, ok) = machine(&args, "box", "box", &d, Duration::from_secs(5));
        assert!(!ok);
        assert!(text.starts_with("box\n  app:hello"), "{text}");
        assert!(text.contains("DRIFT") || text.contains("UNKNOWN"), "{text}");
    }
}
