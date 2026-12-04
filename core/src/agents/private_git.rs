//! Commits in the operator's private repository `.nucleus/` (ADR-032).
//!
//! Every profile change of ADR-042 is a commit there: an accepted knowledge
//! suggestion, a learned change applied by itself (ADR-049 C10), a revert,
//! a work-log entry, a registry change. Git is the process's pinned git
//! (`crate::work::tools::git_pin`, its SHA-256 checked right before each
//! start) and runs without the system or global configuration, without
//! hooks and with an explicit identity, so a commit works on a machine with
//! no git configuration.
//!
//! The repository's own `.git/config` is still read by git, and a key there
//! can name a program (a `filter.<x>.clean` driver runs at `git add`, a
//! `diff.<x>.command` or `diff.external` at a diff, an `include.path` adds
//! another file). Any session that can write `.nucleus/.git/config` could
//! then run a program through the learner's commit, outside every sandbox
//! (review C10-9). So before each git command the file is read as data
//! (`git config --file … --no-includes --list`) and every key outside
//! [`ALLOWED_CONFIG`] refuses the command with the key names; and the
//! command runs with these values set on the command line: `core.hooksPath
//! = /dev/null`, `core.fsmonitor = false`, `core.attributesFile =
//! /dev/null`, `commit.gpgSign = false`, `user.name`, `user.email`.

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

/// The keys `.nucleus/.git/config` may hold (lowercase; `*` is one name
/// part): none of them names a program or another configuration file.
pub const ALLOWED_CONFIG: &[&str] = &[
    "core.repositoryformatversion",
    "core.filemode",
    "core.bare",
    "core.logallrefupdates",
    "core.ignorecase",
    "core.precomposeunicode",
    "core.symlinks",
    "extensions.objectformat",
    "init.defaultbranch",
    "user.name",
    "user.email",
    "branch.*.remote",
    "branch.*.merge",
    "remote.*.url",
    "remote.*.fetch",
];

fn allowed_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    let parts: Vec<&str> = k.splitn(2, '.').collect();
    let (Some(first), Some(rest)) = (parts.first(), parts.get(1)) else { return false };
    ALLOWED_CONFIG.iter().any(|a| {
        let ap: Vec<&str> = a.split('.').collect();
        match ap.as_slice() {
            [s, n] => *s == *first && *n == *rest,
            // section.<subsection>.name: the subsection may hold dots.
            [s, "*", n] => *s == *first && rest.rsplit_once('.').is_some_and(|(sub, name)| !sub.is_empty() && name == *n),
            _ => false,
        }
    })
}

/// Why the private repository is not written to (C10 fix round, review
/// C10F-2): `.git` must be a real directory of the repository, with no
/// `commondir` file and no `worktrees` folder (either makes git read
/// another configuration), and every key of the effective configuration,
/// as the pinned git reports it from every source with the global and
/// system files off (the repository's file, a per-worktree file, included
/// files; an include directive is itself a key outside the list), must be
/// in [`ALLOWED_CONFIG`].
pub fn check_repository(repo: &Path) -> Result<()> {
    let dot = repo.join(".git");
    let meta = std::fs::symlink_metadata(&dot).with_context(|| format!("reading {}", dot.display()))?;
    if !meta.file_type().is_dir() {
        bail!("private-git-not-a-folder: {} is not a real directory (a file or a link makes git read another repository)", dot.display());
    }
    if std::fs::symlink_metadata(dot.join("commondir")).is_ok() {
        bail!("private-git-commondir: {}/commondir exists; git would read another configuration", dot.display());
    }
    if std::fs::symlink_metadata(dot.join("worktrees")).is_ok() {
        bail!("private-git-worktrees: {}/worktrees exists; the private repository has no linked worktrees", dot.display());
    }
    let bad = unexpected_config(repo)?;
    if !bad.is_empty() {
        bail!("private-git-config: the configuration of {} has keys Nucleus does not run git with ({}); remove them, then try again", repo.display(), bad.join(", "));
    }
    Ok(())
}

/// The keys of the repository's effective configuration outside
/// [`ALLOWED_CONFIG`], as the pinned git lists them (`config --list
/// --name-only --includes`), global and system files off.
pub fn unexpected_config(repo: &Path) -> Result<Vec<String>> {
    let pin = crate::work::tools::git_pin()?;
    pin.verify().map_err(|why| anyhow::anyhow!("git: {why}"))?;
    let mut cmd = Command::new(&pin.path);
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy().into_owned();
        if k.starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg(format!("--git-dir={}", repo.join(".git").display()))
        .args(["config", "--list", "--name-only", "--includes"])
        .output()
        .context("reading the private repository's configuration")?;
    if !out.status.success() {
        bail!("the configuration of {} cannot be read: {}", repo.display(), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().map(str::trim).filter(|k| !k.is_empty() && !allowed_key(k)).map(str::to_string).collect())
}

/// A test's injection point between the check and the command (review
/// C10R-2).
#[cfg(test)]
pub(crate) static AFTER_CHECK: std::sync::Mutex<Option<fn(&Path)>> = std::sync::Mutex::new(None);

fn git(repo: &Path) -> Result<Command> {
    let pin = crate::work::tools::git_pin()?;
    pin.verify().map_err(|why| anyhow::anyhow!("git: {why}"))?;
    check_repository(repo)?;
    #[cfg(test)]
    {
        let hook = *AFTER_CHECK.lock().unwrap();
        if let Some(f) = hook {
            f(repo);
        }
    }
    let mut cmd = Command::new(&pin.path);
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy().into_owned();
        if k.starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    // Review C10R-2: the verified folders given explicitly, so a
    // `commondir` file or a redirect created after the check is not read
    // (git takes the common directory from GIT_COMMON_DIR before the file).
    let dot = repo.join(".git");
    cmd.env("GIT_DIR", &dot).env("GIT_COMMON_DIR", &dot).env("GIT_WORK_TREE", repo).env("GIT_INDEX_FILE", dot.join("index"));
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(repo)
        .arg(format!("--git-dir={}", repo.join(".git").display()))
        .arg(format!("--work-tree={}", repo.display()))
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.attributesFile=/dev/null",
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

/// Remove `paths` from the index again (after a commit that failed), so no
/// staged change is left for a later commit to include.
pub fn unstage(repo: &Path, paths: &[&str]) -> Result<()> {
    if !is_repo(repo) {
        return Ok(());
    }
    let mut args = vec!["reset", "-q", "--"];
    args.extend_from_slice(paths);
    let out = run(repo, &args)?;
    if !out.status.success() {
        bail!("git reset failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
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
    let pin = crate::work::tools::git_pin().unwrap();
    let init = Command::new(&pin.path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(repo)
        .args(["init", "-q"])
        .output()
        .unwrap();
    assert!(init.status.success());
    assert!(run(repo, &["commit", "-q", "--allow-empty", "-m", "init"]).unwrap().status.success());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The injection for the C10R-2 test: only in a repository that holds
    /// `.inject` (other tests run git in parallel).
    fn inject_commondir(repo: &Path) {
        if !repo.join(".inject").exists() {
            return;
        }
        std::fs::write(repo.join(".git/commondir"), "../.elsewhere\n").unwrap();
    }

    /// Review C10R-2: a `commondir` file (pointing at a configuration with a
    /// filter program) created between the check and the git command is not
    /// read: the command names the verified folders in its environment.
    #[test]
    fn a_commondir_written_after_the_check_is_not_read() {
        let d = tempfile::tempdir().unwrap();
        init_for_test(d.path());
        std::fs::create_dir_all(d.path().join("agents")).unwrap();
        std::fs::write(d.path().join("agents/a.md"), "a").unwrap();
        std::fs::write(d.path().join(".gitattributes"), "* filter=x\n").unwrap();
        let elsewhere = d.path().join(".elsewhere");
        let pin = crate::work::tools::git_pin().unwrap();
        // Clone the committed objects rather than copying Git's transient
        // maintenance files while its background process can remove them.
        let cloned = Command::new(&pin.path)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["clone", "--quiet", "--bare", "--no-hardlinks"])
            .arg(d.path())
            .arg(&elsewhere)
            .output()
            .unwrap();
        assert!(cloned.status.success(), "{}", String::from_utf8_lossy(&cloned.stderr));
        let config = elsewhere.join("config");
        let mut cfg = std::fs::read_to_string(&config).unwrap();
        cfg.push_str(&format!("[filter \"x\"]\n\tclean = touch {} && cat\n", d.path().join("ran").display()));
        std::fs::write(config, cfg).unwrap();
        std::fs::write(d.path().join(".inject"), "").unwrap();
        *AFTER_CHECK.lock().unwrap() = Some(inject_commondir);
        let r = commit_paths(d.path(), &["agents"], "test");
        *AFTER_CHECK.lock().unwrap() = None;
        assert!(d.path().join(".git/commondir").exists(), "the injection ran");
        assert!(!d.path().join("ran").exists(), "the filter program of the other configuration did not run: {r:?}");
    }

    /// Mutation M6: a `worktrees` folder in the private repository is
    /// refused before git runs.
    #[test]
    fn a_worktrees_folder_is_refused() {
        let d = tempfile::tempdir().unwrap();
        init_for_test(d.path());
        std::fs::create_dir_all(d.path().join(".git/worktrees/x")).unwrap();
        let e = check_repository(d.path()).unwrap_err();
        assert!(format!("{e:#}").starts_with("private-git-worktrees:"), "{e:#}");
    }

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

    /// Review C10-9: a filter driver configured in the repository would run
    /// at `git add`; the commit is refused before git runs, and the program
    /// never runs.
    #[test]
    fn a_program_named_in_the_repository_config_never_runs() {
        let d = tempfile::tempdir().unwrap();
        init_for_test(d.path());
        let marker = d.path().join("ran");
        let cfg = d.path().join(".git/config");
        let mut text = std::fs::read_to_string(&cfg).unwrap();
        text.push_str(&format!("[filter \"probe\"]\n\tclean = touch {}\n", marker.display()));
        std::fs::write(&cfg, text).unwrap();
        std::fs::write(d.path().join(".gitattributes"), "*.md filter=probe\n").unwrap();
        std::fs::write(d.path().join("a.md"), "a").unwrap();
        let e = commit_paths(d.path(), &["a.md", ".gitattributes"], "m").unwrap_err();
        assert!(format!("{e:#}").contains("filter.probe.clean"), "{e:#}");
        assert!(!marker.exists(), "the filter program did not run");
        assert!(allowed_key("remote.origin.url") && allowed_key("branch.feat.x.merge") && allowed_key("core.bare"));
        for k in ["include.path", "includeif.gitdir:/x.path", "diff.external", "diff.x.textconv", "core.sshcommand", "core.pager", "extensions.worktreeconfig", "remote.origin.uploadpack"] {
            assert!(!allowed_key(k), "{k}");
        }
    }

    /// Review C10F-2, the two experiments: a `commondir` file, and a `.git`
    /// file pointing at another repository, each with a filter program in
    /// the other configuration. The commit is refused; the program never
    /// runs.
    #[test]
    fn a_commondir_or_a_git_file_cannot_bring_another_configuration() {
        for case in ["commondir", "gitfile"] {
            let d = tempfile::tempdir().unwrap();
            let repo = d.path().join("repo");
            init_for_test(&repo);
            let other = d.path().join("other");
            init_for_test(&other);
            let marker = d.path().join("ran");
            let mut text = std::fs::read_to_string(other.join(".git/config")).unwrap();
            text.push_str(&format!("[filter \"x\"]\n\tclean = touch {}\n", marker.display()));
            std::fs::write(other.join(".git/config"), text).unwrap();
            match case {
                "commondir" => std::fs::write(repo.join(".git/commondir"), format!("{}\n", other.join(".git").display())).unwrap(),
                _ => {
                    std::fs::remove_dir_all(repo.join(".git")).unwrap();
                    std::fs::write(repo.join(".git"), format!("gitdir: {}\n", other.join(".git").display())).unwrap();
                }
            }
            std::fs::write(repo.join(".gitattributes"), "*.md filter=x\n").unwrap();
            std::fs::write(repo.join("a.md"), "a").unwrap();
            let e = commit_paths(&repo, &["a.md", ".gitattributes"], "m").unwrap_err();
            assert!(format!("{e:#}").contains("private-git-"), "{case}: {e:#}");
            assert!(!marker.exists(), "{case}: the filter program did not run");
        }
    }

    #[test]
    fn a_directory_without_git_is_not_committed() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(commit_paths(d.path(), &["x"], "m").unwrap(), Committed::NotARepo);
    }
}
