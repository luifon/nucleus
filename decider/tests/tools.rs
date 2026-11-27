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

fn deploy() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../tools/deploy")
}

/// The unit tools/deploy/setup-decider.sh installs: its own user, only its
/// state folder writable, hardened.
#[test]
fn the_unit_runs_as_its_own_user_on_loopback() {
    let unit = std::fs::read_to_string(deploy().join("decider.service.example")).unwrap();
    for want in [
        "User=__DEC_USER__",
        "ReadWritePaths=__DEC_STATE__",
        "NoNewPrivileges=yes",
        "PrivateTmp=yes",
        "ProtectSystem=strict",
        "Restart=always",
        "ProtectProc=invisible",
        "ExecStart=__DEC_LIB__/nucleus-decider serve --config __DEC_ETC__/decider.toml",
    ] {
        assert!(unit.contains(want), "{want}");
    }
}

/// The TLS front forwards exactly the decider's routes: every route of the
/// router is in the front's configuration, and the front names no other.
#[test]
fn the_front_allows_exactly_the_deciders_routes() {
    let server = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/server.rs")).unwrap();
    let routes: Vec<&str> = server
        .split(".route(\"")
        .skip(1)
        .map(|r| r.split('"').next().unwrap())
        .collect();
    assert_eq!(routes.len(), 4, "{routes:?}");
    let front = std::fs::read_to_string(deploy().join("decider-tls.Caddyfile.example")).unwrap();
    let named: Vec<&str> = front
        .lines()
        .map(str::trim)
        .filter_map(|l| l.strip_prefix("path "))
        .flat_map(|l| l.split_whitespace())
        .collect();
    let mut a = routes.clone();
    let mut b = named.clone();
    a.sort();
    b.sort();
    assert_eq!(a, b);
    for no in ["auto_https off", "admin unix/", "max_size __MAX_BODY__"] {
        assert!(front.contains(no), "{no}");
    }
    assert!(!front.lines().any(|l| l.trim_start().starts_with("log")), "no access log");
}
