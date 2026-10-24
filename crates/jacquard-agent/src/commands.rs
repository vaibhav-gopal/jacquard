//! Typed actions from the dashboard (DESIGN.md §16), run for one declared
//! unit: restart an app, re-run a unit's health checks, or read an app's
//! logs. The agent long-polls them on a thread of its own, so they work
//! while a release is being applied. Processes are argv only.
//!
//! tend: Jacquard / Daemons / Agent

use std::thread;
use std::time::Duration;

use jacquard_activate::app::Meta;
use jacquard_activate::{App, Executor, Health, Local, activator_for};
use jacquard_api::{Command, CommandKind};
use jacquard_plan::{Unit, UnitSpec};

use crate::{Client, Config, log};

/// Longest output sent back.
const OUTPUT_LIMIT: usize = 64 * 1024;

/// The argv of a restart or a log read for an app with `meta`. Only the
/// app's own units (`jacquard-app-<app>-*`), so a meta.json can't restart
/// or read anything else; `--` ends the options.
pub fn app_argv(kind: CommandKind, meta: &Meta, lines: u32) -> Option<Vec<String>> {
    let own = format!("jacquard-app-{}-", meta.app);
    if !meta
        .start
        .iter()
        .chain(&meta.units)
        .all(|u| u.starts_with(&own))
    {
        return None;
    }
    let mut argv: Vec<String> = match kind {
        CommandKind::Restart if !meta.start.is_empty() => {
            vec!["systemctl".into(), "restart".into(), "--".into()]
        }
        CommandKind::Logs if !meta.units.is_empty() => vec![
            "journalctl".into(),
            "--no-pager".into(),
            "--output=short-iso".into(),
            format!("--lines={lines}"),
        ],
        _ => return None,
    };
    match kind {
        CommandKind::Restart => argv.extend(meta.start.iter().cloned()),
        _ => argv.extend(meta.units.iter().map(|u| format!("--unit={u}"))),
    }
    Some(argv)
}

fn meta(unit: &Unit, exec: &dyn Executor, timeout: Duration) -> Result<Meta, String> {
    App::name(unit).map_err(|e| e.to_string())?;
    let activator = activator_for(unit, exec, timeout).map_err(|e| e.to_string())?;
    let current = activator
        .current(unit)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{} is not active on this machine", unit.id))?;
    let out = exec
        .run(&["cat".into(), current.join("meta.json")], timeout)
        .map_err(|e| e.to_string())?;
    if !out.success() {
        return Err(format!(
            "reading {}: {}",
            current.join("meta.json"),
            out.stderr
        ));
    }
    Meta::parse(&out.stdout).map_err(|e| e.to_string())
}

/// Run `cmd`; whether it succeeded, and its output.
pub fn run_command(cmd: &Command, exec: &dyn Executor, timeout: Duration) -> (bool, String) {
    let unit: Unit = match serde_json::from_value(cmd.unit.clone()) {
        Ok(u) => u,
        Err(e) => return (false, format!("bad unit: {e}")),
    };
    let result = match cmd.kind {
        CommandKind::Health => activator_for(&unit, exec, timeout)
            .and_then(|a| a.verify(&unit))
            .map_err(|e| e.to_string())
            .map(|h| match h {
                Health::Healthy => (true, "healthy".to_owned()),
                Health::Unhealthy(why) => (false, format!("unhealthy: {why}")),
            }),
        CommandKind::Restart | CommandKind::Logs => {
            if !matches!(unit.spec, UnitSpec::App { .. }) {
                return (false, format!("{} is not an app unit", unit.id));
            }
            meta(&unit, exec, timeout).and_then(|m| {
                let argv = app_argv(cmd.kind, &m, cmd.lines.max(1))
                    .ok_or_else(|| format!("{} has no units of its own", unit.id))?;
                let out = exec.run(&argv, timeout).map_err(|e| e.to_string())?;
                let ok = out.success();
                let text = if cmd.kind == CommandKind::Logs {
                    out.stdout
                } else {
                    format!("{}{}", out.stdout, out.stderr)
                };
                Ok((ok, text))
            })
        }
    };
    let (ok, mut output) = result.unwrap_or_else(|e| (false, e));
    if output.len() > OUTPUT_LIMIT {
        output = crate::tail(&output, OUTPUT_LIMIT).to_owned();
    }
    (ok, output)
}

/// Fetch and run commands until the process exits.
pub(crate) fn command_loop(cfg: &Config, client: &Client) {
    loop {
        let cmd = match client.next_command(cfg.wait) {
            Ok(Some(c)) => c,
            Ok(None) => continue,
            Err(e) => {
                log(&format!("command poll failed: {e}"));
                thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        log(&format!("command {}: {:?}", cmd.id, cmd.kind));
        let (ok, output) = run_command(&cmd, &Local, cfg.step_timeout);
        if let Err(e) = client.command_result(cmd.id, ok, &output) {
            log(&format!("command {} result not delivered: {e}", cmd.id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_commands_are_argv() {
        let meta = Meta {
            app: "hello".into(),
            units: vec!["jacquard-app-hello-web.service".into()],
            start: vec![
                "jacquard-app-hello-web.service".into(),
                "jacquard-app-hello-tick.timer".into(),
            ],
            ..Meta::default()
        };
        assert_eq!(
            app_argv(CommandKind::Restart, &meta, 0).unwrap(),
            [
                "systemctl",
                "restart",
                "--",
                "jacquard-app-hello-web.service",
                "jacquard-app-hello-tick.timer"
            ]
        );
        // Another unit in meta.json (sshd, another app) refuses the command.
        for other in ["sshd.service", "jacquard-app-other-web.service"] {
            let bad = Meta {
                start: vec![other.into()],
                ..meta.clone()
            };
            assert_eq!(app_argv(CommandKind::Restart, &bad, 0), None, "{other}");
        }
        assert_eq!(
            app_argv(CommandKind::Logs, &meta, 50).unwrap(),
            [
                "journalctl",
                "--no-pager",
                "--output=short-iso",
                "--lines=50",
                "--unit=jacquard-app-hello-web.service"
            ]
        );
        assert_eq!(app_argv(CommandKind::Health, &meta, 0), None);
        assert_eq!(app_argv(CommandKind::Logs, &Meta::default(), 5), None);
    }

    #[test]
    fn only_app_units_restart() {
        let cmd = Command {
            id: 1,
            machine: "box".into(),
            kind: CommandKind::Restart,
            unit: serde_json::json!({ "id": "system", "kind": "nixos" }),
            lines: 0,
        };
        let (ok, out) = run_command(&cmd, &Local, Duration::from_secs(1));
        assert!(!ok);
        assert!(out.contains("not an app unit"), "{out}");
        let bad = Command {
            unit: serde_json::json!({ "id": 3 }),
            ..cmd
        };
        assert!(
            run_command(&bad, &Local, Duration::from_secs(1))
                .1
                .contains("bad unit")
        );
    }
}
