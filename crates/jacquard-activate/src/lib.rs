//! Activation backends, one per unit kind, behind the [`Activator`] trait
//! (DESIGN.md §11.2), plus the connectivity guard (§13.6).
//!
//! - [`quote`]: the one audited argv → remote-shell-string function.
//! - [`exec`]: where commands run ([`Local`] for the agent, [`Ssh`] for push).
//! - [`Nixos`], [`Darwin`], [`HomeManager`], [`AgentUnit`], [`App`]: the backends.
//! - [`app::Ingress`]: app ingress (`tailscale serve`), reconciled by [`App`].
//! - [`guard`]: arm a rollback timer (systemd, user systemd or launchd),
//!   switch, reconnect, disarm.
//!
//! tend: Jacquard / Libraries / Activation

pub mod agent;
pub mod app;
mod backends;
pub mod exec;
pub mod guard;
pub mod quote;

use std::fmt;
use std::time::Duration;

use jacquard_plan::{Unit, UnitSpec};

pub use agent::AgentUnit;
pub use app::App;
pub use backends::{Darwin, HomeManager, NIX_ENVS, Nixos, SYSTEM_PROFILE};
pub use exec::{ExecError, ExecOutput, Executor, Local, Ssh};

/// Default timeout for one activation command (a switch can be slow).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// A `/nix/store/…` path, checked to contain only store-path characters (so
/// it is safe in argv, remote shells and systemd unit syntax alike).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StorePath(String);

impl StorePath {
    /// Validate `path`.
    pub fn new(path: impl Into<String>) -> Result<Self, ActivateError> {
        let path = path.into();
        let rest = path.strip_prefix("/nix/store/").unwrap_or("");
        let ok = !rest.is_empty()
            && !rest.starts_with('.')
            && !rest.contains("..")
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+-._?=/".contains(c));
        if ok {
            Ok(Self(path))
        } else {
            Err(ActivateError::InvalidStorePath(path))
        }
    }

    /// The path.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `<path>/<rel>`.
    pub fn join(&self, rel: &str) -> String {
        format!("{}/{rel}", self.0)
    }
}

impl fmt::Display for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What an activation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationReport {
    /// The path now active.
    pub path: StorePath,
    /// How long it took.
    pub elapsed: Duration,
    /// Output of the activation step (stdout then stderr).
    pub log: String,
}

/// Result of [`Activator::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    /// All platform checks passed.
    Healthy,
    /// Something is wrong (e.g. failed systemd units).
    Unhealthy(String),
}

/// Activation errors.
#[derive(Debug, thiserror::Error)]
pub enum ActivateError {
    /// The command couldn't be run (unreachable, timeout, …).
    #[error(transparent)]
    Exec(#[from] ExecError),
    /// A step exited unsuccessfully.
    #[error("`{step}` on {target} failed ({}):\n{stderr}", code.map_or_else(|| "killed by signal".to_owned(), |c| format!("exit {c}")))]
    Failed {
        /// The command (argv, space-joined for display).
        step: String,
        /// Where it ran.
        target: String,
        /// Its exit code.
        code: Option<i32>,
        /// Its stderr.
        stderr: String,
    },
    /// Not a store path.
    #[error("not a valid store path: {0:?}")]
    InvalidStorePath(String),
    /// This unit kind has no activator (yet).
    #[error("no activator for `{0}` units yet")]
    Unsupported(&'static str),
    /// An app's `meta.json` is missing, malformed or unsafe.
    #[error("invalid app metadata: {0}")]
    Meta(String),
    /// Nothing is active, so there's nothing to roll back to.
    #[error("no current generation of `{0}`; can't guard the activation")]
    NoCurrent(String),
    /// No `nix-env` is executable on the target where it was looked for
    /// ([`NIX_ENVS`] for the activators; the restored generation's own,
    /// then the default profile's, for the guard's rollback).
    #[error("no nix-env on {target}: looked for {looked}")]
    NoNixEnv {
        /// The target.
        target: String,
        /// Where it looked, joined with " and ".
        looked: String,
    },
    /// A home-manager guard (a `systemd --user` timer) would stop with the
    /// user's last session: lingering isn't on, or logind can't say it is
    /// ([`guard::check_linger`]).
    #[error(
        "lingering isn't on for uid {uid} on {target} ({found}): home-manager's guard is a systemd \
         --user timer, which stops with the user's manager when their last session ends, so a \
         dropped connection would take it along and nothing would roll back; turn lingering on \
         once (as root: `loginctl enable-linger <user>`, or `users.users.<user>.linger = true` on \
         NixOS) and deploy again"
    )]
    NoLinger {
        /// The target.
        target: String,
        /// The user's uid there.
        uid: String,
        /// What logind said: `Linger=no`, no record of the user, or no
        /// `loginctl` at all.
        found: String,
    },
}

impl ActivateError {
    /// Whether the machine was unreachable (as opposed to a failed step).
    pub fn is_unreachable(&self) -> bool {
        matches!(self, Self::Exec(ExecError::Unreachable { .. }))
    }
}

/// One activation backend (DESIGN.md §11.2). Every unit is a Nix profile,
/// so rolling back is activating an earlier generation's path.
pub trait Activator: fmt::Debug {
    /// The path currently active for `unit`, if any.
    fn current(&self, unit: &Unit) -> Result<Option<StorePath>, ActivateError>;
    /// Make `path` the active generation of `unit`.
    fn activate(&self, unit: &Unit, path: &StorePath) -> Result<ActivationReport, ActivateError>;
    /// Reactivate an earlier generation.
    fn rollback(&self, unit: &Unit, to: &StorePath) -> Result<ActivationReport, ActivateError>;
    /// Platform health after activation.
    fn verify(&self, unit: &Unit) -> Result<Health, ActivateError>;
    /// Whether an activation whose connection dropped is still running:
    /// `Some` where the platform can tell (NixOS's switch runs in a unit of
    /// its own), `None` where it can't (a script in the ssh session, which
    /// may or may not outlive it).
    fn in_progress(&self, _unit: &Unit) -> Result<Option<bool>, ActivateError> {
        Ok(None)
    }
    /// Whether [`Activator::current`] reading the new generation means its
    /// activation ran to the end, which is what confirms an activation
    /// whose connection dropped when [`Activator::in_progress`] can't tell.
    /// nix-darwin's `activate` links `/run/current-system` last, so it does;
    /// home-manager's moves `current-home` part-way, so it doesn't.
    fn current_marks_completion(&self) -> bool {
        true
    }
}

/// The activator for `unit`'s kind, running its commands through `exec`.
pub fn activator_for<'a>(
    unit: &Unit,
    exec: &'a dyn Executor,
    timeout: Duration,
) -> Result<Box<dyn Activator + 'a>, ActivateError> {
    Ok(match &unit.spec {
        UnitSpec::Nixos { .. } => Box::new(Nixos::new(exec, timeout)),
        UnitSpec::Darwin {} => Box::new(Darwin::new(exec, timeout)),
        UnitSpec::HomeManager {
            embedded: false, ..
        } => Box::new(HomeManager::new(exec, timeout)),
        // Every runtime renders to the same app unit (systemd units, an
        // engine invocation for containers); placement keeps containers
        // off macOS.
        UnitSpec::App { .. } => Box::new(App::new(exec, timeout)),
        UnitSpec::Agent {} => Box::new(AgentUnit::new(exec, timeout)),
        other => return Err(ActivateError::Unsupported(other.kind())),
    })
}

#[cfg(test)]
pub(crate) mod fake {
    //! A scripted [`Executor`] that records every argv.

    use std::cell::RefCell;
    use std::time::Duration;

    use crate::exec::{ExecError, ExecOutput, Executor};

    type Responder = Box<dyn Fn(&[String]) -> Result<ExecOutput, ExecError>>;

    pub(crate) struct Fake {
        pub(crate) calls: RefCell<Vec<Vec<String>>>,
        respond: Responder,
    }

    impl std::fmt::Debug for Fake {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Fake").field("calls", &self.calls).finish()
        }
    }

    pub(crate) fn ok(stdout: &str) -> Result<ExecOutput, ExecError> {
        Ok(ExecOutput {
            code: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        })
    }

    pub(crate) fn exit(code: i32, stderr: &str) -> Result<ExecOutput, ExecError> {
        Ok(ExecOutput {
            code: Some(code),
            stdout: String::new(),
            stderr: stderr.into(),
        })
    }

    /// What ssh writes to stderr on every connection to a host it keeps no
    /// key for (the VM tests' `UserKnownHostsFile /dev/null`): stderr never
    /// decides an outcome.
    pub(crate) const SSH_WARNING: &str =
        "Warning: Permanently added 'target' (ED25519) to the list of known hosts.\n";

    /// `systemctl is-active` of a unit that isn't running (or isn't loaded).
    pub(crate) fn inactive() -> Result<ExecOutput, ExecError> {
        Ok(ExecOutput {
            code: Some(3),
            stdout: "inactive\n".into(),
            stderr: String::new(),
        })
    }

    pub(crate) fn unreachable() -> Result<ExecOutput, ExecError> {
        Err(ExecError::Unreachable {
            target: "fake".into(),
            detail: "Connection timed out".into(),
        })
    }

    impl Fake {
        pub(crate) fn new(
            respond: impl Fn(&[String]) -> Result<ExecOutput, ExecError> + 'static,
        ) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                respond: Box::new(respond),
            }
        }

        /// Recorded calls, each joined with spaces.
        pub(crate) fn lines(&self) -> Vec<String> {
            self.calls.borrow().iter().map(|c| c.join(" ")).collect()
        }
    }

    impl Executor for Fake {
        fn run(&self, argv: &[String], _timeout: Duration) -> Result<ExecOutput, ExecError> {
            self.calls.borrow_mut().push(argv.to_vec());
            (self.respond)(argv)
        }

        fn target(&self) -> String {
            "fake".into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_paths_are_validated() {
        for ok in [
            "/nix/store/abc123-nixos-system-box-26.05",
            "/nix/store/abc-home-manager-generation/activate",
        ] {
            assert!(StorePath::new(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "/nix/store/",
            "/etc/passwd",
            "/nix/store/../etc",
            "/nix/store/a b",
            "/nix/store/a;reboot",
            "/nix/store/a%n",
            "/nix/store/a\\b",
            "nix/store/abc",
        ] {
            assert!(StorePath::new(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn picks_activators_by_kind() {
        let unit = |json: &str| serde_json::from_str::<Unit>(json).unwrap();
        let exec = Local;
        let t = DEFAULT_TIMEOUT;
        assert!(activator_for(&unit(r#"{"id":"system","kind":"nixos"}"#), &exec, t).is_ok());
        assert!(activator_for(&unit(r#"{"id":"system","kind":"darwin"}"#), &exec, t).is_ok());
        assert!(activator_for(&unit(r#"{"id":"home","kind":"home-manager"}"#), &exec, t).is_ok());
        assert!(matches!(
            activator_for(
                &unit(r#"{"id":"home","kind":"home-manager","embedded":true}"#),
                &exec,
                t
            ),
            Err(ActivateError::Unsupported("home-manager"))
        ));
        assert!(
            activator_for(
                &unit(r#"{"id":"app:a","kind":"app","runtime":"native"}"#),
                &exec,
                t
            )
            .is_ok()
        );
        for runtime in ["container", "image", "compose"] {
            let u = format!(r#"{{"id":"app:a","kind":"app","runtime":"{runtime}"}}"#);
            assert!(activator_for(&unit(&u), &exec, t).is_ok(), "{runtime}");
        }
        assert!(activator_for(&unit(r#"{"id":"agent","kind":"agent"}"#), &exec, t).is_ok());
    }
}
