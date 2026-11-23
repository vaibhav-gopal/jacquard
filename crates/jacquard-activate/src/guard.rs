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
//! The reconnect rule ([`guarded_activate`]): the guard stays armed until
//! the new generation is confirmed active. After a dropped connection the
//! deployer first asks whether the activation is still running (NixOS's
//! switch has a unit of its own, [`Activator::in_progress`]) and what is
//! active. Once the new generation is active, the system is left to settle
//! ([`GuardOptions::settle`]) and its health checked, all with the guard
//! still armed; only a healthy generation is disarmed. An activation that
//! is over without the new generation active, or an unhealthy one, is
//! rolled back by the deployer with the guard still armed, then disarmed. One it can't see the end of
//! (darwin's and home-manager's `activate` run in the ssh session, and may
//! or may not outlive it) is waited on to the deadline, and the guard rolls
//! it back. The guard can't fire before its deadline (the target's timer
//! starts after the deployer's clock does), so before it a guard is pending
//! for certain; after it, its state is read on the target ([`GuardState`]).
//!
//! One [`Guard`], three timer backends ([`GuardKind`]):
//! - `nixos` units: a transient system timer (`systemd-run`);
//! - standalone `home-manager` units on Linux: a transient *user* timer
//!   (`systemd-run --user`) that runs the previous generation's `activate`;
//! - `darwin` units (and home-manager on macOS): a launchd job
//!   (`launchctl submit`) that sleeps out the window, restores the previous
//!   generation and removes itself. launchd has no timers, so this is the
//!   one guard that runs a `/bin/sh -c` script, built only from validated
//!   store paths through [`crate::quote`]. Removing the job kills whatever
//!   it runs, so it is removed only while it surely still sleeps: well
//!   before the deadline. Structural: unit-tested only.
//!
//! tend: Jacquard / Libraries / Activation / Connectivity guard

use std::thread;
use std::time::{Duration, Instant};

use jacquard_plan::{Unit, UnitSpec};

use crate::backends::{argv, failed, set_system_profile};
use crate::exec::{ExecError, Executor};
use crate::{ActivateError, ActivationReport, Activator, Health, StorePath, quote};

/// Timeout for the small guard commands themselves.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// A sensible [`GuardOptions::settle`].
pub const HEALTH_SETTLE: Duration = Duration::from_secs(5);

/// What the settle leaves before the guard's deadline: time for the health
/// check and the disarm after it (more than a launchd guard's
/// `2 × LAUNCHD_MARGIN`, inside which it is no longer removed).
pub const CONFIRM_MARGIN: Duration = Duration::from_secs(15);

/// A launchd guard is removed only while its deadline is more than twice
/// this far: the removal must reach the target (within this, with margin)
/// while the job still sleeps, or it kills the job's rollback part-way.
const LAUNCHD_MARGIN: Duration = Duration::from_secs(5);

/// How long past its deadline a guard that hasn't fired is waited for
/// before the deployer rolls back an activation that didn't take itself.
const FIRE_GRACE: Duration = Duration::from_secs(60);

/// How long the deployer waits for a guard's rollback to finish before it
/// reports what is active.
const ROLLBACK_WAIT: Duration = Duration::from_secs(15 * 60);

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

/// Where a guard is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardState {
    /// Armed and not fired (or stopped before it fired): nothing rolled back.
    Pending,
    /// Fired: its rollback is running.
    Running,
    /// Fired and finished (or gone).
    Finished,
}

/// The steps that restore `to` for `unit` (run by the guard, as root for
/// system units, as the user for home-manager). The system profile is set
/// with `to`'s own `nix-env`: the generation the guard restores is the one
/// that was running, so this is the Nix `nixos-rebuild` would have used.
fn rollback_steps(unit: &Unit, to: &StorePath) -> Result<Vec<Vec<String>>, ActivateError> {
    let set_profile = || set_system_profile(&to.join("sw/bin/nix-env"), to);
    Ok(match &unit.spec {
        UnitSpec::Nixos { .. } => vec![
            set_profile(),
            vec![to.join("bin/switch-to-configuration"), "switch".into()],
        ],
        UnitSpec::Darwin {} => vec![set_profile(), vec![to.join("activate")]],
        UnitSpec::HomeManager { .. } => vec![vec![to.join("activate")]],
        other => return Err(ActivateError::Unsupported(other.kind())),
    })
}

/// `systemctl [--user] <words>` for `kind`.
fn systemctl(kind: GuardKind, words: &[&str]) -> Vec<String> {
    let mut cmd = argv(&["systemctl"]);
    if kind == GuardKind::SystemdUser {
        cmd.push("--user".into());
    }
    cmd.extend(argv(words));
    cmd
}

/// An armed rollback timer on the target.
#[derive(Debug, Clone)]
pub struct Guard {
    name: String,
    kind: GuardKind,
    armed_at: Instant,
    window: Duration,
    /// Stopped (or removed) by [`Guard::disarm`]: a retry after a lost
    /// answer only reads the state.
    stopped: bool,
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
            GuardKind::Launchd => argv(&["launchctl", "remove", name]),
            _ => systemctl(kind, &["stop", &format!("{name}.timer")]),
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
            return Err(failed(exec, &cmd, out));
        }
        Ok(Self {
            name: name.to_owned(),
            kind,
            armed_at,
            window,
            stopped: false,
        })
    }

    /// The timer's base unit name (the launchd label).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// When the timer fires, at the earliest: it was started on the target
    /// after this clock started.
    pub fn deadline(&self) -> Instant {
        self.armed_at + self.window
    }

    /// The argv that stops the timer.
    pub fn disarm_command(&self) -> Vec<String> {
        Self::disarm_command_for(self.kind, &self.name)
    }

    /// `systemctl is-active <unit>`'s answer. One it can't give (no bus:
    /// empty stdout) is an error, never "fired".
    fn is_active(&self, exec: &dyn Executor, unit: &str) -> Result<String, ActivateError> {
        let cmd = systemctl(self.kind, &["is-active", unit]);
        let out = exec.run(&cmd, COMMAND_TIMEOUT)?;
        match out.stdout.trim() {
            s @ ("active" | "activating" | "deactivating" | "reloading" | "refreshing"
            | "inactive" | "failed") => Ok(s.to_owned()),
            _ => Err(failed(exec, &cmd, out)),
        }
    }

    /// What the guard's service says: `None` while it hasn't run
    /// (`inactive`), else whether its rollback runs or ended.
    fn service_state(&self, exec: &dyn Executor) -> Result<Option<GuardState>, ActivateError> {
        Ok(
            match self
                .is_active(exec, &format!("{}.service", self.name))?
                .as_str()
            {
                "inactive" => None,
                "failed" => Some(GuardState::Finished),
                _ => Some(GuardState::Running),
            },
        )
    }

    /// Where the guard is, without changing it. systemd: the timer (still
    /// loaded until it fired and finished), then its service. launchd:
    /// pending before the deadline (the job still sleeps), then whether the
    /// job is still there (`launchctl list`; it removes itself at the end).
    pub fn state(&self, exec: &dyn Executor) -> Result<GuardState, ActivateError> {
        if self.kind == GuardKind::Launchd {
            if self.stopped || Instant::now() < self.deadline() {
                return Ok(GuardState::Pending);
            }
            let out = exec.run(&argv(&["launchctl", "list", &self.name]), COMMAND_TIMEOUT)?;
            return Ok(if out.success() {
                GuardState::Running
            } else {
                GuardState::Finished
            });
        }
        let loaded = self.is_active(exec, &format!("{}.timer", self.name))? == "active";
        Ok(match self.service_state(exec)? {
            Some(state) => state,
            None if loaded => GuardState::Pending,
            None => GuardState::Finished,
        })
    }

    /// Stop the guard over a fresh connection, then say where it was:
    /// [`GuardState::Pending`] if it was stopped before it fired (nothing
    /// rolled back), else whether its rollback runs or ended.
    ///
    /// systemd: `systemctl stop` the timer first, then the service decides:
    /// a stop that finds no timer (exit 5) means it fired and finished
    /// (`RemainAfterElapse=no` unloads it then); a stop that worked and an
    /// `inactive` service mean pending; a running or failed service, fired.
    /// launchd: [`Guard::disarm_launchd`].
    pub fn disarm(&mut self, exec: &dyn Executor) -> Result<GuardState, ActivateError> {
        if self.kind == GuardKind::Launchd {
            return self.disarm_launchd(exec);
        }
        if !self.stopped {
            let cmd = self.disarm_command();
            let out = exec.run(&cmd, COMMAND_TIMEOUT)?;
            match out.code {
                Some(0) => self.stopped = true,
                Some(5) => return Ok(GuardState::Finished),
                _ => return Err(failed(exec, &cmd, out)),
            }
        }
        Ok(self.service_state(exec)?.unwrap_or(GuardState::Pending))
    }

    /// `launchctl remove` kills the job whatever it runs, so it is removed
    /// only while it surely still sleeps: with more than twice
    /// [`LAUNCHD_MARGIN`] to the deadline, and a timeout that ends a margin
    /// before it. Closer than that it is left to fire
    /// ([`GuardState::Running`]). A removal that finds no job before the
    /// deadline means an earlier removal of ours whose answer was lost took
    /// it (the job can't have run yet): pending.
    fn disarm_launchd(&mut self, exec: &dyn Executor) -> Result<GuardState, ActivateError> {
        if self.stopped {
            return Ok(GuardState::Pending);
        }
        let left = self.deadline().saturating_duration_since(Instant::now());
        if left <= LAUNCHD_MARGIN * 2 {
            return Ok(GuardState::Running);
        }
        let cmd = self.disarm_command();
        let out = exec.run(&cmd, left - LAUNCHD_MARGIN)?;
        if !out.success() {
            let list = exec.run(&argv(&["launchctl", "list", &self.name]), COMMAND_TIMEOUT)?;
            if list.success() {
                return Err(failed(exec, &cmd, out));
            }
        }
        self.stopped = true;
        Ok(GuardState::Pending)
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
    /// Wait this long after the new generation is confirmed active before
    /// the health check, so units that fail shortly after the switch are
    /// caught while the guard is still armed (bounded by the deadline:
    /// see [`CONFIRM_MARGIN`]).
    pub settle: Duration,
    /// Roll back right away when the activation itself fails.
    pub rollback_on_failure: bool,
}

/// How a guarded activation ended.
#[derive(Debug)]
pub enum Outcome {
    /// Switched, reconnected, healthy once settled, guard disarmed.
    Activated {
        /// The generation before.
        previous: StorePath,
        /// The activation.
        report: ActivationReport,
    },
    /// Switched and reconnected, but unhealthy once settled: rolled back
    /// to `previous` with the guard still armed (or left in place, with
    /// `rolled_back: false`, by policy), then disarmed.
    Unhealthy {
        /// The generation before.
        previous: StorePath,
        /// The activation.
        report: ActivationReport,
        /// What [`Activator::verify`] found.
        why: String,
        /// Whether we reactivated `previous`.
        rolled_back: bool,
    },
    /// The activation failed, or ended without the new generation active,
    /// and the previous generation was restored (or left in place, with
    /// `rolled_back: false`, by policy).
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

/// What one look at the target after the activation found.
#[derive(Debug)]
enum Seen {
    /// The activation may still run: keep the guard armed and look again.
    Waiting,
    /// The new generation is active (the guard is still armed).
    Active,
    /// The guard fired.
    Fired,
    /// The activation is over and the new generation isn't active (the
    /// guard is still armed and pending).
    NotActive(Option<StorePath>),
}

/// Activate `new` behind the connectivity guard: read the current
/// generation, arm the guard, switch, then reconnect until the new
/// generation is confirmed active (see the module docs for the rule),
/// settle, verify, and disarm only a healthy one.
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
    let mut guard = Guard::arm(exec, opts.kind, unit, &opts.name, &previous, opts.window)?;

    let report = match activator.activate(unit, new) {
        Ok(report) => Some(report),
        // The connection may have dropped because the switch changed the
        // network: whether that's fatal is what reconnecting finds out.
        Err(e) if e.is_unreachable() => None,
        Err(e) => {
            let error = e.to_string();
            return undo(activator, exec, &mut guard, unit, previous, opts, |p| {
                failed_outcome(p, error, opts)
            });
        }
    };

    // Reconnect: every look is a fresh ssh connection.
    loop {
        let seen = match retrying(guard.deadline(), opts.retry, || {
            observe(activator, exec, &guard, unit, new, report.is_some())
        })? {
            Ok(seen) => seen,
            Err(detail) => return Ok(Outcome::Unreachable { previous, detail }),
        };
        match seen {
            Seen::Waiting => thread::sleep(opts.retry),
            Seen::Active => break,
            Seen::Fired => {
                let current = wait_for_guard(activator, exec, &guard, unit, opts.retry)?;
                return Ok(Outcome::RolledBackByGuard { previous, current });
            }
            Seen::NotActive(current) => {
                let error = format!(
                    "{new} isn't active after the activation (active: {})",
                    current.as_ref().map_or("nothing", StorePath::as_str)
                );
                return undo(activator, exec, &mut guard, unit, previous, opts, |p| {
                    failed_outcome(p, error, opts)
                });
            }
        }
    }

    // The new generation is active and the guard still armed: let the
    // system settle, judge its health, and only then disarm. A unit that
    // fails shortly after the switch is caught while the guard can still
    // undo the generation.
    thread::sleep(settle_time(&guard, opts.settle));
    let health = match retrying(guard.deadline(), opts.retry, || activator.verify(unit))? {
        Ok(health) => health,
        Err(detail) => return Ok(Outcome::Unreachable { previous, detail }),
    };
    let report = match report {
        Some(r) => r,
        None => ActivationReport {
            path: new.clone(),
            elapsed: guard.armed_at.elapsed(),
            log: "(connection dropped during the switch; confirmed active afterwards)".into(),
        },
    };
    if let Health::Unhealthy(why) = health {
        return undo(
            activator,
            exec,
            &mut guard,
            unit,
            previous,
            opts,
            |previous| Outcome::Unhealthy {
                previous,
                report,
                why,
                rolled_back: opts.rollback_on_failure,
            },
        );
    }
    let deadline = guard.deadline();
    match retrying(deadline, opts.retry, || guard.disarm(exec))? {
        Ok(GuardState::Pending) => Ok(Outcome::Activated { previous, report }),
        Ok(GuardState::Running | GuardState::Finished) => {
            let current = wait_for_guard(activator, exec, &guard, unit, opts.retry)?;
            Ok(Outcome::RolledBackByGuard { previous, current })
        }
        Err(detail) => Ok(Outcome::Unreachable { previous, detail }),
    }
}

/// How long to let the system settle before the health check: `settle`,
/// but never into the last [`CONFIRM_MARGIN`] before the guard's deadline,
/// which the check and the disarm after it need.
fn settle_time(guard: &Guard, settle: Duration) -> Duration {
    let left = guard.deadline().saturating_duration_since(Instant::now());
    settle.min(left.saturating_sub(CONFIRM_MARGIN))
}

/// Run `f` until it reaches the target: an unreachable target is retried
/// every `retry` until the guard's `deadline`, then is `Err(detail)`, the
/// last connection error (the guard rolls back by itself).
fn retrying<T>(
    deadline: Instant,
    retry: Duration,
    mut f: impl FnMut() -> Result<T, ActivateError>,
) -> Result<Result<T, String>, ActivateError> {
    loop {
        match f() {
            Ok(t) => return Ok(Ok(t)),
            Err(ActivateError::Exec(ExecError::Unreachable { detail, .. })) => {
                if Instant::now() + retry >= deadline {
                    return Ok(Err(detail));
                }
                thread::sleep(retry);
            }
            Err(e) => return Err(e),
        }
    }
}

/// One look at the target after the activation (`returned`: it returned,
/// so it is over). It changes nothing: the guard stays armed.
fn observe(
    activator: &dyn Activator,
    exec: &dyn Executor,
    guard: &Guard,
    unit: &Unit,
    new: &StorePath,
    returned: bool,
) -> Result<Seen, ActivateError> {
    let now = Instant::now();
    if now >= guard.deadline() && guard.state(exec)? != GuardState::Pending {
        return Ok(Seen::Fired);
    }
    let running = if returned {
        Some(false)
    } else {
        activator.in_progress(unit)?
    };
    if running == Some(true) {
        return Ok(Seen::Waiting);
    }
    let current = activator.current(unit)?;
    if current.as_ref() == Some(new) {
        return Ok(Seen::Active);
    }
    if running == Some(false) || now >= guard.deadline() + FIRE_GRACE {
        return Ok(Seen::NotActive(current));
    }
    Ok(Seen::Waiting)
}

/// [`Outcome::Failed`] after [`undo`].
fn failed_outcome(previous: StorePath, error: String, opts: &GuardOptions) -> Outcome {
    Outcome::Failed {
        previous,
        error,
        rolled_back: opts.rollback_on_failure,
    }
}

/// The generation failed, didn't take or is unhealthy: roll back to
/// `previous` with the guard still armed (if that fails or the connection
/// drops, the guard does it), then disarm, and say so with `outcome`. If
/// the machine can't be reached to disarm, the guard restores `previous`
/// once more, which changes nothing. A guard that already fired is left to
/// finish instead of racing it ([`Outcome::RolledBackByGuard`]).
fn undo(
    activator: &dyn Activator,
    exec: &dyn Executor,
    guard: &mut Guard,
    unit: &Unit,
    previous: StorePath,
    opts: &GuardOptions,
    outcome: impl FnOnce(StorePath) -> Outcome,
) -> Result<Outcome, ActivateError> {
    if Instant::now() >= guard.deadline() && guard.state(exec)? != GuardState::Pending {
        let current = wait_for_guard(activator, exec, guard, unit, opts.retry)?;
        return Ok(Outcome::RolledBackByGuard { previous, current });
    }
    if opts.rollback_on_failure {
        activator.rollback(unit, &previous)?;
    }
    let _ = guard.disarm(exec);
    Ok(outcome(previous))
}

/// Wait (up to [`ROLLBACK_WAIT`]) for a guard that fired to finish its
/// rollback, then read what is active.
fn wait_for_guard(
    activator: &dyn Activator,
    exec: &dyn Executor,
    guard: &Guard,
    unit: &Unit,
    retry: Duration,
) -> Result<Option<StorePath>, ActivateError> {
    let until = Instant::now() + ROLLBACK_WAIT;
    while Instant::now() < until {
        match guard.state(exec) {
            Ok(GuardState::Finished) => break,
            Ok(_) => {}
            Err(e) if e.is_unreachable() => {}
            Err(e) => return Err(e),
        }
        thread::sleep(retry);
    }
    activator.current(unit)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;
    use crate::Nixos;
    use crate::fake::{Fake, exit, inactive, ok, unreachable};

    const NEW: &str = "/nix/store/new-nixos-system";
    const OLD: &str = "/nix/store/old-nixos-system";
    const NIX_ENV: &str = "/run/current-system/sw/bin/nix-env";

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

    /// `systemctl is-active` printing `state`.
    fn state(state: &str) -> Result<crate::ExecOutput, ExecError> {
        Ok(crate::ExecOutput {
            code: Some(if state == "active" { 0 } else { 3 }),
            stdout: format!("{state}\n"),
            stderr: String::new(),
        })
    }

    /// The NixOS switch of `path`, as [`Nixos`] runs it.
    fn switch(path: &str) -> String {
        format!(
            "systemd-run -E LOCALE_ARCHIVE -E NIXOS_INSTALL_BOOTLOADER --collect \
             --no-ask-password --pipe --quiet --service-type=exec \
             --unit=jacquard-switch-to-configuration --wait \
             {path}/bin/switch-to-configuration switch"
        )
    }

    fn rolled_back_by_us(lines: &[String], to: &str) -> bool {
        lines.iter().any(|l| l.ends_with(&format!("--set {to}")))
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
    /// switched to, whose guard stays pending, and whose system state is
    /// `health` (`systemctl is-system-running`).
    fn target(current: &'static str, health: &'static str) -> Fake {
        let cur = Cell::new(current);
        Fake::new(move |argv| {
            if argv[0] == "readlink" {
                return ok(&format!("{}\n", cur.get()));
            }
            if argv[0] == "systemctl" && argv[1] == "is-active" {
                return inactive();
            }
            if argv[0] == "systemctl" && argv[1] == "is-system-running" {
                return state(health);
            }
            if argv[0] == "systemctl" && argv[1] == "--failed" {
                return ok("jacquard-fails.service loaded failed failed\n");
            }
            if argv[0] == "systemd-run" && argv.iter().any(|a| a.starts_with(NEW)) {
                cur.set(NEW);
            }
            ok("")
        })
    }

    #[test]
    fn happy_path_settles_verifies_then_disarms() {
        let fake = target(OLD, "running");
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(90)).unwrap();
        assert!(
            matches!(&out, Outcome::Activated { previous, .. } if previous.as_str() == OLD),
            "{out:?}"
        );
        let lines = fake.lines();
        assert!(lines[1].starts_with("systemd-run --unit=jacquard-guard-1"));
        assert!(lines[1].contains(&format!("--set {OLD}")));
        assert_eq!(
            lines[2..],
            [
                format!("test -x {NIX_ENV}"),
                format!("{NIX_ENV} -p /nix/var/nix/profiles/system --set {NEW}"),
                switch(NEW),
                // The switch returned: what's active, then (after the
                // settle) health, with the guard still armed; only then
                // disarm (stop first, then the service says it hadn't
                // fired).
                "readlink /run/current-system".into(),
                "systemctl is-system-running".into(),
                "systemctl stop jacquard-guard-1.timer".into(),
                "systemctl is-active jacquard-guard-1.service".into(),
            ]
        );
    }

    #[test]
    fn the_health_check_waits_out_the_settle() {
        // A unit that fails a moment after the switch must be seen: the
        // health check comes a settle after the generation is confirmed.
        let confirmed = Rc::new(Cell::new(None));
        let checked = Rc::new(Cell::new(None));
        let (c, k) = (Rc::clone(&confirmed), Rc::clone(&checked));
        let cur = Cell::new(OLD);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => {
                if cur.get() == NEW {
                    c.set(Some(Instant::now()));
                }
                ok(&format!("{}\n", cur.get()))
            }
            "systemd-run" if argv.iter().any(|a| a.starts_with(NEW)) => {
                cur.set(NEW);
                ok("")
            }
            "systemctl" if argv[1] == "is-system-running" => {
                k.set(Some(Instant::now()));
                state("running")
            }
            "systemctl" if argv[1] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let mut o = opts(90);
        o.settle = Duration::from_millis(200);
        let out = guarded_activate(&a, &fake, &system(), &new(), &o).unwrap();
        assert!(matches!(out, Outcome::Activated { .. }), "{out:?}");
        let waited = checked.get().unwrap() - confirmed.get().unwrap();
        assert!(waited >= o.settle, "{waited:?}");
    }

    #[test]
    fn the_settle_leaves_the_check_and_disarm_their_margin() {
        let fake = Fake::new(|_| ok(""));
        let g = |secs| {
            Guard::arm(
                &fake,
                GuardKind::Systemd,
                &system(),
                "g",
                &StorePath::new(OLD).unwrap(),
                Duration::from_secs(secs),
            )
            .unwrap()
        };
        let settle = Duration::from_secs(5);
        assert_eq!(settle_time(&g(90), settle), settle);
        let near = settle_time(&g(18), settle);
        assert!(near <= Duration::from_secs(3), "{near:?}");
        assert_eq!(settle_time(&g(10), settle), Duration::ZERO);
    }

    #[test]
    fn an_unhealthy_generation_is_rolled_back_with_the_guard_armed() {
        let fake = target(OLD, "degraded");
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(90)).unwrap();
        assert!(
            matches!(&out, Outcome::Unhealthy { previous, why, rolled_back: true, .. }
                if previous.as_str() == OLD && why.contains("jacquard-fails.service")),
            "{out:?}"
        );
        assert_eq!(
            fake.lines()[5..],
            [
                "readlink /run/current-system".to_owned(),
                "systemctl is-system-running".into(),
                "systemctl --failed --plain --no-legend".into(),
                // The rollback, before the guard is touched.
                format!("test -x {NIX_ENV}"),
                format!("{NIX_ENV} -p /nix/var/nix/profiles/system --set {OLD}"),
                switch(OLD),
                "systemctl stop jacquard-guard-1.timer".into(),
                "systemctl is-active jacquard-guard-1.service".into(),
            ]
        );

        // rollback = never: reported unhealthy, left in place, disarmed.
        let fake = target(OLD, "degraded");
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let mut never = opts(90);
        never.rollback_on_failure = false;
        let out = guarded_activate(&a, &fake, &system(), &new(), &never).unwrap();
        assert!(
            matches!(
                out,
                Outcome::Unhealthy {
                    rolled_back: false,
                    ..
                }
            ),
            "{out:?}"
        );
        let lines = fake.lines();
        assert!(!rolled_back_by_us(&lines, OLD), "{lines:#?}");
        assert_eq!(
            lines.last().unwrap(),
            "systemctl is-active jacquard-guard-1.service"
        );
    }

    #[test]
    fn a_target_lost_after_confirming_leaves_the_guard_armed() {
        // Active, then unreachable for the health check until the
        // deadline: the guard rolls back, the deployer never disarms.
        let cur = Cell::new(OLD);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{}\n", cur.get())),
            "systemd-run" if argv.iter().any(|a| a.starts_with(NEW)) => {
                cur.set(NEW);
                ok("")
            }
            "systemctl" if argv[1] == "is-system-running" => unreachable(),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(1)).unwrap();
        assert!(matches!(out, Outcome::Unreachable { .. }), "{out:?}");
        assert!(!fake.lines().iter().any(|l| l.contains(" stop ")));
    }

    #[test]
    fn failed_switch_rolls_back_with_the_guard_armed_then_disarms() {
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemd-run" if argv.iter().any(|a| a.starts_with(NEW)) => exit(4, "unit foo failed"),
            "systemctl" if argv[1] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(90)).unwrap();
        assert!(
            matches!(&out, Outcome::Failed { rolled_back: true, error, .. } if error.contains("unit foo failed")),
            "{out:?}"
        );
        assert_eq!(
            fake.lines()[5..],
            [
                format!("test -x {NIX_ENV}"),
                format!("{NIX_ENV} -p /nix/var/nix/profiles/system --set {OLD}"),
                switch(OLD),
                "systemctl stop jacquard-guard-1.timer".into(),
                "systemctl is-active jacquard-guard-1.service".into(),
            ]
        );
    }

    #[test]
    fn unreachable_after_switch_leaves_the_guard_armed() {
        let switched = Cell::new(false);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            _ if switched.get() => unreachable(),
            "readlink" => ok(&format!("{OLD}\n")),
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
        // No explicit rollback or disarm was attempted: the timer does it.
        let lines = fake.lines();
        assert!(!rolled_back_by_us(&lines, OLD), "{lines:#?}");
        assert!(!lines.iter().any(|l| l.contains(" stop ")));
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
        assert!(matches!(out, Outcome::Activated { .. }), "{out:?}");
        let stops = fake.lines().iter().filter(|l| l.contains("stop")).count();
        assert_eq!(stops, 3);
    }

    #[test]
    fn a_dropped_connection_waits_for_the_nixos_switch_to_end() {
        // The ssh session running the switch dies; its unit runs on, and
        // /run/current-system moves to NEW before the switch ends.
        let looks = Cell::new(0);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" if looks.get() == 0 => ok(&format!("{OLD}\n")),
            "readlink" => ok(&format!("{NEW}\n")),
            "systemd-run" if argv.iter().any(|a| a.starts_with(NEW)) => unreachable(),
            "systemctl"
                if argv.get(2).map(String::as_str)
                    == Some("jacquard-switch-to-configuration.service") =>
            {
                looks.set(looks.get() + 1);
                state(if looks.get() < 3 {
                    "active"
                } else {
                    "inactive"
                })
            }
            "systemctl" if argv[1] == "is-active" => inactive(),
            "systemctl" => ok("running\n"),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(
            matches!(&out, Outcome::Activated { report, .. }
                if report.log.contains("connection dropped")),
            "{out:?}"
        );
        let lines = fake.lines();
        let asked = |l: &String| l.contains("jacquard-switch-to-configuration.service");
        let last_ask = lines.iter().rposition(asked).unwrap();
        let stop = lines.iter().position(|l| l.contains(" stop ")).unwrap();
        // Three looks while the switch ran, and only then a disarm.
        assert_eq!(lines.iter().filter(|l| asked(l)).count(), 3);
        assert!(last_ask < stop, "{lines:#?}");
    }

    #[test]
    fn detects_a_guard_that_already_fired() {
        // The switch "succeeded" past the deadline but current-system is
        // OLD: the guard fired. Finished (timer unloaded, service inactive
        // or failed), or still running: the deployer waits for it and
        // never rolls back itself.
        for service in [
            vec!["inactive"],
            vec!["failed"],
            vec!["activating", "active", "inactive"],
        ] {
            let polls = Cell::new(0);
            let fake = Fake::new(move |argv| match argv[0].as_str() {
                "readlink" => ok(&format!("{OLD}\n")),
                "systemctl" if argv[2].ends_with(".timer") => inactive(),
                "systemctl" if argv[2] == "jacquard-guard-1.service" => {
                    let i = polls.get().min(service.len() - 1);
                    polls.set(polls.get() + 1);
                    state(service[i])
                }
                _ => ok(""),
            });
            let a = Nixos::new(&fake, Duration::from_secs(1));
            let out = guarded_activate(&a, &fake, &system(), &new(), &opts(0)).unwrap();
            assert!(
                matches!(&out, Outcome::RolledBackByGuard { current: Some(c), .. } if c.as_str() == OLD),
                "{out:?}"
            );
            let lines = fake.lines();
            assert!(!rolled_back_by_us(&lines, OLD), "{lines:#?}");
            assert!(!lines.iter().any(|l| l.contains(" stop ")), "{lines:#?}");
        }
    }

    #[test]
    fn an_activation_that_ended_without_taking_is_rolled_back_with_the_guard_armed() {
        // NixOS: the switch reported success, the guard can't have fired
        // yet, and /run/current-system is still OLD.
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemctl" if argv[1] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(
            matches!(&out, Outcome::Failed { rolled_back: true, error, .. }
                if error.contains("isn't active after the activation")),
            "{out:?}"
        );
        assert_eq!(
            fake.lines()[5..],
            [
                "readlink /run/current-system".to_owned(),
                // The rollback runs first, with the guard still armed.
                format!("test -x {NIX_ENV}"),
                format!("{NIX_ENV} -p /nix/var/nix/profiles/system --set {OLD}"),
                switch(OLD),
                "systemctl stop jacquard-guard-1.timer".into(),
                "systemctl is-active jacquard-guard-1.service".into(),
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
        assert_eq!(fake.lines().len(), 8);
    }

    #[test]
    fn disarm_stops_first_then_reads_the_service() {
        let guard = |fake: &Fake| {
            Guard::arm(
                fake,
                GuardKind::Systemd,
                &system(),
                "g",
                &StorePath::new(OLD).unwrap(),
                Duration::from_secs(60),
            )
            .unwrap()
        };
        // is-active can't be reached after the stop worked: the retry
        // doesn't stop again (a stopped transient timer is gone, and a
        // second stop would read as "fired"), it asks the service.
        let asked = Cell::new(0);
        let fake = Fake::new(move |argv| match argv[1].as_str() {
            "is-active" => {
                asked.set(asked.get() + 1);
                if asked.get() == 1 {
                    unreachable()
                } else {
                    inactive()
                }
            }
            _ => ok(""),
        });
        let mut g = guard(&fake);
        assert!(g.disarm(&fake).unwrap_err().is_unreachable());
        assert_eq!(g.disarm(&fake).unwrap(), GuardState::Pending);
        assert_eq!(
            fake.lines()[1..],
            [
                "systemctl stop g.timer",
                "systemctl is-active g.service",
                "systemctl is-active g.service",
            ]
        );

        // The timer is gone (exit 5): fired and finished.
        let gone = Fake::new(|argv| match argv[1].as_str() {
            "stop" => exit(5, "Failed to stop g.timer: Unit g.timer not loaded."),
            _ => ok(""),
        });
        assert_eq!(guard(&gone).disarm(&gone).unwrap(), GuardState::Finished);
        // The service runs or failed: fired.
        for (s, want) in [
            ("activating", GuardState::Running),
            ("failed", GuardState::Finished),
        ] {
            let fake = Fake::new(move |argv| match argv[1].as_str() {
                "is-active" => state(s),
                _ => ok(""),
            });
            assert_eq!(guard(&fake).disarm(&fake).unwrap(), want, "{s}");
        }
        // No answer from systemctl (no bus) isn't "fired", nor is a stop
        // that failed for another reason.
        let mute = Fake::new(|argv| match argv[1].as_str() {
            "is-active" => ok(""),
            _ => ok(""),
        });
        assert!(guard(&mute).disarm(&mute).is_err());
        let nobus = Fake::new(|argv| match argv[1].as_str() {
            "stop" => exit(1, "Failed to connect to bus"),
            _ => ok(""),
        });
        assert!(guard(&nobus).disarm(&nobus).is_err());
    }

    #[test]
    fn darwin_waits_for_an_activation_it_cant_see_the_end_of() {
        // `activate` loses its ssh session; whether it runs on can't be
        // asked. It does, and finishes before the deadline: the deployer
        // keeps the guard armed until /run/current-system is D1.
        let darwin: Unit = serde_json::from_str(r#"{"id":"system","kind":"darwin"}"#).unwrap();
        const D0: &str = "/nix/store/d0-darwin-system";
        const D1: &str = "/nix/store/d1-darwin-system";
        let looks = Cell::new(0);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => {
                looks.set(looks.get() + 1);
                ok(&format!("{}\n", if looks.get() < 4 { D0 } else { D1 }))
            }
            a if a == format!("{D1}/activate") => unreachable(),
            _ => ok(""),
        });
        let a = crate::Darwin::new(&fake, Duration::from_secs(1));
        let mut o = opts(60);
        o.kind = GuardKind::Launchd;
        let out = guarded_activate(&a, &fake, &darwin, &StorePath::new(D1).unwrap(), &o).unwrap();
        assert!(matches!(out, Outcome::Activated { .. }), "{out:?}");
        let lines = fake.lines();
        assert!(!rolled_back_by_us(&lines, D0), "{lines:#?}");
        let remove = lines
            .iter()
            .position(|l| l.starts_with("launchctl remove"))
            .unwrap();
        assert_eq!(
            lines[remove - 5..=remove],
            [
                format!("{D1}/activate"),
                "readlink /run/current-system".into(),
                "readlink /run/current-system".into(),
                "readlink /run/current-system".into(),
                // Verified with the job still there, then removed.
                "test /run/current-system -ef /nix/var/nix/profiles/system".into(),
                "launchctl remove jacquard-guard-1".into(),
            ]
        );

        // It never finishes: at the deadline the launchd job rolls back
        // (`launchctl list` sees it, then not), and the deployer neither
        // removes the job (that would kill its rollback) nor rolls back.
        let listed = Cell::new(0);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{D0}\n")),
            a if a == format!("{D1}/activate") => unreachable(),
            "launchctl" if argv[1] == "list" => {
                listed.set(listed.get() + 1);
                if listed.get() < 3 {
                    ok("")
                } else {
                    exit(113, "Could not find service")
                }
            }
            _ => ok(""),
        });
        let a = crate::Darwin::new(&fake, Duration::from_secs(1));
        let mut o = opts(0);
        o.kind = GuardKind::Launchd;
        let out = guarded_activate(&a, &fake, &darwin, &StorePath::new(D1).unwrap(), &o).unwrap();
        assert!(matches!(out, Outcome::RolledBackByGuard { .. }), "{out:?}");
        let lines = fake.lines();
        assert!(!rolled_back_by_us(&lines, D0), "{lines:#?}");
        assert!(
            !lines.iter().any(|l| l.starts_with("launchctl remove")),
            "{lines:#?}"
        );
    }

    #[test]
    fn launchd_is_removed_only_while_it_surely_sleeps() {
        let darwin: Unit = serde_json::from_str(r#"{"id":"system","kind":"darwin"}"#).unwrap();
        let to = StorePath::new("/nix/store/d0-darwin-system").unwrap();
        let guard = |fake: &Fake, secs: u64| {
            Guard::arm(
                fake,
                GuardKind::Launchd,
                &darwin,
                "g",
                &to,
                Duration::from_secs(secs),
            )
            .unwrap()
        };
        // Close to the deadline: left to fire, not removed.
        let fake = Fake::new(|_| ok(""));
        assert_eq!(guard(&fake, 3).disarm(&fake).unwrap(), GuardState::Running);
        assert_eq!(fake.lines().len(), 1);
        // A removal whose answer was lost: the retry finds no job, which
        // before the deadline means ours took it.
        let fake = Fake::new(|argv| match argv[1].as_str() {
            "remove" => exit(3, "Could not find service \"g\" in domain for root"),
            "list" => exit(113, "Could not find service \"g\" in domain for root"),
            _ => ok(""),
        });
        assert_eq!(guard(&fake, 60).disarm(&fake).unwrap(), GuardState::Pending);
        // A removal that failed while the job is still there is an error.
        let fake = Fake::new(|argv| match argv[1].as_str() {
            "remove" => exit(1, "Operation not permitted"),
            _ => ok(""),
        });
        assert!(guard(&fake, 60).disarm(&fake).is_err());
    }

    #[test]
    fn home_manager_that_ended_without_taking_is_rolled_back_before_disarming() {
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
                "printenv HOME".into(),
                "readlink /home/vg/.local/state/home-manager/gcroots/current-home".into(),
                format!("{H0}/activate"),
                "systemctl --user stop jacquard-guard-1.timer".into(),
                "systemctl --user is-active jacquard-guard-1.service".into(),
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
        assert_eq!(
            lines[5..],
            [
                "readlink /run/current-system",
                "test /run/current-system -ef /nix/var/nix/profiles/system",
                "launchctl remove jacquard-guard-1",
            ]
        );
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
        assert_eq!(
            fake.lines(),
            [
                "readlink /run/current-system",
                "test -e /run/current-system"
            ]
        );
    }
}
