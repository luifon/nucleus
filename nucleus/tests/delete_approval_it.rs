//! The delete guard's operator escalation through ADR-040 (ADR-041 §1.5),
//! with the real binaries: `nucleus delete-guard hook` refuses a delete of
//! more than 20 items and records an approval request with
//! `nucleus approvals request --kind delete`; once the operator allows that
//! request, the same command passes exactly once; another session or a
//! changed list does not use the grant.
//!
//! Every process runs with a temporary `HOME`: the approvals key, the
//! guard's configuration and its token store are created there, never in
//! the operator's home folder.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Env {
    _t: tempfile::TempDir,
    home: PathBuf,
    ws: PathBuf,
    work: PathBuf,
}

fn env() -> Env {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let home = root.join("home");
    let ws = root.join("ws");
    let work = root.join("work");
    std::fs::create_dir_all(home.join(".config/nucleus")).unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    std::fs::create_dir_all(work.join("big")).unwrap();
    for i in 0..25 {
        std::fs::write(work.join(format!("big/f{i}.txt")), "x").unwrap();
    }
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../nucleus.toml.example");
    std::fs::copy(example, ws.join("nucleus.toml")).unwrap();
    std::fs::write(
        home.join(".config/nucleus/delete-guard.toml"),
        format!(
            "allowed = []\n\n[approvals]\nprogram = \"{}\"\nworkspace = \"{}\"\n",
            env!("CARGO_BIN_EXE_nucleus"),
            ws.display()
        ),
    )
    .unwrap();
    Env { _t: t, home, ws, work }
}

/// `nucleus delete-guard hook` for `command` in the work folder; the
/// refusal text, or `None` when the command passes.
fn guard(e: &Env, session: &str, command: &str) -> Option<String> {
    let input = serde_json::json!({
        "tool_name": "Bash",
        "tool_input": { "command": command },
        "cwd": e.work,
        "session_id": session,
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(["delete-guard", "hook"])
        .current_dir(&e.work)
        .env("HOME", &e.home)
        .env_remove("NUCLEUS_DELETE_GUARD_CONFIG")
        .env_remove("NUCLEUS_DELETE_GUARD_STATE")
        .env_remove("XDG_STATE_HOME")
        // What `nucleus approvals request` needs to load its settings.
        .env("NUCLEUS_USER_NAME", "Test Operator")
        .env("NUCLEUS_TIER2_DIR", e.ws.join("memory"))
        .env("WHATSAPP_ALLOWED_DM_JIDS", "5511999999999")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if stdout.is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny", "{v}");
    Some(v["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().to_string())
}

#[tokio::test]
async fn an_escalated_delete_runs_once_after_the_operator_allows_its_request() {
    let e = env();
    let refusal = guard(&e, "it-session", "rm -r big").expect("refused");
    assert!(refusal.contains("needs the operator's approval"), "{refusal}");
    assert!(refusal.contains("more than 20 items"), "{refusal}");
    assert!(refusal.trim_end().ends_with("waiting for approval #1"), "{refusal}");
    assert!(e.home.join(".config/nucleus/approvals-key").exists(), "the key is in the test home");

    // The request as stored: a delete, bound to the dry-run list.
    let key = nucleus_core::approvals::seal::load_or_create(&e.home.join(".config/nucleus/approvals-key")).unwrap();
    nucleus_core::approvals::seal::use_key_for_tests(&key);
    let pool = nucleus_core::approvals::store::open(&e.ws).await.unwrap();
    let req = nucleus_core::approvals::store::get(&pool, 1).await.unwrap().unwrap();
    assert_eq!((req.kind.as_str(), req.state.as_str(), req.session_id.as_str()), ("delete", "pending", "it-session"));
    let manifest: Vec<String> = serde_json::from_str(req.manifest_json.as_deref().unwrap()).unwrap();
    assert_eq!(manifest.len(), 26, "{manifest:?}");
    assert!(req.manifest_hash.is_some());

    // Asking again before the answer: the same request.
    let again = guard(&e, "it-session", "rm -r big").unwrap();
    assert!(again.trim_end().ends_with("waiting for approval #1"), "{again}");

    // The operator allows it.
    let ep = nucleus_core::approvals::epoch::current(&e.ws).unwrap();
    let cfg = nucleus_core::config::load_approvals(&e.ws);
    let dec = nucleus_core::approvals::store::Decision {
        allow: true,
        expected_hash: Some(&req.action_hash),
        via: "terminal",
        cause: "it",
        notify: false,
        chat_session: None,
    };
    nucleus_core::approvals::store::decide(&pool, &ep.token, &cfg, 1, &dec).await.unwrap().unwrap();

    // Another session does not use the grant.
    let other = guard(&e, "another-session", "rm -r big").unwrap();
    assert!(other.trim_end().ends_with("waiting for approval #2"), "{other}");
    // A changed list does not either.
    std::fs::write(e.work.join("big/late.txt"), "x").unwrap();
    let changed = guard(&e, "it-session", "rm -r big").unwrap();
    assert!(changed.trim_end().ends_with("waiting for approval #3"), "{changed}");
    std::fs::remove_file(e.work.join("big/late.txt")).unwrap();

    // The approved command, unchanged: it passes, once.
    assert_eq!(guard(&e, "it-session", "rm -r big"), None);
    let used = nucleus_core::approvals::store::get(&pool, 1).await.unwrap().unwrap();
    assert_eq!(used.state, "used");
    let next = guard(&e, "it-session", "rm -r big").unwrap();
    assert!(next.trim_end().ends_with("waiting for approval #4"), "{next}");
}

#[test]
fn without_the_approvals_table_nothing_is_asked_and_the_delete_is_refused() {
    let e = env();
    std::fs::write(e.home.join(".config/nucleus/delete-guard.toml"), "allowed = []\n").unwrap();
    let refusal = guard(&e, "it-session", "rm -r big").unwrap();
    assert!(refusal.contains("does not name the approval program"), "{refusal}");
    assert!(!e.ws.join("memory/approvals.db").exists());
}
