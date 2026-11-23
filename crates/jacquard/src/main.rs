//! The `jacquard` binary: checks an app's manifest and runs it locally
//! (DESIGN.md §3.3, §4.2).
//!
//! tend: Jacquard / CLI

// The binary is the one place that talks to the terminal.
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod commands;
mod lib_flake;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// Your app's flake says how it runs: check that manifest, and run it
/// locally.
#[derive(Debug, Parser)]
#[command(name = "jacquard", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Validate a project's app manifests (`jacquardApps`).
    Check(commands::check::CheckArgs),
    /// Run a project's app manifest locally.
    Dev(commands::dev::DevArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match &cli.command {
        Command::Check(args) => commands::check::run(args),
        Command::Dev(args) => commands::dev::run(args),
    };
    result.unwrap_or_else(|e| {
        eprintln!("error: {e}");
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_app_commands() {
        let cli = Cli::try_parse_from(["jacquard", "check", "examples/hello-app"]).unwrap();
        let Command::Check(args) = cli.command else {
            panic!("expected check");
        };
        assert_eq!(args.path, std::path::Path::new("examples/hello-app"));
        let cli =
            Cli::try_parse_from(["jacquard", "dev", "hello", "--with", "a=http://x"]).unwrap();
        let Command::Dev(args) = cli.command else {
            panic!("expected dev");
        };
        assert_eq!(args.with, ["a=http://x"]);
        for gone in ["plan", "deploy", "place", "controller", "agent", "drift"] {
            assert!(Cli::try_parse_from(["jacquard", gone]).is_err(), "{gone}");
        }
    }
}
