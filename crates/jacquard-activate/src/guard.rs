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
//!
//! One [`Guard`], three timer backends ([`GuardKind`]):
//! - `nixos` units: a transient system timer (`systemd-run`);
//! - standalone `home-manager` units on Linux: a transient *user* timer
//!   (`systemd-run --user`) that runs the previous generation's `activate`;
//! - `darwin` units (and home-manager on macOS): a launchd job
//!   (`launchctl submit`) that sleeps out the window, restores the previous
//!   generation and removes itself. launchd has no timers, so this is the
//!   one guard that runs a `/bin/sh -c` script, built only from validated
//!   store paths through [`crate::quote`]. Structural: unit-tested only.
//!
//! tend: Jacquard / Libraries / Activation / Connectivity guard

use std::thread;
use std::time::{Duration, Instant};

use jacquard_plan::{Unit, UnitSpec};

use crate::backends::set_system_profile;
use crate::exec::{ExecError, Executor};
use crate::{ActivateError, ActivationReport, Activator, Health, StorePath, quote};

/// Timeout for the small guard commands themselves.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// A sensible [`GuardOptions::settle`].
pub const HEALTH_SETTLE: Duration = Duration::from_secs(5);

/// Where the guard's rollback timer lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardKind {
    /// A transient system timer (NixOS).
    Systemd,
    /// A transient user timer (home-manager on systemd Linux).
    SystemdUser,
    /// A self-removing launchd job (macOS).
    Launchd,
}

impl GuardKind {
    /// The guard for `unit` on a machine (`darwin`: a macOS target), or
    /// `None` for units that aren't guarded (apps, the agent).
    pub fn for_unit(unit: &Unit, darwin: bool) -> Option<Self> {
        match &unit.spec {
            UnitSpec::Nixos { .. } => Some(Self::Systemd),
            UnitSpec::Darwin {} => Some(Self::Launchd),
            UnitSpec::HomeManager {
                embedded: false, ..
            } => Some(if darwin {
                Self::Launchd
            } else {
                Self::SystemdUser
            }),
            _ => None,
        }
    }
}

/// The steps that restore `to` for `unit` (run by the guard, as root for
/// system units, as the user for home-manager).
fn rollback_steps(unit: &Unit, to: &StorePath) -> Result<Vec<Vec<String>>, ActivateError> {
    Ok(match &unit.spec {
        UnitSpec::Nixos { .. } => vec![
            set_system_profile(to),
            vec![to.join("bin/switch-to-configuration"), "switch".into()],
        ],
        UnitSpec::Darwin {} => vec![set_system_profile(to), vec![to.join("activate")]],
        UnitSpec::HomeManager { .. } => vec![vec![to.join("activate")]],
        other => return Err(ActivateError::Unsupported(other.kind())),
    })
}

/// An armed rollback timer on the target.
#[derive(Debug, Clone)]
pub struct Guard {
    name: String,
    kind: GuardKind,
    armed_at: Instant,
    window: Duration,
}

impl Guard {
    /// The argv that arms the guard `name`: after `window`, restore `to`
    /// as `unit`'s generation. Store paths are validated, so they are safe
    /// in unit-file syntax (`ExecStartPre=`) and in the launchd script.
    pub fn arm_command(
        kind: GuardKind,
        unit: &Unit,
        name: &str,
        to: &StorePath,
        window: Duration,
    ) -> Result<Vec<String>, ActivateError> {
        let mut steps = rollback_steps(unit, to)?;
        let secs = window.as_secs().max(1);
        if kind == GuardKind::Launchd {
            let mut script = format!("sleep {secs}");
            for s in &steps {
                script.push_str(" && ");
                script.push_str(&quote::join(s).map_err(ExecError::from)?);
            }
            // Remove the job whatever happened, so launchd never reruns it.
            script.push_str(&format!(
                "; launchctl remove {}",
                quote::quote(name).map_err(ExecError::from)?
            ));
            return Ok(vec![
                "launchctl".into(),
                "submit".into(),
                "-l".into(),
                name.into(),
                "--".into(),
                "/bin/sh".into(),
                "-c".into(),
                script,
            ]);
        }
        let last = steps.pop().unwrap_or_default();
        let mut cmd = vec!["systemd-run".to_owned()];
        if kind == GuardKind::SystemdUser {
            cmd.push("--user".into());
        }
        cmd.extend([
            format!("--unit={name}"),
            format!("--description=Jacquard connectivity guard: roll back to {to}"),
            format!("--on-active={secs}s"),
            "--timer-property=AccuracySec=1s".into(),
            // Unload the timer once it fired and its rollback finished, so
            // stopping it afterwards fails and [`Guard::disarm`] can tell.
            "--timer-property=RemainAfterElapse=no".into(),
        ]);
        cmd.extend(
            steps
                .iter()
                .map(|s| format!("--property=ExecStartPre={}", s.join(" "))),
        );
        cmd.push("--".into());
        cmd.extend(last);
        Ok(cmd)
    }

    /// The argv that disarms the guard `name`.
    pub fn disarm_command_for(kind: GuardKind, name: &str) -> Vec<String> {
        match kind {
            GuardKind::Systemd => vec!["systemctl".into(), "stop".into(), format!("{name}.timer")],
            GuardKind::SystemdUser => vec![
                "systemctl".into(),
                "--user".into(),
                "stop".into(),
                format!("{name}.timer"),
            ],
            GuardKind::Launchd => vec!["launchctl".into(), "remove".into(), name.into()],
        }
    }

    /// Arm the guard on `exec`'s machine.
    pub fn arm(
        exec: &dyn Executor,
        kind: GuardKind,
        unit: &Unit,
        name: &str,
        to: &StorePath,
        window: Duration,
    ) -> Result<Self, ActivateError> {
        let cmd = Self::arm_command(kind, unit, name, to, window)?;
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
            kind,
            armed_at,
            window,
        })
    }

    /// The timer's base unit name (the launchd label).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// When the timer fires.
    pub fn deadline(&self) -> Instant {
        self.armed_at + self.window
    }

    /// The argv that stops the timer.
    pub fn disarm_command(&self) -> Vec<String> {
        Self::disarm_command_for(self.kind, &self.name)
    }

    /// The argv that asks whether the guard `name` has fired: its service's
    /// state (`inactive` until the timer starts it), or `None` for launchd,
    /// whose job removes itself once it ran.
    pub fn state_command_for(kind: GuardKind, name: &str) -> Option<Vec<String>> {
        let service = format!("{name}.service");
        match kind {
            GuardKind::Systemd => Some(vec!["systemctl".into(), "is-active".into(), service]),
            GuardKind::SystemdUser => Some(vec![
                "systemctl".into(),
                "--user".into(),
                "is-active".into(),
                service,
            ]),
            GuardKind::Launchd => None,
        }
    }

    /// Stop the timer over a fresh connection. `Ok(true)` if the guard was
    /// still pending (stopped before it fired, so nothing rolled back);
    /// `Ok(false)` if it had fired (its rollback ran or is running) or is
    /// gone. On systemd the service's state is read first (a timer that
    /// fired stays loaded while its rollback runs); a launchd job that ran
    /// has removed itself, so `launchctl remove` fails.
    pub fn disarm(&self, exec: &dyn Executor) -> Result<bool, ExecError> {
        let fired = match Self::state_command_for(self.kind, &self.name) {
            Some(cmd) => exec.run(&cmd, COMMAND_TIMEOUT)?.stdout.trim() != "inactive",
            None => false,
        };
        let stopped = exec.run(&self.disarm_command(), COMMAND_TIMEOUT)?.success();
        Ok(stopped && !fired)
    }
}

/// Settings for [`guarded_activate`].
#[derive(Debug, Clone)]
pub struct GuardOptions {
    /// Base name of the transient timer, unique per deploy.
    pub name: String,
    /// Which timer backend (see [`GuardKind::for_unit`]).
    pub kind: GuardKind,
    /// How long the target waits for the deployer before rolling back.
    pub window: Duration,
    /// Pause between reconnection attempts.
    pub retry: Duration,
    /// Wait this long after reconnecting before the health check, so units
    /// that fail shortly after the switch are caught.
    pub settle: Duration,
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
    let guard = Guard::arm(exec, opts.kind, unit, &opts.name, &previous, opts.window)?;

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
    let pending = loop {
        match guard.disarm(exec) {
            Ok(pending) => break pending,
            Err(ExecError::Unreachable { detail, .. }) => {
                if Instant::now() + opts.retry >= guard.deadline() {
                    return Ok(Outcome::Unreachable { previous, detail });
                }
                thread::sleep(opts.retry);
            }
            Err(e) => return Err(e.into()),
        }
    };

    let current = activator.current(unit)?;
    if current.as_ref() != Some(new) {
        if !pending {
            return Ok(Outcome::RolledBackByGuard { previous, current });
        }
        // The guard hadn't fired, so nothing rolled back: the activation
        // didn't take (darwin's and home-manager's `activate` run in the
        // SSH session, and a dropped connection can stop them part-way).
        // The guard is disarmed now, so roll back here.
        let error = format!(
            "{new} isn't active after the switch (active: {}), and the guard hadn't fired",
            current.as_ref().map_or("nothing", StorePath::as_str)
        );
        if opts.rollback_on_failure {
            activator.rollback(unit, &previous)?;
        }
        return Ok(Outcome::Failed {
            previous,
            error,
            rolled_back: opts.rollback_on_failure,
        });
    }
    thread::sleep(opts.settle);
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
    use crate::fake::{Fake, exit, inactive, ok, unreachable};

    const NEW: &str = "/nix/store/new-nixos-system";
    const OLD: &str = "/nix/store/old-nixos-system";

    fn system() -> Unit {
        serde_json::from_str(r#"{"id":"system","kind":"nixos"}"#).unwrap()
    }

    fn opts(window: u64) -> GuardOptions {
        GuardOptions {
            name: "jacquard-guard-1".into(),
            kind: GuardKind::Systemd,
            window: Duration::from_secs(window),
            retry: Duration::from_millis(1),
            settle: Duration::ZERO,
            rollback_on_failure: true,
        }
    }

    fn new() -> StorePath {
        StorePath::new(NEW).unwrap()
    }

    #[test]
    fn arm_command_rolls_back_to_the_previous_generation() {
        let cmd = Guard::arm_command(
            GuardKind::Systemd,
            &system(),
            "jacquard-guard-7",
            &StorePath::new(OLD).unwrap(),
            Duration::from_secs(90),
        )
        .unwrap();
        assert_eq!(
            cmd,
            [
                "systemd-run",
                "--unit=jacquard-guard-7",
                &format!("--description=Jacquard connectivity guard: roll back to {OLD}"),
                "--on-active=90s",
                "--timer-property=AccuracySec=1s",
                "--timer-property=RemainAfterElapse=no",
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
            if argv[0] == "systemctl" && argv[1] == "is-active" {
                return inactive();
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
                "/run/current-system",     // readlink: previous
                "--unit=jacquard-guard-1", // arm
                "-p",                      // nix-env --set
                "-E",                      // systemd-run switch
                "is-active",               // disarm: has the guard fired?
                "stop",                    // disarm
                "/run/current-system",     // readlink: confirm
                "is-system-running",       // verify
                "--failed",
            ]
        );
        assert!(lines[1].contains(&format!("--set {OLD}")));
        assert!(lines[3].contains(&format!("{NEW}/bin/switch-to-configuration")));
        assert_eq!(lines[4], "systemctl is-active jacquard-guard-1.service");
        assert_eq!(lines[5], "systemctl stop jacquard-guard-1.timer");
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
        assert_eq!(lines[7], "systemctl stop jacquard-guard-1.timer");
        assert_eq!(lines.len(), 8);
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
                .any(|l| l.starts_with(&format!("{OLD}/sw/bin/nix-env")))
        );
    }

    #[test]
    fn reconnect_retries_until_it_gets_through() {
        let attempts = Cell::new(0);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{NEW}\n")),
            "systemctl" if argv[1] == "is-active" => inactive(),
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
        // The switch "succeeds" but current-system never moves to NEW: the
        // guard fired and finished, so its timer is unloaded.
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemctl" if argv[1] == "is-active" => inactive(),
            "systemctl" => exit(5, "Unit jacquard-guard-1.timer not loaded."),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(matches!(out, Outcome::RolledBackByGuard { .. }), "{out:?}");

        // Still rolling back: the timer is loaded (stop succeeds) but its
        // service runs. Reported as the guard's, with no second rollback.
        let running = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemctl" if argv[1] == "is-active" => Ok(crate::ExecOutput {
                code: Some(3),
                stdout: "activating\n".into(),
                stderr: String::new(),
            }),
            _ => ok(""),
        });
        let a = Nixos::new(&running, Duration::from_secs(1));
        let out = guarded_activate(&a, &running, &system(), &new(), &opts(60)).unwrap();
        assert!(matches!(out, Outcome::RolledBackByGuard { .. }), "{out:?}");
        assert!(
            !running
                .lines()
                .iter()
                .any(|l| l.starts_with(&format!("{OLD}/sw/bin/nix-env")))
        );
    }

    #[test]
    fn a_pending_guard_and_an_inactive_generation_is_a_failed_activation() {
        // NixOS: the switch reported success, the guard hadn't fired, yet
        // /run/current-system is still OLD.
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemctl" if argv[1] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(
            matches!(&out, Outcome::Failed { rolled_back: true, error, .. }
                if error.contains("the guard hadn't fired")),
            "{out:?}"
        );
        let lines = fake.lines();
        assert_eq!(
            lines[4..],
            [
                "systemctl is-active jacquard-guard-1.service".to_owned(),
                "systemctl stop jacquard-guard-1.timer".into(),
                "readlink /run/current-system".into(),
                format!("{OLD}/sw/bin/nix-env -p /nix/var/nix/profiles/system --set {OLD}"),
                format!(
                    "systemd-run -E LOCALE_ARCHIVE -E NIXOS_INSTALL_BOOTLOADER --collect \
                     --no-ask-password --pipe --quiet --service-type=exec \
                     --unit=jacquard-switch-to-configuration --wait \
                     {OLD}/bin/switch-to-configuration switch"
                ),
            ]
        );

        // rollback = never: reported failed, left as it is.
        let mut never = opts(60);
        never.rollback_on_failure = false;
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemctl" if argv[1] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &never).unwrap();
        assert!(
            matches!(
                out,
                Outcome::Failed {
                    rolled_back: false,
                    ..
                }
            ),
            "{out:?}"
        );
        assert_eq!(fake.lines().len(), 7);
    }

    #[test]
    fn darwin_reconnecting_inside_the_window_rolls_back_an_unfinished_activation() {
        // `activate` dies with the SSH session; the deployer reconnects
        // before the launchd job fires and removes it (pending).
        let darwin: Unit = serde_json::from_str(r#"{"id":"system","kind":"darwin"}"#).unwrap();
        const D0: &str = "/nix/store/d0-darwin-system";
        const D1: &str = "/nix/store/d1-darwin-system";
        let dropped = Cell::new(false);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{D0}\n")),
            a if a == format!("{D1}/activate") && !dropped.get() => {
                dropped.set(true);
                unreachable()
            }
            _ => ok(""),
        });
        let a = crate::Darwin::new(&fake, Duration::from_secs(1));
        let mut o = opts(60);
        o.kind = GuardKind::Launchd;
        let out = guarded_activate(&a, &fake, &darwin, &StorePath::new(D1).unwrap(), &o).unwrap();
        assert!(
            matches!(&out, Outcome::Failed { rolled_back: true, previous, .. } if previous.as_str() == D0),
            "{out:?}"
        );
        assert_eq!(
            fake.lines()[2..],
            [
                format!("{D1}/sw/bin/nix-env -p /nix/var/nix/profiles/system --set {D1}"),
                format!("{D1}/activate"),
                "launchctl remove jacquard-guard-1".into(),
                "readlink /run/current-system".into(),
                format!("{D0}/sw/bin/nix-env -p /nix/var/nix/profiles/system --set {D0}"),
                format!("{D0}/activate"),
            ]
        );

        // The job already ran (and removed itself): the guard rolled back.
        let fired = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{D0}\n")),
            "launchctl" if argv[1] == "remove" => {
                exit(3, "Could not find service \"jacquard-guard-1\" in domain")
            }
            _ => ok(""),
        });
        let a = crate::Darwin::new(&fired, Duration::from_secs(1));
        let out = guarded_activate(&a, &fired, &darwin, &StorePath::new(D1).unwrap(), &o).unwrap();
        assert!(matches!(out, Outcome::RolledBackByGuard { .. }), "{out:?}");
    }

    #[test]
    fn home_manager_reconnecting_inside_the_window_rolls_back_an_unfinished_activation() {
        let hm: Unit =
            serde_json::from_str(r#"{"id":"home","kind":"home-manager","user":"vg"}"#).unwrap();
        const H0: &str = "/nix/store/h0-home-manager-generation";
        const H1: &str = "/nix/store/h1-home-manager-generation";
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "printenv" => ok("/home/vg\n"),
            "readlink" => ok(&format!("{H0}\n")),
            "systemctl" if argv[2] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = crate::HomeManager::new(&fake, Duration::from_secs(1));
        let mut o = opts(60);
        o.kind = GuardKind::SystemdUser;
        let out = guarded_activate(&a, &fake, &hm, &StorePath::new(H1).unwrap(), &o).unwrap();
        assert!(
            matches!(
                &out,
                Outcome::Failed {
                    rolled_back: true,
                    ..
                }
            ),
            "{out:?}"
        );
        assert_eq!(
            fake.lines()[3..],
            [
                format!("{H1}/activate"),
                "systemctl --user is-active jacquard-guard-1.service".into(),
                "systemctl --user stop jacquard-guard-1.timer".into(),
                "printenv HOME".into(),
                "readlink /home/vg/.local/state/home-manager/gcroots/current-home".into(),
                format!("{H0}/activate"),
            ]
        );
    }

    #[test]
    fn home_manager_on_linux_uses_a_user_timer() {
        let hm: Unit =
            serde_json::from_str(r#"{"id":"home","kind":"home-manager","user":"vg"}"#).unwrap();
        assert_eq!(
            GuardKind::for_unit(&hm, false),
            Some(GuardKind::SystemdUser)
        );
        assert_eq!(GuardKind::for_unit(&hm, true), Some(GuardKind::Launchd));
        assert_eq!(
            GuardKind::for_unit(&system(), false),
            Some(GuardKind::Systemd)
        );
        let app: Unit =
            serde_json::from_str(r#"{"id":"app:a","kind":"app","runtime":"native"}"#).unwrap();
        assert_eq!(GuardKind::for_unit(&app, false), None);
        let to = StorePath::new("/nix/store/h1-home-manager-generation").unwrap();
        let cmd = Guard::arm_command(
            GuardKind::SystemdUser,
            &hm,
            "jacquard-guard-2",
            &to,
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(
            cmd.join(" "),
            "systemd-run --user --unit=jacquard-guard-2 \
             --description=Jacquard connectivity guard: roll back to /nix/store/h1-home-manager-generation \
             --on-active=30s --timer-property=AccuracySec=1s \
             --timer-property=RemainAfterElapse=no -- \
             /nix/store/h1-home-manager-generation/activate"
        );
        assert_eq!(
            Guard::disarm_command_for(GuardKind::SystemdUser, "jacquard-guard-2"),
            ["systemctl", "--user", "stop", "jacquard-guard-2.timer"]
        );
    }

    #[test]
    fn darwin_uses_a_self_removing_launchd_job() {
        let darwin: Unit = serde_json::from_str(r#"{"id":"system","kind":"darwin"}"#).unwrap();
        let to = StorePath::new("/nix/store/d1-darwin-system").unwrap();
        let cmd = Guard::arm_command(
            GuardKind::Launchd,
            &darwin,
            "jacquard-guard-3",
            &to,
            Duration::from_secs(90),
        )
        .unwrap();
        assert_eq!(
            cmd[..7],
            [
                "launchctl",
                "submit",
                "-l",
                "jacquard-guard-3",
                "--",
                "/bin/sh",
                "-c"
            ]
        );
        assert_eq!(
            cmd[7],
            "sleep 90 && /nix/store/d1-darwin-system/sw/bin/nix-env -p /nix/var/nix/profiles/system \
             --set /nix/store/d1-darwin-system && /nix/store/d1-darwin-system/activate; \
             launchctl remove jacquard-guard-3"
        );
        assert!(crate::quote::join(&cmd).is_ok());
        assert_eq!(
            Guard::disarm_command_for(GuardKind::Launchd, "jacquard-guard-3"),
            ["launchctl", "remove", "jacquard-guard-3"]
        );

        // The full guarded sequence on a darwin target.
        let cur = Cell::new("/nix/store/d0-darwin-system");
        let fake = Fake::new(move |argv| {
            if argv[0] == "readlink" {
                return ok(&format!("{}\n", cur.get()));
            }
            if argv[0] == "/nix/store/d1-darwin-system/activate" {
                cur.set("/nix/store/d1-darwin-system");
            }
            ok("")
        });
        let a = crate::Darwin::new(&fake, Duration::from_secs(1));
        let mut o = opts(60);
        o.kind = GuardKind::Launchd;
        let out = guarded_activate(&a, &fake, &darwin, &to, &o).unwrap();
        assert!(matches!(out, Outcome::Activated { .. }), "{out:?}");
        let lines = fake.lines();
        assert!(
            lines[1].starts_with("launchctl submit -l jacquard-guard-1"),
            "{lines:#?}"
        );
        assert!(lines[1].contains("/nix/store/d0-darwin-system/activate"));
        assert_eq!(lines[4], "launchctl remove jacquard-guard-1");
        // Agents and apps aren't guarded.
        let agent: Unit = serde_json::from_str(r#"{"id":"agent","kind":"agent"}"#).unwrap();
        assert!(
            Guard::arm_command(GuardKind::Systemd, &agent, "g", &to, Duration::from_secs(1))
                .is_err()
        );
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
