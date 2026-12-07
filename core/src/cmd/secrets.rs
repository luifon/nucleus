//! `nucleus secrets` — the credential cleanup scan of ADR-045 §5 (ADR-028
//! Gate −1).
//!
//!   nucleus secrets scan                     # read-only scan, writes the report
//!   nucleus secrets show <group> [--scan <id>]   # what is known of a group, never its value
//!   nucleus secrets cleanup [--scan <id>]    # dry-run plan from the operator's marks
//!   nucleus secrets cleanup --apply --bots-stopped [--vault-important]
//!                                            # redact the marked values (operator terminal only)
//!
//! No command prints, logs or stores a credential value. The output files
//! are under `<workspace>/.nucleus/secrets/` (mode 0700).

use crate::credential_scan::{self as secrets, cleanup, fingerprint::Key, scan};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "secrets", about = "Credential cleanup scan (ADR-045 §5): find credentials in transcripts, session indexes, databases and the vault")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Scan the stores read-only and write a report of credential groups
    /// (kinds, lengths, keyed fingerprints, locations; no values) and a
    /// marks template.
    Scan {
        /// Do not read the transcript-like stores (project folders, prompt
        /// histories, Codex sessions, memory notes).
        #[arg(long)]
        no_transcripts: bool,
        /// Do not read the session indexes and the other databases.
        #[arg(long)]
        no_databases: bool,
        /// Do not read the vault.
        #[arg(long)]
        no_vault: bool,
    },
    /// Show what the report knows about a group: label, kinds, length,
    /// character classes, stores, dates and sessions. Never the value.
    /// Refused from a process with an agent session in its ancestry.
    Show {
        group: String,
        /// Scan id (default: the newest report).
        #[arg(long)]
        scan: Option<String>,
    },
    /// Write the cleanup plan for a scan. Refuses unless every group of the
    /// scan is marked important, unimportant or not_secret in its marks
    /// file. Without `--apply` it modifies nothing.
    Cleanup {
        /// Scan id (default: the newest report).
        #[arg(long)]
        scan: Option<String>,
        /// Marks file (default: `marks-<scan id>.toml` next to the report).
        #[arg(long)]
        marks: Option<PathBuf>,
        /// Redact the values of every important and unimportant group in
        /// the transcripts, the session indexes and the databases, in place.
        /// Irreversible. Refused from an agent session.
        #[arg(long)]
        apply: bool,
        /// Confirm the bots and every Claude Code and Codex session are
        /// stopped (required with --apply).
        #[arg(long)]
        bots_stopped: bool,
        /// With --apply: also remove important values from vault notes (after
        /// they are stored in the secret store and rotated).
        #[arg(long)]
        vault_important: bool,
    },
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    secrets::quiet_panics();
    let settings = crate::config::Settings::load().context("loading settings")?;
    let root = settings.workspace_root()?;
    let dir = secrets::private_dir(&root)?;
    let key = Key::load_or_create(&dir)?;
    let env_text = zeroize::Zeroizing::new(std::fs::read_to_string(root.join(".env")).unwrap_or_default());
    let env = scan::EnvValues::from_text(&env_text, &key);
    drop(env_text);
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let all_sources = scan::Sources::discover(&scan::Discover {
        workspace_root: &root,
        home: &home,
        vault: Some(settings.obsidian.vault_dir()),
        tier2: std::env::var_os("NUCLEUS_TIER2_DIR").map(PathBuf::from),
    });
    match cli.cmd {
        Cmd::Scan { no_transcripts, no_databases, no_vault } => {
            let mut sources = all_sources;
            let off = |keep: &dyn Fn(scan::StoreKind) -> bool, sources: &mut scan::Sources| {
                let (kept, dropped): (Vec<_>, Vec<_>) = sources.stores.drain(..).partition(|s| keep(s.kind));
                sources.stores = kept;
                for s in dropped {
                    sources.not_scanned.push(scan::NotScanned { path: s.path.display().to_string(), reason: "left out by a flag".into() });
                }
            };
            let db = |k: scan::StoreKind| matches!(k, scan::StoreKind::SessionIndex | scan::StoreKind::Database);
            if no_transcripts {
                off(&|k| db(k), &mut sources);
            }
            if no_databases {
                off(&|k| !db(k), &mut sources);
            }
            if no_vault {
                if let Some(v) = sources.vault.take() {
                    sources.not_scanned.push(scan::NotScanned { path: v.display().to_string(), reason: "left out by a flag".into() });
                }
            }
            let id = scan::new_scan_id();
            let result = scan::scan(&sources, &env, &key).await?;
            let report = scan::report(&id, &key, &sources, &env, &result);
            let report_path = scan::report_path(&dir, &id)?;
            secrets::write_private(&report_path, &serde_json::to_vec_pretty(&report)?)?;
            let marks_path = scan::marks_path(&dir, &id)?;
            secrets::write_private(&marks_path, scan::marks_template(&report).as_bytes())?;
            let tier = |t: scan::Tier| report.groups.iter().filter(|g| g.tier == t).count();
            println!("scan {id}");
            println!(
                "read: {} stores and {}; {} transcript files ({} lines), {} index rows, {} database values, {} vault files; {} files skipped",
                sources.stores.len(),
                if sources.vault.is_some() { "the vault" } else { "no vault" },
                report.stats.transcript_files,
                report.stats.transcript_lines,
                report.stats.index_rows,
                report.stats.database_rows,
                report.stats.vault_files,
                report.stats.skipped_files
            );
            println!(
                "{} groups: {} need a decision, {} other, {} personal information, {} auto-classified not_secret",
                report.groups.len(),
                tier(scan::Tier::Decision),
                tier(scan::Tier::Review),
                tier(scan::Tier::Pii),
                tier(scan::Tier::Auto)
            );
            let conf = |c: &str| {
                report.groups.iter().filter(|g| g.tier == scan::Tier::Decision && g.confidence.as_deref() == Some(c)).count()
            };
            println!("  decision: {} high confidence, {} medium, {} low", conf("high"), conf("medium"), conf("low"));
            let mut reviews: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
            for g in report.groups.iter().filter(|g| g.tier == scan::Tier::Review) {
                if let Some(r) = &g.review {
                    *reviews.entry(r.as_str()).or_insert(0) += 1;
                }
            }
            for (reason, n) in &reviews {
                println!("  review {reason}: {n}");
            }
            for (reason, n) in &report.auto_counts {
                println!("  auto {reason}: {n}");
            }
            println!("{} credential notes without a located value", report.credential_notes_without_value.len());
            if !report.not_scanned.is_empty() {
                println!("not scanned ({}; see the report):", report.not_scanned.len());
                for n in &report.not_scanned {
                    println!("  {} — {}", n.path, n.reason);
                }
            }
            println!("report: {}", report_path.display());
            println!("marks:  {}", marks_path.display());
            Ok(())
        }
        Cmd::Show { group, scan: scan_id } => {
            let execs = crate::session_ancestry::SessionExecutables::default();
            let chain = crate::session_ancestry::read_chain(&crate::session_ancestry::SystemProcessInfo, std::process::id() as i32);
            if let Some(why) = chain.session_ancestor(&execs) {
                bail!("`secrets show` runs only from the operator's terminal, not from an agent session ({why})");
            }
            let report = load_report(&dir, scan_id)?;
            let Some(g) = report.groups.iter().find(|g| g.id == group) else {
                bail!("scan {} has no group {group}", report.scan_id);
            };
            print!("{}", show_text(g));
            Ok(())
        }
        Cmd::Cleanup { scan: scan_id, marks, apply, bots_stopped, vault_important } => {
            if apply {
                let execs = crate::session_ancestry::SessionExecutables::default();
                let chain = crate::session_ancestry::read_chain(&crate::session_ancestry::SystemProcessInfo, std::process::id() as i32);
                if let Some(why) = chain.session_ancestor(&execs) {
                    bail!("`secrets cleanup --apply` runs only from the operator's terminal, not from an agent session ({why})");
                }
                secrets::redact::require_stopped(bots_stopped)?;
            } else if vault_important || bots_stopped {
                bail!("--bots-stopped and --vault-important go with --apply");
            }
            let report = load_report(&dir, scan_id)?;
            let marks_path = match marks {
                Some(m) => m,
                None => scan::marks_path(&dir, &report.scan_id)?,
            };
            let Ok(marks_text) = std::fs::read_to_string(&marks_path) else {
                bail!("no marks file at {}: mark every group of scan {} first", marks_path.display(), report.scan_id);
            };
            let marks = cleanup::parse_marks(&marks_text, &report)?;
            // The plan reads the stores of this workspace again; it refuses
            // when they are not the ones the scan read.
            let mut sources = all_sources;
            sources.stores.retain(|s| report.stores.iter().any(|r| r.path == s.path));
            if report.vault.is_none() {
                sources.vault = None;
            }
            let ex = crate::vault::exclude::Exclusions::load(&root)?;
            let plan = cleanup::plan(&report, &marks, &sources, &env, &key, &ex).await?;
            let path = cleanup::plan_path(&dir, &report.scan_id)?;
            secrets::write_private(&path, &serde_json::to_vec_pretty(&plan)?)?;
            let not_excluded = plan
                .vault
                .iter()
                .filter(|v| v.action == cleanup::VaultAction::KeepButNotExcludedFromSearch)
                .count();
            println!("dry run for scan {} (nothing was modified)", report.scan_id);
            println!(
                "would redact: {} transcript lines, {} index rows, {} database values; vault: {} entries ({} unimportant notes not excluded from search); {} groups not secret",
                plan.transcript_edits.len(),
                plan.index_edits.len(),
                plan.database_edits.len(),
                plan.vault.len(),
                not_excluded,
                plan.not_secret_groups
            );
            println!(
                "{} groups no longer found; {} new values since the scan",
                plan.groups_no_longer_found.len(),
                plan.new_values_since_scan
            );
            println!("plan: {}", path.display());
            if !apply {
                return Ok(());
            }
            // The flag is the operator's word; this checks it (review M5).
            secrets::redact::require_quiet(&sources, vault_important)?;
            let applied = secrets::redact::run(
                &report,
                Some(&marks_text),
                &sources,
                &env,
                &key,
                secrets::redact::Options { vault_important },
            )
            .await?;
            let out = dir.join(format!("cleanup-applied-{}-{}.json", report.scan_id, chrono::Utc::now().format("%Y%m%dT%H%M%SZ")));
            secrets::write_private(&out, &serde_json::to_vec_pretty(&applied)?)?;
            println!(
                "redacted {} values: {} transcript lines in {} files, {} index rows, {} database values, {} vault notes",
                applied.redactions,
                applied.transcript_lines,
                applied.transcript_files,
                applied.index_rows,
                applied.database_cells,
                applied.vault_files
            );
            for f in &applied.changed_during_run {
                println!("  not written (changed while it was processed; stop the session and run again): {f}");
            }
            for l in &applied.remaining_at {
                println!("  still holds a marked value: {} {}", l.store(), serde_json::to_string(l).unwrap_or_default());
            }
            println!("result: {}", out.display());
            if applied.remaining > 0 || !applied.changed_during_run.is_empty() {
                bail!("{} marked values remain in the stores; run the cleanup again with every session stopped", applied.remaining);
            }
            Ok(())
        }
    }
}

/// The report of `scan_id`, or the newest one. Refuses a scan id that is
/// not one (review L7), in the argument or in the report.
fn load_report(dir: &std::path::Path, scan_id: Option<String>) -> Result<scan::Report> {
    let path = match scan_id {
        Some(id) => scan::report_path(dir, &id)?,
        None => newest_report(dir)?,
    };
    let report: scan::Report =
        serde_json::from_slice(&std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?)
            .with_context(|| format!("{} is not a scan report of this version", path.display()))?;
    if !scan::valid_scan_id(&report.scan_id) {
        bail!("{} holds an invalid scan id", path.display());
    }
    Ok(report)
}

/// What `secrets show` prints: no value and no text around it.
pub fn show_text(g: &scan::Group) -> String {
    let mut s = format!("{}  {}\n", g.id, scan::describe(g));
    s.push_str(&format!("  tier: {:?}", g.tier));
    if !g.decision.is_empty() {
        s.push_str(&format!(" ({})", g.decision.join(", ")));
    }
    if let Some(c) = &g.confidence {
        s.push_str(&format!(" [{c} confidence]"));
    }
    if let Some(a) = &g.auto {
        s.push_str(&format!(" (auto: {a})"));
    }
    if let Some(p) = &g.pii {
        s.push_str(&format!(" (pii: {p})"));
    }
    if let Some(r) = &g.review {
        s.push_str(&format!(" (review: {r}; public in web pages, check its HTTP referrer restriction)"));
    }
    s.push('\n');
    s.push_str(&format!("  length {}; {}\n", g.length, g.shape));
    s.push_str(&format!("  found {} times in {} transcript files\n", g.count, g.transcript_files));
    s.push_str(&format!(
        "  first seen {}; last seen {}\n",
        g.first_seen.as_deref().unwrap_or("unknown"),
        g.last_seen.as_deref().unwrap_or("unknown")
    ));
    if !g.sessions.is_empty() {
        s.push_str(&format!("  sessions: {}\n", g.sessions.join(", ")));
    }
    s
}

fn newest_report(dir: &std::path::Path) -> Result<PathBuf> {
    let mut reports: Vec<PathBuf> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("scan-") && n.ends_with(".json"))
        })
        .collect();
    reports.sort();
    reports.pop().ok_or_else(|| anyhow::anyhow!("no scan report in {}; run `nucleus secrets scan`", dir.display()))
}
