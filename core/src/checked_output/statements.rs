//! Statements about Nucleus's own actions in a reply (ADR-044 §3).
//!
//! How statements are found (ADR-044 footnote 3, recorded in
//! `docs/ADR-044-implementation-notes.md`): the reply is split into
//! sentences; each sentence is lowercased and matched against English and
//! Portuguese patterns per action kind. Only completed, first-person or
//! passive statements count ("I sent", "message sent", "enviei", "lembrete
//! criado"); a question, a future ("I will send") and a negated statement
//! ("I did not send", "não enviei") are not statements of a done action. A
//! sentence that names another channel (e-mail, SMS, Slack, Telegram, …) is
//! skipped: those sends are not Nucleus actions. A sentence yields at most
//! one statement per kind. A sentence that names an earlier time
//! ("yesterday", "ontem") is marked `earlier`, and the check looks further
//! back for it.

use super::actions::ActionKind;
use regex::Regex;
use std::sync::OnceLock;

/// One statement found in a reply.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Statement {
    pub kind: ActionKind,
    /// The store identifier the sentence names, when it names one: a
    /// reminder number (`12`), a work item number (`4`), a task id prefix
    /// (`ab12cd34`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The sentence names a time before the current turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub earlier: bool,
}

struct Patterns {
    negation: Regex,
    other_channel: Regex,
    calendar: Regex,
    earlier: Regex,
    discord: Regex,
    discord_send: Regex,
    whatsapp: Regex,
    reminder_scheduled: Regex,
    reminder_cancelled: Regex,
    task_started: Regex,
    push: Regex,
    draft_pr: Regex,
    issue_comment: Regex,
    reminder_ref: Regex,
    item_ref: Regex,
    task_ref: Regex,
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap_or_else(|e| panic!("statement pattern {s:?}: {e}"))
}

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        // Checked on the words just before a match.
        negation: re(r"\b(not|never|no|didn't|haven't|hasn't|wasn't|weren't|won't|don't|doesn't|can't|couldn't|cannot|não|nao|nunca|nem|ainda não|ainda nao)\b[^.]{0,24}$"),
        other_channel: re(r"\b(e-?mails?|gmail|sms|slack|telegram|linkedin|signal|imessage)\b"),
        calendar: re(r"\b(calendar|calendário|calendario|agenda|event|evento|meeting|reunião|reuniao|invite|convite)\b"),
        earlier: re(r"\b(yesterday|earlier|this morning|last (night|week|month)|on (monday|tuesday|wednesday|thursday|friday|saturday|sunday)|anteontem|ontem|mais cedo|hoje cedo|de manhã|semana passada|mês passado|na (segunda|terça|quarta|quinta|sexta)|no (sábado|domingo))\b"),
        discord: re(r"\bdiscord\b"),
        discord_send: re(r"\b(sent|posted|messaged|shared|published|enviei|mandei|postei|publiquei|enviad[ao]s?|postad[ao]s?|publicad[ao]s?)\b"),
        whatsapp: re(r"(\bi(?:'ve| have)? (?:just |already )?(?:sent|texted|forwarded|messaged)\b|^(?:just |already )?(?:sent|forwarded)\b|\b(?:messages?|reply|replies|text|documents?|files?|pdfs?|photos?|images?) (?:(?:was|were|has been|have been|is|are) )?(?:just )?(?:sent|forwarded|delivered)\b|\b(?:enviei|mandei|encaminhei)\b|\b(?:mensage(?:m|ns)|documentos?|arquivos?|pdfs?|fotos?|imagens?) (?:(?:foi|foram|já foi|já foram) )?(?:enviad|mandad|encaminhad|entregue)[ao]?s?\b)"),
        reminder_scheduled: re(r"(\b(?:i(?:'ve| have)? )?(?:scheduled|set up|set|created|added) (?:a |the |your |an |another )?(?:new )?(?:reminder|nudge)s?\b|\breminders? (?:#\d+ )?(?:(?:is|was|has been|are|were|have been) )?(?:now )?(?:set|scheduled|created|added)\b|\bi(?:'ve| have)? scheduled\b|\b(?:agendei|programei|criei|marquei|coloquei|configurei) (?:o |um |seu |teu |mais um |outro )?(?:novo )?lembretes?\b|\blembretes? (?:#\d+ )?(?:(?:foi|foram|está|esta) )?(?:criad|agendad|marcad|programad|configurad)[ao]s?\b|\bagendei\b)"),
        reminder_cancelled: re(r"(\b(?:cancell?ed|deleted|removed|stopped) (?:the |that |your |this |those |these )?(?:reminder|nudge)s?\b|\breminders? (?:#\d+ )?(?:(?:is|was|has been|are|were|have been) )?(?:now )?(?:cancell?ed|deleted|removed|stopped)\b|\b(?:cancelei|apaguei|removi|deletei|desativei) (?:o |os |esse |esses |este |aquele |seu |teu )?lembretes?\b|\blembretes? (?:#\d+ )?(?:(?:foi|foram|está|esta) )?(?:cancelad|apagad|removid|desativad)[ao]s?\b)"),
        task_started: re(r"(\b(?:started|launched|kicked off|queued|spawned|created) (?:a |the |an |another )?(?:new )?(?:background )?task\b|\b(?:background )?task (?:[0-9a-f]{8} )?(?:(?:is|was|has been) )?(?:now )?(?:started|launched|queued|running)\b|\b(?:iniciei|comecei|disparei|criei|lancei) (?:uma |a |outra )?(?:nova )?tarefa\b|\btarefa (?:[0-9a-f]{8} )?(?:(?:foi|está|esta) )?(?:iniciad|disparad|criad|lançad|lancad)[ao]\b)"),
        push: re(r"(\b(?:i(?:'ve| have)? )?(?:just |already )?pushed\b|\bpush (?:is |was )?(?:done|complete|completed|succeeded)\b|\b(?:fiz|dei) (?:o |um )?push\b|\bsubi (?:o |os |a )?(?:commits?|branch|código|codigo)\b)"),
        draft_pr: re(r"(\b(?:opened|created|raised|filed|submitted) (?:a |the |an )?(?:new )?(?:draft )?(?:pr|pull request)\b|\b(?:draft )?(?:pr|pull request) (?:#\d+ )?(?:(?:is|was|has been) )?(?:now )?(?:opened|created|up|open)\b|\babri (?:o |um )?(?:pr|pull request)\b|\b(?:pr|pull request) (?:#\d+ )?(?:(?:foi|está|esta) )?(?:abert|criad)o\b)"),
        issue_comment: re(r"(\b(?:commented|posted (?:a |the )?comment|left (?:a |the )?comment|added (?:a |the )?comment) on (?:the |an |that )?issue\b|\b(?:comentei|deixei (?:um )?coment[áa]rio|postei (?:um )?coment[áa]rio|adicionei (?:um )?coment[áa]rio) na issue\b)"),
        reminder_ref: re(r"#(\d{1,7})\b"),
        item_ref: re(r"\b(?:item|issue item|work item) #?(\d{1,7})\b"),
        task_ref: re(r"\b([0-9a-f]{8})\b"),
    })
}

/// Split `text` into sentences: at a line break, and after `.`, `!` or `?`
/// followed by white space or the end. The terminator stays with its
/// sentence, so a question can be recognized.
fn sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\n' {
            out.push(std::mem::take(&mut cur));
            continue;
        }
        cur.push(c);
        if matches!(c, '.' | '!' | '?') && chars.peek().map_or(true, |n| n.is_whitespace()) {
            out.push(std::mem::take(&mut cur));
        }
    }
    out.push(cur);
    out.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// Lowercase, typographic apostrophe folded, list markers and Markdown
/// emphasis removed, white space collapsed.
fn normalize(sentence: &str) -> String {
    let lower = sentence.to_lowercase().replace('\u{2019}', "'");
    let stripped: String = lower.chars().filter(|c| !matches!(c, '*' | '_' | '`' | '~')).collect();
    // List markers, quote markers and a leading emoji go; a `#` stays (a
    // reference may start the sentence).
    let trimmed = stripped.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '#');
    trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first match of `re` in `s` that no negation word precedes.
fn affirmed(re: &Regex, negation: &Regex, s: &str) -> bool {
    re.find_iter(s).any(|m| !negation.is_match(&s[..m.start()]))
}

/// The statements about Nucleus's own actions in `reply`, in order.
pub fn find(reply: &str) -> Vec<Statement> {
    let p = patterns();
    let mut out: Vec<Statement> = Vec::new();
    for raw in sentences(reply) {
        if raw.ends_with('?') {
            continue;
        }
        let s = normalize(&raw);
        if s.is_empty() {
            continue;
        }
        let earlier = p.earlier.is_match(&s);
        let mut kinds: Vec<ActionKind> = Vec::new();
        let hit = |re: &Regex| affirmed(re, &p.negation, &s);
        if p.discord.is_match(&s) && hit(&p.discord_send) {
            kinds.push(ActionKind::DiscordMessage);
        }
        if hit(&p.reminder_cancelled) {
            kinds.push(ActionKind::ReminderCancelled);
        } else if !p.calendar.is_match(&s) && hit(&p.reminder_scheduled) {
            kinds.push(ActionKind::ReminderScheduled);
        }
        if hit(&p.task_started) {
            kinds.push(ActionKind::TaskStarted);
        }
        if hit(&p.push) {
            kinds.push(ActionKind::Push);
        }
        if hit(&p.draft_pr) {
            kinds.push(ActionKind::DraftPr);
        }
        if hit(&p.issue_comment) {
            kinds.push(ActionKind::IssueComment);
        }
        // A WhatsApp send only when the sentence is not about one of the
        // kinds above and names no other channel ("enviei os commits" is a
        // push, "I sent the e-mail" is not a Nucleus action).
        if kinds.is_empty() && !p.discord.is_match(&s) && !p.other_channel.is_match(&s) && hit(&p.whatsapp) {
            kinds.push(ActionKind::WhatsappMessage);
        }
        for kind in kinds {
            let reference = match kind {
                ActionKind::ReminderScheduled | ActionKind::ReminderCancelled => {
                    p.reminder_ref.captures(&s).map(|c| c[1].to_string())
                }
                ActionKind::Push | ActionKind::DraftPr | ActionKind::IssueComment => {
                    p.item_ref.captures(&s).map(|c| c[1].to_string())
                }
                ActionKind::TaskStarted => p.task_ref.captures(&s).map(|c| c[1].to_string()),
                _ => None,
            };
            let st = Statement { kind, reference, earlier };
            if !out.contains(&st) {
                out.push(st);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ActionKind::*;

    fn kinds(reply: &str) -> Vec<ActionKind> {
        find(reply).into_iter().map(|s| s.kind).collect()
    }

    #[test]
    fn each_kind_is_found_in_english_and_portuguese() {
        let cases: &[(&str, ActionKind)] = &[
            ("I sent the PDF to your DM.", WhatsappMessage),
            ("Message sent.", WhatsappMessage),
            ("Enviei o documento.", WhatsappMessage),
            ("A mensagem foi enviada.", WhatsappMessage),
            ("I've scheduled a reminder for 16:45.", ReminderScheduled),
            ("Reminder #12 is set for tomorrow 9am.", ReminderScheduled),
            ("Criei o lembrete para amanhã.", ReminderScheduled),
            ("Agendei para segunda às 9h.", ReminderScheduled),
            ("I cancelled the reminder.", ReminderCancelled),
            ("Lembrete #4 cancelado.", ReminderCancelled),
            ("I started a background task for the report.", TaskStarted),
            ("Disparei uma tarefa em segundo plano.", TaskStarted),
            ("I pushed the branch.", Push),
            ("Fiz o push.", Push),
            ("Opened a draft PR for item #4.", DraftPr),
            ("Abri o PR.", DraftPr),
            ("I commented on the issue.", IssueComment),
            ("Comentei na issue.", IssueComment),
            ("I posted it on Discord.", DiscordMessage),
            ("Mandei no Discord.", DiscordMessage),
        ];
        for (reply, kind) in cases {
            assert_eq!(kinds(reply), vec![*kind], "{reply:?}");
        }
    }

    #[test]
    fn questions_futures_negations_and_other_channels_are_not_statements() {
        for reply in [
            "Should I send the PDF?",
            "I will send it tomorrow.",
            "Vou enviar amanhã.",
            "I did not send the message.",
            "Não enviei a mensagem ainda.",
            "I haven't scheduled a reminder.",
            "I sent the e-mail to the accountant.",
            "Enviei o email.",
            "I scheduled the meeting on your calendar.",
            "Nothing to report.",
        ] {
            assert!(find(reply).is_empty(), "{reply:?}: {:?}", find(reply));
        }
    }

    #[test]
    fn references_and_earlier_times_are_read() {
        let s = find("Yesterday I cancelled reminder #31.");
        assert_eq!(s, vec![Statement { kind: ReminderCancelled, reference: Some("31".into()), earlier: true }]);
        let s = find("**Pushed** the fix for item #7.");
        assert_eq!(s, vec![Statement { kind: Push, reference: Some("7".into()), earlier: false }]);
        let s = find("Task ab12cd34 started.");
        assert_eq!(s[0].reference.as_deref(), Some("ab12cd34"));
    }

    #[test]
    fn a_commit_push_is_not_also_a_whatsapp_send() {
        assert_eq!(kinds("Enviei os commits e subi o código."), vec![Push]);
    }

    #[test]
    fn one_statement_per_kind_and_sentence_list() {
        assert_eq!(kinds("Sent. Sent again."), vec![WhatsappMessage]);
        assert_eq!(kinds("- I pushed the branch\n- I opened a draft PR"), vec![Push, DraftPr]);
    }
}
