//! The connectivity guard (DESIGN.md §13.6, §13.8), deploy-rs style.
//!
//! Before a `system` switch, a transient systemd timer is started on the
//! target that, when it fires, rolls the system back to the generation that
//! was active before. After the switch the deployer opens a *new* connection
//! and stops the timer. If the switch broke connectivity, the deployer can't
//! get back in, the timer fires, and the machine undoes the change itself.
//!
//! The guard window starts before the switch, so it must cover the switch,
//! the settle and the confirmation ([`check_window`] refuses one too short
//! to confirm anything and warns about one that leaves the switch little).
//! If a slow switch outlives it, the guard rolls back and the deployer
//! reports that: failing safe rather than leaving an unconfirmed generation.
//!
//! The reconnect rule ([`guarded_activate`]): the guard stays armed until
//! the new generation is confirmed active. After a dropped connection the
//! deployer first asks whether the activation is still running (NixOS's
//! switch has a unit of its own, [`Activator::in_progress`]) and what is
//! active. darwin's `activate` runs in the ssh session and may or may not
//! outlive it, but links `/run/current-system` last, so that link reading
//! the new generation confirms it. home-manager's `activate` moves its
//! `current-home` part-way ([`Activator::current_marks_completion`]), so
//! after a dropped connection nothing confirms it: it is waited on to the
//! deadline and the guard rolls it back. Once the new generation is
//! confirmed, the system is left to settle ([`GuardOptions::settle`]) and
//! its health checked, all with the guard still armed; only a healthy
//! generation is disarmed. The guard can't fire before its deadline (the
//! target's timer starts after the deployer's clock does), so before it a
//! guard is pending for certain; after it, its state is read on the target
//! ([`GuardState`]), and a systemd timer that hasn't fired yet still reads
//! pending.
//!
//! An activation that is over without the new generation active, or an
//! unhealthy one, is rolled back by the deployer (`undo`) under a *fresh*
//! guard armed first, with the first guard stopped before the rollback
//! starts: a rollback begun near the first guard's deadline (or past it,
//! with its timer not yet fired) would otherwise race it, and darwin and
//! home-manager would run two `activate`s at once. The fresh guard fires
//! no earlier than a full window after the first's deadline, so when both
//! are left armed (the target lost right after the fresh arm, a stop that
//! fails) the first's rollback has a window to finish before the fresh one
//! restores the same generation once more. A first guard that fired before
//! it could be stopped is left to finish instead. Arming is idempotent: an
//! arm whose answer was lost is retried, and a guard of its name already
//! on the target counts as armed.
//!
//! Every guard that may still be on the target when the deployer is done
//! (never stopped, a stop that failed, one that fired and still runs) is
//! listed in [`Guarded::left`], with what is known of it; an error that
//! stops the deployer with a guard there ends in [`Outcome::Interrupted`].
//! A guard that is gone while the previous generation isn't active is
//! [`Outcome::NotRestored`], never [`Outcome::RolledBackByGuard`].
//!
//! One [`Guard`], three timer backends ([`GuardKind`]):
//! - `nixos` units: a transient system timer (`systemd-run`);
//! - standalone `home-manager` units on Linux: a transient *user* timer
//!   (`systemd-run --user`) that runs the previous generation's `activate`.
//!   It lives in the user's manager, which stops with the user's last
//!   session unless lingering is on, so it is armed only where lingering
//!   is on ([`check_linger`]);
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

use crate::backends::{argv, failed, first_executable, set_system_profile};
use crate::exec::{ExecError, Executor};
use crate::{ActivateError, ActivationReport, Activator, Health, NIX_ENVS, StorePath, quote};

/// Timeout for the small guard commands themselves.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// What every guard's name starts with (push mode's and the agent's
/// alike), so a guard left on a target can be found ([`leftover`]).
pub const NAME_PREFIX: &str = "jacquard-guard-";

/// A guard name, unique per deploy: [`NAME_PREFIX`] and the time in ms.
pub fn new_name() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    format!("{NAME_PREFIX}{ms}")
}

/// A sensible [`GuardOptions::settle`].
pub const HEALTH_SETTLE: Duration = Duration::from_secs(5);

/// What the settle leaves before the guard's deadline: time for the health
/// check and the disarm after it (more than a launchd guard's
/// `2 × LAUNCHD_MARGIN`, inside which it is no longer removed).
pub const CONFIRM_MARGIN: Duration = Duration::from_secs(15);

/// A launchd guard is removed only while its deadline is more than twice
/// this far: the removal must reach the target (within this, with margin)
/// while the job still sleeps, or it kills the job's rollback part-way.
/// (Shorter in unit tests, which can't wait out seconds.)
const LAUNCHD_MARGIN: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(5)
};

/// How long past its deadline a guard that hasn't fired is waited for
/// before the deployer rolls back an activation that didn't take itself.
/// (Shorter in unit tests.)
const FIRE_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(60)
};

/// How long the deployer waits for a guard's rollback to finish before it
/// reports what is active.
const ROLLBACK_WAIT: Duration = Duration::from_secs(15 * 60);

/// What [`check_window`] allows for the activation itself: a NixOS switch
/// that restarts a few services, or a darwin or home-manager `activate`,
/// typically takes well under a minute.
pub const SWITCH_ESTIMATE: Duration = Duration::from_secs(60);

/// Whether a guard `window` leaves room for the switch, the `settle` and
/// the confirmation after it. `Err`: shorter than `settle` +
/// [`CONFIRM_MARGIN`], so the guard rolls back before even an instant
/// switch could be confirmed, and every deploy would fail: refused.
/// `Ok(Some(warning))`: shorter than that plus [`SWITCH_ESTIMATE`], so a
/// switch of usual length may outlast it (the guard then rolls back, which
/// fails safe): allowed, with a warning. `Ok(None)`: enough.
pub fn check_window(window: Duration, settle: Duration) -> Result<Option<String>, String> {
    let confirm = settle + CONFIRM_MARGIN;
    if window < confirm {
        return Err(format!(
            "the guard window ({}s) is shorter than the settle ({}s) plus the {}s the health \
             check and the disarm need: the guard would roll back every deploy; use at least {}s",
            window.as_secs(),
            settle.as_secs(),
            CONFIRM_MARGIN.as_secs(),
            confirm.as_secs()
        ));
    }
    let left = window - confirm;
    Ok((left < SWITCH_ESTIMATE).then(|| {
        format!(
            "the guard window ({}s) leaves {}s for the switch after the settle ({}s) and the \
             confirmation ({}s); a slower switch is rolled back by the guard ({}s or more avoids that)",
            window.as_secs(),
            left.as_secs(),
            settle.as_secs(),
            CONFIRM_MARGIN.as_secs(),
            (confirm + SWITCH_ESTIMATE).as_secs()
        )
    }))
}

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
/// system units, as the user for home-manager), setting the system profile
/// with `nix_env` ([`Guard::rollback_nix_envs`]; home-manager's `activate`
/// sets its own profile and needs none).
fn rollback_steps(
    unit: &Unit,
    to: &StorePath,
    nix_env: Option<&str>,
) -> Result<Vec<Vec<String>>, ActivateError> {
    let set_profile = || {
        nix_env
            .map(|n| set_system_profile(n, to))
            .ok_or_else(|| ActivateError::NoNixEnv {
                target: "the guard's rollback".into(),
                looked: "(none given)".into(),
            })
    };
    Ok(match &unit.spec {
        UnitSpec::Nixos { .. } => vec![
            set_profile()?,
            vec![to.join("bin/switch-to-configuration"), "switch".into()],
        ],
        UnitSpec::Darwin {} => vec![set_profile()?, vec![to.join("activate")]],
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

/// What the deployer knows of a guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    /// Not armed (yet, or its arm failed and nothing of its name is there).
    Unarmed,
    /// Armed, or maybe armed (an arm whose answer was lost), and not seen
    /// to fire: it restores its generation at its deadline.
    Armed,
    /// Stopped before it fired.
    Stopped,
    /// Seen fired (or, launchd, too close to its deadline to remove): its
    /// rollback may still run.
    Fired,
    /// Fired and finished, or gone.
    Finished,
}

/// A rollback timer on the target.
#[derive(Debug, Clone)]
pub struct Guard {
    name: String,
    kind: GuardKind,
    /// When the first attempt to arm it began: it can't fire before
    /// `armed_at + window` ([`Guard::deadline`]).
    armed_at: Instant,
    window: Duration,
    status: Status,
    /// systemd: `systemctl stop` took the timer, so a retry after a lost
    /// answer only reads the state.
    timer_stopped: bool,
    /// Why it may still be there: an arm whose answer was lost, a stop that
    /// failed.
    note: Option<String>,
}

impl Guard {
    /// Where the guard's rollback may find the `nix-env` that sets the
    /// system profile back to `to`, in the order [`Guard::arm`] tries them
    /// (`test -x`): `to`'s own (`to` is the running system when a guard is
    /// armed, so this is the Nix `nixos-rebuild` and `darwin-rebuild`
    /// would use, and it stays the same file when the switch moves
    /// `/run/current-system`), then the Nix installer's default profile
    /// (nix-darwin that doesn't manage Nix, e.g. the Determinate
    /// installer). None for home-manager, whose `activate` sets its own
    /// profile.
    pub fn rollback_nix_envs(unit: &Unit, to: &StorePath) -> Vec<String> {
        match unit.spec {
            UnitSpec::Nixos { .. } | UnitSpec::Darwin {} => {
                vec![to.join("sw/bin/nix-env"), NIX_ENVS[1].to_owned()]
            }
            _ => Vec::new(),
        }
    }

    /// The argv that arms the guard `name`: after `window`, restore `to`
    /// as `unit`'s generation, setting a system unit's profile with
    /// `nix_env` (one of [`Guard::rollback_nix_envs`]). Store paths are
    /// validated, so they are safe in unit-file syntax (`ExecStartPre=`)
    /// and in the launchd script; `nix_env` is one of those or a constant.
    pub fn arm_command(
        kind: GuardKind,
        unit: &Unit,
        name: &str,
        to: &StorePath,
        nix_env: Option<&str>,
        window: Duration,
    ) -> Result<Vec<String>, ActivateError> {
        let mut steps = rollback_steps(unit, to, nix_env)?;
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

    /// Arm the guard on `exec`'s machine, its rollback using the first of
    /// [`Guard::rollback_nix_envs`] that is executable there.
    pub fn arm(
        exec: &dyn Executor,
        kind: GuardKind,
        unit: &Unit,
        name: &str,
        to: &StorePath,
        window: Duration,
    ) -> Result<Self, ActivateError> {
        let mut guard = Self::unarmed(kind, name, window);
        guard.arm_on(exec, unit, to)?;
        Ok(guard)
    }

    /// A guard not armed yet, its clock started now.
    fn unarmed(kind: GuardKind, name: &str, window: Duration) -> Self {
        Self {
            name: name.to_owned(),
            kind,
            armed_at: Instant::now(),
            window,
            status: Status::Unarmed,
            timer_stopped: false,
            note: None,
        }
    }

    /// Arm it, idempotently: an arm command that fails while a guard of
    /// this name is on the target (an earlier attempt of ours whose answer
    /// was lost) counts as armed. One that can't reach the target leaves it
    /// maybe armed; one that fails with nothing of its name there leaves it
    /// unarmed. The deadline stays the first attempt's, a lower bound.
    fn arm_on(
        &mut self,
        exec: &dyn Executor,
        unit: &Unit,
        to: &StorePath,
    ) -> Result<(), ActivateError> {
        let result = self.try_arm(exec, unit, to);
        match &result {
            Ok(()) => {
                self.status = Status::Armed;
                self.note = None;
            }
            Err(e) if e.is_unreachable() => {
                self.status = Status::Armed;
                self.note = Some(format!("the target dropped while it was being armed: {e}"));
            }
            Err(_) => {}
        }
        result
    }

    fn try_arm(
        &mut self,
        exec: &dyn Executor,
        unit: &Unit,
        to: &StorePath,
    ) -> Result<(), ActivateError> {
        let candidates = Self::rollback_nix_envs(unit, to);
        let nix_env = if candidates.is_empty() {
            None
        } else {
            Some(first_executable(exec, COMMAND_TIMEOUT, &candidates)?)
        };
        let cmd = Self::arm_command(
            self.kind,
            unit,
            &self.name,
            to,
            nix_env.as_deref(),
            self.window,
        )?;
        let out = exec.run(&cmd, COMMAND_TIMEOUT)?;
        if out.success() || self.exists(exec)? {
            return Ok(());
        }
        // Nothing of its name is there, whatever an earlier attempt did.
        self.status = Status::Unarmed;
        self.note = None;
        Err(failed(exec, &cmd, out))
    }

    /// Whether a guard of this name is on the target: its timer loaded
    /// (systemd), its job listed (launchd).
    fn exists(&self, exec: &dyn Executor) -> Result<bool, ActivateError> {
        Ok(match self.kind {
            GuardKind::Launchd => exec
                .run(&argv(&["launchctl", "list", &self.name]), COMMAND_TIMEOUT)?
                .success(),
            _ => self.is_active(exec, &format!("{}.timer", self.name))? == "active",
        })
    }

    /// The timer's base unit name (the launchd label).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether it may still be on the target: armed and not stopped (or a
    /// stop that failed), or fired with its rollback maybe still running.
    pub fn left(&self) -> bool {
        matches!(self.status, Status::Armed | Status::Fired)
    }

    /// Whether it was seen to fire (launchd: left to fire, too close to its
    /// deadline to remove) and wasn't seen to finish.
    pub fn fired(&self) -> bool {
        self.status == Status::Fired
    }

    /// Why it may still be there, if not simply never stopped.
    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    /// One line on a guard [`Guard::left`] on the target, restoring
    /// `previous`: what the deploy summary and the agent's report say.
    pub fn left_line(&self, previous: &StorePath) -> String {
        let until = self
            .deadline()
            .saturating_duration_since(Instant::now())
            .as_secs();
        // Past its deadline a guard that hasn't been seen to fire may fire
        // at any moment (or already has): no countdown to give.
        let when = if until == 0 {
            "at any moment (its window has ended)".to_owned()
        } else {
            format!("when its window ends (in {until}s or more)")
        };
        match (self.fired(), &self.note) {
            (true, _) => format!(
                "the guard {} fired and restores {previous} (its rollback may still run)",
                self.name
            ),
            (false, None) => format!(
                "the guard {} stays armed and restores {previous} {when}",
                self.name
            ),
            (false, Some(why)) => format!(
                "the guard {} may still be armed ({why}); if so it restores {previous} {when}",
                self.name
            ),
        }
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
            if self.status == Status::Stopped || Instant::now() < self.deadline() {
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
    /// launchd: [`Guard::disarm_launchd`]. What it finds is remembered
    /// ([`Guard::left`]); a stop that failed is its [`Guard::note`].
    pub fn disarm(&mut self, exec: &dyn Executor) -> Result<GuardState, ActivateError> {
        let result = if self.kind == GuardKind::Launchd {
            self.disarm_launchd(exec)
        } else {
            self.disarm_systemd(exec)
        };
        match &result {
            Ok(state) => self.saw(*state),
            Err(e) => self.note = Some(format!("stopping it failed: {e}")),
        }
        result
    }

    /// Remember what a look at the guard found.
    fn saw(&mut self, state: GuardState) {
        match state {
            // Still armed, or stopped (which the disarm itself records).
            GuardState::Pending => {}
            GuardState::Running => self.status = Status::Fired,
            GuardState::Finished => self.status = Status::Finished,
        }
        if self.status != Status::Armed {
            self.note = None;
        }
    }

    fn disarm_systemd(&mut self, exec: &dyn Executor) -> Result<GuardState, ActivateError> {
        if !self.timer_stopped {
            let cmd = self.disarm_command();
            let out = exec.run(&cmd, COMMAND_TIMEOUT)?;
            match out.code {
                Some(0) => self.timer_stopped = true,
                Some(5) => return Ok(GuardState::Finished),
                _ => return Err(failed(exec, &cmd, out)),
            }
        }
        let state = self.service_state(exec)?.unwrap_or(GuardState::Pending);
        if state == GuardState::Pending {
            self.status = Status::Stopped;
        }
        Ok(state)
    }

    /// `launchctl remove` kills the job whatever it runs, so it is removed
    /// only while it surely still sleeps: with more than twice
    /// [`LAUNCHD_MARGIN`] to the deadline, and a timeout that ends a margin
    /// before it. Closer than that it is left to fire
    /// ([`GuardState::Running`]). A removal that finds no job before the
    /// deadline means an earlier removal of ours whose answer was lost took
    /// it (the job can't have run yet): pending.
    fn disarm_launchd(&mut self, exec: &dyn Executor) -> Result<GuardState, ActivateError> {
        if self.status == Status::Stopped {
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
        self.status = Status::Stopped;
        Ok(GuardState::Pending)
    }
}

/// Refuse a `systemd --user` guard that wouldn't outlive the connection:
/// the user's manager, and every timer in it, stops once the user's last
/// session ends (about 10 s after the ssh session that armed it drops)
/// unless lingering is on for the user. Jacquard doesn't turn it on:
/// that's the machine's configuration, and needs root. A `loginctl` that
/// isn't there, or has no record of the user, can't say lingering is on:
/// refused the same way, with the same fix, saying what it found.
pub fn check_linger(exec: &dyn Executor) -> Result<(), ActivateError> {
    let id = argv(&["id", "-u"]);
    let out = exec.run(&id, COMMAND_TIMEOUT)?;
    let uid = out.stdout.trim().to_owned();
    if !out.success() || uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
        return Err(failed(exec, &id, out));
    }
    let cmd = argv(&[
        "loginctl",
        "show-user",
        &uid,
        "--property=Linger",
        "--value",
    ]);
    let out = exec.run(&cmd, COMMAND_TIMEOUT)?;
    let found = match (out.code, out.stdout.trim()) {
        (Some(0), "yes") => return Ok(()),
        (Some(0), "") => "logind gave no Linger value".to_owned(),
        (Some(0), other) => format!("Linger={other}"),
        (Some(127), _) => "no loginctl on the target, so no logind to ask".to_owned(),
        _ => {
            let why = out.stderr.trim();
            format!(
                "logind has no record of the user{}",
                if why.is_empty() {
                    String::new()
                } else {
                    format!(": {why}")
                }
            )
        }
    };
    Err(ActivateError::NoLinger {
        target: exec.target(),
        uid,
        found,
    })
}

/// The argv [`leftover`] runs to list the guards of `kind`.
pub fn leftover_command(kind: GuardKind) -> Vec<String> {
    match kind {
        GuardKind::Launchd => argv(&["launchctl", "list"]),
        _ => systemctl(
            kind,
            &[
                "list-units",
                "--all",
                "--plain",
                "--no-legend",
                "--full",
                &format!("{NAME_PREFIX}*"),
            ],
        ),
    }
}

/// The guards of `kind` on `exec`'s machine, by unit (systemd) or label
/// (launchd): a timer or service named [`NAME_PREFIX`]`*` that is active
/// (waiting, or its rollback running), or such a launchd job. A guard of
/// an earlier deploy still there restores an older generation when it
/// fires, so whoever deploys a new one looks first. A failed guard service
/// left loaded (systemd keeps a failed transient unit) isn't one: it
/// restores nothing more.
pub fn leftover(exec: &dyn Executor, kind: GuardKind) -> Result<Vec<String>, ActivateError> {
    let cmd = leftover_command(kind);
    let out = exec.run(&cmd, COMMAND_TIMEOUT)?;
    if !out.success() {
        return Err(failed(exec, &cmd, out));
    }
    let found = out.stdout.lines().filter_map(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        if kind == GuardKind::Launchd {
            // `launchctl list`: PID, last status, label.
            let label = *words.get(2)?;
            return label.starts_with(NAME_PREFIX).then(|| label.to_owned());
        }
        // UNIT LOAD ACTIVE SUB DESCRIPTION, a failed unit marked with a
        // leading bullet (even with --plain).
        let at = words.iter().position(|w| w.starts_with(NAME_PREFIX))?;
        let active = *words.get(at + 2)?;
        matches!(
            active,
            "active" | "activating" | "deactivating" | "reloading" | "refreshing"
        )
        .then(|| words[at].to_owned())
    });
    Ok(found.collect())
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
    /// to `previous` under a fresh guard (see the module docs; or left in place, with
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
    /// We reconnected, but the guard had already rolled the machine back:
    /// `previous` is active again.
    RolledBackByGuard {
        /// The generation restored.
        previous: StorePath,
        /// The connection dropped during an activation nothing on the
        /// target can confirm (home-manager), so the guard reverted it
        /// whether or not it succeeded.
        unconfirmed: bool,
    },
    /// A guard fired, or is gone, yet `previous` isn't active: its rollback
    /// failed (or still runs, see [`Guarded::left`]), or the guard itself
    /// was lost. Nothing restores `previous`.
    NotRestored {
        /// The generation the guard should have restored.
        previous: StorePath,
        /// What is active.
        current: Option<StorePath>,
        /// The guard (its timer unit, or launchd label).
        guard: String,
    },
    /// We couldn't reconnect before the deadline: the guards in
    /// [`Guarded::left`] roll the machine back to `previous` by themselves.
    Unreachable {
        /// The generation the guard restores.
        previous: StorePath,
        /// The last connection error.
        detail: String,
    },
    /// An error stopped the deployer while a guard was on the target (a
    /// command that failed, an answer it couldn't read): the guards in
    /// [`Guarded::left`] restore `previous`.
    Interrupted {
        /// The generation the guards restore.
        previous: StorePath,
        /// The error.
        error: String,
    },
}

impl Outcome {
    /// The generation before, which every guard restores.
    pub fn previous(&self) -> &StorePath {
        match self {
            Self::Activated { previous, .. }
            | Self::Unhealthy { previous, .. }
            | Self::Failed { previous, .. }
            | Self::RolledBackByGuard { previous, .. }
            | Self::NotRestored { previous, .. }
            | Self::Unreachable { previous, .. }
            | Self::Interrupted { previous, .. } => previous,
        }
    }
}

/// How a guarded activation ended, and the guards it left on the target.
#[derive(Debug)]
pub struct Guarded {
    /// How it ended.
    pub outcome: Outcome,
    /// Every guard that may still be on the target ([`Guard::left`]):
    /// never stopped, a stop that failed, or fired and maybe still rolling
    /// back. Each restores `previous` (once more) when it fires, so whoever
    /// moves on to another generation waits for them first
    /// ([`wait_until_gone`]).
    pub left: Vec<Guard>,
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
    /// The new generation reads active, but after a dropped connection
    /// nothing confirms its activation finished (home-manager), and the
    /// guard still hadn't fired a grace past its deadline.
    Unconfirmed,
}

/// Activate `new` behind the connectivity guard: read the current
/// generation, arm the guard, switch, then reconnect until the new
/// generation is confirmed active (see the module docs for the rule),
/// settle, verify, and disarm only a healthy one.
///
/// `Err` only before a guard is armed (or once every guard is stopped or
/// finished): an error with a guard on the target is
/// [`Outcome::Interrupted`], so the caller can say what will roll back.
/// A home-manager guard on Linux is refused where lingering is off
/// ([`check_linger`]).
pub fn guarded_activate(
    activator: &dyn Activator,
    exec: &dyn Executor,
    unit: &Unit,
    new: &StorePath,
    opts: &GuardOptions,
) -> Result<Guarded, ActivateError> {
    let previous = activator
        .current(unit)?
        .ok_or_else(|| ActivateError::NoCurrent(unit.id.clone()))?;
    if opts.kind == GuardKind::SystemdUser {
        check_linger(exec)?;
    }
    // Armed as the fresh guard is: a lost answer is retried until the
    // deadline, and a guard that may be there is reported, never dropped.
    let mut first = Guard::unarmed(opts.kind, &opts.name, opts.window);
    let armed = retrying(first.deadline(), opts.retry, || {
        first.arm_on(exec, unit, &previous)
    });
    let mut guards = vec![first];
    let error = match armed {
        Ok(Ok(())) => None,
        Ok(Err(detail)) => Some(format!(
            "the target dropped while the guard was being armed, before anything was activated: \
             {detail}"
        )),
        Err(e) if guards[0].left() => Some(format!(
            "arming the guard failed after an earlier attempt's answer was lost, before anything \
             was activated: {e}"
        )),
        Err(e) => return Err(e),
    };
    if let Some(error) = error {
        return Ok(Guarded {
            outcome: Outcome::Interrupted { previous, error },
            left: guards,
        });
    }
    let outcome = match guarded(
        activator,
        exec,
        &mut guards,
        unit,
        new,
        previous.clone(),
        opts,
    ) {
        Ok(outcome) => outcome,
        Err(e) if guards.iter().any(Guard::left) => Outcome::Interrupted {
            previous,
            error: e.to_string(),
        },
        Err(e) => return Err(e),
    };
    let left = guards.into_iter().filter(Guard::left).collect();
    Ok(Guarded { outcome, left })
}

/// The guard armed last: the one that decides.
fn last(guards: &mut [Guard]) -> &mut Guard {
    let n = guards.len();
    &mut guards[n - 1]
}

/// [`guarded_activate`] once the first guard is armed. [`undo`] arms a
/// fresh one after it: the last of `guards` is the one that decides.
fn guarded(
    activator: &dyn Activator,
    exec: &dyn Executor,
    guards: &mut Vec<Guard>,
    unit: &Unit,
    new: &StorePath,
    previous: StorePath,
    opts: &GuardOptions,
) -> Result<Outcome, ActivateError> {
    let report = match activator.activate(unit, new) {
        Ok(report) => Some(report),
        // The connection may have dropped because the switch changed the
        // network: whether that's fatal is what reconnecting finds out.
        Err(e) if e.is_unreachable() => None,
        Err(e) => {
            let error = e.to_string();
            return undo(activator, exec, guards, unit, previous, opts, |p| {
                failed_outcome(p, error, opts)
            });
        }
    };
    // After a dropped connection, nothing on the target may confirm the
    // activation (home-manager): the guard then reverts it either way.
    let unconfirmed = report.is_none() && !activator.current_marks_completion();

    // Reconnect: every look is a fresh ssh connection.
    loop {
        let guard = last(guards);
        let seen = match retrying(guard.deadline(), opts.retry, || {
            observe(activator, exec, guard, unit, new, report.is_some())
        })? {
            Ok(seen) => seen,
            Err(detail) => return Ok(Outcome::Unreachable { previous, detail }),
        };
        let error = match seen {
            Seen::Waiting => {
                thread::sleep(opts.retry);
                continue;
            }
            Seen::Active => break,
            Seen::Fired => {
                return by_guard(
                    activator,
                    exec,
                    guard,
                    unit,
                    previous,
                    opts.retry,
                    unconfirmed,
                );
            }
            Seen::NotActive(current) => format!(
                "{new} isn't active after the activation (active: {})",
                current.as_ref().map_or("nothing", StorePath::as_str)
            ),
            Seen::Unconfirmed => format!(
                "the connection dropped during {new}'s activation, and nothing on the target \
                 confirms it finished"
            ),
        };
        return undo(activator, exec, guards, unit, previous, opts, |p| {
            failed_outcome(p, error, opts)
        });
    }

    // The new generation is active and the guard still armed: let the
    // system settle, judge its health, and only then disarm. A unit that
    // fails shortly after the switch is caught while the guard can still
    // undo the generation.
    let guard = last(guards);
    thread::sleep(settle_time(guard, opts.settle));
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
        return undo(activator, exec, guards, unit, previous, opts, |previous| {
            Outcome::Unhealthy {
                previous,
                report,
                why,
                rolled_back: opts.rollback_on_failure,
            }
        });
    }
    match retrying(guard.deadline(), opts.retry, || guard.disarm(exec))? {
        Ok(GuardState::Pending) => Ok(Outcome::Activated { previous, report }),
        Ok(GuardState::Running | GuardState::Finished) => {
            by_guard(activator, exec, guard, unit, previous, opts.retry, false)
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
    let past_grace = now >= guard.deadline() + FIRE_GRACE;
    if current.as_ref() == Some(new) {
        // Confirmed by the activation's end (it returned, or its unit
        // ended), or by a link it moves last. home-manager's moves
        // part-way: left to the guard, or rolled back past the grace.
        if running.is_some() || activator.current_marks_completion() {
            return Ok(Seen::Active);
        }
        return Ok(if past_grace {
            Seen::Unconfirmed
        } else {
            Seen::Waiting
        });
    }
    if running == Some(false) || past_grace {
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
/// `previous` and say so with `outcome`.
///
/// The rollback runs under a fresh guard (`<name>-undo`, restoring
/// `previous` too), armed before the first one is stopped: rolling back
/// under the first guard would race it near its deadline (or past it, a
/// systemd timer that hasn't fired yet), and on darwin and home-manager run
/// two `activate`s at once. The fresh guard fires no earlier than a full
/// window after the first's deadline, so if both stay armed (the target
/// lost right after the fresh arm, a stop that fails) the first's rollback
/// has a window to finish before the fresh one runs the same rollback
/// again. Stopping the first guard decides: stopped before it fired, the
/// deployer rolls back with the fresh guard armed (if that fails or the
/// connection drops, the fresh guard does it), then disarms it; fired, the
/// fresh guard is stopped and the first one left to finish
/// ([`Outcome::RolledBackByGuard`]). A fresh guard that can't be stopped
/// is left on the target ([`Guarded::left`]) and restores `previous` once
/// more.
///
/// With `rollback = never` nothing is rolled back: the guard is stopped,
/// unless it fired first. Every guard armed is in `guards`, for
/// [`guarded_activate`]'s [`Guarded::left`].
fn undo(
    activator: &dyn Activator,
    exec: &dyn Executor,
    guards: &mut Vec<Guard>,
    unit: &Unit,
    previous: StorePath,
    opts: &GuardOptions,
    outcome: impl FnOnce(StorePath) -> Outcome,
) -> Result<Outcome, ActivateError> {
    if !opts.rollback_on_failure {
        let guard = last(guards);
        return match retrying(guard.deadline(), opts.retry, || guard.disarm(exec))? {
            Ok(GuardState::Pending) => Ok(outcome(previous)),
            Ok(GuardState::Running | GuardState::Finished) => {
                by_guard(activator, exec, guard, unit, previous, opts.retry, false)
            }
            Err(detail) => Ok(Outcome::Unreachable { previous, detail }),
        };
    }
    let first_deadline = last(guards).deadline();
    let window = first_deadline.saturating_duration_since(Instant::now()) + opts.window;
    let mut fresh = Guard::unarmed(opts.kind, &format!("{}-undo", opts.name), window);
    let armed = retrying(first_deadline, opts.retry, || {
        fresh.arm_on(exec, unit, &previous)
    });
    guards.push(fresh);
    if let Err(detail) = armed? {
        return Ok(Outcome::Unreachable { previous, detail });
    }
    let n = guards.len();
    let (firsts, fresh) = guards.split_at_mut(n - 1);
    let (first, fresh) = (last(firsts), &mut fresh[0]);
    match retrying(fresh.deadline(), opts.retry, || first.disarm(exec))? {
        Ok(GuardState::Pending) => {}
        Ok(GuardState::Running | GuardState::Finished) => {
            // The first guard fired (or, launchd, is too close to its
            // deadline to remove): stop the fresh one, which surely still
            // sleeps, and let the first finish. A fresh guard that can't be
            // stopped stays in `guards`, reported left.
            let _ = retrying(fresh.deadline(), opts.retry, || fresh.disarm(exec));
            return by_guard(activator, exec, first, unit, previous, opts.retry, false);
        }
        Err(detail) => return Ok(Outcome::Unreachable { previous, detail }),
    }
    match activator.rollback(unit, &previous) {
        Ok(_) => {}
        Err(ActivateError::Exec(ExecError::Unreachable { detail, .. })) => {
            return Ok(Outcome::Unreachable { previous, detail });
        }
        Err(e) => return Err(e),
    }
    match retrying(fresh.deadline(), opts.retry, || fresh.disarm(exec)) {
        Ok(Ok(GuardState::Pending)) => {}
        // Fired after all (the rollback outlasted its window): it restores
        // `previous` once more; let it finish.
        Ok(Ok(GuardState::Running | GuardState::Finished)) => {
            wait_for_guard(exec, fresh, opts.retry)?;
        }
        // Not stopped: the rollback is done, and the guard, left on the
        // target, restores `previous` once more at its deadline.
        Ok(Err(_)) | Err(_) => {}
    }
    Ok(outcome(previous))
}

/// A guard fired: wait for its rollback, then say what it restored.
/// `previous` not active means it didn't ([`Outcome::NotRestored`]).
fn by_guard(
    activator: &dyn Activator,
    exec: &dyn Executor,
    guard: &mut Guard,
    unit: &Unit,
    previous: StorePath,
    retry: Duration,
    unconfirmed: bool,
) -> Result<Outcome, ActivateError> {
    wait_for_guard(exec, guard, retry)?;
    let current = activator.current(unit)?;
    Ok(if current.as_ref() == Some(&previous) {
        Outcome::RolledBackByGuard {
            previous,
            unconfirmed,
        }
    } else {
        Outcome::NotRestored {
            previous,
            current,
            guard: guard.name.clone(),
        }
    })
}

/// Wait (up to [`ROLLBACK_WAIT`]) for a guard that fired to finish its
/// rollback. It stays [`Guard::fired`] if it doesn't. One already seen
/// finished (a disarm that found it so) isn't waited on.
fn wait_for_guard(
    exec: &dyn Executor,
    guard: &mut Guard,
    retry: Duration,
) -> Result<(), ActivateError> {
    if guard.status == Status::Finished {
        return Ok(());
    }
    guard.status = Status::Fired;
    let until = Instant::now() + ROLLBACK_WAIT;
    while Instant::now() < until {
        match guard.state(exec) {
            Ok(GuardState::Finished) => {
                guard.saw(GuardState::Finished);
                break;
            }
            Ok(_) => {}
            Err(e) if e.is_unreachable() => {}
            Err(e) => return Err(e),
        }
        thread::sleep(retry);
    }
    Ok(())
}

/// Wait until every guard in `left` is gone: stopped, or fired and
/// finished. A guard left on the target restores its generation when it
/// fires, so whoever applies another generation first waits for it (the
/// agent, running beside it). Gives up a grace and [`ROLLBACK_WAIT`] past
/// the latest deadline; whether they all went.
pub fn wait_until_gone(exec: &dyn Executor, left: &mut [Guard], retry: Duration) -> bool {
    let Some(latest) = left.iter().map(Guard::deadline).max() else {
        return true;
    };
    let until = latest + FIRE_GRACE + ROLLBACK_WAIT;
    loop {
        for guard in left.iter_mut().filter(|g| g.left()) {
            if let Ok(GuardState::Finished) = guard.state(exec) {
                guard.saw(GuardState::Finished);
            }
        }
        if !left.iter().any(Guard::left) {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        thread::sleep(retry);
    }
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

    /// `lines` with every `--on-active=<n>s` read as `--on-active=Ns`: the
    /// fresh guard's window is the first's time left plus a window, which
    /// depends on how long the test took.
    fn norm(lines: Vec<String>) -> Vec<String> {
        lines
            .into_iter()
            .map(|l| match l.split_once("--on-active=") {
                Some((head, tail)) => {
                    let rest = tail.trim_start_matches(|c: char| c.is_ascii_digit());
                    format!("{head}--on-active=N{rest}")
                }
                None => l,
            })
            .collect()
    }

    /// The `--on-active` seconds `line` arms its timer with.
    fn on_active(line: &str) -> u64 {
        let tail = line.split_once("--on-active=").unwrap().1;
        tail[..tail.find('s').unwrap()].parse().unwrap()
    }

    /// What `undo` runs on a NixOS target whose first guard hadn't fired:
    /// arm the fresh guard, stop the first, roll back, stop the fresh one
    /// (`--on-active` read through [`norm`]).
    fn undo_lines() -> Vec<String> {
        let old = StorePath::new(OLD).unwrap();
        let nix_env = old.join("sw/bin/nix-env");
        let arm = Guard::arm_command(
            GuardKind::Systemd,
            &system(),
            "jacquard-guard-1-undo",
            &old,
            Some(&nix_env),
            Duration::from_secs(1),
        )
        .unwrap();
        norm(vec![
            format!("test -x {nix_env}"),
            arm.join(" "),
            "systemctl stop jacquard-guard-1.timer".into(),
            "systemctl is-active jacquard-guard-1.service".into(),
            format!("test -x {NIX_ENV}"),
            format!("{NIX_ENV} -p /nix/var/nix/profiles/system --set {OLD}"),
            switch(OLD),
            "systemctl stop jacquard-guard-1-undo.timer".into(),
            "systemctl is-active jacquard-guard-1-undo.service".into(),
        ])
    }

    #[test]
    fn arm_command_rolls_back_to_the_previous_generation() {
        let cmd = Guard::arm_command(
            GuardKind::Systemd,
            &system(),
            "jacquard-guard-7",
            &StorePath::new(OLD).unwrap(),
            Some(&format!("{OLD}/sw/bin/nix-env")),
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
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(90))
            .unwrap()
            .outcome;
        assert!(
            matches!(&out, Outcome::Activated { previous, .. } if previous.as_str() == OLD),
            "{out:?}"
        );
        let lines = fake.lines();
        // The guard's rollback sets the profile with the running system's
        // own nix-env, found before arming.
        assert_eq!(lines[1], format!("test -x {OLD}/sw/bin/nix-env"));
        assert!(lines[2].starts_with("systemd-run --unit=jacquard-guard-1"));
        assert!(lines[2].contains(&format!(
            "{OLD}/sw/bin/nix-env -p /nix/var/nix/profiles/system --set {OLD}"
        )));
        assert_eq!(
            lines[3..],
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
        let out = guarded_activate(&a, &fake, &system(), &new(), &o)
            .unwrap()
            .outcome;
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
    fn an_unhealthy_generation_is_rolled_back_under_a_fresh_guard() {
        let fake = target(OLD, "degraded");
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(90)).unwrap();
        let out = g.outcome;
        assert!(
            matches!(&out, Outcome::Unhealthy { previous, why, rolled_back: true, .. }
                if previous.as_str() == OLD && why.contains("jacquard-fails.service")),
            "{out:?}"
        );
        assert!(g.left.is_empty(), "{:?}", g.left);
        let mut want = vec![
            "readlink /run/current-system".to_owned(),
            "systemctl is-system-running".into(),
            "systemctl --failed --plain --no-legend".into(),
        ];
        // The rollback, under a fresh guard armed before the first is
        // stopped.
        want.extend(undo_lines());
        assert_eq!(norm(fake.lines())[6..], want);

        // rollback = never: reported unhealthy, left in place, disarmed.
        let fake = target(OLD, "degraded");
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let mut never = opts(90);
        never.rollback_on_failure = false;
        let out = guarded_activate(&a, &fake, &system(), &new(), &never)
            .unwrap()
            .outcome;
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
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(1))
            .unwrap()
            .outcome;
        assert!(matches!(out, Outcome::Unreachable { .. }), "{out:?}");
        assert!(!fake.lines().iter().any(|l| l.contains(" stop ")));
    }

    #[test]
    fn a_failed_switch_is_rolled_back_under_a_fresh_guard_then_both_are_stopped() {
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemd-run" if argv.iter().any(|a| a.starts_with(NEW)) => exit(4, "unit foo failed"),
            "systemctl" if argv[1] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(90)).unwrap();
        let out = g.outcome;
        assert!(
            matches!(&out, Outcome::Failed { rolled_back: true, error, .. } if error.contains("unit foo failed")),
            "{out:?}"
        );
        assert!(g.left.is_empty(), "{:?}", g.left);
        let lines = fake.lines();
        assert_eq!(norm(lines.clone())[6..], undo_lines());
        // The fresh guard fires no earlier than a full window after the
        // first's deadline: its window is the first's time left (just
        // under 90 s) plus 90 s.
        let fresh = on_active(&lines[7]);
        assert!((178..=180).contains(&fresh), "{}", lines[7]);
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
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(0))
            .unwrap()
            .outcome;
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
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(60))
            .unwrap()
            .outcome;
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
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(60))
            .unwrap()
            .outcome;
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
            let out = guarded_activate(&a, &fake, &system(), &new(), &opts(0))
                .unwrap()
                .outcome;
            assert!(
                matches!(&out, Outcome::RolledBackByGuard { previous, unconfirmed: false } if previous.as_str() == OLD),
                "{out:?}"
            );
            let lines = fake.lines();
            assert!(!rolled_back_by_us(&lines, OLD), "{lines:#?}");
            assert!(!lines.iter().any(|l| l.contains(" stop ")), "{lines:#?}");
        }
    }

    #[test]
    fn an_activation_that_ended_without_taking_is_rolled_back_under_a_fresh_guard() {
        // NixOS: the switch reported success, the guard can't have fired
        // yet, and /run/current-system is still OLD.
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemctl" if argv[1] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(60))
            .unwrap()
            .outcome;
        assert!(
            matches!(&out, Outcome::Failed { rolled_back: true, error, .. }
                if error.contains("isn't active after the activation")),
            "{out:?}"
        );
        let mut want = vec!["readlink /run/current-system".to_owned()];
        want.extend(undo_lines());
        assert_eq!(norm(fake.lines())[6..], want);

        // rollback = never: reported failed, left as it is.
        let mut never = opts(60);
        never.rollback_on_failure = false;
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemctl" if argv[1] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &never)
            .unwrap()
            .outcome;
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
        // No fresh guard and no rollback: read, stop the guard, read it.
        assert_eq!(
            fake.lines()[6..],
            [
                "readlink /run/current-system",
                "systemctl stop jacquard-guard-1.timer",
                "systemctl is-active jacquard-guard-1.service",
            ]
        );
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
            fake.lines()[2..],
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
        let out = guarded_activate(&a, &fake, &darwin, &StorePath::new(D1).unwrap(), &o)
            .unwrap()
            .outcome;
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
        let out = guarded_activate(&a, &fake, &darwin, &StorePath::new(D1).unwrap(), &o)
            .unwrap()
            .outcome;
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
        assert_eq!(guard(&fake, 1).disarm(&fake).unwrap(), GuardState::Running);
        // Only the arm (its nix-env, then the submit).
        assert_eq!(fake.lines().len(), 2);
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
            "id" => ok("1000\n"),
            "loginctl" => ok("yes\n"),
            "printenv" => ok("/home/vg\n"),
            "readlink" => ok(&format!("{H0}\n")),
            "systemctl" if argv[2] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = crate::HomeManager::new(&fake, Duration::from_secs(1));
        let mut o = opts(60);
        o.kind = GuardKind::SystemdUser;
        let out = guarded_activate(&a, &fake, &hm, &StorePath::new(H1).unwrap(), &o)
            .unwrap()
            .outcome;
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
        let lines = fake.lines();
        // Lingering is checked before the user timer is armed.
        assert_eq!(
            lines[2..4],
            ["id -u", "loginctl show-user 1000 --property=Linger --value"]
        );
        assert!(
            lines[4].starts_with("systemd-run --user --unit=jacquard-guard-1 "),
            "{lines:#?}"
        );
        assert_eq!(
            lines[5..8],
            [
                format!("{H1}/activate"),
                "printenv HOME".into(),
                "readlink /home/vg/.local/state/home-manager/gcroots/current-home".into(),
            ]
        );
        // A fresh guard, the first stopped, then the rollback (no
        // nix-env: activate sets home-manager's profile), then the fresh
        // guard stopped.
        assert!(
            lines[8].starts_with("systemd-run --user --unit=jacquard-guard-1-undo"),
            "{lines:#?}"
        );
        assert_eq!(
            lines[9..],
            [
                "systemctl --user stop jacquard-guard-1.timer".to_owned(),
                "systemctl --user is-active jacquard-guard-1.service".into(),
                format!("{H0}/activate"),
                "systemctl --user stop jacquard-guard-1-undo.timer".into(),
                "systemctl --user is-active jacquard-guard-1-undo.service".into(),
            ]
        );
    }

    #[test]
    fn home_manager_after_a_dropped_connection_is_left_to_the_guard() {
        // `activate` loses its ssh session after moving current-home to
        // H1 (its linkGeneration step), so current-home reads H1 though
        // activate may have died part-way. Nothing confirms it: the
        // deployer neither disarms nor rolls back, and the user timer
        // rolls it back at its deadline.
        let hm: Unit =
            serde_json::from_str(r#"{"id":"home","kind":"home-manager","user":"vg"}"#).unwrap();
        const H0: &str = "/nix/store/h0-home-manager-generation";
        const H1: &str = "/nix/store/h1-home-manager-generation";
        let switched = Rc::new(Cell::new(false));
        let fired = Rc::new(Cell::new(false));
        let (s, f) = (Rc::clone(&switched), Rc::clone(&fired));
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "id" => ok("1000\n"),
            "loginctl" => ok("yes\n"),
            "printenv" => ok("/home/vg\n"),
            "readlink" => ok(&format!("{}\n", if s.get() && !f.get() { H1 } else { H0 })),
            a if a == format!("{H1}/activate") => {
                s.set(true);
                unreachable()
            }
            // The timer fired and its rollback finished: unloaded, and its
            // service inactive again.
            "systemctl" if argv[2] == "is-active" => {
                f.set(true);
                inactive()
            }
            _ => ok(""),
        });
        let a = crate::HomeManager::new(&fake, Duration::from_secs(1));
        let mut o = opts(1);
        o.kind = GuardKind::SystemdUser;
        let out = guarded_activate(&a, &fake, &hm, &StorePath::new(H1).unwrap(), &o)
            .unwrap()
            .outcome;
        // Reverted whether or not the activation succeeded, and said so.
        assert!(
            matches!(&out, Outcome::RolledBackByGuard { previous, unconfirmed: true } if previous.as_str() == H0),
            "{out:?}"
        );
        let lines = fake.lines();
        // It kept looking until the deadline: more than one look at
        // current-home while it read H1, and never a disarm or a rollback.
        let looks = lines.iter().filter(|l| l.starts_with("readlink")).count();
        assert!(looks > 2, "{lines:#?}");
        assert!(!lines.iter().any(|l| l.contains(" stop ")), "{lines:#?}");
        assert!(
            !lines.iter().any(|l| l == &format!("{H0}/activate")),
            "{lines:#?}"
        );
        assert!(fired.get());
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
            None,
            Duration::from_secs(30),
        )
        .unwrap();
        assert!(Guard::rollback_nix_envs(&hm, &to).is_empty());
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
            Some("/nix/store/d1-darwin-system/sw/bin/nix-env"),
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
        let out = guarded_activate(&a, &fake, &darwin, &to, &o)
            .unwrap()
            .outcome;
        assert!(matches!(out, Outcome::Activated { .. }), "{out:?}");
        let lines = fake.lines();
        assert_eq!(
            lines[1],
            "test -x /nix/store/d0-darwin-system/sw/bin/nix-env"
        );
        assert!(
            lines[2].starts_with("launchctl submit -l jacquard-guard-1"),
            "{lines:#?}"
        );
        assert!(lines[2].contains("/nix/store/d0-darwin-system/activate"));
        assert_eq!(
            lines[6..],
            [
                "readlink /run/current-system",
                "test /run/current-system -ef /nix/var/nix/profiles/system",
                "launchctl remove jacquard-guard-1",
            ]
        );
        // Agents and apps aren't guarded.
        let agent: Unit = serde_json::from_str(r#"{"id":"agent","kind":"agent"}"#).unwrap();
        assert!(
            Guard::arm_command(
                GuardKind::Systemd,
                &agent,
                "g",
                &to,
                None,
                Duration::from_secs(1)
            )
            .is_err()
        );
    }

    #[test]
    fn the_guards_rollback_uses_the_nix_env_the_target_has() {
        // nix-darwin that doesn't manage Nix (the Determinate installer):
        // the restored generation has no sw/bin/nix-env, so the launchd
        // job sets the profile with the default profile's.
        let darwin: Unit = serde_json::from_str(r#"{"id":"system","kind":"darwin"}"#).unwrap();
        const D0: &str = "/nix/store/d0-darwin-system";
        let to = StorePath::new(D0).unwrap();
        let fake = Fake::new(|argv| match (argv[0].as_str(), argv.get(2)) {
            ("test", Some(p)) if p.starts_with(D0) => exit(1, crate::fake::SSH_WARNING),
            _ => ok(""),
        });
        Guard::arm(
            &fake,
            GuardKind::Launchd,
            &darwin,
            "g",
            &to,
            Duration::from_secs(60),
        )
        .unwrap();
        let lines = fake.lines();
        assert_eq!(
            lines[..2],
            [
                format!("test -x {D0}/sw/bin/nix-env"),
                "test -x /nix/var/nix/profiles/default/bin/nix-env".into(),
            ]
        );
        assert!(
            lines[2].contains(&format!(
                "sleep 60 && /nix/var/nix/profiles/default/bin/nix-env -p \
                 /nix/var/nix/profiles/system --set {D0} && {D0}/activate"
            )),
            "{lines:#?}"
        );

        // Neither: refused before anything is armed.
        let none = Fake::new(|argv| match argv[0].as_str() {
            "test" => exit(1, ""),
            _ => ok(""),
        });
        let err = Guard::arm(
            &none,
            GuardKind::Launchd,
            &darwin,
            "g",
            &to,
            Duration::from_secs(60),
        )
        .unwrap_err();
        assert!(
            matches!(&err, ActivateError::NoNixEnv { looked, .. } if looked.contains(D0)),
            "{err:?}"
        );
        assert!(!none.lines().iter().any(|l| l.starts_with("launchctl")));
    }

    #[test]
    fn a_rollback_past_the_deadline_stops_a_guard_that_hasnt_fired_first() {
        // The switch fails with the window already over, but the systemd
        // timer hasn't fired yet (it still reads pending): the deployer
        // arms a fresh guard, stops the first, and only then rolls back.
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemd-run" if argv.iter().any(|a| a.starts_with(NEW)) => exit(4, "unit foo failed"),
            "systemctl" if argv[1] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(0))
            .unwrap()
            .outcome;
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
        assert_eq!(norm(fake.lines())[6..], undo_lines());
    }

    #[test]
    fn a_guard_that_fires_as_the_rollback_begins_is_left_to_finish() {
        // The first guard fired just before the deployer could stop it
        // (`systemctl stop` finds no timer): the fresh guard is stopped,
        // and the deployer never runs a rollback of its own.
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemd-run" if argv.iter().any(|a| a.starts_with(NEW)) => exit(4, "unit foo failed"),
            "systemctl" if argv[1] == "stop" && argv[2] == "jacquard-guard-1.timer" => {
                exit(5, "Unit jacquard-guard-1.timer not loaded.")
            }
            "systemctl" if argv[1] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let out = guarded_activate(&a, &fake, &system(), &new(), &opts(0))
            .unwrap()
            .outcome;
        assert!(
            matches!(&out, Outcome::RolledBackByGuard { previous, unconfirmed: false } if previous.as_str() == OLD),
            "{out:?}"
        );
        let lines = fake.lines();
        assert!(!rolled_back_by_us(&lines, OLD), "{lines:#?}");
        let stop = |name: &str| format!("systemctl stop {name}.timer");
        let first = lines.iter().position(|l| *l == stop("jacquard-guard-1"));
        let fresh = lines
            .iter()
            .position(|l| *l == stop("jacquard-guard-1-undo"));
        assert!(first.unwrap() < fresh.unwrap(), "{lines:#?}");
    }

    #[test]
    fn an_error_with_the_guard_armed_says_the_guard_rolls_back() {
        // After the switch, the target's answer can't be read: the deployer
        // stops, leaving the guard armed to roll back at its deadline.
        let switched = Cell::new(false);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" if switched.get() => exit(127, "readlink: not found"),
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
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        let out = &g.outcome;
        assert!(
            matches!(out, Outcome::Interrupted { previous, error }
                if previous.as_str() == OLD && error.contains("readlink: not found")),
            "{out:?}"
        );
        assert_eq!(names(&g.left), ["jacquard-guard-1"]);
        assert!(!g.left[0].fired() && g.left[0].note().is_none());
        let old = StorePath::new(OLD).unwrap();
        assert!(
            g.left[0].left_line(&old).starts_with(&format!(
                "the guard jacquard-guard-1 stays armed and restores {OLD}"
            )),
            "{}",
            g.left[0].left_line(&old)
        );
        assert!(!fake.lines().iter().any(|l| l.contains(" stop ")));
    }

    fn names(guards: &[Guard]) -> Vec<&str> {
        guards.iter().map(Guard::name).collect()
    }

    /// A NixOS target whose switch to NEW fails, answering the rest with
    /// `respond` first (`None`: the usual answers).
    fn failing_switch(
        respond: impl Fn(&[String]) -> Option<Result<crate::ExecOutput, ExecError>> + 'static,
    ) -> Fake {
        Fake::new(move |argv| {
            if let Some(r) = respond(argv) {
                return r;
            }
            match argv[0].as_str() {
                "readlink" => ok(&format!("{OLD}\n")),
                "systemd-run" if argv.iter().any(|a| a.starts_with(NEW)) => {
                    exit(4, "unit foo failed")
                }
                "systemctl" if argv[1] == "is-active" => inactive(),
                _ => ok(""),
            }
        })
    }

    #[test]
    fn a_target_lost_right_after_the_fresh_arm_leaves_both_guards_a_window_apart() {
        // The switch fails; the fresh guard is armed; then the target is
        // gone. Both stay armed, and the fresh one can't fire until a full
        // window after the first's deadline.
        let armed = Rc::new(Cell::new(false));
        let a2 = Rc::clone(&armed);
        let fake = failing_switch(move |argv| {
            if a2.get() {
                return Some(unreachable());
            }
            if argv[0] == "systemd-run" && argv[1].ends_with("-undo") {
                a2.set(true);
            }
            None
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(1)).unwrap();
        assert!(
            matches!(g.outcome, Outcome::Unreachable { .. }),
            "{:?}",
            g.outcome
        );
        assert_eq!(
            names(&g.left),
            ["jacquard-guard-1", "jacquard-guard-1-undo"]
        );
        assert!(g.left[1].deadline() >= g.left[0].deadline() + Duration::from_secs(1));
        assert!(g.left.iter().all(|g| !g.fired()));
    }

    #[test]
    fn a_first_guard_that_cant_be_stopped_is_reported_with_the_fresh_one() {
        // `systemctl stop` fails for another reason than "not loaded": the
        // first may still be armed, the fresh one is. Both are named, and
        // neither is said to have fired.
        let fake = failing_switch(|argv| {
            (argv[0] == "systemctl" && argv[1] == "stop" && argv[2] == "jacquard-guard-1.timer")
                .then(|| exit(1, "Failed to connect to bus"))
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(
            matches!(&g.outcome, Outcome::Interrupted { error, .. } if error.contains("Failed to connect to bus")),
            "{:?}",
            g.outcome
        );
        assert_eq!(
            names(&g.left),
            ["jacquard-guard-1", "jacquard-guard-1-undo"]
        );
        assert!(g.left[0].note().unwrap().contains("stopping it failed"));
        let old = StorePath::new(OLD).unwrap();
        assert!(g.left[0].left_line(&old).contains("may still be armed"));
        assert!(g.left[1].left_line(&old).contains("stays armed"));
        assert!(!rolled_back_by_us(&fake.lines(), OLD));
    }

    #[test]
    fn a_fresh_arm_whose_answer_was_lost_counts_as_armed() {
        // The first arm of the fresh guard reaches the target but its
        // answer doesn't come back; the retry finds the timer there.
        let tries = Rc::new(Cell::new(0));
        let t = Rc::clone(&tries);
        let fake = failing_switch(move |argv| {
            if argv[0] == "systemd-run" && argv[1].ends_with("-undo") {
                t.set(t.get() + 1);
                return Some(if t.get() == 1 {
                    unreachable()
                } else {
                    exit(
                        1,
                        "Failed to start transient timer unit: Unit jacquard-guard-1-undo.timer already exists.",
                    )
                });
            }
            (argv[0] == "systemctl"
                && argv[2] == "jacquard-guard-1-undo.timer"
                && argv[1] == "is-active")
                .then(|| state("active"))
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(
            matches!(
                g.outcome,
                Outcome::Failed {
                    rolled_back: true,
                    ..
                }
            ),
            "{:?}",
            g.outcome
        );
        assert!(g.left.is_empty(), "{:?}", g.left);
        assert_eq!(tries.get(), 2);
        assert!(rolled_back_by_us(&fake.lines(), OLD));

        // A failed arm with no timer of its name is an error, the first
        // guard left armed.
        let fake = failing_switch(|argv| {
            (argv[0] == "systemd-run" && argv[1].ends_with("-undo"))
                .then(|| exit(1, "Failed to start transient timer unit: Access denied"))
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(
            matches!(g.outcome, Outcome::Interrupted { .. }),
            "{:?}",
            g.outcome
        );
        assert_eq!(names(&g.left), ["jacquard-guard-1"]);
    }

    /// A NixOS target whose first guard's arm answers with `arm` (the
    /// attempt, from 1), whose `jacquard-guard-1.timer` reads `timer`, and
    /// that otherwise switches to NEW and runs healthy.
    fn first_arm(
        arm: impl Fn(u32) -> Result<crate::ExecOutput, ExecError> + 'static,
        timer: &'static str,
    ) -> (Fake, Rc<Cell<u32>>) {
        let tries = Rc::new(Cell::new(0));
        let t = Rc::clone(&tries);
        let cur = Cell::new(OLD);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{}\n", cur.get())),
            "systemd-run" if argv[1] == "--unit=jacquard-guard-1" => {
                t.set(t.get() + 1);
                arm(t.get())
            }
            "systemd-run" if argv.iter().any(|a| a.starts_with(NEW)) => {
                cur.set(NEW);
                ok("")
            }
            "systemctl" if argv[1] == "is-active" && argv[2] == "jacquard-guard-1.timer" => {
                state(timer)
            }
            "systemctl" if argv[1] == "is-active" => inactive(),
            "systemctl" if argv[1] == "is-system-running" => state("running"),
            _ => ok(""),
        });
        (fake, tries)
    }

    #[test]
    fn a_first_arm_whose_answer_was_lost_is_retried_and_counts_as_armed() {
        // The first guard's arm reaches the target but its answer is lost;
        // the retry finds the timer there and the deploy goes on.
        let (fake, tries) = first_arm(
            |n| {
                if n == 1 {
                    unreachable()
                } else {
                    exit(
                        1,
                        "Failed to start transient timer unit: Unit jacquard-guard-1.timer already exists.",
                    )
                }
            },
            "active",
        );
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(
            matches!(g.outcome, Outcome::Activated { .. }),
            "{:?}",
            g.outcome
        );
        assert!(g.left.is_empty(), "{:?}", g.left);
        assert_eq!(tries.get(), 2);
    }

    #[test]
    fn a_first_arm_lost_until_its_deadline_is_reported_left_and_nothing_activated() {
        // Every arm's answer is lost: the guard may be there, so it is
        // reported (Interrupted, in `left`), and nothing is activated.
        let (fake, tries) = first_arm(|_| unreachable(), "inactive");
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(1)).unwrap();
        assert!(
            matches!(&g.outcome, Outcome::Interrupted { previous, error }
                if previous.as_str() == OLD && error.contains("before anything was activated")),
            "{:?}",
            g.outcome
        );
        assert_eq!(names(&g.left), ["jacquard-guard-1"]);
        assert!(
            g.left[0]
                .note()
                .unwrap()
                .contains("dropped while it was being armed")
        );
        assert!(tries.get() > 1);
        let lines = fake.lines();
        assert!(!lines.iter().any(|l| l.contains(NEW)), "{lines:#?}");

        // A lost answer, then an arm that fails with no timer of its name
        // there: nothing is on the target, so it is a plain error.
        let (fake, _) = first_arm(
            |n| {
                if n == 1 {
                    unreachable()
                } else {
                    exit(1, "Failed to start transient timer unit: Access denied")
                }
            },
            "inactive",
        );
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let err = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap_err();
        assert!(err.to_string().contains("Access denied"), "{err}");
        assert!(!fake.lines().iter().any(|l| l.contains(NEW)));
    }

    #[test]
    fn a_launchd_arm_whose_answer_was_lost_counts_as_armed() {
        // `launchctl submit`'s answer is lost; the retry fails (the label
        // is taken) and `launchctl list` finds the job: armed.
        let submits = Rc::new(Cell::new(0));
        let s = Rc::clone(&submits);
        let cur = Cell::new(D0);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{}\n", cur.get())),
            "launchctl" if argv[1] == "submit" => {
                s.set(s.get() + 1);
                if s.get() == 1 {
                    unreachable()
                } else {
                    exit(1, "")
                }
            }
            a if a == format!("{D1}/activate") => {
                cur.set(D1);
                ok("")
            }
            _ => ok(""),
        });
        let a = crate::Darwin::new(&fake, Duration::from_secs(1));
        let d1 = StorePath::new(D1).unwrap();
        let g = guarded_activate(&a, &fake, &darwin(), &d1, &launchd_opts(60)).unwrap();
        assert!(
            matches!(g.outcome, Outcome::Activated { .. }),
            "{:?}",
            g.outcome
        );
        assert!(g.left.is_empty(), "{:?}", g.left);
        assert_eq!(submits.get(), 2);
        let lines = fake.lines();
        let listed = lines
            .iter()
            .position(|l| l == "launchctl list jacquard-guard-1")
            .unwrap();
        let activated = lines
            .iter()
            .position(|l| *l == format!("{D1}/activate"))
            .unwrap();
        assert!(listed < activated, "{lines:#?}");
        assert_eq!(lines.last().unwrap(), "launchctl remove jacquard-guard-1");

        // The label isn't there either: not armed, a plain error.
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{D0}\n")),
            "launchctl" if argv[1] == "submit" => exit(1, "submit failed"),
            "launchctl" if argv[1] == "list" => exit(113, "Could not find service"),
            _ => ok(""),
        });
        let a = crate::Darwin::new(&fake, Duration::from_secs(1));
        assert!(guarded_activate(&a, &fake, &darwin(), &d1, &launchd_opts(60)).is_err());
        assert!(!fake.lines().iter().any(|l| *l == format!("{D1}/activate")));
    }

    #[test]
    fn leftover_guards_are_found_by_name_and_state() {
        // A waiting timer and a running rollback count; a failed service
        // left loaded and other units don't.
        let fake = Fake::new(|_| {
            ok(
                "jacquard-guard-1.timer loaded active waiting Jacquard connectivity guard: roll back to /nix/store/a\n\
                ● jacquard-guard-2.service loaded failed failed Jacquard connectivity guard: roll back to /nix/store/b\n\
                jacquard-guard-3.service loaded activating start Jacquard connectivity guard: roll back to /nix/store/c\n\
                jacquard-guard-4.service loaded inactive dead Jacquard connectivity guard\n",
            )
        });
        assert_eq!(
            leftover(&fake, GuardKind::Systemd).unwrap(),
            ["jacquard-guard-1.timer", "jacquard-guard-3.service"]
        );
        assert_eq!(
            fake.lines(),
            ["systemctl list-units --all --plain --no-legend --full jacquard-guard-*"]
        );
        let fake = Fake::new(|_| ok(""));
        assert!(leftover(&fake, GuardKind::SystemdUser).unwrap().is_empty());
        assert!(fake.lines()[0].starts_with("systemctl --user list-units"));
        // launchd: the labels `launchctl list` prints.
        let fake = Fake::new(|_| {
            ok("PID\tStatus\tLabel\n-\t0\tcom.apple.foo\n412\t0\tjacquard-guard-9\n")
        });
        assert_eq!(
            leftover(&fake, GuardKind::Launchd).unwrap(),
            ["jacquard-guard-9"]
        );
        // An answer it can't read is an error, never "none".
        let fake = Fake::new(|_| exit(1, "Failed to connect to bus"));
        assert!(leftover(&fake, GuardKind::Systemd).is_err());
    }

    #[test]
    fn a_guard_past_its_deadline_gives_no_countdown() {
        let fake = Fake::new(|_| ok(""));
        let old = StorePath::new(OLD).unwrap();
        let g = Guard::arm(
            &fake,
            GuardKind::Systemd,
            &system(),
            "g",
            &old,
            Duration::ZERO,
        )
        .unwrap();
        let line = g.left_line(&old);
        assert!(
            line.ends_with("at any moment (its window has ended)") && !line.contains("0s"),
            "{line}"
        );
    }

    #[test]
    fn a_guard_a_disarm_found_finished_isnt_waited_on() {
        // The stop finds no timer (fired and finished): by_guard reads what
        // is active at once, without polling the guard again.
        let fake = failing_switch(|argv| {
            (argv[0] == "systemctl" && argv[1] == "stop")
                .then(|| exit(5, "Unit jacquard-guard-1.timer not loaded."))
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let mut never = opts(60);
        never.rollback_on_failure = false;
        let g = guarded_activate(&a, &fake, &system(), &new(), &never).unwrap();
        assert!(
            matches!(g.outcome, Outcome::RolledBackByGuard { .. }),
            "{:?}",
            g.outcome
        );
        assert!(g.left.is_empty());
        let lines = fake.lines();
        let stop = lines
            .iter()
            .position(|l| l == "systemctl stop jacquard-guard-1.timer")
            .unwrap();
        assert!(
            !lines[stop..].iter().any(|l| l.contains("is-active")),
            "{lines:#?}"
        );
    }

    #[test]
    fn a_fresh_guard_that_cant_be_stopped_after_the_first_fired_is_reported() {
        let fake = failing_switch(|argv| {
            match (
                argv[0].as_str(),
                argv.get(1).map(String::as_str),
                argv.get(2).map(String::as_str),
            ) {
                ("systemctl", Some("stop"), Some("jacquard-guard-1.timer")) => {
                    Some(exit(5, "Unit jacquard-guard-1.timer not loaded."))
                }
                ("systemctl", Some("stop"), Some("jacquard-guard-1-undo.timer")) => {
                    Some(exit(1, "Failed to connect to bus"))
                }
                _ => None,
            }
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(
            matches!(&g.outcome, Outcome::RolledBackByGuard { previous, .. } if previous.as_str() == OLD),
            "{:?}",
            g.outcome
        );
        assert_eq!(names(&g.left), ["jacquard-guard-1-undo"]);
        assert!(
            g.left[0]
                .note()
                .unwrap()
                .contains("Failed to connect to bus")
        );
        assert!(!rolled_back_by_us(&fake.lines(), OLD));
    }

    #[test]
    fn a_fresh_guard_that_cant_be_stopped_after_the_rollback_is_reported() {
        // The deployer's rollback worked; the last stop doesn't: the
        // outcome stands, and the fresh guard is said to stay armed.
        let fake = failing_switch(|argv| {
            (argv[0] == "systemctl"
                && argv[1] == "stop"
                && argv[2] == "jacquard-guard-1-undo.timer")
                .then(|| exit(1, "Failed to connect to bus"))
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(
            matches!(
                g.outcome,
                Outcome::Failed {
                    rolled_back: true,
                    ..
                }
            ),
            "{:?}",
            g.outcome
        );
        assert!(rolled_back_by_us(&fake.lines(), OLD));
        assert_eq!(names(&g.left), ["jacquard-guard-1-undo"]);
        let line = g.left[0].left_line(&StorePath::new(OLD).unwrap());
        assert!(
            line.contains("may still be armed (stopping it failed"),
            "{line}"
        );
    }

    #[test]
    fn the_fresh_guard_firing_during_the_rollback_is_waited_for() {
        // The deployer's rollback outlasts the fresh guard's window: its
        // stop finds it running, then finished.
        let polls = Rc::new(Cell::new(0));
        let p = Rc::clone(&polls);
        let fake = failing_switch(move |argv| {
            if argv[0] != "systemctl"
                || !argv
                    .get(2)
                    .is_some_and(|u| u.starts_with("jacquard-guard-1-undo"))
            {
                return None;
            }
            Some(match argv[1].as_str() {
                "stop" => ok(""),
                _ if argv[2].ends_with(".timer") => inactive(),
                _ => {
                    p.set(p.get() + 1);
                    state(if p.get() < 3 {
                        "activating"
                    } else {
                        "inactive"
                    })
                }
            })
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(60)).unwrap();
        assert!(
            matches!(
                g.outcome,
                Outcome::Failed {
                    rolled_back: true,
                    ..
                }
            ),
            "{:?}",
            g.outcome
        );
        assert!(g.left.is_empty(), "{:?}", g.left);
        assert_eq!(polls.get(), 3);
    }

    #[test]
    fn a_guard_that_fires_and_then_errors_is_never_said_to_stay_armed() {
        // Past its deadline the guard reads running; then systemctl stops
        // answering. The deployer stops with the guard fired, and says so.
        let polls = Cell::new(0);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{OLD}\n")),
            "systemctl" if argv[1] == "is-active" => {
                polls.set(polls.get() + 1);
                match polls.get() {
                    1 => inactive(),          // the timer
                    2 => state("activating"), // its service: fired
                    _ => ok(""),              // no answer
                }
            }
            _ => ok(""),
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(&a, &fake, &system(), &new(), &opts(0)).unwrap();
        assert!(
            matches!(g.outcome, Outcome::Interrupted { .. }),
            "{:?}",
            g.outcome
        );
        assert_eq!(names(&g.left), ["jacquard-guard-1"]);
        assert!(g.left[0].fired());
        let line = g.left[0].left_line(&StorePath::new(OLD).unwrap());
        assert!(
            line.contains("fired") && !line.contains("stays armed"),
            "{line}"
        );
    }

    #[test]
    fn rollback_never_with_a_guard_that_fired() {
        // rollback = never and the switch failed, but the guard fired
        // before it could be stopped: rolled back by the guard if the
        // previous generation is active, else not restored.
        for (after, restored) in [(OLD, true), (NEW, false)] {
            let reads = Cell::new(0);
            let fake = failing_switch(move |argv| match argv[0].as_str() {
                // The generation before, then what the guard left.
                "readlink" => {
                    reads.set(reads.get() + 1);
                    Some(ok(&format!(
                        "{}\n",
                        if reads.get() == 1 { OLD } else { after }
                    )))
                }
                "systemctl" if argv[1] == "stop" => {
                    Some(exit(5, "Unit jacquard-guard-1.timer not loaded."))
                }
                _ => None,
            });
            let a = Nixos::new(&fake, Duration::from_secs(1));
            let mut never = opts(60);
            never.rollback_on_failure = false;
            let g = guarded_activate(&a, &fake, &system(), &new(), &never).unwrap();
            if restored {
                assert!(
                    matches!(&g.outcome, Outcome::RolledBackByGuard { previous, unconfirmed: false } if previous.as_str() == OLD),
                    "{:?}",
                    g.outcome
                );
            } else {
                assert!(
                    matches!(&g.outcome, Outcome::NotRestored { previous, current: Some(c), guard }
                        if previous.as_str() == OLD && c.as_str() == NEW && guard == "jacquard-guard-1"),
                    "{:?}",
                    g.outcome
                );
            }
            let lines = fake.lines();
            assert!(!lines.iter().any(|l| l.contains("-undo")), "{lines:#?}");
            assert!(g.left.is_empty());
        }
    }

    const H0: &str = "/nix/store/h0-home-manager-generation";
    const H1: &str = "/nix/store/h1-home-manager-generation";

    fn hm() -> Unit {
        serde_json::from_str(r#"{"id":"home","kind":"home-manager","user":"vg"}"#).unwrap()
    }

    fn hm_opts(window: u64) -> GuardOptions {
        GuardOptions {
            kind: GuardKind::SystemdUser,
            ..opts(window)
        }
    }

    #[test]
    fn home_manager_is_refused_where_lingering_is_off() {
        // Lingering off, no value, no loginctl at all, no logind record of
        // the user: each is the same refusal with the same fix, saying what
        // it found, never a bare failed command.
        type Answer = fn() -> Result<crate::ExecOutput, ExecError>;
        let cases: [(Answer, &str); 4] = [
            (|| ok("no\n"), "Linger=no"),
            (|| ok(""), "no Linger value"),
            (
                || exit(127, "sh: loginctl: command not found"),
                "no loginctl on the target",
            ),
            (
                || {
                    exit(
                        1,
                        "Failed to get user: User ID 1000 is not logged in or lingering",
                    )
                },
                "logind has no record of the user: Failed to get user",
            ),
        ];
        for (answer, said) in cases {
            let fake = Fake::new(move |argv| match argv[0].as_str() {
                "id" => ok("1000\n"),
                "loginctl" => answer(),
                "printenv" => ok("/home/vg\n"),
                "readlink" => ok(&format!("{H0}\n")),
                _ => ok(""),
            });
            let a = crate::HomeManager::new(&fake, Duration::from_secs(1));
            let err =
                guarded_activate(&a, &fake, &hm(), &StorePath::new(H1).unwrap(), &hm_opts(60))
                    .unwrap_err();
            assert!(
                matches!(&err, ActivateError::NoLinger { uid, found, .. }
                    if uid == "1000" && found.contains(said)),
                "{err:?}"
            );
            assert!(err.to_string().contains("loginctl enable-linger"), "{err}");
            // Nothing armed, nothing activated.
            let lines = fake.lines();
            assert!(
                !lines
                    .iter()
                    .any(|l| l.starts_with("systemd-run") || l.contains("/activate")),
                "{lines:#?}"
            );
        }
        // A uid that isn't one is an error, not a guess.
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "id" => ok("vg; rm -rf\n"),
            _ => ok(""),
        });
        assert!(check_linger(&fake).is_err());
        assert_eq!(fake.lines(), ["id -u"]);
    }

    #[test]
    fn a_home_manager_guard_lost_with_the_user_manager_is_not_reported_as_a_rollback() {
        // Lingering was turned off after the check (or the manager
        // restarted): the timer is gone when the deployer reconnects, and
        // current-home still reads H1. Nothing rolled back, and it says so.
        let switched = Cell::new(false);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "id" => ok("1000\n"),
            "loginctl" => ok("yes\n"),
            "printenv" => ok("/home/vg\n"),
            "readlink" => ok(&format!("{}\n", if switched.get() { H1 } else { H0 })),
            a if a == format!("{H1}/activate") => {
                switched.set(true);
                unreachable()
            }
            "systemctl" if argv[2] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = crate::HomeManager::new(&fake, Duration::from_secs(1));
        let g =
            guarded_activate(&a, &fake, &hm(), &StorePath::new(H1).unwrap(), &hm_opts(1)).unwrap();
        assert!(
            matches!(&g.outcome, Outcome::NotRestored { previous, current: Some(c), .. }
                if previous.as_str() == H0 && c.as_str() == H1),
            "{:?}",
            g.outcome
        );
        assert!(g.left.is_empty(), "{:?}", g.left);
    }

    #[test]
    fn an_unconfirmed_home_manager_generation_is_rolled_back_past_the_grace() {
        // The connection dropped; current-home reads H1, nothing confirms
        // it, and the guard still hasn't fired a grace past its deadline
        // (its timer stays loaded): the deployer rolls back itself.
        let switched = Cell::new(false);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "id" => ok("1000\n"),
            "loginctl" => ok("yes\n"),
            "printenv" => ok("/home/vg\n"),
            "readlink" => ok(&format!("{}\n", if switched.get() { H1 } else { H0 })),
            a if a == format!("{H1}/activate") => {
                switched.set(true);
                unreachable()
            }
            a if a == format!("{H0}/activate") => {
                switched.set(false);
                ok("")
            }
            "systemctl" if argv[2] == "is-active" && argv[3] == "jacquard-guard-1.timer" => {
                state("active")
            }
            "systemctl" if argv[2] == "is-active" => inactive(),
            _ => ok(""),
        });
        let a = crate::HomeManager::new(&fake, Duration::from_secs(1));
        let g =
            guarded_activate(&a, &fake, &hm(), &StorePath::new(H1).unwrap(), &hm_opts(1)).unwrap();
        assert!(
            matches!(&g.outcome, Outcome::Failed { rolled_back: true, error, .. }
                if error.contains("nothing on the target confirms it finished")),
            "{:?}",
            g.outcome
        );
        assert!(g.left.is_empty(), "{:?}", g.left);
        let lines = fake.lines();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("systemd-run --user --unit=jacquard-guard-1-undo")),
            "{lines:#?}"
        );
        assert!(
            lines.iter().any(|l| *l == format!("{H0}/activate")),
            "{lines:#?}"
        );
    }

    const D0: &str = "/nix/store/d0-darwin-system";
    const D1: &str = "/nix/store/d1-darwin-system";

    fn darwin() -> Unit {
        serde_json::from_str(r#"{"id":"system","kind":"darwin"}"#).unwrap()
    }

    fn launchd_opts(window: u64) -> GuardOptions {
        GuardOptions {
            kind: GuardKind::Launchd,
            ..opts(window)
        }
    }

    #[test]
    fn launchd_rolls_back_under_a_second_label() {
        // darwin's activate fails: a fresh job under its own label, the
        // first removed, the rollback, the fresh one removed.
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{D0}\n")),
            a if a == format!("{D1}/activate") => exit(1, "activation failed"),
            _ => ok(""),
        });
        let a = crate::Darwin::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(
            &a,
            &fake,
            &darwin(),
            &StorePath::new(D1).unwrap(),
            &launchd_opts(60),
        )
        .unwrap();
        assert!(
            matches!(
                g.outcome,
                Outcome::Failed {
                    rolled_back: true,
                    ..
                }
            ),
            "{:?}",
            g.outcome
        );
        assert!(g.left.is_empty(), "{:?}", g.left);
        let lines = fake.lines();
        let at = |p: &str| lines.iter().position(|l| l.starts_with(p)).unwrap();
        let fresh = at("launchctl submit -l jacquard-guard-1-undo ");
        let first_removed = lines
            .iter()
            .position(|l| l == "launchctl remove jacquard-guard-1")
            .unwrap();
        let rolled = lines
            .iter()
            .position(|l| *l == format!("{D0}/activate"))
            .unwrap();
        let fresh_removed = at("launchctl remove jacquard-guard-1-undo");
        assert!(
            fresh < first_removed && first_removed < rolled && rolled < fresh_removed,
            "{lines:#?}"
        );
        // The fresh job sleeps the first's time left plus a window.
        let sleep: u64 = lines[fresh]
            .split_once("sleep ")
            .unwrap()
            .1
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!((118..=120).contains(&sleep), "{}", lines[fresh]);
    }

    #[test]
    fn a_launchd_guard_too_close_to_remove_is_left_to_fire_and_the_fresh_one_removed() {
        // The activation fails just inside the first job's last
        // 2 × margin: it is left to fire (never removed, which would kill
        // its rollback part-way); the fresh one, a window later, is.
        let listed = Cell::new(0);
        let fake = Fake::new(move |argv| match argv[0].as_str() {
            "readlink" => ok(&format!("{D0}\n")),
            a if a == format!("{D1}/activate") => {
                thread::sleep(Duration::from_millis(1100));
                exit(1, "activation failed")
            }
            "launchctl" if argv[1] == "list" => {
                listed.set(listed.get() + 1);
                if listed.get() < 2 {
                    ok("")
                } else {
                    exit(113, "Could not find service")
                }
            }
            _ => ok(""),
        });
        let a = crate::Darwin::new(&fake, Duration::from_secs(1));
        let g = guarded_activate(
            &a,
            &fake,
            &darwin(),
            &StorePath::new(D1).unwrap(),
            &launchd_opts(2),
        )
        .unwrap();
        assert!(
            matches!(&g.outcome, Outcome::RolledBackByGuard { previous, .. } if previous.as_str() == D0),
            "{:?}",
            g.outcome
        );
        assert!(g.left.is_empty(), "{:?}", g.left);
        let lines = fake.lines();
        assert!(
            !lines
                .iter()
                .any(|l| l == "launchctl remove jacquard-guard-1"),
            "{lines:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l == "launchctl remove jacquard-guard-1-undo"),
            "{lines:#?}"
        );
        assert!(!rolled_back_by_us(&lines, D0), "{lines:#?}");
    }

    #[test]
    fn waiting_until_the_guards_are_gone() {
        // A guard left armed reads pending while its timer is loaded, then
        // runs, then is gone.
        // is-active's answers in turn: timer, service per look.
        let answers = ["active", "inactive", "inactive", "activating"];
        let polls = Rc::new(Cell::new(0));
        let p = Rc::clone(&polls);
        let fake = Fake::new(move |argv| match argv[1].as_str() {
            "is-active" => {
                p.set(p.get() + 1);
                state(answers.get(p.get() - 1).copied().unwrap_or("inactive"))
            }
            _ => ok(""),
        });
        let mut left = vec![
            Guard::arm(
                &fake,
                GuardKind::Systemd,
                &system(),
                "g",
                &StorePath::new(OLD).unwrap(),
                Duration::from_secs(60),
            )
            .unwrap(),
        ];
        assert!(wait_until_gone(&fake, &mut left, Duration::from_millis(1)));
        assert!(!left[0].left());
        // Pending, running, then gone: three looks of two answers each.
        assert_eq!(polls.get(), 6);
        assert!(wait_until_gone(&fake, &mut [], Duration::from_millis(1)));
    }

    #[test]
    fn short_windows_are_refused_or_warned_about() {
        let settle = Duration::from_secs(5);
        let w = Duration::from_secs;
        // Under settle + margin (20 s): nothing could be confirmed.
        assert!(
            check_window(w(19), settle)
                .unwrap_err()
                .contains("at least 20s")
        );
        // Under that plus a usual switch (80 s): allowed, with a warning.
        assert!(check_window(w(20), settle).unwrap().is_some());
        let warn = check_window(w(30), settle).unwrap().unwrap();
        assert!(warn.contains("leaves 10s for the switch"), "{warn}");
        assert!(check_window(w(79), settle).unwrap().is_some());
        // The default policy window (90 s) is enough.
        assert_eq!(check_window(w(80), settle).unwrap(), None);
        assert_eq!(check_window(w(90), settle).unwrap(), None);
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
