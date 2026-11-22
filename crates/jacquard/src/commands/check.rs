//! `jacquard check [path]`: validate a project's manifests and/or a
//! deployments repo (DESIGN.md §5.5, §6). Evaluates `nix/lib` (`checkApps`,
//! `mkDeployments.errors`); no rule is re-implemented here.
//!
//! `--machines <FLAKEREF>` also checks that every machine the deployments
//! repo names (placement, jacquard.toml) is one the machine source defines,
//! and that every device need is one its machine states as a capability
//! (the source's `estate.<host>.capabilities`). Without it, the report says
//! those checks didn't run.
//!
//! `--fix-lock` first brings the deployments repo's `jacquard.lock` in
//! line with its endpoints (new endpoints get the lowest free port;
//! existing ones never change), then generates the secrets the repo asks
//! for (built-in Postgres passwords, DESIGN.md §9): random, encrypted with
//! `age` to the machine's host key, the plaintext only ever on a pipe.
//!
//! tend: Jacquard / CLI / check

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use indexmap::IndexMap;
use jacquard_nix::process::{Command, RunError};
use jacquard_nix::{Deployments, Eval, GeneratedSecret, Nix, PortLock};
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

    /// The machine source (e.g. `github:me/dotfiles?dir=nix`): every
    /// machine placement.toml and jacquard.toml name must be one it defines,
    /// and state the capabilities its apps' device needs ask for.
    #[arg(long, value_name = "FLAKEREF")]
    pub(crate) machines: Option<String>,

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
        generate_secrets(&nix, &dir, &flakeref)?;
    }

    let source = machine_source(args.machines.as_deref());
    let machines = match source {
        // A local directory is read as Nix would (git+file inside a repo).
        Some(m) if Path::new(m).exists() => local_flake(Path::new(m))?.1,
        Some(m) => m.to_owned(),
        None => String::new(),
    };
    let report: Report = nix
        .eval_json(
            &Eval::expr(EXPR)
                .impure()
                .env("JACQUARD_EVAL_LIB_FLAKE", &lib_flake)
                .env("JACQUARD_EVAL_TARGET", &flakeref)
                .env("JACQUARD_EVAL_MACHINES", &machines),
        )
        .map_err(|e| format!("evaluating {}: {}", dir.display(), e.detail()))?;
    let (text, ok) = render(&report, source.is_some());
    print!("{text}");
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The machine source `--machines` gives, if any. An empty or blank value
/// is none: check.nix skips the source's checks for an empty ref, so the
/// report must say they didn't run.
fn machine_source(arg: Option<&str>) -> Option<&str> {
    arg.map(str::trim).filter(|m| !m.is_empty())
}

/// The report as text, and whether it passed. `with_machines`: the machine
/// source was given, so the checks that need it ran.
fn render(report: &Report, with_machines: bool) -> (String, bool) {
    let mut out = String::new();
    let mut ok = true;
    for (app, errors) in &report.apps {
        section(&mut out, &mut ok, &format!("app {app}"), errors);
    }
    if let Some(errors) = &report.deployments {
        section(&mut out, &mut ok, "deployments", errors);
        if !with_machines {
            out.push_str(
                "  (not checked without --machines: machine names, and device needs against \
                 the capabilities the machine source states)\n",
            );
        }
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

/// Write every secret the deployments repo asks Jacquard to generate.
fn generate_secrets(nix: &Nix, dir: &Path, flakeref: &str) -> Result<()> {
    let wanted = Deployments::new(nix.clone())
        .generate(flakeref)
        .map_err(|e| {
            format!(
                "listing secrets to generate in {}: {}",
                dir.display(),
                e.detail()
            )
        })?;
    if wanted.is_empty() {
        return Ok(());
    }
    let age = age_program(nix, flakeref)?;
    for s in &wanted {
        let file = secret_path(dir, s)?;
        if file.exists() {
            continue;
        }
        let password = random_password()?;
        let cmd = age_encrypt(&age, &s.recipients, &file)?.stdin_bytes(password);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        cmd.run_checked()
            .map_err(|e| format!("encrypting {}: {e}", s.file))?;
        println!(
            "secret: + {} (generated; `git add` it so Nix sees it)",
            s.file
        );
    }
    Ok(())
}

/// `dir/<file>`, refusing anything outside `secrets/` (the list comes
/// from evaluating the repo).
fn secret_path(dir: &Path, s: &GeneratedSecret) -> Result<PathBuf> {
    let rel = Path::new(&s.file);
    let ok = rel.starts_with("secrets")
        && rel.extension().is_some_and(|e| e == "age")
        && rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    if ok {
        Ok(dir.join(rel))
    } else {
        Err(format!("refusing to generate {:?}: not secrets/<name>.age", s.file).into())
    }
}

/// `age -r … -o file`, reading the plaintext from stdin.
fn age_encrypt(age: &str, recipients: &[String], file: &Path) -> Result<Command> {
    if recipients.is_empty() {
        return Err(format!(
            "{}: the machine has no hostKey in machines.toml to encrypt to (enroll it first)",
            file.display()
        )
        .into());
    }
    let mut cmd = Command::new(age).timeout(Duration::from_secs(60));
    for r in recipients {
        cmd = cmd.args(["-r", r]);
    }
    Ok(cmd.arg("-o").arg(file))
}

/// `age` from `PATH`, else built from the deployments repo's own nixpkgs.
fn age_program(nix: &Nix, flakeref: &str) -> Result<String> {
    match Command::new("age")
        .arg("--version")
        .timeout(Duration::from_secs(30))
        .run()
    {
        Ok(_) => Ok("age".into()),
        Err(RunError::NotFound { .. }) => {
            let out = nix
                .build_from_inputs(flakeref, "nixpkgs#age")
                .map_err(|e| format!("building age: {}", e.detail()))?;
            let path = out.first().ok_or("building age printed no path")?;
            Ok(format!("{path}/bin/age"))
        }
        Err(e) => Err(e.to_string().into()),
    }
}

/// 32 random bytes from the OS as 64 hex digits (`jacquard check` runs on
/// Linux and macOS only).
fn random_password() -> Result<String> {
    let mut bytes = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_secrets_stay_in_secrets() {
        let s = |file: &str| GeneratedSecret {
            file: file.into(),
            recipients: vec!["ssh-ed25519 AAAA".into()],
        };
        let dir = Path::new("/repo");
        assert_eq!(
            secret_path(dir, &s("secrets/notes-db.age")).unwrap(),
            dir.join("secrets/notes-db.age")
        );
        for bad in [
            "secrets/../x.age",
            "/etc/x.age",
            "other/x.age",
            "secrets/x.txt",
        ] {
            assert!(secret_path(dir, &s(bad)).is_err(), "{bad}");
        }
        let cmd = age_encrypt("age", &s("x").recipients, Path::new("/repo/secrets/a.age")).unwrap();
        let argv: Vec<String> = cmd
            .get_args()
            .iter()
            .map(|a| a.to_string_lossy().into())
            .collect();
        assert_eq!(
            argv,
            ["-r", "ssh-ed25519 AAAA", "-o", "/repo/secrets/a.age"]
        );
        assert!(age_encrypt("age", &[], Path::new("/x")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn passwords_are_random_hex() {
        let (a, b) = (random_password().unwrap(), random_password().unwrap());
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn renders_errors_and_fails() {
        let report: Report = serde_json::from_str(
            r#"{ "apps": { "hello": [], "bad": ["schema: expected 1"] }, "deployments": [] }"#,
        )
        .unwrap();
        let (text, ok) = render(&report, true);
        assert!(!ok);
        assert_eq!(
            text,
            "app hello: ok\napp bad: 1 error(s)\n  - schema: expected 1\ndeployments: ok\n"
        );
        let empty: Report = serde_json::from_str(r#"{ "apps": {}, "deployments": null }"#).unwrap();
        assert!(!render(&empty, true).1);
        let fine: Report = serde_json::from_str(r#"{ "apps": {}, "deployments": [] }"#).unwrap();
        assert!(render(&fine, true).1);
    }

    #[test]
    fn says_what_went_unchecked_without_machines() {
        let fine: Report = serde_json::from_str(r#"{ "apps": {}, "deployments": [] }"#).unwrap();
        let (text, ok) = render(&fine, false);
        assert!(ok);
        assert_eq!(
            text,
            "deployments: ok\n  (not checked without --machines: machine names, and device needs \
             against the capabilities the machine source states)\n"
        );
        // A project's apps alone need no machine source.
        let apps: Report =
            serde_json::from_str(r#"{ "apps": { "hello": [] }, "deployments": null }"#).unwrap();
        assert_eq!(render(&apps, false).0, "app hello: ok\n");
    }

    #[test]
    fn an_empty_machine_source_is_none() {
        assert_eq!(machine_source(None), None);
        assert_eq!(machine_source(Some("")), None);
        assert_eq!(machine_source(Some("  ")), None);
        assert_eq!(
            machine_source(Some(" github:me/dotfiles?dir=nix ")),
            Some("github:me/dotfiles?dir=nix")
        );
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
