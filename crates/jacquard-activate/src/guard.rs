//! The connectivity guard (DESIGN.md §13.6, §13.8), deploy-rs style.
//!
//! Before a `system` switch, a transient systemd timer is started on the
//! target that, when it fires, rolls the system back to the generation that
//! was active before. After the switch the deployer opens a *new* connection
//! and stops the timer. If the switch broke connectivity, the deployer can't
//! get back in, the timer fires, and the machine undoes the change itself.
//!
//! The guard window starts before the switch, so it must cover the switch
//! too. If a slow switch outlives it, the guard rolls back afterwards (the
//! switch lock serialises the two) and the deployer reports that: failing
//! safe rather than leaving an unconfirmed generation.

use std::thread;
use std::time::{Duration, Instant};

use jacquard_plan::Unit;

use crate::backends::SYSTEM_PROFILE;
use crate::exec::{ExecError, Executor};
use crate::{ActivateError, ActivationReport, Activator, Health, StorePath};

/// Timeout for the small guard commands themselves.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// An armed rollback timer on the target.
#[derive(Debug, Clone)]
pub struct Guard {
    name: String,
    armed_at: Instant,
    window: Duration,
}

impl Guard {
    /// The argv that arms the timer `<name>.timer`: after `window`, set the
    /// system profile back to `to` and switch to it. Store paths are
    /// validated, so they are safe in unit-file syntax (`ExecStartPre=`).
    pub fn arm_command(name: &str, to: &StorePath, window: Duration) -> Vec<String> {
        vec![
            "systemd-run".into(),
            format!("--unit={name}"),
            format!("--description=Jacquard connectivity guard: roll back to {to}"),
            format!("--on-active={}s", window.as_secs().max(1)),
            "--timer-property=AccuracySec=1s".into(),
            format!(
                "--property=ExecStartPre={} -p {SYSTEM_PROFILE} --set {to}",
                to.join("sw/bin/nix-env")
            ),
            "--".into(),
            to.join("bin/switch-to-configuration"),
            "switch".into(),
        ]
    }

    /// Arm the guard on `exec`'s machine.
    pub fn arm(
        exec: &dyn Executor,
        name: &str,
        to: &StorePath,
        window: Duration,
    ) -> Result<Self, ActivateError> {
        let cmd = Self::arm_command(name, to, window);
        let armed_at = Instant::now();
        let out = exec.run(&cmd, COMMAND_TIMEOUT)?;
        if !out.success() {
            return Err(ActivateError::Failed {
                step: cmd.join(" "),
                target: exec.target(),
                code: out.code,
                stderr: out.stderr,
            });
        }
        Ok(Self {
            name: name.to_owned(),
            armed_at,
            window,
        })
    }

    /// The timer's base unit name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// When the timer fires.
    pub fn deadline(&self) -> Instant {
        self.armed_at + self.window
    }

    /// The argv that stops the timer.
    pub fn disarm_command(&self) -> Vec<String> {
        vec![
            "systemctl".into(),
            "stop".into(),
            format!("{}.timer", self.name),
        ]
    }

    /// Stop the timer over a fresh connection. `Ok(true)` if it was
    /// stopped, `Ok(false)` if `systemctl` failed (e.g. it already fired).
    pub fn disarm(&self, exec: &dyn Executor) -> Result<bool, ExecError> {
        Ok(exec.run(&self.disarm_command(), COMMAND_TIMEOUT)?.success())
    }
}

/// Settings for [`guarded_activate`].
#[derive(Debug, Clone)]
pub struct GuardOptions {
    /// Base name of the transient timer, unique per deploy.
    pub name: String,
    /// How long the target waits for the deployer before rolling back.
    pub window: Duration,
    /// Pause between reconnection attempts.
    pub retry: Duration,
    /// Roll back right away when the activation itself fails.
    pub rollback_on_failure: bool,
}

/// How a guarded activation ended.
#[derive(Debug)]
pub enum Outcome {
    /// Switched, reconnected, guard disarmed.
    Activated {
        /// The generation before.
        previous: StorePath,
        /// The activation.
        report: ActivationReport,
        /// Platform health afterwards.
        health: Health,
    },
    /// The activation failed and the previous generation was restored
    /// (or left in place, with `rolled_back: false`, by policy).
    Failed {
        /// The generation before.
        previous: StorePath,
        /// Why it failed.
        error: String,
        /// Whether we reactivated `previous`.
        rolled_back: bool,
    },
    /// We reconnected, but the guard had already rolled the machine back.
    RolledBackByGuard {
        /// The generation restored.
        previous: StorePath,
        /// What is active now.
        current: Option<StorePath>,
    },
    /// We couldn't reconnect before the deadline: the guard rolls the
    /// machine back to `previous` by itself.
    Unreachable {
        /// The generation the guard restores.
        previous: StorePath,
        /// The last connection error.
        detail: String,
    },
}

/// Activate `new` behind the connectivity guard: read the current
/// generation, arm the guard, switch, reconnect until the deadline, disarm,
/// confirm, verify.
pub fn guarded_activate(
    activator: &dyn Activator,
    exec: &dyn Executor,
    unit: &Unit,
    new: &StorePath,
    opts: &GuardOptions,
) -> Result<Outcome, ActivateError> {
    let previous = activator
        .current(unit)?
        .ok_or_else(|| ActivateError::NoCurrent(unit.id.clone()))?;
    let guard = Guard::arm(exec, &opts.name, &previous, opts.window)?;

    let report = match activator.activate(unit, new) {
        Ok(report) => Some(report),
        // The connection may have dropped because the switch changed the
        // network: whether that's fatal is what reconnecting finds out.
        Err(e) if e.is_unreachable() => None,
        Err(e) => {
            let error = e.to_string();
            if opts.rollback_on_failure {
                // If this fails the guard is still armed and rolls back.
                activator.rollback(unit, &previous)?;
            }
            // Best effort: after an explicit rollback the timer is moot.
            let _ = guard.disarm(exec);
            return Ok(Outcome::Failed {
                previous,
                error,
                rolled_back: opts.rollback_on_failure,
            });
        }
    };

    // Reconnect: every attempt is a fresh ssh connection.
    loop {
        match guard.disarm(exec) {
            Ok(_) => break,
            Err(ExecError::Unreachable { detail, .. }) => {
                if Instant::now() + opts.retry >= guard.deadline() {
                    return Ok(Outcome::Unreachable { previous, detail });
                }
                thread::sleep(opts.retry);
            }
            Err(e) => return Err(e.into()),
        }
    }

    let current = activator.current(unit)?;
    if current.as_ref() != Some(new) {
        return Ok(Outcome::RolledBackByGuard { previous, current });
    }
    let health = activator.verify(unit)?;
    let report = match report {
        Some(r) => r,
        None => ActivationReport {
            path: new.clone(),
            elapsed: guard.armed_at.elapsed(),
            log: "(connection dropped during the switch; confirmed active afterwards)".into(),
        },
    };
    Ok(Outcome::Activated {
        previous,
        report,
        health,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::Nixos;
    use crate::fake::{Fake, exit, ok, unreachable};

    const NEW: &str = "/nix/store/new-nixos-system";
    const OLD: &str = "/nix/store/old-nixos-system";

    fn system() -> Unit {
        serde_json::from_str(r#"{"id":"system","kind":"nixos"}"#).unwrap()
    }

    fn opts(window: u64) -> GuardOptions {
        GuardOptions {
            name: "jacquard-guard-1".into(),
            window: Duration::from_secs(window),
            retry: Duration::from_millis(1),
            rollback_on_failure: true,
        }
    }

    fn new() -> StorePath {
        StorePath::new(NEW).unwrap()
    }

    #[test]
    fn arm_command_rolls_back_to_the_previous_generation() {
        let cmd = Guard::arm_command(
            "jacquard-guard-7",
            &StorePath::new(OLD).unwrap(),
            Duration::from_secs(90),
        );
        assert_eq!(
            cmd,
            [
                "systemd-run",
                "--unit=jacquard-guard-7",
                &format!("--description=Jacquard connectivity guard: roll back to {OLD}"),
                "--on-active=90s",
                "--timer-property=AccuracySec=1s",
                &format!(
                    "--property=ExecStartPre={OLD}/sw/bin/nix-env -p /nix/var/nix/profiles/system --set {OLD}"
                ),
                "--",
                &format!("{OLD}/bin/switch-to-configuration"),
                "switch",
            ]
        );
        // The whole command survives the remote-shell quoting.
        assert!(crate::quote::join(&cmd).is_ok());
    }

    /// A target whose /run/current-system moves to whatever was last
    /// switched to.
    fn target(current: &'static str) -> Fake {
        let cur = Cell::new(current);
        Fake::new(move |argv| {
            if argv[0] == "readlink" {
                return ok(&format!("{}\n", cur.get()));
            }
            if argv[0] == "systemd-run" && argv.iter().any(|a| a.starts_with(NEW)) {
                cur.set(NEW);
            }
            ok("")
        })
    }

    #[test]
    fn happy_path_sequence() {
        let fake = target(OLD);
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(90)).unwrap();
        assert!(
            matches!(&out, Outcome::Activated { previous, health: Health::Unhealthy(_), .. } if previous.as_str() == OLD),
            "{out:?}"
        );
        let lines = fake.lines();
        let kinds: Vec<&str> = lines
            .iter()
            .map(|l| l.split(' ').take(2).last().unwrap_or(""))
            .collect();
        assert_eq!(
            kinds,
            [
                "-e",                      // readlink: previous
                "--unit=jacquard-guard-1", // arm
                "-p",                      // nix-env --set
                "-E",                      // systemd-run switch
                "stop",                    // disarm
                "-e",                      // readlink: confirm
                "is-system-running",       // verify
                "--failed",
            ]
        );
        assert!(lines[1].contains(&format!("--set {OLD}")));
        assert!(lines[3].contains(&format!("{NEW}/bin/switch-to-configuration")));
        assert_eq!(lines[4], "systemctl stop jacquard-guard-1.timer");
    }

    #[test]
    fn failed_switch_rolls_back_immediately_and_disarms() {
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemd-run" if argv.iter().any(|a| a.starts_with(NEW)) => exit(4, "unit foo failed"),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(90)).unwrap();
        assert!(
            matches!(&out, Outcome::Failed { rolled_back: true, error, .. } if error.contains("unit foo failed")),
            "{out:?}"
        );
        let lines = fake.lines();
        assert!(lines[4].ends_with(&format!("--set {OLD}")), "{lines:#?}");
        assert!(lines[5].contains(&format!("{OLD}/bin/switch-to-configuration switch")));
        assert_eq!(lines[6], "systemctl stop jacquard-guard-1.timer");
        assert_eq!(lines.len(), 7);
    }

    #[test]
    fn unreachable_after_switch_leaves_the_guard_armed() {
        let switched = Cell::new(false);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemctl" if switched.get() => unreachable(),
            "systemd-run" => {
                if argv.iter().any(|a| a.starts_with(NEW)) {
                    switched.set(true);
                }
                ok("")
            }
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(0)).unwrap();
        assert!(
            matches!(&out, Outcome::Unreachable { previous, .. } if previous.as_str() == OLD),
            "{out:?}"
        );
        // No explicit rollback was attempted: the timer does it.
        assert!(
            !fake
                .lines()
                .iter()
                .any(|l| l.contains(&format!("--set {OLD}")) && l.starts_with("nix-env"))
        );
    }

    #[test]
    fn reconnect_retries_until_it_gets_through() {
        let attempts = Cell::new(0);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{NEW}\n")),
            "systemctl" if argv[1] == "stop" => {
                attempts.set(attempts.get() + 1);
                if attempts.get() < 3 {
                    unreachable()
                } else {
                    ok("")
                }
            }
            "systemctl" => ok("running\n"),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(
            matches!(
                out,
                Outcome::Activated {
                    health: Health::Healthy,
                    ..
                }
            ),
            "{out:?}"
        );
        let stops = fake.lines().iter().filter(|l| l.contains("stop")).count();
        assert_eq!(stops, 3);
    }

    #[test]
    fn detects_a_guard_that_already_fired() {
        // The switch "succeeds" but current-system never moves to NEW.
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemctl" => exit(5, "Unit jacquard-guard-1.timer not loaded."),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(matches!(out, Outcome::RolledBackByGuard { .. }), "{out:?}");
    }

    #[test]
    fn no_current_generation_is_an_error() {
        let fake = Fake::new(|_| exit(1, ""));
        let a = Nixos::new(&fake, Duration::from_secs(1));
        assert!(matches!(
            guarded_activate(&a, &fake, &system(), &new(), &opts(60)),
            Err(ActivateError::NoCurrent(_))
        ));
        assert_eq!(fake.calls.borrow().len(), 1);
    }
}
