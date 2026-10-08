//! The controller (DESIGN.md §12, §13, §17): polls the machine source,
//! creates releases, keeps state in SQLite and serves agents over HTTP.
//!
//! - [`store`]: SQLite state and the append-only audit log.
//! - [`release`]: polling, drvPath diff, builds, manual releases.
//! - [`server`]: the HTTP API (long-poll desired state, reports, status,
//!   the event stream, the embedded dashboard).
//! - [`dashboard`]: the dashboard's queries and typed actions, run by
//!   [`actions`] (locks, timeouts, cancellation).
//! - [`identity`]: who is calling (Tailscale `WhoIs`, or a static allowlist).
//! - [`notify`]: ntfy and webhook sinks.
//!
//! The binary cache is not Rust: the NixOS module runs harmonia, which
//! signs the controller's store on the fly (§16).

// A daemon: logs go to stderr (the journal).
#![allow(clippy::print_stderr)]

pub mod actions;
pub mod dashboard;
pub mod identity;
pub mod notify;
pub mod release;
pub mod server;
pub mod store;
mod web;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use jacquard_nix::{MachineSource, Nix};

pub use identity::{Allowlist, Identify, Tailscale};
pub use notify::Sink;
pub use store::Store;

/// Errors cross threads and the CLI boundary as boxed errors.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Database file name inside the state directory.
pub const DB_FILE: &str = "controller.db";

/// One log line on stderr.
pub(crate) fn log(msg: &str) {
    eprintln!("{msg}");
}

/// Controller settings.
#[derive(Debug)]
pub struct Config {
    /// Machine source flakeref; `None` disables polling (manual releases
    /// only).
    pub machines: Option<String>,
    /// Jacquard flake providing the Nix library and layer.
    pub lib_flake: Option<String>,
    /// Pause between polls.
    pub poll_interval: Duration,
    /// Where the database lives.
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
}

/// Run the controller: the poller (if a source is configured) in the
/// background, the HTTP server in the foreground.
pub fn run(cfg: Config) -> Result<(), Error> {
    std::fs::create_dir_all(&cfg.state_dir)?;
    let db = cfg.db();
    Store::open(&db)?;
    let mut poll_now = None;
    if let Some(flakeref) = cfg.machines.clone() {
        let lib_flake = cfg
            .lib_flake
            .clone()
            .ok_or("polling needs the Jacquard flake (--jacquard-flake)")?;
        let nix = Nix::default().with_timeout(cfg.nix_timeout);
        let source = MachineSource::new(nix.clone(), lib_flake).layered(true);
        let db = db.clone();
        let interval = cfg.poll_interval;
        let (tx, rx) = mpsc::channel();
        poll_now = Some(tx);
        thread::spawn(move || poll_loop(&db, &nix, &source, &flakeref, interval, &rx));
    }
    if !cfg.notify.is_empty() {
        let (db, sinks) = (db.clone(), cfg.notify.clone());
        thread::spawn(move || notify::run(&db, &sinks));
    }
    let ctx = Arc::new(server::Context {
        admins: cfg.admins,
        action_timeout: cfg.action_timeout,
        poll_now,
        ..server::Context::new(db, cfg.identity, cfg.max_wait)
    });
    server::serve(&cfg.listen, ctx)
}

/// Poll every `every`, or at once when asked through `now` (the release
/// action), answering everyone who asked.
fn poll_loop(
    db: &std::path::Path,
    nix: &Nix,
    source: &MachineSource,
    flakeref: &str,
    every: Duration,
    now: &mpsc::Receiver<mpsc::Sender<Result<Option<i64>, String>>>,
) {
    let mut asked = Vec::new();
    loop {
        let result = Store::open(db).and_then(|mut store| {
            let r = release::poll_once(&mut store, nix, source, flakeref);
            if let Err(e) = &r {
                let _ = store.event("poll", "controller", flakeref, "failed", &e.to_string());
            }
            r
        });
        match &result {
            Ok(Some(id)) => log(&format!("release {id} from {flakeref}")),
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
