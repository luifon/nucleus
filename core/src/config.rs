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
    pub operator_auth: OperatorAuthConfig,
    pub agents: AgentsConfig,
    pub needs_you: NeedsYouConfig,
    pub home: crate::home::HomeConfig,
    /// `[dashboard]`: the operator's local pages (ADR-053).
    pub dashboard: DashboardConfig,
    pub ports: PortsConfig,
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
    // "Blocked" message. Serde ignores the old keys, so a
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

/// Parse a positive duration in seconds, minutes or hours.
pub fn parse_duration(text: &str) -> Result<std::time::Duration> {
    crate::duration::parse(text).map_err(anyhow::Error::msg)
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

/// Read dashboard operator authentication without loading unrelated settings.
pub fn load_operator_auth(workspace_root: &Path) -> Result<OperatorAuthConfig> {
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        operator_auth: OperatorAuthConfig,
        approvals: Option<toml::Value>,
    }
    let path = workspace_root.join("nucleus.toml");
    let mut cfg = match std::fs::read_to_string(&path) {
        Ok(text) => {
            let settings: Partial = toml::from_str(&text)
                .with_context(|| format!("reading {}", path.display()))?;
            warn_removed_dashboard_auth(settings.approvals.as_ref());
            settings.operator_auth
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => OperatorAuthConfig::default(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    configure_operator_auth(workspace_root, &mut cfg);
    Ok(cfg)
}

fn warn_removed_dashboard_auth(approvals: Option<&toml::Value>) {
    if approvals.and_then(|v| v.get("dashboard")).and_then(toml::Value::as_table)
        .is_some_and(|dashboard| !dashboard.is_empty())
    {
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| eprintln!("warning: values in [approvals.dashboard] are no longer read; move dashboard authentication settings to [operator_auth] in nucleus.toml"));
    }
}

fn configure_operator_auth(workspace_root: &Path, cfg: &mut OperatorAuthConfig) {
    crate::operator_auth::passkey::fill_from_public_url(cfg, public_url_of(workspace_root).as_deref());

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

/// ADR-046 "Blocked": when the daily WhatsApp message is due. All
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
            [("header", &self.texts.header), ("continued", &self.texts.continued)]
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
}

impl Default for NeedsYouTexts {
    fn default() -> Self {
        Self {
            header: "📋 Blocked ({count}):".into(),
            continued: "📋 Blocked (continued):".into(),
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

/// Agent profiles, engineers, automatic edits and the track record
/// (ADR-042, `[agents]`). Every number here is a limit code enforces.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AgentsConfig {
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
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            auto_apply_private_skills: false,
            auto_daily_limit: 3,
            auto_max_diff_chars: 2_000,
            codex_bin: "codex".into(),
            opencode_bin: String::new(),
            opencode_sha256: String::new(),
            codex_env: Vec::new(),
            windowless_runners_on_macos: false,
            reviewer_timeout_secs: 600,
        }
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
pub struct OperatorAuthConfig {
    pub reads: DashboardReads,
    /// The methods the operator may confirm with: `totp`, `passkey`, both
    /// (`totp,passkey`), or `none`. A method that is not set up (no TOTP
    /// secret, no registered passkey, no valid relying party) does not
    /// count; with none left every covered route is refused: the
    /// confirmation fails closed.
    pub confirmation: String,
    /// One confirmation unlocks that browser for this many minutes.
    pub unlock_minutes: u32,
    /// The TOTP secret, written by `nucleus operator-auth totp-setup` (mode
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
    /// this many days (`operator_auth::device`); acting still needs the short
    /// unlock.
    pub device_days: u32,
}

impl Default for OperatorAuthConfig {
    fn default() -> Self {
        Self {
            reads: DashboardReads::Open,
            confirmation: "none".into(),
            unlock_minutes: 15,
            totp_secret_file: "~/.config/nucleus/operator-totp".into(),
            secure_cookie: false,
            passkey_file: crate::operator_auth::passkey::DEFAULT_FILE.into(),
            passkey_origin: String::new(),
            passkey_rp_id: String::new(),
            device_days: 30,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PortsConfig {
    pub nucleus_dashboard: u16,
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

/// Accept the retired service entries in existing configuration files.
pub(crate) fn ignore_legacy_services<'de, D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<(), D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer)?;
    static WARN: std::sync::Once = std::sync::Once::new();
    WARN.call_once(|| eprintln!("warning: ignoring legacy [[service]] entries because the service watch was removed"));
    Ok(())
}

/// `[dashboard]` in nucleus.toml (ADR-053).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct DashboardConfig {
    /// `[[dashboard.local_pages]]`: folders of the operator's own static
    /// pages that the dashboard shows in a sandboxed frame. The dashboard
    /// checks each entry when it starts; a wrong entry is reported as not
    /// available and never stops the settings from loading. A value that is
    /// not an array loads as one entry that names the problem.
    #[serde(deserialize_with = "local_pages_lenient")]
    pub local_pages: Vec<LocalPageEntry>,
}

/// `dashboard.local_pages` without failing: an array gives one entry per
/// member ([`LocalPageEntry`] reads each without failing); any other value
/// gives one entry whose `unknown` says what the value is.
fn local_pages_lenient<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Vec<LocalPageEntry>, D::Error> {
    match toml::Value::deserialize(d)? {
        toml::Value::Array(items) => {
            items.into_iter().map(|v| LocalPageEntry::deserialize(v).map_err(serde::de::Error::custom)).collect()
        }
        other => Ok(vec![LocalPageEntry {
            unknown: vec![format!(
                "dashboard.local_pages is a {} and not a list of tables (write each page as [[dashboard.local_pages]])",
                other.type_str()
            )],
            ..Default::default()
        }]),
    }
}

/// One `[[dashboard.local_pages]]` entry as written. A field that is
/// missing or is not a string is `None`, so a wrong entry cannot make the
/// settings fail to load; the dashboard reports it instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LocalPageEntry {
    pub slug: Option<String>,
    pub title: Option<String>,
    pub dir: Option<String>,
    /// What else the entry holds: keys other than `slug`, `title` and
    /// `dir`, a field that is not a string, or an entry that is not a table.
    pub unknown: Vec<String>,
}

impl<'de> Deserialize<'de> for LocalPageEntry {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let value = toml::Value::deserialize(d)?;
        let Some(table) = value.as_table() else {
            return Ok(LocalPageEntry { unknown: vec!["the entry is not a table".into()], ..Default::default() });
        };
        let text = |k: &str| table.get(k).and_then(toml::Value::as_str).map(str::to_string);
        let mut unknown: Vec<String> =
            table.keys().filter(|k| !matches!(k.as_str(), "slug" | "title" | "dir")).map(|k| format!("unknown key {k}")).collect();
        for k in ["slug", "title", "dir"] {
            if table.get(k).is_some_and(|v| !v.is_str()) {
                unknown.push(format!("{k} is not a string"));
            }
        }
        Ok(LocalPageEntry { slug: text("slug"), title: text("title"), dir: text("dir"), unknown })
    }
}

#[derive(Debug, Deserialize)]
struct TomlConfig {
    #[serde(default, rename = "service", deserialize_with = "ignore_legacy_services")]
    _legacy_services: (),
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
    operator_auth: OperatorAuthConfig,
    #[serde(default)]
    agents: AgentsConfig,
    #[serde(default)]
    needs_you: NeedsYouConfig,
    #[serde(default)]
    home: crate::home::HomeConfig,
    #[serde(default)]
    dashboard: DashboardConfig,
    ports: PortsConfig,
    #[serde(default)]
    models: crate::models::ModelsConfig,
}

fn warn_retired_settings(text: &str) {
    let value: toml::Value = match toml::from_str(text) {
        Ok(v) => v,
        // A file that does not parse is reported by the real load.
        Err(_) => return,
    };
    use std::sync::Once;
    static REMOVED_SECTIONS: [(&str, Once); 9] = [
        ("approvals", Once::new()),
        ("sandbox", Once::new()),
        ("checked_output", Once::new()),
        ("instance", Once::new()),
        ("work", Once::new()),
        ("intake", Once::new()),
        ("nodes", Once::new()),
        ("swarm", Once::new()),
        ("vault_sync", Once::new()),
    ];
    for (section, warn) in &REMOVED_SECTIONS {
        if value.get(*section).is_some() {
            warn.call_once(|| eprintln!("warning: ignoring the removed [{section}] section in nucleus.toml"));
        }
    }
    warn_removed_dashboard_auth(value.get("approvals"));
    if value.get("skill_learner").is_some_and(|settings| {
        settings.get("notify").is_some() || settings.get("texts").is_some()
    }) {
        static WARN: Once = Once::new();
        WARN.call_once(|| eprintln!("warning: ignoring the removed skill learner WhatsApp notice settings in nucleus.toml"));
    }
    if value.get("agents").and_then(toml::Value::as_table).is_some_and(|agents| {
        [
            "knowledge_max_chars", "size_review_percent", "auto_apply_operator_session_knowledge",
            "claude_md_max_chars", "session_reviews_per_night", "session_review_idle_mins",
            "session_review_max_chars", "output_check_secs", "session_review_exclude_dirs",
        ].iter().any(|key| agents.contains_key(*key))
    }) {
        static WARN: Once = Once::new();
        WARN.call_once(|| eprintln!("warning: ignoring the removed agent profile settings in nucleus.toml"));
    }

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
            warn_retired_settings(text);
        }

        let (mut toml, ignored): (TomlConfig, Vec<String>) = match (&text, lenient) {
            (Some(text), true) => extract_ignoring_unknown(text, None).context("loading nucleus.toml")?,
            _ => (
                figment::Figment::new()
                    .merge(figment::providers::Toml::file("nucleus.toml"))
                    .extract()
                    .context("loading nucleus.toml")?,
                Vec::new(),
            ),
        };
        let texts = &mut toml.needs_you.texts;
        let default_texts = NeedsYouTexts::default();
        if texts.header == "📋 What needs you ({count}):" {
            texts.header = default_texts.header;
        }
        if texts.continued == "📋 What needs you (continued):" {
            texts.continued = default_texts.continued;
        }
        toml.home.validate()?;

        let identity = Identity {
            user_name: env_required("NUCLEUS_USER_NAME")?,
            workspace_root: PathBuf::from(env_required("NUCLEUS_WORKSPACE_ROOT")?),
            tier2_dir: PathBuf::from(env_required("NUCLEUS_TIER2_DIR")?),
        };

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
        let mut backup = toml.backup;
        backup.repository = env_optional("NUCLEUS_BACKUP_REPOSITORY");
        backup.hdd_uuid = env_optional("NUCLEUS_BACKUP_HDD_UUID");

        let mut operator_auth = toml.operator_auth;
        configure_operator_auth(&identity.workspace_root, &mut operator_auth);
        let generations = toml.generations;
        generations.validate(&identity.workspace_root)?;
        Ok((Settings {
            identity,
            public_urls,
            claude: toml.claude,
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
            operator_auth,
            agents: toml.agents,
            needs_you: toml.needs_you,
            home: toml.home,
            dashboard: toml.dashboard,
            ports: toml.ports,
            models: toml.models,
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
/// steps, tasks, work items) starts with this URL. A session sets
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
mod vault_config_tests {
    use super::*;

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
        long.texts.continued = "y".repeat(NEEDS_YOU_TEXT_MAX + 1);
        bad(long, "continued is 201");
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
mod dashboard_config_tests {
    use super::*;

    /// A wrong `[[dashboard.local_pages]]` entry loads (the dashboard reports
    /// it); through figment, as `Settings::load` reads the file.
    #[test]
    fn a_wrong_local_page_entry_still_loads() {
        use figment::providers::Format;
        let text = "[[dashboard.local_pages]]\nslug = \"a\"\ntitle = \"A\"\ndir = \"/x\"\n\
                    [[dashboard.local_pages]]\nslug = 5\ncolor = \"red\"\n";
        #[derive(Deserialize)]
        struct T {
            dashboard: DashboardConfig,
        }
        let t: T = figment::Figment::new().merge(figment::providers::Toml::string(text)).extract().unwrap();
        let pages = t.dashboard.local_pages;
        assert_eq!(
            pages[0],
            LocalPageEntry { slug: Some("a".into()), title: Some("A".into()), dir: Some("/x".into()), unknown: vec![] }
        );
        assert_eq!(pages[1].slug, None);
        assert_eq!(pages[1].unknown, vec!["unknown key color".to_string(), "slug is not a string".to_string()]);
        let empty: DashboardConfig = toml::from_str("").unwrap();
        assert!(empty.local_pages.is_empty());
    }

    /// `dashboard.local_pages` that is not an array loads as one entry that
    /// names the problem, through figment and through the lenient load.
    #[test]
    fn a_local_pages_value_that_is_not_an_array_still_loads() {
        use figment::providers::Format;
        #[derive(Deserialize)]
        struct T {
            dashboard: DashboardConfig,
        }
        for (value, kind) in [("\"x\"", "string"), ("5", "integer"), ("{ slug = \"a\" }", "table"), ("true", "boolean")] {
            let text = format!("[dashboard]\nlocal_pages = {value}\n");
            let t: T = figment::Figment::new().merge(figment::providers::Toml::string(&text)).extract().unwrap();
            let pages = t.dashboard.local_pages;
            assert_eq!(pages.len(), 1, "{value}");
            assert_eq!(pages[0].slug, None);
            assert!(pages[0].unknown[0].contains(&format!("is a {kind} and not a list of tables")), "{:?}", pages[0].unknown);
            let (t, ignored): (T, Vec<String>) = extract_ignoring_unknown(&text, None).unwrap();
            assert!(ignored.is_empty());
            assert_eq!(t.dashboard.local_pages.len(), 1);
        }
        // An array of mixed members: each one loads.
        let text = "[dashboard]\nlocal_pages = [5, \"x\", { slug = \"a\", title = \"A\", dir = \"/x\" }]\n";
        let t: T = figment::Figment::new().merge(figment::providers::Toml::string(text)).extract().unwrap();
        let pages = t.dashboard.local_pages;
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[0].unknown, vec!["the entry is not a table".to_string()]);
        assert_eq!(pages[2].slug.as_deref(), Some("a"));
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
mod lenient_tests {
    //! F-S after the third upgrade: a process that only supervises reads a
    //! newer build's settings file.
    use super::*;

    const EXAMPLE: &str = include_str!("../../nucleus.toml.example");

    #[test]
    fn legacy_services_are_ignored_when_loading_settings() {
        let text = format!("{EXAMPLE}\n[[service]]\nname = 'old-service'\n[[service]]\ncheck = 'obsolete'\n");
        let cfg: TomlConfig = toml::from_str(&text).unwrap();
        assert!(cfg.generations.window().is_ok());
    }

    fn with_new_keys() -> String {
        // Keys a newer build might add, in a nested table and at the top.
        EXAMPLE.to_owned() + "\n[generations]\nnewer_window_key = 3\n[table_of_a_newer_build]\nx = 1\n"
    }

    #[test]
    fn fs_the_full_settings_load_leniently_and_name_what_they_ignore() {
        let text = with_new_keys();
        // The strict reader refuses the file, as an older supervisor did.
        let strict: Result<TomlConfig, _> = figment::Figment::new().merge(<figment::providers::Toml as figment::providers::Format>::string(&text)).extract();
        assert!(format!("{}", strict.unwrap_err()).contains("unknown field"));
        let (_, ignored) = extract_ignoring_unknown::<TomlConfig>(&text, None).unwrap();
        assert!(ignored.contains(&"generations.newer_window_key".to_string()), "{ignored:?}");
        // A new top-level table was always tolerated (TomlConfig keeps no
        // list of its tables), so it is not among the dropped keys.
        assert_eq!(ignored.len(), 1, "{ignored:?}");
        let (_, none) = extract_ignoring_unknown::<TomlConfig>(EXAMPLE, None).unwrap();
        assert!(none.is_empty(), "{none:?}");
        // Another error is still an error.
        let wrong = format!("{EXAMPLE}\n[generations]\ncheck_window = 5\n");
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
