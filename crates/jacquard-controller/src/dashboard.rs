//! The dashboard's API (`service Dashboard` in `schema/jacquard.weft`),
//! one `POST /<message path>` per method. Reads need a tailnet identity;
//! typed actions (DESIGN.md §16) need an admin login, run under
//! [`crate::actions`] with a timeout, and are audited either way. Actions
//! for a unit go to its machine's agent as commands.
//!
//! tend: Jacquard / Daemons / Controller

use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use indexmap::IndexMap;
use jacquard_api::weft::{
    DashboardAppRequest, DashboardApproveRequest, DashboardCancelRequest,
    DashboardReleaseDetailRequest, DashboardRerunHealthRequest, DashboardRestartAppRequest,
    DashboardRollbackInputRequest, DashboardRollbackRequest, DashboardTriggerReleaseRequest,
    DashboardUnitLogsRequest,
};
use jacquard_api::{
    ActionResult, AppDetail, Caller, CommandKind, Fleet, MachineView, ReleaseDetail, RolloutState,
    UnitChange, UnitOutcome, UnitView, msg,
};
use jacquard_plan::{Unit, UnitSpec};
use serde::de::DeserializeOwned;

use crate::actions::{ActionError, Cancel};
use crate::pipeline::{Change, Outcome};
use crate::rollout::Gate;
use crate::server::{Context, Reply, Who, error, json};
use crate::store::{CommandState, Store};
use crate::{Error, release};

/// Most log lines an agent is asked for.
const MAX_LINES: u32 = 2000;
/// How often an action re-checks its agent command.
const COMMAND_STEP: Duration = Duration::from_millis(200);

fn parse<T: DeserializeOwned>(body: &str) -> Result<T, Reply> {
    let body = if body.trim().is_empty() { "{}" } else { body };
    serde_json::from_str(body).map_err(|e| error(400, &format!("bad request: {e}")))
}

/// Answer `message` (a `Dashboard` method's wire name) for `who`.
pub(crate) fn handle(ctx: &Context, who: &Who, message: &str, body: &str) -> Result<Reply, Error> {
    let store = Store::open(&ctx.db)?;
    if !who.can_read() {
        store.event(
            "denied",
            &who.name(),
            message,
            "denied",
            "no tailnet identity",
        )?;
        return Ok(error(
            403,
            &format!("{} may not call {message}", who.name()),
        ));
    }
    match message {
        msg::API_V1_WHOAMI => json(&Caller {
            login: who.login.clone(),
            machine: who.machine.clone().ok().flatten(),
            admin: who.admin(&ctx.admins),
        }),
        msg::API_V1_STATUS => json(&store.status()?),
        msg::API_V1_FLEET => json(&fleet(&store)?),
        msg::API_V1_ROLLOUTS => json(&store.rollouts(None)?),
        msg::API_V1_RELEASE => match parse::<DashboardReleaseDetailRequest>(body) {
            Ok(r) => match release_detail(&store, r.id)? {
                Some(d) => json(&d),
                None => Ok(error(404, &format!("no release {}", r.id))),
            },
            Err(r) => Ok(r),
        },
        msg::API_V1_APP => match parse::<DashboardAppRequest>(body) {
            Ok(r) => match app_detail(&store, &r.machine, &r.app)? {
                Some(d) => json(&d),
                None => Ok(error(404, &format!("no app {} on {}", r.app, r.machine))),
            },
            Err(r) => Ok(r),
        },
        _ => action(ctx, &store, who, message, body),
    }
}

/// The fleet grid: every machine of the newest release (and every machine
/// that reported), units desired vs reported.
pub fn fleet(store: &Store) -> Result<Fleet, Error> {
    let latest = store.latest()?;
    let reports = store.reports()?;
    let mut pending: IndexMap<String, i64> = IndexMap::new();
    for r in store.rollouts(None)? {
        if r.state == RolloutState::Pending {
            pending.entry(r.machine).or_insert(r.release);
        }
    }
    let mut names: Vec<String> = latest
        .as_ref()
        .map(|l| l.machines.keys().cloned().collect())
        .unwrap_or_default();
    names.extend(
        reports
            .keys()
            .filter(|m| !names.contains(m))
            .cloned()
            .collect::<Vec<_>>(),
    );
    let machines = names
        .into_iter()
        .map(|name| {
            let desired = latest
                .as_ref()
                .and_then(|l| l.machines.get(&name).map(|d| (l.id, d)));
            let report = reports.get(&name);
            let units = desired
                .map(|(_, d)| {
                    d.units
                        .iter()
                        .map(|du| {
                            let r = report
                                .and_then(|(_, rep)| rep.units.iter().find(|u| u.id == du.unit.id));
                            UnitView {
                                id: du.unit.id.clone(),
                                kind: du.unit.kind().to_owned(),
                                desired: du.path.clone(),
                                current: r
                                    .filter(|u| {
                                        matches!(
                                            u.outcome,
                                            UnitOutcome::Unchanged | UnitOutcome::Activated
                                        )
                                    })
                                    .map(|u| u.path.clone()),
                                outcome: r.map(|u| u.outcome),
                                detail: r.map(|u| u.detail.clone()).unwrap_or_default(),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            MachineView {
                pending: pending.get(&name).copied(),
                release: desired.map(|(id, _)| id),
                reported: report.map(|(s, _)| s.clone()),
                machine: name,
                units,
            }
        })
        .collect();
    Ok(Fleet { machines })
}

/// Release `id` with the units it changed against the one before.
pub fn release_detail(store: &Store, id: i64) -> Result<Option<ReleaseDetail>, Error> {
    let Some(info) = store.release_info(id)? else {
        return Ok(None);
    };
    let previous = store.previous_release(id)?;
    let machines = |id: i64| -> Result<IndexMap<_, _>, Error> {
        Ok(store.release(id)?.map(|r| r.machines).unwrap_or_default())
    };
    let new = machines(id)?;
    let old = match &previous {
        Some(p) => machines(p.id)?,
        None => IndexMap::new(),
    };
    let paths = |m: Option<&jacquard_api::MachineDesired>| -> IndexMap<String, String> {
        m.map(|d| {
            d.units
                .iter()
                .map(|u| (u.unit.id.clone(), u.path.clone()))
                .collect()
        })
        .unwrap_or_default()
    };
    let mut changes = Vec::new();
    let machines = new
        .keys()
        .chain(old.keys().filter(|m| !new.contains_key(*m)));
    for machine in machines {
        let (to, from) = (paths(new.get(machine)), paths(old.get(machine)));
        let units = to
            .keys()
            .chain(from.keys().filter(|u| !to.contains_key(*u)));
        for unit in units {
            let (t, f) = (to.get(unit), from.get(unit));
            if t != f {
                changes.push(UnitChange {
                    machine: machine.clone(),
                    unit: unit.clone(),
                    from: f.cloned(),
                    to: t.cloned(),
                });
            }
        }
    }
    Ok(Some(ReleaseDetail {
        release: info,
        previous,
        changes,
        rollouts: store.rollouts(Some(id))?,
    }))
}

/// A unit declared for `machine` in the newest release.
fn declared(store: &Store, machine: &str, unit: &str) -> Result<Option<(Unit, String)>, Error> {
    Ok(store.latest()?.and_then(|l| {
        l.machines.get(machine).and_then(|d| {
            d.units
                .iter()
                .find(|u| u.unit.id == unit)
                .map(|u| (u.unit.clone(), u.path.clone()))
        })
    }))
}

/// App `app` on `machine`: runtime, routes, health probes.
pub fn app_detail(store: &Store, machine: &str, app: &str) -> Result<Option<AppDetail>, Error> {
    let unit_id = format!("app:{app}");
    let Some((unit, path)) = declared(store, machine, &unit_id)? else {
        return Ok(None);
    };
    let UnitSpec::App {
        runtime,
        health,
        routes,
    } = unit.spec
    else {
        return Ok(None);
    };
    Ok(Some(AppDetail {
        machine: machine.to_owned(),
        unit: unit_id,
        runtime: runtime.as_str().to_owned(),
        desired: path,
        routes: serde_json::to_value(routes)?,
        health: serde_json::to_value(health)?,
    }))
}

/// A typed action: admins only, under a lock and a timeout, audited.
fn action(
    ctx: &Context,
    store: &Store,
    who: &Who,
    message: &str,
    body: &str,
) -> Result<Reply, Error> {
    let name = who.name();
    let login = match &who.login {
        Some(l) if who.admin(&ctx.admins) => l.clone(),
        _ => {
            store.event("denied", &name, message, "denied", "not an admin")?;
            return Ok(error(403, &format!("{name} may not call {message}")));
        }
    };
    let timeout = |secs: Option<u32>| {
        secs.map_or(ctx.action_timeout, |s| {
            Duration::from_secs(u64::from(s.max(1))).min(ctx.action_timeout)
        })
    };
    // An admin's request refused before it runs (a bad body, an undeclared
    // unit) is audited too.
    let refused = |(code, body): Reply| -> Result<Reply, Error> {
        let why = body
            .as_deref()
            .and_then(|b| serde_json::from_str::<serde_json::Value>(b).ok())
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_owned))
            .unwrap_or_default();
        store.event("action", &login, message, "refused", &why)?;
        Ok((code, body))
    };
    let db = ctx.db.clone();
    let (target, result) = match message {
        msg::API_V1_ACTIONS_RELEASE => {
            let r = match parse::<DashboardTriggerReleaseRequest>(body) {
                Ok(r) => r,
                Err(r) => return refused(r),
            };
            let Some(poll) = ctx.poll_now.clone() else {
                return refused(error(
                    400,
                    "no source is configured: releases are manual only",
                ));
            };
            let result = ctx
                .actions
                .run("release", timeout(r.timeout), move |cancel| {
                    let (tx, rx) = mpsc::channel();
                    poll.send(tx)
                        .map_err(|_| "the poller is not running".to_owned())?;
                    loop {
                        if cancel.is_cancelled() {
                            return Err("cancelled".into());
                        }
                        match rx.recv_timeout(COMMAND_STEP) {
                            Ok(r) => return r.map(released),
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => {
                                return Err("the poller stopped".into());
                            }
                        }
                    }
                });
            ("release".to_owned(), result)
        }
        msg::API_V1_ACTIONS_APPROVE => {
            let r = match parse::<DashboardApproveRequest>(body) {
                Ok(r) => r,
                Err(r) => return refused(r),
            };
            let machines = if r.machines.is_empty() {
                "*".to_owned()
            } else {
                r.machines.join(",")
            };
            let target = format!("{}:{machines}", r.release);
            let who = login.clone();
            let result = ctx.actions.run("release", timeout(r.timeout), move |_| {
                let store = Store::open(&db).map_err(|e| e.to_string())?;
                let approved = store
                    .approve(r.release, &r.machines, &who)
                    .map_err(|e| e.to_string())?;
                Ok(done(format!(
                    "{} may move to release {}",
                    approved.join(", "),
                    r.release
                )))
            });
            (target, result)
        }
        msg::API_V1_ACTIONS_ROLLBACK => {
            let r = match parse::<DashboardRollbackRequest>(body) {
                Ok(r) => r,
                Err(r) => return refused(r),
            };
            let target = format!("{}:{}", r.release, r.machine.as_deref().unwrap_or("*"));
            let who = login.clone();
            let pipeline = ctx.pipeline.clone();
            let result = ctx.actions.run("release", timeout(r.timeout), move |_| {
                let mut store = Store::open(&db).map_err(|e| e.to_string())?;
                // Under the poller's lock: a release it makes meanwhile
                // would otherwise be reverted by this one.
                let _held = pipeline
                    .as_ref()
                    .map(|p| p.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
                release::rollback_release(&mut store, r.release, r.machine.as_deref(), &who)
                    .map(|id| ActionResult {
                        release: Some(id),
                        ..done(format!("release {id} rolls back to release {}", r.release))
                    })
                    .map_err(|e| e.to_string())
            });
            (target, result)
        }
        msg::API_V1_ACTIONS_ROLLBACK_INPUT => {
            let r = match parse::<DashboardRollbackInputRequest>(body) {
                Ok(r) => r,
                Err(r) => return refused(r),
            };
            let Some(pipeline) = ctx.pipeline.clone() else {
                return refused(error(400, "no deployments repo is configured"));
            };
            let target = format!("input:{}", r.input);
            let who = login.clone();
            // Shares the poller's lock: one change of the deployments repo
            // at a time.
            let result = ctx.actions.run("release", timeout(r.timeout), move |_| {
                let mut store = Store::open(&db).map_err(|e| e.to_string())?;
                let p = pipeline
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let outcome = p
                    .change_input(
                        &mut store,
                        &r.input,
                        Change::Rollback,
                        "rollback",
                        &who,
                        Gate::Policy,
                    )
                    .map_err(|e| e.to_string())?;
                Ok(match outcome {
                    Outcome::Released(id) => ActionResult {
                        release: Some(id),
                        ..done(format!("release {id} restores {}'s previous pin", r.input))
                    },
                    other => ActionResult {
                        ok: false,
                        ..done(format!("{}: {}", other.word(), other.detail()))
                    },
                })
            });
            (target, result)
        }
        msg::API_V1_ACTIONS_RESTART | msg::API_V1_ACTIONS_HEALTH | msg::API_V1_ACTIONS_LOGS => {
            let parsed = match message {
                msg::API_V1_ACTIONS_RESTART => parse::<DashboardRestartAppRequest>(body).map(|r| {
                    (
                        CommandKind::Restart,
                        r.machine,
                        format!("app:{}", r.app),
                        0,
                        r.timeout,
                    )
                }),
                msg::API_V1_ACTIONS_HEALTH => parse::<DashboardRerunHealthRequest>(body)
                    .map(|r| (CommandKind::Health, r.machine, r.unit, 0, r.timeout)),
                _ => parse::<DashboardUnitLogsRequest>(body).map(|r| {
                    let lines = r.lines.unwrap_or(200).clamp(1, MAX_LINES);
                    (CommandKind::Logs, r.machine, r.unit, lines, r.timeout)
                }),
            };
            let (kind, machine, unit_id, lines, secs) = match parsed {
                Ok(p) => p,
                Err(r) => return refused(r),
            };
            let target = format!("{machine}:{unit_id}");
            // Only units the fleet declares; restart and logs only for apps.
            let unit = match declared(store, &machine, &unit_id)? {
                Some((u, _))
                    if kind == CommandKind::Health || matches!(u.spec, UnitSpec::App { .. }) =>
                {
                    u
                }
                Some(_) => return refused(error(400, &format!("{unit_id} is not an app unit"))),
                None => {
                    return refused(error(404, &format!("{machine} declares no unit {unit_id}")));
                }
            };
            let unit = serde_json::to_value(unit)?;
            let who = login.clone();
            let key = format!("unit:{target}");
            let result = ctx.actions.run(&key, timeout(secs), move |cancel| {
                agent_command(&db, &who, &machine, kind, &unit_id, &unit, lines, cancel)
            });
            (target, result)
        }
        msg::API_V1_ACTIONS_CANCEL => {
            let r = match parse::<DashboardCancelRequest>(body) {
                Ok(r) => r,
                Err(r) => return refused(r),
            };
            let result = if store.cancel_command(r.command)? {
                Ok(done(format!("command {} cancelled", r.command)))
            } else {
                Err(ActionError::Failed(format!(
                    "command {} is not running",
                    r.command
                )))
            };
            (format!("command:{}", r.command), result)
        }
        _ => return refused(error(404, &format!("no method {message}"))),
    };
    let (code, outcome, detail) = match &result {
        Ok(r) => (200, if r.ok { "ok" } else { "failed" }, r.detail.clone()),
        Err(e @ ActionError::Busy(_)) => (409, "busy", e.to_string()),
        Err(e @ ActionError::TimedOut(_)) => (504, "timeout", e.to_string()),
        Err(e @ ActionError::Failed(_)) => (400, "failed", e.to_string()),
    };
    store.event(
        "action",
        &login,
        &target,
        outcome,
        &format!("{message}: {detail}"),
    )?;
    match result {
        Ok(r) => json(&r),
        Err(_) => Ok(error(code, &detail)),
    }
}

fn done(detail: String) -> ActionResult {
    ActionResult {
        ok: true,
        detail,
        release: None,
        output: String::new(),
    }
}

fn released(id: Option<i64>) -> ActionResult {
    match id {
        Some(id) => ActionResult {
            release: Some(id),
            ..done(format!("release {id}"))
        },
        None => done("the machine source has not moved".into()),
    }
}

/// Queue a command for `machine`'s agent and wait for its answer until
/// cancelled (then the command is cancelled too).
#[allow(clippy::too_many_arguments)]
fn agent_command(
    db: &Path,
    login: &str,
    machine: &str,
    kind: CommandKind,
    unit_id: &str,
    unit: &serde_json::Value,
    lines: u32,
    cancel: &Cancel,
) -> Result<ActionResult, String> {
    let s = |e: Error| e.to_string();
    let store = Store::open(db).map_err(s)?;
    let id = store
        .enqueue_command(machine, kind, unit, lines)
        .map_err(s)?;
    store
        .event(
            "action",
            login,
            &format!("command:{id}"),
            "pending",
            &format!("{} {machine} {unit_id}", kind.as_wire()),
        )
        .map_err(s)?;
    loop {
        if cancel.is_cancelled() {
            store.cancel_command(id).map_err(s)?;
            return Err(format!("command {id} cancelled"));
        }
        match store.command_state(id).map_err(s)? {
            Some((_, CommandState::Done { ok, output })) => {
                // Delivered: the controller keeps no copy of an app's logs.
                store.forget_output(id).map_err(s)?;
                return Ok(ActionResult {
                    ok,
                    detail: format!(
                        "command {id}: {} {}",
                        kind.as_wire(),
                        if ok { "ok" } else { "failed" }
                    ),
                    release: None,
                    output,
                });
            }
            Some((_, CommandState::Cancelled)) | None => {
                return Err(format!("command {id} cancelled"));
            }
            Some(_) => thread::sleep(COMMAND_STEP),
        }
    }
}
