//! Typed settings.
//!
//! What belongs in `.env` vs `nucleus.toml`: see `docs/SECRETS.md`.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Settings {
    pub identity: Identity,
    pub public_urls: PublicUrls,
    pub claude: ClaudeConfig,
    pub discord: DiscordConfig,
    pub whatsapp: WhatsAppConfig,
    /// Push notifications (ADR-037); `None` unless `NUCLEUS_NTFY_URL`,
    /// `NUCLEUS_NTFY_TOPIC` and `NUCLEUS_NTFY_TOKEN` are all set.
    pub ntfy: Option<crate::ntfy::NtfyConfig>,
    pub obsidian: ObsidianConfig,
    pub diary: DiaryConfig,
    pub distiller: DistillerConfig,
    pub skill_learner: SkillLearnerConfig,
    pub news: NewsConfig,
    pub gmail: GmailConfig,
    pub reminders: RemindersConfig,
    pub session_search: SessionSearchConfig,
    pub usage: UsageConfig,
    pub vault_search: VaultSearchConfig,
    pub vault_check: VaultCheckConfig,
    pub backup: BackupConfig,
    /// Update generations and the check window (ADR-043).
    pub generations: GenerationsConfig,
    pub tasks: TasksConfig,
    pub work: WorkConfig,
    pub approvals: ApprovalsConfig,
    /// Checked session output (ADR-044): how far back statements are
    /// checked, the action list's size, the note texts.
    pub checked_output: CheckedOutputConfig,
    pub agents: AgentsConfig,
    pub needs_you: NeedsYouConfig,
    pub home: crate::home::HomeConfig,
    pub ports: PortsConfig,
    /// ADR-047 nodes; off by default.
    pub nodes: NodesConfig,
    /// ADR-047 §5 vault sync; off by default, and on only together with
    /// `[nodes] enabled`.
    pub vault_sync: VaultSyncConfig,
    /// `[instance]`: whether this is a test instance (ADR-049 §6 step 2,
    /// `crate::instance`). Off by default.
    pub instance: crate::instance::InstanceConfig,
    /// `[swarm]`: the takeover half's reporter and permit (ADR-049 S2). Off
    /// by default.
    pub swarm: SwarmConfig,
    /// `[models]`: the one table of models (ADR-049 §4.2, `crate::models`).
    pub models: crate::models::ModelsConfig,
}

/// Public-facing URLs for each tunnel-fronted service. All optional —
/// if a URL isn't set, that surface's tunnel health check is skipped and
/// any cross-link to it is hidden in the UI.
#[derive(Debug, Clone, Default)]
pub struct PublicUrls {
    pub nucleus: Option<String>,
    pub containers: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Identity {
    pub user_name: String,
    pub workspace_root: PathBuf,
    pub tier2_dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ClaudeConfig {
    pub binary: String,
    pub permission_mode: String,
    pub disallowed_tools: Vec<String>,
    /// The write sandbox (ADR-041 layer 2), from `[sandbox]`: every
    /// profile a session is spawned with renders its `--settings` from it.
    /// Filled by [`Settings::load`]; the default is off, without lists.
    #[serde(skip)]
    pub sandbox: std::sync::Arc<crate::sandbox::Sandbox>,
}

#[derive(Debug, Clone)]
pub struct DiscordConfig {
    /// From DISCORD_ALLOWED_USER_IDS (comma-separated).
    pub allowed_user_ids: Vec<String>,
    /// From DISCORD_HOME_CHANNEL_ID.
    pub home_channel_id: String,
    /// From [discord] table in nucleus.toml.
    pub mention_only_in_channels: bool,
    /// From [discord] table in nucleus.toml.
    pub dms_always_respond: bool,
}

#[derive(Debug, Clone)]
pub struct WhatsAppConfig {
    /// From WHATSAPP_ALLOWED_CHAT_IDS (comma-separated).
    pub allowed_chat_ids: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ObsidianConfig {
    pub vault_path: String,
}

impl ObsidianConfig {
    /// `vault_path` with a leading `~/` expanded to `$HOME`.
    pub fn vault_dir(&self) -> std::path::PathBuf {
        expand_home(&self.vault_path)
    }
}

/// Expand a leading `~/` to `$HOME`. Config paths are operator-written and
/// routinely use `~`; every consumer would otherwise re-implement this.
/// The home folder (`HOME`).
fn dirs_home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

pub fn expand_home(path: &str) -> std::path::PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => {
            let home = std::env::var("HOME").unwrap_or_default();
            std::path::PathBuf::from(home).join(rest)
        }
        None => std::path::PathBuf::from(path),
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DiaryConfig {
    pub root: String,
    pub retain_days: u32,
}

/// Distiller settings. Consolidated to a single daily pass (ADR-016); the
/// old hourly/weekly cron split is gone. All fields default so an operator's
/// pre-ADR-016 `nucleus.toml` (with `metabolism_cron` etc.) still loads —
/// the unknown keys are ignored and `cron` falls back to the daily default.
/// Note: the binary doesn't read these today (the real schedule lives in the
/// plist); they're documentary + reserved.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DistillerConfig {
    #[serde(default = "default_distiller_cron")]
    pub cron: String,
}

impl Default for DistillerConfig {
    fn default() -> Self {
        Self {
            cron: default_distiller_cron(),
        }
    }
}

fn default_distiller_cron() -> String {
    "0 4 * * *".to_string()
}

/// Skill-gap learner settings (ADR-017, ADR-038). All defaulted so an
/// operator's nucleus.toml without a `[skill_learner]` table still loads.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SkillLearnerConfig {
    /// Periodic `learn` schedule (informational; real schedule in the plist).
    #[serde(default = "default_skill_learner_cron")]
    pub cron: String,
    /// Agent-created skills idle this long are marked stale.
    #[serde(default = "default_stale_days")]
    pub stale_after_days: u32,
    /// Agent-created skills idle this long are auto-archived (never deleted).
    #[serde(default = "default_archive_days")]
    pub archive_after_days: u32,
    /// Master switch for the transcript sweep and the backfill (ADR-038).
    /// The diary gap pass and the curator are gated by whether the launchd
    /// job is installed.
    #[serde(default = "default_true_bool")]
    pub enabled: bool,
    /// Agent labels whose sessions are automated and never reviewed,
    /// matched as prefixes (ADR-023's synthetic labels are always skipped
    /// as well). Bot chats and unlabelled terminal sessions are reviewed.
    #[serde(default = "default_skip_agents")]
    pub skip_agents: Vec<String>,
    /// Pre-filter: a part of a session needs at least this many operator
    /// turns to be reviewed at all.
    #[serde(default = "default_min_user_turns")]
    pub min_user_turns: u32,
    /// Pre-filter: tool calls in the part that make it worth a review on
    /// their own.
    #[serde(default = "default_min_tool_calls")]
    pub min_tool_calls: u32,
    /// Pre-filter: operator turns that read as a correction or frustration.
    #[serde(default = "default_min_corrections")]
    pub min_corrections: u32,
    /// Pre-filter: failed tool calls followed later by a successful call of
    /// the same tool.
    #[serde(default = "default_min_error_recoveries")]
    pub min_error_recoveries: u32,
    /// Pre-filter for sessions read from the session index (no tool calls
    /// there): operator turns that make the part worth a review without a
    /// correction.
    #[serde(default = "default_index_min_user_turns")]
    pub index_min_user_turns: u32,
    /// Largest rendered conversation one review sees, in bytes. A longer
    /// new part is split into consecutive parts of at most this size, each
    /// reviewed on its own. At most 24 KiB, so the whole review prompt stays
    /// under the typed-prompt limit.
    #[serde(default = "default_review_window_bytes")]
    pub review_window_bytes: usize,
    /// Most review sessions the live sweep runs in one run; the rest wait
    /// for the next run.
    #[serde(default = "default_live_max_reviews")]
    pub live_max_reviews: u32,
    /// Most review sessions the backfill runs per night.
    #[serde(default = "default_backfill_per_night")]
    pub backfill_per_night: u32,
    /// The backfill stops for the night once it has created more than this
    /// many suggestions that day.
    #[serde(default = "default_backfill_max_new_per_night")]
    pub backfill_max_new_per_night: u32,
    /// A candidate workflow (work a review saw that may repeat) is promoted
    /// to a suggestion once it has evidence on this many distinct local
    /// dates.
    #[serde(default = "default_candidate_min_days")]
    pub candidate_min_days: u32,
    /// An open candidate that got no new evidence for this many days is
    /// dropped (its row stays, as `expired`).
    #[serde(default = "default_candidate_expire_days")]
    pub candidate_expire_days: u32,
    /// Most candidate promotions (one review session each) per run; the
    /// rest wait for the next run.
    #[serde(default = "default_promotions_per_night")]
    pub promotions_per_night: u32,
    // The nightly WhatsApp notice (`notify`, `[skill_learner.texts]`) was
    // removed by ADR-046: pending suggestions are reported in the daily
    // "what needs you" message. Serde ignores the old keys, so a
    // nucleus.toml that still sets them loads.
}

impl Default for SkillLearnerConfig {
    fn default() -> Self {
        Self {
            cron: default_skill_learner_cron(),
            stale_after_days: default_stale_days(),
            archive_after_days: default_archive_days(),
            enabled: true,
            skip_agents: default_skip_agents(),
            min_user_turns: default_min_user_turns(),
            min_tool_calls: default_min_tool_calls(),
            min_corrections: default_min_corrections(),
            min_error_recoveries: default_min_error_recoveries(),
            index_min_user_turns: default_index_min_user_turns(),
            review_window_bytes: default_review_window_bytes(),
            live_max_reviews: default_live_max_reviews(),
            backfill_per_night: default_backfill_per_night(),
            backfill_max_new_per_night: default_backfill_max_new_per_night(),
            candidate_min_days: default_candidate_min_days(),
            candidate_expire_days: default_candidate_expire_days(),
            promotions_per_night: default_promotions_per_night(),
        }
    }
}

fn default_skill_learner_cron() -> String {
    "30 4 * * *".to_string()
}
fn default_stale_days() -> u32 {
    30
}
fn default_archive_days() -> u32 {
    90
}
fn default_candidate_min_days() -> u32 {
    2
}
fn default_candidate_expire_days() -> u32 {
    14
}
fn default_promotions_per_night() -> u32 {
    5
}
fn default_skip_agents() -> Vec<String> {
    [
        "reminders-fire",
        "calendar-fire",
        "news-fetcher",
        "skill-gap-learner",
        "distiller",
        "gmail-metabolism",
        "intake-interpreter",
        "work-interpreter",
        "jobs",
        "chat-title",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}
fn default_min_user_turns() -> u32 {
    2
}
fn default_min_tool_calls() -> u32 {
    40
}
fn default_min_corrections() -> u32 {
    1
}
fn default_min_error_recoveries() -> u32 {
    3
}
fn default_index_min_user_turns() -> u32 {
    8
}
fn default_review_window_bytes() -> usize {
    24 * 1024
}
fn default_live_max_reviews() -> u32 {
    20
}
fn default_backfill_per_night() -> u32 {
    10
}
fn default_backfill_max_new_per_night() -> u32 {
    5
}
fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NewsConfig {
    /// Informational — the real schedule is the plist's
    /// `StartCalendarInterval` (ADR-031: 09:00 and 19:00 local).
    pub fetch_cron: String,
    /// Vault-relative path of the prose profile of the reader. This note IS
    /// the ranking rubric (ADR-031) — the operator owns it, the fetcher only
    /// reads it, and a run without it fails rather than guessing.
    #[serde(default = "default_news_profile_note")]
    pub profile_note: String,
    /// Relevance floor for what reaches the widget. Not a count cap — a day
    /// with twenty items above the floor surfaces twenty.
    #[serde(default = "default_news_min_score")]
    pub min_score: f64,
    /// Directory the notch widget reads its feeds from. The fetcher writes
    /// `news.json` here and reads `news-votes.json` back out of it.
    #[serde(default = "default_news_widget_feed_dir")]
    pub widget_feed_dir: String,
    /// Case-insensitive regex matched against each fetched item's title and
    /// summary; a match drops the item before ranking. Empty disables it.
    #[serde(default = "default_news_exclude_title_regex")]
    pub exclude_title_regex: String,
}

impl NewsConfig {
    /// `widget_feed_dir` with a leading `~/` expanded to `$HOME`.
    pub fn widget_feed_path(&self) -> std::path::PathBuf {
        expand_home(&self.widget_feed_dir)
    }

    pub fn exclude_regex(&self) -> Option<regex::Regex> {
        let pat = self.exclude_title_regex.trim();
        if pat.is_empty() {
            return None;
        }
        regex::Regex::new(pat).ok()
    }
}

fn default_news_profile_note() -> String {
    "4-Areas/Nucleus/news-profile.md".to_string()
}

fn default_news_min_score() -> f64 {
    0.35
}

fn default_news_widget_feed_dir() -> String {
    "~/Library/Application Support/NotchWidget".to_string()
}

fn default_news_exclude_title_regex() -> String {
    String::new()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GmailConfig {
    pub metabolism_cron: String,
    /// Accepted for compatibility with main's settings. The metabolism
    /// session resolves its model through the model policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classifier_model: Option<String>,
    pub killlist_auto_promote_threshold: u32,
    pub calendar_default_duration_min: u32,
    /// The Gmail trash account JARVIS operates on. Sourced from
    /// `NUCLEUS_GMAIL_ACCOUNT`. Empty when unset; persona/prompt
    /// `${GMAIL_ACCOUNT}` substitutions become empty strings in that case.
    #[serde(default)]
    pub account: String,
    /// Personal email JARVIS adds as attendee on calendar events.
    /// Sourced from NUCLEUS_PERSONAL_EMAIL — empty when unset, in which
    /// case calendar deliveries fail fast at delivery time.
    #[serde(default)]
    pub personal_email: String,
}

/// Settings for the reminders subsystem (ADR-006 + ADR-008).
///
/// `default_channels` is the fallback for system-prompt reminders when
/// neither the stored prompt nor the per-reminder `--channels` flag
/// specifies where outer-error alerts should land. Body-based reminders
/// always use their own per-reminder channels and ignore this default.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RemindersConfig {
    #[serde(default = "default_reminder_channels")]
    pub default_channels: Vec<String>,
}

impl Default for RemindersConfig {
    fn default() -> Self {
        Self {
            default_channels: default_reminder_channels(),
        }
    }
}

/// ADR-023 session-search maintenance knobs. `prune_apply` arms the junk
/// transcript deletion the distiller runs daily — false ships as the
/// default so a fresh install (and the first production week) only
/// reports what WOULD be deleted.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SessionSearchConfig {
    #[serde(default)]
    pub prune_apply: bool,
    #[serde(default = "default_prune_max_age_days")]
    pub prune_max_age_days: i64,
}

fn default_prune_max_age_days() -> i64 {
    14
}

impl Default for SessionSearchConfig {
    fn default() -> Self {
        Self { prune_apply: false, prune_max_age_days: default_prune_max_age_days() }
    }
}

/// ADR-034 usage accounting. Every field is optional: the defaults read the
/// standard Claude Code and Codex transcript locations and use the built-in
/// price table (`nucleus_core::usage::pricing`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UsageConfig {
    /// Claude Code transcript root. Tilde-expanded.
    #[serde(default = "default_claude_projects_dir")]
    pub claude_projects_dir: String,
    /// Codex session-log root. Tilde-expanded.
    #[serde(default = "default_codex_sessions_dir")]
    pub codex_sessions_dir: String,
    /// Path fragments that mark a git worktree nested inside its repository
    /// (`<repo>/.claude/worktrees/<name>`). A working directory that contains
    /// one is attributed to the part before the fragment, also after the
    /// worktree directory is deleted.
    #[serde(default = "default_worktree_markers")]
    pub worktree_markers: Vec<String>,
    /// Per-model price overrides and additions in USD per million tokens,
    /// keyed by model id or model-id prefix. Merged over the built-in table.
    #[serde(default)]
    pub prices: std::collections::BTreeMap<String, ModelPrice>,
    /// `[usage.guard]` (ADR-049 §4.3, C5): the share of the protected
    /// provider's weekly limit runs may use, over the week. The pipeline
    /// reads it at each dispatch (`usage::guard::guard_at`), refusing a
    /// table that lowers the share as the week goes on.
    #[serde(default)]
    pub guard: crate::usage::guard::GuardConfig,
}

/// Price of one model in USD per million tokens. `cache_write_5m` and
/// `cache_write_1h` are the two Anthropic cache-write durations; a vendor
/// with one cache-write price sets both to the same value.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    /// Rates for a request whose prompt exceeds a size, applied to the whole
    /// request (OpenAI's long-context pricing).
    #[serde(default)]
    pub long_context: Option<LongContextPrice>,
}

/// Whole-request rates above a prompt size, USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub struct LongContextPrice {
    /// The rates apply when the request's input tokens (uncached + cached +
    /// cache writes) are strictly more than this.
    pub above_input_tokens: i64,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

fn default_claude_projects_dir() -> String {
    "~/.claude/projects".to_string()
}

fn default_codex_sessions_dir() -> String {
    "~/.codex/sessions".to_string()
}

fn default_worktree_markers() -> Vec<String> {
    vec!["/.claude/worktrees/".to_string(), "/.worktrees/".to_string()]
}

impl Default for UsageConfig {
    fn default() -> Self {
        Self {
            claude_projects_dir: default_claude_projects_dir(),
            codex_sessions_dir: default_codex_sessions_dir(),
            worktree_markers: default_worktree_markers(),
            prices: Default::default(),
            guard: Default::default(),
        }
    }
}

/// ADR-035 vault search. `exclude` ADDS to the built-in exclusion floor in
/// `nucleus_core::vault::exclude` (dot folders, credential-like names, the
/// homelab credentials area); it can never remove an entry from that floor.
/// Globs are vault-relative and case-insensitive; a pattern without `/`
/// matches any single path component.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VaultSearchConfig {
    #[serde(default = "default_vault_exclude")]
    pub exclude: Vec<String>,
    /// Extra case-insensitive, multi-line regex for credential notes, added
    /// to the built-in detector in `nucleus_core::vault::exclude` (which
    /// cannot be turned off). A note whose text matches is never indexed,
    /// never returned, and never touched by `vault-check`. Empty = only the
    /// built-in detector.
    #[serde(default)]
    pub credential_content_regex: String,
    /// Dashboard search: skip the index update when the last successful
    /// update started less than this many seconds ago and the vault's
    /// watermark (every note's path, size, mtime and inode, plus the
    /// exclusion rules) has not changed since.
    #[serde(default = "default_reindex_fresh_secs")]
    pub dashboard_reindex_fresh_secs: u64,
    /// Dashboard search: the longest a request waits for an index update
    /// before it answers 503. The update keeps running; later requests
    /// share it.
    #[serde(default = "default_reindex_wait_secs")]
    pub dashboard_reindex_wait_secs: u64,
}

impl Default for VaultSearchConfig {
    fn default() -> Self {
        Self {
            exclude: default_vault_exclude(),
            credential_content_regex: String::new(),
            dashboard_reindex_fresh_secs: default_reindex_fresh_secs(),
            dashboard_reindex_wait_secs: default_reindex_wait_secs(),
        }
    }
}

fn default_reindex_fresh_secs() -> u64 {
    30
}

fn default_reindex_wait_secs() -> u64 {
    20
}

/// `[vault_search]` as `<workspace_root>/nucleus.toml` states it now, read
/// on its own so a long-running process (the dashboard) can apply a changed
/// exclusion without a restart. A missing file or table means the defaults;
/// an unreadable file or invalid TOML is an error, so a caller fails closed
/// instead of falling back to weaker rules.
pub fn load_vault_search(workspace_root: &Path) -> Result<VaultSearchConfig> {
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        vault_search: VaultSearchConfig,
    }
    let path = workspace_root.join("nucleus.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(VaultSearchConfig::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let partial: Partial = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(partial.vault_search)
}

/// Update generations, snapshots and the check window (ADR-043). Every
/// value is the same for every operator, so the table lives in
/// `nucleus.toml`; all keys are optional.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GenerationsConfig {
    /// Where the generations and their database snapshots are kept: a path
    /// relative to the workspace root, or absolute. It must be outside
    /// `target/`, so neither the cleanup of `target/release/` by
    /// `tools/build.sh` nor `cargo clean` removes it. Default `generations`.
    #[serde(default = "default_generations_dir")]
    pub dir: String,
    /// Length of the check window that starts after every install, as
    /// `<n>s`, `<n>m` or `<n>h`. Default `30m`.
    #[serde(default = "default_check_window")]
    pub check_window: String,
    /// Time between two check rounds inside the window. Default `1m`.
    #[serde(default = "default_check_interval")]
    pub check_interval: String,
    /// Longest time one check may run; a check that runs longer has
    /// failed (a candidate that hangs). Default `2m`.
    #[serde(default = "default_check_timeout")]
    pub check_timeout: String,
    /// The heartbeat's service checks (ADR-026) as a command run from the
    /// workspace root; `{since}` is replaced by the window start in epoch
    /// seconds. Empty: no service check. Default
    /// `["tools/launchd/check.sh", "--since", "{since}"]`.
    #[serde(default = "default_service_check")]
    pub service_check: Vec<String>,
    /// Where window alerts go: `whatsapp-dm` and/or `ntfy`. Every alert is
    /// also appended to `<dir>/alerts.log`. Default `["whatsapp-dm"]`.
    #[serde(default = "default_alert_channels")]
    pub alert_channels: Vec<String>,
    /// Check the code signature (`codesign --verify --strict` and the
    /// signing authority of ADR-030) of a generation before it is moved
    /// into `target/release/nucleus`. Default true.
    #[serde(default = "default_true_generations")]
    pub verify_signature: bool,
    /// Restart the launchd jobs that keep a process of the binary running
    /// after an install and after a rollback. Default true.
    #[serde(default = "default_true_generations")]
    pub restart_services: bool,
    /// Largest database the self-test copies to rehearse the migrations a
    /// build has not applied yet. A larger one is only read. Default 512 MiB.
    #[serde(default = "default_rehearse_max_bytes")]
    pub rehearse_max_bytes: u64,
    /// Most installs one check window may chain (a failing build and the
    /// fixes installed inside its window). Each keeps its binary and
    /// snapshots until the window ends, so the chain is bounded; an install
    /// beyond it is refused until the operator keeps the build or rolls it
    /// back. Default 4.
    #[serde(default = "default_chain_max_generations")]
    pub chain_max_generations: usize,
    /// Longest wait, at the start of a rollback that restores snapshots, for
    /// the stopped launchd jobs to unload and for every other process that
    /// has a database of the workspace open to exit (the writers lock,
    /// `restore_gate`). A rollback that cannot get there changes nothing and
    /// is tried again. Default `60s`.
    #[serde(default = "default_writer_stop_timeout")]
    pub writer_stop_timeout: String,
}

impl Default for GenerationsConfig {
    fn default() -> Self {
        Self {
            dir: default_generations_dir(),
            check_window: default_check_window(),
            check_interval: default_check_interval(),
            check_timeout: default_check_timeout(),
            service_check: default_service_check(),
            alert_channels: default_alert_channels(),
            verify_signature: true,
            restart_services: true,
            rehearse_max_bytes: default_rehearse_max_bytes(),
            chain_max_generations: default_chain_max_generations(),
            writer_stop_timeout: default_writer_stop_timeout(),
        }
    }
}

/// The channels a window alert can use.
pub const GENERATIONS_ALERT_CHANNELS: &[&str] = &["whatsapp-dm", "ntfy"];

impl GenerationsConfig {
    /// The generations directory as a physical path: `..` and `.` are
    /// resolved, and every existing part has its symbolic links resolved
    /// ([`physical_path`]), so two spellings of one directory compare equal.
    pub fn dir_path(&self, workspace_root: &Path) -> PathBuf {
        let p = expand_home(&self.dir);
        physical_path(&if p.is_absolute() { p } else { workspace_root.join(p) })
    }
    pub fn window(&self) -> Result<std::time::Duration> {
        parse_duration(&self.check_window).context("[generations] check_window")
    }
    pub fn interval(&self) -> Result<std::time::Duration> {
        parse_duration(&self.check_interval).context("[generations] check_interval")
    }
    pub fn timeout(&self) -> Result<std::time::Duration> {
        parse_duration(&self.check_timeout).context("[generations] check_timeout")
    }
    pub fn writer_stop(&self) -> Result<std::time::Duration> {
        parse_duration(&self.writer_stop_timeout).context("[generations] writer_stop_timeout")
    }
    /// Every value parsed and checked, so a bad table fails at load.
    pub fn validate(&self, workspace_root: &Path) -> Result<()> {
        let window = self.window()?;
        let interval = self.interval()?;
        self.timeout()?;
        self.writer_stop()?;
        if interval > window {
            bail!("[generations] check_interval ({}) is longer than check_window ({})", self.check_interval, self.check_window);
        }
        for c in &self.alert_channels {
            if !GENERATIONS_ALERT_CHANNELS.contains(&c.as_str()) {
                bail!("[generations] alert_channels: unknown channel {c:?} (known: {})", GENERATIONS_ALERT_CHANNELS.join(", "));
            }
        }
        let dir = self.dir_path(workspace_root);
        let target = physical_path(&workspace_root.join("target"));
        if dir.starts_with(&target) {
            bail!("[generations] dir {} is inside target/ ({}), which cargo and tools/build.sh clean", self.dir, dir.display());
        }
        if dir == physical_path(workspace_root) {
            bail!("[generations] dir {} is the workspace root itself", self.dir);
        }
        if let Ok(n) = self.chain_max() {
            if n < 2 {
                bail!("[generations] chain_max_generations must be at least 2, got {n}");
            }
        }
        Ok(())
    }

    pub fn chain_max(&self) -> Result<usize> {
        Ok(self.chain_max_generations)
    }
}

/// `path` with `.` and `..` resolved and every existing ancestor replaced by
/// its canonical path (symbolic links resolved). Parts that do not exist yet
/// are appended as written; a `..` after a missing part removes that part
/// (a missing directory cannot be a symbolic link).
pub fn physical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut cur = PathBuf::new();
    let mut exists = true;
    for c in path.components() {
        match c {
            Component::RootDir | Component::Prefix(_) => cur.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
            }
            Component::Normal(name) => {
                cur.push(name);
                if exists {
                    match std::fs::canonicalize(&cur) {
                        Ok(real) => cur = real,
                        Err(_) => exists = false,
                    }
                }
            }
        }
        if matches!(c, Component::ParentDir) && !exists {
            // Back over a missing part: the rest may exist again.
            exists = cur.exists();
            if exists {
                if let Ok(real) = std::fs::canonicalize(&cur) {
                    cur = real;
                }
            }
        }
    }
    cur
}

/// `<n>s`, `<n>m` or `<n>h`, n > 0 (the grammar the decider's settings use
/// too, `swarm_proto::duration`).
pub fn parse_duration(text: &str) -> Result<std::time::Duration> {
    swarm_proto::duration::parse(text).map_err(anyhow::Error::msg)
}

fn default_generations_dir() -> String {
    "generations".to_string()
}
fn default_writer_stop_timeout() -> String {
    "60s".to_string()
}

fn default_check_window() -> String {
    "30m".to_string()
}
fn default_check_interval() -> String {
    "1m".to_string()
}
fn default_check_timeout() -> String {
    "2m".to_string()
}
fn default_service_check() -> Vec<String> {
    ["tools/launchd/check.sh", "--since", "{since}"].iter().map(|s| s.to_string()).collect()
}
fn default_alert_channels() -> Vec<String> {
    vec!["whatsapp-dm".to_string()]
}
fn default_true_generations() -> bool {
    true
}
fn default_chain_max_generations() -> usize {
    4
}
fn default_rehearse_max_bytes() -> u64 {
    512 * 1024 * 1024
}

/// `[approvals]` of `<workspace_root>/nucleus.toml` alone, with the sealed
/// values over it (ADR-040 review H3), for commands that must work when the
/// rest of the settings do not load (`nucleus rollback`, ADR-043 review M3).
/// A missing or unreadable file gives the defaults (approvals on). The
/// operator addresses are not read: the callers decide deletes only.
pub fn load_approvals(workspace_root: &Path) -> ApprovalsConfig {
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        approvals: Option<ApprovalsConfig>,
    }
    let mut cfg = std::fs::read_to_string(workspace_root.join("nucleus.toml"))
        .ok()
        .and_then(|t| toml::from_str::<Partial>(&t).ok())
        .and_then(|p| p.approvals)
        .unwrap_or_default();
    apply_approval_scope(workspace_root, &mut cfg);
    cfg
}

/// `[approvals]` from `<workspace_root>/nucleus.toml`, read on its own and
/// strictly: a missing file or table gives the defaults, a file that cannot
/// be read or parsed is an error (where [`load_approvals`] falls back to the
/// defaults). The seal overlay is applied. The ADR-045 logins dashboard and
/// the TOTP commands use it: the logins dashboard's nucleus.toml holds only
/// `[approvals]`, so the full settings do not load there.
pub fn load_approvals_strict(workspace_root: &Path) -> Result<ApprovalsConfig> {
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        approvals: Option<ApprovalsConfig>,
    }
    let path = workspace_root.join("nucleus.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut cfg = toml::from_str::<Partial>(&text)
        .with_context(|| format!("reading [approvals] of {}", path.display()))?
        .approvals
        .unwrap_or_default();
    apply_approval_scope(workspace_root, &mut cfg);
    Ok(cfg)
}

fn apply_approval_scope(workspace: &Path, cfg: &mut ApprovalsConfig) {
    crate::approvals::seal::overlay_for(workspace, cfg);
    let workspace = std::path::absolute(workspace).unwrap_or_else(|_| workspace.to_owned());
    if let Some(dir) = crate::instance::claude_config_dir(&workspace, None) {
        let root = dir.parent().unwrap_or(&workspace);
        for (path, default) in [
            (&mut cfg.dashboard.totp_secret_file, "operator-totp"),
            (&mut cfg.dashboard.passkey_file, "operator-passkeys"),
        ] {
            let requested = Path::new(path);
            if !crate::instance::inside(root, requested) {
                let fallback = dir.join("approvals").join(default);
                *path = if crate::instance::inside(root, &fallback) {
                    fallback.to_string_lossy().into_owned()
                } else {
                    // A redirected configuration directory is unusable.
                    String::new()
                };
            }
        }
    }
}

/// F-S (after the third upgrade): `T` from the TOML `text` (or from its
/// table `inner`), with every key `T` refuses as unknown removed first, so a
/// file that a newer build wrote keys into still loads in an older one. The
/// removed keys are returned as dotted paths. Any other error (a wrong type,
/// a missing key, invalid TOML) is still an error.
pub fn extract_ignoring_unknown<T: serde::de::DeserializeOwned>(text: &str, inner: Option<&str>) -> Result<(T, Vec<String>)> {
    use figment::providers::Format;
    let mut table: toml::Table = text.parse().context("parsing the TOML")?;
    let mut ignored: Vec<String> = Vec::new();
    loop {
        let serialized = toml::to_string(&table).context("re-serializing the TOML")?;
        let fig = figment::Figment::new().merge(figment::providers::Toml::string(&serialized));
        let result = match inner {
            Some(key) => fig.extract_inner::<T>(key),
            None => fig.extract::<T>(),
        };
        let err = match result {
            Ok(t) => return Ok((t, ignored)),
            Err(e) => e,
        };
        let unknown = err.clone().into_iter().find_map(|e| match &e.kind {
            figment::error::Kind::UnknownField(field, _) => Some((e.path.clone(), field.clone())),
            _ => None,
        });
        let Some((path, field)) = unknown else { return Err(err.into()) };
        // figment's path may carry the profile, the field itself and (for an
        // inner table) the table's key in another place: keep the tables.
        let mut full: Vec<String> = path.into_iter().filter(|c| c != "default" && *c != field && Some(c.as_str()) != inner).collect();
        if let Some(key) = inner {
            full.insert(0, key.to_string());
        }
        full.push(field);
        if ignored.len() >= 256 || !remove_toml_key(&mut table, &full) {
            return Err(err.into());
        }
        ignored.push(full.join("."));
    }
}

/// Remove `path` from `table`; false when it is not there.
fn remove_toml_key(table: &mut toml::Table, path: &[String]) -> bool {
    match path {
        [] => false,
        [last] => table.remove(last).is_some(),
        [first, rest @ ..] => match table.get_mut(first) {
            Some(toml::Value::Table(t)) => remove_toml_key(t, rest),
            Some(toml::Value::Array(items)) => {
                // An array of tables (`[[x]]`): the key is removed from every
                // element that has it.
                let mut any = false;
                for item in items.iter_mut() {
                    if let toml::Value::Table(t) = item {
                        any |= remove_toml_key(t, rest);
                    }
                }
                any
            }
            _ => false,
        },
    }
}

/// [`load_generations`] for the window supervisor and the other recovery
/// commands (F-S): keys of `[generations]` this build does not know are
/// ignored, so a supervisor of an older build reads a newer file.
pub fn load_generations_lenient(workspace_root: &Path) -> Result<GenerationsConfig> {
    let path = workspace_root.join("nucleus.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let table: toml::Table = text.parse().with_context(|| format!("parsing {}", path.display()))?;
    let cfg = if table.contains_key("generations") {
        extract_ignoring_unknown::<GenerationsConfig>(&text, Some("generations")).with_context(|| format!("parsing {}", path.display()))?.0
    } else {
        GenerationsConfig::default()
    };
    cfg.validate(workspace_root)?;
    Ok(cfg)
}

/// `[generations]` from `<workspace_root>/nucleus.toml`, read on its own:
/// the install, the window supervisor and `nucleus rollback` need it
/// without the rest of the settings (a window supervisor must work while
/// the `.env` of a failed build is wrong). A missing file or table means
/// the defaults; an invalid one is an error.
pub fn load_generations(workspace_root: &Path) -> Result<GenerationsConfig> {
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        generations: Option<GenerationsConfig>,
    }
    let path = workspace_root.join("nucleus.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let partial: Partial = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let cfg = partial.generations.unwrap_or_default();
    cfg.validate(workspace_root)?;
    Ok(cfg)
}

fn default_vault_exclude() -> Vec<String> {
    vec![
        "**/attachments/**".to_string(),
        "**/_attachments/**".to_string(),
        "**/assets/**".to_string(),
    ]
}

/// ADR-046 "what needs you": when the daily WhatsApp message is due. All
/// defaulted, so a nucleus.toml without a `[needs_you]` table loads.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct NeedsYouConfig {
    /// Queue the daily message (only on a day whose list is not empty).
    pub daily: bool,
    /// Local time (`HH:MM`, in `NUCLEUS_TZ`) from which the day's message
    /// is due. A tick after it (the machine was asleep) still sends it the
    /// same day; a day that passed is not sent late.
    pub time: String,
    /// The days the message is sent: `mon` … `sun`.
    pub days: Vec<String>,
    /// The code-owned texts (`[needs_you.texts]`).
    pub texts: NeedsYouTexts,
}

impl Default for NeedsYouConfig {
    fn default() -> Self {
        Self {
            daily: true,
            time: "09:00".into(),
            days: ["mon", "tue", "wed", "thu", "fri", "sat", "sun"].into_iter().map(String::from).collect(),
            texts: NeedsYouTexts::default(),
        }
    }
}

/// Longest `[needs_you.texts]` line, in characters: the daily message's
/// 1 500-character bound counts on it.
pub const NEEDS_YOU_TEXT_MAX: usize = 200;

impl NeedsYouConfig {
    /// Refuse settings that would only fail at the daily tick: a `time`
    /// that is not `HH:MM`, a day that is not `mon` … `sun`, no day while
    /// `daily` is on, or a text over [`NEEDS_YOU_TEXT_MAX`] characters.
    pub fn validate(&self) -> Result<()> {
        crate::needs_you::daily::parse_time(&self.time)?;
        crate::needs_you::daily::parse_days(&self.days)?;
        if self.daily && self.days.is_empty() {
            bail!("[needs_you] days is empty while daily = true: list the days (mon … sun) or set daily = false");
        }
        for (name, text) in
            [("header", &self.texts.header), ("continued", &self.texts.continued), ("unreadable", &self.texts.unreadable)]
        {
            let n = text.chars().count();
            if n > NEEDS_YOU_TEXT_MAX {
                bail!("[needs_you.texts] {name} is {n} characters; at most {NEEDS_YOU_TEXT_MAX}");
            }
        }
        Ok(())
    }
}

/// The daily message's own lines. `{count}` is the number of items; code
/// fills only that. The item lines are code-written per item kind and are
/// not configurable.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct NeedsYouTexts {
    /// The first message's first line.
    pub header: String,
    /// The first line of each further message of a split list.
    pub continued: String,
    /// A line for a source that could not be read (`{source}`).
    pub unreadable: String,
}

impl Default for NeedsYouTexts {
    fn default() -> Self {
        Self {
            header: "📋 What needs you ({count}):".into(),
            continued: "📋 What needs you (continued):".into(),
            unreadable: "⚠️ Could not read {source}; check the dashboard.".into(),
        }
    }
}

/// ADR-035 weekly vault check. All defaulted, so a nucleus.toml without a
/// `[vault_check]` table loads.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VaultCheckConfig {
    /// When `nucleus vault-check --scheduled` is due (5-field cron in
    /// `NUCLEUS_TZ`). The launchd job wakes hourly; this decides whether a
    /// wake runs the check. Default: Sunday 20:00.
    #[serde(default = "default_vault_check_cron")]
    pub cron: String,
    /// 0-Inbox notes older than this are reported.
    #[serde(default = "default_inbox_max_age_days")]
    pub inbox_max_age_days: i64,
    /// Frontmatter keys every note must carry (CLAUDE.md Rule 9.7).
    #[serde(default = "default_required_frontmatter")]
    pub required_frontmatter: Vec<String>,
    /// Allowed `source:` values. An entry ending in `*` is a prefix. A value
    /// joined with `+` (`a+b`) is valid when every part is.
    #[serde(default = "default_source_vocabulary")]
    pub source_vocabulary: Vec<String>,
    /// Notes never reported as orphans (hubs, journals, inbox, archive).
    #[serde(default = "default_orphan_exempt")]
    pub orphan_exempt: Vec<String>,
    /// Notes never reported for missing frontmatter or unknown source.
    #[serde(default = "default_frontmatter_exempt")]
    pub frontmatter_exempt: Vec<String>,
    /// Duplicate-name / similar-title / duplicate-content / dated-series
    /// findings whose every member note is matched here are intentional
    /// repeats (per-project template notes, a dated check-in series) and are
    /// suppressed. Globs use the same matcher as `orphan_exempt`: a pattern
    /// without `/` matches any path component (so `contract.md` matches every
    /// `*/contract.md`); a pattern with `/` matches the whole path.
    #[serde(default = "default_duplicate_exempt")]
    pub duplicate_exempt: Vec<String>,
    /// Apply the safe fix on scheduled runs. Manual runs use `--apply`.
    #[serde(default)]
    pub scheduled_apply: bool,
    /// Enqueue the WhatsApp summary on scheduled runs.
    #[serde(default = "default_true_bool")]
    pub notify: bool,
}

impl Default for VaultCheckConfig {
    fn default() -> Self {
        Self {
            cron: default_vault_check_cron(),
            inbox_max_age_days: default_inbox_max_age_days(),
            required_frontmatter: default_required_frontmatter(),
            source_vocabulary: default_source_vocabulary(),
            orphan_exempt: default_orphan_exempt(),
            frontmatter_exempt: default_frontmatter_exempt(),
            duplicate_exempt: default_duplicate_exempt(),
            scheduled_apply: false,
            notify: true,
        }
    }
}

fn default_vault_check_cron() -> String {
    "0 20 * * 0".to_string()
}
fn default_inbox_max_age_days() -> i64 {
    14
}
fn default_required_frontmatter() -> Vec<String> {
    vec!["created".to_string(), "source".to_string()]
}
/// The writers Nucleus itself ships plus the generic manual origins.
/// Operators add their own writers in nucleus.toml.
pub fn default_source_vocabulary() -> Vec<String> {
    [
        "whatsapp-braindump",
        "alfred-braindump",
        "chat-braindump",
        "distiller-contemplation",
        "obsidian-chat",
        "whatsapp-docstore",
        "whatsapp-chat",
        "nucleus-chat*",
        "nucleus-session",
        "claude-code*",
        "claude-session*",
        "voice-dictation",
        "deep-research",
        "research",
        "manual",
        "import",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}
fn default_orphan_exempt() -> Vec<String> {
    [
        "README.md",
        "index.md",
        "Home.md",
        "_*",
        "0-Inbox/**",
        "1-Main-Notes/**",
        "2-Daily-Notes/**",
        "7-Archives/**",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}
fn default_frontmatter_exempt() -> Vec<String> {
    ["README.md", "Home.md"].iter().map(|s| s.to_string()).collect()
}
/// Empty by default: duplicate findings are intentional-repeat decisions the
/// operator makes per vault, configured in `nucleus.toml`, not shipped here.
fn default_duplicate_exempt() -> Vec<String> {
    Vec::new()
}

/// The daily backup to the homelab (ADR-039). Everything here is the same
/// for every operator; the repository and the HDD's filesystem UUID identify
/// one operator's setup and come from `.env` (`NUCLEUS_BACKUP_REPOSITORY`,
/// `NUCLEUS_BACKUP_HDD_UUID`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BackupConfig {
    /// When `nucleus backup run --scheduled` is due (5-field cron in
    /// `NUCLEUS_TZ`). launchd wakes the job every 15 minutes; this decides
    /// whether a wake runs the backup. Default: daily 05:30.
    #[serde(default = "default_backup_cron")]
    pub cron: String,
    /// When a scheduled run also runs `restic check` after the backup.
    /// Default: Sunday 05:30.
    #[serde(default = "default_backup_check_cron")]
    pub check_cron: String,
    /// `restic check --read-data-subset` value for the weekly check.
    #[serde(default = "default_backup_check_subset")]
    pub check_read_data_subset: String,
    /// What is backed up. `~/x` is under `$HOME`; a relative path is under
    /// the workspace root; `{claude_project}` is this workspace's Claude Code
    /// project directory, `{vault}` is `[obsidian] vault_path` and
    /// `{launchd_prefix}` is `NUCLEUS_LAUNCHD_PREFIX` (default `dev.nucleus`). `*` and
    /// `?` are allowed in the last path component. A missing path is skipped
    /// and logged.
    #[serde(default = "default_backup_paths")]
    pub paths: Vec<String>,
    /// File and directory names never backed up, at any depth (`*` and `?`
    /// allowed, no `/`).
    #[serde(default = "default_backup_exclude")]
    pub exclude: Vec<String>,
    #[serde(default = "default_keep_daily")]
    pub keep_daily: u32,
    #[serde(default = "default_keep_weekly")]
    pub keep_weekly: u32,
    #[serde(default = "default_keep_monthly")]
    pub keep_monthly: u32,
    /// The login-Keychain generic password that holds the repository
    /// password (service and account names).
    #[serde(default = "default_backup_keychain_service")]
    pub keychain_service: String,
    #[serde(default = "default_backup_keychain_account")]
    pub keychain_account: String,
    /// Parent of the job-owned `work/` directory where SQLite snapshots are
    /// written before restic reads them. Only `work/` (marked with a marker
    /// file) is created and removed. Must not be `/`, `$HOME` or one of its
    /// parents, and must not contain or lie inside a backed-up path.
    #[serde(default = "default_backup_staging_dir")]
    pub staging_dir: String,
    /// The host name recorded in every snapshot, so snapshots group the
    /// same way whatever the Mac's host name is at the time.
    #[serde(default = "default_backup_snapshot_host")]
    pub snapshot_host: String,
    /// After a failed scheduled run, the next attempt waits this long.
    #[serde(default = "default_backup_retry_minutes")]
    pub retry_minutes: i64,
    /// SSH connect timeout for the guard and for restic's SFTP connection.
    #[serde(default = "default_backup_ssh_timeout")]
    pub ssh_connect_timeout_secs: u32,
    /// The restic executable (looked up in `PATH` when not absolute).
    #[serde(default = "default_backup_restic_bin")]
    pub restic_bin: String,
    /// Alert the operator when a scheduled run fails (and once when it
    /// works again), on `alert_channels`.
    #[serde(default = "default_true_bool")]
    pub notify: bool,
    /// Where the backup's alerts go: `whatsapp-dm` and/or `ntfy` (ADR-037).
    /// Default `["whatsapp-dm"]`; with the swarm on, problems go through S13.
    #[serde(default = "default_alert_channels")]
    pub alert_channels: Vec<String>,
    /// Where the off-site job's status file is (ADR-039 amendment): an
    /// absolute path on this machine, or `ssh:/absolute/path` on the
    /// homelab (the host of `NUCLEUS_BACKUP_REPOSITORY`). Unset: no
    /// off-site report.
    #[serde(default)]
    pub offsite_status: Option<String>,
    /// No off-site run reported for this long is an item and an alert.
    #[serde(default = "default_offsite_overdue_hours")]
    pub offsite_overdue_hours: i64,
    /// The repository password as a file (owner-only, absolute or `~/`),
    /// for a machine without the login Keychain: the homelab, where the
    /// control plane runs in the ADR-047 final state. Unset: the Keychain
    /// item `keychain_service` / `keychain_account` (macOS).
    #[serde(default)]
    pub password_file: Option<String>,
    /// `NUCLEUS_BACKUP_REPOSITORY`: an `sftp:[user@]host:/absolute/path`
    /// restic repository, or an absolute local path (the homelab).
    #[serde(skip)]
    pub repository: Option<String>,
    /// `NUCLEUS_BACKUP_HDD_UUID`: the UUID of the filesystem the repository
    /// must be on.
    #[serde(skip)]
    pub hdd_uuid: Option<String>,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            cron: default_backup_cron(),
            check_cron: default_backup_check_cron(),
            check_read_data_subset: default_backup_check_subset(),
            paths: default_backup_paths(),
            exclude: default_backup_exclude(),
            keep_daily: default_keep_daily(),
            keep_weekly: default_keep_weekly(),
            keep_monthly: default_keep_monthly(),
            keychain_service: default_backup_keychain_service(),
            keychain_account: default_backup_keychain_account(),
            staging_dir: default_backup_staging_dir(),
            snapshot_host: default_backup_snapshot_host(),
            retry_minutes: default_backup_retry_minutes(),
            ssh_connect_timeout_secs: default_backup_ssh_timeout(),
            restic_bin: default_backup_restic_bin(),
            notify: true,
            alert_channels: default_alert_channels(),
            offsite_status: None,
            offsite_overdue_hours: default_offsite_overdue_hours(),
            password_file: None,
            repository: None,
            hdd_uuid: None,
        }
    }
}

fn default_offsite_overdue_hours() -> i64 {
    30
}
fn default_backup_cron() -> String {
    "30 5 * * *".to_string()
}
fn default_backup_check_cron() -> String {
    "30 5 * * 0".to_string()
}
fn default_backup_check_subset() -> String {
    "10%".to_string()
}
fn default_backup_paths() -> Vec<String> {
    [
        "memory",
        ".nucleus",
        ".env",
        "nucleus.toml",
        ".claude/settings.local.json",
        "messaging/whatsapp/auth",
        "docs/ROADMAP.md",
        "docs/TODO.md",
        "docs/PRIVATE.md",
        "tools/cloudflared/*.yaml",
        "{claude_project}",
        "{vault}",
        "~/.claude/settings.json",
        "~/.claude/CLAUDE.md",
        "~/.claude/skills",
        "~/.claude/output-styles",
        "~/.claude/hooks",
        "~/.claude/statusline-command.sh",
        "~/.nucleus/playwright-storage.json",
        "~/.cloudflared",
        "~/.config/commit-guard",
        "~/.config/git/hooks",
        "~/Library/LaunchAgents/{launchd_prefix}.*.plist",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}
fn default_backup_exclude() -> Vec<String> {
    [".DS_Store", "node_modules", "target", "__pycache__"].iter().map(|s| s.to_string()).collect()
}
fn default_keep_daily() -> u32 {
    7
}
fn default_keep_weekly() -> u32 {
    4
}
fn default_keep_monthly() -> u32 {
    12
}
fn default_backup_keychain_service() -> String {
    "nucleus-backup".to_string()
}
fn default_backup_keychain_account() -> String {
    "restic".to_string()
}
fn default_backup_staging_dir() -> String {
    "~/Library/Caches/nucleus-backup".to_string()
}
fn default_backup_snapshot_host() -> String {
    "nucleus".to_string()
}
fn default_backup_retry_minutes() -> i64 {
    60
}
fn default_backup_ssh_timeout() -> u32 {
    20
}
fn default_backup_restic_bin() -> String {
    "restic".to_string()
}

/// Background task workers (ADR-033). Internal safety limits only — the
/// operator never sees them unless one is hit, and every hit is logged as a
/// task event.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TasksConfig {
    /// Workers allowed to run at once. A task started past this limit stays
    /// `queued` until a slot frees.
    #[serde(default = "default_tasks_max_concurrent")]
    pub max_concurrent: u32,
    /// A worker running longer than this is stopped and marked failed.
    #[serde(default = "default_tasks_max_runtime_hours")]
    pub max_runtime_hours: u32,
    /// tmux session that hosts the worker windows. Change it only to keep a
    /// second workspace (a test run) apart from the operator's workers.
    #[serde(default = "default_tasks_tmux_session")]
    pub tmux_session: String,
    /// How long the origin chat session gets to write a WhatsApp task
    /// result's digest: from the result's arrival until the session reads
    /// it, and again from then until its reply. Past either limit the
    /// operator gets the code-owned `result_notice` instead (ADR-033).
    #[serde(default = "default_tasks_digest_timeout_mins")]
    pub digest_timeout_mins: u32,
    /// Operator-facing status lines for finished tasks (`[tasks.texts]`).
    #[serde(default)]
    pub texts: TaskTexts,
}

/// The status line a finished task's result message starts with, per final
/// status. `{id}` is the short task id, `{title}` the task title. These go to
/// the task's origin (WhatsApp or Discord), so they live with the task
/// ledger, not with one venue.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct TaskTexts {
    pub done: String,
    pub failed: String,
    pub cancelled: String,
    pub interrupted: String,
    /// The one note sent when a result's delivery is given up: its outcome
    /// is unknown (the send failed after the message may have left) or it
    /// failed too many times. `{reason}` is the recorded reason.
    pub delivery_failed: String,
    /// The WhatsApp message that replaces a result's digest when the chat
    /// session wrote none. `{status}` is the status line above, `{id}` the
    /// short task id, `{link}` a new line with the task's dashboard page
    /// (empty when `NUCLEUS_PUBLIC_URL` is unset). It never carries result
    /// text.
    pub result_notice: String,
    /// ADR-044: the last note line of a delivered result when its checks
    /// do not all fit the message. `{n}` is how many were left out, `{id}`
    /// the short task id; `nucleus tasks output` prints them all.
    pub notes_more: String,
    /// ADR-044: the last stored note line when a result had more checks
    /// than are kept. `{n}` is how many were dropped.
    pub notes_dropped: String,
}

impl Default for TaskTexts {
    fn default() -> Self {
        Self {
            done: "✅ Task {id} done — {title}".into(),
            failed: "⚠️ Task {id} failed — {title}".into(),
            cancelled: "⏹ Task {id} cancelled — {title}".into(),
            interrupted: "⚠️ Task {id} interrupted — {title}".into(),
            delivery_failed: "⚠️ Task {id} — {title}: the result message was not confirmed as delivered \
                              ({reason}). It is not sent again, so that it cannot arrive twice. The full \
                              result is in the task ledger (dashboard, Tasks page; `nucleus tasks status {id}`)."
                .into(),
            result_notice: "{status}\nThe chat could not summarize the result. Ask for it here, or run \
                            `nucleus tasks output {id}` in the terminal.{link}"
                .into(),
            notes_more: "ℹ️ {n} more checks by Nucleus: `nucleus tasks output {id}`".into(),
            notes_dropped: "ℹ️ {n} more checks by Nucleus were not kept".into(),
        }
    }
}

fn default_tasks_tmux_session() -> String {
    crate::tasks::TASKS_TMUX_SESSION.to_string()
}

fn default_tasks_digest_timeout_mins() -> u32 {
    5
}

fn default_tasks_max_concurrent() -> u32 {
    6
}

fn default_tasks_max_runtime_hours() -> u32 {
    12
}

impl Default for TasksConfig {
    fn default() -> Self {
        Self {
            max_concurrent: default_tasks_max_concurrent(),
            max_runtime_hours: default_tasks_max_runtime_hours(),
            tmux_session: default_tasks_tmux_session(),
            digest_timeout_mins: default_tasks_digest_timeout_mins(),
            texts: TaskTexts::default(),
        }
    }
}

/// Checked session output (ADR-044), `[checked_output]` in nucleus.toml.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct CheckedOutputConfig {
    /// A statement in a reply ("I sent", "agendei") is matched with store
    /// rows recorded since this many minutes before its turn started.
    pub lookback_mins: u32,
    /// The same for a statement that names an earlier time ("yesterday",
    /// "ontem").
    pub earlier_lookback_hours: u32,
    /// The action list (the ADR-025 summary turn, the WhatsApp DM session's
    /// start text) covers this many hours.
    pub list_hours: u32,
    /// At most this many entries in the action list, newest kept.
    pub list_max_entries: usize,
    /// The notes the Rust venues add (`[checked_output.texts]`).
    pub texts: crate::checked_output::NoteTexts,
}

impl Default for CheckedOutputConfig {
    fn default() -> Self {
        Self {
            lookback_mins: 10,
            earlier_lookback_hours: 7 * 24,
            list_hours: 24,
            list_max_entries: 150,
            texts: crate::checked_output::NoteTexts::default(),
        }
    }
}

/// Agent profiles, engineers, automatic edits and the track record
/// (ADR-042, `[agents]`). Every number here is a limit code enforces.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AgentsConfig {
    /// Largest knowledge file of one profile, in characters. A knowledge
    /// suggestion whose result is longer is refused.
    pub knowledge_max_chars: usize,
    /// A knowledge file at or above this share of its limit (percent) gets
    /// a size review before the monthly one.
    pub size_review_percent: u32,
    /// ADR-049 C10 rule 5: knowledge changes learned from the operator's
    /// own sessions (ADR-042 §3.8, "support not checked") apply without his
    /// accept, after the code checks and the second review. Off: they wait
    /// for him.
    pub auto_apply_operator_session_knowledge: bool,
    /// ADR-049 C10 fix round (ruling C10-1/C10-2): a learned patch of a
    /// private skill applies without the operator's accept (after the
    /// source rule, the code checks and the second review). Off (the
    /// default): every learned skill change waits for him. With it on, text
    /// that a session read from outside the operator (a web page, a mail,
    /// a contact's message, an issue) can become instructions in his own
    /// sessions; the source of a change cannot be proven. A new skill
    /// always waits.
    pub auto_apply_private_skills: bool,
    /// Most learned changes applied by themselves per target per local day.
    pub auto_daily_limit: u32,
    /// Largest change an automatic edit may make: the characters removed
    /// plus the characters added, counted per changed line.
    pub auto_max_diff_chars: usize,
    /// Largest CLAUDE.md a `draft-pr` engineer may propose, in characters.
    pub claude_md_max_chars: usize,
    /// The Codex binary of the second review (`codex exec`). launchd has no
    /// shell PATH (Rule 5); use an absolute path there.
    pub codex_bin: String,
    /// Third runner: canonical executable path and operator-recorded SHA-256.
    #[serde(default)]
    pub opencode_bin: String,
    #[serde(default)]
    pub opencode_sha256: String,
    /// Extra variables of the starting process a Codex run gets (ADR-049 C3
    /// fix round, review C3-08), from the closed list
    /// [`crate::runner::codex::EXTRA_ENV_ALLOWED`]: an API-key login or a
    /// proxy setup. Default none.
    #[serde(default)]
    pub codex_env: Vec<String>,
    /// Review C3F-01: on macOS a windowless runner task (a Codex run) is
    /// refused (`task-runner-platform`) unless this is true. Inside the
    /// macOS command sandbox such a process can still reach the service
    /// manager (launchd, through the bootstrap port; not tested by the
    /// operator); its connections to local TCP services on the loopback
    /// addresses are denied by the profile. The primary by design is the
    /// Linux machine, where the sandbox was verified. Default false.
    #[serde(default)]
    pub windowless_runners_on_macos: bool,
    /// The second review is stopped after this many seconds.
    pub reviewer_timeout_secs: u64,
    /// Most sessions of the operator in other repositories (and area
    /// folders) the nightly learner reviews per run (ADR-042 §3.8.2).
    pub session_reviews_per_night: u32,
    /// A session is reviewed only when its transcript has not changed for
    /// this many minutes (its turns are complete).
    pub session_review_idle_mins: u32,
    /// Most characters of one session part a review reads (the newest part
    /// when the new text is longer).
    pub session_review_max_chars: usize,
    /// How often the work tick checks whether an engineer's repository
    /// output (§3.4) is out of date, in seconds.
    pub output_check_secs: u64,
    /// Folders whose Claude Code sessions the nightly review never reads
    /// (`~/` is expanded): sessions other automation drives through the
    /// interactive CLI there are not the operator's typing.
    pub session_review_exclude_dirs: Vec<String>,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            knowledge_max_chars: 12_000,
            size_review_percent: 80,
            auto_apply_operator_session_knowledge: false,
            auto_apply_private_skills: false,
            auto_daily_limit: 3,
            auto_max_diff_chars: 2_000,
            claude_md_max_chars: 8_000,
            codex_bin: "codex".into(),
            opencode_bin: String::new(),
            opencode_sha256: String::new(),
            codex_env: Vec::new(),
            windowless_runners_on_macos: false,
            reviewer_timeout_secs: 600,
            session_reviews_per_night: 10,
            session_review_idle_mins: 30,
            session_review_max_chars: 40_000,
            output_check_secs: 3_600,
            session_review_exclude_dirs: Vec::new(),
        }
    }
}

/// Work items and the issue pipeline (ADR-036). Off unless `enabled` and
/// at least one repo is configured. The repos name the operator's projects,
/// so they live in the untracked `nucleus.toml`; the committed example uses
/// placeholders.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WorkConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Where the pipeline keeps its clones and per-item worktrees. Must be
    /// outside the Nucleus checkout. `~/` is expanded.
    #[serde(default = "default_work_clones_dir")]
    pub clones_dir: String,
    /// The label that admits an issue into the pipeline. Only people with
    /// triage or write access can set labels on a GitHub issue, so the label
    /// is the proof that someone accepted the issue.
    #[serde(default = "default_work_label")]
    pub label: String,
    /// A plan whose confidence is below this value is never approved by
    /// code (ruling Q5): it waits for the operator.
    #[serde(default = "default_work_min_confidence")]
    pub min_confidence: f64,
    /// The repo's tests, run by Nucleus on a run's joined work, are stopped
    /// after this many minutes.
    #[serde(default = "default_work_test_timeout_minutes")]
    pub test_timeout_minutes: u32,
    /// An item that no machine can take (every candidate lacks a
    /// requirement, holds no matching build command, is full or does not
    /// answer) waits this many minutes; then its run is blocked with the
    /// reason (ADR-049 P8 fix round, M3).
    #[serde(default = "default_work_placement_wait_minutes")]
    pub placement_wait_minutes: u32,
    /// Author and committer of the one commit Nucleus publishes per item.
    /// The agent's own commits, authors and messages are never published.
    #[serde(default = "default_work_commit_author_name")]
    pub commit_author_name: String,
    #[serde(default = "default_work_commit_author_email")]
    pub commit_author_email: String,
    /// Limits checked on the agent's clone before any file is read into
    /// git: the number of paths (tracked and untracked, not ignored), each
    /// file's length (a sparse file counts by its length) and the total.
    #[serde(default = "default_work_import_max_files")]
    pub import_max_files: usize,
    #[serde(default = "default_work_import_max_file_bytes")]
    pub import_max_file_bytes: u64,
    #[serde(default = "default_work_import_max_total_bytes")]
    pub import_max_total_bytes: u64,
    /// Largest `.gitignore` read (into a private copy) to decide which
    /// untracked files are ignored; counted toward the total.
    #[serde(default = "default_work_import_max_ignore_bytes")]
    pub import_max_ignore_bytes: u64,
    /// Most directory entries the import walk reads (counted as read).
    #[serde(default = "default_work_import_max_entries")]
    pub import_max_entries: usize,
    /// Largest diff the secret guard reads; a longer diff blocks the item
    /// (it is never cut and passed).
    #[serde(default = "default_work_scan_max_bytes")]
    pub scan_max_bytes: usize,
    /// Hold an item when its issue text or a comment it uses has content
    /// that GitHub's page does not show (an HTML comment, invisible
    /// characters, collapsed or dropped Markdown): no agent runs until the
    /// operator releases or cancels it (ADR-036, "The hidden-content hold").
    #[serde(default = "default_true_bool")]
    pub hidden_content_hold: bool,
    /// Most items the lead's plan of one run may have (ADR-049 §3); a
    /// longer plan is refused like a plan over its length limit.
    #[serde(default = "default_work_max_items_per_run")]
    pub max_items_per_run: usize,
    /// Most items of one run that build at the same time, on top of each
    /// node's `max_sessions` (ruling Q14).
    #[serde(default = "default_work_max_parallel_items")]
    pub max_parallel_items: usize,
    /// Fix rounds a run may take after failed tests or a high review
    /// finding before it is blocked (plan Q8).
    #[serde(default = "default_work_max_fix_rounds")]
    pub max_fix_rounds: u32,
    #[serde(default)]
    pub repos: Vec<WorkRepo>,
    #[serde(default)]
    pub github: WorkGithubConfig,
    #[serde(default)]
    pub texts: WorkTexts,
}

impl WorkRepo {
    /// The command of the per-item build check: `build_command`, else
    /// `test_command`, else none.
    pub fn build_check_command(&self) -> Option<&str> {
        // Each setting is trimmed and a blank one counts as absent before
        // the fallback (review P6-02).
        fn present(c: &Option<String>) -> Option<&str> {
            c.as_deref().map(str::trim).filter(|c| !c.is_empty())
        }
        present(&self.build_command).or_else(|| present(&self.test_command))
    }

    /// Whether a plan with more than one item can be accepted: only when a
    /// build check exists (plan Q4).
    pub fn allows_multi_item_plans(&self) -> bool {
        self.build_check_command().is_some()
    }
}

/// One repository the pipeline works on (`[[work.repos]]`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WorkRepo {
    /// `owner/name` on GitHub.
    pub repo: String,
    /// The branch pull requests target. Default: the remote's HEAD branch.
    #[serde(default)]
    pub default_branch: Option<String>,
    /// Shell command that runs the repo's tests in a worktree
    /// (`sh -c`). Given to the builders, and run again by Nucleus on the
    /// joined work before it is published. None: no test run.
    #[serde(default)]
    pub test_command: Option<String>,
    /// Shell command that checks that one item's commit builds, run before
    /// the item is joined (ADR-049 §3.2). None: `test_command` is used for
    /// the build check; both None: a plan with more than one item is
    /// refused for this repository (plan Q4). Read here; used by the run
    /// driver of a later package.
    #[serde(default)]
    pub build_command: Option<String>,
    /// Globs of paths whose change makes a run touch installation (the job
    /// manifest, generated units, install scripts); such a run is published
    /// as a branch, never merged (ADR-049 §3.4, plan Q7). Empty by default:
    /// each repository names its own.
    #[serde(default)]
    pub install_paths: Vec<String>,
    /// Whether a run of this repository may end in result mode `merge`.
    /// Default false: the operator allows it per repository.
    #[serde(default)]
    pub allow_merge: bool,
    /// Keyword that links the pull request to the issue in the PR body
    /// (`Closes` closes the issue when the PR is merged; `Refs` only links).
    #[serde(default = "default_work_issue_keyword")]
    pub pr_issue_keyword: String,
    /// Names of environment variables also passed to this repository's
    /// build and test commands, besides the default list
    /// (`work::git::COMMAND_ENV`). Names only: each value comes from the
    /// Nucleus process's own environment when the command starts. A name
    /// that [`env_pass_refusal`] refuses (Nucleus, bot, Claude, GitHub
    /// prefixes and every name the credential rule matches) is refused at
    /// load (ADR-049 P6 review P6-01).
    #[serde(default)]
    pub env_pass: Vec<String>,
    /// Folders a live system of this repository runs from (absolute, or
    /// starting with `~/`): publishing is refused while the clones folder,
    /// the mirror or a clone is inside one, and Nucleus runs no git command
    /// in one (ADR-049 P10). The workspace root and the generation folder
    /// are always such folders.
    #[serde(default)]
    pub live_paths: Vec<String>,
    /// Whether a run may publish binary files (review P9-08). Default false:
    /// the secrets gate refuses a binary file a run adds or changes, because
    /// a credential inside compressed or UTF-16 content is not found by a
    /// text scan. When true, UTF-16 content is decoded and scanned too.
    #[serde(default)]
    pub allow_binary_files: bool,
    /// What a node must offer to build this repository's items (ADR-049
    /// P8): requirement keys as `nucleus tasks start --requires` takes them
    /// (`toolchain:cargo`, `os:linux`, `ram:8000`, …). Empty: any node, and
    /// the control plane.
    #[serde(default)]
    pub requires: Vec<String>,
    /// Toolchain folders the repository's build and test commands may read
    /// inside their sandbox (absolute or `~/`; package "sandboxed commands"),
    /// for example the Rust or Node toolchain folders. Nothing else of the
    /// home folder is readable. An entry that would expose the workspace,
    /// the clones folder, Claude's, ssh, git or gh configuration, the
    /// keychains or Nucleus's own configuration is refused at load.
    #[serde(default)]
    pub sandbox_read_paths: Vec<String>,
    /// Whether the build and test commands may use the network. Default
    /// false.
    #[serde(default)]
    pub sandbox_network: bool,
    /// Whether the build and test commands may run without a sandbox when
    /// none can be set up on the machine. Default false: the command does not
    /// run and the item fails. A run with an unsandboxed command is never
    /// merged by code.
    #[serde(default)]
    pub allow_unsandboxed_commands: bool,
    /// Globs of paths that hold this repository's database migrations
    /// (review P10-03): a run that changes one is published as a branch,
    /// besides the Rust rule for Nucleus-style migrations. Required (set
    /// explicitly) with `allow_merge = true` (review S-10): an explicit
    /// empty list is the operator's statement that the repository has no
    /// migrations; unset, the repository is refused at load.
    #[serde(default)]
    pub migration_paths: Option<Vec<String>>,
}

impl WorkRepo {
    /// The sandbox policy of this repository's commands.
    pub fn command_policy(&self) -> crate::sandbox::command::CommandPolicy {
        crate::sandbox::command::CommandPolicy {
            read_paths: self.sandbox_read_paths.iter().map(|p| expand_home(p)).collect(),
            network: self.sandbox_network,
            allow_unsandboxed: self.allow_unsandboxed_commands,
        }
    }
}

/// Why `name` may not be listed in `[[work.repos]] env_pass`; `None` when
/// it may.
pub fn env_pass_refusal(name: &str) -> Option<String> {
    const PREFIXES: &[&str] = &["NUCLEUS_", "WHATSAPP_", "DISCORD_", "CLAUDE_", "ANTHROPIC_", "GH_", "GITHUB_"];
    let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !name.starts_with(|c: char| c.is_ascii_digit());
    if !valid {
        return Some(format!("{name:?} is not an environment variable name"));
    }
    let upper = name.to_ascii_uppercase();
    if let Some(p) = PREFIXES.iter().find(|p| upper.starts_with(*p)) {
        return Some(format!("{name} starts with {p}, which belongs to Nucleus, its bots or a credential"));
    }
    if crate::secret_filter::is_credential_key(name) {
        return Some(format!("{name} names a credential"));
    }
    None
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WorkGithubConfig {
    /// The `gh` binary. launchd has no shell PATH (Rule 5); an absolute
    /// path or a PATH in the plist is needed there.
    #[serde(default = "default_work_gh_bin")]
    pub gh_bin: String,
    /// Seconds between two polls of the same repo. The tick runs every
    /// minute; it polls only when this much time has passed.
    #[serde(default = "default_work_poll_interval_secs")]
    pub poll_interval_secs: u64,
    /// How long a collaborator check is reused.
    #[serde(default = "default_work_collaborator_cache_secs")]
    pub collaborator_cache_secs: u64,
    /// Upper bound on pages (100 issues each) read in one poll.
    #[serde(default = "default_work_max_pages")]
    pub max_pages: u32,
    /// The URL Nucleus fetches from and pushes to; `{repo}` is replaced by
    /// `owner/name`. Nucleus never reads a remote URL from a clone.
    #[serde(default = "default_work_remote_url")]
    pub remote_url: String,
}

/// Operator-facing texts of the pipeline (`[work.texts]`), all written by
/// code, never by a model. The thread texts (`pr_opened` …
/// `comment_posted`, `item_*`) are Nucleus's messages in the item's thread on
/// the dashboard; WhatsApp gets only the short `notice_*` texts. Placeholders: `{n}` item number, `{title}`,
/// `{ref}` (`owner/name#12`), `{url}`, `{stage}`, `{version}` (a plan
/// version), `{error}`, `{pr_url}`, `{tests}`, `{classification}`,
/// `{failed_in}` (the stage a failed item failed in), `{label}` (the gate
/// label). `item_held` also has `{count}` (the number of findings),
/// `{kinds}` (the findings counted by kind), `{findings}` (the first
/// findings, one per line, shortened) and `{code}` (the short hold code the
/// terminal's `release --hold` takes); `item_released` has `{via}` (where
/// the operator released it) and `{code}`.
///
/// The operator decides in plain words on WhatsApp (ADR-036, "Operator
/// decisions"). The `wait_*`, `option_*`, `options_*` and `confirm_*`
/// texts describe what an item waits for and what each decision does; they
/// are shown to the interpreter model as the list of pending decisions and
/// to the operator when a message is not understood. The `wait_*` texts are
/// short phrases that follow `Item #{n}: `; the `option_*` texts are list
/// entries.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct WorkTexts {
    /// The draft PR is open (`{pr_url}`, `{pr_number}`, `{tests}`).
    pub pr_opened: String,
    /// The pull request link was posted on the issue; the item is closed.
    pub comment_posted: String,
    /// The review poll read the pull request as merged (`{pr_url}`).
    /// The draft PR is open and the event's source has no reply channel.
    pub comment_skipped: String,
    /// The review poll read a pull request closed without a merge as open
    /// again (`{pr_url}`).
    pub pr_reopened: String,
    pub pr_merged: String,
    /// The review poll read the pull request as closed without a merge
    /// (`{pr_url}`).
    pub pr_not_merged: String,
    pub item_failed: String,
    pub item_cancelled: String,
    pub item_closed: String,
    /// The item stopped because its source changed after the gate was
    /// satisfied (`{error}` says what changed; `{label}` is the gate label).
    pub item_stale: String,
    /// The secret guard stopped a publishing step (`{error}` lists the
    /// finding categories, never the matched text).
    pub item_blocked: String,
    /// The item is held: its issue text has content GitHub's page does not
    /// show (`{count}`, `{kinds}`, `{findings}`).
    pub item_held: String,
    /// The operator released a held item (`{via}`, `{stage}`).
    pub item_released: String,
    /// A decision or a dashboard reply that needs planning, for a run in
    /// another state (`{stage}`).
    pub not_in_planning: String,
    /// Added after `not_in_planning` when a WhatsApp message outside
    /// planning was kept in the thread.
    pub message_saved: String,
    pub no_plan: String,
    pub lead_busy: String,
    pub unknown_item: String,
    /// Planning with no plan yet, waiting for the operator's reply.
    pub wait_reply: String,
    /// Planning while the lead writes its reply (no plan yet).
    pub wait_busy: String,
    /// Planning while the lead writes its reply, with plan `{version}`.
    pub wait_busy_plan: String,
    /// Held for hidden content (`{count}` findings).
    pub wait_hold: String,
    /// Any other open state (`{stage}`): nothing waits for the operator.
    pub wait_stage: String,
    /// What approving the plan does (`{version}`).
    pub option_approve_plan: String,
    /// What releasing a held item does (`{n}`).
    pub option_release: String,
    /// What cancelling does.
    pub option_cancel: String,
    /// In planning: any other message reaches the lead.
    pub option_discuss: String,
    /// Starts the list of items and options.
    pub options_header: String,
    /// One item in the list (`{n}`, `{waits_for}`: a `wait_*` text); its
    /// options follow, one per line.
    pub options_item: String,
    /// Ends the list.
    pub options_footer: String,
    /// The list when nothing waits for the operator.
    pub options_none: String,
    /// A message the interpreter did not understand, when it asked nothing.
    pub unclear: String,
    /// A discussion message from the DM when several items wait and none
    /// is named.
    pub which_item: String,
    /// A decision the item cannot take now (`{n}`).
    pub decision_refused: String,
    /// The confirmation question for a plan approval (`{n}`, `{version}`).
    pub confirm_approve_plan: String,
    /// The confirmation question for a release (`{n}`, `{count}`).
    pub confirm_release: String,
    /// The confirmation question for a cancel (`{n}`).
    pub confirm_cancel: String,
    /// The operator answered no to a confirmation (`{n}`).
    pub declined: String,
    /// The operator answered a confirmation after it expired (`{n}`,
    /// `{minutes}`).
    pub confirmation_expired: String,
    /// First line of the block the DM chat session gets with every operator
    /// message while decisions wait; the pending lines follow.
    pub chat_block_header: String,
    /// Last line of that block: when the session runs `nucleus work
    /// interpret-latest` (`{handled}`: the line it ends its turn with when
    /// the pipeline handled the message).
    pub chat_block_instruction: String,
    /// After a restart: operator DM messages whose chat turn was
    /// interrupted before they could be checked for a decision
    /// (`{messages}`: short previews, quoted, separated by `; `).
    pub interrupted_messages: String,
    /// Added under a confirmation question when a decision arrived in the
    /// same chat turn after the question was asked (`{preview}`: the first
    /// words of that message).
    pub also_received: String,
    /// The comment Nucleus posts on the issue once the draft PR is open
    /// (`{pr_url}` only). Code-owned and posted without approval, so it
    /// must not take model output or issue text.
    pub pr_comment: String,
    /// A dashboard message outside planning: saved, no agent reads it
    /// (`{stage}`).
    pub reply_saved_not_in_planning: String,

    // ── WhatsApp notices (ADR-036, "WhatsApp gets short notices") ──────────
    //
    // Every WhatsApp message the pipeline sends about an item is one of these
    // (key events only: a plan ready, a hold, a block or failure, a draft PR,
    // and the agent asking a question, once until the operator answers; none
    // while the item's page is open on the dashboard):
    // one line, code-owned, never a plan, an agent reply or a finding list.
    // The three WhatsApp notices of a run (ADR-049 P13 and its fix round).
    // A notice contains only code-owned words: `{n}` (the run's number),
    // `{link}` (its dashboard page, `NUCLEUS_PUBLIC_URL` + `/work?run=<n>`,
    // empty when unset) and one text per kind from a closed list
    // (`work::notice`). No title, plan, agent, issue, command or error text.
    // Keys removed by P13 and its fix round (`notice_agent_replied`,
    // `notice_agent_replied_plain`, `notice_held`, `notice_pr_opened`,
    // `notice_failed`, `notice_reason_withheld`) are ignored when a settings
    // file still sets them; `{title}` is no longer filled.
    /// The run waits for the operator in planning (`{waiting}`: a text of
    /// `notice_waits`).
    pub notice_plan_ready: String,
    /// The run stopped (`{state}`: held, or failed or blocked in a run
    /// state; `{reason}`: a text of `notice_reasons`).
    pub notice_blocked: String,
    /// The run has its result (`{result}`: a text of `notice_results`).
    pub notice_finished: String,
    /// `{reason}` texts, one per stop kind.
    pub notice_reasons: crate::work::notice::NoticeReasons,
    /// `{result}` texts, one per result kind.
    pub notice_results: crate::work::notice::NoticeResults,
    /// `{waiting}` texts.
    pub notice_waits: crate::work::notice::NoticeWaits,
    /// The whole notice when the secret guard found something in the
    /// finished notice (`{n}`, `{link}`).
    pub notice_withheld: String,
    /// One DM message for operator messages stored from an item's old
    /// WhatsApp group that were never interpreted (`{messages}`: short
    /// previews, quoted, separated by `; `).
    pub group_messages_dropped: String,
    // Intake (ADR-049 C11). Code-owned; `[intake]` cannot hold them (a
    // nucleus.toml with an `[intake]` table is refused at start, ADR-036).
    /// The operator's words could not be read as work for one of his
    /// profiles (the model's answer was not a valid reading).
    pub intake_unclear: String,
    /// No engineer takes the repository (`{repo}` is not filled: none).
    pub intake_no_engineer: String,
    /// No profile owns the alert's service.
    pub intake_no_owner: String,
    /// No profile has the scheduled job's agent name.
    pub intake_no_agent: String,
    /// A run started from his words (`{n}`, `{profile}`).
    pub intake_started_run: String,
    /// A task or a reply started (`{task}`, `{profile}`).
    pub intake_started_task: String,
    /// The operator's words could not be read now (the interpreter failed);
    /// he says them again (review C11-05).
    pub intake_retry: String,
    /// An alert whose emitter may not make it start work (review C11-02).
    pub intake_alert_not_allowed: String,
    /// The owner's allowed list lacks the kind the rule starts.
    pub intake_kind_not_allowed: String,
    /// An arrival whose start failed three times (review C11-04).
    pub intake_failed: String,
    /// `intake show` with `[work] enabled = false` (review C11-07).
    pub intake_pipeline_off: String,
    /// The same message reached intake before (ADR-049 C12).
    pub intake_already: String,
    /// The question before the reading of a voice note or a forwarded
    /// message starts work (`{kind}`, `{profile}`; ADR-049 C12).
    pub intake_confirm: String,
    /// Review C12-01: a forwarded message is another person's text; it is
    /// not read as a request.
    pub intake_forwarded: String,
    /// Review C12-01: the transcript changed between the question and the
    /// answer.
    pub intake_changed: String,
    /// The operator declined such a reading, or did not answer in time.
    pub intake_declined: String,
    /// The service watch's one notice per outage (ADR-049 C13): the service
    /// is still down after its diagnosing task ended. `{service}`: the
    /// listed name; `{link}`: the task's or the dashboard's page.
    pub services_still_down: String,
    /// The line `intake latest` ends the chat session's turn with when it
    /// took a message and answered the operator itself (the session sends
    /// nothing more). Mirrors the issue pipeline's handled line.
    pub intake_handled: String,
    /// Runs on the run states (ADR-049 P3). Thread note when `nucleus work
    /// start` created the run (`{n}`, `{repo}`).
    pub run_started: String,
    /// What a run in planning waits for: a plan to approve (`{version}`,
    /// `{count}` items, `{mode}` the result mode). Follows `#{n}: `.
    pub wait_run_plan: String,
    /// What a run in building waits for (`{version}`).
    pub wait_run_building: String,
    /// The fixed question before a merge plan is approved through words
    /// (`{n}`, `{version}`, `{link}`), whatever the input kind.
    pub confirm_approve_merge_plan: String,
    /// The option of a change request after the approval (`{n}`).
    pub option_change_request: String,
    /// Thread note: the lead's plan was refused and the lead is asked again
    /// (`{reason}`, `{count}`, `{max}`).
    pub run_plan_refused: String,
    /// Thread note: refused again, no retry left; the run is blocked
    /// (`{reason}`).
    pub run_plan_refused_stopped: String,
    /// Thread note: the operator approved (`{version}`, `{via}`, `{mode}`,
    /// `{count}`).
    pub run_plan_approved: String,
    /// Thread note: code approved under the auto-start rule (`{version}`).
    pub run_plan_approved_by_code: String,
    /// Thread note: a change request withdrew the approved plan
    /// (`{version}`).
    pub run_change_requested: String,
    /// The answer when a change request cannot apply because an item
    /// started (`{n}`).
    pub run_change_refused: String,
    /// Thread note for the lead when the operator retried a run blocked in
    /// planning (the lead's next turn reads it).
    pub run_retried_planning: String,
}

impl Default for WorkTexts {
    fn default() -> Self {
        Self {
            pr_opened: "📬 Draft PR #{pr_number} opened · tests {tests}\n{pr_url}".into(),
            comment_posted: "💬 PR link posted on the issue".into(),
            comment_skipped: "💬 The event's source has no reply channel, so no PR link was posted. Item #{n} waits for the review.".into(),
            pr_reopened: "▶️ Item #{n}: the pull request was reopened; it waits for the review again: {pr_url}".into(),
            pr_merged: "✅ Item #{n}: the pull request was merged: {pr_url}".into(),
            pr_not_merged: "⏹ Item #{n}: the pull request was closed without a merge: {pr_url}".into(),
            item_failed: "⚠️ Item #{n} — {title} failed during {failed_in}: {error}\nRetry from the \
                          dashboard (Work page) or with `nucleus work retry {n}`."
                .into(),
            item_cancelled: "⏹ Item #{n} — {title} cancelled.".into(),
            item_closed: "Item #{n} — {title} is closed: {error}".into(),
            item_stale: "⛔ Item #{n} — {title} stopped: {error}. Nothing more is done for it. To work \
                         on the issue as it is now, remove the `{label}` label and add it again; that \
                         starts a new item."
                .into(),
            item_blocked: "🛑 Item #{n} — {title} is blocked: {error}. Nothing was published. Fix the \
                           cause, then retry with `nucleus work retry {n}` or on the dashboard, or \
                           cancel the item."
                .into(),
            item_held: "🔍 Item #{n} — {title} is held (hold {code}): the issue text has content that \
                        GitHub's page does not show ({kinds}). No agent runs until you decide.\n{findings}\nRead \
                        every finding in full on the dashboard (Work page) or with `nucleus work show {n} \
                        --hidden`. Then tell me to release the item (the agent reads the content as data) or to cancel \
                        it. I ask you to confirm a release before it runs."
                .into(),
            item_released: "▶️ Item #{n} released via {via} (hold {code}); it continues in the {stage} state. The \
                            hidden content reaches the agent as data, marked as released by you."
                .into(),
            not_in_planning: "Item #{n} is in the {stage} state, not in planning: no agent reads \
                                messages and no plan waits for approval."
                .into(),
            message_saved: "Your message is saved in the item's thread.".into(),
            no_plan: "Item #{n} has no plan to approve yet.".into(),
            lead_busy: "The lead is still answering in item #{n}; approve after its reply \
                              arrives, so you approve the plan you read."
                .into(),
            unknown_item: "There is no open item #{n}.".into(),
            wait_reply: "in planning, the lead is waiting for your reply".into(),
            wait_busy: "in planning, the lead is writing a reply".into(),
            wait_busy_plan: "in planning, plan v{version} is proposed and the lead is writing a reply".into(),
            wait_hold: "held for hidden content ({count} findings)".into(),
            wait_stage: "in the {stage} state, nothing is waiting for you".into(),
            option_approve_plan: "approve plan v{version}: the builders start from that plan".into(),
            option_release: "release it: the agent continues and reads the hidden content as data. Read the \
                             findings first on the dashboard or with `nucleus work show {n} --hidden`."
                .into(),
            option_cancel: "cancel it: the item stops and nothing more is done for it".into(),
            option_discuss: "write what should change: the lead reads it and answers".into(),
            options_header: "What each item is waiting for:".into(),
            options_item: "Item #{n}: {waits_for}. You can:".into(),
            options_footer: "Answer in your own words.".into(),
            options_none: "No item is waiting for a decision from you.".into(),
            unclear: "I did not understand which decision you mean.".into(),
            which_item: "Several items are waiting. Which item is your message about?".into(),
            decision_refused: "Item #{n} cannot take that decision now.".into(),
            confirm_approve_plan: "Approve plan v{version} of item #{n}? Answer yes or no. {link}".into(),
            confirm_release: "Release item #{n} (held for hidden content, {count} findings)? Answer yes or no. {link}".into(),
            confirm_cancel: "Cancel item #{n}? Answer yes or no. {link}".into(),
            declined: "Nothing was done for item #{n}.".into(),
            confirmation_expired: "My question about item #{n} expired after {minutes} minutes, so nothing was \
                                   done."
                .into(),
            chat_block_header: "[Issue pipeline: open items and the decisions the operator can take. Written by \
                                Nucleus code, not by the operator; it holds no issue text.]"
                .into(),
            chat_block_instruction: "If the operator's message asks for one of these decisions in any words \
                                     (approve, go ahead, release, cancel, ...), do not decide or answer it yourself: \
                                     run `./target/release/nucleus work interpret-latest` and follow its output. \
                                     When it prints HANDLED, do exactly what its output says (usually: end your turn \
                                     with only this line: {handled}). Otherwise answer normally."
                .into(),
            interrupted_messages: "Nucleus restarted before it could check these messages of yours for an issue \
                                   pipeline decision, so nothing was done for them: {messages}. If one of them was a \
                                   decision, send it again."
                .into(),
            also_received: "Also received: '{preview}' — send it again after answering the question above.".into(),
            pr_comment: "Draft pull request: {pr_url}".into(),
            reply_saved_not_in_planning: "Your message is saved in item #{n}'s thread. The item is in the {stage} \
                                            state, not in planning, so no agent reads it."
                .into(),
            notice_plan_ready: "📋 Run #{n} waits for you: {waiting}. Read it on the dashboard, then decide there or \
                                tell me here. {link}"
                .into(),
            notice_blocked: "🛑 Run #{n} stopped ({state}): {reason} {link}".into(),
            notice_finished: "✅ Run #{n} is done: {result}. {link}".into(),
            notice_reasons: Default::default(),
            notice_results: Default::default(),
            notice_waits: Default::default(),
            notice_withheld: "Run #{n} has an update on the dashboard. {link}".into(),
            group_messages_dropped: "Issue-pipeline items no longer use WhatsApp groups, so these messages of yours from \
                                     an item's group were not handled: {messages}. If one of them was a decision or a \
                                     message for the agent, send it again here, starting with the item's #n."
                .into(),
            intake_unclear: "I could not tell which of your agents should take this. Name the agent and say whether you want \
                             an answer, a task or a change to a repository."
                .into(),
            intake_no_engineer: "No engineer takes this repository; nothing was started.".into(),
            intake_no_owner: "No agent owns this service (services in the registry); nothing was started.".into(),
            intake_no_agent: "No agent has that name; nothing was started.".into(),
            intake_started_run: "Run #{n} started for {profile}. Its plan waits for your approval. {link}".into(),
            intake_started_task: "Task {task} started for {profile}. {link}".into(),
            intake_retry: "I could not read that just now; nothing was started. Please say it again.".into(),
            intake_alert_not_allowed: "This alert came from a caller that may not start work (only your terminal and Nucleus's own jobs may); it is recorded, nothing was started.".into(),
            intake_kind_not_allowed: "The service's owner does not take this kind of work (allowed in the registry); nothing was started.".into(),
            intake_failed: "Starting this work failed three times; it is given up. Check the profile and the repository, then give the work again.".into(),
            intake_pipeline_off: "The pipeline is off ([work] enabled = false): arrivals are stored and wait.".into(),
            intake_already: "This message was already taken; nothing new was started.".into(),
            intake_confirm: "Your voice note, as transcribed: \"{transcript}\". It reads as a {kind} for {profile}{repo}. Start it? Answer yes or no within 15 minutes.".into(),
            intake_forwarded: "A forwarded message is another person's text, so it does not start work. Write what you want done in your own words.".into(),
            intake_changed: "That voice note's stored text changed after the question; nothing was started. Send the request again.".into(),
            intake_declined: "Nothing was started.".into(),
            intake_handled: "[handled by intake]".into(),
            services_still_down: "⚠️ Service {service} is still down after its agent looked at it. {link}".into(),
            run_started: "🧭 #{n} started from the terminal on {repo}; the lead is preparing a plan.".into(),
            wait_run_plan: "plan v{version} is waiting for your approval ({count} item(s), result mode {mode})".into(),
            wait_run_building: "plan v{version} is approved; its items wait for the build step".into(),
            confirm_approve_merge_plan: "Approve plan v{version} of #{n} with result mode merge? Nucleus will merge the \
                                         joined branch into the main branch once the tests, the review and the secrets \
                                         check pass. Answer yes or no. {link}"
                .into(),
            option_change_request: "write what to change in #{n}: the approved plan goes back to the lead, and the new \
                                    version needs your approval"
                .into(),
            run_plan_refused: "The lead's plan was refused: {reason}. The lead was asked for a corrected plan ({count} of {max})."
                .into(),
            run_plan_refused_stopped: "The lead's plan was refused again: {reason}. The run is blocked: retry it to let the \
                                       lead try again, or cancel it."
                .into(),
            run_plan_approved: "✅ Plan v{version} approved via {via} (result mode {mode}, {count} item(s)). The items wait \
                                for the build step."
                .into(),
            run_plan_approved_by_code: "✅ Plan v{version} approved by Nucleus: one simple item with a draft pull request \
                                        and no risk criteria. The item waits for the build step."
                .into(),
            run_change_requested: "↩️ Change requested: plan v{version} was withdrawn. The lead plans again, and the new \
                                   version needs your approval."
                .into(),
            run_retried_planning: "The operator retried the run: propose a corrected plan that follows every rule of the \
                                   plan format."
                .into(),
            run_change_refused: "#{n}: an item of the approved plan has started, so the plan can no longer change; \
                                 cancel the run to stop it."
                .into(),
        }
    }
}

fn default_work_clones_dir() -> String {
    "~/nucleus-work".into()
}
fn default_work_label() -> String {
    "nucleus".into()
}
fn default_work_min_confidence() -> f64 {
    0.7
}
fn default_work_placement_wait_minutes() -> u32 {
    30
}
fn default_work_test_timeout_minutes() -> u32 {
    30
}
fn default_work_commit_author_name() -> String {
    "Nucleus issue pipeline".into()
}
fn default_work_commit_author_email() -> String {
    "nucleus-work@localhost".into()
}
fn default_work_import_max_files() -> usize {
    20_000
}
fn default_work_import_max_file_bytes() -> u64 {
    10 * 1024 * 1024
}
fn default_work_import_max_total_bytes() -> u64 {
    200 * 1024 * 1024
}
fn default_work_import_max_ignore_bytes() -> u64 {
    1024 * 1024
}
fn default_work_import_max_entries() -> usize {
    1_000_000
}

fn default_work_max_items_per_run() -> usize {
    8
}

fn default_work_max_parallel_items() -> usize {
    3
}

fn default_work_max_fix_rounds() -> u32 {
    2
}
fn default_work_scan_max_bytes() -> usize {
    16 * 1024 * 1024
}
fn default_work_issue_keyword() -> String {
    "Closes".into()
}
fn default_work_gh_bin() -> String {
    "gh".into()
}
fn default_work_poll_interval_secs() -> u64 {
    300
}
fn default_work_collaborator_cache_secs() -> u64 {
    3600
}
fn default_work_max_pages() -> u32 {
    10
}
fn default_work_remote_url() -> String {
    "https://github.com/{repo}.git".into()
}

impl Default for WorkConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            clones_dir: default_work_clones_dir(),
            label: default_work_label(),
            min_confidence: default_work_min_confidence(),
            test_timeout_minutes: default_work_test_timeout_minutes(),
            placement_wait_minutes: default_work_placement_wait_minutes(),
            commit_author_name: default_work_commit_author_name(),
            commit_author_email: default_work_commit_author_email(),
            import_max_files: default_work_import_max_files(),
            import_max_file_bytes: default_work_import_max_file_bytes(),
            import_max_total_bytes: default_work_import_max_total_bytes(),
            import_max_ignore_bytes: default_work_import_max_ignore_bytes(),
            import_max_entries: default_work_import_max_entries(),
            scan_max_bytes: default_work_scan_max_bytes(),
            hidden_content_hold: true,
            max_items_per_run: default_work_max_items_per_run(),
            max_parallel_items: default_work_max_parallel_items(),
            max_fix_rounds: default_work_max_fix_rounds(),
            repos: vec![],
            github: WorkGithubConfig::default(),
            texts: WorkTexts::default(),
        }
    }
}

impl Default for WorkGithubConfig {
    fn default() -> Self {
        Self {
            gh_bin: default_work_gh_bin(),
            poll_interval_secs: default_work_poll_interval_secs(),
            collaborator_cache_secs: default_work_collaborator_cache_secs(),
            max_pages: default_work_max_pages(),
            remote_url: default_work_remote_url(),
        }
    }
}

impl WorkConfig {
    /// Why no repository of this instance is merged by code: one or more
    /// repositories allow unsandboxed commands (review S-09), whose commands
    /// could write any run's gate rows. `None` when none does.
    pub fn merge_blocked_by_unsandboxed(&self) -> Option<String> {
        let open: Vec<&str> = self.repos.iter().filter(|r| r.allow_unsandboxed_commands).map(|r| r.repo.as_str()).collect();
        (!open.is_empty()).then(|| {
            format!(
                "allow_unsandboxed_commands is set for {}: while any repository of this instance may run unsandboxed commands, \
                 no repository is merged by code",
                open.join(", ")
            )
        })
    }

    /// The `live_paths` of every repository, as paths.
    pub fn live_paths(&self) -> Vec<PathBuf> {
        self.repos.iter().flat_map(|r| r.live_paths.iter().map(|p| expand_home(p))).collect()
    }

    /// `sandbox_read_paths` entries that would expose a protected path are
    /// refused (package "sandboxed commands").
    pub fn validate_sandbox(&self, workspace_root: &Path, home: &Path) -> Result<()> {
        let forbidden = crate::sandbox::command::forbidden_paths(workspace_root, &self.clones_dir_path(), home);
        for r in &self.repos {
            for p in &r.sandbox_read_paths {
                if let Some(why) = crate::sandbox::command::read_path_refusal(&expand_home(p), &forbidden, home) {
                    bail!("[[work.repos]] {}: sandbox_read_paths: {why}", r.repo);
                }
            }
        }
        Ok(())
    }

    /// Settings that are refused at load.
    pub fn validate(&self) -> Result<()> {
        for r in &self.repos {
            // A merge by code needs the repository's installation inputs
            // listed (review P10-04).
            if r.allow_merge && r.install_paths.is_empty() {
                bail!("[[work.repos]] {}: allow_merge needs install_paths listing every file the installation reads", r.repo);
            }
            if r.allow_merge && r.migration_paths.is_none() {
                bail!(
                    "[[work.repos]] {}: allow_merge needs migration_paths set explicitly: the folders that hold the repository's \
                     migrations, or [] to state that it has none",
                    r.repo
                );
            }
            for p in &r.live_paths {
                if !(p.starts_with('/') || p.starts_with("~/")) {
                    bail!("[[work.repos]] {}: live_paths: {p:?} is not an absolute path or ~/…", r.repo);
                }
            }
            for name in &r.env_pass {
                if let Some(why) = env_pass_refusal(name) {
                    bail!("[[work.repos]] {}: env_pass: {why}", r.repo);
                }
            }
            // ADR-049 P8: the placement requirements must parse.
            if let Err(e) = crate::node::placement::Requirements::parse(&r.requires.join(",")) {
                bail!("[[work.repos]] {}: requires: {e:#}", r.repo);
            }
        }
        Ok(())
    }

    /// The configured repo `owner/name`, compared case-insensitively.
    pub fn repo(&self, name: &str) -> Option<&WorkRepo> {
        self.repos.iter().find(|r| r.repo.eq_ignore_ascii_case(name.trim()))
    }

    /// `clones_dir` with `~/` expanded.
    pub fn clones_dir_path(&self) -> PathBuf {
        expand_home(&self.clones_dir)
    }
}

fn default_reminder_channels() -> Vec<String> {
    vec!["discord-home".to_string()]
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalHookScope {
    #[default]
    Standard,
    PushAndSharedMail,
}

impl ApprovalHookScope {
    pub fn is_standard(&self) -> bool {
        *self == Self::Standard
    }
}

/// "Ask me first" approvals (ADR-040). The `PreToolUse` hook holds the
/// actions in ADR-040 §1 until the operator answers. `enabled = false` lets
/// every tool call pass the hook (ADR-003's two levels only).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ApprovalsConfig {
    pub enabled: bool,
    pub hook_scope: ApprovalHookScope,
    /// Addresses representing a distribution list or shared mailbox.
    pub shared_mail_addresses: Vec<String>,
    /// An approval allows the exact action once, within this many minutes.
    pub grant_minutes: u32,
    /// A request from background work (bots, reminder fires, tasks,
    /// pipeline steps) is closed after this many minutes without an answer.
    pub background_expiry_minutes: u32,
    /// A request from an interactive session also goes to WhatsApp after
    /// this many minutes without an answer in the session's chat.
    pub chat_whatsapp_after_minutes: u32,
    /// A mail move or delete touching at least this many messages in one
    /// tool call needs an approval.
    pub bulk_mail_threshold: usize,
    /// Origins (`https://host`) whose form submissions need an approval: the
    /// sites the operator's form automations use. They name the operator's
    /// services, so they are set in the untracked `nucleus.toml` only.
    pub form_sites: Vec<String>,
    /// Extra addresses that count as the operator for calendar invites, on
    /// top of `NUCLEUS_PERSONAL_EMAIL` and `NUCLEUS_GMAIL_ACCOUNT`.
    /// Addresses belong in `.env`: this list is filled from
    /// `NUCLEUS_OPERATOR_EMAILS` (comma-separated) at load.
    #[serde(skip)]
    pub operator_emails: Vec<String>,
    /// Where these values came from: the workspace, or the operator's seal
    /// (`nucleus approvals seal`, `crate::approvals::seal`).
    #[serde(skip)]
    pub seal: crate::approvals::seal::SealState,
    pub dashboard: ApprovalsDashboardConfig,
    pub texts: ApprovalTexts,
}

impl Default for ApprovalsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            hook_scope: ApprovalHookScope::Standard,
            shared_mail_addresses: Vec::new(),
            grant_minutes: 10,
            background_expiry_minutes: 30,
            chat_whatsapp_after_minutes: 10,
            bulk_mail_threshold: 10,
            form_sites: Vec::new(),
            operator_emails: Vec::new(),
            seal: crate::approvals::seal::SealState::Unsealed,
            dashboard: ApprovalsDashboardConfig::default(),
            texts: ApprovalTexts::default(),
        }
    }
}

/// Access required for private dashboard reads.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DashboardReads {
    #[default]
    Open,
    Device,
}

/// The operator confirmation of ADR-040 §6 on the dashboard routes that
/// approve, accept or unlock.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ApprovalsDashboardConfig {
    pub reads: DashboardReads,
    /// The methods the operator may confirm with: `totp`, `passkey`, both
    /// (`totp,passkey`), or `none`. A method that is not set up (no TOTP
    /// secret, no registered passkey, no valid relying party) does not
    /// count; with none left every covered route is refused: the
    /// confirmation fails closed.
    pub confirmation: String,
    /// One confirmation unlocks that browser for this many minutes.
    pub unlock_minutes: u32,
    /// The TOTP secret, written by `nucleus approvals totp-setup` (mode
    /// 0600). Outside the workspace by default; `~/` is expanded.
    pub totp_secret_file: String,
    /// Mark the unlock cookie `Secure` (set it when the dashboard is served
    /// over HTTPS).
    pub secure_cookie: bool,
    /// The registered passkeys (WebAuthn public keys and counters) and the
    /// open enrollment, mode 0600, outside the workspace; `~/` is expanded.
    pub passkey_file: String,
    /// The page origin the browser reports for the dashboard
    /// (`https://host[:port]`). Empty: taken from `NUCLEUS_PUBLIC_URL`.
    pub passkey_origin: String,
    /// The WebAuthn relying-party id (the origin's host or a parent domain
    /// of it). Empty: the origin's host.
    pub passkey_rp_id: String,
    /// The dashboard's READ level (ruled 2026-11-20): a device that
    /// completed an unlock reads the private and operational routes for
    /// this many days (`approvals::device`); acting still needs the short
    /// unlock.
    pub device_days: u32,
}

impl Default for ApprovalsDashboardConfig {
    fn default() -> Self {
        Self {
            reads: DashboardReads::Open,
            confirmation: "none".into(),
            unlock_minutes: 15,
            totp_secret_file: "~/.config/nucleus/operator-totp".into(),
            secure_cookie: false,
            passkey_file: crate::approvals::passkey::DEFAULT_FILE.into(),
            passkey_origin: String::new(),
            passkey_rp_id: String::new(),
            device_days: 30,
        }
    }
}

/// Code-owned approval texts (`[approvals.texts]`). WhatsApp texts carry
/// only code-built fields: the request number, the agent's registry name,
/// a code-written description of the action kind and counts, and the
/// dashboard link. Never a recipient, a subject, a body or a command.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ApprovalTexts {
    /// A new request (`{n}`, `{agent}`, `{what}`, `{minutes}`, `{link}`).
    pub notice_background: String,
    /// A chat request that waited `{minutes}` minutes in its session.
    pub notice_chat_waiting: String,
    /// The interpreter's list line (`{n}`, `{agent}`, `{what}`).
    pub pending_line: String,
    /// Confirmation questions (`{n}`, `{agent}`, `{what}`, `{link}`).
    pub confirm_allow: String,
    pub confirm_deny: String,
    /// Results of a decision (`{n}`, `{minutes}`).
    pub allowed: String,
    pub denied: String,
    /// The request is not open any more (`{n}`).
    pub not_open: String,
    /// The operator answered no to a confirmation question (`{n}`).
    pub declined: String,
    /// The option lines for the list of open requests (`{n}`).
    pub option_allow: String,
    pub option_deny: String,
    /// A confirmation question about request `{n}` expired.
    pub confirmation_expired: String,
    /// Header of the open requests in an option list.
    pub options_header: String,
    /// Header of the open requests in the DM chat session's decision block;
    /// the request lines follow.
    pub chat_block_header: String,
    /// The chat session's instruction for approval answers (`{handled}`).
    pub chat_block_instruction: String,
    /// A new request that only the dashboard or the terminal may allow (an
    /// engineer's publication, ADR-042 §3.4): `{n}`, `{agent}`, `{what}`,
    /// `{minutes}`, `{link}`.
    pub notice_dashboard_only: String,
    /// The answer to a WhatsApp "allow" of such a request (`{n}`, `{link}`).
    pub dashboard_only: String,
}

impl Default for ApprovalTexts {
    fn default() -> Self {
        Self {
            notice_background: "🔐 Approval #{n}: {agent} wants to {what}. Answer \"allow #{n}\" or \"deny #{n}\" here \
                                within {minutes} minutes. {link}"
                .into(),
            notice_chat_waiting: "🔐 Approval #{n}: {agent} has waited {minutes} minutes in its session to {what}. \
                                  Answer \"allow #{n}\" or \"deny #{n}\" here or in the session. {link}"
                .into(),
            pending_line: "approval request #{n}: {agent} wants to {what}. Allowed decisions: allow, deny.".into(),
            confirm_allow: "Allow request #{n} ({agent} wants to {what}) once? Answer yes or no. {link}".into(),
            confirm_deny: "Deny request #{n} ({agent} wants to {what})? Answer yes or no. {link}".into(),
            allowed: "✅ Request #{n} allowed: the session may run that exact action once within {minutes} minutes."
                .into(),
            denied: "⛔ Request #{n} denied: the session was told not to run it.".into(),
            not_open: "Request #{n} is not waiting for an answer (answered, expired or ended); nothing was done."
                .into(),
            declined: "Nothing was done; request #{n} still waits for your answer.".into(),
            option_allow: "allow #{n}: let the session run it once".into(),
            option_deny: "deny #{n}: refuse it".into(),
            confirmation_expired: "The question about request #{n} expired; nothing was done.".into(),
            options_header: "Approval requests waiting for your answer:".into(),
            chat_block_header: "[Approval requests (ADR-040): actions sessions are holding until the operator \
                                answers. Written by Nucleus code, not by the operator.]"
                .into(),
            chat_block_instruction: "If the operator's message allows or denies one of these requests in any words \
                                     (allow, deny, ok send it, don't push, ...), do not decide or answer it yourself: \
                                     run `./target/release/nucleus work interpret-latest` and follow its output. \
                                     When it says the message was handled, end your turn with exactly: {handled}"
                .into(),
            notice_dashboard_only: "🔐 Approval #{n}: {agent} wants to {what}. Allow it on the dashboard, where the \
                                    repository, its visibility and the full diff are shown, within {minutes} minutes \
                                    (\"deny #{n}\" works here too). {link}"
                .into(),
            dashboard_only: "Request #{n} publishes to a repository, so it can be allowed only on the dashboard (or in \
                             the terminal), where the repository, its visibility and the full diff are shown; nothing \
                             was done. {link}"
                .into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PortsConfig {
    pub nucleus_dashboard: u16,
}

/// Multi-machine nodes (ADR-047 stage 2). Off by default: with `enabled =
/// false` no task is placed, every task runs on this machine as before, and
/// `nucleus node serve` refuses to start. Machine names, tailnet addresses
/// and keys identify the operator's setup, so they live only in the
/// untracked `nucleus.toml`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NodesConfig {
    /// The switch. Off: single-machine behaviour, unchanged.
    #[serde(default)]
    pub enabled: bool,
    /// This machine's node name (what tasks record as `host`, what a pin
    /// names, and the caller name its signed requests carry).
    #[serde(default = "default_node_name")]
    pub name: String,
    /// Where `nucleus node serve` listens: `<tailnet address>:<port>`. Only
    /// a Tailscale address is accepted (100.64.0.0/10 or fd7a:115c:a1e0::/48).
    #[serde(default)]
    pub bind: Option<String>,
    /// Worker sessions this machine runs at once (daemon sessions, or local
    /// tasks when the control plane places on itself).
    #[serde(default = "default_node_max_sessions")]
    pub max_sessions: u32,
    /// Directories a remote task's working directory must be inside, for
    /// session work that is not an item's clone. Empty: a remote task runs
    /// in this node's workspace root only (or in a prepared clone).
    #[serde(default)]
    pub workdir_roots: Vec<String>,
    /// Directories that hold the item clones this node makes (ADR-049
    /// §3.2): the first one is used. Separate from `workdir_roots`; neither
    /// may contain the other, the workspace root or `clone_records_dir`.
    /// A session runs in a clone only at exactly a prepared clone's folder.
    /// Empty: this node keeps no clones.
    #[serde(default)]
    pub clone_roots: Vec<String>,
    /// Where the daemon keeps its clone records (the markers delete trusts):
    /// outside every root and outside the workspace, created with owner-only
    /// access. Unset: this node keeps no clones.
    #[serde(default)]
    pub clone_records_dir: Option<String>,
    /// Executables probed on PATH for the capability report. A missing one
    /// is absent from the report.
    #[serde(default = "default_node_toolchains")]
    pub toolchains: Vec<String>,
    /// Repositories this node holds; reported only when the path exists.
    #[serde(default)]
    pub repos: Vec<NodeRepo>,
    /// Logins this node has (names only, declared by the operator).
    #[serde(default)]
    pub logins: Vec<String>,
    /// Mac-only apps (`Mail`, …); reported only on macOS when
    /// `/Applications/<name>.app` or `/System/Applications/<name>.app` exists.
    #[serde(default)]
    pub mac_apps: Vec<String>,
    /// How the daemon and the client look up a tailnet peer: `localapi`
    /// (tailscaled's LocalAPI socket) or `cli` (`tailscale whois --json`).
    #[serde(default = "default_node_identity")]
    pub identity: String,
    #[serde(default = "default_tailscale_socket")]
    pub tailscale_socket: String,
    #[serde(default = "default_tailscale_bin")]
    pub tailscale_bin: String,
    /// The private Ed25519 key (PKCS#8) this machine signs node requests
    /// with. Only the signer broker (`nucleus node signer`, running as its
    /// own OS user) reads it; `nucleus node keygen`, run as that user, writes
    /// it with mode 0600.
    #[serde(default = "default_node_key_file")]
    pub key_file: String,
    /// The signer broker's Unix socket. The control plane never reads the
    /// key itself: every node request is signed by the broker, which checks
    /// who asks (ADR-047 implementation notes, "Signing"). Unset: no node
    /// can be called, and tasks stay on this machine.
    #[serde(default)]
    pub signer_socket: Option<String>,
    /// Broker side: the uid of the workspace user whose processes may ask
    /// for signatures. The broker refuses to run as this uid.
    #[serde(default)]
    pub signer_client_uid: Option<u32>,
    /// Broker side: the control plane's tasks.db, opened read-only, from
    /// which the broker checks that a request comes from the task's own
    /// worker process.
    #[serde(default)]
    pub signer_tasks_db: Option<String>,
    /// The tmux session the daemon's worker windows live in. Only the daemon
    /// uses it: at start it adopts or ends every window there.
    #[serde(default = "default_node_tmux_session")]
    pub tmux_session: String,
    /// How long the daemon waits for in-flight requests when it stops,
    /// before it closes its sessions anyway. Keep it below the service
    /// manager's stop timeout.
    #[serde(default = "default_node_shutdown_grace")]
    pub shutdown_grace_secs: u64,
    /// Connections the daemon serves at once; more wait.
    #[serde(default = "default_node_max_connections")]
    pub max_connections: usize,
    /// Development only: let the daemon start although its binary or its
    /// configuration can be changed by the user it runs as. Reported as a
    /// health problem.
    #[serde(default)]
    pub allow_writable_install: bool,
    /// A signed request older or newer than this is refused.
    #[serde(default = "default_node_clock_skew")]
    pub clock_skew_secs: u64,
    /// A daemon session that no caller polled for this long is closed.
    #[serde(default = "default_node_orphan_mins")]
    pub orphan_after_mins: u64,
    /// Who may call this machine's daemon.
    #[serde(default)]
    pub callers: Vec<NodeCaller>,
    /// The nodes this machine places tasks on (the control plane's list).
    #[serde(default)]
    pub peers: Vec<NodePeer>,
    /// This instance is a test instance (`[instance] test`, ADR-049 §6
    /// step 2), copied here by [`Settings::load`]. A test instance works
    /// only with test peers, and a live instance only with live peers, in
    /// both directions (`crate::node`).
    #[serde(skip)]
    pub test_instance: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct NodeRepo {
    pub name: String,
    pub path: String,
}

/// A caller the daemon accepts: both its tailnet identity and its key must
/// match. The identity is what the coordination server assigns: the full
/// MagicDNS name, and a login or a tag (at least one), optionally the
/// stable node id. A self-reported short host name never counts.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NodeCaller {
    /// The caller's node name (the `name` in its own `[nodes]`).
    pub name: String,
    /// Its full MagicDNS name (`host.tailnet.ts.net`).
    pub tailscale_node: String,
    /// `Node.StableID` the peer must have.
    #[serde(default)]
    pub tailscale_stable_id: Option<String>,
    /// The Tailscale login the peer must belong to (an untagged node).
    #[serde(default)]
    pub tailscale_login: Option<String>,
    /// A tag the peer must carry (a tagged node).
    #[serde(default)]
    pub tailscale_tag: Option<String>,
    /// Base64 Ed25519 public key (`nucleus node keygen` prints it).
    pub public_key: String,
}

impl NodeCaller {
    pub fn expected(&self) -> crate::node::identity::Expected<'_> {
        crate::node::identity::Expected {
            node: &self.tailscale_node,
            stable_id: self.tailscale_stable_id.as_deref(),
            login: self.tailscale_login.as_deref(),
            tag: self.tailscale_tag.as_deref(),
        }
    }
}

/// A node this machine sends work to.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NodePeer {
    pub name: String,
    /// `http://<tailnet address>:<port>`.
    pub url: String,
    /// The full MagicDNS name the URL's address must belong to; the client
    /// checks it (with the login or tag below) before every call.
    pub tailscale_node: String,
    #[serde(default)]
    pub tailscale_stable_id: Option<String>,
    #[serde(default)]
    pub tailscale_login: Option<String>,
    #[serde(default)]
    pub tailscale_tag: Option<String>,
    /// ADR-049 S7 (ruling D-S7.1): this node's dashboard address, which a
    /// worker's dashboard names and links to while this node is primary.
    #[serde(default)]
    pub dashboard_url: Option<String>,
}

impl NodePeer {
    pub fn expected(&self) -> crate::node::identity::Expected<'_> {
        crate::node::identity::Expected {
            node: &self.tailscale_node,
            stable_id: self.tailscale_stable_id.as_deref(),
            login: self.tailscale_login.as_deref(),
            tag: self.tailscale_tag.as_deref(),
        }
    }
}

/// A configured tailnet identity must name the full MagicDNS name and a
/// login or a tag (review M3: a short name is self-reported).
fn check_identity(what: &str, name: &str, want: &crate::node::identity::Expected<'_>) -> Result<()> {
    if !crate::node::identity::is_full_node_name(want.node) {
        bail!("{what} {name}: tailscale_node {:?} must be the full MagicDNS name (host.tailnet.ts.net)", want.node);
    }
    if want.login.is_none() && want.tag.is_none() {
        bail!("{what} {name}: set tailscale_login (an owned node) or tailscale_tag (a tagged node)");
    }
    Ok(())
}

fn default_node_name() -> String {
    "local".into()
}
fn default_node_max_sessions() -> u32 {
    4
}
fn default_node_toolchains() -> Vec<String> {
    ["cargo", "rustc", "node", "npm", "python3", "go", "git", "gh", "tmux", "claude"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}
fn default_node_identity() -> String {
    "localapi".into()
}
fn default_tailscale_socket() -> String {
    if cfg!(target_os = "macos") {
        "/var/run/tailscaled.socket".into()
    } else {
        "/var/run/tailscale/tailscaled.sock".into()
    }
}
fn default_tailscale_bin() -> String {
    "tailscale".into()
}
fn default_node_key_file() -> String {
    "~/.config/nucleus/node-key.pk8".into()
}
fn default_node_clock_skew() -> u64 {
    60
}
fn default_node_orphan_mins() -> u64 {
    15
}
fn default_node_tmux_session() -> String {
    "nucleus-node".into()
}
fn default_node_shutdown_grace() -> u64 {
    10
}
fn default_node_max_connections() -> usize {
    32
}

impl Default for NodesConfig {
    fn default() -> Self {
        toml::from_str("").expect("every [nodes] field has a default")
    }
}

impl NodesConfig {
    pub fn peer(&self, name: &str) -> Option<&NodePeer> {
        self.peers.iter().find(|p| p.name == name)
    }

    pub fn key_path(&self) -> PathBuf {
        expand_home(&self.key_file)
    }

    pub fn workdir_root_paths(&self) -> Vec<PathBuf> {
        self.workdir_roots.iter().map(|r| expand_home(r)).collect()
    }

    pub fn clone_root_paths(&self) -> Vec<PathBuf> {
        self.clone_roots.iter().map(|r| expand_home(r)).collect()
    }

    pub fn clone_records_path(&self) -> Option<PathBuf> {
        self.clone_records_dir.as_deref().map(expand_home)
    }

    /// Every caller and peer names a full MagicDNS name and a login or tag.
    pub fn check_identities(&self) -> Result<()> {
        for c in &self.callers {
            check_identity("[[nodes.callers]]", &c.name, &c.expected())?;
        }
        for p in &self.peers {
            check_identity("[[nodes.peers]]", &p.name, &p.expected())?;
        }
        Ok(())
    }
}

/// ADR-047 §5: the vault on every node, kept in sync by Syncthing. Nucleus
/// never installs or configures Syncthing; it reads its REST API (the sync
/// gate), resolves conflict copies on the primary, writes the `.stignore`
/// block for credential notes and keeps the primary's git history of the
/// vault. Effective only when both this `enabled` and `[nodes] enabled` are
/// true ([`VaultSyncConfig::active`]).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VaultSyncConfig {
    #[serde(default)]
    pub enabled: bool,
    /// This machine is the primary: it resolves conflicts and keeps the
    /// vault's git history. Exactly one machine of the sync is.
    #[serde(default)]
    pub primary: bool,
    /// Syncthing's REST API on this machine. Only a loopback address is
    /// accepted; the API key is `NUCLEUS_SYNCTHING_API_KEY` in `.env`.
    #[serde(default = "default_syncthing_url")]
    pub syncthing_url: String,
    /// The Syncthing folder ID of the vault.
    #[serde(default)]
    pub folder_id: String,
    /// The other machines of the sync, in hierarchy order. The one marked
    /// `primary` is tried first (on every machine but the primary), then
    /// the others in the order listed.
    #[serde(default)]
    pub peers: Vec<VaultSyncPeer>,
    /// Sync gate: how long to wait for any peer to be reachable before
    /// working from the local copy.
    #[serde(default = "default_vs_reach_timeout")]
    pub reach_timeout_secs: u64,
    /// Sync gate: how long a reachable peer may take to bring the folder to
    /// idle and 100% before the node works from its local copy anyway.
    #[serde(default = "default_vs_sync_timeout")]
    pub sync_timeout_secs: u64,
    /// How often the gate and the monitor ask Syncthing.
    #[serde(default = "default_vs_poll")]
    pub poll_secs: u64,
    /// A vault read during the gate waits this long for it, then fails.
    #[serde(default = "default_vs_read_wait")]
    pub read_wait_secs: u64,
    /// A sync state not refreshed for this long (the monitor stopped) is
    /// reported as unknown.
    #[serde(default = "default_vs_state_stale")]
    pub state_stale_secs: u64,
    /// Primary: how often the monitor runs the conflict resolver.
    #[serde(default = "default_vs_resolve_every")]
    pub resolve_every_secs: u64,
    /// Primary: keep the vault's git history.
    #[serde(default = "default_true_bool")]
    pub history: bool,
    /// Primary: when the history is committed (5-field cron in
    /// `NUCLEUS_TZ`). Default hourly.
    #[serde(default = "default_vs_history_cron")]
    pub history_cron: String,
    /// Primary: the history's git directory, relative to the workspace
    /// root (outside the vault, so nothing of it syncs).
    #[serde(default = "default_vs_history_dir")]
    pub history_git_dir: String,
    /// The git executable for the history, pinned by SHA-256 per run.
    #[serde(default = "default_vs_git_bin")]
    pub git_bin: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct VaultSyncPeer {
    pub name: String,
    /// The peer's Syncthing device ID.
    pub device_id: String,
    /// The peer is the primary.
    #[serde(default)]
    pub primary: bool,
}

fn default_syncthing_url() -> String {
    "http://127.0.0.1:8384".into()
}
fn default_vs_reach_timeout() -> u64 {
    120
}
fn default_vs_sync_timeout() -> u64 {
    900
}
fn default_vs_poll() -> u64 {
    5
}
fn default_vs_read_wait() -> u64 {
    30
}
fn default_vs_state_stale() -> u64 {
    300
}
fn default_vs_resolve_every() -> u64 {
    60
}
fn default_vs_history_cron() -> String {
    "0 * * * *".into()
}
fn default_vs_history_dir() -> String {
    "memory/vault_history.git".into()
}
fn default_vs_git_bin() -> String {
    "git".into()
}

impl Default for VaultSyncConfig {
    fn default() -> Self {
        toml::from_str("").expect("every [vault_sync] field has a default")
    }
}

impl VaultSyncConfig {
    /// On only with `[nodes] enabled` too.
    pub fn active(&self, nodes: &NodesConfig) -> bool {
        self.enabled && nodes.enabled
    }

    /// The peers in the order the sync gate tries them: the primary first,
    /// then the others as listed.
    pub fn gate_order(&self) -> Vec<&VaultSyncPeer> {
        let mut out: Vec<&VaultSyncPeer> = self.peers.iter().filter(|p| p.primary).collect();
        out.extend(self.peers.iter().filter(|p| !p.primary));
        out
    }

    /// The configuration the sync code needs to run.
    pub fn validate(&self) -> Result<()> {
        if self.folder_id.trim().is_empty() {
            bail!("[vault_sync] folder_id is empty: name the vault's Syncthing folder ID");
        }
        if self.peers.is_empty() {
            bail!("[[vault_sync.peers]] is empty: the sync gate has no peer to sync with");
        }
        let primaries = self.peers.iter().filter(|p| p.primary).count();
        match (self.primary, primaries) {
            (true, 0) | (false, 1) => {}
            (true, _) => bail!("[vault_sync] primary is true here, so no [[vault_sync.peers]] entry may be primary"),
            (false, 0) => bail!("exactly one [[vault_sync.peers]] entry must be primary = true (the gate tries it first)"),
            (false, _) => bail!("only one [[vault_sync.peers]] entry may be primary = true"),
        }
        let mut seen = std::collections::HashSet::new();
        for p in &self.peers {
            if p.device_id.trim().is_empty() {
                bail!("[[vault_sync.peers]] {}: device_id is empty", p.name);
            }
            if !seen.insert(p.device_id.trim().to_uppercase()) {
                bail!("[[vault_sync.peers]] {}: device_id is listed twice", p.name);
            }
        }
        if self.poll_secs == 0 {
            bail!("[vault_sync] poll_secs must be at least 1");
        }
        Ok(())
    }
}

/// `[install]` (ADR-049 C1): the settings of `generations install` that
/// the window supervisor and a rollback never read. They are a table of
/// their own, outside `[generations]`, because a build of an older
/// supervisor protocol refuses an unknown key in `[generations]` (and in
/// the `settings.json` it reads), while every build ignores an unknown
/// table. A rollback to such a build therefore leaves a `nucleus.toml` it
/// accepts (fix round H4).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InstallConfig {
    /// Longest wait, after the writer jobs are stopped, for every other
    /// process of the installed binary to end (the recorded task workers
    /// excepted). When it passes, the install starts the jobs again,
    /// changes nothing and names the processes that were still running; it
    /// never ends a process. Default `5m`.
    #[serde(default = "default_install_wait_timeout")]
    pub wait_timeout: String,
}

impl Default for InstallConfig {
    fn default() -> Self {
        Self { wait_timeout: default_install_wait_timeout() }
    }
}

impl InstallConfig {
    pub fn wait(&self) -> Result<std::time::Duration> {
        parse_duration(&self.wait_timeout).context("[install] wait_timeout")
    }
}

fn default_install_wait_timeout() -> String {
    "5m".to_string()
}

/// `[install]` of `<workspace_root>/nucleus.toml`, checked; a missing file
/// or table means the defaults.
pub fn load_install(workspace_root: &Path) -> Result<InstallConfig> {
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        install: InstallConfig,
    }
    let path = workspace_root.join("nucleus.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let partial: Partial = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    partial.install.wait()?;
    Ok(partial.install)
}

/// `[swarm]` (ADR-049 package S2): the reporter and the permit of the
/// takeover half. With `enabled = false` (the default) nothing of it runs or
/// refuses anything, and every node acts as primary, as before.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SwarmConfig {
    /// The operator shares the Claude transcript directory between nodes.
    #[serde(default)]
    pub transcripts_shared: bool,
    /// Absolute path to the Node.js executable used by this instance's bot.
    #[serde(default)]
    pub whatsapp_node_bin: Option<String>,
    #[serde(default = "d_swarm_notice_after")]
    pub decider_outage_clear_hold: String,
    #[serde(default = "d_swarm_notice_after")]
    pub return_notice_after: String,
    /// A return that waits for no decision of the operator (the code's own
    /// retries, the other node) sends its one notice only after this long.
    #[serde(default = "d_swarm_return_stall_notice_after")]
    pub return_stall_notice_after: String,
    /// M1 (review after the acceptance): a window supervisor that cannot
    /// run is a needs-you line; it becomes a notice when an install refused
    /// because of it, or after it has stood this long.
    #[serde(default = "d_swarm_supervisor_notice_after")]
    pub supervisor_notice_after: String,
    #[serde(default = "d_swarm_notice_after")]
    pub first_down_notice_after: String,
    #[serde(default = "d_swarm_outage_notice_after")]
    pub first_copy_notice_after: String,
    #[serde(default)]
    pub texts: crate::swarm::notices::Texts,
    #[serde(default = "d_swarm_tailnet_status_timeout")]
    pub tailnet_status_timeout: String,
    #[serde(default)]
    pub enabled: bool,
    /// How often the reporter reports.
    #[serde(default = "d_swarm_report_every")]
    pub report_every: String,
    /// Validity that must remain beyond an action's time limit for a permit.
    #[serde(default = "d_swarm_send_margin")]
    pub send_margin: String,
    /// Time limit of one request to the decider, and of the internet probe.
    #[serde(default = "d_swarm_request_timeout")]
    pub request_timeout: String,
    /// The decider's public key (base64 Ed25519; not an identifier).
    #[serde(default)]
    pub decider_key: String,
    /// The reporter's key file (mode 0600, the workspace user's).
    #[serde(default = "d_swarm_key_file")]
    pub key_file: String,
    /// One more public address (`host:port`) the self-check connects to, as
    /// the internet half of "reaches the decider and one more public address"
    /// (decision D-S2.1).
    #[serde(default)]
    pub internet_probe: String,
    /// A primary's control ticks must have run within this.
    #[serde(default = "d_swarm_ticks_within")]
    pub ticks_within: String,
    /// A primary's WhatsApp connection must have been up within this.
    #[serde(default = "d_swarm_whatsapp_within")]
    pub whatsapp_within: String,
    /// Every node's own jobs (the generations supervisor) within this.
    #[serde(default = "d_swarm_jobs_within")]
    pub jobs_within: String,
    /// Free space the workspace's disk must have.
    #[serde(default = "d_swarm_disk_min_free_gb")]
    pub disk_min_free_gb: u64,
    /// `sqlite3_rsync` (package S5): its canonical path and SHA-256, checked
    /// immediately before every start, on both sides of a clone.
    #[serde(default)]
    pub rsync_bin: String,
    #[serde(default)]
    pub rsync_sha256: String,
    /// The clone sender's cycle.
    #[serde(default = "d_swarm_clone_every")]
    pub clone_every: String,
    /// The time limit of one database's transfer to one peer; the permit
    /// must cover it (a transfer that would outlast the permit is not
    /// started).
    #[serde(default = "d_swarm_clone_timeout")]
    pub clone_timeout: String,
    /// A clone to a peer that has failed continuously this long is one
    /// needs-you line and one notice (cleared by a confirmed clone).
    #[serde(default = "d_swarm_clone_failing_after")]
    pub clone_failing_after: String,
    /// The receiver's time limit for one database, from its start to the
    /// rename. Fix round H3: at most `clone_timeout - send_margin`, so a
    /// receive ends before the sender's permit for the transfer does
    /// (checked at load).
    #[serde(default = "d_swarm_receive_timeout")]
    pub receive_timeout: String,
    /// Package S4b: how long the record of a forwarded request (its id with
    /// its outcome, beside the command's effect) is kept.
    #[serde(default = "d_swarm_forward_keep")]
    pub forward_keep: String,
    /// Package S10: change records a returning node sends per second at
    /// most (the primary serves during a reconciliation).
    #[serde(default = "d_swarm_reconcile_rate")]
    pub reconcile_rate: u32,
    /// A primary refusal is retried only this many times before the record
    /// is put in its return's operator queue (S10 F2).
    #[serde(default = "d_swarm_reconcile_refusals")]
    pub reconcile_refusals: u32,
    /// Time limit for migrating one private reconciliation snapshot.
    #[serde(default = "d_swarm_base_migrate_timeout")]
    pub base_migrate_timeout: String,
    // S9: per-node device lifecycle and offline-message admission.
    #[serde(default = "d_swarm_whatsapp_backlog_max_age")]
    pub whatsapp_backlog_max_age: String,
    #[serde(default = "d_swarm_whatsapp_keepalive_every")]
    pub whatsapp_keepalive_every: String,
    #[serde(default = "d_swarm_whatsapp_keepalive_for")]
    pub whatsapp_keepalive_for: String,
    #[serde(default = "d_swarm_whatsapp_connect_timeout")]
    pub whatsapp_connect_timeout: String,
    #[serde(default = "d_swarm_whatsapp_link_timeout")]
    pub whatsapp_link_timeout: String,
    #[serde(default = "d_swarm_whatsapp_stop_timeout")]
    pub whatsapp_stop_timeout: String,
    /// Package S11: agent runs per return of a node at most; then every
    /// record left waits for the operator.
    #[serde(default = "d_swarm_reconcile_agent_runs")]
    pub reconcile_agent_runs: u32,
    /// Package S11: how often a returning node asks again about a record
    /// the primary holds for the agent or the operator.
    #[serde(default = "d_swarm_held_every")]
    pub held_every: String,
    /// Package S10: how long the files moved aside at the end of a return
    /// are kept (`memory/swarm/returned/`).
    #[serde(default = "d_swarm_keep_returned")]
    pub keep_returned: String,
    /// Package S7: how often a resident process (the Discord bot, the
    /// dashboard, the vault-sync resolver, the signer broker) reads this
    /// node's role from the stored answer; a role change takes effect in it
    /// within this time.
    #[serde(default = "d_swarm_role_watch_every")]
    pub role_watch_every: String,
    /// Package S7: the demotion's longest wait for the control jobs' running
    /// ticks and the local task workers (ruling D-S7.3).
    #[serde(default = "d_swarm_demote_wait")]
    pub demote_wait: String,
    /// Package S2b: during a decider outage the primary continues while
    /// every other node of the list promises to take no permit. False: the
    /// strict case only.
    #[serde(default = "d_true_swarm")]
    pub outage_path: bool,
    /// How long a promise this node makes lasts (L).
    #[serde(default = "d_swarm_promise_for")]
    pub promise_for: String,
    /// How often a node on the outage path asks its peers again.
    #[serde(default = "d_swarm_promise_every")]
    pub promise_every: String,
    /// Subtracted from each peer's promise end (clock-rate differences).
    #[serde(default = "d_swarm_promise_grace")]
    pub promise_grace: String,
    /// Time limit of the decider probe a node makes before it promises.
    #[serde(default = "d_swarm_promise_probe_timeout")]
    pub promise_probe_timeout: String,
    /// After this long on the outage path, the one message of the outage is
    /// due (D-S2b.1; package S13 sends it).
    #[serde(default = "d_swarm_outage_notice_after")]
    pub outage_notice_after: String,
    /// The longest a control tick (intake, the work tick) runs on one
    /// permit (review S2-01): it takes a permit for this duration.
    #[serde(default = "d_swarm_control_tick_max")]
    pub control_tick_max: String,
    /// Package S3: the decider's normal validity (D-S1.2; the decider's own
    /// setting decides what it gives, this one only checks `act_max`).
    #[serde(default = "d_swarm_validity")]
    pub validity: String,
    /// The longest ordinary act (packages S3 and S4b, one setting): each send,
    /// and a command a worker forwards. An act with a longer maximum is a
    /// long act: it asks the reporter for a long answer and starts only when
    /// the stored answer covers its whole maximum.
    #[serde(default = "d_swarm_act_max")]
    pub act_max: String,
}

fn d_swarm_tailnet_status_timeout()->String { "3s".into() }
fn d_swarm_notice_after()->String { "1h".into() }
fn d_swarm_return_stall_notice_after() -> String { "6h".into() }
fn d_swarm_supervisor_notice_after() -> String { "168h".into() }
fn d_swarm_clone_failing_after() -> String { "10m".into() }

fn d_swarm_validity() -> String {
    "60s".into()
}
fn d_swarm_act_max() -> String {
    "40s".into()
}

fn d_swarm_control_tick_max() -> String {
    "40s".into()
}

fn d_true_swarm() -> bool {
    true
}
fn d_swarm_promise_for() -> String {
    "60s".into()
}
fn d_swarm_promise_every() -> String {
    "5s".into()
}
fn d_swarm_promise_grace() -> String {
    "2s".into()
}
fn d_swarm_promise_probe_timeout() -> String {
    "3s".into()
}
fn d_swarm_outage_notice_after() -> String {
    "30m".into()
}

fn d_swarm_report_every() -> String {
    "5s".into()
}
fn d_swarm_send_margin() -> String {
    "5s".into()
}
fn d_swarm_request_timeout() -> String {
    "3s".into()
}
/// F-D: in a test instance, `[swarm] key_file` at the live default (unset,
/// or the example's literal) is the instance's own
/// `~/.config/<prefix>/swarm/report.key`: the live default is in a folder the
/// shared-folders rule refuses for a test instance. Unchanged for a live
/// instance, an explicit other path, or a prefix that is not a valid test
/// prefix (the instance check refuses that one).
pub fn test_instance_key_file(key_file: &str, root: &Path, test: bool) -> String {
    // The prefix is read only when it decides (a live instance or another
    // path reads nothing more: the scratch binary's off check reads only
    // nucleus.toml).
    if !test || key_file != d_swarm_key_file() {
        return key_file.to_string();
    }
    key_file_for_prefix(key_file, crate::instance::instance_prefix(root).as_deref())
}

fn key_file_for_prefix(key_file: &str, prefix: Option<&str>) -> String {
    match prefix {
        Some(p) if crate::instance::prefix_problem(Some(p)).is_none() => format!("~/.config/{p}/swarm/report.key"),
        _ => key_file.to_string(),
    }
}

fn d_swarm_key_file() -> String {
    "~/.config/nucleus/swarm/report.key".into()
}
fn d_swarm_ticks_within() -> String {
    "3m".into()
}
fn d_swarm_whatsapp_within() -> String {
    "10m".into()
}
fn d_swarm_jobs_within() -> String {
    "3m".into()
}
fn d_swarm_disk_min_free_gb() -> u64 {
    5
}
fn d_swarm_clone_every() -> String {
    "10s".into()
}
fn d_swarm_clone_timeout() -> String {
    "30s".into()
}
fn d_swarm_receive_timeout() -> String {
    "25s".into()
}
fn d_swarm_reconcile_refusals() -> u32 { 3 }
fn d_swarm_base_migrate_timeout()->String {"60s".into()}
fn d_swarm_whatsapp_backlog_max_age()->String {"24h".into()}
fn d_swarm_whatsapp_keepalive_every()->String {"168h".into()}
fn d_swarm_whatsapp_keepalive_for()->String {"10s".into()}
fn d_swarm_whatsapp_connect_timeout()->String {"30s".into()}
fn d_swarm_whatsapp_link_timeout()->String {"120s".into()}
fn d_swarm_whatsapp_stop_timeout()->String {"5s".into()}
fn d_swarm_reconcile_rate() -> u32 {
    5
}
fn d_swarm_reconcile_agent_runs() -> u32 {
    0
}
fn d_swarm_held_every() -> String {
    "30s".into()
}
fn d_swarm_keep_returned() -> String {
    "168h".into()
}
fn d_swarm_role_watch_every() -> String {
    "2s".into()
}
fn d_swarm_demote_wait() -> String {
    "2m".into()
}
fn d_swarm_forward_keep() -> String {
    "24h".into()
}

impl Default for SwarmConfig {
    fn default() -> Self {
        toml::from_str("").expect("the [swarm] defaults")
    }
}

/// `[swarm]`'s durations, parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwarmTiming {
    pub report_every: std::time::Duration,
    pub send_margin: std::time::Duration,
    pub request_timeout: std::time::Duration,
    pub ticks_within: std::time::Duration,
    pub whatsapp_within: std::time::Duration,
    pub jobs_within: std::time::Duration,
    pub promise_for: std::time::Duration,
    pub promise_every: std::time::Duration,
    pub promise_grace: std::time::Duration,
    pub promise_probe_timeout: std::time::Duration,
    pub outage_notice_after: std::time::Duration,
    pub control_tick_max: std::time::Duration,
    pub validity: std::time::Duration,
    pub act_max: std::time::Duration,
    pub clone_every: std::time::Duration,
    pub clone_timeout: std::time::Duration,
    pub receive_timeout: std::time::Duration,
    pub keep_returned: std::time::Duration,
    pub role_watch_every: std::time::Duration,
    pub demote_wait: std::time::Duration,
    pub held_every: std::time::Duration,
    pub forward_keep: std::time::Duration,
    pub base_migrate_timeout: std::time::Duration,
    pub whatsapp_backlog_max_age: std::time::Duration,
    pub whatsapp_keepalive_every: std::time::Duration,
    pub whatsapp_keepalive_for: std::time::Duration,
    pub whatsapp_connect_timeout: std::time::Duration,
    pub whatsapp_link_timeout: std::time::Duration,
    pub whatsapp_stop_timeout: std::time::Duration,
}

impl SwarmTiming {
    /// The longest validity a long act can be given beyond its own maximum:
    /// the margin, one report interval and one request (package S3).
    pub fn long_overhead(&self) -> std::time::Duration {
        self.send_margin + self.report_every + self.request_timeout
    }
    /// The longest maximum of a long act: MAX_VALIDITY minus
    /// [`Self::long_overhead`] (287 s with the defaults).
    pub fn long_limit(&self) -> std::time::Duration {
        std::time::Duration::from_millis(swarm_proto::wire::MAX_VALIDITY_MS).saturating_sub(self.long_overhead())
    }
}

/// The maximum every long act in the code states at most (package S3): git
/// push and gh write calls. `validate` refuses settings whose long limit is
/// below it.
pub const SWARM_LONG_ACT_MAX: std::time::Duration = std::time::Duration::from_secs(280);

impl SwarmConfig {
    pub fn timing(&self) -> Result<SwarmTiming> {
        parse_duration(&self.decider_outage_clear_hold)?;
        parse_duration(&self.return_notice_after)?;
        parse_duration(&self.return_stall_notice_after).context("return_stall_notice_after")?;
        parse_duration(&self.supervisor_notice_after).context("supervisor_notice_after")?;
        parse_duration(&self.clone_failing_after).context("clone_failing_after")?;
        parse_duration(&self.first_down_notice_after)?;
        parse_duration(&self.first_copy_notice_after).context("first_copy_notice_after")?;
        parse_duration(&self.tailnet_status_timeout)?;
        Ok(SwarmTiming {
            report_every: parse_duration(&self.report_every).context("report_every")?,
            send_margin: parse_duration(&self.send_margin).context("send_margin")?,
            request_timeout: parse_duration(&self.request_timeout).context("request_timeout")?,
            ticks_within: parse_duration(&self.ticks_within).context("ticks_within")?,
            whatsapp_within: parse_duration(&self.whatsapp_within).context("whatsapp_within")?,
            jobs_within: parse_duration(&self.jobs_within).context("jobs_within")?,
            promise_for: parse_duration(&self.promise_for).context("promise_for")?,
            promise_every: parse_duration(&self.promise_every).context("promise_every")?,
            promise_grace: parse_duration(&self.promise_grace).context("promise_grace")?,
            promise_probe_timeout: parse_duration(&self.promise_probe_timeout).context("promise_probe_timeout")?,
            outage_notice_after: parse_duration(&self.outage_notice_after).context("outage_notice_after")?,
            control_tick_max: parse_duration(&self.control_tick_max).context("control_tick_max")?,
            validity: parse_duration(&self.validity).context("validity")?,
            act_max: parse_duration(&self.act_max).context("act_max")?,
            clone_every: parse_duration(&self.clone_every).context("clone_every")?,
            clone_timeout: parse_duration(&self.clone_timeout).context("clone_timeout")?,
            receive_timeout: parse_duration(&self.receive_timeout).context("receive_timeout")?,
            keep_returned: parse_duration(&self.keep_returned).context("keep_returned")?,
            role_watch_every: parse_duration(&self.role_watch_every).context("role_watch_every")?,
            demote_wait: parse_duration(&self.demote_wait).context("demote_wait")?,
            held_every: parse_duration(&self.held_every).context("held_every")?,
            forward_keep: parse_duration(&self.forward_keep).context("forward_keep")?,
            base_migrate_timeout: parse_duration(&self.base_migrate_timeout).context("base_migrate_timeout")?,
            whatsapp_backlog_max_age: parse_duration(&self.whatsapp_backlog_max_age).context("whatsapp_backlog_max_age")?,
            whatsapp_keepalive_every: parse_duration(&self.whatsapp_keepalive_every).context("whatsapp_keepalive_every")?,
            whatsapp_keepalive_for: parse_duration(&self.whatsapp_keepalive_for).context("whatsapp_keepalive_for")?,
            whatsapp_connect_timeout: parse_duration(&self.whatsapp_connect_timeout).context("whatsapp_connect_timeout")?,
            whatsapp_link_timeout: parse_duration(&self.whatsapp_link_timeout).context("whatsapp_link_timeout")?,
            whatsapp_stop_timeout: parse_duration(&self.whatsapp_stop_timeout).context("whatsapp_stop_timeout")?,
        })
    }

    /// Checked when `enabled`: the durations, the decider's key, the probe.
    pub fn validate(&self) -> Result<()> {
        self.validate_timing()?;
        if !swarm_proto::keys::valid_public_key(&self.decider_key) {
            bail!("decider_key must be the decider's base64 Ed25519 public key (nucleus-decider pubkey)");
        }
        self.validate_probe()
    }

    /// The durations' bounds only (the send gate's check, L-1).
    pub fn validate_timing(&self) -> Result<()> {
        let t = self.timing()?;
        if t.base_migrate_timeout.is_zero(){bail!("base_migrate_timeout must be more than 0");}
        if [t.whatsapp_backlog_max_age,t.whatsapp_keepalive_every,t.whatsapp_keepalive_for,t.whatsapp_connect_timeout,t.whatsapp_link_timeout,t.whatsapp_stop_timeout].iter().any(|value|value.is_zero()) {bail!("WhatsApp device durations must be more than 0");}
        if t.whatsapp_backlog_max_age > std::time::Duration::from_secs(24*60*60) {bail!("whatsapp_backlog_max_age cannot exceed 24 hours (D-S9.2)");}
        if t.whatsapp_keepalive_every >= std::time::Duration::from_secs(30*24*60*60) || t.whatsapp_keepalive_for >= t.whatsapp_keepalive_every {bail!("whatsapp_keepalive_every must be below 30 days and longer than whatsapp_keepalive_for");}
        if t.request_timeout >= t.report_every {
            bail!("request_timeout must be shorter than report_every");
        }
        if t.control_tick_max + t.send_margin >= t.promise_for {
            bail!("control_tick_max + send_margin must be shorter than promise_for (a control tick could never get a permit)");
        }
        if t.promise_grace + t.promise_every >= t.promise_for {
            bail!("promise_for must be longer than promise_every + promise_grace");
        }
        // Review S2b-03/S2b-04: the longest promise, and the grace that
        // covers two clocks drifting apart over a whole promise.
        // Review S2b-01r: a promise never outlasts what an answer could have
        // covered.
        if t.promise_for > t.validity {
            bail!("promise_for must be at most validity (a promise never outlasts what an answer could have covered)");
        }
        if t.promise_for > std::time::Duration::from_millis(swarm_proto::wire::MAX_PROMISE_MS) {
            bail!("promise_for must be at most {} s", swarm_proto::wire::MAX_PROMISE_MS / 1000);
        }
        if t.promise_grace.as_secs_f64() < 2.0 * swarm_proto::wire::RHO * t.promise_for.as_secs_f64() {
            bail!("promise_grace must be at least 2 × {} × promise_for (two clocks drifting apart over a promise)", swarm_proto::wire::RHO);
        }
        // Review S2b-07: the decider probe before a promise ends before the
        // asking node's request times out (it waits promise_every).
        if t.promise_probe_timeout >= t.promise_every {
            bail!("promise_probe_timeout must be shorter than promise_every");
        }
        // Package S3: an ordinary act must fit in a normal answer, and on the
        // outage path in a promise; the long acts must fit in MAX_VALIDITY.
        if t.act_max + t.long_overhead() >= t.validity {
            bail!("act_max + send_margin + report_every + request_timeout must be shorter than validity (an ordinary act could never get a permit)");
        }
        if t.act_max + t.send_margin + t.promise_every + t.promise_grace >= t.promise_for {
            bail!("act_max + send_margin + promise_every + promise_grace must be shorter than promise_for");
        }
        if t.control_tick_max > t.act_max {
            bail!("control_tick_max must be at most act_max (a control tick is an ordinary act)");
        }
        if t.long_limit() < SWARM_LONG_ACT_MAX {
            bail!(
                "send_margin + report_every + request_timeout leave {} s for a long act; git push and gh write calls need {} s",
                t.long_limit().as_secs(),
                SWARM_LONG_ACT_MAX.as_secs()
            );
        }
        if t.validity > std::time::Duration::from_millis(swarm_proto::wire::MAX_VALIDITY_MS) {
            bail!("validity must be at most {} s", swarm_proto::wire::MAX_VALIDITY_MS / 1000);
        }
        if t.clone_timeout.is_zero() || t.clone_every.is_zero() || t.receive_timeout.is_zero() || t.receive_timeout + t.send_margin > t.clone_timeout {
            bail!(
                "clone_every, clone_timeout and receive_timeout must be more than 0, and receive_timeout + send_margin at most clone_timeout \
                 (a receive must end before the sender's permit for the transfer; fix round H3)"
            );
        }
        if t.act_max.is_zero() || t.act_max + t.send_margin >= t.promise_for {
            bail!("act_max must be more than 0, and act_max + send_margin shorter than promise_for (an act could never get a permit)");
        }
        if t.forward_keep < t.act_max * 10 {
            bail!("forward_keep must be at least ten times act_max");
        }
        Ok(())
    }

    fn validate_probe(&self) -> Result<()> {
        let probe = self.internet_probe.trim();
        let ok = probe.rsplit_once(':').is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok_and(|p| p > 0));
        if !ok {
            bail!("internet_probe must be <host>:<port> of one more public address");
        }
        Ok(())
    }
}

/// `[agents] windowless_runners_on_macos` as nucleus.toml states it now
/// (review C3F-01); a missing or unreadable file means false.
pub fn windowless_runners_on_macos(workspace_root: &Path) -> bool {
    #[derive(Deserialize, Default)]
    struct Agents {
        #[serde(default)]
        windowless_runners_on_macos: bool,
    }
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        agents: Agents,
    }
    std::fs::read_to_string(workspace_root.join("nucleus.toml"))
        .ok()
        .and_then(|t| toml::from_str::<Partial>(&t).ok())
        .is_some_and(|p| p.agents.windowless_runners_on_macos)
}

/// `[swarm]`, `[nodes] name` and `[instance] test` as nucleus.toml states
/// them now, read on their own (the gate and intake ask without loading
/// every setting). A missing file means the defaults (off).
pub fn load_swarm(workspace_root: &Path) -> Result<(SwarmConfig, String, bool)> {
    load_swarm_at(workspace_root, false)
}

pub(crate) fn load_swarm_at(workspace_root: &Path, required: bool) -> Result<(SwarmConfig, String, bool)> {
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        swarm: SwarmConfig,
        #[serde(default)]
        nodes: NodesConfig,
        #[serde(default)]
        instance: crate::instance::InstanceConfig,
    }
    let path = workspace_root.join("nucleus.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => return Ok((SwarmConfig::default(), default_node_name(), false)),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut p: Partial = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    swarm_interlock(p.swarm.enabled, p.instance.test)?;
    p.swarm.key_file = test_instance_key_file(&p.swarm.key_file, workspace_root, p.instance.test);
    Ok((p.swarm, p.nodes.name, p.instance.test))
}

/// Whether the takeover half (ADR-049 packages S1–S14) is complete in this
/// build. False until the resident processes' connecting and receiving on a
/// worker are closed (packages S7 and S9) and the rest of the plan is in:
/// until then a live instance must not run with `[swarm]` on (review of S6,
/// finding N2: the bots on a worker connect and receive).
pub const SWARM_TAKEOVER_COMPLETE: bool = false;

#[cfg(test)]
thread_local! {
    /// Core's unit tests: apply [`swarm_interlock`] on this thread.
    pub static INTERLOCK_IN_TESTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The load-time refusal of [`SWARM_TAKEOVER_COMPLETE`]: `[swarm] enabled =
/// true` is accepted only on a test instance while the takeover half is not
/// complete.
pub fn swarm_interlock(enabled: bool, test_instance: bool) -> Result<()> {
    // Core's own unit tests build workspaces of the live kind (the kind is
    // part of every signature they check); there the refusal applies only
    // on a thread that asks for it. Every other build, the integration
    // tests included, has the real check.
    #[cfg(test)]
    if !INTERLOCK_IN_TESTS.with(|c| c.get()) {
        return Ok(());
    }
    if enabled && !test_instance && !SWARM_TAKEOVER_COMPLETE {
        bail!(
            "swarm-incomplete: this build's takeover half is incomplete; [swarm] enabled = true is refused on a live instance \
             (the bots on a worker still connect and receive; ADR-049 S7 and S9). Use it only on a test instance ([instance] test = true)."
        );
    }
    Ok(())
}

/// `[nodes]` and `[vault_sync]` as `<workspace_root>/nucleus.toml` states
/// them now, read on their own like [`load_vault_search`], so the dashboard
/// sees a changed switch without a restart. A missing file means the
/// defaults (off); an unreadable or invalid file is an error.
pub fn load_vault_sync(workspace_root: &Path) -> Result<(NodesConfig, VaultSyncConfig)> {
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        nodes: NodesConfig,
        #[serde(default)]
        vault_sync: VaultSyncConfig,
    }
    let path = workspace_root.join("nucleus.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((NodesConfig::default(), VaultSyncConfig::default()))
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let partial: Partial = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok((partial.nodes, partial.vault_sync))
}

// Intermediate struct for what we read from nucleus.toml.
#[derive(Debug, Deserialize)]
struct TomlConfig {
    claude: ClaudeConfig,
    discord: TomlDiscord,
    obsidian: ObsidianConfig,
    diary: DiaryConfig,
    #[serde(default)]
    distiller: DistillerConfig,
    #[serde(default)]
    skill_learner: SkillLearnerConfig,
    news: NewsConfig,
    gmail: GmailConfig,
    #[serde(default)]
    reminders: RemindersConfig,
    #[serde(default)]
    session_search: SessionSearchConfig,
    #[serde(default)]
    usage: UsageConfig,
    #[serde(default)]
    vault_search: VaultSearchConfig,
    #[serde(default)]
    vault_check: VaultCheckConfig,
    #[serde(default)]
    backup: BackupConfig,
    #[serde(default)]
    generations: GenerationsConfig,
    #[serde(default)]
    tasks: TasksConfig,
    #[serde(default)]
    work: WorkConfig,
    #[serde(default)]
    approvals: ApprovalsConfig,
    #[serde(default)]
    checked_output: CheckedOutputConfig,
    #[serde(default)]
    agents: AgentsConfig,
    #[serde(default)]
    needs_you: NeedsYouConfig,
    #[serde(default)]
    home: crate::home::HomeConfig,
    ports: PortsConfig,
    #[serde(default)]
    nodes: NodesConfig,
    #[serde(default)]
    vault_sync: VaultSyncConfig,
    #[serde(default)]
    sandbox: crate::sandbox::SandboxConfig,
    #[serde(default)]
    instance: crate::instance::InstanceConfig,
    #[serde(default)]
    models: crate::models::ModelsConfig,
    #[serde(default)]
    swarm: SwarmConfig,
}

/// Refuse a `nucleus.toml` that still uses the names from before the issue
/// pipeline was renamed from intake to work (ADR-036). Serde ignores an
/// unknown table, so an `[intake]` section would leave Work disabled
/// without a word; accepting both names would keep two names for one
/// thing. Every `nucleus` process loads settings through [`Settings::load`],
/// so each one stops with the renames to make.
pub fn reject_pre_rename_work_config(text: &str) -> Result<()> {
    let value: toml::Value = match toml::from_str(text) {
        Ok(v) => v,
        // A file that does not parse is reported by the real load.
        Err(_) => return Ok(()),
    };
    let mut found = Vec::new();
    if let Some(intake) = value.get("intake") {
        found.push("[intake]".to_string());
        if let Some(t) = intake.as_table() {
            for (k, v) in t {
                if v.is_table() || v.as_array().is_some_and(|a| a.iter().all(toml::Value::is_table) && !a.is_empty()) {
                    found.push(format!("[intake.{k}]"));
                }
            }
        }
        if intake.get("work_dir").is_some() {
            found.push("intake.work_dir".into());
        }
    }
    if value.get("work").and_then(|w| w.get("work_dir")).is_some() {
        found.push("work.work_dir".into());
    }
    if found.is_empty() {
        return Ok(());
    }
    bail!(
        "nucleus.toml uses the names from before the issue pipeline was renamed to work ({}). Rename [intake] to \
         [work], every [intake.*] table to [work.*] (for example [[intake.repos]] to [[work.repos]], [intake.github] \
         to [work.github], [intake.texts] to [work.texts]) and work_dir to clones_dir, then start again (ADR-036, \
         \"Amendment: work items after the draft PR\")",
        found.join(", ")
    )
}

#[derive(Debug, Deserialize)]
struct TomlDiscord {
    mention_only_in_channels: bool,
    dms_always_respond: bool,
}

impl Settings {
    pub fn load() -> Result<Self> {
        Self::load_with(false).map(|(s, _)| s)
    }

    /// F-S (after the third upgrade): [`Settings::load`] for a process that
    /// only supervises (the `generations` subcommands, which run from the
    /// rollback target's binary while a newer build is installed). A key
    /// this build does not know is dropped instead of refusing the whole
    /// file; the dropped keys are returned (dotted). Every other check of
    /// the strict load still applies.
    pub fn load_lenient() -> Result<(Self, Vec<String>)> {
        Self::load_with(true)
    }

    fn load_with(lenient: bool) -> Result<(Self, Vec<String>)> {
        use figment::providers::Format;
        let _ = dotenvy::dotenv();
        crate::restore_gate::refuse_legacy_machine_role(None)?;
        let text = std::fs::read_to_string("nucleus.toml").ok();
        if let Some(text) = &text {
            reject_pre_rename_work_config(text)?;
        }

        let (toml, ignored): (TomlConfig, Vec<String>) = match (&text, lenient) {
            (Some(text), true) => extract_ignoring_unknown(text, None).context("loading nucleus.toml")?,
            _ => (
                figment::Figment::new()
                    .merge(figment::providers::Toml::file("nucleus.toml"))
                    .extract()
                    .context("loading nucleus.toml")?,
                Vec::new(),
            ),
        };
        toml.home.validate()?;

        let identity = Identity {
            user_name: env_required("NUCLEUS_USER_NAME")?,
            workspace_root: PathBuf::from(env_required("NUCLEUS_WORKSPACE_ROOT")?),
            tier2_dir: PathBuf::from(env_required("NUCLEUS_TIER2_DIR")?),
        };
        // F-D: the report key's default in a test instance.
        let swarm_key_file = test_instance_key_file(&toml.swarm.key_file, &identity.workspace_root, toml.instance.test);

        let discord = DiscordConfig {
            allowed_user_ids: split_csv(&std::env::var("DISCORD_ALLOWED_USER_IDS").unwrap_or_default()),
            home_channel_id: std::env::var("DISCORD_HOME_CHANNEL_ID").unwrap_or_default(),
            mention_only_in_channels: toml.discord.mention_only_in_channels,
            dms_always_respond: toml.discord.dms_always_respond,
        };

        let whatsapp = WhatsAppConfig {
            allowed_chat_ids: split_csv(&std::env::var("WHATSAPP_ALLOWED_CHAT_IDS").unwrap_or_default()),
        };

        let public_urls = PublicUrls {
            // From the workspace's `.env` file itself, never this process's
            // environment, which a calling session sets (review H2).
            nucleus: public_url_of(&identity.workspace_root),
            containers: env_optional("NUCLEUS_CONTAINERS_PUBLIC_URL"),
        };

        let mut gmail = toml.gmail;
        gmail.account = std::env::var("NUCLEUS_GMAIL_ACCOUNT").unwrap_or_default();
        gmail.personal_email = std::env::var("NUCLEUS_PERSONAL_EMAIL").unwrap_or_default();

        toml.needs_you.validate().context("loading nucleus.toml")?;
        toml.models.validate().context("loading nucleus.toml")?;
        toml.work.validate().context("loading nucleus.toml")?;
        toml.work
            .validate_sandbox(&identity.workspace_root, &dirs_home())
            .context("loading nucleus.toml")?;

        let mut backup = toml.backup;
        backup.repository = env_optional("NUCLEUS_BACKUP_REPOSITORY");
        backup.hdd_uuid = env_optional("NUCLEUS_BACKUP_HDD_UUID");

        let approvals = {
            let mut a = toml.approvals;
            // Every address that counts as the operator, in one list.
            let mut emails = split_csv(&std::env::var("NUCLEUS_OPERATOR_EMAILS").unwrap_or_default());
            emails.extend([gmail.personal_email.clone(), gmail.account.clone()]);
            let mut emails: Vec<String> =
                emails.into_iter().map(|e| e.trim().to_ascii_lowercase()).filter(|e| !e.is_empty()).collect();
            emails.sort();
            emails.dedup();
            a.operator_emails = emails;
            // The passkey relying party defaults to the dashboard's public
            // URL; resolved before the seal so a seal records it.
            crate::approvals::passkey::fill_from_public_url(&mut a.dashboard, public_urls.nucleus.as_deref());
            // Sealed values replace the workspace's (review H3).
            apply_approval_scope(&identity.workspace_root, &mut a);
            a
        };
        let generations = toml.generations;
        generations.validate(&identity.workspace_root)?;
        if toml.swarm.enabled {
            swarm_interlock(true, toml.instance.test)?;
            crate::sandbox::require_swarm_sandbox(&toml.sandbox)?;
            toml.swarm.validate().context("[swarm]")?;
        }

        // ADR-041 layer 2: the write lists of every session profile.
        let mut claude = toml.claude;
        claude.sandbox = std::sync::Arc::new(crate::sandbox::Sandbox::for_settings(
            toml.sandbox,
            &identity.workspace_root,
            toml.obsidian.vault_dir(),
            identity.tier2_dir.clone(),
            &approvals,
        )?.with_swarm_network(toml.swarm.enabled)?);

        Ok((Settings {
            identity,
            public_urls,
            claude,
            discord,
            whatsapp,
            ntfy: crate::ntfy::NtfyConfig::from_env(),
            obsidian: toml.obsidian,
            diary: toml.diary,
            distiller: toml.distiller,
            skill_learner: toml.skill_learner,
            news: toml.news,
            gmail,
            reminders: toml.reminders,
            session_search: toml.session_search,
            usage: toml.usage,
            vault_search: toml.vault_search,
            vault_check: toml.vault_check,
            backup,
            generations,
            tasks: toml.tasks,
            work: toml.work,
            approvals,
            checked_output: toml.checked_output,
            agents: toml.agents,
            needs_you: toml.needs_you,
            home: toml.home,
            ports: toml.ports,
            nodes: crate::config::NodesConfig { test_instance: toml.instance.test, ..toml.nodes },
            vault_sync: toml.vault_sync,
            instance: toml.instance,
            models: toml.models,
            swarm: SwarmConfig { key_file: swarm_key_file, ..toml.swarm },
        }, ignored))
    }

    /// The workspace root that every entry point resolves its paths against:
    /// the `memory/` DBs, logs, diaries, `agents.toml`, and the working
    /// directory of the sessions and processes it spawns.
    ///
    /// The value is `identity.workspace_root` (`NUCLEUS_WORKSPACE_ROOT` in
    /// `.env`), never the process's current directory: a `nucleus <command>`
    /// run from another directory must reach the operator's DBs, not create
    /// empty ones next to the caller. See [`resolve_workspace_root`].
    pub fn workspace_root(&self) -> Result<PathBuf> {
        let cwd = std::env::current_dir().ok();
        resolve_workspace_root(&self.identity.workspace_root, cwd.as_deref())
    }
}

/// Pure half of [`Settings::workspace_root`]. Rejects a relative root (it
/// would be resolved against the current directory, which is the failure
/// this function exists to prevent) and a root without a `memory/`
/// directory (a set-up workspace always has one: `memory/.gitkeep` is
/// tracked), so no DB is ever created in an unexpected place. Creates
/// nothing. `cwd` is only compared, for a debug log when it differs.
pub fn resolve_workspace_root(configured: &Path, cwd: Option<&Path>) -> Result<PathBuf> {
    if !configured.is_absolute() {
        bail!(
            "NUCLEUS_WORKSPACE_ROOT must be an absolute path, got {}",
            configured.display()
        );
    }
    let memory = configured.join("memory");
    if !memory.is_dir() {
        bail!(
            "{} does not exist or is not a directory; NUCLEUS_WORKSPACE_ROOT ({}) \
             must point at the Nucleus checkout",
            memory.display(),
            configured.display()
        );
    }
    let root = configured.canonicalize().unwrap_or_else(|_| configured.to_path_buf());
    if let Some(cwd) = cwd {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        if cwd != root {
            tracing::debug!(
                cwd = %cwd.display(),
                workspace_root = %root.display(),
                "current directory differs from the workspace root; using the workspace root"
            );
        }
    }
    Ok(root)
}

/// `NUCLEUS_PUBLIC_URL` as the workspace's own `.env` file sets it
/// (`<workspace_root>/.env`), never this process's environment (review H2).
///
/// Every link Nucleus sends to the operator (WhatsApp notices of login
/// steps, approvals, tasks, work items) starts with this URL. A session sets
/// the environment of every command it runs, so a value from the
/// environment would let it choose where the operator's own bot sends him
/// (a copy of the confirmation page that relays his TOTP code). The file is
/// what the operator wrote; the approvals hook refuses writes to it until
/// the settings are sealed. A session that points `NUCLEUS_WORKSPACE_ROOT`
/// at a folder of its own reads its own `.env`, but then its notices go to
/// that folder's outbound queue, which no bot drains. A missing file or
/// value means no link (fail closed).
pub fn public_url_of(workspace_root: &Path) -> Option<String> {
    env_file_value(&workspace_root.join(".env"), "NUCLEUS_PUBLIC_URL")
}

/// The URL of the dashboard that serves the live login view (ADR-045 §6):
/// `NUCLEUS_LOGINS_PUBLIC_URL` when the logins dashboard runs as its own OS
/// user, else `NUCLEUS_PUBLIC_URL`. Read from the workspace's `.env` for the
/// same reason as [`public_url_of`].
pub fn logins_url_of(workspace_root: &Path) -> Option<String> {
    env_file_value(&workspace_root.join(".env"), "NUCLEUS_LOGINS_PUBLIC_URL").or_else(|| public_url_of(workspace_root))
}

/// The last value of `key` in the dotenv file at `path`; empty is none.
pub(crate) fn env_file_value(path: &Path, key: &str) -> Option<String> {
    let iter = dotenvy::from_path_iter(path).ok()?;
    let mut out = None;
    for (k, v) in iter.flatten() {
        if k == key {
            out = Some(v);
        }
    }
    out.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn env_optional(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn env_required(key: &str) -> Result<String> {
    std::env::var(key)
        .with_context(|| format!("required env var `{}` is not set (see .env.example)", key))
}

fn split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Substitute `${USER_NAME}` placeholders in a string with the configured name.
pub fn substitute(s: &str, identity: &Identity) -> String {
    s.replace("${USER_NAME}", &identity.user_name)
}

/// Substitute `${GMAIL_ACCOUNT}` placeholders in a string with the configured
/// Gmail trash account. Kept separate from [`substitute`] so callers who
/// don't depend on Gmail don't carry the surface area.
pub fn substitute_gmail(s: &str, gmail: &GmailConfig) -> String {
    s.replace("${GMAIL_ACCOUNT}", &gmail.account)
}

/// Resolved persona ready for spawn-time use. See [`resolve_persona`].
#[derive(Debug, Clone)]
pub struct PersonaContent {
    /// Markdown body (frontmatter stripped, `${USER_NAME}` substituted).
    /// Feed into `SpawnOptions::append_system_prompt`.
    pub body: String,
    /// Human-readable name from the file's frontmatter `display_name`, or
    /// the slug if frontmatter is absent. Surfaced in reply footers etc.
    pub display_name: String,
}

/// Resolve the persona for a conversational venue. See ADR-009.
///
/// Reads `NUCLEUS_PERSONA_<VENUE>` (and, if `context` is `Some`,
/// `NUCLEUS_PERSONA_<VENUE>_<CONTEXT>` first — ADR-005b extension),
/// loads `<workspace_root>/personas/<slug>.md`, parses optional YAML
/// frontmatter for `display_name`, strips frontmatter from the body,
/// applies `${USER_NAME}` substitution.
///
/// Missing env var or missing file is a hard error — no silent fallback,
/// per ADR-009 §"Spawn-time resolution".
pub fn resolve_persona(
    identity: &Identity,
    venue: &str,
    context: Option<&str>,
) -> Result<PersonaContent> {
    let venue_upper = venue.to_ascii_uppercase();
    let (env_key, slug) = match context {
        Some(ctx) => {
            let ctx_upper = ctx.to_ascii_uppercase();
            let scoped = format!("NUCLEUS_PERSONA_{venue_upper}_{ctx_upper}");
            match std::env::var(&scoped).ok().filter(|v| !v.trim().is_empty()) {
                Some(v) => (scoped, v),
                None => {
                    let venue_key = format!("NUCLEUS_PERSONA_{venue_upper}");
                    let v = std::env::var(&venue_key).with_context(|| {
                        format!(
                            "neither `{scoped}` nor `{venue_key}` is set; \
                             one is required to resolve a persona for venue `{venue}` \
                             (context `{ctx}`)"
                        )
                    })?;
                    (venue_key, v)
                }
            }
        }
        None => {
            let key = format!("NUCLEUS_PERSONA_{venue_upper}");
            let v = std::env::var(&key).with_context(|| {
                format!(
                    "required env var `{key}` is not set; \
                     define a persona slug for venue `{venue}` in .env (see ADR-009)"
                )
            })?;
            (key, v)
        }
    };

    let slug = slug.trim().to_string();
    if slug.is_empty() {
        anyhow::bail!("env var `{env_key}` is set but empty");
    }

    let path = identity
        .workspace_root
        .join("personas")
        .join(format!("{slug}.md"));
    let raw = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "reading persona file {} (resolved from {env_key}={slug})",
            path.display()
        )
    })?;

    let (frontmatter, body_raw) = split_frontmatter(&raw);
    let display_name = frontmatter
        .and_then(|fm| extract_yaml_field(fm, "display_name"))
        .unwrap_or_else(|| slug.clone());
    let body = substitute(body_raw, identity);

    Ok(PersonaContent { body, display_name })
}

/// Splits a YAML frontmatter block off the start of a markdown string.
/// Returns `(Some(frontmatter_body), rest)` if the document opens with
/// `---\n...\n---\n`, or `(None, original)` otherwise. The body of the
/// frontmatter is returned without the delimiter lines; `rest` is the
/// document after the closing delimiter with leading whitespace trimmed.
fn split_frontmatter(s: &str) -> (Option<&str>, &str) {
    let trimmed = s.trim_start_matches('\u{feff}');
    let Some(after_open) = trimmed.strip_prefix("---\n").or_else(|| trimmed.strip_prefix("---\r\n")) else {
        return (None, s);
    };
    // Find the closing delimiter on its own line.
    let mut search_from = 0usize;
    while let Some(idx) = after_open[search_from..].find("\n---") {
        let abs = search_from + idx;
        let after = &after_open[abs + 4..];
        // Closing delimiter must be followed by end-of-string or newline.
        if after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n") {
            let frontmatter = &after_open[..abs];
            let rest = after.trim_start_matches('\r').trim_start_matches('\n');
            return (Some(frontmatter), rest);
        }
        search_from = abs + 4;
    }
    (None, s)
}

/// Pulls a single scalar field out of a tiny YAML frontmatter — just the
/// shapes we ship (`display_name: foo`, with optional quotes). Not a full
/// YAML parser; the frontmatter contract is intentionally narrow.
fn extract_yaml_field(frontmatter: &str, field: &str) -> Option<String> {
    for line in frontmatter.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.trim() != field {
            continue;
        }
        let v = v.trim();
        let v = v
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| v.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(v);
        if v.is_empty() {
            return None;
        }
        return Some(v.to_string());
    }
    None
}

#[cfg(test)]
mod workspace_root_tests {
    use super::*;

    fn temp_ws(name: &str, with_memory: bool) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nucleus-wsroot-tests-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        if with_memory {
            std::fs::create_dir_all(dir.join("memory")).unwrap();
        }
        dir.canonicalize().unwrap()
    }

    /// The configured root wins over a different current directory, so a
    /// call from elsewhere reaches the operator's DBs.
    #[test]
    fn configured_root_wins_over_cwd() {
        let ws = temp_ws("wins", true);
        let elsewhere = temp_ws("elsewhere", false);
        assert_eq!(resolve_workspace_root(&ws, Some(&elsewhere)).unwrap(), ws);
        assert_eq!(resolve_workspace_root(&ws, Some(&ws)).unwrap(), ws);
        assert_eq!(resolve_workspace_root(&ws, None).unwrap(), ws);
        assert!(!elsewhere.join("memory").exists());
    }

    /// A subdirectory of the workspace as cwd still resolves to the root.
    #[test]
    fn subdirectory_cwd_resolves_to_root() {
        let ws = temp_ws("subdir", true);
        let sub = ws.join("chores/reminders/src");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(resolve_workspace_root(&ws, Some(&sub)).unwrap(), ws);
        assert!(!sub.join("memory").exists());
    }

    /// A non-canonical configured path (with `..`) is returned canonical.
    #[test]
    fn configured_root_is_canonicalized() {
        let ws = temp_ws("canon", true);
        let dotted = ws.join("memory").join("..");
        assert_eq!(resolve_workspace_root(&dotted, None).unwrap(), ws);
    }

    /// A root without `memory/` is an error, and nothing is created there.
    #[test]
    fn missing_memory_dir_is_an_error_and_creates_nothing() {
        let ws = temp_ws("no-memory", false);
        let err = resolve_workspace_root(&ws, None).unwrap_err().to_string();
        assert!(err.contains("memory"), "{err}");
        assert!(!ws.join("memory").exists());
    }

    /// `memory` as a regular file does not count as a set-up workspace.
    #[test]
    fn memory_file_is_not_a_directory() {
        let ws = temp_ws("memory-file", false);
        std::fs::write(ws.join("memory"), "").unwrap();
        assert!(resolve_workspace_root(&ws, None).is_err());
    }

    #[test]
    fn relative_root_is_rejected() {
        let err = resolve_workspace_root(Path::new("nucleus"), None).unwrap_err().to_string();
        assert!(err.contains("absolute"), "{err}");
    }
}

#[cfg(test)]
mod work_rename_tests {
    use super::*;

    #[test]
    fn a_config_with_the_pre_rename_names_is_refused_with_the_renames() {
        let old = "[intake]\nenabled = true\nwork_dir = \"~/w\"\n\n[intake.github]\ngh_bin = \"gh\"\n\n[[intake.repos]]\nrepo = \"acme/widget\"\n";
        let e = reject_pre_rename_work_config(old).unwrap_err().to_string();
        for name in ["[intake]", "[intake.github]", "[intake.repos]", "intake.work_dir"] {
            assert!(e.contains(name), "{name}: {e}");
        }
        assert!(e.contains("Rename [intake] to [work]") && e.contains("[intake.*] table to [work.*]") && e.contains("work_dir to clones_dir"), "{e}");
        let e = reject_pre_rename_work_config("[work]\nenabled = true\nwork_dir = \"~/w\"\n").unwrap_err().to_string();
        assert!(e.contains("work.work_dir"), "{e}");
    }

    #[test]
    fn the_final_machine_examples_parse_over_the_base_example() {
        // ADR-047: tools/deploy/nucleus.{homelab,mac}.toml.example replace
        // tables of nucleus.toml.example; the result must load.
        fn merge(base: &mut toml::Value, over: toml::Value) {
            match (base, over) {
                (toml::Value::Table(b), toml::Value::Table(o)) => {
                    for (k, v) in o {
                        match b.get_mut(&k) {
                            Some(slot @ toml::Value::Table(_)) if v.is_table() => merge(slot, v),
                            _ => {
                                b.insert(k, v);
                            }
                        }
                    }
                }
                (b, o) => *b = o,
            }
        }
        let cases = [
            ("homelab", include_str!("../../tools/deploy/nucleus.homelab.toml.example"), true),
            ("mac", include_str!("../../tools/deploy/nucleus.mac.toml.example"), false),
        ];
        for (name, text, control) in cases {
            let mut base: toml::Value = toml::from_str(include_str!("../../nucleus.toml.example")).unwrap();
            let over: toml::Value = toml::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"));
            merge(&mut base, over);
            let merged = toml::to_string(&base).unwrap();
            reject_pre_rename_work_config(&merged).unwrap();
            let cfg: TomlConfig = toml::from_str(&merged).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(cfg.nodes.enabled, "{name}: placement and nodes on");
            assert!(cfg.vault_sync.enabled, "{name}: vault sync on");
            assert_eq!(cfg.vault_sync.primary, control, "{name}: the homelab is the vault primary");
            assert_eq!(cfg.nodes.name, name);
            assert!(cfg.nodes.bind.as_deref().is_some_and(|b| b.starts_with("100.")), "{name}: a tailnet bind");
            assert!(!cfg.nodes.repos.is_empty() && !cfg.nodes.toolchains.is_empty(), "{name}: capabilities declared");
            if control {
                assert_eq!(cfg.nodes.peers.len(), 1, "the control plane places on the Mac");
                assert!(cfg.nodes.callers.is_empty());
                assert!(cfg.nodes.mac_apps.is_empty());
                assert!(cfg.nodes.signer_socket.is_some());
                assert!(cfg.backup.password_file.is_some(), "no Keychain on Linux");
                assert_eq!(cfg.generations.service_check[0], "tools/systemd/check.sh");
            } else {
                assert_eq!(cfg.nodes.callers.len(), 1, "the Mac answers the control plane");
                assert!(cfg.nodes.peers.is_empty());
                assert!(cfg.nodes.mac_apps.iter().any(|a| a == "Mail"));
                assert_eq!(cfg.nodes.identity, "cli");
                assert!(cfg.vault_sync.peers.iter().any(|p| p.primary));
                assert_eq!(cfg.generations.service_check[0], "tools/launchd/check.sh");
            }
            for c in &cfg.nodes.callers {
                assert!(c.tailscale_node.contains('.') && (c.tailscale_tag.is_some() || c.tailscale_login.is_some()));
            }
        }
    }

    #[test]
    fn standalone_settings_accept_live_main_keys() {
        let mut example: toml::Value =
            toml::from_str(include_str!("../../nucleus.toml.example")).unwrap();
        let live_fields: toml::Value = toml::from_str(r#"
            [home]
            widgets = [{ id = "recent-notes" }]
            recent_exclude_folders = ["Private"]

            [gmail]
            classifier_model = "example-model"

            [vault_check]
            duplicate_exempt = ["sample/archive"]

            [work]
            enabled = true
            commit_author_name = "Example automation"
            commit_author_email = "automation@example.com"

            [work.github]
            gh_bin = "gh"

            [[work.repos]]
            repo = "example/project"
            test_command = "cargo test"

            [swarm]
            enabled = false

            [nodes]
            enabled = false
        "#).unwrap();
        for (section, value) in live_fields.as_table().unwrap() {
            let fields = value.as_table().unwrap().clone();
            if let Some(table) = example.get_mut(section).and_then(toml::Value::as_table_mut) {
                table.extend(fields);
            } else {
                example.as_table_mut().unwrap().insert(section.clone(), value.clone());
            }
        }
        let cfg: TomlConfig = example.try_into().unwrap();
        cfg.home.validate().unwrap();
        cfg.work.validate().unwrap();
        assert!(!cfg.swarm.enabled && !cfg.nodes.enabled);
        assert_eq!(cfg.home.recent_exclude_folders, ["Private"]);
        assert_eq!(cfg.gmail.classifier_model.as_deref(), Some("example-model"));
        assert_eq!(cfg.vault_check.duplicate_exempt, ["sample/archive"]);
        assert_eq!(cfg.work.repos[0].test_command.as_deref(), Some("cargo test"));
    }

    #[test]
    fn the_current_names_and_the_example_are_accepted() {
        reject_pre_rename_work_config("[work]\nenabled = true\nclones_dir = \"~/w\"\n\n[[work.repos]]\nrepo = \"acme/widget\"\n").unwrap();
        reject_pre_rename_work_config(include_str!("../../nucleus.toml.example")).unwrap();
        reject_pre_rename_work_config("").unwrap();
    }
}

#[cfg(test)]
mod vault_config_tests {
    use super::*;

    /// ADR-047: nodes are off unless enabled, in the example and by default.
    #[test]
    fn nodes_are_off_by_default() {
        let example: toml::Value = toml::from_str(include_str!("../../nucleus.toml.example")).unwrap();
        let nodes: NodesConfig = example["nodes"].clone().try_into().unwrap();
        assert!(!nodes.enabled);
        let d = NodesConfig::default();
        assert!(!d.enabled && d.bind.is_none() && d.callers.is_empty() && d.peers.is_empty());
        assert_eq!(nodes.toolchains, d.toolchains);
        let on: NodesConfig = toml::from_str(
            "enabled = true\nname = \"a\"\n[[peers]]\nname = \"b\"\nurl = \"http://100.64.0.2:7787\"\ntailscale_node = \"b\"\n",
        )
        .unwrap();
        assert!(on.enabled && on.peer("b").is_some() && on.peer("c").is_none());
        // Review M3: a short name, or no login and no tag, is refused.
        assert!(on.check_identities().is_err());
        let full: NodesConfig = toml::from_str(
            "[[peers]]\nname = \"b\"\nurl = \"http://100.64.0.2:7787\"\ntailscale_node = \"b.example-tailnet.ts.net\"\n",
        )
        .unwrap();
        assert!(full.check_identities().is_err());
        let ok: NodesConfig = toml::from_str(
            "[[peers]]\nname = \"b\"\nurl = \"http://100.64.0.2:7787\"\ntailscale_node = \"b.example-tailnet.ts.net\"\ntailscale_tag = \"tag:nucleus\"\n\
             [[callers]]\nname = \"a\"\ntailscale_node = \"a.example-tailnet.ts.net\"\ntailscale_login = \"op@example.com\"\npublic_key = \"x\"\n",
        )
        .unwrap();
        assert!(ok.check_identities().is_ok());
        assert_eq!(d.tmux_session, "nucleus-node");
        assert!(d.signer_socket.is_none() && !d.allow_writable_install);
    }

    /// The documented example and the code defaults must not drift.
    #[test]
    fn example_vault_tables_match_defaults() {
        let example: toml::Value = toml::from_str(include_str!("../../nucleus.toml.example")).unwrap();
        let search: VaultSearchConfig = example["vault_search"].clone().try_into().unwrap();
        let check: VaultCheckConfig = example["vault_check"].clone().try_into().unwrap();
        let (ds, dc) = (VaultSearchConfig::default(), VaultCheckConfig::default());
        assert_eq!(search.exclude, ds.exclude);
        assert_eq!(search.credential_content_regex, ds.credential_content_regex);
        assert_eq!(search.dashboard_reindex_fresh_secs, ds.dashboard_reindex_fresh_secs);
        assert_eq!(search.dashboard_reindex_wait_secs, ds.dashboard_reindex_wait_secs);
        assert_eq!(check.cron, dc.cron);
        assert_eq!(check.inbox_max_age_days, dc.inbox_max_age_days);
        assert_eq!(check.required_frontmatter, dc.required_frontmatter);
        assert_eq!(check.source_vocabulary, dc.source_vocabulary);
        assert_eq!(check.orphan_exempt, dc.orphan_exempt);
        assert_eq!(check.frontmatter_exempt, dc.frontmatter_exempt);
        assert_eq!((check.scheduled_apply, check.notify), (dc.scheduled_apply, dc.notify));
    }

    #[test]
    fn missing_tables_use_defaults() {
        let search: VaultSearchConfig = toml::from_str("").unwrap();
        let check: VaultCheckConfig = toml::from_str("").unwrap();
        assert!(search.credential_content_regex.is_empty());
        assert_eq!(check.cron, "0 20 * * 0");
        assert!(!check.scheduled_apply);
    }
}

#[cfg(test)]
mod skill_learner_config_tests {
    use super::*;

    /// The documented example and the code defaults must not drift.
    #[test]
    fn example_skill_learner_table_matches_defaults() {
        let example: toml::Value = toml::from_str(include_str!("../../nucleus.toml.example")).unwrap();
        let cfg: SkillLearnerConfig = example["skill_learner"].clone().try_into().unwrap();
        let d = SkillLearnerConfig::default();
        assert_eq!(cfg.backfill_max_new_per_night, d.backfill_max_new_per_night);
        assert_eq!(
            (cfg.candidate_min_days, cfg.candidate_expire_days, cfg.promotions_per_night),
            (d.candidate_min_days, d.candidate_expire_days, d.promotions_per_night)
        );
        let empty: SkillLearnerConfig = toml::from_str("").unwrap();
        assert_eq!(empty.promotions_per_night, d.promotions_per_night);
    }

    /// ADR-046 removed the nightly notice; a nucleus.toml that still sets
    /// its keys loads.
    #[test]
    fn the_removed_notice_keys_still_load() {
        let cfg: SkillLearnerConfig = toml::from_str(
            "notify = true\n[texts]\nnotice_one = \"x {link}\"\nnotice_many = \"{count} {link}\"\n",
        )
        .unwrap();
        assert_eq!(cfg.promotions_per_night, SkillLearnerConfig::default().promotions_per_night);
    }
}

#[cfg(test)]
mod needs_you_config_tests {
    use super::*;

    /// The documented example and the code defaults must not drift.
    #[test]
    fn example_needs_you_table_matches_defaults() {
        let example: toml::Value = toml::from_str(include_str!("../../nucleus.toml.example")).unwrap();
        let cfg: NeedsYouConfig = example["needs_you"].clone().try_into().unwrap();
        assert_eq!(cfg, NeedsYouConfig::default());
        let empty: NeedsYouConfig = toml::from_str("").unwrap();
        assert_eq!(empty, NeedsYouConfig::default());
        assert_eq!(empty.time, "09:00");
        assert_eq!(empty.days.len(), 7, "every day, weekends included");
    }

    /// Review L1: a bad `[needs_you]` refuses to load instead of failing at
    /// every tick; L3: the configured texts are capped.
    #[test]
    fn invalid_needs_you_settings_are_refused_at_load() {
        assert!(NeedsYouConfig::default().validate().is_ok());
        let ok = NeedsYouConfig { time: "18:30".into(), days: vec!["Mon".into(), "friday".into()], ..Default::default() };
        assert!(ok.validate().is_ok());
        let off = NeedsYouConfig { daily: false, days: vec![], ..Default::default() };
        assert!(off.validate().is_ok(), "no days is fine while the message is off");
        let bad = |cfg: NeedsYouConfig, want: &str| {
            let e = format!("{:#}", cfg.validate().unwrap_err());
            assert!(e.contains(want), "{e}");
        };
        bad(NeedsYouConfig { time: "9am".into(), ..Default::default() }, "not HH:MM");
        bad(NeedsYouConfig { days: vec!["weekdays".into()], ..Default::default() }, "is not a day");
        bad(NeedsYouConfig { days: vec!["monkey".into()], ..Default::default() }, "is not a day");
        bad(NeedsYouConfig { days: vec![], ..Default::default() }, "days is empty");
        let mut long = NeedsYouConfig::default();
        long.texts.header = "x".repeat(NEEDS_YOU_TEXT_MAX + 1);
        bad(long, "header is 201 characters");
        let mut long = NeedsYouConfig::default();
        long.texts.unreadable = "y".repeat(NEEDS_YOU_TEXT_MAX + 1);
        bad(long, "unreadable is 201");
    }
}

#[cfg(test)]
mod distiller_config_tests {
    use super::*;

    #[test]
    fn new_distiller_shape_loads() {
        // The removed `model` key (ADR-049 C2: no setting outside the table
        // names a model) is ignored in an older file.
        let cfg: DistillerConfig = toml::from_str("cron = \"30 3 * * *\"\nmodel = \"x\"").unwrap();
        assert_eq!(cfg.cron, "30 3 * * *");
    }

    #[test]
    fn empty_distiller_table_uses_defaults() {
        let cfg: DistillerConfig = toml::from_str("").unwrap();
        assert_eq!(cfg.cron, "0 4 * * *");
    }
}

#[cfg(test)]
mod persona_tests {
    use super::*;
    use std::sync::Mutex;

    // Env mutation isn't thread-safe; serialize the persona tests.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn ident(workspace: &std::path::Path) -> Identity {
        Identity {
            user_name: "Alice".into(),
            workspace_root: workspace.to_path_buf(),
            tier2_dir: workspace.to_path_buf(),
        }
    }

    fn tempdir() -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "nucleus-persona-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(p.join("personas")).unwrap();
        p
    }

    #[test]
    fn resolves_with_frontmatter_display_name_and_substitutes_user_name() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = tempdir();
        std::fs::write(
            dir.join("personas/robot.md"),
            "---\ndisplay_name: ROBOT\n---\n\nHello ${USER_NAME}.\n",
        )
        .unwrap();
        std::env::set_var("NUCLEUS_PERSONA_DISCORD", "robot");
        let p = resolve_persona(&ident(&dir), "discord", None).unwrap();
        assert_eq!(p.display_name, "ROBOT");
        assert_eq!(p.body.trim(), "Hello Alice.");
        std::env::remove_var("NUCLEUS_PERSONA_DISCORD");
    }

    #[test]
    fn falls_back_to_slug_when_no_frontmatter() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = tempdir();
        std::fs::write(
            dir.join("personas/assistant.md"),
            "Just a body, no frontmatter.\n",
        )
        .unwrap();
        std::env::set_var("NUCLEUS_PERSONA_WHATSAPP", "assistant");
        let p = resolve_persona(&ident(&dir), "whatsapp", None).unwrap();
        assert_eq!(p.display_name, "assistant");
        assert_eq!(p.body.trim(), "Just a body, no frontmatter.");
        std::env::remove_var("NUCLEUS_PERSONA_WHATSAPP");
    }

    #[test]
    fn errors_when_env_var_missing() {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::remove_var("NUCLEUS_PERSONA_GMAIL");
        let dir = tempdir();
        let err = resolve_persona(&ident(&dir), "gmail", None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("NUCLEUS_PERSONA_GMAIL"), "got: {msg}");
    }

    #[test]
    fn errors_when_persona_file_missing() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = tempdir();
        std::env::set_var("NUCLEUS_PERSONA_DISCORD", "ghost");
        let err = resolve_persona(&ident(&dir), "discord", None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("ghost") && msg.contains("personas"), "got: {msg}");
        std::env::remove_var("NUCLEUS_PERSONA_DISCORD");
    }

    #[test]
    fn context_override_wins_over_venue_default() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = tempdir();
        std::fs::write(dir.join("personas/base.md"), "base body").unwrap();
        std::fs::write(dir.join("personas/dm.md"), "dm body").unwrap();
        std::env::set_var("NUCLEUS_PERSONA_WHATSAPP", "base");
        std::env::set_var("NUCLEUS_PERSONA_WHATSAPP_DM", "dm");
        let p = resolve_persona(&ident(&dir), "whatsapp", Some("dm")).unwrap();
        assert_eq!(p.body.trim(), "dm body");
        assert_eq!(p.display_name, "dm");
        std::env::remove_var("NUCLEUS_PERSONA_WHATSAPP");
        std::env::remove_var("NUCLEUS_PERSONA_WHATSAPP_DM");
    }

    #[test]
    fn context_falls_back_to_venue_default() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = tempdir();
        std::fs::write(dir.join("personas/base.md"), "base body").unwrap();
        std::env::set_var("NUCLEUS_PERSONA_WHATSAPP", "base");
        std::env::remove_var("NUCLEUS_PERSONA_WHATSAPP_DM");
        let p = resolve_persona(&ident(&dir), "whatsapp", Some("dm")).unwrap();
        assert_eq!(p.body.trim(), "base body");
        std::env::remove_var("NUCLEUS_PERSONA_WHATSAPP");
    }

    #[test]
    fn frontmatter_splitter_handles_documents_without_frontmatter() {
        let (fm, rest) = split_frontmatter("just a body\n");
        assert!(fm.is_none());
        assert_eq!(rest, "just a body\n");
    }
}

#[cfg(test)]
mod generations_config_tests {
    use super::*;

    fn root_with(toml: &str) -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("nucleus.toml"), toml).unwrap();
        t
    }

    #[test]
    fn defaults_without_a_table() {
        let t = root_with("");
        let c = load_generations(t.path()).unwrap();
        assert_eq!(c, GenerationsConfig::default());
        assert_eq!(c.window().unwrap().as_secs(), 30 * 60);
        assert_eq!(c.dir_path(t.path()), physical_path(t.path()).join("generations"));
    }

    #[test]
    fn a_dir_that_reaches_target_through_a_symbolic_link_is_refused() {
        // Review M2: a symbolic link alias of target/ passes a lexical check.
        let t = root_with("[generations]\ndir = \"alias/kept\"");
        std::fs::create_dir_all(t.path().join("target/release")).unwrap();
        std::os::unix::fs::symlink(t.path().join("target/release"), t.path().join("alias")).unwrap();
        let e = load_generations(t.path()).unwrap_err();
        assert!(format!("{e:#}").contains("inside target/"), "{e:#}");
        // `..` back out of a missing directory is resolved.
        let p = physical_path(&t.path().join("missing/../target/x"));
        assert!(p.starts_with(physical_path(&t.path().join("target"))), "{}", p.display());
    }

    #[test]
    fn invalid_values_fail_at_load() {
        for bad in [
            "[generations]\ncheck_window = \"30\"",
            "[generations]\ncheck_window = \"0m\"",
            "[generations]\ncheck_window = \"1m\"\ncheck_interval = \"2m\"",
            "[generations]\nalert_channels = [\"discord-home\"]",
            "[generations]\ndir = \"target/generations\"",
            "[generations]\ndir = \"scratch/../target/release/kept\"",
            "[generations]\ndir = \"./target/../target/x\"",
            "[generations]\nchain_max_generations = 1",
            "[generations]\nunknown_key = 1",
        ] {
            assert!(load_generations(root_with(bad).path()).is_err(), "{bad}");
        }
        let ok = load_generations(root_with("[generations]\ncheck_window = \"45s\"\ncheck_interval = \"5s\"").path()).unwrap();
        assert_eq!(ok.window().unwrap().as_secs(), 45);
    }
}

#[cfg(test)]
mod approvals_strict_tests {
    use super::*;

    #[test]
    fn test_approval_authenticator_paths_cannot_point_at_user_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        std::fs::write(
            ws.join("nucleus.toml"),
            "[instance]\ntest = true\n[approvals.dashboard]\npasskey_file = \"/outside/operator-passkeys\"\n",
        ).unwrap();
        let cfg = load_approvals_strict(ws).unwrap();
        let base = ws.join("claude-config/approvals");
        assert_eq!(Path::new(&cfg.dashboard.totp_secret_file), base.join("operator-totp"));
        assert_eq!(Path::new(&cfg.dashboard.passkey_file), base.join("operator-passkeys"));
    }

    /// The logins dashboard's nucleus.toml holds `[approvals]` only: read
    /// strictly, a missing file gives the defaults and an invalid one is an
    /// error (never the defaults, which would hide a typo).
    #[test]
    fn approvals_are_read_alone_and_strictly() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        assert_eq!(load_approvals_strict(ws).unwrap().dashboard.confirmation, "none");
        std::fs::write(
            ws.join("nucleus.toml"),
            "[approvals.dashboard]\nconfirmation = \"totp\"\ntotp_secret_file = \"/var/db/x/totp/operator-totp\"\nsecure_cookie = true\n",
        )
        .unwrap();
        let cfg = load_approvals_strict(ws).unwrap();
        assert_eq!(cfg.dashboard.confirmation, "totp");
        assert_eq!(cfg.dashboard.totp_secret_file, "/var/db/x/totp/operator-totp");
        assert!(cfg.dashboard.secure_cookie);
        std::fs::write(ws.join("nucleus.toml"), "[approvals.dashboard]\nconfirmation = 1\n").unwrap();
        assert!(load_approvals_strict(ws).is_err());
        std::fs::write(ws.join("nucleus.toml"), "not toml [").unwrap();
        assert!(load_approvals_strict(ws).is_err());
        assert_eq!(load_approvals(ws).dashboard.confirmation, "none", "the lenient read falls back");
    }

    /// The rendered template of the logins dashboard is such a file.
    #[test]
    fn the_logins_dashboard_template_reads_as_totp() {
        let dir = tempfile::tempdir().unwrap();
        let text = include_str!("../../tools/broker/logins-dashboard.toml.example").replace("__STATE_DIR__", "/var/db/nucleus-logins-dashboard");
        std::fs::write(dir.path().join("nucleus.toml"), text).unwrap();
        let cfg = load_approvals_strict(dir.path()).unwrap();
        assert_eq!(cfg.dashboard.confirmation, "totp");
        assert_eq!(cfg.dashboard.totp_secret_file, "/var/db/nucleus-logins-dashboard/totp/operator-totp");
    }
}

#[cfg(test)]
mod work_run_settings_tests {
    use super::*;

    #[test]
    fn run_settings_default_and_parse() {
        let w = WorkConfig::default();
        assert_eq!((w.max_items_per_run, w.max_parallel_items, w.max_fix_rounds), (8, 3, 2));
        let w: WorkConfig = toml::from_str(
            r#"
            max_items_per_run = 4
            [[repos]]
            repo = "acme/widget"
            build_command = "make build"
            test_command = "make test"
            install_paths = ["tools/jobs.toml"]
            allow_merge = true
            [[repos]]
            repo = "acme/other"
            test_command = "make test"
            [[repos]]
            repo = "acme/bare"
            "#,
        )
        .unwrap();
        assert_eq!(w.max_items_per_run, 4);
        let [a, b, c] = &w.repos[..] else { panic!() };
        assert_eq!((a.build_check_command(), a.allow_merge, a.install_paths.as_slice()), (Some("make build"), true, &["tools/jobs.toml".to_string()][..]));
        assert_eq!((b.build_check_command(), b.allow_merge, b.allows_multi_item_plans()), (Some("make test"), false, true));
        assert_eq!((c.build_check_command(), c.allows_multi_item_plans()), (None, false));
    }
    /// Review P6-01: `env_pass` holds names only, and a name of Nucleus, its
    /// bots, GitHub or a credential is refused at load.
    #[test]
    fn env_pass_refuses_reserved_and_credential_names() {
        for ok in ["CARGO_HOME", "SSL_CERT_FILE", "HTTPS_PROXY", "https_proxy", "GOPATH"] {
            assert_eq!(env_pass_refusal(ok), None, "{ok}");
        }
        for bad in [
            "NUCLEUS_WORKSPACE_ROOT", "WHATSAPP_ALLOWED_DM_JIDS", "DISCORD_HOME_CHANNEL_ID", "CLAUDE_CONFIG_DIR", "ANTHROPIC_BASE_URL",
            "GH_HOST", "GITHUB_ACTIONS", "NPM_TOKEN", "AWS_SECRET_ACCESS_KEY", "DB_PASSWORD", "API_KEY", "SSH_AUTH_SOCK_KEY", "1ABC", "A-B", "",
        ] {
            assert!(env_pass_refusal(bad).is_some(), "{bad}");
        }
        let mut w = WorkConfig::default();
        w.repos.push(WorkRepo {
            repo: "acme/widget".into(),
            default_branch: None,
            test_command: None,
            build_command: None,
            install_paths: vec![],
            allow_merge: false,
            pr_issue_keyword: "Closes".into(),
            env_pass: vec!["CARGO_HOME".into()],
            live_paths: vec![],
            allow_binary_files: false,
            requires: vec![],
            sandbox_read_paths: vec![],
            sandbox_network: false,
            allow_unsandboxed_commands: false,
            migration_paths: None,
        });
        w.validate().unwrap();
        // Review P10-04: allow_merge needs the installation inputs listed.
        w.repos[0].allow_merge = true;
        assert!(w.validate().unwrap_err().to_string().contains("install_paths"));
        w.repos[0].install_paths = vec!["tools/**".into()];
        // Review S-10: and migration_paths set explicitly ([] states none).
        assert!(w.validate().unwrap_err().to_string().contains("migration_paths"));
        w.repos[0].migration_paths = Some(vec![]);
        w.validate().unwrap();
        w.repos[0].env_pass.push("NPM_TOKEN".into());
        let e = w.validate().unwrap_err().to_string();
        assert!(e.contains("acme/widget") && e.contains("NPM_TOKEN"), "{e}");
    }

    /// Review P6-02: a blank build command is absent, so the test command is
    /// the build check.
    #[test]
    fn a_blank_build_command_falls_back_to_the_test_command() {
        let repo = |b: Option<&str>, t: Option<&str>| WorkRepo {
            repo: "acme/widget".into(),
            default_branch: None,
            test_command: t.map(str::to_string),
            build_command: b.map(str::to_string),
            install_paths: vec![],
            allow_merge: false,
            pr_issue_keyword: "Closes".into(),
            env_pass: vec![],
            live_paths: vec![],
            allow_binary_files: false,
            requires: vec![],
            sandbox_read_paths: vec![],
            sandbox_network: false,
            allow_unsandboxed_commands: false,
            migration_paths: None,
        };
        for b in [None, Some(""), Some("   "), Some("\t\n")] {
            assert_eq!(repo(b, Some(" make test ")).build_check_command(), Some("make test"), "{b:?}");
        }
        assert_eq!(repo(Some(" make build "), Some("make test")).build_check_command(), Some("make build"));
        assert_eq!(repo(Some(" "), Some(" ")).build_check_command(), None);
        assert!(!repo(Some(" "), None).allows_multi_item_plans());
    }

}

#[cfg(test)]
mod f_d_tests {
    use super::*;

    /// F-D (takeover acceptance preparation): `[swarm] key_file`'s default
    /// (also the example's literal) is under `~/.config/nucleus`, which the
    /// shared-folders rule refuses in a test instance; there the default is
    /// under the instance's own prefix folder. A live instance and an
    /// explicit other path keep what they say.
    #[test]
    fn f_d_the_report_keys_default_is_the_test_instances_own() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        std::fs::write(ws.join(".env"), "NUCLEUS_LAUNCHD_PREFIX=test.fd\n").unwrap();
        let toml = |extra: &str, test: bool| format!("[swarm]\nenabled = false\n{extra}\n[instance]\ntest = {test}\n");
        let key = |text: String| {
            std::fs::write(ws.join("nucleus.toml"), text).unwrap();
            load_swarm(ws).unwrap().0.key_file
        };
        if std::env::var_os("NUCLEUS_LAUNCHD_PREFIX").is_none() {
            assert_eq!(key(toml("", true)), "~/.config/test.fd/swarm/report.key");
            assert_eq!(key(toml("key_file = \"~/.config/nucleus/swarm/report.key\"", true)), "~/.config/test.fd/swarm/report.key");
        }
        assert_eq!(key(toml("", false)), "~/.config/nucleus/swarm/report.key", "a live instance");
        assert_eq!(key(toml("key_file = \"/srv/k\"", true)), "/srv/k", "an explicit path");
        assert_eq!(key_file_for_prefix("~/.config/nucleus/swarm/report.key", Some("test.fd")), "~/.config/test.fd/swarm/report.key");
        assert_eq!(key_file_for_prefix("~/.config/nucleus/swarm/report.key", Some("nucleus")), "~/.config/nucleus/swarm/report.key", "no valid prefix: unchanged (the check refuses it)");
    }
}

#[cfg(test)]
mod lenient_tests {
    //! F-S after the third upgrade: a process that only supervises reads a
    //! newer build's settings file.
    use super::*;

    const EXAMPLE: &str = include_str!("../../nucleus.toml.example");

    fn with_new_keys() -> String {
        // Keys a newer build might add, in a nested table and at the top.
        EXAMPLE.replacen("[swarm]\n", "[swarm]\nkey_of_a_newer_build = \"2m\"\n", 1)
            + "\n[generations]\nnewer_window_key = 3\n[table_of_a_newer_build]\nx = 1\n"
    }

    #[test]
    fn fs_the_full_settings_load_leniently_and_name_what_they_ignore() {
        let text = with_new_keys();
        // The strict reader refuses the file, as an older supervisor did.
        let strict: Result<TomlConfig, _> = figment::Figment::new().merge(<figment::providers::Toml as figment::providers::Format>::string(&text)).extract();
        assert!(format!("{}", strict.unwrap_err()).contains("unknown field"));
        let (cfg, ignored) = extract_ignoring_unknown::<TomlConfig>(&text, None).unwrap();
        assert!(ignored.contains(&"swarm.key_of_a_newer_build".to_string()), "{ignored:?}");
        assert!(ignored.contains(&"generations.newer_window_key".to_string()), "{ignored:?}");
        // A new top-level table was always tolerated (TomlConfig keeps no
        // list of its tables), so it is not among the dropped keys.
        assert_eq!(ignored.len(), 2, "{ignored:?}");
        let (plain, none) = extract_ignoring_unknown::<TomlConfig>(EXAMPLE, None).unwrap();
        assert!(none.is_empty(), "{none:?}");
        assert_eq!(cfg.swarm, plain.swarm, "the known keys are read as before");
        // Another error is still an error.
        let wrong = EXAMPLE.replacen("report_every = \"5s\"", "report_every = 5", 1);
        assert_ne!(wrong, EXAMPLE);
        assert!(extract_ignoring_unknown::<TomlConfig>(&wrong, None).is_err());
        assert!(extract_ignoring_unknown::<TomlConfig>("not = [toml", None).is_err());
    }

    #[test]
    fn fs_the_supervisors_generations_table_ignores_keys_of_a_newer_build() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("nucleus.toml"), "[generations]\ncheck_window = \"20m\"\nnewer_window_key = 3\n[swarm]\nclone_failing_after = \"2m\"\n").unwrap();
        assert!(load_generations(d.path()).is_err(), "the install's strict read still refuses a typo");
        let g = load_generations_lenient(d.path()).unwrap();
        assert_eq!(g.check_window, "20m");
        std::fs::write(d.path().join("nucleus.toml"), "[swarm]\nx = 1\n").unwrap();
        assert_eq!(load_generations_lenient(d.path()).unwrap(), GenerationsConfig::default());
        std::fs::write(d.path().join("nucleus.toml"), "[generations]\ncheck_window = 5\n").unwrap();
        assert!(load_generations_lenient(d.path()).is_err(), "a wrong type is still refused");
    }
}
