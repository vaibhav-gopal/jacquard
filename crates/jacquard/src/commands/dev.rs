//! `jacquard dev [app]`: run a project's manifest locally (DESIGN.md §5.5).
//!
//! The binary picks free loopback ports and the `./.jacquard` directories;
//! `nix/lib`'s dev renderer resolves everything else (argv, env, routes).
//! Then it builds what the processes need, starts them in `after` order,
//! prints each route's URL and waits. When one process exits, the rest are
//! stopped. Linux and macOS only.
//!
//! `--container` (Linux): each process runs in its container image under
//! the `podman` on `PATH`; the renderer says how to load the image
//! (`load`, run before starting) and remove the container (`cleanup`, run
//! before starting and after stopping).
//!
//! tend: Jacquard / CLI / dev

use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, ExitCode};
use std::thread;
use std::time::Duration;

use indexmap::IndexMap;
use jacquard_nix::{Eval, Nix};
use serde::Deserialize;

use super::Result;
use super::check::local_flake;
use crate::lib_flake;

const EXPR: &str = include_str!("dev.nix");

/// Arguments for `jacquard dev`.
#[derive(Debug, clap::Args)]
pub(crate) struct DevArgs {
    /// The app (a `jacquardApps` name) [default: the only one].
    pub(crate) app: Option<String>,

    /// The project directory.
    #[arg(long, default_value = ".")]
    pub(crate) path: std::path::PathBuf,

    /// Bind an `app` need to a URL: `--with search=http://localhost:7700`.
    #[arg(long = "with", value_name = "NEED=URL")]
    pub(crate) with: Vec<String>,

    /// Run each process in its container image under podman (Linux),
    /// as the `container` runtime would.
    #[arg(long)]
    pub(crate) container: bool,

    /// Jacquard flake providing the Nix library [default: the one this
    /// binary was built from].
    #[arg(long, env = "JACQUARD_FLAKE", value_name = "FLAKEREF")]
    pub(crate) jacquard_flake: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Info {
    endpoints: Vec<String>,
    secrets: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Rendered {
    processes: Vec<Process>,
    routes: IndexMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct Process {
    name: String,
    argv: Vec<String>,
    env: BTreeMap<String, String>,
    schedule: Option<String>,
    build: Vec<String>,
    /// `--container`: loads the image into the engine.
    #[serde(default)]
    load: Option<Vec<String>>,
    /// `--container`: removes the container.
    #[serde(default)]
    cleanup: Option<Vec<String>>,
}

/// Run a renderer-given argv (the image loader, `podman rm`) to the end.
fn run_argv(argv: &[String], what: &str) -> Result<()> {
    let (program, args) = argv.split_first().ok_or("empty argv")?;
    jacquard_nix::process::Command::new(program)
        .args(args)
        .timeout(Duration::from_secs(600))
        .run_checked()
        .map_err(|e| format!("{what}: {e}"))?;
    Ok(())
}

/// `name=url` pairs.
fn bindings(with: &[String]) -> Result<IndexMap<String, String>> {
    with.iter()
        .map(|w| {
            w.split_once('=')
                .filter(|(n, u)| !n.is_empty() && !u.is_empty())
                .map(|(n, u)| (n.to_owned(), u.to_owned()))
                .ok_or_else(|| format!("--with {w:?}: expected NEED=URL").into())
        })
        .collect()
}

/// One free loopback port per endpoint (held until all are picked, so
/// they're distinct).
fn free_ports(endpoints: &[String]) -> Result<IndexMap<String, u16>> {
    let mut held = Vec::new();
    let mut ports = IndexMap::new();
    for e in endpoints {
        let l = TcpListener::bind("127.0.0.1:0")?;
        ports.insert(e.clone(), l.local_addr()?.port());
        held.push(l);
    }
    Ok(ports)
}

pub(crate) fn run(args: &DevArgs) -> Result<ExitCode> {
    if cfg!(windows) {
        return Err("`jacquard dev` runs on Linux and macOS (use WSL on Windows).".into());
    }
    if args.container && !cfg!(target_os = "linux") {
        return Err(
            "`jacquard dev --container` runs on Linux (containers aren't available on macOS)."
                .into(),
        );
    }
    let lib_flake = args
        .jacquard_flake
        .clone()
        .or_else(lib_flake::default_lib_flake)
        .ok_or("can't locate Jacquard's Nix library; pass --jacquard-flake <FLAKEREF>")?;
    let nix = Nix::default();
    let (dir, flakeref) = local_flake(&args.path)?;
    let eval = |mode: &str, app: &str| {
        Eval::expr(EXPR)
            .impure()
            .env("JACQUARD_EVAL_LIB_FLAKE", &lib_flake)
            .env("JACQUARD_EVAL_TARGET", &flakeref)
            .env("JACQUARD_EVAL_MODE", mode)
            .env("JACQUARD_EVAL_APP", app)
    };
    let detail = |e: jacquard_nix::NixError| e.detail();

    let app = match &args.app {
        Some(a) => a.clone(),
        None => {
            let names: Vec<String> = nix.eval_json(&eval("names", "")).map_err(detail)?;
            match names.as_slice() {
                [one] => one.clone(),
                [] => return Err(format!("{} has no jacquardApps", dir.display()).into()),
                many => {
                    return Err(format!("several apps ({}); name one", many.join(", ")).into());
                }
            }
        }
    };
    let info: Info = nix.eval_json(&eval("info", &app)).map_err(detail)?;

    let root = dir.join(".jacquard");
    let state = root.join("state").join(&app);
    let secrets = root.join("secrets");
    fs::create_dir_all(&state)?;
    let missing: Vec<&String> = info
        .secrets
        .iter()
        .filter(|s| !secrets.join(s).is_file())
        .collect();
    if !missing.is_empty() {
        let list: Vec<String> = missing
            .iter()
            .map(|s| format!("{}", secrets.join(s).display()))
            .collect();
        return Err(format!("missing dev secrets: {}", list.join(", ")).into());
    }

    let ports = free_ports(&info.endpoints)?;
    let json = serde_json::json!({
        "ports": ports,
        "stateDir": state.display().to_string(),
        "secretsDir": secrets.display().to_string(),
        "bindings": bindings(&args.with)?,
        "container": args.container,
    });
    let rendered: Rendered = nix
        .eval_json(&eval("render", &app).env("JACQUARD_EVAL_ARGS", json.to_string()))
        .map_err(detail)?;

    let builds: Vec<String> = rendered
        .processes
        .iter()
        .flat_map(|p| p.build.iter().map(|d| format!("{d}^*")))
        .collect();
    let refs: Vec<&str> = builds.iter().map(String::as_str).collect();
    nix.build(&refs).map_err(detail)?;

    let mut children = Vec::new();
    let mut cleanups = Vec::new();
    let mut started = Ok(());
    for p in &rendered.processes {
        if let Some(s) = &p.schedule {
            println!(
                "{app}.{}: scheduled ({s}); not run by `jacquard dev`",
                p.name
            );
            continue;
        }
        if let Some(c) = &p.cleanup {
            // A container left from an earlier run would block the name.
            let _ = run_argv(c, "removing the old container");
            cleanups.push(c.clone());
        }
        let ready = match &p.load {
            Some(l) => run_argv(l, &format!("loading {}'s image", p.name)),
            None => Ok(()),
        };
        match ready.and_then(|()| spawn(p, &state)) {
            Ok(child) => children.push((p.name.clone(), child)),
            Err(e) => {
                started = Err(e);
                break;
            }
        }
    }
    let result = started.and_then(|()| {
        for (route, url) in &rendered.routes {
            println!("{app}.{route}: {url}");
        }
        wait(&mut children)
    });
    stop(&mut children);
    for c in &cleanups {
        let _ = run_argv(c, "removing the container");
    }
    result
}

fn stop(children: &mut [(String, Child)]) {
    for (_, c) in children {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn spawn(p: &Process, cwd: &Path) -> Result<Child> {
    let (program, args) = p.argv.split_first().ok_or("empty argv")?;
    Ok(std::process::Command::new(program)
        .args(args)
        .envs(&p.env)
        .current_dir(cwd)
        .spawn()
        .map_err(|e| format!("starting {}: {e}", p.name))?)
}

/// Wait for the first process to exit; the caller stops the rest.
fn wait(children: &mut [(String, Child)]) -> Result<ExitCode> {
    if children.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    loop {
        let mut exited = None;
        for (name, c) in children.iter_mut() {
            if let Some(status) = c.try_wait()? {
                exited = Some((name.clone(), status));
                break;
            }
        }
        if let Some((name, status)) = exited {
            eprintln!("{name} exited ({status}); stopping the others");
            return Ok(if status.success() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        thread::sleep(Duration::from_millis(300));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bindings() {
        let b = bindings(&["search=http://localhost:7700".into()]).unwrap();
        assert_eq!(b["search"], "http://localhost:7700");
        assert!(bindings(&["nope".into()]).is_err());
        assert!(bindings(&["=x".into()]).is_err());
    }

    #[test]
    fn free_ports_are_distinct() {
        let p = free_ports(&["a.x".into(), "b.y".into()]).unwrap();
        assert_ne!(p["a.x"], p["b.y"]);
    }

    #[test]
    fn container_processes_carry_load_and_cleanup() {
        let p: Process = serde_json::from_value(serde_json::json!({
            "name": "web", "argv": ["podman", "run", "x"], "env": {}, "schedule": null,
            "build": [], "load": ["/nix/store/l-load"], "cleanup": ["podman", "rm", "--force", "x"]
        }))
        .unwrap();
        assert_eq!(
            p.load.as_deref(),
            Some(&["/nix/store/l-load".to_owned()][..])
        );
        assert_eq!(p.cleanup.unwrap()[1], "rm");
        // Native processes have neither (null or absent).
        let n: Process = serde_json::from_value(serde_json::json!({
            "name": "web", "argv": ["/bin/web"], "env": {}, "schedule": null,
            "build": [], "load": null
        }))
        .unwrap();
        assert!(n.load.is_none() && n.cleanup.is_none());
        assert!(run_argv(&[], "x").is_err());
    }

    #[test]
    fn expression_is_constant() {
        // Only attribute selections (system, app), never spliced input.
        assert_eq!(EXPR.matches("${").count(), 4);
    }
}
