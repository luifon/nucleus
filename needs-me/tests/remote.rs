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

    // The homelab publishes its copy; Syncthing carries it to the Mac.
    program(&config, &["sync", "snapshot"], "");
    std::fs::create_dir_all(mac_sync.join("snapshot")).unwrap();
    std::fs::copy(homelab_sync.join("snapshot/attention.db"), mac_sync.join("snapshot/attention.db")).unwrap();

    // Offline: the read comes from the copy, an add is kept, an edit refused.
    let viewed = offline.read(&Read::List { history: true }).await.unwrap();
    assert_eq!(viewed.origin.source, "snapshot");
    let Added::Kept(kept, _) = offline.add(item("Offline task")).await.unwrap() else { panic!("not kept") };
    let refused = offline
        .write(&["edit".into(), task.id.clone()], &json!({"expected_updated_at": "x", "status": "open"}).to_string())
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("The change was not made"));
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
