//! The controller (DESIGN.md §12, §13, §17): polls the sources, bumps
//! inputs in the deployments repo, creates and gates releases, keeps state
//! in SQLite and serves agents over HTTP.
//!
//! - [`store`]: SQLite state and the append-only audit log.
//! - [`release`]: drvPath diff, builds, manual and rollback releases.
//! - [`rollout`]: per-machine gating: waves, approvals, supersession.
//! - [`pipeline`]: source polling, input bumps, lock-splice rollbacks.
//! - [`fleet`]: evaluation and builds (Nix, remote builders by system),
//!   behind a trait.
//! - [`checks`]: the optional GitHub checks gate for watched inputs.
//! - [`server`]: the HTTP API (long-poll desired state, reports, status,
//!   the event stream, the embedded dashboard).
//! - [`dashboard`]: the dashboard's queries and typed actions (approve,
//!   rollback, release now, unit commands), run by [`actions`] (locks,
//!   timeouts, cancellation).
//! - [`identity`]: who is calling (Tailscale `WhoIs`, or a static allowlist).
//! - [`notify`]: ntfy and webhook sinks.
//!
//! The binary cache is not Rust: the NixOS module runs harmonia, which
//! signs the controller's store on the fly (§16).
//!
//! tend: Jacquard / Daemons / Controller

// A daemon: logs go to stderr (the journal).
#![allow(clippy::print_stderr)]

pub mod actions;
pub mod checks;
pub mod dashboard;
pub mod fleet;
pub mod identity;
pub mod notify;
pub mod pipeline;
pub mod release;
pub mod rollout;
pub mod server;
pub mod store;
mod web;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use jacquard_git::Repo;
use jacquard_nix::Nix;

pub use fleet::Builders;
pub use identity::{Allowlist, DEFAULT_AGENT_TAG, Identify, Tailscale};
pub use notify::Sink;
pub use pipeline::{Pipeline, Schedule, Watch, Workspace};
pub use rollout::Gate;
pub use store::Store;

/// Errors cross threads and the CLI boundary as boxed errors.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Database file name inside the state directory.
pub const DB_FILE: &str = "controller.db";

/// One log line on stderr.
pub(crate) fn log(msg: &str) {
    eprintln!("{msg}");
}

/// The deployments repo the controller bumps inputs in (DESIGN.md §6).
#[derive(Debug, Clone)]
pub struct DeploymentsConfig {
    /// Git URL to clone and push to.
    pub url: String,
    /// The branch releases come from.
    pub branch: String,
    /// Deploy key with write access to this repo only.
    pub ssh_key: Option<PathBuf>,
}

/// Controller settings.
#[derive(Debug)]
pub struct Config {
    /// Machine source flakeref; `None`: no machine source (apps only, or
    /// manual releases only).
    pub machines: Option<String>,
    /// The deployments repo; `None`: no apps, no bumps.
    pub deployments: Option<DeploymentsConfig>,
    /// Remote builders by system.
    pub builders: Builders,
    /// Inputs polled upstream.
    pub watches: Vec<Watch>,
    /// Inputs bumped on a timer.
    pub schedules: Vec<Schedule>,
    /// Header file for the GitHub checks gate (a read-only token).
    pub github_headers: Option<PathBuf>,
    /// Jacquard flake providing the Nix library and layer.
    pub lib_flake: Option<String>,
    /// Pause between polls.
    pub poll_interval: Duration,
    /// Where the database (and the deployments clone) live.
    pub state_dir: PathBuf,
    /// `address:port` to listen on.
    pub listen: String,
    /// Who callers are.
    pub identity: Box<dyn Identify>,
    /// Longest long-poll.
    pub max_wait: Duration,
    /// Timeout for each `nix` call.
    pub nix_timeout: Duration,
    /// Tailnet logins allowed to run typed actions.
    pub admins: Vec<String>,
    /// Host names the API answers to beyond the defaults (see
    /// [`server::Context::hosts`]).
    pub hosts: Vec<String>,
    /// Default and longest timeout of a typed action.
    pub action_timeout: Duration,
    /// Where failures, pending approvals and rollbacks are announced.
    pub notify: Vec<Sink>,
}

impl Config {
    /// The database path.
    pub fn db(&self) -> PathBuf {
        self.state_dir.join(DB_FILE)
    }

    fn pipeline(&self) -> Result<Option<Pipeline>, Error> {
        if self.machines.is_none() && self.deployments.is_none() {
            return Ok(None);
        }
        if self.machines.is_some() && self.lib_flake.is_none() {
            return Err(
                "polling a machine source needs the Jacquard flake (--jacquard-flake)".into(),
            );
        }
        let nix = Nix::default().with_timeout(self.nix_timeout);
        let mut p = Pipeline::new(Box::new(fleet::NixFleet::new(
            nix,
            self.lib_flake.clone(),
            self.builders.clone(),
        )));
        p.machines = self.machines.clone();
        if let Some(d) = &self.deployments {
            let repo = Repo::clone_or_open(
                &d.url,
                self.state_dir.join("deployments"),
                &d.branch,
                d.ssh_key.as_deref(),
            )
            .map_err(|e| format!("cloning {}: {}", d.url, e.detail()))?;
            p.deployments = Some(Workspace {
                repo,
                branch: d.branch.clone(),
            });
        } else if !self.watches.is_empty() || !self.schedules.is_empty() {
            return Err("input bumps need the deployments repo (--deployments)".into());
        }
        p.watches = self.watches.clone();
        p.schedules = self.schedules.clone();
        if self.watches.iter().any(|w| w.checks) {
            p.checks = Some(Box::new(checks::GithubChecks {
                api: "https://api.github.com".into(),
                headers: self.github_headers.clone(),
                timeout: Duration::from_secs(30),
            }));
        }
        Ok(Some(p))
    }
}

/// Run the controller: the pipeline (if any source is configured) in the
/// background, the HTTP server in the foreground.
pub fn run(cfg: Config) -> Result<(), Error> {
    std::fs::create_dir_all(&cfg.state_dir)?;
    let db = cfg.db();
    let orphaned = Store::open(&db)?.cancel_orphaned_commands()?;
    if orphaned > 0 {
        log(&format!(
            "cancelled {orphaned} agent command(s) left by the previous run"
        ));
    }
    let pipeline = cfg.pipeline()?.map(|p| Arc::new(Mutex::new(p)));
    let mut poll_now = None;
    if let Some(p) = &pipeline {
        let (p, db, every) = (Arc::clone(p), db.clone(), cfg.poll_interval);
        let (tx, rx) = mpsc::channel();
        poll_now = Some(tx);
        thread::spawn(move || poll_loop(&db, &p, every, &rx));
    }
    if !cfg.notify.is_empty() {
        let (db, sinks) = (db.clone(), cfg.notify.clone());
        thread::spawn(move || notify::run(&db, &sinks));
    }
    let ctx = Arc::new(server::Context {
        admins: cfg.admins,
        hosts: cfg.hosts,
        action_timeout: cfg.action_timeout,
        poll_now,
        pipeline,
        ..server::Context::new(db, cfg.identity, cfg.max_wait)
    });
    server::serve(&cfg.listen, ctx)
}

/// One pipeline tick; the release it made, if any.
fn tick(db: &Path, pipeline: &Mutex<Pipeline>) -> Result<Option<i64>, Error> {
    let mut store = Store::open(db)?;
    let before = store.latest()?.map(|l| l.id);
    let mut p = pipeline.lock().unwrap_or_else(PoisonError::into_inner);
    p.tick(&mut store, store::now())?;
    let after = store.latest()?.map(|l| l.id);
    Ok(after.filter(|a| Some(*a) != before))
}

/// Tick the pipeline every `every`, or at once when asked through `now`
/// (the release action), answering everyone who asked.
fn poll_loop(
    db: &Path,
    pipeline: &Mutex<Pipeline>,
    every: Duration,
    now: &mpsc::Receiver<mpsc::Sender<Result<Option<i64>, String>>>,
) {
    let mut asked = Vec::new();
    loop {
        let result = tick(db, pipeline);
        match &result {
            Ok(Some(id)) => log(&format!("release {id}")),
            Ok(None) => {}
            Err(e) => log(&format!("poll failed: {e}")),
        }
        for reply in asked.drain(..) {
            let _ = mpsc::Sender::send(
                &reply,
                result.as_ref().map(|r| *r).map_err(ToString::to_string),
            );
        }
        match now.recv_timeout(every) {
            Ok(reply) => asked.push(reply),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => thread::sleep(every),
        }
    }
}
