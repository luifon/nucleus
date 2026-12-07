//! ADR-043: the window supervisor runs from the previous generation and
//! reports a failing candidate for the operator to handle.
//!
//! The previous generation is this crate's real `nucleus` binary; the
//! candidate is a shell script that answers the install's questions
//! (`--version`, `schema-versions`, `stores migrate`) and then fails as a service: it exits at
//! once, or it hangs. The install runs as `nucleus generations install`
//! against a temporary workspace root, so the supervisor is started by the
//! real detached launcher. Code signing, service restarts and alert channels
//! are off in that root's `nucleus.toml`; nothing touches launchd, the
//! checkout's binary or its databases.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A home folder for every binary these tests start: a restore starts a new
/// authorization epoch, whose marker carries a MAC under the epoch key in
/// `$HOME/.config/nucleus`. The operator's own key is never
/// created or read by a test.
fn test_home() -> &'static Path {
    static HOME: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let h = std::env::temp_dir().join(format!("nucleus-generations-it-home-{}", std::process::id()));
        std::fs::create_dir_all(&h).unwrap();
        h
    })
}

/// `Command::new(program)` with the test home.
fn bin_cmd(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(program);
    c.env("HOME", test_home());
    c
}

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

    let schemas = bin_cmd(real_bin()).arg("schema-versions").output().unwrap();
    assert!(schemas.status.success());
    let json = String::from_utf8(schemas.stdout).unwrap();
    let cand = t.path().join("candidate");
    std::fs::write(
        &cand,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'nucleus candidate' ;;\n  schema-versions) echo '{}' ;;\n  stores) [ \"$2\" = migrate ] ;;\n  *) {service_body} ;;\nesac\n",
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
    let out = Command::new("ps").args(["-axww", "-o", "command="]).output().unwrap();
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

    let mut install = bin_cmd(real_bin())
        .args(["generations", "install", "--binary"])
        .arg(&cand)
        .arg("--root")
        .arg(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut seen = Vec::new();
    loop {
        seen.extend(supervisors(root));
        let status = window_status(root);
        if status.as_deref() == Some("abandoned") || install.try_wait().unwrap().is_some_and(|s| !s.success()) {
            break;
        }
        assert!(Instant::now() < deadline, "window did not close; window status {status:?}; supervisor log:\n{}",
            std::fs::read_to_string(root.join("generations/supervisor.log")).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = install.wait_with_output().unwrap();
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

    for cmd in &seen {
        assert!(cmd.starts_with(&sup_bin.display().to_string()), "the supervisor runs {cmd}, not the previous generation's copy");
    }
    assert_eq!(sha(&root.join("target/release/nucleus")), sha(&cand), "the candidate stays installed");
    let alerts = std::fs::read_to_string(root.join("generations/alerts.log")).unwrap();
    assert!(alerts.contains(":failed:"), "{alerts}");
    assert_eq!(alerts.lines().count(), 1, "{alerts}");
    assert!(alerts.contains("rollback --root"), "{alerts}");

    // The supervisor ends with the window.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !supervisors(root).is_empty() {
        assert!(Instant::now() < deadline, "the supervisor did not exit");
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = bin_cmd(&sup_bin)
        .args(["rollback", "--yes", "--root"])
        .arg(root)
        .env("NUCLEUS_SESSION", "whatsapp")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && stderr.contains("operator's own terminal"), "{stderr}");
    assert_eq!(sha(&root.join("target/release/nucleus")), sha(&cand), "a session cannot roll the candidate back");
}

#[test]
fn a_candidate_that_exits_at_once_stays_installed_after_checks_fail() {
    run_case("4s", "2s", "exit 1");
}

#[test]
fn a_candidate_that_hangs_stays_installed_after_checks_fail() {
    run_case("4s", "1s", "sleep 600");
}

// ── review r3 H1 / L2: the real binary as the rollback target ──────────────

/// The real binary reads the exact probe this build writes, and refuses a
/// probe with a field it does not know, of another protocol, or with a
/// journal of the earlier protocol.
#[test]
fn r3_h1_the_real_target_reads_this_builds_state_and_refuses_newer_state() {
    let t = tempfile::tempdir().unwrap();
    let cfg = nucleus_core::config::GenerationsConfig::default();
    let files = generations::protocol::samples(t.path(), &cfg);
    let accepts = |dir: &Path| {
        let out = bin_cmd(real_bin()).args(["generations", "accepts-state", "--dir"]).arg(dir).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_string(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    let ok = t.path().join("ok");
    generations::protocol::write_probe(&ok, &files).unwrap();
    let (good, stdout, stderr) = accepts(&ok);
    assert!(good, "{stderr}");
    assert_eq!(stdout, format!("ok {}", generations::store::PROTOCOL));

    let mut newer = files.clone();
    let i = newer.iter().position(|f| f.0 == "settings.json").unwrap();
    newer[i].2.as_object_mut().unwrap().insert("added_setting".into(), serde_json::json!("1s"));
    let d = t.path().join("newer");
    generations::protocol::write_probe(&d, &newer).unwrap();
    let (good, _, stderr) = accepts(&d);
    assert!(!good && stderr.contains("added_setting"), "{stderr}");

    let mut older = files.clone();
    let i = older.iter().position(|f| f.0 == "txn-rollback-applying.json").unwrap();
    older[i].2.as_object_mut().unwrap().remove("protocol");
    let d = t.path().join("older");
    generations::protocol::write_probe(&d, &older).unwrap();
    let (good, _, stderr) = accepts(&d);
    assert!(!good && stderr.contains("protocol 2 or earlier"), "{stderr}");
}

struct ObstructStateAtRename(PathBuf);
impl generations::deps::Verifier for ObstructStateAtRename {
    fn verify(&self, _: &Path) -> anyhow::Result<()> {
        let _ = std::fs::remove_file(&self.0);
        std::fs::create_dir_all(self.0.join("obstruction"))?;
        Ok(())
    }
}
struct NoLaunch;
impl generations::deps::Launcher for NoLaunch {
    fn start_supervisor(&self, _: &Path, _: &generations::store::Layout) -> anyhow::Result<()> {
        Ok(())
    }
    fn start_guard(&self, _: &generations::store::Layout, _: &str, _: &nucleus_core::restore_gate::GateProc) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The install is interrupted right after the binary rename. A rollback
/// target that understands the migrating phase can complete the journal
/// and then supervise and report the failing candidate.
#[test]
fn r3_l2_the_real_target_completes_an_interrupted_install_and_reports_failure() {
    let (r, cand) = setup("4s", "2s", "exit 1");
    let root = &r.root;
    let known_good = sha(&root.join("target/release/nucleus"));
    let cfg = nucleus_core::config::load_generations(root).unwrap();
    let l = generations::store::Layout::new(root, &cfg.dir_path(root));
    let alerter = generations::deps::ChannelAlerter { root: root.clone(), log: l.alerts_log(), channels: vec![] };
    let verifier = ObstructStateAtRename(l.state_path());
    let deps = generations::deps::Deps { verifier: &verifier, services: &generations::deps::NoRestart, alerter: &alerter, launcher: &NoLaunch, processes: &generations::deps::ProcessTable };
    let e = generations::install::install(&l, &cfg, &deps, &generations::install::Args { binary: cand.clone(), ..Default::default() }).unwrap_err();
    assert!(format!("{e:#}").contains("store migration is pending"), "{e:#}");
    assert!(l.txn_path().exists(), "the journal waits");
    assert_eq!(sha(&root.join("target/release/nucleus")), sha(&cand), "renamed before the interruption");
    std::fs::remove_dir_all(l.state_path()).unwrap();

    let sup = l.supervisor_bin();
    assert_eq!(sha(&sup), known_good, "the supervisor copy is the target");
    let out = bin_cmd(&sup).args(["generations", "supervise", "--root"]).arg(root).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!l.txn_path().exists(), "the target completed this build's journal");
    assert_eq!(window_status(root).as_deref(), Some("abandoned"));
    assert_eq!(sha(&root.join("target/release/nucleus")), sha(&cand));
}

/// With a real previous build (set `NUCLEUS_PREV_BIN` to a `nucleus`
/// binary built from an earlier commit): this build is installed over it
/// only when that build can supervise its window; otherwise the install is
/// refused and the fixed path keeps the previous build.
#[test]
#[ignore]
fn r3_h1_install_over_a_real_previous_build() {
    let Ok(prev) = std::env::var("NUCLEUS_PREV_BIN") else { return };
    let (r, _) = setup("1h", "2s", "exit 0");
    let root = &r.root;
    std::fs::copy(&prev, root.join("target/release/nucleus")).unwrap();
    let before = sha(&root.join("target/release/nucleus"));
    let accepts = bin_cmd(&prev)
        .args(["generations", "protocol"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == generations::store::PROTOCOL.to_string())
        .unwrap_or(false);
    let out = bin_cmd(real_bin()).args(["generations", "install", "--binary"]).arg(real_bin()).arg("--root").arg(root).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if accepts {
        assert!(out.status.success(), "{stderr}");
    } else {
        assert!(!out.status.success(), "the install over an incompatible supervisor is refused");
        assert!(stderr.contains("--without-window"), "{stderr}");
        assert_eq!(sha(&root.join("target/release/nucleus")), before, "nothing was installed");
        assert!(window_status(root).is_none());
        let out = bin_cmd(real_bin())
            .args(["generations", "install", "--without-window", "--binary"])
            .env("NUCLEUS_EXTERNAL_RETURN_BACKUP", "1")
            .arg(real_bin())
            .arg("--root")
            .arg(root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(sha(&root.join("target/release/nucleus")), sha(&real_bin()));
    }
}
