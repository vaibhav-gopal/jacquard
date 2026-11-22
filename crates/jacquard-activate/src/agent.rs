//! The `agent` activator (DESIGN.md §11.2): the agent (and app host) as its
//! own Nix profile, `/nix/var/nix/profiles/jacquard/agent`. The service
//! that runs it (installed by enrollment on darwin and standalone Linux)
//! points at the profile, so activating is: set the profile, restart.
//!
//! On NixOS the agent ships inside the layered `system` unit instead, and
//! plans carry no `agent` unit there.
//!
//! Self-update stays implicit: when the agent activates its *own* unit
//! ([`AgentUnit::deferred_restart`]) it only sets the profile; it reports and
//! exits, and its supervisor (systemd `Restart=always`, launchd
//! `KeepAlive`) starts the new generation, as after a `system` switch.
//!
//! tend: Jacquard / Libraries / Activation

use std::thread;
use std::time::{Duration, Instant};

use jacquard_plan::Unit;

use crate::backends::{argv, nix_env, resolve, run_steps, step};
use crate::exec::Executor;
use crate::{ActivateError, ActivationReport, Activator, Health, StorePath};

/// The agent's profile.
pub const AGENT_PROFILE: &str = "/nix/var/nix/profiles/jacquard/agent";
/// Its systemd service (standalone Linux).
pub const AGENT_SERVICE: &str = "jacquard-agent.service";
/// Its launchd label (macOS, system domain).
pub const AGENT_LABEL: &str = "dev.jacquard.agent";

/// How long [`Activator::verify`] waits for the restarted service.
const START_WAIT: Duration = Duration::from_secs(30);

/// Where the Jacquard layer's agent unit lives when the layer is installed
/// (DESIGN.md §10.2): in the active NixOS generation, or as a launchd plist.
pub fn layer_marker(darwin: bool) -> String {
    if darwin {
        format!("/Library/LaunchDaemons/{AGENT_LABEL}.plist")
    } else {
        format!("/run/current-system/etc/systemd/system/{AGENT_SERVICE}")
    }
}

/// Whether the Jacquard layer is installed on `exec`'s machine: its agent
/// unit is a regular file (a masked unit, `/dev/null`, doesn't count).
/// `false` after e.g. a plain `nixos-rebuild switch` from the machine
/// source, which drops the layer (and the agent with it).
pub fn layer_installed(
    exec: &dyn Executor,
    darwin: bool,
    timeout: Duration,
) -> Result<bool, ActivateError> {
    Ok(exec
        .run(&argv(&["test", "-f", &layer_marker(darwin)]), timeout)?
        .success())
}

/// The `agent` activator. Runs as root.
#[derive(Debug, Clone, Copy)]
pub struct AgentUnit<'a> {
    exec: &'a dyn Executor,
    timeout: Duration,
    restart: bool,
}

impl<'a> AgentUnit<'a> {
    /// Commands run through `exec` (push mode: set the profile, restart).
    pub fn new(exec: &'a dyn Executor, timeout: Duration) -> Self {
        Self {
            exec,
            timeout,
            restart: true,
        }
    }

    /// The agent updating itself: set the profile only; the caller exits
    /// and its supervisor restarts it from the new generation.
    pub fn deferred_restart(mut self) -> Self {
        self.restart = false;
        self
    }

    fn darwin(&self) -> Result<bool, ActivateError> {
        let out = step(self.exec, self.timeout, &argv(&["uname", "-s"]))?;
        Ok(out.stdout.trim() == "Darwin")
    }

    /// The commands [`Activator::activate`] runs (`darwin`: a macOS target),
    /// with the target's `nix-env` ([`crate::NIX_ENVS`]).
    pub fn activate_commands(
        nix_env: &str,
        path: &StorePath,
        darwin: bool,
        restart: bool,
    ) -> Vec<Vec<String>> {
        let mut cmds = vec![
            argv(&["mkdir", "-p", "/nix/var/nix/profiles/jacquard"]),
            argv(&[nix_env, "-p", AGENT_PROFILE, "--set", path.as_str()]),
        ];
        if restart {
            cmds.push(if darwin {
                argv(&[
                    "launchctl",
                    "kickstart",
                    "-k",
                    &format!("system/{AGENT_LABEL}"),
                ])
            } else {
                // --no-block: over SSH the restart must not wait on the
                // agent's own shutdown.
                argv(&["systemctl", "restart", "--no-block", AGENT_SERVICE])
            });
        }
        cmds
    }

    fn running(&self, darwin: bool) -> Result<bool, ActivateError> {
        let cmd = if darwin {
            argv(&["launchctl", "print", &format!("system/{AGENT_LABEL}")])
        } else {
            argv(&["systemctl", "is-active", "--quiet", AGENT_SERVICE])
        };
        Ok(self.exec.run(&cmd, self.timeout)?.success())
    }
}

impl Activator for AgentUnit<'_> {
    fn current(&self, _unit: &Unit) -> Result<Option<StorePath>, ActivateError> {
        resolve(self.exec, self.timeout, AGENT_PROFILE)
    }

    fn activate(&self, _unit: &Unit, path: &StorePath) -> Result<ActivationReport, ActivateError> {
        let darwin = self.restart && self.darwin()?;
        let nix_env = nix_env(self.exec, self.timeout)?;
        run_steps(
            self.exec,
            self.timeout,
            path,
            &Self::activate_commands(&nix_env, path, darwin, self.restart),
        )
    }

    fn rollback(&self, unit: &Unit, to: &StorePath) -> Result<ActivationReport, ActivateError> {
        self.activate(unit, to)
    }

    /// After a restart: the service is running again. A deferred restart
    /// can't be verified by the process being replaced.
    fn verify(&self, _unit: &Unit) -> Result<Health, ActivateError> {
        if !self.restart {
            return Ok(Health::Healthy);
        }
        let darwin = self.darwin()?;
        let deadline = Instant::now() + START_WAIT;
        loop {
            if self.running(darwin)? {
                return Ok(Health::Healthy);
            }
            if Instant::now() >= deadline {
                return Ok(Health::Unhealthy(format!(
                    "the agent ({}) isn't running after the restart",
                    if darwin { AGENT_LABEL } else { AGENT_SERVICE }
                )));
            }
            thread::sleep(Duration::from_secs(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{Fake, ok};

    fn unit() -> Unit {
        serde_json::from_str(r#"{"id":"agent","kind":"agent"}"#).unwrap()
    }

    const NEW: &str = "/nix/store/j2-jacquard";

    #[test]
    fn sets_the_profile_and_restarts_by_platform() {
        let linux = Fake::new(|argv| match argv[0].as_str() {
            "uname" => ok("Linux\n"),
            _ => ok(""),
        });
        let a = AgentUnit::new(&linux, Duration::from_secs(1));
        a.activate(&unit(), &StorePath::new(NEW).unwrap()).unwrap();
        assert_eq!(a.verify(&unit()).unwrap(), Health::Healthy);
        assert_eq!(
            linux.lines(),
            [
                "uname -s".to_owned(),
                "test -x /run/current-system/sw/bin/nix-env".into(),
                "mkdir -p /nix/var/nix/profiles/jacquard".into(),
                format!(
                    "/run/current-system/sw/bin/nix-env -p /nix/var/nix/profiles/jacquard/agent --set {NEW}"
                ),
                "systemctl restart --no-block jacquard-agent.service".into(),
                "uname -s".into(),
                "systemctl is-active --quiet jacquard-agent.service".into(),
            ]
        );

        let mac = Fake::new(|argv| match argv[0].as_str() {
            "uname" => ok("Darwin\n"),
            _ => ok(""),
        });
        AgentUnit::new(&mac, Duration::from_secs(1))
            .activate(&unit(), &StorePath::new(NEW).unwrap())
            .unwrap();
        assert_eq!(
            mac.lines().last().map(String::as_str),
            Some("launchctl kickstart -k system/dev.jacquard.agent")
        );
    }

    #[test]
    fn detects_a_missing_layer() {
        let gone = Fake::new(|_| crate::fake::exit(1, ""));
        assert!(!layer_installed(&gone, false, Duration::from_secs(1)).unwrap());
        assert_eq!(
            gone.lines(),
            ["test -f /run/current-system/etc/systemd/system/jacquard-agent.service"]
        );
        let there = Fake::new(|_| ok(""));
        assert!(layer_installed(&there, true, Duration::from_secs(1)).unwrap());
        assert_eq!(
            there.lines(),
            ["test -f /Library/LaunchDaemons/dev.jacquard.agent.plist"]
        );
    }

    #[test]
    fn deferred_restart_only_sets_the_profile() {
        // A standalone machine: Nix from the installer's default profile.
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "readlink" => ok("/nix/store/j1-jacquard\n"),
            "test" if argv[2].starts_with("/run/current-system") => crate::fake::exit(1, ""),
            _ => ok(""),
        });
        let a = AgentUnit::new(&fake, Duration::from_secs(1)).deferred_restart();
        assert_eq!(
            a.current(&unit())
                .unwrap()
                .map(|p| p.to_string())
                .as_deref(),
            Some("/nix/store/j1-jacquard")
        );
        a.rollback(&unit(), &StorePath::new("/nix/store/j0-jacquard").unwrap())
            .unwrap();
        assert_eq!(a.verify(&unit()).unwrap(), Health::Healthy);
        assert_eq!(
            fake.lines(),
            [
                "readlink /nix/var/nix/profiles/jacquard/agent",
                "test -x /run/current-system/sw/bin/nix-env",
                "test -x /nix/var/nix/profiles/default/bin/nix-env",
                "mkdir -p /nix/var/nix/profiles/jacquard",
                "/nix/var/nix/profiles/default/bin/nix-env -p /nix/var/nix/profiles/jacquard/agent \
                 --set /nix/store/j0-jacquard",
            ]
        );
    }
}
