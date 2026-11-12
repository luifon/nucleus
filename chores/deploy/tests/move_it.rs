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
    ExportOptions { dry_run, writer_timeout: Duration::from_secs(2), target: "homelab".into(), hook: None }
}

fn io(dry_run: bool, set_aside_existing: bool) -> ImportOptions {
    ImportOptions { dry_run, set_aside_existing, writer_timeout: Duration::from_secs(2), move_id: None, hand_over: None, hook: None }
}

/// The import options with the bundle's move id confirmed and the source's
/// live hand-over, as `ssh <source> … hand-over | … import --hand-over-stdin`
/// gets it (None when the source refuses it).
fn io_for(bundle: &Path, set_aside_existing: bool) -> ImportOptions {
    let m = moving::read_manifest(bundle).unwrap();
    let hand_over = moving::hand_over(Path::new(&m.source_root), &m.move_id).ok();
    ImportOptions { move_id: Some(m.move_id), hand_over, ..io(false, set_aside_existing) }
}

fn node() -> moving::RetireChecks {
    moving::RetireChecks { role: Some("node".into()), installed_control_jobs: Vec::new() }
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
    // The connection is leaked, not closed: closing the last connection
    // would checkpoint the WAL into the main file, and the test wants rows
    // that are only in the -wal file. It stays open in this process, which
    // the open-file check skips (its own pid); the refusal for another
    // process holding a database is `refuses_while_a_process_holds_the_state_open`.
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
    match moving::import(root, bundle, &io_for(bundle, set_aside)).unwrap() {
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
    assert!(nucleus_core::restore_gate::check("deploy move", &[src.clone()]).is_ok());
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
    // A second import of the same bundle is refused, even with the set-aside.
    let e = format!("{:#}", moving::import(&dst, &bundle, &io_for(&bundle, true)).unwrap_err());
    assert!(e.contains("already imported"), "{e}");
    assert!(moving::status(&src).unwrap().contains("fenced"));
    assert!(moving::status(&dst).unwrap().contains("live: this machine holds the control plane"));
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
    let r = moving::import(&dst, &bundle, &io_for(&bundle, false));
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

    let e = format!("{:#}", moving::import(&dst, &bundle, &io_for(&bundle, false)).unwrap_err());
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
    assert!(moving::reopen(&src, "some-other-id", "homelab", false, false).is_err());
    // Review M2: the operator names the target the export recorded.
    assert!(format!("{:#}", moving::reopen(&src, &m.move_id, "", false, false).unwrap_err()).contains("homelab"));
    assert!(moving::reopen(&src, &m.move_id, "another-host", false, false).is_err());
    assert!(nucleus_core::restore_gate::closed(&src).is_some());
    // The dry run lists and changes nothing.
    assert!(!moving::reopen(&src, &m.move_id, "homelab", false, true).unwrap().is_empty());
    assert!(nucleus_core::restore_gate::closed(&src).is_some());
    moving::reopen(&src, &m.move_id, "homelab", false, false).unwrap();
    assert!(nucleus_core::restore_gate::closed(&src).is_none());
    assert_eq!(std::fs::read_to_string(src.join(moving::AUTH_DIR).join("creds.json")).unwrap(), r#"{"me":"fake"}"#);
    assert!(moving::status(&src).unwrap().contains("reopened at"));
    assert!(moving::reopen(&src, &m.move_id, "homelab", false, false).is_err(), "not fenced any more");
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
    // The imported state is the live one: a new export from the Mac follows the homelab's move.
    assert!(moving::live(&src).unwrap());
    assert!(!moving::live(&dst).unwrap());
}

#[test]
fn an_import_interrupted_half_way_is_finished_by_running_it_again() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let dst = target(t.path());
    let bundle = t.path().join("bundle");
    // The homelab ran a test before the move: its own state.
    let own = Connection::open(dst.join("memory/reminders.db")).unwrap();
    own.execute_batch("CREATE TABLE reminders (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO reminders (body) VALUES ('homelab test');").unwrap();
    drop(own);
    let m = export(&src, &bundle);
    // As if the import had set the target's state aside, closed its gate,
    // fenced the machine and installed one file, then stopped.
    let root = std::fs::canonicalize(&dst).unwrap();
    let first = root.join(moving::MOVED_ASIDE).join("19700101T000000.000Z");
    std::fs::create_dir_all(first.join("memory")).unwrap();
    std::fs::rename(dst.join("memory/reminders.db"), first.join("memory/reminders.db")).unwrap();
    nucleus_core::restore_gate::close(
        &root,
        &nucleus_core::restore_gate::Gate { txn: format!("move-in-{}", m.move_id), since: "x".into(), reason: "test".into() },
    )
    .unwrap();
    nucleus_core::restore_gate::set_fence(
        &root,
        &nucleus_core::restore_gate::Fence {
            move_id: m.move_id.clone(),
            direction: "in".into(),
            seq: m.seq,
            peer: "mac".into(),
            since: "x".into(),
            reason: "test".into(),
        },
    )
    .unwrap();
    std::fs::copy(bundle.join("data/memory/tasks.db"), dst.join("memory/tasks.db")).unwrap();
    // Half-installed: nothing runs, and a newer or other bundle is not taken.
    assert!(nucleus_core::restore_gate::check("reminders", &[root.clone()]).is_err());
    assert!(moving::status(&dst).unwrap().contains("did not finish"));
    assert!(!moving::live(&dst).unwrap());
    // The same import finishes it, without --set-aside-existing.
    let (_, aside) = import(&dst, &bundle, false);
    assert!(nucleus_core::restore_gate::closed(&dst).is_none());
    assert_eq!(outbound(&dst), outbound_from_bundle(&bundle));
    // The first attempt's set-aside is untouched; the second set aside only
    // the half-installed copy from the bundle.
    let kept = Connection::open(first.join("memory/reminders.db")).unwrap();
    assert_eq!(kept.query_row("SELECT body FROM reminders", [], |r| r.get::<_, String>(0)).unwrap(), "homelab test");
    assert!(aside.unwrap().join("memory/tasks.db").exists());
    assert!(dst.join(moving::MOVED_IN).join(format!("{}.json", m.move_id)).exists());
    assert!(moving::live(&dst).unwrap());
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
    assert!(moving::retire(&src, "other-id", &node()).is_err());
    // Review H3: not while the role is control or a control job is installed.
    let e = moving::retire(&src, &m.move_id, &moving::RetireChecks { role: Some("control".into()), installed_control_jobs: vec![] }).unwrap_err();
    assert!(format!("{e:#}").contains("NUCLEUS_MACHINE_ROLE"), "{e:#}");
    let e = moving::retire(&src, &m.move_id, &moving::RetireChecks { role: Some("node".into()), installed_control_jobs: vec!["discord".into()] })
        .unwrap_err();
    assert!(format!("{e:#}").contains("discord"), "{e:#}");
    assert!(nucleus_core::restore_gate::closed(&src).is_some(), "still fenced");
    let changes = moving::retire_changes(&std::fs::canonicalize(&src).unwrap(), &m.move_id).unwrap();
    assert!(changes.iter().any(|c| c.starts_with("DELETE") && c.contains("whatsapp-auth")), "{changes:?}");
    let aside = moving::retire(&src, &m.move_id, &node()).unwrap();
    // The gate is open: the node's own jobs can start.
    assert!(nucleus_core::restore_gate::closed(&src).is_none());
    assert!(nucleus_core::restore_gate::check("node", &[src.clone()]).is_ok());
    // The stale control-plane state is out of the way, the machine-local
    // files are not.
    assert!(!src.join("memory/whatsapp.db").exists() && !src.join("memory/whatsapp.db-wal").exists());
    assert!(!src.join("memory/diaries/whatsapp/2026-11-11.md").exists());
    assert!(aside.join("memory/whatsapp.db").exists());
    assert!(src.join("memory/node/sessions.json").exists());
    assert!(!src.join(moving::AUTH_DIR).exists(), "the login state is not brought back");
    // Review L5: the stale copy of the login is deleted.
    assert!(!src.join(moving::MOVED_OUT).join(&m.move_id).join("whatsapp-auth").exists());
    assert!(moving::status(&src).unwrap().contains("retired"));
    assert!(moving::reopen(&src, &m.move_id, "homelab", false, false).is_err(), "no reopen after a retire");
    assert!(!moving::live(&src).unwrap());

    // A node job wrote a database of its own; the rollback is the reverse
    // move with --set-aside-existing.
    let own = Connection::open(src.join("memory/chore_state.db")).unwrap();
    own.execute_batch("CREATE TABLE x (id INTEGER PRIMARY KEY);").unwrap();
    drop(own);
    let back = t.path().join("back");
    export(&dst, &back);
    assert!(moving::import(&src, &back, &io_for(&back, false)).is_err());
    import(&src, &back, true);
    assert_eq!(outbound(&src), outbound(&back.join("data")));
}

/// Review H1: a fenced machine stays fenced through an ADR-043 rollback
/// (which can neither take the gate nor remove the fence), and a move waits
/// for an open update window.
#[test]
fn the_fence_survives_a_rollback_and_a_move_waits_for_an_update_window() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let root = std::fs::canonicalize(&src).unwrap();
    // An open check window refuses the export.
    let gens = t.path().join("gens");
    std::fs::create_dir_all(&gens).unwrap();
    std::fs::write(root.join("memory/generations-location"), gens.display().to_string()).unwrap();
    std::fs::write(gens.join("window.json"), r#"{"status":"open"}"#).unwrap();
    let e = format!("{:#}", moving::export(&src, &t.path().join("b0"), &eo(false)).unwrap_err());
    assert!(e.contains("check window is open"), "{e}");
    std::fs::write(gens.join("window.json"), r#"{"status":"accepted"}"#).unwrap();
    std::fs::write(gens.join("txn.json"), "{}").unwrap();
    assert!(format!("{:#}", moving::export(&src, &t.path().join("b0"), &eo(false)).unwrap_err()).contains("not finished"));
    std::fs::remove_file(gens.join("txn.json")).unwrap();

    let m = export(&src, &t.path().join("bundle"));
    // What the rollback does: take the gate, and open it at its end.
    let gate = nucleus_core::restore_gate::Gate { txn: "r-7-x".into(), since: "now".into(), reason: "window rollback".into() };
    assert!(nucleus_core::restore_gate::acquire_exclusive(&root, &gate, Duration::from_millis(300)).is_err());
    nucleus_core::restore_gate::release_exclusive(&root);
    nucleus_core::restore_gate::open(&root, "r-7-x").unwrap();
    assert!(nucleus_core::restore_gate::open(&root, &format!("move-out-{}", m.move_id)).is_ok());
    // Still fenced, and the move's own commands still find their fence.
    assert!(moving::status(&src).unwrap().starts_with("fenced"));
    assert!(nucleus_core::restore_gate::check("discord", &[root.clone()]).is_err());
    assert!(moving::reopen(&src, &m.move_id, "homelab", false, true).is_ok());
    // The export's own transient gate is gone; the fence is what remains.
    assert!(nucleus_core::restore_gate::gate_file(&root).is_none());
    assert!(nucleus_core::restore_gate::fence(&root).is_some());
}

/// Review H2: a machine takes only the bundle of the newest move.
#[test]
fn an_older_bundle_is_refused() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    assert_eq!(ma.seq, 1);
    assert_eq!(ma.parent, None);
    // The import itself needs the move id the dry run shows.
    let e = format!("{:#}", moving::import(&homelab, &a, &io(false, false)).unwrap_err());
    assert!(e.contains(&format!("--move-id {}", ma.move_id)), "{e}");
    let wrong = ImportOptions { move_id: Some("other".into()), ..io(false, false) };
    assert!(moving::import(&homelab, &a, &wrong).is_err());
    import(&homelab, &a, false);

    // Move B back: the homelab is fenced by B.
    let b = t.path().join("b");
    let mb = export(&homelab, &b);
    assert_eq!((mb.seq, mb.parent.as_deref()), (2, Some(ma.move_id.as_str())));
    // Bundle A again on the homelab: refused (older, and already imported).
    let e = format!("{:#}", moving::import(&homelab, &a, &io_for(&a, true)).unwrap_err());
    assert!(e.contains("already imported") && e.contains("fenced by move"), "{e}");
    assert!(nucleus_core::restore_gate::fence(&homelab).unwrap().move_id == mb.move_id, "nothing changed");
    import(&mac, &b, false);

    // A third machine fenced by nothing, with a later record, refuses A too.
    let other = t.path().join("other");
    std::fs::create_dir_all(other.join("memory")).unwrap();
    let c = t.path().join("c");
    let mc = export(&mac, &c);
    assert_eq!((mc.seq, mc.parent.as_deref()), (3, Some(mb.move_id.as_str())));
    import(&other, &c, false);
    let e = format!("{:#}", moving::import(&other, &a, &io_for(&a, true)).unwrap_err());
    assert!(e.contains("older than a move"), "{e}");
    // The Mac, fenced by C now, takes neither A nor B back.
    assert!(format!("{:#}", moving::import(&mac, &a, &io_for(&a, true)).unwrap_err()).contains("fenced by move"));
    assert!(format!("{:#}", moving::import(&mac, &b, &io_for(&b, true)).unwrap_err()).contains("fenced by move"));
}

/// Review H4: the install scripts enable control jobs only where the move
/// records say the control plane lives.
#[test]
fn live_follows_the_move_records() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    assert!(!moving::live(&homelab).unwrap(), "no import yet: standby");
    assert!(!moving::live(&mac).unwrap(), "no records: not proven live");
    let a = t.path().join("a");
    export(&mac, &a);
    assert!(!moving::live(&mac).unwrap());
    import(&homelab, &a, false);
    assert!(moving::live(&homelab).unwrap());
}

/// Review M1: a row written after the snapshot by a writer that takes no
/// writers lock fails the export, and nothing changes.
#[test]
fn a_row_written_during_the_copy_fails_the_export() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let bundle = t.path().join("b");
    fn late_row(_point: &str, root: &Path) -> anyhow::Result<()> {
        if _point == "after_copy" {
            let c = Connection::open(root.join("memory/whatsapp.db"))?;
            c.execute("INSERT INTO outbound_queue (target, body, status) VALUES ('dm', 'late', 'pending')", [])?;
        }
        Ok(())
    }
    let opts = ExportOptions { hook: Some(late_row), ..eo(false) };
    let e = format!("{:#}", moving::export(&src, &bundle, &opts).unwrap_err());
    assert!(e.contains("written while it was copied"), "{e}");
    assert!(!bundle.exists());
    assert!(nucleus_core::restore_gate::closed(&src).is_none());
    assert!(src.join(moving::AUTH_DIR).join("creds.json").exists());
    assert!(outbound(&src).iter().any(|r| r.1 == "late"), "the row stays where it was written");
}

/// Review M3: a failure after the login state moved aside puts it back and
/// leaves no fence.
#[test]
fn a_failure_while_fencing_puts_the_login_state_back() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let bundle = t.path().join("b");
    fn fail(point: &str, _root: &Path) -> anyhow::Result<()> {
        if point == "after_auth_move" {
            anyhow::bail!("disk full");
        }
        Ok(())
    }
    let opts = ExportOptions { hook: Some(fail), ..eo(false) };
    let e = format!("{:#}", moving::export(&src, &bundle, &opts).unwrap_err());
    assert!(e.contains("nothing changed") && e.contains("disk full"), "{e}");
    assert_eq!(std::fs::read_to_string(src.join(moving::AUTH_DIR).join("creds.json")).unwrap(), r#"{"me":"fake"}"#);
    assert!(nucleus_core::restore_gate::closed(&src).is_none());
    assert!(!bundle.exists());
    assert!(std::fs::read_dir(src.join(moving::MOVED_OUT)).map(|d| d.count()).unwrap_or(0) == 0);
    // And the export runs afterwards.
    export(&src, &bundle);
}

/// Review M4: while the gate is closed the plan opens no database.
#[test]
fn the_plan_opens_no_database_while_the_gate_is_closed() {
    key();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("ws");
    std::fs::create_dir_all(root.join("memory")).unwrap();
    {
        let c = Connection::open(root.join("memory/whatsapp.db")).unwrap();
        c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE outbound_queue (id INTEGER PRIMARY KEY, status TEXT);").unwrap();
    }
    assert!(!root.join("memory/whatsapp.db-shm").exists());
    nucleus_core::restore_gate::close(
        &root,
        &nucleus_core::restore_gate::Gate { txn: "r-1".into(), since: "now".into(), reason: "restore".into() },
    )
    .unwrap();
    match moving::export(&root, &t.path().join("b"), &eo(true)).unwrap() {
        ExportOutcome::DryRun(plan) => assert!(plan.refusals.iter().any(|r| r.contains("restore gate is closed")), "{:?}", plan.refusals),
        other => panic!("{other:?}"),
    }
    assert!(!root.join("memory/whatsapp.db-shm").exists() && !root.join("memory/whatsapp.db-wal").exists(), "nothing was opened");
}

/// Review M6, L2, L3: per-machine databases stay, delivery claims block,
/// a WAL-only database moves as a database.
#[test]
fn local_databases_stay_claims_block_and_wal_only_databases_move() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let dst = target(t.path());
    for db in ["vault_sync.db", "vault_index.db", "backup_offsite.db"] {
        let c = Connection::open(src.join("memory").join(db)).unwrap();
        c.execute_batch("CREATE TABLE x (id INTEGER);").unwrap();
        // The homelab has its own, which the import must not count as state.
        let c = Connection::open(dst.join("memory").join(db)).unwrap();
        c.execute_batch("CREATE TABLE y (id INTEGER);").unwrap();
    }
    // L2: a claimed, unfinished delivery.
    let tasks = Connection::open(src.join("memory/tasks.db")).unwrap();
    tasks.execute_batch("ALTER TABLE tasks ADD COLUMN delivery_claimed_at TEXT; ALTER TABLE tasks ADD COLUMN delivered_at TEXT;").unwrap();
    tasks.execute("UPDATE tasks SET delivery_claimed_at = 'now'", []).unwrap();
    let e = format!("{:#}", moving::export(&src, &t.path().join("b"), &eo(false)).unwrap_err());
    assert!(e.contains("delivery"), "{e}");
    tasks.execute("UPDATE tasks SET delivered_at = 'now'", []).unwrap();
    tasks.execute_batch("CREATE TABLE task_outbox (key TEXT, status TEXT); INSERT INTO task_outbox VALUES ('k', 'pending');").unwrap();
    assert!(format!("{:#}", moving::export(&src, &t.path().join("b"), &eo(false)).unwrap_err()).contains("task outbox"));
    tasks.execute("UPDATE task_outbox SET status = 'sent'", []).unwrap();
    drop(tasks);
    // L3: a database whose main file is still empty, its content in -wal.
    std::fs::write(src.join("memory/fresh.db"), b"").unwrap();
    std::fs::write(src.join("memory/fresh.db-wal"), b"").unwrap();
    let plan = moving::scan(&std::fs::canonicalize(&src).unwrap()).unwrap();
    assert!(plan.databases.iter().any(|d| d.ends_with("fresh.db")), "{:?}", plan.databases);
    std::fs::remove_file(src.join("memory/fresh.db")).unwrap();
    std::fs::remove_file(src.join("memory/fresh.db-wal")).unwrap();

    let bundle = t.path().join("b");
    let m = export(&src, &bundle);
    assert!(!m.entries.iter().any(|e| e.path.contains("vault_sync") || e.path.contains("vault_index") || e.path.contains("backup_offsite")));
    let (_, aside) = import(&dst, &bundle, false);
    assert!(aside.is_none(), "the homelab's own per-machine databases are not state to set aside");
    let c = Connection::open(dst.join("memory/vault_sync.db")).unwrap();
    assert!(c.query_row("SELECT COUNT(*) FROM y", [], |r| r.get::<_, i64>(0)).is_ok());
}

#[test]
fn an_export_names_its_target() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let opts = ExportOptions { target: " ".into(), ..eo(false) };
    assert!(format!("{:#}", moving::export(&src, &t.path().join("b"), &opts).unwrap_err()).contains("--target"));
    assert!(nucleus_core::restore_gate::closed(&src).is_none());
}

/// Review M5 and M7: the import counts the approval rules that no longer
/// verify, and keeps the ACL of the tasks.db it replaces (the signer's
/// read access).
#[test]
fn the_import_reports_unverified_rules_and_keeps_the_signer_acl() {
    key();
    let t = tempfile::tempdir().unwrap();
    let src = source(t.path());
    let dst = target(t.path());
    let ap = Connection::open(src.join("memory/approvals.db")).unwrap();
    ap.execute_batch(
        "CREATE TABLE rules (id INTEGER PRIMARY KEY, agent TEXT, site TEXT, kind TEXT, created_at TEXT, created_via TEXT,
           from_request INTEGER, revoked_at TEXT, automation TEXT, mac TEXT);
         INSERT INTO rules (agent, site, kind, created_at, created_via, mac) VALUES ('reminder:1', 's', 'k', 'now', 'terminal', 'sealed-elsewhere');",
    )
    .unwrap();
    drop(ap);
    // The homelab's tasks.db with the signer's ACL (here: user nobody).
    let own = Connection::open(dst.join("memory/tasks.db")).unwrap();
    own.execute_batch("CREATE TABLE tasks (id TEXT);").unwrap();
    drop(own);
    let acl = std::process::Command::new("setfacl").args(["-m", "u:nobody:r"]).arg(dst.join("memory/tasks.db")).status();
    let with_acl = acl.is_ok_and(|s| s.success());
    let bundle = t.path().join("b");
    export(&src, &bundle);
    let notes = match moving::import(&dst, &bundle, &io_for(&bundle, true)).unwrap() {
        ImportOutcome::Done { notes, .. } => notes,
        other => panic!("{other:?}"),
    };
    assert!(notes.iter().any(|n| n.contains("1 of 1 saved approval rule")), "{notes:?}");
    if with_acl {
        let out = std::process::Command::new("getfacl").arg("-p").arg(dst.join("memory/tasks.db")).output().unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("user:nobody:r--"), "{}", String::from_utf8_lossy(&out.stdout));
    } else {
        eprintln!("setfacl is not available here; the ACL part is not checked");
    }
}

// ── review round 2 ─────────────────────────────────────────────────────────

fn set_window_open(root: &Path, dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(root.join("memory/generations-location"), dir.display().to_string()).unwrap();
    std::fs::write(dir.join("window.json"), r#"{"status":"open"}"#).unwrap();
}

/// Review N-H1 (scenario S1): after a reopen, the bundle of that export can
/// never be imported: the token is gone and the source refuses the hand-over.
/// Once the source handed the token out, an ordinary reopen is refused.
#[test]
fn r2_a_reopened_exports_bundle_is_never_imported() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    assert!(!a.join("data").join(format!("memory/moved-out/{}", ma.move_id)).exists());
    assert!(!std::fs::read_to_string(a.join("manifest.json")).unwrap().contains(
        std::fs::read_to_string(mac.join(moving::MOVED_OUT).join(&ma.move_id).join(moving::HAND_OVER_TOKEN)).unwrap().trim()
    ), "the token is not in the bundle");
    moving::reopen(&mac, &ma.move_id, "homelab", false, false).unwrap();
    assert!(!mac.join(moving::MOVED_OUT).join(&ma.move_id).join(moving::HAND_OVER_TOKEN).exists(), "the token is destroyed");
    // Later, on the homelab, from shell history: the import is refused.
    let e = format!("{:#}", moving::hand_over(&mac, &ma.move_id).unwrap_err());
    assert!(e.contains("not fenced") || e.contains("reopened"), "{e}");
    let opts = io_for(&a, false);
    assert!(opts.hand_over.is_none());
    let e = format!("{:#}", moving::import(&homelab, &a, &opts).unwrap_err());
    assert!(e.contains("hand-over"), "{e}");
    let bogus = ImportOptions { hand_over: Some("00".repeat(32)), ..io_for(&a, false) };
    assert!(format!("{:#}", moving::import(&homelab, &a, &bogus).unwrap_err()).contains("does not belong"));
    assert!(!homelab.join(moving::AUTH_DIR).exists(), "the homelab holds no login");
    assert!(!homelab.join("memory/whatsapp.db").exists());
    assert!(!moving::live(&homelab).unwrap());
    assert!(moving::live(&mac).unwrap(), "the reopened Mac is the one control plane");

    // The other order: handed over first, then a reopen is refused.
    let b = t.path().join("b");
    let mb = export(&mac, &b);
    let token = moving::hand_over(&mac, &mb.move_id).unwrap();
    assert_eq!(moving::hand_over(&mac, &mb.move_id).unwrap(), token, "a failed import can ask again");
    let e = format!("{:#}", moving::reopen(&mac, &mb.move_id, "homelab", false, false).unwrap_err());
    assert!(e.contains("handed over") && e.contains("reverse move"), "{e}");
    assert!(nucleus_core::restore_gate::fence(&mac).is_some(), "still fenced");
    // The override for a target whose import never started destroys the token.
    moving::reopen(&mac, &mb.move_id, "homelab", true, false).unwrap();
    assert!(moving::hand_over(&mac, &mb.move_id).is_err());
    let e = format!("{:#}", moving::import(&homelab, &b, &io_for(&b, false)).unwrap_err());
    assert!(e.contains("hand-over"), "{e}");
    assert!(moving::status(&mac).unwrap().contains("reopened-after-hand-over"));
}

/// Review N-M2: `live` after a reopen, on a retired machine, and while the
/// state cannot be decided.
#[test]
fn r2_live_state_after_a_reopen_a_retire_and_a_closed_gate() {
    use moving::LiveState;
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    assert!(matches!(moving::live_state(&homelab), LiveState::Standby(_)));
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    assert!(matches!(moving::live_state(&mac), LiveState::Standby(_)), "fenced");
    moving::reopen(&mac, &ma.move_id, "homelab", false, false).unwrap();
    assert!(matches!(moving::live_state(&mac), LiveState::Live(_)), "{:?}", moving::live_state(&mac));
    assert!(moving::live(&mac).unwrap());
    // A restore holds the gate: cannot be decided, scripts change nothing.
    let root = std::fs::canonicalize(&mac).unwrap();
    nucleus_core::restore_gate::close(&root, &nucleus_core::restore_gate::Gate { txn: "r-1".into(), since: "x".into(), reason: "t".into() })
        .unwrap();
    assert!(matches!(moving::live_state(&mac), LiveState::Unknown(_)));
    nucleus_core::restore_gate::open(&root, "r-1").unwrap();
    // An unreadable fence is unknown, not standby.
    std::fs::write(nucleus_core::restore_gate::fence_path(&root), "{broken").unwrap();
    assert!(matches!(moving::live_state(&mac), LiveState::Unknown(_)));
    std::fs::remove_file(nucleus_core::restore_gate::fence_path(&root)).unwrap();
    // The real move, then retire: standby for good.
    let b = t.path().join("b");
    let mb = export(&mac, &b);
    import(&homelab, &b, false);
    assert!(matches!(moving::live_state(&homelab), LiveState::Live(_)));
    moving::retire(&mac, &mb.move_id, &node()).unwrap();
    match moving::live_state(&mac) {
        LiveState::Standby(w) => assert!(w.contains("retired"), "{w}"),
        other => panic!("{other:?}"),
    }
}

/// Review N-M4 (scenario S5): after retire, the control-plane commands and
/// databases are refused on the node; the reverse import lifts that.
#[test]
fn r2_a_retired_machine_refuses_control_writes() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    import(&homelab, &a, false);
    moving::retire(&mac, &ma.move_id, &node()).unwrap();
    let root = std::fs::canonicalize(&mac).unwrap();
    for c in ["reminders", "tasks", "work", "discord", "dashboard"] {
        let e = format!("{:#}", nucleus_core::restore_gate::check(c, &[root.clone()]).unwrap_err());
        assert!(e.contains("runs on homelab"), "{c}: {e}");
    }
    for db in ["reminders.db", "tasks.db", "whatsapp.db", "work.db"] {
        assert!(nucleus_core::restore_gate::admit_db(&root.join("memory").join(db)).is_err(), "{db}");
    }
    assert!(nucleus_core::restore_gate::check("node", &[root.clone()]).is_ok());
    assert!(nucleus_core::restore_gate::check("vault-sync", &[root.clone()]).is_ok());
    assert!(!root.join("memory/reminders.db").exists(), "nothing was created");
    // The reverse move brings the control plane back and lifts the marker.
    let back = t.path().join("back");
    export(&homelab, &back);
    import(&mac, &back, true);
    assert!(nucleus_core::restore_gate::check("reminders", &[root.clone()]).is_ok());
    assert!(nucleus_core::restore_gate::elsewhere(&root).is_none());
}

/// Review N-L1 (scenarios S3, S4): the gate of a move killed half-way is
/// cleared by `abort`, which refuses while the move may still run.
#[test]
fn r2_an_interrupted_move_is_cleared_by_abort() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let root = std::fs::canonicalize(&mac).unwrap();
    let old = (chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
    let gate = |txn: &str, since: &str| nucleus_core::restore_gate::Gate { txn: txn.into(), since: since.into(), reason: "killed".into() };
    // An export killed during the copy: gate, no fence, no records.
    nucleus_core::restore_gate::close(&root, &gate("move-out-X1", &chrono::Utc::now().to_rfc3339())).unwrap();
    assert!(moving::status(&mac).unwrap().contains("abort --txn move-out-X1"));
    let e = format!("{:#}", moving::abort(&mac, "move-out-X1", false, Duration::from_secs(1)).unwrap_err());
    assert!(e.contains("Try again"), "a fresh gate may belong to a running move: {e}");
    nucleus_core::restore_gate::close(&root, &gate("move-out-X1", &old)).unwrap();
    assert!(moving::abort(&mac, "move-out-X2", false, Duration::from_secs(1)).is_err(), "another txn");
    assert!(!moving::abort(&mac, "move-out-X1", true, Duration::from_secs(1)).unwrap().is_empty());
    assert!(nucleus_core::restore_gate::gate_file(&root).is_some(), "the dry run changes nothing");
    moving::abort(&mac, "move-out-X1", false, Duration::from_secs(1)).unwrap();
    assert!(nucleus_core::restore_gate::closed(&root).is_none());
    // The export runs again.
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    // An import killed after its fence was lifted and before its gate opened.
    let homelab = target(t.path());
    import(&homelab, &a, false);
    let hroot = std::fs::canonicalize(&homelab).unwrap();
    let txn = format!("move-in-{}", ma.move_id);
    nucleus_core::restore_gate::close(&hroot, &gate(&txn, &old)).unwrap();
    assert!(!moving::live(&homelab).unwrap());
    moving::abort(&homelab, &txn, false, Duration::from_secs(1)).unwrap();
    assert!(moving::live(&homelab).unwrap());
    // An import whose fence is still there is finished by running it again.
    nucleus_core::restore_gate::close(&hroot, &gate("move-in-Y", &old)).unwrap();
    nucleus_core::restore_gate::set_fence(
        &hroot,
        &nucleus_core::restore_gate::Fence { move_id: "Y".into(), direction: "in".into(), seq: 9, peer: "m".into(), since: old.clone(), reason: "t".into() },
    )
    .unwrap();
    assert!(format!("{:#}", moving::abort(&homelab, "move-in-Y", false, Duration::from_secs(1)).unwrap_err()).contains("same import again"));
}

static RACE: std::sync::Mutex<Option<(PathBuf, PathBuf)>> = std::sync::Mutex::new(None);

/// Review N-L2: two imports started together. The second one checks the
/// move sequence again under the lock and does not install over the first.
#[test]
fn r2_the_import_checks_the_sequence_again_under_the_lock() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let other = t.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let mac2 = source(&other);
    let homelab = target(t.path());
    let a = t.path().join("a");
    let a2 = t.path().join("a2");
    export(&mac, &a);
    export(&mac2, &a2);
    *RACE.lock().unwrap() = Some((homelab.clone(), a.clone()));
    fn first_import_wins(point: &str, _root: &Path) -> anyhow::Result<()> {
        if point == "before_lock" {
            let (h, a) = RACE.lock().unwrap().take().unwrap();
            import(&h, &a, false);
        }
        Ok(())
    }
    let opts = ImportOptions { hook: Some(first_import_wins), ..io_for(&a2, false) };
    let e = format!("{:#}", moving::import(&homelab, &a2, &opts).unwrap_err());
    assert!(e.contains("changed while the import waited"), "{e}");
    let ma = moving::read_manifest(&a).unwrap();
    let recs = moving::records(&homelab).unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].move_id, ma.move_id, "the first import stays installed");
    assert!(nucleus_core::restore_gate::closed(&homelab).is_none());
}

/// Review N-L3: no retire and no reopen while an update window is open.
#[test]
fn r2_retire_and_reopen_wait_for_an_update_window() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    import(&homelab, &a, false);
    let root = std::fs::canonicalize(&mac).unwrap();
    set_window_open(&root, &t.path().join("gens"));
    let e = format!("{:#}", moving::retire(&mac, &ma.move_id, &node()).unwrap_err());
    assert!(e.contains("check window is open"), "{e}");
    assert!(nucleus_core::restore_gate::fence(&root).is_some());
    let r = moving::retire_refusals(&mac, &ma.move_id, &node()).unwrap();
    assert!(r.iter().any(|x| x.contains("check window")), "the dry run shows it (N-L8): {r:?}");
    let b = t.path().join("b");
    let mac3 = source(&t.path().join("third"));
    let mb = export(&mac3, &b);
    set_window_open(&std::fs::canonicalize(&mac3).unwrap(), &t.path().join("gens3"));
    let e = format!("{:#}", moving::reopen(&mac3, &mb.move_id, "homelab", false, false).unwrap_err());
    assert!(e.contains("check window is open"), "{e}");
}

/// Review N-L7: a returning import deletes the stale login copy of the
/// export that fenced the machine.
#[test]
fn r2_a_returning_import_deletes_the_stale_login_copy() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    import(&homelab, &a, false);
    let stale = mac.join(moving::MOVED_OUT).join(&ma.move_id).join("whatsapp-auth");
    assert!(stale.join("creds.json").exists());
    let back = t.path().join("back");
    export(&homelab, &back);
    match moving::import(&mac, &back, &io(true, false)).unwrap() {
        ImportOutcome::DryRun { changes, .. } => assert!(changes.iter().any(|c| c.starts_with("DELETE") && c.contains("whatsapp-auth")), "{changes:?}"),
        other => panic!("{other:?}"),
    }
    import(&mac, &back, false);
    assert!(!stale.exists(), "the stale login copy is gone");
    assert!(mac.join(moving::AUTH_DIR).join("creds.json").exists());
}
