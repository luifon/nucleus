//! The intake model (ADR-049 §3.1, C11): it reads only the operator's own
//! free words and returns a short structured answer. The request is built
//! by code and carries exactly three things: his text, where it came from
//! (a code-owned origin name), and the code-built list of profiles with
//! their allowed kinds and the levels. No issue text, event payload, title,
//! file content or agent output, ever. Profile names and descriptions come
//! from the private registry, which the operator writes; each description
//! is cut at [`DESCRIPTION_CHARS`].
//!
//! The answer is data: a closed set of kinds, a profile that must exist, a
//! level from the closed set, a repository that must be configured.
//! Anything else is [`Reading::Unclear`]; code asks a code-owned question.

use super::Kind;
use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Longest profile description in a request.
pub const DESCRIPTION_CHARS: usize = 200;
/// Longest operator text the model reads.
pub const MAX_WORDS_CHARS: usize = 4_000;

/// One profile the operator may give work to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Offer {
    pub name: String,
    /// `engineer` or `area`.
    pub kind: String,
    /// From the private registry, cut at [`DESCRIPTION_CHARS`].
    pub description: Option<String>,
    /// The kinds of work it accepts.
    pub allowed: Vec<String>,
    /// An engineer's repository (`owner/name`, a configured one).
    pub repo: Option<String>,
}

/// The request to the interpreter: built by code, nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Request {
    /// The operator's own words.
    pub text: String,
    /// Where they came from (`terminal`, later `whatsapp-dm`, `dashboard`).
    pub origin: String,
    pub profiles: Vec<Offer>,
    /// The levels (ADR-049 §4.1).
    pub levels: Vec<String>,
}

/// The interpreter: a one-shot session with no tools in production.
#[async_trait::async_trait]
pub trait Interpreter: Send + Sync {
    /// The raw answer; [`parse_reading`] validates it.
    async fn interpret(&self, request: &Request) -> Result<String>;
}

pub const SYSTEM_PROMPT: &str = "You route the operator's request to one of his agent profiles. \
You get his words, where they came from, and the list of profiles with the kinds of work each accepts. \
Answer with exactly one JSON object and nothing else: \
{\"kind\": \"reply\" | \"task\" | \"run\" | \"unclear\", \"profile\": <a profile name from the list or null>, \
\"level\": \"lead\" | \"hard\" | \"simple\" | null, \"repo\": <the profile's repository for a run, or null>}. \
reply: he wants an answer or an explanation. task: one piece of background work. run: a change to a repository, \
planned by its engineer. Use only a profile and a kind the list allows. When you are not sure, answer kind unclear.";

/// The prompt: the request as JSON.
pub fn render_prompt(r: &Request) -> String {
    format!("The request, as JSON:\n{}", serde_json::to_string_pretty(r).unwrap_or_default())
}

/// What the interpreter's answer means after validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading {
    Assign { kind: Kind, profile: String, level: String, repo: Option<String> },
    Unclear,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    kind: String,
    profile: Option<String>,
    level: Option<String>,
    repo: Option<String>,
}

/// Validate the raw answer against the request: one JSON object of the
/// schema (a fenced block is accepted), a kind of the closed set, a
/// profile of the list whose allowed kinds contain it, a level of the list,
/// and for a run the profile's own configured repository. Anything else is
/// [`Reading::Unclear`].
pub fn parse_reading(raw: &str, request: &Request) -> Reading {
    let t = raw.trim();
    let t = t.strip_prefix("```json").or_else(|| t.strip_prefix("```")).unwrap_or(t);
    let t = t.strip_suffix("```").unwrap_or(t).trim();
    let Ok(r) = serde_json::from_str::<Raw>(t) else { return Reading::Unclear };
    let Some(kind) = Kind::parse(&r.kind) else { return Reading::Unclear };
    let Some(name) = r.profile else { return Reading::Unclear };
    let Some(offer) = request.profiles.iter().find(|p| p.name == name) else { return Reading::Unclear };
    if !offer.allowed.iter().any(|k| k == kind.as_str()) {
        return Reading::Unclear;
    }
    let Some(level) = r.level.filter(|l| request.levels.contains(l)) else { return Reading::Unclear };
    let repo = match kind {
        Kind::Run => match (r.repo, &offer.repo) {
            (Some(asked), Some(own)) if asked.eq_ignore_ascii_case(own) => Some(own.clone()),
            _ => return Reading::Unclear,
        },
        _ if r.repo.is_some() => return Reading::Unclear,
        _ => None,
    };
    Reading::Assign { kind, profile: offer.name.clone(), level, repo }
}

/// The production interpreter.
pub struct SessionInterpreter {
    pub workspace_root: std::path::PathBuf,
    pub claude: crate::config::ClaudeConfig,
}

#[async_trait::async_trait]
impl Interpreter for SessionInterpreter {
    async fn interpret(&self, request: &Request) -> Result<String> {
        use crate::session_profile::{ProfileContext, SessionProfile};
        let ctx = ProfileContext {
            workspace_root: &self.workspace_root,
            claude: &self.claude,
            tmux_session: crate::work::decide::INTERPRETER_TMUX,
            agent_label: "intake-interpreter",
        };
        let out = SessionProfile::one_shot_no_tools(&ctx)
            .system_prompt(SYSTEM_PROMPT)
            .window_name("intake")
            .run_one_shot(&render_prompt(request))
            .await?;
        Ok(out.reply)
    }
}
