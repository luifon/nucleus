//! C7: only token metadata from V2 stdout step_finish events is retained.
//! No dollar estimate, prompt, tool arguments, answer, credential or server URL.
use super::{pricing::Tokens, records::*};
use serde_json::{json, Value};
use std::path::Path;

pub fn keep_event(v: &Value, session: &str, model: &str, cwd: &Path) -> Option<Value> {
    if v.get("type")?.as_str()? != "step_finish" {
        return None;
    }
    let p = v.get("part")?;
    let id = p.get("messageID")?.as_str()?;
    if id.is_empty() || id.len() > 200 {
        return None;
    }
    let tokens = p.get("tokens")?;
    let n = |key: &str| {
        tokens
            .pointer(key)
            .and_then(Value::as_i64)
            .filter(|n| *n >= 0)
    };
    Some(
        json!({"session":session,"model":model,"cwd":cwd,"id":id,"ts":v.get("timestamp")?.as_i64()?,
        "input":n("/input")?,"output":n("/output")?,"reasoning":n("/reasoning")?,
        "cache_read":n("/cache/read")?,"cache_write":n("/cache/write")?}),
    )
}

/// Keep each completed step immediately, including steps before a cancel
/// or timeout; only the usage refresh writes usage.db.
pub fn append(ws: &Path, session: &str, row: &Value) -> anyhow::Result<()> {
    use std::io::Write;
    let root = ws.join(crate::runner::opencode::USAGE_DIR);
    std::fs::create_dir_all(&root)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join(format!("{session}.jsonl")))?;
    writeln!(file, "{row}")?;
    Ok(())
}

pub fn keep(ws: &Path, session: &str, rows: &[Value]) -> anyhow::Result<()> {
    let root = ws.join(crate::runner::opencode::USAGE_DIR);
    std::fs::create_dir_all(&root)?;
    let text = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(root.join(format!("{session}.jsonl")), text)?;
    Ok(())
}

pub fn parse_line(line: &[u8], out: &mut Vec<Record>) -> LineStatus {
    let Ok(v) = serde_json::from_slice::<Value>(line) else {
        return LineStatus::Malformed;
    };
    let parse = || -> Option<UsageRow> {
        let text = |key| v.get(key).and_then(Value::as_str).map(str::to_string);
        let n = |key| v.get(key).and_then(Value::as_i64).filter(|n| *n >= 0);
        let session = text("session")?;
        Some(UsageRow {
            key: format!("opencode:{session}:{}", text("id")?),
            vendor: Vendor::OpenCode,
            session_id: session,
            subagent_id: None,
            ts_ms: n("ts")?,
            model: text("model")?,
            reasoning: n("reasoning")?,
            tokens: Tokens {
                input: n("input")?,
                output: n("output")?.saturating_add(n("reasoning")?),
                cache_read: n("cache_read")?,
                cache_write_5m: n("cache_write")?,
                cache_write_1h: 0,
            },
        })
    };
    let Some(row) = parse() else {
        return LineStatus::Malformed;
    };
    out.push(Record::Session(SessionInfo {
        session_id: row.session_id.clone(),
        cwd: v.get("cwd").and_then(Value::as_str).map(str::to_string),
        ..Default::default()
    }));
    out.push(Record::Usage(row));
    LineStatus::Parsed
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn metadata_has_tokens_without_output_or_dollars() {
        let event = json!({"type":"step_finish","timestamp":20,"part":{"messageID":"msg1","cost":999,"tokens":{"input":4,"output":2,"reasoning":1,"cache":{"read":3,"write":1}}},"secret":"never retained"});
        let line = keep_event(&event, "run1", "model-x", Path::new("/clone")).unwrap();
        assert!(!line.to_string().contains("secret") && !line.to_string().contains("cost"));
        let mut out = vec![];
        assert_eq!(
            parse_line(line.to_string().as_bytes(), &mut out),
            LineStatus::Parsed
        );
        let Record::Usage(row) = &out[1] else {
            panic!()
        };
        assert_eq!(
            (
                row.tokens.input,
                row.tokens.output,
                row.reasoning,
                row.tokens.cache_read
            ),
            (4, 3, 1, 3)
        );
    }
}
