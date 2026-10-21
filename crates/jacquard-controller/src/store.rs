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
    Desired, Event, Latest as LatestDesired, MachineDesired, MachineState, ReleaseInfo, Report,
    Status,
};
use jacquard_plan::Plan;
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
CREATE TABLE IF NOT EXISTS waiting (
  machine TEXT PRIMARY KEY,
  system TEXT NOT NULL,
  since INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS events_no_update BEFORE UPDATE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
CREATE TRIGGER IF NOT EXISTS events_no_delete BEFORE DELETE ON events
  BEGIN SELECT RAISE(ABORT, 'events are append-only'); END;
";

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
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

    /// Machines waiting for their system's builder (a partial release):
    /// machine → system.
    pub fn waiting(&self) -> Result<IndexMap<String, String>, Error> {
        let mut stmt = self
            .conn
            .prepare("SELECT machine, system FROM waiting ORDER BY machine")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Replace the set of waiting machines.
    pub fn set_waiting(&mut self, waiting: &IndexMap<String, String>) -> Result<(), Error> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM waiting", [])?;
        for (machine, system) in waiting {
            tx.execute(
                "INSERT INTO waiting (machine, system, since) VALUES (?1, ?2, ?3)",
                params![machine, system, now()],
            )?;
        }
        tx.commit()?;
        Ok(())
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
        for (machine, desired) in machines {
            tx.execute(
                "INSERT INTO release_machines (release, machine, desired) VALUES (?1, ?2, ?3)",
                params![id, machine, serde_json::to_string(desired)?],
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
                "SELECT release, desired FROM release_machines WHERE machine = ?1 AND release > ?2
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
        let releases = stmt
            .query_map([], |r| {
                Ok(ReleaseInfo {
                    id: r.get(0)?,
                    created_at: r.get(1)?,
                    trigger: r.get(2)?,
                    source: r.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?;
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
        let events = stmt
            .query_map([], |r| {
                Ok(Event {
                    id: r.get(0)?,
                    at: r.get(1)?,
                    kind: r.get(2)?,
                    actor: r.get(3)?,
                    target: r.get(4)?,
                    outcome: r.get(5)?,
                    detail: r.get(6)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        let latest = self.latest()?.map(|l| LatestDesired {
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
        });
        Ok(Status {
            latest,
            releases,
            machines,
            events,
        })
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
        let latest = st.latest.as_ref().unwrap();
        assert_eq!(latest.release, r2);
        assert_eq!(latest.machines["box"], desired("/nix/store/b"));
        assert_eq!(latest.addresses["box"], "box");
        assert_eq!(st.releases.len(), 2);
        assert_eq!(st.machines[0].release, r2);
        assert!(st.machines[0].healthy);
        assert_eq!(st.events[0].kind, "report");
        assert_eq!(st.events[0].detail, "system=activated");
        assert_eq!(st.events[1].kind, "release");

        // Partial releases: who waits for a builder.
        assert!(s.waiting().unwrap().is_empty());
        let mut w = IndexMap::new();
        w.insert("pi".to_owned(), "aarch64-linux".to_owned());
        s.set_waiting(&w).unwrap();
        assert_eq!(s.waiting().unwrap(), w);
        s.set_waiting(&IndexMap::new()).unwrap();
        assert!(s.waiting().unwrap().is_empty());

        // The audit log is append-only.
        assert!(s.conn().execute("DELETE FROM events", []).is_err());
        assert!(
            s.conn()
                .execute("UPDATE events SET outcome = 'x'", [])
                .is_err()
        );
    }
}
