//! The lead's plan as data (ADR-049 §3.2, package P3): its format, the
//! checks code makes before a plan becomes a version, the text code renders
//! from it, and the auto-start rule. Pure; `pipeline/run_states.rs` applies
//! it.
//!
//! The lead writes the plan as one JSON object between the plan markers
//! (`===PLAN===` … `===END PLAN===`):
//!
//! ```json
//! {"result_mode": "draft_pr",
//!  "criteria": {"change_size": "small", "schema_impact": false, "security_impact": false,
//!               "public_api_impact": false, "confidence": 0.9},
//!  "items": [{"key": "a", "title": "…", "goal": "…", "level": "hard", "depends_on": []},
//!            {"key": "b", "title": "…", "goal": "…", "level": "simple", "depends_on": ["a"]}]}
//! ```
//!
//! The order of `items` is the order of the plan. `criteria` are the risk
//! criteria ([`Criteria`]) the issue pipeline's eval used; the auto-start
//! rule reads them ([`risk_reasons`]). The plan
//! names no paths: forcing result mode `branch` for a run that touches
//! installation is decided by the package that knows the changed files
//! (P10), not here. Titles and goals are lead text: they go to the dashboard
//! and to builder briefs only, never into a task title, a branch name, a
//! decision option or WhatsApp.

use super::store::NewItem;
use serde::{Deserialize, Serialize};

/// Longest item title (one line).
pub const TITLE_MAX_CHARS: usize = 120;
/// Longest item goal.
pub const GOAL_MAX_CHARS: usize = 4_000;
/// Most dependencies of one item.
pub const MAX_DEPENDENCIES: usize = 16;

/// The result of a run (ADR-049 §3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultMode {
    /// Nucleus merges the joined branch into the main branch.
    Merge,
    /// The joined branch stays, committed and not merged.
    Branch,
    /// A draft pull request, as the issue pipeline publishes.
    DraftPr,
}

impl ResultMode {
    pub const ALL: [ResultMode; 3] = [ResultMode::Merge, ResultMode::Branch, ResultMode::DraftPr];

    pub fn as_str(self) -> &'static str {
        match self {
            ResultMode::Merge => "merge",
            ResultMode::Branch => "branch",
            ResultMode::DraftPr => "draft_pr",
        }
    }

    pub fn parse(s: &str) -> Option<ResultMode> {
        ResultMode::ALL.into_iter().find(|m| m.as_str() == s)
    }
}

/// One item of a plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanItem {
    pub key: String,
    pub title: String,
    pub goal: String,
    /// `hard` or `simple` (ruling Q12: `lead` is refused in a plan).
    pub level: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// The risk criteria of a plan: the eval's [`Criteria`], with unknown fields
/// refused (review P3-09).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanCriteria {
    pub change_size: String,
    pub schema_impact: bool,
    pub security_impact: bool,
    pub public_api_impact: bool,
    pub confidence: f64,
}

impl PlanCriteria {
    pub fn as_criteria(&self) -> Criteria {
        Criteria {
            change_size: self.change_size.clone(),
            schema_impact: self.schema_impact,
            security_impact: self.security_impact,
            public_api_impact: self.public_api_impact,
            confidence: self.confidence,
        }
    }
}

/// A validated plan. Its JSON (serde) is what `plan_versions.plan_json`
/// stores.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub result_mode: ResultMode,
    pub criteria: PlanCriteria,
    pub items: Vec<PlanItem>,
}

/// Why a plan was refused. `rule` is code-owned and names the rule that
/// failed by item position, never quoting what the lead wrote (review
/// P3-08); `detail` is the JSON parser's message, which can quote the
/// lead's text and is only ever shown inside a data fence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRefusal {
    pub rule: String,
    pub detail: Option<String>,
}

impl std::fmt::Display for PlanRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.rule)
    }
}

fn refusal(rule: impl Into<String>) -> PlanRefusal {
    PlanRefusal { rule: rule.into(), detail: None }
}

/// Characters a plan text field may not contain (review P3-07): control
/// characters (a multi-line field keeps newline and tab) and the characters
/// that change the display direction or hide text.
pub(crate) fn unsafe_char(c: char, multiline: bool) -> bool {
    (c.is_control() && !(multiline && (c == '\n' || c == '\t')))
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// What a plan may contain for its repository.
#[derive(Debug, Clone, Copy)]
pub struct PlanRules {
    /// `[work] max_items_per_run`.
    pub max_items: usize,
    /// `[[work.repos]] allow_merge`.
    pub allow_merge: bool,
    /// The repository has a build check (`build_command`, else
    /// `test_command`): only then may a plan have more than one item (Q4).
    pub multi_item: bool,
    /// The longest plan block ([`super::briefs::PLAN_LIMIT`]).
    pub max_chars: usize,
}

/// Parse and check the plan block the lead wrote.
pub fn parse_plan(block: &str, rules: &PlanRules) -> Result<Plan, PlanRefusal> {
    let chars = block.chars().count();
    if chars > rules.max_chars {
        return Err(refusal(format!("the plan has {chars} characters; the limit is {}", rules.max_chars)));
    }
    let json = block.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim();
    let plan: Plan = serde_json::from_str(json).map_err(|e| PlanRefusal {
        rule: "the plan is not the expected JSON object (a missing or unknown field, or a value of the wrong type)".into(),
        detail: Some(e.to_string()),
    })?;
    check(&plan, rules)?;
    Ok(plan)
}

/// The checks of [`parse_plan`] on a parsed plan. Every reason names an
/// item by its position in the plan, never by the lead's text.
pub fn check(plan: &Plan, rules: &PlanRules) -> Result<(), PlanRefusal> {
    if plan.result_mode == ResultMode::Merge && !rules.allow_merge {
        return Err(refusal("result mode merge is not allowed for this repository; use branch or draft_pr"));
    }
    let c = &plan.criteria;
    if !matches!(c.change_size.as_str(), "small" | "medium" | "large") {
        return Err(refusal("criteria.change_size is not small, medium or large"));
    }
    if !(0.0..=1.0).contains(&c.confidence) {
        return Err(refusal("criteria.confidence is outside 0 to 1"));
    }
    if plan.items.is_empty() {
        return Err(refusal("a plan has at least one item"));
    }
    if plan.items.len() > rules.max_items {
        return Err(refusal(format!("the plan has {} items; at most {} are allowed", plan.items.len(), rules.max_items)));
    }
    if plan.items.len() > 1 && !rules.multi_item {
        return Err(refusal("this repository has no build command and no test command, so a plan has exactly one item"));
    }
    let pos: std::collections::HashMap<&str, usize> = plan.items.iter().enumerate().map(|(i, it)| (it.key.as_str(), i + 1)).collect();
    for (i, it) in plan.items.iter().enumerate() {
        let n = i + 1;
        let key_ok = !it.key.is_empty() && it.key.len() <= 32 && it.key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !key_ok {
            return Err(refusal(format!("item {n}: the key is not 1 to 32 characters of a-z, 0-9 and -")));
        }
        if pos[it.key.as_str()] != n {
            return Err(refusal(format!("item {n}: its key is the key of item {} too", pos[it.key.as_str()])));
        }
        if it.level == "lead" {
            return Err(refusal(format!("item {n} has level lead; a plan item is hard or simple")));
        }
        if !matches!(it.level.as_str(), "hard" | "simple") {
            return Err(refusal(format!("item {n}: the level is not hard or simple")));
        }
        let title = it.title.trim();
        if title.is_empty() || title.chars().count() > TITLE_MAX_CHARS || title.chars().any(|c| unsafe_char(c, false)) {
            return Err(refusal(format!("item {n} needs a title of one line, 1 to {TITLE_MAX_CHARS} characters, with no control character")));
        }
        let goal = it.goal.trim();
        if goal.is_empty() || goal.chars().count() > GOAL_MAX_CHARS || goal.chars().any(|c| unsafe_char(c, true)) {
            return Err(refusal(format!(
                "item {n} needs a goal of 1 to {GOAL_MAX_CHARS} characters, with no control character other than a newline or a tab"
            )));
        }
        if it.depends_on.len() > MAX_DEPENDENCIES {
            return Err(refusal(format!("item {n} has more than {MAX_DEPENDENCIES} dependencies")));
        }
        let mut seen = std::collections::HashSet::new();
        for d in &it.depends_on {
            if !seen.insert(d.as_str()) {
                return Err(refusal(format!("item {n} names one dependency twice")));
            }
            match pos.get(d.as_str()) {
                None => return Err(refusal(format!("item {n} depends on a key that is not in the plan"))),
                Some(m) if *m == n => return Err(refusal(format!("item {n} depends on itself"))),
                Some(_) => {}
            }
        }
    }
    // A cycle: repeatedly remove items whose dependencies are all removed.
    let mut left: Vec<usize> = (0..plan.items.len()).collect();
    let mut done: std::collections::HashSet<&str> = std::collections::HashSet::new();
    while !left.is_empty() {
        let before = left.len();
        left.retain(|i| {
            let it = &plan.items[*i];
            if it.depends_on.iter().all(|d| done.contains(d.as_str())) {
                done.insert(it.key.as_str());
                false
            } else {
                true
            }
        });
        if left.len() == before {
            let names: Vec<String> = left.iter().map(|i| (i + 1).to_string()).collect();
            return Err(refusal(format!("the dependencies of items {} form a cycle", names.join(", "))));
        }
    }
    // The store's own check, which the insertion repeats.
    super::store::check_plan(&new_items(plan), rules.max_items).map_err(|_| refusal("the plan breaks an item rule"))
}

/// The plan's items as the store inserts them at the approval.
pub fn new_items(plan: &Plan) -> Vec<NewItem<'_>> {
    plan.items
        .iter()
        .map(|i| NewItem {
            key: &i.key,
            title: i.title.trim(),
            goal: i.goal.trim(),
            level: &i.level,
            depends_on: i.depends_on.iter().map(String::as_str).collect(),
        })
        .collect()
}

/// The auto-start rule (ruling Q5): a plan with one item, level simple,
/// result mode draft_pr, and none of the risk criteria ([`risk_reasons`])
/// is approved by code, when every provider the table may choose for each
/// item's level is a main vendor (review C2-07: an item's level is the
/// lead's proposal from the text it read, so code does not start a
/// non-main-vendor provider without the operator). Every other plan waits
/// for the operator; a merge plan never starts by itself.
pub fn approved_by_code(plan: &Plan, min_confidence: f64, table: &crate::models::ModelsConfig) -> bool {
    plan.items.iter().all(|i| crate::models::level_on_main_vendors(table, &i.level))
        && plan.result_mode == ResultMode::DraftPr
        && plan.items.len() == 1
        && plan.items[0].level == "simple"
        && risk_reasons(&plan.criteria.as_criteria(), min_confidence).is_empty()
}

/// The text of a plan version: rendered by code from the validated plan,
/// shown on the dashboard and by `nucleus work show` (`plan_versions.text`).
pub fn render(plan: &Plan) -> String {
    let c = &plan.criteria;
    let yes = |b: bool| if b { "yes" } else { "no" };
    let mut out = format!(
        "Result mode: {}\nRisk: change size {}; schema {}; security {}; public API {}; confidence {:.2}\n",
        plan.result_mode.as_str(),
        c.change_size,
        yes(c.schema_impact),
        yes(c.security_impact),
        yes(c.public_api_impact),
        c.confidence
    );
    for (n, it) in plan.items.iter().enumerate() {
        let deps = if it.depends_on.is_empty() { "-".to_string() } else { it.depends_on.join(", ") };
        out.push_str(&format!(
            "\n{}. {} [{}] {}\n   depends on: {deps}\n   {}\n",
            n + 1,
            it.key,
            it.level,
            it.title.trim(),
            it.goal.trim().replace('\n', "\n   ")
        ));
    }
    out
}

// ── the plan markers ────────────────────────────────────────────────────

pub const PLAN_OPEN: &str = "===PLAN===";
pub const PLAN_CLOSE: &str = "===END PLAN===";

/// The text between the last `open` line and the following `close` line.
fn last_block<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.rfind(open)? + open.len();
    let rest = &text[start..];
    let end = rest.find(close)?;
    Some(rest[..end].trim())
}

/// Split a lead reply into the text for the operator and the plan it
/// proposes, if any. The plan markers are replaced by visible headings
/// (`label` names the plan version).
pub fn split_plan(reply: &str, label: &str) -> (String, Option<String>) {
    let Some(plan) = last_block(reply, PLAN_OPEN, PLAN_CLOSE) else {
        return (reply.trim().to_string(), None);
    };
    let plan = plan.to_string();
    let (open, close) = shown_markers(label);
    let shown = reply.replace(PLAN_OPEN, &open).replace(PLAN_CLOSE, &close);
    (shown.trim().to_string(), (!plan.is_empty()).then_some(plan))
}

/// The label of plan version `v` in a shown reply: `plan v<v>`.
pub fn plan_label(v: i64) -> String {
    format!("plan v{v}")
}

/// The lines [`split_plan`] puts in place of the plan markers:
/// `── <label> ──` and `── end of <label> ──`.
pub fn shown_markers(label: &str) -> (String, String) {
    (format!("── {label} ──"), format!("── end of {label} ──"))
}

/// Where the plan labelled `label` lies in a reply [`split_plan`] showed:
/// from the last start line to the first end line after it.
fn shown_plan_span(shown: &str, label: &str) -> Option<(usize, usize)> {
    let (open, close) = shown_markers(label);
    let start = shown.rfind(&open)?;
    let end = start + shown[start..].find(&close)? + close.len();
    Some((start, end))
}

/// The plan labelled `label` in a reply [`split_plan`] showed, trimmed.
pub fn shown_plan<'a>(shown: &'a str, label: &str) -> Option<&'a str> {
    let (start, end) = shown_plan_span(shown, label)?;
    let (open, close) = shown_markers(label);
    Some(shown[start + open.len()..end - close.len()].trim())
}

/// `shown` with the plan labelled `label`, markers included, replaced by
/// `with`. Unchanged when the markers are not there.
pub fn replace_shown_plan(shown: &str, label: &str, with: &str) -> String {
    match shown_plan_span(shown, label) {
        Some((start, end)) => format!("{}{with}{}", &shown[..start], &shown[end..]),
        None => shown.to_string(),
    }
}

// ── risk criteria ───────────────────────────────────────────────────────

/// The risk criteria of a change: what a plan carries, and what the issue
/// pipeline's eval reported for runs created before migration 25.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, rename = "WorkEvalCriteria")]
pub struct Criteria {
    /// `small` | `medium` | `large`.
    pub change_size: String,
    pub schema_impact: bool,
    pub security_impact: bool,
    pub public_api_impact: bool,
    /// 0.0 – 1.0.
    pub confidence: f64,
}

/// The eval of a run created before migration 25, as stored
/// (`runs.eval_json`): shown by `nucleus work show` and the dashboard as
/// the run's history. Nothing writes it any more.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, rename = "WorkEval")]
pub struct EvalResult {
    /// What the eval agent said: `simple` | `complex` | `feature`.
    pub classification: String,
    /// What the pipeline did with it.
    pub effective: String,
    pub summary: String,
    pub reasons: Vec<String>,
    pub criteria: Criteria,
    /// Why the pipeline raised a `simple` to `complex`; empty otherwise.
    pub escalations: Vec<String>,
}

/// The risk criteria that hold for `c` (ruling Q5: a plan with any of them
/// waits for the operator): a schema, security impact, a public API, a
/// large change, a confidence below `min_confidence`. Empty when none holds.
pub fn risk_reasons(c: &Criteria, min_confidence: f64) -> Vec<String> {
    let mut why = Vec::new();
    if c.schema_impact {
        why.push("the change touches a schema".to_string());
    }
    if c.security_impact {
        why.push("the change has security impact".to_string());
    }
    if c.public_api_impact {
        why.push("the change touches a public API".to_string());
    }
    if c.change_size == "large" {
        why.push("the change is large".to_string());
    }
    if c.confidence < min_confidence {
        why.push(format!("the confidence {:.2} is below {:.2}", c.confidence, min_confidence));
    }
    why
}

#[cfg(test)]
mod tests;
