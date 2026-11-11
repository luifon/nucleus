//! The control-plane move (ADR-047) against temporary workspaces: SQLite
//! databases made here, a fake WhatsApp login state directory, no real
//! `memory/*.db` and no service manager.

use deploy::moving::{self, ExportOptions, ExportOutcome, ImportOptions, ImportOutcome};
use rusqlite::Connection;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn key() {
    nucleus_core::approvals::seal::use_key_for_tests(b"deploy move test key, never used outside tests");
}

fn eo(dry_run: bool) -> ExportOptions {
    ExportOptions { dry_run, writer_timeout: Duration::from_secs(2) }
}

fn io(dry_run: bool, set_aside_existing: bool) -> ImportOptions {
    ImportOptions { dry_run, set_aside_existing, writer_timeout: Duration::from_secs(2) }
}

/// A workspace with the WhatsApp, tasks and reminders databases (the
/// WhatsApp one in WAL mode with content not yet checkpointed), a diary
/// file, local-only files that must not move, and a login state.
fn source(dir: &Path) -> PathBuf {
    let root = dir.join("mac");
    std::fs::create_dir_all(root.join("memory/diaries/whatsapp")).unwrap();
    let wa = Connection::open(root.join("memory/whatsapp.db")).unwrap();
    wa.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
         CREATE TABLE outbound_queue (id INTEGER PRIMARY KEY, target TEXT, body TEXT, status TEXT);
         CREATE TABLE chat_turns (id INTEGER PRIMARY KEY, status TEXT);
         CREATE TABLE session_inbox (id INTEGER PRIMARY KEY, status TEXT);",
    )
    .unwrap();
    for i in 0..200 {
        let status = if i < 3 { "pending" } else { "sent" };
        wa.execute("INSERT INTO outbound_queue (target, body, status) VALUES ('dm', ?1, ?2)", rusqlite::params![format!("m{i}"), status])
            .unwrap();
    }
    wa.execute("INSERT INTO chat_turns (status) VALUES ('done')", []).unwrap();
    // Keep the connection open in WAL mode until the end of the setup, so
    // the rows are only in the -wal file; then close it (no process of the
    // test holds the databases during the move).
    assert!(root.join("memory/whatsapp.db-wal").exists());
    std::mem::forget(wa);
    let tasks = Connection::open(root.join("memory/tasks.db")).unwrap();
    tasks.execute_batch("CREATE TABLE tasks (id TEXT PRIMARY KEY, status TEXT); INSERT INTO tasks VALUES ('a', 'done');").unwrap();
    drop(tasks);
    let rem = Connection::open(root.join("memory/reminders.db")).unwrap();
    rem.execute_batch("CREATE TABLE reminders (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO reminders (body) VALUES ('x');").unwrap();
    drop(rem);
    std::fs::write(root.join("memory/diaries/whatsapp/2026-11-11.md"), "a diary").unwrap();
    // Machine-local: not moved.
    std::fs::write(root.join("memory/whatsapp.log"), "log").unwrap();
    std::fs::create_dir_all(root.join("memory/node")).unwrap();
    std::fs::write(root.join("memory/node/sessions.json"), "{}").unwrap();
    std::fs::write(root.join("memory/generations-location"), "/x").unwrap();
    // The fake login state.
    let auth = root.join(moving::AUTH_DIR);
    std::fs::create_dir_all(&auth).unwrap();
    std::fs::write(auth.join("creds.json"), r#"{"me":"fake"}"#).unwrap();
    std::fs::write(auth.join("app-state-sync-key-1.json"), "k").unwrap();
    root
}

fn target(dir: &Path) -> PathBuf {
    let root = dir.join("homelab");
    std::fs::create_dir_all(root.join("memory")).unwrap();
    root
}

fn outbound(root: &Path) -> Vec<(i64, String, String)> {
    let c = Connection::open(root.join("memory/whatsapp.db")).unwrap();
    let mut st = c.prepare("SELECT id, body, status FROM outbound_queue ORDER BY id").unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect()
}

fn export(root: &Path, bundle: &Path) -> moving::BundleManifest {
    match moving::export(root, bundle, &eo(false)).unwrap() {
        ExportOutcome::Done { manifest, .. } => manifest,
        other => panic!("{other:?}"),
    }
}

fn import(root: &Path, bundle: &Path, set_aside: bool) -> (moving::BundleManifest, Option<PathBuf>) {
    match moving::import(root, bundle, &io(false, set_aside)).unwrap() {
        ImportOutcome::Done { manifest, set_aside, .. } => (manifest, set_aside),
        other => panic!("{other:?}"),
    }
}

#[test]
fn moves_every_message_once_and_fences_the_source() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let dst = target(t.path());
    let bundle = t.path().join("bundle");
    let before = outbound(&src);

    // The dry run changes nothing.
    match moving::export(&src, &bundle, &eo(true)).unwrap() {
        ExportOutcome::DryRun(plan) => {
            assert!(plan.refusals.is_empty(), "{:?}", plan.refusals);
            assert_eq!(plan.databases.len(), 3);
            assert_eq!(plan.auth.len(), 2);
            assert!(plan.files.iter().any(|f| f.ends_with("2026-11-11.md")));
            assert!(!plan.files.iter().any(|f| f.to_string_lossy().contains("node/") || f.ends_with("whatsapp.log")));
        }
        other => panic!("{other:?}"),
    }
    assert!(!bundle.exists());
    assert!(nucleus_core::restore_gate::closed(&src).is_none());

    let m = export(&src, &bundle);
    // The bundle is private and complete.
    assert_eq!(std::fs::metadata(&bundle).unwrap().permissions().mode() & 0o777, 0o700);
    let wa = m.entries.iter().find(|e| e.path == "memory/whatsapp.db").unwrap();
    assert_eq!(wa.tables["outbound_queue"], 200);
    assert!(!m.entries.iter().any(|e| e.path.contains("generations-location") || e.path.contains("/node/")));
    // The source is fenced: the gate is closed by the move, every Nucleus
    // command but the exempt ones refuses, the login state left.
    let g = nucleus_core::restore_gate::closed(&src).expect("fenced");
    assert!(g.txn.starts_with("move-out-"));
    assert!(nucleus_core::restore_gate::check("reminders", &[src.clone()]).is_err());
    assert!(nucleus_core::restore_gate::check("deploy", &[src.clone()]).is_ok());
    assert!(!src.join(moving::AUTH_DIR).exists());
    assert!(src.join(moving::MOVED_OUT).join(&m.move_id).join("whatsapp-auth/creds.json").exists());
    // A second export of a fenced machine is refused.
    assert!(moving::export(&src, &t.path().join("b2"), &eo(false)).is_err());

    // The dry run of the import verifies and changes nothing.
    match moving::import(&dst, &bundle, &io(true, false)).unwrap() {
        ImportOutcome::DryRun { refusals, existing, .. } => {
            assert!(refusals.is_empty(), "{refusals:?}");
            assert!(existing.is_empty());
        }
        other => panic!("{other:?}"),
    }
    assert!(!dst.join("memory/whatsapp.db").exists());

    import(&dst, &bundle, false);
    // Every outbound row arrived once, pending ones still pending (the
    // target sends them), none duplicated.
    assert_eq!(outbound(&dst), before);
    assert_eq!(outbound(&dst).iter().filter(|r| r.2 == "pending").count(), 3);
    assert_eq!(std::fs::read_to_string(dst.join(moving::AUTH_DIR).join("creds.json")).unwrap(), r#"{"me":"fake"}"#);
    assert_eq!(std::fs::metadata(dst.join(moving::AUTH_DIR)).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(dst.join("memory/whatsapp.db")).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_to_string(dst.join("memory/diaries/whatsapp/2026-11-11.md")).unwrap(), "a diary");
    assert!(!dst.join("memory/node").exists());
    // The target is live, with a new authorization epoch.
    assert!(nucleus_core::restore_gate::closed(&dst).is_none());
    assert!(nucleus_core::authz_epoch::current(&dst).unwrap() >= 1);
    assert!(dst.join(moving::MOVED_IN).join(format!("{}.json", m.move_id)).exists());
    // A second import of the same bundle is refused (the target has state).
    assert!(moving::import(&dst, &bundle, &io(false, false)).is_err());
    assert!(moving::status(&src).unwrap().contains("fenced"));
    assert!(moving::status(&dst).unwrap().contains("not fenced"));
}

#[test]
fn refuses_while_anything_is_in_flight() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let refused = |what: &str| {
        let r = moving::export(&src, &t.path().join("b"), &eo(false)).unwrap_err();
        assert!(format!("{r:#}").contains(what), "{r:#}");
        assert!(nucleus_core::restore_gate::closed(&src).is_none(), "nothing changed");
        assert!(src.join(moving::AUTH_DIR).exists());
        assert!(!t.path().join("b").exists());
    };
    let wa = Connection::open(src.join("memory/whatsapp.db")).unwrap();
    wa.execute("UPDATE outbound_queue SET status = 'in_flight' WHERE id = 1", []).unwrap();
    refused("being sent");
    wa.execute("UPDATE outbound_queue SET status = 'pending' WHERE id = 1", []).unwrap();
    wa.execute("INSERT INTO chat_turns (status) VALUES ('running')", []).unwrap();
    refused("chat turn");
    wa.execute("UPDATE chat_turns SET status = 'done'", []).unwrap();
    wa.execute("INSERT INTO session_inbox (status) VALUES ('claimed')", []).unwrap();
    refused("inbox");
    wa.execute("DELETE FROM session_inbox", []).unwrap();
    drop(wa);
    let tasks = Connection::open(src.join("memory/tasks.db")).unwrap();
    tasks.execute("INSERT INTO tasks VALUES ('b', 'running')", []).unwrap();
    refused("task(s) queued or running");
    tasks.execute("UPDATE tasks SET status = 'done'", []).unwrap();
    drop(tasks);
    std::fs::write(src.join("memory/reminders-tick.lock"), "pid").unwrap();
    refused("reminders tick");
    std::fs::remove_file(src.join("memory/reminders-tick.lock")).unwrap();
    // A link in the state is not copied silently.
    std::os::unix::fs::symlink("/etc/hostname", src.join("memory/link")).unwrap();
    refused("symbolic link");
    std::fs::remove_file(src.join("memory/link")).unwrap();
    // A bundle inside the workspace is refused.
    let r = moving::export(&src, &src.join("bundle"), &eo(false)).unwrap_err();
    assert!(format!("{r:#}").contains("inside the workspace"));
    // With nothing in flight it runs.
    export(&src, &t.path().join("b"));
}

#[cfg(target_os = "linux")]
#[test]
fn refuses_while_a_process_holds_the_state_open() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    // The WhatsApp bot holds its database without registering as a writer.
    let mut bot = std::process::Command::new("/bin/sh")
        .args(["-c", "exec 3<\"$1\"; exec sleep 30", "sh"])
        .arg(src.join("memory/whatsapp.db"))
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let r = moving::export(&src, &t.path().join("b"), &eo(false));
    bot.kill().unwrap();
    bot.wait().unwrap();
    let e = format!("{:#}", r.unwrap_err());
    assert!(e.contains("memory/whatsapp.db open"), "{e}");
    assert!(nucleus_core::restore_gate::closed(&src).is_none());

    // The same on the target of an import.
    let dst = target(t.path());
    let bundle = t.path().join("b");
    export(&src, &bundle);
    std::fs::write(dst.join("memory/x"), "").unwrap();
    let mut holder = std::process::Command::new("/bin/sh")
        .args(["-c", "exec 3<\"$1\"; exec sleep 30", "sh"])
        .arg(dst.join("memory/x"))
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let r = moving::import(&dst, &bundle, &io(false, false));
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(format!("{:#}", r.unwrap_err()).contains("memory/x open"));
    assert!(!dst.join("memory/whatsapp.db").exists());
}

#[test]
fn a_damaged_or_crafted_bundle_is_refused() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let dst = target(t.path());
    let bundle = t.path().join("bundle");
    let m = export(&src, &bundle);

    // A changed byte.
    let db = bundle.join("data/memory/reminders.db");
    let mut bytes = std::fs::read(&db).unwrap();
    let n = bytes.len() - 1;
    bytes[n] ^= 1;
    std::fs::write(&db, &bytes).unwrap();
    let e = moving::import(&dst, &bundle, &io(true, false)).unwrap_err();
    assert!(format!("{e:#}").contains("does not match"), "{e:#}");
    bytes[n] ^= 1;
    std::fs::write(&db, &bytes).unwrap();

    // A manifest that names a path outside the moved state.
    let mut crafted = m.clone();
    crafted.entries[0].path = "../../etc/x".into();
    std::fs::write(bundle.join("manifest.json"), serde_json::to_string(&crafted).unwrap()).unwrap();
    assert!(format!("{:#}", moving::import(&dst, &bundle, &io(true, false)).unwrap_err()).contains("outside"));
    crafted.entries[0].path = "memory/writers.d/1.lock".into();
    std::fs::write(bundle.join("manifest.json"), serde_json::to_string(&crafted).unwrap()).unwrap();
    assert!(moving::import(&dst, &bundle, &io(true, false)).is_err());

    // No manifest: an export that did not finish.
    std::fs::remove_file(bundle.join("manifest.json")).unwrap();
    assert!(format!("{:#}", moving::import(&dst, &bundle, &io(true, false)).unwrap_err()).contains("did not finish"));
    assert!(!dst.join("memory/reminders.db").exists());
}

#[test]
fn a_target_with_its_own_state_is_refused_or_set_aside() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let dst = target(t.path());
    // The homelab ran a test before the move.
    let own = Connection::open(dst.join("memory/reminders.db")).unwrap();
    own.execute_batch("CREATE TABLE reminders (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO reminders (body) VALUES ('homelab test');").unwrap();
    drop(own);
    std::fs::create_dir_all(dst.join(moving::AUTH_DIR)).unwrap();
    std::fs::write(dst.join(moving::AUTH_DIR).join("creds.json"), "test login").unwrap();
    let bundle = t.path().join("bundle");
    export(&src, &bundle);

    let e = format!("{:#}", moving::import(&dst, &bundle, &io(false, false)).unwrap_err());
    assert!(e.contains("memory/reminders.db") && e.contains(moving::AUTH_DIR) && e.contains("--set-aside-existing"), "{e}");
    assert_eq!(std::fs::read_to_string(dst.join(moving::AUTH_DIR).join("creds.json")).unwrap(), "test login");

    let (_, aside) = import(&dst, &bundle, true);
    let aside = aside.unwrap();
    assert!(aside.starts_with(dst.join(moving::MOVED_ASIDE)));
    let kept = Connection::open(aside.join("memory/reminders.db")).unwrap();
    let body: String = kept.query_row("SELECT body FROM reminders", [], |r| r.get(0)).unwrap();
    assert_eq!(body, "homelab test");
    assert_eq!(std::fs::read_to_string(aside.join(moving::AUTH_DIR).join("creds.json")).unwrap(), "test login");
    assert_eq!(std::fs::read_to_string(dst.join(moving::AUTH_DIR).join("creds.json")).unwrap(), r#"{"me":"fake"}"#);
}

#[test]
fn reopen_undoes_an_export_when_the_target_never_ran() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let m = export(&src, &t.path().join("bundle"));
    assert!(moving::reopen(&src, "some-other-id").is_err());
    moving::reopen(&src, &m.move_id).unwrap();
    assert!(nucleus_core::restore_gate::closed(&src).is_none());
    assert_eq!(std::fs::read_to_string(src.join(moving::AUTH_DIR).join("creds.json")).unwrap(), r#"{"me":"fake"}"#);
    assert!(moving::status(&src).unwrap().contains("reopened at"));
    assert!(moving::reopen(&src, &m.move_id).is_err(), "not fenced any more");
}

#[test]
fn the_reverse_move_rolls_back_with_the_targets_new_state() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let dst = target(t.path());
    let there = t.path().join("there");
    export(&src, &there);
    import(&dst, &there, false);
    // The homelab ran: it sent the pending messages and queued a new one.
    let wa = Connection::open(dst.join("memory/whatsapp.db")).unwrap();
    wa.execute("UPDATE outbound_queue SET status = 'sent' WHERE status = 'pending'", []).unwrap();
    wa.execute("INSERT INTO outbound_queue (target, body, status) VALUES ('dm', 'from the homelab', 'pending')", []).unwrap();
    drop(wa);
    std::fs::write(dst.join(moving::AUTH_DIR).join("creds.json"), r#"{"me":"fake","refreshed":true}"#).unwrap();
    let after = outbound(&dst);

    // Back to the Mac: export on the homelab, import on the fenced Mac.
    let back = t.path().join("back");
    export(&dst, &back);
    assert!(nucleus_core::restore_gate::closed(&dst).unwrap().txn.starts_with("move-out-"));
    let (_, aside) = import(&src, &back, false);
    assert!(aside.is_some(), "the Mac's stale copy is set aside, not overwritten");
    assert_eq!(outbound(&src), after);
    assert_eq!(outbound(&src).iter().filter(|r| r.2 == "pending").count(), 1);
    assert!(std::fs::read_to_string(src.join(moving::AUTH_DIR).join("creds.json")).unwrap().contains("refreshed"));
    assert!(nucleus_core::restore_gate::closed(&src).is_none());
    // The machine that exported a bundle never imports it itself.
    assert!(moving::import(&dst, &back, &io(true, false)).map(|o| matches!(o, ImportOutcome::DryRun { refusals, .. } if !refusals.is_empty())).unwrap());
}

#[test]
fn an_import_interrupted_half_way_is_finished_by_running_it_again() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let dst = target(t.path());
    let bundle = t.path().join("bundle");
    let m = export(&src, &bundle);
    // As if the import had closed its gate and installed one file.
    nucleus_core::restore_gate::close(
        &std::fs::canonicalize(&dst).unwrap(),
        &nucleus_core::restore_gate::Gate { txn: format!("move-in-{}", m.move_id), since: "x".into(), reason: "test".into() },
    )
    .unwrap();
    std::fs::copy(bundle.join("data/memory/tasks.db"), dst.join("memory/tasks.db")).unwrap();
    import(&dst, &bundle, false);
    assert!(nucleus_core::restore_gate::closed(&dst).is_none());
    assert_eq!(outbound(&dst), outbound_from_bundle(&bundle));
}

fn outbound_from_bundle(bundle: &Path) -> Vec<(i64, String, String)> {
    let c = Connection::open(bundle.join("data/memory/whatsapp.db")).unwrap();
    let mut st = c.prepare("SELECT id, body, status FROM outbound_queue ORDER BY id").unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(Result::unwrap).collect()
}

#[test]
fn retire_sets_the_stale_state_aside_and_lets_the_source_run_as_a_node() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let dst = target(t.path());
    let bundle = t.path().join("bundle");
    let m = export(&src, &bundle);
    import(&dst, &bundle, false);
    assert!(moving::retire(&src, "other-id").is_err());
    let aside = moving::retire(&src, &m.move_id).unwrap();
    // The gate is open: the node's own jobs can start.
    assert!(nucleus_core::restore_gate::closed(&src).is_none());
    assert!(nucleus_core::restore_gate::check("node", &[src.clone()]).is_ok());
    // The stale control-plane state is out of the way, the machine-local
    // files are not.
    assert!(!src.join("memory/whatsapp.db").exists() && !src.join("memory/whatsapp.db-wal").exists());
    assert!(!src.join("memory/diaries/whatsapp/2026-11-11.md").exists());
    assert!(aside.join("memory/whatsapp.db").exists());
    assert!(src.join("memory/node/sessions.json").exists());
    assert!(!src.join(moving::AUTH_DIR).exists(), "the login state stays aside");
    assert!(moving::status(&src).unwrap().contains("retired"));
    assert!(moving::reopen(&src, &m.move_id).is_err(), "no reopen after a retire");

    // A node job wrote a database of its own; the rollback is the reverse
    // move with --set-aside-existing.
    let own = Connection::open(src.join("memory/vault_sync.db")).unwrap();
    own.execute_batch("CREATE TABLE conflicts (id INTEGER PRIMARY KEY);").unwrap();
    drop(own);
    let back = t.path().join("back");
    export(&dst, &back);
    assert!(moving::import(&src, &back, &io(false, false)).is_err());
    import(&src, &back, true);
    assert_eq!(outbound(&src), outbound(&back.join("data")));
}
