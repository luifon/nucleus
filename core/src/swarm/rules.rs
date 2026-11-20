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
            Rule::LaterState(Order::Status { states, .. }) => format!("later state ({})", states.join(" < ")),
            Rule::LaterState(Order::Settled { open, .. }) => format!("settled state wins (open: {})", open.join(", ")),
            Rule::LaterState(Order::Reminder) => "later state (reminder)".into(),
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
            (Rule::KeptElseAgent(_), super::compare::Op::Update | super::compare::Op::Delete) => Rule::Agent,
            (Rule::KeptElseAgent(cols), super::compare::Op::Insert) => Rule::KeptBy(cols),
            _ => *self,
        }
    }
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
    /// wins over one whose value is in `open`; between two settled rows the
    /// primary's stays. The owning module inserts an open row of the
    /// returning node settled (its process ended), so the primary's bot does
    /// not act on it (package S11).
    Settled { column: &'static str, open: &'static [&'static str] },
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

/// Tables of every shared database (each also has these).
pub const EVERY_DB: &[TableRule] = &[
    r("*", "schema_migrations", Rule::PrimaryWins, "the schema ledger: both nodes run the same build's migrations"),
    r("*", crate::migrate::ATTEMPTS_TABLE, Rule::PrimaryWins, "a migration's own bookkeeping"),
    r("*", "sqlite_sequence", Rule::PrimaryWins, "SQLite's counters; a new id is taken on the primary"),
    r("*", super::forward::REQUEST_TABLE, Rule::BothKept, "two rows with the same request id are one request: keep one"),
];

const TASK_STATES: &[&str] = &["queued", "running", "done", "failed", "cancelled", "interrupted"];
const OUTBOX_STATES: &[&str] = &["pending", "failed", "delivered"];
const CHANNEL_STATES: &[&str] = &["pending", "failed", "sent"];
const OUTBOUND_STATES: &[&str] = &["pending", "sending", "failed", "sent"];
const TURN_OPEN: &[&str] = &["running"];
const INBOUND_OPEN: &[&str] = &["received", "typed", "consumed"];
const PENDING_OPEN: &[&str] = &["pending"];
const JOB_OPEN: &[&str] = &["running"];

const NOT_PRIMARY_STATE: &str = "this node's own view, rebuilt from the primary's clone";
const DERIVED: &str = "derived from other rows or from outside data; the primary computes its own";
const PIPELINE: &str = "a run of the work pipeline and the rows that name it by its integer id, which collides between nodes: \
     one run is decided as a whole (which node's progress stands, and whether a branch or comment it published is kept) by \
     the agent, then the operator";
const DECISIONS: &str = "a suggestion waiting for the operator: one only the returning node filed is added; a status \
     the operator changed on the returning node (accepted, rejected) is two versions of one row, for the agent";

/// Every table of every shared database with its rule.
pub const RULES: &[TableRule] = &[
    // reminders.db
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
    r("whatsapp.db", "seen_messages", Rule::BothKept, "the union: a message seen on either node is seen"),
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
    r("documents.db", "documents", Rule::Agent, "a row names a file stored only on the node that received it; whether and how the file reaches the primary needs a judgment"),
    r("documents.db", "doc_audit", Rule::BothKept, "the audit of both nodes"),
    // gmail.db
    r("gmail.db", "killlist_senders", Rule::BothKept, "the union of the kill list (a sender is the key); a removal on the returning node is not sent"),
    r("gmail.db", "sender_hits", Rule::PrimaryWins, DERIVED),
    r("gmail.db", "watermark", Rule::PrimaryWins, "the mail pass's progress mark"),
    // intake.db
    r("intake.db", "arrivals", Rule::Agent, "an arrival that started work on the returning node may have started it on the primary too, or not yet: whether to start it, and which start stands, is a judgment"),
    r("intake.db", "assignments", Rule::Agent, "decided with its arrival (it names the arrival by its integer id)"),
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
    r("skill_learner.db", "auto_edits", Rule::Agent, "an automatic change applied to a file on the returning node only; carrying it, or its revert, to the primary needs a judgment"),
    r("skill_learner.db", "auto_reviews", Rule::Agent, "names a suggestion of either kind by its integer id with no declared reference; decided with its automatic change"),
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
