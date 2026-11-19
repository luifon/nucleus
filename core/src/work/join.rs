//! The join of a run's items (ADR-049 §3, package P7): the git steps, all in
//! Nucleus's mirror, through the pinned and guarded git (`git::mirror_git`,
//! the P5 fix-round settings: no lazy fetch, every transport denied to a
//! local command). No step runs in an agent's clone and none talks to a
//! remote. The run driver (`pipeline/run.rs`) decides when each step runs
//! and records the result in work.db.
//!
//! One join of an item whose commit `head` was imported on `base`:
//!
//! 1. `git version` (at least 2.45: `--no-lazy-fetch` on every work command,
//!    `--attr-source`, `merge-tree --write-tree --merge-base`);
//! 2. `config --get-regexp ^(filter|diff|merge)\.` — the mirror defines no
//!    driver (the import's check, applied again);
//! 3. `rev-parse <item ref>`, `rev-parse <head>^@`, `merge-base
//!    --is-ancestor <base> <integration>` — the item's commit is the one
//!    under this run's item ref, its single parent is its recorded base, and
//!    that base is in the run's integration history;
//! 4. `--attr-source=<integration> merge-tree --write-tree --name-only -z
//!    --no-messages --merge-base=<base> <integration> <head>` — exit 0: the tree `T`;
//!    exit 1: `T` with conflict markers and the conflicted paths;
//! 5. clean: `ls-tree -r -z` of `T` and of the run's base (gitlinks) and
//!    `rev-parse <tree>:.gitmodules` of both — they must be equal;
//! 6. `commit-tree T -p <integration>` with the configured identity and a
//!    code-owned message;
//! 7. `update-ref <integration ref> <C> <integration>` (compare-and-swap).

use std::path::Path;

use anyhow::{bail, Context, Result};

use super::git::{mirror_git, mirror_git_raw, GitOut};

/// The oldest git Nucleus's work commands support: `--no-lazy-fetch` on
/// every work git command (git 2.45.0); the join also uses `--attr-source`
/// (2.41.0) and `merge-tree --write-tree --merge-base` (2.40.0).
pub const MIN_GIT: (u32, u32) = (2, 45);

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
mod tests {
    use super::*;

    #[test]
    fn markers_by_size() {
        assert!(has_marker(b"a\n<<<<<<< ours\nb\n", 7));
        assert!(has_marker(b"<<<<<<<<< ours\n", 7), "a lengthened marker is found");
        assert!(has_marker(b">>>>>>>\n", 7));
        assert!(!has_marker(b"<<<<<< six\n", 7));
        assert!(!has_marker(b"<<<<<<<x\n", 7));
        assert!(!has_marker(b"<<<<<<< ours\n", 9), "below the size in force");
        assert!(!has_marker(b"=======\n", 7), "a separator alone is ordinary text");
    }

    /// Review P7-06: a conflicted path that is not UTF-8 is read by its
    /// bytes; its markers are found.
    #[tokio::test]
    async fn a_path_that_is_not_utf8_is_checked_by_its_bytes() {
        let d = tempfile::tempdir().unwrap();
        let m = d.path().join("m.git");
        let sh = |script: &str| {
            let o = std::process::Command::new("sh").arg("-c").arg(script).current_dir(d.path()).output().unwrap();
            assert!(o.status.success(), "{script}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        sh("git init -q --bare m.git");
        let blob = sh("printf '<<<<<<< ours\\nx\\n>>>>>>> theirs\\n' | git --git-dir=m.git hash-object -w --stdin");
        let tree = sh(&format!("printf '100644 blob {blob}\\tbad\\377.txt\\0' | git --git-dir=m.git mktree -z"));
        let commit = sh(&format!("git --git-dir=m.git -c user.name=T -c user.email=t@example.invalid commit-tree {tree} -m x"));
        let path = b"bad\xff.txt".to_vec();
        let e = check_no_markers(&m, &commit, &commit, std::slice::from_ref(&path)).await.unwrap_err();
        assert!(is_refusal(&e).unwrap().contains("conflict markers"), "{e:#}");
        assert_eq!(ls_tree(&m, &commit).await.unwrap()[0].path, path);
    }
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
    /// The tree with conflict markers, and the conflicted paths as bytes.
    Conflict { tree: String, files: Vec<Vec<u8>> },
}

/// `merge-tree --write-tree` of `head` onto `integration`, with `base` as
/// the merge base (the commit the item was built on), reading attributes
/// from `integration`. Paths stay bytes (review P7-06).
pub async fn merge(mirror: &Path, base: &str, integration: &str, head: &str) -> Result<Merge> {
    refuse_drivers(mirror).await?;
    let mb = format!("--merge-base={base}");
    // Attributes (merge behaviour, conflict-marker-size) come from the
    // checked integration commit, not from the mirror's HEAD (review P7-05).
    let attrs = vec![format!("--attr-source={integration}")];
    let (code, out, err) =
        mirror_git_raw(mirror, &attrs, &["merge-tree", "--write-tree", "--name-only", "-z", "--no-messages", &mb, integration, head], None).await?;
    let mut fields = out.split(|b| *b == 0);
    let tree = String::from_utf8_lossy(fields.next().unwrap_or_default()).trim().to_string();
    match code {
        Some(0) if is_oid(&tree) => Ok(Merge::Clean(tree)),
        Some(1) if is_oid(&tree) => {
            let files: Vec<Vec<u8>> = fields.filter(|f| !f.is_empty()).map(<[u8]>::to_vec).collect();
            Ok(Merge::Conflict { tree, files })
        }
        _ => bail!("git merge-tree failed ({code:?}): {err}"),
    }
}

/// One entry of `ls-tree -r -z`, its path as bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: String,
    pub oid: String,
    pub path: Vec<u8>,
}

/// Every entry of a tree or commit, recursively, paths as bytes.
pub async fn ls_tree(mirror: &Path, treeish: &str) -> Result<Vec<TreeEntry>> {
    let (code, out, err) = mirror_git_raw(mirror, &[], &["ls-tree", "-r", "-z", treeish], None).await?;
    if code != Some(0) {
        bail!("git ls-tree {treeish} failed: {err}");
    }
    let mut v = Vec::new();
    for rec in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else { bail!("unexpected ls-tree output") };
        let head = String::from_utf8_lossy(&rec[..tab]);
        let mut f = head.split_whitespace();
        let (Some(mode), Some(_kind), Some(oid)) = (f.next(), f.next(), f.next()) else { bail!("unexpected ls-tree output") };
        v.push(TreeEntry { mode: mode.to_string(), oid: oid.to_string(), path: rec[tab + 1..].to_vec() });
    }
    Ok(v)
}

/// A path for display (briefs, notes, JSON): lossy UTF-8.
pub fn show_path(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

/// The conflict-marker size git uses for each path, from the
/// `conflict-marker-size` attribute read at `attr_source` (default 7).
async fn marker_sizes(mirror: &Path, attr_source: &str, paths: &[Vec<u8>]) -> Result<Vec<usize>> {
    let mut input = Vec::new();
    for p in paths {
        input.extend_from_slice(p);
        input.push(0);
    }
    let pre = vec![format!("--attr-source={attr_source}")];
    let (code, out, err) = mirror_git_raw(mirror, &pre, &["check-attr", "-z", "--stdin", "conflict-marker-size"], Some(&input)).await?;
    if code != Some(0) {
        bail!("git check-attr failed: {err}");
    }
    // Records of three NUL-ended fields: path, attribute, value.
    let fields: Vec<&[u8]> = out.split(|b| *b == 0).collect();
    let mut sizes = vec![7usize; paths.len()];
    for rec in fields.chunks(3).filter(|c| c.len() == 3) {
        if let Some(i) = paths.iter().position(|p| p.as_slice() == rec[0]) {
            if let Ok(n) = String::from_utf8_lossy(rec[2]).trim().parse::<usize>() {
                sizes[i] = n.max(1);
            }
        }
    }
    Ok(sizes)
}

/// Whether `text` holds a conflict-marker line for marker size `n`: a line
/// that starts with at least `n` `<` or `>` characters followed by a space
/// or the end of the line. Git writes exactly `n`; a longer run is counted
/// too, so a lengthened delimiter is still found (review P7-06).
pub fn has_marker(text: &[u8], n: usize) -> bool {
    text.split(|b| *b == b'\n').any(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        b"<>".iter().any(|c| {
            let run = line.iter().take_while(|b| *b == c).count();
            run >= n && matches!(line.get(run), None | Some(b' '))
        })
    })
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
/// line, by the marker size in force for that path at the integration
/// commit. Paths are compared as bytes against the resolution's tree; a path
/// the resolution deleted is not read; any other read failure is an error.
pub async fn check_no_markers(mirror: &Path, integration: &str, commit: &str, files: &[Vec<u8>]) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let entries = ls_tree(mirror, commit).await?;
    let sizes = marker_sizes(mirror, integration, files).await?;
    for (f, n) in files.iter().zip(sizes) {
        let Some(e) = entries.iter().find(|e| e.path == *f) else { continue };
        if e.mode == "160000" {
            continue;
        }
        let (code, blob, err) = mirror_git_raw(mirror, &[], &["cat-file", "blob", &e.oid], None).await?;
        if code != Some(0) {
            bail!("reading {} of the resolution failed: {err}", show_path(f));
        }
        if has_marker(&blob, n) {
            return Err(refused(format!("the resolution still has conflict markers in {}", show_path(f))));
        }
    }
    Ok(())
}

/// The paths of `commit` that the tree `merged` does not have.
pub async fn added_paths(mirror: &Path, merged: &str, commit: &str) -> Result<Vec<Vec<u8>>> {
    let before = ls_tree(mirror, merged).await?;
    Ok(ls_tree(mirror, commit).await?.into_iter().filter(|e| !before.iter().any(|b| b.path == e.path)).map(|e| e.path).collect())
}

/// Every entry of the recorded merged tree that was not in conflict is
/// present and unchanged (mode and object) in the resolution (review
/// P7-01): a lead resolves the conflicted paths and edits no other file.
pub async fn check_unconflicted_kept(mirror: &Path, conflict_tree: &str, commit: &str, files: &[Vec<u8>]) -> Result<()> {
    let merged = ls_tree(mirror, conflict_tree).await?;
    let resolved = ls_tree(mirror, commit).await?;
    for e in merged.iter().filter(|e| !files.contains(&e.path)) {
        match resolved.iter().find(|r| r.path == e.path) {
            Some(r) if r.mode == e.mode && r.oid == e.oid => {}
            Some(_) => return Err(refused(format!("the resolution changed {}, which was not in conflict", show_path(&e.path)))),
            None => return Err(refused(format!("the resolution removed {}, which was not in conflict", show_path(&e.path)))),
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
