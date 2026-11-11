//! The cleanup plan (ADR-045 §5 steps 2 and 3).
//!
//! The operator marks every group of a scan report as important,
//! unimportant or not a secret in the marks file (the scan pre-fills
//! `not_secret` for auto-classified groups). [`plan`] refuses without a
//! complete marks file for that report, scans the same stores again with
//! the same key, and lists what the cleanup would do:
//!
//! - every transcript line (store, file, line, JSON pointers), session
//!   index row and database cell that holds an important or unimportant
//!   value would be redacted;
//! - a `not_secret` value is left everywhere; the plan only counts it
//!   (review M5);
//! - a vault note that holds an **important** value: the value is removed
//!   from the note by the operator after it is stored in Vaultwarden and
//!   rotated;
//! - a vault note that holds an **unimportant** value stays, and must be
//!   excluded from vault search (ADR-035); the plan reports a note that is
//!   not excluded today.
//!
//! The plan modifies nothing: the stores are opened read-only and the plan
//! is a file. The redaction is [`super::redact`] (`nucleus secrets cleanup
//! --apply --bots-stopped`), which refuses on the same conditions.

use super::fingerprint::Key;
use super::scan::{EnvValues, Location, Report, Sources, scan};
use crate::vault::exclude::Exclusions;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    Important,
    Unimportant,
    /// Not a credential: no transcript, index, database or vault action.
    NotSecret,
}

#[derive(Deserialize)]
struct MarksFile {
    scan_id: String,
    #[serde(default)]
    marks: BTreeMap<String, String>,
}

/// The operator's marks, by fingerprint. Refuses a marks file for another
/// scan, an unknown group id, a value other than `important`,
/// `unimportant` or `not_secret`, and any group of the report left
/// unmarked.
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
            "not_secret" => Mark::NotSecret,
            "unmarked" | "" => {
                unmarked.push(id.clone());
                continue;
            }
            other => bail!("group {id}: {other:?} is not \"important\", \"unimportant\" or \"not_secret\""),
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
    pub store: String,
    pub file: String,
    pub line: u64,
    /// JSON pointers of the strings to rewrite (empty for a non-JSONL file).
    /// A pointer ending in `#<n>` with `in_key` points at a member's key.
    pub pointers: Vec<String>,
    pub key_pointers: Vec<String>,
    pub redactions: usize,
    pub groups: Vec<String>,
}

/// A session index row whose text the cleanup would redact.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexEdit {
    pub store: String,
    pub rowid: i64,
    pub session_id: String,
    pub seq: i64,
    pub redactions: usize,
    pub groups: Vec<String>,
}

/// A database cell whose text the cleanup would redact.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DatabaseEdit {
    pub store: String,
    pub table: String,
    pub column: String,
    pub rowid: i64,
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
    /// Always true: the plan itself modifies nothing (`--apply` runs
    /// [`super::redact`] after writing it).
    pub dry_run: bool,
    pub transcript_edits: Vec<TranscriptEdit>,
    pub index_edits: Vec<IndexEdit>,
    pub database_edits: Vec<DatabaseEdit>,
    pub vault: Vec<VaultEntry>,
    /// Groups marked `not_secret`: nothing is done to them.
    pub not_secret_groups: usize,
    /// Groups of the report not found by the new scan.
    pub groups_no_longer_found: Vec<String>,
    /// Values found by the new scan that the report does not have (the
    /// stores changed since the scan; run a new scan to mark them).
    pub new_values_since_scan: usize,
}

/// The report was made with this machine's key, over these stores.
pub fn check_same_scan(report: &Report, sources: &Sources, key: &Key) -> Result<()> {
    if report.key_id != key.id() {
        bail!("the report was made with another fingerprint key ({}), this machine's key is {}", report.key_id, key.id());
    }
    let mut report_paths: BTreeSet<String> = report.stores.iter().map(|s| s.path.display().to_string()).collect();
    report_paths.extend(report.vault.clone());
    if report_paths != sources.paths() {
        bail!("the stores differ from the ones scan {} read; run a new scan", report.scan_id);
    }
    Ok(())
}

/// Build the dry-run plan. `vault_root` is the vault the exclusion check
/// reads notes from.
pub async fn plan(
    report: &Report,
    marks: &BTreeMap<String, Mark>,
    sources: &Sources,
    env: &EnvValues,
    key: &Key,
    exclusions: &Exclusions,
) -> Result<Plan> {
    check_same_scan(report, sources, key)?;
    let id_of: BTreeMap<&str, &str> = report.groups.iter().map(|g| (g.fingerprint.as_str(), g.id.as_str())).collect();
    let not_secret: BTreeSet<&str> =
        marks.iter().filter(|(_, m)| **m == Mark::NotSecret).map(|(fp, _)| fp.as_str()).collect();
    let now = scan(sources, env, key).await?;

    type Tr = (BTreeSet<String>, BTreeSet<String>, usize, BTreeSet<String>);
    let mut transcripts: BTreeMap<(String, String, u64), Tr> = BTreeMap::new();
    let mut index: BTreeMap<(String, i64), (String, i64, usize, BTreeSet<String>)> = BTreeMap::new();
    let mut databases: BTreeMap<(String, String, String, i64), (usize, BTreeSet<String>)> = BTreeMap::new();
    let mut vault: BTreeMap<(String, String), BTreeSet<u64>> = BTreeMap::new();
    let mut found = BTreeSet::new();
    let mut new_values = BTreeSet::new();
    for f in &now.findings {
        let Some(id) = id_of.get(f.fingerprint.as_str()) else {
            new_values.insert(f.fingerprint.clone());
            continue;
        };
        found.insert(id.to_string());
        if not_secret.contains(f.fingerprint.as_str()) {
            continue;
        }
        match &f.location {
            Location::Transcript { store, file, line, pointer, in_key, .. } => {
                let e = transcripts.entry((store.clone(), file.clone(), *line)).or_default();
                if let Some(p) = pointer {
                    if *in_key { e.1.insert(p.clone()) } else { e.0.insert(p.clone()) };
                }
                e.2 += 1;
                e.3.insert(id.to_string());
            }
            Location::SessionIndex { store, rowid, session_id, seq, .. } => {
                let e = index.entry((store.clone(), *rowid)).or_insert_with(|| (session_id.clone(), *seq, 0, BTreeSet::new()));
                e.2 += 1;
                e.3.insert(id.to_string());
            }
            Location::Database { store, table, column, rowid, .. } => {
                let e = databases.entry((store.clone(), table.clone(), column.clone(), *rowid)).or_default();
                e.0 += 1;
                e.1.insert(id.to_string());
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
            Mark::NotSecret => continue,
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
            .map(|((store, file, line), (ptrs, keys, n, groups))| TranscriptEdit {
                store,
                file,
                line,
                pointers: ptrs.into_iter().collect(),
                key_pointers: keys.into_iter().collect(),
                redactions: n,
                groups: groups.into_iter().collect(),
            })
            .collect(),
        database_edits: databases
            .into_iter()
            .map(|((store, table, column, rowid), (n, groups))| DatabaseEdit {
                store,
                table,
                column,
                rowid,
                redactions: n,
                groups: groups.into_iter().collect(),
            })
            .collect(),
        not_secret_groups: report.groups.iter().filter(|g| not_secret.contains(g.fingerprint.as_str())).count(),
        index_edits: index
            .into_iter()
            .map(|((store, rowid), (session_id, seq, n, groups))| IndexEdit {
                store,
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

pub fn plan_path(dir: &std::path::Path, scan_id: &str) -> Result<std::path::PathBuf> {
    if !super::scan::valid_scan_id(scan_id) {
        bail!("{scan_id:?} is not a scan id");
    }
    Ok(dir.join(format!("cleanup-plan-{scan_id}-{}.json", chrono::Utc::now().format("%Y%m%dT%H%M%SZ"))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential_scan::scan::tests::{ROUTER, env_text, env_token, fixture, gh};
    use crate::credential_scan::scan::{marks_template, report};

    const ID: &str = "20261111T000000Z";

    async fn setup() -> (tempfile::TempDir, Sources, Key, EnvValues, Report) {
        let dir = tempfile::tempdir().unwrap();
        let sources = fixture(dir.path()).await;
        let key = Key::from_bytes([3; 32]);
        let env = EnvValues::from_text(&env_text(), &key);
        let r = scan(&sources, &env, &key).await.unwrap();
        let rep = report(ID, &key, &sources, &env, &r);
        (dir, sources, key, env, rep)
    }

    fn id_of(rep: &Report, key: &Key, v: &str) -> String {
        rep.groups.iter().find(|g| g.fingerprint == key.fingerprint(v)).unwrap().id.clone()
    }

    fn marks(lines: &[(String, &str)]) -> String {
        let mut s = format!("scan_id = \"{ID}\"\n[marks]\n");
        for (id, m) in lines {
            s.push_str(&format!("{id} = \"{m}\"\n"));
        }
        s
    }

    #[tokio::test]
    async fn refuses_without_complete_marks() {
        let (_d, _s, key, _env, rep) = setup().await;
        // The template as written: every group unmarked.
        let err = parse_marks(&marks_template(&rep), &rep).unwrap_err().to_string();
        assert!(err.contains("not marked"), "{err}");
        let router = id_of(&rep, &key, ROUTER);
        let err = parse_marks(&marks(&[(router.clone(), "unimportant")]), &rep).unwrap_err();
        assert!(err.to_string().contains("not marked"), "{err}");
        let err = parse_marks("scan_id = \"other\"\n[marks]\n", &rep).unwrap_err();
        assert!(err.to_string().contains("scan other"), "{err}");
        let err = parse_marks(&marks(&[("G9999".into(), "important")]), &rep).unwrap_err();
        assert!(err.to_string().contains("G9999"), "{err}");
        let err = parse_marks(&marks(&[(router, "maybe")]), &rep).unwrap_err();
        assert!(err.to_string().contains("maybe"), "{err}");
    }

    #[tokio::test]
    async fn dry_run_plan_lists_every_copy_and_changes_nothing() {
        let (dir, sources, key, env, rep) = setup().await;
        let router = id_of(&rep, &key, ROUTER);
        let token = id_of(&rep, &key, &gh());
        let envtok = id_of(&rep, &key, &env_token());
        let marks = parse_marks(&marks(&[(router, "unimportant"), (token, "important"), (envtok, "important")]), &rep).unwrap();
        let snapshot = |p: &std::path::Path| -> Vec<(String, Vec<u8>)> {
            let mut v: Vec<(String, Vec<u8>)> = walk(p).into_iter().map(|f| (f.display().to_string(), std::fs::read(&f).unwrap())).collect();
            v.sort();
            v
        };
        let before = snapshot(dir.path());
        let ex = Exclusions::new(&[], "").unwrap();
        let p = plan(&rep, &marks, &sources, &env, &key, &ex).await.unwrap();
        assert_eq!(snapshot(dir.path()), before, "the dry run modified a store");
        assert!(p.dry_run);
        let lines: Vec<(String, String, u64)> = p.transcript_edits.iter().map(|e| (e.store.clone(), e.file.clone(), e.line)).collect();
        let t = |s: &str, f: &str, l: u64| (s.to_string(), f.to_string(), l);
        assert_eq!(
            lines,
            vec![
                t("claude-history-1", "history.jsonl", 1),
                t("codex-sessions-1", "2026/11/01/rollout-c1.jsonl", 1),
                t("transcripts-1", "s1.jsonl", 1),
                t("transcripts-1", "s1.jsonl", 2),
                t("transcripts-1", "s1.jsonl", 3),
                t("transcripts-1", "s1.jsonl", 4),
                t("transcripts-1", "s1/subagents/a.jsonl", 1),
                t("transcripts-2", "s2.jsonl", 1),
            ]
        );
        assert_eq!(p.transcript_edits[2].pointers, vec!["/message/content".to_string()]);
        assert_eq!(p.index_edits.len(), 2, "the index and its kept copy");
        assert_eq!(p.index_edits[0].seq, 0);
        assert_eq!(p.database_edits.len(), 1);
        assert_eq!((p.database_edits[0].table.as_str(), p.database_edits[0].column.as_str()), ("messages", "body"));
        assert_eq!(p.vault.len(), 1);
        assert_eq!(p.vault[0].action, VaultAction::Keep, "the router note is a credential note, excluded from search");
        assert!(p.groups_no_longer_found.is_empty());
        assert_eq!(p.new_values_since_scan, 0);
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains(ROUTER) && !json.contains(&gh()[4..20]));
    }

    /// Review M5: a `not_secret` group gets no transcript, index, database
    /// or vault action; it is only counted.
    #[tokio::test]
    async fn not_secret_is_left_everywhere() {
        let (_d, sources, key, env, rep) = setup().await;
        let router = id_of(&rep, &key, ROUTER);
        let token = id_of(&rep, &key, &gh());
        let envtok = id_of(&rep, &key, &env_token());
        let marks = parse_marks(&marks(&[(router.clone(), "not_secret"), (token, "not_secret"), (envtok.clone(), "important")]), &rep).unwrap();
        let p = plan(&rep, &marks, &sources, &env, &key, &Exclusions::new(&[], "").unwrap()).await.unwrap();
        assert_eq!(p.not_secret_groups, 2);
        assert!(p.vault.is_empty());
        assert!(p.index_edits.is_empty() && p.database_edits.is_empty());
        assert!(p.transcript_edits.iter().all(|e| e.groups == vec![envtok.clone()]), "{:?}", p.transcript_edits);
        assert_eq!(p.transcript_edits.len(), 2, "the worktree transcript and the Codex session");
        assert!(p.groups_no_longer_found.is_empty(), "not_secret groups are still found");
    }

    #[tokio::test]
    async fn refuses_a_report_of_another_key_or_other_stores() {
        let (_d, sources, key, env, rep) = setup().await;
        let marks = BTreeMap::new();
        let other = Key::from_bytes([4; 32]);
        let err = plan(&rep, &marks, &sources, &env, &other, &Exclusions::new(&[], "").unwrap()).await.unwrap_err();
        assert!(err.to_string().contains("another fingerprint key"), "{err}");
        let mut fewer = sources.clone();
        fewer.stores.pop();
        let err = plan(&rep, &marks, &fewer, &env, &key, &Exclusions::new(&[], "").unwrap()).await.unwrap_err();
        assert!(err.to_string().contains("stores differ"), "{err}");
        assert!(plan_path(std::path::Path::new("/x"), "../../etc").is_err());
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
