//! The cleanup plan (ADR-045 §5 steps 2 and 3), dry run only.
//!
//! The operator marks every group of a scan report as important or
//! unimportant in the marks file. [`plan`] refuses without a complete marks
//! file for that report, scans the stores again with the same key, and
//! lists what the cleanup would do:
//!
//! - every transcript line (file, line, JSON pointers) and every session
//!   index row that holds a marked value would be redacted, whatever the
//!   mark;
//! - a vault note that holds an **important** value: the value is removed
//!   from the note by the operator after it is stored in Vaultwarden and
//!   rotated;
//! - a vault note that holds an **unimportant** value stays, and must be
//!   excluded from vault search (ADR-035); the plan reports a note that is
//!   not excluded today.
//!
//! In this build nothing is modified: the stores are opened read-only and
//! the plan is a file. The redaction itself (a format-aware JSONL rewriter
//! and an index row update, run with the bots stopped as ADR-028 Gate −1
//! step 2 requires) is a later change.

use super::fingerprint::Key;
use super::scan::{Location, Report, Sources, scan};
use crate::vault::exclude::Exclusions;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    Important,
    Unimportant,
}

#[derive(Deserialize)]
struct MarksFile {
    scan_id: String,
    #[serde(default)]
    marks: BTreeMap<String, String>,
}

/// The operator's marks, by fingerprint. Refuses a marks file for another
/// scan, an unknown group id, a value other than `important` or
/// `unimportant`, and any group of the report left unmarked.
pub fn parse_marks(text: &str, report: &Report) -> Result<BTreeMap<String, Mark>> {
    let file: MarksFile = toml::from_str(text).map_err(|e| anyhow::anyhow!("the marks file is not valid: {e}"))?;
    if file.scan_id != report.scan_id {
        bail!("the marks file is for scan {}, the report is scan {}", file.scan_id, report.scan_id);
    }
    let ids: BTreeMap<&str, &str> = report.groups.iter().map(|g| (g.id.as_str(), g.fingerprint.as_str())).collect();
    let mut out = BTreeMap::new();
    let mut unmarked = Vec::new();
    for (id, v) in &file.marks {
        let Some(fp) = ids.get(id.as_str()) else {
            bail!("the marks file names group {id}, which the report does not have");
        };
        let mark = match v.trim() {
            "important" => Mark::Important,
            "unimportant" => Mark::Unimportant,
            "unmarked" | "" => {
                unmarked.push(id.clone());
                continue;
            }
            other => bail!("group {id}: {other:?} is not \"important\" or \"unimportant\""),
        };
        out.insert(fp.to_string(), mark);
    }
    for g in &report.groups {
        if !file.marks.contains_key(&g.id) {
            unmarked.push(g.id.clone());
        }
    }
    if !unmarked.is_empty() {
        unmarked.sort();
        bail!("{} group(s) are not marked: {}", unmarked.len(), unmarked.join(", "));
    }
    Ok(out)
}

/// A JSONL transcript line, or a line of another transcript file, that the
/// cleanup would rewrite.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TranscriptEdit {
    pub file: String,
    pub line: u64,
    /// JSON pointers of the strings to rewrite (empty for a non-JSONL file).
    pub pointers: Vec<String>,
    pub redactions: usize,
    pub groups: Vec<String>,
}

/// A session index row whose text the cleanup would redact.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexEdit {
    pub rowid: i64,
    pub session_id: String,
    pub seq: i64,
    pub redactions: usize,
    pub groups: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VaultAction {
    /// Important: the operator stores the value in Vaultwarden, rotates it,
    /// and removes it from the note.
    RemoveAfterRotation,
    /// Unimportant and excluded from vault search: stays.
    Keep,
    /// Unimportant but vault search does not exclude the note today.
    KeepButNotExcludedFromSearch,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VaultEntry {
    pub file: String,
    pub lines: Vec<u64>,
    pub group: String,
    pub mark: Mark,
    pub action: VaultAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub scan_id: String,
    pub created_at: String,
    /// Always true in this build: nothing was or will be modified by it.
    pub dry_run: bool,
    pub transcript_edits: Vec<TranscriptEdit>,
    pub index_edits: Vec<IndexEdit>,
    pub vault: Vec<VaultEntry>,
    /// Groups of the report not found by the new scan.
    pub groups_no_longer_found: Vec<String>,
    /// Values found by the new scan that the report does not have (the
    /// stores changed since the scan; run a new scan to mark them).
    pub new_values_since_scan: usize,
}

/// Build the dry-run plan. `vault_root` is the vault the exclusion check
/// reads notes from.
pub async fn plan(
    report: &Report,
    marks: &BTreeMap<String, Mark>,
    sources: &Sources,
    env_values: &[String],
    key: &Key,
    exclusions: &Exclusions,
) -> Result<Plan> {
    if report.key_id != key.id() {
        bail!("the report was made with another fingerprint key ({}), this machine's key is {}", report.key_id, key.id());
    }
    let id_of: BTreeMap<&str, &str> = report.groups.iter().map(|g| (g.fingerprint.as_str(), g.id.as_str())).collect();
    let now = scan(sources, env_values, key).await?;

    let mut transcripts: BTreeMap<(String, u64), (BTreeSet<String>, usize, BTreeSet<String>)> = BTreeMap::new();
    let mut index: BTreeMap<i64, (String, i64, usize, BTreeSet<String>)> = BTreeMap::new();
    let mut vault: BTreeMap<(String, String), BTreeSet<u64>> = BTreeMap::new();
    let mut found = BTreeSet::new();
    let mut new_values = BTreeSet::new();
    for f in &now.findings {
        let Some(id) = id_of.get(f.fingerprint.as_str()) else {
            new_values.insert(f.fingerprint.clone());
            continue;
        };
        found.insert(id.to_string());
        match &f.location {
            Location::Transcript { file, line, pointer, .. } => {
                let e = transcripts.entry((file.clone(), *line)).or_default();
                if let Some(p) = pointer {
                    e.0.insert(p.clone());
                }
                e.1 += 1;
                e.2.insert(id.to_string());
            }
            Location::SessionIndex { rowid, session_id, seq, .. } => {
                let e = index.entry(*rowid).or_insert_with(|| (session_id.clone(), *seq, 0, BTreeSet::new()));
                e.2 += 1;
                e.3.insert(id.to_string());
            }
            Location::Vault { file, line } => {
                vault.entry((file.clone(), id.to_string())).or_default().insert(*line);
            }
        }
    }

    let mark_of = |id: &str| -> Mark {
        let fp = report.groups.iter().find(|g| g.id == id).map(|g| g.fingerprint.as_str()).unwrap_or("");
        marks.get(fp).copied().unwrap_or(Mark::Important)
    };
    let vault_root = sources.vault.as_deref();
    let mut vault_entries = Vec::new();
    for ((file, id), lines) in vault {
        let mark = mark_of(&id);
        let action = match mark {
            Mark::Important => VaultAction::RemoveAfterRotation,
            Mark::Unimportant => {
                let text = vault_root.and_then(|v| std::fs::read_to_string(v.join(&file)).ok()).unwrap_or_default();
                if exclusions.path_excluded(&file) || exclusions.content_excluded(&text) {
                    VaultAction::Keep
                } else {
                    VaultAction::KeepButNotExcludedFromSearch
                }
            }
        };
        vault_entries.push(VaultEntry { file, lines: lines.into_iter().collect(), group: id, mark, action });
    }

    Ok(Plan {
        scan_id: report.scan_id.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        dry_run: true,
        transcript_edits: transcripts
            .into_iter()
            .map(|((file, line), (ptrs, n, groups))| TranscriptEdit {
                file,
                line,
                pointers: ptrs.into_iter().collect(),
                redactions: n,
                groups: groups.into_iter().collect(),
            })
            .collect(),
        index_edits: index
            .into_iter()
            .map(|(rowid, (session_id, seq, n, groups))| IndexEdit {
                rowid,
                session_id,
                seq,
                redactions: n,
                groups: groups.into_iter().collect(),
            })
            .collect(),
        vault: vault_entries,
        groups_no_longer_found: report.groups.iter().filter(|g| !found.contains(&g.id)).map(|g| g.id.clone()).collect(),
        new_values_since_scan: new_values.len(),
    })
}

pub fn plan_path(dir: &std::path::Path, scan_id: &str) -> std::path::PathBuf {
    dir.join(format!("cleanup-plan-{scan_id}-{}.json", chrono::Utc::now().format("%Y%m%dT%H%M%SZ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential_scan::scan::tests::{ROUTER, fixture, gh};
    use crate::credential_scan::scan::{marks_template, report};

    async fn setup() -> (tempfile::TempDir, Sources, Key, Report) {
        let dir = tempfile::tempdir().unwrap();
        let sources = fixture(dir.path()).await;
        let key = Key::from_bytes([3; 32]);
        let r = scan(&sources, &[], &key).await.unwrap();
        let rep = report("s1", &key, &sources, &r);
        (dir, sources, key, rep)
    }

    fn id_of(rep: &Report, key: &Key, v: &str) -> String {
        rep.groups.iter().find(|g| g.fingerprint == key.fingerprint(v)).unwrap().id.clone()
    }

    #[tokio::test]
    async fn refuses_without_complete_marks() {
        let (_d, _s, key, rep) = setup().await;
        // The template as written: every group unmarked.
        let err = parse_marks(&marks_template(&rep), &rep).unwrap_err().to_string();
        assert!(err.contains("not marked"), "{err}");
        let router = id_of(&rep, &key, ROUTER);
        let err = parse_marks(&format!("scan_id = \"s1\"\n[marks]\n{router} = \"unimportant\"\n"), &rep).unwrap_err();
        assert!(err.to_string().contains("not marked"), "{err}");
        let err = parse_marks("scan_id = \"other\"\n[marks]\n", &rep).unwrap_err();
        assert!(err.to_string().contains("scan other"), "{err}");
        let err = parse_marks("scan_id = \"s1\"\n[marks]\nG9999 = \"important\"\n", &rep).unwrap_err();
        assert!(err.to_string().contains("G9999"), "{err}");
        let err = parse_marks(&format!("scan_id = \"s1\"\n[marks]\n{router} = \"maybe\"\n"), &rep).unwrap_err();
        assert!(err.to_string().contains("maybe"), "{err}");
    }

    #[tokio::test]
    async fn dry_run_plan_lists_every_copy_and_changes_nothing() {
        let (dir, sources, key, rep) = setup().await;
        let router = id_of(&rep, &key, ROUTER);
        let token = id_of(&rep, &key, &gh());
        let marks = parse_marks(
            &format!("scan_id = \"s1\"\n[marks]\n{router} = \"unimportant\"\n{token} = \"important\"\n"),
            &rep,
        )
        .unwrap();
        let snapshot = |p: &std::path::Path| -> Vec<(String, Vec<u8>)> {
            let mut v: Vec<(String, Vec<u8>)> = walk(p).into_iter().map(|f| (f.display().to_string(), std::fs::read(&f).unwrap())).collect();
            v.sort();
            v
        };
        let before = snapshot(dir.path());
        let ex = Exclusions::new(&[], "").unwrap();
        let p = plan(&rep, &marks, &sources, &[], &key, &ex).await.unwrap();
        assert_eq!(snapshot(dir.path()), before, "the dry run modified a store");
        assert!(p.dry_run);
        // s1.jsonl lines 1 (user), 2 (tool result), 3 (unparsed), 4 (assistant), and the subagent line.
        let lines: Vec<(String, u64)> = p.transcript_edits.iter().map(|e| (e.file.clone(), e.line)).collect();
        assert_eq!(lines, vec![("s1.jsonl".into(), 1), ("s1.jsonl".into(), 2), ("s1.jsonl".into(), 3), ("s1.jsonl".into(), 4), ("s1/subagents/a.jsonl".into(), 1)]);
        assert_eq!(p.transcript_edits[0].pointers, vec!["/message/content".to_string()]);
        assert_eq!(p.index_edits.len(), 1);
        assert_eq!(p.index_edits[0].seq, 0);
        assert_eq!(p.vault.len(), 1);
        assert_eq!(p.vault[0].action, VaultAction::Keep, "the router note is a credential note, excluded from search");
        assert!(p.groups_no_longer_found.is_empty());
        assert_eq!(p.new_values_since_scan, 0);
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains(ROUTER) && !json.contains(&gh()[4..20]));
    }

    #[tokio::test]
    async fn refuses_a_report_of_another_key() {
        let (_d, sources, key, rep) = setup().await;
        let marks = BTreeMap::new();
        let other = Key::from_bytes([4; 32]);
        let _ = key;
        let err = plan(&rep, &marks, &sources, &[], &other, &Exclusions::new(&[], "").unwrap()).await.unwrap_err();
        assert!(err.to_string().contains("another fingerprint key"), "{err}");
    }

    fn walk(p: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(p).unwrap().flatten() {
            let path = e.path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
        out
    }
}
