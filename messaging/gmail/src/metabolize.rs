//! Daily inbox sweep — spawns a one-shot JARVIS session, has it
//! search / classify / label / trash via the Gmail MCP, then posts a
//! one-line digest to Discord.

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use chrono_tz::Tz;
use croner::Cron;
use nucleus_core::{
    config::{self, Settings},
    diary, discord_sdk,
    session_profile::{ProfileContext, SessionProfile},
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use crate::store;

const AGENT_NAME: &str = "gmail-metabolism";
const DB_PATH: &str = "memory/gmail.db";
/// Max lookback for `newer_than:` Gmail search when no watermark is
/// recorded yet (first run). Older mail is left to manual review — the
/// job is for go-forward metabolism, not historical cleanup.
const FIRST_RUN_LOOKBACK_DAYS: i64 = 1;

/// Subset of the JSON tally JARVIS returns.
#[derive(Debug, Deserialize)]
struct Tally {
    counts: BTreeMap<String, i64>,
    trashed: i64,
    #[serde(default)]
    killlist_candidates: Vec<String>,
}

pub async fn run(settings: &Settings, workspace_root: &Path) -> Result<()> {
    let pool = store::open(&workspace_root.join(DB_PATH)).await?;

    let now = Utc::now();
    let watermark = store::read_watermark(&pool).await?;

    // Cron gate — launchd ticks this binary hourly; the cron decides
    // whether THIS tick should actually do the work. Same pattern as
    // reminders, picked deliberately to avoid `StartCalendarInterval`
    // (the launchd-TZ-bootstrap and codesign-cache pitfalls).
    if !cron_window_open(&settings.gmail.metabolism_cron, watermark, now)? {
        tracing::debug!(
            cron = %settings.gmail.metabolism_cron,
            ?watermark,
            "metabolism: cron window not open this tick; exiting"
        );
        return Ok(());
    }

    let lookback_from = watermark.unwrap_or_else(|| {
        now - ChronoDuration::days(FIRST_RUN_LOOKBACK_DAYS)
    });
    let killlist = store::killlist(&pool).await?;

    tracing::info!(
        watermark = %lookback_from.to_rfc3339(),
        killlist_size = killlist.len(),
        "metabolism: starting JARVIS run"
    );

    let persona = config::resolve_persona(&settings.identity, "gmail", None)
        .context("resolving Gmail persona (ADR-009)")?;
    // ${GMAIL_ACCOUNT} substitution stays here — resolve_persona handles only
    // ${USER_NAME}; per-venue placeholders remain venue-local.
    let persona = config::substitute_gmail(&persona.body, &settings.gmail);

    let prompt = build_prompt(&lookback_from, &killlist, &settings.gmail.account);

    // ADR-049 S6: the sweep session (its mail actions run inside it; its
    // start and prompt take their own permits, package S3), then each
    // killlist promotion, the watermark and the digest run only while this
    // node holds a control permit.
    if !nucleus_core::swarm::gate::unit_continues(workspace_root, "gmail-metabolism") {
        return Ok(());
    }

    // ADR-020: one_shot_mcp pre-approves the Gmail MCP tools JARVIS needs to
    // do the sweep without per-call classifier prompting — list + read +
    // label ops are all expected; without this the run stalls on the first
    // mutation. Generous ceiling: bulk classification can run minutes;
    // idempotent — on timeout the watermark stays put and the next 5am cron
    // retries. This path also gains await_turn_complete for agentic
    // multi-step classification. tmux session is the venue (Rule 7 /
    // ADR-016); JARVIS is the persona, resolved via NUCLEUS_PERSONA_GMAIL above.
    let outcome = SessionProfile::one_shot_mcp(
        &ProfileContext {
            workspace_root,
            claude: &settings.claude,
            tmux_session: "nucleus-gmail",
            agent_label: "gmail-metabolism",
        },
        vec![
            "mcp__claude_ai_Gmail__list_labels".into(),
            "mcp__claude_ai_Gmail__create_label".into(),
            "mcp__claude_ai_Gmail__search_threads".into(),
            "mcp__claude_ai_Gmail__get_thread".into(),
            "mcp__claude_ai_Gmail__label_thread".into(),
            "mcp__claude_ai_Gmail__unlabel_thread".into(),
        ],
    )
    .system_prompt(persona)
    .window_name("metabolism")
    .max_wait(Duration::from_secs(60 * 8))
    .run_one_shot(&prompt)
    .await
    .context("JARVIS metabolism turn")?;
    let raw = outcome.reply;

    let tally = parse_tally(&raw).with_context(|| {
        format!("could not parse JARVIS tally from reply: {raw}")
    })?;
    let Some(promoted) = finish(&pool, workspace_root, settings.gmail.killlist_auto_promote_threshold as i64, &tally, now).await? else {
        return Ok(());
    };
    if !nucleus_core::swarm::gate::unit_continues(workspace_root, "gmail-metabolism") {
        return Ok(());
    }
    post_digest(settings, workspace_root, &tally).await?;

    let _ = diary::record_observation(
        workspace_root,
        AGENT_NAME,
        "fired",
        &format!(
            "metabolized {} threads ({} trashed); promoted {} sender(s)",
            tally.counts.values().sum::<i64>(),
            tally.trashed,
            promoted
        ),
        diary::Tag::Routine,
    );
    Ok(())
}

/// After the sweep session: each killlist promotion and the watermark, each
/// only while this node holds a control permit (ADR-049 S6). `None`: the
/// permit ended; nothing more runs (no watermark, no digest). Else the
/// number of senders promoted.
async fn finish(pool: &sqlx::SqlitePool, workspace_root: &Path, threshold: i64, tally: &Tally, now: chrono::DateTime<Utc>) -> Result<Option<usize>> {
    // Promote candidates whose junk-hit counter has crossed the threshold.
    let mut promoted: Vec<String> = Vec::new();
    for sender in &tally.killlist_candidates {
        if !nucleus_core::swarm::gate::unit_continues(workspace_root, "gmail-metabolism") {
            return Ok(None);
        }
        let hits = store::bump_junk_hit(pool, sender).await?;
        if hits >= threshold {
            let promoted_now = store::killlist_add(pool, sender, Some(&format!("auto-promoted after {hits} junk hits")), "classifier").await?;
            if promoted_now {
                promoted.push(sender.clone());
            }
        }
    }
    if !nucleus_core::swarm::gate::unit_continues(workspace_root, "gmail-metabolism") {
        return Ok(None);
    }
    // Watermark advance — only on a clean parse; partial JARVIS runs
    // (timeout / parse-failure) leave the watermark in place so the
    // next tick re-scans the same window.
    store::write_watermark(pool, now).await?;
    if !promoted.is_empty() {
        tracing::info!(?promoted, "metabolism: promoted senders to killlist");
    }
    Ok(Some(promoted.len()))
}

/// True when the next match of `cron_expr` after the prior watermark
/// (or 48h ago, if there's no prior run) is now in the past. This is
/// the same fire-late behavior the reminders ticker uses.
fn cron_window_open(
    cron_expr: &str,
    watermark: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let tz = nucleus_tz();
    let baseline = watermark.unwrap_or(now - ChronoDuration::hours(48));
    let parsed = Cron::from_str(cron_expr)
        .map_err(|e| anyhow!("invalid metabolism_cron {:?}: {e}", cron_expr))?;
    let local = baseline.with_timezone(&tz);
    let next = parsed
        .find_next_occurrence(&local, false)
        .map_err(|e| anyhow!("metabolism_cron has no next match: {e}"))?;
    Ok(next.with_timezone(&Utc) <= now)
}

fn nucleus_tz() -> Tz {
    let candidates = [std::env::var("NUCLEUS_TZ").ok(), std::env::var("TZ").ok()];
    for c in candidates.iter().flatten() {
        if c.is_empty() {
            continue;
        }
        if let Ok(tz) = c.parse::<Tz>() {
            return tz;
        }
    }
    chrono_tz::America::Sao_Paulo
}

fn build_prompt(watermark: &DateTime<Utc>, killlist: &[String], account: &str) -> String {
    let killlist_json = serde_json::to_string(killlist).unwrap_or_else(|_| "[]".into());
    // Gmail search has no timestamp form of `newer_than:` (it takes
    // durations like `2d`); `after:` accepts epoch seconds, which keeps
    // the watermark precise. Feeding the RFC3339 string made the search
    // return empty and JARVIS improvise (observed 2026-06-11, surfaced by
    // the ADR-020 monitors).
    let epoch = watermark.timestamp();
    format!(
        r#"Run today's inbox metabolism on {account}.

LOOKBACK
  Walk every UNREAD thread received after {watermark_human} — in Gmail
  search terms: `after:{epoch}` (epoch seconds; Gmail accepts this form).

LABEL TAXONOMY (pick exactly one per thread, create them if missing)
  nucleus/transactional       receipts, 2FA, order confirmations
  nucleus/newsletter/keep     high-signal newsletters worth reading
  nucleus/newsletter/skim     low-priority newsletters
  nucleus/human               from an actual person, not a domain
  nucleus/junk                mass-sent marketing / spam shape
  nucleus/review              you're uncertain — let me decide
  nucleus/unsubscribed        receipt of List-Unsubscribe action
If `mcp__claude_ai_Gmail__create_label` rejects nested names with `/`, fall
back to flat names like `nucleus-newsletter-keep` and use those throughout.

WORKFLOW
  1. Use `mcp__claude_ai_Gmail__list_labels` to see what already exists; create
     any taxonomy labels that are missing via `mcp__claude_ai_Gmail__create_label`.
  2. Use `mcp__claude_ai_Gmail__search_threads` with query
     `is:unread after:{epoch}` to enumerate threads.
  3. For each thread, fetch its top-level details with
     `mcp__claude_ai_Gmail__get_thread`, classify into ONE label, and apply
     via `mcp__claude_ai_Gmail__label_thread`.
  4. TRASH (apply system label `TRASH` via `mcp__claude_ai_Gmail__label_thread`)
     when EITHER:
       a) the From-address is in this kill-list: {killlist_json}
       b) classification is `nucleus/junk` AND your confidence is high
     Senders you marked junk that are NOT in the kill-list go in
     `killlist_candidates` so the loop can auto-promote repeat offenders.

OUTPUT (REPLY WITH ONLY THIS JSON, NO PROSE, NO MARKDOWN FENCES)
  {{
    "counts": {{
      "transactional": N,
      "newsletter/keep": N,
      "newsletter/skim": N,
      "human": N,
      "junk": N,
      "review": N,
      "unsubscribed": N
    }},
    "trashed": N,
    "killlist_candidates": ["sender@example.com", ...]
  }}

If zero unread threads matched, return all-zero counts. Do not invent counts.
"#,
        account = account,
        watermark_human = watermark.to_rfc3339(),
        epoch = epoch,
        killlist_json = killlist_json,
    )
}

fn parse_tally(raw: &str) -> Result<Tally> {
    // JARVIS may bracket the JSON in fences or stray prose. Slice the
    // outermost balanced object.
    let cleaned = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    let start = cleaned
        .find('{')
        .ok_or_else(|| anyhow!("no JSON object in reply"))?;
    let end = cleaned
        .rfind('}')
        .ok_or_else(|| anyhow!("no closing brace in reply"))?;
    let slice = &cleaned[start..=end];
    let tally: Tally = serde_json::from_str(slice)
        .with_context(|| format!("parsing tally JSON slice: {slice}"))?;
    Ok(tally)
}

async fn post_digest(settings: &Settings, workspace_root: &Path, tally: &Tally) -> Result<()> {
    if settings.discord.home_channel_id.is_empty() {
        tracing::warn!("DISCORD_HOME_CHANNEL_ID not set; skipping digest");
        return Ok(());
    }

    let total: i64 = tally.counts.values().sum();
    if total == 0 && tally.trashed == 0 {
        tracing::info!("metabolism: nothing to report; skipping digest");
        return Ok(());
    }

    // One-line digest per ADR — mention the user only if any human mail landed.
    let human = tally.counts.get("human").copied().unwrap_or(0);
    let prefix = if human > 0 {
        settings
            .discord
            .allowed_user_ids
            .first()
            .map(|id| format!("<@{}> ", id))
            .unwrap_or_default()
    } else {
        String::new()
    };

    let parts: Vec<String> = ["transactional", "newsletter/keep", "newsletter/skim", "human", "junk", "review", "unsubscribed"]
        .iter()
        .filter_map(|key| {
            let n = tally.counts.get(*key).copied().unwrap_or(0);
            (n > 0).then(|| format!("{n} {key}"))
        })
        .collect();
    let body_summary = if parts.is_empty() {
        "no unread mail".to_string()
    } else {
        parts.join(", ")
    };
    let trashed_suffix = if tally.trashed > 0 {
        format!(" → {} trashed", tally.trashed)
    } else {
        String::new()
    };

    let body = format!(
        "{}▸ overnight email: {}{}",
        prefix, body_summary, trashed_suffix
    );
    discord_sdk::send_announcement(workspace_root, &settings.discord.home_channel_id, &body)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod unit_permit_tests {
    use super::*;

    /// ADR-049 S6: a pass whose control permit ends between two units stops
    /// before the second: the first sender is counted, the second not, and
    /// the watermark is not advanced.
    #[tokio::test]
    async fn a_pass_whose_permit_ends_stops_before_its_next_unit() {
        use nucleus_core::swarm::{gate::unit_hook, test_support};
        let _serial = unit_hook::serial();
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let pool = store::open(&ws.join("memory/gmail.db")).await.unwrap();
        test_support::set_gate(ws, test_support::PRIMARY, "");
        unit_hook::set(ws, |ws, n| {
            if n == 1 {
                test_support::set_gate(ws, test_support::Gate::NotPrimary, "");
            }
        });
        let tally = Tally { counts: BTreeMap::new(), trashed: 0, killlist_candidates: vec!["a@example.com".into(), "b@example.com".into()] };
        let out = finish(&pool, ws, 1, &tally, Utc::now()).await.unwrap();
        unit_hook::clear();
        assert_eq!(out, None, "stopped");
        let hits: Vec<(String, i64)> = sqlx::query_as("SELECT email, junk_hits FROM sender_hits ORDER BY email").fetch_all(&pool).await.unwrap();
        assert_eq!(hits, vec![("a@example.com".to_string(), 1)], "the second sender is not counted");
        assert_eq!(store::read_watermark(&pool).await.unwrap(), None, "no watermark");
    }
}
