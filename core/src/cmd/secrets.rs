//! `nucleus secrets` — the credential cleanup scan of ADR-045 §5 (ADR-028
//! Gate −1).
//!
//!   nucleus secrets scan                     # read-only scan, writes the report
//!   nucleus secrets cleanup [--scan <id>]    # dry-run plan from the operator's marks
//!
//! Neither command prints, logs or stores a credential value. The output
//! files are under `<workspace>/.nucleus/secrets/` (mode 0700).

use crate::credential_scan::{self as secrets, cleanup, fingerprint::Key, scan};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "secrets", about = "Credential cleanup scan (ADR-045 §5): find credentials in transcripts, the session index and the vault")]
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
        /// Do not read the transcripts.
        #[arg(long)]
        no_transcripts: bool,
        /// Do not read the session index.
        #[arg(long)]
        no_index: bool,
        /// Do not read the vault.
        #[arg(long)]
        no_vault: bool,
    },
    /// Write the dry-run cleanup plan for a scan. Refuses unless every group
    /// of the scan is marked important or unimportant in its marks file.
    /// Modifies nothing.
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
    let settings = crate::config::Settings::load().context("loading settings")?;
    let root = settings.workspace_root()?;
    let env_rules = crate::secret_filter::CredentialRules::from_workspace(&root);
    let env_values: Vec<String> = env_rules.values().to_vec();
    let dir = secrets::private_dir(&root)?;
    let key = Key::load_or_create(&dir)?;
    let all_sources = scan::Sources {
        transcripts: Some(crate::session_index::transcripts_dir(&root)),
        session_index: Some(root.join(crate::session_index::DB_PATH)),
        vault: Some(settings.obsidian.vault_dir()),
    };
    match cli.cmd {
        Cmd::Scan { no_transcripts, no_index, no_vault } => {
            let mut sources = all_sources;
            if no_transcripts {
                sources.transcripts = None;
            }
            if no_index {
                sources.session_index = None;
            }
            if no_vault {
                sources.vault = None;
            }
            let id = scan::new_scan_id();
            let result = scan::scan(&sources, &env_values, &key).await?;
            let report = scan::report(&id, &key, &sources, &result);
            let report_path = scan::report_path(&dir, &id);
            secrets::write_private(&report_path, &serde_json::to_vec_pretty(&report)?)?;
            let marks_path = scan::marks_path(&dir, &id);
            secrets::write_private(&marks_path, scan::marks_template(&report).as_bytes())?;
            let mut by_source = std::collections::BTreeMap::<String, usize>::new();
            for g in &report.groups {
                for (k, v) in &g.by_source {
                    *by_source.entry(k.clone()).or_default() += v;
                }
            }
            println!("scan {id}");
            println!(
                "read: {} transcript files ({} lines), {} index rows, {} vault files; {} files skipped",
                report.stats.transcript_files,
                report.stats.transcript_lines,
                report.stats.index_rows,
                report.stats.vault_files,
                report.stats.skipped_files
            );
            println!("{} credential groups, {} findings {:?}", report.groups.len(), result.findings.len(), by_source);
            println!("{} credential notes without a located value", report.credential_notes_without_value.len());
            println!("report: {}", report_path.display());
            println!("marks:  {}", marks_path.display());
            Ok(())
        }
        Cmd::Cleanup { scan: scan_id, marks } => {
            let report_path = match scan_id {
                Some(id) => scan::report_path(&dir, &id),
                None => newest_report(&dir)?,
            };
            let report: scan::Report = serde_json::from_slice(
                &std::fs::read(&report_path).with_context(|| format!("reading {}", report_path.display()))?,
            )?;
            let marks_path = marks.unwrap_or_else(|| scan::marks_path(&dir, &report.scan_id));
            let Ok(marks_text) = std::fs::read_to_string(&marks_path) else {
                bail!("no marks file at {}: mark every group of scan {} first", marks_path.display(), report.scan_id);
            };
            let marks = cleanup::parse_marks(&marks_text, &report)?;
            // The plan reads the same stores the scan read.
            let pick = |p: &Option<String>| p.as_ref().map(PathBuf::from);
            let sources = scan::Sources {
                transcripts: pick(&report.sources.transcripts),
                session_index: pick(&report.sources.session_index),
                vault: pick(&report.sources.vault),
            };
            let ex = crate::vault::exclude::Exclusions::load(&root)?;
            let plan = cleanup::plan(&report, &marks, &sources, &env_values, &key, &ex).await?;
            let path = cleanup::plan_path(&dir, &report.scan_id);
            secrets::write_private(&path, &serde_json::to_vec_pretty(&plan)?)?;
            let not_excluded = plan
                .vault
                .iter()
                .filter(|v| v.action == cleanup::VaultAction::KeepButNotExcludedFromSearch)
                .count();
            println!("dry run for scan {} (nothing was modified)", report.scan_id);
            println!(
                "would redact: {} transcript lines, {} index rows; vault: {} entries ({} unimportant notes not excluded from search)",
                plan.transcript_edits.len(),
                plan.index_edits.len(),
                plan.vault.len(),
                not_excluded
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
