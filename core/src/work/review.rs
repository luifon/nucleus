//! The reviewer's output (ADR-049 P9): data that code validates as it
//! validates the lead's plan (the P3 fix-round rules). The reviewer ends its
//! reply with one block
//!
//! ```text
//! ===REVIEW===
//! {"findings":[{"severity":"high","file":"src/x.rs","line":12,"summary":"…"}]}
//! ===END REVIEW===
//! ```
//!
//! A block that fails validation is no review: the refusal names the rule,
//! never the reviewer's text (the detail is kept apart, for the fenced note
//! of the next reviewer brief). An empty or missing `findings` list is
//! accepted here; the caller stores it only for a task that ended normally
//! on exactly the integration commit.

use serde::{Deserialize, Serialize};

pub const REVIEW_START: &str = "===REVIEW===";
pub const REVIEW_END: &str = "===END REVIEW===";
/// The longest review block accepted, in characters.
pub const MAX_REVIEW_CHARS: usize = 64_000;
/// The most findings one review may list.
pub const MAX_FINDINGS: usize = 50;
pub const MAX_FILE_CHARS: usize = 300;
pub const MAX_SUMMARY_CHARS: usize = 2_000;
/// Reviewer outputs refused in a row before the run is blocked.
pub const MAX_REVIEW_RETURNS: i64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    High,
    Medium,
    Low,
}

/// One finding, as stored in `run_reviews.findings_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub severity: Severity,
    pub file: String,
    #[serde(default)]
    pub line: Option<u32>,
    pub summary: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewJson {
    #[serde(default)]
    findings: Option<Vec<Finding>>,
}

/// Why a review block was refused: a fixed rule, and the parser's detail
/// (reviewer-influenced text) apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRefusal {
    pub rule: String,
    pub detail: Option<String>,
}

impl std::fmt::Display for ReviewRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.rule)
    }
}

fn refusal(rule: &str) -> ReviewRefusal {
    ReviewRefusal { rule: rule.into(), detail: None }
}

/// Control characters (newline and tab allowed in a multi-line field) and
/// characters that change the display direction or hide text.
fn unsafe_char(c: char, multiline: bool) -> bool {
    (c.is_control() && !(multiline && (c == '\n' || c == '\t')))
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// The findings of the one review block in `reply`.
pub fn parse_review(reply: &str) -> Result<Vec<Finding>, ReviewRefusal> {
    let starts: Vec<usize> = reply.match_indices(REVIEW_START).map(|(i, _)| i).collect();
    let [start] = starts.as_slice() else {
        return Err(refusal(if starts.is_empty() {
            "the reply has no ===REVIEW=== block"
        } else {
            "the reply has more than one ===REVIEW=== block"
        }));
    };
    let body = &reply[start + REVIEW_START.len()..];
    let Some(end) = body.find(REVIEW_END) else { return Err(refusal("the ===REVIEW=== block has no ===END REVIEW=== line")) };
    let json = body[..end].trim();
    if json.chars().count() > MAX_REVIEW_CHARS {
        return Err(refusal(&format!("the review block is longer than {MAX_REVIEW_CHARS} characters")));
    }
    let parsed: ReviewJson = serde_json::from_str(json)
        .map_err(|e| ReviewRefusal { rule: "the review block is not the expected JSON object".into(), detail: Some(e.to_string()) })?;
    let findings = parsed.findings.unwrap_or_default();
    if findings.len() > MAX_FINDINGS {
        return Err(refusal(&format!("the review lists more than {MAX_FINDINGS} findings")));
    }
    for (i, f) in findings.iter().enumerate() {
        let n = i + 1;
        if f.file.trim().is_empty() || f.file.chars().count() > MAX_FILE_CHARS {
            return Err(refusal(&format!("finding {n}: the file is empty or longer than {MAX_FILE_CHARS} characters")));
        }
        if f.file.chars().any(|c| unsafe_char(c, false)) {
            return Err(refusal(&format!("finding {n}: the file contains a control or direction character")));
        }
        if f.summary.trim().is_empty() || f.summary.chars().count() > MAX_SUMMARY_CHARS {
            return Err(refusal(&format!("finding {n}: the summary is empty or longer than {MAX_SUMMARY_CHARS} characters")));
        }
        if f.summary.chars().any(|c| unsafe_char(c, true)) {
            return Err(refusal(&format!("finding {n}: the summary contains a control or direction character")));
        }
    }
    Ok(findings)
}

/// The number of high findings.
pub fn high_count(findings: &[Finding]) -> i64 {
    findings.iter().filter(|f| f.severity == Severity::High).count() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(json: &str) -> String {
        format!("I reviewed it.\n{REVIEW_START}\n{json}\n{REVIEW_END}\n")
    }

    #[test]
    fn valid_reviews_parse() {
        let f = parse_review(&block(r#"{"findings":[{"severity":"high","file":"src/a.rs","line":3,"summary":"x\nmore"},{"severity":"low","file":"b","summary":"y"}]}"#)).unwrap();
        assert_eq!(f.len(), 2);
        assert_eq!(high_count(&f), 1);
        assert_eq!(parse_review(&block(r#"{"findings":[]}"#)).unwrap(), vec![]);
        assert_eq!(parse_review(&block("{}")).unwrap(), vec![], "a missing list is empty; the caller decides whether it counts");
    }

    #[test]
    fn invalid_reviews_are_refused_by_rule_without_the_text() {
        let long = "s".repeat(MAX_SUMMARY_CHARS + 1);
        let many: Vec<String> = (0..=MAX_FINDINGS).map(|_| r#"{"severity":"low","file":"a","summary":"b"}"#.to_string()).collect();
        let cases: Vec<(String, &str)> = vec![
            ("no block at all".into(), "no ===REVIEW=== block"),
            (format!("{}{}", block("{}"), block("{}")), "more than one"),
            (format!("{REVIEW_START}\n{{}}"), "no ===END REVIEW==="),
            (block("[1,2]"), "not the expected JSON object"),
            (block(r#"{"findings":[],"verdict":"pass"}"#), "not the expected JSON object"),
            (block(r#"{"findings":[{"severity":"high","file":"a","summary":"b","fix":"x"}]}"#), "not the expected JSON object"),
            (block(r#"{"findings":[{"severity":"critical","file":"a","summary":"b"}]}"#), "not the expected JSON object"),
            (block(r#"{"findings":[{"severity":"high","file":"","summary":"b"}]}"#), "file is empty"),
            (block(r#"{"findings":[{"severity":"high","file":"a\u001b[31m","summary":"b"}]}"#), "control or direction"),
            (block(r#"{"findings":[{"severity":"high","file":"a","summary":"b\u202ec"}]}"#), "control or direction"),
            (block(&format!(r#"{{"findings":[{{"severity":"high","file":"a","summary":"{long}"}}]}}"#)), "summary is empty or longer"),
            (block(&format!(r#"{{"findings":[{}]}}"#, many.join(","))), "more than 50 findings"),
            (block(&format!(r#"{{"findings":[],"pad":"{}"}}"#, "p".repeat(MAX_REVIEW_CHARS))), "longer than 64000"),
        ];
        for (text, rule) in cases {
            let e = parse_review(&text).unwrap_err();
            assert!(e.rule.contains(rule), "{rule}: {}", e.rule);
            assert!(!e.rule.contains("verdict") && !e.rule.contains("critical") && !e.rule.contains("pass"), "the rule names no reviewer text: {}", e.rule);
        }
    }
}
