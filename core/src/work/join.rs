//! The join of a run's items (ADR-049 §3, package P7): the git steps, all in
//! Nucleus's mirror, through the pinned and guarded git (`git::mirror_git`,
//! the P5 fix-round settings: no lazy fetch, every transport denied to a
//! local command). No step runs in an agent's clone and none talks to a
//! remote. The run driver (`pipeline/run.rs`) decides when each step runs
//! and records the result in work.db.
//!
//! One join of an item whose commit `head` was imported on `base`:
//!
//! 1. `git version` (at least 2.40, for `merge-tree --write-tree`);
//! 2. `config --get-regexp ^(filter|diff|merge)\.` — the mirror defines no
//!    driver (the import's check, applied again);
//! 3. `rev-parse <item ref>`, `rev-parse <head>^@`, `merge-base
//!    --is-ancestor <base> <integration>` — the item's commit is the one
//!    under this run's item ref, its single parent is its recorded base, and
//!    that base is in the run's integration history;
//! 4. `merge-tree --write-tree --name-only -z --no-messages
//!    --merge-base=<base> <integration> <head>` — exit 0: the tree `T`;
//!    exit 1: `T` with conflict markers and the conflicted paths;
//! 5. clean: `ls-tree -r -z` of `T` and of the run's base (gitlinks) and
//!    `rev-parse <tree>:.gitmodules` of both — they must be equal;
//! 6. `commit-tree T -p <integration>` with the configured identity and a
//!    code-owned message;
//! 7. `update-ref <integration ref> <C> <integration>` (compare-and-swap).

use std::path::Path;

use anyhow::{bail, Context, Result};

use super::git::{mirror_git, GitOut};

/// The oldest git whose `merge-tree --write-tree` the join uses.
pub const MIN_GIT: (u32, u32) = (2, 40);

/// The pinned git is older than [`MIN_GIT`].
#[derive(Debug)]
pub struct GitTooOld(pub String);

impl std::fmt::Display for GitTooOld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "git-too-old: the join needs git {}.{} or later; the pinned git is {}", MIN_GIT.0, MIN_GIT.1, self.0)
    }
}
impl std::error::Error for GitTooOld {}

/// A check of the join refused the item or the tree; the run is blocked
/// with this reason.
#[derive(Debug)]
pub struct JoinRefused(pub String);

impl std::fmt::Display for JoinRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for JoinRefused {}

fn refused(why: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(JoinRefused(why.into()))
}

/// The version of `git version` output, `None` when it cannot be read.
pub fn parse_version(out: &str) -> Option<(u32, u32)> {
    let v = out.trim().strip_prefix("git version ")?;
    let mut parts = v.split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Refuse a git older than [`MIN_GIT`] (named error [`GitTooOld`]).
pub fn check_version_text(out: &str) -> Result<()> {
    match parse_version(out) {
        Some(v) if v >= MIN_GIT => Ok(()),
        _ => Err(anyhow::Error::new(GitTooOld(out.trim().to_string()))),
    }
}

/// The pinned git's version, checked.
pub async fn check_git_version(mirror: &Path) -> Result<()> {
    #[cfg(test)]
    if let Some(v) = VERSION_TEXT.with(|t| t.borrow().clone()) {
        return check_version_text(&v);
    }
    let out = git_ok(mirror, &["version"]).await?;
    check_version_text(&out)
}

#[cfg(test)]
thread_local! {
    /// Tests replace the `git version` output.
    pub(crate) static VERSION_TEXT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

async fn git(mirror: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<GitOut> {
    mirror_git(mirror, &[], args, env).await
}

async fn git_ok(mirror: &Path, args: &[&str]) -> Result<String> {
    let out = git(mirror, args, &[]).await?;
    if !out.ok {
        bail!("git {} failed: {}", args.first().copied().unwrap_or(""), out.stderr.trim());
    }
    Ok(out.stdout)
}

fn is_oid(s: &str) -> bool {
    s.len() >= 40 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// The mirror defines no filter, diff or merge driver (a driver is a
/// program git would start during the merge).
pub async fn refuse_drivers(mirror: &Path) -> Result<()> {
    let drivers = git(mirror, &["config", "--get-regexp", r"^(filter|diff|merge)\.[^.]+\."], &[]).await?;
    if !drivers.stdout.trim().is_empty() {
        bail!("the mirror's configuration defines a filter, diff or merge driver");
    }
    Ok(())
}

/// The item's commit belongs to this run: `item_ref` (the run's ref for
/// this item, code-derived) points to `head`, `head` has exactly one parent
/// and it is `base`, and `base` is `integration` or one of its ancestors
/// (the run's base or an earlier integration commit).
pub async fn check_item_commit(mirror: &Path, item_ref: &str, head: &str, base: &str, integration: &str) -> Result<()> {
    for (name, v) in [("head", head), ("base", base), ("integration", integration)] {
        if !is_oid(v) {
            return Err(refused(format!("the item's {name} {v:?} is not a commit id")));
        }
    }
    let at = git(mirror, &["rev-parse", "-q", "--verify", &format!("{item_ref}^{{commit}}")], &[]).await?;
    if !at.ok || at.stdout.trim() != head {
        return Err(refused(format!("the item's commit is not the one under {item_ref}")));
    }
    let parents = git_ok(mirror, &["rev-parse", &format!("{head}^@")]).await?;
    let parents: Vec<&str> = parents.split_whitespace().collect();
    if parents != [base] {
        return Err(refused("the item's commit does not have its recorded base as its only parent"));
    }
    let anc = git(mirror, &["merge-base", "--is-ancestor", base, integration], &[]).await?;
    if !anc.ok {
        return Err(refused("the item's base is not in the run's integration history"));
    }
    Ok(())
}

/// What `merge-tree` computed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merge {
    /// The merged tree.
    Clean(String),
    /// The tree with conflict markers, and the conflicted paths.
    Conflict { tree: String, files: Vec<String> },
}

/// `merge-tree --write-tree` of `head` onto `integration`, with `base` as
/// the merge base (the commit the item was built on).
pub async fn merge(mirror: &Path, base: &str, integration: &str, head: &str) -> Result<Merge> {
    refuse_drivers(mirror).await?;
    let mb = format!("--merge-base={base}");
    let out = git(mirror, &["merge-tree", "--write-tree", "--name-only", "-z", "--no-messages", &mb, integration, head], &[]).await?;
    let mut fields = out.stdout.split('\0');
    let tree = fields.next().unwrap_or("").trim().to_string();
    match out.code {
        Some(0) if is_oid(&tree) => Ok(Merge::Clean(tree)),
        Some(1) if is_oid(&tree) => {
            let files: Vec<String> = fields.filter(|f| !f.is_empty()).map(str::to_string).collect();
            Ok(Merge::Conflict { tree, files })
        }
        _ => bail!("git merge-tree failed ({:?}): {}", out.code, out.stderr.trim()),
    }
}

/// Submodule entries (path, commit) of a tree or commit.
async fn gitlinks(mirror: &Path, treeish: &str) -> Result<Vec<(String, String)>> {
    let out = git_ok(mirror, &["ls-tree", "-r", "-z", treeish]).await?;
    let mut links: Vec<(String, String)> = out
        .split('\0')
        .filter_map(|rec| {
            let (head, path) = rec.split_once('\t')?;
            let mut f = head.split_whitespace();
            (f.next()? == "160000").then_some(())?;
            f.next();
            Some((path.to_string(), f.next()?.to_string()))
        })
        .collect();
    links.sort();
    Ok(links)
}

async fn gitmodules(mirror: &Path, treeish: &str) -> Result<Option<String>> {
    let o = git(mirror, &["rev-parse", "--verify", "--quiet", &format!("{treeish}:.gitmodules")], &[]).await?;
    Ok(o.ok.then(|| o.stdout.trim().to_string()))
}

/// The gitlinks and `.gitmodules` of `tree` equal those of the run's base
/// (the import's submodule rule, applied again to the joined tree).
pub async fn check_links(mirror: &Path, tree: &str, run_base: &str) -> Result<()> {
    if gitlinks(mirror, tree).await? != gitlinks(mirror, run_base).await? {
        return Err(refused("the joined tree's submodule entries differ from the run's base; Nucleus does not publish submodule changes"));
    }
    if gitmodules(mirror, tree).await? != gitmodules(mirror, run_base).await? {
        return Err(refused("the joined tree's .gitmodules differs from the run's base; Nucleus does not publish submodule changes"));
    }
    Ok(())
}

/// A conflicted path of a resolution commit still holds a conflict marker
/// line (`<<<<<<< ` or `>>>>>>> ` at a line start).
pub async fn check_no_markers(mirror: &Path, commit: &str, files: &[String]) -> Result<()> {
    for f in files {
        let o = git(mirror, &["cat-file", "-p", &format!("{commit}:{f}")], &[]).await?;
        if !o.ok {
            continue; // the resolution deleted the path
        }
        if o.stdout.lines().any(|l| l.starts_with("<<<<<<< ") || l.starts_with(">>>>>>> ")) {
            return Err(refused(format!("the resolution still has conflict markers in {f}")));
        }
    }
    Ok(())
}

/// The configured commit identity.
#[derive(Debug, Clone)]
pub struct Identity {
    pub name: String,
    pub email: String,
}

/// `commit-tree tree -p parent` with `identity` and `message`.
pub async fn commit(mirror: &Path, tree: &str, parent: &str, message: &str, identity: &Identity) -> Result<String> {
    let env = [
        ("GIT_AUTHOR_NAME", identity.name.as_str()),
        ("GIT_AUTHOR_EMAIL", identity.email.as_str()),
        ("GIT_COMMITTER_NAME", identity.name.as_str()),
        ("GIT_COMMITTER_EMAIL", identity.email.as_str()),
    ];
    let out = git(mirror, &["commit-tree", tree, "-p", parent, "-m", message], &env).await?;
    let sha = out.stdout.trim().to_string();
    if !out.ok || !is_oid(&sha) {
        bail!("git commit-tree failed: {}", out.stderr.trim());
    }
    Ok(sha)
}

/// The code-owned message of the commit that joins item `seq` of run `run`.
pub fn join_message(run: i64, seq: i64) -> String {
    format!("Join item {seq} of run {run}\n\nNucleus-Run: {run}\n")
}

/// The code-owned message of the commit that carries a conflict's tree.
pub fn conflict_message(run: i64, seq: i64) -> String {
    format!("Conflict of item {seq} of run {run}\n\nNucleus-Run: {run}\n")
}

/// The commit `name` points to, `None` when the ref does not exist.
pub async fn read_ref(mirror: &Path, name: &str) -> Result<Option<String>> {
    let o = git(mirror, &["rev-parse", "-q", "--verify", &format!("{name}^{{commit}}")], &[]).await?;
    Ok(o.ok.then(|| o.stdout.trim().to_string()))
}

/// Create `name` at `sha` only when it does not exist (`update-ref` with an
/// empty old value); a ref that already points to `sha` is accepted.
pub async fn create_ref(mirror: &Path, name: &str, sha: &str) -> Result<()> {
    if read_ref(mirror, name).await?.as_deref() == Some(sha) {
        return Ok(());
    }
    let out = git(mirror, &["update-ref", name, sha, ""], &[]).await?;
    if !out.ok {
        bail!("{name} exists and does not point to {sha}: {}", out.stderr.trim());
    }
    Ok(())
}

/// Move `name` from `old` to `new` only while it points to `old`
/// (compare-and-swap). False when it pointed elsewhere.
pub async fn move_ref(mirror: &Path, name: &str, new: &str, old: &str) -> Result<bool> {
    let out = git(mirror, &["update-ref", name, new, old], &[]).await?;
    if out.ok {
        return Ok(true);
    }
    match read_ref(mirror, name).await? {
        Some(now) if now != old => Ok(false),
        _ => bail!("moving {name} failed: {}", out.stderr.trim()),
    }
}

/// The parent and the message of a commit.
pub async fn commit_facts(mirror: &Path, sha: &str) -> Result<(Vec<String>, String, String)> {
    let parents = git_ok(mirror, &["rev-parse", &format!("{sha}^@")]).await?.split_whitespace().map(str::to_string).collect();
    let message = git_ok(mirror, &["log", "-1", "--format=%B", sha]).await?;
    let tree = git_ok(mirror, &["rev-parse", &format!("{sha}^{{tree}}")]).await?.trim().to_string();
    Ok((parents, message, tree))
}

/// The run's integration ref (outside `refs/heads/`, so `fetch --prune`
/// never deletes it).
pub fn integration_ref(run: i64) -> String {
    format!("refs/nucleus/run-{run}")
}

/// The ref of the commit that carries a conflicted item's tree.
pub fn conflict_ref(run: i64, key: &str) -> String {
    format!("refs/nucleus/run-{run}-conflicts/{key}")
}

/// Whether an error is a refusal of the join's checks.
pub fn is_refusal(e: &anyhow::Error) -> Option<String> {
    e.downcast_ref::<JoinRefused>().map(|r| r.0.clone())
}

/// Context helper: a step of the join.
pub fn step<T>(r: Result<T>, what: &str) -> Result<T> {
    r.with_context(|| format!("join: {what}"))
}
