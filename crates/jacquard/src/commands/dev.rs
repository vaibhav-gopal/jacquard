//! `jacquard dev [app]`: run a project's manifest locally (DESIGN.md §4.2).
//!
//! The binary picks free loopback ports and the `./.jacquard` directories
//! (state, cache, secrets);
//! `nix/lib`'s dev renderer resolves everything else (argv, env, routes).
//! Then it builds what the processes need, starts them in `after` order,
//! prints each route's URL and waits. When one process exits, the rest are
//! stopped. Linux and macOS only.
//!
//! tend: Jacquard / CLI / dev

use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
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

    /// Jacquard flake providing the Nix library [default: the one this
    /// binary was built from].
    #[arg(long, env = "JACQUARD_FLAKE", value_name = "FLAKEREF")]
    pub(crate) jacquard_flake: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Info {
    endpoints: Vec<String>,
    /// Required secrets: each needs its file.
    secrets: Vec<String>,
    /// Optional secrets: left empty without a file.
    optional_secrets: Vec<String>,
}

/// The secrets in `names` that `has_file` says have no file.
fn without_file(names: &[String], has_file: impl Fn(&str) -> bool) -> Vec<&String> {
    names.iter().filter(|s| !has_file(s)).collect()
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
}

/// An app's local directories under `<project>/.jacquard`: `{state}`,
/// `{cache}` (kept between runs, like the machine's CacheDirectory) and the
/// dev secrets (shared by the project's apps).
#[derive(Debug, PartialEq)]
struct Dirs {
    state: PathBuf,
    cache: PathBuf,
    secrets: PathBuf,
}

impl Dirs {
    fn of(project: &Path, app: &str) -> Self {
        let root = project.join(".jacquard");
        Self {
            state: root.join("state").join(app),
            cache: root.join("cache").join(app),
            secrets: root.join("secrets"),
        }
    }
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

    let Dirs {
        state,
        cache,
        secrets,
    } = Dirs::of(&dir, &app);
    fs::create_dir_all(&state)?;
    fs::create_dir_all(&cache)?;
    let has_file = |s: &str| secrets.join(s).is_file();
    let missing = without_file(&info.secrets, has_file);
    let unbound = without_file(&info.optional_secrets, has_file);
    for s in &unbound {
        println!(
            "{app}: optional secret `{s}` has no file in {}; left empty",
            secrets.display()
        );
    }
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
        "cacheDir": cache.display().to_string(),
        "secretsDir": secrets.display().to_string(),
        "bindings": bindings(&args.with)?,
        "unbound": unbound,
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
    let mut started = Ok(());
    for p in &rendered.processes {
        if let Some(s) = &p.schedule {
            println!(
                "{app}.{}: scheduled ({s}); not run by `jacquard dev`",
                p.name
            );
            continue;
        }
        match spawn(p, &state) {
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
    fn dirs_per_app() {
        let d = Dirs::of(Path::new("proj"), "hello");
        let root = Path::new("proj").join(".jacquard");
        assert_eq!(
            d,
            Dirs {
                state: root.join("state").join("hello"),
                cache: root.join("cache").join("hello"),
                secrets: root.join("secrets"),
            }
        );
    }

    #[test]
    fn optional_secrets_without_a_file_are_unbound() {
        let info: Info = serde_json::from_value(serde_json::json!({
            "endpoints": [], "secrets": ["key"], "optionalSecrets": ["owner", "extra"], "apps": []
        }))
        .unwrap();
        let has = |s: &str| s == "owner";
        assert_eq!(without_file(&info.optional_secrets, has), ["extra"]);
        assert_eq!(without_file(&info.secrets, has), ["key"]);
    }

    #[test]
    fn free_ports_are_distinct() {
        let p = free_ports(&["a.x".into(), "b.y".into()]).unwrap();
        assert_ne!(p["a.x"], p["b.y"]);
    }

    #[test]
    fn parses_rendered_processes() {
        let p: Process = serde_json::from_value(serde_json::json!({
            "name": "web", "argv": ["/bin/web"], "env": { "PORT": "41000" },
            "schedule": null, "build": ["/nix/store/a.drv"]
        }))
        .unwrap();
        assert_eq!(p.argv, ["/bin/web"]);
        assert_eq!(p.env["PORT"], "41000");
        let empty = Process {
            argv: Vec::new(),
            ..p
        };
        assert!(spawn(&empty, Path::new(".")).is_err());
    }

    #[test]
    fn expression_is_constant() {
        // Only attribute selections (system, app), never spliced input.
        assert_eq!(EXPR.matches("${").count(), 4);
    }
}
