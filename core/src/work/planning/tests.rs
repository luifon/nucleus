//! Every refusal of the plan checks, the rendering and the auto-start rule.

use super::*;

const RULES: PlanRules = PlanRules { max_items: 3, allow_merge: false, multi_item: true, max_chars: 20_000 };

fn plan_json(mode: &str, items: &str) -> String {
    format!(
        r#"{{"result_mode":"{mode}","criteria":{{"change_size":"small","schema_impact":false,"security_impact":false,"public_api_impact":false,"confidence":0.9}},"items":[{items}]}}"#
    )
}

fn item(key: &str, level: &str, deps: &str) -> String {
    format!(r#"{{"key":"{key}","title":"Title {key}","goal":"Goal of {key}","level":"{level}","depends_on":[{deps}]}}"#)
}

#[test]
fn a_valid_plan_is_parsed_in_order_with_its_dependencies() {
    let p = parse_plan(&plan_json("draft_pr", &[item("a", "hard", ""), item("b", "simple", r#""a""#), item("c", "simple", r#""a","b""#)].join(",")), &RULES).unwrap();
    assert_eq!(p.result_mode, ResultMode::DraftPr);
    assert_eq!(p.items.iter().map(|i| i.key.as_str()).collect::<Vec<_>>(), ["a", "b", "c"]);
    assert_eq!(p.items[2].depends_on, ["a", "b"]);
    // In a fenced code block too.
    let fenced = format!("```json\n{}\n```", plan_json("branch", &item("a", "hard", "")));
    assert_eq!(parse_plan(&fenced, &RULES).unwrap().result_mode, ResultMode::Branch);
    // The stored JSON parses back to the same plan.
    let back: Plan = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
    assert_eq!(back, p);
}

#[test]
fn every_refusal_says_why() {
    let long_title = "x".repeat(TITLE_MAX_CHARS + 1);
    let long_goal = "y".repeat(GOAL_MAX_CHARS + 1);
    let many_deps: Vec<String> = (0..=MAX_DEPENDENCIES).map(|i| format!("\"d{i}\"")).collect();
    let cases: Vec<(String, PlanRules, &str)> = vec![
        ("not json".into(), RULES, "not the expected JSON"),
        (plan_json("draft_pr", &item("a", "hard", "")).replace("\"items\"", "\"extra\":1,\"items\""), RULES, "not the expected JSON"),
        (plan_json("draft_pr", &item("a", "hard", "")).replace("\"depends_on\"", "\"paths\":[],\"depends_on\""), RULES, "not the expected JSON"),
        (plan_json("ship_it", &item("a", "hard", "")), RULES, "not the expected JSON"),
        (plan_json("merge", &item("a", "hard", "")), RULES, "merge is not allowed"),
        (plan_json("draft_pr", &item("a", "hard", "")).replace("\"small\"", "\"tiny\""), RULES, "change_size"),
        (plan_json("draft_pr", &item("a", "hard", "")).replace("0.9", "1.5"), RULES, "confidence"),
        (plan_json("draft_pr", ""), RULES, "at least one item"),
        (plan_json("draft_pr", &[item("a", "hard", ""), item("b", "hard", ""), item("c", "hard", ""), item("d", "hard", "")].join(",")), RULES, "at most 3"),
        (plan_json("draft_pr", &[item("a", "hard", ""), item("b", "hard", "")].join(",")), PlanRules { multi_item: false, ..RULES }, "exactly one item"),
        (plan_json("draft_pr", &item("a", "lead", "")), RULES, "level lead"),
        (plan_json("draft_pr", &item("a", "easy", "")), RULES, "hard or simple"),
        (plan_json("draft_pr", &item("A", "hard", "")), RULES, "a-z"),
        (plan_json("draft_pr", &[item("a", "hard", ""), item("a", "hard", "")].join(",")), RULES, "used twice"),
        (plan_json("draft_pr", &item("a", "hard", r#""z""#)), RULES, "not in the plan"),
        (plan_json("draft_pr", &item("a", "hard", r#""a""#)), RULES, "itself"),
        (plan_json("draft_pr", &[item("a", "hard", r#""b""#), item("b", "hard", r#""a""#)].join(",")), RULES, "cycle"),
        (plan_json("draft_pr", &[item("a", "hard", ""), item("b", "hard", r#""a","a""#)].join(",")), RULES, "twice"),
        (plan_json("draft_pr", &item("a", "hard", &many_deps.join(","))), RULES, "more than 16"),
        (plan_json("draft_pr", &item("a", "hard", "")).replace("Title a", &long_title), RULES, "title of one line"),
        (plan_json("draft_pr", &item("a", "hard", "")).replace("Title a", "two\\nlines"), RULES, "title of one line"),
        (plan_json("draft_pr", &item("a", "hard", "")).replace("Title a", " "), RULES, "title of one line"),
        (plan_json("draft_pr", &item("a", "hard", "")).replace("Goal of a", &long_goal), RULES, "goal of 1 to"),
        (plan_json("draft_pr", &item("a", "hard", "")).replace("Goal of a", ""), RULES, "goal of 1 to"),
        (plan_json("draft_pr", &item("a", "hard", "")), PlanRules { max_chars: 50, ..RULES }, "the limit is 50"),
    ];
    for (block, rules, want) in cases {
        let why = parse_plan(&block, &rules).unwrap_err();
        assert!(why.contains(want), "{why:?} (expected {want:?}) for {block}");
    }
    // Merge is accepted where the repository allows it.
    assert!(parse_plan(&plan_json("merge", &item("a", "hard", "")), &PlanRules { allow_merge: true, ..RULES }).is_ok());
}

#[test]
fn the_auto_start_rule_is_the_issue_pipelines_rule() {
    let p = |mode: &str, items: &str| parse_plan(&plan_json(mode, items), &PlanRules { allow_merge: true, ..RULES }).unwrap();
    assert!(approved_by_code(&p("draft_pr", &item("a", "simple", "")), 0.7));
    // Not: hard, two items, branch, merge, or any risk criterion.
    assert!(!approved_by_code(&p("draft_pr", &item("a", "hard", "")), 0.7));
    assert!(!approved_by_code(&p("draft_pr", &[item("a", "simple", ""), item("b", "simple", "")].join(",")), 0.7));
    assert!(!approved_by_code(&p("branch", &item("a", "simple", "")), 0.7));
    assert!(!approved_by_code(&p("merge", &item("a", "simple", "")), 0.7), "a merge plan never starts by itself");
    for (from, to) in [
        ("\"schema_impact\":false", "\"schema_impact\":true"),
        ("\"security_impact\":false", "\"security_impact\":true"),
        ("\"public_api_impact\":false", "\"public_api_impact\":true"),
        ("\"small\"", "\"large\""),
        ("0.9", "0.5"),
    ] {
        let plan = parse_plan(&plan_json("draft_pr", &item("a", "simple", "")).replace(from, to), &RULES).unwrap();
        assert!(!approved_by_code(&plan, 0.7), "{to}");
    }
}

#[test]
fn the_rendered_text_lists_every_item_in_order() {
    let p = parse_plan(&plan_json("branch", &[item("a", "hard", ""), item("b", "simple", r#""a""#)].join(",")), &RULES).unwrap();
    assert_eq!(
        render(&p),
        "Result mode: branch\nRisk: change size small; schema no; security no; public API no; confidence 0.90\n\
         \n1. a [hard] Title a\n   depends on: -\n   Goal of a\n\
         \n2. b [simple] Title b\n   depends on: a\n   Goal of b\n"
    );
}
