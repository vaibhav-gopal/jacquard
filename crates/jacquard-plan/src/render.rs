//! Human-readable renderings of plans and diffs.
//!
//! tend: Jacquard / Libraries / Plan

use std::fmt::Write as _;

use indexmap::IndexMap;

use crate::diff::{MachineStatus, PlanDiff, UnitChangeKind};
use crate::model::{Plan, Unit};

/// Render a plan as an aligned table, one row per unit.
///
/// `failed` lists machines whose evaluation failed (name → error); they are
/// shown after the planned machines so a partial plan stays readable.
pub fn render_table(plan: &Plan, failed: &IndexMap<String, String>) -> String {
    let mut rows: Vec<[String; 7]> = vec![[
        "MACHINE".into(),
        "PLATFORM".into(),
        "SYSTEM".into(),
        "ADDRESS".into(),
        "UNIT".into(),
        "KIND".into(),
        "DRV".into(),
    ]];
    for (name, m) in &plan.machines {
        let mut first = true;
        let head = |first: bool| -> [String; 4] {
            if first {
                [
                    name.clone(),
                    m.platform.to_string(),
                    m.system.clone(),
                    m.address.clone(),
                ]
            } else {
                Default::default()
            }
        };
        if m.units.is_empty() {
            let [a, b, c, d] = head(true);
            rows.push([a, b, c, d, "-".into(), "-".into(), "-".into()]);
        }
        for u in &m.units {
            let [a, b, c, d] = head(first);
            first = false;
            rows.push([a, b, c, d, u.id.clone(), u.kind().into(), drv_cell(u)]);
        }
    }

    let mut widths = [0usize; 7];
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    if let Some(src) = &plan.sources.machines {
        let _ = writeln!(out, "machines: {src}");
    }
    if let Some(src) = &plan.sources.deployments {
        let _ = writeln!(out, "deployments: {src}");
    }
    for row in &rows {
        let mut line = String::new();
        for (cell, w) in row.iter().zip(widths) {
            let _ = write!(line, "{cell:<w$}  ");
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    for (name, err) in failed {
        let _ = writeln!(out, "{name}: evaluation failed: {}", one_line(err));
    }
    out
}

fn drv_cell(u: &Unit) -> String {
    match (&u.drv_path, u.is_embedded()) {
        (Some(drv), false) => drv.clone(),
        (Some(drv), true) => format!("{drv} (embedded)"),
        (None, true) => "(embedded, not activated)".into(),
        (None, false) => "-".into(),
    }
}

/// Collapse a multi-line error to its most informative line.
fn one_line(err: &str) -> String {
    let lines: Vec<&str> = err
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines
        .iter()
        .rev()
        .find(|l| l.starts_with("error:"))
        .or(lines.last())
        .map_or_else(String::new, |l| (*l).to_owned())
}

/// Render a diff: per machine, `+` added, `-` removed, `~` changed units,
/// followed by the affected-units summary.
pub fn render_diff(diff: &PlanDiff) -> String {
    if diff.is_empty() {
        return "no changes\n".into();
    }
    let mut out = String::new();
    for (name, d) in &diff.machines {
        let status = match d.status {
            MachineStatus::Added => "added",
            MachineStatus::Removed => "removed",
            MachineStatus::Changed => "changed",
        };
        let _ = writeln!(out, "{name} ({status})");
        for m in &d.meta {
            let _ = writeln!(out, "  {}: {} -> {}", m.field, m.from, m.to);
        }
        let id_w = d.units.iter().map(|u| u.id.len()).max().unwrap_or(0);
        let kind_w = d.units.iter().map(|u| u.kind.len()).max().unwrap_or(0);
        for u in &d.units {
            let (sign, detail) = match &u.change {
                UnitChangeKind::Added { drv } => ('+', opt(drv)),
                UnitChangeKind::Removed { drv } => ('-', opt(drv)),
                UnitChangeKind::Changed { from, to } => {
                    ('~', format!("{} -> {}", opt(from), opt(to)))
                }
            };
            let embedded = if u.embedded { " (embedded)" } else { "" };
            let line = format!(
                "  {sign} {:<id_w$}  {:<kind_w$}  {detail}{embedded}",
                u.id, u.kind
            );
            out.push_str(line.trim_end());
            out.push('\n');
        }
    }
    let affected = diff.affected_units();
    if affected.is_empty() {
        out.push_str("affected: none\n");
    } else {
        out.push_str("affected:\n");
        for (name, ids) in &affected {
            let _ = writeln!(out, "  {name}: {}", ids.join(", "));
        }
    }
    out
}

fn opt(s: &Option<String>) -> String {
    s.clone().unwrap_or_else(|| "-".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::diff;

    #[test]
    fn table_is_aligned_and_lists_failures() {
        let plan = Plan::from_json(crate::model::tests::DESIGN_EXAMPLE).unwrap();
        let failed = IndexMap::from([(
            "vgbroken".to_string(),
            "evaluating…\nerror: attribute 'foo' missing\n  at x.nix:1".to_string(),
        )]);
        let table = render_table(&plan, &failed);
        let expected = "\
machines: github:vaibhav-gopal/dotfiles?dir=nix@abc
deployments: github:vaibhav-gopal/vg-deployments@def
MACHINE    PLATFORM  SYSTEM          ADDRESS    UNIT        KIND    DRV
vgnixmini  nixos     x86_64-linux    vgnixmini  system      nixos   /nix/store/aaaa-nixos-system.drv
                                                app:alfred  app     /nix/store/bbbb-alfred.drv
vgmacbook  darwin    aarch64-darwin  vgmacbook  system      darwin  /nix/store/cccc-darwin-system.drv
                                                agent       agent   /nix/store/dddd-agent.drv
vgbroken: evaluation failed: error: attribute 'foo' missing
";
        assert_eq!(table, expected);
    }

    #[test]
    fn diff_rendering() {
        let old = Plan::from_json(crate::model::tests::DESIGN_EXAMPLE).unwrap();
        let mut new = old.clone();
        let mini = &mut new.machines["vgnixmini"];
        mini.units[0].drv_path = Some("/nix/store/eeee-nixos-system.drv".into());
        mini.units.remove(1);
        new.machines.shift_remove("vgmacbook");
        let text = render_diff(&diff(&old, &new));
        let expected = "\
vgnixmini (changed)
  ~ system      nixos  /nix/store/aaaa-nixos-system.drv -> /nix/store/eeee-nixos-system.drv
  - app:alfred  app    /nix/store/bbbb-alfred.drv
vgmacbook (removed)
  - system  darwin  /nix/store/cccc-darwin-system.drv
  - agent   agent   /nix/store/dddd-agent.drv
affected:
  vgnixmini: system
";
        assert_eq!(text, expected);
        assert_eq!(render_diff(&diff(&old, &old)), "no changes\n");
    }
}
