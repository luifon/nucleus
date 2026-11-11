//! The code-written notes added to a checked reply (ADR-044), for the Rust
//! venues: the Discord bot, the dashboard chat, skill-fires and task
//! results. Configurable under `[checked_output.texts]`. The WhatsApp bot
//! has its own copies in `messaging/whatsapp/src/texts.ts`.

use super::actions::{ActionKind, Finding, Verdict};
use serde::{Deserialize, Serialize};

/// How a note names an action kind.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct ActionLabels {
    pub whatsapp_message: String,
    pub reminder_scheduled: String,
    pub reminder_fired: String,
    pub reminder_cancelled: String,
    pub task_started: String,
    pub task_finished: String,
    pub task_delivered: String,
    pub push: String,
    pub draft_pr: String,
    pub issue_comment: String,
    pub discord_message: String,
}

impl Default for ActionLabels {
    fn default() -> Self {
        Self {
            whatsapp_message: "a WhatsApp message sent".into(),
            reminder_scheduled: "a reminder scheduled".into(),
            reminder_fired: "a reminder fired".into(),
            reminder_cancelled: "a reminder cancelled".into(),
            task_started: "a task started".into(),
            task_finished: "a task finished".into(),
            task_delivered: "a task result delivered".into(),
            push: "a push".into(),
            draft_pr: "a draft pull request".into(),
            issue_comment: "an issue comment".into(),
            discord_message: "a Discord message sent".into(),
        }
    }
}

impl ActionLabels {
    pub fn get(&self, kind: ActionKind) -> &str {
        match kind {
            ActionKind::WhatsappMessage => &self.whatsapp_message,
            ActionKind::ReminderScheduled => &self.reminder_scheduled,
            ActionKind::ReminderFired => &self.reminder_fired,
            ActionKind::ReminderCancelled => &self.reminder_cancelled,
            ActionKind::TaskStarted => &self.task_started,
            ActionKind::TaskFinished => &self.task_finished,
            ActionKind::TaskDelivered => &self.task_delivered,
            ActionKind::Push => &self.push,
            ActionKind::DraftPr => &self.draft_pr,
            ActionKind::IssueComment => &self.issue_comment,
            ActionKind::DiscordMessage => &self.discord_message,
        }
    }
}

/// The note texts. `{tool}` is a tool name, `{action}` an action label
/// (with the store identifier the statement named, when it named one),
/// `{error}` why the check could not run.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct NoteTexts {
    pub step_failed: String,
    pub not_found: String,
    pub not_checkable: String,
    pub check_failed: String,
    pub labels: ActionLabels,
}

impl Default for NoteTexts {
    fn default() -> Self {
        Self {
            step_failed: "⚠️ A step failed: {tool}".into(),
            not_found: "⚠️ Not found in the records: {action}".into(),
            not_checkable: "ℹ️ Not checkable: {action}".into(),
            check_failed: "⚠️ The statements about actions in this reply were not checked: {error}".into(),
            labels: ActionLabels::default(),
        }
    }
}

/// The label of a finding's action, with its store identifier.
pub fn action_label(labels: &ActionLabels, f: &Finding) -> String {
    let base = labels.get(f.kind);
    match f.reference.as_deref() {
        None => base.to_string(),
        Some(r) => match f.kind {
            ActionKind::ReminderScheduled | ActionKind::ReminderFired | ActionKind::ReminderCancelled => {
                format!("{base} (#{r})")
            }
            ActionKind::Push | ActionKind::DraftPr | ActionKind::IssueComment => format!("{base} (item #{r})"),
            _ => format!("{base} ({r})"),
        },
    }
}

/// The note lines for a reply: one per unmentioned tool failure, one per
/// statement no record confirms or that cannot be checked, and one when the
/// check itself failed.
pub fn note_lines(texts: &NoteTexts, failures: &[String], findings: &[Finding], check_error: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = failures.iter().map(|t| texts.step_failed.replace("{tool}", t)).collect();
    for f in findings {
        let tpl = match f.verdict {
            Verdict::Confirmed => continue,
            Verdict::NotFound => &texts.not_found,
            Verdict::NotCheckable => &texts.not_checkable,
        };
        let line = tpl.replace("{action}", &action_label(&texts.labels, f));
        if !out.contains(&line) {
            out.push(line);
        }
    }
    if let Some(e) = check_error {
        out.push(texts.check_failed.replace("{error}", e));
    }
    out
}

/// `reply` followed by its notes after a blank line; `reply` unchanged
/// when there is nothing to note.
pub fn annotate(reply: &str, texts: &NoteTexts, failures: &[String], findings: &[Finding], check_error: Option<&str>) -> String {
    with_notes(reply, &note_lines(texts, failures, findings, check_error))
}

/// `reply` followed by `lines` after a blank line; unchanged for none.
pub fn with_notes(reply: &str, lines: &[String]) -> String {
    if lines.is_empty() {
        return reply.to_string();
    }
    format!("{}\n\n{}", reply.trim_end(), lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_follow_the_reply_and_skip_confirmed_statements() {
        let t = NoteTexts::default();
        let findings = vec![
            Finding { kind: ActionKind::WhatsappMessage, reference: None, verdict: Verdict::Confirmed },
            Finding { kind: ActionKind::ReminderCancelled, reference: Some("4".into()), verdict: Verdict::NotFound },
            Finding { kind: ActionKind::DiscordMessage, reference: None, verdict: Verdict::NotCheckable },
        ];
        let out = annotate("Done.\n", &t, &["Bash".into()], &findings, None);
        assert_eq!(
            out,
            "Done.\n\n⚠️ A step failed: Bash\n⚠️ Not found in the records: a reminder cancelled (#4)\nℹ️ Not checkable: a Discord message sent"
        );
        assert_eq!(annotate("Done.", &t, &[], &findings[..1], None), "Done.");
    }

    #[test]
    fn the_texts_and_labels_can_be_overridden_in_nucleus_toml() {
        let cfg: crate::config::CheckedOutputConfig = toml::from_str(
            "lookback_mins = 5\n[texts]\nstep_failed = \"Falhou: {tool}\"\n[texts.labels]\npush = \"um push\"\n",
        )
        .unwrap();
        assert_eq!(cfg.lookback_mins, 5);
        assert_eq!(cfg.list_hours, 24, "unset keys keep their defaults");
        assert_eq!(cfg.texts.step_failed, "Falhou: {tool}");
        assert_eq!(cfg.texts.not_found, NoteTexts::default().not_found);
        assert_eq!(cfg.texts.labels.push, "um push");
        assert_eq!(cfg.texts.labels.draft_pr, "a draft pull request");
    }
}
