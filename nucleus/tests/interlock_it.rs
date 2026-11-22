//! ADR-049 fix round of S10, H7: the interlock in the binary that a build
//! with every target produces (this test's own build: `cargo test` builds
//! the binary together with the test targets and their dev-dependencies).
//! A workspace that is not a test instance refuses `[swarm] enabled = true`;
//! a test instance accepts it.

mod common;

use std::path::Path;
use std::process::Command;

fn run(ws: &Path, args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_nucleus"))
        .args(args)
        .current_dir(ws)
        .env("NUCLEUS_WORKSPACE_ROOT", ws)
        .env("NUCLEUS_USER_NAME", "Test Operator")
        .env("WHATSAPP_ALLOWED_DM_JIDS", "5511999999999")
        .env_remove("NUCLEUS_LAUNCHD_PREFIX")
        .env_remove("NUCLEUS_TIER2_DIR")
        .output()
        .unwrap();
    (out.status.code().unwrap_or(-1), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

fn swarm_on(ws: &Path) -> String {
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let example = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../nucleus.toml.example")).unwrap();
    let toml = example.replacen("[swarm]\nenabled = false", "[swarm]\nenabled = true", 1);
    assert!(toml.contains("[swarm]\nenabled = true"));
    toml
}

#[test]
fn the_binary_refuses_the_swarm_on_a_live_instance() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path().canonicalize().unwrap();
    std::fs::write(ws.join("nucleus.toml"), swarm_on(&ws)).unwrap();
    std::fs::write(ws.join(".env"), format!("NUCLEUS_TIER2_DIR={}\n", ws.join("memory/tier2").display())).unwrap();
    for args in [&["swarm", "status"][..], &["reminders", "list"][..]] {
        let (code, out) = run(&ws, args);
        assert_ne!(code, 0, "{args:?}: {out}");
        assert!(out.contains("swarm-incomplete: this build's takeover half is incomplete"), "{args:?}: {out}");
    }
    // A test instance may enable it.
    let t = tempfile::tempdir().unwrap();
    let tws = t.path().canonicalize().unwrap();
    let toml = swarm_on(&tws);
    std::fs::write(tws.join("nucleus.toml"), common::test_instance(&tws, &toml)).unwrap();
    let (_, out) = run(&tws, &["swarm", "status"]);
    assert!(!out.contains("swarm-incomplete"), "{out}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_scratch_binary_and_its_connector_hook_only_read_the_off_setting() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path().canonicalize().unwrap();
    let config = ws.join("nucleus.toml");
    std::fs::write(&config, "[swarm]\nenabled = false\n").unwrap();
    // A read of this broken database would make the normal transfer gate refuse.
    std::fs::create_dir(ws.join("memory")).unwrap();
    std::fs::write(ws.join("memory/tasks.db"), b"invalid sqlite").unwrap();

    let bin = ws.join("scratch-nucleus");
    let deployed = Path::new(env!("CARGO_BIN_EXE_nucleus"));
    if std::fs::hard_link(deployed, &bin).is_err() {
        std::fs::copy(deployed, &bin).unwrap();
    }
    let hook = format!("cd '{}' && '{}' approvals connector-gate || exit 2", ws.display(), bin.display());
    let installed_hook = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tools/hooks/approvals-hook.sh");
    for (program, args) in [
        (installed_hook.as_os_str(), vec![std::ffi::OsStr::new("tool")]),
        (bin.as_os_str(), vec![std::ffi::OsStr::new("approvals"), std::ffi::OsStr::new("connector-gate")]),
        (std::ffi::OsStr::new("/bin/sh"), vec![std::ffi::OsStr::new("-c"), std::ffi::OsStr::new(&hook)]),
    ] {
        use std::io::Write;
        let mut child = Command::new("strace")
            .args(["-f", "-qq", "-e", "trace=open,openat,openat2"])
            .arg(program).args(args)
            .current_dir(&ws)
            .env("NUCLEUS_WORKSPACE_ROOT", &ws)
            .env("NUCLEUS_APPROVALS_WORKSPACE", &ws)
            .env("NUCLEUS_APPROVALS_BIN", &bin)
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
            .spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let _ = writeln!(stdin, r#"{{"hook_event_name":"PreToolUse","tool_name":"Artifact","session_id":"db818ea2-9fd0-4ecb-941b-0010cda2b7ab"}}"#);
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        let trace = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && out.stdout.is_empty(), "{trace}");
        let app_reads: Vec<_> = trace.lines().filter(|line| {
            line.contains("nucleus.toml") || line.contains(&*ws.to_string_lossy())
                || line.contains("tasks.db") || line.contains(".env")
        }).collect();
        assert_eq!(app_reads.len(), 1, "{trace}");
        assert!(app_reads[0].contains("nucleus.toml"), "{trace}");
    }
}
