//! Review C12-02: every dashboard API route that changes state, with the
//! check it has. The test reads the handler sources: each `post`, `put`,
//! `delete` or `patch` route's handler must call the operator gate
//! (`gate.check(`, ADR-040 §6: an unlock cookie issued after a TOTP or
//! passkey confirmation, which a local process does not have), or be one of
//! the gate's own routes, or be listed below as same-origin only (the open
//! item in the implementation notes, "Packages C12 and C13, fix round": any
//! local process can call those). A new route that is in no list fails.

use std::collections::BTreeSet;
use std::path::Path;

/// The gate's own routes: they create or end the unlock.
const GATE_OWN: &[&str] = &[
    "approvals:/unlock",
    "approvals:/lock",
    "approvals:/passkey/options",
    "approvals:/passkey/unlock",
    "approvals:/passkey/register/options",
    "approvals:/passkey/register",
];

/// Routes that check only the browser headers (`same_origin` /
/// `cross_site_reason`, which a client that sends no such header passes):
/// callable by any local process. The operator's open item.
const SAME_ORIGIN_ONLY: &[&str] = &[
    "tasks:/cancel",
    "skills:/suggestions/reject",
    "skills:/suggestions/edit",
    "work:/reply",
    "work:/answer",
    "work:/viewed",
    "work:/approve-plan",
    "work:/cancel",
    "work:/retry",
    "work:/release",
];

/// Routes with no check at all: callable by any local process. The
/// operator's open item.
const NO_CHECK: &[&str] = &[
    "reminders:/pause",
    "reminders:/resume",
    "reminders:/cancel",
    "reminders:/set-title",
    "skills:/move",
    "skills:/archive",
    "skills:/restore",
    "skills:/delete",
    "news:/vote",
    "news:/open",
    "usage:/refresh",
    "chat:/chats",
    "chat:/chats/{id}",
    "chat:/chats/{id}/messages",
];

fn handlers_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/handlers")
}

/// The body of `fn <name>(` in `src` (to the next top-level `fn`).
fn body<'a>(src: &'a str, name: &str) -> Option<&'a str> {
    let start = [format!("async fn {name}("), format!("fn {name}(")].iter().find_map(|p| src.find(p.as_str()))?;
    let rest = &src[start + 3..];
    let end = ["\nasync fn ", "\npub async fn ", "\nfn ", "\npub fn ", "\n#[cfg(test)]"].iter().filter_map(|p| rest.find(p)).min().unwrap_or(rest.len());
    Some(&rest[..end])
}

fn read(module: &str, file_hint: &str) -> String {
    let dir = handlers_dir();
    let mut text = String::new();
    for candidate in [dir.join(format!("{file_hint}.rs")), dir.join(module).join(format!("{file_hint}.rs"))] {
        if let Ok(t) = std::fs::read_to_string(&candidate) {
            text.push_str(&t);
        }
    }
    text
}

#[test]
fn every_state_changing_route_has_the_gate_or_is_listed() {
    let route = regex::Regex::new(r#"\.route\(\s*"([^"]+)",\s*([^)]*\)(?:\.[a-z]+\([^)]*\))*)\s*\)"#).unwrap();
    let method = regex::Regex::new(r"(post|put|delete|patch)\(([A-Za-z_:]+)\)").unwrap();
    let mut seen = BTreeSet::new();
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(handlers_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let module = path.file_stem().unwrap().to_string_lossy().to_string();
        let src = std::fs::read_to_string(&path).unwrap();
        for cap in route.captures_iter(&src) {
            let (p, methods) = (&cap[1], &cap[2]);
            for m in method.captures_iter(methods) {
                let handler = &m[2];
                let key = format!("{module}:{p}");
                seen.insert(key.clone());
                let (file, name) = match handler.rsplit_once("::") {
                    Some((f, n)) => (f.to_string(), n.to_string()),
                    None => (module.clone(), handler.to_string()),
                };
                let text = if file == module { src.clone() } else { read(&module, &file) };
                let b = body(&text, &name).unwrap_or_else(|| panic!("handler {handler} of {key} not found"));
                // The broker's routes call the gate through `allowed`.
                let gated = b.contains("gate.check(") || b.contains("allowed(&s");
                let headers = b.contains("same_origin(") || b.contains("cross_site_reason(");
                let same = SAME_ORIGIN_ONLY.contains(&key.as_str());
                let none = NO_CHECK.contains(&key.as_str());
                let own = GATE_OWN.contains(&key.as_str());
                if gated && (same || none) {
                    missing.push(format!("{key} has the gate: remove it from its list"));
                }
                if same && !headers {
                    missing.push(format!("{key} is listed as same-origin but has no header check"));
                }
                if none && headers {
                    missing.push(format!("{key} is listed as unchecked but checks the headers"));
                }
                if !gated && !same && !none && !own {
                    missing.push(format!("{key} ({handler}) changes state without the operator gate"));
                }
            }
        }
    }
    assert!(missing.is_empty(), "{missing:#?}");
    for k in SAME_ORIGIN_ONLY.iter().chain(NO_CHECK).chain(GATE_OWN) {
        assert!(seen.contains(*k), "{k} is listed but no longer a route");
    }
    // The routes that start or approve work in the operator's name.
    for k in ["work:/start", "skills:/suggestions/accept", "approvals:/decide", "agents:/knowledge/accept"] {
        assert!(seen.contains(k) && !SAME_ORIGIN_ONLY.contains(&k), "{k}");
    }
}
