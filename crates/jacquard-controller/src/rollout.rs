//! Gating a release per machine (DESIGN.md §13.5): the policy decides when
//! a release becomes a machine's desired state.
//!
//! - `auto`: rolls out in waves; a wave starts once every changed `auto`
//!   machine of an earlier wave reported healthy on this release.
//! - `approve`: waits in the approval queue. A newer release supersedes
//!   the pending one (as Loom's `queue_approval` replaced the entry for
//!   the same app: approving a stale revision would deploy something
//!   already known to be stale).
//! - `manual`: waits until `jacquard approve` names it.
//!
//! A machine whose entry didn't change is released at once (nothing to
//! do), and a machine that kept its previous entry because its build is
//! waiting for a builder never holds up a wave: partial releases.
//! `approve`/`manual` machines don't take part in waves either.
//!
//! tend: Jacquard / Daemons / Controller

use jacquard_plan::{Policy, PolicyMode};
use rusqlite::params;

use crate::Error;
use crate::store::{Store, now};

/// How a new release is gated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// Released everywhere at once: operator-made releases of prebuilt
    /// closures (`jacquard controller release`).
    Immediate,
    /// Each machine's own policy.
    Policy,
    /// Like [`Gate::Policy`], but `auto` machines wait for approval too:
    /// scheduled bumps such as nixpkgs (DESIGN.md §13.1).
    Approve,
}

/// Where a release stands on one machine; the API's type, stored by its
/// wire spelling.
pub use jacquard_api::RolloutState;

/// The database spelling of a mode.
pub(crate) fn mode_str(mode: PolicyMode) -> &'static str {
    match mode {
        PolicyMode::Auto => "auto",
        PolicyMode::Approve => "approve",
        PolicyMode::Manual => "manual",
    }
}

/// A new release's state on one machine, and the mode applied.
pub(crate) fn initial(policy: &Policy, changed: bool, gate: Gate) -> (RolloutState, PolicyMode) {
    let mode = match (gate, policy.mode) {
        (Gate::Approve, PolicyMode::Auto) => PolicyMode::Approve,
        (_, m) => m,
    };
    let state = if !changed || gate == Gate::Immediate {
        RolloutState::Released
    } else {
        match mode {
            PolicyMode::Auto => RolloutState::Waiting,
            PolicyMode::Approve | PolicyMode::Manual => RolloutState::Pending,
        }
    };
    (state, mode)
}

/// One machine's row of a release, as the wave rule sees it.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub(crate) machine: String,
    pub(crate) state: String,
    pub(crate) mode: String,
    pub(crate) wave: u32,
    pub(crate) changed: bool,
}

/// Whether wave `wave` may start: every changed `auto` machine of an
/// earlier wave is released and healthy on this release.
pub(crate) fn wave_ready(rows: &[Row], wave: u32, healthy: &dyn Fn(&str) -> bool) -> bool {
    rows.iter()
        .filter(|r| r.mode == "auto" && r.changed && r.wave < wave && r.state != "superseded")
        .all(|r| r.state == "released" && healthy(&r.machine))
}

impl Store {
    fn rows(&self, release: i64) -> Result<Vec<Row>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT machine, state, mode, wave, changed FROM rollouts WHERE release = ?1 ORDER BY rowid",
        )?;
        let rows = stmt
            .query_map([release], |r| {
                Ok(Row {
                    machine: r.get(0)?,
                    state: r.get(1)?,
                    mode: r.get(2)?,
                    wave: r.get(3)?,
                    changed: r.get(4)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// Whether `machine` last reported healthy on `release` or later.
    fn healthy_on(&self, machine: &str, release: i64) -> Result<bool, Error> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM machine_status WHERE machine = ?1 AND release >= ?2 AND healthy",
            params![machine, release],
            |r| r.get::<_, i64>(0),
        )? > 0)
    }

    fn set_state(&self, release: i64, machine: &str, state: RolloutState) -> Result<(), Error> {
        self.conn.execute(
            "UPDATE rollouts SET state = ?1, updated_at = ?2 WHERE release = ?3 AND machine = ?4",
            params![state.as_wire(), now(), release, machine],
        )?;
        Ok(())
    }

    /// Start every wave whose predecessors are healthy; returns the
    /// `(release, machine)` pairs released. Called after each release and
    /// each agent report.
    pub fn advance_waves(&self) -> Result<Vec<(i64, String)>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT release FROM rollouts WHERE state = 'waiting' ORDER BY release",
        )?;
        let releases: Vec<i64> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let mut started = Vec::new();
        for release in releases {
            let rows = self.rows(release)?;
            // Health is looked up once per machine per pass.
            let mut health = indexmap::IndexMap::new();
            for r in &rows {
                health.insert(r.machine.clone(), self.healthy_on(&r.machine, release)?);
            }
            let healthy = |m: &str| health.get(m).copied().unwrap_or(false);
            for r in rows.iter().filter(|r| r.state == "waiting") {
                if wave_ready(&rows, r.wave, &healthy) {
                    self.set_state(release, &r.machine, RolloutState::Released)?;
                    self.event(
                        "rollout",
                        "controller",
                        &release.to_string(),
                        "ok",
                        &format!("{}: wave {} started", r.machine, r.wave),
                    )?;
                    started.push((release, r.machine.clone()));
                }
            }
        }
        Ok(started)
    }

    /// `jacquard approve <release> [machine…]`: release the pending
    /// machines (all of them if `machines` is empty). A superseded or
    /// unknown machine is an error, and nothing is approved then. Audited
    /// as `actor`, also when refused.
    pub fn approve(
        &self,
        release: i64,
        machines: &[String],
        actor: &str,
    ) -> Result<Vec<String>, Error> {
        let rows = self.rows(release)?;
        let refuse = |why: String| -> Result<Vec<String>, Error> {
            self.event("approve", actor, &release.to_string(), "refused", &why)?;
            Err(why.into())
        };
        if rows.is_empty() {
            return refuse(format!("release {release} has no rollout"));
        }
        let want: Vec<&Row> = if machines.is_empty() {
            rows.iter().filter(|r| r.state == "pending").collect()
        } else {
            let mut want = Vec::new();
            for m in machines {
                match rows.iter().find(|r| &r.machine == m) {
                    None => return refuse(format!("{m} is not part of release {release}")),
                    Some(r) if r.state == "superseded" => {
                        let newer = self.newest_for(m)?;
                        return refuse(format!(
                            "{m}: release {release} was superseded by release {newer}"
                        ));
                    }
                    Some(r) if r.state != "pending" => {
                        return refuse(format!(
                            "{m}: release {release} is {}, not pending",
                            r.state
                        ));
                    }
                    Some(r) => want.push(r),
                }
            }
            want
        };
        if want.is_empty() {
            return refuse(format!("release {release} has nothing pending"));
        }
        let mut approved = Vec::new();
        for r in want {
            // Only while still pending: a release the poller superseded
            // since the rows were read must not become desired again.
            let n = self.conn.execute(
                "UPDATE rollouts SET state = 'released', updated_at = ?1
                 WHERE release = ?2 AND machine = ?3 AND state = 'pending'",
                params![now(), release, r.machine],
            )?;
            if n == 0 {
                self.event(
                    "approve",
                    actor,
                    &release.to_string(),
                    "refused",
                    &format!("{}: superseded while approving", r.machine),
                )?;
                continue;
            }
            self.event("approve", actor, &release.to_string(), "ok", &r.machine)?;
            approved.push(r.machine.clone());
        }
        if approved.is_empty() {
            return Err(format!("release {release}: superseded while approving").into());
        }
        Ok(approved)
    }

    /// The machines of `release` waiting for approval.
    pub fn pending(&self, release: i64) -> Result<Vec<String>, Error> {
        Ok(self
            .rows(release)?
            .into_iter()
            .filter(|r| r.state == "pending")
            .map(|r| r.machine)
            .collect())
    }

    fn newest_for(&self, machine: &str) -> Result<i64, Error> {
        Ok(self.conn.query_row(
            "SELECT max(release) FROM rollouts WHERE machine = ?1",
            [machine],
            |r| r.get(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;
    use jacquard_api::{MachineDesired, Report};
    use jacquard_plan::{Plan, Sources};

    use super::*;
    use crate::store::tests::{desired, temp_db};

    fn with(path: &str, mode: PolicyMode, wave: u32) -> MachineDesired {
        let mut d = desired(path);
        d.policy.mode = mode;
        d.policy.wave = wave;
        d
    }

    fn release(s: &mut Store, ms: &[(&str, MachineDesired)], gate: Gate) -> i64 {
        let machines: IndexMap<String, MachineDesired> = ms
            .iter()
            .map(|(m, d)| ((*m).to_owned(), d.clone()))
            .collect();
        s.create_release(
            "test",
            "t",
            None,
            &Plan::new(Sources::default()),
            &machines,
            gate,
        )
        .unwrap()
    }

    fn report(s: &Store, machine: &str, release: i64, healthy: bool) {
        s.record_report(&Report {
            machine: machine.into(),
            release,
            healthy,
            generation: None,
            units: vec![],
            log: String::new(),
        })
        .unwrap();
        s.advance_waves().unwrap();
    }

    fn at(s: &Store, machine: &str) -> Option<i64> {
        s.desired(machine, None).unwrap().map(|d| d.release)
    }

    fn state(s: &Store, release: i64, machine: &str) -> String {
        s.rows(release)
            .unwrap()
            .into_iter()
            .find(|r| r.machine == machine)
            .unwrap()
            .state
    }

    #[test]
    fn initial_states() {
        let p = |mode| Policy {
            mode,
            ..Policy::default()
        };
        use PolicyMode::*;
        use RolloutState::*;
        assert_eq!(initial(&p(Auto), true, Gate::Policy), (Waiting, Auto));
        assert_eq!(initial(&p(Auto), false, Gate::Policy), (Released, Auto));
        assert_eq!(initial(&p(Approve), true, Gate::Policy), (Pending, Approve));
        assert_eq!(initial(&p(Manual), true, Gate::Policy), (Pending, Manual));
        // Scheduled bumps: auto machines wait for approval too.
        assert_eq!(initial(&p(Auto), true, Gate::Approve), (Pending, Approve));
        assert_eq!(initial(&p(Manual), true, Gate::Approve), (Pending, Manual));
        assert_eq!(
            initial(&p(Manual), true, Gate::Immediate),
            (Released, Manual)
        );
    }

    #[test]
    fn waves_start_only_when_the_previous_one_is_healthy() {
        let mut s = Store::open(&temp_db("waves")).unwrap();
        let r1 = release(
            &mut s,
            &[
                ("a1", with("/nix/store/a-1", PolicyMode::Auto, 1)),
                ("b1", with("/nix/store/b-1", PolicyMode::Auto, 1)),
                ("c2", with("/nix/store/c-1", PolicyMode::Auto, 2)),
                ("d3", with("/nix/store/d-1", PolicyMode::Auto, 3)),
            ],
            Gate::Policy,
        );
        // Wave 1 starts at once; later waves wait.
        assert_eq!((at(&s, "a1"), at(&s, "b1")), (Some(r1), Some(r1)));
        assert_eq!((at(&s, "c2"), at(&s, "d3")), (None, None));
        report(&s, "a1", r1, true);
        assert_eq!(at(&s, "c2"), None, "b1 hasn't reported");
        report(&s, "b1", r1, false);
        assert_eq!(at(&s, "c2"), None, "b1 is unhealthy");
        report(&s, "b1", r1, true);
        assert_eq!((at(&s, "c2"), at(&s, "d3")), (Some(r1), None));
        report(&s, "c2", r1, true);
        assert_eq!(at(&s, "d3"), Some(r1));

        // Only changed machines gate: r2 changes c2 only, so wave 2 starts
        // at once, and wave 3 (d3 unchanged) is released immediately.
        let r2 = release(
            &mut s,
            &[
                ("a1", with("/nix/store/a-1", PolicyMode::Auto, 1)),
                ("b1", with("/nix/store/b-1", PolicyMode::Auto, 1)),
                ("c2", with("/nix/store/c-2", PolicyMode::Auto, 2)),
                ("d3", with("/nix/store/d-1", PolicyMode::Auto, 3)),
            ],
            Gate::Policy,
        );
        for m in ["a1", "b1", "c2", "d3"] {
            assert_eq!(at(&s, m), Some(r2), "{m}");
        }
    }

    #[test]
    fn waiting_for_a_builder_does_not_block_others() {
        // b1's build is waiting for its builder: compose kept its previous
        // entry, so it's unchanged here and doesn't hold wave 2.
        let mut s = Store::open(&temp_db("partial")).unwrap();
        let first = [
            ("a1", with("/nix/store/a-1", PolicyMode::Auto, 1)),
            ("b1", with("/nix/store/b-1", PolicyMode::Auto, 1)),
            ("c2", with("/nix/store/c-1", PolicyMode::Auto, 2)),
        ];
        let r1 = release(&mut s, &first, Gate::Immediate);
        let r2 = release(
            &mut s,
            &[
                ("a1", with("/nix/store/a-2", PolicyMode::Auto, 1)),
                ("b1", with("/nix/store/b-1", PolicyMode::Auto, 1)),
                ("c2", with("/nix/store/c-2", PolicyMode::Auto, 2)),
            ],
            Gate::Policy,
        );
        assert!(r2 > r1);
        assert_eq!(
            (at(&s, "a1"), at(&s, "b1"), at(&s, "c2")),
            (Some(r2), Some(r2), Some(r1))
        );
        report(&s, "a1", r2, true);
        assert_eq!(at(&s, "c2"), Some(r2));
    }

    #[test]
    fn approvals_and_supersession() {
        let mut s = Store::open(&temp_db("approve")).unwrap();
        let base = release(
            &mut s,
            &[
                ("web", with("/nix/store/w-1", PolicyMode::Auto, 1)),
                ("mac", with("/nix/store/m-1", PolicyMode::Approve, 1)),
                ("pi", with("/nix/store/p-1", PolicyMode::Manual, 1)),
            ],
            Gate::Immediate,
        );
        let r1 = release(
            &mut s,
            &[
                ("web", with("/nix/store/w-2", PolicyMode::Auto, 1)),
                ("mac", with("/nix/store/m-2", PolicyMode::Approve, 1)),
                ("pi", with("/nix/store/p-2", PolicyMode::Manual, 1)),
            ],
            Gate::Policy,
        );
        assert_eq!(at(&s, "web"), Some(r1));
        assert_eq!((at(&s, "mac"), at(&s, "pi")), (Some(base), Some(base)));
        assert_eq!(state(&s, r1, "mac"), "pending");

        // A newer release supersedes the pending one.
        let r2 = release(
            &mut s,
            &[
                ("web", with("/nix/store/w-2", PolicyMode::Auto, 1)),
                ("mac", with("/nix/store/m-3", PolicyMode::Approve, 1)),
                ("pi", with("/nix/store/p-2", PolicyMode::Manual, 1)),
            ],
            Gate::Policy,
        );
        assert_eq!(state(&s, r1, "mac"), "superseded");
        assert_eq!(state(&s, r1, "pi"), "superseded");
        let err = s.approve(r1, &["mac".into()], "cli").unwrap_err();
        assert!(err.to_string().contains("superseded by release"), "{err}");
        assert!(s.approve(r2, &["ghost".into()], "cli").is_err());
        assert!(
            s.approve(r2, &["web".into()], "cli").is_err(),
            "web isn't pending"
        );

        // Approving one machine leaves the other pending.
        assert_eq!(s.approve(r2, &["mac".into()], "cli").unwrap(), ["mac"]);
        assert_eq!((at(&s, "mac"), at(&s, "pi")), (Some(r2), Some(base)));
        // Then the rest of the release.
        assert_eq!(s.approve(r2, &[], "cli").unwrap(), ["pi"]);
        assert_eq!(at(&s, "pi"), Some(r2));
        assert!(s.approve(r2, &[], "cli").is_err(), "nothing left");

        let events = s.status().unwrap().events;
        assert!(
            events
                .iter()
                .any(|e| e.kind == "approve" && e.outcome == "refused")
        );
        assert!(
            events
                .iter()
                .any(|e| e.kind == "approve" && e.outcome == "ok" && e.detail == "pi")
        );

        // Scheduled bumps hold auto machines for approval.
        let r3 = release(
            &mut s,
            &[("web", with("/nix/store/w-3", PolicyMode::Auto, 1))],
            Gate::Approve,
        );
        assert_eq!(at(&s, "web"), Some(r2));
        assert_eq!(s.approve(r3, &[], "cli").unwrap(), ["web"]);
        assert_eq!(at(&s, "web"), Some(r3));
        let st = s.status().unwrap();
        assert!(
            st.rollouts
                .iter()
                .any(|r| r.release == r3 && r.machine == "web" && r.mode == "approve")
        );
    }
}
