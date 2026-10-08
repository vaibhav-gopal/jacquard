//! Controller state in SQLite (DESIGN.md §17), after Loom's `Store`
//! (`loom_deploy/cd.py`): releases, per-machine desired state and status,
//! and an append-only audit log of every privileged action, allowed or not.
//!
//! Every connection is short-lived and per thread; WAL plus a busy timeout
//! let the poller, the HTTP handlers and `jacquard controller release`
//! (another process) share the file.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use jacquard_api::{
    Approval, ApprovalState, Command, CommandKind, Desired, Event, MachineDesired, MachineState,
    ReleaseInfo, Report, Status,
};
use jacquard_plan::{Plan, PolicyMode};
use rusqlite::{Connection, OptionalExtension, params};

use crate::Error;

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
CREATE TRIGGER IF NOT EXISTS events_no_update BEFORE UPDATE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TRIGGER IF NOT EXISTS events_no_delete BEFORE DELETE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TABLE IF NOT EXISTS approvals (
  release INTEGER NOT NULL REFERENCES releases(id),
  machine TEXT NOT NULL,
  state TEXT NOT NULL,
  by TEXT,
  at INTEGER,
  PRIMARY KEY (release, machine)
);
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

fn now() -> i64 {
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
    conn: Connection,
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

    /// The newest release with its plan and desired state.
    pub fn latest(&self) -> Result<Option<Latest>, Error> {
        let row: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT id, plan FROM releases ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((id, plan)) = row else {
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

    /// Record a release (and its audit event) atomically; returns its id.
    pub fn create_release(
        &mut self,
        trigger: &str,
        actor: &str,
        source: Option<&str>,
        plan: &Plan,
        machines: &IndexMap<String, MachineDesired>,
    ) -> Result<i64, Error> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO releases (created_at, trigger, source, plan) VALUES (?1, ?2, ?3, ?4)",
            params![now(), trigger, source, serde_json::to_string(plan)?],
        )?;
        let id = tx.last_insert_rowid();
        let prev: Option<i64> =
            tx.query_row("SELECT MAX(id) FROM releases WHERE id < ?1", [id], |r| {
                r.get(0)
            })?;
        for (machine, desired) in machines {
            let json = serde_json::to_string(desired)?;
            tx.execute(
                "INSERT INTO release_machines (release, machine, desired) VALUES (?1, ?2, ?3)",
                params![id, machine, json],
            )?;
            // Gated machines (policy `approve`/`manual`) wait for an admin
            // whenever what they should run changes; a newer release
            // supersedes a pending one. A rollback is an admin's decision.
            if desired.policy.mode == PolicyMode::Auto {
                continue;
            }
            let old: Option<String> = match prev {
                Some(p) => tx
                    .query_row(
                        "SELECT desired FROM release_machines WHERE release = ?1 AND machine = ?2",
                        params![p, machine],
                        |r| r.get(0),
                    )
                    .optional()?,
                None => None,
            };
            let pending: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM approvals WHERE machine = ?1 AND state = 'pending')",
                [machine],
                |r| r.get(0),
            )?;
            if old.as_deref() == Some(json.as_str()) && !pending {
                continue;
            }
            tx.execute(
                "UPDATE approvals SET state = 'superseded', at = ?2 WHERE machine = ?1 AND state = 'pending'",
                params![machine, now()],
            )?;
            let (state, by, at) = if trigger == "rollback" {
                ("approved", Some(actor), Some(now()))
            } else {
                ("pending", None, None)
            };
            tx.execute(
                "INSERT INTO approvals (release, machine, state, by, at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, machine, state, by, at],
            )?;
            tx.execute(
                "INSERT INTO events (at, kind, actor, target, outcome, detail) VALUES (?1, 'approval', ?2, ?3, ?4, ?5)",
                params![
                    now(),
                    by.unwrap_or("controller"),
                    id.to_string(),
                    if by.is_some() { "ok" } else { "pending" },
                    machine
                ],
            )?;
        }
        let names: Vec<&str> = machines.keys().map(String::as_str).collect();
        tx.execute(
            "INSERT INTO events (at, kind, actor, target, outcome, detail) VALUES (?1, 'release', ?2, ?3, 'ok', ?4)",
            params![
                now(),
                actor,
                id.to_string(),
                format!("{trigger}: {}", names.join(", "))
            ],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// The newest release's desired state for `machine`, if newer than
    /// `since`.
    pub fn desired(&self, machine: &str, since: Option<i64>) -> Result<Option<Desired>, Error> {
        let row: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT release, desired FROM release_machines rm WHERE machine = ?1 AND release > ?2
                   AND NOT EXISTS (SELECT 1 FROM approvals a WHERE a.release = rm.release
                                   AND a.machine = rm.machine AND a.state != 'approved')
                 ORDER BY release DESC LIMIT 1",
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
        )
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
        Ok(Status {
            releases,
            machines,
            events,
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

    /// The plan evaluated for release `id`.
    pub fn release_plan(&self, id: i64) -> Result<Option<Plan>, Error> {
        let plan: Option<String> = self
            .conn
            .query_row("SELECT plan FROM releases WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(plan.map(|p| Plan::from_json(&p)).transpose()?)
    }

    /// What every machine should run in release `id`.
    pub fn release_machines(&self, id: i64) -> Result<IndexMap<String, MachineDesired>, Error> {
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
        Ok(machines)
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

    /// Approvals of `release`, or the 100 newest (pending first).
    pub fn approvals(&self, release: Option<i64>) -> Result<Vec<Approval>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT release, machine, state, by, at FROM approvals WHERE ?1 IS NULL OR release = ?1
             ORDER BY state != 'pending', release DESC, machine LIMIT 100",
        )?;
        let rows = stmt.query_map([release], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (release, machine, state, by, at) = row?;
            out.push(Approval {
                release,
                machine,
                state: ApprovalState::from_wire(&state)
                    .ok_or_else(|| format!("bad approval state {state:?}"))?,
                by,
                at,
            });
        }
        Ok(out)
    }

    /// Approve `machine`'s pending gate on `release` (and audit it);
    /// false if there is none.
    pub fn approve(&self, release: i64, machine: &str, by: &str) -> Result<bool, Error> {
        let n = self.conn.execute(
            "UPDATE approvals SET state = 'approved', by = ?3, at = ?4
             WHERE release = ?1 AND machine = ?2 AND state = 'pending'",
            params![release, machine, by, now()],
        )?;
        if n > 0 {
            self.event("approval", by, &release.to_string(), "ok", machine)?;
        }
        Ok(n > 0)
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

    /// Hand `machine`'s oldest pending command to its agent.
    pub fn claim_command(&self, machine: &str) -> Result<Option<Command>, Error> {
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
            .create_release("poll", "controller", Some("github:a/b/r1"), &plan, &m)
            .unwrap();
        m.insert("box".to_owned(), desired("/nix/store/b"));
        let r2 = s.create_release("manual", "cli", None, &plan, &m).unwrap();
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
        assert_eq!(st.releases.len(), 2);
        assert_eq!(st.machines[0].release, r2);
        assert!(st.machines[0].healthy);
        assert_eq!(st.events[0].kind, "report");
        assert_eq!(st.events[0].detail, "system=activated");
        assert_eq!(st.events[1].kind, "release");

        assert_eq!(s.reports().unwrap()["box"].1.units[0].id, "system");
        assert_eq!(
            s.release_machines(r1).unwrap()["box"],
            desired("/nix/store/a")
        );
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
    fn approvals_gate_delivery() {
        let db = temp_db("approvals");
        let mut s = Store::open(&db).unwrap();
        let plan = Plan::new(Sources::default());
        let gated = |path: &str| {
            let mut d = desired(path);
            d.policy.mode = PolicyMode::Approve;
            d
        };
        let mut m = IndexMap::new();
        m.insert("mac".to_owned(), gated("/nix/store/a"));
        m.insert("box".to_owned(), desired("/nix/store/x"));
        let r1 = s
            .create_release("poll", "controller", None, &plan, &m)
            .unwrap();
        // `box` moves; `mac` waits.
        assert_eq!(s.desired("box", None).unwrap().unwrap().release, r1);
        assert!(s.desired("mac", None).unwrap().is_none());

        // A newer release supersedes the pending one, even though only
        // `box` changed: `mac`'s gate carries over.
        m.insert("box".to_owned(), desired("/nix/store/y"));
        let r2 = s
            .create_release("poll", "controller", None, &plan, &m)
            .unwrap();
        let a = s.approvals(None).unwrap();
        assert_eq!((a[0].release, a[0].state), (r2, ApprovalState::Pending));
        assert_eq!((a[1].release, a[1].state), (r1, ApprovalState::Superseded));
        assert!(s.desired("mac", None).unwrap().is_none());
        assert!(!s.approve(r1, "mac", "alice").unwrap());
        assert!(s.approve(r2, "mac", "alice").unwrap());
        assert_eq!(s.desired("mac", None).unwrap().unwrap().release, r2);
        assert_eq!(
            s.approvals(Some(r2)).unwrap()[0].by.as_deref(),
            Some("alice")
        );

        // Unchanged afterwards: no new gate.
        let r3 = s
            .create_release("poll", "controller", None, &plan, &m)
            .unwrap();
        assert_eq!(s.desired("mac", Some(r2)).unwrap().unwrap().release, r3);
        // A rollback is approved by the admin who made it.
        m.insert("mac".to_owned(), gated("/nix/store/old"));
        let r4 = s
            .create_release("rollback", "alice", None, &plan, &m)
            .unwrap();
        assert_eq!(s.desired("mac", Some(r3)).unwrap().unwrap().release, r4);
    }

    #[test]
    fn commands_are_claimed_once_and_cancellable() {
        let db = temp_db("commands");
        let s = Store::open(&db).unwrap();
        let unit = serde_json::json!({ "id": "app:web", "kind": "app", "runtime": "native" });
        let id = s
            .enqueue_command("box", CommandKind::Logs, &unit, 50)
            .unwrap();
        assert!(s.claim_command("other").unwrap().is_none());
        let c = s.claim_command("box").unwrap().unwrap();
        assert_eq!((c.id, c.kind, c.lines), (id, CommandKind::Logs, 50));
        assert_eq!(c.unit, unit);
        assert!(s.claim_command("box").unwrap().is_none());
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

        let id = s
            .enqueue_command("box", CommandKind::Restart, &unit, 0)
            .unwrap();
        assert!(s.cancel_command(id).unwrap());
        assert!(s.claim_command("box").unwrap().is_none());
        assert!(!s.finish_command(id, "box", true, "").unwrap());
        assert_eq!(
            s.command_state(id).unwrap().unwrap(),
            ("box".to_owned(), CommandState::Cancelled)
        );
    }
}
