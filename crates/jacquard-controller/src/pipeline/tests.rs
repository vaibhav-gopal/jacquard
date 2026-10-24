//! The pipeline against real git repositories (a bare `origin` for the
//! deployments repo, a second clone playing a human, an app repo for
//! watches) and a scripted [`Fleet`]: evaluation reads the worktree's
//! `flake.lock`, so what gets released follows the lock exactly.
//!
//! tend: Jacquard / Daemons / Controller

use std::path::Path;
use std::sync::{Arc, Mutex};

use jacquard_api::Report;
use jacquard_git::testing::{another_clone, commit_and_push, origin_with, temp_dir};
use jacquard_plan::{Machine, Plan, Sources};
use serde_json::json;

use super::*;
use crate::fleet::BuildError;
use crate::store::tests::temp_db;

type Update = Box<dyn FnMut(&Path, &str) -> Result<(), String> + Send>;

#[derive(Default)]
struct Script {
    /// `(rev, machine)` pairs that fail to evaluate.
    eval_fails: Vec<(String, String)>,
    /// drvs that fail to build.
    build_fails: Vec<String>,
    /// What `nix flake update` does.
    update: Option<Update>,
}

#[derive(Clone)]
struct FakeFleet(Arc<Mutex<Script>>);

impl std::fmt::Debug for FakeFleet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeFleet")
    }
}

impl FakeFleet {
    fn script(&self) -> std::sync::MutexGuard<'_, Script> {
        self.0.lock().unwrap()
    }
}

fn machine(name: &str, wave: u32, rev: &str) -> Machine {
    serde_json::from_value(json!({
        "platform": "nixos", "system": "x86_64-linux", "address": name,
        "policy": { "wave": wave },
        "units": [ { "id": "app:hello", "kind": "app", "runtime": "native",
                     "drvPath": format!("/nix/store/{name}-hello-{rev}.drv") } ]
    }))
    .unwrap()
}

impl Fleet for FakeFleet {
    fn locked(&self, flakeref: &str) -> Result<String, String> {
        Ok(flakeref.to_owned())
    }

    fn evaluate(
        &self,
        _machines: Option<&str>,
        deployments: Option<&str>,
        only: Option<&[String]>,
    ) -> Result<SourceEval, String> {
        let dir = deployments
            .and_then(|d| d.strip_prefix("git+file://"))
            .ok_or("no deployments")?;
        let lock =
            FlakeLock::read(&Path::new(dir).join("flake.lock")).map_err(|e| e.to_string())?;
        let rev = lock
            .locked_rev("hello")
            .map_err(|e| e.to_string())?
            .ok_or("no rev")?
            .to_owned();
        let mut eval = SourceEval {
            plan: Plan::new(Sources::default()),
            failures: IndexMap::new(),
        };
        for (name, wave) in [("a1", 1), ("a2", 2)] {
            if only.is_some_and(|o| !o.iter().any(|x| x == name)) {
                continue;
            }
            if self
                .script()
                .eval_fails
                .iter()
                .any(|(r, m)| *r == rev && m == name)
            {
                eval.failures
                    .insert(name.into(), format!("error: {name} is broken at {rev}"));
            } else {
                eval.plan
                    .machines
                    .insert(name.into(), machine(name, wave, &rev));
            }
        }
        Ok(eval)
    }

    fn build(&self, _system: &str, drv: &str) -> Result<String, BuildError> {
        if self.script().build_fails.iter().any(|d| d == drv) {
            return Err(BuildError::Failed(format!("builder for '{drv}' failed")));
        }
        Ok(drv.trim_end_matches(".drv").to_owned())
    }

    fn update_input(&self, dir: &Path, input: &str) -> Result<(), String> {
        let mut s = self.script();
        let f = s.update.as_mut().ok_or("no update scripted")?;
        f(dir, input)
    }
}

fn lock_json(app_url: &str, rev: &str) -> String {
    let v = json!({
        "nodes": {
            "hello": {
                "flake": false,
                "locked": { "narHash": format!("sha256-{rev}"), "rev": rev, "type": "git", "url": app_url },
                "original": { "type": "git", "url": app_url }
            },
            "nixpkgs": {
                "locked": { "narHash": "sha256-n1", "owner": "NixOS", "repo": "nixpkgs", "rev": "n1", "type": "github" },
                "original": { "owner": "NixOS", "repo": "nixpkgs", "type": "github" }
            },
            "root": { "inputs": { "hello": "hello", "nixpkgs": "nixpkgs" } }
        },
        "root": "root",
        "version": 7
    });
    FlakeLock::parse(&v.to_string()).unwrap().to_json().unwrap()
}

/// What `nix flake update` would do: repin one input.
fn set_rev(dir: &Path, input: &str, rev: &str) -> Result<(), String> {
    let path = dir.join("flake.lock");
    let mut lock = FlakeLock::read(&path).map_err(|e| e.to_string())?;
    let locked = lock
        .nodes
        .get_mut(input)
        .and_then(|n| n.locked.as_mut())
        .ok_or("no such input")?;
    locked.insert("rev".into(), json!(rev));
    locked.insert("narHash".into(), json!(format!("sha256-{rev}")));
    lock.write(&path).map_err(|e| e.to_string())
}

struct T {
    p: Pipeline,
    fleet: FakeFleet,
    store: Store,
    human: Repo,
}

impl T {
    fn new(name: &str, app_url: &str, rev: &str) -> Self {
        let root = temp_dir(&format!("pipeline-{name}"));
        let (origin, repo) = origin_with(
            &root,
            &[
                ("flake.nix", "{ outputs = _: { }; }\n"),
                ("flake.lock", &lock_json(app_url, rev)),
                ("placement.toml", "p1\n"),
            ],
            "controller",
        )
        .unwrap();
        let human = another_clone(&root, &origin, "human").unwrap();
        let fleet = FakeFleet(Arc::new(Mutex::new(Script::default())));
        let mut p = Pipeline::new(Box::new(fleet.clone()));
        p.deployments = Some(Workspace {
            repo,
            branch: "main".into(),
        });
        let store = Store::open(&temp_db(&format!("pipeline-{name}"))).unwrap();
        Self {
            p,
            fleet,
            store,
            human,
        }
    }

    fn on_update(&self, f: impl FnMut(&Path, &str) -> Result<(), String> + Send + 'static) {
        self.fleet.script().update = Some(Box::new(f));
    }

    fn change(&mut self, change: Change, gate: Gate) -> Outcome {
        self.p
            .change_input(&mut self.store, "hello", change, "test", "cli", gate)
            .unwrap()
    }

    /// The deployments repo as a human sees it after pulling.
    fn origin_lock(&self) -> FlakeLock {
        self.human.sync("main").unwrap();
        FlakeLock::read(&self.human.dir().join("flake.lock")).unwrap()
    }

    fn origin_subject(&self) -> String {
        self.human.sync("main").unwrap();
        self.human
            .command(["log", "-1", "--format=%s"])
            .run_checked()
            .unwrap()
            .stdout_lossy()
            .trim()
            .to_owned()
    }

    fn controller_clean(&self) -> bool {
        let ws = self.p.deployments.as_ref().unwrap();
        ws.repo.changed_paths().unwrap().is_empty()
    }

    fn path(&self, release: i64, machine: &str) -> String {
        self.store.release(release).unwrap().unwrap().machines[machine].units[0]
            .path
            .clone()
    }

    fn events(&self, kind: &str) -> Vec<(String, String)> {
        self.store
            .status()
            .unwrap()
            .events
            .into_iter()
            .filter(|e| e.kind == kind)
            .map(|e| (e.outcome, e.detail))
            .collect()
    }
}

#[test]
fn bump_commits_and_releases_then_rollback_splices_back() {
    let mut t = T::new("bump", "file:///srv/hello", "r1");
    t.on_update(|dir, input| set_rev(dir, input, "r2"));
    let r1 = t.p.poll_sources(&mut t.store).unwrap().unwrap();
    assert_eq!(t.path(r1, "a1"), "/nix/store/a1-hello-r1");
    // Waves: a2 (wave 2) waits until a1 is healthy.
    assert_eq!(t.store.desired("a2", None).unwrap(), None);
    t.store
        .record_report(&Report {
            machine: "a1".into(),
            release: r1,
            healthy: true,
            generation: None,
            units: vec![],
            log: String::new(),
        })
        .unwrap();
    assert_eq!(t.store.desired("a2", None).unwrap().unwrap().release, r1);
    // Polling again changes nothing.
    assert_eq!(t.p.poll_sources(&mut t.store).unwrap(), None);

    let Outcome::Released(r2) = t.change(Change::Bump, Gate::Policy) else {
        panic!("{:?}", t.events("bump"));
    };
    assert_eq!(t.path(r2, "a1"), "/nix/store/a1-hello-r2");
    assert_eq!(t.origin_lock().locked_rev("hello").unwrap(), Some("r2"));
    assert_eq!(t.origin_subject(), "chore: update hello");
    assert!(t.controller_clean());
    // The poller doesn't release the pushed commit a second time.
    assert_eq!(t.p.poll_sources(&mut t.store).unwrap(), None);
    // Nothing more to bump.
    assert_eq!(t.change(Change::Bump, Gate::Policy), Outcome::UpToDate);

    // Lock-splice rollback: back to r1, through the same pipeline.
    let Outcome::Released(r3) = t.change(Change::Rollback, Gate::Policy) else {
        panic!("{:?}", t.events("rollback"));
    };
    assert_eq!(t.path(r3, "a1"), "/nix/store/a1-hello-r1");
    let lock = t.origin_lock();
    assert_eq!(lock.locked_rev("hello").unwrap(), Some("r1"));
    assert_eq!(lock.locked_rev("nixpkgs").unwrap(), Some("n1"));
    assert_eq!(t.origin_subject(), "revert: roll back hello to r1");
    let rollback = t.events("rollback");
    assert!(
        rollback
            .iter()
            .any(|(_, d)| d.starts_with("pinning r2 → r1")),
        "{rollback:?}"
    );
    assert!(rollback.iter().any(|(o, _)| o == "released"));
    // A rollback is itself reversible: rolling back again finds the r2 pin.
    t.on_update(|_, _| Err("unused".into()));
    assert!(matches!(
        t.change(Change::Rollback, Gate::Policy),
        Outcome::Released(_)
    ));
    assert_eq!(t.origin_lock().locked_rev("hello").unwrap(), Some("r2"));
}

#[test]
fn stage_guard_refuses_changes_beyond_the_input() {
    let mut t = T::new("guard", "file:///srv/hello", "r1");
    t.p.poll_sources(&mut t.store).unwrap();
    let head = t.p.deployments.as_ref().unwrap().repo.head().unwrap();

    // The update also moved nixpkgs.
    t.on_update(|dir, input| {
        set_rev(dir, input, "r2")?;
        set_rev(dir, "nixpkgs", "n2")
    });
    match t.change(Change::Bump, Gate::Policy) {
        Outcome::Blocked(why) => assert!(why.contains("also changed nixpkgs"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(t.controller_clean());

    // The update touched another file.
    t.on_update(|dir, input| {
        set_rev(dir, input, "r2")?;
        std::fs::write(dir.join("placement.toml"), "sneaky\n").map_err(|e| e.to_string())
    });
    match t.change(Change::Bump, Gate::Policy) {
        Outcome::Blocked(why) => assert!(why.contains("more than flake.lock"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(t.controller_clean());
    assert_eq!(t.p.deployments.as_ref().unwrap().repo.head().unwrap(), head);
    assert_eq!(t.origin_lock().locked_rev("hello").unwrap(), Some("r1"));
    assert_eq!(
        t.events("bump")
            .iter()
            .filter(|(o, _)| o == "blocked")
            .count(),
        2
    );
}

#[test]
fn only_new_failures_block() {
    let mut t = T::new("regress", "file:///srv/hello", "r1");
    t.p.poll_sources(&mut t.store).unwrap();
    t.on_update(|dir, input| set_rev(dir, input, "r2"));

    // a2 evaluated at r1 but not at r2: a regression.
    t.fleet.script().eval_fails = vec![("r2".into(), "a2".into())];
    match t.change(Change::Bump, Gate::Policy) {
        Outcome::Blocked(why) => {
            assert!(why.starts_with("a2 evaluated and built before"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    // a1 built at r1 but not at r2: a regression too.
    t.fleet.script().eval_fails = vec![];
    t.fleet.script().build_fails = vec!["/nix/store/a1-hello-r2.drv".into()];
    match t.change(Change::Bump, Gate::Policy) {
        Outcome::Blocked(why) => assert!(why.starts_with("a1 evaluated and built before"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(t.origin_lock().locked_rev("hello").unwrap(), Some("r1"));

    // a2 was already broken at r1: not this bump's fault. a1 proceeds,
    // a2 keeps what it had.
    t.fleet.script().build_fails = vec![];
    t.fleet.script().eval_fails = vec![("r1".into(), "a2".into()), ("r2".into(), "a2".into())];
    let Outcome::Released(r) = t.change(Change::Bump, Gate::Policy) else {
        panic!("{:?}", t.events("bump"));
    };
    assert_eq!(t.path(r, "a1"), "/nix/store/a1-hello-r2");
    assert_eq!(t.path(r, "a2"), "/nix/store/a2-hello-r1");
    assert!(
        t.events("bump")
            .iter()
            .any(|(o, d)| o == "warn" && d.starts_with("a2 already failing")),
        "{:?}",
        t.events("bump")
    );
}

#[test]
fn rebases_when_main_moved_and_abandons_on_conflict() {
    let mut t = T::new("rebase", "file:///srv/hello", "r1");
    t.p.poll_sources(&mut t.store).unwrap();

    // Someone pushes a placement change while the bump is evaluated.
    let human = t.human.clone();
    t.on_update(move |dir, input| {
        human.sync("main").map_err(|e| e.to_string())?;
        commit_and_push(&human, &[("placement.toml", "p2\n")], "placement")
            .map_err(|e| e.to_string())?;
        set_rev(dir, input, "r2")
    });
    let Outcome::Released(_) = t.change(Change::Bump, Gate::Policy) else {
        panic!("{:?}", t.events("bump"));
    };
    assert!(
        t.events("bump")
            .iter()
            .any(|(_, d)| d.contains("(rebased)")),
        "{:?}",
        t.events("bump")
    );
    assert_eq!(t.origin_lock().locked_rev("hello").unwrap(), Some("r2"));
    assert_eq!(
        std::fs::read_to_string(t.human.dir().join("placement.toml")).unwrap(),
        "p2\n"
    );

    // Someone bumps the lock by hand meanwhile: conflict, abandoned.
    let human = t.human.clone();
    t.on_update(move |dir, input| {
        human.sync("main").map_err(|e| e.to_string())?;
        commit_and_push(
            &human,
            &[("flake.lock", &lock_json("file:///srv/hello", "r9"))],
            "manual bump",
        )
        .map_err(|e| e.to_string())?;
        set_rev(dir, input, "r3")
    });
    match t.change(Change::Bump, Gate::Policy) {
        Outcome::Abandoned(why) => assert!(why.contains("rebase conflicted"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(t.controller_clean());
    assert_eq!(t.origin_lock().locked_rev("hello").unwrap(), Some("r9"));
    assert_eq!(t.origin_subject(), "manual bump");
}

#[test]
fn watches_bump_new_upstream_commits_once() {
    let app_root = temp_dir("pipeline-watch-app");
    let (app_origin, app) = origin_with(&app_root, &[("version", "1\n")], "app").unwrap();
    let url = app_origin.display().to_string();
    let c1 = app.head().unwrap();
    let mut t = T::new("watch", &url, &c1);
    let upstream = url.clone();
    t.on_update(move |dir, input| {
        let rev = jacquard_git::ls_remote(&upstream, None, Duration::from_secs(30))
            .map_err(|e| e.to_string())?
            .ok_or("no HEAD")?;
        set_rev(dir, input, &rev)
    });
    t.p.watches = vec![Watch {
        input: "hello".into(),
        checks: false,
    }];
    let r1 = t.p.poll_sources(&mut t.store).unwrap().unwrap();

    // Upstream is what's locked: nothing to do.
    t.p.poll_watches(&mut t.store).unwrap();
    assert_eq!(t.store.latest().unwrap().unwrap().id, r1);
    assert_eq!(t.store.seen("watch:hello").unwrap(), Some(c1.clone()));

    // A push upstream is bumped.
    let c2 = commit_and_push(&app, &[("version", "2\n")], "v2").unwrap();
    t.p.poll_watches(&mut t.store).unwrap();
    let r2 = t.store.latest().unwrap().unwrap().id;
    assert!(r2 > r1);
    assert_eq!(t.path(r2, "a1"), format!("/nix/store/a1-hello-{c2}"));
    assert_eq!(
        t.origin_lock().locked_rev("hello").unwrap(),
        Some(c2.as_str())
    );

    // After a rollback, the same upstream commit isn't bumped again.
    let Outcome::Released(r3) = t.change(Change::Rollback, Gate::Policy) else {
        panic!("{:?}", t.events("rollback"));
    };
    t.p.poll_watches(&mut t.store).unwrap();
    t.p.poll_sources(&mut t.store).unwrap();
    assert_eq!(t.store.latest().unwrap().unwrap().id, r3);
    assert_eq!(
        t.origin_lock().locked_rev("hello").unwrap(),
        Some(c1.as_str())
    );

    // The checks gate needs a GitHub input: a plain git one is skipped.
    commit_and_push(&app, &[("version", "3\n")], "v3").unwrap();
    t.p.watches[0].checks = true;
    t.p.poll_watches(&mut t.store).unwrap();
    assert_eq!(t.store.latest().unwrap().unwrap().id, r3);
    assert!(t.events("watch").iter().any(|(o, _)| o == "skipped"));
}

#[test]
fn scheduled_bumps_wait_for_approval() {
    let mut t = T::new("schedule", "file:///srv/hello", "r1");
    t.on_update(|dir, input| set_rev(dir, input, "r2"));
    t.p.schedules = vec![Schedule {
        input: "hello".into(),
        every: Duration::from_secs(100),
        gate: Gate::Approve,
    }];
    let r1 = t.p.poll_sources(&mut t.store).unwrap().unwrap();
    // The first tick starts the clock; nothing before the interval.
    t.p.tick(&mut t.store, 1000).unwrap();
    t.p.tick(&mut t.store, 1050).unwrap();
    assert_eq!(t.store.latest().unwrap().unwrap().id, r1);
    t.p.tick(&mut t.store, 1100).unwrap();
    let r2 = t.store.latest().unwrap().unwrap().id;
    assert!(r2 > r1);
    // a1 is `auto`, but a scheduled bump waits for approval.
    assert_eq!(t.store.desired("a1", None).unwrap().unwrap().release, r1);
    assert_eq!(t.store.approve(r2, &[], "cli").unwrap(), ["a1", "a2"]);
    assert_eq!(t.store.desired("a1", None).unwrap().unwrap().release, r2);
}

#[test]
fn regression_decision() {
    let fails: IndexMap<String, String> = [
        ("a".to_owned(), "x".repeat(300)),
        ("b".to_owned(), "e".to_owned()),
    ]
    .into_iter()
    .collect();
    let before = |a: bool, b: bool| -> IndexMap<String, bool> {
        [("a".to_owned(), a), ("b".to_owned(), b)]
            .into_iter()
            .collect()
    };
    assert_eq!(regressions(&IndexMap::new(), &IndexMap::new()), Ok(None));
    let err = regressions(&fails, &before(true, false)).unwrap_err();
    assert!(err.starts_with("a evaluated and built before"));
    assert!(err.len() < 300, "the error is trimmed");
    assert_eq!(
        regressions(&fails, &before(false, false)),
        Ok(Some(
            "a, b already failing before this change, not blocking on it".into()
        ))
    );
}
