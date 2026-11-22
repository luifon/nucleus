use super::*;

/// A valid table: two main-vendor providers, a low-cost one for simple
/// items with one session at a time.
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

[[level]]
level = "lead"
use = [{ provider = "anthropic", model = "claude-opus-4-8", reason = "plans", review_on = "2027-02-20" }]

[[level]]
level = "hard"
use = [
  { provider = "anthropic", model = "claude-opus-4-8", reason = "builds", review_on = "2027-02-20" },
  { provider = "anthropic" },
]

[[level]]
level = "simple"
use = [
  { provider = "anthropic-small", model = "claude-haiku-4-5", reason = "cheap", review_on = "2027-02-20" },
  { provider = "anthropic", model = "claude-sonnet-4-6", reason = "fallback", review_on = "2027-02-20" },
]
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
    refused(&|t| t.levels.retain(|l| l.level != "simple"), "models-level-missing:");
    refused(&|t| t.levels[0].level = "huge".into(), "models-level-unknown:");
    refused(&|t| { let l = t.levels[1].clone(); t.levels.push(l) }, "models-level-twice:");
    refused(&|t| t.levels[2].entries.clear(), "models-level-empty:");
    refused(&|t| t.providers[0].name = " ".into(), "models-provider-unnamed:");
    refused(&|t| { let p = t.providers[0].clone(); t.providers.push(p) }, "models-provider-twice:");
    refused(&|t| t.levels[2].entries[0].provider = "nobody".into(), "models-provider-unknown:");
    refused(&|t| t.providers[1].runner = "other-program".into(), "models-runner-unknown:");
    // Codex runs task sessions without a window (ADR-049 C3).
    let mut t = table();
    t.providers[1].runner = "codex".into();
    assert_eq!(t.validate(), Ok(()));
    refused(&|t| t.providers[1].no_training = None, "models-no-training:");
    refused(&|t| t.providers[1].no_training.as_mut().unwrap().source = String::new(), "models-no-training:");
    refused(&|t| t.providers[1].no_training.as_mut().unwrap().checked_on = "20 Nov".into(), "models-bad-date:");
    refused(&|t| t.levels[2].entries[0].model = Some("claude-opus-4-8".into()), "models-model-not-allowed:");
    refused(&|t| t.levels[1].entries[0].reason = None, "models-pin-without-reason:");
    refused(&|t| t.levels[1].entries[0].review_on = None, "models-pin-without-reason:");
    refused(&|t| t.levels[1].entries[0].review_on = Some("soon".into()), "models-bad-date:");
    // lead and hard only on a main vendor (§4.1).
    refused(&|t| t.levels[1].entries[1].provider = "anthropic-small".into(), "models-not-main-vendor:");
    refused(&|t| t.levels[0].entries[0] = Use { provider: "anthropic-small".into(), model: None, reason: None, review_on: None }, "models-not-main-vendor:");
    refused(&|t| t.claude_code_fallback = Some("claude-haiku-4-6".into()), "models-fallback-not-allowed:");
    // An entry without a model is not a pin: no reason needed.
    let mut t = table();
    t.levels[1].entries[1].reason = None;
    assert_eq!(t.validate(), Ok(()));
}

fn pick(t: &ModelsConfig, level: &str, facts: &Facts) -> Choice {
    match choose(t, level, facts, &[]) {
        Chosen::Use(c) => c,
        other => panic!("{other:?}"),
    }
}

#[test]
fn choose_takes_the_first_free_entry_of_the_level() {
    let t = table();
    let none = Facts::default();
    let c = pick(&t, "hard", &none);
    assert_eq!((c.provider.as_deref(), c.runner, c.model.as_deref(), c.position), (Some("anthropic"), RunnerId::ClaudeCode, Some("claude-opus-4-8"), 0));
    let c = pick(&t, "simple", &none);
    assert_eq!((c.provider.as_deref(), c.model.as_deref(), c.position), (Some("anthropic-small"), Some("claude-haiku-4-5"), 0));
    // The low-cost provider runs one session: the next entry.
    let full = Facts { sessions: [("anthropic-small".to_string(), 1)].into(), ..Default::default() };
    let c = pick(&t, "simple", &full);
    assert_eq!((c.provider.as_deref(), c.model.as_deref(), c.position), (Some("anthropic"), Some("claude-sonnet-4-6"), 1));
    assert!(c.why.contains("anthropic-small at its session limit"), "{}", c.why);
    // Every entry full: wait.
    let mut one = t.clone();
    one.levels[2].entries.truncate(1);
    assert_eq!(choose(&one, "simple", &full, &[]), Chosen::Wait);
    // The entry without a model: the program's default.
    let mut d = t.clone();
    d.levels[1].entries.remove(0);
    let c = pick(&d, "hard", &none);
    assert_eq!((c.model_label().to_string(), c.model), ("default".to_string(), None));
    // No table: today's behaviour for every level.
    for l in LEVELS {
        let c = pick(&ModelsConfig::default(), l, &none);
        assert_eq!((c.provider, c.runner, c.model, c.position), (None, RunnerId::ClaudeCode, None, 0));
    }
}

#[test]
fn a_choice_is_recorded_in_links_and_read_back_exactly() {
    let c = pick(&table(), "simple", &Facts::default());
    let links = c.links("simple");
    assert_eq!(
        links,
        [
            ("level".to_string(), "simple".to_string()),
            ("runner".to_string(), "claude-code".to_string()),
            ("model".to_string(), "claude-haiku-4-5".to_string()),
            ("provider".to_string(), "anthropic-small".to_string()),
        ]
    );
    assert_eq!(recorded(&links), Ok(Some((RunnerId::ClaudeCode, Some("claude-haiku-4-5".to_string())))));
    let d = pick(&ModelsConfig::default(), "hard", &Facts::default());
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
    let e = table_at(d.path()).unwrap_err();
    assert!(format!("{e:#}").contains("models-level-missing:"), "{e:#}");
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

/// Review C2-01: an entry whose model could not start for this session is
/// skipped; the next entry is chosen with its position; with none left the
/// session waits (used up), which is not the same as a full provider.
#[test]
fn a_model_that_could_not_start_is_skipped_until_the_list_is_used_up() {
    let t = table();
    let none = Facts::default();
    let skip = vec![skip_key(Some("anthropic"), Some("claude-opus-4-8"))];
    let Chosen::Use(c) = choose(&t, "hard", &none, &skip) else { panic!() };
    assert_eq!((c.model, c.position), (None, 1));
    assert!(c.why.contains("claude-opus-4-8 could not start"), "{}", c.why);
    let both = vec![skip[0].clone(), skip_key(Some("anthropic"), None)];
    assert_eq!(choose(&t, "hard", &none, &both), Chosen::UsedUp);
    // The built-in default (no level table) is one entry.
    assert_eq!(choose(&ModelsConfig::default(), "lead", &none, &[skip_key(None, None)]), Chosen::UsedUp);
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

/// Review C2-05: an entry without `model` needs the provider's
/// `allow_default = true`.
#[test]
fn an_entry_without_a_model_needs_allow_default() {
    let mut t = table();
    t.providers[0].allow_default = false;
    let e = t.validate().unwrap_err();
    assert!(e.to_string().starts_with("models-default-not-allowed:"), "{e}");
    assert_eq!(allowed_of(&table(), "anthropic-small"), Some(&["claude-haiku-4-5".to_string()][..]));
}

/// Review C2-07: whether every entry of a level is of a main vendor.
#[test]
fn code_may_approve_only_levels_on_main_vendors() {
    let t = table();
    assert!(level_on_main_vendors(&t, "hard"));
    assert!(!level_on_main_vendors(&t, "simple"), "simple names anthropic-small (main_vendor = false)");
    assert!(level_on_main_vendors(&ModelsConfig::default(), "simple"));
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

/// ADR-049 §3.3, C3: the reviewer is not the vendor that built, when the
/// table gives `hard` another main vendor; otherwise the same vendor, with
/// the reason saying the review is not independent.
#[test]
fn the_reviewer_is_not_the_vendor_that_built_when_the_table_allows_it() {
    let mut t = table();
    t.providers.push(Provider {
        name: "other".into(),
        runner: "codex".into(),
        endpoint: None,
        key_env: None,
        main_vendor: true,
        no_training: Some(NoTraining { endpoint_host: None, checked_on: "2026-11-20".into(), source: "https://example.com/terms".into() }),
        allowed: vec!["m-codex".into()],
        allow_default: false,
        max_sessions: 1,
        usage_guard: None,
        model_list: None,
    });
    t.levels[1].entries.push(Use { provider: "other".into(), model: Some("m-codex".into()), reason: Some("r".into()), review_on: Some("2027-01-01".into()) });
    assert_eq!(t.validate(), Ok(()));
    let none = Facts::default();
    let use_of = |c: Chosen| match c {
        Chosen::Use(c) => c,
        o => panic!("{o:?}"),
    };
    let c = use_of(choose_reviewer(&t, &none, &[], &["claude-code".into()]));
    assert_eq!((c.provider.as_deref(), c.position), (Some("other"), 2));
    assert!(c.why.contains("not the vendor that built"), "{}", c.why);
    let c = use_of(choose_reviewer(&t, &none, &[], &["codex".into()]));
    assert_eq!(c.provider.as_deref(), Some("anthropic"));
    // Both vendors built: the same vendor, not independent.
    let c = use_of(choose_reviewer(&t, &none, &[], &["claude-code".into(), "codex".into()]));
    assert!(c.why.contains("not independent"), "{}", c.why);
    // The other vendor is at its session limit: the review waits for it.
    let full = Facts { sessions: [("other".to_string(), 1)].into(), ..Default::default() };
    assert_eq!(choose_reviewer(&t, &full, &[], &["claude-code".into()]), Chosen::Wait);
    // Its model could not start: the same vendor.
    let skip = vec![skip_key(Some("other"), Some("m-codex"))];
    assert!(use_of(choose_reviewer(&t, &none, &skip, &["claude-code".into()])).why.contains("not independent"));
}

/// ADR-049 C5: the usage guard in `choose`. Over the share or with no
/// recent reading, a guarded provider is skipped like one at its session
/// limit and the level's next entry is taken; with none left the session
/// waits with the guard's reason. Open: unchanged. A provider marked
/// `usage_guard = false` is never held; the built-in default is held.
#[test]
fn the_usage_guard_skips_guarded_providers_and_names_the_wait() {
    use crate::usage::guard::Verdict;
    let over = Verdict::Over { used: 80.0, allowed: 64.0, age_minutes: 5 };
    let unknown = Verdict::Unknown { age_minutes: Some(90), cause: None };
    let open = Verdict::Open { used: 20.0, allowed: 64.0 };
    let with = |v: &Verdict| Facts { guard: Some(v.clone()), ..Default::default() };
    // A table with a second, unguarded provider (a Codex account) on hard.
    let mut t = table();
    t.providers.push(Provider {
        name: "other".into(),
        runner: "codex".into(),
        endpoint: None,
        key_env: None,
        main_vendor: true,
        no_training: Some(NoTraining { endpoint_host: None, checked_on: "2026-11-20".into(), source: "https://example.com/terms".into() }),
        allowed: vec!["m-codex".into()],
        allow_default: false,
        max_sessions: 0,
        usage_guard: None,
        model_list: None,
    });
    t.levels[1].entries.push(Use { provider: "other".into(), model: Some("m-codex".into()), reason: Some("r".into()), review_on: Some("2027-01-01".into()) });
    assert_eq!(t.validate(), Ok(()));
    assert!(t.providers[0].guarded() && !t.providers[2].guarded(), "claude-code guarded by default, codex not");

    assert_eq!(pick(&t, "hard", &with(&open)).provider.as_deref(), Some("anthropic"));
    for v in [&over, &unknown] {
        let c = pick(&t, "hard", &with(v));
        assert_eq!((c.provider.as_deref(), c.position), (Some("other"), 2), "{v:?}");
        assert!(c.why.contains("held by the usage guard"), "{}", c.why);
    }
    // Only guarded providers on the level: the session waits, named.
    assert_eq!(choose(&t, "lead", &with(&over), &[]), Chosen::Held(over.text()));
    assert_eq!(choose(&t, "simple", &with(&unknown), &[]), Chosen::Held(unknown.text()));
    // Not guarded (no fact): unchanged.
    assert_eq!(pick(&t, "lead", &Facts::default()).provider.as_deref(), Some("anthropic"));
    // The operator turns the guard off for a provider.
    let mut off = t.clone();
    off.providers[0].usage_guard = Some(false);
    assert_eq!(pick(&off, "lead", &with(&over)).provider.as_deref(), Some("anthropic"));
    // The built-in default (no table) is the operator's Claude Code account.
    assert_eq!(choose(&ModelsConfig::default(), "hard", &with(&over), &[]), Chosen::Held(over.text()));
    // A provider at its session limit plus one held: still the guard's wait.
    let full = Facts { sessions: [("anthropic-small".to_string(), 1)].into(), guard: Some(over.clone()), ..Default::default() };
    assert_eq!(choose(&t, "simple", &full, &[]), Chosen::Held(over.text()));
    // The reviewer's choice passes the guard's wait through.
    assert_eq!(choose_reviewer(&table(), &with(&over), &[], &["claude-code".into()]), Chosen::Held(over.text()));
    // usage_guard = true on a runner without a reading is refused.
    let mut bad = t.clone();
    bad.providers[2].usage_guard = Some(true);
    assert!(bad.validate().unwrap_err().to_string().starts_with("models-guard-without-reading:"));
}

#[test]
fn third_runner_is_simple_only_and_its_session_limit_falls_back_or_waits() {
    let mut t=table();
    let mut p=t.providers[0].clone();
    p.name="fictional".into();p.runner="opencode".into();p.main_vendor=false;p.allow_default=false;
    p.allowed=vec!["model-x".into()];p.max_sessions=1;p.endpoint=Some("http://localhost:12345/v1".into());p.key_env=Some("NUCLEUS_PROVIDER_FICTIONAL_API_KEY".into());p.usage_guard=None;
    p.no_training.as_mut().unwrap().endpoint_host=Some("localhost".into());
    t.providers.push(p);
    let simple=t.levels.iter_mut().find(|l|l.level=="simple").unwrap();
    simple.entries.insert(0,Use{provider:"fictional".into(),model:Some("model-x".into()),reason:Some("fixture".into()),review_on:Some("2027-01-01".into())});
    assert_eq!(t.validate(),Ok(()));
    assert!(!level_on_main_vendors(&t,"simple"));
    assert!(matches!(choose(&t,"simple",&Facts::default(),&[]),Chosen::Use(c) if c.runner==RunnerId::OpenCode));
    let outside = Facts { outside_goal: true, ..Default::default() };
    assert!(matches!(choose(&t, "simple", &outside, &[]),
        Chosen::Use(c) if c.position == 1 && c.why.contains(OUTSIDE_GOAL_RESTRICTION)));
    let full=Facts{sessions:std::collections::HashMap::from([("fictional".into(),1)]),guard:None,..Default::default()};
    assert!(matches!(choose(&t,"simple",&full,&[]),Chosen::Use(c) if c.runner!=RunnerId::OpenCode));
    t.levels.iter_mut().find(|l|l.level=="simple").unwrap().entries.truncate(1);
    assert_eq!(choose(&t,"simple",&full,&[]),Chosen::Wait);
    for level in ["lead","hard"] {
        let mut bad=t.clone();let u=bad.levels.iter().find(|l|l.level=="simple").unwrap().entries[0].clone();
        bad.levels.iter_mut().find(|l|l.level==level).unwrap().entries=vec![u];
        assert!(matches!(bad.validate(),Err(TableError::NotMainVendor{..})));
        assert!(!matches!(choose(&bad,level,&Facts::default(),&[]),Chosen::Use(c) if c.runner==RunnerId::OpenCode));
    }
    t.providers.last_mut().unwrap().main_vendor=true;
    assert!(matches!(t.validate(),Err(TableError::ThirdRunner(_))));
    assert!(!level_on_main_vendors(&t,"simple"));
}


#[test]
fn runtime_main_vendor_guard_also_rejects_other_non_main_runners() {
    let mut table=table();
    assert!(table.providers.iter().all(|p|p.runner!="opencode"));
    for p in &mut table.providers {p.main_vendor=false;}
    for level in ["lead","hard"] {
        assert_eq!(choose(&table,level,&Facts::default(),&[]),Chosen::UsedUp);
    }
}

#[test]
fn outside_goals_skip_windowless_credentials_before_spending_an_attempt() {
    let mut t = table();
    t.providers.iter_mut().find(|p| p.name == "anthropic-small").unwrap().runner = "codex".into();
    let operator = pick(&t, "simple", &Facts::default());
    assert_eq!(operator.runner, RunnerId::Codex);
    let outside = Facts { outside_goal: true, ..Default::default() };
    let fallback = pick(&t, "simple", &outside);
    assert_eq!((fallback.runner, fallback.position), (RunnerId::ClaudeCode, 1));
    assert!(fallback.why.contains(OUTSIDE_GOAL_RESTRICTION));
    t.levels.iter_mut().find(|l| l.level == "simple").unwrap().entries.truncate(1);
    assert_eq!(choose(&t, "simple", &outside, &[]), Chosen::UsedUp);
}
