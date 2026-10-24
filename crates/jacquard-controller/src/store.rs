//! Controller state in SQLite (DESIGN.md §17), after Loom's `Store`
//! (`loom_deploy/cd.py`): releases, per-machine desired state and status,
//! and an append-only audit log of every privileged action, allowed or not.
//!
//! Every connection is short-lived and per thread; WAL plus a busy timeout
//! let the poller, the HTTP handlers and `jacquard controller release`
//! (another process) share the file.
//!
//! tend: Jacquard / Daemons / Controller / Store

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use jacquard_api::{
    Command, CommandKind, Desired, Event, Latest as LatestDesired, MachineDesired, MachineState,
    ReleaseInfo, Report, Rollout, Status,
};
use jacquard_plan::Plan;
use rusqlite::{Connection, OptionalExtension, params};

use crate::Error;
use crate::rollout::{self, Gate, RolloutState};

/// The desired state last released to `machine` (see [`Store::desired`]).
pub(crate) fn released_desired(
    conn: &Connection,
    machine: &str,
) -> Result<Option<MachineDesired>, Error> {
    let d: Option<String> = conn
        .query_row(
            "SELECT m.desired FROM release_machines m
             LEFT JOIN rollouts r ON r.release = m.release AND r.machine = m.machine
             WHERE m.machine = ?1 AND (r.state IS NULL OR r.state = 'released')
             ORDER BY m.release DESC LIMIT 1",
            [machine],
            |r| r.get(0),
        )
        .optional()?;
    Ok(d.map(|d| serde_json::from_str(&d)).transpose()?)
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS releases (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  created_at INTEGER NOT NULL,
  trigger TEXT NOT NULL,
  source TEXT,
  plan TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS release_machines (
  release INTEGER NOT NULL REFERENCES releases(id),
  machine TEXT NOT NULL,
  desired TEXT NOT NULL,
  PRIMARY KEY (release, machine)
);
CREATE TABLE IF NOT EXISTS machine_status (
  machine TEXT PRIMARY KEY,
  release INTEGER NOT NULL,
  healthy INTEGER NOT NULL,
  generation TEXT,
  report TEXT NOT NULL,
  reported_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at INTEGER NOT NULL,
  kind TEXT NOT NULL,
  actor TEXT NOT NULL,
  target TEXT NOT NULL,
  outcome TEXT NOT NULL,
  detail TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS rollouts (
  release INTEGER NOT NULL REFERENCES releases(id),
  machine TEXT NOT NULL,
  state TEXT NOT NULL,
  mode TEXT NOT NULL,
  wave INTEGER NOT NULL,
  changed INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (release, machine)
);
CREATE TABLE IF NOT EXISTS seen (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS events_no_update BEFORE UPDATE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TRIGGER IF NOT EXISTS events_no_delete BEFORE DELETE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TABLE IF NOT EXISTS commands (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  machine TEXT NOT NULL,
  kind TEXT NOT NULL,
  unit TEXT NOT NULL,
  lines INTEGER NOT NULL,
  state TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  ok INTEGER,
  output TEXT
);
";

/// Where a typed action for an agent stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandState {
    /// Waiting for the agent to fetch it.
    Pending,
    /// Fetched; the agent is running it.
    Running,
    /// The agent answered.
    Done {
        /// Whether it succeeded.
        ok: bool,
        /// Its output.
        output: String,
    },
    /// Cancelled (timed out or by an admin); a late answer is dropped.
    Cancelled,
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn release_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ReleaseInfo> {
    Ok(ReleaseInfo {
        id: r.get(0)?,
        created_at: r.get(1)?,
        trigger: r.get(2)?,
        source: r.get(3)?,
    })
}

fn event_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        id: r.get(0)?,
        at: r.get(1)?,
        kind: r.get(2)?,
        actor: r.get(3)?,
        target: r.get(4)?,
        outcome: r.get(5)?,
        detail: r.get(6)?,
    })
}

/// A connection to the controller database.
#[derive(Debug)]
pub struct Store {
    pub(crate) conn: Connection,
}

/// The newest release, as the poller needs it.
#[derive(Debug, Clone)]
pub struct Latest {
    /// Release id.
    pub id: i64,
    /// Plan evaluated for it.
    pub plan: Plan,
    /// Per machine, what it should run.
    pub machines: IndexMap<String, MachineDesired>,
}

impl Store {
    /// Open (and create) the database at `path`.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    /// Append an audit event.
    pub fn event(
        &self,
        kind: &str,
        actor: &str,
        target: &str,
        outcome: &str,
        detail: &str,
    ) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO events (at, kind, actor, target, outcome, detail) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![now(), kind, actor, target, outcome, detail],
        )?;
        Ok(())
    }

    /// The locked source of the newest polled release.
    pub fn latest_source(&self) -> Result<Option<String>, Error> {
        Ok(self
            .conn
            .query_row(
                "SELECT source FROM releases WHERE source IS NOT NULL ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// What a poller last saw under `key` (a source's locked ref or commit,
    /// a watched input's upstream commit, a schedule's last run).
    pub fn seen(&self, key: &str) -> Result<Option<String>, Error> {
        Ok(self
            .conn
            .query_row("SELECT value FROM seen WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    /// Record what a poller saw under `key`.
    pub fn set_seen(&self, key: &str, value: &str) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO seen (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// The newest release with its plan and desired state.
    pub fn latest(&self) -> Result<Option<Latest>, Error> {
        let id: Option<i64> = self
            .conn
            .query_row("SELECT max(id) FROM releases", [], |r| r.get(0))?;
        id.map_or(Ok(None), |id| self.release(id))
    }

    /// Release `id` with its plan and desired state.
    pub fn release(&self, id: i64) -> Result<Option<Latest>, Error> {
        let plan: Option<String> = self
            .conn
            .query_row("SELECT plan FROM releases WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        let Some(plan) = plan else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare(
            "SELECT machine, desired FROM release_machines WHERE release = ?1 ORDER BY rowid",
        )?;
        let rows = stmt.query_map([id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut machines = IndexMap::new();
        for row in rows {
            let (m, d) = row?;
            machines.insert(m, serde_json::from_str(&d)?);
        }
        Ok(Some(Latest {
            id,
            plan: Plan::from_json(&plan)?,
            machines,
        }))
    }

    /// Record a release, its rollout per machine (`gate`, DESIGN.md §13.5)
    /// and its audit event atomically; returns its id. The first wave
    /// starts at once.
    pub fn create_release(
        &mut self,
        trigger: &str,
        actor: &str,
        source: Option<&str>,
        plan: &Plan,
        machines: &IndexMap<String, MachineDesired>,
        gate: Gate,
    ) -> Result<i64, Error> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO releases (created_at, trigger, source, plan) VALUES (?1, ?2, ?3, ?4)",
            params![now(), trigger, source, serde_json::to_string(plan)?],
        )?;
        let id = tx.last_insert_rowid();
        let mut held = Vec::new();
        for (machine, desired) in machines {
            // Before inserting: a row without a rollout counts as released.
            let current = released_desired(&tx, machine)?;
            tx.execute(
                "INSERT INTO release_machines (release, machine, desired) VALUES (?1, ?2, ?3)",
                params![id, machine, serde_json::to_string(desired)?],
            )?;
            let changed = current.as_ref() != Some(desired);
            let (state, mode) = rollout::initial(&desired.policy, changed, gate);
            // A newer release replaces whatever was still waiting.
            tx.execute(
                "UPDATE rollouts SET state = 'superseded', updated_at = ?1
                 WHERE machine = ?2 AND release < ?3 AND state IN ('waiting', 'pending')",
                params![now(), machine, id],
            )?;
            tx.execute(
                "INSERT INTO rollouts (release, machine, state, mode, wave, changed, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id,
                    machine,
                    state.as_wire(),
                    rollout::mode_str(mode),
                    desired.policy.wave,
                    changed,
                    now()
                ],
            )?;
            if state == RolloutState::Pending {
                // Announced (notify) as an approval waiting for an admin.
                tx.execute(
                    "INSERT INTO events (at, kind, actor, target, outcome, detail) VALUES (?1, 'approval', 'controller', ?2, 'pending', ?3)",
                    params![now(), id.to_string(), machine],
                )?;
            }
            if state != RolloutState::Released {
                held.push(format!("{machine} {}", state.as_wire()));
            }
        }
        let names: Vec<&str> = machines.keys().map(String::as_str).collect();
        let mut detail = format!("{trigger}: {}", names.join(", "));
        if !held.is_empty() {
            detail.push_str(&format!(" ({})", held.join(", ")));
        }
        tx.execute(
            "INSERT INTO events (at, kind, actor, target, outcome, detail) VALUES (?1, 'release', ?2, ?3, 'ok', ?4)",
            params![now(), actor, id.to_string(), detail],
        )?;
        tx.commit()?;
        self.advance_waves()?;
        Ok(id)
    }

    /// The newest release *released* to `machine` (rollout `released`, or
    /// no rollout row: releases from before rollouts existed), if newer
    /// than `since`.
    pub fn desired(&self, machine: &str, since: Option<i64>) -> Result<Option<Desired>, Error> {
        let row: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT m.release, m.desired FROM release_machines m
                 LEFT JOIN rollouts r ON r.release = m.release AND r.machine = m.machine
                 WHERE m.machine = ?1 AND m.release > ?2 AND (r.state IS NULL OR r.state = 'released')
                 ORDER BY m.release DESC LIMIT 1",
                params![machine, since.unwrap_or(0)],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(release, d)| {
            Ok(Desired {
                release,
                machine: machine.to_owned(),
                desired: serde_json::from_str(&d)?,
            })
        })
        .transpose()
    }

    /// Record an agent's report: its status row and an audit event.
    pub fn record_report(&self, report: &Report) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO machine_status (machine, release, healthy, generation, report, reported_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(machine) DO UPDATE SET release = excluded.release, healthy = excluded.healthy,
               generation = excluded.generation, report = excluded.report, reported_at = excluded.reported_at",
            params![
                report.machine,
                report.release,
                report.healthy,
                report.generation,
                serde_json::to_string(report)?,
                now()
            ],
        )?;
        let units: Vec<String> = report
            .units
            .iter()
            .map(|u| {
                let outcome = serde_json::to_value(u.outcome)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default();
                format!("{}={outcome}", u.id)
            })
            .collect();
        self.event(
            "report",
            &report.machine,
            &report.release.to_string(),
            if report.healthy { "ok" } else { "failed" },
            &units.join(" "),
        )?;
        // A healthy report may let the next wave start.
        self.advance_waves()?;
        Ok(())
    }

    /// Releases, machine status and recent events.
    pub fn status(&self) -> Result<Status, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT id, created_at, trigger, source FROM releases ORDER BY id DESC LIMIT 20",
        )?;
        let releases = stmt.query_map([], release_row)?.collect::<Result<_, _>>()?;
        let mut stmt = self.conn.prepare(
            "SELECT machine, release, healthy, generation, reported_at FROM machine_status ORDER BY machine",
        )?;
        let machines = stmt
            .query_map([], |r| {
                Ok(MachineState {
                    machine: r.get(0)?,
                    release: r.get(1)?,
                    healthy: r.get(2)?,
                    generation: r.get(3)?,
                    reported_at: r.get(4)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        let mut stmt = self.conn.prepare(
            "SELECT id, at, kind, actor, target, outcome, detail FROM events ORDER BY id DESC LIMIT 200",
        )?;
        let events = stmt.query_map([], event_row)?.collect::<Result<_, _>>()?;
        let rollouts = self.rollouts(None)?;
        Ok(Status {
            releases,
            machines,
            events,
            rollouts,
        })
    }

    /// Release `id`.
    pub fn release_info(&self, id: i64) -> Result<Option<ReleaseInfo>, Error> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, created_at, trigger, source FROM releases WHERE id = ?1",
                [id],
                release_row,
            )
            .optional()?)
    }

    /// The release before `id`.
    pub fn previous_release(&self, id: i64) -> Result<Option<ReleaseInfo>, Error> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, created_at, trigger, source FROM releases WHERE id < ?1 ORDER BY id DESC LIMIT 1",
                [id],
                release_row,
            )
            .optional()?)
    }

    /// The newest release's desired state and addresses
    /// (`GET /api/v1/latest`, for `jacquard drift`).
    pub fn latest_desired(&self) -> Result<Option<LatestDesired>, Error> {
        Ok(self.latest()?.map(|l| LatestDesired {
            release: l.id,
            addresses: l
                .machines
                .keys()
                .map(|m| {
                    let address = l.plan.machines.get(m).map_or(m, |p| &p.address);
                    (m.clone(), address.clone())
                })
                .collect(),
            machines: l.machines,
        }))
    }

    /// Every machine's status and last report.
    pub fn reports(&self) -> Result<IndexMap<String, (MachineState, Report)>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT machine, release, healthy, generation, reported_at, report FROM machine_status ORDER BY machine",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                MachineState {
                    machine: r.get(0)?,
                    release: r.get(1)?,
                    healthy: r.get(2)?,
                    generation: r.get(3)?,
                    reported_at: r.get(4)?,
                },
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = IndexMap::new();
        for row in rows {
            let (state, report) = row?;
            out.insert(
                state.machine.clone(),
                (state, serde_json::from_str(&report)?),
            );
        }
        Ok(out)
    }

    /// Rollouts of `release`, or of the 20 newest releases (newest first).
    pub fn rollouts(&self, release: Option<i64>) -> Result<Vec<Rollout>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT release, machine, state, mode, wave, updated_at FROM rollouts
             WHERE (?1 IS NULL AND release > (SELECT coalesce(max(id), 0) - 20 FROM releases))
                OR release = ?1
             ORDER BY release DESC, rowid",
        )?;
        let rows = stmt.query_map([release], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, u32>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (release, machine, state, mode, wave, at) = row?;
            out.push(Rollout {
                release,
                machine,
                state: RolloutState::from_wire(&state)
                    .ok_or_else(|| format!("bad rollout state {state:?}"))?,
                mode,
                wave,
                at,
            });
        }
        Ok(out)
    }

    /// Events after `after`, oldest first.
    pub fn events_after(&self, after: i64, limit: u32) -> Result<Vec<Event>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT id, at, kind, actor, target, outcome, detail FROM events WHERE id > ?1 ORDER BY id LIMIT ?2",
        )?;
        Ok(stmt
            .query_map(params![after, limit], event_row)?
            .collect::<Result<_, _>>()?)
    }

    /// The newest event's id (0 if none).
    pub fn last_event_id(&self) -> Result<i64, Error> {
        Ok(self
            .conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM events", [], |r| r.get(0))?)
    }

    /// Queue a typed action for `machine`'s agent; returns its id.
    pub fn enqueue_command(
        &self,
        machine: &str,
        kind: CommandKind,
        unit: &serde_json::Value,
        lines: u32,
    ) -> Result<i64, Error> {
        self.conn.execute(
            "INSERT INTO commands (machine, kind, unit, lines, state, created_at) VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
            params![machine, kind.as_wire(), unit.to_string(), lines, now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Hand `machine`'s oldest pending command younger than `max_age` to
    /// its agent; older ones are cancelled (nobody waits for them).
    pub fn claim_command(
        &self,
        machine: &str,
        max_age: Duration,
    ) -> Result<Option<Command>, Error> {
        let oldest = now() - i64::try_from(max_age.as_secs()).unwrap_or(i64::MAX);
        self.conn.execute(
            "UPDATE commands SET state = 'cancelled'
             WHERE machine = ?1 AND state = 'pending' AND created_at < ?2",
            params![machine, oldest],
        )?;
        let row: Option<(i64, String, String, u32)> = self
            .conn
            .query_row(
                "UPDATE commands SET state = 'running' WHERE id = (
                   SELECT id FROM commands WHERE machine = ?1 AND state = 'pending' ORDER BY id LIMIT 1)
                 RETURNING id, kind, unit, lines",
                [machine],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        row.map(|(id, kind, unit, lines)| {
            Ok(Command {
                id,
                machine: machine.to_owned(),
                kind: CommandKind::from_wire(&kind)
                    .ok_or_else(|| format!("bad command kind {kind:?}"))?,
                unit: serde_json::from_str(&unit)?,
                lines,
            })
        })
        .transpose()
    }

    /// Record the agent's answer; false if the command isn't `machine`'s
    /// or no longer running (cancelled).
    pub fn finish_command(
        &self,
        id: i64,
        machine: &str,
        ok: bool,
        output: &str,
    ) -> Result<bool, Error> {
        let n = self.conn.execute(
            "UPDATE commands SET state = 'done', ok = ?3, output = ?4
             WHERE id = ?1 AND machine = ?2 AND state = 'running'",
            params![id, machine, ok, output],
        )?;
        Ok(n > 0)
    }

    /// Where command `id` stands, and its machine.
    pub fn command_state(&self, id: i64) -> Result<Option<(String, CommandState)>, Error> {
        let row: Option<(String, String, Option<bool>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT machine, state, ok, output FROM commands WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        Ok(row.map(|(machine, state, ok, output)| {
            let state = match state.as_str() {
                "pending" => CommandState::Pending,
                "running" => CommandState::Running,
                "done" => CommandState::Done {
                    ok: ok.unwrap_or(false),
                    output: output.unwrap_or_default(),
                },
                _ => CommandState::Cancelled,
            };
            (machine, state)
        }))
    }

    /// Cancel command `id` unless it finished; true if it was cancelled.
    pub fn cancel_command(&self, id: i64) -> Result<bool, Error> {
        let n = self.conn.execute(
            "UPDATE commands SET state = 'cancelled' WHERE id = ?1 AND state IN ('pending', 'running')",
            [id],
        )?;
        Ok(n > 0)
    }

    /// At startup: every command still pending or running belonged to an
    /// action of the previous process, which nobody waits for any more.
    pub fn cancel_orphaned_commands(&self) -> Result<usize, Error> {
        Ok(self.conn.execute(
            "UPDATE commands SET state = 'cancelled' WHERE state IN ('pending', 'running')",
            [],
        )?)
    }

    /// Drop a finished command's output once delivered (logs may hold what
    /// an app should never have printed).
    pub fn forget_output(&self, id: i64) -> Result<(), Error> {
        self.conn.execute(
            "UPDATE commands SET output = NULL WHERE id = ?1 AND state = 'done'",
            [id],
        )?;
        Ok(())
    }

    /// Whether `release` was released to `machine` (its rollout row says
    /// so, or the release predates rollouts): what an agent may report on.
    pub fn released_to(&self, machine: &str, release: i64) -> Result<bool, Error> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM release_machines m
               LEFT JOIN rollouts r ON r.release = m.release AND r.machine = m.machine
               WHERE m.machine = ?1 AND m.release = ?2 AND (r.state IS NULL OR r.state = 'released'))",
            params![machine, release],
            |r| r.get(0),
        )?)
    }

    #[cfg(test)]
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use jacquard_api::{DesiredUnit, UnitOutcome, UnitReport};
    use jacquard_plan::{Policy, Sources, Unit};

    use super::*;

    pub(crate) fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("jacquard-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("state.db")
    }

    pub(crate) fn desired(path: &str) -> MachineDesired {
        MachineDesired {
            policy: Policy::default(),
            units: vec![DesiredUnit {
                unit: serde_json::from_str::<Unit>(r#"{"id":"system","kind":"nixos"}"#).unwrap(),
                path: path.into(),
            }],
        }
    }

    #[test]
    fn releases_desired_and_reports() {
        let db = temp_db("store");
        let mut s = Store::open(&db).unwrap();
        assert!(s.latest().unwrap().is_none());
        assert!(s.desired("box", None).unwrap().is_none());

        let plan = Plan::new(Sources {
            machines: Some("github:a/b/r1".into()),
            deployments: None,
        });
        let mut m = IndexMap::new();
        m.insert("box".to_owned(), desired("/nix/store/a"));
        let r1 = s
            .create_release(
                "poll",
                "controller",
                Some("github:a/b/r1"),
                &plan,
                &m,
                Gate::Policy,
            )
            .unwrap();
        m.insert("box".to_owned(), desired("/nix/store/b"));
        let r2 = s
            .create_release("manual", "cli", None, &plan, &m, Gate::Immediate)
            .unwrap();
        assert!(r2 > r1);

        // Long-poll semantics: only the newest, and only if newer than `since`.
        let d = s.desired("box", None).unwrap().unwrap();
        assert_eq!(
            (d.release, d.desired.units[0].path.as_str()),
            (r2, "/nix/store/b")
        );
        assert_eq!(s.desired("box", Some(r1)).unwrap().unwrap().release, r2);
        assert!(s.desired("box", Some(r2)).unwrap().is_none());
        assert!(s.desired("other", None).unwrap().is_none());
        assert_eq!(s.latest_source().unwrap().as_deref(), Some("github:a/b/r1"));
        assert_eq!(s.seen("machines").unwrap(), None);
        s.set_seen("machines", "x").unwrap();
        s.set_seen("machines", "y").unwrap();
        assert_eq!(s.seen("machines").unwrap().as_deref(), Some("y"));
        assert_eq!(
            s.release(r1).unwrap().unwrap().machines["box"],
            desired("/nix/store/a")
        );
        assert!(s.release(999).unwrap().is_none());
        let latest = s.latest().unwrap().unwrap();
        assert_eq!(latest.id, r2);
        assert_eq!(latest.machines["box"], desired("/nix/store/b"));

        s.record_report(&Report {
            machine: "box".into(),
            release: r2,
            healthy: true,
            generation: Some("/nix/store/b".into()),
            units: vec![UnitReport {
                id: "system".into(),
                path: "/nix/store/b".into(),
                outcome: UnitOutcome::Activated,
                detail: String::new(),
            }],
            log: String::new(),
        })
        .unwrap();
        let st = s.status().unwrap();
        let latest = s.latest_desired().unwrap().unwrap();
        assert_eq!(latest.release, r2);
        assert_eq!(latest.machines["box"], desired("/nix/store/b"));
        assert_eq!(latest.addresses["box"], "box");
        assert_eq!(st.releases.len(), 2);
        assert_eq!(st.machines[0].release, r2);
        assert!(st.machines[0].healthy);
        assert_eq!(st.events[0].kind, "report");
        assert_eq!(st.events[0].detail, "system=activated");
        assert_eq!(st.events[1].kind, "release");

        assert_eq!(s.reports().unwrap()["box"].1.units[0].id, "system");
        assert_eq!(s.previous_release(r2).unwrap().unwrap().id, r1);
        assert!(s.release_info(99).unwrap().is_none());
        let last = s.last_event_id().unwrap();
        assert_eq!(s.events_after(last - 1, 10).unwrap()[0].kind, "report");

        // The audit log is append-only.
        assert!(s.conn().execute("DELETE FROM events", []).is_err());
        assert!(
            s.conn()
                .execute("UPDATE events SET outcome = 'x'", [])
                .is_err()
        );
    }

    #[test]
    fn rollouts_gate_delivery_and_announce_approvals() {
        let db = temp_db("rollouts");
        let mut s = Store::open(&db).unwrap();
        let plan = Plan::new(Sources::default());
        let mut gated = desired("/nix/store/a");
        gated.policy.mode = jacquard_plan::PolicyMode::Approve;
        let mut m = IndexMap::new();
        m.insert("mac".to_owned(), gated);
        m.insert("box".to_owned(), desired("/nix/store/x"));
        let r1 = s
            .create_release("poll", "controller", None, &plan, &m, Gate::Policy)
            .unwrap();
        // `box` moves; `mac` waits, and the wait is announced.
        assert_eq!(s.desired("box", None).unwrap().unwrap().release, r1);
        assert!(s.desired("mac", None).unwrap().is_none());
        let r = s.rollouts(Some(r1)).unwrap();
        let mac = r.iter().find(|r| r.machine == "mac").unwrap();
        assert_eq!(
            (mac.state, mac.mode.as_str()),
            (RolloutState::Pending, "approve")
        );
        assert_eq!(s.rollouts(None).unwrap().len(), 2);
        assert!(
            s.status()
                .unwrap()
                .events
                .iter()
                .any(|e| e.kind == "approval" && e.outcome == "pending" && e.detail == "mac")
        );
        // Approved by an admin: delivered.
        s.approve(r1, &["mac".to_owned()], "alice").unwrap();
        assert_eq!(s.desired("mac", None).unwrap().unwrap().release, r1);
        assert_eq!(
            s.rollouts(Some(r1)).unwrap()[0].state,
            RolloutState::Released
        );
    }

    #[test]
    fn commands_are_claimed_once_and_cancellable() {
        let db = temp_db("commands");
        let s = Store::open(&db).unwrap();
        let unit = serde_json::json!({ "id": "app:web", "kind": "app", "runtime": "native" });
        let id = s
            .enqueue_command("box", CommandKind::Logs, &unit, 50)
            .unwrap();
        let age = Duration::from_secs(600);
        assert!(s.claim_command("other", age).unwrap().is_none());
        let c = s.claim_command("box", age).unwrap().unwrap();
        assert_eq!((c.id, c.kind, c.lines), (id, CommandKind::Logs, 50));
        assert_eq!(c.unit, unit);
        assert!(s.claim_command("box", age).unwrap().is_none());
        assert!(!s.finish_command(id, "other", true, "x").unwrap());
        assert!(s.finish_command(id, "box", true, "lines").unwrap());
        assert_eq!(
            s.command_state(id).unwrap().unwrap().1,
            CommandState::Done {
                ok: true,
                output: "lines".into()
            }
        );
        assert!(!s.cancel_command(id).unwrap());
        // Delivered logs aren't kept.
        s.forget_output(id).unwrap();
        assert_eq!(
            s.command_state(id).unwrap().unwrap().1,
            CommandState::Done {
                ok: true,
                output: String::new()
            }
        );

        let id = s
            .enqueue_command("box", CommandKind::Restart, &unit, 0)
            .unwrap();
        assert!(s.cancel_command(id).unwrap());
        assert!(s.claim_command("box", age).unwrap().is_none());
        assert!(!s.finish_command(id, "box", true, "").unwrap());
        assert_eq!(
            s.command_state(id).unwrap().unwrap(),
            ("box".to_owned(), CommandState::Cancelled)
        );

        // Too old to run (a lost action, a restart): cancelled, not handed out.
        let id = s
            .enqueue_command("box", CommandKind::Restart, &unit, 0)
            .unwrap();
        s.conn()
            .execute(
                "UPDATE commands SET created_at = created_at - 3600 WHERE id = ?1",
                [id],
            )
            .unwrap();
        assert!(s.claim_command("box", age).unwrap().is_none());
        assert_eq!(
            s.command_state(id).unwrap().unwrap().1,
            CommandState::Cancelled
        );
        // Startup cancels whatever the previous process left.
        let id = s
            .enqueue_command("box", CommandKind::Health, &unit, 0)
            .unwrap();
        assert_eq!(s.cancel_orphaned_commands().unwrap(), 1);
        assert_eq!(
            s.command_state(id).unwrap().unwrap().1,
            CommandState::Cancelled
        );
    }

    #[test]
    fn reports_count_only_for_released_releases() {
        let mut s = Store::open(&temp_db("released-to")).unwrap();
        let plan = Plan::new(Sources::default());
        let mut gated = desired("/nix/store/a");
        gated.policy.mode = jacquard_plan::PolicyMode::Approve;
        let mut m = IndexMap::new();
        m.insert("mac".to_owned(), gated);
        m.insert("box".to_owned(), desired("/nix/store/x"));
        let r1 = s
            .create_release("poll", "controller", None, &plan, &m, Gate::Policy)
            .unwrap();
        assert!(s.released_to("box", r1).unwrap());
        // Pending approval, unknown release, unknown machine: no.
        assert!(!s.released_to("mac", r1).unwrap());
        assert!(!s.released_to("box", r1 + 99).unwrap());
        assert!(!s.released_to("other", r1).unwrap());
    }
}
