//! `jacquard check [path]`: validate a project's manifests and/or a
//! deployments repo (DESIGN.md §5.5, §6). Evaluates `nix/lib` (`checkApps`,
//! `mkDeployments.errors`); no rule is re-implemented here.
//!
//! `--fix-lock` first brings the deployments repo's `jacquard.lock` in
//! line with its endpoints (new endpoints get the lowest free port;
//! existing ones never change).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use indexmap::IndexMap;
use jacquard_nix::process::Command;
use jacquard_nix::{Deployments, Eval, Nix, PortLock};
use serde::Deserialize;

use super::Result;
use crate::lib_flake;

const EXPR: &str = include_str!("check.nix");

/// Arguments for `jacquard check`.
#[derive(Debug, clap::Args)]
pub(crate) struct CheckArgs {
    /// The flake to check: an app project (`jacquardApps`) or a
    /// deployments repo (`jacquard = mkDeployments …`).
    #[arg(default_value = ".")]
    pub(crate) path: PathBuf,

    /// Write `jacquard.lock`: assign ports to new endpoints.
    #[arg(long)]
    pub(crate) fix_lock: bool,

    /// Timeout for each `nix` call, in seconds.
    #[arg(long, default_value_t = 1800, value_name = "SECS")]
    pub(crate) timeout: u64,

    /// Jacquard flake providing the Nix library [default: the one this
    /// binary was built from].
    #[arg(long, env = "JACQUARD_FLAKE", value_name = "FLAKEREF")]
    pub(crate) jacquard_flake: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Report {
    apps: IndexMap<String, Vec<String>>,
    deployments: Option<Vec<String>>,
}

/// The flake ref Nix itself would use for a local directory: inside a git
/// work tree `git+file://<toplevel>?dir=<rel>` (so relative `path:` inputs
/// resolve, and only tracked files are seen), else `path:<dir>`.
pub(crate) fn local_flake(path: &Path) -> Result<(PathBuf, String)> {
    let dir = path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let top = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(&dir)
        .timeout(Duration::from_secs(30))
        .run()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(o.stdout_lossy().trim()));
    Ok((dir.clone(), flake_ref(&dir, top.as_deref())))
}

fn flake_ref(dir: &Path, git_top: Option<&Path>) -> String {
    match git_top.and_then(|top| Some((top, dir.strip_prefix(top).ok()?))) {
        Some((top, rel)) if rel.as_os_str().is_empty() => format!("git+file://{}", top.display()),
        Some((top, rel)) => format!("git+file://{}?dir={}", top.display(), rel.display()),
        None => format!("path:{}", dir.display()),
    }
}

pub(crate) fn run(args: &CheckArgs) -> Result<ExitCode> {
    if cfg!(windows) {
        return Err("`jacquard check` evaluates Nix; run it inside WSL or on Linux/macOS.".into());
    }
    let lib_flake = args
        .jacquard_flake
        .clone()
        .or_else(lib_flake::default_lib_flake)
        .ok_or("can't locate Jacquard's Nix library; pass --jacquard-flake <FLAKEREF>")?;
    let nix = Nix::default().with_timeout(Duration::from_secs(args.timeout));
    let (dir, flakeref) = local_flake(&args.path)?;

    if args.fix_lock {
        fix_lock(&nix, &dir, &flakeref)?;
    }

    let report: Report = nix
        .eval_json(
            &Eval::expr(EXPR)
                .impure()
                .env("JACQUARD_EVAL_LIB_FLAKE", &lib_flake)
                .env("JACQUARD_EVAL_TARGET", &flakeref),
        )
        .map_err(|e| format!("evaluating {}: {}", dir.display(), e.detail()))?;
    let (text, ok) = render(&report);
    print!("{text}");
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn render(report: &Report) -> (String, bool) {
    let mut out = String::new();
    let mut ok = true;
    for (app, errors) in &report.apps {
        section(&mut out, &mut ok, &format!("app {app}"), errors);
    }
    if let Some(errors) = &report.deployments {
        section(&mut out, &mut ok, "deployments", errors);
    }
    if report.apps.is_empty() && report.deployments.is_none() {
        out.push_str("nothing to check: no jacquardApps and no `jacquard` output\n");
        ok = false;
    }
    (out, ok)
}

fn section(out: &mut String, ok: &mut bool, name: &str, errors: &[String]) {
    if errors.is_empty() {
        out.push_str(&format!("{name}: ok\n"));
    } else {
        *ok = false;
        out.push_str(&format!("{name}: {} error(s)\n", errors.len()));
        for e in errors {
            out.push_str(&format!("  - {e}\n"));
        }
    }
}

fn fix_lock(nix: &Nix, dir: &Path, flakeref: &str) -> Result<()> {
    let endpoints = Deployments::new(nix.clone())
        .endpoints(flakeref)
        .map_err(|e| format!("listing endpoints of {}: {}", dir.display(), e.detail()))?;
    let file = dir.join("jacquard.lock");
    let mut lock = match fs::read_to_string(&file) {
        Ok(text) => PortLock::parse(&text)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => PortLock::default(),
        Err(e) => return Err(format!("{}: {e}", file.display()).into()),
    };
    let changes = lock.allocate(&endpoints)?;
    for c in &changes.added {
        println!("lock: + {} {} = {}", c.machine, c.endpoint, c.port);
    }
    for c in &changes.removed {
        println!("lock: - {} {} (was {})", c.machine, c.endpoint, c.port);
    }
    if changes.added.is_empty() && changes.removed.is_empty() {
        println!("lock: up to date");
    }
    let new = !file.exists();
    fs::write(&file, lock.to_json()?).map_err(|e| format!("{}: {e}", file.display()))?;
    if new && flakeref.starts_with("git+file:") {
        println!(
            "lock: {} is new; `git add` it so Nix sees it",
            file.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_errors_and_fails() {
        let report: Report = serde_json::from_str(
            r#"{ "apps": { "hello": [], "bad": ["schema: expected 1"] }, "deployments": [] }"#,
        )
        .unwrap();
        let (text, ok) = render(&report);
        assert!(!ok);
        assert_eq!(
            text,
            "app hello: ok\napp bad: 1 error(s)\n  - schema: expected 1\ndeployments: ok\n"
        );
        let empty: Report = serde_json::from_str(r#"{ "apps": {}, "deployments": null }"#).unwrap();
        assert!(!render(&empty).1);
        let fine: Report = serde_json::from_str(r#"{ "apps": {}, "deployments": [] }"#).unwrap();
        assert!(render(&fine).1);
    }

    #[test]
    fn local_flake_refs() {
        let top = Path::new("/w/jacquard");
        assert_eq!(
            flake_ref(Path::new("/w/jacquard/examples/deployments"), Some(top)),
            "git+file:///w/jacquard?dir=examples/deployments"
        );
        assert_eq!(flake_ref(top, Some(top)), "git+file:///w/jacquard");
        assert_eq!(flake_ref(Path::new("/x/y"), None), "path:/x/y");
        assert_eq!(flake_ref(Path::new("/x/y"), Some(top)), "path:/x/y");
    }

    #[test]
    fn expression_is_constant() {
        assert!(!EXPR.contains("${"));
    }
}
