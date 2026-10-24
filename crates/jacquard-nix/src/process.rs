//! A process runner that only takes argv arrays (never shell strings), with
//! a timeout that kills the child, capturing stdout and stderr
//! (DESIGN.md §16).
//!
//! tend: Jacquard / Libraries / Nix

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use wait_timeout::ChildExt;

/// How long to wait for output pipes to close after killing a timed-out
/// child (a grandchild may still hold them open).
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Bytes for a child's stdin. They may be secret, so `Debug` shows only
/// their length.
#[derive(Clone)]
struct Input(Vec<u8>);

impl fmt::Debug for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} bytes>", self.0.len())
    }
}

/// A command line: a program and its arguments, passed to the OS as-is.
#[derive(Debug, Clone)]
pub struct Command {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    cwd: Option<PathBuf>,
    timeout: Option<Duration>,
    input: Option<Input>,
}

impl Command {
    /// A command running `program` (looked up on `PATH` if not a path).
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_owned(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            timeout: None,
            input: None,
        }
    }

    /// Feed these bytes to the child's stdin (otherwise it reads nothing),
    /// e.g. a secret that must never be an argument or a file.
    pub fn stdin_bytes(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.input = Some(Input(bytes.into()));
        self
    }

    /// Append one argument.
    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    /// Append several arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_owned()));
        self
    }

    /// Set an environment variable for the child.
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    /// Run in this working directory.
    pub fn current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Kill the child if it runs longer than this.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// The program name.
    pub fn program(&self) -> &OsStr {
        &self.program
    }

    /// The arguments, in order.
    pub fn get_args(&self) -> &[OsString] {
        &self.args
    }

    /// Environment variables set for the child, in order.
    pub fn get_envs(&self) -> &[(OsString, OsString)] {
        &self.env
    }

    /// Run to completion (or timeout) and capture its output. A non-zero
    /// exit is *not* an error here; see [`Command::run_checked`].
    pub fn run(&self) -> Result<Output, RunError> {
        let mut cmd = std::process::Command::new(&self.program);
        cmd.args(&self.args)
            .stdin(if self.input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        let mut child = cmd.spawn().map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                RunError::NotFound {
                    program: self.program.to_string_lossy().into_owned(),
                }
            } else {
                RunError::Spawn {
                    command: self.to_string(),
                    source,
                }
            }
        })?;

        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        // Written on a thread (a child may not read until it has written),
        // and closed after, so the child sees end of input.
        if let (Some(mut pipe), Some(Input(bytes))) = (child.stdin.take(), self.input.clone()) {
            thread::spawn(move || {
                let _ = pipe.write_all(&bytes);
            });
        }

        let io_err = |source| RunError::Io {
            command: self.to_string(),
            source,
        };
        let status = match self.timeout {
            None => Some(child.wait().map_err(io_err)?),
            Some(t) => child.wait_timeout(t).map_err(io_err)?,
        };
        match status {
            Some(status) => Ok(Output {
                status,
                stdout: stdout.recv().unwrap_or_default(),
                stderr: stderr.recv().unwrap_or_default(),
            }),
            None => {
                // Timed out: kill, reap, and collect whatever was written.
                let _ = child.kill();
                let _ = child.wait();
                Err(RunError::TimedOut {
                    command: self.to_string(),
                    after: self.timeout.unwrap_or_default(),
                    stderr: String::from_utf8_lossy(
                        &stderr.recv_timeout(DRAIN_GRACE).unwrap_or_default(),
                    )
                    .into_owned(),
                })
            }
        }
    }

    /// Like [`Command::run`], but a non-zero exit is [`RunError::Failed`].
    pub fn run_checked(&self) -> Result<Output, RunError> {
        let out = self.run()?;
        if out.status.success() {
            Ok(out)
        } else {
            Err(RunError::Failed {
                command: self.to_string(),
                code: out.status.code(),
                stderr: out.stderr_lossy(),
            })
        }
    }
}

/// Read a pipe to the end on a thread, so neither pipe can fill up and
/// block the child while we wait on it.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        let _ = tx.send(buf);
    });
    rx
}

/// Renders as a copy-pasteable argv (each argument debug-quoted if needed).
impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", quote(&self.program))?;
        for a in &self.args {
            write!(f, " {}", quote(a))?;
        }
        Ok(())
    }
}

fn quote(s: &OsStr) -> String {
    let s = s.to_string_lossy();
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@+,#?&%~".contains(c));
    if plain {
        s.into_owned()
    } else {
        format!("{s:?}")
    }
}

/// A finished process.
#[derive(Debug, Clone)]
pub struct Output {
    /// Exit status.
    pub status: ExitStatus,
    /// Everything written to stdout.
    pub stdout: Vec<u8>,
    /// Everything written to stderr.
    pub stderr: Vec<u8>,
}

impl Output {
    /// stdout as (lossy) UTF-8.
    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// stderr as (lossy) UTF-8.
    pub fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Why a command didn't produce a successful [`Output`].
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The program isn't installed (or not on `PATH`).
    #[error("{program}: command not found")]
    NotFound {
        /// The program that was looked up.
        program: String,
    },
    /// The OS refused to start it.
    #[error("failed to start `{command}`: {source}")]
    Spawn {
        /// The command line.
        command: String,
        /// The OS error.
        source: io::Error,
    },
    /// Waiting on the child failed.
    #[error("waiting for `{command}`: {source}")]
    Io {
        /// The command line.
        command: String,
        /// The OS error.
        source: io::Error,
    },
    /// It ran longer than its timeout and was killed.
    #[error("`{command}` timed out after {after:?} and was killed")]
    TimedOut {
        /// The command line.
        command: String,
        /// The timeout.
        after: Duration,
        /// stderr written before the kill.
        stderr: String,
    },
    /// It exited unsuccessfully ([`Command::run_checked`] only).
    #[error("`{command}` failed ({}):\n{stderr}", code.map_or_else(|| "killed by signal".to_owned(), |c| format!("exit {c}")))]
    Failed {
        /// The command line.
        command: String,
        /// Exit code, if it exited normally.
        code: Option<i32>,
        /// Its stderr.
        stderr: String,
    },
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    /// `rustc` exists wherever these tests are built.
    #[test]
    fn captures_stdout() {
        let out = Command::new("rustc")
            .arg("--version")
            .run_checked()
            .unwrap();
        assert!(out.stdout_lossy().starts_with("rustc "), "{out:?}");
    }

    #[test]
    fn nonzero_exit_is_failed() {
        let cmd = Command::new("rustc").arg("--definitely-not-a-flag");
        assert!(!cmd.run().unwrap().status.success());
        match cmd.run_checked() {
            Err(RunError::Failed { code, stderr, .. }) => {
                assert_eq!(code, Some(1));
                assert!(stderr.contains("definitely-not-a-flag"), "{stderr}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn missing_program_is_not_found() {
        match Command::new("jacquard-no-such-program").run() {
            Err(RunError::NotFound { program }) => assert_eq!(program, "jacquard-no-such-program"),
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn arguments_are_not_shell_interpreted() {
        // A shell would expand or split this; argv passes it through intact.
        let tricky = "--print=$(echo pwned); `x` | y";
        let out = Command::new("rustc").arg(tricky).run().unwrap();
        assert!(!out.status.success());
        assert!(out.stderr_lossy().contains("$(echo pwned)"), "{out:?}");
    }

    #[test]
    fn timeout_kills_the_child() {
        let sleeper = if cfg!(windows) {
            Command::new("powershell").args(["-NoProfile", "-Command", "Start-Sleep 30"])
        } else {
            Command::new("sleep").arg("30")
        };
        let start = Instant::now();
        let err = sleeper
            .timeout(Duration::from_millis(300))
            .run()
            .unwrap_err();
        assert!(matches!(err, RunError::TimedOut { .. }), "{err:?}");
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn stdin_is_fed_and_never_printed() {
        // `rustc -` reads the crate from stdin; its crate name proves it did.
        let cmd = Command::new("rustc")
            .args(["--print", "crate-name", "-"])
            .stdin_bytes("#![crate_name = \"piped\"]\n");
        assert_eq!(cmd.run_checked().unwrap().stdout_lossy().trim(), "piped");
        let secret = Command::new("age").stdin_bytes("hunter2");
        let shown = format!("{secret:?} {secret}");
        assert!(
            !shown.contains("hunter2") && shown.contains("<7 bytes>"),
            "{shown}"
        );
    }

    #[test]
    fn display_quotes_when_needed() {
        let cmd = Command::new("nix").args(["eval", "--expr", "{ x }: x", "github:a/b?dir=nix"]);
        assert_eq!(
            cmd.to_string(),
            r#"nix eval --expr "{ x }: x" github:a/b?dir=nix"#
        );
    }
}
