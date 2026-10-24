//! `jacquard agent`: the per-machine daemon (DESIGN.md §12, §13.6), run by
//! the Jacquard layer as `jacquard-agent.service`. Without `--controller`
//! (push-only machines) it idles.
//!
//! tend: Jacquard / CLI / daemon commands

use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use super::Result;

/// Arguments for `jacquard agent`.
#[derive(Debug, clap::Args)]
pub(crate) struct AgentArgs {
    /// Controller base URL, e.g. `http://vgnixmini:7840`.
    #[arg(long, value_name = "URL")]
    pub(crate) controller: Option<String>,

    /// This machine's fleet name [default: the hostname].
    #[arg(long, value_name = "NAME")]
    pub(crate) machine: Option<String>,

    /// Where the agent keeps its state.
    #[arg(long, default_value = "/var/lib/jacquard-agent", value_name = "DIR")]
    pub(crate) state_dir: PathBuf,

    /// Connectivity-guard window in seconds [default: the machine's
    /// `policy.connectivityTimeout`].
    #[arg(long, value_name = "SECS")]
    pub(crate) guard_timeout: Option<u64>,

    /// Long-poll duration in seconds.
    #[arg(long, default_value_t = 60, value_name = "SECS")]
    pub(crate) wait: u64,

    /// Timeout for each realise and activation step, in seconds.
    #[arg(long, default_value_t = 1800, value_name = "SECS")]
    pub(crate) timeout: u64,
}

fn hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
}

pub(crate) fn run(args: &AgentArgs) -> Result<ExitCode> {
    let Some(controller) = args.controller.clone() else {
        eprintln!(
            "jacquard agent {}: no --controller configured (push-only machine); idling",
            env!("CARGO_PKG_VERSION")
        );
        loop {
            thread::sleep(Duration::from_secs(3600));
        }
    };
    let machine = args
        .machine
        .clone()
        .or_else(hostname)
        .ok_or("can't determine the machine name; pass --machine")?;
    let cfg = jacquard_agent::Config {
        controller,
        machine,
        state_dir: args.state_dir.clone(),
        guard_timeout: args.guard_timeout.map(Duration::from_secs),
        wait: Duration::from_secs(args.wait),
        step_timeout: Duration::from_secs(args.timeout),
    };
    jacquard_agent::run(&cfg).map_err(|e| e.to_string())?;
    Ok(ExitCode::SUCCESS)
}
