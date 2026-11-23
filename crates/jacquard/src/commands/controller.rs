//! `jacquard controller`: the controller daemon (DESIGN.md §12, §13): source
//! polling, input bumps in the deployments repo, gated releases; and
//! `jacquard controller release` to record a manual release.
//!
//! tend: Jacquard / CLI / daemon commands

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use jacquard_controller::{
    Allowlist, Builders, Config, DB_FILE, DEFAULT_AGENT_TAG, DeploymentsConfig, Gate, Identify,
    Schedule, Sink, Store, Tailscale, Watch, release,
};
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
    /// Record a manual release of prebuilt closures (bootstrap, recovery,
    /// tests). Needs write access to the state directory; the paths must
    /// be in this machine's store (the cache serves them).
    Release(ReleaseArgs),
}

/// Arguments for the daemon.
#[derive(Debug, clap::Args)]
pub(crate) struct ServeArgs {
    /// Machine source flake to poll, e.g. `github:vaibhav-gopal/dotfiles?dir=nix`.
    /// Without it, releases are manual only.
    #[arg(long, value_name = "FLAKEREF")]
    pub(crate) machines: Option<String>,

    /// Remote builder for a system, `system=store-uri` (e.g.
    /// `aarch64-linux=ssh-ng://vgkraken`), repeatable. Machines whose
    /// builder is unreachable wait; the rest of the release proceeds.
    #[arg(long = "builder", value_name = "SYSTEM=URI")]
    pub(crate) builders: Vec<String>,

    /// Seconds between polls (sources, watched inputs, schedules).
    #[arg(long, default_value_t = 60, value_name = "SECS")]
    pub(crate) poll_interval: u64,

    /// The deployments repo to poll and bump inputs in (a git URL). It is
    /// cloned into the state directory; only its lock is ever committed.
    #[arg(long, value_name = "GIT_URL")]
    pub(crate) deployments: Option<String>,

    /// The deployments repo's branch.
    #[arg(long, default_value = "main", value_name = "BRANCH")]
    pub(crate) deployments_branch: String,

    /// SSH deploy key with write access to the deployments repo only.
    #[arg(long, value_name = "PATH")]
    pub(crate) deploy_key: Option<PathBuf>,

    /// Bump a deployments-repo input when its upstream moves (polled with
    /// `git ls-remote`); `INPUT:checks` waits for GitHub checks to pass.
    /// Repeatable.
    #[arg(long, value_name = "INPUT[:checks]")]
    pub(crate) watch: Vec<String>,

    /// Bump an input on a timer, e.g. `nixpkgs=1w`; releases wait for
    /// approval unless `:auto` is appended. Units: s, m, h, d, w.
    /// Repeatable.
    #[arg(long, value_name = "INPUT=EVERY[:auto|approve]")]
    pub(crate) schedule: Vec<String>,

    /// Extra request headers for the GitHub checks gate (e.g. a file
    /// holding `Authorization: Bearer <read-only token>`).
    #[arg(long, value_name = "PATH")]
    pub(crate) github_headers: Option<PathBuf>,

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

    /// A Tailscale tag agents' nodes must carry (any one of these),
    /// repeatable.
    #[arg(long = "agent-tag", value_name = "TAG", default_values_t = [DEFAULT_AGENT_TAG.to_owned()])]
    pub(crate) agent_tags: Vec<String>,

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

    /// Another host name the controller answers to (an exact name, or a
    /// suffix starting with a dot, e.g. a headscale base domain), besides
    /// IPs, localhost, MagicDNS short names and *.ts.net. Repeatable.
    #[arg(long = "allow-host", value_name = "NAME")]
    pub(crate) allow_hosts: Vec<String>,
}

/// Arguments for `jacquard controller release`.
#[derive(Debug, clap::Args)]
pub(crate) struct ReleaseArgs {
    /// `machine[:unit]=/nix/store/…`, repeatable; `unit` is `system` (the
    /// default), `agent` or `app:<name>`.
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
    let entries = args
        .store_paths
        .iter()
        .map(|e| release::parse_manual(e))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut store = Store::open(&args.state_dir.join(DB_FILE)).map_err(|e| e.to_string())?;
    let id = release::manual_release(&mut store, &entries).map_err(|e| e.to_string())?;
    println!("release {id}");
    for line in release::warn_carried_failures(&store, id, "cli").map_err(|e| e.to_string())? {
        println!("  warning  {line}");
    }
    Ok(ExitCode::SUCCESS)
}

fn serve(args: &ServeArgs) -> Result<ExitCode> {
    let identity: Box<dyn Identify> = if args.allow.is_empty() {
        Box::new(
            Tailscale::new(LocalApi::new(&args.tailscale_socket))
                .with_agent_tags(args.agent_tags.clone()),
        )
    } else {
        Box::new(Allowlist::parse(&args.allow)?)
    };
    let watches = args
        .watch
        .iter()
        .map(|w| match w.split_once(':') {
            None => Ok(Watch {
                input: w.clone(),
                checks: false,
            }),
            Some((input, "checks")) => Ok(Watch {
                input: input.to_owned(),
                checks: true,
            }),
            Some(_) => Err(format!("--watch {w}: expected INPUT or INPUT:checks")),
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let schedules = args
        .schedule
        .iter()
        .map(|s| parse_schedule(s))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let cfg = Config {
        machines: args.machines.clone(),
        deployments: args.deployments.as_ref().map(|url| DeploymentsConfig {
            url: url.clone(),
            branch: args.deployments_branch.clone(),
            ssh_key: args.deploy_key.clone(),
        }),
        builders: Builders::parse(&args.builders)?,
        watches,
        schedules,
        github_headers: args.github_headers.clone(),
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
        hosts: args.allow_hosts.clone(),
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

/// `INPUT=EVERY[:auto|approve]`, EVERY like `90s`, `6h`, `1w`.
fn parse_schedule(s: &str) -> std::result::Result<Schedule, String> {
    let bad = || format!("--schedule {s}: expected INPUT=EVERY[:auto|approve], e.g. nixpkgs=1w");
    let (input, rest) = s.split_once('=').ok_or_else(bad)?;
    let (every, gate) = match rest.split_once(':') {
        None => (rest, Gate::Approve),
        Some((e, "approve")) => (e, Gate::Approve),
        Some((e, "auto")) => (e, Gate::Policy),
        Some(_) => return Err(bad()),
    };
    let digits = every.trim_end_matches(char::is_alphabetic);
    let n: u64 = digits.parse().map_err(|_| bad())?;
    let unit = match &every[digits.len()..] {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 604_800,
        _ => return Err(bad()),
    };
    if input.is_empty() || n == 0 {
        return Err(bad());
    }
    Ok(Schedule {
        input: input.to_owned(),
        every: Duration::from_secs(n.saturating_mul(unit)),
        gate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules() {
        let s = parse_schedule("nixpkgs=1w").unwrap();
        assert_eq!(
            (s.input.as_str(), s.every.as_secs(), s.gate),
            ("nixpkgs", 604_800, Gate::Approve)
        );
        let s = parse_schedule("hello=90:auto").unwrap();
        assert_eq!((s.every.as_secs(), s.gate), (90, Gate::Policy));
        for bad in ["nixpkgs", "=1w", "x=0h", "x=1y", "x=1w:sometimes", "x=w"] {
            assert!(parse_schedule(bad).is_err(), "{bad}");
        }
    }
}
