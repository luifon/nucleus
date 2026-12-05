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

#[test]
fn retired_settings_are_ignored_with_one_warning_each() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let example = include_str!("../../nucleus.toml.example");
    std::fs::write(ws.join("nucleus.toml"), format!(
        "{example}\n[approvals]\nenabled = 'obsolete'\n[sandbox]\nenabled = 'obsolete'\n"
    )).unwrap();
    std::fs::write(ws.join(".env"), format!("NUCLEUS_TIER2_DIR={}\n", ws.join("memory/tier2").display())).unwrap();

    let (code, out) = run(&ws, &["reminders", "list"]);
    assert_eq!(code, 0, "{out}");
    for section in ["approvals", "sandbox"] {
        let warning = format!("warning: ignoring the removed [{section}] section in nucleus.toml");
        assert_eq!(out.matches(&warning).count(), 1, "{out}");
    }
}
