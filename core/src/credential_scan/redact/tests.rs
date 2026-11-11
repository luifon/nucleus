//! The redaction on temporary copies of a transcript store, the session
//! index, a database and a vault (the scan's fixture); never real data.

use super::*;
use crate::credential_scan::scan::tests::{ROUTER, env_text, env_token, fixture, gh};
use crate::credential_scan::scan::{marks_template, report};

const ID: &str = "20261111T000000Z";

struct Setup {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    sources: Sources,
    key: Key,
    env: EnvValues,
    report: Report,
}

async fn setup() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let sources = fixture(&root).await;
    let key = Key::from_bytes([5; 32]);
    let env = EnvValues::from_text(&env_text(), &key);
    let r = scan(&sources, &env, &key).await.unwrap();
    let report = report(ID, &key, &sources, &env, &r);
    Setup { _dir: dir, root, sources, key, env, report }
}

fn id_of(s: &Setup, v: &str) -> String {
    s.report.groups.iter().find(|g| g.fingerprint == s.key.fingerprint(v)).unwrap().id.clone()
}

/// Router important, the token unimportant, the `.env` token not a secret.
fn marks(s: &Setup) -> String {
    format!(
        "scan_id = \"{ID}\"\n[marks]\n{} = \"important\"\n{} = \"unimportant\"\n{} = \"not_secret\"\n",
        id_of(s, ROUTER),
        id_of(s, &gh()),
        id_of(s, &env_token())
    )
}

/// Every file under `root` (databases, WAL files and the vault included),
/// as bytes, with its path.
fn all_files(root: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.clone(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

fn holds(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

#[tokio::test]
async fn refuses_without_a_complete_marks_file_and_writes_nothing() {
    let s = setup().await;
    let before = all_files(&s.root);
    let none = run(&s.report, None, &s.sources, &s.env, &s.key, Options::default()).await;
    assert!(none.unwrap_err().to_string().contains("no marks file"));
    // The template as written: every decision group still unmarked.
    let template = marks_template(&s.report);
    assert!(run(&s.report, Some(&template), &s.sources, &s.env, &s.key, Options::default()).await.is_err());
    // A marks file for another scan.
    let other = marks(&s).replace(ID, "20261112T000000Z");
    assert!(run(&s.report, Some(&other), &s.sources, &s.env, &s.key, Options::default()).await.is_err());
    // Another key.
    let k2 = Key::from_bytes([6; 32]);
    assert!(run(&s.report, Some(&marks(&s)), &s.sources, &s.env, &k2, Options::default()).await.is_err());
    assert_eq!(all_files(&s.root), before, "a refused cleanup changed a file");
}

#[tokio::test]
async fn removes_marked_values_from_transcripts_index_and_databases() {
    let s = setup().await;
    let transcript = s.sources.stores.iter().find(|st| st.id == "transcripts-1").unwrap().path.join("s1.jsonl");
    let original = std::fs::read_to_string(&transcript).unwrap();
    let applied = run(&s.report, Some(&marks(&s)), &s.sources, &s.env, &s.key, Options::default()).await.unwrap();
    assert_eq!(applied.remaining, 0, "{applied:?}");
    assert!(applied.changed_during_run.is_empty());
    assert_eq!(applied.index_rows, 2, "both index copies: {applied:?}");
    assert_eq!(applied.database_cells, 1, "{applied:?}");
    assert_eq!(applied.vault_files, 0);

    // No byte of any store outside the vault holds a marked value: not the
    // transcripts, not the database files, their WAL or the FTS index
    // (whose terms are the lowercase tokens of the text).
    for (path, bytes) in all_files(&s.root) {
        if path.starts_with(s.root.join("vault")) || path.ends_with(".git/config") {
            continue;
        }
        for v in [ROUTER, gh().as_str(), "casa", "Z9y8X7w6V5"] {
            assert!(!holds(&bytes, v), "{} still holds a marked value", path.display());
        }
    }
    // The not_secret value is left where it was.
    let wt = s.sources.stores.iter().find(|st| st.id == "transcripts-2").unwrap().path.join("s2.jsonl");
    assert!(std::fs::read_to_string(wt).unwrap().contains(&env_token()));

    // Format-aware: each changed line differs from the original only where
    // the value was; the unparsed line was redacted as text; nothing else
    // moved (key order, escapes, line count).
    let now = std::fs::read_to_string(&transcript).unwrap();
    let expect = original.replace(ROUTER, REDACTED).replace(&gh(), REDACTED);
    assert_eq!(now, expect);

    // The unimportant and the important value stay in the vault note
    // without the vault option.
    let note = std::fs::read_to_string(s.root.join("vault/4-Areas/Home/router.md")).unwrap();
    assert!(note.contains(ROUTER));

    // A new scan reports no marked value outside the vault, and none of the
    // marker itself.
    let again = scan(&s.sources, &s.env, &s.key).await.unwrap();
    for f in &again.findings {
        let marked = [s.key.fingerprint(ROUTER), s.key.fingerprint(&gh())].contains(&f.fingerprint);
        assert!(!marked || matches!(f.location, Location::Vault { .. }), "{:?}", f.location);
        assert_ne!(f.fingerprint, s.key.fingerprint(REDACTED));
    }
}

#[tokio::test]
async fn important_values_leave_the_vault_only_when_asked() {
    let s = setup().await;
    let applied = run(&s.report, Some(&marks(&s)), &s.sources, &s.env, &s.key, Options { vault_important: true }).await.unwrap();
    assert_eq!(applied.remaining, 0, "{applied:?}");
    assert_eq!(applied.vault_files, 1);
    let note = std::fs::read_to_string(s.root.join("vault/4-Areas/Home/router.md")).unwrap();
    assert_eq!(note, format!("# Router\n\n- **Senha:** {REDACTED}\n"));
    // `.git` inside the vault is not touched.
    assert!(std::fs::read_to_string(s.root.join("vault/.git/config")).unwrap().contains(&gh()));
}

#[tokio::test]
async fn a_file_that_changed_meanwhile_is_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("t.jsonl");
    std::fs::write(&p, "a\n").unwrap();
    let before = std::fs::symlink_metadata(&p).unwrap();
    // A session appends a line after the read.
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&p, "a\nb\n").unwrap();
    assert!(!replace_file(&p, b"x\n", &before).unwrap());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "a\nb\n");
    // Unchanged: replaced, mode kept, no temporary file left.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
    let before = std::fs::symlink_metadata(&p).unwrap();
    assert!(replace_file(&p, b"x\n", &before).unwrap());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "x\n");
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o640);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn json_tokens_keep_the_rest_of_the_line() {
    let det = Detector::new(["Secret-Value-123"], []);
    let key = Key::from_bytes([1; 32]);
    let targets: HashSet<String> = [key.fingerprint("Secret-Value-123")].into();
    let r = Redactor { detector: &det, key: &key, targets: &targets };
    let line = r#"{"z":1,"a":"x é Secret-Value-123","Secret-Value-123":[true,"\"q\""]}"#;
    let (out, n) = r.json_line(line).unwrap().unwrap();
    assert_eq!(n, 2);
    assert_eq!(out.as_str(), format!(r#"{{"z":1,"a":"x é {REDACTED}","{REDACTED}":[true,"\"q\""]}}"#));
    assert!(r.json_line(r#"{"a":"nothing"}"#).unwrap().is_none());
    assert!(r.json_line("not json Secret-Value-123").is_none());
}
