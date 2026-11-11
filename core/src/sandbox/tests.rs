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
    cfg.npm_global = "/opt/npm/lib/node_modules".into();
    cfg.extra_write.interactive = vec!["~/nucleus-wt-target".into()];
    cfg.extra_write.code = vec!["~/.cache/code-only".into()];
    let sb = sandbox(&f, cfg);
    let nucleus_state = [s(&f.ws.join("memory")), s(&f.ws.join(".nucleus")), s(&f.vault), s(&f.tier2)];

    let i = sb.lists(WriteProfile::Interactive).allow_write;
    for e in nucleus_state.iter() {
        assert!(i.contains(e), "{e} in {i:?}");
    }
    for e in ["~/.cargo", "~/.rustup", "~/.npm", "/opt/npm/lib/node_modules", "~/nucleus-wt-target"] {
        assert!(i.contains(&e.to_string()), "{e} in {i:?}");
    }

    let a = sb.lists(WriteProfile::Agentic).allow_write;
    assert_eq!(a, nucleus_state.to_vec(), "agentic: Nucleus state only");

    let c = sb.lists(WriteProfile::Code).allow_write;
    assert!(c.contains(&"~/.cargo".to_string()) && c.contains(&"~/.cache/code-only".to_string()), "{c:?}");
    for e in nucleus_state.iter() {
        assert!(!c.contains(e), "code must not write {e}");
    }
    assert!(!c.contains(&"/opt/npm/lib/node_modules".to_string()), "code installs no global package");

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
    for e in [f.ws.join(".git/hooks"), f.ws.join(".git/config"), f.ws.join(".nucleus/.git/hooks"), f.ws.join(".nucleus/.git/config")] {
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

#[test]
fn every_session_profile_passes_its_sandbox_settings() {
    use crate::session_profile::{ProfileContext, SessionProfile, interactive_pool};
    let f = fixture();
    let claude = ctx_claude(sandbox(&f, SandboxConfig { enabled: true, ..Default::default() }));
    let ctx = ProfileContext { workspace_root: &f.ws, claude: &claude, tmux_session: "nucleus-test", agent_label: "test" };
    let expect = |profile: SessionProfile, want: WriteProfile| {
        let args = crate::claude_session::build_claude_args("sid", false, profile.spawn_options(), None);
        let v = settings_arg(&args).unwrap_or_else(|| panic!("no --settings in {args:?}"));
        assert_eq!(v, claude.sandbox.settings_value(want), "{}", want.as_str());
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
    let i = args.iter().position(|a| a == "--settings").unwrap();
    assert_eq!(args[i + 1], OFF_SETTINGS);
    // A literal SpawnOptions without a sandbox passes no --settings.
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
fn transcripts_are_read_with_their_commands_and_bots_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("-ws");
    std::fs::create_dir_all(&proj).unwrap();
    let now = chrono::Utc::now();
    let ts = now.to_rfc3339();
    let old = (now - chrono::Duration::days(30)).to_rfc3339();
    let body = |target: &str| format!("Operation not permitted\n<sandbox_violations>\ncp(7) deny(1) file-write-create {target}\n</sandbox_violations>");
    let lines = [
        transcript_line("assistant", &ts, serde_json::json!([{ "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "cp a ~/.local/bin/x" } }])),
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
    };
    let v = collect::collect(&opts).unwrap();
    assert_eq!(v.len(), 1, "{v:?}");
    assert_eq!(v[0].target, "/h/.local/bin/x");
    assert_eq!(v[0].command.as_deref(), Some("cp a ~/.local/bin/x"));
    assert_eq!(v[0].session, "operator");
    assert_eq!(v[0].source, Source::Block);
    opts.error_text = true;
    let v = collect::collect(&opts).unwrap();
    assert!(v.iter().any(|x| x.target == "/h/ro" && x.source == Source::ErrorText), "{v:?}");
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
        command: None,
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
    let off = Sandbox::for_settings(cfg.clone(), &f.ws, f.vault.clone(), f.tier2.clone()).unwrap();
    assert!(off.paths.is_none());
    assert_eq!(off.settings_json(WriteProfile::Agentic), OFF_SETTINGS);
    cfg.enabled = true;
    assert!(Sandbox::for_settings(cfg, &f.ws, f.vault.clone(), f.tier2.clone()).is_err());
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
}
