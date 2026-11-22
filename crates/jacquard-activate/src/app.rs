//! The `app` activator (DESIGN.md §9, §10.1, §11.2) and app ingress (§7, §15).
//!
//! An app unit is one store path rendered by `nix/renderers` (`units/`,
//! `secrets/*.age`, `meta.json`), kept as the Nix profile
//! `/nix/var/nix/profiles/jacquard/apps/<app>`. Activating it:
//!
//! 1. decrypts its secrets with the machine's SSH host key into
//!    `/run/jacquard/secrets/<app>/` (dir 0700, files 0400, root; units read
//!    them with `LoadCredential=`, so only the app's dynamic user sees them);
//! 2. sets the profile (`nix-env --set`; rollback: `--rollback`), with the
//!    target's `nix-env` ([`crate::NIX_ENVS`]);
//! 3. stops units the previous generation had and this one doesn't;
//! 4. relinks units through the app host (`jacquard-apphost.service`) and
//!    reloads systemd;
//! 5. (re)starts the app's units;
//! 6. reconciles ingress ([`Ingress`]).
//!
//! `verify` runs the probes rendered into `meta.json`, retrying until a
//! deadline, then checks every unit is active.
//!
//! tend: Jacquard / Libraries / Activation / App activator

use std::fmt;
use std::thread;
use std::time::{Duration, Instant};

use jacquard_plan::Unit;
use serde::Deserialize;

use crate::backends::{argv, nix_env, resolve, run_steps, step};
use crate::exec::Executor;
use crate::{ActivateError, ActivationReport, Activator, Health, StorePath};

/// One Nix profile per app lives here.
pub const APPS_PROFILE_DIR: &str = "/nix/var/nix/profiles/jacquard/apps";
/// Decrypted secrets (tmpfs).
pub const SECRETS_DIR: &str = "/run/jacquard/secrets";
/// The machine's SSH host key: the age identity secrets are encrypted to.
pub const HOST_KEY: &str = "/etc/ssh/ssh_host_ed25519_key";
/// The layer's app host, which links units into `/run/systemd/system`.
pub const APPHOST: &str = "jacquard-apphost.service";
/// How long health probes may take to pass after a (re)start, when the
/// app's `meta.json` doesn't say (its manifest's `health.grace`).
pub const HEALTH_TIMEOUT: Duration = Duration::from_secs(60);

/// `meta.json` of a rendered app (the fields the activator reads).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    /// The app (placement key).
    pub app: String,
    /// Unit files under `units/`.
    #[serde(default)]
    pub units: Vec<String>,
    /// Units to (re)start, in order.
    #[serde(default)]
    pub start: Vec<String>,
    /// Encrypted secrets to decrypt.
    #[serde(default)]
    pub secrets: Vec<Secret>,
    /// The `age` binary (in the app's closure) when there are secrets.
    #[serde(default)]
    pub age: Option<String>,
    /// Health probes, as argv.
    #[serde(default)]
    pub probes: Vec<Vec<String>>,
    /// Seconds the probes may take to pass after a start.
    #[serde(default)]
    pub health_grace: Option<u64>,
    /// The same after the app's first start on this machine.
    #[serde(default)]
    pub health_first_grace: Option<u64>,
    /// Desired ingress.
    #[serde(default)]
    pub ingress: Vec<IngressRoute>,
}

/// One secret of an app.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Secret {
    /// The need's name: the decrypted file's name.
    pub name: String,
    /// The `.age` file, relative to the app's store path.
    pub file: String,
}

/// One route the machine's ingress serves (DESIGN.md §7).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngressRoute {
    /// The manifest's route name.
    pub route: String,
    /// Tailscale Service, e.g. `svc:alfred` (one hostname per app).
    #[serde(default)]
    pub service: Option<String>,
    /// Path fallback on the machine's own name, e.g. `/alfred`.
    #[serde(default)]
    pub path: Option<String>,
    /// Where to proxy, e.g. `http://127.0.0.1:41003`.
    pub target: String,
}

/// Names that reach paths, unit names and argv: no separators or options.
fn safe_name(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['-', '.'])
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
}

impl Meta {
    /// Parse and sanity-check `meta.json`.
    pub fn parse(json: &str) -> Result<Self, ActivateError> {
        let meta: Self =
            serde_json::from_str(json).map_err(|e| ActivateError::Meta(e.to_string()))?;
        let names = std::iter::once(meta.app.as_str())
            .chain(meta.units.iter().map(String::as_str))
            .chain(meta.start.iter().map(String::as_str))
            .chain(meta.secrets.iter().map(|s| s.name.as_str()));
        for name in names {
            if !safe_name(name) {
                return Err(ActivateError::Meta(format!("unsafe name {name:?}")));
            }
        }
        if let Some(bad) = meta
            .secrets
            .iter()
            .find(|s| s.file.starts_with('/') || s.file.split('/').any(|p| !safe_name(p)))
        {
            return Err(ActivateError::Meta(format!(
                "unsafe secret file {:?}",
                bad.file
            )));
        }
        if !meta.secrets.is_empty() && meta.age.as_deref().is_none_or(str::is_empty) {
            return Err(ActivateError::Meta(
                "secrets without an `age` binary".into(),
            ));
        }
        Ok(meta)
    }
}

/// Reconciles a machine's ingress (DESIGN.md §15): remove what the previous
/// generation served and this one doesn't, then serve every desired route.
pub trait Ingress: fmt::Debug {
    /// Apply the change. Adding is idempotent.
    fn reconcile(&self, remove: &[IngressRoute], add: &[IngressRoute])
    -> Result<(), ActivateError>;
}

/// [`Ingress`] through the `tailscale serve` CLI (argv only): Tailscale
/// Services for `service` routes, paths on the machine's name otherwise.
#[derive(Debug, Clone, Copy)]
pub struct TailscaleServe<'a> {
    exec: &'a dyn Executor,
    timeout: Duration,
}

impl<'a> TailscaleServe<'a> {
    /// Commands run through `exec`.
    pub fn new(exec: &'a dyn Executor, timeout: Duration) -> Self {
        Self { exec, timeout }
    }

    fn base(r: &IngressRoute) -> Vec<String> {
        let mut v = argv(&["tailscale", "serve"]);
        if let Some(svc) = &r.service {
            v.push(format!("--service={svc}"));
        }
        v.push("--https=443".into());
        if let Some(path) = &r.path {
            v.push(format!("--set-path={path}"));
        }
        v
    }

    /// `tailscale serve --bg [--service=svc:x] --https=443 [--set-path=/x] <target>`.
    pub fn up_command(r: &IngressRoute) -> Vec<String> {
        let mut v = Self::base(r);
        v.insert(2, "--bg".into());
        v.push(r.target.clone());
        v
    }

    /// The same selector, `off`.
    pub fn down_command(r: &IngressRoute) -> Vec<String> {
        let mut v = Self::base(r);
        v.push("off".into());
        v
    }
}

impl Ingress for TailscaleServe<'_> {
    fn reconcile(
        &self,
        remove: &[IngressRoute],
        add: &[IngressRoute],
    ) -> Result<(), ActivateError> {
        // Removing a route that is already gone fails harmlessly.
        for r in remove {
            let _ = self.exec.run(&Self::down_command(r), self.timeout)?;
        }
        for r in add {
            step(self.exec, self.timeout, &Self::up_command(r))?;
        }
        Ok(())
    }
}

/// How [`App::apply`] moves the profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Profile<'p> {
    /// `nix-env --set <path>`: a new generation.
    Set(&'p StorePath),
    /// Already moved (`nix-env --rollback`).
    Moved,
}

/// The `app` activator. Runs as root; the app's units drop to its dynamic
/// user.
#[derive(Debug)]
pub struct App<'a> {
    exec: &'a dyn Executor,
    timeout: Duration,
    ingress: Box<dyn Ingress + 'a>,
    /// Overrides the app's own grace (tests).
    health_timeout: Option<Duration>,
    probe_interval: Duration,
}

impl<'a> App<'a> {
    /// Commands run through `exec`; ingress through `tailscale serve`.
    pub fn new(exec: &'a dyn Executor, timeout: Duration) -> Self {
        Self {
            exec,
            timeout,
            ingress: Box::new(TailscaleServe::new(exec, timeout)),
            health_timeout: None,
            probe_interval: Duration::from_secs(1),
        }
    }

    /// Use another ingress (tests, machines without tailscaled).
    pub fn with_ingress(mut self, ingress: Box<dyn Ingress + 'a>) -> Self {
        self.ingress = ingress;
        self
    }

    /// How long probes may take (instead of the app's own grace), and how
    /// often they are retried.
    pub fn with_health_timeout(mut self, timeout: Duration, interval: Duration) -> Self {
        self.health_timeout = Some(timeout);
        self.probe_interval = interval;
        self
    }

    /// How long `app`'s probes may take: its `healthFirstGrace` when the
    /// profile has a single generation (the first start on this machine),
    /// else its `healthGrace` ([`HEALTH_TIMEOUT`] when neither is set).
    fn grace(&self, app: &str, meta: &Meta) -> Result<Duration, ActivateError> {
        if let Some(t) = self.health_timeout {
            return Ok(t);
        }
        let grace = meta.health_grace.map(Duration::from_secs);
        let first = meta.health_first_grace.map(Duration::from_secs);
        let Some(first) = first.filter(|f| Some(*f) != grace) else {
            return Ok(grace.unwrap_or(HEALTH_TIMEOUT));
        };
        let nix_env = nix_env(self.exec, self.timeout)?;
        let out = self.exec.run(
            &argv(&[&nix_env, "-p", &Self::profile(app), "--list-generations"]),
            self.timeout,
        )?;
        let generations = out.stdout.lines().filter(|l| !l.trim().is_empty()).count();
        Ok(if out.success() && generations <= 1 {
            first
        } else {
            grace.unwrap_or(HEALTH_TIMEOUT)
        })
    }

    /// The app's name from its unit id (`app:<name>`).
    pub fn name(unit: &Unit) -> Result<&str, ActivateError> {
        unit.id
            .strip_prefix("app:")
            .filter(|n| safe_name(n) && !n.contains('.'))
            .ok_or_else(|| ActivateError::Meta(format!("not an app unit id: {:?}", unit.id)))
    }

    /// `/nix/var/nix/profiles/jacquard/apps/<app>`.
    pub fn profile(app: &str) -> String {
        format!("{APPS_PROFILE_DIR}/{app}")
    }

    fn meta(&self, path: &StorePath) -> Result<Meta, ActivateError> {
        let out = step(
            self.exec,
            self.timeout,
            &argv(&["cat", &path.join("meta.json")]),
        )?;
        Meta::parse(&out.stdout)
    }

    /// The commands of an activation, in order; ingress is reconciled
    /// after them ([`App::apply`]). `set_profile`: the target's `nix-env`
    /// ([`crate::NIX_ENVS`]) to set the profile with, or `None` when it
    /// has already moved.
    pub fn activate_commands(
        app: &str,
        path: &StorePath,
        new: &Meta,
        old: Option<&Meta>,
        set_profile: Option<&str>,
    ) -> Vec<Vec<String>> {
        let dir = format!("{SECRETS_DIR}/{app}");
        let profile = Self::profile(app);
        let mut cmds = vec![argv(&["rm", "-rf", &dir])];
        if !new.secrets.is_empty() {
            let age = new.age.clone().unwrap_or_default();
            cmds.push(argv(&["install", "-d", "-m", "0700", &dir]));
            for s in &new.secrets {
                let out = format!("{dir}/{}", s.name);
                cmds.push(argv(&[
                    &age,
                    "--decrypt",
                    "-i",
                    HOST_KEY,
                    "-o",
                    &out,
                    &path.join(&s.file),
                ]));
                cmds.push(argv(&["chmod", "0400", &out]));
            }
        }
        if let Some(nix_env) = set_profile {
            cmds.push(argv(&["mkdir", "-p", APPS_PROFILE_DIR]));
            cmds.push(argv(&[nix_env, "-p", &profile, "--set", path.as_str()]));
        }
        let gone: Vec<&String> = old
            .map(|o| o.start.iter().filter(|u| !new.start.contains(u)).collect())
            .unwrap_or_default();
        if !gone.is_empty() {
            let mut stop = argv(&["systemctl", "stop"]);
            stop.extend(gone.into_iter().cloned());
            cmds.push(stop);
        }
        cmds.push(argv(&["systemctl", "restart", APPHOST]));
        cmds.push(argv(&["systemctl", "daemon-reload"]));
        if !new.start.is_empty() {
            let mut restart = argv(&["systemctl", "restart"]);
            restart.extend(new.start.iter().cloned());
            cmds.push(restart);
        }
        cmds
    }

    /// Make `path` active, coming from `previous`.
    fn apply(
        &self,
        unit: &Unit,
        path: &StorePath,
        previous: Option<&StorePath>,
        profile: Profile<'_>,
    ) -> Result<ActivationReport, ActivateError> {
        let app = Self::name(unit)?;
        let new = self.meta(path)?;
        // A broken previous generation must not block replacing it.
        let old = previous.and_then(|p| self.meta(p).ok());
        let nix_env = match profile {
            Profile::Set(_) => Some(nix_env(self.exec, self.timeout)?),
            Profile::Moved => None,
        };
        let cmds = Self::activate_commands(app, path, &new, old.as_ref(), nix_env.as_deref());
        let report = run_steps(self.exec, self.timeout, path, &cmds)?;
        let old_ingress = old.map(|o| o.ingress).unwrap_or_default();
        let remove: Vec<IngressRoute> = old_ingress
            .into_iter()
            .filter(|r| !new.ingress.contains(r))
            .collect();
        self.ingress.reconcile(&remove, &new.ingress)?;
        Ok(report)
    }

    /// Go back to the profile's previous generation (`nix-env --rollback`),
    /// whatever it is, and reconcile to it.
    pub fn rollback_generation(&self, unit: &Unit) -> Result<ActivationReport, ActivateError> {
        let app = Self::name(unit)?;
        let previous = self.current(unit)?;
        let nix_env = nix_env(self.exec, self.timeout)?;
        step(
            self.exec,
            self.timeout,
            &argv(&[&nix_env, "-p", &Self::profile(app), "--rollback"]),
        )?;
        let now = self
            .current(unit)?
            .ok_or_else(|| ActivateError::NoCurrent(unit.id.clone()))?;
        self.apply(unit, &now, previous.as_ref(), Profile::Moved)
    }

    fn probe(&self, cmd: &[String], grace: Duration) -> Result<Option<String>, ActivateError> {
        let deadline = Instant::now() + grace;
        loop {
            let out = self.exec.run(cmd, self.timeout)?;
            if out.success() {
                return Ok(None);
            }
            if Instant::now() >= deadline {
                return Ok(Some(format!(
                    "probe `{}` failed: {}",
                    cmd.join(" "),
                    // The probe's own message (ssh may add lines before it).
                    out.stderr.trim().lines().last().unwrap_or("")
                )));
            }
            thread::sleep(self.probe_interval);
        }
    }
}

impl Activator for App<'_> {
    fn current(&self, unit: &Unit) -> Result<Option<StorePath>, ActivateError> {
        resolve(self.exec, self.timeout, &Self::profile(Self::name(unit)?))
    }

    fn activate(&self, unit: &Unit, path: &StorePath) -> Result<ActivationReport, ActivateError> {
        let previous = self.current(unit)?;
        self.apply(unit, path, previous.as_ref(), Profile::Set(path))
    }

    /// Back to `to`: the profile's previous generation when that is `to`
    /// (the usual case), else a new generation of `to`.
    fn rollback(&self, unit: &Unit, to: &StorePath) -> Result<ActivationReport, ActivateError> {
        let app = Self::name(unit)?;
        let previous = self.current(unit)?;
        let profile = Self::profile(app);
        let nix_env = nix_env(self.exec, self.timeout)?;
        let back = self.exec.run(
            &argv(&[&nix_env, "-p", &profile, "--rollback"]),
            self.timeout,
        )?;
        if back.success() && self.current(unit)?.as_ref() == Some(to) {
            return self.apply(unit, to, previous.as_ref(), Profile::Moved);
        }
        self.apply(unit, to, previous.as_ref(), Profile::Set(to))
    }

    fn verify(&self, unit: &Unit) -> Result<Health, ActivateError> {
        let Some(path) = self.current(unit)? else {
            return Ok(Health::Unhealthy(format!("{} is not installed", unit.id)));
        };
        let meta = self.meta(&path)?;
        let grace = if meta.probes.is_empty() {
            Duration::ZERO
        } else {
            self.grace(Self::name(unit)?, &meta)?
        };
        for probe in &meta.probes {
            if let Some(why) = self.probe(probe, grace)? {
                return Ok(Health::Unhealthy(why));
            }
        }
        let mut inactive = Vec::new();
        for u in &meta.start {
            let out = self
                .exec
                .run(&argv(&["systemctl", "is-active", u]), self.timeout)?;
            if !out.success() {
                inactive.push(format!("{u} ({})", out.stdout.trim()));
            }
        }
        Ok(if inactive.is_empty() {
            Health::Healthy
        } else {
            Health::Unhealthy(format!("not active: {}", inactive.join(", ")))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::fake::{Fake, SSH_WARNING, exit, ok};

    /// The app's profile.
    const P: &str = "/nix/var/nix/profiles/jacquard/apps/hello";
    const V1: &str = "/nix/store/v1-jacquard-app-hello";
    const V2: &str = "/nix/store/v2-jacquard-app-hello";
    const AGE: &str = "/nix/store/a-age/bin/age";

    fn unit() -> Unit {
        serde_json::from_str(r#"{"id":"app:hello","kind":"app","runtime":"native"}"#).unwrap()
    }

    fn meta(start: &[&str], ingress: &str) -> String {
        serde_json::json!({
            "schema": 1, "app": "hello", "machine": "demo", "init": "systemd",
            "units": start, "start": start,
            "secrets": [ { "name": "greeting", "file": "secrets/greeting.age" } ],
            "age": AGE,
            "health": [ { "http": "http://127.0.0.1:41000/healthz" } ],
            "probes": [ [ "/nix/store/c-curl/bin/curl", "-fsS", "http://127.0.0.1:41000/healthz" ] ],
            "routes": [],
            "ingress": [ { "route": "web", "service": ingress, "target": "http://127.0.0.1:41000" } ]
        })
        .to_string()
    }

    /// A machine whose profile points at `current` and whose store holds
    /// V1 (one unit, svc:old) and V2 (two units, svc:hello).
    fn machine(current: &'static str) -> Fake {
        let profile = RefCell::new(current.to_owned());
        Fake::new(move |a| {
            let a: Vec<&str> = a.iter().map(String::as_str).collect();
            match a.as_slice() {
                ["readlink", _] => ok(&format!("{}\n", profile.borrow())),
                ["cat", p] if p.starts_with(V1) => {
                    ok(&meta(&["jacquard-app-hello-old.service"], "svc:old"))
                }
                ["cat", p] if p.starts_with(V2) => ok(&meta(
                    &[
                        "jacquard-app-hello-web.service",
                        "jacquard-app-hello-tick.timer",
                    ],
                    "svc:hello",
                )),
                [n, _, _, "--set", p] if n.ends_with("/nix-env") => {
                    *profile.borrow_mut() = (*p).to_owned();
                    ok("")
                }
                [n, _, _, "--rollback"] if n.ends_with("/nix-env") => {
                    *profile.borrow_mut() = V1.to_owned();
                    ok("")
                }
                _ => ok(""),
            }
        })
    }

    fn app(exec: &Fake) -> App<'_> {
        App::new(exec, Duration::from_secs(1)).with_health_timeout(Duration::ZERO, Duration::ZERO)
    }

    #[test]
    fn activate_decrypts_sets_profile_relinks_restarts_and_reconciles() {
        let fake = machine(V1);
        let report = app(&fake)
            .activate(&unit(), &StorePath::new(V2).unwrap())
            .unwrap();
        assert_eq!(report.path.as_str(), V2);
        let p = "/nix/var/nix/profiles/jacquard/apps/hello";
        assert_eq!(
            fake.lines(),
            [
                format!("readlink {p}"),
                format!("cat {V2}/meta.json"),
                format!("cat {V1}/meta.json"),
                "test -x /run/current-system/sw/bin/nix-env".into(),
                "rm -rf /run/jacquard/secrets/hello".into(),
                "install -d -m 0700 /run/jacquard/secrets/hello".into(),
                format!(
                    "{AGE} --decrypt -i /etc/ssh/ssh_host_ed25519_key -o /run/jacquard/secrets/hello/greeting {V2}/secrets/greeting.age"
                ),
                "chmod 0400 /run/jacquard/secrets/hello/greeting".into(),
                "mkdir -p /nix/var/nix/profiles/jacquard/apps".into(),
                format!("/run/current-system/sw/bin/nix-env -p {p} --set {V2}"),
                "systemctl stop jacquard-app-hello-old.service".into(),
                "systemctl restart jacquard-apphost.service".into(),
                "systemctl daemon-reload".into(),
                "systemctl restart jacquard-app-hello-web.service jacquard-app-hello-tick.timer"
                    .into(),
                "tailscale serve --service=svc:old --https=443 off".into(),
                "tailscale serve --bg --service=svc:hello --https=443 http://127.0.0.1:41000"
                    .into(),
            ]
        );
    }

    #[test]
    fn first_activation_has_nothing_to_stop() {
        // No profile yet: readlink and `test -e` exit 1, with ssh's warning
        // on stderr as over a real connection (app-deploy's first deploy).
        let fake = Fake::new(|a| match a[0].as_str() {
            "readlink" => exit(1, SSH_WARNING),
            "test" if a[1] == "-e" => exit(1, SSH_WARNING),
            "cat" => ok(&meta(&["jacquard-app-hello-web.service"], "svc:hello")),
            _ => ok(""),
        });
        app(&fake)
            .activate(&unit(), &StorePath::new(V2).unwrap())
            .unwrap();
        let lines = fake.lines();
        assert_eq!(
            lines[..2],
            [format!("readlink {P}"), format!("test -e {P}")]
        );
        assert!(lines.contains(&format!(
            "/run/current-system/sw/bin/nix-env -p {P} --set {V2}"
        )));
        assert!(!lines.iter().any(|l| l.contains("systemctl stop")));
        assert!(!lines.iter().any(|l| l.ends_with(" off")));
        assert_eq!(lines.iter().filter(|l| l.starts_with("cat ")).count(), 1);
    }

    #[test]
    fn rollback_uses_the_previous_generation() {
        let fake = machine(V2);
        app(&fake)
            .rollback(&unit(), &StorePath::new(V1).unwrap())
            .unwrap();
        let lines = fake.lines();
        assert!(lines.contains(&format!(
            "/run/current-system/sw/bin/nix-env -p {P} --rollback"
        )));
        // The previous generation was V1: no new generation is made.
        assert!(!lines.iter().any(|l| l.contains("--set")));
        assert!(lines.contains(&format!(
            "{AGE} --decrypt -i /etc/ssh/ssh_host_ed25519_key -o /run/jacquard/secrets/hello/greeting {V1}/secrets/greeting.age"
        )));
        // V2's units that V1 lacks are stopped; V1's are restarted.
        assert!(lines.contains(
            &"systemctl stop jacquard-app-hello-web.service jacquard-app-hello-tick.timer".into()
        ));
        assert!(lines.contains(&"systemctl restart jacquard-app-hello-old.service".into()));
        assert!(lines.contains(&"tailscale serve --service=svc:hello --https=443 off".into()));
    }

    #[test]
    fn rollback_to_another_path_sets_it() {
        // --rollback lands on V1, but the target is V2: set it explicitly.
        let fake = machine(V2);
        app(&fake)
            .rollback(&unit(), &StorePath::new(V2).unwrap())
            .unwrap();
        assert!(fake.lines().contains(&format!(
            "/run/current-system/sw/bin/nix-env -p {P} --set {V2}"
        )));
    }

    #[test]
    fn rollback_generation_reconciles_to_whatever_is_previous() {
        let fake = machine(V2);
        let report = app(&fake).rollback_generation(&unit()).unwrap();
        assert_eq!(report.path.as_str(), V1);
        assert!(!fake.lines().iter().any(|l| l.contains("--set")));
    }

    #[test]
    fn verify_runs_probes_then_checks_units() {
        let fake = machine(V2);
        assert_eq!(app(&fake).verify(&unit()).unwrap(), Health::Healthy);
        assert_eq!(
            fake.lines()[2..],
            [
                "/nix/store/c-curl/bin/curl -fsS http://127.0.0.1:41000/healthz",
                "systemctl is-active jacquard-app-hello-web.service",
                "systemctl is-active jacquard-app-hello-tick.timer",
            ]
        );

        let failing = Fake::new(|a| match a[0].as_str() {
            "readlink" => ok(&format!("{V2}\n")),
            "cat" => ok(&meta(&["u.service"], "svc:hello")),
            p if p.ends_with("curl") => exit(22, "curl: (22) 404"),
            _ => ok(""),
        });
        let health = app(&failing).verify(&unit()).unwrap();
        assert!(
            matches!(&health, Health::Unhealthy(w) if w.contains("404")),
            "{health:?}"
        );
    }

    #[test]
    fn the_first_start_gets_the_first_grace() {
        let with = |grace: Option<u64>, first: Option<u64>| Meta {
            app: "hello".into(),
            probes: vec![vec!["/bin/true".into()]],
            health_grace: grace,
            health_first_grace: first,
            ..Meta::default()
        };
        let generations = |n: usize| {
            Fake::new(move |a| match a[0].as_str() {
                n_ if n_.ends_with("/nix-env") => ok(&"   1   2026-10-23 10:00:00\n".repeat(n)),
                _ => ok(""),
            })
        };
        let secs = Duration::from_secs;
        // One generation: the first start on this machine.
        let fake = generations(1);
        let a = App::new(&fake, secs(5));
        assert_eq!(
            a.grace("hello", &with(Some(120), Some(3600))).unwrap(),
            secs(3600)
        );
        assert_eq!(
            fake.lines()[1],
            format!("/run/current-system/sw/bin/nix-env -p {P} --list-generations")
        );
        // Later starts get the ordinary grace.
        let fake = generations(3);
        let a = App::new(&fake, secs(5));
        assert_eq!(
            a.grace("hello", &with(Some(120), Some(3600))).unwrap(),
            secs(120)
        );
        // Without a separate first grace the profile isn't asked; without
        // either, the default.
        let fake = generations(1);
        let a = App::new(&fake, secs(5));
        assert_eq!(
            a.grace("hello", &with(Some(120), Some(120))).unwrap(),
            secs(120)
        );
        assert_eq!(a.grace("hello", &with(None, None)).unwrap(), HEALTH_TIMEOUT);
        assert!(fake.lines().is_empty());
        // meta.json carries them as camelCase.
        let m = Meta::parse(r#"{"app":"x","healthGrace":30,"healthFirstGrace":900}"#).unwrap();
        assert_eq!(
            (m.health_grace, m.health_first_grace),
            (Some(30), Some(900))
        );
    }

    #[test]
    fn failed_decrypt_stops_before_touching_the_profile() {
        let fake = Fake::new(|a| match a[0].as_str() {
            "readlink" => exit(1, ""),
            "test" if a[1] == "-e" => exit(1, ""),
            "cat" => ok(&meta(&["u.service"], "svc:hello")),
            p if p == AGE => exit(1, "age: no identity matched any of the recipients"),
            _ => ok(""),
        });
        let err = app(&fake)
            .activate(&unit(), &StorePath::new(V2).unwrap())
            .unwrap_err();
        assert!(err.to_string().contains("no identity matched"), "{err}");
        assert!(!fake.lines().iter().any(|l| l.contains("nix-env -p")));
    }

    #[test]
    fn meta_is_checked() {
        assert!(Meta::parse(&meta(&["ok.service"], "svc:x")).is_ok());
        for bad in [
            r#"{"app":"../x"}"#,
            r#"{"app":"x","start":["-H evil"]}"#,
            r#"{"app":"x","secrets":[{"name":"s","file":"/etc/shadow"}],"age":"/a"}"#,
            r#"{"app":"x","secrets":[{"name":"s","file":"../../x"}],"age":"/a"}"#,
            r#"{"app":"x","secrets":[{"name":"s","file":"secrets/s.age"}]}"#,
            "not json",
        ] {
            assert!(Meta::parse(bad).is_err(), "{bad}");
        }
        assert!(App::name(&unit()).is_ok());
        let bad: Unit =
            serde_json::from_str(r#"{"id":"app:../x","kind":"app","runtime":"native"}"#).unwrap();
        assert!(App::name(&bad).is_err());
    }

    #[test]
    fn tailscale_serve_commands() {
        let svc = IngressRoute {
            route: "web".into(),
            service: Some("svc:alfred".into()),
            path: None,
            target: "http://127.0.0.1:41003".into(),
        };
        let path = IngressRoute {
            route: "web".into(),
            service: None,
            path: Some("/alfred".into()),
            target: "http://127.0.0.1:41003".into(),
        };
        assert_eq!(
            TailscaleServe::up_command(&svc).join(" "),
            "tailscale serve --bg --service=svc:alfred --https=443 http://127.0.0.1:41003"
        );
        assert_eq!(
            TailscaleServe::down_command(&svc).join(" "),
            "tailscale serve --service=svc:alfred --https=443 off"
        );
        assert_eq!(
            TailscaleServe::up_command(&path).join(" "),
            "tailscale serve --bg --https=443 --set-path=/alfred http://127.0.0.1:41003"
        );
        assert_eq!(
            TailscaleServe::down_command(&path).join(" "),
            "tailscale serve --https=443 --set-path=/alfred off"
        );
    }

    #[test]
    fn a_fake_ingress_replaces_tailscale() {
        #[derive(Debug, Default)]
        struct Recorder(RefCell<Vec<(usize, usize)>>);
        impl Ingress for &Recorder {
            fn reconcile(
                &self,
                remove: &[IngressRoute],
                add: &[IngressRoute],
            ) -> Result<(), ActivateError> {
                self.0.borrow_mut().push((remove.len(), add.len()));
                Ok(())
            }
        }
        let rec = Recorder::default();
        let fake = machine(V1);
        App::new(&fake, Duration::from_secs(1))
            .with_ingress(Box::new(&rec))
            .activate(&unit(), &StorePath::new(V2).unwrap())
            .unwrap();
        assert_eq!(*rec.0.borrow(), [(1, 1)]);
        assert!(!fake.lines().iter().any(|l| l.starts_with("tailscale")));
    }
}
