//! The work log of a profile (ADR-042 §3.5): one JSON line per entry in
//! `.nucleus/agents/<name>/worklog.jsonl`, written by code only.
//!
//! The pipeline appends one entry per item result (`merged` or
//! `not_merged`, from the ADR-036 review poll) with the item, its plan
//! version and the collaborators' review comments on the pull request.
//! No agent writes the log: worker sessions that run as a profile are
//! denied the file tools under `.nucleus/agents/`
//! ([`super::profiles::worker_denied_paths`]), and before every append the
//! file must equal its last committed version in `.nucleus/`, so a change
//! made outside this module stops the next append instead of being
//! committed under it.

use super::private_git;
use super::profiles::{self, Profile};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Longest review comment kept in an entry.
pub const MAX_COMMENT_CHARS: usize = 2_000;
/// Most review comments kept in an entry.
pub const MAX_COMMENTS: usize = 30;
/// Largest work log read.
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// A pull-request review comment by a collaborator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct ReviewComment {
    pub author: String,
    pub body: String,
    /// `review`, `review-comment` (on a line) or `comment`.
    pub kind: String,
    pub url: Option<String>,
    pub at: Option<String>,
}

/// One entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct WorkLogEntry {
    /// Unique per entry: `item-<n>-<result>`.
    pub key: String,
    pub at: String,
    #[ts(type = "number")]
    pub item: i64,
    pub repo: String,
    #[ts(type = "number | null")]
    pub plan_version: Option<i64>,
    /// `merged` or `not_merged`.
    pub result: String,
    pub pr_url: Option<String>,
    /// Nucleus's own test run before the pull request.
    pub tests: Option<String>,
    pub classification: Option<String>,
    pub review_comments: Vec<ReviewComment>,
}

impl WorkLogEntry {
    pub fn key_for(item: i64, result: &str) -> String {
        format!("item-{item}-{result}")
    }
}

/// Every entry of a profile's work log, oldest first. Lines that are not
/// entries are skipped.
pub fn read(workspace_root: &Path, profile: &Profile) -> Result<Vec<WorkLogEntry>> {
    let text = profiles::read_regular(&profile.worklog_path(workspace_root), MAX_LOG_BYTES)?.unwrap_or_default();
    Ok(text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
}

fn clip(s: &str, max: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= max {
        return t.to_string();
    }
    let mut out: String = t.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Append `entry` and commit it in `.nucleus/`. Returns false when an
/// entry with the same key is already there. Refused when the log differs
/// from its last committed version (it was changed outside this module).
pub fn append(workspace_root: &Path, profile: &Profile, mut entry: WorkLogEntry) -> Result<bool> {
    if !matches!(entry.result.as_str(), "merged" | "not_merged") {
        bail!("a work-log result is merged or not_merged, not {:?}", entry.result);
    }
    let _lock = profiles::lock_registry(workspace_root)?;
    profiles::ensure_real_dirs(workspace_root, Some(&profile.name))?;
    let path = profile.worklog_path(workspace_root);
    let current = profiles::read_regular(&path, MAX_LOG_BYTES)?.unwrap_or_default();
    let private = crate::skills::private_dir(workspace_root);
    if private_git::is_repo(&private) {
        let committed = private_git::head_text(&private, &profile.worklog_rel())?.unwrap_or_default();
        if committed != current {
            bail!(
                "the work log of `{}` differs from its last commit in .nucleus; it was changed outside Nucleus code. \
                 Check {} and commit or restore it before the next entry",
                profile.name,
                path.display()
            );
        }
    }
    if current.lines().filter_map(|l| serde_json::from_str::<WorkLogEntry>(l).ok()).any(|e| e.key == entry.key) {
        return Ok(false);
    }
    entry.review_comments.truncate(MAX_COMMENTS);
    for c in &mut entry.review_comments {
        c.body = clip(&c.body, MAX_COMMENT_CHARS);
    }
    let line = serde_json::to_string(&entry)?;
    let text = if current.is_empty() || current.ends_with('\n') { format!("{current}{line}\n") } else { format!("{current}\n{line}\n") };
    std::fs::create_dir_all(profile.dir(workspace_root)).with_context(|| format!("creating {}", profile.dir(workspace_root).display()))?;
    profiles::ensure_real_dirs(workspace_root, Some(&profile.name))?;
    profiles::write_atomic(&path, &text)?;
    private_git::commit_paths(&private, &[&profile.worklog_rel()], &format!("agents: work log of {} ({})", profile.name, entry.key))?;
    Ok(true)
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;
    use crate::agents::profiles::{EngineerRepo, ProfileKind, ProfileSource, RepoOutput};

    pub(crate) fn engineer(name: &str) -> Profile {
        Profile {
            name: name.into(),
            kind: ProfileKind::Engineer,
            source: ProfileSource::Registry,
            agent_label: format!("engineer-{name}"),
            description: None,
            skills: vec![],
            permission: None,
            engineer: Some(EngineerRepo { github: Some("acme/widget".into()), root_commit: None, output: RepoOutput::Off, related: vec![], checkout: None }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::tests_support::engineer;

    fn entry(item: i64, result: &str) -> WorkLogEntry {
        WorkLogEntry {
            key: WorkLogEntry::key_for(item, result),
            at: "2026-11-11T00:00:00Z".into(),
            item,
            repo: "acme/widget".into(),
            plan_version: Some(2),
            result: result.into(),
            pr_url: None,
            tests: Some("passed".into()),
            classification: Some("complex".into()),
            review_comments: vec![ReviewComment { author: "dev".into(), body: "x".repeat(5000), kind: "review".into(), url: None, at: None }],
        }
    }

    #[test]
    fn entries_are_appended_once_and_committed() {
        let d = tempfile::tempdir().unwrap();
        private_git::init_for_test(&crate::skills::private_dir(d.path()));
        let p = engineer("widget");
        assert!(append(d.path(), &p, entry(1, "merged")).unwrap());
        assert!(!append(d.path(), &p, entry(1, "merged")).unwrap());
        assert!(append(d.path(), &p, entry(2, "not_merged")).unwrap());
        let all = read(d.path(), &p).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].review_comments[0].body.chars().count(), MAX_COMMENT_CHARS);
        let committed = private_git::head_text(&crate::skills::private_dir(d.path()), &p.worklog_rel()).unwrap().unwrap();
        assert_eq!(committed.lines().count(), 2);
        assert!(append(d.path(), &p, entry(3, "open")).is_err());
    }

    #[test]
    fn a_log_changed_outside_code_stops_the_next_append() {
        let d = tempfile::tempdir().unwrap();
        private_git::init_for_test(&crate::skills::private_dir(d.path()));
        let p = engineer("widget");
        append(d.path(), &p, entry(1, "merged")).unwrap();
        let path = p.worklog_path(d.path());
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"key\":\"forged\"}\n");
        std::fs::write(&path, text).unwrap();
        let err = append(d.path(), &p, entry(2, "merged")).unwrap_err();
        assert!(err.to_string().contains("changed outside Nucleus code"), "{err}");
    }

    #[test]
    fn worker_rules_cover_the_agents_tree() {
        let rules = profiles::worker_denied_paths(Path::new("/ws"));
        assert!(rules.contains(&"Edit(//ws/.nucleus/agents/**)".to_string()));
        assert!(rules.contains(&"Write(//ws/.nucleus/agents/**)".to_string()));
    }
}
