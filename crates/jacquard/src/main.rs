//! The `jacquard` binary: controller, agent and CLI in one (DESIGN.md §12, §18).

use clap::Parser;

/// Continuous deployment for Nix machines and apps over Tailscale.
#[derive(Debug, Parser)]
#[command(name = "jacquard", version, about)]
struct Cli {}

fn main() {
    let _cli = Cli::parse();
}
