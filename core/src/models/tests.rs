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
    // Codex has no window: it cannot run task sessions in this build (C3).
    refused(&|t| t.providers[1].runner = "codex".into(), "models-runner-no-tasks:");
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

#[test]
fn choose_takes_the_first_free_entry_of_the_level() {
    let t = table();
    let none = Facts::default();
    let c = choose(&t, "hard", &none).unwrap();
    assert_eq!((c.provider.as_deref(), c.runner, c.model.as_deref(), c.position), (Some("anthropic"), RunnerId::ClaudeCode, Some("claude-opus-4-8"), 0));
    let c = choose(&t, "simple", &none).unwrap();
    assert_eq!((c.provider.as_deref(), c.model.as_deref(), c.position), (Some("anthropic-small"), Some("claude-haiku-4-5"), 0));
    // The low-cost provider runs one session: the next entry.
    let full = Facts { sessions: [("anthropic-small".to_string(), 1)].into() };
    let c = choose(&t, "simple", &full).unwrap();
    assert_eq!((c.provider.as_deref(), c.model.as_deref(), c.position), (Some("anthropic"), Some("claude-sonnet-4-6"), 1));
    assert!(c.why.contains("anthropic-small at its session limit"), "{}", c.why);
    // Every entry full: wait.
    let mut one = t.clone();
    one.levels[2].entries.truncate(1);
    assert_eq!(choose(&one, "simple", &full), None);
    // The entry without a model: the program's default.
    let mut d = t.clone();
    d.levels[1].entries.remove(0);
    let c = choose(&d, "hard", &none).unwrap();
    assert_eq!((c.model_label().to_string(), c.model), ("default".to_string(), None));
    // No table: today's behaviour for every level.
    for l in LEVELS {
        let c = choose(&ModelsConfig::default(), l, &none).unwrap();
        assert_eq!((c.provider, c.runner, c.model, c.position), (None, RunnerId::ClaudeCode, None, 0));
    }
}

#[test]
fn a_choice_is_recorded_in_links_and_read_back_exactly() {
    let c = choose(&table(), "simple", &Facts::default()).unwrap();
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
    let d = choose(&ModelsConfig::default(), "hard", &Facts::default()).unwrap();
    assert_eq!(recorded(&d.links("hard")), Ok(Some((RunnerId::ClaudeCode, None))));
    assert_eq!(recorded(&[]), Ok(None));
    let l = |r: &str| vec![("runner".to_string(), r.to_string()), ("model".to_string(), "m".to_string())];
    assert_eq!(recorded(&l("codex")), Err(RecordedError::RunnerNoTasks("codex".into())));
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
#[test]
fn no_source_outside_the_table_names_a_model() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
    let id = regex::Regex::new(r"(claude-(opus|sonnet|haiku|fable)-[0-9]|gpt-[0-9]|gemini-[0-9]|codex-mini|\bo[0-9]-(mini|pro)\b)").unwrap();
    let exempt = ["core/src/models.rs", "core/src/usage/pricing.rs"];
    // The names C2 removed (rule 9 of the plan: a return would be a defect).
    let removed = regex::Regex::new(r"session_for_level|NUCLEUS_CLAUDE_FALLBACK_MODEL").unwrap();
    let skip_dirs = ["target", "node_modules", ".git", "dist", "generated", ".nucleus", "memory"];
    let mut found = Vec::new();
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
            let rust = name.ends_with(".rs");
            let ts = name.ends_with(".ts") || name.ends_with(".tsx");
            if !(rust || ts) || name == "tests.rs" || name.contains(".test.") || name.ends_with(".d.ts") || exempt.contains(&rel.as_str()) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&p) else { continue };
            let code = if rust { text.split("#[cfg(test)]").next().unwrap_or("") } else { text.as_str() };
            for (n, line) in code.lines().enumerate() {
                if id.is_match(line) || removed.is_match(line) {
                    found.push(format!("{rel}:{}: {}", n + 1, line.trim()));
                }
            }
        }
    }
    assert!(found.is_empty(), "a model id outside the table:\n{}", found.join("\n"));
}
