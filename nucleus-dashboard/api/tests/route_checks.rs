//! Every route of the dashboard is added through `route_policy::Routes`
//! (dashboard access, ruled 2026-11-20), which gives it a class and the
//! class's layer. This test reads the API sources and fails for a route,
//! nested service, route service or fallback added in any other way. The
//! only exceptions are the static page in `lib.rs` (`/assets` and the SPA
//! fallback, recorded as open with `route_policy::record_static`).
//! `tests/route_classes.rs` requests every recorded route.

use std::path::{Path, PathBuf};

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// The text before the first test module (`#[cfg(test)]` followed by
/// `mod`): test routers are not served.
fn non_test(text: &str) -> String {
    // S3 fix round, DG-4r: by the parsed structure (every test item blanked
    // wherever it is; lines kept), not a cut at the first test module.
    nucleus_core::source_scan::production(text).unwrap_or_else(|e| panic!("a source file does not parse: {e}"))
}

/// The lines of `text` (outside test modules) that add a route, a nested
/// service, a route service or a fallback without the class helper:
/// (line number, form, line).
fn plain_forms(text: &str) -> Vec<(usize, &'static str, String)> {
    let mut out = Vec::new();
    for (n, line) in non_test(text).lines().enumerate() {
        let code = nucleus_core::source_scan::code_of(line);
        for form in [".route(", ".nest_service(", ".route_service(", ".fallback(", ".fallback_service("] {
            if code.contains(form) {
                out.push((n + 1, form, line.trim().to_string()));
            }
        }
    }
    out
}

#[test]
fn every_route_is_added_through_the_class_helper() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&src, &mut files);
    let mut bad = Vec::new();
    let mut seen_lib_static = 0;
    for f in &files {
        let name = f.file_name().unwrap().to_string_lossy().to_string();
        if name == "route_policy.rs" || name == "tests.rs" || name.ends_with("_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(f).unwrap();
        for (n, form, line) in plain_forms(&text) {
            let is_lib_static = name == "lib.rs" && ((form == ".nest_service(" && line.contains("\"/assets\"")) || form == ".fallback(");
            if is_lib_static {
                seen_lib_static += 1;
            } else {
                bad.push(format!("{}:{n}: {line}", f.strip_prefix(&src).unwrap().display()));
            }
        }
    }
    assert!(bad.is_empty(), "routes added outside route_policy::Routes (no class):\n{}", bad.join("\n"));
    assert_eq!(seen_lib_static, 2, "the static page's /assets and fallback are found (the scan reads lib.rs)");
}

/// Review mutation MA4: every form that escaped the earlier source parser
/// is found by this scan (a route through `any` or `on`, `route_service`, a
/// constant path, a router merged from another file, which adds its routes
/// with `.route(` in that file). A handler that calls the gate without
/// refusing no longer matters: the class's layer decides, not the handler.
#[test]
fn the_scan_finds_every_form_of_mutation_ma4() {
    for text in [
        "pub fn router() -> Router {\n    Router::new().route(\"/scratch\", axum::routing::any(turns))\n}\n",
        "pub fn router() -> Router {\n    Router::new().route(\"/scratch\", axum::routing::on(MethodFilter::POST, turns))\n}\n",
        "pub fn router() -> Router {\n    Router::new().route_service(\"/scratch\", post(turns))\n}\n",
        "pub fn router() -> Router {\n    Router::new().route(SCRATCH_PATH, post(turns))\n}\n",
        "pub fn sub_router() -> Router {\n    Router::new()\n        .route(\"/x\", post(h))\n}\n",
        "pub fn router() -> Router {\n    Router::new().nest_service(\"/f\", ServeDir::new(\"d\"))\n}\n",
        "pub fn router() -> Router {\n    Router::new().fallback_service(ServeDir::new(\"d\"))\n}\n",
    ] {
        assert_eq!(plain_forms(text).len(), 1, "not found: {text}");
    }
    // Routes added through the helper and test modules are not flagged.
    let ok = "pub fn router() -> Router {\n    Routes::new(PREFIX, g).act(Post, \"/x\", h).finish()\n}\n#[cfg(test)]\nmod tests { fn t() { Router::new().route(\"/y\", get(h)); } }\n";
    assert!(plain_forms(ok).is_empty());
}
