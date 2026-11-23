//! Typed wrappers around the `nix` CLI. Every call is an argv array run
//! through [`Command`] with a timeout.
//!
//! tend: Jacquard / Libraries / Nix

use std::ffi::OsString;
use std::time::Duration;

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

/// A `nix eval --expr` invocation, built up before running it.
#[derive(Debug, Clone)]
pub struct Eval {
    expr: String,
    impure: bool,
    env: Vec<(String, String)>,
}

impl Eval {
    /// Evaluate a Nix expression. Keep it constant and pass data through
    /// [`Eval::env`] (read with `builtins.getEnv`, which needs
    /// [`Eval::impure`]), so nothing is ever spliced into Nix source.
    /// (`nix eval --expr` doesn't apply `--argstr`.)
    pub fn expr(expr: impl Into<String>) -> Self {
        Self {
            expr: expr.into(),
            impure: false,
            env: Vec::new(),
        }
    }

    /// Allow impure evaluation (`--impure`).
    pub fn impure(mut self) -> Self {
        self.impure = true;
        self
    }

    /// Set an environment variable for the evaluation.
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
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
        for (k, v) in &eval.env {
            cmd = cmd.env(k, v);
        }
        cmd.args(["--expr", &eval.expr])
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
        let out = self.build_command(installables).run_checked()?;
        Ok(out
            .stdout_lossy()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// The argv of [`Nix::build`] (for logging and tests).
    pub fn build_command(&self, installables: &[&str]) -> Command {
        self.command("build")
            .args(["--no-link", "--print-out-paths"])
            .args(installables)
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
    }

    #[test]
    fn build_argv() {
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
    }

    #[test]
    fn missing_nix_is_not_installed() {
        let nix = Nix::default().with_program("jacquard-no-such-nix");
        let err = nix.build(&["/nix/store/a.drv^out"]).unwrap_err();
        assert!(matches!(err, NixError::NotInstalled), "{err:?}");
        assert!(err.to_string().contains("not found"));
    }
}
