//! Tool failures in a turn and whether the reply mentions them (ADR-044 §1).
//!
//! A tool failure is a `tool_result` record with `is_error: true`. The rules
//! chosen when this was built (ADR-044 footnotes 1 and 2, recorded in
//! `docs/ADR-044-implementation-notes.md`):
//!
//! - **Recovery.** A failed call followed, later in the same turn, by a
//!   successful call of the same tool is answered and adds no note (the
//!   rule ADR-038 counts as an error recovery).
//! - **Refusals.** A call refused by the permission classifier or the
//!   operator is an `is_error` result too and counts as a failure: the step
//!   did not run.
//! - **Mention.** A reply mentions a failure when it contains the tool's
//!   name (for an MCP tool also the last part of its name) or any statement
//!   of failure from [`FAILURE_WORDS`] (English and Portuguese).
//!
//! The TypeScript mirror is `messaging/whatsapp/src/checked_output.ts`.

use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

/// Tool calls and failures of one turn (or one whole one-shot transcript).
/// [`crate::turn_tracker::TurnTracker`] holds one per open turn.
#[derive(Debug, Default, Clone)]
pub struct FailureLog {
    /// tool_use id → tool name, for the calls seen so far.
    names: HashMap<String, String>,
    /// Failed tool names not yet answered by a success, in order of failure.
    failed: Vec<String>,
}

impl FailureLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget everything (a new turn starts).
    pub fn reset(&mut self) {
        self.names.clear();
        self.failed.clear();
    }

    /// Record the tool calls of an assistant record's `message`.
    pub fn assistant(&mut self, msg: &Value) {
        let Some(blocks) = msg.get("content").and_then(Value::as_array) else { return };
        for b in blocks {
            if b.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            if let (Some(id), Some(name)) =
                (b.get("id").and_then(Value::as_str), b.get("name").and_then(Value::as_str))
            {
                self.names.insert(id.to_string(), name.to_string());
            }
        }
    }

    /// Record the `tool_result` blocks of a user record's content.
    pub fn tool_results(&mut self, items: &[Value]) {
        for b in items {
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let name = b
                .get("tool_use_id")
                .and_then(Value::as_str)
                .and_then(|id| self.names.get(id))
                .cloned()
                .unwrap_or_else(|| UNKNOWN_TOOL.to_string());
            if b.get("is_error").and_then(Value::as_bool) == Some(true) {
                self.failed.push(name);
            } else {
                // A later success of the same tool answers its failures.
                self.failed.retain(|f| *f != name);
            }
        }
    }

    /// Feed one transcript record (assistant or user); other records are
    /// ignored.
    pub fn record(&mut self, v: &Value) {
        match v.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if let Some(msg) = v.get("message") {
                    self.assistant(msg);
                }
            }
            Some("user") => {
                if let Some(items) = v.pointer("/message/content").and_then(Value::as_array) {
                    self.tool_results(items);
                }
            }
            _ => {}
        }
    }

    /// The failed tools no later success answered: each name once, in order
    /// of first failure.
    pub fn failures(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for f in &self.failed {
            if !out.contains(f) {
                out.push(f.clone());
            }
        }
        out
    }
}

/// Name used for a failed result whose tool call was not seen.
pub const UNKNOWN_TOOL: &str = "unknown tool";

/// The unanswered tool failures in a JSONL text (whole records, one per
/// line; unparseable lines are skipped).
pub fn tool_failures_in_jsonl(text: &str) -> Vec<String> {
    let mut log = FailureLog::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            log.record(&v);
        }
    }
    log.failures()
}

/// The unanswered tool failures in the bytes `from..to` of a transcript
/// (`to = None`: to the end). A partial first or last line is skipped by
/// the JSON parse.
pub fn tool_failures_in_transcript(path: &Path, from: u64, to: Option<u64>) -> std::io::Result<Vec<String>> {
    let bytes = std::fs::read(path)?;
    let len = bytes.len() as u64;
    let start = from.min(len) as usize;
    let end = to.unwrap_or(len).min(len).max(from.min(len)) as usize;
    Ok(tool_failures_in_jsonl(&String::from_utf8_lossy(&bytes[start..end])))
}

/// Statements of failure, English and Portuguese, matched on the lowercased
/// reply. Must match `FAILURE_WORDS` in checked_output.ts.
pub const FAILURE_WORDS: &str = r"\b(fail\w*|error\w*|couldn't|could not|can't|cannot|unable|didn't work|did not work|wasn't able|was not able|refus\w*|denied|blocked|not possible|falh\w*|erro\w*|não consegu\w*|nao consegu\w*|não foi possível|nao foi possivel|não deu|nao deu|não funcionou|nao funcionou|bloquead\w*|negad\w*|recusad\w*)";

fn failure_words() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(FAILURE_WORDS).expect("FAILURE_WORDS"))
}

/// Lowercase with the typographic apostrophe folded to `'`.
fn fold(s: &str) -> String {
    s.to_lowercase().replace('\u{2019}', "'")
}

/// True when `reply` mentions the failure of `tool` (see the module doc).
pub fn mentions_failure(reply: &str, tool: &str) -> bool {
    let r = fold(reply);
    if failure_words().is_match(&r) {
        return true;
    }
    let t = fold(tool);
    if t.chars().count() >= 3 && r.contains(&t) {
        return true;
    }
    if let Some(last) = t.rsplit("__").next() {
        if last != t && last.chars().count() >= 3 && r.contains(last) {
            return true;
        }
    }
    false
}

/// The failures (`failures`, from [`FailureLog::failures`]) that `reply`
/// does not mention: each needs a note.
pub fn unmentioned_failures(reply: &str, failures: &[String]) -> Vec<String> {
    failures.iter().filter(|t| !mentions_failure(reply, t)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTORS: &str = include_str!("../../testdata/checked_output_vectors.json");

    #[test]
    fn shared_failure_vectors() {
        let doc: Value = serde_json::from_str(VECTORS).unwrap();
        let cases = doc["failures"].as_array().unwrap();
        assert!(!cases.is_empty());
        for c in cases {
            let name = c["name"].as_str().unwrap();
            let jsonl: String = c["records"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| format!("{}\n", serde_json::to_string(r).unwrap()))
                .collect();
            let got = tool_failures_in_jsonl(&jsonl);
            let want: Vec<String> = serde_json::from_value(c["failures"].clone()).unwrap();
            assert_eq!(got, want, "failures, case {name:?}");
            let reply = c["reply"].as_str().unwrap();
            let want_notes: Vec<String> = serde_json::from_value(c["unmentioned"].clone()).unwrap();
            assert_eq!(unmentioned_failures(reply, &got), want_notes, "unmentioned, case {name:?}");
        }
    }

    #[test]
    fn transcript_range_reads_only_the_turn() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t.jsonl");
        let before = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"a","name":"Read"}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a","is_error":true}]}}
"#;
        let after = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"b","name":"Bash"}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"b","is_error":true}]}}
"#;
        std::fs::write(&p, format!("{before}{after}")).unwrap();
        let from = before.len() as u64;
        assert_eq!(tool_failures_in_transcript(&p, from, None).unwrap(), vec!["Bash".to_string()]);
        assert_eq!(tool_failures_in_transcript(&p, 0, Some(from)).unwrap(), vec!["Read".to_string()]);
    }
}
