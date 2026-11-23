//! The agent (DESIGN.md §13.6, §13.7): one per machine, as root.
//!
//! Loop: long-poll the controller for a release newer than the last one
//! handled → realise each unit's path from the fleet cache (signatures
//! checked by the Nix daemon: the layer trusts only the cache's key) →
//! activate with `jacquard-activate` on this machine → verify → report.
//!
//! - **Connectivity guard**: a `system` switch runs behind the same guard
//!   as push mode ([`guarded_activate`]); "reconnecting" means reaching the
//!   controller again (`GET /api/v1/ping`) before the window ends, else the
//!   timer restores the previous generation by itself.
//! - **Health**: platform checks after activation; on failure the unit is
//!   rolled back (policy `rollback = on-failure`).
//! - **Offline convergence**: the controller only ever answers with the
//!   newest release, so an agent that was away goes straight to it.
//! - A path that failed is not retried until a release changes it. It is
//!   marked failed *before* activation and cleared on success, so a crash
//!   mid-switch can't loop.
//! - After a successful switch the agent exits; systemd restarts it from
//!   the new generation (the layer sets `restartIfChanged = false`, so the
//!   switch itself never kills it mid-guard).
//!
//! tend: Jacquard / Daemons / Agent

// A daemon: logs go to stderr (the journal).
#![allow(clippy::print_stderr)]

mod client;
pub mod commands;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jacquard_activate::guard::{
    GuardKind, GuardOptions, Guarded, HEALTH_SETTLE, Outcome, check_window, guarded_activate,
    wait_until_gone,
};
use jacquard_activate::{
    Activator, AgentUnit, ExecError, ExecOutput, Executor, Health, Local, StorePath, activator_for,
};
use jacquard_api::{Desired, DesiredUnit, Report, UnitOutcome, UnitReport};
use jacquard_nix::Nix;
use jacquard_plan::{Policy, RollbackPolicy, UnitSpec};
use serde::{Deserialize, Serialize};

pub use client::Client;

/// Errors surface to the binary.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Longest log excerpt sent in a report.
const LOG_LIMIT: usize = 4000;

fn log(msg: &str) {
    eprintln!("{msg}");
}

/// Agent settings.
#[derive(Debug, Clone)]
pub struct Config {
    /// Controller base URL, e.g. `http://vgnixmini:7840`.
    pub controller: String,
    /// This machine's name in the fleet.
    pub machine: String,
    /// Where the agent keeps its state file.
    pub state_dir: PathBuf,
    /// Connectivity-guard window; default: the machine's policy.
    pub guard_timeout: Option<Duration>,
    /// Long-poll duration.
    pub wait: Duration,
    /// Timeout for each realise / activation step.
    pub step_timeout: Duration,
}

/// What the agent remembers across restarts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    /// The newest release handled.
    #[serde(default)]
    pub last_release: Option<i64>,
    /// Paths that failed (or were interrupted); never retried.
    #[serde(default)]
    pub failed: Vec<String>,
}

impl State {
    fn file(dir: &Path) -> PathBuf {
        dir.join("state.json")
    }

    /// Load from `dir` (empty if absent or unreadable).
    pub fn load(dir: &Path) -> Self {
        std::fs::read_to_string(Self::file(dir))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Save to `dir` atomically.
    pub fn save(&self, dir: &Path) -> Result<(), Error> {
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("state.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(tmp, Self::file(dir))?;
        Ok(())
    }

    fn mark_failed(&mut self, path: &str) {
        if !self.failed.iter().any(|p| p == path) {
            self.failed.push(path.to_owned());
        }
    }
}

/// Runs commands locally, but first checks that the controller is
/// reachable: the guard's reconnect step (disarming the timer) only
/// succeeds once the agent can talk to the controller again.
#[derive(Debug)]
struct Reachable<'a> {
    client: &'a Client,
}

impl Executor for Reachable<'_> {
    fn run(&self, argv: &[String], timeout: Duration) -> Result<ExecOutput, ExecError> {
        self.client
            .ping()
            .map_err(|detail| ExecError::Unreachable {
                target: self.client.base().to_owned(),
                detail,
            })?;
        Local.run(argv, timeout)
    }

    fn target(&self) -> String {
        Local.target()
    }
}

/// The result of applying one release.
#[derive(Debug)]
pub struct Applied {
    /// What to tell the controller.
    pub report: Report,
    /// A system generation was switched to and kept.
    pub switched: bool,
    /// A transient failure (realising): retry the same release.
    pub retry: bool,
}

/// Run the agent until it exits to restart itself after a switch.
pub fn run(cfg: &Config) -> Result<(), Error> {
    let client = Client::new(&cfg.controller, &cfg.machine);
    let nix = Nix::default().with_timeout(cfg.step_timeout);
    let mut state = State::load(&cfg.state_dir);
    log(&format!(
        "jacquard agent {} for {} (controller {}, last release {:?})",
        env!("CARGO_PKG_VERSION"),
        cfg.machine,
        cfg.controller,
        state.last_release
    ));
    {
        let (cfg, client) = (cfg.clone(), client.clone());
        thread::spawn(move || commands::command_loop(&cfg, &client));
    }
    loop {
        let desired = match client.desired(state.last_release, cfg.wait) {
            Ok(Some(d)) => d,
            Ok(None) => continue,
            Err(e) => {
                log(&format!("long-poll failed: {e}"));
                thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        // Only this machine's state, and never older than what it applied.
        if desired.machine != cfg.machine
            || state
                .last_release
                .is_some_and(|last| desired.release <= last)
        {
            log(&format!(
                "ignoring release {} for {}: this is {} at release {:?}",
                desired.release, desired.machine, cfg.machine, state.last_release
            ));
            thread::sleep(Duration::from_secs(5));
            continue;
        }
        log(&format!("release {}: applying", desired.release));
        let applied = apply(cfg, &client, &nix, &mut state, &desired);
        if !applied.retry {
            state.last_release = Some(desired.release);
        }
        state.save(&cfg.state_dir)?;
        send_report(&client, &applied.report);
        if applied.retry {
            thread::sleep(Duration::from_secs(10));
        } else if applied.switched && applied.report.healthy {
            log("switched; exiting so systemd restarts the agent from the new generation");
            return Ok(());
        }
    }
}

/// Deliver a report, retrying for a few minutes (e.g. while a guard
/// restores connectivity).
fn send_report(client: &Client, report: &Report) {
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        match client.report(report) {
            Ok(()) => {
                log(&format!(
                    "reported release {}: {}",
                    report.release,
                    if report.healthy { "healthy" } else { "FAILED" }
                ));
                return;
            }
            Err(e) if Instant::now() < deadline => {
                log(&format!("report failed, retrying: {e}"));
                thread::sleep(Duration::from_secs(5));
            }
            Err(e) => {
                log(&format!("giving up on the report: {e}"));
                return;
            }
        }
    }
}

fn guard_name() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    format!("jacquard-guard-{ms}")
}

fn tail(s: &str, n: usize) -> &str {
    let start = s.len().saturating_sub(n);
    let start = (start..s.len())
        .find(|&i| s.is_char_boundary(i))
        .unwrap_or(s.len());
    &s[start..]
}

/// Apply one release: every unit in order.
pub fn apply(
    cfg: &Config,
    client: &Client,
    nix: &Nix,
    state: &mut State,
    desired: &Desired,
) -> Applied {
    let mut log_text = String::new();
    let mut units = Vec::new();
    let mut switched = false;
    let mut retry = false;
    for du in &desired.desired.units {
        let step = apply_unit(cfg, client, nix, state, &desired.desired.policy, du);
        let (outcome, detail) = match step {
            Ok(s) => {
                switched |= s.switched;
                let _ = write!(log_text, "{}", s.log);
                (s.outcome, s.detail)
            }
            Err(Step::Realise(e)) => {
                retry = true;
                (UnitOutcome::Failed, e)
            }
            Err(Step::Error(e)) => (UnitOutcome::Failed, e),
        };
        let _ = writeln!(log_text, "{}: {outcome:?} {detail}", du.unit.id);
        units.push(UnitReport {
            id: du.unit.id.clone(),
            path: du.path.clone(),
            outcome,
            detail,
        });
    }
    let healthy = release_healthy(&units);
    let generation = std::fs::canonicalize("/run/current-system")
        .ok()
        .map(|p| p.display().to_string());
    Applied {
        report: Report {
            machine: desired.machine.clone(),
            release: desired.release,
            healthy,
            generation,
            units,
            log: tail(&log_text, LOG_LIMIT).to_owned(),
        },
        switched,
        retry,
    }
}

/// Whether the machine is at `units`' release and healthy: every unit is
/// either already there or was activated and verified. A unit skipped
/// because its path failed before counts against it, even though what runs
/// is healthy: the machine isn't at the release, and a wave must not start
/// on the strength of a machine that refused the release's system.
fn release_healthy(units: &[UnitReport]) -> bool {
    units
        .iter()
        .all(|u| matches!(u.outcome, UnitOutcome::Unchanged | UnitOutcome::Activated))
}

/// What a unit needs before anything is realised: nothing if `current` is
/// already `path` (even a path once marked failed, e.g. restored by hand),
/// a skip if `path` failed before, else `None` (activate it).
fn settled(current: Option<&StorePath>, path: &StorePath, failed: &[String]) -> Option<UnitResult> {
    if current == Some(path) {
        return Some(done(UnitOutcome::Unchanged, ""));
    }
    failed.iter().any(|p| p == path.as_str()).then(|| {
        done(
            UnitOutcome::Skipped,
            "this path failed before; waiting for a newer release",
        )
    })
}

#[derive(Debug)]
struct UnitResult {
    outcome: UnitOutcome,
    detail: String,
    log: String,
    switched: bool,
}

#[derive(Debug)]
enum Step {
    /// Realising failed: nothing changed, worth retrying.
    Realise(String),
    /// Anything else.
    Error(String),
}

fn done(outcome: UnitOutcome, detail: impl Into<String>) -> UnitResult {
    UnitResult {
        outcome,
        detail: detail.into(),
        log: String::new(),
        switched: false,
    }
}

fn apply_unit(
    cfg: &Config,
    client: &Client,
    nix: &Nix,
    state: &mut State,
    policy: &Policy,
    du: &DesiredUnit,
) -> Result<UnitResult, Step> {
    let err = |e: &dyn std::fmt::Display| Step::Error(e.to_string());
    let path = StorePath::new(du.path.as_str()).map_err(|e| err(&e))?;
    let unit = &du.unit;
    let activator: Box<dyn Activator> = if matches!(unit.spec, UnitSpec::Agent {}) {
        // Its own unit: set the profile, then exit and be restarted.
        Box::new(AgentUnit::new(&Local, cfg.step_timeout).deferred_restart())
    } else {
        activator_for(unit, &Local, cfg.step_timeout).map_err(|e| err(&e))?
    };
    let current = activator.current(unit).map_err(|e| err(&e))?;
    if let Some(r) = settled(current.as_ref(), &path, &state.failed) {
        return Ok(r);
    }
    // System units switch behind the guard; home-manager units run as
    // their user and are guarded in push mode only.
    let guard = match unit.spec {
        UnitSpec::Nixos { .. } | UnitSpec::Darwin {} => {
            GuardKind::for_unit(unit, cfg!(target_os = "macos"))
        }
        _ => None,
    };
    let window = cfg
        .guard_timeout
        .unwrap_or(Duration::from_secs(policy.connectivity_timeout));
    // A window too short to confirm anything is refused before realising;
    // a short one is logged.
    if guard.is_some()
        && let Some(warning) = check_window(window, HEALTH_SETTLE).map_err(|e| err(&e))?
    {
        log(&format!("{}: {warning}", unit.id));
    }
    // Realise from the fleet cache. A store-path installable is
    // substituted by the daemon, which checks the cache's signature.
    nix.build(&[path.as_str()])
        .map_err(|e| Step::Realise(format!("realising {path}: {}", e.detail())))?;

    // Marked failed until proven otherwise (survives a crash mid-switch).
    state.mark_failed(path.as_str());
    let _ = state.save(&cfg.state_dir);
    let rollback = policy.rollback == RollbackPolicy::OnFailure;

    let result = if let Some(kind) = guard {
        let opts = GuardOptions {
            name: guard_name(),
            kind,
            window,
            retry: Duration::from_secs(2),
            settle: HEALTH_SETTLE,
            rollback_on_failure: rollback,
        };
        let reach = Reachable { client };
        let guarded = guarded_activate(activator.as_ref(), &reach, unit, &path, &opts)
            .map_err(|e| err(&e))?;
        // The guards are on this machine: their state is read locally,
        // whether or not the controller answers.
        guarded_result(activator.as_ref(), &Local, unit, guarded, opts.retry)
    } else {
        let mut r = unguarded(activator.as_ref(), unit, &path, rollback).map_err(|e| err(&e))?;
        // A new agent generation takes over once this process exits.
        r.switched = matches!(unit.spec, UnitSpec::Agent {}) && r.outcome == UnitOutcome::Activated;
        r
    };
    if result.outcome == UnitOutcome::Activated {
        state.failed.retain(|p| p != path.as_str());
    }
    Ok(result)
}

fn after_health(
    activator: &dyn Activator,
    unit: &jacquard_plan::Unit,
    health: Health,
    previous: Option<&StorePath>,
    rollback: bool,
    log: String,
) -> UnitResult {
    match health {
        Health::Healthy => UnitResult {
            outcome: UnitOutcome::Activated,
            detail: String::new(),
            log,
            switched: true,
        },
        Health::Unhealthy(why) => match previous {
            Some(prev) if rollback => {
                let detail = match activator.rollback(unit, prev) {
                    Ok(_) => format!("unhealthy ({why}); rolled back to {prev}"),
                    Err(e) => format!("unhealthy ({why}); rollback to {prev} FAILED: {e}"),
                };
                UnitResult {
                    outcome: UnitOutcome::RolledBack,
                    detail,
                    log,
                    switched: false,
                }
            }
            _ => UnitResult {
                outcome: UnitOutcome::Failed,
                detail: format!("unhealthy: {why}"),
                log,
                switched: true,
            },
        },
    }
}

/// What a guarded activation comes to. A guard it left on this machine
/// (`exec` reads it) restores the previous generation when it fires, which
/// would silently undo whatever the agent applies next: every one is waited
/// for until it is gone (stopped, or fired and finished) before the result
/// is read, and one still there after that is named in it.
fn guarded_result(
    activator: &dyn Activator,
    exec: &dyn Executor,
    unit: &jacquard_plan::Unit,
    guarded: Guarded,
    retry: Duration,
) -> UnitResult {
    let Guarded { outcome, mut left } = guarded;
    let still: Vec<String> = if wait_until_gone(exec, &mut left, retry) {
        Vec::new()
    } else {
        let previous = outcome.previous();
        left.iter()
            .filter(|g| g.left())
            .map(|g| g.left_line(previous))
            .collect()
    };
    let mut r = outcome_result(activator, unit, outcome);
    if !still.is_empty() {
        let _ = write!(r.detail, "; still there: {}", still.join("; "));
    }
    r
}

fn outcome_result(
    activator: &dyn Activator,
    unit: &jacquard_plan::Unit,
    outcome: Outcome,
) -> UnitResult {
    // Whether `previous` is active, read after the guards are gone.
    let restored =
        |previous: &StorePath| activator.current(unit).ok().flatten().as_ref() == Some(previous);
    match outcome {
        Outcome::Activated { report, .. } => UnitResult {
            outcome: UnitOutcome::Activated,
            detail: String::new(),
            log: report.log,
            switched: true,
        },
        // Rolled back (by policy) with the guard still armed.
        Outcome::Unhealthy {
            previous,
            report,
            why,
            rolled_back,
        } => {
            if rolled_back {
                UnitResult {
                    outcome: UnitOutcome::RolledBack,
                    detail: format!("unhealthy ({why}); rolled back to {previous}"),
                    log: report.log,
                    switched: false,
                }
            } else {
                UnitResult {
                    outcome: UnitOutcome::Failed,
                    detail: format!("unhealthy: {why}"),
                    log: report.log,
                    switched: true,
                }
            }
        }
        Outcome::Failed {
            previous,
            error,
            rolled_back,
        } => {
            if rolled_back {
                done(
                    UnitOutcome::RolledBack,
                    format!("activation failed; rolled back to {previous}: {error}"),
                )
            } else {
                done(UnitOutcome::Failed, format!("activation failed: {error}"))
            }
        }
        Outcome::RolledBackByGuard { previous, .. } => done(
            UnitOutcome::RolledBack,
            format!("the guard restored {previous} before the controller was reached"),
        ),
        Outcome::NotRestored {
            previous,
            current,
            guard,
        } => done(
            UnitOutcome::Failed,
            format!(
                "the guard {guard} fired or is gone, but {previous} isn't active (active: {})",
                current.as_ref().map_or("nothing", StorePath::as_str)
            ),
        ),
        Outcome::Unreachable { previous, detail } => {
            let restored = restored(&previous);
            done(
                rolled_back_or_failed(restored),
                format!(
                    "controller unreachable after the switch ({detail}); the guard {} {previous}",
                    restored_or_not(restored)
                ),
            )
        }
        Outcome::Interrupted { previous, error } => {
            let restored = restored(&previous);
            done(
                rolled_back_or_failed(restored),
                format!(
                    "error with a guard armed ({error}); the guard {} {previous}",
                    restored_or_not(restored)
                ),
            )
        }
    }
}

fn rolled_back_or_failed(restored: bool) -> UnitOutcome {
    if restored {
        UnitOutcome::RolledBack
    } else {
        UnitOutcome::Failed
    }
}

fn restored_or_not(restored: bool) -> &'static str {
    if restored {
        "restored"
    } else {
        "has not restored"
    }
}

fn unguarded(
    activator: &dyn Activator,
    unit: &jacquard_plan::Unit,
    path: &StorePath,
    rollback: bool,
) -> Result<UnitResult, jacquard_activate::ActivateError> {
    let previous = activator.current(unit)?;
    let report = match activator.activate(unit, path) {
        Ok(r) => r,
        Err(e) => {
            if let (Some(prev), true) = (&previous, rollback) {
                activator.rollback(unit, prev)?;
                return Ok(done(
                    UnitOutcome::RolledBack,
                    format!("activation failed; rolled back to {prev}: {e}"),
                ));
            }
            return Ok(done(UnitOutcome::Failed, format!("activation failed: {e}")));
        }
    };
    let health = activator.verify(unit)?;
    let mut r = after_health(
        activator,
        unit,
        health,
        previous.as_ref(),
        rollback,
        report.log,
    );
    // Only system switches restart the agent.
    r.switched = false;
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips_and_tolerates_absence() {
        let dir = std::env::temp_dir().join(format!("jacquard-agent-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(State::load(&dir), State::default());
        let mut s = State {
            last_release: Some(4),
            ..State::default()
        };
        s.mark_failed("/nix/store/a");
        s.mark_failed("/nix/store/a");
        s.save(&dir).unwrap();
        assert_eq!(State::load(&dir), s);
        assert_eq!(s.failed.len(), 1);
        std::fs::write(dir.join("state.json"), "garbage").unwrap();
        assert_eq!(State::load(&dir), State::default());
    }

    /// An activator whose active generation is always `current`.
    #[derive(Debug)]
    struct At(&'static str);

    impl Activator for At {
        fn current(
            &self,
            _: &jacquard_plan::Unit,
        ) -> Result<Option<StorePath>, jacquard_activate::ActivateError> {
            StorePath::new(self.0).map(Some)
        }
        fn activate(
            &self,
            _: &jacquard_plan::Unit,
            _: &StorePath,
        ) -> Result<jacquard_activate::ActivationReport, jacquard_activate::ActivateError> {
            unimplemented!("guarded_result never activates")
        }
        fn rollback(
            &self,
            _: &jacquard_plan::Unit,
            _: &StorePath,
        ) -> Result<jacquard_activate::ActivationReport, jacquard_activate::ActivateError> {
            unimplemented!("guarded_result never rolls back")
        }
        fn verify(
            &self,
            _: &jacquard_plan::Unit,
        ) -> Result<Health, jacquard_activate::ActivateError> {
            Ok(Health::Healthy)
        }
    }

    const OLD: &str = "/nix/store/old-system";
    const NEW: &str = "/nix/store/new-system";

    fn system() -> jacquard_plan::Unit {
        serde_json::from_str(r#"{"id":"system","kind":"nixos"}"#).unwrap()
    }

    #[test]
    fn guarded_result_maps_an_unhealthy_generation() {
        let unhealthy = |rolled_back| Outcome::Unhealthy {
            previous: StorePath::new(OLD).unwrap(),
            report: jacquard_activate::ActivationReport {
                path: StorePath::new(NEW).unwrap(),
                elapsed: Duration::from_secs(1),
                log: "switched\n".into(),
            },
            why: "system is degraded; failed units: foo.service".into(),
            rolled_back,
        };
        let none = |outcome| Guarded {
            outcome,
            left: Vec::new(),
        };
        let gone = Timers::new(0);
        let retry = Duration::from_millis(1);
        // Rolled back by guarded_activate under a fresh guard, then
        // disarmed: rolled-back, and no switch to restart the agent for.
        let r = guarded_result(&At(OLD), &gone, &system(), none(unhealthy(true)), retry);
        assert_eq!(r.outcome, UnitOutcome::RolledBack);
        assert_eq!(
            r.detail,
            format!(
                "unhealthy (system is degraded; failed units: foo.service); rolled back to {OLD}"
            )
        );
        assert_eq!(r.log, "switched\n");
        assert!(!r.switched);
        // rollback = never: failed, and the new generation stays switched to.
        let r = guarded_result(&At(NEW), &gone, &system(), none(unhealthy(false)), retry);
        assert_eq!(r.outcome, UnitOutcome::Failed);
        assert_eq!(
            r.detail,
            "unhealthy: system is degraded; failed units: foo.service"
        );
        assert!(r.switched);
    }

    /// This machine's systemd, as the guards see it: `systemctl is-active`
    /// says a guard's timer is loaded for its first `polls` asks, then that
    /// it and its service are gone.
    #[derive(Debug)]
    struct Timers {
        polls: usize,
        asked: std::cell::Cell<usize>,
    }

    impl Timers {
        fn new(polls: usize) -> Self {
            Self {
                polls,
                asked: std::cell::Cell::new(0),
            }
        }
    }

    impl Executor for Timers {
        fn run(&self, argv: &[String], _: Duration) -> Result<ExecOutput, ExecError> {
            if argv.get(1).is_none_or(|a| a != "is-active") {
                return Ok(ExecOutput {
                    code: Some(0),
                    ..ExecOutput::default()
                });
            }
            let loaded = argv.get(2).is_some_and(|u| u.ends_with(".timer")) && {
                self.asked.set(self.asked.get() + 1);
                self.asked.get() <= self.polls
            };
            Ok(ExecOutput {
                code: Some(if loaded { 0 } else { 3 }),
                stdout: if loaded { "active\n" } else { "inactive\n" }.into(),
                stderr: String::new(),
            })
        }
        fn target(&self) -> String {
            "local".into()
        }
    }

    /// A guard armed on `timers` restoring OLD.
    fn armed(timers: &Timers, name: &str) -> jacquard_activate::guard::Guard {
        jacquard_activate::guard::Guard::arm(
            timers,
            GuardKind::Systemd,
            &system(),
            name,
            &StorePath::new(OLD).unwrap(),
            Duration::from_secs(90),
        )
        .unwrap()
    }

    #[test]
    fn guarded_result_waits_for_every_guard_left_before_moving_on() {
        // The controller was unreachable; the deployer's own rollback had
        // already made OLD active, but a guard is still armed. Reading OLD
        // isn't enough: the agent waits until the guard is gone, or it
        // would later revert whatever release comes next.
        let timers = Timers::new(3);
        let left = vec![armed(&timers, "jacquard-guard-7")];
        let guarded = Guarded {
            outcome: Outcome::Unreachable {
                previous: StorePath::new(OLD).unwrap(),
                detail: "controller timed out".into(),
            },
            left,
        };
        let r = guarded_result(
            &At(OLD),
            &timers,
            &system(),
            guarded,
            Duration::from_millis(1),
        );
        assert_eq!(r.outcome, UnitOutcome::RolledBack);
        assert!(
            r.detail
                .contains("the guard restored /nix/store/old-system"),
            "{}",
            r.detail
        );
        // It asked until the timer was gone: 3 loaded answers, then one.
        assert_eq!(timers.asked.get(), 4);
    }

    #[test]
    fn guarded_result_says_an_armed_guard_restores_after_an_error() {
        let interrupted = || Guarded {
            outcome: Outcome::Interrupted {
                previous: StorePath::new(OLD).unwrap(),
                error: "`readlink /run/current-system` failed (exit 127)".into(),
            },
            left: vec![armed(&Timers::new(0), "jacquard-guard-7")],
        };
        let retry = Duration::from_millis(1);
        // The guard has restored the previous generation: rolled back.
        let r = guarded_result(&At(OLD), &Timers::new(0), &system(), interrupted(), retry);
        assert_eq!(r.outcome, UnitOutcome::RolledBack);
        assert!(
            r.detail.contains("error with a guard armed")
                && r.detail
                    .contains("the guard restored /nix/store/old-system"),
            "{}",
            r.detail
        );
        // It hasn't: failed, never "rolled back".
        let r = guarded_result(&At(NEW), &Timers::new(0), &system(), interrupted(), retry);
        assert_eq!(r.outcome, UnitOutcome::Failed);
        assert!(r.detail.contains("has not restored"), "{}", r.detail);
    }

    /// The pull-deploy VM test's third release: a manual release naming
    /// only an app carries the earlier, guard-rolled-back system path
    /// forward. The agent skips that path (it failed before) and the
    /// release reads unhealthy, though the system that runs is healthy.
    #[test]
    fn a_carried_forward_failed_system_is_skipped_and_reads_unhealthy() {
        let (old, broken) = (StorePath::new(OLD).unwrap(), StorePath::new(NEW).unwrap());
        let failed = vec![NEW.to_owned()];
        let r = settled(Some(&old), &broken, &failed).unwrap();
        assert_eq!(r.outcome, UnitOutcome::Skipped);
        assert_eq!(
            r.detail,
            "this path failed before; waiting for a newer release"
        );
        // Naming the running system instead: unchanged, whatever is marked.
        let r = settled(Some(&old), &old, &failed).unwrap();
        assert_eq!(r.outcome, UnitOutcome::Unchanged);
        // Running the failed path itself (restored by hand): unchanged.
        let r = settled(Some(&broken), &broken, &failed).unwrap();
        assert_eq!(r.outcome, UnitOutcome::Unchanged);
        // A path never tried: activated.
        assert!(settled(Some(&old), &broken, &[]).is_none());
        assert!(settled(None, &broken, &[]).is_none());

        let unit = |id: &str, outcome| UnitReport {
            id: id.into(),
            path: String::new(),
            outcome,
            detail: String::new(),
        };
        let app = unit("app:hello", UnitOutcome::Activated);
        assert!(!release_healthy(&[
            unit("system", UnitOutcome::Skipped),
            app.clone()
        ]));
        assert!(release_healthy(&[
            unit("system", UnitOutcome::Unchanged),
            app.clone()
        ]));
        for bad in [UnitOutcome::Failed, UnitOutcome::RolledBack] {
            assert!(!release_healthy(&[unit("system", bad), app.clone()]));
        }
    }

    #[test]
    fn tails_on_char_boundaries() {
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("ab", 10), "ab");
        assert_eq!(tail("aé", 1), "");
        assert_eq!(tail("aé", 2), "é");
    }
}
