//! `jacquard controller`: the controller daemon (DESIGN.md §12, §13), and
//! `jacquard controller release` to record a manual release.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use indexmap::IndexMap;
use jacquard_controller::{Allowlist, Config, DB_FILE, Identify, Sink, Store, Tailscale, release};
use jacquard_tailscale::LocalApi;

use super::Result;
use crate::lib_flake;

/// Arguments for `jacquard controller`.
#[derive(Debug, clap::Args)]
pub(crate) struct ControllerArgs {
    #[command(subcommand)]
    pub(crate) action: Option<Action>,

    #[command(flatten)]
    pub(crate) serve: ServeArgs,
}

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Action {
    /// Record a manual release of prebuilt system closures (bootstrap,
    /// recovery, tests). Needs write access to the state directory; the
    /// paths must be in this machine's store (the cache serves them).
    Release(ReleaseArgs),
}

/// Arguments for the daemon.
#[derive(Debug, clap::Args)]
pub(crate) struct ServeArgs {
    /// Machine source flake to poll, e.g. `github:vaibhav-gopal/dotfiles?dir=nix`.
    /// Without it, releases are manual only.
    #[arg(long, value_name = "FLAKEREF")]
    pub(crate) machines: Option<String>,

    /// Seconds between polls of the machine source.
    #[arg(long, default_value_t = 60, value_name = "SECS")]
    pub(crate) poll_interval: u64,

    /// Where the controller keeps its database.
    #[arg(long, default_value = "/var/lib/jacquard", value_name = "DIR")]
    pub(crate) state_dir: PathBuf,

    /// Address to serve the API on.
    #[arg(long, default_value = "0.0.0.0:7840", value_name = "ADDR:PORT")]
    pub(crate) listen: String,

    /// Identify agents by source IP instead of Tailscale `WhoIs`:
    /// `machine=ip`, repeatable (networks without a tailnet).
    #[arg(long, value_name = "MACHINE=IP")]
    pub(crate) allow: Vec<String>,

    /// tailscaled's LocalAPI socket.
    #[arg(long, default_value = jacquard_tailscale::DEFAULT_SOCKET, value_name = "PATH")]
    pub(crate) tailscale_socket: PathBuf,

    /// Longest long-poll an agent may ask for, in seconds.
    #[arg(long, default_value_t = 300, value_name = "SECS")]
    pub(crate) max_wait: u64,

    /// Timeout for each `nix` call, in seconds.
    #[arg(long, default_value_t = 3600, value_name = "SECS")]
    pub(crate) timeout: u64,

    /// Jacquard flake providing the Nix library and layer [default: the
    /// one this binary was built from].
    #[arg(long, env = "JACQUARD_FLAKE", value_name = "FLAKEREF")]
    pub(crate) jacquard_flake: Option<String>,

    /// A tailnet login allowed to run typed actions (release, approve,
    /// rollback, restart, health, logs), repeatable. Nobody else may.
    #[arg(long, value_name = "LOGIN")]
    pub(crate) admin: Vec<String>,

    /// Default and longest timeout of a typed action, in seconds.
    #[arg(long, default_value_t = 120, value_name = "SECS")]
    pub(crate) action_timeout: u64,

    /// Announce failures, pending approvals and rollbacks to this ntfy
    /// topic URL, repeatable.
    #[arg(long, value_name = "URL")]
    pub(crate) ntfy: Vec<String>,

    /// Announce them as JSON POSTs to this URL, repeatable.
    #[arg(long, value_name = "URL")]
    pub(crate) webhook: Vec<String>,
}

/// Arguments for `jacquard controller release`.
#[derive(Debug, clap::Args)]
pub(crate) struct ReleaseArgs {
    /// `machine=/nix/store/…-nixos-system-…`, repeatable.
    #[arg(long = "store-path", value_name = "MACHINE=PATH", required = true)]
    pub(crate) store_paths: Vec<String>,

    /// The controller's state directory.
    #[arg(long, default_value = "/var/lib/jacquard", value_name = "DIR")]
    pub(crate) state_dir: PathBuf,
}

pub(crate) fn run(args: &ControllerArgs) -> Result<ExitCode> {
    match &args.action {
        Some(Action::Release(r)) => manual(r),
        None => serve(&args.serve),
    }
}

fn manual(args: &ReleaseArgs) -> Result<ExitCode> {
    let mut paths = IndexMap::new();
    for e in &args.store_paths {
        let (m, p) = e
            .split_once('=')
            .ok_or_else(|| format!("expected machine=path, got {e:?}"))?;
        paths.insert(m.to_owned(), p.to_owned());
    }
    let mut store = Store::open(&args.state_dir.join(DB_FILE)).map_err(|e| e.to_string())?;
    let id = release::manual_release(&mut store, &paths).map_err(|e| e.to_string())?;
    println!("release {id}");
    Ok(ExitCode::SUCCESS)
}

fn serve(args: &ServeArgs) -> Result<ExitCode> {
    let identity: Box<dyn Identify> = if args.allow.is_empty() {
        Box::new(Tailscale(LocalApi::new(&args.tailscale_socket)))
    } else {
        Box::new(Allowlist::parse(&args.allow)?)
    };
    let cfg = Config {
        machines: args.machines.clone(),
        lib_flake: args
            .jacquard_flake
            .clone()
            .or_else(lib_flake::default_lib_flake),
        poll_interval: Duration::from_secs(args.poll_interval),
        state_dir: args.state_dir.clone(),
        listen: args.listen.clone(),
        identity,
        max_wait: Duration::from_secs(args.max_wait),
        nix_timeout: Duration::from_secs(args.timeout),
        admins: args.admin.clone(),
        action_timeout: Duration::from_secs(args.action_timeout.max(1)),
        notify: args
            .ntfy
            .iter()
            .map(|u| Sink::Ntfy(u.clone()))
            .chain(args.webhook.iter().map(|u| Sink::Webhook(u.clone())))
            .collect(),
    };
    jacquard_controller::run(cfg).map_err(|e| e.to_string())?;
    Ok(ExitCode::SUCCESS)
}
