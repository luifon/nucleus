//! Every route of the dashboard API with the check it has (the ruling on
//! the dashboard's routes, after review C12-02). The test reads the handler
//! sources: for each `.route("<path>", <methods>)` it finds every method
//! (`get`, `post`, `put`, `delete`, `patch`) and its handler. A method is
//! gated when its handler calls the operator gate (`gate.check(`, or the
//! broker's `allowed(&s`), or when the method router carries the gate layer
//! (`route_layer(... operator_gate::require)`). Every route that is not
//! gated must be in `route_policy::OPEN_ROUTES` with its group; a
//! state-changing method that is not gated fails unless its route is one of
//! the gate's own routes.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use nucleus_dashboard::route_policy::{Group, OPEN_ROUTES};

fn handlers_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/handlers")
}

/// The text from `open` (an opening parenthesis) to its matching close.
fn balanced(s: &str, open: usize) -> &str {
    let mut depth = 0;
    for (i, c) in s[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return &s[open..open + i + 1];
                }
            }
            _ => {}
        }
    }
    &s[open..]
}

/// The top-level calls of a method-router expression: `post(h).route_layer(x).get(g)`
/// gives [("post","h"), ("route_layer","x"), ("get","g")].
fn calls(expr: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    let b = expr.as_bytes();
    while i < b.len() {
        let start = i;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b':') {
            i += 1;
        }
        let name = expr[start..i].rsplit("::").next().unwrap_or("").to_string();
        if i < b.len() && b[i] == b'(' {
            let args = balanced(expr, i);
            out.push((name, args[1..args.len() - 1].trim().to_string()));
            i += args.len();
        } else {
            i += 1;
        }
    }
    out
}

/// The body of `fn <name>(` in `src`, to the next item.
fn body<'a>(src: &'a str, name: &str) -> Option<&'a str> {
    let start = [format!("async fn {name}("), format!("fn {name}(")].iter().find_map(|p| src.find(p.as_str()))?;
    let rest = &src[start + 3..];
    let end = ["\nasync fn ", "\npub async fn ", "\npub(super) async fn ", "\npub(crate) async fn ", "\nfn ", "\npub fn ", "\n#[cfg(test)]", "\n/// "]
        .iter()
        .filter_map(|p| rest.find(p))
        .min()
        .unwrap_or(rest.len());
    Some(&rest[..end])
}

const METHODS: &[&str] = &["get", "post", "put", "delete", "patch"];

#[test]
fn every_route_is_gated_or_listed_with_a_reason() {
    let mut seen = BTreeSet::new();
    let mut problems = Vec::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(handlers_dir()).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "rs")).collect();
    files.sort();
    for path in files {
        let module = path.file_stem().unwrap().to_string_lossy().to_string();
        let full = std::fs::read_to_string(&path).unwrap();
        // Routes of the module, not of its inline test modules
        // (`#[cfg(test)]` followed by `mod <name> {`).
        let inline_tests = regex::Regex::new(r"\n#\[cfg\(test\)\]\n(pub(\(crate\))? )?mod \w+ \{").unwrap();
        let src = match inline_tests.find(&full) {
            Some(m) => full[..m.start()].to_string(),
            None => full.clone(),
        };
        // The module's sub-files (handlers/<module>/*.rs) hold some handlers.
        let mut all = full.clone();
        if let Ok(d) = std::fs::read_dir(handlers_dir().join(&module)) {
            for e in d {
                all.push_str(&std::fs::read_to_string(e.unwrap().path()).unwrap_or_default());
            }
        }
        // A router's shorthand for the gate layer: `let g = || ...operator_gate::require);`.
        let g_is_gate = src.lines().any(|l| l.trim_start().starts_with("let g = || axum::middleware::from_fn_with_state(") && l.contains("operator_gate::require"));
        let mut at = 0;
        while let Some(i) = src[at..].find(".route(") {
            let open = at + i + ".route".len();
            let call = balanced(&src, open);
            at = open + call.len();
            let inner = &call[1..call.len() - 1];
            let Some(q1) = inner.find('"') else { continue };
            let Some(q2) = inner[q1 + 1..].find('"') else { continue };
            let route_path = &inner[q1 + 1..q1 + 1 + q2];
            let expr = inner[q1 + 1 + q2 + 1..].trim_start_matches(|c: char| c == ',' || c.is_whitespace());
            let key = format!("{module}:{route_path}");
            seen.insert(key.clone());
            let listed = OPEN_ROUTES.iter().find(|o| o.route == key);
            let mut pending: Vec<(String, String)> = Vec::new();
            let mut gated_by_layer: Vec<String> = Vec::new();
            for (name, args) in calls(expr) {
                if METHODS.contains(&name.as_str()) {
                    pending.push((name, args));
                } else if name == "route_layer" && (args.contains("operator_gate::require") || (g_is_gate && args == "g()")) {
                    gated_by_layer.extend(pending.drain(..).map(|(m, _)| m));
                }
            }
            let mut methods: Vec<(String, bool)> = gated_by_layer.into_iter().map(|m| (m, true)).collect();
            for (m, handler) in pending {
                let name = handler.rsplit("::").next().unwrap_or(&handler).to_string();
                let b = body(&all, &name).unwrap_or_else(|| panic!("handler {handler} of {key} not found"));
                methods.push((m, b.contains("gate.check(") || b.contains("allowed(&s")));
            }
            for (m, gated) in methods {
                let writes = m != "get";
                match (gated, listed) {
                    (true, _) => {}
                    (false, None) => problems.push(format!("{key} ({m}) is neither gated nor in route_policy::OPEN_ROUTES")),
                    (false, Some(o)) if writes && o.group != Group::GateOwn => {
                        problems.push(format!("{key} ({m}) changes state without the operator gate"))
                    }
                    (false, Some(_)) => {}
                }
            }
        }
    }
    assert!(problems.is_empty(), "{problems:#?}");
    for o in OPEN_ROUTES {
        assert!(seen.contains(o.route), "{} is in OPEN_ROUTES but no longer a route", o.route);
        assert!(!o.reason.trim().is_empty(), "{} has no reason", o.route);
    }
}

/// The routes CLAUDE.md Rule 14 names ("never cancels, approves or
/// releases") and the other operator decisions are gated, not listed.
#[test]
fn the_decision_routes_are_not_open() {
    for k in [
        "work:/approve-plan",
        "work:/release",
        "work:/cancel",
        "work:/answer",
        "work:/reply",
        "work:/start",
        "work:/retry",
        "work:/viewed",
        "skills:/suggestions/accept",
        "agents:/knowledge/accept",
        "tasks:/cancel",
        "reminders:/cancel",
    ] {
        assert!(OPEN_ROUTES.iter().all(|o| o.route != k), "{k} is open");
    }
}
