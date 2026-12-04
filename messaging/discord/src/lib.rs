//! Nucleus Discord bot. Persona is resolved at spawn via
//! `NUCLEUS_PERSONA_DISCORD=<slug>` → `personas/<slug>.md` (see ADR-009).
//!
//! Maintains a per-channel `SessionPool` against long-lived interactive
//! `claude` processes inside tmux. Persona injected via --append-system-prompt
//! at spawn. See ADR-001 (architecture), ADR-003 (security), ADR-004 (diary).
//! Watch live: `tmux attach -t nucleus-discord`.

use anyhow::{Context, Result};
use nucleus_core::{
    claude_session::{AskOptions, SessionPool, StoredSession},
    config::Settings,
    db, diary,
    session_profile::{self, ProfileContext},
};
use serenity::all::{
    Channel, ChannelId, Command, CommandDataOptionValue, CommandInteraction,
    CommandOptionType, CreateCommand, CreateCommandOption, CreateInteractionResponse,
    CreateInteractionResponseFollowup, CreateInteractionResponseMessage, CreateMessage,
    EventHandler, GatewayIntents, Interaction, Message, MessageFlags, Ready, UserId,
};
use serenity::async_trait;
use serenity::client::Client;
use serenity::http::Http;
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The time limit of one post of this bot (package S3: its permit's
/// maximum).
const POST_MAX: std::time::Duration = std::time::Duration::from_secs(20);

/// Package S3: every post of this bot (a message, an interaction response
/// or follow-up, the typing indicator, the slash-command registration)
/// takes a permit immediately before it and runs at most [`POST_MAX`]. A
/// refusal is a `swarm::gate::Waits` error: nothing is posted. Receiving
/// (the gateway connection and reading an arriving message's channel) is
/// package S9's matter, not gated here.
async fn post<T>(ws: &Path, f: impl std::future::Future<Output = serenity::Result<T>>) -> Result<T> {
    use nucleus_core::swarm::gate::{act, Action, ActionKind};
    let permit = act(ws, &Action { kind: ActionKind::DiscordSend, max: POST_MAX })?;
    tokio::time::timeout(permit.max(), f).await.context("the Discord post did not finish within its limit")?.context("discord post")
}

const AGENT_NAME: &str = "discord";
const MAX_DISCORD_CHARS: usize = 2000;
const DB_PATH: &str = "memory/discord.db";

/// Per-message context handed to the worker that calls claude.
struct Job {
    channel_id: ChannelId,
    is_dm: bool,
    author_id: UserId,
    author_name: String,
    prompt: String,
}

struct Handler {
    pool: SqlitePool,
    sessions: Arc<SessionPool>,
    /// Profile-derived per-turn ask options (ADR-020) — interactive pool
    /// semantics (quiescence-based doneness).
    ask_options: AskOptions,
    settings: Settings,
    workspace_root: PathBuf,
    bot_user_id: tokio::sync::OnceCell<UserId>,
    home_channel_id: u64,
}

impl Handler {
    /// True if the message author is in the allowlist.
    fn is_allowed(&self, author: &UserId) -> bool {
        let id = author.get().to_string();
        self.settings.discord.allowed_user_ids.iter().any(|a| a == &id)
    }

    /// Decide whether this message should trigger the bot.
    /// Returns the cleaned prompt (mentions stripped) if so.
    async fn should_handle(&self, msg: &Message, http: &Http) -> Option<(bool, String)> {
        let bot_id = *self.bot_user_id.get()?;
        if msg.author.bot {
            return None;
        }
        if !self.is_allowed(&msg.author.id) {
            return None;
        }

        let is_dm = match msg.channel(http).await {
            Ok(Channel::Private(_)) => true,
            _ => false,
        };

        if is_dm {
            if !self.settings.discord.dms_always_respond {
                return None;
            }
            return Some((true, msg.content.clone()));
        }

        // Channel: mention-only when configured.
        if self.settings.discord.mention_only_in_channels {
            let mentioned = msg.mentions.iter().any(|u| u.id == bot_id);
            if !mentioned {
                return None;
            }
        }

        let cleaned = msg
            .content
            .replace(&format!("<@{}>", bot_id.get()), "")
            .replace(&format!("<@!{}>", bot_id.get()), "")
            .trim()
            .to_string();

        Some((false, cleaned))
    }

    /// One turn. Returns whether code added ADR-044 notes to the reply.
    async fn process(&self, http: Arc<Http>, job: Job) -> Result<bool> {
        // One typing indicator (it shows for a few seconds), through the
        // gate; a refusal shows none.
        let _ = post(&self.workspace_root, job.channel_id.broadcast_typing(&http)).await;

        // Persisted session_id for graceful restart — None means first ever
        // message for this channel, so the pool will spawn a fresh session.
        let resume = lookup_session(&self.pool, job.channel_id.get()).await?;
        let chat_key = job.channel_id.get().to_string();

        // Frame the prompt so Claude knows the channel/user context.
        let framed = format!(
            "[Discord {} — from {}]\n\n{}",
            if job.is_dm { "DM".to_string() } else { format!("channel {}", job.channel_id.get()) },
            job.author_name,
            job.prompt
        );

        let result = self
            .sessions
            .ask(&chat_key, &framed, resume.clone(), self.ask_options.clone())
            .await?;

        // Persist (or refresh) the session id so a bot restart can resume.
        save_session(
            &self.pool,
            job.channel_id.get(),
            &result.session_id,
            resume.is_none(),
        )
        .await?;

        let mut noted = false;
        let reply = if result.reply.trim().is_empty() {
            "(no response)".to_string()
        } else {
            // ADR-044: code adds its notes (tool failures the reply does not
            // mention, action statements no store confirms) before it is sent.
            nucleus_core::checked_output::check_reply(
                &self.workspace_root,
                &self.settings.checked_output,
                &nucleus_core::checked_output::ListScope::Operator,
                &result.reply,
                &result.tool_failures,
                result.turn_started,
            )
            .await
        };
        if reply != result.reply && !result.reply.trim().is_empty() {
            noted = true;
        }
        send_chunked(&self.workspace_root, &http, job.channel_id, &reply).await?;

        // Diary auto-append.
        let summary = format!(
            "{} — replied in {:.1}s ({} session {})",
            if job.is_dm { "DM".to_string() } else { format!("#channel {}", job.channel_id.get()) },
            result.elapsed.as_secs_f64(),
            if result.was_cold_spawn { "cold" } else { "warm" },
            result.session_id,
        );
        let _ = diary::record_observation(
            &self.workspace_root,
            AGENT_NAME,
            if job.is_dm { "DM" } else { "channel" },
            &summary,
            diary::Tag::Observation,
        );
        Ok(noted)
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: serenity::client::Context, ready: Ready) {
        let _ = self.bot_user_id.set(ready.user.id);
        tracing::info!(
            "discord: connected as {} (id={}) — guilds={}",
            ready.user.name, ready.user.id.get(), ready.guilds.len()
        );
        // Register global slash commands. Globals can take ~1h to propagate;
        // for instant testing, register per-guild instead.
        let commands = vec![
            CreateCommand::new("status")
                .description("Show Nucleus services status"),
            CreateCommand::new("news")
                .description("Today's notable news items")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::Integer, "limit", "How many to show (default 5)")
                        .required(false),
                ),
            CreateCommand::new("remember")
                .description("Save a fact to long-term shared memory")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "fact", "What to remember")
                        .required(true),
                )
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "kind", "user | feedback | project | reference")
                        .required(false),
                ),
            CreateCommand::new("forget")
                .description("Delete a memory by name")
                .add_option(
                    CreateCommandOption::new(CommandOptionType::String, "name", "Memory name (kebab-case slug)")
                        .required(true),
                ),
        ];
        match post(&self.workspace_root, Command::set_global_commands(&ctx.http, commands)).await {
            Ok(set) => tracing::info!("discord: registered {} global slash commands", set.len()),
            Err(e) => tracing::warn!("discord: slash command registration failed: {}", e),
        }
        let _ = diary::record_observation(
            &self.workspace_root,
            AGENT_NAME,
            "boot",
            &format!("Connected as {} (id={})", ready.user.name, ready.user.id.get()),
            diary::Tag::Routine,
        );
    }

    async fn interaction_create(&self, ctx: serenity::client::Context, interaction: Interaction) {
        let Some(cmd) = interaction.command() else { return; };
        if !self.is_allowed(&cmd.user.id) {
            let _ = post(&self.workspace_root, cmd.create_response(&ctx.http, CreateInteractionResponse::Message(
                CreateInteractionResponseMessage::new()
                    .content(":no_entry: not on the allowlist")
                    .ephemeral(true),
            ))).await;
            return;
        }
        // Defer so we have time to do work.
        if post(&self.workspace_root, cmd.create_response(&ctx.http, CreateInteractionResponse::Defer(
            CreateInteractionResponseMessage::new().ephemeral(true),
        ))).await.is_err_and(|e| nucleus_core::swarm::gate::waits(&e).is_some()) {
            // Package S3: this node may not post; the command is not run.
            return;
        }

        let reply = match cmd.data.name.as_str() {
            "status" => handle_status().await,
            "news" => handle_news(&cmd).await,
            "remember" => handle_remember(&cmd, &self.settings).await,
            "forget" => handle_forget(&cmd).await,
            other => Ok(format!(":question: unknown command `{}`", other)),
        };
        let content = match reply {
            Ok(c) => c,
            Err(e) => format!(":warning: {}", e),
        };
        let _ = post(&self.workspace_root, cmd.create_followup(&ctx.http, CreateInteractionResponseFollowup::new()
            .content(content)
            .flags(MessageFlags::SUPPRESS_EMBEDS)
            .ephemeral(true)
        )).await;
    }

    async fn message(&self, ctx: serenity::client::Context, msg: Message) {
        let Some((is_dm, prompt)) = self.should_handle(&msg, &ctx.http).await else {
            return;
        };
        if prompt.is_empty() {
            return;
        }
        let job = Job {
            channel_id: msg.channel_id,
            is_dm,
            author_id: msg.author.id,
            author_name: msg.author.name.clone(),
            prompt,
        };
        let http = ctx.http.clone();
        let started = chrono::Utc::now().to_rfc3339();
        let result = self.process(http.clone(), job).await;
        // ADR-042 §8: the turn's record for the track record.
        let (ok, noted) = match &result {
            Ok(n) => (true, *n),
            Err(_) => (false, false),
        };
        if let Err(e) = nucleus_core::venue_turns::record(&self.pool, &started, ok, noted).await {
            tracing::warn!(error = ?e, "discord: recording the turn failed");
        }
        match result {
            Ok(_) => {}
            // Package S3: a session start, prompt or post waited at the send
            // gate: no error message is posted.
            Err(e) if nucleus_core::swarm::gate::waits(&e).is_some() => {
                tracing::info!(wait = %format!("{e:#}"), "discord: the turn waits at the send gate");
            }
            Err(e) => {
                tracing::error!(error = ?e, "discord: process failed");
                let err_msg = format!(":warning: handler error:\n```\n{}\n```", e);
                let _ = post(&self.workspace_root, msg.channel_id.say(&http, err_msg)).await;
            }
        }
    }
}

async fn handle_status() -> Result<String> {
    let resp = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()?
        .get("http://127.0.0.1:8090/api/services")
        .send().await?;
    if !resp.status().is_success() {
        return Ok(format!(":warning: dashboard returned {}", resp.status()));
    }
    let services: Vec<nucleus_core::health::Snapshot> = resp.json().await?;
    let mut out = String::from("**nucleus services:**\n```\n");
    for s in services {
        let icon = match s.status {
            nucleus_core::health::Status::Ok => "✓",
            nucleus_core::health::Status::Degraded => "~",
            nucleus_core::health::Status::Down => "✗",
            nucleus_core::health::Status::Unknown => "?",
        };
        out.push_str(&format!("{} {:20} {}\n", icon, s.id, s.message.unwrap_or_default()));
    }
    out.push_str("```");
    Ok(out)
}

fn cmd_string(cmd: &CommandInteraction, name: &str) -> Option<String> {
    cmd.data.options.iter()
        .find(|o| o.name == name)
        .and_then(|o| match &o.value {
            CommandDataOptionValue::String(s) => Some(s.clone()),
            _ => None,
        })
}

fn cmd_int(cmd: &CommandInteraction, name: &str) -> Option<i64> {
    cmd.data.options.iter()
        .find(|o| o.name == name)
        .and_then(|o| match &o.value {
            CommandDataOptionValue::Integer(i) => Some(*i),
            _ => None,
        })
}

async fn handle_news(cmd: &CommandInteraction) -> Result<String> {
    let limit = cmd_int(cmd, "limit").unwrap_or(5).clamp(1, 20);
    let today = chrono::Utc::now().format("%Y-%m-%d");
    let url = format!("http://127.0.0.1:8080/api/items/notable?fetch_date={}&limit={}", today, limit);
    let items: Vec<serde_json::Value> = reqwest::Client::new().get(&url).send().await?.error_for_status()?.json().await?;
    if items.is_empty() {
        return Ok(format!("no notable items in today's fetch ({})", today));
    }
    let mut out = format!("📰 **Top {} notable today ({}):**\n", items.len(), today);
    for it in &items {
        let title = it.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let url = it.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let score = it.get("notable_score").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let reason = it.get("notable_reason").and_then(|v| v.as_str()).unwrap_or("");
        out.push_str(&format!("• [{:.2}] **{}** — {}\n  {}\n", score, title, reason, url));
    }
    Ok(out)
}

async fn handle_remember(cmd: &CommandInteraction, settings: &Settings) -> Result<String> {
    use nucleus_core::memory::{Kind, Memory, promote};
    let fact = cmd_string(cmd, "fact").ok_or_else(|| anyhow::anyhow!("fact required"))?;
    let kind_str = cmd_string(cmd, "kind").unwrap_or_else(|| "reference".into());
    let kind = match kind_str.as_str() {
        "user" => Kind::User,
        "feedback" => Kind::Feedback,
        "project" => Kind::Project,
        _ => Kind::Reference,
    };
    let slug: String = fact.split_whitespace().take(5).collect::<Vec<_>>().join("-")
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-')
        .collect::<String>()
        .to_lowercase();
    let slug = if slug.is_empty() { format!("note-{}", chrono::Utc::now().timestamp()) } else { slug };
    // Sign with the resolved persona display name (ADR-009), never a hardcoded
    // one — this footer is persisted into the Tier-2 memory file.
    let signer = nucleus_core::config::resolve_persona(&settings.identity, "discord", None)
        .map(|p| p.display_name)
        .unwrap_or_else(|_| "nucleus".into());
    let mem = Memory {
        name: slug.clone(),
        description: fact.chars().take(120).collect(),
        kind,
        body: format!("{}\n\n_Saved via /remember by {} at {}._", fact.trim(), signer, chrono::Utc::now().to_rfc3339()),
    };
    let path = promote(&mem)?;
    Ok(format!(":white_check_mark: saved **{}** ({:?}) → `{}`", slug, kind, path.display()))
}

async fn handle_forget(cmd: &CommandInteraction) -> Result<String> {
    let name = cmd_string(cmd, "name").ok_or_else(|| anyhow::anyhow!("name required"))?;
    // forget() removes the file AND its MEMORY.md index line (no dangling link).
    if nucleus_core::memory::forget(&name)? {
        Ok(format!(":wastebasket: removed `{}`", name))
    } else {
        Ok(format!(":question: no memory named `{}`", name))
    }
}

/// Versioned migrations (ADR-020).
pub const MIGRATIONS: &[nucleus_core::migrate::Migration] = &[
    nucleus_core::migrate::Migration {
        version: 1,
        name: "baseline-channel-sessions",
        step: nucleus_core::migrate::Step::Sql(
            r#"
        CREATE TABLE IF NOT EXISTS channel_sessions (
            channel_id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            created_at TEXT NOT NULL,
            last_active TEXT NOT NULL,
            turns INTEGER NOT NULL DEFAULT 0
        )
        "#,
        ),
    },
    // ADR-042 §8: one row per turn, for the agents' track record.
    nucleus_core::migrate::Migration {
        version: 2,
        name: "adr042-venue-turns",
        step: nucleus_core::migrate::Step::Sql(nucleus_core::venue_turns::TABLE_SQL),
    },
];

/// This database and its migrations (ADR-043).
pub const SCHEMA: nucleus_core::migrate::Schema = nucleus_core::migrate::Schema { db: DB_PATH, migrations: MIGRATIONS };

async fn lookup_session(pool: &SqlitePool, channel_id: u64) -> Result<Option<String>> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT session_id FROM channel_sessions WHERE channel_id = ?1",
    )
    .bind(channel_id.to_string())
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(s,)| s))
}

/// Every stored channel session, for the daily compaction.
async fn stored_sessions(pool: &SqlitePool) -> Result<Vec<StoredSession>> {
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT channel_id, session_id, last_active FROM channel_sessions")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(channel, session, last_active)| StoredSession::new(channel, session, &last_active))
        .collect())
}

async fn save_session(pool: &SqlitePool, channel_id: u64, session_id: &str, is_new: bool) -> Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    if is_new {
        sqlx::query(
            r#"INSERT OR REPLACE INTO channel_sessions
               (channel_id, session_id, created_at, last_active, turns)
               VALUES (?1, ?2, ?3, ?3, 1)"#,
        )
        .bind(channel_id.to_string())
        .bind(session_id)
        .bind(&now)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            r#"UPDATE channel_sessions
               SET session_id = ?2, last_active = ?3, turns = turns + 1
               WHERE channel_id = ?1"#,
        )
        .bind(channel_id.to_string())
        .bind(session_id)
        .bind(&now)
        .execute(pool)
        .await?;
    }
    Ok(())
}

async fn send_chunked(ws: &Path, http: &Http, channel: ChannelId, body: &str) -> Result<()> {
    // Suppress URL link previews on every outbound message — they're chat
    // replies, not curated link cards, and embeds 5x the visual size for
    // no benefit.
    let new_msg = |slice: &str| CreateMessage::new()
        .content(slice.to_string())
        .flags(MessageFlags::SUPPRESS_EMBEDS);

    if body.len() <= MAX_DISCORD_CHARS {
        post(ws, channel.send_message(http, new_msg(body))).await.context("discord send_message")?;
        return Ok(());
    }
    let mut start = 0;
    while start < body.len() {
        let mut end = (start + MAX_DISCORD_CHARS).min(body.len());
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        if end < body.len() {
            if let Some(nl) = body[start..end].rfind('\n') {
                end = start + nl + 1;
            }
        }
        post(ws, channel.send_message(http, new_msg(&body[start..end]))).await.context("discord send_message chunked")?;
        start = end;
    }
    Ok(())
}

pub async fn open_store(root: &std::path::Path) -> Result<SqlitePool> {
    let pool = db::open(&root.join(DB_PATH)).await.context("opening discord.db")?;
    nucleus_core::migrate::migrate(&pool, &SCHEMA).await.context("migrating discord.db")?;
    Ok(pool)
}

/// Entry point for this subcommand of the `nucleus` binary. `args` is the
/// full argv for the subcommand, argv[0] included, so clap renders usage
/// under the right name.
pub async fn run(_args: Vec<std::ffi::OsString>) -> Result<()> {
    nucleus_core::init_tracing();
    let settings = Settings::load().context("loading nucleus.toml + .env")?;
    let token = std::env::var("DISCORD_BOT_TOKEN").context("DISCORD_BOT_TOKEN not set")?;

    let workspace_root = settings.workspace_root()?;
    // ADR-049 S7: the bot connects only on the primary; on a worker it
    // waits (it reads the stored answer every `[swarm] role_watch_every`).
    let role = Arc::new(nucleus_core::swarm::switch::RoleWatch::new(&workspace_root));
    wait_until_primary(&role).await;
    let persona = nucleus_core::config::resolve_persona(&settings.identity, "discord", None)
        .context("resolving Discord persona (ADR-009)")?;

    let pool = open_store(&workspace_root).await?;

    // Tear down any leftover tmux session from a previous crash before we
    // create fresh windows for live conversations.
    let _ = tokio::process::Command::new("tmux")
        .args(["kill-session", "-t", "nucleus-discord"])
        .output()
        .await;

    let (pool_config, ask_options) = session_profile::interactive_pool(
        &ProfileContext {
            workspace_root: &workspace_root,
            claude: &settings.claude,
            tmux_session: "nucleus-discord",
            agent_label: "discord",
        },
        persona.body,
        std::time::Duration::from_secs(60 * 60 * 4),
    );
    let sessions = Arc::new(SessionPool::new(pool_config));

    // Background task: reap idle sessions every 30 minutes.
    {
        let sessions = sessions.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60 * 30));
            tick.tick().await; // skip the immediate first tick
            loop {
                tick.tick().await;
                if let Ok(n) = sessions.reap_idle().await {
                    if n > 0 {
                        tracing::info!("discord: reaped {} idle sessions", n);
                    }
                }
            }
        });
    }

    // Background task: daily 04:00 compaction (ADR-025). Every channel
    // session in channel_sessions that was active in the last 24 h is
    // compacted in place: the summary turn goes to the diary, then
    // `/compact` runs in the same session (same session id). The lock under
    // memory/compaction/ makes tools/restart-bots.sh, which runs at the same
    // minute, wait.
    {
        let sessions = sessions.clone();
        let db_pool = pool.clone();
        let root = workspace_root.clone();
        let checked = settings.checked_output.clone();
        tokio::spawn(async move {
            loop {
                let _lock = nucleus_core::compaction_lock::wait_for_daily_compaction(&root, AGENT_NAME).await;
                let stored = match stored_sessions(&db_pool).await {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!("discord: daily compaction: reading channel_sessions failed: {e:#}");
                        continue;
                    }
                };
                let stats = sessions
                    .daily_compact(
                        AGENT_NAME,
                        stored,
                        nucleus_core::compaction_lock::DAILY_COMPACTION_BUDGET,
                        nucleus_core::checked_output::operator_action_list(&root, &checked).await.as_deref(),
                    )
                    .await;
                tracing::info!(
                    "discord: daily compaction done — considered={} compacted={} skipped={} failed={}",
                    stats.considered, stats.compacted, stats.skipped, stats.failed
                );
            }
        });
    }

    let handler = Handler {
        pool,
        sessions,
        ask_options,
        settings: settings.clone(),
        workspace_root,
        bot_user_id: tokio::sync::OnceCell::new(),
        home_channel_id: settings.discord.home_channel_id.parse().unwrap_or_default(),
    };

    let intents = GatewayIntents::GUILDS
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT;

    let mut client = Client::builder(&token, intents)
        .event_handler(handler)
        .await
        .context("building serenity client")?;

    // ADR-049 S7: when this node stops being the primary the bot leaves the
    // gateway within one role read; the process ends and its service
    // manager starts it again, where it waits for the primary role.
    {
        let shards = client.shard_manager.clone();
        let role = role.clone();
        tokio::spawn(async move {
            wait_until_worker(&role).await;
            tracing::info!("discord: this node is not the primary now; leaving the gateway");
            shards.shutdown_all().await;
        });
    }

    tracing::info!("discord: starting up");
    client.start().await.context("running serenity client")?;
    Ok(())
}

/// Wait while this node is a worker (ADR-049 S7).
async fn wait_until_primary(role: &nucleus_core::swarm::switch::RoleWatch) {
    let mut told = false;
    while !role.role().acts() {
        if !told {
            tracing::info!("discord: this node is not the primary; the bot connects only on the primary");
            told = true;
        }
        tokio::time::sleep(role.every()).await;
    }
}

/// Wait until this node is a worker (ADR-049 S7).
async fn wait_until_worker(role: &nucleus_core::swarm::switch::RoleWatch) {
    while role.role().acts() {
        tokio::time::sleep(role.every()).await;
    }
}

#[cfg(test)]
mod role_tests {
    use nucleus_core::swarm::switch::RoleWatch;
    use nucleus_core::swarm::test_support::{self, Gate, PRIMARY};

    /// ADR-049 S7: the bot waits on a worker and connects when the node is
    /// the primary; once connected it leaves when the node is a worker
    /// again (each within one role read).
    #[tokio::test]
    async fn the_bot_connects_only_on_the_primary() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let d = test_support::ws(Gate::NotPrimary);
            let ws = d.path().to_path_buf();
            let role = RoleWatch::new(&ws);
            let waiting = tokio::time::timeout(std::time::Duration::from_millis(300), super::wait_until_primary(&role)).await;
            assert!(waiting.is_err(), "a worker does not connect");
            test_support::set_gate(&ws, PRIMARY, "");
            super::wait_until_primary(&role).await;
            test_support::set_gate(&ws, Gate::NotPrimary, "");
            super::wait_until_worker(&role).await;
            // [swarm] off: connects at once.
            let off = test_support::ws(Gate::Off);
            super::wait_until_primary(&RoleWatch::new(off.path())).await;
        })
        .await
        .expect("time limit");
    }
}

#[cfg(test)]
mod gate_tests {
    /// Package S3: a post of the Discord bot takes its permit before its
    /// request is made: refused, the request future is never polled; with
    /// `[swarm]` off it runs within its limit.
    #[tokio::test]
    async fn a_post_takes_its_permit_before_the_request() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir().join(format!("nucleus-discord-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        struct D(std::path::PathBuf);
        impl D {
            fn path(&self) -> &std::path::Path {
                &self.0
            }
        }
        impl Drop for D {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let d = D(dir);
        let polled = AtomicBool::new(false);
        let ran = || async { polled.store(true, Ordering::SeqCst); Ok::<_, serenity::Error>(1) };
        assert_eq!(super::post(d.path(), ran()).await.unwrap(), 1, "no nucleus.toml: [swarm] off");
        polled.store(false, Ordering::SeqCst);
        std::fs::write(d.path().join("nucleus.toml"), "[swarm]\nenabled = true\ninternet_probe = \"127.0.0.1:9\"\n[instance]\ntest = true\n").unwrap();
        let e = super::post(d.path(), ran()).await.unwrap_err();
        assert_eq!(nucleus_core::swarm::gate::waits(&e).map(|w| w.refusal.code()), Some("no-answer"));
        assert!(!polled.load(Ordering::SeqCst), "the request was not made");
    }
}
