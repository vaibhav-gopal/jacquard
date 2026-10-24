//! The optional GitHub checks gate for app-input bumps (DESIGN.md §13.1):
//! a new upstream commit is bumped only once its checks passed. The rule is
//! Loom's `deploy.yml` gate: every check must actually have *passed*
//! (`success` or `skipped`); testing "not failure" would let a cancelled or
//! timed-out job through.
//!
//! tend: Jacquard / Daemons / Controller

use std::path::PathBuf;
use std::time::Duration;

use jacquard_nix::process::Command;
use serde_json::Value;

/// A commit's checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChecksStatus {
    /// All completed and passed.
    Passed,
    /// None yet, or some still running: ask again later.
    Pending(String),
    /// Something completed without passing: don't bump this commit.
    Failed(String),
}

/// Looks up a commit's checks.
pub trait Checks: Send + std::fmt::Debug {
    /// The checks of `sha` in `owner/repo`.
    fn status(&self, owner: &str, repo: &str, sha: &str) -> Result<ChecksStatus, String>;
}

/// Decide from a GitHub `check-runs` response.
pub fn decide(response: &Value) -> ChecksStatus {
    let runs = response
        .get("check_runs")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    if runs.is_empty() {
        return ChecksStatus::Pending("no checks reported yet".into());
    }
    let name = |r: &Value| {
        r.get("name")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_owned()
    };
    let running: Vec<String> = runs
        .iter()
        .filter(|r| r.get("status").and_then(Value::as_str) != Some("completed"))
        .map(name)
        .collect();
    if !running.is_empty() {
        return ChecksStatus::Pending(format!("still running: {}", running.join(", ")));
    }
    let blocking: Vec<String> = runs
        .iter()
        .filter_map(|r| {
            let c = r.get("conclusion").and_then(Value::as_str);
            (!matches!(c, Some("success" | "skipped")))
                .then(|| format!("{}={}", name(r), c.unwrap_or("incomplete")))
        })
        .collect();
    if blocking.is_empty() {
        ChecksStatus::Passed
    } else {
        ChecksStatus::Failed(format!("checks not green: {}", blocking.join(", ")))
    }
}

/// GitHub's REST API through `curl` (argv only). Private repositories need
/// a read-only token: `headers` names a file of extra request headers
/// (`Authorization: Bearer …`), passed as `curl -H @file` so the token
/// never appears in an argv.
#[derive(Debug, Clone)]
pub struct GithubChecks {
    /// API base, e.g. `https://api.github.com`.
    pub api: String,
    /// Optional header file.
    pub headers: Option<PathBuf>,
    /// Per-request timeout.
    pub timeout: Duration,
}

impl Checks for GithubChecks {
    fn status(&self, owner: &str, repo: &str, sha: &str) -> Result<ChecksStatus, String> {
        let url = format!(
            "{}/repos/{owner}/{repo}/commits/{sha}/check-runs?per_page=100",
            self.api.trim_end_matches('/')
        );
        let mut cmd = Command::new("curl")
            .args(["-fsSL", "-H", "Accept: application/vnd.github+json"])
            .timeout(self.timeout);
        if let Some(h) = &self.headers {
            cmd = cmd.arg("-H").arg(format!("@{}", h.display()));
        }
        let out = cmd
            .arg(&url)
            .run_checked()
            .map_err(|e| format!("GET {url}: {e}"))?;
        let v: Value = serde_json::from_slice(&out.stdout)
            .map_err(|e| format!("GET {url}: bad response: {e}"))?;
        Ok(decide(&v))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn runs(rs: &[(&str, &str, Option<&str>)]) -> Value {
        json!({ "check_runs": rs.iter().map(|(n, s, c)| json!({ "name": n, "status": s, "conclusion": c })).collect::<Vec<_>>() })
    }

    #[test]
    fn only_passed_checks_pass() {
        assert_eq!(
            decide(&runs(&[
                ("test", "completed", Some("success")),
                ("docs", "completed", Some("skipped"))
            ])),
            ChecksStatus::Passed
        );
        assert!(matches!(
            decide(&json!({ "check_runs": [] })),
            ChecksStatus::Pending(_)
        ));
        assert!(matches!(
            decide(&runs(&[("test", "in_progress", None)])),
            ChecksStatus::Pending(_)
        ));
        // Cancelled and timed-out are not passes.
        assert_eq!(
            decide(&runs(&[
                ("test", "completed", Some("success")),
                ("lint", "completed", Some("cancelled")),
                ("e2e", "completed", Some("timed_out"))
            ])),
            ChecksStatus::Failed("checks not green: lint=cancelled, e2e=timed_out".into())
        );
    }
}
