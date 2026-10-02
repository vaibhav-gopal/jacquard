//! `jacquard agent`: the per-machine daemon (DESIGN.md §12, §13.6).
//!
//! A placeholder until M2: the Jacquard layer already runs it as
//! `jacquard-agent.service`, so it logs that it has nothing to do and idles.

use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use super::Result;

pub(crate) fn run() -> Result<ExitCode> {
    eprintln!(
        "jacquard agent {}: not implemented yet (milestone M2); idling",
        env!("CARGO_PKG_VERSION")
    );
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}
