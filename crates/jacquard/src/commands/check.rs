//! `jacquard check [path]`: validate a project's app manifests (its
//! `jacquardApps`) by evaluating `nix/lib`'s `checkApps`; no rule is
//! re-implemented here.
//!
//! tend: Jacquard / CLI / check

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use indexmap::IndexMap;
use jacquard_nix::process::Command;
use jacquard_nix::{Eval, Nix};
use serde::Deserialize;

use super::Result;
use crate::lib_flake;

const EXPR: &str = include_str!("check.nix");

/// Arguments for `jacquard check`.
#[derive(Debug, clap::Args)]
pub(crate) struct CheckArgs {
    /// The app project's flake (its `jacquardApps`).
    #[arg(default_value = ".")]
    pub(crate) path: PathBuf,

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

/// The report as text, and whether it passed.
fn render(report: &Report) -> (String, bool) {
    let mut out = String::new();
    let mut ok = true;
    for (app, errors) in &report.apps {
        if errors.is_empty() {
            out.push_str(&format!("app {app}: ok\n"));
        } else {
            ok = false;
            out.push_str(&format!("app {app}: {} error(s)\n", errors.len()));
            for e in errors {
                out.push_str(&format!("  - {e}\n"));
            }
        }
    }
    if report.apps.is_empty() {
        out.push_str("nothing to check: the flake has no jacquardApps\n");
        ok = false;
    }
    (out, ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_errors_and_fails() {
        let report: Report =
            serde_json::from_str(r#"{ "apps": { "hello": [], "bad": ["schema: expected 1"] } }"#)
                .unwrap();
        let (text, ok) = render(&report);
        assert!(!ok);
        assert_eq!(
            text,
            "app hello: ok\napp bad: 1 error(s)\n  - schema: expected 1\n"
        );
        let fine: Report = serde_json::from_str(r#"{ "apps": { "hello": [] } }"#).unwrap();
        assert_eq!(render(&fine), ("app hello: ok\n".to_owned(), true));
    }

    #[test]
    fn a_flake_without_apps_fails() {
        let empty: Report = serde_json::from_str(r#"{ "apps": {} }"#).unwrap();
        let (text, ok) = render(&empty);
        assert!(!ok);
        assert_eq!(text, "nothing to check: the flake has no jacquardApps\n");
    }

    #[test]
    fn local_flake_refs() {
        let top = Path::new("/w/jacquard");
        assert_eq!(
            flake_ref(Path::new("/w/jacquard/examples/hello-app"), Some(top)),
            "git+file:///w/jacquard?dir=examples/hello-app"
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
