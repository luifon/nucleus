//! ADR-043: the window supervisor runs from the previous generation and
//! rolls back a candidate that cannot run.
//!
//! The previous generation is this crate's real `nucleus` binary; the
//! candidate is a shell script that answers the install's questions
//! (`--version`, `schema-versions`) and then fails as a service: it exits at
//! once, or it hangs. The install runs as `nucleus generations install`
//! against a temporary workspace root, so the supervisor is started by the
//! real detached launcher. Code signing, service restarts and alert channels
//! are off in that root's `nucleus.toml`; nothing touches launchd, the
//! checkout's binary or its databases.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn real_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_nucleus"))
}

fn sha(p: &Path) -> String {
    generations::store::sha256_file(p).unwrap()
}

struct Root {
    _t: tempfile::TempDir,
    root: PathBuf,
}

impl Drop for Root {
    fn drop(&mut self) {
        // A supervisor left by a failed assertion must not outlive the test.
        let _ = Command::new("pkill").arg("-f").arg(format!("supervise --root {}", self.root.display())).status();
    }
}

fn setup(window: &str, timeout: &str, service_body: &str) -> (Root, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(t.path()).unwrap().join("ws");
    std::fs::create_dir_all(root.join("memory")).unwrap();
    std::fs::create_dir_all(root.join("target/release")).unwrap();
    std::fs::write(
        root.join("nucleus.toml"),
        format!(
            "[generations]\ncheck_window = \"{window}\"\ncheck_interval = \"1s\"\ncheck_timeout = \"{timeout}\"\n\
             service_check = []\nalert_channels = []\nverify_signature = false\nrestart_services = false\n"
        ),
    )
    .unwrap();
    // The installed, known-good build: the real binary.
    std::fs::copy(real_bin(), root.join("target/release/nucleus")).unwrap();

    let schemas = Command::new(real_bin()).arg("schema-versions").output().unwrap();
    assert!(schemas.status.success());
    let json = String::from_utf8(schemas.stdout).unwrap();
    let cand = t.path().join("candidate");
    std::fs::write(
        &cand,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'nucleus candidate' ;;\n  schema-versions) echo '{}' ;;\n  *) {service_body} ;;\nesac\n",
            json.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&cand, std::fs::Permissions::from_mode(0o755)).unwrap();
    (Root { _t: t, root }, cand)
}

fn window_status(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join("generations/window.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("status").and_then(|s| s.as_str()).map(|s| s.to_string())
}

/// The command lines of running supervisors for this root.
fn supervisors(root: &Path) -> Vec<String> {
    let out = Command::new("ps").args(["-axo", "command="]).output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains(&format!("generations supervise --root {}", root.display())))
        .map(|l| l.to_string())
        .collect()
}

fn run_case(window: &str, timeout: &str, service_body: &str) {
    let (r, cand) = setup(window, timeout, service_body);
    let root = &r.root;
    let known_good = sha(&root.join("target/release/nucleus"));

    let out = Command::new(real_bin())
        .args(["generations", "install", "--binary"])
        .arg(&cand)
        .arg("--root")
        .arg(root)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "install failed: {stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("the installed binary was kept as generation 1"), "{stdout}");
    assert!(stdout.contains("installed generation 2"), "{stdout}");
    assert!(stdout.contains("check window until"), "{stdout}");
    assert_eq!(sha(&root.join("target/release/nucleus")), sha(&cand), "the candidate is installed");

    // The supervisor runs the previous generation's file.
    let sup_bin = root.join("generations/supervisor/nucleus");
    assert_eq!(sha(&sup_bin), known_good);
    assert_ne!(sha(&sup_bin), sha(&cand));

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut seen = Vec::new();
    loop {
        let status = window_status(root);
        if status.as_deref() == Some("rolled_back") {
            break;
        }
        assert!(Instant::now() < deadline, "no rollback; window status {status:?}; supervisor log:\n{}",
            std::fs::read_to_string(root.join("generations/supervisor.log")).unwrap_or_default());
        seen.extend(supervisors(root));
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(!seen.is_empty(), "no supervisor process was seen");
    for cmd in &seen {
        assert!(cmd.starts_with(&sup_bin.display().to_string()), "the supervisor runs {cmd}, not the previous generation's copy");
    }
    assert_eq!(sha(&root.join("target/release/nucleus")), known_good, "the previous generation is installed again");
    let alerts = std::fs::read_to_string(root.join("generations/alerts.log")).unwrap();
    assert!(alerts.contains(":failed:"), "{alerts}");
    assert!(alerts.contains(":rolled-back"), "{alerts}");

    // The supervisor ends with the window.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !supervisors(root).is_empty() {
        assert!(Instant::now() < deadline, "the supervisor did not exit");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_candidate_that_exits_at_once_is_rolled_back_by_the_previous_generation() {
    run_case("4s", "2s", "exit 1");
}

#[test]
fn a_candidate_that_hangs_is_rolled_back_by_the_previous_generation() {
    run_case("4s", "1s", "sleep 600");
}
