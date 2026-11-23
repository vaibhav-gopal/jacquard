//! The `jacquard` binary (DESIGN.md §18).
//!
//! tend: Jacquard / CLI

// The binary is the one place that talks to the terminal.
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod commands;
mod lib_flake;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// Continuous deployment for Nix machines and apps over Tailscale.
#[derive(Debug, Parser)]
#[command(name = "jacquard", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Evaluate the deploy plan (no builds) and print it.
    Plan(commands::plan::PlanArgs),
    /// Deploy one machine: build, copy over SSH, activate with the
    /// connectivity guard.
    Deploy(commands::deploy::DeployArgs),
    /// Validate app manifests and/or a deployments repo; `--fix-lock`
    /// assigns ports in `jacquard.lock`.
    Check(commands::check::CheckArgs),
    /// Put an app on a machine (edits the deployments repo's
    /// `placement.toml`, keeping comments).
    Place(commands::place::PlaceArgs),
    /// Run a project's app manifest locally.
    Dev(commands::dev::DevArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match &cli.command {
        Command::Plan(args) => commands::plan::run(args),
        Command::Deploy(args) => commands::deploy::run(args),
        Command::Check(args) => commands::check::run(args),
        Command::Dev(args) => commands::dev::run(args),
        Command::Place(args) => commands::place::run(args),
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
    fn parses_plan() {
        let cli = Cli::try_parse_from([
            "jacquard",
            "plan",
            "--machines",
            "github:vaibhav-gopal/dotfiles?dir=nix",
            "--json",
        ])
        .unwrap();
        let Command::Plan(args) = cli.command else {
            panic!("expected plan");
        };
        assert_eq!(args.machines, "github:vaibhav-gopal/dotfiles?dir=nix");
        assert!(args.json);
    }

    #[test]
    fn parses_deploy() {
        let cli = Cli::try_parse_from([
            "jacquard",
            "deploy",
            "vgnixmini",
            "--push",
            "--machines",
            "github:a/b",
            "--target",
            "root@vgnixmini",
            "--dry-run",
        ])
        .unwrap();
        let Command::Deploy(args) = cli.command else {
            panic!("expected deploy");
        };
        assert_eq!(args.machine, "vgnixmini");
        assert!(args.push && args.dry_run);
        assert_eq!(args.target.as_deref(), Some("root@vgnixmini"));
        // A prebuilt closure replaces the machine source.
        assert!(
            Cli::try_parse_from([
                "jacquard",
                "deploy",
                "m",
                "--push",
                "--machines",
                "x",
                "--store-path",
                "/nix/store/a"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["jacquard", "deploy", "m", "--push"]).is_err());
    }

    #[test]
    fn parses_app_commands() {
        let cli = Cli::try_parse_from(["jacquard", "check", "examples/deployments", "--fix-lock"])
            .unwrap();
        let Command::Check(args) = cli.command else {
            panic!("expected check");
        };
        assert!(args.fix_lock);
        let cli =
            Cli::try_parse_from(["jacquard", "dev", "hello", "--with", "a=http://x"]).unwrap();
        let Command::Dev(args) = cli.command else {
            panic!("expected dev");
        };
        assert_eq!(args.with, ["a=http://x"]);
        assert!(Cli::try_parse_from(["jacquard", "place", "hello", "vgnixmini"]).is_ok());
        // App deploys: a prebuilt app closure, or a rollback.
        for ok in [
            &[
                "deploy",
                "m",
                "--push",
                "--unit",
                "app:hello",
                "--store-path",
                "/nix/store/a",
            ][..],
            &["deploy", "m", "--push", "--unit", "app:hello", "--rollback"],
            &[
                "deploy",
                "m",
                "--push",
                "--machines",
                "x",
                "--deployments",
                "y",
            ],
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("jacquard").chain(ok.iter().copied())).is_ok(),
                "{ok:?}"
            );
        }
        assert!(Cli::try_parse_from(["jacquard", "deploy", "m", "--push", "--rollback"]).is_err());
        assert!(
            Cli::try_parse_from([
                "jacquard",
                "deploy",
                "m",
                "--push",
                "--unit",
                "app:a",
                "--rollback",
                "--machines",
                "x"
            ])
            .is_err()
        );
    }
}
