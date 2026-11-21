//! The files under tools/decider/ and the crate's dependency rule.

use std::path::Path;

fn tools() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../tools/decider")
}

#[test]
fn the_example_settings_parse() {
    let c = nucleus_decider::config::Config::load(&tools().join("decider.toml.example")).unwrap();
    assert_eq!(c.list.len(), 2);
    assert_eq!(c.timing.validity, std::time::Duration::from_secs(60));
}

/// D-S1.1 and the task (review S1-05): nothing in the decider's resolved
/// dependency graph (Cargo.lock, followed from nucleus-decider through
/// every dependency, path crates included) is nucleus-core or reminders.
/// S13 adds reqwest for Web Push and sqlx for its unique delivery index.
#[test]
fn the_decider_does_not_depend_on_nucleus_core() {
    let lock = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.lock")).unwrap();
    let mut deps: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for pkg in lock.split("[[package]]").skip(1) {
        let name = pkg.lines().find_map(|l| l.strip_prefix("name = \"")).map(|l| l.trim_end_matches('"').to_string()).unwrap();
        let list: Vec<String> = pkg
            .split("dependencies = [")
            .nth(1)
            .map(|d| d.split(']').next().unwrap().lines().filter_map(|l| l.trim().strip_prefix('"')).map(|l| l.split([' ', '"']).next().unwrap().to_string()).collect())
            .unwrap_or_default();
        deps.entry(name).or_default().extend(list);
    }
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec!["nucleus-decider".to_string()];
    while let Some(n) = stack.pop() {
        if !seen.insert(n.clone()) {
            continue;
        }
        stack.extend(deps.get(&n).cloned().unwrap_or_default());
    }
    assert!(seen.contains("swarm-proto") && seen.contains("axum"), "the graph was read");
    for forbidden in ["nucleus-core", "reminders"] {
        assert!(!seen.contains(forbidden), "the decider's closure contains {forbidden}");
    }
}

/// The install script is never run by a test with --apply; its dry run
/// prints every step and changes nothing.
#[test]
fn the_install_script_dry_run_prints_the_steps() {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("nucleus-decider");
    std::fs::write(&bin, "binary").unwrap();
    let out = std::process::Command::new("bash")
        .arg(tools().join("install.sh"))
        .args(["--binary", bin.to_str().unwrap(), "--config"])
        .arg(tools().join("decider.toml.example"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    for want in [
        "would run: useradd --system",
        "would run: install -o root -g root -m 0755",
        "/etc/nucleus-decider/decider.toml",
        "would run: install -d -o nucleus-decider -g nucleus-decider -m 0700 /var/lib/nucleus-decider",
        "keygen --config",
        "init --config",
        "/etc/systemd/system/nucleus-decider.service",
        "would run: systemctl enable --now nucleus-decider",
        "does not change the proxy",
    ] {
        assert!(text.contains(want), "missing {want:?} in:\n{text}");
    }
    assert!(!text.contains("+ "), "nothing ran");
    // --apply without root is refused before any step.
    // SAFETY: getuid has no preconditions.
    if unsafe { libc_getuid() } != 0 {
        let out = std::process::Command::new("bash")
            .arg(tools().join("install.sh"))
            .args(["--apply", "--binary", bin.to_str().unwrap(), "--config"])
            .arg(tools().join("decider.toml.example"))
            .output()
            .unwrap();
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("needs root"));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("+ "));
    }
}

extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

#[test]
fn the_unit_runs_as_its_own_user_on_loopback() {
    let unit = std::fs::read_to_string(tools().join("nucleus-decider.service.example")).unwrap();
    for want in ["User=nucleus-decider", "ReadWritePaths=/var/lib/nucleus-decider", "NoNewPrivileges=yes", "ExecStart=/usr/local/bin/nucleus-decider serve"] {
        assert!(unit.contains(want), "{want}");
    }
}
