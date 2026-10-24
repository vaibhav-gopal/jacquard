//! Typed wrappers around the `nix` CLI. Every call is an argv array run
//! through [`Command`] with a timeout.
//!
//! tend: Jacquard / Libraries / Nix

use std::ffi::OsString;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::process::{Command, RunError};

/// Default per-call timeout: generous, since a cold eval may fetch inputs.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Handle to a `nix` executable.
#[derive(Debug, Clone)]
pub struct Nix {
    program: OsString,
    timeout: Duration,
}

impl Default for Nix {
    fn default() -> Self {
        Self {
            program: "nix".into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// What to evaluate.
#[derive(Debug, Clone)]
enum Target {
    Installable(String),
    Expr(String),
}

/// A `nix eval` invocation, built up before running it.
#[derive(Debug, Clone)]
pub struct Eval {
    target: Target,
    impure: bool,
    apply: Option<String>,
    env: Vec<(String, String)>,
}

impl Eval {
    /// Evaluate a flake installable, e.g. `github:a/b#nixosConfigurations`.
    pub fn installable(installable: impl Into<String>) -> Self {
        Self::new(Target::Installable(installable.into()))
    }

    /// Evaluate a Nix expression. Keep it constant and pass data through
    /// [`Eval::env`] (read with `builtins.getEnv`, which needs
    /// [`Eval::impure`]), so nothing is ever spliced into Nix source.
    /// (`nix eval --expr` doesn't apply `--argstr`.)
    pub fn expr(expr: impl Into<String>) -> Self {
        Self::new(Target::Expr(expr.into()))
    }

    fn new(target: Target) -> Self {
        Self {
            target,
            impure: false,
            apply: None,
            env: Vec::new(),
        }
    }

    /// Allow impure evaluation (`--impure`).
    pub fn impure(mut self) -> Self {
        self.impure = true;
        self
    }

    /// Apply a function to the result (`--apply`).
    pub fn apply(mut self, f: impl Into<String>) -> Self {
        self.apply = Some(f.into());
        self
    }

    /// Set an environment variable for the evaluation.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }
}

/// Output of `nix flake metadata --json` (the fields Jacquard uses).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlakeMetadata {
    /// The locked flake reference (newer Nix).
    #[serde(default)]
    pub url: Option<String>,
    /// The locked flake reference (older Nix).
    #[serde(default)]
    pub locked_url: Option<String>,
    /// The reference after registry resolution, unlocked.
    #[serde(default)]
    pub resolved_url: Option<String>,
    /// Git revision, for git-based flakes.
    #[serde(default)]
    pub revision: Option<String>,
    /// Commit time of the locked revision (seconds since the epoch).
    #[serde(default)]
    pub last_modified: Option<u64>,
    /// `description` from flake.nix.
    #[serde(default)]
    pub description: Option<String>,
    /// Store path of the flake source.
    #[serde(default)]
    pub path: Option<String>,
}

impl FlakeMetadata {
    /// The locked reference, whichever field this Nix version used.
    pub fn locked_ref(&self) -> Option<&str> {
        self.url.as_deref().or(self.locked_url.as_deref())
    }
}

/// Errors from a `nix` call.
#[derive(Debug, thiserror::Error)]
pub enum NixError {
    /// No `nix` on this machine.
    #[error(
        "`nix` was not found on PATH{}",
        if cfg!(windows) {
            "; Nix doesn't run natively on Windows, so run this inside WSL (e.g. NixOS-WSL) or on a Linux/macOS machine"
        } else {
            "; install Nix (https://nixos.org/download) or add it to PATH"
        }
    )]
    NotInstalled,
    /// The call ran but failed (non-zero exit, timeout, OS error).
    #[error(transparent)]
    Run(RunError),
    /// The call succeeded but its output wasn't the expected JSON.
    #[error("unexpected output from `{command}`: {source}")]
    Json {
        /// The command line.
        command: String,
        /// The parse error.
        source: serde_json::Error,
    },
}

impl NixError {
    /// Nix's own error text (stderr) when the call failed, else the message.
    pub fn detail(&self) -> String {
        match self {
            Self::Run(RunError::Failed { stderr, .. }) => stderr.trim().to_owned(),
            other => other.to_string(),
        }
    }
}

impl From<RunError> for NixError {
    fn from(e: RunError) -> Self {
        match e {
            RunError::NotFound { .. } => Self::NotInstalled,
            other => Self::Run(other),
        }
    }
}

/// `--print-out-paths` output: one path per line.
fn out_paths(out: &crate::process::Output) -> Vec<String> {
    out.stdout_lossy()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

impl Nix {
    /// Use this `nix` executable instead of the one on `PATH`.
    pub fn with_program(mut self, program: impl Into<OsString>) -> Self {
        self.program = program.into();
        self
    }

    /// Per-call timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// `nix <subcommand> …` with flakes enabled regardless of nix.conf.
    fn command(&self, subcommand: &str) -> Command {
        Command::new(&self.program)
            .args([
                "--extra-experimental-features",
                "nix-command flakes",
                subcommand,
            ])
            .timeout(self.timeout)
    }

    /// The argv for an [`Eval`] (exposed for logging and tests).
    pub fn eval_command(&self, eval: &Eval) -> Command {
        let mut cmd = self.command("eval").arg("--json");
        if eval.impure {
            cmd = cmd.arg("--impure");
        }
        if let Some(f) = &eval.apply {
            cmd = cmd.args(["--apply", f]);
        }
        for (k, v) in &eval.env {
            cmd = cmd.env(k, v);
        }
        match &eval.target {
            Target::Installable(i) => cmd.arg(i),
            Target::Expr(e) => cmd.args(["--expr", e]),
        }
    }

    /// `nix eval --json …`, parsed as `T`.
    pub fn eval_json<T: DeserializeOwned>(&self, eval: &Eval) -> Result<T, NixError> {
        let cmd = self.eval_command(eval);
        let out = cmd.run_checked()?;
        serde_json::from_slice(&out.stdout).map_err(|source| NixError::Json {
            command: cmd.to_string(),
            source,
        })
    }

    /// `nix build --no-link --print-out-paths <installables>`: the output
    /// paths, one per output, in Nix's order.
    pub fn build(&self, installables: &[&str]) -> Result<Vec<String>, NixError> {
        Ok(out_paths(&self.build_command(installables).run_checked()?))
    }

    /// The argv of [`Nix::build`] (for dry runs and logging).
    pub fn build_command(&self, installables: &[&str]) -> Command {
        self.command("build")
            .args(["--no-link", "--print-out-paths"])
            .args(installables)
    }

    /// [`Nix::build`], dispatching derivations to remote builders
    /// (`--builders`, e.g. `ssh-ng://vgkraken aarch64-linux`; the caller
    /// must be a trusted user of the daemon, as root is).
    pub fn build_with(
        &self,
        installables: &[&str],
        builders: &str,
    ) -> Result<Vec<String>, NixError> {
        let cmd = self
            .build_command(installables)
            .args(["--builders", builders]);
        Ok(out_paths(&cmd.run_checked()?))
    }

    /// The argv of [`Nix::build_from_inputs`].
    pub fn build_from_inputs_command(&self, flakeref: &str, installable: &str) -> Command {
        self.build_command(&[installable])
            .args(["--inputs-from", flakeref])
    }

    /// [`Nix::build`] with flake names (`nixpkgs#age`) resolved to
    /// `flakeref`'s own inputs (`--inputs-from`), so the tool is the one
    /// that flake pins.
    pub fn build_from_inputs(
        &self,
        flakeref: &str,
        installable: &str,
    ) -> Result<Vec<String>, NixError> {
        Ok(out_paths(
            &self
                .build_from_inputs_command(flakeref, installable)
                .run_checked()?,
        ))
    }

    /// The argv of [`Nix::store_reachable`].
    pub fn store_info_command(&self, store: &str) -> Command {
        self.command("store").args(["info", "--store", store])
    }

    /// Whether the store at `store` (e.g. `ssh-ng://vgkraken`) answers
    /// within `timeout`: a builder's availability check.
    pub fn store_reachable(&self, store: &str, timeout: Duration) -> bool {
        self.store_info_command(store)
            .timeout(timeout)
            .run()
            .is_ok_and(|o| o.status.success())
    }

    /// The argv of [`Nix::copy`] (for dry runs and logging).
    pub fn copy_command(&self, to: &str, paths: &[&str], check_sigs: bool) -> Command {
        let cmd = self.command("copy").args(["--to", to]);
        let cmd = if check_sigs {
            cmd
        } else {
            cmd.arg("--no-check-sigs")
        };
        cmd.args(paths)
    }

    /// `nix copy --to <store> [--no-check-sigs] <paths>`: copy store paths
    /// and their closures to another store, e.g. `ssh-ng://root@vgnixmini`.
    /// Without `check_sigs` the destination accepts unsigned paths (it
    /// must trust the caller, e.g. root over SSH).
    pub fn copy(&self, to: &str, paths: &[&str], check_sigs: bool) -> Result<(), NixError> {
        self.copy_command(to, paths, check_sigs).run_checked()?;
        Ok(())
    }

    /// The argv of [`Nix::flake_update`].
    pub fn flake_update_command(&self, dir: &std::path::Path, inputs: &[&str]) -> Command {
        self.command("flake")
            .arg("update")
            .args(inputs)
            .current_dir(dir)
    }

    /// `nix flake update <inputs>` in the flake at `dir` (rewrites its
    /// `flake.lock`; DESIGN.md §13.2).
    pub fn flake_update(&self, dir: &std::path::Path, inputs: &[&str]) -> Result<(), NixError> {
        self.flake_update_command(dir, inputs).run_checked()?;
        Ok(())
    }

    /// `nix flake metadata --json <flakeref>`.
    pub fn flake_metadata(&self, flakeref: &str) -> Result<FlakeMetadata, NixError> {
        let cmd = self.command("flake").args(["metadata", "--json", flakeref]);
        let out = cmd.run_checked()?;
        serde_json::from_slice(&out.stdout).map_err(|source| NixError::Json {
            command: cmd.to_string(),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(cmd: &Command) -> Vec<String> {
        std::iter::once(cmd.program())
            .chain(cmd.get_args().iter().map(OsString::as_os_str))
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn eval_argv() {
        let nix = Nix::default();
        let eval = Eval::expr(r#"builtins.getFlake (builtins.getEnv "REF")"#)
            .impure()
            .env("REF", "github:a/b?dir=nix\"; throw \"x");
        let cmd = nix.eval_command(&eval);
        assert_eq!(
            argv(&cmd),
            [
                "nix",
                "--extra-experimental-features",
                "nix-command flakes",
                "eval",
                "--json",
                "--impure",
                "--expr",
                r#"builtins.getFlake (builtins.getEnv "REF")"#,
            ]
        );
        // Data travels out of band, never inside the expression.
        assert_eq!(
            cmd.get_envs(),
            [("REF".into(), "github:a/b?dir=nix\"; throw \"x".into())]
        );
        let eval = Eval::installable(".#nixosConfigurations").apply("builtins.attrNames");
        assert_eq!(
            argv(&nix.eval_command(&eval))[3..],
            [
                "eval",
                "--json",
                "--apply",
                "builtins.attrNames",
                ".#nixosConfigurations"
            ]
        );
    }

    #[test]
    fn build_and_copy_argv() {
        let nix = Nix::default();
        assert_eq!(
            argv(&nix.build_command(&["/nix/store/a.drv^out"]))[3..],
            [
                "build",
                "--no-link",
                "--print-out-paths",
                "/nix/store/a.drv^out"
            ]
        );
        assert_eq!(
            argv(&nix.copy_command("ssh-ng://root@box", &["/nix/store/a", "/nix/store/b"], true))
                [3..],
            [
                "copy",
                "--to",
                "ssh-ng://root@box",
                "/nix/store/a",
                "/nix/store/b"
            ]
        );
        assert_eq!(
            argv(&nix.copy_command("ssh-ng://root@box", &["/nix/store/a"], false))[3..],
            [
                "copy",
                "--to",
                "ssh-ng://root@box",
                "--no-check-sigs",
                "/nix/store/a"
            ]
        );
    }

    #[test]
    fn builders_and_store_info_argv() {
        let nix = Nix::default();
        let cmd = nix
            .build_command(&["/nix/store/a.drv^out"])
            .args(["--builders", "ssh-ng://kraken aarch64-linux"]);
        assert_eq!(
            argv(&cmd)[7..],
            ["--builders", "ssh-ng://kraken aarch64-linux"]
        );
        assert_eq!(
            argv(&nix.store_info_command("ssh-ng://kraken"))[3..],
            ["store", "info", "--store", "ssh-ng://kraken"]
        );
        let missing = Nix::default().with_program("jacquard-no-such-nix");
        assert!(!missing.store_reachable("ssh-ng://kraken", Duration::from_secs(5)));
    }

    #[test]
    fn missing_nix_is_not_installed() {
        let nix = Nix::default().with_program("jacquard-no-such-nix");
        let err = nix.flake_metadata("github:a/b").unwrap_err();
        assert!(matches!(err, NixError::NotInstalled), "{err:?}");
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn parses_flake_metadata() {
        let json = r#"{
          "description": "dotfiles",
          "lastModified": 1759000000,
          "locked": { "owner": "vaibhav-gopal", "repo": "dotfiles", "rev": "5301", "type": "github" },
          "locks": { "nodes": {}, "root": "root", "version": 7 },
          "original": { "owner": "vaibhav-gopal", "repo": "dotfiles", "type": "github" },
          "originalUrl": "github:vaibhav-gopal/dotfiles?dir=nix",
          "path": "/nix/store/xxx-source",
          "resolvedUrl": "github:vaibhav-gopal/dotfiles?dir=nix",
          "revision": "5301",
          "url": "github:vaibhav-gopal/dotfiles/5301?dir=nix"
        }"#;
        let m: FlakeMetadata = serde_json::from_str(json).unwrap();
        assert_eq!(
            m.locked_ref(),
            Some("github:vaibhav-gopal/dotfiles/5301?dir=nix")
        );
        assert_eq!(m.revision.as_deref(), Some("5301"));
        assert_eq!(m.last_modified, Some(1_759_000_000));
    }
}
