use std::path::Path;
use std::process::Command;

fn command(ws: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nucleus"));
    // The retired chat persona key is read from the workspace's `.env` only.
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|k| k.starts_with("NUCLEUS_PERSONA_CHAT")) {
            cmd.env_remove(key);
        }
    }
    cmd.args(args)
        .current_dir(ws)
        .env("NUCLEUS_WORKSPACE_ROOT", ws)
        .env("NUCLEUS_USER_NAME", "Test Operator")
        .env("WHATSAPP_ALLOWED_DM_JIDS", "5511999999999")
        .env_remove("NUCLEUS_LAUNCHD_PREFIX")
        .env_remove("NUCLEUS_TIER2_DIR");
    cmd
}

fn run(ws: &Path, args: &[&str]) -> (i32, String) {
    let out = command(ws, args).output().unwrap();
    (out.status.code().unwrap_or(-1), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn retired_settings_are_ignored_with_one_warning_each() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let example = include_str!("../../nucleus.toml.example")
        .replacen("[vault_search]\n", "[vault_search]\ndashboard_reindex_fresh_secs = 30\n", 1)
        .replacen("[diary]\n", "[diary]\nretain_days = 7\n", 1)
        .replacen("[vault_check]\n", "[vault_check]\ninbox_max_age_days = 14\n", 1);
    std::fs::write(ws.join("nucleus.toml"), format!(
        "{example}\n[approvals]\nenabled = 'obsolete'\n[approvals.dashboard]\nreads = 'device'\n[sandbox]\nenabled = 'obsolete'\n[instance]\ntest = true\n[checked_output]\nenabled = true\n\n[[service]]\nname = 'retired'\n\n[[models.level]]\nname = 'retired'\n\n[agents]\nknowledge_max_chars = 12000\ncodex_bin = 'codex'\n[skill_learner]\nnotify = true\n[reminders]\ndefault_channels = ['whatsapp-dm']\n[work]\n[\"intake\"]\n[swarm]\nenabled = true\n[nodes]\nenabled = true\n[vault_sync]\nenabled = true\n[generations]\ncheck_window = '30m'\ndir = 'generations'\n[install]\nwait_timeout = '5m'\n[news]\nfetch_cron = '0 9 * * *'\nmin_score = 0.35\n[session_search]\nprune_apply = false\n[needs_you]\ndaily = true\ntime = '09:00'\n[needs_you.texts]\nheader = 'Blocked:'\n[operator_auth]\nreads = 'device'\nconfirmation = 'totp,passkey'\nunlock_minutes = 15\ntotp_secret_file = '~/.config/nucleus/operator-totp'\nsecure_cookie = true\npasskey_file = '~/.config/nucleus/operator-passkeys'\npasskey_origin = 'https://dash.example.test'\npasskey_rp_id = 'dash.example.test'\ndevice_days = 30\n[distiller]\ncron = '0 4 * * *'\n"
    )).unwrap();
    std::fs::write(ws.join(".env"), format!("NUCLEUS_TIER2_DIR={}\n", ws.join("memory/tier2").display())).unwrap();

    let (code, out) = run(&ws, &["models", "show"]);
    assert_eq!(code, 0, "{out}");
    for section in ["approvals", "sandbox", "checked_output", "instance", "work", "intake", "swarm", "nodes", "vault_sync", "skill_learner", "reminders", "generations", "install", "news", "session_search", "needs_you", "operator_auth", "distiller"] {
        let warning = format!("warning: ignoring the removed [{section}] section in nucleus.toml");
        assert_eq!(out.matches(&warning).count(), 1, "{out}");
    }
    // ADR-052 ninth round: [approvals.dashboard] gets only the [approvals]
    // section's warning; the advice to move it to [operator_auth] is gone
    // with that section.
    assert!(!out.contains("[approvals.dashboard]"), "{out}");
    for warning in [
        "warning: ignoring legacy [[service]] entries",
        "warning: ignoring removed [[models.level]] entries",
        "warning: ignoring the removed skill learner settings in [agents]",
        "warning: ignoring the removed dashboard search settings in [vault_search]",
        "warning: ignoring the removed agent profile settings",
        "warning: ignoring the removed retain_days of [diary] in nucleus.toml",
        "warning: ignoring the removed inbox_max_age_days of [vault_check] in nucleus.toml",
    ] {
        assert_eq!(out.matches(warning).count(), 1, "{out}");
    }
}

/// ADR-052 round 14: a file that still has the inbox sweep's full `[gmail]`
/// section, with the keys removed in earlier rounds, loads with exactly one
/// warning line for it, and the command otherwise runs as it does without
/// the section.
#[test]
fn the_removed_gmail_section_is_ignored_with_one_warning() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    std::fs::write(ws.join(".env"), format!("NUCLEUS_TIER2_DIR={}\n", ws.join("memory/tier2").display())).unwrap();
    let example = include_str!("../../nucleus.toml.example");
    std::fs::write(ws.join("nucleus.toml"), example).unwrap();
    let (code, without) = run(&ws, &["models", "show"]);
    assert_eq!(code, 0, "{without}");
    assert!(!without.contains("[gmail]"), "{without}");

    std::fs::write(ws.join("nucleus.toml"), format!(
        "{example}\n[gmail]\nmetabolism_cron = \"0 5 * * *\"\nkilllist_auto_promote_threshold = 3\ncalendar_default_duration_min = 30\nclassifier_model = 'retired'\n"
    )).unwrap();
    let (code, out) = run(&ws, &["models", "show"]);
    assert_eq!(code, 0, "{out}");
    let warning = "warning: ignoring the removed [gmail] section in nucleus.toml\n";
    assert_eq!(out.matches(warning).count(), 1, "{out}");
    assert_eq!(out.matches("[gmail]").count(), 1, "one line names the section: {out}");
    assert_eq!(out.replacen(warning, "", 1), without);
}

/// ADR-052 seventh round: the dashboard chat persona key (and its scoped
/// form) left in `.env` loads with exactly one warning, and the command
/// otherwise runs as it does without the key.
#[test]
fn the_retired_chat_persona_key_is_ignored_with_one_warning() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    std::fs::write(ws.join("nucleus.toml"), include_str!("../../nucleus.toml.example")).unwrap();
    let tier2 = format!("NUCLEUS_TIER2_DIR={}\n", ws.join("memory/tier2").display());
    std::fs::write(ws.join(".env"), &tier2).unwrap();
    let (code, without) = run(&ws, &["models", "show"]);
    assert_eq!(code, 0, "{without}");

    let warning = "warning: ignoring the removed dashboard chat persona setting";
    for (env, keys) in [
        ("NUCLEUS_PERSONA_CHAT=example\n", "NUCLEUS_PERSONA_CHAT"),
        ("NUCLEUS_PERSONA_CHAT=example\nNUCLEUS_PERSONA_CHAT_DM=example\n", "NUCLEUS_PERSONA_CHAT, NUCLEUS_PERSONA_CHAT_DM"),
        ("NUCLEUS_PERSONA_CHAT_DM=example\n", "NUCLEUS_PERSONA_CHAT_DM"),
    ] {
        std::fs::write(ws.join(".env"), format!("{tier2}{env}")).unwrap();
        let (code, out) = run(&ws, &["models", "show"]);
        assert_eq!(code, 0, "{out}");
        assert_eq!(out.matches("warning:").count(), 1, "{out}");
        let line = format!("{warning} {keys} in .env\n");
        assert_eq!(out.matches(&line).count(), 1, "{out}");
        assert_eq!(out.replacen(&line, "", 1), without, "{out}");
    }

    // Keys the old persona resolver never read: no warning.
    for env in ["NUCLEUS_PERSONA_CHAT_dm=example\n", "NUCLEUS_PERSONA_CHAT_=example\n", "NUCLEUS_PERSONA_CHATX=example\n"] {
        std::fs::write(ws.join(".env"), format!("{tier2}{env}")).unwrap();
        let (code, out) = run(&ws, &["models", "show"]);
        assert_eq!(code, 0, "{out}");
        assert_eq!(out, without, "{env}");
    }

    // A closed stderr: the warning cannot be written, and the load goes on.
    std::fs::write(ws.join(".env"), format!("{tier2}NUCLEUS_PERSONA_CHAT=example\n")).unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = command(&ws, &["models", "show"]).stderr(writer).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), without, "{out:?}");

    // The retired [models] settings warn while nucleus.toml is read; with a
    // closed stderr the load goes on the same way.
    std::fs::write(ws.join(".env"), &tier2).unwrap();
    let example = include_str!("../../nucleus.toml.example");
    let provider = "[[models.provider]]\nname = \"anthropic\"\n";
    assert_eq!(example.matches(provider).count(), 1);
    let retired = format!(
        "{}\n[[models.level]]\nname = 'retired'\n",
        example.replacen(provider, &format!("{provider}model_list = ['retired']\n"), 1)
    );
    std::fs::write(ws.join("nucleus.toml"), &retired).unwrap();
    let (code, out) = run(&ws, &["models", "show"]);
    assert_eq!(code, 0, "{out}");
    let levels = "warning: ignoring removed [[models.level]] entries in nucleus.toml\n";
    let model_list = "warning: ignoring the removed model_list of [[models.provider]] in nucleus.toml\n";
    assert_eq!(out.matches("warning:").count(), 2, "{out}");
    assert_eq!(out.matches(levels).count(), 1, "{out}");
    assert_eq!(out.matches(model_list).count(), 1, "{out}");
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = command(&ws, &["models", "show"]).stderr(writer).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), without, "{out:?}");
}

/// The example settings, and the same with only the sections the binary
/// still reads, load without a single warning: each warning above goes
/// away once its section or key is removed.
#[test]
fn the_example_settings_load_without_warnings() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    std::fs::write(ws.join("nucleus.toml"), include_str!("../../nucleus.toml.example")).unwrap();
    std::fs::write(ws.join(".env"), format!("NUCLEUS_TIER2_DIR={}\n", ws.join("memory/tier2").display())).unwrap();
    let (code, out) = run(&ws, &["models", "show"]);
    assert_eq!(code, 0, "{out}");
    assert!(!out.contains("warning:"), "{out}");
}

/// ADR-052 ninth round: a `nucleus.toml` whose only retired section is a
/// full old `[operator_auth]` table (with `reads = "device"`) loads with
/// exactly one warning line, and the command otherwise runs as without it.
#[test]
fn a_retired_operator_auth_section_loads_with_one_warning() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    std::fs::write(ws.join(".env"), format!("NUCLEUS_TIER2_DIR={}\n", ws.join("memory/tier2").display())).unwrap();
    let example = include_str!("../../nucleus.toml.example");
    std::fs::write(ws.join("nucleus.toml"), example).unwrap();
    let (code, without) = run(&ws, &["models", "show"]);
    assert_eq!(code, 0, "{without}");
    std::fs::write(ws.join("nucleus.toml"), format!(
        "{example}\n[operator_auth]\nreads = 'device'\nconfirmation = 'totp,passkey'\nunlock_minutes = 15\ntotp_secret_file = '~/.config/nucleus/operator-totp'\nsecure_cookie = true\npasskey_file = '~/.config/nucleus/operator-passkeys'\npasskey_origin = 'https://dash.example.test'\npasskey_rp_id = 'dash.example.test'\ndevice_days = 30\n"
    )).unwrap();
    let (code, out) = run(&ws, &["models", "show"]);
    assert_eq!(code, 0, "{out}");
    let line = "warning: ignoring the removed [operator_auth] section in nucleus.toml\n";
    assert_eq!(out.matches("warning:").count(), 1, "{out}");
    assert_eq!(out.matches(line).count(), 1, "{out}");
    assert_eq!(out.replacen(line, "", 1), without, "{out}");
}

/// ADR-052 sixth round: the update generations commands are gone; the
/// binary answers them as unknown commands and writes nothing.
#[test]
fn the_generations_commands_are_removed() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    for cmd in ["generations", "rollback", "self-test", "schema-versions"] {
        let (code, out) = run(&ws, &[cmd, "--help"]);
        assert_ne!(code, 0, "{cmd}: {out}");
        assert!(out.contains(&format!("unknown command: {cmd}")), "{cmd}: {out}");
    }
    assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 0);
}

/// ADR-052 ninth round: the operator authentication command is gone; the
/// binary answers it as an unknown command and writes nothing.
#[test]
fn the_operator_auth_command_is_removed() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    for sub in ["totp-setup", "totp-unlock", "lock-devices", "passkey-enroll", "passkey-list", "passkey-remove", "--help"] {
        let (code, out) = run(&ws, &["operator-auth", sub]);
        assert_ne!(code, 0, "{sub}: {out}");
        assert!(out.contains("unknown command: operator-auth"), "{sub}: {out}");
    }
    let (_, help) = run(&ws, &["--help"]);
    assert!(!help.contains("operator-auth"), "{help}");
    assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 0);
}

/// ADR-052 eighth round: the Blocked list command is gone; the binary
/// answers it as an unknown command and writes nothing.
#[test]
fn the_needs_you_command_is_removed() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    for sub in ["list", "preview", "tick", "--help"] {
        let (code, out) = run(&ws, &["needs-you", sub]);
        assert_ne!(code, 0, "{sub}: {out}");
        assert!(out.contains("unknown command: needs-you"), "{sub}: {out}");
    }
    assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 0);
}

/// ADR-052 fourteenth round, second part: a provider that still states
/// `usage_guard` loads with exactly one warning line, the table is not
/// refused, and the fallback model is still given; the command otherwise
/// runs as without the key.
#[test]
fn a_removed_usage_guard_loads_with_one_warning() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    std::fs::write(ws.join(".env"), format!("NUCLEUS_TIER2_DIR={}\n", ws.join("memory/tier2").display())).unwrap();
    let example = include_str!("../../nucleus.toml.example");
    std::fs::write(ws.join("nucleus.toml"), example).unwrap();
    let (code, without) = run(&ws, &["models", "fallback"]);
    assert_eq!(code, 0, "{without}");
    assert!(without.contains("\"fallback\":\"claude-opus-4-8\""), "{without}");
    let provider = "[[models.provider]]\nname = \"anthropic\"\n";
    assert_eq!(example.matches(provider).count(), 1);
    for value in ["true", "false"] {
        std::fs::write(ws.join("nucleus.toml"), example.replacen(provider, &format!("{provider}usage_guard = {value}\n"), 1)).unwrap();
        let (code, out) = run(&ws, &["models", "fallback"]);
        assert_eq!(code, 0, "{out}");
        let line = "warning: ignoring the removed usage_guard of [[models.provider]] in nucleus.toml\n";
        assert_eq!(out.matches("warning:").count(), 1, "{out}");
        assert_eq!(out.matches(line).count(), 1, "{out}");
        assert_eq!(out.replacen(line, "", 1), without, "{out}");
    }
}

/// ADR-052 fourteenth round, second part: a `nucleus.toml` that still has
/// the `[usage]` section with its subtables, and a provider with
/// `usage_guard = true`, loads with exactly one warning line for each; the
/// fallback model is still given and the command otherwise runs as without
/// them.
#[test]
fn a_removed_usage_section_loads_with_one_warning() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    std::fs::write(ws.join(".env"), format!("NUCLEUS_TIER2_DIR={}\n", ws.join("memory/tier2").display())).unwrap();
    let example = include_str!("../../nucleus.toml.example");
    assert!(!example.contains("[usage"), "the example has no [usage] section");
    std::fs::write(ws.join("nucleus.toml"), example).unwrap();
    let (code, without) = run(&ws, &["models", "fallback"]);
    assert_eq!(code, 0, "{without}");
    let provider = "[[models.provider]]\nname = \"anthropic\"\n";
    let usage = "\n[usage]\nclaude_projects_dir = '~/.claude/projects'\ncodex_sessions_dir = '~/.codex/sessions'\n\
                 [usage.prices.'some-model']\ninput = 3.0\noutput = 15.0\ncache_read = 0.3\ncache_write_5m = 3.75\ncache_write_1h = 6.0\n\
                 [usage.guard]\nmax_reading_age_minutes = 60\nprobe_interval_minutes = 15\n\
                 [[usage.guard.point]]\nhours_left = 168\nshare = 30\n[[usage.guard.point]]\nhours_left = 0\nshare = 100\n";
    std::fs::write(
        ws.join("nucleus.toml"),
        format!("{}{usage}", example.replacen(provider, &format!("{provider}usage_guard = true\n"), 1)),
    )
    .unwrap();
    let section = "warning: ignoring the removed [usage] section in nucleus.toml\n";
    let guard = "warning: ignoring the removed usage_guard of [[models.provider]] in nucleus.toml\n";
    // `models show` loads the whole settings: one warning for each.
    let (code, out) = run(&ws, &["models", "show"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.matches("warning:").count(), 2, "{out}");
    assert_eq!(out.matches(section).count(), 1, "{out}");
    assert_eq!(out.matches(guard).count(), 1, "{out}");
    // `models fallback` (what the WhatsApp bot reads) reads only [models]:
    // the guard's one warning, and the fallback model as without them.
    let (code, out) = run(&ws, &["models", "fallback"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.matches("warning:").count(), 1, "{out}");
    assert_eq!(out.matches(guard).count(), 1, "{out}");
    assert_eq!(out.replacen(guard, "", 1), without, "{out}");
    assert!(out.contains("\"fallback\":\"claude-opus-4-8\""), "{out}");
}

/// ADR-052 fourteenth round, second part: `nucleus usage` is gone, the
/// status line command `usage limit-reading` included; the binary answers
/// each as an unknown command, writes nothing and does not list it.
#[test]
fn the_usage_command_is_removed() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().canonicalize().unwrap();
    for args in [
        &["usage", "refresh"][..],
        &["usage", "report", "--days", "30"],
        &["usage", "limits"],
        &["usage", "limit-reading", "--workspace", "/nonexistent"],
        &["usage", "--help"],
    ] {
        let (code, out) = run(&ws, args);
        assert_ne!(code, 0, "{args:?}: {out}");
        assert!(out.contains("unknown command: usage"), "{args:?}: {out}");
    }
    let (code, help) = run(&ws, &["--help"]);
    assert_eq!(code, 0, "{help}");
    assert!(!help.contains("usage <sub>"), "{help}");
    assert!(!help.contains("token and cost"), "{help}");
    assert_eq!(std::fs::read_dir(&ws).unwrap().count(), 0);
}
