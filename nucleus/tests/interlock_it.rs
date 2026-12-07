//! ADR-049 fix round of S10, H7: the interlock in the binary that a build
//! with every target produces (this test's own build: `cargo test` builds
//! the binary together with the test targets and their dev-dependencies).
//! The binary refuses `[swarm] enabled = true` while takeover is incomplete.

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

}

#[test]
fn retired_settings_are_ignored_with_one_warning_each() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let example = include_str!("../../nucleus.toml.example")
        .replacen("[skill_learner]", "[skill_learner]\nnotify = true", 1);
    std::fs::write(ws.join("nucleus.toml"), format!(
        "{example}\n[approvals]\nenabled = 'obsolete'\n[approvals.dashboard]\nreads = 'device'\n[sandbox]\nenabled = 'obsolete'\n[instance]\ntest = true\n[checked_output]\nenabled = true\n\n[[service]]\nname = 'retired'\n\n[[models.level]]\nname = 'retired'\n\n[agents]\nknowledge_max_chars = 12000\n"
    )).unwrap();
    std::fs::write(ws.join(".env"), format!("NUCLEUS_TIER2_DIR={}\n", ws.join("memory/tier2").display())).unwrap();

    let (code, out) = run(&ws, &["reminders", "list"]);
    assert_eq!(code, 0, "{out}");
    for section in ["approvals", "sandbox", "checked_output", "instance"] {
        let warning = format!("warning: ignoring the removed [{section}] section in nucleus.toml");
        assert_eq!(out.matches(&warning).count(), 1, "{out}");
    }
    for warning in [
        "warning: values in [approvals.dashboard] are no longer read; move dashboard authentication settings to [operator_auth]",
        "warning: ignoring legacy [[service]] entries",
        "warning: ignoring removed [[models.level]] entries",
        "warning: ignoring the removed skill learner WhatsApp notice settings",
        "warning: ignoring the removed agent profile settings",
    ] {
        assert_eq!(out.matches(warning).count(), 1, "{out}");
    }
}

#[test]
fn sessions_cannot_bypass_rollback_confirmation_with_yes() {
    let temp = tempfile::tempdir().unwrap();
    for session in ["whatsapp", "skill-fire", "worker"] {
        let out = Command::new(env!("CARGO_BIN_EXE_nucleus"))
            .args(["rollback", "--yes", "--root"])
            .arg(temp.path())
            .env("NUCLEUS_SESSION", session)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{session}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("operator's own terminal"), "{session}: {out:?}");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }
}
