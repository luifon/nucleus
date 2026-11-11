//! `nucleus secrets` — the credential cleanup scan of ADR-045 §5 (ADR-028
//! Gate −1).
//!
//!   nucleus secrets scan                     # read-only scan, writes the report
//!   nucleus secrets show <group> [--scan <id>]   # what is known of a group, never its value
//!   nucleus secrets cleanup [--scan <id>]    # dry-run plan from the operator's marks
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
    /// Write the dry-run cleanup plan for a scan. Refuses unless every group
    /// of the scan is marked important, unimportant or not_secret in its
    /// marks file. Modifies nothing.
    Cleanup {
        /// Scan id (default: the newest report).
        #[arg(long)]
        scan: Option<String>,
        /// Marks file (default: `marks-<scan id>.toml` next to the report).
        #[arg(long)]
        marks: Option<PathBuf>,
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
            let execs = crate::broker::peer::SessionExecutables::default();
            let chain = crate::broker::peer::read_chain(&crate::broker::peer::SystemProcessInfo, std::process::id() as i32);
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
        Cmd::Cleanup { scan: scan_id, marks } => {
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
    if let Some(a) = &g.auto {
        s.push_str(&format!(" (auto: {a})"));
    }
    if let Some(p) = &g.pii {
        s.push_str(&format!(" (pii: {p})"));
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
