use super::*;

/// A valid table with two providers and a configured fallback.
fn table() -> ModelsConfig {
    toml::from_str(
        r#"
claude_code_fallback = "claude-opus-4-8"

[[provider]]
name = "anthropic"
runner = "claude-code"
main_vendor = true
no_training = { checked_on = "2026-11-20", source = "https://example.com/terms" }
allowed = ["claude-opus-4-8", "claude-sonnet-4-6"]
allow_default = true

[[provider]]
name = "anthropic-small"
runner = "claude-code"
main_vendor = false
no_training = { checked_on = "2026-11-20", source = "https://example.com/terms" }
allowed = ["claude-haiku-4-5"]
max_sessions = 1

"#,
    )
    .unwrap()
}

#[test]
fn a_valid_table_loads_and_an_absent_one_is_the_default() {
    assert_eq!(table().validate(), Ok(()));
    assert_eq!(ModelsConfig::default().validate(), Ok(()));
    // An unknown key is refused (the table is the operator's; a typo must
    // not pass unseen).
    assert!(toml::from_str::<ModelsConfig>("claude_code_fallbak = \"x\"").is_err());
}

#[test]
fn every_rule_refuses_with_its_named_text() {
    let refused = |edit: &dyn Fn(&mut ModelsConfig), rule: &str| {
        let mut t = table();
        edit(&mut t);
        let e = t.validate().expect_err(rule);
        assert!(e.to_string().starts_with(rule), "{rule}: {e}");
    };
    refused(&|t| t.providers[0].name = " ".into(), "models-provider-unnamed:");
    refused(&|t| { let p = t.providers[0].clone(); t.providers.push(p) }, "models-provider-twice:");
    refused(&|t| t.providers[1].runner = "other-program".into(), "models-runner-unknown:");
    // Codex runs task sessions without a window (ADR-049 C3).
    let mut t = table();
    t.providers[1].runner = "codex".into();
    assert_eq!(t.validate(), Ok(()));
    refused(&|t| t.providers[1].no_training = None, "models-no-training:");
    refused(&|t| t.providers[1].no_training.as_mut().unwrap().source = String::new(), "models-no-training:");
    refused(&|t| t.providers[1].no_training.as_mut().unwrap().checked_on = "20 Nov".into(), "models-bad-date:");
    refused(&|t| t.claude_code_fallback = Some("claude-haiku-4-6".into()), "models-fallback-not-allowed:");
}

#[test]
fn a_choice_is_recorded_in_links_and_read_back_exactly() {
    let links = vec![
        ("level".to_string(), "simple".to_string()),
        ("runner".to_string(), "claude-code".to_string()),
        ("model".to_string(), "claude-haiku-4-5".to_string()),
        ("provider".to_string(), "anthropic-small".to_string()),
    ];
    assert_eq!(recorded(&links), Ok(Some((RunnerId::ClaudeCode, Some("claude-haiku-4-5".to_string())))));
    let Chosen::Use(d) = choose_default(&[]) else { panic!("default choice") };
    assert_eq!(choose_default(&[skip_key(None, None)]), Chosen::UsedUp);
    assert_eq!(recorded(&d.links("hard")), Ok(Some((RunnerId::ClaudeCode, None))));
    assert_eq!(recorded(&[]), Ok(None));
    let l = |r: &str| vec![("runner".to_string(), r.to_string()), ("model".to_string(), "m".to_string())];
    // Codex runs task sessions without a window (ADR-049 C3).
    assert_eq!(recorded(&l("codex")), Ok(Some((RunnerId::Codex, Some("m".to_string())))));
    assert_eq!(recorded(&l("x")), Err(RecordedError::RunnerUnknown("x".into())));
}

#[test]
fn the_table_is_read_from_the_workspace_and_a_refused_one_is_an_error() {
    let d = tempfile::tempdir().unwrap();
    assert_eq!(table_at(d.path()).unwrap(), ModelsConfig::default());
    std::fs::write(d.path().join("nucleus.toml"), "[other]\nx = 1\n").unwrap();
    assert_eq!(table_at(d.path()).unwrap(), ModelsConfig::default());
    std::fs::write(d.path().join("nucleus.toml"), "[[models.level]]\nlevel = \"hard\"\nuse = [{ provider = \"p\" }]\n").unwrap();
    assert_eq!(table_at(d.path()).unwrap(), ModelsConfig::default());
}

/// The committed example's table loads and passes the rules.
#[test]
fn the_example_table_is_valid() {
    let example: toml::Value = toml::from_str(include_str!("../../../nucleus.toml.example")).unwrap();
    let t: ModelsConfig = example["models"].clone().try_into().unwrap();
    assert_eq!(t.validate(), Ok(()));
}

/// §4.2: "Nothing else in Nucleus names a model." No Rust or TypeScript
/// source outside this module names a model id. Exempt: this module and
/// its tests, every test (files named `tests.rs` or `*.test.ts(x)`, files
/// under a `tests/` folder, and the part of a Rust file from its first
/// `#[cfg(test)]` on, where its test module is), and the usage pricing
/// table (`core/src/usage/pricing.rs`), whose rows are prices per model as
/// the vendors publish them, not a choice of model.
/// A model id: a full id of a vendor, or a Claude Code alias given to
/// `--model` (review C2-06).
fn model_id() -> regex::Regex {
    regex::Regex::new(
        r"(claude-(opus|sonnet|haiku|fable)-[0-9]|claude-[0-9]([.-][0-9])*-(opus|sonnet|haiku|instant)|claude-[0-9]\.[0-9]|gpt-[0-9]|gemini-[0-9]|codex-mini|\bo[0-9]-(mini|pro)\b|--model[ =](opus|sonnet|haiku|fable)\b|^(opus|sonnet|haiku|fable)$)",
    )
    .unwrap()
}

/// The names C2 removed (rule 9 of the plan: a return would be a defect).
fn removed_names() -> regex::Regex {
    regex::Regex::new(r"session_for_level|NUCLEUS_CLAUDE_FALLBACK_MODEL").unwrap()
}

/// Whether `attrs` hold a `#[cfg(...)]` that names `test` without `not`.
fn is_test_cfg(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("cfg") && {
            let t = a.meta.require_list().map(|l| l.tokens.to_string()).unwrap_or_default();
            t.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| w == "test") && !t.contains("not")
        }
    })
}

/// Removes every item, impl item and trait item marked `#[cfg(test)]`, at
/// any depth (the item the attribute applies to, not the rest of the file).
struct DropTests;

impl syn::visit_mut::VisitMut for DropTests {
    fn visit_file_mut(&mut self, f: &mut syn::File) {
        f.items.retain(|i| !is_test_cfg(item_attrs(i)));
        syn::visit_mut::visit_file_mut(self, f);
    }
    fn visit_item_mod_mut(&mut self, m: &mut syn::ItemMod) {
        if let Some((_, items)) = &mut m.content {
            items.retain(|i| !is_test_cfg(item_attrs(i)));
        }
        syn::visit_mut::visit_item_mod_mut(self, m);
    }
    fn visit_item_impl_mut(&mut self, i: &mut syn::ItemImpl) {
        i.items.retain(|x| match x {
            syn::ImplItem::Fn(f) => !is_test_cfg(&f.attrs),
            syn::ImplItem::Const(c) => !is_test_cfg(&c.attrs),
            syn::ImplItem::Type(t) => !is_test_cfg(&t.attrs),
            _ => true,
        });
        syn::visit_mut::visit_item_impl_mut(self, i);
    }
    fn visit_block_mut(&mut self, b: &mut syn::Block) {
        b.stmts.retain(|s| !matches!(s, syn::Stmt::Item(i) if is_test_cfg(item_attrs(i))));
        syn::visit_mut::visit_block_mut(self, b);
    }
}

fn item_attrs(i: &syn::Item) -> &[syn::Attribute] {
    use syn::Item::*;
    match i {
        Const(x) => &x.attrs,
        Enum(x) => &x.attrs,
        ExternCrate(x) => &x.attrs,
        Fn(x) => &x.attrs,
        ForeignMod(x) => &x.attrs,
        Impl(x) => &x.attrs,
        Macro(x) => &x.attrs,
        Mod(x) => &x.attrs,
        Static(x) => &x.attrs,
        Struct(x) => &x.attrs,
        Trait(x) => &x.attrs,
        TraitAlias(x) => &x.attrs,
        Type(x) => &x.attrs,
        Union(x) => &x.attrs,
        Use(x) => &x.attrs,
        _ => &[],
    }
}

/// The model ids and removed names in the production code of one Rust
/// source text: every string literal (doc comments included, macro
/// arguments included) and identifier outside the test items.
fn rust_findings(text: &str) -> Result<Vec<String>, String> {
    let mut f = syn::parse_file(text).map_err(|e| format!("not parsed: {e}"))?;
    syn::visit_mut::VisitMut::visit_file_mut(&mut DropTests, &mut f);
    let (id, removed) = (model_id(), removed_names());
    let mut out = Vec::new();
    fn walk(ts: proc_macro2::TokenStream, id: &regex::Regex, removed: &regex::Regex, out: &mut Vec<String>) {
        for t in ts {
            match t {
                proc_macro2::TokenTree::Group(g) => walk(g.stream(), id, removed, out),
                proc_macro2::TokenTree::Literal(l) => {
                    let s = l.to_string();
                    let inner = s.trim_start_matches(['r', 'b', '#']).trim_end_matches('#').trim_matches('"');
                    if inner.lines().any(|x| id.is_match(x.trim())) || removed.is_match(inner) {
                        out.push(s);
                    }
                }
                proc_macro2::TokenTree::Ident(i) => {
                    if removed.is_match(&i.to_string()) {
                        out.push(i.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    walk(quote::ToTokens::into_token_stream(f), &id, &removed, &mut out);
    Ok(out)
}

/// The model ids in a text file that is not Rust (TypeScript, scripts,
/// templates). `nucleus.toml.example` is read outside its `[models]`
/// tables, which are the table's own documentation.
fn text_findings(rel: &str, text: &str) -> Vec<String> {
    let (id, removed) = (model_id(), removed_names());
    let mut in_models = false;
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if rel == "nucleus.toml.example" {
            let t = line.trim_start_matches(['#', ' ']);
            if t.starts_with('[') {
                in_models = t.starts_with("[models") || t.starts_with("[[models");
            }
            if in_models {
                continue;
            }
        }
        if id.is_match(line) || removed.is_match(line) {
            out.push(format!("{rel}:{}: {}", n + 1, line.trim()));
        }
    }
    out
}

/// The repository-wide rule (review C2-06): no production source outside
/// the pricing table names a model. Rust files are parsed and only their
/// `#[cfg(test)]` items are left out; TypeScript, shell and JavaScript
/// scripts, `*.example` templates and `tools/jobs.toml` are read whole,
/// except test files.
#[test]
fn no_source_outside_the_table_names_a_model() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
    let exempt = ["core/src/usage/pricing.rs"];
    let skip_dirs = ["target", "node_modules", ".git", "dist", "generated", ".nucleus", "memory", "docs"];
    let mut found = Vec::new();
    let mut scanned = 0;
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if !skip_dirs.contains(&name.as_str()) && name != "tests" {
                    stack.push(p);
                }
                continue;
            }
            let rel = p.strip_prefix(&root).unwrap().to_string_lossy().into_owned();
            if name == "tests.rs" || name.contains(".test.") || name.ends_with(".d.ts") || exempt.contains(&rel.as_str()) {
                continue;
            }
            let rust = name.ends_with(".rs");
            let text_kind = [".ts", ".tsx", ".sh", ".mjs", ".js", ".cjs", ".example"].iter().any(|x| name.ends_with(x)) || rel == "tools/jobs.toml";
            if !(rust || text_kind) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&p) else { continue };
            scanned += 1;
            if rust {
                match rust_findings(&text) {
                    Ok(f) => found.extend(f.into_iter().map(|x| format!("{rel}: {x}"))),
                    Err(e) => found.push(format!("{rel}: {e}")),
                }
            } else {
                found.extend(text_findings(&rel, &text));
            }
        }
    }
    assert!(scanned > 100, "the scan read {scanned} files");
    assert!(found.is_empty(), "a model id outside the table:\n{}", found.join("\n"));
}

/// The scan's own cases: the reviewer's mutation M1 (a model id in
/// production code after a `#[cfg(test)]` helper) is found; test items are
/// left out by structure; aliases after `--model` count.
#[test]
fn the_scan_reads_production_code_after_a_test_helper() {
    let src = r#"
        fn a() {}
        #[cfg(test)]
        pub(crate) fn helper() -> &'static str { "claude-opus-4-8" }
        #[cfg(test)]
        mod tests { #[test] fn t() { let _ = "claude-sonnet-4-6"; } }
        impl X {
            #[cfg(test)]
            fn only_in_tests() { let _ = "gpt-5"; }
            fn drive_session() { let _m1 = "claude-opus-4-8"; }
        }
        fn args() -> Vec<String> { vec!["--model".into(), format!("{}", "opus")] }
        /// Mentions claude-3-5-sonnet in a doc comment.
        fn documented() {}
    "#;
    let f = rust_findings(src).unwrap();
    assert_eq!(f.len(), 3, "{f:?}");
    assert!(f[0].contains("claude-opus-4-8") && f[1] == "\"opus\"" && f[2].contains("claude-3"), "{f:?}");
    assert_eq!(text_findings("x.sh", "claude --model sonnet -p hi\n").len(), 1);
    assert!(text_findings("nucleus.toml.example", "# [[models.provider]]\n# allowed = [\"claude-opus-4-8\"]\n# [other]\n").is_empty());
}

#[test]
fn a_refusal_is_read_from_the_error_text_by_its_code_owned_prefix() {
    assert_eq!(ChoiceRefusal::of(&unavailable_text(Some("m"))), Some(ChoiceRefusal::Unavailable));
    assert_eq!(ChoiceRefusal::of(&differs_text("a", "b")), Some(ChoiceRefusal::Unavailable));
    // Review C2F-02: the prefix counts only at the start of the error; a
    // session's own text further in never makes a failure "not an attempt".
    assert_eq!(ChoiceRefusal::of(&format!("API Error: 500\n{}", unavailable_text(Some("x")))), None);
    assert_eq!(ChoiceRefusal::of(&format!("spawning session (task): {}", unavailable_text(None))), None);
    assert_eq!(ChoiceRefusal::of("task-choice-on-node: …"), Some(ChoiceRefusal::OnNode));
    assert_eq!(ChoiceRefusal::of("the session said task-model-unavailable somewhere"), None);
    assert!(answered_matches("default", "anything"));
    assert!(answered_matches("claude-opus-4-8[1m]", "claude-opus-4-8"));
    assert!(!answered_matches("claude-opus-4-8", "claude-sonnet-4-6"));
}

/// Review C2-02: the bot's fallback comes from `nucleus models fallback`,
/// which gives no fallback for a table that breaks a rule.
#[test]
fn the_fallback_report_gives_no_fallback_for_a_refused_table() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("nucleus.toml"),
        "[models]\nclaude_code_fallback = \"m\"\n[[models.provider]]\nname = \"p\"\nrunner = \"claude-code\"\nallowed = [\"m\"]\n",
    )
    .unwrap();
    let r = fallback_report(d.path());
    assert_eq!(r.fallback, None);
    assert!(r.refused.as_deref().unwrap().starts_with("models-no-training:"), "{r:?}");
    std::fs::write(
        d.path().join("nucleus.toml"),
        "[models]\nclaude_code_fallback = \"m\"\n[[models.provider]]\nname = \"p\"\nrunner = \"claude-code\"\nallowed = [\"m\"]\n\
         no_training = { checked_on = \"2026-11-20\", source = \"https://example.com/terms\" }\n",
    )
    .unwrap();
    assert_eq!(fallback_report(d.path()), FallbackReport { fallback: Some("m".into()), refused: None });
}

/// ADR-052 fourteenth round, second part: the usage guard is gone. A
/// provider that still states `usage_guard`, `true` or `false`, on any
/// runner, loads and passes the rules (it once refused `true` on codex), so
/// the fallback model is still chosen. The warning line is checked through
/// the binary (`nucleus/tests/interlock_it.rs`).
#[test]
fn a_removed_usage_guard_key_does_not_refuse_the_table() {
    let d = tempfile::tempdir().unwrap();
    for (runner, value) in [("claude-code", "true"), ("claude-code", "false"), ("codex", "true"), ("codex", "false")] {
        let text = format!(
            "[models]\nclaude_code_fallback = \"m\"\n\
             [[models.provider]]\nname = \"p\"\nrunner = \"claude-code\"\nallowed = [\"m\"]\nusage_guard = {value}\n\
             no_training = {{ checked_on = \"2026-11-20\", source = \"https://example.com/terms\" }}\n\
             [[models.provider]]\nname = \"q\"\nrunner = \"{runner}\"\nallowed = [\"n\"]\nusage_guard = {value}\n\
             no_training = {{ checked_on = \"2026-11-20\", source = \"https://example.com/terms\" }}\n"
        );
        std::fs::write(d.path().join("nucleus.toml"), &text).unwrap();
        let t = table_at(d.path()).unwrap_or_else(|e| panic!("{runner} {value}: {e:#}"));
        assert_eq!(t.providers.len(), 2);
        assert_eq!(fallback_report(d.path()), FallbackReport { fallback: Some("m".into()), refused: None }, "{runner} {value}");
        assert_eq!(claude_code_fallback(d.path()).as_deref(), Some("m"), "{runner} {value}");
    }
}
