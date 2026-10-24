//! `jacquard place <app> <machine>`: put an app on a machine by editing the
//! deployments repo's `placement.toml` (DESIGN.md §6, §18).
//!
//! The edit is minimal and keeps formatting and comments (`toml_edit`):
//! an existing `[apps.<app>]` table only has its `machine` replaced; a new
//! one is appended with just `machine` (and `source`, if given). Run
//! `jacquard check --fix-lock` afterwards to assign the app's ports.
//!
//! tend: Jacquard / CLI

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use toml_edit::{DocumentMut, Item, Table, value};

use super::Result;

/// Arguments for `jacquard place`.
#[derive(Debug, clap::Args)]
pub(crate) struct PlaceArgs {
    /// The app's placement key (`[apps.<app>]`).
    pub(crate) app: String,

    /// The machine to run it on.
    pub(crate) machine: String,

    /// The deployments repo.
    #[arg(long, default_value = ".", value_name = "DIR")]
    pub(crate) dir: PathBuf,

    /// For a new placement: the flake input providing the app [default:
    /// the placement key, or `apps/<app>.nix`].
    #[arg(long, value_name = "INPUT")]
    pub(crate) source: Option<String>,
}

/// A TOML bare key we accept for app and machine names.
fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// What [`place`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    /// A new `[apps.<app>]` table.
    Added,
    /// `machine` changed from the old value.
    Moved(String),
    /// Already there.
    Unchanged,
}

/// Place `app` on `machine` in the placement text.
pub(crate) fn place(
    text: &str,
    app: &str,
    machine: &str,
    source: Option<&str>,
) -> std::result::Result<(String, Change), String> {
    for (what, s) in [("app", app), ("machine", machine)] {
        if !valid_name(s) {
            return Err(format!("{what} name {s:?}: use letters, digits, - and _"));
        }
    }
    let mut doc: DocumentMut = text.parse().map_err(|e| format!("placement.toml: {e}"))?;
    let apps = doc
        .entry("apps")
        .or_insert_with(|| {
            let mut t = Table::new();
            t.set_implicit(true);
            Item::Table(t)
        })
        .as_table_mut()
        .ok_or("placement.toml: `apps` is not a table")?;
    let change = match apps.get_mut(app) {
        Some(item) => {
            let t = item
                .as_table_like_mut()
                .ok_or_else(|| format!("placement.toml: apps.{app} is not a table"))?;
            let old = t.get("machine").and_then(Item::as_str).map(str::to_owned);
            if old.as_deref() == Some(machine) {
                Change::Unchanged
            } else {
                match t.get_mut("machine") {
                    // Replace the value only: its key, comments and position stay.
                    Some(item) if item.is_value() => {
                        let decor = item.as_value().map(|v| v.decor().clone());
                        *item = value(machine);
                        if let (Some(d), Some(v)) = (decor, item.as_value_mut()) {
                            *v.decor_mut() = d;
                        }
                    }
                    _ => {
                        t.insert("machine", value(machine));
                    }
                }
                old.map_or(Change::Added, Change::Moved)
            }
        }
        None => {
            let mut t = Table::new();
            if let Some(s) = source {
                t.insert("source", value(s));
            }
            t.insert("machine", value(machine));
            apps.insert(app, Item::Table(t));
            Change::Added
        }
    };
    Ok((doc.to_string(), change))
}

pub(crate) fn run(args: &PlaceArgs) -> Result<ExitCode> {
    let file = args.dir.join("placement.toml");
    let text = match fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", file.display()).into()),
    };
    let (new, change) = place(&text, &args.app, &args.machine, args.source.as_deref())?;
    match &change {
        Change::Unchanged => println!("{} already runs on {}", args.app, args.machine),
        Change::Added => println!("placed {} on {}", args.app, args.machine),
        Change::Moved(from) => println!("moved {} from {from} to {}", args.app, args.machine),
    }
    if change != Change::Unchanged {
        fs::write(&file, new).map_err(|e| format!("{}: {e}", file.display()))?;
        println!(
            "next: `jacquard check {} --fix-lock` assigns its ports",
            args.dir.display()
        );
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLACEMENT: &str = r#"# What runs where.

[tailnet]
domain = "example.ts.net"

[apps.hello]
source = "hello"        # flake input
machine = "demo"   # the box under the desk
runtime = "native"

[apps.hello.routes.web]
expose = "tailnet"
"#;

    #[test]
    fn moves_an_app_keeping_comments() {
        let (out, change) = place(PLACEMENT, "hello", "vgnixmini", None).unwrap();
        assert_eq!(change, Change::Moved("demo".into()));
        assert_eq!(
            out,
            PLACEMENT.replace(r#"machine = "demo""#, r#"machine = "vgnixmini""#)
        );
        let (again, change) = place(&out, "hello", "vgnixmini", None).unwrap();
        assert_eq!((again.as_str(), change), (out.as_str(), Change::Unchanged));
    }

    #[test]
    fn adds_a_new_placement_at_the_end() {
        let (out, change) = place(PLACEMENT, "alfred", "vgnixmini", Some("alfred")).unwrap();
        assert_eq!(change, Change::Added);
        assert!(out.starts_with(PLACEMENT), "{out}");
        assert!(
            out.ends_with("[apps.alfred]\nsource = \"alfred\"\nmachine = \"vgnixmini\"\n"),
            "{out}"
        );
        let doc: toml_edit::DocumentMut = out.parse().unwrap();
        assert_eq!(doc["apps"]["hello"]["machine"].as_str(), Some("demo"));

        let (fresh, _) = place("", "a", "m", None).unwrap();
        assert_eq!(fresh, "[apps.a]\nmachine = \"m\"\n");
        let (unplaced, change) = place("[apps.a]\nsource = \"x\"\n", "a", "m", None).unwrap();
        assert_eq!(change, Change::Added);
        assert_eq!(unplaced, "[apps.a]\nsource = \"x\"\nmachine = \"m\"\n");
    }

    #[test]
    fn refuses_bad_names_and_shapes() {
        assert!(place(PLACEMENT, "a.b", "m", None).is_err());
        assert!(place(PLACEMENT, "a", "m\"x", None).is_err());
        assert!(place("apps = 3\n", "a", "m", None).is_err());
        assert!(place("[apps]\na = 1\n", "a", "m", None).is_err());
        assert!(place("not toml [", "a", "m", None).is_err());
    }
}
