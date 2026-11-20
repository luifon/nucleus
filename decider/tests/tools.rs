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

/// D-S1.1 and the task: the decider depends on nothing of nucleus-core.
#[test]
fn the_decider_does_not_depend_on_nucleus_core() {
    for manifest in ["Cargo.toml", "../swarm/proto/Cargo.toml"] {
        let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(manifest)).unwrap();
        let deps = text.split("[dependencies]").nth(1).unwrap().split("\n[").next().unwrap();
        for forbidden in ["nucleus-core", "sqlx", "reqwest", "reminders"] {
            assert!(!deps.contains(forbidden), "{manifest} depends on {forbidden}");
        }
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
