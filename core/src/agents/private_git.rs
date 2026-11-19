//! Commits in the operator's private repository `.nucleus/` (ADR-032).
//!
//! Every profile change of ADR-042 is a commit there: an accepted knowledge
//! suggestion, a learned change applied by itself (ADR-049 C10), a revert,
//! a work-log entry, a registry change. Git is the process's pinned git
//! (`crate::work::tools::git_pin`, its SHA-256 checked right before each
//! start) and runs without the system or global configuration, without
//! hooks and with an explicit identity, so a commit works on a machine with
//! no git configuration and runs no code from a configuration file.

use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;

/// What a commit did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Committed {
    /// The new commit.
    Sha(String),
    /// Nothing under the paths changed.
    NoChange,
    /// `.nucleus/` is not a git repository; nothing was committed.
    NotARepo,
}

fn git(repo: &Path) -> Result<Command> {
    let pin = crate::work::tools::git_pin()?;
    pin.verify().map_err(|why| anyhow::anyhow!("git: {why}"))?;
    let mut cmd = Command::new(&pin.path);
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy().into_owned();
        if k.starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=nucleus",
            "-c",
            "user.email=nucleus@example.invalid",
        ]);
    Ok(cmd)
}

fn run(repo: &Path, args: &[&str]) -> Result<std::process::Output> {
    git(repo)?.args(args).output().with_context(|| format!("running git {}", args.join(" ")))
}

/// True when `repo` is the top of a git repository.
pub fn is_repo(repo: &Path) -> bool {
    std::fs::symlink_metadata(repo.join(".git")).is_ok()
}

/// Stage and commit `paths` (relative to `repo`) with `message`. Only those
/// paths are committed, so other staged changes stay staged.
pub fn commit_paths(repo: &Path, paths: &[&str], message: &str) -> Result<Committed> {
    if !is_repo(repo) {
        return Ok(Committed::NotARepo);
    }
    let mut add = vec!["add", "-A", "--"];
    add.extend_from_slice(paths);
    let out = run(repo, &add)?;
    if !out.status.success() {
        bail!("git add failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut diff = vec!["diff", "--cached", "--quiet", "--"];
    diff.extend_from_slice(paths);
    let out = run(repo, &diff)?;
    match out.status.code() {
        Some(0) => return Ok(Committed::NoChange),
        Some(1) => {}
        _ => bail!("git diff failed: {}", String::from_utf8_lossy(&out.stderr).trim()),
    }
    let mut commit = vec!["commit", "-q", "--no-verify", "-m", message, "--"];
    commit.extend_from_slice(paths);
    let out = run(repo, &commit)?;
    if !out.status.success() {
        bail!("git commit failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let out = run(repo, &["rev-parse", "HEAD"])?;
    if !out.status.success() {
        bail!("git rev-parse failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(Committed::Sha(String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

/// The committed text of `path` (relative to `repo`) at HEAD; `None` when
/// HEAD does not have it or there is no commit yet.
pub fn head_text(repo: &Path, path: &str) -> Result<Option<String>> {
    if !is_repo(repo) {
        return Ok(None);
    }
    let out = run(repo, &["show", &format!("HEAD:{path}")])?;
    if !out.status.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// The text of `path` in commit `sha`; `None` when that commit does not
/// have the file.
pub fn text_at(repo: &Path, sha: &str, path: &str) -> Result<Option<String>> {
    if !sha.chars().all(|c| c.is_ascii_hexdigit()) || sha.is_empty() {
        bail!("{sha:?} is not a commit id");
    }
    let out = run(repo, &["show", &format!("{sha}:{path}")])?;
    if !out.status.success() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// `git init` with an empty first commit, for tests.
#[cfg(test)]
pub fn init_for_test(repo: &Path) {
    std::fs::create_dir_all(repo).unwrap();
    assert!(run(repo, &["init", "-q"]).unwrap().status.success());
    assert!(run(repo, &["commit", "-q", "--allow-empty", "-m", "init"]).unwrap().status.success());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commits_only_the_named_paths() {
        let d = tempfile::tempdir().unwrap();
        init_for_test(d.path());
        std::fs::create_dir_all(d.path().join("agents")).unwrap();
        std::fs::write(d.path().join("agents/a.md"), "a").unwrap();
        std::fs::write(d.path().join("other.md"), "o").unwrap();
        let c = commit_paths(d.path(), &["agents"], "test").unwrap();
        assert!(matches!(c, Committed::Sha(_)));
        assert_eq!(head_text(d.path(), "agents/a.md").unwrap().as_deref(), Some("a"));
        assert_eq!(head_text(d.path(), "other.md").unwrap(), None);
        assert_eq!(commit_paths(d.path(), &["agents"], "again").unwrap(), Committed::NoChange);
    }

    #[test]
    fn a_directory_without_git_is_not_committed() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(commit_paths(d.path(), &["x"], "m").unwrap(), Committed::NotARepo);
    }
}
