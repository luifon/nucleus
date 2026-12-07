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

#[test]
fn retired_settings_are_ignored_with_one_warning_each() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let example = include_str!("../../nucleus.toml.example")
        .replacen("[gmail]\n", "[gmail]\ncalendar_default_duration_min = 30\n", 1)
        .replacen("[vault_search]\n", "[vault_search]\ndashboard_reindex_fresh_secs = 30\n", 1);
    std::fs::write(ws.join("nucleus.toml"), format!(
        "{example}\n[approvals]\nenabled = 'obsolete'\n[approvals.dashboard]\nreads = 'device'\n[sandbox]\nenabled = 'obsolete'\n[instance]\ntest = true\n[checked_output]\nenabled = true\n\n[[service]]\nname = 'retired'\n\n[[models.level]]\nname = 'retired'\n\n[agents]\nknowledge_max_chars = 12000\ncodex_bin = 'codex'\n[skill_learner]\nnotify = true\n[reminders]\ndefault_channels = ['whatsapp-dm']\n[work]\n[\"intake\"]\n[swarm]\nenabled = true\n[nodes]\nenabled = true\n[vault_sync]\nenabled = true\n"
    )).unwrap();
    std::fs::write(ws.join(".env"), format!("NUCLEUS_TIER2_DIR={}\n", ws.join("memory/tier2").display())).unwrap();

    let (code, out) = run(&ws, &["needs-you", "list"]);
    assert_eq!(code, 0, "{out}");
    for section in ["approvals", "sandbox", "checked_output", "instance", "work", "intake", "swarm", "nodes", "vault_sync", "skill_learner", "reminders"] {
        let warning = format!("warning: ignoring the removed [{section}] section in nucleus.toml");
        assert_eq!(out.matches(&warning).count(), 1, "{out}");
    }
    for warning in [
        "warning: values in [approvals.dashboard] are no longer read; move dashboard authentication settings to [operator_auth]",
        "warning: ignoring legacy [[service]] entries",
        "warning: ignoring removed [[models.level]] entries",
        "warning: ignoring the removed skill learner settings in [agents]",
        "warning: ignoring the removed [gmail] calendar_default_duration_min",
        "warning: ignoring the removed dashboard search settings in [vault_search]",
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
