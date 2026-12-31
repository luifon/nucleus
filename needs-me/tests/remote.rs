//! The Mac's client against the real `needs-me` program, with a stand-in
//! for `ssh` that runs the remote command on this machine (ADR-051, "One
//! list on the homelab").
use nucleus_core::attention::remote::{Added, Mode, Read, Remote, Section};
use nucleus_core::attention::NewItem;
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const PROGRAM: &str = env!("CARGO_BIN_EXE_needs-me");

fn item_json(title: &str) -> String {
    serde_json::to_string(&item(title)).unwrap()
}

fn program(config: &Path, args: &[&str], stdin: &str) -> Value {
    use std::io::Write;
    let mut child = Command::new(PROGRAM)
        .arg("--config")
        .arg(config)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap_or(Value::Null)
}

/// `ssh` that runs its last argument with `sh`, with the configuration of
/// the test homelab; `down` makes it fail like an unreachable host.
fn ssh(dir: &Path, config: &Path, down: bool) -> String {
    let script = dir.join(if down { "ssh-down" } else { "ssh-up" });
    let body = if down {
        "echo 'ssh: Could not resolve hostname homelab-unreachable.invalid' >&2; exit 255".to_owned()
    } else {
        format!("NEEDS_ME_CONFIG='{}' exec sh -c \"$last\"", config.display())
    };
    std::fs::write(&script, format!("#!/bin/sh\nfor last; do :; done\n{body}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script.display().to_string()
}

/// The Mac's client; `sync` is the Mac's `<vault>/.needs-me`, so its notes
/// folder is `<vault>/2-Daily-Notes/_needs-me`.
fn remote(ssh: String, sync: &Path) -> Remote {
    Remote::from_section(Section {
        mode: Mode::Remote,
        ssh_host: Some("homelab-test".into()),
        run_as: String::new(),
        program: Some(PROGRAM.into()),
        sync_dir: Some(sync.to_owned()),
        notes_dir: None,
        connect_timeout_secs: 2,
        call_timeout_secs: 6,
        ssh_program: ssh,
    })
    .unwrap()
}

fn item(title: &str) -> NewItem {
    serde_json::from_value(json!({"category": "Home", "title": title, "source": "cli"})).unwrap()
}

/// `trigger` gets `action`: `lose-reply` runs it and drops the reply as a
/// broken connection would, `hang` runs it and then never answers,
/// `drop-first` does not run the first such call and never answers it (the
/// later ones run). The last command line is saved in `<dir>/last-<name>`.
fn ssh_with(dir: &Path, config: &Path, name: &str, trigger: &str, action: &str) -> String {
    let script = dir.join(name);
    let last = dir.join(format!("last-{name}"));
    let dropped = dir.join(format!("dropped-{name}"));
    let act = match action {
        "lose-reply" => format!("NEEDS_ME_CONFIG='{}' sh -c \"$last\" > /dev/null; echo 'Connection to h closed by remote host.' >&2; exit 255", config.display()),
        "hang" => format!("NEEDS_ME_CONFIG='{}' sh -c \"$last\" > /dev/null; exec sleep 10", config.display()),
        "drop-first" => format!(
            "if ! test -e '{0}'; then touch '{0}'; cat > /dev/null; exec sleep 10; fi; NEEDS_ME_CONFIG='{1}' exec sh -c \"$last\"",
            dropped.display(),
            config.display()
        ),
        other => panic!("{other}"),
    };
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in *{trigger}*) printf '%s' \"$last\" > '{}'; {act};; esac\nNEEDS_ME_CONFIG='{}' exec sh -c \"$last\"\n",
            last.display(),
            config.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script.display().to_string()
}

/// A test homelab: its list with the category Home, and a vault folder for
/// the snapshot and the notes.
fn homelab(dir: &Path) -> std::path::PathBuf {
    let config = dir.join("needs-me.toml");
    std::fs::create_dir_all(dir.join("homelab-vault/2-Daily-Notes/_needs-me")).unwrap();
    std::fs::write(
        &config,
        format!(
            "database = 'data/attention.db'\nsync_dir = '{}'\nnotes_dir = '{}'\ntime_zone = 'UTC'\n",
            dir.join("sync").display(),
            dir.join("homelab-vault/2-Daily-Notes/_needs-me").display()
        ),
    )
    .unwrap();
    program(&config, &["init"], "");
    program(&config, &["category-add", "Home"], "");
    config
}

fn updated_events(config: &Path, id: &str) -> usize {
    program(config, &["history", id], "")["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event_type"] == "updated")
        .count()
}

fn titles(config: &Path) -> Vec<String> {
    program(config, &["list", "--history"], "")["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn online_offline_and_back_with_the_real_program() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let homelab_notes = dir.path().join("homelab-vault/2-Daily-Notes/_needs-me");
    let homelab_sync = dir.path().join("sync");
    let mac_vault = dir.path().join("mac-vault");
    std::fs::create_dir_all(mac_vault.join("2-Daily-Notes")).unwrap();
    let mac_sync = mac_vault.join(".needs-me");
    let mac_notes = mac_vault.join("2-Daily-Notes/_needs-me");
    let online = remote(ssh(dir.path(), &config, false), &mac_sync);
    let offline = remote(ssh(dir.path(), &config, true), &mac_sync);

    // Online: add, edit and done from the Mac go to the homelab.
    let Added::Filed(task) = online.add(item("Online task")).await.unwrap() else { panic!("not filed") };
    let edited: Value = serde_json::from_value(
        online
            .write(&["edit".into(), task.id.clone()], &json!({"expected_updated_at": task.updated_at, "title": "Online task, edited"}).to_string())
            .await
            .unwrap(),
    )
    .unwrap();
    online
        .write(&["edit".into(), task.id.clone()], &json!({"expected_updated_at": edited["updated_at"], "status": "completed"}).to_string())
        .await
        .unwrap();
    let stale = online
        .write(&["edit".into(), task.id.clone()], &json!({"expected_updated_at": task.updated_at, "title": "x"}).to_string())
        .await
        .unwrap_err();
    assert!(stale.to_string().contains("task changed"));
    assert!(!mac_notes.exists(), "nothing is written as a note online");
    let viewed = online.read(&Read::List { history: true }).await.unwrap();
    assert_eq!(viewed.origin.source, "homelab");
    assert_eq!(viewed.value["items"][0]["status"], "completed");
    let current_version = &viewed.value["items"][0]["updated_at"];

    // The homelab publishes its copy; Syncthing carries it to the Mac.
    program(&config, &["sync", "snapshot"], "");
    std::fs::create_dir_all(mac_sync.join("snapshot")).unwrap();
    std::fs::copy(homelab_sync.join("snapshot/attention.db"), mac_sync.join("snapshot/attention.db")).unwrap();

    // Offline: the read comes from the copy, an add is written as a note,
    // an edit is refused.
    let viewed = offline.read(&Read::List { history: true }).await.unwrap();
    assert_eq!(viewed.origin.source, "snapshot");
    let Added::Noted { path, .. } = offline.add(item("Offline task")).await.unwrap() else { panic!("not written as a note") };
    for body in [
        json!({"expected_updated_at": current_version, "title": "Offline edit"}),
        json!({"expected_updated_at": current_version, "status": "completed"}),
        json!({"expected_updated_at": current_version, "status": "cancelled"}),
    ] {
        let refused = offline.write(&["edit".into(), task.id.clone()], &body.to_string()).await.unwrap_err();
        assert!(refused.to_string().contains("The change was not made"));
    }
    let primary = program(&config, &["list", "--history"], "");
    assert_eq!(primary["items"][0]["updated_at"], *current_version);
    assert_eq!(primary["items"][0]["status"], "completed");
    assert_eq!(primary["items"][0]["title"], "Online task, edited");
    let viewed = offline.read(&Read::List { history: false }).await.unwrap();
    assert_eq!(viewed.notes.notes.len(), 1);
    assert!(viewed.value["items"].as_array().unwrap().is_empty(), "the note is not merged into the list");

    // Back: Syncthing carries the note; the filing job copies it, its
    // session writes the answer (here the test writes it), and the program
    // files the note.
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    std::fs::copy(&path, homelab_notes.join(&name)).unwrap();
    let work = dir.path().join("filing");
    std::fs::create_dir(&work).unwrap();
    let work_arg = work.to_str().unwrap();
    let taken = program(&config, &["note", "take", "--work", work_arg, "--settle-secs", "0"], "");
    assert_eq!(taken["notes"][0]["file"], name.as_str());
    assert_eq!(taken["notes"][0]["copy"], "note-1.md");
    assert_eq!(taken["categories"], json!(["Home"]));
    assert_eq!(std::fs::read(work.join("session/notes/note-1.md")).unwrap(), std::fs::read(&path).unwrap());
    let answer = json!({"notes": [{"note": "note-1.md", "items": [{"category": "Home", "title": "Offline task"}]}]});
    std::fs::write(work.join("session/answer.json"), answer.to_string()).unwrap();
    let filed = program(&config, &["note", "apply", "--work", work_arg], "");
    assert_eq!(filed["notes"][0]["outcome"], "filed", "{filed}");
    assert_eq!(filed["notes"][0]["ids"].as_array().unwrap().len(), 1);
    assert!(!homelab_notes.join(&name).exists());
    assert!(dir.path().join("homelab-vault/2-Daily-Notes/_needs-me/filed").is_dir(), "archived in the vault");
    // A second run finds no note.
    assert!(program(&config, &["note", "take", "--work", work_arg, "--settle-secs", "0"], "")["notes"].as_array().unwrap().is_empty());
    assert_eq!(titles(&config).iter().filter(|t| *t == "Offline task").count(), 1);
    // Syncthing carries the move back: the Mac shows no waiting note.
    std::fs::remove_file(&path).unwrap();
    let viewed = online.read(&Read::List { history: false }).await.unwrap();
    assert!(viewed.notes.notes.is_empty());
    assert_eq!(viewed.value["items"][0]["title"], "Offline task");

    // Backups and a restore dry run.
    let backup = program(&config, &["sync", "backup"], "");
    let dry = program(&config, &["restore", "--from", backup["written"].as_str().unwrap(), "--dry-run"], "");
    assert_eq!(dry["restored"], false);
    assert_eq!(dry["copy_open_items"], 1);

    // The digest of two consistent copies of the same state is equal.
    let one = program(&config, &["digest", "--file", backup["written"].as_str().unwrap()], "");
    let two = program(&config, &["digest"], "");
    assert_eq!(one["tables"]["attention_items"], two["tables"]["attention_items"]);
}

#[test]
fn a_missing_database_is_an_error_except_for_init() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(PROGRAM).arg("--db").arg(dir.path().join("typo.db")).arg("list").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("needs-me init"));
    assert!(!dir.path().join("typo.db").exists());
    // In the reply format the same failure is an error, not a refusal.
    let out = Command::new(PROGRAM)
        .arg("--db")
        .arg(dir.path().join("typo.db"))
        .args(["--envelope", "add"])
        .output()
        .unwrap();
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["status"], "error");
}

#[tokio::test]
async fn a_lost_reply_is_found_by_id_before_the_mac_reports() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let task = program(&config, &["add"], &item_json("Pay bill"));
    let client = remote(ssh_with(dir.path(), &config, "ssh-lose", "'edit'", "lose-reply"), &dir.path().join("sync"));
    let body = json!({"expected_updated_at": task["updated_at"], "status": "completed"}).to_string();
    let edited = client.write(&["edit".into(), task["id"].as_str().unwrap().into()], &body).await.unwrap();
    assert_eq!(edited["status"], "completed", "applied, found by its operation id");
    assert_eq!(updated_events(&config, task["id"].as_str().unwrap()), 1);
}

/// The first call never reaches the program and never answers; the status
/// question finds no record; the repeat with the same id applies it, once.
#[tokio::test]
async fn a_change_that_did_not_arrive_is_sent_again_with_the_same_id_and_made_once() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let task = program(&config, &["add"], &item_json("Pay bill"));
    let mut client = remote(ssh_with(dir.path(), &config, "ssh-drop", "'edit'", "drop-first"), &dir.path().join("sync"));
    client.call_timeout = std::time::Duration::from_secs(2);
    let body = json!({"expected_updated_at": task["updated_at"], "status": "completed"}).to_string();
    let edited = client.write(&["edit".into(), task["id"].as_str().unwrap().into()], &body).await.unwrap();
    assert_eq!(edited["status"], "completed");
    assert_eq!(updated_events(&config, task["id"].as_str().unwrap()), 1);
    // The repeat carried the first call's operation id.
    let sent = std::fs::read_to_string(dir.path().join("last-ssh-drop")).unwrap();
    assert!(sent.contains("'--op-id'"), "{sent}");
}

#[tokio::test]
async fn an_add_without_an_answer_is_found_by_id_or_reported_as_not_confirmed_and_never_noted() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let sync = dir.path().join("mac-vault/.needs-me");
    std::fs::create_dir_all(dir.path().join("mac-vault/2-Daily-Notes")).unwrap();
    // The add commits and its reply is lost; the question finds it applied.
    let found = remote(ssh_with(dir.path(), &config, "ssh-lose-add", "'add'", "lose-reply"), &sync);
    let Added::Filed(task) = found.add(item("Found by id")).await.unwrap() else { panic!("not found") };
    assert_eq!(task.title, "Found by id");
    // The add commits, and no answer gets back at all: not confirmed, no
    // note (the task may be on the list), and on the list once.
    let mut cut = remote(ssh_with(dir.path(), &config, "ssh-hang-add", "needs-me", "hang"), &sync);
    cut.call_timeout = std::time::Duration::from_secs(2);
    let error = cut.add(item("Kept by id")).await.unwrap_err();
    assert!(error.to_string().contains("not confirmed whether the change was made"), "{error}");
    assert!(!dir.path().join("mac-vault/2-Daily-Notes/_needs-me").exists());
    assert_eq!(titles(&config).iter().filter(|t| *t == "Kept by id").count(), 1);
}

/// Review 4, finding 13: an identified add without a request time, sent
/// twice, is one operation.
#[test]
fn the_same_identified_add_without_a_time_is_answered_twice_with_the_same_task() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let first = program(&config, &["--envelope", "--op-id", "test-add", "add"], &item_json("Call supplier"));
    let second = program(&config, &["--envelope", "--op-id", "test-add", "add"], &item_json("Call supplier"));
    assert_eq!((first["status"].as_str(), second["status"].as_str()), (Some("ok"), Some("ok")), "{second}");
    assert_eq!(first["result"]["id"], second["result"]["id"]);
    assert_eq!(titles(&config), ["Call supplier"]);
    let status = program(&config, &["op", "status", "test-add"], "");
    assert_eq!(status["outcome"], "applied");
}

#[test]
fn the_filing_commands_file_by_hand_record_problems_and_refuse_a_changed_note() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let notes = dir.path().join("homelab-vault/2-Daily-Notes/_needs-me");
    std::fs::write(notes.join("README.md"), "# Needs-me notes\n").unwrap();
    std::fs::write(notes.join("Two tasks.md"), "- water the plants\n- pay the rent by Friday\n").unwrap();
    let paths = program(&config, &["note", "paths"], "");
    assert_eq!(paths["taken"], dir.path().join("data/notes-taken").display().to_string());
    assert_eq!(paths["lock"], dir.path().join("data/notes-taken.lock").display().to_string());
    let waiting = program(&config, &["note", "waiting", "--settle-secs", "0"], "");
    let files: Vec<&str> = waiting["notes"].as_array().unwrap().iter().map(|n| n["file"].as_str().unwrap()).collect();
    assert_eq!(files, ["Two tasks.md"]);
    assert_eq!(waiting["taken"], json!([]));
    let two_sha = waiting["notes"][0]["sha256"].as_str().unwrap().to_owned();
    // Tasks on stdin, with a date.
    let items = json!({"items": [
        {"category": "Home", "title": "Water the plants"},
        {"category": "Home", "title": "Pay the rent", "due_at": "2026-12-11"}
    ]});
    let filed = program(&config, &["note", "file", "Two tasks.md", "--sha256", &two_sha], &items.to_string());
    assert_eq!(filed["ids"].as_array().unwrap().len(), 2);
    // The job's own failure.
    let failed = program(&config, &["problems", "add", "--kind", "filing-job", "--subject", "time-limit 2026-12-07", "--detail", "the session did not end within 15 minutes"], "");
    assert_eq!(failed["recorded"], true);
    let problems = program(&config, &["problems", "list"], "");
    let kinds: Vec<&str> = problems.as_array().unwrap().iter().map(|p| p["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["filing-job"]);
    // A note whose bytes are not the ones the tasks were read from is
    // refused in the reply format, and nothing of it is added.
    std::fs::write(notes.join("Garden.md"), "water\n").unwrap();
    let old = "0".repeat(64);
    let refused = program(
        &config,
        &["--envelope", "note", "file", "Garden.md", "--sha256", &old, "--items", &json!({"items": [{"category": "Home", "title": "Water"}]}).to_string()],
        "",
    );
    assert_eq!((refused["status"].as_str(), refused["refusal"].as_str()), (Some("refused"), Some("note_changed")));
    assert_eq!(titles(&config).len(), 2);
    assert!(notes.join("Garden.md").exists());
}

#[test]
fn a_restore_needs_the_sha256_of_its_dry_run_and_its_dry_run_never_migrates() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let backup = program(&config, &["sync", "backup"], "");
    let copy = backup["written"].as_str().unwrap();
    let run = |args: &[&str]| Command::new(PROGRAM).arg("--config").arg(&config).args(args).output().unwrap();
    // Without --confirm, with a file name, and with another digest: refused.
    let refused = run(&["restore", "--from", copy]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--confirm"));
    assert!(!run(&["restore", "--from", copy, "--confirm", copy]).status.success());
    assert!(!run(&["restore", "--from", copy, "--confirm", &"0".repeat(64)]).status.success());
    // The digest the dry run reported: restored.
    let dry = program(&config, &["restore", "--from", copy, "--dry-run"], "");
    let sha256 = dry["sha256"].as_str().unwrap().to_owned();
    assert_eq!(sha256.len(), 64);
    let done = run(&["restore", "--from", copy, "--confirm", &sha256]);
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    // A list at an older schema version: the dry run refuses and does not
    // migrate it.
    let db = dir.path().join("data/attention.db");
    let sql = |statement: &str| {
        let out = Command::new("sqlite3").arg(&db).arg(statement).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    sql("DELETE FROM schema_migrations WHERE version = 6");
    let dry = run(&["restore", "--from", copy, "--dry-run"]);
    assert!(!dry.status.success());
    assert!(String::from_utf8_lossy(&dry.stderr).contains("migration versions"), "{}", String::from_utf8_lossy(&dry.stderr));
    assert_eq!(sql("SELECT count(*) FROM schema_migrations WHERE version = 6"), "0", "not migrated");
}

/// Review 5, finding 11: the operator dry-runs a copy, the file at that
/// name is replaced by an older copy, and the confirmation names the
/// digest of what the dry run checked: refused, the list keeps its rows.
#[test]
fn a_copy_replaced_after_the_dry_run_is_not_restored() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let older = program(&config, &["sync", "backup"], "")["written"].as_str().unwrap().to_owned();
    program(&config, &["add"], &serde_json::to_string(&item("Keep this task")).unwrap());
    let named = dir.path().join("copy-to-restore.db");
    let newer = dir.path().join("data/newer.db");
    program(&config, &["export", "--to", newer.to_str().unwrap()], "");
    std::fs::copy(&newer, &named).unwrap();
    let dry = program(&config, &["restore", "--from", named.to_str().unwrap(), "--dry-run"], "");
    let sha256 = dry["sha256"].as_str().unwrap().to_owned();
    std::fs::copy(&older, &named).unwrap();
    let output = Command::new(PROGRAM)
        .arg("--config")
        .arg(&config)
        .args(["restore", "--from", named.to_str().unwrap(), "--confirm", &sha256])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("changed after the dry run"), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(titles(&config), ["Keep this task"]);
}

/// Found in the way-back rehearsal: a command's writes must be in the
/// database file itself when the program ends, so a copy of that file
/// alone is complete.
#[test]
fn a_finished_command_leaves_its_writes_in_the_database_file() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    program(&config, &["add"], &serde_json::to_string(&item("In the file")).unwrap());
    let wal = dir.path().join("data/attention.db-wal");
    assert!(!wal.exists() || std::fs::metadata(&wal).unwrap().len() == 0, "the log still holds writes");
    let alone = dir.path().join("alone.db");
    std::fs::copy(dir.path().join("data/attention.db"), &alone).unwrap();
    let out = Command::new("sqlite3").arg(&alone).arg("SELECT title FROM attention_items").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "In the file");
}

// ── tests from review 4 and earlier reviews, for the parts that stay ─────

#[tokio::test]
async fn a_read_does_not_give_up_an_edit_still_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let task = program(&config, &["add"], &item_json("Pay bill"));
    let path = dir.path().join("ssh-delayed-edit");
    let started = dir.path().join("edit-started");
    let release = dir.path().join("release-edit");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nfor last; do :; done\ncase \"$last\" in *\"'edit'\"*)\n  touch '{}'\n  while ! test -f '{}'; do sleep .02; done;;\nesac\nNEEDS_ME_CONFIG='{}' exec sh -c \"$last\"\n",
            started.display(), release.display(), config.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let client = remote(path.display().to_string(), &dir.path().join("sync"));
    let args = ["edit".to_owned(), task["id"].as_str().unwrap().to_owned()];
    let input = json!({"expected_updated_at": task["updated_at"], "status": "completed"}).to_string();
    let mut edit = Box::pin(client.write(&args, &input));
    tokio::select! {
        outcome = &mut edit => panic!("the edit finished before release: {outcome:?}"),
        result = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while ! started.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }) => result.unwrap(),
    }
    let viewed = client.read(&Read::List { history: true }).await.unwrap();
    std::fs::write(release, "").unwrap();
    let outcome = edit.await;
    assert_eq!(viewed.value["items"][0]["status"], "open");
    assert_eq!(outcome.unwrap()["status"], "completed");
}

#[tokio::test]
async fn a_lost_reply_with_ssh_diagnostics_is_still_resolved_by_id() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let task = program(&config, &["add"], &item_json("Pay bill"));
    let path = dir.path().join("ssh-channel-failure");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nfor last; do :; done\nexport NEEDS_ME_CONFIG='{}'\ncase \"$last\" in *\"'edit'\"*)\n  sh -c \"$last\" > /dev/null || exit $?\n  echo 'channel 2: open failed: connect failed: Connection refused' >&2\n  echo 'Connection to homelab closed by remote host.' >&2\n  exit 255;;\nesac\nexec sh -c \"$last\"\n",
            config.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let client = remote(path.display().to_string(), &dir.path().join("sync"));
    let id = task["id"].as_str().unwrap();
    let result = client
        .write(
            &["edit".to_owned(), id.to_owned()],
            &json!({"expected_updated_at": task["updated_at"], "status": "completed"}).to_string(),
        )
        .await;
    assert_eq!(program(&config, &["list", "--history"], "")["items"][0]["status"], "completed");
    assert_eq!(result.unwrap()["status"], "completed");
}

#[tokio::test]
async fn an_online_add_round_trips_shell_punctuation_as_data() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("needs-me.toml");
    std::fs::write(&config, "database = 'data/attention.db'\n").unwrap();
    program(&config, &["init"], "");
    program(&config, &["category-add", "Home"], "");
    let online = remote(ssh(dir.path(), &config, false), &dir.path().join("mac"));
    let title = "- 'quoted' \"text\"\n café $HOME `echo literal`";
    let Added::Filed(filed) = online.add(item(title)).await.unwrap() else { panic!("not filed") };
    assert_eq!(filed.title, title);
    assert_eq!(program(&config, &["list"], "")["items"][0]["title"], title);
}

#[tokio::test]
async fn an_edit_that_committed_before_the_deadline_is_not_reported_as_unmade() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("needs-me.toml");
    std::fs::write(&config, "database = 'data/attention.db'\n").unwrap();
    program(&config, &["init"], "");
    program(&config, &["category-add", "Home"], "");
    let task = program(&config, &["add"], &serde_json::to_string(&item("Pay bill")).unwrap());
    let script = dir.path().join("ssh-slow");
    std::fs::write(
        &script,
        format!("#!/bin/sh\nfor last; do :; done\nNEEDS_ME_CONFIG='{}' sh -c \"$last\" >/dev/null || exit $?\nexec sleep 10\n", config.display()),
    ).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut slow = remote(script.display().to_string(), &dir.path().join("mac"));
    slow.call_timeout = std::time::Duration::from_secs(2);
    let result = slow.write(
        &["edit".into(), task["id"].as_str().unwrap().into()],
        &json!({"expected_updated_at":task["updated_at"],"status":"completed"}).to_string(),
    ).await;
    let list = program(&config, &["list", "--history"], "");
    assert_eq!(list["items"][0]["status"], "completed", "the test must commit the edit before losing the reply");
    if let Err(error) = result {
        assert!(!error.to_string().contains("The change was not made"), "{error}");
    }
}

#[test]
fn a_restore_without_confirmation_leaves_the_live_rows_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("needs-me.toml");
    std::fs::write(&config, "database = 'data/attention.db'\n").unwrap();
    program(&config, &["init"], "");
    program(&config, &["category-add", "Home"], "");
    let backup = program(&config, &["sync", "backup"], "");
    program(&config, &["add"], &serde_json::to_string(&item("Keep this task")).unwrap());
    let output = Command::new(PROGRAM).arg("--config").arg(&config)
        .args(["restore", "--from", backup["written"].as_str().unwrap()])
        .output().unwrap();
    assert_eq!(program(&config, &["list"], "")["items"][0]["title"], "Keep this task", "{}", String::from_utf8_lossy(&output.stdout));
}

#[tokio::test]
async fn a_keyed_add_retried_online_after_its_offline_note_is_filed_keeps_one_task() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let mac = dir.path().join("mac-vault");
    std::fs::create_dir_all(mac.join("2-Daily-Notes")).unwrap();
    let sync = mac.join(".needs-me");
    let offline = remote(ssh(dir.path(), &config, true), &sync);
    let online = remote(ssh(dir.path(), &config, false), &sync);
    let mut input = item("Buy batteries");
    input.source = "dashboard".into();
    input.source_key = Some("same-form".into());
    let Added::Noted { path, .. } = offline.add(input.clone()).await.unwrap() else {
        panic!("expected an offline note");
    };
    let name = path.file_name().unwrap().to_str().unwrap();
    std::fs::copy(&path, dir.path().join("homelab-vault/2-Daily-Notes/_needs-me").join(name)).unwrap();
    let read = nucleus_core::attention::notes::digest_of(&std::fs::read(&path).unwrap());
    program(&config, &["note", "file", name, "--sha256", &read], r#"{"items":[{"category":"Home","title":"Buy batteries"}]}"#);
    assert_eq!(titles(&config), ["Buy batteries"]);

    let _ = online.add(input).await;

    assert_eq!(titles(&config), ["Buy batteries"]);
}



#[tokio::test]
async fn a_category_is_removed_on_the_homelab_once_also_when_the_answer_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    program(&config, &["category-add", "Garden work"], "");
    let task = program(&config, &["add"], &json!({"category": "Garden work", "title": "Cut the hedge", "source": "cli"}).to_string());
    let mac = dir.path().join("mac");
    let args = |name: &str, target: &str| ["category-remove", name, "--move-to", target].map(str::to_owned);

    // Offline, and with an unknown target: refused, nothing changed.
    let before = program(&config, &["digest"], "");
    let offline = remote(ssh(dir.path(), &config, true), &mac);
    let refused = offline.write(&args("Garden work", "Home"), "").await.unwrap_err();
    assert!(refused.to_string().contains("The change was not made"), "{refused}");
    let online = remote(ssh(dir.path(), &config, false), &mac);
    let refused = online.write(&args("Garden work", "Missing"), "").await.unwrap_err();
    assert!(refused.to_string().contains("category not found: Missing"), "{refused}");
    assert_eq!(program(&config, &["digest"], ""), before);

    // The connection breaks after the change: the answer is the stored one.
    let losing = remote(ssh_with(dir.path(), &config, "ssh-lose-remove", "--move-to", "lose-reply"), &mac);
    let result = losing.write(&args("Garden work", "Home"), "").await.unwrap();
    assert_eq!(result, json!({"removed": "Garden work", "moved_to": "Home", "items": 1, "series": 0}));
    let list = program(&config, &["list"], "");
    assert_eq!(list["categories"], json!(["Home"]));
    assert_eq!(list["items"][0]["category"], "Home");
    assert_eq!(updated_events(&config, task["id"].as_str().unwrap()), 1);
}
