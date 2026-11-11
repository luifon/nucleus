//! What an engineer writes into its repository (ADR-042 §3.4).
//!
//! The per-repository `output` setting of the private registry decides it:
//!
//! - `off` — nothing.
//! - `draft-pr` — the engineer's accepted knowledge as CLAUDE.md changes,
//!   proposed as a draft pull request. The network steps (fetch, push,
//!   `gh pr create`) are Nucleus code on the ADR-036 git and gh paths
//!   (`crate::work::engineer_pr`); no agent pushes and Nucleus never merges.
//! - `local` — a `CLAUDE.local.md` in the registry's checkout, excluded
//!   through the checkout's `.git/info/exclude`, never through the
//!   repository's `.gitignore` (the owner's files do not change).
//!
//! Knowledge goes into the mechanism that matches it, so CLAUDE.md does not
//! grow without limit. Code routes by the knowledge file's own structure:
//!
//! - a section whose heading is `Paths: <glob>, <glob>` (any heading level)
//!   is knowledge about those paths and becomes `.claude/rules/nucleus-<slug>.md`
//!   with `paths` frontmatter;
//! - every other section is a fact about the whole repository and goes into
//!   one managed block of CLAUDE.md, at most `[agents] claude_md_max_chars`
//!   characters.
//!
//! Procedures (skills) and rules a machine can check (hooks, tests, lints)
//! are not generated from knowledge: they are code the operator writes or
//! accepts as a skill suggestion. Code never decides that a sentence is a
//! procedure.
//!
//! Only accepted knowledge is written: the text must match its trusted hash
//! ([`super::trust::trusted_knowledge`]) and the registry its recorded hash
//! ([`super::trust::check_registry`]), so a worker that edited either file
//! cannot change what reaches a repository. The managed block and the rule
//! files are Nucleus's; the rest of CLAUDE.md, CLAUDE.local.md and the
//! exclude file are kept byte for byte.

use super::profiles::{Profile, RepoOutput};
use anyhow::{Context, Result, bail};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

/// First line of the managed block.
pub const BLOCK_BEGIN: &str = "<!-- nucleus-engineer:begin -->";
/// Last line of the managed block.
pub const BLOCK_END: &str = "<!-- nucleus-engineer:end -->";
/// The local knowledge file at the checkout's root.
pub const LOCAL_FILE: &str = "CLAUDE.local.md";
/// The line `.git/info/exclude` gets.
pub const EXCLUDE_LINE: &str = "/CLAUDE.local.md";
/// Rule files Nucleus owns: `.claude/rules/<prefix><slug>.md`.
pub const RULES_DIR: &str = ".claude/rules";
pub const RULE_PREFIX: &str = "nucleus-";
/// Largest CLAUDE.md, CLAUDE.local.md or exclude file read.
const MAX_READ: u64 = 1024 * 1024;

/// A knowledge section about some paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleFile {
    /// Repository-relative path (`.claude/rules/nucleus-<slug>.md`).
    pub path: String,
    pub globs: Vec<String>,
    pub content: String,
}

/// The knowledge routed by code.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Routed {
    /// The sections about the whole repository, in order.
    pub general: String,
    /// The `Paths:` sections.
    pub rules: Vec<RuleFile>,
}

fn heading_level(line: &str) -> Option<usize> {
    let n = line.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&n).then_some(n).filter(|_| line[n..].starts_with(' '))
}

/// A path glob code accepts: repository-relative, no `..`, ordinary
/// characters only.
fn safe_glob(g: &str) -> bool {
    !g.is_empty()
        && g.len() <= 200
        && !g.starts_with('/')
        && !g.split('/').any(|p| p == "..")
        && g.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '*' | '-' | '{' | '}' | ','))
}

/// The globs of a `Paths: a, b` heading text, when every one is safe.
fn paths_heading(text: &str) -> Option<Vec<String>> {
    let t = text.trim();
    let rest = ["Paths:", "paths:", "Path:", "path:"].iter().find_map(|p| t.strip_prefix(p))?;
    let globs: Vec<String> =
        rest.split(',').map(|g| g.trim().trim_matches('`').to_string()).filter(|g| !g.is_empty()).collect();
    (!globs.is_empty() && globs.iter().all(|g| safe_glob(g))).then_some(globs)
}

fn slug(globs: &[String]) -> String {
    let mut s = String::new();
    for c in globs.join("-").chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            s.push(c);
        } else if !s.ends_with('-') {
            s.push('-');
        }
    }
    let s: String = s.trim_matches('-').chars().take(40).collect();
    let hash = &super::trust::sha256_hex(globs.join("\n").as_bytes())[..8];
    if s.is_empty() { hash.to_string() } else { format!("{}-{hash}", s.trim_end_matches('-')) }
}

/// Split `knowledge` into the general text and the `Paths:` rule files of
/// engineer `name`. A `Paths:` section runs to the next heading of the same
/// or a higher level; a heading with an unsafe glob stays general.
pub fn route(name: &str, knowledge: &str) -> Routed {
    let mut general: Vec<&str> = Vec::new();
    let mut rules: Vec<RuleFile> = Vec::new();
    let mut current: Option<(usize, Vec<String>, Vec<&str>)> = None;
    let flush = |cur: Option<(usize, Vec<String>, Vec<&str>)>, rules: &mut Vec<RuleFile>| {
        if let Some((_, globs, body)) = cur {
            let body = body.join("\n").trim().to_string();
            if body.is_empty() {
                return;
            }
            let path = format!("{RULES_DIR}/{RULE_PREFIX}{}.md", slug(&globs));
            let front: String = globs.iter().map(|g| format!("  - \"{g}\"\n")).collect();
            let content = format!(
                "---\npaths:\n{front}---\n\n<!-- Managed by Nucleus from the accepted knowledge of the engineer `{name}`; \
                 changes here are replaced. -->\n\n{body}\n"
            );
            match rules.iter_mut().find(|r| r.path == path) {
                Some(r) => {
                    r.content = format!("{}\n{body}\n", r.content.trim_end());
                }
                None => rules.push(RuleFile { path, globs, content }),
            }
        }
    };
    for line in knowledge.lines() {
        if let Some(level) = heading_level(line) {
            if current.as_ref().is_some_and(|(l, _, _)| level <= *l) {
                flush(current.take(), &mut rules);
            }
            if current.is_none() {
                if let Some(globs) = paths_heading(&line[level..]) {
                    current = Some((level, globs, Vec::new()));
                    continue;
                }
            }
        }
        match &mut current {
            Some((_, _, body)) => body.push(line),
            None => general.push(line),
        }
    }
    flush(current.take(), &mut rules);
    Routed { general: general.join("\n").trim().to_string(), rules }
}

/// The managed block for `text`.
pub fn block(name: &str, text: &str) -> String {
    format!(
        "{BLOCK_BEGIN}\n<!-- Managed by Nucleus from the accepted knowledge of the engineer `{name}`; change it through a \
         knowledge suggestion, edits here are replaced. -->\n\n{}\n{BLOCK_END}",
        text.trim()
    )
}

/// `existing` with its managed block replaced by `new_block` (appended when
/// it has none; removed when `new_block` is `None`). Everything outside the
/// block is kept. A file with a broken block (a begin without an end, or
/// two blocks) is refused: code does not guess which text is its own.
pub fn merge_block(existing: Option<&str>, new_block: Option<&str>) -> Result<Option<String>> {
    let old = existing.unwrap_or("");
    let begins = old.matches(BLOCK_BEGIN).count();
    let ends = old.matches(BLOCK_END).count();
    if begins != ends || begins > 1 {
        bail!("the file has {begins} begin and {ends} end markers of the Nucleus block; fix it by hand first");
    }
    if begins == 1 {
        let a = old.find(BLOCK_BEGIN).expect("counted");
        let b = old.find(BLOCK_END).expect("counted");
        if b < a {
            bail!("the Nucleus block's end marker comes before its begin marker");
        }
        let before = &old[..a];
        let after = &old[b + BLOCK_END.len()..];
        return Ok(match new_block {
            Some(nb) => Some(format!("{before}{nb}{after}")),
            None => {
                let joined = format!("{}{}", before.trim_end_matches('\n'), after);
                Some(if joined.trim().is_empty() { String::new() } else { format!("{}\n", joined.trim_end()) })
            }
        });
    }
    Ok(match (existing, new_block) {
        (_, None) => existing.map(str::to_string),
        (None, Some(nb)) => Some(format!("{nb}\n")),
        (Some(e), Some(nb)) if e.trim().is_empty() => Some(format!("{nb}\n")),
        (Some(e), Some(nb)) => Some(format!("{}\n\n{nb}\n", e.trim_end_matches('\n'))),
    })
}

/// The files a `draft-pr` change writes: CLAUDE.md's new text and the rule
/// files, from the base's CLAUDE.md. Errors when the block is over
/// `max_block_chars`.
pub struct DraftFiles {
    /// CLAUDE.md after the change (`None`: unchanged and absent).
    pub claude_md: Option<String>,
    pub rules: Vec<RuleFile>,
}

pub fn draft_files(name: &str, knowledge: &str, base_claude_md: Option<&str>, max_block_chars: usize) -> Result<DraftFiles> {
    let routed = route(name, knowledge);
    let nb = (!routed.general.is_empty()).then(|| block(name, &routed.general));
    if let Some(b) = &nb {
        let n = b.chars().count();
        if n > max_block_chars {
            bail!(
                "the CLAUDE.md block of `{name}` would have {n} characters, over [agents] claude_md_max_chars = \
                 {max_block_chars}; shorten the knowledge or move path knowledge under `Paths:` headings"
            );
        }
    }
    let claude_md = merge_block(base_claude_md, nb.as_deref())?;
    Ok(DraftFiles { claude_md, rules: routed.rules })
}

/// The CLAUDE.local.md text: every section (the `Paths:` ones say which
/// paths they are about), as one managed block.
pub fn local_text(name: &str, knowledge: &str, existing: Option<&str>) -> Result<Option<String>> {
    let routed = route(name, knowledge);
    let mut text = routed.general.clone();
    for r in &routed.rules {
        let body = r.content.split("-->\n\n").nth(1).unwrap_or("").trim();
        let globs: Vec<String> = r.globs.iter().map(|g| format!("`{g}`")).collect();
        text.push_str(&format!("\n\n## Paths: {}\n\n{body}", globs.join(", ")));
    }
    let text = text.trim();
    merge_block(existing, (!text.is_empty()).then(|| block(name, text)).as_deref())
}

/// The `info/exclude` file of the git checkout at `root` (a linked
/// worktree's exclude file is its main repository's).
pub fn exclude_path(root: &Path) -> Result<PathBuf> {
    let dot = root.join(".git");
    let meta = std::fs::symlink_metadata(&dot).with_context(|| format!("{} is not the root of a git checkout", root.display()))?;
    let git_dir = if meta.is_dir() {
        dot
    } else if meta.is_file() {
        let t = std::fs::read_to_string(&dot)?;
        let p = t.trim().strip_prefix("gitdir:").map(str::trim).context(".git is a file without a gitdir line")?;
        let p = PathBuf::from(p);
        if p.is_absolute() { p } else { root.join(p) }
    } else {
        bail!("{} is a symlink; Nucleus does not follow it", dot.display());
    };
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(c) => {
            let c = PathBuf::from(c.trim());
            if c.is_absolute() { c } else { git_dir.join(c) }
        }
        Err(_) => git_dir,
    };
    Ok(common.join("info").join("exclude"))
}

/// `exclude` with [`EXCLUDE_LINE`] added when no line already excludes the
/// file; `None` when it is already there.
pub fn exclude_with_line(exclude: Option<&str>) -> Option<String> {
    let old = exclude.unwrap_or("");
    if old.lines().any(|l| matches!(l.trim(), "/CLAUDE.local.md" | "CLAUDE.local.md")) {
        return None;
    }
    let mut s = old.to_string();
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s.push_str("# Nucleus engineer knowledge (ADR-042), never committed\n");
    s.push_str(EXCLUDE_LINE);
    s.push('\n');
    Some(s)
}

/// What one output run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to do: the setting is `off`, or the knowledge is empty.
    Skipped(String),
    /// The output already matches the accepted knowledge.
    Unchanged,
    /// `local`: the files written.
    Written(Vec<String>),
    /// `draft-pr`: the draft pull request opened or updated.
    Proposed { pr_url: String, opened: bool },
    /// Refused (the reason is stored).
    Blocked(String),
}

/// The stored state of one engineer's output.
#[derive(Debug, Clone, Default, PartialEq, Eq, sqlx::FromRow, serde::Serialize)]
pub struct OutputState {
    pub profile: String,
    pub output: String,
    pub knowledge_hash: Option<String>,
    pub target: Option<String>,
    pub branch: Option<String>,
    pub pushed_sha: Option<String>,
    pub pr_url: Option<String>,
    pub outcome: String,
    pub detail: Option<String>,
    pub updated_at: String,
}

pub async fn state(pool: &SqlitePool, profile: &str) -> Result<Option<OutputState>> {
    Ok(sqlx::query_as(
        "SELECT profile, output, knowledge_hash, target, branch, pushed_sha, pr_url, outcome, detail, updated_at
           FROM repo_outputs WHERE profile = ?1",
    )
    .bind(profile)
    .fetch_optional(pool)
    .await?)
}

pub async fn all_states(pool: &SqlitePool) -> Result<Vec<OutputState>> {
    Ok(sqlx::query_as(
        "SELECT profile, output, knowledge_hash, target, branch, pushed_sha, pr_url, outcome, detail, updated_at
           FROM repo_outputs ORDER BY profile",
    )
    .fetch_all(pool)
    .await?)
}

pub async fn set_state(pool: &SqlitePool, s: &OutputState) -> Result<()> {
    sqlx::query(
        "INSERT INTO repo_outputs (profile, output, knowledge_hash, target, branch, pushed_sha, pr_url, outcome, detail, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(profile) DO UPDATE SET output = excluded.output, knowledge_hash = excluded.knowledge_hash,
           target = excluded.target, branch = excluded.branch, pushed_sha = excluded.pushed_sha,
           pr_url = excluded.pr_url, outcome = excluded.outcome, detail = excluded.detail,
           updated_at = excluded.updated_at",
    )
    .bind(&s.profile)
    .bind(&s.output)
    .bind(&s.knowledge_hash)
    .bind(&s.target)
    .bind(&s.branch)
    .bind(&s.pushed_sha)
    .bind(&s.pr_url)
    .bind(&s.outcome)
    .bind(&s.detail)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(())
}

/// The accepted knowledge an output may write, after the registry check.
pub async fn accepted_knowledge(ws: &Path, pool: &SqlitePool, profile: &Profile) -> Result<String> {
    super::trust::check_registry(pool, ws).await?;
    Ok(super::trust::trusted_knowledge(ws, Some(pool), profile).await?.text)
}

/// Write a regular file atomically, refusing a symlink at its place.
fn write_file(path: &Path, text: &str) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("{} is a symlink; Nucleus does not write through it", path.display());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    super::profiles::write_atomic(path, text)
}

/// `local`: write CLAUDE.local.md into the engineer's checkout and add it
/// to the checkout's exclude file. The checkout must be a checkout of the
/// engineer's own repository (its keys resolve to this engineer among
/// `profiles`). `.gitignore` is never read or written.
pub async fn write_local(ws: &Path, pool: &SqlitePool, profiles: &[Profile], profile: &Profile) -> Result<Outcome> {
    let Some(e) = &profile.engineer else { bail!("`{}` is not an engineer", profile.name) };
    if e.output != RepoOutput::Local {
        return Ok(Outcome::Skipped(format!("`{}` has output {}", profile.name, e.output.as_str())));
    }
    let record = |outcome: &str, detail: Option<String>, hash: Option<String>, target: Option<String>| OutputState {
        profile: profile.name.clone(),
        output: "local".into(),
        knowledge_hash: hash,
        target,
        outcome: outcome.into(),
        detail,
        ..Default::default()
    };
    let Some(checkout) = e.checkout.as_deref().map(PathBuf::from).filter(|p| p.is_dir()) else {
        let why = "the registry names no checkout of the repository on this machine (`checkout`)".to_string();
        set_state(pool, &record("blocked", Some(why.clone()), None, None)).await?;
        return Ok(Outcome::Blocked(why));
    };
    let knowledge = match accepted_knowledge(ws, pool, profile).await {
        Ok(k) => k,
        Err(err) => {
            let why = format!("{err:#}");
            set_state(pool, &record("blocked", Some(why.clone()), None, Some(checkout.display().to_string()))).await?;
            return Ok(Outcome::Blocked(why));
        }
    };
    let keys = super::repo_key::resolve(&checkout).await?;
    if super::profiles::engineer_for_keys(profiles, &keys).map(|p| p.name.as_str()) != Some(profile.name.as_str()) {
        let why = format!("{} is not a checkout of the repository of `{}`", checkout.display(), profile.name);
        set_state(pool, &record("blocked", Some(why.clone()), None, Some(checkout.display().to_string()))).await?;
        return Ok(Outcome::Blocked(why));
    }
    let hash = super::trust::sha256_hex(knowledge.as_bytes());
    let local = checkout.join(LOCAL_FILE);
    let exclude = exclude_path(&checkout)?;
    let mut written = Vec::new();
    let existing = super::profiles::read_regular(&local, MAX_READ)?;
    let new = local_text(&profile.name, &knowledge, existing.as_deref())?;
    // The exclude line first: the file never exists un-excluded.
    let ex_old = super::profiles::read_regular(&exclude, MAX_READ)?;
    if new.as_deref().is_some_and(|t| !t.is_empty()) {
        if let Some(ex_new) = exclude_with_line(ex_old.as_deref()) {
            write_file(&exclude, &ex_new)?;
            written.push(exclude.display().to_string());
        }
    }
    match new {
        Some(t) if Some(t.as_str()) != existing.as_deref() => {
            if t.is_empty() {
                std::fs::remove_file(&local).with_context(|| format!("removing {}", local.display()))?;
            } else {
                write_file(&local, &t)?;
            }
            written.push(local.display().to_string());
        }
        _ => {}
    }
    set_state(pool, &record("written", None, Some(hash), Some(checkout.display().to_string()))).await?;
    Ok(if written.is_empty() { Outcome::Unchanged } else { Outcome::Written(written) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: &str = "# Build\nRun `make check`.\n\n## Paths: src/api/**, `src/web/*.ts`\nHandlers return `Result`.\n\n### Detail\nStill api.\n\n## Release\nTag first.\n";

    #[test]
    fn path_sections_become_rules_and_the_rest_stays_general() {
        let r = route("widget", K);
        assert_eq!(r.rules.len(), 1);
        let rule = &r.rules[0];
        assert!(rule.path.starts_with(".claude/rules/nucleus-src-api-src-web-ts-"), "{}", rule.path);
        assert_eq!(rule.globs, ["src/api/**", "src/web/*.ts"]);
        assert!(rule.content.starts_with("---\npaths:\n  - \"src/api/**\"\n  - \"src/web/*.ts\"\n---\n"), "{}", rule.content);
        assert!(rule.content.contains("Handlers return") && rule.content.contains("Still api."));
        assert!(r.general.contains("make check") && r.general.contains("## Release") && !r.general.contains("Handlers"));
    }

    #[test]
    fn an_unsafe_glob_keeps_the_section_general() {
        let r = route("w", "## Paths: ../outside/**\nSecret place.\n");
        assert!(r.rules.is_empty());
        assert!(r.general.contains("Secret place"));
        assert!(route("w", "## Paths: /etc/*\nx\n").rules.is_empty());
    }

    #[test]
    fn the_block_replaces_only_its_own_text() {
        let base = "# Project\n\nOwner text.\n";
        let first = merge_block(Some(base), Some(&block("w", "Fact one."))).unwrap().unwrap();
        assert!(first.starts_with(base.trim_end()) && first.contains("Fact one."), "{first}");
        let second = merge_block(Some(&first), Some(&block("w", "Fact two."))).unwrap().unwrap();
        assert!(second.contains("Fact two.") && !second.contains("Fact one.") && second.starts_with("# Project\n\nOwner text.\n"));
        let removed = merge_block(Some(&second), None).unwrap().unwrap();
        assert_eq!(removed, "# Project\n\nOwner text.\n");
        // A broken block is refused.
        assert!(merge_block(Some(&format!("{BLOCK_BEGIN}\nx\n")), Some("y")).is_err());
        assert!(merge_block(Some(&format!("{}{}", first, first)), Some("y")).is_err());
        assert_eq!(merge_block(None, Some("B")).unwrap().as_deref(), Some("B\n"));
        assert_eq!(merge_block(None, None).unwrap(), None);
    }

    #[test]
    fn the_claude_md_block_has_a_size_limit() {
        let big = "x".repeat(500);
        assert!(draft_files("w", &big, None, 400).is_err());
        let ok = draft_files("w", &big, Some("# Mine\n"), 2000).unwrap();
        assert!(ok.claude_md.unwrap().starts_with("# Mine\n"));
        // Path knowledge does not count against the CLAUDE.md block.
        let paths = format!("## Paths: src/**\n{big}\n");
        let p = draft_files("w", &paths, None, 400).unwrap();
        assert_eq!((p.claude_md, p.rules.len()), (None, 1));
    }

    #[test]
    fn the_exclude_line_is_added_once() {
        let a = exclude_with_line(Some("# git ls-files --others\n*.tmp")).unwrap();
        assert!(a.starts_with("# git ls-files --others\n*.tmp\n") && a.ends_with("/CLAUDE.local.md\n"));
        assert_eq!(exclude_with_line(Some(&a)), None);
        assert_eq!(exclude_with_line(Some("CLAUDE.local.md\n")), None);
    }

    #[test]
    fn a_worktree_uses_the_main_repositorys_exclude_file() {
        let d = tempfile::tempdir().unwrap();
        let main = d.path().join("main");
        let wt = d.path().join("wt");
        std::fs::create_dir_all(main.join(".git/worktrees/wt")).unwrap();
        std::fs::write(main.join(".git/worktrees/wt/commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", main.join(".git/worktrees/wt").display())).unwrap();
        let p = exclude_path(&wt).unwrap();
        assert_eq!(p, main.join(".git/worktrees/wt/../../info/exclude"));
        assert_eq!(exclude_path(&main).unwrap(), main.join(".git/info/exclude"));
    }
}
