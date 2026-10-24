//! Where activation commands run. Activators only ever hand an argv to an
//! [`Executor`], so the same activation code runs on the machine itself
//! ([`Local`], the agent) or over SSH ([`Ssh`], push mode).
//!
//! tend: Jacquard / Libraries / Activation / Executors

use std::fmt;
use std::time::Duration;

use jacquard_nix::process::{Command, RunError};

use crate::quote::{self, QuoteError};

/// The result of a command that ran (whatever its exit status).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecOutput {
    /// Exit code; `None` if killed by a signal.
    pub code: Option<i32>,
    /// stdout (lossy UTF-8).
    pub stdout: String,
    /// stderr (lossy UTF-8).
    pub stderr: String,
}

impl ExecOutput {
    /// Exit code 0.
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Why a command didn't run to an exit status.
#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    /// The machine couldn't be reached (SSH connection failure).
    #[error("{target} is unreachable: {detail}")]
    Unreachable {
        /// Where we tried to connect.
        target: String,
        /// ssh's error output.
        detail: String,
    },
    /// An argument can't cross a remote shell safely.
    #[error(transparent)]
    Quote(#[from] QuoteError),
    /// Spawning, waiting or the timeout failed.
    #[error(transparent)]
    Run(RunError),
}

/// Runs argv arrays somewhere.
pub trait Executor: fmt::Debug {
    /// Run `argv` (program first) to completion or `timeout`. A non-zero
    /// exit is an [`ExecOutput`], not an error.
    fn run(&self, argv: &[String], timeout: Duration) -> Result<ExecOutput, ExecError>;

    /// Where commands run, for messages (`local`, `root@vgnixmini`).
    fn target(&self) -> String;
}

fn output(cmd: &Command) -> Result<ExecOutput, ExecError> {
    let out = cmd.run().map_err(ExecError::Run)?;
    Ok(ExecOutput {
        code: out.status.code(),
        stdout: out.stdout_lossy(),
        stderr: out.stderr_lossy(),
    })
}

/// Runs commands on this machine (the agent).
#[derive(Debug, Clone, Copy, Default)]
pub struct Local;

impl Executor for Local {
    fn run(&self, argv: &[String], timeout: Duration) -> Result<ExecOutput, ExecError> {
        let Some((program, args)) = argv.split_first() else {
            return Ok(ExecOutput::default());
        };
        output(&Command::new(program).args(args).timeout(timeout))
    }

    fn target(&self) -> String {
        "local".into()
    }
}

/// ssh's exit status for its own failures (connection, auth).
const SSH_FAILURE: i32 = 255;

/// Options for every connection: never prompt, fail fast, and always open
/// a fresh connection (a multiplexed master would hide a broken network
/// from the connectivity guard).
const SSH_OPTIONS: &[&str] = &[
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ServerAliveInterval=5",
    "-o",
    "ServerAliveCountMax=3",
    "-o",
    "ControlMaster=no",
    "-o",
    "ControlPath=none",
];

/// Runs commands on another machine over plain `ssh` (works with
/// Tailscale SSH: the destination is `[user@]host`).
#[derive(Debug, Clone)]
pub struct Ssh {
    program: String,
    dest: String,
}

/// A destination that `ssh` would misparse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid ssh destination {0:?}: expected [user@]host")]
pub struct InvalidDest(pub String);

impl Ssh {
    /// Connect to `dest` (`host` or `user@host`).
    pub fn new(dest: impl Into<String>) -> Result<Self, InvalidDest> {
        let dest = dest.into();
        let ok = !dest.is_empty()
            && !dest.starts_with('-')
            && dest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | ':'));
        if ok {
            Ok(Self {
                program: "ssh".into(),
                dest,
            })
        } else {
            Err(InvalidDest(dest))
        }
    }

    /// Use this ssh executable.
    pub fn with_program(mut self, program: impl Into<String>) -> Self {
        self.program = program.into();
        self
    }

    /// The destination.
    pub fn dest(&self) -> &str {
        &self.dest
    }

    /// The local argv that runs `argv` remotely: options, `--`, the
    /// destination, then the remote command as one quoted string.
    pub fn command(&self, argv: &[String]) -> Result<Command, ExecError> {
        Ok(Command::new(&self.program)
            .args(SSH_OPTIONS)
            .arg("--")
            .arg(&self.dest)
            .arg(quote::join(argv)?))
    }
}

impl Executor for Ssh {
    fn run(&self, argv: &[String], timeout: Duration) -> Result<ExecOutput, ExecError> {
        let out = output(&self.command(argv)?.timeout(timeout))?;
        if out.code == Some(SSH_FAILURE) {
            return Err(ExecError::Unreachable {
                target: self.dest.clone(),
                detail: out.stderr.trim().to_owned(),
            });
        }
        Ok(out)
    }

    fn target(&self) -> String {
        self.dest.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    fn argv(cmd: &Command) -> Vec<String> {
        std::iter::once(cmd.program())
            .chain(cmd.get_args().iter().map(OsString::as_os_str))
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn ssh_command_quotes_the_remote_argv_once() {
        let ssh = Ssh::new("root@vgnixmini").unwrap();
        let cmd = ssh
            .command(&strings(&[
                "nix-env",
                "-p",
                "/nix/var/nix/profiles/system",
                "--set",
                "a b",
            ]))
            .unwrap();
        let v = argv(&cmd);
        assert_eq!(v[0], "ssh");
        let dd = v.iter().position(|a| a == "--").unwrap();
        // Only options before `--`; then exactly the destination and one
        // remote command string.
        assert!(v[1..dd].iter().step_by(2).all(|o| o == "-o"));
        assert!(v.contains(&"ControlPath=none".to_owned()));
        assert!(v.contains(&"BatchMode=yes".to_owned()));
        assert_eq!(
            v[dd + 1..],
            [
                "root@vgnixmini".to_owned(),
                "nix-env -p /nix/var/nix/profiles/system --set 'a b'".to_owned()
            ]
        );
    }

    #[test]
    fn ssh_refuses_unquotable_args() {
        let ssh = Ssh::new("box").unwrap();
        assert!(matches!(
            ssh.command(&strings(&["echo", r"a\b"])),
            Err(ExecError::Quote(_))
        ));
    }

    #[test]
    fn ssh_rejects_option_like_destinations() {
        for bad in ["", "-oProxyCommand=x", "a b", "host;x", "$(x)"] {
            assert!(Ssh::new(bad).is_err(), "{bad:?}");
        }
        for ok in ["vgnixmini", "root@vgnixmini.tail1234.ts.net", "10.0.0.1"] {
            assert!(Ssh::new(ok).is_ok(), "{ok:?}");
        }
    }

    #[test]
    fn missing_ssh_is_a_run_error() {
        let ssh = Ssh::new("box")
            .unwrap()
            .with_program("jacquard-no-such-ssh");
        let err = ssh
            .run(&strings(&["true"]), Duration::from_secs(5))
            .unwrap_err();
        assert!(
            matches!(err, ExecError::Run(RunError::NotFound { .. })),
            "{err:?}"
        );
    }

    #[test]
    fn local_runs_argv() {
        let out = Local
            .run(&strings(&["rustc", "--version"]), Duration::from_secs(60))
            .unwrap();
        assert!(out.success());
        assert!(out.stdout.starts_with("rustc "));
        assert!(
            Local
                .run(&[], Duration::from_secs(1))
                .unwrap()
                .code
                .is_none()
        );
    }
}
