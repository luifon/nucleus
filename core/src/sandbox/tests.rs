use super::collect::{self, Kind, Source};
use super::doctor::{self, Status, System};
use super::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// A synthetic machine: home, workspace and vault under one scratch folder.
struct Fixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    ws: PathBuf,
    vault: PathBuf,
    tier2: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home/op");
    let ws = home.join("nucleus");
    let vault = home.join("Vault");
    let tier2 = home.join(".claude/projects/-ws/memory");
    for d in [&ws, &vault, &tier2] {
        std::fs::create_dir_all(d).unwrap();
    }
    Fixture { _dir: dir, home, ws, vault, tier2 }
}

fn paths(f: &Fixture) -> Paths {
    Paths::new(
        f.home.clone(),
        f.ws.clone(),
        Some(f.vault.clone()),
        Some(f.tier2.clone()),
        f.home.join(".local/state/nucleus/delete-guard"),
    )
    .unwrap()
}

fn sandbox(f: &Fixture, cfg: SandboxConfig) -> Sandbox {
    Sandbox::new(cfg, paths(f)).unwrap()
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

#[test]
fn each_profile_gets_its_own_allow_list() {
    let f = fixture();
    let mut cfg = SandboxConfig::default();
    cfg.npm_prefix = "~/.npm-global".into();
    cfg.extra_write.interactive = vec!["~/nucleus-wt-target".into()];
    cfg.extra_write.code = vec!["~/.cache/code-only".into()];
    let sb = sandbox(&f, cfg);
    let nucleus_state = [s(&f.ws.join("memory")), s(&f.ws.join(".nucleus")), s(&f.vault), s(&f.tier2)];

    let i = sb.lists(WriteProfile::Interactive).allow_write;
    for e in nucleus_state.iter() {
        assert!(i.contains(e), "{e} in {i:?}");
    }
    let npm = [s(&f.home.join(".npm-global/lib/node_modules")), s(&f.home.join(".npm-global/bin")), s(&f.home.join(".npm-global/share/man"))];
    for e in ["~/.cargo", "~/.rustup", "~/.npm", "~/nucleus-wt-target"].iter().map(|e| e.to_string()).chain(npm.iter().cloned()) {
        assert!(i.contains(&e), "{e} in {i:?}");
    }

    // Review M7: the explicit list of the private tree, not all of it.
    let a = sb.lists(WriteProfile::Agentic).allow_write;
    // Review C10R-2: the private tree's .git is not writable by sessions.
    let agentic = [s(&f.ws.join("memory")), s(&f.ws.join(".nucleus/agents")), s(&f.vault), s(&f.tier2)];
    assert_eq!(a, agentic.to_vec(), "agentic: the explicit Nucleus state list only");

    let c = sb.lists(WriteProfile::Code).allow_write;
    assert!(c.contains(&"~/.cargo".to_string()) && c.contains(&"~/.cache/code-only".to_string()), "{c:?}");
    for e in nucleus_state.iter() {
        assert!(!c.contains(e), "code must not write {e}");
    }
    for e in &npm {
        assert!(!c.contains(e), "code installs no global package: {e}");
    }

    assert!(sb.lists(WriteProfile::Utility).allow_write.is_empty());
    assert!(sb.lists(WriteProfile::NoBash).allow_write.is_empty());
}

#[test]
fn every_profile_denies_the_guard_approval_and_settings_files() {
    let f = fixture();
    let sb = sandbox(&f, SandboxConfig { extra_deny: vec!["/srv/keep".into()], ..Default::default() });
    let required = [
        s(&f.home.join(".claude/settings.json")),
        s(&f.home.join(".claude/settings.local.json")),
        s(&f.ws.join(".claude/settings.json")),
        s(&f.ws.join(".claude/settings.local.json")),
        s(&f.home.join(".config/nucleus")),
        s(&f.home.join(".local/state/nucleus/delete-guard")),
        s(&f.home.join(".local/share/nucleus/hooks")),
        s(&f.ws.join("memory/approvals.db")),
        s(&f.ws.join("memory/approvals.db-wal")),
        s(&f.ws.join("memory/authorization-epoch.json")),
        s(&f.ws.join("nucleus.toml")),
        s(&f.ws.join(".env")),
        "/srv/keep".to_string(),
    ];
    for p in WriteProfile::ALL {
        let d = sb.lists(p).deny_write;
        for e in &required {
            assert!(d.contains(e), "{}: {e} in {d:?}", p.as_str());
        }
    }
}

#[test]
fn git_hooks_and_config_of_writable_repositories_are_denied() {
    let f = fixture();
    std::fs::create_dir_all(f.ws.join(".git")).unwrap();
    std::fs::create_dir_all(f.ws.join(".nucleus/.git")).unwrap();
    let d = sandbox(&f, SandboxConfig::default()).lists(WriteProfile::Agentic).deny_write;
    // Review C10R-2: the whole .git of the private tree.
    for e in [f.ws.join(".git/hooks"), f.ws.join(".git/config"), f.ws.join(".nucleus/.git")] {
        assert!(d.contains(&s(&e)), "{} in {d:?}", e.display());
    }
    assert!(!d.iter().any(|e| e.starts_with(&s(&f.vault))), "the vault has no .git here: {d:?}");
}

#[test]
fn nucleus_sessions_stay_off_until_the_switch_is_on() {
    let f = fixture();
    let off = sandbox(&f, SandboxConfig::default());
    for p in [WriteProfile::Utility, WriteProfile::Agentic, WriteProfile::Code, WriteProfile::NoBash] {
        assert_eq!(off.settings_json(p), OFF_SETTINGS, "{}", p.as_str());
    }
    // The interactive profile is installed on its own; the switch is for bots.
    let i = off.settings_value(WriteProfile::Interactive);
    assert_eq!(i["sandbox"]["enabled"], true);
    assert_eq!(i["sandbox"]["allowUnsandboxedCommands"], true, "trial week: the retry stays");
    assert_eq!(i["sandbox"]["failIfUnavailable"], true);

    let on = sandbox(&f, SandboxConfig { enabled: true, ..Default::default() });
    let a = on.settings_value(WriteProfile::Agentic);
    assert_eq!(a["sandbox"]["enabled"], true);
    assert_eq!(a["sandbox"]["allowUnsandboxedCommands"], false);
    assert_eq!(a["sandbox"]["failIfUnavailable"], true);
    let allow: Vec<String> = serde_json::from_value(a["sandbox"]["filesystem"]["allowWrite"].clone()).unwrap();
    assert_eq!(allow, on.lists(WriteProfile::Agentic).allow_write);
}

#[test]
fn write_sandbox_can_be_limited_to_nucleus_sessions() {
    let f = fixture();
    let sb = sandbox(&f, toml::from_str("enabled = true\ninteractive_enabled = false\nuser_fallback = false").unwrap());
    assert_eq!(sb.settings_value(WriteProfile::Interactive)["sandbox"]["enabled"], false);
    assert!(sb.user_fallback_value().is_none());
    for profile in [WriteProfile::Utility, WriteProfile::Agentic, WriteProfile::Code, WriteProfile::NoBash] {
        assert_eq!(sb.settings_value(profile)["sandbox"]["enabled"], true);
    }
}

#[test]
fn without_a_configuration_every_profile_is_off() {
    let sb = Sandbox::default();
    for p in WriteProfile::ALL {
        assert_eq!(sb.settings_json(p), OFF_SETTINGS);
        assert_eq!(sb.lists(p), WriteLists::default());
    }
}

#[test]
fn configured_entries_are_checked() {
    let f = fixture();
    let bad = |e: &str| {
        let mut cfg = SandboxConfig::default();
        cfg.extra_write.agentic = vec![e.to_string()];
        Sandbox::new(cfg, paths(&f)).err().map(|e| format!("{e:#}"))
    };
    assert!(bad("relative/dir").unwrap().contains("absolute"), "relative entries resolve under ~/.claude");
    assert!(bad("~/").unwrap().contains("home"));
    assert!(bad("~").unwrap().contains("absolute"));
    assert!(bad("/").unwrap().contains("home"));
    assert!(bad(&s(f.home.parent().unwrap())).unwrap().contains("home"), "a folder above home");
    assert!(bad("~/src/*/target").unwrap().contains("wildcard"));
    assert!(bad("~/a/../b").unwrap().contains(".."));
    assert!(bad("~/build/**").is_none());
    assert!(bad("/opt/x").is_none());
    let mut cfg = SandboxConfig::default();
    cfg.extra_deny = vec!["notes".into()];
    assert!(Sandbox::new(cfg, paths(&f)).is_err());
    let mut cfg = SandboxConfig::default();
    cfg.toolchain_write = vec!["~".into()];
    assert!(Sandbox::new(cfg, paths(&f)).is_err());
}

#[test]
fn defaults_name_no_machine_path() {
    let cfg = SandboxConfig::default();
    assert!(!cfg.enabled, "off by default");
    for e in &cfg.toolchain_write {
        assert!(e.starts_with("~/"), "{e}");
    }
}

#[test]
fn unknown_keys_in_the_table_are_refused() {
    assert!(toml::from_str::<SandboxConfig>("enable = true").is_err());
    assert!(toml::from_str::<SandboxConfig>("[extra_write]\ninteractiv = []").is_err());
    let c: SandboxConfig = toml::from_str("enabled = true\n[extra_write]\ncode = [\"~/.cache/x\"]").unwrap();
    assert!(c.enabled);
    assert_eq!(c.extra_write.code, vec!["~/.cache/x".to_string()]);
    assert!(c.fail_if_unavailable, "unset keys keep their defaults");
}

#[test]
fn the_workspace_file_is_read_for_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().canonicalize().unwrap();
    std::fs::write(
        ws.join("nucleus.toml"),
        "[obsidian]\nvault_path = \"~/SomeVault\"\n\n[sandbox]\nenabled = true\n[sandbox.extra_write]\nagentic = [\"/srv/notes\"]\n",
    )
    .unwrap();
    let sb = Sandbox::load_for_workspace(&ws).unwrap();
    let p = sb.paths.as_ref().unwrap();
    assert_eq!(p.vault.as_deref(), Some(p.home.join("SomeVault").as_path()));
    assert!(sb.config.enabled);
    assert!(sb.lists(WriteProfile::Agentic).allow_write.contains(&"/srv/notes".to_string()));
    // No file: defaults (off).
    let empty = tempfile::tempdir().unwrap();
    let sb = Sandbox::load_for_workspace(empty.path()).unwrap();
    assert!(!sb.config.enabled);
}

// ── spawn arguments ────────────────────────────────────────────────────────

fn ctx_claude(sb: Sandbox) -> crate::config::ClaudeConfig {
    crate::config::ClaudeConfig {
        binary: "claude".into(),
        permission_mode: "auto".into(),
        disallowed_tools: vec![],
        sandbox: std::sync::Arc::new(sb),
    }
}

fn settings_arg(args: &[String]) -> Option<serde_json::Value> {
    args.windows(2).find(|w| w[0] == "--settings").map(|w| serde_json::from_str(&w[1]).unwrap())
}

/// The `--settings` value without the keys ADR-049 C4 adds (`statusLine`,
/// `hooks`, `permissions`, `session_settings`) to a session that cannot
/// write the program.
fn sandbox_part(mut v: serde_json::Value) -> serde_json::Value {
    let o = v.as_object_mut().unwrap();
    for k in ["statusLine", "hooks", "permissions"] {
        o.remove(k);
    }
    v
}

/// C4 fix round (C4-3, C4-4): per session kind, the program a session's
/// status line and hook run is outside every folder that kind can write
/// with a shell command, when the program is the workspace's installed
/// binary (`<ws>/target/release/nucleus`) or a generation's copy; with the
/// sandbox switch off, the bot kinds are not protected, so they get no
/// status line and no hook.
#[test]
fn the_program_path_is_not_writable_by_any_session_kind_that_gets_it() {
    use crate::session_profile::{ProfileContext, SessionProfile, interactive_pool};
    use crate::session_settings::protected;
    let f = fixture();
    for d in ["target/release", "generations/gen-000001", "memory", "tools"] {
        std::fs::create_dir_all(f.ws.join(d)).unwrap();
    }
    let programs = [f.ws.join("target/release/nucleus"), f.ws.join("generations/gen-000001/nucleus")];
    let clone = f.home.join("clones/acme__widget/run-1-item-1");
    std::fs::create_dir_all(&clone).unwrap();
    for enabled in [true, false] {
        let claude = ctx_claude(sandbox(&f, SandboxConfig { enabled, ..Default::default() }));
        let ctx = ProfileContext { workspace_root: &f.ws, claude: &claude, tmux_session: "nucleus-test", agent_label: "test" };
        let kinds: Vec<(&str, SessionProfile, WriteProfile, bool)> = vec![
            ("utility (scoring, distiller)", SessionProfile::one_shot_utility(&ctx), WriteProfile::Utility, false),
            ("agentic (fires, chat, workers)", SessionProfile::one_shot_agentic(&ctx), WriteProfile::Agentic, false),
            ("mcp", SessionProfile::one_shot_mcp(&ctx, vec!["mcp__x__y".into()]), WriteProfile::Agentic, false),
            ("no tools (interpreters)", SessionProfile::one_shot_no_tools(&ctx), WriteProfile::NoBash, true),
            ("code task in the workspace", SessionProfile::one_shot_agentic(&ctx).sandbox_profile(WriteProfile::Code), WriteProfile::Code, false),
        ];
        for (name, profile, want, no_tools) in kinds {
            let v = claude.sandbox.settings_value(want);
            for program in &programs {
                let ok = protected(Some(&v), program, &f.ws, no_tools);
                let on = v.pointer("/sandbox/enabled").and_then(|e| e.as_bool()) == Some(true);
                if on || no_tools {
                    assert!(ok, "{name}, switch {enabled}: {} writable", program.display());
                } else {
                    assert!(!ok, "{name}, switch {enabled}: unsandboxed but called protected");
                }
                // A pipeline session in a clone: the same profiles.
                if on {
                    assert!(protected(Some(&v), program, &clone, no_tools), "{name} in a clone");
                }
            }
            // Review C4-12: a program inside the session's working folder is
            // writable by it (the working folder is writable): not protected.
            // The first assertion shows the program is outside the profile's
            // writable and denied folders, so only the working-folder clause
            // decides the second.
            if v.pointer("/sandbox/enabled").and_then(|e| e.as_bool()) == Some(true) && !no_tools {
                let folder = f.home.join("work-folder");
                let inside = folder.join("nucleus");
                assert!(protected(Some(&v), &inside, &f.ws, false), "{name}: the folder is not otherwise writable");
                assert!(!protected(Some(&v), &inside, &folder, false), "{name}: the program in the working folder");
            }
            let _ = profile;
        }
        let (pool, _) = interactive_pool(&ctx, "persona".into(), std::time::Duration::from_secs(60));
        let v = claude.sandbox.settings_value(pool.sandbox.as_ref().unwrap().profile);
        assert_eq!(protected(Some(&v), &programs[0], &f.ws, false), enabled, "the chat pool");
    }
}

#[test]
fn every_session_profile_passes_its_sandbox_settings() {
    use crate::session_profile::{ProfileContext, SessionProfile, interactive_pool};
    let f = fixture();
    let claude = ctx_claude(sandbox(&f, SandboxConfig { enabled: true, ..Default::default() }));
    let ctx = ProfileContext { workspace_root: &f.ws, claude: &claude, tmux_session: "nucleus-test", agent_label: "test" };
    let expect = |profile: SessionProfile, want: WriteProfile| {
        let args = crate::claude_session::build_claude_args("sid", false, profile.spawn_options(), None);
        let v = settings_arg(&args).unwrap_or_else(|| panic!("no --settings in {args:?}"));
        assert_eq!(sandbox_part(v), claude.sandbox.settings_value(want), "{}", want.as_str());
    };
    expect(SessionProfile::one_shot_utility(&ctx), WriteProfile::Utility);
    expect(SessionProfile::one_shot_agentic(&ctx), WriteProfile::Agentic);
    expect(SessionProfile::one_shot_mcp(&ctx, vec!["mcp__x__y".into()]), WriteProfile::Agentic);
    expect(SessionProfile::one_shot_no_tools(&ctx), WriteProfile::NoBash);
    expect(SessionProfile::one_shot_agentic(&ctx).sandbox_profile(WriteProfile::Code), WriteProfile::Code);
    let (pool, _) = interactive_pool(&ctx, "persona".into(), std::time::Duration::from_secs(60));
    assert_eq!(pool.sandbox.as_ref().map(|s| s.profile), Some(WriteProfile::Agentic));
}

#[test]
fn with_the_switch_off_sessions_are_started_with_the_sandbox_off() {
    use crate::session_profile::{ProfileContext, SessionProfile};
    let f = fixture();
    let claude = ctx_claude(sandbox(&f, SandboxConfig::default()));
    let ctx = ProfileContext { workspace_root: &f.ws, claude: &claude, tmux_session: "nucleus-test", agent_label: "test" };
    let p = SessionProfile::one_shot_agentic(&ctx);
    let args = crate::claude_session::build_claude_args("sid", false, p.spawn_options(), None);
    // Switch off: the sandbox settings alone (the session could write the
    // program, so no status line and no hook, C4 fix round).
    let i = args.iter().position(|a| a == "--settings").unwrap();
    assert_eq!(args[i + 1], OFF_SETTINGS);
    // A literal SpawnOptions without a sandbox and with tools passes no
    // --settings.
    let mut opts = p.spawn_options().clone();
    opts.sandbox = None;
    let args = crate::claude_session::build_claude_args("sid", false, &opts, None);
    assert!(!args.iter().any(|a| a == "--settings"), "{args:?}");
}

#[test]
fn worker_profiles_map_to_write_profiles() {
    use crate::tasks::WorkerProfile;
    assert_eq!(WorkerProfile::Agentic.write_profile(), WriteProfile::Agentic);
    assert_eq!(WorkerProfile::ReadOnly.write_profile(), WriteProfile::NoBash);
    assert_eq!(WorkerProfile::Code.write_profile(), WriteProfile::Code);
}

// ── collect ────────────────────────────────────────────────────────────────

#[test]
fn violation_lines_are_parsed() {
    let (k, op, t) = collect::parse_block_line("touch(4242) deny(1) file-write-create /Users/u/sandbox probe").unwrap();
    assert_eq!((k, op.as_str(), t.as_str()), (Kind::Write, "file-write-create", "/Users/u/sandbox probe"));
    let (k, _, t) = collect::parse_block_line("cargo(9) deny(1) file-write-unlink /h/.cargo/x.lock").unwrap();
    assert_eq!((k, t.as_str()), (Kind::Write, "/h/.cargo/x.lock"));
    let (k, op, t) = collect::parse_block_line("deny network-outbound example.com:443 (not in allowedDomains)").unwrap();
    assert_eq!((k, op.as_str(), t.as_str()), (Kind::Network, "network-outbound", "example.com:443"));
    let (k, _, t) = collect::parse_block_line("tmux(5) deny(1) network-outbound /private/tmp/tmux-501/default").unwrap();
    assert_eq!((k, t.as_str()), (Kind::Network, "/private/tmp/tmux-501/default"));
    let (k, _, _) = collect::parse_block_line("cat(1) deny(1) file-read-data /h/.ssh/id").unwrap();
    assert_eq!(k, Kind::Other);
    assert!(collect::parse_block_line("random output").is_none());

    let text = "out\n<sandbox_violations>\na(1) deny(1) file-write-create /x\n</sandbox_violations>\nmore\n<sandbox_violations>\nb(2) deny(1) file-write-data /y\n</sandbox_violations>";
    assert_eq!(collect::block_lines(text), vec!["a(1) deny(1) file-write-create /x", "b(2) deny(1) file-write-data /y"]);

    let ro = "touch: cannot touch '/home/u/p': Read-only file system\nmkdir: cannot create directory ‘/home/u/d’: Read-only file system\nOSError: [Errno 30] Read-only file system: '/home/u/py'\n/home/u/bare: Read-only file system\nunrelated '/x'";
    assert_eq!(collect::read_only_paths(ro), vec!["/home/u/p", "/home/u/d", "/home/u/py", "/home/u/bare"]);
}

fn transcript_line(kind: &str, ts: &str, content: serde_json::Value) -> String {
    serde_json::json!({ "type": kind, "timestamp": ts, "message": { "content": content } }).to_string()
}

#[test]
fn transcripts_are_read_without_their_commands_and_bots_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("-ws");
    std::fs::create_dir_all(&proj).unwrap();
    let now = chrono::Utc::now();
    let ts = now.to_rfc3339();
    let old = (now - chrono::Duration::days(30)).to_rfc3339();
    let body = |target: &str| format!("Operation not permitted\n<sandbox_violations>\ncp(7) deny(1) file-write-create {target}\n</sandbox_violations>");
    let lines = [
        transcript_line("assistant", &ts, serde_json::json!([{ "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "curl -H 'Authorization: Bearer SECRET-TOKEN-123' x > ~/.local/bin/x" } }])),
        transcript_line("user", &ts, serde_json::json!([{ "type": "tool_result", "tool_use_id": "t1", "content": body("/h/.local/bin/x") }])),
        transcript_line("user", &old, serde_json::json!([{ "type": "tool_result", "tool_use_id": "t0", "content": [{ "type": "text", "text": body("/h/old") }] }])),
        transcript_line("user", &ts, serde_json::json!([{ "type": "tool_result", "tool_use_id": "t2", "content": [{ "type": "text", "text": "touch: cannot touch '/h/ro': Read-only file system" }] }])),
    ];
    std::fs::write(proj.join("operator.jsonl"), lines.join("\n")).unwrap();
    std::fs::write(proj.join("bot.jsonl"), &lines[1]).unwrap();
    let mut opts = collect::Options {
        projects_dir: dir.path().to_path_buf(),
        since: now - chrono::Duration::days(7),
        exclude_sessions: HashSet::from(["bot".to_string()]),
        error_text: false,
        project: None,
    };
    let v = collect::collect(&opts).unwrap();
    assert_eq!(v.len(), 1, "{v:?}");
    assert_eq!(v[0].target, "/h/.local/bin/x");
    // Paths only: the command (and the token in it) is never kept.
    assert!(!format!("{v:?}").contains("SECRET-TOKEN"), "{v:?}");
    assert!(!format!("{v:?}").contains("curl"), "{v:?}");
    assert_eq!(v[0].session, "operator");
    assert_eq!(v[0].source, Source::Block);
    opts.error_text = true;
    let v = collect::collect(&opts).unwrap();
    assert!(v.iter().any(|x| x.target == "/h/ro" && x.source == Source::ErrorText), "{v:?}");
    // Project scoping: another project's transcripts are not read.
    opts.project = Some("-other".into());
    assert!(collect::collect(&opts).unwrap().is_empty());
    opts.project = Some("-ws".into());
    assert!(!collect::collect(&opts).unwrap().is_empty());
}

#[test]
fn bot_sessions_come_from_the_run_logs() {
    let dir = tempfile::tempdir().unwrap();
    let row = crate::runlog::RunRow {
        run_id: "r".into(),
        agent: "reminders".into(),
        session_id: "bot-1".into(),
        transcript_path: "/x".into(),
        tmux_target: "@1".into(),
        started_at: chrono::Utc::now().to_rfc3339(),
        ended_at: None,
        ok: None,
        claude_version: None,
        started_session: true,
    };
    crate::runlog::record_start(dir.path(), &row).unwrap();
    assert_eq!(collect::bot_session_ids(dir.path()), HashSet::from(["bot-1".to_string()]));
}

fn write_violation(target: &Path, source: Source) -> collect::Violation {
    collect::Violation {
        kind: Kind::Write,
        operation: "file-write-create".into(),
        target: s(target),
        source,
        session: "s".into(),
        timestamp: None,
    }
}

#[test]
fn proposals_group_by_tool_folder_and_skip_what_must_stay_denied() {
    let f = fixture();
    let mut cfg = SandboxConfig::default();
    cfg.extra_write.interactive = vec!["~/already".into()];
    let sb = sandbox(&f, cfg);
    let h = &f.home;
    let mut vs = vec![
        write_violation(&h.join(".local/bin/nucleus"), Source::Block),
        write_violation(&h.join(".local/bin/other"), Source::Block),
        write_violation(&h.join("Library/Caches/SomeTool/a/b"), Source::Block),
        write_violation(&h.join(".gradle/caches/x"), Source::ErrorText),
        write_violation(&h.join(".config/nucleus/approvals-key"), Source::Block),
        write_violation(&h.join(".claude/settings.json"), Source::Block),
        write_violation(&f.ws.join("memory/approvals.db"), Source::Block),
        write_violation(&f.vault.join("note.md"), Source::Block),
        write_violation(&h.join("Development/repo/.git/hooks/pre-commit"), Source::Block),
        write_violation(&h.join("stray-file"), Source::Block),
    ];
    vs.push(collect::Violation { kind: Kind::Network, operation: "network-outbound".into(), target: "/private/tmp/tmux-501/default".into(), ..vs[0].clone() });
    let r = collect::propose(&vs, &sb, WriteProfile::Interactive);
    let entries: HashMap<&str, &collect::Proposal> = r.proposals.iter().map(|p| (p.entry.as_str(), p)).collect();
    assert_eq!(entries["~/.local/bin"].count, 2);
    assert!(entries.contains_key("~/Library/Caches/SomeTool"), "{entries:?}");
    assert!(entries["~/.gradle"].error_text_only);
    assert!(!entries.keys().any(|e| *e == "~" || *e == "~/" || e.is_empty()), "never the home folder: {entries:?}");
    assert_eq!(entries.len(), 3, "{entries:?}");
    assert!(r.denied_on_purpose.contains_key(&s(&h.join(".config/nucleus/approvals-key"))));
    assert!(r.denied_on_purpose.contains_key(&s(&f.ws.join("memory/approvals.db"))));
    assert!(r.denied_on_purpose.contains_key(&s(&h.join(".claude/settings.json"))));
    assert!(r.covered.contains_key(&s(&f.vault.join("note.md"))));
    assert!(r.covered.contains_key(&s(&h.join("Development/repo/.git/hooks/pre-commit"))));
    assert_eq!(r.other.len(), 1);
    let toml_text = r.toml.unwrap();
    assert!(toml_text.starts_with("[sandbox.extra_write]\ninteractive = [\"~/already\", "), "{toml_text}");
    let parsed: toml::Value = toml::from_str(&toml_text).unwrap();
    let list = parsed["sandbox"]["extra_write"]["interactive"].as_array().unwrap();
    assert_eq!(list.len(), 4);
}

// ── doctor ─────────────────────────────────────────────────────────────────

#[derive(Default)]
struct FakeSystem {
    os: &'static str,
    on_path: HashMap<&'static str, PathBuf>,
    files: HashMap<PathBuf, String>,
    run_ok: bool,
}

impl System for FakeSystem {
    fn os(&self) -> &str {
        self.os
    }
    fn which(&self, name: &str) -> Option<PathBuf> {
        self.on_path.get(name).cloned()
    }
    fn read(&self, path: &Path) -> Option<String> {
        self.files.get(path).cloned()
    }
    fn exists(&self, path: &Path) -> bool {
        self.files.contains_key(path)
    }
    fn run(&self, program: &Path, _args: &[&str]) -> (bool, String) {
        (self.run_ok, format!("{} 1.0", program.display()))
    }
}

fn status_of(checks: &[doctor::Check], name: &str) -> Option<Status> {
    checks.iter().find(|c| c.name == name).map(|c| c.status)
}

#[test]
fn doctor_reports_missing_linux_requirements_without_installing() {
    let sys = FakeSystem { os: "linux", run_ok: true, ..Default::default() };
    let checks = doctor::run(&sys, None);
    assert_eq!(status_of(&checks, "bubblewrap"), Some(Status::Missing));
    assert_eq!(status_of(&checks, "socat"), Some(Status::Missing));
    assert!(checks.iter().filter(|c| c.status == Status::Missing).all(|c| c.fix.as_deref().is_some_and(|f| f.contains("apt-get install"))));
    assert!(!doctor::passed(&checks));
}

#[test]
fn doctor_checks_the_apparmor_restriction() {
    let mut sys = FakeSystem { os: "linux", run_ok: true, ..Default::default() };
    sys.on_path.insert("bwrap", PathBuf::from("/usr/bin/bwrap"));
    sys.on_path.insert("socat", PathBuf::from("/usr/bin/socat"));
    sys.files.insert(PathBuf::from("/proc/sys/kernel/apparmor_restrict_unprivileged_userns"), "1\n".into());
    let checks = doctor::run(&sys, None);
    assert_eq!(status_of(&checks, "apparmor"), Some(Status::Missing));
    sys.files.insert(PathBuf::from("/etc/apparmor.d/bwrap"), String::new());
    let checks = doctor::run(&sys, None);
    assert_eq!(status_of(&checks, "apparmor"), Some(Status::Ok));
    assert_eq!(status_of(&checks, "bubblewrap probe"), Some(Status::Ok));
    assert!(doctor::passed(&checks), "{checks:?}");
    sys.run_ok = false;
    let checks = doctor::run(&sys, None);
    assert_eq!(status_of(&checks, "bubblewrap probe"), Some(Status::Missing));
    sys.run_ok = true;
    sys.files.insert(PathBuf::from("/proc/sys/user/max_user_namespaces"), "0".into());
    assert!(!doctor::passed(&doctor::run(&sys, None)));
}

#[test]
fn doctor_on_macos_probes_seatbelt() {
    let mut sys = FakeSystem { os: "macos", run_ok: true, ..Default::default() };
    assert_eq!(status_of(&doctor::run(&sys, None), "seatbelt"), Some(Status::Missing));
    sys.files.insert(PathBuf::from("/usr/bin/sandbox-exec"), String::new());
    let checks = doctor::run(&sys, None);
    assert_eq!(status_of(&checks, "seatbelt"), Some(Status::Ok));
    assert!(doctor::passed(&checks));
}

#[test]
fn doctor_lists_configured_paths_missing_on_the_machine() {
    let f = fixture();
    let sb = sandbox(&f, SandboxConfig::default());
    let sys = FakeSystem { os: "macos", run_ok: true, files: HashMap::from([(PathBuf::from("/usr/bin/sandbox-exec"), String::new())]), ..Default::default() };
    let checks = doctor::run(&sys, Some(&sb));
    assert_eq!(status_of(&checks, "switch"), Some(Status::Info));
    assert!(checks.iter().any(|c| c.name == "denyWrite" && c.detail.contains("approvals.db")), "{checks:?}");
    assert!(doctor::passed(&checks), "missing paths are information only");
}

#[test]
fn an_invalid_table_fails_the_settings_only_while_the_switch_is_on() {
    let f = fixture();
    let mut cfg = SandboxConfig::default();
    cfg.extra_write.agentic = vec!["relative".into()];
    let a = crate::config::ApprovalsConfig::default();
    let off = Sandbox::for_settings(cfg.clone(), &f.ws, f.vault.clone(), f.tier2.clone(), &a).unwrap();
    assert!(off.paths.is_none());
    assert_eq!(off.settings_json(WriteProfile::Agentic), OFF_SETTINGS);
    cfg.enabled = true;
    assert!(Sandbox::for_settings(cfg, &f.ws, f.vault.clone(), f.tier2.clone(), &a).is_err());
}

#[test]
fn the_example_table_parses_and_is_off() {
    #[derive(serde::Deserialize)]
    struct Example {
        sandbox: SandboxConfig,
    }
    let e: Example = toml::from_str(include_str!("../../../nucleus.toml.example")).unwrap();
    assert!(!e.sandbox.enabled);
    let d = SandboxConfig::default();
    assert_eq!((e.sandbox.fail_if_unavailable, e.sandbox.allow_unsandboxed_commands, e.sandbox.interactive_allow_unsandboxed_commands),
        (d.fail_if_unavailable, d.allow_unsandboxed_commands, d.interactive_allow_unsandboxed_commands));
    assert_eq!(e.sandbox.extra_write, ExtraWrite::default());
    assert!(e.sandbox.npm_prefix.is_empty());
    assert_eq!((e.sandbox.user_fallback, e.sandbox.agentic_workspace_write.len()), (d.user_fallback, 0));
}

// ── review fixes (ADR-041 layer-2 review R1–R9) ────────────────────────────

/// The settings merge Claude Code documents: array settings are
/// concatenated across every scope a session loads, a scalar comes from the
/// scope with the highest precedence (`--settings` above the user file).
/// Returns the effective `sandbox` object.
fn merged_sandbox(user: &serde_json::Value, cli: &serde_json::Value) -> serde_json::Value {
    fn merge(low: &serde_json::Value, high: &serde_json::Value) -> serde_json::Value {
        use serde_json::Value;
        match (low, high) {
            (Value::Object(a), Value::Object(b)) => {
                let mut out = a.clone();
                for (k, v) in b {
                    let merged = match a.get(k) {
                        Some(old) => merge(old, v),
                        None => v.clone(),
                    };
                    out.insert(k.clone(), merged);
                }
                Value::Object(out)
            }
            (Value::Array(a), Value::Array(b)) => {
                let mut out = a.clone();
                out.extend(b.iter().filter(|x| !a.contains(x)).cloned());
                Value::Array(out)
            }
            (_, h) => h.clone(),
        }
    }
    merge(user, cli).get("sandbox").cloned().unwrap_or_default()
}

/// Whether a sandboxed command may write `target`: inside the working
/// folder, an `--add-dir` folder or an `allowWrite` entry, and not inside a
/// `denyWrite` entry (deny takes precedence).
fn may_write(sandbox: &serde_json::Value, cwd: &Path, add_dirs: &[PathBuf], home: &Path, target: &Path) -> bool {
    let list = |k: &str| -> Vec<PathBuf> {
        sandbox["filesystem"][k].as_array().map(|a| a.iter().filter_map(|e| e.as_str()).map(|e| expand_entry(e, home)).collect()).unwrap_or_default()
    };
    if sandbox["enabled"] != true {
        return true;
    }
    let mut allowed = vec![cwd.to_path_buf()];
    allowed.extend(add_dirs.iter().cloned());
    allowed.extend(list("allowWrite"));
    allowed.iter().any(|a| target.starts_with(a)) && !list("denyWrite").iter().any(|d| target.starts_with(d))
}

#[test]
fn r1_the_user_file_holds_no_list_so_a_code_worker_keeps_its_narrow_list() {
    let f = fixture();
    let mut cfg = SandboxConfig { enabled: true, ..Default::default() };
    cfg.extra_write.interactive = vec!["~/Documents/private".into()];
    let sb = sandbox(&f, cfg);
    let clone = f.home.join("nucleus-work/item-1");
    let code = sb.settings_value(WriteProfile::Code);
    let private = f.home.join("Documents/private/a.txt");
    let vault_note = f.vault.join("note.md");
    let tasks_db = f.ws.join("memory/tasks.db");
    // The user settings file after the installer: global hooks, no sandbox
    // lists (the interactive lists travel in --settings).
    let user = serde_json::json!({ "hooks": { "PreToolUse": [] }, "model": "x" });
    let eff = merged_sandbox(&user, &code);
    assert!(may_write(&eff, &clone, &[], &f.home, &clone.join("src/main.rs")));
    assert!(!may_write(&eff, &clone, &[], &f.home, &vault_note));
    assert!(!may_write(&eff, &clone, &[], &f.home, &tasks_db));
    assert!(!may_write(&eff, &clone, &[], &f.home, &private));
    // The old layout (interactive lists in the user file) reached the code
    // worker: the reason the lists left the user file.
    let old_user = sb.settings_value(WriteProfile::Interactive);
    let eff = merged_sandbox(&old_user, &code);
    assert!(may_write(&eff, &clone, &[], &f.home, &private), "the merge model must show the old leak");
    // The Nucleus state stays denied to the code worker even then.
    assert!(!may_write(&eff, &clone, &[], &f.home, &vault_note));
}

#[test]
fn r2_utility_sessions_cannot_write_their_working_folder_or_added_folders() {
    let f = fixture();
    let sb = sandbox(&f, SandboxConfig { enabled: true, ..Default::default() });
    let user = serde_json::json!({});
    // The distiller's utility session: working folder = the workspace, the
    // vault and .nucleus added to read notes and skills.
    let add = [f.vault.clone(), f.ws.join(".nucleus")];
    for p in [WriteProfile::Utility, WriteProfile::NoBash, WriteProfile::Code] {
        let eff = merged_sandbox(&user, &sb.settings_value(p));
        for t in [f.vault.join("note.md"), f.ws.join("memory/tasks.db"), f.ws.join(".nucleus/data.json"), f.ws.join("core/src/lib.rs"), f.tier2.join("x.md")] {
            assert!(!may_write(&eff, &f.ws, &add, &f.home, &t), "{}: {}", p.as_str(), t.display());
        }
    }
    // Agentic sessions keep their Nucleus state.
    let eff = merged_sandbox(&user, &sb.settings_value(WriteProfile::Agentic));
    assert!(may_write(&eff, &f.ws, &add, &f.home, &f.vault.join("note.md")));
    assert!(may_write(&eff, &f.ws, &add, &f.home, &f.ws.join("memory/tasks.db")));
    assert!(!may_write(&eff, &f.ws, &add, &f.home, &f.ws.join("memory/approvals.db")));
}

#[test]
fn r4_a_relocated_totp_secret_and_its_sidecars_are_denied() {
    let f = fixture();
    let mut a = crate::config::ApprovalsConfig::default();
    let secret = f.vault.join("private/operator-totp");
    a.dashboard.totp_secret_file = s(&secret);
    let sb = Sandbox::new(SandboxConfig { enabled: true, ..Default::default() }, paths(&f).with_approvals(&f.ws, &a)).unwrap();
    for p in WriteProfile::ALL {
        let d = sb.lists(p).deny_write;
        for e in ["", ".used", ".locked", ".state"] {
            let want = s(&secret.with_file_name(format!("operator-totp{e}")));
            assert!(d.contains(&want), "{}: {want} in {d:?}", p.as_str());
        }
        assert!(d.contains(&s(&secret.with_extension("tmp"))), "{d:?}");
        // The dashboard's device-cookie key and epoch, kept next to the
        // secret (dashboard access, ruled 2026-11-20).
        for n in [crate::approvals::device::KEY_FILE, crate::approvals::device::EPOCH_FILE] {
            assert!(d.contains(&s(&secret.with_file_name(n))), "{}: {n} in {d:?}", p.as_str());
        }
    }
    // The vault is still writable for agentic sessions, the secret is not.
    let eff = merged_sandbox(&serde_json::json!({}), &sb.settings_value(WriteProfile::Agentic));
    assert!(may_write(&eff, &f.ws, &[], &f.home, &f.vault.join("note.md")));
    assert!(!may_write(&eff, &f.ws, &[], &f.home, &secret));
    assert!(!may_write(&eff, &f.ws, &[], &f.home, &secret.with_file_name("operator-totp.state")));
}

#[test]
fn r5_build_folders_from_the_environment_reach_the_build_profiles() {
    let f = fixture();
    let target = f.home.join("nucleus-wt-target");
    let cargo = f.home.join("tools/cargo");
    let p = paths(&f).with_tool_dirs(vec![("CARGO_TARGET_DIR".into(), target.clone()), ("CARGO_HOME".into(), cargo.clone())]);
    let sb = Sandbox::new(SandboxConfig { enabled: true, ..Default::default() }, p).unwrap();
    for prof in [WriteProfile::Interactive, WriteProfile::Code] {
        let a = sb.lists(prof).allow_write;
        assert!(a.contains(&s(&target)) && a.contains(&s(&cargo)), "{}: {a:?}", prof.as_str());
    }
    for prof in [WriteProfile::Agentic, WriteProfile::Utility] {
        assert!(!sb.lists(prof).allow_write.contains(&s(&target)), "{}", prof.as_str());
    }
    // A code worker in its clone can write the shared target folder.
    let clone = f.home.join("nucleus-work/item-1");
    let eff = merged_sandbox(&serde_json::json!({}), &sb.settings_value(WriteProfile::Code));
    assert!(may_write(&eff, &clone, &[], &f.home, &target.join("debug/nucleus")));
    // An environment value that covers the home folder, or a relative one,
    // is refused with the variable's name.
    for bad in [f.home.clone(), PathBuf::from("rel/target")] {
        let p = paths(&f).with_tool_dirs(vec![("CARGO_TARGET_DIR".into(), bad)]);
        let e = format!("{:#}", Sandbox::new(SandboxConfig::default(), p).unwrap_err());
        assert!(e.contains("CARGO_TARGET_DIR"), "{e}");
    }
}

#[test]
fn r6_npm_prefix_grants_its_bin_and_must_be_below_home() {
    let f = fixture();
    let ok = |prefix: &str| {
        let cfg = SandboxConfig { npm_prefix: prefix.into(), ..Default::default() };
        Sandbox::new(cfg, paths(&f)).map_err(|e| format!("{e:#}"))
    };
    let sb = ok("~/.npm-global").unwrap();
    let eff = merged_sandbox(&serde_json::json!({}), &sb.settings_value(WriteProfile::Interactive));
    let cwd = f.home.join("Development/x");
    assert!(may_write(&eff, &cwd, &[], &f.home, &f.home.join(".npm-global/bin/some-cli")));
    assert!(may_write(&eff, &cwd, &[], &f.home, &f.home.join(".npm-global/lib/node_modules/some-cli/index.js")));
    assert!(!may_write(&eff, &cwd, &[], &f.home, &f.home.join(".npm-global/etc/npmrc")));
    for bad in ["/opt/homebrew", "/usr/local", "~", "~/.npm-global/**"] {
        assert!(ok(bad).is_err(), "{bad} must be refused");
    }
}

#[test]
fn r3_values_that_weaken_the_sandbox_are_refused() {
    let f = fixture();
    for cfg in [
        SandboxConfig { fail_if_unavailable: false, ..Default::default() },
        SandboxConfig { allow_unsandboxed_commands: true, ..Default::default() },
    ] {
        assert!(Sandbox::new(cfg.clone(), paths(&f)).is_err(), "{cfg:?}");
        // With the switch on the load fails; with it off the bots stay off.
        let a = crate::config::ApprovalsConfig::default();
        assert!(Sandbox::for_settings(SandboxConfig { enabled: true, ..cfg.clone() }, &f.ws, f.vault.clone(), f.tier2.clone(), &a).is_err());
        let off = Sandbox::for_settings(cfg, &f.ws, f.vault.clone(), f.tier2.clone(), &a).unwrap();
        assert_eq!(off.settings_json(WriteProfile::Code), OFF_SETTINGS);
    }
    // Every TOML spelling of the switch reaches the same value (the
    // WhatsApp side asks this binary instead of parsing it itself).
    for text in ["[sandbox]\nenabled = true", "[\"sandbox\"]\nenabled = true", "[sandbox]\n\"enabled\" = true", "sandbox.enabled = true", "sandbox = { enabled = true }"] {
        #[derive(serde::Deserialize)]
        struct T {
            sandbox: SandboxConfig,
        }
        let t: T = toml::from_str(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        assert!(t.sandbox.enabled, "{text}");
    }
}

#[test]
fn r8_bot_settings_are_complete_and_fixed() {
    let f = fixture();
    let sb = sandbox(&f, SandboxConfig { enabled: true, ..Default::default() });
    for p in [WriteProfile::Utility, WriteProfile::Agentic, WriteProfile::Code, WriteProfile::NoBash] {
        let v = sb.settings_value(p);
        let o = v["sandbox"].as_object().unwrap();
        let mut keys: Vec<&str> = o.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["allowUnsandboxedCommands", "enabled", "failIfUnavailable", "filesystem"], "{}", p.as_str());
        assert_eq!((o["enabled"].as_bool(), o["failIfUnavailable"].as_bool(), o["allowUnsandboxedCommands"].as_bool()), (Some(true), Some(true), Some(false)));
        assert!(!o["filesystem"]["denyWrite"].as_array().unwrap().is_empty());
    }
}

#[test]
fn doctor_reports_lists_and_widening_grants_in_the_user_settings() {
    let f = fixture();
    let sb = sandbox(&f, SandboxConfig::default());
    let mut sys = FakeSystem { os: "macos", run_ok: true, ..Default::default() };
    sys.files.insert(PathBuf::from("/usr/bin/sandbox-exec"), String::new());
    sys.files.insert(
        f.home.join(".claude/settings.json"),
        serde_json::json!({
            "sandbox": { "enabled": true, "excludedCommands": ["docker"], "filesystem": { "allowWrite": ["~/x"] } },
            "permissions": { "additionalDirectories": ["~/y"], "allow": ["Edit(~/z/**)", "Bash(ls:*)"] }
        })
        .to_string(),
    );
    let checks = doctor::run(&sys, Some(&sb));
    let user: Vec<&doctor::Check> = checks.iter().filter(|c| c.name == "user settings").collect();
    assert!(user.iter().any(|c| c.status == Status::Missing && c.detail.contains("allowWrite")), "{user:?}");
    for word in ["excludedCommands", "additionalDirectories", "Edit("] {
        assert!(user.iter().any(|c| c.status == Status::Warn && c.detail.contains(word)), "{word}: {user:?}");
    }
    assert!(!doctor::passed(&checks), "lists in the user file fail the doctor");
}

#[test]
fn doctor_checks_the_interactive_file_and_the_wrapper() {
    let f = fixture();
    let sb = sandbox(&f, SandboxConfig::default());
    let base = || {
        let mut sys = FakeSystem { os: "macos", run_ok: true, ..Default::default() };
        sys.files.insert(PathBuf::from("/usr/bin/sandbox-exec"), String::new());
        sys
    };
    let file = f.home.join(INTERACTIVE_SETTINGS_FILE);
    // Not installed: information only, no "not covered" warning.
    let checks = doctor::run(&base(), Some(&sb));
    assert_eq!(status_of(&checks, "interactive settings"), Some(Status::Info));
    assert_eq!(status_of(&checks, "not covered"), None);
    // Installed and current, but the wrapper is not loaded: missing.
    let mut sys = base();
    sys.files.insert(file.clone(), sb.settings_json(WriteProfile::Interactive));
    let checks = doctor::run(&sys, Some(&sb));
    assert_eq!(status_of(&checks, "interactive settings"), Some(Status::Ok));
    assert_eq!(status_of(&checks, "claude function"), Some(Status::Missing));
    assert_eq!(status_of(&checks, "not covered"), Some(Status::Warn));
    // A commented-out line does not count; a real one does.
    sys.files.insert(f.home.join(".zshenv"), "# source /x/tools/claude-wrapper.zsh\n".into());
    assert_eq!(status_of(&doctor::run(&sys, Some(&sb)), "claude function"), Some(Status::Missing));
    sys.files.insert(f.home.join(".zshenv"), "source /x/tools/claude-wrapper.zsh\n".into());
    let checks = doctor::run(&sys, Some(&sb));
    assert_eq!(status_of(&checks, "claude function"), Some(Status::Ok));
    assert!(doctor::passed(&checks), "{checks:?}");
    // A stale file (the configuration changed since the install): warning.
    let mut cfg = SandboxConfig::default();
    cfg.extra_write.interactive = vec!["~/new".into()];
    let changed = sandbox(&f, cfg);
    assert_eq!(status_of(&doctor::run(&sys, Some(&changed)), "interactive settings"), Some(Status::Warn));
    // An invalid file: the wrapper refuses to start sessions.
    sys.files.insert(file, "{".into());
    assert_eq!(status_of(&doctor::run(&sys, Some(&sb)), "interactive settings"), Some(Status::Missing));
}

#[test]
fn r3_the_spawn_answer_reads_every_spelling_and_refuses_bad_tables() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().canonicalize().unwrap();
    let write = |t: &str| std::fs::write(ws.join("nucleus.toml"), t).unwrap();
    for text in ["[\"sandbox\"]\nenabled = true\n", "[sandbox]\n\"enabled\" = true\n", "sandbox.enabled = true\n"] {
        write(text);
        let sb = Sandbox::load_for_spawn(&ws).unwrap();
        assert_eq!(sb.settings_value(WriteProfile::Agentic)["sandbox"]["enabled"], true, "{text}");
    }
    // A wrong type is not valid configuration: refused, never read as off.
    write("[sandbox]\nenabled = \"true\"\n");
    assert!(Sandbox::load_for_spawn(&ws).is_err());
    write("[sandbox\nenabled = true\n");
    assert!(Sandbox::load_for_spawn(&ws).is_err());
    // An invalid entry: off while the switch is off, an error while it is on.
    write("[sandbox]\nenabled = false\n[sandbox.extra_write]\nagentic = [\"relative\"]\n");
    assert_eq!(Sandbox::load_for_spawn(&ws).unwrap().settings_json(WriteProfile::Agentic), OFF_SETTINGS);
    write("[sandbox]\nenabled = true\nallow_unsandboxed_commands = true\n");
    assert!(Sandbox::load_for_spawn(&ws).is_err());
}

// ── ADR-041 open questions 6 and 7 ─────────────────────────────────────────

#[test]
fn q7_agentic_sessions_cannot_write_the_workspace_source() {
    let f = fixture();
    for d in ["core/src", "target/release", ".git/hooks", "memory", ".nucleus", "news", "chores/out", "generations"] {
        std::fs::create_dir_all(f.ws.join(d)).unwrap();
    }
    std::fs::write(f.ws.join("Cargo.toml"), "").unwrap();
    let mut cfg = SandboxConfig { enabled: true, agentic_workspace_write: vec!["news".into()], ..Default::default() };
    cfg.extra_write.agentic = vec![s(&f.ws.join("chores/out"))];
    let sb = sandbox(&f, cfg);
    let d = sb.lists(WriteProfile::Agentic).deny_write;
    for e in ["core", "target", ".git", "generations", "Cargo.toml"] {
        assert!(d.contains(&s(&f.ws.join(e))), "{e} in {d:?}");
    }
    for e in ["memory", ".nucleus", "news"] {
        assert!(!d.contains(&s(&f.ws.join(e))), "{e} must stay writable: {d:?}");
    }
    let eff = merged_sandbox(&serde_json::json!({}), &sb.settings_value(WriteProfile::Agentic));
    let add = [f.vault.clone(), f.ws.join(".nucleus")];
    let w = |t: PathBuf| may_write(&eff, &f.ws, &add, &f.home, &t);
    assert!(!w(f.ws.join("core/src/lib.rs")));
    assert!(!w(f.ws.join("target/release/nucleus")));
    assert!(!w(f.ws.join(".git/HEAD")));
    assert!(!w(f.ws.join("Cargo.toml")));
    assert!(w(f.ws.join("memory/tasks.db")));
    assert!(w(f.ws.join(".nucleus/agents/registry.toml")));
    assert!(w(f.ws.join("news/today.json")));
    assert!(w(f.ws.join("chores/out/a.txt")));
    assert!(w(f.vault.join("note.md")));
    // The residual: a new file with a name no tool loads, in the workspace
    // root itself.
    assert!(w(f.ws.join("new-file.txt")));
    // The other profiles are unchanged: the interactive profile can write
    // the source, the narrow ones are denied the whole workspace already.
    assert!(!sb.lists(WriteProfile::Interactive).deny_write.contains(&s(&f.ws.join("core"))));
    assert!(sb.lists(WriteProfile::Utility).deny_write.contains(&s(&f.ws)));
    // A name with a path or a wildcard is refused.
    for bad in ["a/b", "..", ".", "", "x*"] {
        let cfg = SandboxConfig { agentic_workspace_write: vec![bad.into()], ..Default::default() };
        assert!(Sandbox::new(cfg, paths(&f)).is_err(), "{bad:?} accepted");
    }
}

#[cfg(unix)]
#[test]
fn m4_names_tools_load_are_denied_whether_or_not_they_exist() {
    let f = fixture();
    for d in ["memory", ".nucleus/.claude/skills/x", ".nucleus/agents", ".nucleus/secrets", "core"] {
        std::fs::create_dir_all(f.ws.join(d)).unwrap();
    }
    let sb = sandbox(&f, SandboxConfig { enabled: true, ..Default::default() });
    let eff = merged_sandbox(&serde_json::json!({}), &sb.settings_value(WriteProfile::Agentic));
    let add = [f.vault.clone(), f.ws.join(".nucleus")];
    let w = |t: PathBuf| may_write(&eff, &f.ws, &add, &f.home, &t);
    // Review M4: none of these exist, and none can be created.
    for n in ["CLAUDE.local.md", ".cargo/config.toml", "rust-toolchain.toml", ".envrc", ".npmrc", ".mcp.json", ".claude/settings.json", ".gitattributes", "mise.toml"] {
        assert!(!f.ws.join(n).exists());
        assert!(!w(f.ws.join(n)), "{n} is writable");
    }
    // Review round 2 N5: other agents' instruction and configuration names.
    for n in [".cursor/mcp.json", ".cursorrules", "AGENTS.md", "AGENTS.override.md", ".codex/config.toml", ".windsurf/rules.md", ".windsurfrules", "GEMINI.md", ".gemini/settings.json"] {
        assert!(!f.ws.join(n).exists());
        assert!(!w(f.ws.join(n)), "{n} is writable");
    }
    // A name no tool loads can still be created in the root (the residual).
    assert!(w(f.ws.join("notes.txt")));
    // Review M7: the private skills (existing or new) and the other entries
    // of `.nucleus/` are denied; its agents folder is not.
    assert!(!w(f.ws.join(".nucleus/.claude/skills/x/run.sh")));
    assert!(!w(f.ws.join(".nucleus/secrets/x")));
    assert!(w(f.ws.join(".nucleus/agents/a/worklog.md")));
    // Review M7: the reminder-command store, for every profile.
    for p in WriteProfile::ALL {
        let d = sb.lists(p).deny_write;
        assert!(d.contains(&s(&f.ws.join(REMINDER_COMMANDS_DB_PATH))), "{p:?}");
        assert!(d.contains(&s(&f.ws.join(format!("{REMINDER_COMMANDS_DB_PATH}-wal")))), "{p:?}");
        // Review C3-01, C3-03: runner processes' private folders.
        assert!(d.contains(&s(&f.ws.join(crate::sandbox::RUNNER_PRIVATE_DIR))), "{p:?}");
        // ADR-049 S2: the takeover half's per-machine state.
        assert!(d.contains(&s(&f.ws.join(crate::swarm::SWARM_DIR))), "{p:?}");
        // Review L4: the clone and candidate record.
        assert!(d.contains(&s(&f.ws.join(crate::swarm::store::DB_PATH))), "{p:?}");
    }
    assert!(!w(f.ws.join(REMINDER_COMMANDS_DB_PATH)));
    assert!(w(f.ws.join("memory/reminders.db")));
    let fallback = sb.user_fallback_value().unwrap();
    assert!(fallback.to_string().contains(&s(&f.ws.join(REMINDER_COMMANDS_DB_PATH))));
    // A denied name cannot be kept writable.
    for name in [".cargo", "target", "CLAUDE.md", "memory", ".nucleus"] {
        let cfg = SandboxConfig { agentic_workspace_write: vec![name.into()], ..Default::default() };
        assert!(Sandbox::new(cfg, paths(&f)).is_err(), "{name:?} accepted");
    }
}

/// Review M5: an `allowWrite` path inside a source folder exempts only
/// that path; the folder's other entries (the source, `target/release`)
/// stay denied.
#[test]
fn m5_an_allowed_path_exempts_only_itself() {
    let f = fixture();
    for d in ["memory", "chores/reminders/src", "chores/out/keep", "tools/x"] {
        std::fs::create_dir_all(f.ws.join(d)).unwrap();
    }
    std::fs::write(f.ws.join("chores/Cargo.toml"), "").unwrap();
    let mut cfg = SandboxConfig { enabled: true, ..Default::default() };
    cfg.extra_write.agentic = vec![s(&f.ws.join("chores/out"))];
    let sb = sandbox(&f, cfg);
    let eff = merged_sandbox(&serde_json::json!({}), &sb.settings_value(WriteProfile::Agentic));
    let w = |t: PathBuf| may_write(&eff, &f.ws, &[f.ws.join(".nucleus")], &f.home, &t);
    assert!(w(f.ws.join("chores/out/keep/a.txt")));
    assert!(!w(f.ws.join("chores/reminders/src/lib.rs")), "the rest of chores/ became writable");
    assert!(!w(f.ws.join("chores/Cargo.toml")));
    assert!(!w(f.ws.join("tools/x/y")));
    // An entry inside a name that stays denied is refused.
    for bad in ["target/agent-tmp", ".cargo/x", ""] {
        let mut cfg = SandboxConfig::default();
        cfg.extra_write.agentic = vec![s(&f.ws.join(bad))];
        assert!(Sandbox::new(cfg, paths(&f)).is_err(), "{bad:?} accepted");
    }
}

#[cfg(unix)]
#[test]
fn q7_an_unreadable_workspace_is_denied_whole() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    std::fs::create_dir_all(f.ws.join("core")).unwrap();
    std::fs::set_permissions(&f.ws, std::fs::Permissions::from_mode(0o300)).unwrap();
    let readable = std::fs::read_dir(&f.ws).is_ok();
    let d = sandbox(&f, SandboxConfig::default()).lists(WriteProfile::Agentic).deny_write;
    std::fs::set_permissions(&f.ws, std::fs::Permissions::from_mode(0o755)).unwrap();
    if readable {
        return; // running as root: the permission does not stop the read
    }
    assert!(d.contains(&s(&f.ws)), "{d:?}");
    // A workspace that does not exist adds nothing.
    let mut p = paths(&f);
    p.workspace_root = f.home.join("absent");
    let d = Sandbox::new(SandboxConfig::default(), p).unwrap().lists(WriteProfile::Agentic).deny_write;
    assert!(!d.iter().any(|e| e == &s(&f.home.join("absent"))), "{d:?}");
}

#[test]
fn q6_the_user_fallback_sandboxes_uncovered_sessions_and_widens_none() {
    let f = fixture();
    std::fs::create_dir_all(f.ws.join("core")).unwrap();
    let mut cfg = SandboxConfig { enabled: true, ..Default::default() };
    cfg.extra_write.interactive = vec!["~/Documents/private".into()];
    let sb = sandbox(&f, cfg);
    let fb = sb.user_fallback_value().expect("on by default");
    // Review L4: false whatever the interactive value is.
    assert_eq!(fb["sandbox"]["allowUnsandboxedCommands"], serde_json::json!(false));
    let open = sandbox(&f, SandboxConfig { interactive_allow_unsandboxed_commands: true, ..Default::default() });
    assert_eq!(open.user_fallback_value().unwrap()["sandbox"]["allowUnsandboxedCommands"], serde_json::json!(false));
    let o = fb["sandbox"].as_object().unwrap();
    let mut keys: Vec<&str> = o.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["allowUnsandboxedCommands", "enabled", "failIfUnavailable", "filesystem"]);
    assert_eq!(o["filesystem"].as_object().unwrap().keys().collect::<Vec<_>>(), ["denyWrite"], "no allowWrite in the user file");
    assert_eq!((o["enabled"].as_bool(), o["failIfUnavailable"].as_bool()), (Some(true), Some(true)));
    // Its deny list is the one every profile has.
    let deny: Vec<String> = o["filesystem"]["denyWrite"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect();
    for p in WriteProfile::ALL {
        let d = sb.lists(p).deny_write;
        assert!(deny.iter().all(|e| d.contains(e)), "{}: the fallback denies something the profile allows", p.as_str());
    }

    // A session started without --settings: its working folder and nothing
    // else, the protected files denied.
    let project = f.home.join("Development/other");
    let eff = merged_sandbox(&fb, &serde_json::json!({}));
    assert!(may_write(&eff, &project, &[], &f.home, &project.join("src/a.rs")));
    assert!(!may_write(&eff, &project, &[], &f.home, &f.home.join(".cargo/registry/x")));
    assert!(!may_write(&eff, &project, &[], &f.home, &f.ws.join("memory/tasks.db")));
    assert!(!may_write(&eff, &f.ws, &[], &f.home, &f.ws.join("nucleus.toml")));
    assert!(!may_write(&eff, &f.home, &[], &f.home, &f.home.join(".config/nucleus/x")));

    // Every --settings keeps its own effect: the same answers with the
    // fallback in the user file as without it.
    let clone = f.home.join("nucleus-work/item-1");
    let targets = [
        clone.join("src/main.rs"),
        f.home.join(".cargo/registry/x"),
        f.ws.join("memory/tasks.db"),
        f.ws.join("core/src/lib.rs"),
        f.vault.join("note.md"),
        f.home.join("Documents/private/a.txt"),
        f.home.join(".config/nucleus/x"),
    ];
    for (p, cwd) in [
        (WriteProfile::Code, &clone),
        (WriteProfile::Agentic, &f.ws),
        (WriteProfile::Utility, &f.ws),
        (WriteProfile::Interactive, &f.ws),
    ] {
        let cli = sb.settings_value(p);
        let with = merged_sandbox(&fb, &cli);
        let without = merged_sandbox(&serde_json::json!({}), &cli);
        assert_eq!(with["enabled"], without["enabled"]);
        assert_eq!(with["allowUnsandboxedCommands"], without["allowUnsandboxedCommands"], "{}", p.as_str());
        for t in &targets {
            assert_eq!(may_write(&with, cwd, &[], &f.home, t), may_write(&without, cwd, &[], &f.home, t), "{}: {}", p.as_str(), t.display());
        }
    }
    // A Nucleus session while the switch is off stays off.
    let off = sandbox(&f, SandboxConfig::default()).settings_value(WriteProfile::Agentic);
    assert_eq!(merged_sandbox(&fb, &off)["enabled"], false);
    // Off by configuration, or without paths: nothing to install.
    assert!(sandbox(&f, SandboxConfig { user_fallback: false, ..Default::default() }).user_fallback_value().is_none());
    assert!(Sandbox::default().user_fallback_value().is_none());
}

#[test]
fn q6_the_doctor_accepts_the_fallback_and_nothing_else_in_the_user_file() {
    let f = fixture();
    let sb = sandbox(&f, SandboxConfig::default());
    let fb = sb.user_fallback_value().unwrap();
    let base = || {
        let mut sys = FakeSystem { os: "macos", run_ok: true, ..Default::default() };
        sys.files.insert(PathBuf::from("/usr/bin/sandbox-exec"), String::new());
        sys.files.insert(f.home.join(INTERACTIVE_SETTINGS_FILE), sb.settings_json(WriteProfile::Interactive));
        sys.files.insert(f.home.join(".zshenv"), "source /x/tools/claude-wrapper.zsh\n".into());
        sys
    };
    let user = f.home.join(".claude/settings.json");
    // Installed as rendered: passes, the uncovered launchers are information.
    let mut sys = base();
    let mut v = fb.clone();
    v["hooks"] = serde_json::json!({ "PreToolUse": [] });
    sys.files.insert(user.clone(), v.to_string());
    let checks = doctor::run(&sys, Some(&sb));
    assert_eq!(status_of(&checks, "user fallback"), Some(Status::Ok), "{checks:?}");
    assert_eq!(status_of(&checks, "not covered"), Some(Status::Info));
    assert!(doctor::passed(&checks), "{checks:?}");
    // Not installed: a warning.
    let mut sys = base();
    sys.files.insert(user.clone(), "{}".into());
    let checks = doctor::run(&sys, Some(&sb));
    assert_eq!(status_of(&checks, "user fallback"), Some(Status::Warn));
    assert_eq!(status_of(&checks, "not covered"), Some(Status::Warn));
    // A different deny list: a warning; an allowWrite list: a failure.
    let mut stale = fb.clone();
    stale["sandbox"]["filesystem"]["denyWrite"] = serde_json::json!(["/old"]);
    sys.files.insert(user.clone(), stale.to_string());
    let checks = doctor::run(&sys, Some(&sb));
    assert!(checks.iter().any(|c| c.name == "user settings" && c.status == Status::Warn && c.detail.contains("differs")), "{checks:?}");
    assert_eq!(status_of(&checks, "user fallback"), Some(Status::Warn));
    let mut wide = fb.clone();
    wide["sandbox"]["filesystem"]["allowWrite"] = serde_json::json!(["~/x"]);
    sys.files.insert(user.clone(), wide.to_string());
    assert!(!doctor::passed(&doctor::run(&sys, Some(&sb))));
    // Review L2: another sandbox key next to the fallback is named, and the
    // fallback no longer counts as installed.
    for (key, val) in [("network", serde_json::json!({ "allowAllUnixSockets": true })), ("enableWeakerNestedSandbox", serde_json::json!(true))] {
        let mut weak = fb.clone();
        weak["sandbox"][key] = val;
        sys.files.insert(user.clone(), weak.to_string());
        let checks = doctor::run(&sys, Some(&sb));
        assert_eq!(status_of(&checks, "user fallback"), Some(Status::Warn), "{key}: {checks:?}");
        assert!(checks.iter().any(|c| c.name == "user settings" && c.status == Status::Warn && c.detail.contains(&format!("sandbox.{key}"))), "{key}: {checks:?}");
    }
    // Review L2: without the interactive file, a missing fallback is still
    // reported.
    let mut sys2 = FakeSystem { os: "macos", run_ok: true, ..Default::default() };
    sys2.files.insert(PathBuf::from("/usr/bin/sandbox-exec"), String::new());
    sys2.files.insert(user.clone(), "{}".into());
    assert_eq!(status_of(&doctor::run(&sys2, Some(&sb)), "user fallback"), Some(Status::Warn));
    // With the fallback off, a deny list in the user file is still refused.
    let off = sandbox(&f, SandboxConfig { user_fallback: false, ..Default::default() });
    sys.files.insert(user, fb.to_string());
    let checks = doctor::run(&sys, Some(&off));
    assert!(!doctor::passed(&checks));
    assert_eq!(status_of(&checks, "user fallback"), None);
}

/// ADR-049 package 2 fix round, P2-09: in a test instance every profile's
/// denyWrite names the instance's own Claude folder's settings, hooks and
/// login, and an agentic session gets the whole folder denied even before
/// it exists; `agentic_workspace_write` cannot name it. A live workspace's
/// lists do not change.
#[test]
fn test_instance_claude_folder_is_protected() {
    let f = fixture();
    let live = sandbox(&f, SandboxConfig::default());
    let live_lists: Vec<_> = [WriteProfile::Interactive, WriteProfile::Agentic].iter().map(|p| live.lists(*p)).collect();
    std::fs::write(f.ws.join("nucleus.toml"), "[instance]\ntest = true\n").unwrap();
    let sb = sandbox(&f, SandboxConfig::default());
    let c = f.ws.join("claude-config");
    assert!(!c.exists());
    for p in [WriteProfile::Interactive, WriteProfile::Agentic, WriteProfile::Code] {
        let deny = sb.lists(p).deny_write;
        for n in ["settings.json", "settings.local.json", "hooks", ".credentials.json", ".claude.json"] {
            assert!(deny.contains(&s(&c.join(n))), "{p:?}: {n} not in {deny:?}");
        }
    }
    assert!(sb.lists(WriteProfile::Agentic).deny_write.contains(&s(&c)));
    let mut cfg = SandboxConfig::default();
    cfg.agentic_workspace_write = vec!["claude-config".into()];
    assert!(Sandbox::new(cfg, paths(&f)).is_err());
    assert!(crate::approvals::seal::is_claude_settings(&c.join("settings.json")));
    // Live: unchanged.
    std::fs::remove_file(f.ws.join("nucleus.toml")).unwrap();
    let again: Vec<_> = [WriteProfile::Interactive, WriteProfile::Agentic].iter().map(|p| live.lists(*p)).collect();
    assert_eq!(live_lists, again);
    assert!(!live_lists[0].deny_write.iter().any(|d| d.contains("claude-config")));
}

/// Review DA-1: every profile's settings deny Claude Code's file tools the
/// folders of the approvals secrets, with the sandbox on or off (a
/// relocated one-time-code secret's folder too).
#[test]
fn every_session_denies_reading_the_secret_folders() {
    let f = fixture();
    let mut a = crate::config::ApprovalsConfig::default();
    let secret = f.vault.join("private/operator-totp");
    a.dashboard.totp_secret_file = s(&secret);
    for enabled in [true, false] {
        let sb = Sandbox::new(SandboxConfig { enabled, ..Default::default() }, paths(&f).with_approvals(&f.ws, &a)).unwrap();
        for p in WriteProfile::ALL {
            let v = sb.settings_value(p);
            let deny: Vec<String> = v["permissions"]["deny"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
            assert!(deny.contains(&format!("Read(/{}/**)", s(&f.vault.join("private")))), "{} (sandbox {enabled}): {deny:?}", p.as_str());
            assert!(deny.iter().any(|d| d.ends_with("/.config/nucleus/**)")), "{deny:?}");
            if p.is_bot() {
                assert_eq!(v["sandbox"]["enabled"], true);
                assert_eq!(v["sandbox"]["allowUnsandboxedCommands"], false);
                assert!(v["sandbox"]["filesystem"]["denyRead"]
                    .as_array().unwrap().contains(&serde_json::json!(s(&f.vault.join("private")))));
            }
        }
    }
}


#[test]
fn a_swarm_session_requires_a_closed_registry_sandbox() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path().canonicalize().unwrap();
    let write = |extra: &str| std::fs::write(ws.join("nucleus.toml"),
        format!("[instance]\ntest = true\n[swarm]\nenabled = true\n{extra}")).unwrap();
    write("");
    assert!(format!("{:#}", Sandbox::load_for_spawn(&ws).unwrap_err()).contains("swarm-session-sandbox-required"));
    write("[sandbox]\nenabled = true");
    let sandbox = Sandbox::load_for_spawn(&ws).unwrap();
    let settings = sandbox.settings_value(WriteProfile::Agentic);
    assert_eq!(settings.pointer("/sandbox/network/allowedDomains"), Some(&serde_json::json!([])));
    assert_eq!(settings.pointer("/sandbox/network/strictAllowlist"), Some(&serde_json::json!(true)));
    let uid = crate::node::signer::current_uid();
    assert_eq!(settings["env"]["CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS"], "0");
    let deny = settings.pointer("/sandbox/filesystem/denyRead").and_then(serde_json::Value::as_array).unwrap();
    for path in [
        format!("/tmp/tmux-{uid}"), format!("/run/user/{uid}"),
        "/run/tmux".into(), "/var/run/tmux".into(),
        "/tmp/ssh-*".into(), "/var/run/docker.sock".into(),
        "/run/podman".into(), "/run/containerd".into(),
        crate::broker::client::DEFAULT_SOCKET.into(),
    ] {
        assert!(deny.contains(&serde_json::json!(path)), "missing IPC path: {path}");
    }
    assert_eq!(settings.pointer("/sandbox/failIfUnavailable"), Some(&serde_json::json!(true)));
    assert_eq!(settings.pointer("/sandbox/allowUnsandboxedCommands"), Some(&serde_json::json!(false)));
    write("[sandbox]\nenabled = true\nswarm_build_domains = [\"registry.example.org\"]");
    let settings = Sandbox::load_for_spawn(&ws).unwrap().settings_value(WriteProfile::Code);
    assert_eq!(settings.pointer("/sandbox/network/allowedDomains"), Some(&serde_json::json!(["registry.example.org"])));
    for domain in ["*.example.org", "https://registry.example.org", "registry.example.org:443", "127.0.0.1", "localhost"] {
        write(&format!("[sandbox]\nenabled = true\nswarm_build_domains = [{domain:?}]"));
        assert!(format!("{:#}", Sandbox::load_for_spawn(&ws).unwrap_err()).contains("swarm-session-registry-domain"), "{domain}");
    }
}


#[test]
fn trusted_claude_settings_cannot_add_a_sandbox_exception() {
    use serde_json::json;
    let registries = ["registry.example.org".to_owned()];
    assert!(check_swarm_policy_value(&json!({ "sandbox": { "network": { "allowedDomains": registries } } }), &registries).is_ok());
    for settings in [
        json!({"sandbox":{"excludedCommands":["fixture"]}}),
        json!({"sandbox":{"enableWeakerNestedSandbox":true}}),
        json!({"sandbox":{"failIfUnavailable":false}}),
        json!({"sandbox":{"filesystem":{"allowRead":["/run/user/1000/bus"]}}}),
        json!({"sandbox":{"network":{"allowUnixSockets":["/tmp/example.sock"]}}}),
        json!({"sandbox":{"network":{"allowMachLookup":["fixture"]}}}),
        json!({"sandbox":{"network":{"allowLocalBinding":true}}}),
        json!({"sandbox":{"network":{"socksProxyPort":1080}}}),
        json!({"allowManagedHooksOnly":true}),
        json!({"env":{"CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS":"1"}}),
        json!({"sandbox":{"allowNestedUserNamespaces":true}}),
        json!({"sandbox":{"allowAppleEvents":true}}),
        json!({"sandbox":{"enableWeakerNetworkIsolation":true}}),
        json!({"sandbox":{"filesystem":{"disabled":true}}}),
        json!({"sandbox":{"allowUnsandboxedCommands":true}}),
        json!({"sandbox":{"enabled":false}}),
        json!({"sandbox":{"network":{"allowedDomains":["other.example.org"]}}}),
        json!({"sandbox":{"network":{"allowAllUnixSockets":true}}}),
        json!({"sandbox":{"network":{"strictAllowlist":false}}}),
        json!({"sandbox":{"network":{"httpProxyPort":3128}}}),
        json!({"permissions":{"allow":["WebFetch(domain:other.example.org)"]}}),
        json!({"disableAllHooks":true}),
    ] {
        assert!(check_swarm_policy_value(&settings, &registries).is_err(), "{settings}");
    }
}
