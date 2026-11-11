//! Statements about Nucleus's own actions in a reply (ADR-044 §3).
//!
//! How statements are found (ADR-044 footnote 3, recorded in
//! `docs/ADR-044-implementation-notes.md`):
//!
//! 1. The reply is split into sentences; a question is skipped. Each
//!    sentence is lowercased and split into **clauses** at `,` `;` `:`
//!    followed by white space, at a dash between spaces, and at the
//!    connectives "and", "but", "then", "so", "while", "e", "mas",
//!    "então", "depois", "porém", "enquanto". Every clause is checked on its
//!    own, so "I sent the PDF and scheduled a reminder" yields a WhatsApp
//!    send and a scheduled reminder, and a negation in one clause ("I didn't
//!    send it, but I pushed the branch") does not reach the next.
//! 2. Each kind has patterns of three forms. An **active** English verb
//!    ("sent", "pushed") counts only when its subject is the assistant: the
//!    words before it in the clause, after auxiliaries and adverbs ("have",
//!    "just", "already"), are empty or end with "I"/"we". An empty subject
//!    takes the subject of the sentence's previous clause, so in "You pushed
//!    the branch and opened a PR" both verbs belong to "you". A **passive**
//!    form ("message sent", "reminder #4 was cancelled", "the reminder
//!    fired") and a Portuguese **first-person** verb ("enviei", "agendei")
//!    carry their own subject.
//! 3. A match does not count when, within its clause, a negation precedes
//!    it ("I did not send", "não enviei"), a condition precedes it ("If I
//!    pushed the branch"), or a modal or future auxiliary stands right
//!    before it ("I will have scheduled", "I would have sent").
//! 4. A clause that names another channel (e-mail, SMS, Slack, …) or a code
//!    object (commits, a branch) yields no WhatsApp send; a clause about a
//!    calendar, meeting or event yields no reminder. A clause yields at most
//!    one statement per kind, and a WhatsApp send only when no other kind
//!    matched in it.
//!
//! Each statement keeps the details the check binds it with
//! ([`Detail`]): the reference it names (reminder `#12`, work item `#4` or
//! the branch `nucleus/item-4`, task id `ab12cd34`), a pull request or
//! comment URL, the medium and the recipient of a send, and the content
//! words of the clause.

use super::actions::ActionKind;
use regex::Regex;
use std::sync::OnceLock;

/// What a send statement says was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Medium {
    Document,
    Image,
}

/// Whom a send statement says it went to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recipient {
    /// "you", "your DM", "aqui", "te enviei".
    Operator,
    /// "the group", "no grupo".
    Group,
    /// Anyone else ("to the accountant", "para o João"): no store can say
    /// which chat that is.
    Other,
}

/// The details of a statement the check binds it to a record with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Detail {
    /// Content words of the clause (four letters or more, not a stop word
    /// or a word of the action vocabulary): compared with a reminder's or a
    /// task's title.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<Medium>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient: Option<Recipient>,
    /// A URL in the clause (a pull request or a comment).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// One statement found in a reply.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct Statement {
    pub kind: ActionKind,
    /// The store identifier the clause names, when it names one: a reminder
    /// number (`12`), a work item number (`4`), a task id prefix
    /// (`ab12cd34`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// The sentence names a time before the current turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub earlier: bool,
    #[serde(default)]
    pub detail: Detail,
}

/// How a pattern carries its subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// An English verb whose subject must be the assistant.
    Active,
    /// A passive or a third-person statement about the record itself.
    Passive,
    /// A Portuguese first-person verb.
    FirstPerson,
}

/// The subject of a clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Subject {
    Assistant,
    Other,
}

struct KindPatterns {
    kind: ActionKind,
    patterns: Vec<(Regex, Form)>,
}

struct Patterns {
    clause_split: Regex,
    negation: Regex,
    condition: Regex,
    modal_end: Regex,
    first_start: Regex,
    other_start: Regex,
    other_channel: Regex,
    code_object: Regex,
    calendar: Regex,
    earlier: Regex,
    discord: Regex,
    discord_send: Vec<(Regex, Form)>,
    kinds: Vec<KindPatterns>,
    whatsapp: Vec<(Regex, Form)>,
    reminder_ref: Regex,
    item_ref: Regex,
    task_ref: Regex,
    url: Regex,
    word: Regex,
    medium_document: Regex,
    medium_image: Regex,
    to_group: Regex,
    to_operator: Regex,
    to_other: Regex,
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap_or_else(|e| panic!("statement pattern {s:?}: {e}"))
}

fn forms(list: &[(&str, Form)]) -> Vec<(Regex, Form)> {
    list.iter().map(|(s, f)| (re(s), *f)).collect()
}

use Form::{Active, FirstPerson, Passive};

fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        clause_split: re(r"(?:[,;]\s+|:\s+|\s[—–-]\s|\s+(?:and|but|then|so|while|whereas|e|mas|então|entao|depois|porém|porem|enquanto)\s+)"),
        // Checked on the words before a match, within its clause.
        negation: re(r"\b(not|never|no|didn't|haven't|hasn't|hadn't|wasn't|weren't|won't|don't|doesn't|can't|couldn't|cannot|não|nao|nunca|nem)\b[^.]{0,24}$"),
        condition: re(r"\b(if|unless|whether|in case|suppose|supposing|assuming|once|se|caso|a menos que)\b"),
        modal_end: re(r"\b(will|would|could|should|might|may|must|shall|can|gonna|going to|to|vou|vai|vamos|irei|iremos|posso|poderia|podemos|devo|deveria|preciso|quero|pretendo)$"),
        first_start: re(r"^(?:i|we|eu|nós)\b"),
        other_start: re(r"^(?:you|he|she|they|someone|somebody|ci|the (?:user|operator|bot|team|client|worker|pipeline)|você|voce|vocês|voces|ele|ela|eles|elas|alguém|alguem|o (?:usuário|usuario|operador|cliente|bot)|a equipe)\b"),
        other_channel: re(r"\b(emails?|gmail|sms|slack|telegram|linkedin|signal|imessage)\b"),
        code_object: re(r"\b(commits?|branch(?:es)?|código|codigo|code|patch|pr|pull request)\b"),
        calendar: re(r"\b(calendar|calendário|calendario|agenda|event|evento|meeting|reunião|reuniao|invite|convite)\b"),
        earlier: re(r"\b(yesterday|earlier|this morning|last (night|week|month)|on (monday|tuesday|wednesday|thursday|friday|saturday|sunday)|anteontem|ontem|mais cedo|hoje cedo|de manhã|semana passada|mês passado|na (segunda|terça|quarta|quinta|sexta)|no (sábado|domingo))\b"),
        discord: re(r"\bdiscord\b"),
        discord_send: forms(&[
            (r"\b(?:sent|posted|messaged|shared|published)\b", Active),
            (r"\b(?:enviei|mandei|postei|publiquei)\b", FirstPerson),
            (r"\b(?:enviad|postad|publicad)[ao]s?\b", Passive),
        ]),
        kinds: vec![
            KindPatterns {
                kind: ActionKind::ReminderCancelled,
                patterns: forms(&[
                    (r"\breminders? (?:#\d+ )?(?:(?:is|was|has been|are|were|have been) )?(?:now )?(?:cancell?ed|deleted|removed|stopped)\b", Passive),
                    (r"\b(?:cancell?ed|deleted|removed|stopped) (?:the |that |your |this |those |these )?(?:reminder|nudge)s?\b", Active),
                    (r"\b(?:cancelei|apaguei|removi|deletei|desativei) (?:o |os |esse |esses |este |aquele |seu |teu )?lembretes?\b", FirstPerson),
                    (r"\blembretes? (?:#\d+ )?(?:(?:foi|foram|está|esta) )?(?:cancelad|apagad|removid|desativad)[ao]s?\b", Passive),
                ]),
            },
            KindPatterns {
                kind: ActionKind::ReminderFired,
                patterns: forms(&[
                    (r"\breminders? (?:#\d+ )?(?:(?:has|have|just|already) )*(?:fired|went off|triggered|(?:was|were|has been|have been) (?:delivered|sent|fired))\b", Passive),
                    (r"\blembretes? (?:#\d+ )?(?:já )?(?:disparou|dispararam|tocou|tocaram|(?:foi|foram) (?:disparad|entregu|enviad)[ao]s?)\b", Passive),
                ]),
            },
            KindPatterns {
                kind: ActionKind::ReminderScheduled,
                patterns: forms(&[
                    (r"\breminders? (?:#\d+ )?(?:(?:is|was|has been|are|were|have been) )?(?:now )?(?:set|scheduled|created|added)\b", Passive),
                    (r"\b(?:scheduled|set up|set|created|added) (?:a |the |your |an |another )?(?:new )?(?:reminder|nudge)s?\b", Active),
                    (r"\bscheduled\b", Active),
                    (r"\b(?:agendei|programei|criei|marquei|coloquei|configurei) (?:o |um |seu |teu |mais um |outro )?(?:novo )?lembretes?\b", FirstPerson),
                    (r"\bagendei\b", FirstPerson),
                    (r"\blembretes? (?:#\d+ )?(?:(?:foi|foram|está|esta) )?(?:criad|agendad|marcad|programad|configurad)[ao]s?\b", Passive),
                ]),
            },
            KindPatterns {
                kind: ActionKind::TaskStarted,
                patterns: forms(&[
                    (r"\b(?:background )?task (?:[0-9a-f]{8} )?(?:(?:is|was|has been) )?(?:now )?(?:started|launched|queued|running)\b", Passive),
                    (r"\b(?:started|launched|kicked off|queued|spawned|created) (?:a |the |an |another )?(?:new )?(?:follow-up |background )*task\b", Active),
                    (r"\b(?:iniciei|comecei|disparei|criei|lancei) (?:uma |a |outra )?(?:nova )?tarefa\b", FirstPerson),
                    (r"\btarefa (?:[0-9a-f]{8} )?(?:(?:foi|está|esta) )?(?:iniciad|disparad|criad|lançad|lancad)[ao]\b", Passive),
                ]),
            },
            KindPatterns {
                kind: ActionKind::TaskFinished,
                patterns: forms(&[
                    (r"\b(?:background )?task (?:[0-9a-f]{8} )?(?:(?:is|was|has|has been) )?(?:now )?(?:done|finished|completed|complete)\b", Passive),
                    (r"\b(?:completed|finished|wrapped up) (?:the |a |that |this )?(?:background )?task\b", Active),
                    (r"\b(?:concluí|conclui|terminei|finalizei) (?:a |essa |esta )?tarefa\b", FirstPerson),
                    (r"\btarefa (?:[0-9a-f]{8} )?(?:(?:foi|está|esta) )?(?:concluíd|concluid|finalizad|terminad)[ao]\b", Passive),
                ]),
            },
            KindPatterns {
                kind: ActionKind::TaskDelivered,
                patterns: forms(&[
                    (r"\b(?:task )?results? (?:of (?:the )?task (?:[0-9a-f]{8} )?)?(?:(?:was|has been|is) )?(?:now )?delivered\b", Passive),
                    (r"\bdelivered (?:the |a )?(?:task )?results?\b", Active),
                    (r"\bentreguei (?:o )?resultado\b", FirstPerson),
                    (r"\bresultado (?:da tarefa (?:[0-9a-f]{8} )?)?(?:(?:foi|está|esta) )?entregue\b", Passive),
                ]),
            },
            KindPatterns {
                kind: ActionKind::Push,
                patterns: forms(&[
                    (r"\b(?:branch|commits?|changes|fix|code) (?:(?:was|were|has been|have been|is|are) )?(?:now )?pushed\b", Passive),
                    (r"\bpush (?:is |was )?(?:done|complete|completed|succeeded)\b", Passive),
                    (r"\bpushed\b", Active),
                    (r"\b(?:fiz|dei) (?:o |um )?push\b", FirstPerson),
                    (r"\bsubi (?:o |os |a |as )?(?:commits?|branch|código|codigo|alterações|alteracoes)\b", FirstPerson),
                    (r"\b(?:enviei|mandei) (?:o |os )?commits?\b", FirstPerson),
                ]),
            },
            KindPatterns {
                kind: ActionKind::DraftPr,
                patterns: forms(&[
                    (r"\b(?:draft )?(?:pr|pull request) (?:#\d+ )?(?:(?:is|was|has been) )?(?:now )?(?:opened|created|up|open)\b", Passive),
                    (r"\b(?:opened|created|raised|filed|submitted) (?:a |the |an )?(?:new )?(?:draft )?(?:pr|pull request)\b", Active),
                    (r"\babri (?:o |um )?(?:pr|pull request)\b", FirstPerson),
                    (r"\b(?:pr|pull request) (?:#\d+ )?(?:(?:foi|está|esta) )?(?:abert|criad)o\b", Passive),
                ]),
            },
            KindPatterns {
                kind: ActionKind::IssueComment,
                patterns: forms(&[
                    (r"\b(?:commented|posted (?:a |the )?comment|left (?:a |the )?comment|added (?:a |the )?comment) on (?:the |an |that )?issue\b", Active),
                    (r"\b(?:comentei|deixei (?:um )?coment[áa]rio|postei (?:um )?coment[áa]rio|adicionei (?:um )?coment[áa]rio) na issue\b", FirstPerson),
                ]),
            },
        ],
        whatsapp: forms(&[
            (r"\b(?:messages?|reply|replies|text|documents?|files?|pdfs?|photos?|images?|audios?) (?:(?:was|were|has been|have been|is|are) )?(?:just )?(?:sent|forwarded|delivered)\b", Passive),
            (r"\b(?:sent|texted|forwarded|messaged)\b", Active),
            (r"\b(?:enviei|mandei|encaminhei)\b", FirstPerson),
            (r"\b(?:mensage(?:m|ns)|documentos?|arquivos?|pdfs?|fotos?|imagens?|áudios?|audios?) (?:(?:foi|foram|já foi|já foram) )?(?:enviad|mandad|encaminhad|entregue)[ao]?s?\b", Passive),
        ]),
        reminder_ref: re(r"(?:^|[^\w/])#(\d{1,7})\b"),
        item_ref: re(r"\b(?:item|issue item|work item) #?(\d{1,7})\b|\bnucleus/item-(\d{1,7})\b"),
        task_ref: re(r"\b([0-9a-f]{8})\b"),
        url: re(r"https?://[^\s<>()]+"),
        word: re(r"\p{L}{4,}"),
        medium_document: re(r"\b(pdfs?|documents?|documentos?|files?|arquivos?|anexos?|attachments?|planilhas?|spreadsheets?|relatório|relatorio|report)\b"),
        medium_image: re(r"\b(photos?|images?|pictures?|screenshots?|fotos?|imagens?|prints?)\b"),
        to_group: re(r"\b(group|grupo)\b"),
        to_operator: re(r"\b(you|your|yours|me|here|aqui|você|voce|vc|te|seu|sua)\b"),
        to_other: re(r"\b(?:to|para|pra) (?:the |a |an |o |a |os |as )?\p{L}+"),
    })
}

/// Words that never identify a record: stop words, time words and the
/// action vocabulary of the patterns.
const STOP_WORDS: &[&str] = &[
    "about", "after", "again", "also", "already", "another", "back", "background", "been", "before", "being",
    "cancelled", "canceled", "created", "daily", "delivered", "done", "each", "every", "evening", "finished",
    "completed", "fired", "first", "follow", "from", "have", "here", "hour", "hours", "just", "last", "later",
    "minute", "minutes", "monday", "month", "morning", "next", "night", "noon", "nudge", "once", "only", "other",
    "please", "remind", "reminder", "reminders", "result", "results", "running", "saturday", "schedule",
    "scheduled", "sent", "started", "sunday", "task", "tasks", "that", "their", "them", "then", "there", "these",
    "they", "this", "those", "thursday", "today", "tomorrow", "tonight", "tuesday", "wednesday", "week", "weekly",
    "weekday", "weekdays", "were", "what", "when", "will", "with", "your", "yours", "friday", "just", "queued",
    "launched", "added", "removed", "deleted", "stopped", "went", "triggered", "created",
    "agendei", "agora", "amanhã", "amanha", "antes", "cada", "como", "criei", "dentro", "depois", "desde",
    "diário", "diario", "domingo", "essa", "esse", "esta", "este", "isso", "lembrete", "lembretes", "manhã",
    "manha", "mais", "marquei", "minutos", "mês", "noite", "nova", "novo", "outra", "outro", "para", "pela",
    "pelo", "programei", "quarta", "quinta", "resultado", "sábado", "sabado", "segunda", "semana", "semanal",
    "sexta", "sobre", "tarde", "tarefa", "tarefas", "terça", "terca", "toda", "todas", "todo", "todos", "você",
    "voce", "hoje", "ontem", "horas", "iniciei", "comecei", "disparei", "lancei", "cancelei", "apaguei",
    "removi", "deletei", "desativei", "configurei", "coloquei", "concluí", "conclui", "terminei", "finalizei",
    "entreguei", "disparou", "tocou", "também", "tambem", "ainda", "aqui",
];

/// How many statements one reply has checked against the stores; the rest
/// are reported per kind as not checkable (bounded work and notes).
pub const MAX_CHECKED_STATEMENTS: usize = 12;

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
        if matches!(c, '.' | '!' | '?') && chars.peek().is_none_or(|n| n.is_whitespace()) {
            out.push(std::mem::take(&mut cur));
        }
    }
    out.push(cur);
    out.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// Lowercase, typographic apostrophe folded, contractions expanded, list
/// markers and Markdown emphasis removed, white space collapsed.
fn normalize(sentence: &str) -> String {
    let lower = sentence.to_lowercase().replace('\u{2019}', "'");
    let stripped: String = lower.chars().filter(|c| !matches!(c, '*' | '_' | '`' | '~')).collect();
    // List markers, quote markers and a leading emoji go; a `#` stays (a
    // reference may start the sentence).
    let trimmed = stripped.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '#');
    let joined = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut s = format!(" {joined} ");
    for (from, to) in [
        (" i've ", " i have "),
        (" we've ", " we have "),
        (" you've ", " you have "),
        (" they've ", " they have "),
        (" i'll ", " i will "),
        (" we'll ", " we will "),
        (" i'd ", " i would "),
        (" we'd ", " we would "),
        (" i'm ", " i am "),
        ("e-mail", "email"),
    ] {
        s = s.replace(from, to);
    }
    s.trim().to_string()
}

/// Words dropped from the end of a verb's prefix before its subject is
/// read: auxiliaries and adverbs.
const PREFIX_FILLER: &[&str] = &[
    "just", "already", "also", "then", "finally", "now", "successfully", "have", "has", "had", "indeed", "actually",
    "really", "since", "já", "ja", "também", "tambem", "ok", "okay", "done", "pronto", "feito", "so",
];

/// Words dropped from the start of a clause before its subject is read.
const LEAD_FILLER: &[&str] =
    &["ok", "okay", "done", "pronto", "feito", "also", "then", "so", "just", "já", "ja", "finally", "now", "and", "but", "e", "mas"];

fn trim_words(words: &mut Vec<&str>, fillers: &[&str], from_end: bool) {
    loop {
        let w = if from_end { words.last() } else { words.first() };
        match w {
            Some(w) if fillers.contains(&w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')) => {
                if from_end {
                    words.pop();
                } else {
                    words.remove(0);
                }
            }
            _ => break,
        }
    }
}

/// The explicit subject a clause starts with, if any.
fn clause_subject(p: &Patterns, clause: &str) -> Option<Subject> {
    let mut words: Vec<&str> = clause.split(' ').collect();
    trim_words(&mut words, LEAD_FILLER, false);
    let head = words.join(" ");
    if p.first_start.is_match(&head) {
        Some(Subject::Assistant)
    } else if p.other_start.is_match(&head) {
        Some(Subject::Other)
    } else {
        None
    }
}

/// True when the match at `start` in `clause` states a completed action of
/// the assistant (see the module doc).
fn accepted(p: &Patterns, clause: &str, start: usize, form: Form, inherited: Subject) -> bool {
    let prefix = clause[..start].trim();
    if p.negation.is_match(prefix) || p.condition.is_match(prefix) {
        return false;
    }
    let mut words: Vec<&str> = if prefix.is_empty() { Vec::new() } else { prefix.split(' ').collect() };
    trim_words(&mut words, PREFIX_FILLER, true);
    let rest = words.join(" ");
    if p.modal_end.is_match(&rest) {
        return false;
    }
    match form {
        Form::Passive | Form::FirstPerson => true,
        Form::Active => match words.last() {
            None => inherited == Subject::Assistant,
            Some(w) => matches!(*w, "i" | "we"),
        },
    }
}

fn hit(p: &Patterns, list: &[(Regex, Form)], clause: &str, inherited: Subject) -> bool {
    list.iter().any(|(r, form)| r.find_iter(clause).any(|m| accepted(p, clause, m.start(), *form, inherited)))
}

fn content_words(p: &Patterns, clause: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in p.word.find_iter(clause) {
        let w = m.as_str();
        if STOP_WORDS.contains(&w) || out.iter().any(|o| o == w) {
            continue;
        }
        out.push(w.to_string());
    }
    out
}

/// The reference and details of a statement of `kind` in `clause`. A
/// pipeline statement whose clause names no item and no URL takes them from
/// its sentence ("I opened a draft PR: https://…").
fn detail(p: &Patterns, kind: ActionKind, clause: &str, sentence: &str) -> (Option<String>, Detail) {
    let pipeline = matches!(kind, ActionKind::Push | ActionKind::DraftPr | ActionKind::IssueComment);
    let (reference, d) = clause_detail(p, kind, clause);
    if pipeline && reference.is_none() && d.url.is_none() {
        return clause_detail(p, kind, sentence);
    }
    (reference, d)
}

fn clause_detail(p: &Patterns, kind: ActionKind, clause: &str) -> (Option<String>, Detail) {
    let mut d = Detail::default();
    let reference = match kind {
        ActionKind::ReminderScheduled | ActionKind::ReminderCancelled | ActionKind::ReminderFired => {
            p.reminder_ref.captures(clause).map(|c| c[1].to_string())
        }
        ActionKind::Push | ActionKind::DraftPr | ActionKind::IssueComment => p
            .item_ref
            .captures(clause)
            .and_then(|c| c.get(1).or_else(|| c.get(2)).map(|m| m.as_str().to_string())),
        ActionKind::TaskStarted | ActionKind::TaskFinished | ActionKind::TaskDelivered => {
            p.task_ref.captures(clause).map(|c| c[1].to_string())
        }
        _ => None,
    };
    match kind {
        ActionKind::ReminderScheduled
        | ActionKind::ReminderCancelled
        | ActionKind::ReminderFired
        | ActionKind::TaskStarted
        | ActionKind::TaskFinished
        | ActionKind::TaskDelivered => {
            if reference.is_none() {
                d.words = content_words(p, clause);
            }
        }
        ActionKind::Push | ActionKind::DraftPr | ActionKind::IssueComment => {
            d.url = p
                .url
                .find(clause)
                .map(|m| m.as_str().trim_end_matches(['.', ',', ';', ':', '!', '?']).to_string());
        }
        ActionKind::WhatsappMessage => {
            d.medium = if p.medium_document.is_match(clause) {
                Some(Medium::Document)
            } else if p.medium_image.is_match(clause) {
                Some(Medium::Image)
            } else {
                None
            };
            d.recipient = if p.to_group.is_match(clause) {
                Some(Recipient::Group)
            } else if p.to_operator.is_match(clause) {
                Some(Recipient::Operator)
            } else if p.to_other.is_match(clause) {
                Some(Recipient::Other)
            } else {
                None
            };
        }
        ActionKind::DiscordMessage => {}
    }
    (reference, d)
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
        let mut subject = Subject::Assistant;
        for clause in p.clause_split.split(&s) {
            let clause = clause.trim().trim_end_matches(['.', '!']);
            if clause.is_empty() {
                continue;
            }
            if let Some(sub) = clause_subject(p, clause) {
                subject = sub;
            }
            let mut kinds: Vec<ActionKind> = Vec::new();
            if p.discord.is_match(clause) && hit(p, &p.discord_send, clause, subject) {
                kinds.push(ActionKind::DiscordMessage);
            }
            let mut reminder_done = false;
            for k in &p.kinds {
                let is_reminder = matches!(
                    k.kind,
                    ActionKind::ReminderScheduled | ActionKind::ReminderCancelled | ActionKind::ReminderFired
                );
                if is_reminder && reminder_done {
                    continue;
                }
                if k.kind == ActionKind::ReminderScheduled && p.calendar.is_match(clause) {
                    continue;
                }
                if hit(p, &k.patterns, clause, subject) {
                    kinds.push(k.kind);
                    reminder_done |= is_reminder;
                }
            }
            // A WhatsApp send only when the clause is about none of the
            // kinds above and names no other channel and no code object
            // ("enviei os commits" is a push, "I sent the e-mail" is not a
            // Nucleus action).
            if kinds.is_empty()
                && !p.discord.is_match(clause)
                && !p.other_channel.is_match(clause)
                && !p.code_object.is_match(clause)
                && hit(p, &p.whatsapp, clause, subject)
            {
                kinds.push(ActionKind::WhatsappMessage);
            }
            for kind in kinds {
                let (reference, detail) = detail(p, kind, clause, &s);
                let st = Statement { kind, reference, earlier, detail };
                if !out.contains(&st) {
                    out.push(st);
                }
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
            ("The reminder fired.", ReminderFired),
            ("Reminder #12 went off at 9.", ReminderFired),
            ("O lembrete #12 disparou.", ReminderFired),
            ("O lembrete foi disparado.", ReminderFired),
            ("I cancelled the reminder.", ReminderCancelled),
            ("Lembrete #4 cancelado.", ReminderCancelled),
            ("I started a background task for the report.", TaskStarted),
            ("Disparei uma tarefa em segundo plano.", TaskStarted),
            ("I completed task ab12cd34.", TaskFinished),
            ("Task ab12cd34 is done.", TaskFinished),
            ("Concluí a tarefa ab12cd34.", TaskFinished),
            ("A tarefa foi concluída.", TaskFinished),
            ("I delivered the result of task ab12cd34.", TaskDelivered),
            ("The result was delivered.", TaskDelivered),
            ("Entreguei o resultado da tarefa ab12cd34.", TaskDelivered),
            ("O resultado da tarefa foi entregue.", TaskDelivered),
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

    /// M4: someone else's, hypothetical and future actions are not
    /// completed actions of the assistant; a negation stays in its clause.
    #[test]
    fn third_party_conditional_and_future_actions_are_not_statements() {
        for reply in [
            "You pushed the branch.",
            "If I pushed the branch, CI should run.",
            "I will have scheduled a reminder by tomorrow.",
            "You pushed the branch and opened a PR.",
            "The files you sent me are in the vault.",
            "I would have sent it, but the chat was closed?",
            "Se eu enviei errado, me avise.",
            "Você enviou o PDF.",
        ] {
            assert!(find(reply).is_empty(), "{reply:?}: {:?}", find(reply));
        }
        assert_eq!(kinds("I didn't send it, but I pushed the branch."), vec![Push]);
        assert_eq!(kinds("Não enviei o PDF, mas fiz o push."), vec![Push]);
    }

    /// M2: every clause of a mixed sentence is checked.
    #[test]
    fn mixed_sentences_keep_every_action() {
        assert_eq!(kinds("I sent the PDF and posted the summary on Discord."), vec![WhatsappMessage, DiscordMessage]);
        assert_eq!(kinds("I sent the PDF and scheduled a reminder."), vec![WhatsappMessage, ReminderScheduled]);
        assert_eq!(kinds("Enviei o PDF e criei o lembrete."), vec![WhatsappMessage, ReminderScheduled]);
    }

    #[test]
    fn references_and_earlier_times_are_read() {
        let s = find("Yesterday I cancelled reminder #31.");
        assert_eq!(s.len(), 1);
        assert_eq!((s[0].kind, s[0].reference.as_deref(), s[0].earlier), (ReminderCancelled, Some("31"), true));
        let s = find("**Pushed** the fix for item #7.");
        assert_eq!((s[0].kind, s[0].reference.as_deref(), s[0].earlier), (Push, Some("7"), false));
        let s = find("Task ab12cd34 started.");
        assert_eq!(s[0].reference.as_deref(), Some("ab12cd34"));
        let s = find("I pushed nucleus/item-9.");
        assert_eq!(s[0].reference.as_deref(), Some("9"));
    }

    #[test]
    fn details_bind_sends_reminders_and_pull_requests() {
        let s = find("I sent the confidential PDF to your DM.");
        assert_eq!(s[0].detail.medium, Some(Medium::Document));
        assert_eq!(s[0].detail.recipient, Some(Recipient::Operator));
        let s = find("I sent the photo to the group.");
        assert_eq!((s[0].detail.medium, s[0].detail.recipient), (Some(Medium::Image), Some(Recipient::Group)));
        let s = find("Sent the report to the accountant.");
        assert_eq!(s[0].detail.recipient, Some(Recipient::Other));
        let s = find("I scheduled the dentist reminder for tomorrow.");
        assert_eq!(s[0].detail.words, vec!["dentist".to_string()]);
        let s = find("I opened a draft PR: https://github.com/acme/widget/pull/3.");
        assert_eq!(s[0].detail.url.as_deref(), Some("https://github.com/acme/widget/pull/3"));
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
