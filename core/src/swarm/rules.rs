//! The rules of the return (ADR-049 §2.5 step 3, package S10, ruling
//! D-S10.2): one per table of every shared database, closed. A table without
//! a rule fails a test; a table marked [`Rule::Agent`] waits for package S11.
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
    /// The row further along a closed order of states wins (see
    /// [`Order`]); a row only the returning node has is added.
    LaterState(Order),
    /// Package S11 decides; the record waits.
    Agent,
}

impl Rule {
    pub fn word(&self) -> &'static str {
        match self {
            Rule::ReturningWins => "returning-wins",
            Rule::PrimaryWins => "primary-wins",
            Rule::BothKept => "both-kept",
            Rule::LaterState(_) => "later-state",
            Rule::Agent => "agent",
        }
    }

    /// The rule as the notes' rules table writes it.
    pub fn notes_word(&self) -> String {
        match self {
            Rule::ReturningWins => "returning wins".into(),
            Rule::PrimaryWins => "primary wins".into(),
            Rule::BothKept => "both kept".into(),
            Rule::LaterState(Order::Status { states, .. }) => format!("later state ({})", states.join(" < ")),
            Rule::LaterState(Order::Reminder) => "later state (reminder)".into(),
            Rule::Agent => "agent".into(),
        }
    }

    /// Whether a record of this rule is sent to the primary.
    pub fn sends(&self) -> bool {
        matches!(self, Rule::ReturningWins | Rule::BothKept | Rule::LaterState(_))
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

const NOT_PRIMARY_STATE: &str = "this node's own view, rebuilt from the primary's clone";
const DERIVED: &str = "derived from other rows or from outside data; the primary computes its own";
const PIPELINE: &str = "work pipeline state with transitions of its own (ADR-036); S11 decides";
const DECISIONS: &str = "the operator's decisions about suggestions and knowledge; S11 decides";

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
    r("whatsapp.db", "chat_turns", Rule::Agent, "turns of the old primary's chat sessions; S11 decides"),
    r("whatsapp.db", "chat_state", Rule::PrimaryWins, NOT_PRIMARY_STATE),
    r("whatsapp.db", "chat_sessions", Rule::PrimaryWins, "the old primary's live sessions, which ended"),
    r("whatsapp.db", "chat_inbound", Rule::Agent, "inbound chat rows; S11 decides"),
    r("whatsapp.db", "chat_background", Rule::PrimaryWins, "background state of the old primary's sessions"),
    r("whatsapp.db", "connection_events", Rule::PrimaryWins, "the old primary's own connection log"),
    r("whatsapp.db", "task_scopes", Rule::PrimaryWins, "scope tokens of the old primary's sessions, revoked with them"),
    r("whatsapp.db", "operator_lid_verified", Rule::BothKept, "a verified mapping on either node stays verified"),
    r("whatsapp.db", "work_inbound", Rule::Agent, "operator messages to the pipeline; S11 decides"),
    r("whatsapp.db", "work_chat_block", Rule::PrimaryWins, DERIVED),
    r("whatsapp.db", "pending_plans", Rule::Agent, "pending brain-dump plans; S11 decides"),
    r("whatsapp.db", "pending_classifications", Rule::Agent, "pending classifications; S11 decides"),
    // agent_messages.db
    r("agent_messages.db", "agent_messages", Rule::BothKept, "messages of both nodes"),
    // chat.db (the dashboard's Obsidian chats)
    r("chat.db", "obsidian_chats", Rule::Agent, "dashboard chats; S11 decides"),
    r("chat.db", "obsidian_messages", Rule::Agent, "dashboard chat messages; S11 decides"),
    // chore_state.db
    r("chore_state.db", "daily_sessions", Rule::PrimaryWins, "daily session continuity of the old primary's chores"),
    r("chore_state.db", "watermarks", Rule::PrimaryWins, "a chore's progress mark; the primary's own runs set it"),
    // discord.db
    r("discord.db", "channel_sessions", Rule::PrimaryWins, "the old primary's Discord sessions"),
    // documents.db (the WhatsApp package)
    r("documents.db", "documents", Rule::Agent, "the document library; S11 decides"),
    r("documents.db", "doc_audit", Rule::BothKept, "the audit of both nodes"),
    // gmail.db
    r("gmail.db", "killlist_senders", Rule::Agent, "the operator's mail decisions; S11 decides"),
    r("gmail.db", "sender_hits", Rule::PrimaryWins, DERIVED),
    r("gmail.db", "watermark", Rule::PrimaryWins, "the mail pass's progress mark"),
    // intake.db
    r("intake.db", "arrivals", Rule::Agent, "intake arrivals; S11 decides"),
    r("intake.db", "assignments", Rule::Agent, "intake assignments; S11 decides"),
    // jobs.db (the WhatsApp package)
    r("jobs.db", "jobs", Rule::Agent, "document jobs; S11 decides"),
    // models.db
    r("models.db", "provider_models", Rule::PrimaryWins, "provider lists; the primary's next daily read refreshes them"),
    r("models.db", "provider_reads", Rule::PrimaryWins, "the primary's own reads"),
    r("models.db", "comparisons", Rule::BothKept, "comparisons that ran on either node"),
    r("models.db", "recommendations", Rule::Agent, "a recommendation and its dismissal; S11 decides"),
    // news.db
    r("news.db", "sources", Rule::PrimaryWins, DERIVED),
    r("news.db", "items", Rule::PrimaryWins, "fetched items; the primary's own fetches"),
    r("news.db", "briefs", Rule::PrimaryWins, "briefs built by the primary's runs"),
    r("news.db", "fetcher_runs", Rule::PrimaryWins, "the primary's own runs"),
    r("news.db", "opens", Rule::BothKept, "the operator's opens on either node"),
    r("news.db", "votes", Rule::BothKept, "the operator's votes on either node"),
    // services.db
    r("services.db", "service_state", Rule::PrimaryWins, "the watch's current state; the primary's next check sets it"),
    r("services.db", "outages", Rule::Agent, "outages and their alerts; S11 decides"),
    r("services.db", "notices", Rule::Agent, "notices sent or held; S11 decides"),
    // venue turns (chat.db for the dashboard, discord.db for Discord)
    r("chat.db", "venue_turns", Rule::PrimaryWins, "turn records of the old primary's own venue sessions"),
    r("discord.db", "venue_turns", Rule::PrimaryWins, "turn records of the old primary's own venue sessions"),
    // skill_learner.db
    r("skill_learner.db", "suggestions", Rule::Agent, DECISIONS),
    r("skill_learner.db", "knowledge_suggestions", Rule::Agent, DECISIONS),
    r("skill_learner.db", "agent_review_items", Rule::Agent, DECISIONS),
    r("skill_learner.db", "agent_corrections", Rule::Agent, DECISIONS),
    r("skill_learner.db", "auto_edits", Rule::Agent, DECISIONS),
    r("skill_learner.db", "auto_reviews", Rule::Agent, DECISIONS),
    r("skill_learner.db", "knowledge_reviews", Rule::Agent, DECISIONS),
    r("skill_learner.db", "review_runs", Rule::Agent, DECISIONS),
    r("skill_learner.db", "trusted_files", Rule::Agent, "the operator's records of checked files; S11 decides"),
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
    r("work.db", "confirmations", Rule::Agent, PIPELINE),
    r("work.db", "inbound_commands", Rule::Agent, PIPELINE),
    r("work.db", "choice_waits", Rule::Agent, PIPELINE),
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
