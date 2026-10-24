//! Git operations: clean worktrees per source, commits, rebase-or-abort.
//! Writes only to the deployments repo; the machine source is read-only
//! (DESIGN.md §13.1, §16).
//!
//! Every call is `git` with an argv array through `jacquard_nix::process`
//! (timeout, captured output). Pushes and fetches authenticate with the
//! deployments repo's deploy key ([`Repo::with_ssh_key`]) and never prompt.
//!
//! tend: Jacquard / Libraries / Git

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use jacquard_nix::process::{Command, Output, RunError};

/// Default timeout per git call (fetches and pushes go over the network).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

/// The identity Jacquard commits as.
const AUTHOR: (&str, &str) = ("Jacquard", "jacquard@localhost");

/// Errors from a git call.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// The call didn't run or exited non-zero.
    #[error(transparent)]
    Run(#[from] RunError),
    /// A deploy-key path `GIT_SSH_COMMAND` can't carry safely.
    #[error("deploy key path {0:?} must not contain a single quote or newline")]
    BadKeyPath(PathBuf),
    /// Anything else (e.g. writing a fixture file).
    #[error("{0}")]
    Other(String),
}

impl GitError {
    /// git's own message (stderr) when the call failed, else the error.
    pub fn detail(&self) -> String {
        match self {
            Self::Run(RunError::Failed { stderr, .. }) => stderr.trim().to_owned(),
            other => other.to_string(),
        }
    }
}

/// How [`Repo::push_or_rebase`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Push {
    /// Pushed; `rebased` if the branch had moved and the commits were
    /// replayed onto it first.
    Pushed {
        /// Whether a rebase happened.
        rebased: bool,
    },
    /// The branch moved and the rebase conflicted; it was aborted, so the
    /// local commits are as they were (not pushed).
    Conflict(String),
    /// The push failed for another reason (auth, network, a race after
    /// rebasing).
    Rejected(String),
}

/// A local clone.
#[derive(Debug, Clone)]
pub struct Repo {
    dir: PathBuf,
    ssh_key: Option<PathBuf>,
    timeout: Duration,
}

impl Repo {
    /// The repository at `dir` (not checked).
    pub fn open(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            ssh_key: None,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Authenticate network operations with this SSH key only (the
    /// deployments repo's deploy key).
    pub fn with_ssh_key(mut self, key: impl Into<PathBuf>) -> Result<Self, GitError> {
        let key = key.into();
        if key.to_string_lossy().contains(['\'', '\n']) {
            return Err(GitError::BadKeyPath(key));
        }
        self.ssh_key = Some(key);
        Ok(self)
    }

    /// Per-call timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// The working tree.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Clone `url` into `dir` on `branch`, or open it if it's already a
    /// clone.
    pub fn clone_or_open(
        url: &str,
        dir: impl Into<PathBuf>,
        branch: &str,
        ssh_key: Option<&Path>,
    ) -> Result<Self, GitError> {
        let mut repo = Self::open(dir);
        if let Some(k) = ssh_key {
            repo = repo.with_ssh_key(k)?;
        }
        if !repo.dir.join(".git").exists() {
            let parent = repo.dir.parent().unwrap_or(Path::new(".")).to_owned();
            repo.base_command(&parent)
                .args(["clone", "--quiet", "--branch", branch, "--", url])
                .arg(repo.dir.as_os_str())
                .run_checked()?;
        }
        Ok(repo)
    }

    /// The SSH command for the deploy key. git runs `GIT_SSH_COMMAND`
    /// through a shell, so the path is single-quoted, and paths that could
    /// break out are refused by [`Repo::with_ssh_key`].
    pub fn ssh_command(&self) -> Option<String> {
        self.ssh_key.as_ref().map(|k| {
            format!(
                "ssh -i '{}' -o IdentitiesOnly=yes -o BatchMode=yes",
                k.display()
            )
        })
    }

    fn base_command(&self, cwd: &Path) -> Command {
        let cmd = Command::new("git")
            .current_dir(cwd)
            .timeout(self.timeout)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", AUTHOR.0)
            .env("GIT_AUTHOR_EMAIL", AUTHOR.1)
            .env("GIT_COMMITTER_NAME", AUTHOR.0)
            .env("GIT_COMMITTER_EMAIL", AUTHOR.1);
        match self.ssh_command() {
            Some(ssh) => cmd.env("GIT_SSH_COMMAND", ssh),
            None => cmd,
        }
    }

    /// `git <args>` in the working tree.
    pub fn command<I, S>(&self, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.base_command(&self.dir).args(args)
    }

    fn run<I, S>(&self, args: I) -> Result<Output, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(self.command(args).run_checked()?)
    }

    fn text<I, S>(&self, args: I) -> Result<String, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(self.run(args)?.stdout_lossy().trim().to_owned())
    }

    /// The commit `HEAD` points at.
    pub fn head(&self) -> Result<String, GitError> {
        self.text(["rev-parse", "HEAD"])
    }

    /// The checked-out branch (`HEAD` if detached).
    pub fn branch(&self) -> Result<String, GitError> {
        self.text(["rev-parse", "--abbrev-ref", "HEAD"])
    }

    /// `git fetch origin <branch>`.
    pub fn fetch(&self, branch: &str) -> Result<(), GitError> {
        self.run(["fetch", "--quiet", "origin", branch])?;
        Ok(())
    }

    /// The fetched tip of `origin/<branch>`.
    pub fn remote_head(&self, branch: &str) -> Result<String, GitError> {
        self.text(["rev-parse", &format!("refs/remotes/origin/{branch}")])
    }

    /// A clean worktree at the tip of `origin/<branch>`, on `branch`:
    /// fetch, hard reset, and remove anything untracked. Returns the
    /// commit.
    pub fn sync(&self, branch: &str) -> Result<String, GitError> {
        self.fetch(branch)?;
        let remote = format!("origin/{branch}");
        self.run(["checkout", "--quiet", "--force", "-B", branch, &remote])?;
        self.reset_hard(&remote)?;
        self.run(["clean", "--quiet", "-fdx"])?;
        self.head()
    }

    /// `git reset --hard <rev>`.
    pub fn reset_hard(&self, rev: &str) -> Result<(), GitError> {
        self.run(["reset", "--quiet", "--hard", rev])?;
        Ok(())
    }

    /// Paths that differ from `HEAD` in the worktree or index, untracked
    /// files included (the stage guard's file half).
    pub fn changed_paths(&self) -> Result<Vec<String>, GitError> {
        let out = self.run(["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
        let text = out.stdout_lossy();
        let mut paths = Vec::new();
        let mut entries = text.split('\0').filter(|e| !e.is_empty());
        while let Some(e) = entries.next() {
            let (status, path) = e.split_at_checked(3).unwrap_or(("", e));
            paths.push(path.to_owned());
            // Renames and copies carry the source path as the next entry.
            if status.starts_with(['R', 'C']) {
                if let Some(from) = entries.next() {
                    paths.push(from.to_owned());
                }
            }
        }
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    /// Paths staged for the next commit.
    pub fn staged(&self) -> Result<Vec<String>, GitError> {
        Ok(self
            .text(["diff", "--cached", "--name-only"])?
            .lines()
            .map(str::to_owned)
            .collect())
    }

    /// `git add -- <paths>`.
    pub fn add(&self, paths: &[&str]) -> Result<(), GitError> {
        self.run(["add", "--"].iter().chain(paths))?;
        Ok(())
    }

    /// Commit what is staged; returns the new commit.
    pub fn commit(&self, message: &str) -> Result<String, GitError> {
        self.run(["commit", "--quiet", "--no-verify", "-m", message])?;
        self.head()
    }

    /// A file's content at `rev`, if it exists there.
    pub fn show(&self, rev: &str, path: &str) -> Result<Option<String>, GitError> {
        let out = self.command(["show", &format!("{rev}:{path}")]).run()?;
        Ok(out.status.success().then(|| out.stdout_lossy()))
    }

    /// Up to `limit` commits that touched `path`, newest first.
    pub fn log_path(&self, path: &str, limit: usize) -> Result<Vec<String>, GitError> {
        Ok(self
            .text(["log", "--format=%H", "-n", &limit.to_string(), "--", path])?
            .lines()
            .map(str::to_owned)
            .collect())
    }

    /// Push `HEAD` to `origin/<branch>`. If the branch moved, fetch and
    /// rebase onto it and push once more; a conflicting rebase is aborted
    /// (DESIGN.md §13.5: rebase if `main` moved, abandon on conflict).
    /// The caller resets to its pre-change commit on anything but
    /// [`Push::Pushed`] (Loom's reset-on-push-failure).
    pub fn push_or_rebase(&self, branch: &str) -> Result<Push, GitError> {
        let refspec = format!("HEAD:refs/heads/{branch}");
        let first = self
            .command(["push", "--quiet", "origin", &refspec])
            .run()?;
        if first.status.success() {
            return Ok(Push::Pushed { rebased: false });
        }
        self.fetch(branch)?;
        let onto = format!("origin/{branch}");
        let rebase = self.command(["rebase", "--quiet", &onto]).run()?;
        if !rebase.status.success() {
            // Best effort: if the abort fails too, the caller's reset cleans up.
            let _ = self.command(["rebase", "--abort"]).run();
            return Ok(Push::Conflict(
                format!("{}{}", rebase.stdout_lossy(), rebase.stderr_lossy())
                    .trim()
                    .to_owned(),
            ));
        }
        let second = self
            .command(["push", "--quiet", "origin", &refspec])
            .run()?;
        if second.status.success() {
            Ok(Push::Pushed { rebased: true })
        } else {
            Ok(Push::Rejected(second.stderr_lossy().trim().to_owned()))
        }
    }
}

/// The commit `reference` (a branch name, a full ref, or `None` for
/// `HEAD`) points at in the repository at `url`, without cloning it
/// (`git ls-remote`; DESIGN.md §13.1 polling).
pub fn ls_remote(
    url: &str,
    reference: Option<&str>,
    timeout: Duration,
) -> Result<Option<String>, GitError> {
    let want = match reference {
        None => "HEAD".to_owned(),
        Some(r) if r.starts_with("refs/") => r.to_owned(),
        Some(r) => format!("refs/heads/{r}"),
    };
    let out = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["ls-remote", "--", url, &want])
        .timeout(timeout)
        .run_checked()?;
    Ok(out
        .stdout_lossy()
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .find(|(_, r)| *r == want)
        .map(|(sha, _)| sha.to_owned()))
}

/// Test fixtures: throwaway repositories (also used by the controller's
/// pipeline tests, through the `testing` feature).
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use std::path::{Path, PathBuf};

    use super::{GitError, Repo};

    /// A fresh empty directory under the system temp dir.
    pub fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jacquard-git-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn write(dir: &Path, files: &[(&str, &str)]) -> Result<(), GitError> {
        for (path, text) in files {
            std::fs::write(dir.join(path), text).map_err(|e| GitError::Other(e.to_string()))?;
        }
        Ok(())
    }

    /// A bare `<root>/origin.git` with one commit on `main` holding
    /// `files`, and a clone of it at `<root>/<clone>`.
    pub fn origin_with(
        root: &Path,
        files: &[(&str, &str)],
        clone: &str,
    ) -> Result<(PathBuf, Repo), GitError> {
        let origin = root.join("origin.git");
        let seed = Repo::open(root.join("seed"));
        std::fs::create_dir_all(seed.dir()).map_err(|e| GitError::Other(e.to_string()))?;
        Repo::open(root).run(["init", "--quiet", "--bare", "-b", "main", "origin.git"])?;
        seed.run(["init", "--quiet", "-b", "main"])?;
        seed.run(["config", "core.autocrlf", "false"])?;
        write(seed.dir(), files)?;
        seed.run(["add", "-A"])?;
        seed.commit("initial")?;
        seed.run(["remote", "add", "origin", &origin.display().to_string()])?;
        seed.run(["push", "--quiet", "origin", "main"])?;
        let clone = another_clone(root, &origin, clone)?;
        Ok((origin, clone))
    }

    /// Another clone of `origin` at `<root>/<name>` (e.g. a human pushing).
    pub fn another_clone(root: &Path, origin: &Path, name: &str) -> Result<Repo, GitError> {
        let repo =
            Repo::clone_or_open(&origin.display().to_string(), root.join(name), "main", None)?;
        repo.run(["config", "core.autocrlf", "false"])?;
        Ok(repo)
    }

    /// Write `files`, commit everything and push to `origin/main`.
    pub fn commit_and_push(
        repo: &Repo,
        files: &[(&str, &str)],
        msg: &str,
    ) -> Result<String, GitError> {
        write(repo.dir(), files)?;
        repo.run(["add", "-A"])?;
        let sha = repo.commit(msg)?;
        repo.run(["push", "--quiet", "origin", "HEAD:refs/heads/main"])?;
        Ok(sha)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    fn read(repo: &Repo, path: &str) -> String {
        std::fs::read_to_string(repo.dir().join(path)).unwrap()
    }

    #[test]
    fn sync_changes_commit_and_history() {
        let root = temp_dir("basic");
        let (_, repo) =
            origin_with(&root, &[("flake.lock", "v1\n"), ("a", "a\n")], "work").unwrap();
        let first = repo.sync("main").unwrap();
        assert_eq!(repo.branch().unwrap(), "main");
        assert!(repo.changed_paths().unwrap().is_empty());

        std::fs::write(repo.dir().join("flake.lock"), "v2\n").unwrap();
        std::fs::write(repo.dir().join("new"), "x").unwrap();
        assert_eq!(repo.changed_paths().unwrap(), ["flake.lock", "new"]);
        // sync throws local edits and untracked files away.
        assert_eq!(repo.sync("main").unwrap(), first);
        assert!(repo.changed_paths().unwrap().is_empty());
        assert_eq!(read(&repo, "flake.lock"), "v1\n");

        std::fs::write(repo.dir().join("flake.lock"), "v2\n").unwrap();
        repo.add(&["flake.lock"]).unwrap();
        assert_eq!(repo.staged().unwrap(), ["flake.lock"]);
        let second = repo.commit("chore: update x").unwrap();
        assert_ne!(first, second);
        assert_eq!(
            repo.log_path("flake.lock", 10).unwrap(),
            [second.clone(), first.clone()]
        );
        assert_eq!(
            repo.show(&first, "flake.lock").unwrap().as_deref(),
            Some("v1\n")
        );
        assert_eq!(repo.show(&first, "missing").unwrap(), None);
        assert_eq!(
            repo.push_or_rebase("main").unwrap(),
            Push::Pushed { rebased: false }
        );
        repo.fetch("main").unwrap();
        assert_eq!(repo.remote_head("main").unwrap(), second);
    }

    #[test]
    fn rebases_when_main_moved_and_aborts_on_conflict() {
        let root = temp_dir("rebase");
        let (origin, ours) = origin_with(
            &root,
            &[("flake.lock", "v1\n"), ("placement.toml", "p1\n")],
            "ours",
        )
        .unwrap();
        let human = another_clone(&root, &origin, "human").unwrap();
        ours.sync("main").unwrap();

        // Someone else changed another file: rebase and push.
        commit_and_push(&human, &[("placement.toml", "p2\n")], "placement").unwrap();
        std::fs::write(ours.dir().join("flake.lock"), "v2\n").unwrap();
        ours.add(&["flake.lock"]).unwrap();
        ours.commit("chore: update hello").unwrap();
        assert_eq!(
            ours.push_or_rebase("main").unwrap(),
            Push::Pushed { rebased: true }
        );
        assert_eq!(read(&ours, "placement.toml"), "p2\n");
        ours.fetch("main").unwrap();
        assert_eq!(ours.head().unwrap(), ours.remote_head("main").unwrap());

        // Someone else changed the lock too: conflict, aborted, not pushed.
        human.sync("main").unwrap();
        commit_and_push(&human, &[("flake.lock", "v3-human\n")], "manual bump").unwrap();
        let before = ours.head().unwrap();
        std::fs::write(ours.dir().join("flake.lock"), "v3-ours\n").unwrap();
        ours.add(&["flake.lock"]).unwrap();
        let mine = ours.commit("chore: update hello").unwrap();
        match ours.push_or_rebase("main").unwrap() {
            Push::Conflict(why) => assert!(why.contains("flake.lock"), "{why}"),
            other => panic!("expected a conflict, got {other:?}"),
        }
        // The rebase was aborted: our commit is intact and unpushed.
        assert_eq!(ours.head().unwrap(), mine);
        assert!(ours.changed_paths().unwrap().is_empty());
        ours.reset_hard(&before).unwrap();
        assert_eq!(
            ours.sync("main").unwrap(),
            ours.remote_head("main").unwrap()
        );
        assert_eq!(read(&ours, "flake.lock"), "v3-human\n");
    }

    #[test]
    fn ls_remote_reads_heads() {
        let root = temp_dir("ls-remote");
        let (origin, repo) = origin_with(&root, &[("a", "1")], "work").unwrap();
        let url = origin.display().to_string();
        let head = repo.head().unwrap();
        let t = Duration::from_secs(30);
        assert_eq!(ls_remote(&url, None, t).unwrap(), Some(head.clone()));
        assert_eq!(
            ls_remote(&url, Some("main"), t).unwrap(),
            Some(head.clone())
        );
        assert_eq!(
            ls_remote(&url, Some("refs/heads/main"), t).unwrap(),
            Some(head)
        );
        assert_eq!(ls_remote(&url, Some("nope"), t).unwrap(), None);
        assert!(ls_remote(&root.join("missing").display().to_string(), None, t).is_err());
    }

    #[test]
    fn deploy_key_goes_into_the_ssh_command() {
        let repo = Repo::open("/x").with_ssh_key("/run/keys/deploy").unwrap();
        assert_eq!(
            repo.ssh_command().as_deref(),
            Some("ssh -i '/run/keys/deploy' -o IdentitiesOnly=yes -o BatchMode=yes")
        );
        let envs: Vec<String> = repo
            .command(["status"])
            .get_envs()
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(envs.contains(&"GIT_SSH_COMMAND".to_owned()));
        assert!(matches!(
            Repo::open("/x").with_ssh_key("/k'; rm -rf /"),
            Err(GitError::BadKeyPath(_))
        ));
        assert_eq!(Repo::open("/x").ssh_command(), None);
    }
}
