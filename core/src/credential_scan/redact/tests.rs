//! The redaction on temporary copies of a transcript store, the session
//! index, a database and a vault (the scan's fixture); never real data.

use super::*;
use crate::credential_scan::scan::tests::{ROUTER, env_text, env_token, fixture, gh};
use crate::credential_scan::scan::{marks_template, report, scan};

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

/// Review T5: a change of only the modification time, or only the inode
/// (a file replaced by another of the same size), is a change too.
#[test]
fn an_mtime_or_inode_change_alone_is_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("t.jsonl");
    std::fs::write(&p, "a\n").unwrap();
    let before = std::fs::symlink_metadata(&p).unwrap();
    let f = std::fs::File::options().write(true).open(&p).unwrap();
    f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5)).unwrap();
    drop(f);
    assert_eq!(std::fs::metadata(&p).unwrap().len(), before.len());
    assert!(!replace_file(&p, b"x\n", &before).unwrap());
    // Same size, same times, another inode.
    let before = std::fs::symlink_metadata(&p).unwrap();
    let other = dir.path().join("o");
    std::fs::write(&other, "a\n").unwrap();
    let f = std::fs::File::options().write(true).open(&other).unwrap();
    f.set_modified(before.modified().unwrap()).unwrap();
    drop(f);
    std::fs::rename(&other, &p).unwrap();
    assert!(!replace_file(&p, b"x\n", &before).unwrap());
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "a\n");
    // A temporary file left by a crashed run does not block the next one.
    let before = std::fs::symlink_metadata(&p).unwrap();
    std::fs::write(dir.path().join(format!(".t.jsonl.redact-{}", std::process::id())), "stale").unwrap();
    assert!(replace_file(&p, b"x\n", &before).unwrap());
}

/// Review M3 and T5: the only labeled copies of a value are removed (the
/// transcript and, with the vault option, the vault note), and a bare copy
/// sits in a file the redaction cannot rewrite (not UTF-8). A new scan would
/// no longer search for the value; the check after the writes still does,
/// reports it and names the file.
#[tokio::test]
async fn the_check_after_the_writes_searches_with_the_original_list() {
    let s = setup().await;
    let dir = s.sources.stores.iter().find(|st| st.id == "transcripts-1").unwrap().path.clone();
    let mut bad = format!("{{\"a\":\"ref {ROUTER}\"}}\n").into_bytes();
    bad.extend_from_slice(b"\xff\xfe broken\n");
    std::fs::write(dir.join("bad.jsonl"), &bad).unwrap();
    let applied = run(&s.report, Some(&marks(&s)), &s.sources, &s.env, &s.key, Options { vault_important: true }).await.unwrap();
    assert_eq!(applied.vault_files, 1, "{applied:?}");
    assert!(applied.remaining >= 1, "{applied:?}");
    assert!(
        applied.remaining_at.iter().any(|l| matches!(l, Location::Transcript { store, file, .. } if store == "transcripts-1" && file == "bad.jsonl")),
        "{:?}",
        applied.remaining_at
    );
    assert_eq!(std::fs::read(dir.join("bad.jsonl")).unwrap(), bad, "a file that is not UTF-8 is not rewritten");
}

/// Review M4 and T5: a reader that holds a snapshot of a database stops the
/// checkpoint; the redaction fails instead of reporting success with the
/// old pages still in the main file.
#[tokio::test]
async fn a_database_in_use_fails_the_redaction() {
    use sqlx::Connection;
    let s = setup().await;
    let db = s.sources.stores.iter().find(|st| st.id == "db-whatsapp").unwrap().path.clone();
    let opts = <sqlx::sqlite::SqliteConnectOptions as std::str::FromStr>::from_str(&format!("sqlite://{}", db.display())).unwrap();
    let mut reader = sqlx::SqliteConnection::connect_with(&opts).await.unwrap();
    sqlx::query("BEGIN").execute(&mut reader).await.unwrap();
    let _: (i64,) = sqlx::query_as("SELECT count(*) FROM messages").fetch_one(&mut reader).await.unwrap();
    let err = run(&s.report, Some(&marks(&s)), &s.sources, &s.env, &s.key, Options::default()).await.unwrap_err();
    assert!(err.to_string().contains("in use"), "{err:#}");
    sqlx::query("ROLLBACK").execute(&mut reader).await.unwrap();
    reader.close().await.unwrap();
    // With the reader gone, a second run completes.
    let applied = run(&s.report, Some(&marks(&s)), &s.sources, &s.env, &s.key, Options::default()).await.unwrap();
    assert_eq!(applied.remaining, 0, "{applied:?}");
}

/// Review M5: the stopped-bots check reads what runs. An open file under a
/// store directory, a database and its WAL count; a sibling path does not.
#[test]
fn open_store_files_and_agent_processes_are_found() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let tr = root.join("projects");
    std::fs::create_dir_all(&tr).unwrap();
    let db = root.join("whatsapp.db");
    std::fs::write(&db, "").unwrap();
    let stores = vec![tr.clone(), db.clone()];
    let open = vec![
        (1, tr.join("s1.jsonl")),
        (2, root.join("whatsapp.db-wal")),
        (3, db.clone()),
        (4, root.join("projects-other/x.jsonl")),
        (5, root.join("whatsapp.dbx")),
    ];
    let found: Vec<u32> = holders(&open, &stores).into_iter().map(|(p, _)| p).collect();
    assert_eq!(found, vec![1, 2, 3]);
    for (args, agent) in [
        ("/Users/u/.local/bin/claude --resume x", true),
        ("claude", true),
        ("/opt/homebrew/bin/codex exec", true),
        ("node /usr/local/lib/node_modules/@anthropic-ai/claude-code/cli.js", true),
        ("node /usr/local/lib/node_modules/@openai/codex/bin/codex.js", true),
        ("/usr/local/bin/nucleus secrets cleanup --apply --bots-stopped", false),
        ("vim /home/u/.claude/projects/x.jsonl", false),
    ] {
        assert_eq!(quiet::is_agent_session(args), agent, "{args}");
    }
    assert_eq!(quiet::parse_lsof("p12\nfcwd\nn/a/b\np13\nn/c\nnpipe\n"), vec![(12, "/a/b".into()), (13, "/c".into())]);
}

/// On Linux the open files come from `/proc`: a file this process holds
/// under a store is found.
#[cfg(target_os = "linux")]
#[test]
fn a_held_transcript_is_seen_through_proc() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let f = root.join("s1.jsonl");
    std::fs::write(&f, "{}\n").unwrap();
    let held = std::fs::File::open(&f).unwrap();
    let found = holders(&quiet::open_files().unwrap(), std::slice::from_ref(&root));
    assert!(found.iter().any(|(p, path)| *p == std::process::id() && path == &f), "{found:?}");
    drop(held);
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
