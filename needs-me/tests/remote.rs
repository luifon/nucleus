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

#[test]
fn a_restore_preserves_a_promise_that_a_delayed_edit_will_not_apply() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let task = program(&config, &["add"], &item_json("Pay bill"));
    let backup = program(&config, &["sync", "backup"], "");
    let copy = backup["written"].as_str().unwrap();
    let id = "delayed-completion";
    assert_eq!(program(&config, &["op", "resolve", id], "")[0]["outcome"], "not_applied");
    program(&config, &["restore", "--from", copy, "--confirm", copy], "");
    let late = program(
        &config,
        &["--envelope", "--op-id", id, "edit", task["id"].as_str().unwrap()],
        &json!({"expected_updated_at": task["updated_at"], "status": "completed"}).to_string(),
    );
    assert_eq!(late["refusal"], "given_up", "{late}");
}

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

fn remote(ssh: String, sync: &Path) -> Remote {
    Remote::from_section(Section {
        mode: Mode::Remote,
        ssh_host: Some("homelab-test".into()),
        run_as: String::new(),
        program: Some(PROGRAM.into()),
        sync_dir: Some(sync.to_owned()),
        // The Mac's records of unconfirmed changes, outside the synced folder.
        state_dir: Some(sync.with_file_name("mac-state")),
        connect_timeout_secs: 2,
        call_timeout_secs: 6,
        ssh_program: ssh,
    })
    .unwrap()
}

fn item(title: &str) -> NewItem {
    serde_json::from_value(json!({"category": "Home", "title": title, "source": "cli"})).unwrap()
}

#[tokio::test]
async fn online_offline_and_back_with_the_real_program() {
    let dir = tempfile::tempdir().unwrap();
    let (homelab_sync, mac_sync) = (dir.path().join("homelab-vault/.needs-me"), dir.path().join("mac-vault/.needs-me"));
    let config = dir.path().join("needs-me.toml");
    std::fs::write(
        &config,
        format!("database = \"data/attention.db\"\nsync_dir = \"{}\"\ntime_zone = \"UTC\"\n", homelab_sync.display()),
    )
    .unwrap();
    program(&config, &["init"], "");
    program(&config, &["category-add", "Home"], "");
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
    assert!(std::fs::read_dir(mac_sync.join("pending")).unwrap().next().is_none(), "nothing is left pending online");
    let viewed = online.read(&Read::List { history: true }).await.unwrap();
    assert_eq!(viewed.origin.source, "homelab");
    assert_eq!(viewed.value["items"][0]["status"], "completed");
    let current_version = &viewed.value["items"][0]["updated_at"];

    // The homelab publishes its copy; Syncthing carries it to the Mac.
    program(&config, &["sync", "snapshot"], "");
    std::fs::create_dir_all(mac_sync.join("snapshot")).unwrap();
    std::fs::copy(homelab_sync.join("snapshot/attention.db"), mac_sync.join("snapshot/attention.db")).unwrap();

    // Offline: the read comes from the copy, an add is kept, an edit refused.
    let viewed = offline.read(&Read::List { history: true }).await.unwrap();
    assert_eq!(viewed.origin.source, "snapshot");
    let Added::Kept(kept, _) = offline.add(item("Offline task")).await.unwrap() else { panic!("not kept") };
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
    assert_eq!(viewed.pending.adds.len(), 1);
    assert!(viewed.value["items"].as_array().unwrap().is_empty(), "the kept add is not merged into the list");

    // Back: the file arrives (twice), the homelab applies it once.
    let name = kept.file_name().unwrap();
    std::fs::create_dir_all(homelab_sync.join("pending")).unwrap();
    std::fs::copy(mac_sync.join("pending").join(&name), homelab_sync.join("pending").join(&name)).unwrap();
    let pass = program(&config, &["sync", "apply"], "");
    assert_eq!(pass["applied"], json!([name]));
    std::fs::copy(mac_sync.join("pending").join(&name), homelab_sync.join("pending").join(&name)).unwrap();
    program(&config, &["sync", "apply"], "");
    let list = program(&config, &["list"], "");
    let titles: Vec<&str> = list["items"].as_array().unwrap().iter().map(|i| i["title"].as_str().unwrap()).collect();
    assert_eq!(titles, ["Offline task"]);
    // Online again: the Mac's file is applied, so it is not shown as pending.
    let viewed = online.read(&Read::List { history: false }).await.unwrap();
    assert!(viewed.pending.adds.is_empty());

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
    // In the reply format the same failure is an error, not a refusal, so
    // the Mac keeps an add it sent.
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
async fn cancellation_while_ssh_is_running_keeps_a_deliverable_add() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("needs-me.toml");
    let sync = dir.path().join("sync");
    std::fs::write(&config, format!("database = 'data/attention.db'\nsync_dir = '{}'\n", sync.display())).unwrap();
    program(&config, &["init"], "");
    program(&config, &["category-add", "Home"], "");
    let script = dir.path().join("ssh-blocked");
    let started = dir.path().join("started");
    std::fs::write(&script, format!("#!/bin/sh\ntouch '{}'\nexec sleep 10\n", started.display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let client = remote(script.display().to_string(), &sync);
    let command = tokio::spawn(async move { client.add(item("Keep after interruption")).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !started.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    command.abort();
    assert!(command.await.unwrap_err().is_cancelled());
    program(&config, &["sync", "apply"], "");
    assert_eq!(program(&config, &["list"], "")["items"][0]["title"], "Keep after interruption");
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

#[tokio::test]
async fn an_online_add_with_an_unknown_category_survives_until_the_category_arrives() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("needs-me.toml");
    let sync = dir.path().join("sync");
    std::fs::write(
        &config,
        format!("database = 'data/attention.db'\nsync_dir = '{}'\n", sync.display()),
    ).unwrap();
    program(&config, &["init"], "");
    let client = remote(ssh(dir.path(), &config, false), &sync);
    let result = client.add(item("Water seedlings")).await;
    program(&config, &["category-add", "Home"], "");
    program(&config, &["sync", "apply"], "");
    assert_eq!(program(&config, &["list"], "")["items"][0]["title"], "Water seedlings", "{result:?}");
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

// ── operation ids with the real program (review 3, findings 1, 3, 5) ────

/// `ssh` that runs the remote command, except that a command containing
/// `trigger` gets `action`: `lose-reply` runs it and drops the reply as a
/// broken connection would, `hang` runs it and then never answers, `drop`
/// does not run it and never answers. The last command line is saved in
/// `<dir>/last-<name>`.
fn ssh_with(dir: &Path, config: &Path, name: &str, trigger: &str, action: &str) -> String {
    let script = dir.join(name);
    let last = dir.join(format!("last-{name}"));
    let act = match action {
        "lose-reply" => format!("NEEDS_ME_CONFIG='{}' sh -c \"$last\" > /dev/null; echo 'Connection to h closed by remote host.' >&2; exit 255", config.display()),
        "hang" => format!("NEEDS_ME_CONFIG='{}' sh -c \"$last\" > /dev/null; exec sleep 10", config.display()),
        "drop" => "cat > /dev/null; exec sleep 10".to_owned(),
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

fn homelab(dir: &Path) -> std::path::PathBuf {
    let config = dir.join("needs-me.toml");
    std::fs::write(&config, format!("database = 'data/attention.db'\nsync_dir = '{}'\n", dir.join("sync").display())).unwrap();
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

#[tokio::test]
async fn a_lost_reply_is_resolved_by_id_before_the_mac_reports() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let task = program(&config, &["add"], &serde_json::to_string(&item("Pay bill")).unwrap());
    let client = remote(ssh_with(dir.path(), &config, "ssh-lose", "'edit'", "lose-reply"), &dir.path().join("sync"));
    let body = json!({"expected_updated_at": task["updated_at"], "status": "completed"}).to_string();
    let edited = client.write(&["edit".into(), task["id"].as_str().unwrap().into()], &body).await.unwrap();
    assert_eq!(edited["status"], "completed", "applied, found by its operation id");
    assert_eq!(updated_events(&config, task["id"].as_str().unwrap()), 1);
    assert!(client.unconfirmed.all().unwrap().is_empty(), "nothing left to check");
}

#[tokio::test]
async fn an_unconfirmed_change_is_shown_and_resolved_by_the_next_read() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let task = program(&config, &["add"], &serde_json::to_string(&item("Pay bill")).unwrap());
    let sync = dir.path().join("sync");
    // The change commits, its reply never comes, and the question about it
    // does not get through either.
    let mut cut = remote(ssh_with(dir.path(), &config, "ssh-hang", "needs-me", "hang"), &sync);
    cut.call_timeout = std::time::Duration::from_secs(2);
    let body = json!({"expected_updated_at": task["updated_at"], "status": "completed"}).to_string();
    let error = cut.write(&["edit".into(), task["id"].as_str().unwrap().into()], &body).await.unwrap_err();
    assert!(error.to_string().contains("not confirmed whether the change was made"), "{error}");
    assert_eq!(cut.unconfirmed.all().unwrap().len(), 1);
    // The next read reaches the homelab: the change is shown as made.
    let online = remote(ssh(dir.path(), &config, false), &sync);
    let viewed = online.read(&Read::List { history: true }).await.unwrap();
    assert_eq!(viewed.pending.changes.len(), 1);
    assert_eq!(viewed.pending.changes[0].outcome, "applied", "{:?}", viewed.pending.changes);
    assert!(viewed.pending.changes[0].note.contains("was made"));
    // Shown again on the next read, not asked again.
    let again = online.read(&Read::List { history: true }).await.unwrap();
    assert_eq!(again.pending.changes[0].outcome, "applied");
    assert_eq!(updated_events(&config, task["id"].as_str().unwrap()), 1);
}

#[tokio::test]
async fn a_change_that_never_arrived_is_given_up_and_never_made_later() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let task = program(&config, &["add"], &serde_json::to_string(&item("Pay bill")).unwrap());
    let sync = dir.path().join("sync");
    let mut lost = remote(ssh_with(dir.path(), &config, "ssh-drop", "'edit'", "drop"), &sync);
    lost.call_timeout = std::time::Duration::from_secs(2);
    let body = json!({"expected_updated_at": task["updated_at"], "status": "completed"}).to_string();
    let error = lost.write(&["edit".into(), task["id"].as_str().unwrap().into()], &body).await.unwrap_err();
    assert!(error.to_string().contains("The change was not made"), "{error}");
    assert!(error.to_string().contains("will not be made later"), "{error}");
    // The change arrives late with its operation id: refused, nothing changes.
    let sent = std::fs::read_to_string(dir.path().join("last-ssh-drop")).unwrap();
    let op_id = sent.split("'--op-id' '").nth(1).unwrap().split('\'').next().unwrap().to_owned();
    let late = Command::new(PROGRAM)
        .arg("--config").arg(&config)
        .args(["--envelope", "--op-id", &op_id, "edit", task["id"].as_str().unwrap()])
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped())
        .spawn().unwrap();
    {
        use std::io::Write;
        let mut child = late;
        child.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
        let reply: Value = serde_json::from_slice(&child.wait_with_output().unwrap().stdout).unwrap();
        assert_eq!(reply["status"], "refused");
        assert_eq!(reply["refusal"], "given_up");
    }
    assert_eq!(program(&config, &["list"], "")["items"][0]["status"], "open");
}

#[tokio::test]
async fn an_add_with_an_unknown_outcome_is_kept_with_its_id_and_filed_once() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let sync = dir.path().join("sync");
    // The add commits and its reply is lost; the question finds it applied.
    let found = remote(ssh_with(dir.path(), &config, "ssh-lose-add", "'add'", "lose-reply"), &sync);
    let Added::Filed(task) = found.add(item("Found by id")).await.unwrap() else { panic!("not found") };
    assert_eq!(task.title, "Found by id");
    assert!(std::fs::read_dir(sync.join("pending")).unwrap().next().is_none());
    // The add commits, and neither its reply nor the question gets back:
    // kept with the same id, and the homelab's pass does not file it again.
    let mut cut = remote(ssh_with(dir.path(), &config, "ssh-hang-add", "needs-me", "hang"), &sync);
    cut.call_timeout = std::time::Duration::from_secs(2);
    let Added::Kept(kept, note) = cut.add(item("Kept by id")).await.unwrap() else { panic!("not kept") };
    assert!(note.contains("same id"), "{note}");
    program(&config, &["sync", "apply"], "");
    let titles: Vec<String> = program(&config, &["list"], "")["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(titles.iter().filter(|t| *t == "Kept by id").count(), 1, "{titles:?}");
    assert!(!sync.join("pending").join(kept.file_name().unwrap()).exists());
}

#[test]
fn a_restore_needs_the_copy_named_twice_and_its_dry_run_never_migrates() {
    let dir = tempfile::tempdir().unwrap();
    let config = homelab(dir.path());
    let backup = program(&config, &["sync", "backup"], "");
    let copy = backup["written"].as_str().unwrap();
    let run = |args: &[&str]| Command::new(PROGRAM).arg("--config").arg(&config).args(args).output().unwrap();
    // Without --confirm, and with --confirm naming another file: refused.
    let refused = run(&["restore", "--from", copy]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--confirm"));
    let wrong = run(&["restore", "--from", copy, "--confirm", "/nonexistent.db"]);
    assert!(!wrong.status.success());
    // Named twice: restored.
    let done = run(&["restore", "--from", copy, "--confirm", copy]);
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
