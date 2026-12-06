//! Route the operator's words to a configured repository through a
//! structured model response. The request includes the words, their
//! code-owned origin and the configured repository names.

use anyhow::Result;
use serde::{Deserialize, Serialize};

/// Longest operator text the model reads.
pub const MAX_WORDS_CHARS: usize = 4_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Request {
    pub text: String,
    pub origin: String,
    pub repositories: Vec<String>,
}

/// The interpreter: a one-shot session with no tools in production.
#[async_trait::async_trait]
pub trait Interpreter: Send + Sync {
    /// The raw answer; [`parse_reading`] validates it.
    async fn interpret(&self, request: &Request) -> Result<String>;
}

pub const SYSTEM_PROMPT: &str = "If the operator requests a change to one of the configured repositories, \
return that repository. Use the repository list in the request. Otherwise return null. \
Answer with exactly one JSON object: {\"repo\": <a configured repository name or null>}.";

/// The prompt: the request as JSON.
pub fn render_prompt(r: &Request) -> String {
    format!("The request, as JSON:\n{}", serde_json::to_string_pretty(r).unwrap_or_default())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    repo: Option<String>,
}

/// Return the configured name for a valid selection. A JSON fence is accepted.
pub fn selected_repo<'a>(raw: &str, request: &'a Request) -> Option<&'a str> {
    let text = raw.trim();
    let text = text.strip_prefix("```json").or_else(|| text.strip_prefix("```")).unwrap_or(text);
    let text = text.strip_suffix("```").unwrap_or(text).trim();
    let selected = serde_json::from_str::<Raw>(text).ok()?.repo?;
    request.repositories.iter().find(|repo| repo.eq_ignore_ascii_case(&selected)).map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_must_name_a_configured_repository() {
        let request = Request { text: String::new(), origin: "terminal".into(), repositories: vec!["owner/project".into()] };
        assert_eq!(selected_repo(r#"{"repo":"Owner/Project"}"#, &request), Some("owner/project"));
        assert_eq!(selected_repo(r#"{"repo":"other/project"}"#, &request), None);
        assert_eq!(selected_repo(r#"{"repo":null}"#, &request), None);
        assert_eq!(selected_repo(r#"{"repo":"owner/project","profile":"retired"}"#, &request), None);
    }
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
