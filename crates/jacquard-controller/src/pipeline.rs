//! The controller's pipeline (DESIGN.md §13.1–13.5, §14): polling the
//! sources, input bumps and lock-splice rollbacks in the deployments repo.
//!
//! Ported from Loom's `loom_deploy/cd.py`:
//! - [`Pipeline::change_input`] is `update_bundle` and `rollback_bundle` in
//!   one: a clean worktree, the lock change (`nix flake update <input>`, or
//!   splicing the input's previous node back), the stage guard, regression-
//!   only gating (`_validate_bump`), a commit of `flake.lock` alone, and a
//!   push that rebases if `main` moved and otherwise resets the local
//!   commit away (reset-on-push-failure). Loom's `flock` is the mutex the
//!   controller holds around the pipeline.
//! - [`regressions`] is `_validate_bump`'s decision: failures are rechecked
//!   at the pre-change lock and only *new* ones block, so one broken app
//!   can't hold every other app hostage.
//!
//! Jacquard never writes to the machine source; it is evaluated at the
//! revision the current release pinned.
//!
//! tend: Jacquard / Daemons / Controller

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use indexmap::IndexMap;
use jacquard_git::{Push, Repo};
use jacquard_nix::{FlakeLock, SourceEval};
use serde_json::{Map, Value};

use crate::checks::{Checks, ChecksStatus};
use crate::fleet::Fleet;
use crate::release::{self, Composed, compose, machine_desired};
use crate::rollout::Gate;
use crate::store::Store;
use crate::{Error, log};

/// How many `flake.lock` commits a rollback searches for the previous pin
/// (Loom: 50).
const HISTORY: usize = 50;

/// The controller's clone of the deployments repo.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// The clone (origin = the deployments repo; pushes use the deploy key).
    pub repo: Repo,
    /// The branch releases come from (`main`).
    pub branch: String,
}

impl Workspace {
    /// How Nix sees the worktree, uncommitted lock changes included.
    pub fn flake_ref(&self) -> String {
        format!("git+file://{}", self.repo.dir().display())
    }

    fn lock_path(&self) -> PathBuf {
        self.repo.dir().join("flake.lock")
    }
}

/// An app input polled for new upstream commits (`git ls-remote`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watch {
    /// The deployments repo's input.
    pub input: String,
    /// Wait for the commit's GitHub checks to pass first.
    pub checks: bool,
}

/// An input bumped on a timer (e.g. nixpkgs weekly).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    /// The deployments repo's input.
    pub input: String,
    /// How often.
    pub every: Duration,
    /// How the resulting release is gated ([`Gate::Approve`] by default).
    pub gate: Gate,
}

/// Bump the input to its latest upstream, or splice its previous pin back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// `nix flake update <input>`.
    Bump,
    /// Lock splicing (DESIGN.md §14).
    Rollback,
}

impl Change {
    fn kind(self) -> &'static str {
        match self {
            Self::Bump => "bump",
            Self::Rollback => "rollback",
        }
    }
}

/// How a change ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The lock didn't change.
    UpToDate,
    /// Committed, pushed and released.
    Released(i64),
    /// Committed and pushed (after a rebase), but re-evaluating failed: the
    /// next poll makes the release.
    Pushed(String),
    /// Refused (stage guard, regression, evaluation): the lock was reverted.
    Blocked(String),
    /// The push failed or the rebase conflicted: the local commit was
    /// dropped; try again later.
    Abandoned(String),
}

impl Outcome {
    /// One word for the API and the audit log.
    pub fn word(&self) -> &'static str {
        match self {
            Self::UpToDate => "up-to-date",
            Self::Released(_) => "released",
            Self::Pushed(_) => "pushed",
            Self::Blocked(_) => "blocked",
            Self::Abandoned(_) => "abandoned",
        }
    }

    /// The reason, for anything but a release.
    pub fn detail(&self) -> String {
        match self {
            Self::UpToDate => "already up to date".into(),
            Self::Released(id) => format!("release {id}"),
            Self::Pushed(d) | Self::Blocked(d) | Self::Abandoned(d) => d.clone(),
        }
    }
}

/// The stage guard (DESIGN.md §13.2): after updating `input`, the
/// worktree may differ in `flake.lock` only, and the lock in that input's
/// nodes only.
pub fn stage_guard(
    changed: &[String],
    before: &FlakeLock,
    after: &FlakeLock,
    input: &str,
) -> Result<(), String> {
    if changed != ["flake.lock"] {
        return Err(format!(
            "the change touched more than flake.lock: {}",
            changed.join(" ")
        ));
    }
    let others = before
        .changed_outside(after, input)
        .map_err(|e| e.to_string())?;
    if others.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the change of {input} also changed {}",
            others.join(", ")
        ))
    }
}

/// `_validate_bump`'s decision. `failures` are the machines failing after
/// the change; `ok_before` says which of them evaluated and built at the
/// previous lock. Any such regression blocks; failures that predate the
/// change don't (they are returned as a warning).
pub fn regressions(
    failures: &IndexMap<String, String>,
    ok_before: &IndexMap<String, bool>,
) -> Result<Option<String>, String> {
    if failures.is_empty() {
        return Ok(None);
    }
    if let Some((m, e)) = failures
        .iter()
        .find(|(m, _)| ok_before.get(*m) == Some(&true))
    {
        return Err(format!(
            "{m} evaluated and built before this change but not after: {}",
            tail(e, 200)
        ));
    }
    let mut already: Vec<&str> = failures.keys().map(String::as_str).collect();
    already.sort_unstable();
    Ok(Some(format!(
        "{} already failing before this change, not blocking on it",
        already.join(", ")
    )))
}

fn tail(s: &str, n: usize) -> &str {
    let start = s.len().saturating_sub(n);
    let start = (start..s.len())
        .find(|&i| s.is_char_boundary(i))
        .unwrap_or(s.len());
    &s[start..]
}

/// A pin, shortly: the rev's first 8 characters, else the narHash.
fn short(locked: Option<&Map<String, Value>>) -> String {
    let get = |k: &str| locked.and_then(|l| l.get(k)).and_then(Value::as_str);
    match (get("rev"), get("narHash")) {
        (Some(r), _) => r.chars().take(8).collect(),
        (None, Some(h)) => h.to_owned(),
        _ => "?".into(),
    }
}

/// The pipeline's configuration and state. The controller keeps it behind
/// a mutex: one change at a time (Loom's `flock`).
#[derive(Debug)]
pub struct Pipeline {
    /// Evaluation and builds.
    pub fleet: Box<dyn Fleet>,
    /// Machine source flakeref to poll.
    pub machines: Option<String>,
    /// The deployments repo.
    pub deployments: Option<Workspace>,
    /// Inputs polled upstream.
    pub watches: Vec<Watch>,
    /// Inputs bumped on a timer.
    pub schedules: Vec<Schedule>,
    /// The checks gate, for watches that ask for it.
    pub checks: Option<Box<dyn Checks>>,
    /// Timeout for `git ls-remote`.
    pub git_timeout: Duration,
    /// Some machine waits for a builder: re-evaluate on the next poll.
    retry: bool,
}

impl Pipeline {
    /// A pipeline with no sources yet.
    pub fn new(fleet: Box<dyn Fleet>) -> Self {
        Self {
            fleet,
            machines: None,
            deployments: None,
            watches: Vec::new(),
            schedules: Vec::new(),
            checks: None,
            git_timeout: jacquard_git::DEFAULT_TIMEOUT,
            retry: false,
        }
    }

    /// One round: sources, watched inputs, schedules, waves. Each step's
    /// failure is audited and the others still run.
    pub fn tick(&mut self, store: &mut Store, now: i64) -> Result<(), Error> {
        let sources = self.poll_sources(store).map(|_| ());
        let watches = self.poll_watches(store);
        let schedules = self.poll_schedules(store, now);
        for (kind, r) in [
            ("poll", sources),
            ("watch", watches),
            ("schedule", schedules),
        ] {
            if let Err(e) = r {
                log(&format!("{kind} failed: {e}"));
                store.event(kind, "controller", kind, "failed", &e.to_string())?;
            }
        }
        store.advance_waves()?;
        Ok(())
    }

    /// The machine-source revision to evaluate against: the one the
    /// current release pinned, so a bump never sneaks in other changes.
    fn pinned_machines(&self, store: &Store) -> Result<Option<String>, Error> {
        Ok(match &self.machines {
            None => None,
            Some(f) => Some(
                store
                    .latest()?
                    .and_then(|l| l.plan.sources.machines)
                    .unwrap_or_else(|| f.clone()),
            ),
        })
    }

    /// If the machine source's locked ref or the deployments repo's branch
    /// moved (or a machine waits for a builder), evaluate, build and
    /// release (DESIGN.md §13.1 triggers 1–2). Returns the new release.
    pub fn poll_sources(&mut self, store: &mut Store) -> Result<Option<i64>, Error> {
        let machines = match &self.machines {
            Some(f) => Some(self.fleet.locked(f)?),
            None => None,
        };
        let head = match &self.deployments {
            Some(ws) => Some(ws.repo.sync(&ws.branch)?),
            None => None,
        };
        if machines.is_none() && head.is_none() {
            return Ok(None);
        }
        let seen_m = match store.seen("machines")? {
            Some(s) => Some(s),
            None => store.latest_source()?,
        };
        let moved = (machines.is_some() && machines != seen_m)
            || (head.is_some() && head != store.seen("deployments")?);
        if !moved && !self.retry {
            return Ok(None);
        }
        let dref = self.deployments.as_ref().map(Workspace::flake_ref);
        let eval = self
            .fleet
            .evaluate(machines.as_deref(), dref.as_deref(), None)?;
        let latest = store.latest()?;
        let mut c = compose(latest.as_ref(), eval, &mut |s, d| self.fleet.build(s, d));
        release::audit(store, "controller", &c)?;
        self.retry = !c.waiting.is_empty();
        if !moved && latest.as_ref().is_some_and(|l| l.machines == c.machines) {
            return Ok(None);
        }
        if let (Some(d), Some(h)) = (&dref, &head) {
            c.plan.sources.deployments = Some(format!("{d}?rev={h}"));
        }
        let id = store.create_release(
            "poll",
            "controller",
            machines.as_deref(),
            &c.plan,
            &c.machines,
            Gate::Policy,
        )?;
        if let Some(m) = &machines {
            store.set_seen("machines", m)?;
        }
        if let Some(h) = &head {
            store.set_seen("deployments", h)?;
        }
        log(&format!("release {id} (poll)"));
        for line in release::warn_carried_failures(store, id, "controller")? {
            log(&format!("warning: {line}"));
        }
        Ok(Some(id))
    }

    /// For each watched input whose upstream moved since last seen, bump
    /// it (DESIGN.md §13.1 trigger 3). A commit seen once is not bumped
    /// again, so `rollback --input` sticks until upstream moves.
    pub fn poll_watches(&mut self, store: &mut Store) -> Result<(), Error> {
        let Some(ws) = self.deployments.clone() else {
            return Ok(());
        };
        for w in self.watches.clone() {
            let lock = FlakeLock::read(&ws.lock_path())?;
            let Some(up) = lock.upstream(&w.input)? else {
                continue;
            };
            let Some(remote) =
                jacquard_git::ls_remote(&up.url, up.reference.as_deref(), self.git_timeout)?
            else {
                continue;
            };
            let key = format!("watch:{}", w.input);
            if store.seen(&key)?.as_deref() == Some(remote.as_str()) {
                continue;
            }
            if lock.locked_rev(&w.input)? == Some(remote.as_str()) {
                store.set_seen(&key, &remote)?;
                continue;
            }
            if w.checks {
                let status = match (&self.checks, &up.github) {
                    (Some(c), Some((owner, repo))) => c.status(owner, repo, &remote)?,
                    _ => ChecksStatus::Failed(
                        "the checks gate needs a github input and a checks client".into(),
                    ),
                };
                match status {
                    ChecksStatus::Passed => {}
                    ChecksStatus::Pending(why) => {
                        log(&format!("{}: {remote}: {why}", w.input));
                        continue;
                    }
                    ChecksStatus::Failed(why) => {
                        store.event(
                            "watch",
                            "controller",
                            &w.input,
                            "skipped",
                            &format!("{remote}: {why}"),
                        )?;
                        store.set_seen(&key, &remote)?;
                        continue;
                    }
                }
            }
            let outcome = self.change_input(
                store,
                &w.input,
                Change::Bump,
                "input",
                "controller",
                Gate::Policy,
            )?;
            if !matches!(outcome, Outcome::Abandoned(_)) {
                store.set_seen(&key, &remote)?;
            }
        }
        Ok(())
    }

    /// Bump each scheduled input whose interval has passed (DESIGN.md
    /// §13.1 trigger 4). The first run only starts the clock.
    pub fn poll_schedules(&mut self, store: &mut Store, now: i64) -> Result<(), Error> {
        for s in self.schedules.clone() {
            let key = format!("schedule:{}", s.input);
            let last = store.seen(&key)?.and_then(|v| v.parse::<i64>().ok());
            let Some(last) = last else {
                store.set_seen(&key, &now.to_string())?;
                continue;
            };
            let every = i64::try_from(s.every.as_secs()).unwrap_or(i64::MAX);
            if now.saturating_sub(last) < every {
                continue;
            }
            let outcome = self.change_input(
                store,
                &s.input,
                Change::Bump,
                "schedule",
                "controller",
                s.gate,
            )?;
            if !matches!(outcome, Outcome::Abandoned(_)) {
                store.set_seen(&key, &now.to_string())?;
            }
        }
        Ok(())
    }

    /// Bump or roll back one input of the deployments repo, end to end,
    /// and audit the outcome. Anything short of a push leaves the
    /// worktree as it was.
    pub fn change_input(
        &self,
        store: &mut Store,
        input: &str,
        change: Change,
        trigger: &str,
        actor: &str,
        gate: Gate,
    ) -> Result<Outcome, Error> {
        let ws = self
            .deployments
            .as_ref()
            .ok_or("no deployments repo is configured")?;
        let head_before = ws.repo.sync(&ws.branch)?;
        let result = self.change_in(store, ws, &head_before, input, change, trigger, actor, gate);
        let (outcome, detail) = match &result {
            Ok(o) => (o.word(), o.detail()),
            Err(e) => ("failed", e.to_string()),
        };
        if !matches!(result, Ok(Outcome::Released(_) | Outcome::Pushed(_))) {
            // Loom's `git checkout flake.lock` / reset after a failed push.
            ws.repo.reset_hard(&head_before)?;
        }
        log(&format!("{} {input}: {outcome}: {detail}", change.kind()));
        store.event(change.kind(), actor, input, outcome, &detail)?;
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn change_in(
        &self,
        store: &mut Store,
        ws: &Workspace,
        head_before: &str,
        input: &str,
        change: Change,
        trigger: &str,
        actor: &str,
        gate: Gate,
    ) -> Result<Outcome, Error> {
        let kind = change.kind();
        let lock_path = ws.lock_path();
        let before_text = fs::read_to_string(&lock_path)?;
        let before = FlakeLock::parse(&before_text)?;

        // 1. Change the lock.
        match change {
            Change::Bump => {
                if let Err(e) = self.fleet.update_input(ws.repo.dir(), input) {
                    return Ok(Outcome::Blocked(e));
                }
            }
            Change::Rollback => {
                let history = ws
                    .repo
                    .log_path("flake.lock", HISTORY)?
                    .into_iter()
                    .filter_map(|sha| {
                        let text = ws.repo.show(&sha, "flake.lock").ok().flatten()?;
                        Some((sha, FlakeLock::parse(&text).ok()?))
                    });
                let Some((sha, old)) = before.find_previous(input, history) else {
                    return Ok(Outcome::Blocked(
                        "no previous revision found in flake.lock history".into(),
                    ));
                };
                let mut after = before.clone();
                let report = after.splice_input(input, &old)?;
                after.write(&lock_path)?;
                store.event(
                    kind,
                    actor,
                    input,
                    "ok",
                    &format!(
                        "pinning {} → {} (from {})",
                        short(report.from.as_ref()),
                        short(report.to.as_ref()),
                        sha.chars().take(8).collect::<String>()
                    ),
                )?;
            }
        }

        // 2. Nothing to do?
        let changed = ws.repo.changed_paths()?;
        if changed.is_empty() {
            return Ok(Outcome::UpToDate);
        }
        let after_text = fs::read_to_string(&lock_path)?;
        let after = match FlakeLock::parse(&after_text) {
            Ok(l) => l,
            Err(e) => return Ok(Outcome::Blocked(format!("the new flake.lock: {e}"))),
        };

        // 3. Stage guard.
        if let Err(why) = stage_guard(&changed, &before, &after, input) {
            return Ok(Outcome::Blocked(why));
        }
        store.event(
            kind,
            actor,
            input,
            "ok",
            &format!(
                "lock changed {} → {}",
                short(before.locked(input).ok().flatten()),
                short(after.locked(input).ok().flatten())
            ),
        )?;

        // 4. Evaluate, build, and gate on regressions only.
        let machines = self.pinned_machines(store)?;
        let dref = ws.flake_ref();
        let eval = match self.fleet.evaluate(machines.as_deref(), Some(&dref), None) {
            Ok(e) => e,
            Err(e) => return Ok(Outcome::Blocked(format!("evaluation failed: {e}"))),
        };
        let latest = store.latest()?;
        let mut composed = compose(latest.as_ref(), eval, &mut |s, d| self.fleet.build(s, d));
        let failures = composed.failures();
        if !failures.is_empty() {
            // Drop back to the pre-change lock, recheck only the failing
            // machines, then restore the change.
            fs::write(&lock_path, &before_text)?;
            let names: Vec<String> = failures.keys().cloned().collect();
            let ok_before = self.recheck(machines.as_deref(), &dref, &names);
            fs::write(&lock_path, &after_text)?;
            match regressions(&failures, &ok_before) {
                Err(why) => {
                    release::audit(store, actor, &composed)?;
                    return Ok(Outcome::Blocked(why));
                }
                Ok(Some(warn)) => store.event(kind, actor, input, "warn", &warn)?,
                Ok(None) => {}
            }
        }

        // 5. Commit flake.lock alone.
        ws.repo.add(&["flake.lock"])?;
        let staged = ws.repo.staged()?;
        if staged != ["flake.lock"] {
            return Ok(Outcome::Blocked(format!(
                "unexpected staged files: {}",
                staged.join(" ")
            )));
        }
        let message = match change {
            Change::Bump => format!("chore: update {input}"),
            Change::Rollback => format!(
                "revert: roll back {input} to {}",
                short(after.locked(input).ok().flatten())
            ),
        };
        ws.repo.commit(&message)?;

        // 6. Push: rebase if main moved, abandon on conflict.
        let rebased = match ws.repo.push_or_rebase(&ws.branch)? {
            Push::Pushed { rebased } => rebased,
            Push::Conflict(e) => {
                return Ok(Outcome::Abandoned(format!(
                    "{} moved and the rebase conflicted; retrying later: {}",
                    ws.branch,
                    tail(&e, 200)
                )));
            }
            Push::Rejected(e) => {
                return Ok(Outcome::Abandoned(format!(
                    "push failed, local commit dropped: {}",
                    tail(&e, 200)
                )));
            }
        };
        let head = ws.repo.head()?;
        if rebased {
            // Other commits came in: release what is actually on the branch.
            match self.fleet.evaluate(machines.as_deref(), Some(&dref), None) {
                Ok(eval) => {
                    composed = compose(latest.as_ref(), eval, &mut |s, d| self.fleet.build(s, d));
                }
                Err(e) => {
                    return Ok(Outcome::Pushed(format!(
                        "pushed {head} after a rebase, but re-evaluating failed ({e}); the next poll releases it"
                    )));
                }
            }
        }
        release::audit(store, actor, &composed)?;
        let Composed {
            mut plan,
            machines: desired,
            ..
        } = composed;
        let source = format!("{dref}?rev={head}");
        plan.sources.deployments = Some(source.clone());
        let id =
            store.create_release(trigger, actor, machines.as_deref(), &plan, &desired, gate)?;
        for line in release::warn_carried_failures(store, id, actor)? {
            log(&format!("warning: {line}"));
        }
        store.set_seen("deployments", &head)?;
        let short_sha = |s: &str| s.chars().take(8).collect::<String>();
        store.event(
            kind,
            actor,
            input,
            "ok",
            &format!(
                "{} → {}{}: release {id}",
                short_sha(head_before),
                short_sha(&head),
                if rebased { " (rebased)" } else { "" }
            ),
        )?;
        Ok(Outcome::Released(id))
    }

    /// Which of `names` evaluated and built at the deployments repo as it
    /// is now on disk (the pre-change lock).
    fn recheck(
        &self,
        machines: Option<&str>,
        deployments: &str,
        names: &[String],
    ) -> IndexMap<String, bool> {
        let eval: SourceEval = match self
            .fleet
            .evaluate(machines, Some(deployments), Some(names))
        {
            Ok(e) => e,
            // Nothing evaluated before either: none of them is a regression.
            Err(_) => return names.iter().map(|n| (n.clone(), false)).collect(),
        };
        names
            .iter()
            .map(|n| {
                let ok = !eval.failures.contains_key(n)
                    && eval.plan.machines.get(n).is_some_and(|m| {
                        // A missing builder can't prove it failed before:
                        // assume it built (conservative: blocks).
                        !matches!(
                            machine_desired(m, &[], None, &mut |d| self.fleet.build(&m.system, d)),
                            Err(crate::fleet::BuildError::Failed(_))
                        )
                    });
                (n.clone(), ok)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
