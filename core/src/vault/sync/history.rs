//! The primary's git history of the vault (ADR-047 §5).
//!
//! Every machine in the sync can change or delete shared notes, and
//! Syncthing applies such a change everywhere. The primary commits the
//! vault to a local git repository on a schedule (`[vault_sync]
//! history_cron`, default hourly) so any change from any machine can be
//! found and reverted. This is a history, not the sync method.
//!
//! - The git directory lives outside the vault (`history_git_dir`, default
//!   `memory/vault_history.git`), so nothing of it syncs and Obsidian never
//!   sees it. The vault is its work tree.
//! - git runs from a canonical path pinned by SHA-256 for the run
//!   ([`crate::work::tools::Pin`]), with no global or system config, hooks
//!   off, no prompt, and a cleared environment.
//! - Credential notes stay out: the floor patterns, the folded credential
//!   names and the content-flagged notes of [`super::stignore::collect`]
//!   are written to the repository's `info/exclude` before every commit. A
//!   tracked note that became a credential note is removed from the index
//!   **before** `git add`, so its new content is never written as an object.
//!   Syncthing's own files and conflict copies are not committed.
//! - [`History::purge`] (`nucleus vault-sync history-purge`) removes
//!   credential content that reached the repository anyway (a commit made
//!   before a note was flagged, a path the operator names): it rewrites
//!   every commit without those files and drops every unreachable object.
//!
//! Restore a note: `git --git-dir <dir> --work-tree <vault> log -- <path>`,
//! then `git … checkout <commit> -- <path>` (or `<commit>^` for a deleted
//! note).

use super::super::exclude::{fold, Exclusions, GlobSet};
use super::stignore::Excluded;
use crate::work::tools::{resolve_bin, Pin};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// Commit identity: code-owned, names no person.
const AUTHOR_NAME: &str = "Nucleus vault history";
const AUTHOR_EMAIL: &str = "nucleus-vault-history";

/// Always kept out of the history: Syncthing's files, conflict copies (the
/// resolver merges or reports them), and this module's temporary files.
const STATIC_EXCLUDES: &[&str] = &[
    ".stfolder",
    ".stversions/",
    ".stignore",
    ".stignore.nucleus-*",
    ".syncthing.*",
    "~syncthing~*",
    "*.sync-conflict-*",
];

pub struct History {
    git: Pin,
    git_dir: PathBuf,
    vault: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    Unchanged,
    Committed { commit: String, files: usize },
}

impl History {
    /// Pin git and name the repository. `git_dir` relative to the
    /// workspace root.
    pub fn new(git_bin: &str, workspace_root: &Path, git_dir: &str, vault: &Path) -> Result<Self> {
        let git = Pin::new(&resolve_bin(git_bin)?)?;
        let git_dir = if Path::new(git_dir).is_absolute() {
            PathBuf::from(git_dir)
        } else {
            workspace_root.join(git_dir)
        };
        let vault = vault.canonicalize().with_context(|| format!("vault {}", vault.display()))?;
        // Compared canonically: a path through a symlink into the vault is
        // inside it.
        if canonical_prefix(&git_dir).starts_with(&vault) {
            bail!("[vault_sync] history_git_dir must be outside the vault (it would sync)");
        }
        Ok(Self { git, git_dir, vault })
    }

    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    async fn git(&self, args: &[&str]) -> Result<std::process::Output> {
        self.git_with(args, &[], None).await
    }

    /// git with extra environment and, optionally, bytes on stdin.
    async fn git_with(&self, args: &[&str], envs: &[(&str, &str)], input: Option<Vec<u8>>) -> Result<std::process::Output> {
        let mut cmd = self.git.command()?;
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.git_dir)
            .env("LC_ALL", "C")
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_WORK_TREE", &self.vault)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            // A note path is a path, never pathspec magic (`*`, `:(...)`).
            .env("GIT_LITERAL_PATHSPECS", "1")
            .envs(envs.iter().copied())
            .args(["-c", "core.hooksPath=/dev/null", "-c", "core.quotepath=false"])
            .args(args)
            .current_dir(&self.vault)
            .kill_on_drop(true);
        let Some(input) = input else {
            cmd.stdin(std::process::Stdio::null());
            return cmd.output().await.context("running git");
        };
        cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().context("running git")?;
        let mut stdin = child.stdin.take().context("git stdin")?;
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let r = stdin.write_all(&input).await;
            drop(stdin);
            r
        });
        let out = child.wait_with_output().await.context("running git")?;
        writer.await?.context("writing to git")?;
        Ok(out)
    }

    async fn git_with_ok(&self, args: &[&str], envs: &[(&str, &str)], input: Option<Vec<u8>>) -> Result<Vec<u8>> {
        let out = self.git_with(args, envs, input).await?;
        if !out.status.success() {
            bail!("git {} failed: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(out.stdout)
    }

    async fn git_ok(&self, args: &[&str]) -> Result<String> {
        let out = self.git(args).await?;
        if !out.status.success() {
            bail!("git {} failed: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Create the repository on first use.
    pub async fn ensure_init(&self) -> Result<()> {
        if self.git_dir.join("HEAD").is_file() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.git_dir)?;
        self.git_ok(&["init", "-q"]).await?;
        for (k, v) in [
            ("user.name", AUTHOR_NAME),
            ("user.email", AUTHOR_EMAIL),
            ("core.ignorecase", "true"),
            ("core.precomposeunicode", "true"),
            ("commit.gpgsign", "false"),
        ] {
            self.git_ok(&["config", k, v]).await?;
        }
        Ok(())
    }

    /// Write `info/exclude` from the credential list.
    fn write_excludes(&self, ex: &Excluded) -> Result<()> {
        let mut s = String::from("# generated by nucleus vault-sync (ADR-047); replaced before every commit\n");
        for p in STATIC_EXCLUDES {
            s.push_str(p);
            s.push('\n');
        }
        for g in &ex.globs {
            s.push_str(g);
            s.push('\n');
        }
        for n in ex.names.iter().chain(&ex.notes) {
            s.push('/');
            s.push_str(&gitignore_escape(n));
            s.push('\n');
        }
        let info = self.git_dir.join("info");
        std::fs::create_dir_all(&info)?;
        std::fs::write(info.join("exclude"), s)?;
        Ok(())
    }

    /// Commit the vault as it is now. `Unchanged` when nothing differs from
    /// the last commit.
    pub async fn commit(&self, ex: &Excluded, message: &str) -> Result<CommitOutcome> {
        self.ensure_init().await?;
        self.write_excludes(ex)?;
        // A tracked note that is now excluded leaves the index first: once
        // it is untracked and ignored, `add` skips it, so its new content
        // (the credential) is never written as an object.
        let ignored = self.git_ok(&["ls-files", "-z", "-c", "-i", "--exclude-standard"]).await?;
        let ignored: Vec<&str> = ignored.split('\0').filter(|s| !s.is_empty()).collect();
        for chunk in ignored.chunks(200) {
            let mut args = vec!["rm", "--cached", "-q", "--"];
            args.extend(chunk.iter().copied());
            self.git_ok(&args).await?;
        }
        self.git_ok(&["add", "-A"]).await?;
        let names = self.git_ok(&["diff", "--cached", "--name-only", "-z"]).await?;
        let files = names.split('\0').filter(|s| !s.is_empty()).count();
        if files == 0 {
            return Ok(CommitOutcome::Unchanged);
        }
        self.git_ok(&["commit", "-q", "--no-verify", "-m", message]).await?;
        let commit = self.git_ok(&["rev-parse", "HEAD"]).await?.trim().to_string();
        Ok(CommitOutcome::Committed { commit, files })
    }

    /// Commits that touched `rel`, newest first (at most `limit`).
    pub async fn commits_of(&self, rel: &str, limit: usize) -> Result<Vec<String>> {
        if !self.git_dir.join("HEAD").is_file() {
            return Ok(Vec::new());
        }
        let n = format!("-n{limit}");
        let out = self.git(&["log", "--format=%H", &n, "--", rel]).await?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        Ok(String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect())
    }

    /// The text of `rel` at `commit`, when it existed there and is UTF-8.
    pub async fn show(&self, commit: &str, rel: &str) -> Result<Option<String>> {
        let spec = format!("{commit}:{rel}");
        let out = self.git(&["show", &spec]).await?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(String::from_utf8(out.stdout).ok())
    }
}

/// What [`History::purge`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct PurgeReport {
    /// Commits in the history.
    pub commits: usize,
    /// File versions removed from the commits.
    pub removed: usize,
    /// The commits were rewritten (their IDs changed).
    pub rewritten: bool,
}

impl History {
    /// Remove credential content from the repository: every commit is
    /// rewritten without the files that are credential notes **now** (`ex`'s
    /// floor names, matched folded; its listed notes and names; any
    /// version of a note whose content `rules` flags) and without `paths`
    /// (vault-relative files or folders the operator names). Then every
    /// object no commit reaches is dropped (`reflog expire`, `gc --prune=now`),
    /// which also removes a credential blob an earlier commit wrote and
    /// unstaged. Commit dates and messages are kept; commit IDs change.
    pub async fn purge(&self, ex: &Excluded, rules: &Exclusions, paths: &[String]) -> Result<PurgeReport> {
        let mut report = PurgeReport::default();
        if !self.git_dir.join("HEAD").is_file() {
            return Ok(report);
        }
        let head = self.git(&["rev-parse", "-q", "--verify", "HEAD"]).await?;
        if head.status.success() {
            let old_head = String::from_utf8_lossy(&head.stdout).trim().to_string();
            let commits: Vec<String> = self
                .git_ok(&["rev-list", "--reverse", "--topo-order", "HEAD"])
                .await?
                .lines()
                .map(str::to_string)
                .collect();
            report.commits = commits.len();
            let listed: Vec<&str> = ex.notes.iter().chain(&ex.names).chain(paths).map(|p| p.trim_matches('/')).collect();
            // The floor without its dot-entry rule (`.obsidian/` is kept),
            // matched on folded names like ADR-035.
            let floor = GlobSet::new(&ex.globs)?;
            let named = |path: &str| {
                floor.matches(&fold(path))
                    || listed.iter().any(|l| path == *l || path.strip_prefix(*l).is_some_and(|r| r.starts_with('/')))
            };
            // Every commit's files; the content of each Markdown blob is
            // read once.
            let mut trees: Vec<Vec<(String, String, String)>> = Vec::new();
            let mut to_read: Vec<String> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for c in &commits {
                let raw = self.git_with_ok(&["ls-tree", "-r", "-z", "--full-tree", c], &[], None).await?;
                let mut entries = Vec::new();
                for e in raw.split(|b| *b == 0).filter(|e| !e.is_empty()) {
                    let e = String::from_utf8_lossy(e);
                    let Some((meta, path)) = e.split_once('\t') else { continue };
                    let mut m = meta.split(' ');
                    let (Some(mode), Some(_kind), Some(sha)) = (m.next(), m.next(), m.next()) else { continue };
                    if path.to_ascii_lowercase().ends_with(".md") && seen.insert(sha.to_string()) {
                        to_read.push(sha.to_string());
                    }
                    entries.push((mode.to_string(), sha.to_string(), path.to_string()));
                }
                trees.push(entries);
            }
            let flagged = self.flagged_blobs(&to_read, rules).await?;
            let mut changed = false;
            let mut kept_trees = Vec::new();
            for entries in trees {
                let before = entries.len();
                let kept: Vec<_> = entries.into_iter().filter(|(_, sha, path)| !named(path) && !flagged.contains(sha)).collect();
                report.removed += before - kept.len();
                changed |= kept.len() != before;
                kept_trees.push(kept);
            }
            if changed {
                let index = self.git_dir.join("nucleus-purge-index");
                let index_s = index.to_string_lossy().into_owned();
                let mut parent: Option<String> = None;
                for (c, kept) in commits.iter().zip(kept_trees) {
                    let env = [("GIT_INDEX_FILE", index_s.as_str())];
                    self.git_with_ok(&["read-tree", "--empty"], &env, None).await?;
                    let mut info = Vec::new();
                    for (mode, sha, path) in &kept {
                        info.extend_from_slice(format!("{mode} {sha}\t{path}").as_bytes());
                        info.push(0);
                    }
                    self.git_with_ok(&["update-index", "-z", "--index-info"], &env, Some(info)).await?;
                    let tree = String::from_utf8_lossy(&self.git_with_ok(&["write-tree"], &env, None).await?).trim().to_string();
                    let meta = self.git_with_ok(&["log", "-1", "--format=%aI%x00%cI%x00%B", c], &[], None).await?;
                    let meta = String::from_utf8_lossy(&meta).into_owned();
                    let mut parts = meta.splitn(3, '\0');
                    let (ad, cd, msg) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or("vault history"));
                    let mut args = vec!["commit-tree", tree.as_str()];
                    if let Some(p) = &parent {
                        args.extend(["-p", p.as_str()]);
                    }
                    let msg = msg.trim_end().to_string();
                    args.extend(["-m", msg.as_str()]);
                    let env = [("GIT_AUTHOR_DATE", ad), ("GIT_COMMITTER_DATE", cd)];
                    let new = self.git_with_ok(&args, &env, None).await?;
                    parent = Some(String::from_utf8_lossy(&new).trim().to_string());
                }
                let _ = std::fs::remove_file(&index);
                let branch = self.git_ok(&["symbolic-ref", "-q", "HEAD"]).await?.trim().to_string();
                let new_head = parent.context("no commit rewritten")?;
                self.git_ok(&["update-ref", &branch, &new_head, &old_head]).await?;
                // The index follows the new HEAD (it may still name a
                // removed blob).
                self.git_ok(&["read-tree", "HEAD"]).await?;
                report.rewritten = true;
            }
        }
        self.git_ok(&["reflog", "expire", "--expire=now", "--expire-unreachable=now", "--all"]).await?;
        self.git_ok(&["gc", "-q", "--prune=now"]).await?;
        Ok(report)
    }

    /// Which of these blobs hold credential content (`rules`' content
    /// detector), read in batches with `git cat-file --batch`.
    async fn flagged_blobs(&self, shas: &[String], rules: &Exclusions) -> Result<std::collections::HashSet<String>> {
        let mut out = std::collections::HashSet::new();
        for chunk in shas.chunks(256) {
            let mut input = Vec::new();
            for s in chunk {
                input.extend_from_slice(s.as_bytes());
                input.push(b'\n');
            }
            let data = self.git_with_ok(&["cat-file", "--batch"], &[], Some(input)).await?;
            let mut rest: &[u8] = &data;
            while !rest.is_empty() {
                let nl = rest.iter().position(|b| *b == b'\n').context("git cat-file: truncated header")?;
                let header = String::from_utf8_lossy(&rest[..nl]).into_owned();
                rest = &rest[nl + 1..];
                let mut h = header.split(' ');
                let (Some(sha), Some(kind), Some(size)) = (h.next(), h.next(), h.next()) else { continue };
                let size: usize = size.parse().context("git cat-file: size")?;
                let body = rest.get(..size).context("git cat-file: truncated object")?;
                rest = rest.get(size + 1..).unwrap_or(&[]);
                if kind == "blob" && size as u64 <= super::super::MAX_NOTE_BYTES {
                    if let Ok(text) = std::str::from_utf8(body) {
                        if rules.content_excluded(text) {
                            out.insert(sha.to_string());
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

/// `p` with its longest existing ancestor canonicalized (symlinks
/// resolved) and the rest appended.
fn canonical_prefix(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = p.to_path_buf();
    loop {
        if let Ok(c) = cur.canonicalize() {
            return rest.into_iter().rev().fold(c, |acc, n: std::ffi::OsString| acc.join(n));
        }
        match (cur.file_name().map(|n| n.to_os_string()), cur.parent()) {
            (Some(n), Some(parent)) => {
                rest.push(n);
                cur = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
}

fn gitignore_escape(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']' | '!' | '#') {
            out.push('\\');
        }
        out.push(c);
    }
    // Trailing spaces are ignored by git unless escaped.
    if out.ends_with(' ') {
        out.pop();
        out.push_str("\\ ");
    }
    out
}

/// Whether the history is due: the first match of `cron` after `last`
/// (in `NUCLEUS_TZ`) is at or before `now`. No `last`: due now (the first
/// snapshot).
pub fn due(cron: &str, last: Option<chrono::DateTime<chrono::Utc>>, now: chrono::DateTime<chrono::Utc>) -> Result<bool> {
    let Some(last) = last else { return Ok(true) };
    Ok(next_match(cron, last)? <= now)
}

pub fn next_match(cron: &str, after: chrono::DateTime<chrono::Utc>) -> Result<chrono::DateTime<chrono::Utc>> {
    use std::str::FromStr;
    let parsed = croner::Cron::from_str(cron).map_err(|e| anyhow::anyhow!("[vault_sync] history_cron {cron:?}: {e}"))?;
    let tz = tz();
    let next = parsed
        .find_next_occurrence(&after.with_timezone(&tz), false)
        .map_err(|e| anyhow::anyhow!("[vault_sync] history_cron {cron:?} has no future match: {e}"))?;
    Ok(next.with_timezone(&chrono::Utc))
}

fn tz() -> chrono_tz::Tz {
    for c in [std::env::var("NUCLEUS_TZ").ok(), std::env::var("TZ").ok()].into_iter().flatten() {
        if let Ok(tz) = c.parse::<chrono_tz::Tz>() {
            return tz;
        }
    }
    chrono_tz::UTC
}

#[cfg(test)]
mod tests {
    use super::super::stignore::floor_globs;
    use super::*;
    use chrono::TimeZone;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn excluded(vault: &Path) -> Excluded {
        super::super::stignore::collect(vault, "").unwrap()
    }

    #[tokio::test]
    async fn commits_changes_and_deletions_restorably_without_credentials() {
        let ws = tempfile::tempdir().unwrap();
        let v = tempfile::tempdir().unwrap();
        write(v.path(), "2-Daily-Notes/2026-11-11.md", "# day\n\nfirst\n");
        write(v.path(), "3-Projects/Alpha/plan.md", "# plan\n");
        write(v.path(), "4-Areas/Wifi/router.md", "Password: s3cr3tvalue99\n");
        write(v.path(), "5-Resources/api-key notes.md", "named\n");
        write(v.path(), "3-Projects/Alpha/plan.sync-conflict-20261111-101500-ABCDEFG.md", "x\n");
        write(v.path(), ".stfolder/marker", "");
        let h = History::new("git", ws.path(), "memory/vault_history.git", v.path()).unwrap();
        let first = h.commit(&excluded(v.path()), "vault history").await.unwrap();
        let CommitOutcome::Committed { files, .. } = first else { panic!("{first:?}") };
        assert_eq!(files, 2, "only the two ordinary notes");
        assert_eq!(h.commit(&excluded(v.path()), "vault history").await.unwrap(), CommitOutcome::Unchanged);

        // A change and a deletion on "another machine" (synced in).
        write(v.path(), "2-Daily-Notes/2026-11-11.md", "# day\n\nfirst\nsecond\n");
        std::fs::remove_file(v.path().join("3-Projects/Alpha/plan.md")).unwrap();
        let CommitOutcome::Committed { commit, files } = h.commit(&excluded(v.path()), "vault history").await.unwrap()
        else {
            panic!()
        };
        assert_eq!(files, 2);
        let log = h.commits_of("3-Projects/Alpha/plan.md", 10).await.unwrap();
        assert_eq!(log.len(), 2, "added, then deleted");
        assert_eq!(log[0], commit);
        // Restorable from the commit before the deletion.
        assert_eq!(h.show(&log[1], "3-Projects/Alpha/plan.md").await.unwrap().as_deref(), Some("# plan\n"));
        assert_eq!(h.show(&commit, "3-Projects/Alpha/plan.md").await.unwrap(), None);

        // A tracked note that becomes a credential note leaves the index.
        write(v.path(), "2-Daily-Notes/2026-11-11.md", "# day\n\nToken: ghp_abcdefghijklmnopqrstuvwxyz0123456789\n");
        let out = h.commit(&excluded(v.path()), "vault history").await.unwrap();
        assert!(matches!(out, CommitOutcome::Committed { .. }));
        let head = h.git_ok(&["ls-files"]).await.unwrap();
        assert!(!head.contains("2026-11-11.md"), "{head}");
        assert!(h.git_dir().starts_with(ws.path()));
        // Review M5: and its new content was never written as an object.
        assert!(!all_objects(&h).await.contains("ghp_"), "the credential blob is in the object store");
    }

    /// Every object in the repository, reachable or not, as text.
    async fn all_objects(h: &History) -> String {
        let out = h.git_with_ok(&["cat-file", "--batch-all-objects", "--batch"], &[], None).await.unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    /// The purge removes credential content that reached the history
    /// (here: committed before the note was flagged, and a path the
    /// operator names) from every commit and the object store, and keeps
    /// the rest of the history.
    #[tokio::test]
    async fn purge_removes_credential_content_from_every_commit() {
        let ws = tempfile::tempdir().unwrap();
        let v = tempfile::tempdir().unwrap();
        write(v.path(), "3-Projects/Alpha/plan.md", "# plan\n");
        write(v.path(), "2-Daily-Notes/2026-11-11.md", "# day\n\nToken: ghp_abcdefghijklmnopqrstuvwxyz0123456789\n");
        write(v.path(), "0-Inbox/vpn.md", "# vpn\n\nshared-word-zebra\n");
        write(v.path(), ".obsidian/app.json", "{}\n");
        let h = History::new("git", ws.path(), "memory/vault_history.git", v.path()).unwrap();
        // An exclusion list from before the detector knew this note.
        let none = Excluded { globs: floor_globs(), notes: vec![], names: vec![] };
        h.commit(&none, "vault history").await.unwrap();
        write(v.path(), "3-Projects/Alpha/plan.md", "# plan\n\nstep two\n");
        h.commit(&none, "vault history").await.unwrap();
        assert!(all_objects(&h).await.contains("ghp_"));

        let rules = Exclusions::new(&[], "").unwrap();
        let r = h.purge(&excluded(v.path()), &rules, &["0-Inbox/vpn.md".to_string()]).await.unwrap();
        assert!(r.rewritten, "{r:?}");
        assert_eq!(r.commits, 2);
        assert_eq!(r.removed, 4, "two files in each of two commits: {r:?}");
        let objects = all_objects(&h).await;
        assert!(!objects.contains("ghp_") && !objects.contains("zebra"), "{objects}");
        let log = h.commits_of("3-Projects/Alpha/plan.md", 10).await.unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(h.show(&log[1], "3-Projects/Alpha/plan.md").await.unwrap().as_deref(), Some("# plan\n"));
        assert_eq!(h.show(&log[0], ".obsidian/app.json").await.unwrap().as_deref(), Some("{}\n"), "dot folders stay");
        // The next commit works on the rewritten history, and a second
        // purge has nothing to rewrite (the operator moved the named note
        // out of the vault).
        std::fs::remove_file(v.path().join("0-Inbox/vpn.md")).unwrap();
        write(v.path(), "3-Projects/Alpha/plan.md", "# plan\n\nstep three\n");
        assert!(matches!(h.commit(&excluded(v.path()), "vault history").await.unwrap(), CommitOutcome::Committed { .. }));
        let again = h.purge(&excluded(v.path()), &rules, &["0-Inbox/vpn.md".to_string()]).await.unwrap();
        assert!(!again.rewritten, "{again:?}");
    }

    /// Review L8: a note path with pathspec characters is read literally.
    #[tokio::test]
    async fn note_paths_are_literal_pathspecs() {
        let ws = tempfile::tempdir().unwrap();
        let v = tempfile::tempdir().unwrap();
        write(v.path(), "a/x[1].md", "one\n");
        write(v.path(), "a/x1.md", "other\n");
        let h = History::new("git", ws.path(), "memory/vault_history.git", v.path()).unwrap();
        h.commit(&excluded(v.path()), "vault history").await.unwrap();
        write(v.path(), "a/x1.md", "other two\n");
        h.commit(&excluded(v.path()), "vault history").await.unwrap();
        assert_eq!(h.commits_of("a/x[1].md", 10).await.unwrap().len(), 1);
        assert_eq!(h.commits_of("a/*", 10).await.unwrap().len(), 0);
    }

    #[test]
    fn refuses_a_git_dir_inside_the_vault() {
        let v = tempfile::tempdir().unwrap();
        let abs = v.path().canonicalize().unwrap().join(".history");
        assert!(History::new("git", v.path(), abs.to_str().unwrap(), v.path()).is_err());
        // Review L9: also through a symlink into the vault.
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("memory")).unwrap();
        std::os::unix::fs::symlink(v.path(), ws.path().join("memory/linked")).unwrap();
        assert!(History::new("git", ws.path(), "memory/linked/history.git", v.path()).is_err());
        assert!(History::new("git", ws.path(), "memory/vault_history.git", v.path()).is_ok());
    }

    #[test]
    fn escapes_gitignore_specials() {
        assert_eq!(gitignore_escape("a [b]!#*.md"), "a \\[b\\]\\!\\#\\*.md");
        assert_eq!(gitignore_escape("x "), "x\\ ");
    }

    #[test]
    fn schedule() {
        let t = |h, m| chrono::Utc.with_ymd_and_hms(2026, 11, 11, h, m, 0).unwrap();
        assert!(due("0 * * * *", None, t(10, 5)).unwrap(), "first snapshot at once");
        assert!(!due("0 * * * *", Some(t(10, 5)), t(10, 59)).unwrap());
        assert!(due("0 * * * *", Some(t(10, 5)), t(11, 0)).unwrap());
        assert!(due("bad", Some(t(10, 5)), t(11, 0)).is_err());
    }
}
