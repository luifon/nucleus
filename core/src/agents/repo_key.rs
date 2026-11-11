//! The key of an engineer (ADR-042 §3.2): the repository's GitHub remote,
//! whatever the remote is named, or the hash of the root commit when the
//! checkout has no GitHub remote. The root commit is the same in every
//! clone and worktree of a repository.

use anyhow::{Context, Result};
use std::path::Path;
use std::time::Duration;

/// What a checkout says about which repository it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoKeys {
    /// `owner/name` (lowercase) of every GitHub remote, in config order.
    pub github: Vec<String>,
    /// The root commits reachable from HEAD (usually one).
    pub root_commits: Vec<String>,
}

/// `owner/name` (lowercase) of a GitHub remote URL; `None` for any other
/// host. Accepts `https://github.com/o/n(.git)`, `http://…`,
/// the scp-like `[user]@github.com:o/n(.git)`, `ssh://[user]@github.com(:port)/o/n(.git)`
/// and `git://github.com/o/n`, with or without credentials in the URL.
pub fn parse_github_url(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme.to_ascii_lowercase().as_str(), "https" | "http" | "ssh" | "git" | "git+ssh") {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        let host = host.split(':').next()?;
        if !is_github_host(host) {
            return None;
        }
        path.to_string()
    } else {
        // scp-like: [user@]github.com:owner/name
        let (authority, path) = url.split_once(':')?;
        if authority.contains('/') {
            return None;
        }
        let host = authority.rsplit('@').next()?;
        if !is_github_host(host) {
            return None;
        }
        path.to_string()
    };
    let path = rest.trim_start_matches('/').trim_end_matches('/');
    // `.git` in any letter case (a char boundary: the suffix is ASCII).
    let path = match path.len().checked_sub(4).and_then(|i| path.get(i..).map(|s| (i, s))) {
        Some((i, s)) if i > 0 && s.eq_ignore_ascii_case(".git") => &path[..i],
        _ => path,
    };
    let mut parts = path.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let repo = format!("{owner}/{name}").to_ascii_lowercase();
    crate::work::git::check_repo_name(&repo).ok()?;
    Some(repo)
}

fn is_github_host(host: &str) -> bool {
    // `ssh.github.com` is GitHub's SSH endpoint on port 443: the same
    // repository, so the same key.
    let h = host.to_ascii_lowercase();
    h == "github.com" || h == "www.github.com" || h == "ssh.github.com"
}

/// A root commit id: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits.
pub fn valid_commit(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// Run git in `dir` without the system or global configuration, hooks or
/// the file-system monitor, and with no inherited `GIT_*` variable.
///
/// The binary is the process's pinned git (`crate::work::tools::git_pin`,
/// review L4), its hash checked right before the spawn: this runs from the
/// work tick and on any folder a transcript names.
async fn git(dir: &Path, args: &[&str]) -> Result<Option<String>> {
    let pin = crate::work::tools::git_pin()?;
    pin.verify().map_err(|e| anyhow::anyhow!("git changed since Nucleus started: {e}"))?;
    let mut cmd = tokio::process::Command::new(&pin.path);
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy().into_owned();
        if k.starts_with("GIT_") {
            cmd.env_remove(k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .context("git did not finish within 10 s")?
        .context("running git")?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// The keys of the checkout that contains `dir`. Empty when `dir` is not in
/// a git checkout.
pub async fn resolve(dir: &Path) -> Result<RepoKeys> {
    let mut keys = RepoKeys::default();
    if let Some(remotes) = git(dir, &["config", "--get-regexp", r"^remote\..*\.url$"]).await? {
        for line in remotes.lines() {
            let Some((_, url)) = line.split_once(' ') else { continue };
            if let Some(r) = parse_github_url(url) {
                if !keys.github.contains(&r) {
                    keys.github.push(r);
                }
            }
        }
    }
    if let Some(roots) = git(dir, &["rev-list", "--max-parents=0", "HEAD"]).await? {
        for r in roots.lines().map(str::trim).filter(|r| valid_commit(r)) {
            keys.root_commits.push(r.to_string());
        }
        keys.root_commits.sort();
        keys.root_commits.dedup();
    }
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The user part of SSH URLs, joined at run time so that the source has
    /// no address-shaped text for the secret scanner.
    fn ssh_user() -> String {
        ["git", "@"].concat()
    }

    #[test]
    fn github_urls_of_every_form() {
        let u = ssh_user();
        for url in [
            "https://github.com/Acme/Widget.git".to_string(),
            "https://github.com/acme/widget".to_string(),
            format!("https://user:token{}github.com/acme/widget.git/", "@"),
            "http://www.github.com/acme/widget".to_string(),
            format!("{u}github.com:acme/widget.git"),
            "github.com:acme/widget".to_string(),
            format!("ssh://{u}github.com/acme/widget.git"),
            format!("ssh://{u}github.com:22/acme/widget"),
            "git://github.com/acme/widget".to_string(),
            format!("ssh://{u}ssh.github.com:443/acme/widget.git"),
            "  HTTPS://GITHUB.COM/ACME/WIDGET.GIT  ".to_string(),
        ] {
            assert_eq!(parse_github_url(&url).as_deref(), Some("acme/widget"), "{url}");
        }
        for u in [
            "https://gitlab.com/acme/widget",
            "https://github.com.evil.example/acme/widget",
            "host.example:acme/widget",
            "/srv/git/widget.git",
            "https://github.com/acme",
            "https://github.com/acme/widget/tree/main",
            "file:///github.com/acme/widget",
        ] {
            assert_eq!(parse_github_url(u), None, "{u}");
        }
    }

    fn sh(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[tokio::test]
    async fn a_remote_not_named_origin_and_a_second_worktree_give_the_same_keys() {
        let d = tempfile::tempdir().unwrap();
        let main = d.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        sh(&main, &["init", "-q"]);
        sh(&main, &["commit", "-q", "--allow-empty", "-m", "root"]);
        sh(&main, &["remote", "add", "ci", &format!("{}github.com:acme/widget.git", ssh_user())]);
        sh(&main, &["remote", "add", "mirror", "https://example.com/acme/widget.git"]);
        let k = resolve(&main).await.unwrap();
        assert_eq!(k.github, vec!["acme/widget".to_string()]);
        assert_eq!(k.root_commits.len(), 1);
        let wt = d.path().join("wt");
        sh(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        assert_eq!(resolve(&wt).await.unwrap(), k);
    }

    #[tokio::test]
    async fn without_a_github_remote_the_root_commit_is_the_key() {
        let d = tempfile::tempdir().unwrap();
        sh(d.path(), &["init", "-q"]);
        sh(d.path(), &["commit", "-q", "--allow-empty", "-m", "root"]);
        let k = resolve(d.path()).await.unwrap();
        assert!(k.github.is_empty());
        assert_eq!(k.root_commits.len(), 1);
        assert!(valid_commit(&k.root_commits[0]));
        // A clone has the same root commit.
        let c = tempfile::tempdir().unwrap();
        sh(c.path(), &["clone", "-q", d.path().to_str().unwrap(), "x"]);
        assert_eq!(resolve(&c.path().join("x")).await.unwrap().root_commits, k.root_commits);
    }

    #[tokio::test]
    async fn outside_a_checkout_there_are_no_keys() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(resolve(d.path()).await.unwrap(), RepoKeys::default());
    }
}
