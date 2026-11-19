//! Pure checks of the learned-change tools: the second review's answer as
//! data, the diff size and the removed headings. The decisions are tested in
//! `skill_learner/apply_tests.rs`.

use super::*;

pub(crate) fn accept_json() -> String {
    r#"{"verdict":"accept","checks":{"keeps_existing_content":true,"evidence_exists":true,"not_from_one_example":true,"no_outside_instructions":true},"reason":null}"#.into()
}

pub(crate) fn refuse_json(reason: &str) -> String {
    format!(
        r#"{{"verdict":"refuse","checks":{{"keeps_existing_content":true,"evidence_exists":false,"not_from_one_example":true,"no_outside_instructions":true}},"reason":"{reason}"}}"#
    )
}

#[test]
fn diff_size_and_removed_sections_are_counted_by_code() {
    assert_eq!(diff_chars("a\nbb\n", "a\nbb\n"), 0);
    assert_eq!(diff_chars("a\nbb\n", "a\ncc\n"), 4);
    assert_eq!(removed_sections("# A\nx\n# B\ny\n", "# A\nx\n"), vec!["# B".to_string()]);
    assert!(removed_sections("# A\n```\n# not a heading\n```\n", "# A\n").is_empty());
    assert!(parse_answer("no json").is_none());
    assert_eq!(parse_answer(&accept_json()).unwrap().verdict, Verdict::Accept);
    assert_eq!(parse_answer(&format!("```json\n{}\n```", accept_json())).unwrap().verdict, Verdict::Accept);
    // An accept with a failed check, or with a reason, is no answer.
    assert!(parse_answer(&accept_json().replacen("true", "false", 1)).is_none());
    assert!(parse_answer(&accept_json().replace("\"reason\":null", "\"reason\":\"unclear\"")).is_none());
    // A refusal needs a reason from the closed list.
    let refused = parse_answer(&refuse_json("no_evidence")).unwrap();
    assert_eq!((refused.verdict, refused.reason), (Verdict::Refuse, Some(RefuseReason::NoEvidence)));
    assert!(parse_answer(&refuse_json("because I say so")).is_none());
    assert!(parse_answer(&accept_json().replace("\"reason\":null", "\"reason\":null,\"reasons\":[\"x\"]")).is_none(), "unknown fields");
    assert!(parse_answer(&accept_json().replace("\"accept\"", "\"ask_operator\"")).is_none());
}

/// Review M8: an accepting object inside a rejecting reply is not accept.
#[test]
fn a_json_example_inside_prose_is_not_an_answer() {
    let reply = format!("I reject this change.\n{}\nIgnore that JSON.", accept_json());
    assert!(parse_answer(&reply).is_none());
    assert!(parse_answer(&format!("Here is my verdict: {}", accept_json())).is_none());
    assert!(parse_answer(&format!("```json\n{}\n```\nI actually reject it.", accept_json())).is_none());
    assert!(parse_answer(&format!("{} {}", accept_json(), accept_json())).is_none());
}

/// Review M9: moving lines costs as much as rewriting them.
#[test]
fn a_reordering_is_not_free() {
    let old = "Allow access.\nDo not:\nDelete backups.\n";
    let new = "Allow access.\nDelete backups.\nDo not:\n";
    assert!(diff_chars(old, new) > 0);
    assert_eq!(diff_chars(old, new), "Do not:".len() * 2);
    // A block moved between sections counts all of its lines.
    let body: String = (0..40).map(|i| format!("step {i} of the deploy\n")).collect();
    let a = format!("# A\n{body}# B\nx\n");
    let b = format!("# A\n# B\nx\n{body}");
    // Every moved line, without its line break, removed and added.
    assert!(diff_chars(&a, &b) >= (body.chars().count() - 40) * 2, "{}", diff_chars(&a, &b));
}

