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
    ImportOptions { dry_run, set_aside_existing, writer_timeout: Duration::from_secs(2), move_id: None, hook: None }
}

/// The import options with the bundle's move id confirmed, as the operator
/// types them.
fn io_for(bundle: &Path, set_aside_existing: bool) -> ImportOptions {
    let m = moving::read_manifest(bundle).unwrap();
    ImportOptions { move_id: Some(m.move_id), ..io(false, set_aside_existing) }
}

/// The import in standby: its receipt.
fn standby(root: &Path, bundle: &Path, set_aside: bool) -> (moving::BundleManifest, moving::Receipt, Option<PathBuf>) {
    match moving::import(root, bundle, &io_for(bundle, set_aside)).unwrap() {
        ImportOutcome::Standby { manifest, receipt, set_aside, .. } => (manifest, receipt, set_aside),
        other => panic!("{other:?}"),
    }
}

/// The source's `hand-over confirm` for a receipt: the go-live code.
fn confirm(m: &moving::BundleManifest, r: &moving::Receipt) -> String {
    moving::hand_over_confirm(Path::new(&m.source_root), &m.move_id, &r.text()).unwrap().code
}

fn go_live(root: &Path, move_id: &str, code: &str) -> anyhow::Result<moving::LiveOutcome> {
    moving::go_live(root, move_id, code, Duration::from_secs(2))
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
    // Keep the uncheckpointed WAL without leaking a connection into
    // sibling tests' fork/exec helpers. A fork temporarily inherits every
    // open SQLite descriptor; lsof correctly reports that other process
    // as a holder, even when it belongs to this test binary.
    wa.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true).unwrap();
    drop(wa);
    assert!(root.join("memory/whatsapp.db-wal").exists());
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
    // Review M-A: the control plane that never moved says so once.
    moving::init_first_control_plane(&root).unwrap();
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

/// The whole move on the target: the import in standby, the source's
/// confirm of its receipt, and the go-live with the code.
fn import(root: &Path, bundle: &Path, set_aside: bool) -> (moving::BundleManifest, Option<PathBuf>) {
    let (m, r, aside) = standby(root, bundle, set_aside);
    let code = confirm(&m, &r);
    go_live(root, &m.move_id, &code).unwrap();
    (m, aside)
}

/// Only async-signal-safe calls run in this child after fork. The parent
/// owns and reaps it, including when an assertion fails.
struct ParkedFork(i32);
impl ParkedFork {
    fn new() -> Self {
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "forking the fixture descriptor check");
        if pid == 0 {
            unsafe { libc::sleep(60); libc::_exit(0); }
        }
        Self(pid)
    }
}
impl Drop for ParkedFork {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0, libc::SIGKILL); libc::waitpid(self.0, std::ptr::null_mut(), 0); }
    }
}

#[test]
fn a_wal_fixture_is_closed_before_helpers_can_inherit_it() {
    // The deliberate fork must inherit only this test's descriptors, not
    // another thread's active SQLite fixture. Run the probe in its own
    // process while keeping the real lsof/proc holder assertions below.
    const CASE: &str = "NUCLEUS_DEPLOY_DESCRIPTOR_PROBE";
    if std::env::var_os(CASE).is_none() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let log = std::fs::File::create(dir.path().join("probe.log")).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "a_wal_fixture_is_closed_before_helpers_can_inherit_it", "--nocapture", "--test-threads=1"])
            .env_clear().env(CASE, "1").env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", dir.path()).env("TMPDIR", dir.path())
            .stdout(log.try_clone().unwrap()).stderr(log).process_group(0).spawn().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(180);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {break Some(status);}
            if std::time::Instant::now() >= deadline {
                unsafe {libc::kill(-(child.id() as i32), libc::SIGKILL);}
                let _ = child.wait(); break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let output = std::fs::read_to_string(dir.path().join("probe.log")).unwrap();
        assert!(status.is_some_and(|s|s.success()), "waiting for the private descriptor probe (180-second safety limit): {output}");
        return;
    }
    key();
    let t = tempfile::tempdir().unwrap();
    let root = source(t.path());
    let dirs = [root.join("memory")];
    {
        let child = ParkedFork::new();
        let held = deploy::holders::under(&dirs).unwrap();
        assert!(!held.iter().any(|h|h.pid == child.0), "the closed fixture left no database descriptor to inherit: {held:?}");
    }
    let connection = Connection::open(root.join("memory/whatsapp.db")).unwrap();
    assert_eq!(connection.query_row("SELECT COUNT(*) FROM outbound_queue", [], |r|r.get::<_,i64>(0)).unwrap(), 200);
    {
        let child = ParkedFork::new();
        assert!(deploy::holders::under(&dirs).unwrap().iter().any(|h|h.pid == child.0), "an actually inherited open database still refuses the move");
    }
    drop(connection);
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
    // The import works on the canonical root (on macOS the temporary
    // directory is under /var, a link to /private/var).
    assert!(aside.starts_with(dst.canonicalize().unwrap().join(moving::MOVED_ASIDE)), "{}", aside.display());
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
    assert!(moving::reopen(&src, "some-other-id", "homelab", false).is_err());
    // Review M2: the operator names the target the export recorded.
    assert!(format!("{:#}", moving::reopen(&src, &m.move_id, "", false).unwrap_err()).contains("homelab"));
    assert!(moving::reopen(&src, &m.move_id, "another-host", false).is_err());
    assert!(nucleus_core::restore_gate::closed(&src).is_some());
    // The dry run lists and changes nothing.
    assert!(!moving::reopen(&src, &m.move_id, "homelab", true).unwrap().is_empty());
    assert!(nucleus_core::restore_gate::closed(&src).is_some());
    moving::reopen(&src, &m.move_id, "homelab", false).unwrap();
    assert!(nucleus_core::restore_gate::closed(&src).is_none());
    assert_eq!(std::fs::read_to_string(src.join(moving::AUTH_DIR).join("creds.json")).unwrap(), r#"{"me":"fake"}"#);
    assert!(moving::status(&src).unwrap().contains("reopened at"));
    assert!(moving::reopen(&src, &m.move_id, "homelab", false).is_err(), "not fenced any more");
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
        &nucleus_core::restore_gate::Gate { kind: None, exempt: Vec::new(), txn: format!("move-in-{}", m.move_id), since: "x".into(), reason: "test".into() },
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
    assert!(moving::reopen(&src, &m.move_id, "homelab", false).is_err(), "no reopen after a retire");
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
    let gate = nucleus_core::restore_gate::Gate { kind: None, exempt: Vec::new(), txn: "r-7-x".into(), since: "now".into(), reason: "window rollback".into() };
    assert!(nucleus_core::restore_gate::acquire_exclusive(&root, &gate, Duration::from_millis(300)).is_err());
    nucleus_core::restore_gate::release_exclusive(&root);
    nucleus_core::restore_gate::open(&root, "r-7-x").unwrap();
    assert!(nucleus_core::restore_gate::open(&root, &format!("move-out-{}", m.move_id)).is_ok());
    // Still fenced, and the move's own commands still find their fence.
    assert!(moving::status(&src).unwrap().starts_with("fenced"));
    assert!(nucleus_core::restore_gate::check("discord", &[root.clone()]).is_err());
    assert!(moving::reopen(&src, &m.move_id, "homelab", true).is_ok());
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
    assert!(moving::live(&mac).unwrap(), "the genesis record: the first control plane");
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
        &nucleus_core::restore_gate::Gate { kind: None, exempt: Vec::new(), txn: "r-1".into(), since: "now".into(), reason: "restore".into() },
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
    let (notes, m, r) = match moving::import(&dst, &bundle, &io_for(&bundle, true)).unwrap() {
        ImportOutcome::Standby { notes, manifest, receipt, .. } => (notes, manifest, receipt),
        other => panic!("{other:?}"),
    };
    go_live(&dst, &m.move_id, &confirm(&m, &r)).unwrap();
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

/// Review N-H1 (scenario S1), r4 M1: after a reopen, no target of that
/// export ever goes live: the private key is gone and the source refuses the
/// confirm; the target's standby import is discarded. Once the source
/// signed, a reopen is refused.
#[test]
fn r2_a_reopened_exports_bundle_is_never_imported() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    assert!(!a.join("data").join(format!("memory/moved-out/{}", ma.move_id)).exists());
    let key_file = mac.join(moving::MOVED_OUT).join(&ma.move_id).join(moving::KEY_FILE);
    assert!(key_file.exists());
    // The target imports in standby, then the Mac reopens instead.
    let (_, r, _) = standby(&homelab, &a, false);
    assert!(!moving::live(&homelab).unwrap(), "standby");
    moving::reopen(&mac, &ma.move_id, "homelab", false).unwrap();
    assert!(!key_file.exists(), "the private key is destroyed");
    let e = format!("{:#}", moving::hand_over_confirm(&mac, &ma.move_id, &r.text()).unwrap_err());
    assert!(e.contains("not fenced") || e.contains("reopened"), "{e}");
    assert!(format!("{:#}", go_live(&homelab, &ma.move_id, "AAAA").unwrap_err()).contains("does not belong"));
    assert!(!moving::live(&homelab).unwrap());
    assert!(moving::live(&mac).unwrap(), "the reopened Mac is the one control plane");
    // The target's standby is cleared.
    assert!(!moving::discard(&homelab, &ma.move_id, true, Duration::from_secs(1)).unwrap().is_empty());
    moving::discard(&homelab, &ma.move_id, false, Duration::from_secs(1)).unwrap();
    assert!(nucleus_core::restore_gate::fence(&homelab).is_none());
    assert!(!homelab.join(moving::AUTH_DIR).join("creds.json").exists() && !homelab.join("memory/whatsapp.db").exists());
    assert!(!moving::live(&homelab).unwrap());

    // The other order: the source signed, then a reopen is refused.
    let b = t.path().join("b");
    let mb = export(&mac, &b);
    let (_, rb, _) = standby(&homelab, &b, false);
    assert!(moving::hand_over_confirm(&mac, &mb.move_id, "nucleus-move-receipt:x").is_err(), "a garbled receipt records nothing");
    assert!(moving::decision(&mac, &mb.move_id).unwrap().is_none());
    let code = confirm(&mb, &rb);
    let e = format!("{:#}", moving::reopen(&mac, &mb.move_id, "homelab", false).unwrap_err());
    assert!(e.contains("handed over") && e.contains("reverse move"), "{e}");
    assert!(nucleus_core::restore_gate::fence(&mac).is_some(), "still fenced");
    assert!(moving::status(&mac).unwrap().contains("handed at"));
    go_live(&homelab, &mb.move_id, &code).unwrap();
    assert!(moving::live(&homelab).unwrap());
    assert!(!moving::live(&mac).unwrap());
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
    moving::reopen(&mac, &ma.move_id, "homelab", false).unwrap();
    assert!(matches!(moving::live_state(&mac), LiveState::Live(_)), "{:?}", moving::live_state(&mac));
    assert!(moving::live(&mac).unwrap());
    // A restore holds the gate: cannot be decided, scripts change nothing.
    let root = std::fs::canonicalize(&mac).unwrap();
    nucleus_core::restore_gate::close(&root, &nucleus_core::restore_gate::Gate { kind: None, exempt: Vec::new(), txn: "r-1".into(), since: "x".into(), reason: "t".into() })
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
    let gate = |txn: &str, since: &str| nucleus_core::restore_gate::Gate { kind: None, exempt: Vec::new(), txn: txn.into(), since: since.into(), reason: "killed".into() };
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
    let e = format!("{:#}", moving::reopen(&mac3, &mb.move_id, "homelab", false).unwrap_err());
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

// ── review round 3 ─────────────────────────────────────────────────────────

/// Review M-A (scenarios T8, T9): only a live control plane exports, never
/// an empty bundle, and a live control plane refuses every import, with
/// --set-aside-existing too. The machine that never moved says so once.
#[test]
fn r3_only_the_live_control_plane_exports_and_a_live_one_never_imports() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    // The homelab before any import: standby, so it exports nothing (T9).
    std::fs::write(homelab.join("memory/tasks.db"), b"").unwrap();
    let e = format!("{:#}", moving::export(&homelab, &t.path().join("h0"), &eo(false)).unwrap_err());
    assert!(e.contains("does not hold the control plane"), "{e}");
    std::fs::remove_file(homelab.join("memory/tasks.db")).unwrap();
    // The genesis record exists once, only where the control plane runs.
    assert!(!moving::init_refusals(&mac).unwrap().is_empty(), "the Mac already has its genesis record");
    assert!(format!("{:#}", moving::init_first_control_plane(&homelab).unwrap_err()).contains("does not run the control plane"));
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    import(&homelab, &a, false);
    moving::retire(&mac, &ma.move_id, &node()).unwrap();
    // T8: the retired Mac exports nothing (it would be an empty bundle that
    // replaces the homelab's state).
    let wrong = t.path().join("wrong");
    let e = format!("{:#}", moving::export(&mac, &wrong, &eo(false)).unwrap_err());
    assert!(e.contains("does not hold the control plane"), "{e}");
    assert!(!wrong.exists());
    assert!(nucleus_core::restore_gate::fence(&mac).is_none(), "nothing fenced the Mac");
    // A live homelab takes no bundle, whatever the flags: a second control
    // plane's bundle (a machine that also claimed the genesis) is refused.
    let other = source(&t.path().join("other"));
    let x = t.path().join("x");
    export(&other, &x);
    for set_aside in [false, true] {
        let e = format!("{:#}", moving::import(&homelab, &x, &io_for(&x, set_aside)).unwrap_err());
        assert!(e.contains("holds the control plane"), "{e}");
    }
    match moving::import(&homelab, &x, &io(true, true)).unwrap() {
        ImportOutcome::DryRun { refusals, .. } => assert!(refusals.iter().any(|r| r.contains("holds the control plane")), "{refusals:?}"),
        other => panic!("{other:?}"),
    }
    assert!(moving::decision(&other, &moving::read_manifest(&x).unwrap().move_id).unwrap().is_none(), "the refused import recorded nothing there");
    assert!(homelab.join("memory/whatsapp.db").exists() && homelab.join(moving::AUTH_DIR).join("creds.json").exists());
    assert!(moving::live(&homelab).unwrap());
    // An export with nothing of a control plane to move is refused.
    let empty = source(&t.path().join("empty"));
    for f in ["memory/whatsapp.db", "memory/whatsapp.db-wal", "memory/whatsapp.db-shm", "memory/tasks.db", "memory/reminders.db"] {
        let _ = std::fs::remove_file(empty.join(f));
    }
    std::fs::remove_dir_all(empty.join(moving::AUTH_DIR)).unwrap();
    let e = format!("{:#}", moving::export(&empty, &t.path().join("e"), &eo(false)).unwrap_err());
    assert!(e.contains("nothing of a control plane"), "{e}");
}

/// Review M-C (scenario T1): an import refused by its own checks records
/// nothing on the source; a receipt that does not match the export is
/// refused there too, and the plain reopen stays.
#[test]
fn r3_a_refused_import_leaves_the_plain_reopen() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    // The homelab ran a test: it has a tasks.db of its own.
    let own = Connection::open(homelab.join("memory/tasks.db")).unwrap();
    own.execute_batch("CREATE TABLE tasks (id TEXT PRIMARY KEY, status TEXT);").unwrap();
    drop(own);
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    // The operator forgets --set-aside-existing.
    let e = format!("{:#}", moving::import(&homelab, &a, &io_for(&a, false)).unwrap_err());
    assert!(e.contains("--set-aside-existing"), "{e}");
    assert!(nucleus_core::restore_gate::fence(&homelab).is_none(), "nothing changed on the target");
    // A mistyped move id: the same.
    let typo = ImportOptions { move_id: Some("typo".into()), ..io_for(&a, true) };
    assert!(moving::import(&homelab, &a, &typo).is_err());
    assert!(moving::decision(&mac, &ma.move_id).unwrap().is_none());
    // A receipt for a changed bundle (another manifest) or another move.
    let (_, r, _) = standby(&homelab, &a, true);
    let other = moving::Receipt { manifest: "0".repeat(32), ..r.clone() };
    assert!(format!("{:#}", moving::hand_over_confirm(&mac, &ma.move_id, &other.text()).unwrap_err()).contains("another bundle"));
    assert!(moving::hand_over_confirm(&mac, "20991231T000000Z-00000000", &r.text()).is_err());
    assert!(moving::decision(&mac, &ma.move_id).unwrap().is_none(), "the source recorded nothing");
    // The plain rollback still works.
    moving::reopen(&mac, &ma.move_id, "homelab", false).unwrap();
    assert!(moving::live(&mac).unwrap());
    assert!(!moving::live(&homelab).unwrap());
}

/// Review r4 M1 (scenarios S1, S1b): nothing in the bundle, the receipt or
/// the workspace of the target makes a machine live. Only the source's
/// signature does, and the source signs only after it recorded `handed`. A
/// forged code (a key of one's own, an earlier code, garbage) is refused,
/// the private key is never in the bundle and is deleted once it signed.
#[test]
fn r4_m1_only_the_sources_signature_makes_a_target_live() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    let key_file = mac.join(moving::MOVED_OUT).join(&ma.move_id).join(moving::KEY_FILE);
    assert_eq!(std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777, 0o600);
    let key_bytes = std::fs::read(&key_file).unwrap();
    for f in walk(&a) {
        assert!(f.file_name().unwrap() != moving::KEY_FILE, "no key file in the bundle: {}", f.display());
        let bytes = std::fs::read(&f).unwrap();
        assert!(!bytes.windows(key_bytes.len()).any(|w| w == key_bytes.as_slice()), "the private key is not in {}", f.display());
    }
    let (m, r, _) = standby(&homelab, &a, false);
    assert!(!moving::live(&homelab).unwrap(), "an import alone stays in standby");
    assert!(moving::status(&homelab).unwrap().contains(&r.text()), "status shows the receipt");
    // S1: a code made without the source: one's own key, garbage, a code of
    // another message.
    let forged_key = nucleus_core::node::sign::Signer::from_pkcs8(&nucleus_core::node::sign::Signer::generate().unwrap()).unwrap();
    let forged = forged_key.sign(&moving::go_live_message(&m.move_id, &r.target_id, &r.hash()));
    for bad in [forged.as_str(), "", "AAAA", &moving::sha256_hex("x")] {
        let e = format!("{:#}", go_live(&homelab, &m.move_id, bad).unwrap_err());
        assert!(e.contains("does not belong"), "{e}");
    }
    // S1b: the source reopens while the target is in standby; the target
    // never goes live, whatever it holds.
    moving::reopen(&mac, &ma.move_id, "homelab", false).unwrap();
    assert!(moving::hand_over_confirm(&mac, &ma.move_id, &r.text()).is_err());
    assert!(moving::live(&mac).unwrap() && !moving::live(&homelab).unwrap());
    moving::discard(&homelab, &ma.move_id, false, Duration::from_secs(1)).unwrap();

    // The real hand-over: one signature, the key deleted after it.
    let b = t.path().join("b");
    let mb = export(&mac, &b);
    let key_b = mac.join(moving::MOVED_OUT).join(&mb.move_id).join(moving::KEY_FILE);
    let (_, rb, _) = standby(&homelab, &b, true);
    let code = confirm(&mb, &rb);
    assert!(!key_b.exists(), "the private key is deleted once it signed");
    // The same receipt prints the same code again (signed once).
    let again = moving::hand_over_confirm(&mac, &mb.move_id, &rb.text()).unwrap();
    assert!(again.again && again.code == code);
    // A code for the earlier move does not fit this one.
    assert!(go_live(&homelab, &mb.move_id, &forged).is_err());
    go_live(&homelab, &mb.move_id, &code).unwrap();
    assert!(moving::live(&homelab).unwrap() && !moving::live(&mac).unwrap());
    assert!(moving::reopen(&mac, &mb.move_id, "homelab", false).is_err());
}

/// Review r4 M2 (scenario S2): one bundle imported into two workspaces (a
/// second checkout, a rebuilt machine, a VM). Each has its own machine id,
/// so its own receipt; the source signs the first and refuses the second,
/// and the first one's code does not make the second live.
#[test]
fn r4_m2_one_bundle_on_two_targets_only_one_goes_live() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let one = target(&t.path().join("one"));
    let two = target(&t.path().join("two"));
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    let (_, r1, _) = standby(&one, &a, false);
    let (_, r2, _) = standby(&two, &a, false);
    assert_ne!(r1.target_id, r2.target_id, "each workspace has its own machine id");
    assert_ne!(r1.text(), r2.text());
    let code = confirm(&ma, &r1);
    let e = format!("{:#}", moving::hand_over_confirm(&mac, &ma.move_id, &r2.text()).unwrap_err());
    assert!(e.contains("another target"), "{e}");
    assert!(format!("{:#}", go_live(&two, &ma.move_id, &code).unwrap_err()).contains("does not belong"));
    // A copy of the first target's machine id seed and receipt into the
    // second does not make it the first: the id also names the workspace.
    std::fs::copy(one.join(moving::MACHINE_ID_PATH), two.join(moving::MACHINE_ID_PATH)).unwrap();
    let receipt = |root: &Path| root.join(moving::MOVED_IN).join(format!("{}.receipt", ma.move_id));
    std::fs::copy(receipt(&one), receipt(&two)).unwrap();
    assert_ne!(moving::machine_id(&two).unwrap(), r1.target_id);
    assert!(go_live(&two, &ma.move_id, &code).is_err());
    go_live(&one, &ma.move_id, &code).unwrap();
    assert!(moving::live(&one).unwrap());
    assert!(!moving::live(&two).unwrap());
    assert!(!moving::live(&mac).unwrap());
    // The second one is discarded; a second import of the same bundle into
    // it never reaches live.
    moving::discard(&two, &ma.move_id, false, Duration::from_secs(1)).unwrap();
    assert!(!moving::live(&two).unwrap());
}

fn walk(d: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(d) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// Review L-4, r4 L1 (scenario S3): every step after the source signed
/// finishes without it. An import stopped after its fence is finished by
/// running it again; the source may retire before the target went live; a
/// lost code is printed again from the receipt, also after the retire.
#[test]
fn r4_l1_a_retire_before_the_go_live_strands_nothing() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    fn stop_after_fence(point: &str, _root: &Path) -> anyhow::Result<()> {
        if point == "after_fence" {
            anyhow::bail!("killed");
        }
        Ok(())
    }
    let opts = ImportOptions { hook: Some(stop_after_fence), ..io_for(&a, false) };
    assert!(format!("{:#}", moving::import(&homelab, &a, &opts).unwrap_err()).contains("stays fenced"));
    assert_eq!(nucleus_core::restore_gate::fence(&homelab).unwrap().direction, "in");
    // Retire is refused before the source signed: nothing confirmed yet.
    assert!(moving::retire(&mac, &ma.move_id, &node()).is_err());
    // The same import finishes it, in standby; its receipt again.
    let (_, r, _) = standby(&homelab, &a, false);
    match moving::import(&homelab, &a, &io_for(&a, false)).unwrap() {
        ImportOutcome::Standby { receipt, again, .. } => assert!(again && receipt == r),
        other => panic!("{other:?}"),
    }
    let _lost = confirm(&ma, &r);
    // The Mac retires before the target went live.
    moving::retire(&mac, &ma.move_id, &node()).unwrap();
    // The code was lost: the same receipt prints it again on the retired Mac.
    let code = moving::hand_over_confirm(&mac, &ma.move_id, &r.text()).unwrap();
    assert!(code.again);
    go_live(&homelab, &ma.move_id, &code.code).unwrap();
    assert!(moving::live(&homelab).unwrap());
    assert!(homelab.join(moving::AUTH_DIR).join("creds.json").exists());
    // Retire is refused until a code was signed: a confirm stopped between
    // its record and its signature is finished by running it again.
    let mac2 = source(&t.path().join("m2"));
    let h2 = target(&t.path().join("h2"));
    let b = t.path().join("b");
    let mb = export(&mac2, &b);
    let (_, rb, _) = standby(&h2, &b, false);
    moving::fail_at_for_tests(Some("sig_before_publish"));
    assert!(moving::hand_over_confirm(&mac2, &mb.move_id, &rb.text()).is_err());
    moving::fail_at_for_tests(None);
    assert_eq!(moving::decision(&mac2, &mb.move_id).unwrap().unwrap().decision, "handed");
    let e = format!("{:#}", moving::retire(&mac2, &mb.move_id, &node()).unwrap_err());
    assert!(e.contains("no go-live code was signed"), "{e}");
    let code = confirm(&mb, &rb);
    moving::retire(&mac2, &mb.move_id, &node()).unwrap();
    go_live(&h2, &mb.move_id, &code).unwrap();
}

/// Review r4 L2: a `hand-over confirm` (or `reopen`) killed while it writes
/// its decision leaves no partial `decision.json`: the next run decides.
#[test]
fn r4_l2_an_interrupted_decision_leaves_no_empty_file() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    let (_, r, _) = standby(&homelab, &a, false);
    let file = mac.join(moving::MOVED_OUT).join(&ma.move_id).join(moving::DECISION_FILE);
    moving::fail_at_for_tests(Some("decision_before_publish"));
    assert!(moving::hand_over_confirm(&mac, &ma.move_id, &r.text()).is_err());
    assert!(moving::reopen(&mac, &ma.move_id, "homelab", false).is_err());
    moving::fail_at_for_tests(None);
    assert!(!file.exists(), "no decision file, empty or partial");
    assert!(moving::decision(&mac, &ma.move_id).unwrap().is_none());
    let leftovers: Vec<_> = std::fs::read_dir(file.parent().unwrap()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    // Both commands still work afterwards.
    assert!(moving::status(&mac).unwrap().contains("not handed over"));
    let code = confirm(&ma, &r);
    assert!(!std::fs::read_to_string(&file).unwrap().trim().is_empty());
    go_live(&homelab, &ma.move_id, &code).unwrap();
}

/// Review r4 L3: the per-machine databases never move: the backup's and
/// vault sync's watermarks (`machine_state.db`) and the session index stay
/// on each machine, and the Mac keeps its own through the retire.
#[test]
fn r4_l3_per_machine_databases_stay_on_their_machine() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    for (root, tag) in [(&mac, "mac"), (&homelab, "homelab")] {
        for db in ["machine_state.db", "session_index.db"] {
            let c = Connection::open(root.join("memory").join(db)).unwrap();
            c.execute_batch(&format!("CREATE TABLE who (name TEXT); INSERT INTO who VALUES ('{tag}');")).unwrap();
        }
    }
    let a = t.path().join("a");
    let m = export(&mac, &a);
    assert!(!m.entries.iter().any(|e| e.path.contains("machine_state") || e.path.contains("session_index")), "{:?}", m.entries);
    let (_, aside) = import(&homelab, &a, false);
    assert!(aside.is_none(), "the homelab's own per-machine databases are not state to set aside");
    moving::retire(&mac, &m.move_id, &node()).unwrap();
    for (root, tag) in [(&mac, "mac"), (&homelab, "homelab")] {
        for db in ["machine_state.db", "session_index.db"] {
            let c = Connection::open(root.join("memory").join(db)).unwrap();
            let who: String = c.query_row("SELECT name FROM who", [], |r| r.get(0)).unwrap();
            assert_eq!(who, tag, "{db} on {tag}");
        }
    }
    let root = std::fs::canonicalize(&mac).unwrap();
    for db in ["machine_state.db", "session_index.db"] {
        assert!(nucleus_core::restore_gate::admit_db(&root.join("memory").join(db)).is_ok(), "{db} opens on the node");
    }
    nucleus_core::restore_gate::release_shared(&root);
    // The machine id is per machine too.
    assert_ne!(moving::machine_id(&mac).unwrap(), moving::machine_id(&homelab).unwrap());
}

/// Review r4: a state changed while the import waits in standby does not go
/// live with the code signed for the receipt.
#[test]
fn r4_a_changed_standby_state_does_not_go_live() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    let (_, r, _) = standby(&homelab, &a, false);
    let code = confirm(&ma, &r);
    std::fs::write(homelab.join("memory/diaries/whatsapp/2026-11-11.md"), "changed").unwrap();
    let e = format!("{:#}", go_live(&homelab, &ma.move_id, &code).unwrap_err());
    assert!(e.contains("changed since its import"), "{e}");
    assert!(!moving::live(&homelab).unwrap());
    std::fs::write(homelab.join("memory/diaries/whatsapp/2026-11-11.md"), "a diary").unwrap();
    go_live(&homelab, &ma.move_id, &code).unwrap();
}

/// Review L-2 (scenario T4): an export interrupted after its fence and
/// before the login left the workspace. The hand-over refuses while the
/// login is there, `abort` puts it aside, and `retire` takes any login it
/// finds in the workspace with the stale state.
#[test]
fn r3_a_login_left_in_the_workspace_is_never_handed_over() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let root = std::fs::canonicalize(&mac).unwrap();
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    // As if the export had stopped before the rename: login back in the
    // workspace, the move's gate still closed (old enough for abort).
    let aside = root.join(moving::MOVED_OUT).join(&ma.move_id).join("whatsapp-auth");
    std::fs::rename(&aside, root.join(moving::AUTH_DIR)).unwrap();
    let txn = format!("move-out-{}", ma.move_id);
    let old = (chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
    nucleus_core::restore_gate::close(&root, &nucleus_core::restore_gate::Gate { kind: None, exempt: Vec::new(), txn: txn.clone(), since: old, reason: "killed".into() }).unwrap();
    // With the gate open again (as after an abort that did not move it):
    // the hand-over refuses while the login is in the workspace.
    nucleus_core::restore_gate::open(&root, &txn).unwrap();
    let (_, r, _) = standby(&homelab, &a, false);
    let e = format!("{:#}", moving::hand_over_confirm(&mac, &ma.move_id, &r.text()).unwrap_err());
    assert!(e.contains("is not empty"), "{e}");
    let old = (chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
    nucleus_core::restore_gate::close(&root, &nucleus_core::restore_gate::Gate { kind: None, exempt: Vec::new(), txn: txn.clone(), since: old, reason: "killed".into() }).unwrap();
    let changes = moving::abort(&mac, &txn, true, Duration::from_secs(1)).unwrap();
    assert!(changes.iter().any(|c| c.contains("whatsapp-auth")), "{changes:?}");
    moving::abort(&mac, &txn, false, Duration::from_secs(1)).unwrap();
    assert!(!root.join(moving::AUTH_DIR).exists() && aside.join("creds.json").exists());
    go_live(&homelab, &ma.move_id, &confirm(&ma, &r)).unwrap();
    // A login that shows up in the workspace afterwards goes with retire.
    std::fs::create_dir_all(root.join(moving::AUTH_DIR)).unwrap();
    std::fs::write(root.join(moving::AUTH_DIR).join("creds.json"), "stale").unwrap();
    let changes = moving::retire_changes(&root, &ma.move_id).unwrap();
    assert!(changes.iter().any(|c| c.contains(moving::AUTH_DIR) && c.contains("state/")), "{changes:?}");
    let state = moving::retire(&mac, &ma.move_id, &node()).unwrap();
    assert!(!root.join(moving::AUTH_DIR).exists(), "no login left in the retired workspace");
    assert_eq!(std::fs::read_to_string(state.join(moving::AUTH_DIR).join("creds.json")).unwrap(), "stale");
}

/// Review L-3: the message of an export stuck half-way names the command
/// that works there (`abort`, then `reopen`).
#[test]
fn r3_a_stuck_export_names_abort() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    fn block_the_way_back(point: &str, root: &Path) -> anyhow::Result<()> {
        if point == "after_auth_move" {
            std::fs::create_dir_all(root.join(moving::AUTH_DIR))?;
            std::fs::write(root.join(moving::AUTH_DIR).join("x"), "x")?;
            anyhow::bail!("disk full");
        }
        Ok(())
    }
    let opts = ExportOptions { hook: Some(block_the_way_back), ..eo(false) };
    let e = format!("{:#}", moving::export(&mac, &t.path().join("b"), &opts).unwrap_err());
    assert!(e.contains("could not be undone") && e.contains("abort --txn move-out-"), "{e}");
}

/// Review M-D: on a retired machine every database the move carries is
/// refused, whoever opens it, unless it is on the node list; every Rust
/// open goes through the gate, and every other command is refused.
#[test]
fn r3_a_retired_node_refuses_every_moved_database() {
    use nucleus_core::restore_gate;
    key();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("ws");
    std::fs::create_dir_all(root.join("memory")).unwrap();
    restore_gate::set_elsewhere(&root, &restore_gate::Elsewhere { move_id: "m1".into(), peer: "homelab".into(), since: "now".into() }).unwrap();
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let names = database_names(&repo);
    assert!(names.contains("skill_learner.db") && names.contains("tasks.db") && names.contains("whatsapp.db"), "{names:?}");
    // The per-machine databases the move leaves behind open on a node.
    for f in moving::LOCAL_FILES.iter().filter(|f| f.ends_with(".db")) {
        assert!(restore_gate::NODE_DBS.contains(f), "{f} stays on each machine and must open on a node");
    }
    for name in &names {
        let r = restore_gate::admit_db(&root.join("memory").join(name));
        if restore_gate::NODE_DBS.contains(&name.as_str()) {
            assert!(r.is_ok(), "{name}: a node database");
        } else {
            assert!(r.is_err(), "{name} moved with the control plane and must be refused on a retired machine");
        }
    }
    for c in ["skills", "usage", "agents", "engineers", "broker", "actions", "reminders", "tasks", "events", "needs-you", "dashboard"] {
        assert!(restore_gate::check(c, &[root.clone()]).is_err(), "{c}");
    }
    for c in ["node", "vault-sync", "backup", "vault-search", "approvals", "delete-guard", "generations", "deploy move"] {
        assert!(restore_gate::check(c, &[root.clone()]).is_ok(), "{c}");
    }
    // Every writer: a Rust file that opens SQLite itself either goes
    // through the gate or is on this list with its reason.
    let direct: &[(&str, &str)] = &[
        ("core/src/db.rs", "admit_db"),                   // the gated opener every store uses
        ("core/src/credential_scan/redact.rs", "db::admit"), // redaction writes: the gates and the schema fence (ADR-049 C1 fix round M3)
        ("core/src/migrate.rs", "immutable"),               // the schema fence's own read of the ledger, without writing
        ("chores/generations/src/install.rs", "SQLITE_OPEN_READ_ONLY"), // the installer reads tasks.db's workers
        ("core/src/node/signer.rs", "read_only(true)"),     // reads tasks.db
        ("core/src/node/server.rs", "read_only(true)"),     // reads
        ("tools/hooks/delete-guard/src/dryrun.rs", "SQLITE_OPEN_READ_ONLY"), // lists what a delete would remove
        ("chores/backup/src/sqlite.rs", "backup"),          // copies into a snapshot; writes only the copy
        ("chores/generations/src/schema.rs", "restore"),    // ADR-043, under the gate it holds
        ("chores/generations/src/snapshot.rs", "restore"),
        ("chores/generations/src/reconcile.rs", "restore"),
        ("chores/deploy/src/moving.rs", "open_ro"),         // the move itself
        ("core/src/swarm/receive.rs", "admit_db"),          // ADR-049 S5: the clone receiver opens its staging file and, in the final step, the old replica, each after the restore gate admitted the replica
        ("core/src/swarm/clone.rs", "fold_log"),            // ADR-049 S5 fix round: the sender folds the log of its own candidate copy under memory/swarm/sent
        ("core/src/swarm/store.rs", "read_only(true)"),     // ADR-049 S5 fix round M2: the signer broker reads the candidate record read-only
        ("core/src/swarm/state.rs", "leave_wal"),           // ADR-049 S4b fix round F4: a worker puts its replicas in rollback-journal mode, under the role lock
        ("core/src/swarm/switch.rs", "to_wal"),             // ADR-049 S7: the promotion puts the shared databases in write-ahead-log mode, under the role lock
        ("core/src/swarm/compare.rs", "read_only(true)"),   // ADR-049 S10: the comparison reads the base and the current file read-only
        ("core/src/swarm/changes.rs", "read_only(true)"),   // ADR-049 S10: a returning node reads its own file's foreign keys read-only to rewrite open records
    ];
    let pat = ["SqliteConnectOptions", "Connection::open", "SqliteConnection::connect", "SqlitePool::connect"];
    for f in rust_sources(&repo) {
        let rel = f.strip_prefix(&repo).unwrap().to_string_lossy().replace('\\', "/");
        let text = non_test_part(&std::fs::read_to_string(&f).unwrap());
        if !pat.iter().any(|p| text.contains(p)) {
            continue;
        }
        let entry = direct.iter().find(|(p, _)| *p == rel);
        assert!(entry.is_some(), "{rel} opens SQLite without nucleus_core::db: route it through db::open (the gate) or decide it here");
        let (_, must) = entry.unwrap();
        assert!(text.contains(must), "{rel} no longer contains `{must}`");
    }
    // The WhatsApp package opens its databases only through openGatedDb
    // (which treats the retired marker as a closed gate) or read-only.
    for f in walk(&repo.join("messaging/whatsapp/src")) {
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        if !name.ends_with(".ts") || name.ends_with(".test.ts") {
            continue;
        }
        let text = std::fs::read_to_string(&f).unwrap();
        for (i, line) in text.lines().enumerate() {
            if line.contains("new DatabaseSync(") {
                assert!(name == "restore_gate.ts" || line.contains("readOnly: true"), "{name}:{}: open it through openGatedDb", i + 1);
            }
        }
    }
}

/// The text before a file's `#[cfg(test)]` module.
fn non_test_part(text: &str) -> String {
    match text.find("#[cfg(test)]") {
        Some(i) => text[..i].to_string(),
        None => text.to_string(),
    }
}

fn rust_sources(repo: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for top in ["core", "chores", "messaging", "news", "nucleus", "nucleus-dashboard", "tools"] {
        for f in walk(&repo.join(top)) {
            let s = f.to_string_lossy();
            if s.contains("/target/") || s.contains("/node_modules/") || s.contains("/tests/") || !s.ends_with(".rs") || s.ends_with("/tests.rs") || s.ends_with("_tests.rs") {
                continue;
            }
            out.push(f);
        }
    }
    out
}

/// Every `memory/<name>.db` the code names outside its tests (Rust and
/// TypeScript): the databases a workspace can have.
fn database_names(repo: &Path) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    let mut files = rust_sources(repo);
    files.extend(walk(&repo.join("messaging/whatsapp/src")).into_iter().filter(|f| {
        let n = f.to_string_lossy();
        n.ends_with(".ts") && !n.ends_with(".test.ts")
    }));
    for f in files {
        let text = non_test_part(&std::fs::read_to_string(&f).unwrap_or_default());
        let mut rest = text.as_str();
        while let Some(i) = rest.find("memory/") {
            rest = &rest[i + 7..];
            let name: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
            if !name.is_empty() && rest[name.len()..].starts_with(".db") {
                out.insert(format!("{name}.db"));
            }
        }
    }
    out
}

/// Review r4 M3: the retired node's command allow list is generated from
/// `tools/jobs.toml` (`core/src/restore_gate_node_jobs.rs`), so every job of
/// the node role runs there, and the generated file matches the manifest.
#[test]
fn r4_m3_every_node_job_runs_on_a_retired_node() {
    use nucleus_core::restore_gate;
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let m = deploy::units::Manifest::load(&repo).unwrap();
    let node_jobs: Vec<&deploy::units::Job> = m.job.iter().filter(|j| j.roles.iter().any(|r| r == "node")).collect();
    for want in ["backup", "generations-supervisor", "vault-sync", "node"] {
        assert!(node_jobs.iter().any(|j| j.name == want), "{want} is a node job");
    }
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("ws");
    std::fs::create_dir_all(root.join("memory")).unwrap();
    restore_gate::set_elsewhere(&root, &restore_gate::Elsewhere { move_id: "m1".into(), peer: "homelab".into(), since: "now".into() }).unwrap();
    for j in &node_jobs {
        let c = j.gate_command().unwrap_or_else(|| panic!("{}: no gate command", j.name));
        assert!(restore_gate::check(&c, &[root.clone()]).is_ok(), "node job {} (`{c}`) is refused on a retired node", j.name);
    }
    let want: Vec<String> = m.node_job_commands();
    assert_eq!(restore_gate::NODE_JOB_COMMANDS.iter().map(|s| s.to_string()).collect::<Vec<_>>(), want, "regenerate: nucleus deploy units write");
    let drift = deploy::units::check(&repo, &m).unwrap();
    assert!(!drift.iter().any(|d| d.to_string().contains(deploy::units::NODE_JOBS_RS)), "{drift:?}");
    // A control-only job is not on the list.
    for j in m.job.iter().filter(|j| !j.roles.iter().any(|r| r == "node")) {
        if let Some(c) = j.gate_command() {
            if !restore_gate::NODE_TOOL_COMMANDS.contains(&c.as_str()) && !restore_gate::EXEMPT.contains(&c.as_str()) {
                assert!(restore_gate::check(&c, &[root.clone()]).is_err(), "control job {} (`{c}`) runs on a retired node", j.name);
            }
        }
    }
}

// ── review round 5 ─────────────────────────────────────────────────────────

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let t = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &t);
        } else {
            std::fs::copy(e.path(), &t).unwrap();
        }
    }
}

/// Review r5 M1 (scenario s1): the Mac, fenced by its export A but not
/// retired, imports the reverse move B in standby; B is rolled back before
/// its confirm (`reopen` on the homelab, `discard` on the Mac). The Mac is
/// fenced by A again, so its control-plane commands stay refused and
/// `retire A` still works.
#[test]
fn r5_m1_discarding_a_returning_import_puts_the_export_fence_back() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    import(&homelab, &a, false);
    let before = nucleus_core::restore_gate::fence(&mac).unwrap();
    assert_eq!((before.direction.as_str(), before.move_id.as_str()), ("out", ma.move_id.as_str()));

    let b = t.path().join("b");
    let mb = export(&homelab, &b);
    standby(&mac, &b, false);
    assert_eq!(nucleus_core::restore_gate::fence(&mac).unwrap().direction, "in");
    moving::reopen(&homelab, &mb.move_id, "homelab", false).unwrap();
    match moving::discard(&mac, &mb.move_id, true, Duration::from_secs(1)) {
        Ok(c) => assert!(c.iter().any(|c| c.contains("put back the fence") && c.contains(&ma.move_id)), "{c:?}"),
        Err(e) => panic!("{e:#}"),
    }
    moving::discard(&mac, &mb.move_id, false, Duration::from_secs(1)).unwrap();

    assert_eq!(nucleus_core::restore_gate::fence(&mac), Some(before), "the Mac is fenced by its export A again");
    assert!(!moving::live(&mac).unwrap());
    assert!(moving::live(&homelab).unwrap());
    assert!(nucleus_core::restore_gate::check("reminders", &[mac.clone()]).is_err(), "control-plane commands stay refused");
    assert!(nucleus_core::restore_gate::admit_db(&mac.join("memory/reminders.db")).is_err());
    // A was handed over: reopen stays refused, retire works and deletes the
    // stale login copy.
    assert!(moving::reopen(&mac, &ma.move_id, "homelab", false).is_err());
    let stale = mac.join(moving::MOVED_OUT).join(&ma.move_id).join("whatsapp-auth");
    assert!(stale.exists());
    moving::retire(&mac, &ma.move_id, &node()).unwrap();
    assert!(!stale.exists());
    assert!(nucleus_core::restore_gate::elsewhere(&mac).is_some_and(|e| e.move_id == ma.move_id));
    assert!(nucleus_core::restore_gate::check("reminders", &[mac.clone()]).is_err());

    // A later reverse move still goes live on the retired Mac.
    let c = t.path().join("c");
    let mc = export(&homelab, &c);
    import(&mac, &c, true);
    assert!(moving::live(&mac).unwrap() && !moving::live(&homelab).unwrap());
    assert!(!mac.join(moving::MOVED_IN).join(format!("{}.prev-fence", mc.move_id)).exists());
}

/// Review r5 M1, the fail-closed side: a copy of the replaced fence that
/// cannot be read refuses the discard instead of lifting the fence.
#[test]
fn r5_m1_a_damaged_fence_copy_refuses_the_discard() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    export(&mac, &a);
    import(&homelab, &a, false);
    let b = t.path().join("b");
    let mb = export(&homelab, &b);
    standby(&mac, &b, false);
    let pf = mac.join(moving::MOVED_IN).join(format!("{}.prev-fence", mb.move_id));
    std::fs::write(&pf, "{").unwrap();
    assert!(moving::discard(&mac, &mb.move_id, false, Duration::from_secs(1)).is_err());
    assert_eq!(nucleus_core::restore_gate::fence(&mac).unwrap().direction, "in", "still fenced");
}

/// Review r5 M2 (scenarios s6, s7): the homelab is lost for good after the
/// confirm. The runbook's "Recovery with no command", step by step: without
/// `retire`, remove only the decision and run `reopen`; after `retire`, put
/// the state and the bundle's login copy back, record the reopen in
/// `move.json`, and remove the retired marker last.
#[test]
fn r5_m2_a_target_lost_after_the_confirm_comes_back_as_the_runbook_says() {
    key();
    let t = tempfile::tempdir().unwrap();
    // Not retired.
    let mac = source(&t.path().join("one"));
    let homelab = target(&t.path().join("one"));
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    let (m, r, _) = standby(&homelab, &a, false);
    confirm(&m, &r);
    assert!(moving::reopen(&mac, &ma.move_id, "homelab", false).is_err(), "reopen is refused after the confirm");
    std::fs::remove_file(mac.join(moving::MOVED_OUT).join(&ma.move_id).join(moving::DECISION_FILE)).unwrap();
    moving::reopen(&mac, &ma.move_id, "homelab", false).unwrap();
    assert!(moving::live(&mac).unwrap(), "{:?}", moving::live_state(&mac));
    assert!(mac.join(moving::AUTH_DIR).join("creds.json").exists(), "the login is back");
    assert_eq!(outbound(&mac).len(), 200);

    // Retired before the homelab was lost.
    let mac = source(&t.path().join("two"));
    let homelab = target(&t.path().join("two"));
    let a = t.path().join("a2");
    let ma = export(&mac, &a);
    let (m, r, _) = standby(&homelab, &a, false);
    confirm(&m, &r);
    moving::retire(&mac, &ma.move_id, &node()).unwrap();
    let dir = mac.join(moving::MOVED_OUT).join(&ma.move_id);
    assert!(!dir.join("whatsapp-auth").exists(), "retire deleted the login copy; only the bundle has one");
    // 1. The state back into the workspace.
    copy_tree(&dir.join("state"), &mac);
    std::fs::remove_dir_all(dir.join("state")).unwrap();
    // 2. The login from the bundle.
    copy_tree(&a.join(moving::DATA_DIR).join(moving::AUTH_DIR), &mac.join(moving::AUTH_DIR));
    // 3. The reopen recorded in move.json.
    let rec = dir.join("move.json");
    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&rec).unwrap()).unwrap();
    v["reopened_at"] = serde_json::Value::String("2026-11-11T12:00:00Z".into());
    std::fs::write(&rec, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    assert!(!moving::live(&mac).unwrap(), "still retired until the marker goes");
    // 4. The retired marker last.
    std::fs::remove_file(mac.join(nucleus_core::restore_gate::ELSEWHERE_PATH)).unwrap();
    assert!(moving::live(&mac).unwrap(), "{:?}", moving::live_state(&mac));
    assert!(nucleus_core::restore_gate::check("reminders", &[mac.clone()]).is_ok());
    assert!(mac.join(moving::AUTH_DIR).join("creds.json").exists());
    assert_eq!(outbound(&mac).len(), 200);
    // The recovered Mac exports again (the next move follows A).
    let next = t.path().join("next");
    export(&mac, &next);
}

/// Review r5 L1 (scenario s2): a standby target discarded after the source
/// confirmed its receipt imports the same bundle again; the receipt is the
/// same and the stored code still makes it live. The discard says so.
#[test]
fn r5_l1_a_discard_after_the_confirm_is_undone_by_importing_again() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    let ma = export(&mac, &a);
    let (m, r, _) = standby(&homelab, &a, false);
    let code = confirm(&m, &r);
    let out = moving::discard(&homelab, &ma.move_id, false, Duration::from_secs(1)).unwrap();
    assert!(out.iter().any(|l| l.contains("import the same bundle again")), "{out:?}");
    assert!(!moving::live(&mac).unwrap() && !moving::live(&homelab).unwrap());
    let (_, r2, _) = standby(&homelab, &a, true);
    assert_eq!(r2, r);
    go_live(&homelab, &ma.move_id, &code).unwrap();
    assert!(moving::live(&homelab).unwrap());
}

/// Review r5 L2: `status` prints the machine id a receipt names, not the
/// seed.
#[test]
fn r5_l2_status_prints_the_receipts_machine_id() {
    key();
    let t = tempfile::tempdir().unwrap();
    let mac = source(t.path());
    let homelab = target(t.path());
    let a = t.path().join("a");
    export(&mac, &a);
    let (_, r, _) = standby(&homelab, &a, false);
    let s = moving::status(&homelab).unwrap();
    assert!(s.contains(&format!("machine id: {}", r.target_id)), "{s}");
    let seed = std::fs::read_to_string(homelab.join(moving::MACHINE_ID_PATH)).unwrap();
    assert!(!s.contains(seed.trim()), "{s}");
}
