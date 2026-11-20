//! `nucleus usage` — usage accounting (ADR-034).
//!
//!   nucleus usage refresh           # ingest new transcript bytes (incremental)
//!   nucleus usage refresh --full    # re-read every transcript from the start
//!   nucleus usage report --days 30  # totals, top projects, models, agents
//!   nucleus usage limits            # the newest weekly-limit reading and its age
//!
//! `usage limit-reading --workspace <root>` (hidden) is the status line
//! command of every session Nucleus starts (ADR-049 C4, `usage::limits`):
//! it writes a reading file and prints the operator's own status line.
//!
//! `refresh` is the only writer of `memory/usage.db`; the dashboard spawns
//! it and the distiller runs it daily. A second concurrent refresh exits
//! with an error instead of writing.

use crate::usage;
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "usage", about = "Token and estimated-cost accounting for Claude Code and Codex sessions (ADR-034)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Ingest new transcript data into memory/usage.db.
    Refresh {
        /// Re-read every file from the start (idempotent; slow).
        #[arg(long)]
        full: bool,
    },
    /// Print totals for a range.
    Report {
        /// Days back from today, 0 = all time.
        #[arg(long, default_value_t = 30)]
        days: u32,
        /// Rows per table.
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// Tool filter: all, claude or codex.
        #[arg(long, default_value = "all")]
        vendor: String,
    },
    /// The Claude subscription's weekly limit (from the status line of the
    /// sessions Nucleus starts): the highest share of the current period,
    /// its reset, and the newest reading's age.
    Limits {
        #[arg(long)]
        json: bool,
        /// Remove the stored readings of the period not yet over (a false
        /// high value) and set the period's anchor to `--anchor`. The
        /// operator's terminal only.
        #[arg(long)]
        forget_period: bool,
        /// With --forget-period: the weekly reset (Unix seconds) every
        /// later period is computed from; read it from Claude Code's own
        /// /status (review DG-1: no reading file sets it).
        #[arg(long)]
        anchor: Option<i64>,
    },
    /// The status line command of the sessions Nucleus starts: reads the
    /// status line input on stdin, writes one reading file, prints the
    /// operator's own status line (or a fixed text). Never fails.
    #[command(hide = true)]
    LimitReading {
        /// The Nucleus workspace whose `memory/usage-limits/` gets the file.
        #[arg(long)]
        workspace: PathBuf,
    },
}

fn tok(n: i64) -> String {
    let f = n as f64;
    if f >= 1e9 {
        format!("{:.2}B", f / 1e9)
    } else if f >= 1e6 {
        format!("{:.1}M", f / 1e6)
    } else if f >= 1e3 {
        format!("{:.1}k", f / 1e3)
    } else {
        n.to_string()
    }
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    if let Cmd::LimitReading { workspace } = &cli.cmd {
        // Runs inside every session, many times: no logging (its stdout is
        // the status line), no settings, no database.
        let input = usage::limits::read_input();
        print!("{}", usage::limits::status_line(workspace, &input, chrono::Utc::now()));
        return Ok(());
    }
    crate::init_tracing();
    let settings = crate::config::Settings::load().context("loading settings")?;
    let root = settings.workspace_root()?;
    match cli.cmd {
        Cmd::LimitReading { .. } => {}
        Cmd::Limits { json, forget_period: true, anchor } => {
            let caller = crate::caller::detect(&root).await?;
            if !caller.is_human_terminal() {
                anyhow::bail!("only the operator at a terminal may forget the readings (caller: {:?})", caller.role);
            }
            let Some(anchor) = anchor else {
                anyhow::bail!(
                    "give --anchor <the weekly reset as Unix seconds>, read from Claude Code's /status; every later period is computed from it (no reading file sets it)"
                );
            };
            let _lock = usage::RefreshLock::acquire(&root).await?;
            let pool = usage::open(&root).await?;
            let n = usage::limits::forget_period_with_anchor(&pool, usage::limits::PROVIDER_CLAUDE, chrono::Utc::now(), anchor).await?;
            println!("removed {n} reading(s) of the current period; the anchor is {anchor}{}", if json { "" } else { "" });
        }
        Cmd::Limits { json, .. } => limits_cmd(&root, json).await?,
        Cmd::Refresh { full } => {
            let s = usage::refresh(&root, &settings.usage, usage::RefreshOptions { full }).await?;
            println!(
                "usage refresh: {} files seen, {} read ({:.1} MB), {} records, {} sessions labeled, \
                 {} cost-state runs ({} repeating an earlier run; ${:.2} Claude Code estimate, table drift ${:+.2}), {:.1}s",
                s.files_seen,
                s.files_read,
                s.bytes_read as f64 / 1e6,
                s.records,
                s.sessions_labeled,
                s.reconcile.runs,
                s.reconcile.carried_runs,
                s.reconcile.cost_state_usd,
                s.reconcile.adjustment_usd,
                s.elapsed.as_secs_f64()
            );
            if s.partial() {
                println!(
                    "PARTIAL: {} file(s) not read, {} malformed usage line(s), {} oversized line(s) skipped",
                    s.files_failed, s.malformed_lines, s.oversized_lines
                );
                for w in &s.warnings {
                    println!("  {w}");
                }
            }
        }
        Cmd::Report { days, top, vendor } => {
            let v = match vendor.as_str() {
                "all" => usage::query::VendorFilter::All,
                "claude" => usage::query::VendorFilter::Claude,
                "codex" => usage::query::VendorFilter::Codex,
                "opencode" => usage::query::VendorFilter::Opencode,
                other => anyhow::bail!("--vendor must be all, claude, codex or opencode (got {other})"),
            };
            let Some(pool) = usage::open_read_only(&root).await? else {
                println!("no usage data yet — run `nucleus usage refresh`");
                return Ok(());
            };
            let sum = usage::query::summary(&pool, days, v).await?;
            println!("range: {} (dollar estimates at API prices; not billing)", sum.range.label);
            for v in &sum.by_vendor {
                if v.vendor == "opencode" {println!("  opencode {} tokens, {} sessions; no dollar estimate",tok(v.totals.tokens),v.sessions);continue;}
                println!(
                    "  {:<7} {:>9} tokens  ${:>10.2}  {} sessions  (cache read {}, unpriced {})",
                    v.vendor,
                    tok(v.totals.tokens),
                    v.totals.cost_usd,
                    v.sessions,
                    tok(v.totals.cache_read),
                    tok(v.totals.unpriced_tokens)
                );
            }
            println!("projects:");
            for p in usage::query::projects(&pool, days, v).await?.iter().take(top) {
                println!(
                    "  {:<28} {:>9}  ${:>10.2}  (claude ${:.2} / codex ${:.2})  {} sessions",
                    p.project,
                    tok(p.totals.tokens),
                    p.totals.cost_usd,
                    p.claude_cost_usd,
                    p.codex_cost_usd,
                    p.sessions
                );
            }
            println!("models:");
            for m in sum.models.iter().take(top) {
                if m.vendor == "opencode" {println!("  opencode {} {} tokens; no dollar estimate",m.model,tok(m.totals.tokens));continue;}
                println!("  {:<6} {:<28} {:>9}  ${:>10.2}", m.vendor, m.model, tok(m.totals.tokens), m.totals.cost_usd);
            }
            let ws = root.to_string_lossy();
            let n = usage::query::nucleus(&pool, days, &ws, v).await?;
            println!("nucleus agents:");
            for a in n.agents.iter().take(top) {
                let unpriced = if a.unpriced_tokens_30d > 0 {
                    format!(" + {} tokens without a price", tok(a.unpriced_tokens_30d))
                } else {
                    String::new()
                };
                println!(
                    "  {:<20} ${:>9.2}  {} sessions  (last 30d ${:.2}{unpriced})",
                    a.agent, a.totals.cost_usd, a.sessions, a.cost_30d
                );
            }
            println!("reminders (last 30 days):");
            for r in n.reminders.iter().take(top) {
                println!(
                    "  #{:<4} {:<32} {} fires  ${:.2}  cron {}",
                    r.reminder_id,
                    r.title.as_deref().unwrap_or("?"),
                    r.sessions_30d,
                    r.cost_30d,
                    r.cron.as_deref().unwrap_or("-")
                );
            }
            let l = usage::query::limits(&pool, days, v).await?;
            println!("limit/error events: {}", l.events.len());
            let third: f64 = sum.by_vendor.iter().map(|v| v.totals.third_party_usd).sum();
            if third > 0.0 {
                let st = usage::query::status(Some(&pool), &root).await?;
                for p in st.prices.iter().filter(|p| p.basis.as_deref() == Some("third-party-estimate")) {
                    println!(
                        "note: ${third:.2} of the totals prices {} at a third-party estimate, not an API list price ({}, retrieved {})",
                        p.model,
                        p.source_url.as_deref().unwrap_or("-"),
                        p.retrieved.as_deref().unwrap_or("-")
                    );
                }
            }
        }
    }
    Ok(())
}

async fn limits_cmd(root: &std::path::Path, json: bool) -> Result<()> {
    use usage::limits;
    let pending = limits::pending_files(root);
    let (latest, period, probe) = match usage::open_read_only(root).await? {
        Some(pool) => {
            let l = limits::current(&pool, limits::PROVIDER_CLAUDE, chrono::Utc::now()).await?;
            let p = limits::period(&pool, limits::PROVIDER_CLAUDE).await?;
            let pr = usage::guard::last_probe(&pool).await?;
            pool.close().await;
            (l, p, pr)
        }
        None => (None, None, None),
    };
    // The usage guard's view of the same value (ADR-049 C5), with the
    // cause of a probe that gave no reading.
    let now = chrono::Utc::now();
    let guard = usage::guard::verdict_at(root, now).await.map(|(cfg, v)| (cfg.max_reading_age_minutes, v));
    if json {
        let g = match &guard {
            Ok((max_age, v)) => serde_json::json!({ "holds": v.holds(), "text": v.text(), "max_reading_age_minutes": max_age,
                "period_resets_at": period.map(|p| p.0), "ignored_readings": period.map(|p| p.1),
                "last_probe": probe.as_ref().map(|p| serde_json::json!({"started_at": p.0, "outcome": p.1, "cause": p.2})) }),
            Err(e) => serde_json::json!({ "error": format!("{e:#}") }),
        };
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "latest": latest, "pending_files": pending, "guard": g }))?);
        return Ok(());
    }
    match latest {
        None => println!("no stored reading of the Claude weekly limit"),
        Some(r) => {
            let tz = crate::claude_session::nucleus_tz();
            let read = chrono::DateTime::parse_from_rfc3339(&r.read_at).map(|t| t.with_timezone(&chrono::Utc)).ok();
            let age = read.map(|t| format_age(now - t)).unwrap_or_else(|| "unknown".into());
            let reset = chrono::DateTime::<chrono::Utc>::from_timestamp(r.resets_at, 0)
                .map(|t| t.with_timezone(&tz).format("%Y-%m-%d %H:%M %Z").to_string())
                .unwrap_or_else(|| r.resets_at.to_string());
            println!("Claude weekly limit: {:.0}% used (the highest reading of the period), resets {reset}", r.used_percent);
            if let (Some(p), Some(at)) = (r.five_hour_percent, r.five_hour_resets_at) {
                let at = chrono::DateTime::<chrono::Utc>::from_timestamp(at, 0)
                    .map(|t| t.with_timezone(&tz).format("%Y-%m-%d %H:%M %Z").to_string())
                    .unwrap_or_default();
                println!("5-hour window: {p:.0}% used, resets {at}");
            }
            println!("newest reading {age} ago ({})", r.read_at);
        }
    }
    match &guard {
        Ok((max_age, usage::guard::Verdict::Unknown { age_minutes, cause })) => {
            let age = age_minutes.map(|a| format!("the newest is {}", usage::guard::age_words(a))).unwrap_or_else(|| "none stored".into());
            println!("usage guard: no recent reading ({age}; it needs one at most {max_age} min old): run builders on the guarded provider wait");
            if let Some(c) = cause {
                println!("the last usage probe gave no reading: {}", c.text());
            }
        }
        Ok((_, v @ usage::guard::Verdict::Over { .. })) => println!("usage guard: {}", v.text()),
        Ok((_, v)) => println!("usage guard: {}", v.text()),
        Err(e) => println!("usage guard: [usage.guard] is refused: {e:#}"),
    }
    if let Some((_, ignored)) = period.filter(|p| p.1 > 0) {
        println!("{ignored} reading(s) with a different reset time ignored (the period is established; `--forget-period` from your terminal resets it)");
    }
    if let Some((at, outcome, _)) = &probe {
        println!("last usage probe: {at} ({})", outcome.as_deref().unwrap_or("running"));
    }
    if pending > 0 {
        println!("{pending} reading file(s) wait for `nucleus usage refresh`");
    }
    Ok(())
}

fn format_age(d: chrono::Duration) -> String {
    let m = d.num_minutes().max(0);
    if m < 60 {
        format!("{m} min")
    } else if m < 48 * 60 {
        format!("{}h {}min", m / 60, m % 60)
    } else {
        format!("{} days", m / (24 * 60))
    }
}
