//! `jacquard deploy <machine> --push`: build locally, copy the closure over
//! SSH, activate with the connectivity guard (DESIGN.md §13.8).
//!
//! 1. Evaluate the machine's plan entry, layered (§10.2).
//! 2. `nix build` each activatable unit.
//! 3. `nix copy --to ssh-ng://<dest>`.
//! 4. Activate remotely: `system` and standalone `home-manager` units
//!    behind the connectivity guard (§13.6: a systemd, user-systemd or
//!    launchd timer), then platform health with the guard still armed,
//!    rolling back on failure (policy `rollback = on-failure`); `agent`
//!    units (profile + restart); `app` units, then their health probes,
//!    rolling back on failure. A guard window too short to confirm
//!    anything is refused before building, a short one warned about
//!    ([`guard::check_window`]); a guard an earlier deploy left on the
//!    target refuses the guarded unit before it is armed
//!    ([`guard::leftover`]).
//! 5. Print a summary. Exit 0 only if every unit is active.
//!
//! `--unit app:<name> --rollback` reactivates an app's previous generation.
//!
//! tend: Jacquard / CLI / deploy

use std::fmt::Write as _;
use std::process::ExitCode;
use std::time::Duration;

use jacquard_activate::guard::{self, Guard, GuardKind, GuardOptions, HEALTH_SETTLE, Outcome};
use jacquard_activate::{
    ActivateError, Activator, AgentUnit, App, Darwin, Executor, Health, HomeManager, NIX_ENVS,
    Nixos, Ssh, StorePath, activator_for,
};
use jacquard_nix::{Deployments, MachineSource, Nix};
use jacquard_plan::{Machine, Platform, Policy, RollbackPolicy, Runtime, Unit, UnitSpec};

use super::Result;
use crate::lib_flake;

/// Arguments for `jacquard deploy`.
#[derive(Debug, clap::Args)]
pub(crate) struct DeployArgs {
    /// Machine to deploy, as named in the machine source.
    pub(crate) machine: String,

    /// Build here and push over SSH (the only mode until agents, M2).
    #[arg(long)]
    pub(crate) push: bool,

    /// Machine source flake, e.g. `github:vaibhav-gopal/dotfiles?dir=nix`.
    #[arg(
        long,
        value_name = "FLAKEREF",
        required_unless_present_any = ["store_path", "rollback"]
    )]
    pub(crate) machines: Option<String>,

    /// Deployments repo flake: also deploy the machine's `app:<name>` units.
    #[arg(long, value_name = "FLAKEREF", conflicts_with = "store_path")]
    pub(crate) deployments: Option<String>,

    /// Deploy only this unit (`system`, `home[:<user>]`, `app:<name>`).
    #[arg(long, value_name = "UNIT")]
    pub(crate) unit: Option<String>,

    /// Roll `--unit app:<name>` back to its previous generation (no build).
    #[arg(long, requires = "unit", conflicts_with_all = ["store_path", "machines", "deployments"])]
    pub(crate) rollback: bool,

    /// SSH destination `[user@]host` [default: `root@<address>`, or
    /// `<user>@<address>` for home-manager units].
    #[arg(long, value_name = "DEST")]
    pub(crate) target: Option<String>,

    /// Deploy this prebuilt closure instead of evaluating and building:
    /// the machine's NixOS `system` unit, or `--unit app:<name>` (bootstrap,
    /// recovery, tests).
    #[arg(long, value_name = "PATH", conflicts_with = "machines")]
    pub(crate) store_path: Option<String>,

    /// Evaluate and print what would run; don't build, copy or activate.
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Connectivity-guard window in seconds [default: the machine's
    /// `policy.connectivityTimeout`]. It must cover the switch itself.
    #[arg(long, value_name = "SECS")]
    pub(crate) guard_timeout: Option<u64>,

    /// Timeout for each `nix` call and activation step, in seconds.
    #[arg(long, default_value_t = 1800, value_name = "SECS")]
    pub(crate) timeout: u64,

    /// Jacquard flake providing the Nix library and layer [default: the
    /// one this binary was built from].
    #[arg(long, env = "JACQUARD_FLAKE", value_name = "FLAKEREF")]
    pub(crate) jacquard_flake: Option<String>,
}

/// One unit to deploy and where its closure comes from.
#[derive(Debug)]
struct Job {
    unit: Unit,
    source: Source,
    dest: String,
    /// The target runs macOS (picks the guard backend).
    darwin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    /// Build this derivation.
    Drv(String),
    /// Already built (`--store-path`).
    Built(StorePath),
}

/// Placeholders for paths a dry run doesn't know.
const OUT: &str = "/nix/store/OUT";
const CURRENT: &str = "/nix/store/CURRENT";

pub(crate) fn run(args: &DeployArgs) -> Result<ExitCode> {
    if !args.push {
        return Err(
            "pass --push (pull deploys go through `jacquard controller` and the agents)".into(),
        );
    }
    if cfg!(windows) {
        return Err(
            "`jacquard deploy` needs Nix, which doesn't run natively on Windows. \
             Run it inside WSL (e.g. NixOS-WSL) or on a Linux/macOS machine."
                .into(),
        );
    }
    if args.rollback {
        return rollback_app(args);
    }
    let nix = Nix::default().with_timeout(Duration::from_secs(args.timeout));
    let (machine, source_ref) = resolve_machine(args, &nix)?;
    let jobs = jobs(args, &machine)?;
    let window = Duration::from_secs(
        args.guard_timeout
            .unwrap_or(machine.policy.connectivity_timeout),
    );

    println!(
        "jacquard deploy {} (push){}",
        args.machine,
        source_ref.map_or_else(String::new, |r| format!(" from {r}"))
    );
    if jobs.iter().any(|j| guard_kind(j).is_some())
        && let Some(warning) = guard::check_window(window, HEALTH_SETTLE)?
    {
        println!("  warning   {warning}");
    }
    if args.dry_run {
        for job in &jobs {
            print!("{}", dry_run(&nix, job, window)?);
        }
        return Ok(ExitCode::SUCCESS);
    }

    let mut all_ok = true;
    for job in &jobs {
        println!("  {} ({}) → {}", job.unit.id, job.unit.kind(), job.dest);
        let (ok, lines) = match deploy(&nix, job, &machine.policy, window, args.timeout) {
            Ok(r) => r,
            Err(e) => (false, vec![format!("error     {e}")]),
        };
        all_ok &= ok;
        for l in lines {
            println!("    {l}");
        }
    }
    Ok(if all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The machine's plan entry: evaluated (layered), or synthesised for a
/// prebuilt `--store-path`.
fn resolve_machine(args: &DeployArgs, nix: &Nix) -> Result<(Machine, Option<String>)> {
    if let Some(path) = &args.store_path {
        let path = StorePath::new(path.as_str())?;
        let unit = match args.unit.as_deref() {
            Some(id) if id.starts_with("app:") => app_unit(id, Some(path.to_string()))?,
            None | Some("system") => Unit {
                id: "system".into(),
                drv_path: None,
                attr: Some(path.to_string()),
                spec: UnitSpec::Nixos { layered: false },
            },
            Some(other) => {
                return Err(
                    format!("--store-path deploys `system` or `app:<name>`, not {other}").into(),
                );
            }
        };
        return Ok((
            Machine {
                platform: Platform::Nixos,
                system: String::new(),
                address: args.machine.clone(),
                units: vec![unit],
                policy: Policy::default(),
            },
            None,
        ));
    }
    let flakeref = args.machines.as_deref().ok_or("--machines is required")?;
    let lib_flake = args
        .jacquard_flake
        .clone()
        .or_else(lib_flake::default_lib_flake)
        .ok_or("can't locate Jacquard's Nix library; pass --jacquard-flake <FLAKEREF>")?;
    let (locked, mut machine) = MachineSource::new(nix.clone(), lib_flake.clone())
        .layered(true)
        .evaluate_machine(flakeref, &args.machine)
        .map_err(|e| format!("evaluating {}: {}", args.machine, e.detail()))?;
    if let Some(d) = &args.deployments {
        let (_, mut units) = Deployments::new(nix.clone())
            .machine_source(lib_flake, locked.clone())
            .units(d)
            .map_err(|e| format!("evaluating {d}: {}", e.detail()))?;
        machine
            .units
            .extend(units.shift_remove(&args.machine).unwrap_or_default());
    }
    Ok((machine, Some(locked)))
}

/// An `app:<name>` unit with no plan entry behind it (`--store-path`,
/// `--rollback`).
fn app_unit(id: &str, attr: Option<String>) -> Result<Unit> {
    let unit = Unit {
        id: id.to_owned(),
        drv_path: None,
        attr,
        spec: UnitSpec::App {
            runtime: Runtime::Native,
            health: Vec::new(),
            routes: Vec::new(),
        },
    };
    App::name(&unit)?;
    Ok(unit)
}

/// `--unit app:<name> --rollback`: the profile's previous generation.
fn rollback_app(args: &DeployArgs) -> Result<ExitCode> {
    let id = args
        .unit
        .as_deref()
        .ok_or("--rollback needs --unit app:<name>")?;
    if !id.starts_with("app:") {
        return Err("--rollback is for app units (`--unit app:<name>`)".into());
    }
    let unit = app_unit(id, None)?;
    let dest = args
        .target
        .clone()
        .unwrap_or_else(|| format!("root@{}", args.machine));
    let ssh = Ssh::new(dest.as_str())?;
    let app = App::new(&ssh, Duration::from_secs(args.timeout));
    println!("jacquard deploy {} --rollback", args.machine);
    println!("  {id} (app) → {dest}");
    let before = app.current(&unit)?;
    let report = app.rollback_generation(&unit)?;
    println!("    previous  {}", show(before.as_ref()));
    println!("    path      {}", report.path);
    Ok(match app.verify(&unit)? {
        Health::Healthy => {
            println!("    health    ok");
            ExitCode::SUCCESS
        }
        Health::Unhealthy(why) => {
            println!("    health    FAILED: {why}");
            ExitCode::FAILURE
        }
    })
}

fn jobs(args: &DeployArgs, machine: &Machine) -> Result<Vec<Job>> {
    let prebuilt = args.store_path.as_deref().map(StorePath::new).transpose()?;
    let mut jobs = Vec::new();
    for unit in &machine.units {
        let activatable = matches!(
            unit.spec,
            UnitSpec::Nixos { .. }
                | UnitSpec::Darwin {}
                | UnitSpec::HomeManager { .. }
                | UnitSpec::Agent {}
                | UnitSpec::App { .. }
        ) && !unit.is_embedded();
        let selected = args.unit.as_deref().is_none_or(|id| id == unit.id);
        if !activatable || !selected {
            continue;
        }
        let source = match (&prebuilt, &unit.drv_path) {
            (Some(p), _) => Source::Built(p.clone()),
            (None, Some(drv)) => Source::Drv(drv.clone()),
            (None, None) => continue,
        };
        let user = match &unit.spec {
            UnitSpec::HomeManager { user, .. } => user.as_deref(),
            _ => None,
        };
        let dest = args
            .target
            .clone()
            .unwrap_or_else(|| format!("{}@{}", user.unwrap_or("root"), machine.address));
        jobs.push(Job {
            unit: unit.clone(),
            source,
            dest,
            darwin: machine.platform == Platform::Darwin || machine.system.ends_with("-darwin"),
        });
    }
    if jobs.is_empty() {
        return Err(match &args.unit {
            Some(id) => format!("{} has no unit {id} to deploy", args.machine),
            None => format!("{} has no units to deploy", args.machine),
        }
        .into());
    }
    Ok(jobs)
}

fn guard_kind(job: &Job) -> Option<GuardKind> {
    GuardKind::for_unit(&job.unit, job.darwin)
}

/// Build, copy and activate one unit. Returns success and summary lines.
fn deploy(
    nix: &Nix,
    job: &Job,
    policy: &Policy,
    window: Duration,
    timeout: u64,
) -> Result<(bool, Vec<String>)> {
    let ssh = Ssh::new(job.dest.as_str())?;
    let path = match &job.source {
        Source::Built(p) => p.clone(),
        Source::Drv(drv) => {
            let outs = nix
                .build(&[&format!("{drv}^out")])
                .map_err(|e| format!("building {drv}: {}", e.detail()))?;
            let out = outs.first().ok_or("nix build printed no output path")?;
            StorePath::new(out.as_str())?
        }
    };
    let mut lines = vec![format!("path      {path}")];
    // Unsigned: the operator just built these and copies as root, whom the
    // target's store trusts (as deploy-rs does). Agents will use the
    // signed fleet cache instead (§16).
    nix.copy(&format!("ssh-ng://{}", ssh.dest()), &[path.as_str()], false)
        .map_err(|e| format!("copying to {}: {}", ssh.dest(), e.detail()))?;
    lines.push("copied    ok".into());

    let step_timeout = Duration::from_secs(timeout);
    let activator = activator_for(&job.unit, &ssh, step_timeout)?;
    if matches!(job.unit.spec, UnitSpec::App { .. }) {
        let ok = deploy_app(activator.as_ref(), &job.unit, &path, policy, &mut lines)?;
        return Ok((ok, lines));
    }
    let kind = guard_kind(job);
    // Nothing to roll back to (a first home-manager generation): no guard.
    let first = kind.is_some() && activator.current(&job.unit)?.is_none();
    let Some(kind) = kind.filter(|_| !first) else {
        let ok = deploy_unguarded(activator.as_ref(), &job.unit, &path, policy, &mut lines)?;
        return Ok((ok, lines));
    };

    refuse_leftover(&ssh, kind)?;
    let opts = GuardOptions {
        name: guard::new_name(),
        kind,
        window,
        retry: Duration::from_secs(2),
        settle: HEALTH_SETTLE,
        rollback_on_failure: policy.rollback == RollbackPolicy::OnFailure,
    };
    lines.push(format!(
        "guard     {} ({kind:?}), {}s window",
        opts.name,
        window.as_secs()
    ));
    // §13.6 step 5: an unhealthy generation is rolled back like a failed
    // one, by guarded_activate, with the guard still armed.
    let guarded = guard::guarded_activate(activator.as_ref(), &ssh, &job.unit, &path, &opts)?;
    let ok = summarize(&guarded, &mut lines);
    Ok((ok, lines))
}

/// Refuse to arm a guard of `kind` while one from an earlier deploy (an
/// interrupted push, another operator's, the agent's) is still on the
/// target: it restores an older generation when it fires, which would undo
/// this deploy, and push mode can't know its deadline to wait it out.
fn refuse_leftover(exec: &dyn Executor, kind: GuardKind) -> Result<()> {
    let found = guard::leftover(exec, kind)?;
    if found.is_empty() {
        return Ok(());
    }
    let (list, stop) = match kind {
        GuardKind::Launchd => (
            "launchctl list | grep jacquard-guard-",
            "launchctl remove <label>, only while it still sleeps",
        ),
        GuardKind::SystemdUser => (
            "systemctl --user list-units 'jacquard-guard-*'",
            "systemctl --user stop <name>.timer",
        ),
        GuardKind::Systemd => (
            "systemctl list-units 'jacquard-guard-*'",
            "systemctl stop <name>.timer",
        ),
    };
    Err(format!(
        "refused: a guard from an earlier deploy is still on {} ({}); it restores an older \
         generation when it fires, which would undo this deploy. Wait until it is gone (`{list}`), \
         or stop it if the deploy that left it is known good (`{stop}`), then deploy again",
        exec.target(),
        found.join(", ")
    )
    .into())
}

/// After an unhealthy activation: back to `previous` unless the policy
/// says to leave it. Returns the summary line.
fn rollback_unhealthy(
    activator: &dyn Activator,
    unit: &Unit,
    previous: &StorePath,
    policy: &Policy,
) -> Result<String> {
    if policy.rollback != RollbackPolicy::OnFailure {
        return Ok(LEFT_IN_PLACE.into());
    }
    activator.rollback(unit, previous)?;
    Ok(format!("rollback  ROLLED BACK to {previous} (unhealthy)"))
}

/// Activate without a guard (agent units, first home-manager generations),
/// verify, and roll back an unhealthy result.
fn deploy_unguarded(
    activator: &dyn Activator,
    unit: &Unit,
    path: &StorePath,
    policy: &Policy,
    lines: &mut Vec<String>,
) -> Result<bool> {
    let previous = activator.current(unit)?;
    let report = activator.activate(unit, path)?;
    lines.push(format!("previous  {}", show(previous.as_ref())));
    lines.push(format!(
        "result    activated in {:.1}s (unguarded)",
        report.elapsed.as_secs_f64()
    ));
    match activator.verify(unit)? {
        Health::Healthy => {
            lines.push("health    ok".into());
            Ok(true)
        }
        Health::Unhealthy(why) => {
            lines.push(format!("health    FAILED: {why}"));
            match &previous {
                Some(prev) => lines.push(rollback_unhealthy(activator, unit, prev, policy)?),
                None => lines.push("rollback  none (no previous generation)".into()),
            }
            Ok(false)
        }
    }
}

/// Activate an app, verify its health, roll back on failure (as the agent
/// does). Returns whether the new generation is active and healthy.
fn deploy_app(
    activator: &dyn Activator,
    unit: &Unit,
    path: &StorePath,
    policy: &Policy,
    lines: &mut Vec<String>,
) -> Result<bool> {
    let previous = activator.current(unit)?;
    lines.push(format!("previous  {}", show(previous.as_ref())));
    let health = match activator.activate(unit, path) {
        Ok(report) => {
            lines.push(format!(
                "result    activated in {:.1}s",
                report.elapsed.as_secs_f64()
            ));
            activator.verify(unit)?
        }
        Err(e) => Health::Unhealthy(format!("activation failed: {e}")),
    };
    let why = match health {
        Health::Healthy => {
            lines.push("health    ok".into());
            return Ok(true);
        }
        Health::Unhealthy(why) => why,
    };
    lines.push(format!("health    FAILED: {why}"));
    match previous {
        Some(prev) if policy.rollback == RollbackPolicy::OnFailure => {
            activator.rollback(unit, &prev)?;
            lines.push(format!("rollback  ROLLED BACK to {prev}"));
        }
        _ => lines.push("rollback  none".into()),
    }
    Ok(false)
}

fn show(p: Option<&StorePath>) -> String {
    p.map_or_else(|| "(none)".into(), ToString::to_string)
}

/// What `rollback = never` leaves behind: the profile was set to the new
/// generation before (or by) its activation, so it may point there even
/// where the active system doesn't.
const LEFT_IN_PLACE: &str = "rollback  none (policy rollback = never); the unit's profile may still point \
     at the new generation, which the next boot or activation would use";

/// What a guard reverting home-manager after a dropped connection means.
const UNCONFIRMED: &str = "the connection dropped during an activation nothing on the target can \
     confirm finished (home-manager), so the guard reverted it even if it succeeded; deploy again \
     over a steady connection";

/// The summary lines for a guarded activation, then one line per guard it
/// left on the target. Returns whether the new generation is active.
fn summarize(guarded: &guard::Guarded, lines: &mut Vec<String>) -> bool {
    let ok = summarize_outcome(&guarded.outcome, lines);
    let previous = guarded.outcome.previous();
    lines.extend(
        guarded
            .left
            .iter()
            .map(|g| format!("left      {}", g.left_line(previous))),
    );
    ok
}

fn summarize_outcome(outcome: &Outcome, lines: &mut Vec<String>) -> bool {
    match outcome {
        Outcome::Activated { previous, report } => {
            lines.push(format!("previous  {previous}"));
            lines.push(format!(
                "result    activated in {:.1}s; reconnected, guard disarmed",
                report.elapsed.as_secs_f64()
            ));
            lines.push("health    running".into());
            true
        }
        Outcome::Unhealthy {
            previous,
            report,
            why,
            rolled_back,
        } => {
            lines.push(format!("previous  {previous}"));
            lines.push(format!(
                "result    activated in {:.1}s; reconnected",
                report.elapsed.as_secs_f64()
            ));
            lines.push(format!("health    FAILED: {why}"));
            lines.push(if *rolled_back {
                format!("rollback  ROLLED BACK to {previous} (unhealthy)")
            } else {
                LEFT_IN_PLACE.into()
            });
            false
        }
        Outcome::Failed {
            previous,
            error,
            rolled_back,
        } => {
            lines.push(format!("previous  {previous}"));
            lines.push(format!("result    FAILED: {error}"));
            lines.push(if *rolled_back {
                format!("rollback  reactivated {previous}")
            } else {
                LEFT_IN_PLACE.into()
            });
            false
        }
        Outcome::RolledBackByGuard {
            previous,
            unconfirmed,
        } => {
            lines.push(format!("previous  {previous}"));
            lines.push(if *unconfirmed {
                format!("result    ROLLED BACK by the guard to {previous}: {UNCONFIRMED}")
            } else {
                format!(
                    "result    ROLLED BACK by the guard to {previous}; the switch outlasted the \
                     guard window, or the guard fired before it could be stopped"
                )
            });
            false
        }
        Outcome::NotRestored {
            previous,
            current,
            guard,
        } => {
            lines.push(format!("previous  {previous}"));
            lines.push(format!(
                "result    NOT RESTORED: the guard {guard} fired or is gone, but {previous} isn't \
                 active (active now: {}): its rollback failed or still runs, or the guard was lost \
                 (a systemd --user timer goes with the user's manager); nothing will restore it",
                show(current.as_ref())
            ));
            false
        }
        Outcome::Unreachable { previous, detail } => {
            lines.push(format!("previous  {previous}"));
            lines.push(format!(
                "result    UNREACHABLE after the switch ({detail}); the machine rolls itself back to {previous}"
            ));
            false
        }
        Outcome::Interrupted { previous, error } => {
            lines.push(format!("previous  {previous}"));
            lines.push(format!(
                "result    ERROR with a guard on the target: {error}"
            ));
            false
        }
    }
}

/// What a deploy would run, with `$out`/`$current` for paths not known
/// before building/connecting.
fn dry_run(nix: &Nix, job: &Job, window: Duration) -> Result<String> {
    let ssh = Ssh::new(job.dest.as_str())?;
    let out_placeholder = StorePath::new(OUT)?;
    let current = StorePath::new(CURRENT)?;
    let path = match &job.source {
        Source::Built(p) => p.clone(),
        Source::Drv(_) => out_placeholder,
    };
    let mut s = String::new();
    let _ = writeln!(s, "  {} ({}) → {}", job.unit.id, job.unit.kind(), job.dest);
    if let Source::Drv(drv) = &job.source {
        let _ = writeln!(
            s,
            "    build    {}",
            nix.build_command(&[&format!("{drv}^out")])
        );
    }
    let _ = writeln!(
        s,
        "    copy     {}",
        nix.copy_command(&format!("ssh-ng://{}", ssh.dest()), &[path.as_str()], false)
            .to_string()
            .replace(OUT, "$out")
    );
    let remote = |s: &mut String, argv: &[String]| -> Result<()> {
        let cmd = ssh.command(argv).map_err(ActivateError::from)?;
        let line = cmd
            .to_string()
            .replace(OUT, "$out")
            .replace(CURRENT, "$current");
        let _ = writeln!(s, "    remote   {line}");
        Ok(())
    };
    // The target's nix-env is the first of NIX_ENVS it has (the guard's
    // rollback: of Guard::rollback_nix_envs); a dry run doesn't connect,
    // so it shows the first.
    let nix_env = NIX_ENVS[0];
    let steps = match &job.unit.spec {
        UnitSpec::Nixos { .. } => Nixos::activate_commands(nix_env, &path),
        UnitSpec::Darwin {} => Darwin::activate_commands(nix_env, &path),
        UnitSpec::Agent {} => AgentUnit::activate_commands(nix_env, &path, job.darwin, true),
        // The full sequence depends on both generations' meta.json; show
        // the profile step (App::activate_commands has the rest).
        UnitSpec::App { .. } => vec![vec![
            nix_env.into(),
            "-p".into(),
            App::profile(App::name(&job.unit)?),
            "--set".into(),
            path.to_string(),
        ]],
        _ => HomeManager::activate_commands(&path),
    };
    let Some(kind) = guard_kind(job) else {
        for argv in &steps {
            remote(&mut s, argv)?;
        }
        return Ok(s);
    };
    let name = "jacquard-guard-N";
    let rollback_nix_env = Guard::rollback_nix_envs(&job.unit, &current)
        .into_iter()
        .next();
    // A guard of an earlier deploy still there refuses the deploy.
    remote(&mut s, &guard::leftover_command(kind))?;
    remote(
        &mut s,
        &Guard::arm_command(
            kind,
            &job.unit,
            name,
            &current,
            rollback_nix_env.as_deref(),
            window,
        )?,
    )?;
    for argv in &steps {
        remote(&mut s, argv)?;
    }
    // Health is judged with the guard still armed, a settle after the new
    // generation is confirmed active (guard::guarded_activate).
    let health = match &job.unit.spec {
        UnitSpec::Nixos { .. } => Some(Nixos::verify_command()),
        UnitSpec::Darwin {} => Some(Darwin::verify_command()),
        _ => None,
    };
    let _ = writeln!(
        s,
        "    settle   {}s with the guard armed, then the health check",
        HEALTH_SETTLE.as_secs()
    );
    match health {
        Some(argv) => remote(&mut s, &argv)?,
        None => {
            let _ = writeln!(
                s,
                "    health   none: home-manager's activate succeeding is the check"
            );
        }
    }
    remote(&mut s, &Guard::disarm_command_for(kind, name))?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(extra: &[&str]) -> DeployArgs {
        use clap::Parser;
        #[derive(Debug, Parser)]
        struct T {
            #[command(flatten)]
            a: DeployArgs,
        }
        let mut argv = vec!["t"];
        argv.extend_from_slice(extra);
        T::try_parse_from(argv).unwrap().a
    }

    fn machine() -> Machine {
        serde_json::from_value(serde_json::json!({
            "platform": "nixos", "system": "x86_64-linux", "address": "box",
            "units": [
                { "id": "system", "kind": "nixos", "drvPath": "/nix/store/s.drv", "layered": true },
                { "id": "home", "kind": "home-manager", "embedded": true }
            ]
        }))
        .unwrap()
    }

    #[test]
    fn jobs_skip_embedded_units_and_default_to_root() {
        let a = args(&["box", "--push", "--machines", "github:a/b"]);
        let jobs = jobs(&a, &machine()).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].dest, "root@box");
        assert_eq!(jobs[0].source, Source::Drv("/nix/store/s.drv".into()));
        let a = args(&[
            "box",
            "--push",
            "--machines",
            "x",
            "--target",
            "admin@10.0.0.2",
        ]);
        assert_eq!(jobs_dest(&a), "admin@10.0.0.2");
    }

    fn jobs_dest(a: &DeployArgs) -> String {
        jobs(a, &machine()).unwrap()[0].dest.clone()
    }

    #[test]
    fn store_path_replaces_evaluation() {
        let a = args(&[
            "box",
            "--push",
            "--store-path",
            "/nix/store/abc-nixos-system",
        ]);
        let (m, src) = resolve_machine(&a, &Nix::default()).unwrap();
        assert!(src.is_none());
        let jobs = jobs(&a, &m).unwrap();
        assert_eq!(
            jobs[0].source,
            Source::Built(StorePath::new("/nix/store/abc-nixos-system").unwrap())
        );
        let bad = args(&["box", "--push", "--store-path", "/etc"]);
        assert!(resolve_machine(&bad, &Nix::default()).is_err());
    }

    #[test]
    fn dry_run_lists_every_command() {
        let a = args(&["box", "--push", "--machines", "github:a/b"]);
        let jobs = jobs(&a, &machine()).unwrap();
        let text = dry_run(&Nix::default(), &jobs[0], Duration::from_secs(90)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "  system (nixos) → root@box");
        assert!(lines[1].contains("build --no-link --print-out-paths"));
        assert!(lines[1].contains("/nix/store/s.drv^out"));
        assert!(lines[2].contains("copy --to ssh-ng://root@box --no-check-sigs $out"));
        // A guard left by an earlier deploy is looked for first.
        assert!(
            lines[3].contains("systemctl list-units --all --plain --no-legend --full"),
            "{}",
            lines[3]
        );
        let lines = [&lines[..3], &lines[4..]].concat();
        assert!(
            lines[3].contains("systemd-run --unit=jacquard-guard-N"),
            "{}",
            lines[3]
        );
        assert!(lines[3].contains("$current/bin/switch-to-configuration"));
        assert!(
            lines[3]
                .contains("$current/sw/bin/nix-env -p /nix/var/nix/profiles/system --set $current"),
            "{}",
            lines[3]
        );
        assert!(lines[4].contains("nix-env -p /nix/var/nix/profiles/system --set $out"));
        assert!(lines[5].contains("$out/bin/switch-to-configuration switch"));
        // Health, a settle after the switch, with the guard still armed.
        assert_eq!(
            lines[6],
            "    settle   5s with the guard armed, then the health check"
        );
        assert!(
            lines[7].ends_with(r#" -- root@box "systemctl is-system-running""#),
            "{}",
            lines[7]
        );
        assert!(lines[8].contains("systemctl stop jacquard-guard-N.timer"));
        assert_eq!(lines.len(), 9);
        assert!(
            lines
                .iter()
                .skip(3)
                .filter(|l| !l.contains("settle"))
                .all(|l| l.contains("ssh ") && l.contains(" -- root@box "))
        );
    }

    fn outcome_lines(outcome: &Outcome) -> (bool, Vec<String>) {
        let mut lines = Vec::new();
        let ok = summarize_outcome(outcome, &mut lines);
        (ok, lines)
    }

    fn report() -> jacquard_activate::ActivationReport {
        jacquard_activate::ActivationReport {
            path: StorePath::new("/nix/store/new").unwrap(),
            elapsed: Duration::from_secs(3),
            log: String::new(),
        }
    }

    #[test]
    fn summarize_reports_an_unhealthy_generation_and_what_was_left() {
        let previous = StorePath::new("/nix/store/old").unwrap();
        let unhealthy = |rolled_back| Outcome::Unhealthy {
            previous: previous.clone(),
            report: report(),
            why: "system is degraded; failed units: foo.service".into(),
            rolled_back,
        };
        let (ok, lines) = outcome_lines(&unhealthy(true));
        assert!(!ok);
        assert_eq!(
            lines,
            [
                "previous  /nix/store/old",
                "result    activated in 3.0s; reconnected",
                "health    FAILED: system is degraded; failed units: foo.service",
                "rollback  ROLLED BACK to /nix/store/old (unhealthy)",
            ]
        );
        // rollback = never: says the profile may still point at the new one.
        let (ok, lines) = outcome_lines(&unhealthy(false));
        assert!(!ok);
        assert_eq!(lines[3], LEFT_IN_PLACE);
        assert!(LEFT_IN_PLACE.contains("may still point at the new generation"));
    }

    /// A target that answers every command with exit 0 and `stdout`,
    /// recording the commands.
    #[derive(Debug, Default)]
    struct Answers {
        stdout: &'static str,
        ran: std::cell::RefCell<Vec<String>>,
    }

    impl jacquard_activate::Executor for Answers {
        fn run(
            &self,
            argv: &[String],
            _: Duration,
        ) -> std::result::Result<jacquard_activate::ExecOutput, jacquard_activate::ExecError>
        {
            self.ran.borrow_mut().push(argv.join(" "));
            Ok(jacquard_activate::ExecOutput {
                code: Some(0),
                stdout: self.stdout.into(),
                ..Default::default()
            })
        }
        fn target(&self) -> String {
            "box".into()
        }
    }

    #[test]
    fn a_guard_left_by_an_earlier_deploy_refuses_the_deploy() {
        let left = Answers {
            stdout: "jacquard-guard-17.timer loaded active waiting Jacquard connectivity guard: \
                     roll back to /nix/store/old\n",
            ..Default::default()
        };
        let err = refuse_leftover(&left, GuardKind::Systemd)
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("refused: a guard from an earlier deploy is still on box")
                && err.contains("(jacquard-guard-17.timer)")
                && err.contains("would undo this deploy")
                && err.contains("systemctl stop <name>.timer"),
            "{err}"
        );
        assert_eq!(
            left.ran.borrow()[..],
            ["systemctl list-units --all --plain --no-legend --full jacquard-guard-*"]
        );
        // A home-manager guard is looked for in the user's manager.
        let err = refuse_leftover(&left, GuardKind::SystemdUser)
            .unwrap_err()
            .to_string();
        assert!(err.contains("systemctl --user stop"), "{err}");
        // None there, or only a failed one left loaded: the deploy goes on.
        let none = Answers {
            stdout: "● jacquard-guard-3.service loaded failed failed Jacquard connectivity guard\n",
            ..Default::default()
        };
        assert!(refuse_leftover(&none, GuardKind::Systemd).is_ok());
        // launchd: a label `launchctl list` prints.
        let mac = Answers {
            stdout: "PID\tStatus\tLabel\n-\t0\tjacquard-guard-9\n",
            ..Default::default()
        };
        let err = refuse_leftover(&mac, GuardKind::Launchd)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("(jacquard-guard-9)") && err.contains("only while it still sleeps"),
            "{err}"
        );
    }

    /// A guard armed on a target that answers every command.
    fn armed(name: &str) -> Guard {
        let unit: Unit = serde_json::from_str(r#"{"id":"system","kind":"nixos"}"#).unwrap();
        Guard::arm(
            &Answers::default(),
            GuardKind::Systemd,
            &unit,
            name,
            &StorePath::new("/nix/store/old").unwrap(),
            Duration::from_secs(90),
        )
        .unwrap()
    }

    #[test]
    fn summarize_names_every_guard_left_after_an_error() {
        let guarded = guard::Guarded {
            outcome: Outcome::Interrupted {
                previous: StorePath::new("/nix/store/old").unwrap(),
                error: "`readlink /run/current-system` on root@box failed (exit 127)".into(),
            },
            left: vec![armed("jacquard-guard-7"), armed("jacquard-guard-7-undo")],
        };
        let mut lines = Vec::new();
        assert!(!summarize(&guarded, &mut lines));
        assert_eq!(
            lines[1],
            "result    ERROR with a guard on the target: `readlink /run/current-system` on root@box failed (exit 127)"
        );
        for (line, name) in lines[2..]
            .iter()
            .zip(["jacquard-guard-7", "jacquard-guard-7-undo"])
        {
            assert!(
                line.starts_with(&format!(
                    "left      the guard {name} stays armed and restores /nix/store/old when its window ends"
                )),
                "{line}"
            );
        }
        assert_eq!(lines.len(), 4);
    }

    #[test]
    fn summarize_says_home_manager_is_reverted_after_a_dropped_connection() {
        let previous = StorePath::new("/nix/store/old").unwrap();
        let (ok, lines) = outcome_lines(&Outcome::RolledBackByGuard {
            previous: previous.clone(),
            unconfirmed: true,
        });
        assert!(!ok);
        assert!(
            lines[1].contains("reverted it even if it succeeded"),
            "{}",
            lines[1]
        );
        let (_, lines) = outcome_lines(&Outcome::RolledBackByGuard {
            previous: previous.clone(),
            unconfirmed: false,
        });
        assert!(!lines[1].contains("even if it succeeded"), "{}", lines[1]);
        // A guard gone with the previous generation not active is never
        // reported as a rollback.
        let (ok, lines) = outcome_lines(&Outcome::NotRestored {
            previous,
            current: Some(StorePath::new("/nix/store/new").unwrap()),
            guard: "jacquard-guard-7".into(),
        });
        assert!(!ok);
        assert!(
            lines[1].starts_with("result    NOT RESTORED") && !lines[1].contains("ROLLED BACK"),
            "{}",
            lines[1]
        );
    }

    #[test]
    fn a_window_too_short_to_confirm_is_refused_before_anything_runs() {
        let a = args(&[
            "box",
            "--push",
            "--store-path",
            "/nix/store/abc-nixos-system",
            "--guard-timeout",
            "10",
        ]);
        let err = run(&a).unwrap_err().to_string();
        // On Windows `deploy` refuses first (no Nix); elsewhere the window.
        assert!(
            err.contains("at least 20s") || (cfg!(windows) && err.contains("WSL")),
            "{err}"
        );
    }
}
