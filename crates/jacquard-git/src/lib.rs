//! Git operations: clean worktrees per source, commits, rebase-or-abort.
//! Writes only to the deployments repo; the machine source is read-only
//! (DESIGN.md §13.1, §13.2, §13.5, §16).
//!
//! Generic primitives over the `git` CLI (argv only, through
//! `jacquard_nix::process`), for the bump pipeline (M4):
//!
//! - [`Repo::worktree_add`]: a clean, detached worktree at a revision, so a
//!   bump never touches the main checkout.
//! - [`Worktree::changed_files`] + [`Worktree::commit`]: commit exactly the
//!   allowed paths; anything else changed is refused (the stage guard's
//!   file-level half; the lock-node half lives in `jacquard-nix`).
//! - [`Worktree::rebase_or_abort`]: replay local commits onto a moved
//!   upstream, or abort and leave the worktree as it was on conflict.
//! - [`Worktree::push`]: push `HEAD` to a ref; the caller resets on failure.

use std::path::{Path, PathBuf};
use std::time::Duration;

use jacquard_nix::process::{Command, RunError};

/// Default timeout for one git call (fetches can be slow).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Git errors.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// git failed or couldn't run.
    #[error(transparent)]
    Run(#[from] RunError),
    /// A commit would include files outside the allowed set.
    #[error("refusing to commit: unexpected changes in {0:?}")]
    Unexpected(Vec<String>),
    /// Nothing to commit.
    #[error("nothing to commit")]
    NothingToCommit,
    /// An argument git would misparse (leading `-`, NUL, empty).
    #[error("invalid git argument {0:?}")]
    InvalidArg(String),
}

/// Who commits (applied with `-c user.name/-c user.email`, so no global git
/// config is needed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author {
    /// `user.name`.
    pub name: String,
    /// `user.email`.
    pub email: String,
}

impl Default for Author {
    fn default() -> Self {
        Self {
            name: "Jacquard".into(),
            email: "jacquard@localhost".into(),
        }
    }
}

impl Author {
    fn config(&self) -> [String; 4] {
        [
            "-c".into(),
            format!("user.name={}", self.name),
            "-c".into(),
            format!("user.email={}", self.email),
        ]
    }
}

/// How [`Worktree::rebase_or_abort`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rebase {
    /// Local commits now sit on top of the upstream; the new `HEAD`.
    Rebased(String),
    /// Conflict: the rebase was aborted and `HEAD` is unchanged. The
    /// conflicting paths.
    Aborted(Vec<String>),
}

fn check_arg(s: &str) -> Result<&str, GitError> {
    if s.is_empty() || s.starts_with('-') || s.contains('\0') {
        Err(GitError::InvalidArg(s.to_owned()))
    } else {
        Ok(s)
    }
}

/// A git command runner bound to a directory.
#[derive(Debug, Clone)]
struct Git {
    program: String,
    dir: PathBuf,
    timeout: Duration,
}

impl Git {
    fn command<S: AsRef<str>>(&self, args: &[S]) -> Command {
        Command::new(&self.program)
            .arg("-C")
            .arg(&self.dir)
            // Never prompt, never page, never sign with the user's setup.
            .args(["-c", "core.pager=cat", "-c", "commit.gpgsign=false"])
            .args(args.iter().map(AsRef::as_ref))
            .env("GIT_TERMINAL_PROMPT", "0")
            .timeout(self.timeout)
    }

    fn run<S: AsRef<str>>(&self, args: &[S]) -> Result<String, GitError> {
        let out = self.command(args).run_checked()?;
        Ok(out.stdout_lossy().trim_end().to_owned())
    }

    fn ok<S: AsRef<str>>(&self, args: &[S]) -> Result<bool, GitError> {
        Ok(self.command(args).run()?.status.success())
    }
}

/// A repository (the deployments repo's main checkout or a bare clone).
#[derive(Debug, Clone)]
pub struct Repo {
    git: Git,
}

impl Repo {
    /// The repository at `dir`.
    pub fn open(dir: impl Into<PathBuf>) -> Self {
        Self {
            git: Git {
                program: "git".into(),
                dir: dir.into(),
                timeout: DEFAULT_TIMEOUT,
            },
        }
    }

    /// Use this `git` executable.
    pub fn with_program(mut self, program: impl Into<String>) -> Self {
        self.git.program = program.into();
        self
    }

    /// Per-call timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.git.timeout = timeout;
        self
    }

    /// The repository directory.
    pub fn dir(&self) -> &Path {
        &self.git.dir
    }

    /// `git fetch <remote> <branch>`; it also updates `<remote>/<branch>`,
    /// which worktrees see (`FETCH_HEAD` is per worktree).
    pub fn fetch(&self, remote: &str, refspec: &str) -> Result<(), GitError> {
        self.git
            .run(&["fetch", "--quiet", check_arg(remote)?, check_arg(refspec)?])?;
        Ok(())
    }

    /// The commit `rev` names.
    pub fn rev_parse(&self, rev: &str) -> Result<String, GitError> {
        let spec = format!("{}^{{commit}}", check_arg(rev)?);
        self.git.run(&["rev-parse", "--verify", "--quiet", &spec])
    }

    /// A clean worktree at `path`, detached at `rev`. An existing worktree
    /// at `path` is removed first (it is Jacquard's scratch space).
    pub fn worktree_add(&self, path: &Path, rev: &str) -> Result<Worktree, GitError> {
        let rev = check_arg(rev)?;
        if path.exists() {
            self.worktree_remove(path)?;
        }
        let p = path.to_string_lossy();
        self.git
            .run(&["worktree", "add", "--quiet", "--detach", "--", &p, rev])?;
        Ok(Worktree {
            git: Git {
                dir: path.to_owned(),
                ..self.git.clone()
            },
        })
    }

    /// Remove the worktree at `path` (discarding its changes) and prune.
    pub fn worktree_remove(&self, path: &Path) -> Result<(), GitError> {
        let p = path.to_string_lossy();
        // Not registered (e.g. a leftover directory): remove it ourselves.
        if !self.git.ok(&["worktree", "remove", "--force", "--", &p])? && path.exists() {
            std::fs::remove_dir_all(path).map_err(|source| RunError::Io {
                command: format!("rm -rf {p}"),
                source,
            })?;
        }
        self.git.run(&["worktree", "prune"])?;
        Ok(())
    }
}

/// A worktree Jacquard owns (or any checkout it may commit in).
#[derive(Debug, Clone)]
pub struct Worktree {
    git: Git,
}

impl Worktree {
    /// Treat the checkout of `repo` itself as the worktree.
    pub fn of(repo: &Repo) -> Self {
        Self {
            git: repo.git.clone(),
        }
    }

    /// Its directory.
    pub fn dir(&self) -> &Path {
        &self.git.dir
    }

    /// The `HEAD` commit.
    pub fn head(&self) -> Result<String, GitError> {
        self.git.run(&["rev-parse", "HEAD"])
    }

    /// Paths with uncommitted changes (tracked or not), relative to the
    /// worktree root, sorted.
    pub fn changed_files(&self) -> Result<Vec<String>, GitError> {
        let out = self
            .git
            .run(&["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
        let mut files = Vec::new();
        let mut entries = out.split('\0').filter(|e| !e.is_empty());
        while let Some(e) = entries.next() {
            let (status, path) = e.split_at(e.len().min(3));
            files.push(path.to_owned());
            // A rename or copy is followed by its source path.
            if status.starts_with(['R', 'C']) {
                if let Some(src) = entries.next() {
                    files.push(src.to_owned());
                }
            }
        }
        files.sort();
        files.dedup();
        Ok(files)
    }

    /// Commit the changes to `allowed` paths with `message`. Refuses (and
    /// commits nothing) if anything else changed, or if nothing did.
    /// Returns the new commit.
    pub fn commit(
        &self,
        allowed: &[&str],
        message: &str,
        author: &Author,
    ) -> Result<String, GitError> {
        let changed = self.changed_files()?;
        let unexpected: Vec<String> = changed
            .iter()
            .filter(|f| !allowed.contains(&f.as_str()))
            .cloned()
            .collect();
        if !unexpected.is_empty() {
            return Err(GitError::Unexpected(unexpected));
        }
        if changed.is_empty() {
            return Err(GitError::NothingToCommit);
        }
        let mut add = vec!["add".to_owned(), "--".to_owned()];
        add.extend(changed);
        self.git.run(&add)?;
        let mut commit = author.config().to_vec();
        commit.extend(
            ["commit", "--quiet", "--no-verify", "-m", message]
                .iter()
                .map(|s| (*s).to_owned()),
        );
        self.git.run(&commit)?;
        self.head()
    }

    /// Rebase local commits onto `upstream` (a commit or ref). On conflict
    /// the rebase is aborted, leaving `HEAD` and the tree as they were.
    pub fn rebase_or_abort(&self, upstream: &str, author: &Author) -> Result<Rebase, GitError> {
        let mut rebase = author.config().to_vec();
        rebase.extend([
            "rebase".into(),
            "--quiet".into(),
            check_arg(upstream)?.into(),
        ]);
        let cmd = self.git.command(&rebase);
        let out = cmd.run()?;
        if out.status.success() {
            return Ok(Rebase::Rebased(self.head()?));
        }
        let conflicts = self
            .git
            .run(&["diff", "--name-only", "--diff-filter=U"])
            .unwrap_or_default();
        // No rebase in progress: it never started (bad upstream, dirty tree).
        if !self.git.ok(&["rebase", "--abort"])? {
            return Err(RunError::Failed {
                command: cmd.to_string(),
                code: out.status.code(),
                stderr: out.stderr_lossy(),
            }
            .into());
        }
        Ok(Rebase::Aborted(
            conflicts
                .lines()
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect(),
        ))
    }

    /// `git push <remote> HEAD:<dst>`. `Ok(false)` if the remote refused
    /// (e.g. not a fast-forward): fetch, rebase and retry, or give up.
    pub fn push(&self, remote: &str, dst: &str) -> Result<bool, GitError> {
        let refspec = format!("HEAD:{}", check_arg(dst)?);
        self.git
            .ok(&["push", "--quiet", check_arg(remote)?, &refspec])
    }

    /// Discard everything uncommitted and move `HEAD` to `rev`.
    pub fn reset_hard(&self, rev: &str) -> Result<(), GitError> {
        self.git
            .run(&["reset", "--quiet", "--hard", check_arg(rev)?])?;
        self.git.run(&["clean", "-fdq"])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// A fresh directory with an `origin` bare repo and a clone `main`
    /// holding one commit of `flake.lock` and `placement.toml`.
    fn setup(name: &str) -> (PathBuf, Repo) {
        let root = std::env::temp_dir().join(format!("jacquard-git-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "init.defaultBranch=main"])
                .args(args)
                .run_checked();
            assert!(out.is_ok(), "{args:?}: {out:?}");
        };
        git(&root, &["init", "--quiet", "--bare", "origin"]);
        git(&root, &["clone", "--quiet", "origin", "main"]);
        let repo = Repo::open(root.join("main"));
        fs::write(repo.dir().join("flake.lock"), "a\nb\nc\n").unwrap();
        fs::write(repo.dir().join("placement.toml"), "x = 1\n").unwrap();
        let main = Worktree::of(&repo);
        main.commit(
            &["flake.lock", "placement.toml"],
            "init",
            &Author::default(),
        )
        .unwrap();
        assert!(main.push("origin", "main").unwrap());
        (root, repo)
    }

    /// Another writer: commit on the main checkout (synced first) and push.
    fn upstream_commit(repo: &Repo, file: &str, text: &str) -> String {
        let main = Worktree::of(repo);
        repo.fetch("origin", "main").unwrap();
        main.reset_hard("FETCH_HEAD").unwrap();
        fs::write(repo.dir().join(file), text).unwrap();
        main.commit(&[file], "upstream", &Author::default())
            .unwrap();
        assert!(main.push("origin", "main").unwrap());
        main.head().unwrap()
    }

    #[test]
    fn worktree_commit_and_stage_guard() {
        let (root, repo) = setup("commit");
        let base = repo.rev_parse("HEAD").unwrap();
        let wt = repo.worktree_add(&root.join("wt"), &base).unwrap();
        assert_eq!(wt.head().unwrap(), base);
        assert!(wt.changed_files().unwrap().is_empty());
        assert!(matches!(
            wt.commit(&["flake.lock"], "m", &Author::default()),
            Err(GitError::NothingToCommit)
        ));

        fs::write(wt.dir().join("flake.lock"), "a\nB\nc\n").unwrap();
        fs::write(wt.dir().join("stray"), "x").unwrap();
        let err = wt
            .commit(&["flake.lock"], "bump", &Author::default())
            .unwrap_err();
        assert!(
            matches!(&err, GitError::Unexpected(f) if f == &["stray".to_owned()]),
            "{err:?}"
        );
        assert_eq!(wt.head().unwrap(), base, "nothing was committed");

        fs::remove_file(wt.dir().join("stray")).unwrap();
        let c = wt
            .commit(&["flake.lock"], "bump hello", &Author::default())
            .unwrap();
        assert_ne!(c, base);
        assert!(wt.changed_files().unwrap().is_empty());
        // The main checkout is untouched.
        assert_eq!(
            fs::read_to_string(repo.dir().join("flake.lock")).unwrap(),
            "a\nb\nc\n"
        );

        // Re-adding over a leftover worktree starts clean.
        fs::write(wt.dir().join("flake.lock"), "dirty").unwrap();
        let wt2 = repo.worktree_add(&root.join("wt"), &base).unwrap();
        assert!(wt2.changed_files().unwrap().is_empty());
        repo.worktree_remove(wt2.dir()).unwrap();
        assert!(!root.join("wt").exists());
        assert!(matches!(repo.rev_parse("-x"), Err(GitError::InvalidArg(_))));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rebases_onto_a_moved_upstream_or_aborts() {
        let (root, repo) = setup("rebase");
        let base = repo.rev_parse("HEAD").unwrap();
        let author = Author::default();

        // Upstream touched another file: the rebase goes through.
        let wt = repo.worktree_add(&root.join("ok"), &base).unwrap();
        fs::write(wt.dir().join("flake.lock"), "a\nB\nc\n").unwrap();
        wt.commit(&["flake.lock"], "bump", &author).unwrap();
        let up = upstream_commit(&repo, "placement.toml", "x = 2\n");
        repo.fetch("origin", "main").unwrap();
        let Rebase::Rebased(head) = wt.rebase_or_abort("origin/main", &author).unwrap() else {
            panic!("expected a clean rebase");
        };
        assert_eq!(repo.rev_parse(&format!("{head}~1")).unwrap(), up);
        assert_eq!(
            fs::read_to_string(wt.dir().join("placement.toml")).unwrap(),
            "x = 2\n"
        );
        assert!(wt.push("origin", "main").unwrap());

        // Upstream changed the same line: aborted, nothing moved.
        let wt = repo.worktree_add(&root.join("conflict"), &head).unwrap();
        fs::write(wt.dir().join("placement.toml"), "x = 3\n").unwrap();
        let mine = wt.commit(&["placement.toml"], "mine", &author).unwrap();
        upstream_commit(&repo, "placement.toml", "x = 4\n");
        // A stale push is refused.
        assert!(!wt.push("origin", "main").unwrap());
        repo.fetch("origin", "main").unwrap();
        assert_eq!(
            wt.rebase_or_abort("origin/main", &author).unwrap(),
            Rebase::Aborted(vec!["placement.toml".into()])
        );
        assert_eq!(wt.head().unwrap(), mine);
        assert!(wt.changed_files().unwrap().is_empty());
        wt.reset_hard(&head).unwrap();
        assert_eq!(wt.head().unwrap(), head);
        let _ = fs::remove_dir_all(&root);
    }
}
