//! The controller (DESIGN.md §12, §13, §17): polls the machine source and
//! the deployments source, creates releases (building on remote builders by
//! system), keeps state in SQLite and serves agents over HTTP.
//!
//! - [`store`]: SQLite state and the append-only audit log.
//! - [`release`]: polling, drvPath diff, builds (remote builders, partial
//!   releases), manual releases.
//! - [`server`]: the HTTP API (long-poll desired state, reports, status).
//! - [`identity`]: who is calling (Tailscale `WhoIs`, or a static allowlist).
//!
//! The binary cache is not Rust: the NixOS module runs harmonia, which
//! signs the controller's store on the fly (§16).

// A daemon: logs go to stderr (the journal).
#![allow(clippy::print_stderr)]

pub mod identity;
pub mod release;
pub mod server;
pub mod store;

use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use jacquard_nix::{MachineSource, Nix};

pub use identity::{Allowlist, DEFAULT_AGENT_TAG, Identify, Tailscale};
pub use release::{Builders, Poller};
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
    /// Deployments source flakeref: its `app:<name>` units join each
    /// release (needs `machines`).
    pub deployments: Option<String>,
    /// Remote builders by system.
    pub builders: Builders,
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
    if cfg.deployments.is_some() && cfg.machines.is_none() {
        return Err("polling the deployments source needs the machine source (--machines)".into());
    }
    if let Some(machines) = cfg.machines.clone() {
        let lib_flake = cfg
            .lib_flake
            .clone()
            .ok_or("polling needs the Jacquard flake (--jacquard-flake)")?;
        let nix = Nix::default().with_timeout(cfg.nix_timeout);
        let poller = Poller {
            source: MachineSource::new(nix.clone(), lib_flake).layered(true),
            nix,
            machines,
            deployments: cfg.deployments.clone(),
            builders: cfg.builders.clone(),
        };
        let db = db.clone();
        let interval = cfg.poll_interval;
        thread::spawn(move || poll_loop(&db, &poller, interval));
    }
    let ctx = Arc::new(server::Context {
        db,
        identity: cfg.identity,
        max_wait: cfg.max_wait,
    });
    server::serve(&cfg.listen, ctx)
}

fn poll_loop(db: &std::path::Path, poller: &Poller, every: Duration) {
    let what = &poller.machines;
    loop {
        let result = Store::open(db).and_then(|mut store| {
            let r = poller.poll_once(&mut store);
            if let Err(e) = &r {
                let _ = store.event("poll", "controller", what, "failed", &e.to_string());
            }
            r
        });
        match result {
            Ok(Some(id)) => log(&format!("release {id} from {what}")),
            Ok(None) => {}
            Err(e) => log(&format!("poll failed: {e}")),
        }
        thread::sleep(every);
    }
}
