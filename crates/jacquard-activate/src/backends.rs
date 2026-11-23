//! The `nixos`, `darwin` and `home-manager` activators (DESIGN.md §11.2).
//! Each is a fixed sequence of argv commands run through an [`Executor`].
//!
//! tend: Jacquard / Libraries / Activation / System activators

use std::time::{Duration, Instant};

use jacquard_plan::Unit;

use crate::exec::{ExecOutput, Executor};
use crate::{ActivateError, ActivationReport, Activator, Health, StorePath};

/// The system profile on NixOS and nix-darwin.
pub const SYSTEM_PROFILE: &str = "/nix/var/nix/profiles/system";

/// What `/run/current-system` points to (NixOS and nix-darwin).
const CURRENT_SYSTEM: &str = "/run/current-system";

pub(crate) fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

/// `cmd`'s unsuccessful `out` as [`ActivateError::Failed`].
pub(crate) fn failed(exec: &dyn Executor, cmd: &[String], out: ExecOutput) -> ActivateError {
    ActivateError::Failed {
        step: cmd.join(" "),
        target: exec.target(),
        code: out.code,
        stderr: out.stderr,
    }
}

/// Run one step; a non-zero exit is [`ActivateError::Failed`].
pub(crate) fn step(
    exec: &dyn Executor,
    timeout: Duration,
    cmd: &[String],
) -> Result<ExecOutput, ActivateError> {
    let out = exec.run(cmd, timeout)?;
    if out.success() {
        Ok(out)
    } else {
        Err(failed(exec, cmd, out))
    }
}

/// `test <flag> <path>` (POSIX, the same on macOS): `true` on exit 0,
/// `false` on exit 1, [`ActivateError::Failed`] otherwise. Exit codes only:
/// ssh writes its own warnings to the same stderr.
pub(crate) fn test(
    exec: &dyn Executor,
    timeout: Duration,
    flag: &str,
    path: &str,
) -> Result<bool, ActivateError> {
    let cmd = argv(&["test", flag, path]);
    let out = exec.run(&cmd, timeout)?;
    match out.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(failed(exec, &cmd, out)),
    }
}

/// Where a target's `nix-env` may be, in the order [`nix_env`] tries them:
/// the running system's (NixOS, and nix-darwin when it manages Nix), which
/// is the one `nixos-rebuild` and `darwin-rebuild` run, so a newer Nix in
/// the generation being activated never touches the store first; then the
/// Nix installer's default profile (standalone Linux, macOS whose Nix
/// nix-darwin doesn't manage). Root's PATH over ssh has neither on macOS
/// or on a non-NixOS Linux.
pub const NIX_ENVS: [&str; 2] = [
    "/run/current-system/sw/bin/nix-env",
    "/nix/var/nix/profiles/default/bin/nix-env",
];

/// The target's `nix-env` (the first of [`NIX_ENVS`] that is executable
/// there). Every activator that sets a profile runs this one.
pub(crate) fn nix_env(exec: &dyn Executor, timeout: Duration) -> Result<String, ActivateError> {
    first_executable(exec, timeout, &NIX_ENVS)
}

/// The first of `candidates` that is executable on the target (`test -x`,
/// in order), else [`ActivateError::NoNixEnv`] naming them all.
pub(crate) fn first_executable(
    exec: &dyn Executor,
    timeout: Duration,
    candidates: &[impl AsRef<str>],
) -> Result<String, ActivateError> {
    for candidate in candidates {
        if test(exec, timeout, "-x", candidate.as_ref())? {
            return Ok(candidate.as_ref().to_owned());
        }
    }
    Err(ActivateError::NoNixEnv {
        target: exec.target(),
        looked: candidates
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>()
            .join(" and "),
    })
}

/// The most links [`resolve`] follows before giving up.
const MAX_HOPS: usize = 8;

/// The store path `link` leads to, following it one plain `readlink` (no
/// flags) at a time until a target is under `/nix/store/`: macOS's
/// `readlink` has no `-e`, and root's PATH over ssh there is only
/// `/usr/bin:/bin:/usr/sbin:/sbin`. A relative target (a profile's
/// `system-42-link`) resolves against the link's directory.
///
/// `readlink` exits 1 for anything that isn't a symlink, so then `test -e`
/// says which: missing (`link`, or where a link in the chain points) is
/// `None`, "no generation"; something else that exists is
/// [`ActivateError::InvalidStorePath`]. Only exit codes decide: ssh writes
/// its own warnings to the same stderr. Any other failure is
/// [`ActivateError::Failed`], so a broken command never reads as "no
/// generation". A chain that leaves the store, loops, or is longer than
/// [`MAX_HOPS`] is [`ActivateError::InvalidStorePath`].
pub(crate) fn resolve(
    exec: &dyn Executor,
    timeout: Duration,
    link: &str,
) -> Result<Option<StorePath>, ActivateError> {
    let mut at = link.to_owned();
    for _ in 0..MAX_HOPS {
        let cmd = argv(&["readlink", &at]);
        let out = exec.run(&cmd, timeout)?;
        match out.code {
            Some(0) => {}
            Some(1) if test(exec, timeout, "-e", &at)? => {
                return Err(ActivateError::InvalidStorePath(at));
            }
            Some(1) => return Ok(None),
            _ => return Err(failed(exec, &cmd, out)),
        }
        let target = out.stdout.trim();
        if target.is_empty() {
            return Err(ActivateError::InvalidStorePath(at));
        }
        at = if target.starts_with('/') {
            target.to_owned()
        } else {
            let dir = at.rsplit_once('/').map_or("", |(dir, _)| dir);
            format!("{dir}/{target}")
        };
        if at.starts_with("/nix/store/") {
            return StorePath::new(at).map(Some);
        }
    }
    Err(ActivateError::InvalidStorePath(at))
}

/// Run the steps in order; the last one's output is the report's log.
pub(crate) fn run_steps(
    exec: &dyn Executor,
    timeout: Duration,
    path: &StorePath,
    steps: &[Vec<String>],
) -> Result<ActivationReport, ActivateError> {
    let start = Instant::now();
    let mut log = String::new();
    for cmd in steps {
        let out = step(exec, timeout, cmd)?;
        log = format!("{}{}", out.stdout, out.stderr);
    }
    Ok(ActivationReport {
        path: path.clone(),
        elapsed: start.elapsed(),
        log,
    })
}

/// `<nix_env> -p /nix/var/nix/profiles/system --set <path>`, with the
/// target's `nix-env` ([`nix_env`]).
pub(crate) fn set_system_profile(nix_env: &str, path: &StorePath) -> Vec<String> {
    argv(&[nix_env, "-p", SYSTEM_PROFILE, "--set", path.as_str()])
}

/// The transient unit the NixOS switch runs in.
const SWITCH_UNIT: &str = "jacquard-switch-to-configuration";

/// NixOS and NixOS-WSL: set the system profile, then
/// `switch-to-configuration switch`. Runs as root.
///
/// The switch runs in a transient systemd unit (as `nixos-rebuild` does),
/// so it completes even if the SSH session that started it dies when the
/// network is reconfigured; [`Activator::in_progress`] asks that unit.
#[derive(Debug, Clone, Copy)]
pub struct Nixos<'a> {
    exec: &'a dyn Executor,
    timeout: Duration,
}

impl<'a> Nixos<'a> {
    /// Commands run through `exec`, each with `timeout`.
    pub fn new(exec: &'a dyn Executor, timeout: Duration) -> Self {
        Self { exec, timeout }
    }

    /// The commands [`Activator::activate`] runs, in order, with the
    /// target's `nix-env` ([`NIX_ENVS`]).
    pub fn activate_commands(nix_env: &str, path: &StorePath) -> Vec<Vec<String>> {
        let switch = path.join("bin/switch-to-configuration");
        let unit = format!("--unit={SWITCH_UNIT}");
        vec![
            set_system_profile(nix_env, path),
            argv(&[
                "systemd-run",
                "-E",
                "LOCALE_ARCHIVE",
                "-E",
                "NIXOS_INSTALL_BOOTLOADER",
                "--collect",
                "--no-ask-password",
                "--pipe",
                "--quiet",
                "--service-type=exec",
                &unit,
                "--wait",
                &switch,
                "switch",
            ]),
        ]
    }

    /// The health check [`Activator::verify`] runs first.
    pub fn verify_command() -> Vec<String> {
        argv(&["systemctl", "is-system-running"])
    }
}

impl Activator for Nixos<'_> {
    fn current(&self, _unit: &Unit) -> Result<Option<StorePath>, ActivateError> {
        resolve(self.exec, self.timeout, CURRENT_SYSTEM)
    }

    fn activate(&self, _unit: &Unit, path: &StorePath) -> Result<ActivationReport, ActivateError> {
        let nix_env = nix_env(self.exec, self.timeout)?;
        run_steps(
            self.exec,
            self.timeout,
            path,
            &Self::activate_commands(&nix_env, path),
        )
    }

    fn rollback(&self, unit: &Unit, to: &StorePath) -> Result<ActivationReport, ActivateError> {
        self.activate(unit, to)
    }

    /// Whether the switch's transient unit is still running
    /// (`systemctl is-active`; `--collect` unloads it once it ended, so
    /// then it reads `inactive`). An answer it can't read is an error.
    fn in_progress(&self, _unit: &Unit) -> Result<Option<bool>, ActivateError> {
        let cmd = argv(&["systemctl", "is-active", &format!("{SWITCH_UNIT}.service")]);
        let out = self.exec.run(&cmd, self.timeout)?;
        match out.stdout.trim() {
            "active" | "activating" | "deactivating" | "reloading" | "refreshing" => Ok(Some(true)),
            "inactive" | "failed" => Ok(Some(false)),
            _ => Err(failed(self.exec, &cmd, out)),
        }
    }

    fn verify(&self, _unit: &Unit) -> Result<Health, ActivateError> {
        let out = self.exec.run(&Self::verify_command(), self.timeout)?;
        let state = out.stdout.trim();
        if state == "running" {
            return Ok(Health::Healthy);
        }
        let failed = self.exec.run(
            &argv(&["systemctl", "--failed", "--plain", "--no-legend"]),
            self.timeout,
        )?;
        let units: Vec<&str> = failed
            .stdout
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        Ok(Health::Unhealthy(if units.is_empty() {
            format!("system is {state}")
        } else {
            format!("system is {state}; failed units: {}", units.join(", "))
        }))
    }
}

/// nix-darwin: set the system profile, then run the generation's
/// `activate` as root (`darwin-rebuild switch`'s sequence for nix-darwin's
/// root-only activation). [`Activator::verify`] checks `activate` ran to
/// the end: `/run/current-system` and the system profile agree.
///
/// **Unit-tested only**: written to the nix-darwin layout
/// (`<path>/activate`, which links `/run/current-system` last), not yet run
/// on a Mac; the first push deploy to vgmacbook is its test. Unlike the
/// NixOS switch it runs in the SSH session itself, and whether it dies with
/// a dropped connection or keeps running can't be read from outside. So
/// after a dropped connection the deployer keeps the guard armed until
/// `/run/current-system` is the new generation or the guard's window ends
/// and the launchd job restores the previous one
/// ([`crate::guard::guarded_activate`]).
#[derive(Debug, Clone, Copy)]
pub struct Darwin<'a> {
    exec: &'a dyn Executor,
    timeout: Duration,
}

impl<'a> Darwin<'a> {
    /// Commands run through `exec`, each with `timeout`.
    pub fn new(exec: &'a dyn Executor, timeout: Duration) -> Self {
        Self { exec, timeout }
    }

    /// The commands [`Activator::activate`] runs, in order, with the
    /// target's `nix-env` ([`NIX_ENVS`]).
    pub fn activate_commands(nix_env: &str, path: &StorePath) -> Vec<Vec<String>> {
        vec![
            set_system_profile(nix_env, path),
            vec![path.join("activate")],
        ]
    }

    /// The check [`Activator::verify`] runs first: `activate` ran to the end.
    pub fn verify_command() -> Vec<String> {
        argv(&["test", CURRENT_SYSTEM, "-ef", SYSTEM_PROFILE])
    }
}

impl Activator for Darwin<'_> {
    fn current(&self, _unit: &Unit) -> Result<Option<StorePath>, ActivateError> {
        resolve(self.exec, self.timeout, CURRENT_SYSTEM)
    }

    fn activate(&self, _unit: &Unit, path: &StorePath) -> Result<ActivationReport, ActivateError> {
        let nix_env = nix_env(self.exec, self.timeout)?;
        run_steps(
            self.exec,
            self.timeout,
            path,
            &Self::activate_commands(&nix_env, path),
        )
    }

    fn rollback(&self, unit: &Unit, to: &StorePath) -> Result<ActivationReport, ActivateError> {
        self.activate(unit, to)
    }

    /// `activate` links `/run/current-system` to its generation as its last
    /// step, so once it ran to the end the link and the system profile are
    /// the same file: `test /run/current-system -ef
    /// /nix/var/nix/profiles/system` (POSIX `test`, the same on macOS).
    /// This is activation completed, not service health. When they differ,
    /// both are resolved to say what each is.
    fn verify(&self, _unit: &Unit) -> Result<Health, ActivateError> {
        let cmd = Self::verify_command();
        let out = self.exec.run(&cmd, self.timeout)?;
        match out.code {
            Some(0) => return Ok(Health::Healthy),
            Some(1) => {}
            _ => return Err(failed(self.exec, &cmd, out)),
        }
        let current = resolve(self.exec, self.timeout, CURRENT_SYSTEM)?;
        let profile = resolve(self.exec, self.timeout, SYSTEM_PROFILE)?;
        Ok(Health::Unhealthy(match (current, profile) {
            (None, _) => format!("{CURRENT_SYSTEM} doesn't resolve: activation didn't finish"),
            (_, None) => format!("{SYSTEM_PROFILE} doesn't resolve"),
            (Some(current), Some(profile)) => format!(
                "activation didn't finish: {CURRENT_SYSTEM} is {current}, the system profile is {profile}"
            ),
        }))
    }
}

/// home-manager: run the generation's `activate` as the user (the executor
/// must already run as that user, e.g. `ssh user@host`). The script sets
/// home-manager's own profile, so it is also the rollback mechanism.
///
/// `activate` returning success is the only sign it finished: it moves the
/// `current-home` GC root part-way (its `linkGeneration` step, before files
/// and user services are reloaded), so [`Activator::current`] reading the
/// new generation doesn't mean it ran to the end
/// ([`Activator::current_marks_completion`] is false), and there is no
/// health check beyond it ([`Activator::verify`] says healthy). After a
/// dropped connection the deployer therefore never confirms the
/// generation: the guard rolls it back at its deadline
/// ([`crate::guard::guarded_activate`]).
#[derive(Debug, Clone, Copy)]
pub struct HomeManager<'a> {
    exec: &'a dyn Executor,
    timeout: Duration,
}

impl<'a> HomeManager<'a> {
    /// Commands run through `exec`, each with `timeout`.
    pub fn new(exec: &'a dyn Executor, timeout: Duration) -> Self {
        Self { exec, timeout }
    }

    /// The commands [`Activator::activate`] runs, in order.
    pub fn activate_commands(path: &StorePath) -> Vec<Vec<String>> {
        vec![vec![path.join("activate")]]
    }
}

impl Activator for HomeManager<'_> {
    /// home-manager's `current-home` GC root under the user's `$HOME`
    /// (read with `printenv`, so no shell expansion is involved).
    fn current(&self, _unit: &Unit) -> Result<Option<StorePath>, ActivateError> {
        let home = step(self.exec, self.timeout, &argv(&["printenv", "HOME"]))?;
        let home = home.stdout.trim();
        if home.is_empty() {
            return Ok(None);
        }
        resolve(
            self.exec,
            self.timeout,
            &format!("{home}/.local/state/home-manager/gcroots/current-home"),
        )
    }

    fn activate(&self, _unit: &Unit, path: &StorePath) -> Result<ActivationReport, ActivateError> {
        run_steps(
            self.exec,
            self.timeout,
            path,
            &Self::activate_commands(path),
        )
    }

    fn rollback(&self, unit: &Unit, to: &StorePath) -> Result<ActivationReport, ActivateError> {
        self.activate(unit, to)
    }

    /// Nothing to check beyond `activate`'s own success (see the type).
    fn verify(&self, _unit: &Unit) -> Result<Health, ActivateError> {
        Ok(Health::Healthy)
    }

    fn current_marks_completion(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{Fake, SSH_WARNING, exit, ok};

    const NEW: &str = "/nix/store/new-nixos-system";
    const OLD: &str = "/nix/store/old-nixos-system";

    fn unit(json: &str) -> Unit {
        serde_json::from_str(json).unwrap()
    }

    fn system() -> Unit {
        unit(r#"{"id":"system","kind":"nixos"}"#)
    }

    #[test]
    fn nixos_activate_sets_profile_then_switches() {
        let fake = Fake::new(|_| ok("switched\n"));
        let a = Nixos::new(&fake, Duration::from_secs(1));
        let report = a
            .activate(&system(), &StorePath::new(NEW).unwrap())
            .unwrap();
        assert_eq!(report.path.as_str(), NEW);
        assert_eq!(report.log, "switched\n");
        assert_eq!(
            fake.lines(),
            [
                "test -x /run/current-system/sw/bin/nix-env".to_owned(),
                format!(
                    "/run/current-system/sw/bin/nix-env -p /nix/var/nix/profiles/system --set {NEW}"
                ),
                format!(
                    "systemd-run -E LOCALE_ARCHIVE -E NIXOS_INSTALL_BOOTLOADER --collect \
                     --no-ask-password --pipe --quiet --service-type=exec \
                     --unit=jacquard-switch-to-configuration --wait \
                     {NEW}/bin/switch-to-configuration switch"
                ),
            ]
        );
    }

    #[test]
    fn nixos_rollback_activates_the_old_path() {
        let fake = Fake::new(|_| ok(""));
        let a = Nixos::new(&fake, Duration::from_secs(1));
        a.rollback(&system(), &StorePath::new(OLD).unwrap())
            .unwrap();
        let lines = fake.lines();
        assert!(lines[1].ends_with(&format!("--set {OLD}")));
        assert!(lines[2].contains(&format!("{OLD}/bin/switch-to-configuration switch")));
    }

    #[test]
    fn failed_step_stops_the_sequence() {
        let fake = Fake::new(|argv| {
            if argv[0].ends_with("/sw/bin/nix-env") {
                exit(1, "permission denied")
            } else {
                ok("")
            }
        });
        let err = Nixos::new(&fake, Duration::from_secs(1))
            .activate(&system(), &StorePath::new(NEW).unwrap())
            .unwrap_err();
        assert!(
            matches!(&err, ActivateError::Failed { code: Some(1), stderr, .. } if stderr == "permission denied"),
            "{err:?}"
        );
        assert_eq!(fake.calls.borrow().len(), 2);
    }

    #[test]
    fn nix_env_is_the_running_systems_else_the_default_profiles() {
        let installer = Fake::new(|argv| match argv[2].as_str() {
            "/run/current-system/sw/bin/nix-env" => exit(1, SSH_WARNING),
            _ => ok(""),
        });
        assert_eq!(
            nix_env(&installer, Duration::from_secs(1)).unwrap(),
            "/nix/var/nix/profiles/default/bin/nix-env"
        );
        let none = Fake::new(|_| exit(1, ""));
        assert!(matches!(
            nix_env(&none, Duration::from_secs(1)),
            Err(ActivateError::NoNixEnv { looked, .. }) if looked == NIX_ENVS.join(" and ")
        ));
        let broken = Fake::new(|_| exit(127, "sh: test: not found"));
        assert!(matches!(
            nix_env(&broken, Duration::from_secs(1)),
            Err(ActivateError::Failed {
                code: Some(127),
                ..
            })
        ));
    }

    #[test]
    fn nixos_in_progress_asks_the_switch_unit() {
        let state = |stdout: &'static str| {
            let fake = Fake::new(move |_| {
                Ok(crate::ExecOutput {
                    code: Some(if stdout == "active\n" { 0 } else { 3 }),
                    stdout: stdout.into(),
                    stderr: SSH_WARNING.into(),
                })
            });
            let r = Nixos::new(&fake, Duration::from_secs(1)).in_progress(&system());
            assert_eq!(
                fake.lines(),
                ["systemctl is-active jacquard-switch-to-configuration.service"]
            );
            r
        };
        assert_eq!(state("active\n").unwrap(), Some(true));
        assert_eq!(state("activating\n").unwrap(), Some(true));
        assert_eq!(state("inactive\n").unwrap(), Some(false));
        assert_eq!(state("failed\n").unwrap(), Some(false));
        // No answer (no systemd bus) isn't "finished".
        assert!(state("").is_err());
    }

    #[test]
    fn nixos_current_reads_current_system() {
        let fake = Fake::new(|_| ok(&format!("{OLD}\n")));
        let a = Nixos::new(&fake, Duration::from_secs(1));
        assert_eq!(
            a.current(&system()).unwrap(),
            Some(StorePath::new(OLD).unwrap())
        );
        assert_eq!(fake.lines(), ["readlink /run/current-system"]);

        // Missing: readlink and test -e both exit 1, whatever ssh adds to
        // stderr (a first app deploy's profile, in the VM tests).
        let missing = Fake::new(|_| exit(1, SSH_WARNING));
        let a = Nixos::new(&missing, Duration::from_secs(1));
        assert_eq!(a.current(&system()).unwrap(), None);
        assert_eq!(
            missing.lines(),
            [
                "readlink /run/current-system",
                "test -e /run/current-system"
            ]
        );

        // A chain that ends at an existing file outside the store.
        let weird = Fake::new(|argv| match (argv[0].as_str(), argv[1].as_str()) {
            ("readlink", CURRENT_SYSTEM) => ok("/etc/evil\n"),
            ("readlink", _) => exit(1, ""),
            _ => ok(""),
        });
        let a = Nixos::new(&weird, Duration::from_secs(1));
        assert!(matches!(
            a.current(&system()),
            Err(ActivateError::InvalidStorePath(p)) if p == "/etc/evil"
        ));
        assert_eq!(
            weird.lines(),
            [
                "readlink /run/current-system",
                "readlink /etc/evil",
                "test -e /etc/evil"
            ]
        );
    }

    #[test]
    fn resolve_stops_at_cycles_and_long_chains() {
        let cycle = Fake::new(|argv| match argv[1].as_str() {
            "/a" => ok("/b\n"),
            _ => ok("/a\n"),
        });
        assert!(matches!(
            resolve(&cycle, Duration::from_secs(1), "/a"),
            Err(ActivateError::InvalidStorePath(_))
        ));
        assert_eq!(cycle.calls.borrow().len(), MAX_HOPS);

        // /l0 -> /l1 -> ... : one link past the limit never reaches the store.
        let chain = |len: usize| {
            Fake::new(move |argv| {
                let n: usize = argv[1].trim_start_matches("/l").parse().unwrap();
                if n + 1 < len {
                    ok(&format!("/l{}\n", n + 1))
                } else {
                    ok("/nix/store/z-end\n")
                }
            })
        };
        assert_eq!(
            resolve(&chain(MAX_HOPS), Duration::from_secs(1), "/l0").unwrap(),
            Some(StorePath::new("/nix/store/z-end").unwrap())
        );
        assert!(matches!(
            resolve(&chain(MAX_HOPS + 1), Duration::from_secs(1), "/l0"),
            Err(ActivateError::InvalidStorePath(p)) if p == format!("/l{MAX_HOPS}")
        ));
    }

    #[test]
    fn resolve_follows_relative_profile_links_with_plain_readlink() {
        // /nix/var/nix/profiles/system -> system-42-link -> the store path.
        let fake = Fake::new(|argv| match argv[1].as_str() {
            "/nix/var/nix/profiles/system" => ok("system-42-link\n"),
            "/nix/var/nix/profiles/system-42-link" => ok("/nix/store/d42-darwin-system\n"),
            _ => exit(1, ""),
        });
        assert_eq!(
            resolve(&fake, Duration::from_secs(1), SYSTEM_PROFILE).unwrap(),
            Some(StorePath::new("/nix/store/d42-darwin-system").unwrap())
        );
        assert_eq!(
            fake.lines(),
            [
                "readlink /nix/var/nix/profiles/system",
                "readlink /nix/var/nix/profiles/system-42-link",
            ]
        );
        // A dangling link in the chain doesn't resolve.
        let dangling = Fake::new(|argv| match argv[1].as_str() {
            "/nix/var/nix/profiles/system" => ok("system-42-link\n"),
            _ => exit(1, ""),
        });
        assert_eq!(
            resolve(&dangling, Duration::from_secs(1), SYSTEM_PROFILE).unwrap(),
            None
        );
    }

    #[test]
    fn a_readlink_that_cant_run_is_an_error_not_a_missing_link() {
        for (code, stderr) in [
            (127, "sh: readlink: command not found"),
            // readlink said "not a link", but `test -e` couldn't answer.
            (2, "test: unknown operand"),
        ] {
            let fake = Fake::new(move |argv| match argv[0].as_str() {
                "readlink" if code == 2 => exit(1, ""),
                _ => exit(code, stderr),
            });
            let err = Darwin::new(&fake, Duration::from_secs(1))
                .current(&unit(r#"{"id":"system","kind":"darwin"}"#))
                .unwrap_err();
            assert!(
                matches!(&err, ActivateError::Failed { code: Some(c), stderr: s, .. } if *c == code && s == stderr),
                "{err:?}"
            );
        }
    }

    #[test]
    fn nixos_verify_reports_failed_units() {
        let fake = Fake::new(|argv| {
            if argv.contains(&"is-system-running".to_owned()) {
                Ok(crate::ExecOutput {
                    code: Some(1),
                    stdout: "degraded\n".into(),
                    stderr: String::new(),
                })
            } else {
                ok("foo.service loaded failed failed Foo\n")
            }
        });
        let a = Nixos::new(&fake, Duration::from_secs(1));
        assert_eq!(
            a.verify(&system()).unwrap(),
            Health::Unhealthy("system is degraded; failed units: foo.service".into())
        );
        let fine = Fake::new(|_| ok("running\n"));
        assert_eq!(
            Nixos::new(&fine, Duration::from_secs(1))
                .verify(&system())
                .unwrap(),
            Health::Healthy
        );
    }

    #[test]
    fn darwin_sets_profile_then_activates() {
        let fake = Fake::new(|_| ok(""));
        let path = StorePath::new("/nix/store/d-darwin-system").unwrap();
        Darwin::new(&fake, Duration::from_secs(1))
            .activate(&unit(r#"{"id":"system","kind":"darwin"}"#), &path)
            .unwrap();
        assert_eq!(
            fake.lines(),
            [
                "test -x /run/current-system/sw/bin/nix-env",
                "/run/current-system/sw/bin/nix-env -p /nix/var/nix/profiles/system \
                 --set /nix/store/d-darwin-system",
                "/nix/store/d-darwin-system/activate",
            ]
        );
    }

    #[test]
    fn darwin_verify_compares_current_system_with_the_profile() {
        const GEN: &str = "/nix/store/d2-darwin-system";
        let darwin = unit(r#"{"id":"system","kind":"darwin"}"#);
        // A target where /run/current-system links straight to `current`
        // and the profile through system-2-link to `profile` ("" = missing).
        let health = |current: &'static str, profile: &'static str| {
            let fake = Fake::new(move |argv| {
                let link = |target: &str| {
                    if target.is_empty() {
                        exit(1, "")
                    } else {
                        ok(&format!("{target}\n"))
                    }
                };
                match argv[0].as_str() {
                    "test" => exit(
                        if !current.is_empty() && current == profile {
                            0
                        } else {
                            1
                        },
                        "",
                    ),
                    _ => match argv[1].as_str() {
                        CURRENT_SYSTEM => link(current),
                        SYSTEM_PROFILE => link(if profile.is_empty() {
                            ""
                        } else {
                            "system-2-link"
                        }),
                        _ => link(profile),
                    },
                }
            });
            let h = Darwin::new(&fake, Duration::from_secs(1))
                .verify(&darwin)
                .unwrap();
            (h, fake.lines())
        };

        let (h, lines) = health(GEN, GEN);
        assert_eq!(h, Health::Healthy);
        assert_eq!(
            lines,
            ["test /run/current-system -ef /nix/var/nix/profiles/system"]
        );
        let (h, lines) = health("/nix/store/d1-darwin-system", GEN);
        assert_eq!(
            h,
            Health::Unhealthy(format!(
                "activation didn't finish: /run/current-system is /nix/store/d1-darwin-system, \
                 the system profile is {GEN}"
            ))
        );
        assert_eq!(
            lines,
            [
                "test /run/current-system -ef /nix/var/nix/profiles/system",
                "readlink /run/current-system",
                "readlink /nix/var/nix/profiles/system",
                "readlink /nix/var/nix/profiles/system-2-link",
            ]
        );
        assert!(
            matches!(health("", GEN).0, Health::Unhealthy(why) if why.contains("doesn't resolve"))
        );
        assert!(
            matches!(health(GEN, "").0, Health::Unhealthy(why) if why.contains("profiles/system"))
        );

        // `test` failing to run is an error, not an unfinished activation.
        let broken = Fake::new(|_| exit(2, "test: unknown operator -ef"));
        assert!(matches!(
            Darwin::new(&broken, Duration::from_secs(1)).verify(&darwin),
            Err(ActivateError::Failed { code: Some(2), .. })
        ));
    }

    #[test]
    fn home_manager_runs_activate_and_reads_current_home() {
        let fake = Fake::new(|argv| match argv[0].as_str() {
            "printenv" => ok("/home/vg\n"),
            "readlink" => ok("/nix/store/h-home-manager-generation\n"),
            _ => ok(""),
        });
        let hm = HomeManager::new(&fake, Duration::from_secs(1));
        let u = unit(r#"{"id":"home","kind":"home-manager","user":"vg"}"#);
        let cur = hm.current(&u).unwrap().unwrap();
        hm.activate(&u, &StorePath::new("/nix/store/h2-hm").unwrap())
            .unwrap();
        assert_eq!(cur.as_str(), "/nix/store/h-home-manager-generation");
        assert_eq!(
            fake.lines(),
            [
                "printenv HOME",
                "readlink /home/vg/.local/state/home-manager/gcroots/current-home",
                "/nix/store/h2-hm/activate",
            ]
        );
    }
}
