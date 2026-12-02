//! The rules of the return (ADR-049 §2.5 step 3, package S10, ruling
//! D-S10.2): one per table of every shared database, closed. A table without
//! a rule fails a test; a table marked [`Rule::Agent`] is decided by the
//! agent of package S11 on the primary, then by the operator.
//!
//! A rule decides what a change of the returning node (a row it inserted,
//! updated or deleted since the base both nodes last agreed on) does on the
//! current primary. Applying a change record changes rows only: it never
//! sends, fires, starts a task or opens a pull request. Ticks act on rows as
//! they always do, under the permit.

/// What a change of the returning node does on the current primary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// The returning node's row replaces the primary's row.
    ReturningWins,
    /// The primary's row stays; the change is recorded and not sent.
    PrimaryWins,
    /// New rows of both nodes are kept: an inserted row is added when the
    /// primary has no row with its key, nothing when it has the same row,
    /// and as a new row with a new id when the primary used the id for
    /// another row (D-S10.1); updates and deletes are not sent.
    BothKept,
    /// [`Rule::BothKept`] with the rows' identity given by a natural key
    /// (these columns), not the row id: a row whose natural key the primary
    /// has is the same row (nothing is done); another is added, with a new
    /// id when its id is taken (package S11).
    KeptBy(&'static [&'static str]),
    /// A row only the returning node has is added as [`Rule::KeptBy`] (an
    /// empty list: by the primary key); a row the returning node changed or
    /// deleted is two versions of one row, decided by the agent (package
    /// S11).
    KeptElseAgent(&'static [&'static str]),
    /// The row further along a closed order of states wins (see
    /// [`Order`]); a row only the returning node has is added.
    LaterState(Order),
    /// Keep the greater version of an item, identified by its source key
    /// when present and its primary key otherwise. The primary wins ties.
    Versioned(&'static [&'static str]),
    /// Two versions of one row that need a judgment: the agent of package
    /// S11 decides on the primary, then the operator.
    Agent,
    /// Package S11 only, never a table's rule: the agent's or the
    /// operator's decision applied exactly (an insert of a row whose key is
    /// free, an update or a delete of the row that has the key); anything
    /// else refuses.
    Exact,
}

impl Rule {
    pub fn word(&self) -> &'static str {
        match self {
            Rule::ReturningWins => "returning-wins",
            Rule::PrimaryWins => "primary-wins",
            Rule::BothKept => "both-kept",
            Rule::KeptBy(_) => "kept-by",
            Rule::KeptElseAgent(_) => "kept-else-agent",
            Rule::LaterState(_) => "later-state",
            Rule::Versioned(_) => "versioned",
            Rule::Agent => "agent",
            Rule::Exact => "exact",
        }
    }

    /// The rule as the notes' rules table writes it.
    pub fn notes_word(&self) -> String {
        match self {
            Rule::ReturningWins => "returning wins".into(),
            Rule::PrimaryWins => "primary wins".into(),
            Rule::BothKept => "both kept".into(),
            Rule::KeptBy(cols) => format!("both kept, by {}", cols.join(", ")),
            Rule::KeptElseAgent(cols) if cols.is_empty() => "both kept, a changed row to the agent".into(),
            Rule::KeptElseAgent(cols) => format!("both kept by {}, a changed row to the agent", cols.join(", ")),
            Rule::LaterState(Order::Status { states, .. }) => format!("later state ({})", states.join(" < ").replace('|', " = ")),
            Rule::LaterState(Order::Settled { open, .. }) => format!("settled state wins (open: {})", open.join(", ")),
            Rule::LaterState(Order::Reminder) => "later state (reminder)".into(),
            Rule::Versioned(cols) => format!("higher version, by {}", cols.join(", ")),
            Rule::Agent => "agent".into(),
            Rule::Exact => "exact".into(),
        }
    }

    /// Whether a record of this rule is sent to the primary (package S11:
    /// the agent's records too, which the primary holds for a decision).
    pub fn sends(&self) -> bool {
        !matches!(self, Rule::PrimaryWins)
    }

    /// The rule of one record: [`Rule::KeptElseAgent`] gives an update or a
    /// delete to the agent.
    pub fn for_op(&self, op: super::compare::Op) -> Rule {
        match (self, op) {
            (Rule::Versioned(_), super::compare::Op::Delete) => Rule::PrimaryWins,
            (Rule::KeptElseAgent(_), super::compare::Op::Update | super::compare::Op::Delete) => Rule::Agent,
            (Rule::KeptElseAgent(cols), super::compare::Op::Insert) => Rule::KeptBy(cols),
            _ => *self,
        }
    }
}

/// Fix round of S10, M2: columns that name something of the machine a row
/// was written on (a process id, a tmux window, a Claude session or
/// transcript of that machine, a file under its own folders). A record never
/// applies them on another node: an added row has them empty, an updated row
/// keeps the primary's. `nucleus/src/s10_rules_tests.rs` fails for a column
/// whose name marks it as machine-local and that is in neither list.
pub const MACHINE_LOCAL: &[(&str, &str, &[&str])] = &[
    ("tasks.db", "tasks", &["runner_pid", "tmux_window", "session_id", "transcript_path", "workdir", "run_group"]),
    ("jobs.db", "jobs", &["tmux_window", "session_id"]),
    ("chat.db", "obsidian_chats", &["claude_session_id"]),
    ("whatsapp.db", "outbound_queue", &["media_path"]),
    ("work.db", "items", &["clone_path"]),
];

/// Columns whose name looks machine-local but which are data, with why.
pub const NOT_MACHINE_LOCAL: &[(&str, &str)] = &[
    ("session_id", "outside `tasks` and `jobs`: the id of a transcript a row describes (evidence, a review), kept as provenance"),
    ("review_session_id", "the learner's review session, kept as provenance"),
    ("window", "the learner filing key, shared so a new primary can resume it"),
    ("resolved_path", "a vault path; the vault is the same on every node"),
    ("path", "a vault or skill path; the same on every node"),
];

/// How a reference column holds the id of the row it names (fix round of
/// S10, H1 and H6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefForm {
    /// The target row's key value itself.
    Id,
    /// A JSON array of target keys.
    IdList,
    /// `<prefix><id>` (the entry applies only to values with the prefix).
    Prefixed(&'static str),
    /// Text that names a row when it is a number (other words are not ids).
    NumericText,
}

/// One reference column: `db`:`table`.`column` names a row of
/// `target_db`:`target_table`, by its single-column primary key; `when`:
/// only for rows whose column has this value (a column that names rows of
/// two tables).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ref {
    pub db: &'static str,
    pub table: &'static str,
    pub column: &'static str,
    pub target_db: &'static str,
    pub target_table: &'static str,
    pub form: RefForm,
    pub when: Option<(&'static str, &'static str)>,
}

const fn rf(db: &'static str, table: &'static str, column: &'static str, target_db: &'static str, target_table: &'static str) -> Ref {
    Ref { db, table, column, target_db, target_table, form: RefForm::Id, when: None }
}

/// Every reference between rows of the shared databases (fix round of S10,
/// H1, H6): the declared foreign keys, the references across databases and
/// the ids inside text. A record carries each of its references as the
/// identity of the row named (a base row, or a row of a named node); the
/// primary resolves it through its own row origins, never trusting the raw
/// number. `nucleus/src/s10_rules_tests.rs` fails for a column that a
/// declared key or its name (`*_id`, `*_ids`, `*_ref`, `*_by`, `*_key`)
/// marks as a reference and that is in neither this list nor
/// [`NOT_REFS`].
pub const REFS: &[Ref] = &[
    rf("attention.db", "attention_items", "category", "attention.db", "categories"),
    rf("attention.db", "attention_items", "series_id", "attention.db", "attention_series"),
    rf("attention.db", "attention_series", "category", "attention.db", "categories"),
    rf("attention.db", "attention_series", "reminder_id", "reminders.db", "reminders"),
    rf("attention.db", "attention_series_events", "series_id", "attention.db", "attention_series"),
    rf("attention.db", "attention_events", "item_id", "attention.db", "attention_items"),
    rf("chat.db", "obsidian_messages", "chat_id", "chat.db", "obsidian_chats"),
    rf("documents.db", "document_parts", "doc_id", "documents.db", "documents"),
    rf("documents.db", "doc_audit", "doc_id", "documents.db", "documents"),
    rf("intake.db", "arrivals", "event_id", "work.db", "events"),
    Ref { form: RefForm::Prefixed("arrival-"), when: Some(("rel", "intake")), ..rf("tasks.db", "task_links", "target", "intake.db", "arrivals") },
    rf("intake.db", "assignments", "arrival_id", "intake.db", "arrivals"),
    Ref { form: RefForm::Prefixed("task:"), ..rf("intake.db", "assignments", "started_ref", "tasks.db", "tasks") },
    Ref { form: RefForm::Prefixed("run:"), ..rf("intake.db", "assignments", "started_ref", "work.db", "runs") },
    rf("jobs.db", "jobs", "doc_id", "documents.db", "documents"),
    Ref { form: RefForm::IdList, ..rf("news.db", "briefs", "item_ids", "news.db", "items") },
    rf("news.db", "briefs", "run_id", "news.db", "fetcher_runs"),
    rf("news.db", "items", "source_id", "news.db", "sources"),
    rf("news.db", "opens", "item_id", "news.db", "items"),
    rf("news.db", "votes", "item_id", "news.db", "items"),
    rf("reminders.db", "reminder_channels", "reminder_id", "reminders.db", "reminders"),
    rf("reminders.db", "series_filings", "reminder_id", "reminders.db", "reminders"),
    rf("reminders.db", "reminder_fires", "reminder_id", "reminders.db", "reminders"),
    rf("services.db", "notices", "outage_id", "services.db", "outages"),
    rf("services.db", "service_state", "outage_id", "services.db", "outages"),
    Ref { when: Some(("target_kind", "skill")), ..rf("skill_learner.db", "auto_edits", "suggestion_id", "skill_learner.db", "suggestions") },
    Ref { when: Some(("target_kind", "knowledge")), ..rf("skill_learner.db", "auto_edits", "suggestion_id", "skill_learner.db", "knowledge_suggestions") },
    Ref { when: Some(("target_kind", "skill")), ..rf("skill_learner.db", "auto_reviews", "suggestion_id", "skill_learner.db", "suggestions") },
    Ref { when: Some(("target_kind", "knowledge")), ..rf("skill_learner.db", "auto_reviews", "suggestion_id", "skill_learner.db", "knowledge_suggestions") },
    rf("skill_learner.db", "auto_reviews", "edit_id", "skill_learner.db", "auto_edits"),
    rf("skill_learner.db", "candidate_evidence", "candidate_id", "skill_learner.db", "candidates"),
    rf("skill_learner.db", "candidates", "suggestion_id", "skill_learner.db", "suggestions"),
    rf("skill_learner.db", "knowledge_evidence", "suggestion_id", "skill_learner.db", "knowledge_suggestions"),
    rf("skill_learner.db", "knowledge_reviews", "suggestion_id", "skill_learner.db", "knowledge_suggestions"),
    rf("skill_learner.db", "knowledge_sources", "suggestion_id", "skill_learner.db", "knowledge_suggestions"),
    rf("skill_learner.db", "knowledge_suggestions", "superseded_by", "skill_learner.db", "knowledge_suggestions"),
    rf("skill_learner.db", "review_runs", "candidate_id", "skill_learner.db", "candidates"),
    rf("skill_learner.db", "skill_uses", "task_id", "tasks.db", "tasks"),
    rf("skill_learner.db", "suggestion_evidence", "suggestion_id", "skill_learner.db", "suggestions"),
    rf("skill_learner.db", "suggestions", "overrides_rejected", "skill_learner.db", "suggestions"),
    rf("skill_learner.db", "suggestions", "superseded_by", "skill_learner.db", "suggestions"),
    rf("tasks.db", "task_events", "task_id", "tasks.db", "tasks"),
    rf("tasks.db", "task_links", "task_id", "tasks.db", "tasks"),
    rf("tasks.db", "task_outbox", "task_id", "tasks.db", "tasks"),
    rf("tasks.db", "tasks", "delivery_ref", "whatsapp.db", "outbound_queue"),
    rf("tasks.db", "tasks", "delivery_inbox_ref", "whatsapp.db", "session_inbox"),
    Ref { form: RefForm::Prefixed("work:"), when: Some(("origin", "pipeline")), ..rf("tasks.db", "tasks", "origin_ref", "work.db", "runs") },
    Ref { form: RefForm::Prefixed("#"), when: Some(("rel", "work")), ..rf("tasks.db", "task_links", "target", "work.db", "runs") },
    rf("tasks.db", "tasks", "parent_id", "tasks.db", "tasks"),
    rf("vault_check.db", "check_findings", "run_id", "vault_check.db", "check_runs"),
    rf("vault_check.db", "scheduled_claims", "run_id", "vault_check.db", "check_runs"),
    rf("whatsapp.db", "chat_background", "turn_id", "whatsapp.db", "chat_turns"),
    rf("whatsapp.db", "chat_background", "quote_ref", "whatsapp.db", "chat_inbound"),
    rf("whatsapp.db", "chat_inbound", "turn_id", "whatsapp.db", "chat_turns"),
    rf("whatsapp.db", "chat_turns", "final_outbound_id", "whatsapp.db", "outbound_queue"),
    rf("whatsapp.db", "session_inbox", "reply_outbound_id", "whatsapp.db", "outbound_queue"),
    Ref { form: RefForm::NumericText, ..rf("whatsapp.db", "work_inbound", "item_key", "work.db", "runs") },
    rf("work.db", "choice_waits", "item_id", "work.db", "items"),
    rf("work.db", "choice_waits", "run_id", "work.db", "runs"),
    rf("work.db", "confirmations", "arrival_id", "intake.db", "arrivals"),
    rf("work.db", "confirmations", "run_id", "work.db", "runs"),
    rf("work.db", "inbound_commands", "wa_row_id", "whatsapp.db", "work_inbound"),
    Ref { form: RefForm::NumericText, ..rf("work.db", "inbound_commands", "item_key", "work.db", "runs") },
    rf("work.db", "item_deps", "depends_on", "work.db", "items"),
    rf("work.db", "item_deps", "item_id", "work.db", "items"),
    rf("work.db", "item_transitions", "item_id", "work.db", "items"),
    rf("work.db", "items", "current_task_id", "tasks.db", "tasks"),
    rf("work.db", "items", "last_task_id", "tasks.db", "tasks"),
    rf("work.db", "items", "run_id", "work.db", "runs"),
    rf("work.db", "join_intents", "item_id", "work.db", "items"),
    rf("work.db", "join_intents", "run_id", "work.db", "runs"),
    rf("work.db", "level_choices", "item_id", "work.db", "items"),
    rf("work.db", "level_choices", "run_id", "work.db", "runs"),
    rf("work.db", "level_choices", "task_id", "tasks.db", "tasks"),
    rf("work.db", "migrated_tasks", "run_id", "work.db", "runs"),
    rf("work.db", "migrated_tasks", "task_id", "tasks.db", "tasks"),
    rf("work.db", "plan_versions", "run_id", "work.db", "runs"),
    rf("work.db", "rejoin_intents", "run_id", "work.db", "runs"),
    rf("work.db", "run_comments", "run_id", "work.db", "runs"),
    rf("work.db", "run_messages", "run_id", "work.db", "runs"),
    rf("work.db", "run_reviews", "run_id", "work.db", "runs"),
    rf("work.db", "run_reviews", "task_id", "tasks.db", "tasks"),
    rf("work.db", "run_tasks", "item_id", "work.db", "items"),
    rf("work.db", "run_tasks", "run_id", "work.db", "runs"),
    rf("work.db", "run_tasks", "task_id", "tasks.db", "tasks"),
    rf("work.db", "run_transitions", "run_id", "work.db", "runs"),
    rf("work.db", "runs", "current_task_id", "tasks.db", "tasks"),
    rf("work.db", "runs", "event_id", "work.db", "events"),
    rf("work.db", "runs", "gate_event_id", "work.db", "events"),
    rf("work.db", "runs", "label_event_id", "work.db", "events"),
    rf("work.db", "runs", "last_task_id", "tasks.db", "tasks"),
    rf("work.db", "unlisted_models", "task_id", "tasks.db", "tasks"),
];

/// Columns a name or a declared key marks as a reference that do not name
/// a row of a shared database: (column, why). A column name here covers
/// every table that has it, unless the entry names `table.column`.
pub const NOT_REFS: &[(&str, &str)] = &[
    ("attention_items.source_key", "identifies an external source record"),
    ("auto_edits.review_id", "the approving review back-reference is set when its transfer commits"),
    ("session_id", "a Claude Code session or transcript id (a file of a machine), not a row"),
    ("review_session_id", "the learner's review session, not a row"),
    ("claude_session_id", "a Claude Code session id, machine-local"),
    ("chat_id", "a WhatsApp or dashboard chat id from outside (not the dashboard's `obsidian_messages.chat_id`, which is listed)"),
    ("wa_msg_id", "a WhatsApp message id from outside"),
    ("msg_id", "a WhatsApp or Discord message id from outside"),
    ("message_id", "a message id from outside"),
    ("channel_id", "a Discord channel id from outside"),
    ("external_id", "the source's own id (an issue, an alert)"),
    ("comment_id", "a GitHub comment id"),
    ("external_ref", "a reference outside Nucleus"),
    ("commit_ref", "a git commit"),
    ("base_ref", "a git ref"),
    ("integration_ref", "a git ref"),
    ("revert_ref", "a git commit of a revert"),
    ("origin_ref", "the origin's own reference (a chat id)"),
    ("answer_ref", "the reference of the operator's answer message"),
    ("approval_id", "a row of the per-machine approvals.db (each machine's own; never cloned)"),
    ("msg_ref", "the reference of an inbound message"),
    ("event_ref", "an event's external reference (source and id)"),
    ("dedup_key", "a deduplication key, not a row id"),
    ("reply_key", "a reply's key, not a row id"),
    ("notice_key", "a notice's key, not a row id"),
    ("reason_key", "a code-owned reason word"),
    ("open_id", "the browser's own id of an open, its key"),
    ("vote_id", "the browser's own id of a vote, its key"),
    ("fetcher_runs.run_id", "the run's own id (its key)"),
    ("created_by", "an actor word"),
    ("text_by", "an actor word"),
    ("added_by", "an actor word"),
    ("decided_by", "an actor word"),
    ("closed_by", "an actor word"),
    ("recorded_by", "an actor word"),
    ("requested_by", "an actor word"),
    ("asked_by", "an actor word"),
    ("task_outbox.message_id", "a delivered message's id from outside"),
];

/// The references of `db`:`table`.
pub fn refs_of<'a>(db: &'a str, table: &'a str) -> impl Iterator<Item = &'static Ref> + 'a {
    REFS.iter().filter(move |r| r.db == db && r.table == table)
}

/// A table's depth in the reference graph (0: it names no other row), so a
/// return sends a row before every row that names it, across databases.
pub fn depth(db: &str, table: &str) -> i64 {
    fn go(db: &str, table: &str, seen: &mut Vec<(String, String)>) -> i64 {
        if seen.iter().any(|(d, t)| d == db && t == table) || seen.len() > 12 {
            return 0;
        }
        seen.push((db.into(), table.into()));
        let d = refs_of(db, table)
            .filter(|r| !(r.target_db == db && r.target_table == table))
            // Returned run heads are written before the tasks they name.
            // Their historical task references are checked on completion.
            .filter(|r| !(db == "work.db" && table == "runs" && r.target_db == "tasks.db"))
            .map(|r| 1 + go(r.target_db, r.target_table, seen))
            .max()
            .unwrap_or(0);
        seen.pop();
        d
    }
    go(db, table, &mut Vec::new())
}

/// The machine-local columns of `db`:`table`.
pub fn machine_local(db: &str, table: &str) -> &'static [&'static str] {
    MACHINE_LOCAL.iter().find(|(d, t, _)| *d == db && *t == table).map(|(_, _, c)| *c).unwrap_or(&[])
}

/// The rank of `value` in `states` (an entry `a|b` is one rank: between two
/// of them the primary's row stays); a value not in the list ranks first.
pub fn rank(states: &[&str], value: Option<&str>) -> i64 {
    value.and_then(|v| states.iter().position(|s| s.split('|').any(|x| x == v))).map(|p| p as i64).unwrap_or(-1)
}

/// How "later" is decided for a [`Rule::LaterState`] table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// `column`'s value ranks by its position in `states`; a value not in
    /// the list ranks first. Equal ranks keep the primary's row.
    Status { column: &'static str, states: &'static [&'static str] },
    /// The reminder: fired and cancelled states and the latest fire time
    /// win (`reminders::store::apply_change`).
    Reminder,
    /// A row whose `column` is not in `open` (settled: ended, resolved)
    /// wins over one whose value is in `open`. Applied WhatsApp plans also
    /// supersede expiry. Other settled conflicts keep the primary's row.
    /// The owning module inserts an open row of the
    /// returning node settled (its process ended), so the primary's bot does
    /// not act on it (package S11).
    Settled { column: &'static str, open: &'static [&'static str] },
}

/// Whether a reconciliation write would reopen a settled row.
pub(super) fn reopens_final(
    db: &str,
    table: &str,
    before: &serde_json::Map<String, serde_json::Value>,
    after: Option<&serde_json::Map<String, serde_json::Value>>,
) -> bool {
    let state = |row: &serde_json::Map<String, serde_json::Value>, column: &str| {
        row.get(column).and_then(serde_json::Value::as_str).map(str::to_owned)
    };
    let transition = |column: &str| {
        let current = state(before, column)?;
        let replacement = match after {
            None => None,
            Some(row) => Some(state(row, column)?),
        };
        Some((current, replacement))
    };
    if db == "skill_learner.db" && matches!(table, "suggestions" | "knowledge_suggestions" | "agent_review_items") {
        return transition("status").is_some_and(|(current, next)| current != "pending" && next.as_deref().is_none_or(|s| s == "pending"));
    }
    match rule_of(db, table).map(|r| r.rule) {
        Some(Rule::LaterState(Order::Status { column, states })) => transition(column).is_some_and(|(current, next)| {
            let old = rank(states, Some(&current));
            let last = states.len() as i64 - 1;
            old >= 0 && (old == last || (db == "whatsapp.db" && table == "outbound_queue" && current == "failed"))
                && rank(states, next.as_deref()) < old
        }),
        Some(Rule::LaterState(Order::Settled { column, open })) => transition(column).is_some_and(|(current, next)| {
            !open.contains(&current.as_str()) && next.as_deref().is_none_or(|s| open.contains(&s))
        }),
        _ => false,
    }
}

/// One table's rule and its reason (the notes' table is this list).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableRule {
    pub db: &'static str,
    pub table: &'static str,
    pub rule: Rule,
    pub why: &'static str,
}

const fn r(db: &'static str, table: &'static str, rule: Rule, why: &'static str) -> TableRule {
    TableRule { db, table, rule, why }
}

/// Fix round of S10, H5: in every shared database, the origin of each row a
/// record applied (the node it came from and its key there), written in the
/// same transaction as the row; it travels with the clones.
pub const ALIASES_TABLE: &str = "swarm_row_aliases";

pub const ORIGINS_TABLE: &str = "swarm_row_origins";

/// Tables of every shared database (each also has these).
pub const EVERY_DB: &[TableRule] = &[
    r("*", "schema_migrations", Rule::PrimaryWins, "the schema ledger: both nodes run the same build's migrations"),
    r("*", crate::migrate::ATTEMPTS_TABLE, Rule::PrimaryWins, "a migration's own bookkeeping"),
    r("*", "sqlite_sequence", Rule::PrimaryWins, "SQLite's counters; a new id is taken on the primary"),
    r("*", super::forward::REQUEST_TABLE, Rule::BothKept, "two rows with the same request id are one request: keep one"),
    r("*", ALIASES_TABLE, Rule::PrimaryWins, "all origins that name a shared row, cloned with it"),
    r("*", super::changes::RECEIPTS, Rule::PrimaryWins, "completion receipts travel with the primary's shared database"),
    r("*", super::changes::TRANSFERS, Rule::PrimaryWins, "transfer journals travel with their head rows"),
    r("*", "swarm_return_holds", Rule::PrimaryWins, "waiting records travel with the owning databases"),
    r("*", "swarm_return_ends", Rule::PrimaryWins, "a completed return stays closed when its data is cloned"),
    r("*", "swarm_return_end_reasons", Rule::PrimaryWins, "close reasons travel with return ends"),
    r("*", super::changes::TRANSFER_ISSUES, Rule::PrimaryWins, "incomplete object transfers stay attached to their return"),
    r("*", ORIGINS_TABLE, Rule::PrimaryWins, "each node's own record of where the rows it applied came from; a record carries its row's origin"),
    r("*", super::agent::DECISIONS_TABLE, Rule::PrimaryWins, "the primary's decisions of held records, cloned with the rows they changed; never sent back"),
];

// Fix round of S10, M1: from the tasks store's own states. `interrupted` is
// the primary's estimate when a worker stops sending heartbeats; `done`,
// `failed` and `cancelled` are what the node that ran the task recorded and
// win over it; between two of them (one rank, `|`) the primary's stays.
const TASK_STATES: &[&str] = &["queued", "running", "interrupted", "done|failed|cancelled"];
const OUTBOX_STATES: &[&str] = &["pending", "failed", "delivered"];
const CHANNEL_STATES: &[&str] = &["pending", "failed", "sent"];
// The WhatsApp package's own states (`db.ts`): claimed for a send is
// `in_flight`; `failed` is final (the drain gave up); `sent` is the fact.
const OUTBOUND_STATES: &[&str] = &["pending", "in_flight", "failed", "sent"];
const TURN_OPEN: &[&str] = &["running"];
const INBOUND_OPEN: &[&str] = &["received", "typed", "consumed"];
const PENDING_OPEN: &[&str] = &["pending"];
const JOB_OPEN: &[&str] = &["running"];

const NOT_PRIMARY_STATE: &str = "this node's own view, rebuilt from the primary's clone";
const DERIVED: &str = "derived from other rows or from outside data; the primary computes its own";
const PIPELINE: &str = "a run of the work pipeline and the rows that name it: decided as one object by code rules \
     (agent::object_rule): a run only on the returning node is added whole, blocked; a run on both keeps the primary's \
     version, and the returning node's version is kept as evidence with its facts";
const DECISIONS: &str = "a suggestion waiting for the operator: one only the returning node filed is added; a status \
     the operator changed on the returning node (accepted, rejected) is two versions of one row, for the agent";

/// Every table of every shared database with its rule.
pub const RULES: &[TableRule] = &[
    r("attention.db", "categories", Rule::BothKept, "category names are stable, case-insensitive identifiers"),
    r("attention.db", "attention_items", Rule::Versioned(&["source", "source_key"]), "edits merge against their before-image, with the later conflicting value kept; identical source keys share one item"),
    r("attention.db", "attention_events", Rule::BothKept, "history is append-only on each node"),
    r("attention.db", "attention_series", Rule::KeptElseAgent(&[]), "new series are kept; conflicting series changes need review"),
    r("attention.db", "attention_series_events", Rule::BothKept, "series history is append-only"),
    r("attention.db", "holidays", Rule::KeptElseAgent(&[]), "new holiday notes are kept; changes or removals need review"),
    // reminders.db
    r("reminders.db", "series_filings", Rule::KeptBy(&["reminder_id", "slot"]), "the reminder and its local date identify a filing; the primary can finish a pending filing idempotently"),
    r("reminders.db", "reminders", Rule::LaterState(Order::Reminder), "a fired or cancelled reminder stays so; a new reminder is added (a new id if the primary used its id)"),
    r("reminders.db", "reminder_fires", Rule::BothKept, "the history of fires of both nodes"),
    r("reminders.db", "reminder_channels", Rule::LaterState(Order::Status { column: "status", states: CHANNEL_STATES }), "a channel sent stays sent"),
    // tasks.db
    r("tasks.db", "tasks", Rule::LaterState(Order::Status { column: "status", states: TASK_STATES }), "a finished task stays finished; a new task is added"),
    r("tasks.db", "task_events", Rule::BothKept, "the events of both nodes"),
    r("tasks.db", "task_links", Rule::BothKept, "links of both nodes"),
    r("tasks.db", "task_outbox", Rule::LaterState(Order::Status { column: "status", states: OUTBOX_STATES }), "a delivered result stays delivered"),
    // whatsapp.db (the Rust side owns the queue tables, core/src/whatsapp_queue.rs)
    r("whatsapp.db", "outbound_queue", Rule::LaterState(Order::Status { column: "status", states: OUTBOUND_STATES }), "a sent message stays sent; a row whose send is unknown is added as not sent (ADR §2.4 accepts a rare duplicate)"),
    r("whatsapp.db", "seen_messages", Rule::LaterState(Order::Settled { column: "status", open: &["received"] }), "the union, with a completed or ignored hand-off never replaced by received-only state (S9)"),
    r("whatsapp.db", "whatsapp_pending_inbound", Rule::BothKept, "durable received envelopes; the shared seen-message outcome prevents replay after hand-off"),
    r("whatsapp.db", "whatsapp_backlog", Rule::BothKept, "messages too old to start a turn: recorded and listed without a reply (S9)"),
    r("whatsapp.db", "sent_messages", Rule::BothKept, "the union of sent message ids"),
    r("whatsapp.db", "session_inbox", Rule::PrimaryWins, "messages typed into the old primary's sessions, which ended"),
    r("whatsapp.db", "chat_turns", Rule::LaterState(Order::Settled { column: "status", open: TURN_OPEN }), "turns of the old primary's chat sessions, history of both nodes; a running turn arrives ended (its session ended)"),
    r("whatsapp.db", "chat_state", Rule::PrimaryWins, NOT_PRIMARY_STATE),
    r("whatsapp.db", "chat_sessions", Rule::PrimaryWins, "the old primary's live sessions, which ended"),
    r("whatsapp.db", "chat_inbound", Rule::LaterState(Order::Settled { column: "status", open: INBOUND_OPEN }), "messages received on either node, history of both; an unanswered one arrives interrupted, as the bot marks it at a restart, with no note"),
    r("whatsapp.db", "chat_background", Rule::PrimaryWins, "background state of the old primary's sessions"),
    r("whatsapp.db", "connection_events", Rule::PrimaryWins, "the old primary's own connection log"),
    r("whatsapp.db", "task_scopes", Rule::PrimaryWins, "scope tokens of the old primary's sessions, revoked with them"),
    r("whatsapp.db", "operator_lid_verified", Rule::BothKept, "a verified mapping on either node stays verified"),
    r("whatsapp.db", "work_inbound", Rule::KeptBy(&["chat_id", "wa_msg_id"]), "an append-only log of the operator's pipeline messages: one message is one row"),
    r("whatsapp.db", "work_chat_block", Rule::PrimaryWins, DERIVED),
    r("whatsapp.db", "pending_plans", Rule::LaterState(Order::Settled { column: "status", open: PENDING_OPEN }), "a plan the operator was asked about on the returning node arrives expired (his answer reaches the primary as a new message); a resolved plan wins over a pending one"),
    r("whatsapp.db", "pending_classifications", Rule::LaterState(Order::Settled { column: "status", open: PENDING_OPEN }), "as pending_plans"),
    // agent_messages.db
    r("agent_messages.db", "agent_messages", Rule::BothKept, "messages of both nodes"),
    // chat.db (the dashboard's Obsidian chats)
    r("chat.db", "obsidian_chats", Rule::BothKept, "a chat only the returning node has is added without its Claude session (that session is on the returning node); the primary's chat row stays"),
    r("chat.db", "obsidian_messages", Rule::BothKept, "an append-only log of chat messages"),
    // chore_state.db
    r("chore_state.db", "daily_sessions", Rule::PrimaryWins, "daily session continuity of the old primary's chores"),
    r("chore_state.db", "watermarks", Rule::PrimaryWins, "a chore's progress mark; the primary's own runs set it"),
    // discord.db
    r("discord.db", "channel_sessions", Rule::PrimaryWins, "the old primary's Discord sessions"),
    // documents.db (the WhatsApp package)
    r("documents.db", "documents", Rule::Agent, "an object decided by code rules (agent::object_rule): a document only on the returning node is added; one on both keeps the primary's row, the other kept as evidence"),
    r("documents.db", "document_parts", Rule::Agent, "bounded payload parts follow the returning document head"),
    r("documents.db", "doc_audit", Rule::BothKept, "the audit of both nodes"),
    // gmail.db
    r("gmail.db", "killlist_senders", Rule::BothKept, "the union of the kill list (a sender is the key); a removal on the returning node is not sent"),
    r("gmail.db", "sender_hits", Rule::PrimaryWins, DERIVED),
    r("gmail.db", "watermark", Rule::PrimaryWins, "the mail pass's progress mark"),
    // intake.db
    r("intake.db", "arrivals", Rule::Agent, "an object with its assignment, decided by code rules (agent::object_rule): an arrival only on the returning node is added with its assignment; one on both keeps the primary's"),
    r("intake.db", "assignments", Rule::Agent, "follows its arrival (agent::object_rule)"),
    // jobs.db (the WhatsApp package)
    r("jobs.db", "jobs", Rule::LaterState(Order::Settled { column: "status", open: JOB_OPEN }), "document jobs of both nodes; a running job arrives orphaned, as the bot marks it at a restart"),
    // models.db
    r("models.db", "provider_models", Rule::PrimaryWins, "provider lists; the primary's next daily read refreshes them"),
    r("models.db", "provider_reads", Rule::PrimaryWins, "the primary's own reads"),
    r("models.db", "comparisons", Rule::BothKept, "comparisons that ran on either node"),
    r("models.db", "recommendations", Rule::PrimaryWins, "derived from the comparisons, which are kept from both; the primary's next monthly comparison files it again"),
    // news.db
    r("news.db", "sources", Rule::PrimaryWins, DERIVED),
    r("news.db", "items", Rule::PrimaryWins, "fetched items; the primary's own fetches"),
    r("news.db", "briefs", Rule::PrimaryWins, "briefs built by the primary's runs"),
    r("news.db", "fetcher_runs", Rule::PrimaryWins, "the primary's own runs"),
    r("news.db", "opens", Rule::BothKept, "the operator's opens on either node"),
    r("news.db", "votes", Rule::BothKept, "the operator's votes on either node"),
    // services.db
    r("services.db", "service_state", Rule::PrimaryWins, "the watch's current state; the primary's next check sets it"),
    r("services.db", "outages", Rule::PrimaryWins, "the watch's view, rebuilt by the primary's next checks"),
    r("services.db", "notices", Rule::PrimaryWins, "notices of the primary's own outages (a notice the returning node sent may be sent again, ADR §2.4)"),
    // venue turns (chat.db for the dashboard, discord.db for Discord)
    r("chat.db", "venue_turns", Rule::PrimaryWins, "turn records of the old primary's own venue sessions"),
    r("discord.db", "venue_turns", Rule::PrimaryWins, "turn records of the old primary's own venue sessions"),
    // skill_learner.db
    r("skill_learner.db", "suggestions", Rule::KeptElseAgent(&[]), DECISIONS),
    r("skill_learner.db", "knowledge_suggestions", Rule::KeptElseAgent(&[]), DECISIONS),
    r("skill_learner.db", "agent_review_items", Rule::KeptElseAgent(&["month", "profile"]), "a monthly review item waiting for the operator (one per month and profile); a decision made on the returning node is for the agent"),
    r("skill_learner.db", "agent_corrections", Rule::KeptBy(&["profile", "session_id", "quote"]), "an append-only log of corrections"),
    r("skill_learner.db", "auto_edits", Rule::Agent, "follows its suggestion (agent::object_rule): added with a suggestion only the returning node filed; dropped when the primary has the suggestion"),
    r("skill_learner.db", "auto_reviews", Rule::Agent, "follows its suggestion with its automatic change (agent::object_rule)"),
    r("skill_learner.db", "knowledge_reviews", Rule::PrimaryWins, "the review positions in the primary's own work log; the returning node reviewed its own copy (its suggestions are kept)"),
    r("skill_learner.db", "review_runs", Rule::BothKept, "an append-only log of transcript reviews; each node reviewed its own transcripts"),
    r("skill_learner.db", "trusted_files", Rule::BothKept, "a path only the returning node recorded is added; for a path both have, the primary's record stays (a record for other content fails the check, which is safe)"),
    r("skill_learner.db", "skill_uses", Rule::BothKept, "the record of skill use on either node"),
    r("skill_learner.db", "skill_use_unknown", Rule::PrimaryWins, DERIVED),
    r("skill_learner.db", "reviewed_sessions", Rule::PrimaryWins, "the learner's progress over the primary's own transcripts"),
    r("skill_learner.db", "profile_sessions", Rule::PrimaryWins, DERIVED),
    r("skill_learner.db", "candidates", Rule::PrimaryWins, "candidate workflows the primary's learner rebuilds"),
    r("skill_learner.db", "candidate_evidence", Rule::PrimaryWins, DERIVED),
    r("skill_learner.db", "suggestion_evidence", Rule::PrimaryWins, DERIVED),
    r("skill_learner.db", "knowledge_evidence", Rule::PrimaryWins, DERIVED),
    r("skill_learner.db", "knowledge_sources", Rule::PrimaryWins, DERIVED),
    r("skill_learner.db", "repo_outputs", Rule::PrimaryWins, DERIVED),
    r("skill_learner.db", "work_log", Rule::PrimaryWins, "the learner's own run log"),
    r("skill_learner.db", "store_meta", Rule::PrimaryWins, "the store's own settings rows"),
    r("skill_learner.db", "learner_skipped_windows", Rule::PrimaryWins, "forwarded learner windows skipped after repeated refusals"),
    r("skill_learner.db", "learner_filing_parts", Rule::PrimaryWins, "staged parts of a forwarded filing"),
    r("skill_learner.db", "learner_filings", Rule::PrimaryWins, "the primary's replay journal of forwarded filings"),
    // work.db
    r("work.db", "events", Rule::BothKept, "events of both nodes (the store deduplicates by source and id)"),
    r("work.db", "runs", Rule::Agent, PIPELINE),
    r("work.db", "run_transitions", Rule::Agent, PIPELINE),
    r("work.db", "run_messages", Rule::Agent, PIPELINE),
    r("work.db", "run_comments", Rule::Agent, PIPELINE),
    r("work.db", "run_reviews", Rule::Agent, PIPELINE),
    r("work.db", "run_tasks", Rule::Agent, PIPELINE),
    r("work.db", "items", Rule::Agent, PIPELINE),
    r("work.db", "item_transitions", Rule::Agent, PIPELINE),
    r("work.db", "item_deps", Rule::Agent, PIPELINE),
    r("work.db", "plan_versions", Rule::Agent, PIPELINE),
    r("work.db", "confirmations", Rule::PrimaryWins, "a confirmation expires in 15 minutes; the operator is asked again"),
    r("work.db", "inbound_commands", Rule::Agent, PIPELINE),
    r("work.db", "choice_waits", Rule::PrimaryWins, "a wait of the primary's own runs, rebuilt by its work tick"),
    r("work.db", "join_intents", Rule::Agent, PIPELINE),
    r("work.db", "rejoin_intents", Rule::Agent, PIPELINE),
    r("work.db", "level_choices", Rule::Agent, PIPELINE),
    r("work.db", "collaborators", Rule::PrimaryWins, "read from GitHub by the primary"),
    r("work.db", "unlisted_models", Rule::PrimaryWins, DERIVED),
    r("work.db", "migrated_tasks", Rule::PrimaryWins, "a migration's own bookkeeping"),
    r("work.db", "meta", Rule::PrimaryWins, "the store's own settings rows"),
    // vault_check.db
    r("vault_check.db", "check_runs", Rule::PrimaryWins, "the primary's own checks"),
    r("vault_check.db", "check_findings", Rule::PrimaryWins, DERIVED),
    r("vault_check.db", "scheduled_claims", Rule::PrimaryWins, "a schedule claim of the old primary"),
];

/// The rule of `table` in `db` (a file name such as `tasks.db`).
pub fn rule_of(db: &str, table: &str) -> Option<&'static TableRule> {
    RULES.iter().find(|t| t.db == db && t.table == table).or_else(|| EVERY_DB.iter().find(|t| t.table == table))
}

/// Tables of a database that are never compared: FTS shadow tables and
/// the internal tables of virtual tables (an index of other rows).
pub fn ignored(table: &str) -> bool {
    table.starts_with("sqlite_stat")
        || ["_data", "_idx", "_content", "_docsize", "_config"].iter().any(|s| table.ends_with(s) && table.contains("_fts"))
}
