//! The `jacquard` binary: controller, agent and CLI in one (DESIGN.md §12, §18).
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
    /// Compare active and desired generations per unit; flag a missing
    /// Jacquard layer.
    Drift(commands::drift::DriftArgs),
    /// Put an app on a machine (edits the deployments repo's
    /// `placement.toml`, keeping comments).
    Place(commands::place::PlaceArgs),
    /// Run a project's app manifest locally.
    Dev(commands::dev::DevArgs),
    /// The controller daemon: polls the sources, bumps inputs, creates and
    /// gates releases, serves agents.
    Controller(Box<commands::controller::ControllerArgs>),
    /// Approve a release that waits for approval (`approve` or `manual`
    /// machines, scheduled bumps).
    Approve(commands::actions::ApproveArgs),
    /// Roll back one input (lock splicing) or a whole release.
    Rollback(commands::actions::RollbackArgs),
    /// The per-machine agent daemon (run by the Jacquard layer).
    #[command(hide = true)]
    Agent(commands::agent::AgentArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match &cli.command {
        Command::Plan(args) => commands::plan::run(args),
        Command::Deploy(args) => commands::deploy::run(args),
        Command::Check(args) => commands::check::run(args),
        Command::Dev(args) => commands::dev::run(args),
        Command::Drift(args) => commands::drift::run(args),
        Command::Place(args) => commands::place::run(args),
        Command::Controller(args) => commands::controller::run(args),
        Command::Approve(args) => commands::actions::approve(args),
        Command::Rollback(args) => commands::actions::rollback(args),
        Command::Agent(args) => commands::agent::run(args),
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
        assert!(Cli::try_parse_from(["jacquard", "agent"]).is_ok());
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

    #[test]
    fn parses_controller_and_agent() {
        let cli = Cli::try_parse_from([
            "jacquard",
            "controller",
            "--allow",
            "box=10.0.0.2",
            "--listen",
            "127.0.0.1:1",
        ])
        .unwrap();
        let Command::Controller(args) = cli.command else {
            panic!("expected controller");
        };
        assert!(args.action.is_none());
        assert_eq!(args.serve.allow, ["box=10.0.0.2"]);
        let cli = Cli::try_parse_from([
            "jacquard",
            "controller",
            "release",
            "--store-path",
            "box=/nix/store/a",
        ])
        .unwrap();
        let Command::Controller(args) = cli.command else {
            panic!("expected controller");
        };
        assert!(args.action.is_some());
        assert!(Cli::try_parse_from(["jacquard", "controller", "release"]).is_err());
        // A deployments repo alone is an apps-only controller; tags default.
        assert!(Cli::try_parse_from(["jacquard", "controller", "--deployments", "d"]).is_ok());
        let cli = Cli::try_parse_from([
            "jacquard",
            "controller",
            "--machines",
            "m",
            "--deployments",
            "d",
            "--builder",
            "aarch64-linux=ssh-ng://kraken",
        ])
        .unwrap();
        let Command::Controller(args) = cli.command else {
            panic!("expected controller");
        };
        assert_eq!(args.serve.builders, ["aarch64-linux=ssh-ng://kraken"]);
        assert_eq!(args.serve.agent_tags, ["tag:jacquard"]);
        assert!(Cli::try_parse_from(["jacquard", "place", "hello", "vgnixmini"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "jacquard",
                "drift",
                "--controller",
                "http://c:7840",
                "--local"
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["jacquard", "drift"]).is_err());
        let cli = Cli::try_parse_from([
            "jacquard",
            "agent",
            "--controller",
            "http://c:7840",
            "--guard-timeout",
            "30",
        ])
        .unwrap();
        let Command::Agent(args) = cli.command else {
            panic!("expected agent");
        };
        assert_eq!(args.guard_timeout, Some(30));
    }

    #[test]
    fn parses_bumps_approve_and_rollback() {
        let cli = Cli::try_parse_from([
            "jacquard",
            "controller",
            "--deployments",
            "git@github.com:me/deployments.git",
            "--deploy-key",
            "/run/keys/deploy",
            "--watch",
            "hello",
            "--watch",
            "alfred:checks",
            "--schedule",
            "nixpkgs=1w",
        ])
        .unwrap();
        let Command::Controller(args) = cli.command else {
            panic!("expected controller");
        };
        assert_eq!(args.serve.watch, ["hello", "alfred:checks"]);
        let c = ["--controller", "http://c:7840"];
        let with = |args: &[&'static str]| -> Vec<&'static str> {
            ["jacquard"].iter().chain(args).chain(&c).copied().collect()
        };
        let cli = Cli::try_parse_from(with(&["approve", "7", "a1", "a2"])).unwrap();
        let Command::Approve(args) = cli.command else {
            panic!("expected approve");
        };
        assert_eq!((args.release, args.machines.len()), (7, 2));
        assert_eq!(args.url.controller, "http://c:7840");
        // Actions go to a named controller: an admin login, from WhoIs.
        assert!(Cli::try_parse_from(["jacquard", "approve", "7"]).is_err());
        assert!(Cli::try_parse_from(with(&["rollback", "--input", "hello"])).is_ok());
        assert!(Cli::try_parse_from(with(&["rollback", "--release", "3"])).is_ok());
        assert!(
            Cli::try_parse_from(with(&["rollback", "--release", "3", "--machine", "box"])).is_ok()
        );
        assert!(
            Cli::try_parse_from(with(&["rollback", "--input", "x", "--machine", "box"])).is_err()
        );
        assert!(Cli::try_parse_from(with(&["rollback"])).is_err());
        assert!(
            Cli::try_parse_from(with(&["rollback", "--input", "x", "--release", "3"])).is_err()
        );
    }
}
