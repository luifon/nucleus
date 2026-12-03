//! When a delete goes to the operator (ADR-041 §1.5), and the per-machine
//! configuration that names the folders.
//!
//! The configuration file is per machine and never committed:
//! `~/.config/nucleus/delete-guard.toml` (or `$NUCLEUS_DELETE_GUARD_CONFIG`).
//!
//! ```toml
//! # Top-level folders a delete may never remove without the operator
//! # (the home folder is always one of them).
//! protected = ["~/Documents/<vault>", "~/<repositories folder>"]
//! # Folders where deletes need no operator, besides the session's working
//! # folder and /tmp: Nucleus memory/.
//! allowed = ["~/<nucleus checkout>/memory"]
//!
//! # Where a delete that needs the operator is asked (ADR-040): a nucleus
//! # binary with `approvals request`, run in the Nucleus workspace.
//! [approvals]
//! program = "~/.local/share/nucleus/hooks/nucleus-approvals"
//! workspace = "~/<nucleus checkout>"
//! ```

use crate::model::Item;
use crate::words;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// More items than this go to the operator.
pub const MAX_ITEMS: usize = 20;

#[derive(Debug, Default, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub protected: Vec<String>,
    #[serde(default)]
    pub large_only: bool,
    #[serde(default)]
    pub allowed: Vec<String>,
    /// The ADR-040 request command; without it nothing is granted.
    #[serde(default)]
    pub approvals: Option<crate::approval::ApprovalsLink>,
}

pub fn config_path(home: &Path) -> PathBuf {
    match std::env::var_os("NUCLEUS_DELETE_GUARD_CONFIG") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => home.join(".config/nucleus/delete-guard.toml"),
    }
}

/// The machine's configuration, or why there is none.
pub fn load_config(home: &Path) -> Result<Config, String> {
    let path = config_path(home);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn expand_home(s: &str, home: &Path) -> PathBuf {
    if s == "~" {
        home.to_path_buf()
    } else if let Some(rest) = s.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(s)
    }
}

#[derive(Debug, Clone)]
pub struct Policy {
    pub allowed: Vec<PathBuf>,
    pub large_only: bool,
    pub protected: Vec<PathBuf>,
    /// `Err` when the machine has no valid configuration: every delete then
    /// goes to the operator.
    pub configured: Result<(), String>,
    /// Where the operator is asked (ADR-040), with `~` expanded; `Err` says
    /// why there is no such place, and nothing is granted.
    pub approvals: Result<crate::approval::ApprovalsLink, String>,
}

impl Policy {
    pub fn for_session(cwd: &Path, home: &Path, config: Result<Config, String>) -> Policy {
        let mut allowed = vec![
            words::canonical_prefix(cwd),
            words::canonical_prefix(Path::new("/tmp")),
        ];
        let mut protected = vec![words::canonical_prefix(home)];
        let mut large_only = false;
        let mut approvals = Err("the configuration has no [approvals] table".to_string());
        let configured = match config {
            Ok(c) => {
                large_only = c.large_only;
                if let Some(a) = &c.approvals {
                    approvals = Ok(crate::approval::ApprovalsLink {
                        program: expand_home(&a.program, home).to_string_lossy().into_owned(),
                        workspace: expand_home(&a.workspace, home).to_string_lossy().into_owned(),
                    });
                }
                allowed.extend(
                    c.allowed
                        .iter()
                        .map(|p| words::canonical_prefix(&expand_home(p, home))),
                );
                protected.extend(
                    c.protected
                        .iter()
                        .map(|p| words::canonical_prefix(&expand_home(p, home))),
                );
                Ok(())
            }
            Err(e) => {
                approvals = Err(e.clone());
                Err(e)
            }
        };
        Policy {
            allowed,
            large_only,
            protected,
            configured,
            approvals,
        }
    }

    /// A failed caller probe retains the full rules.
    pub fn restrict_to_interactive_operator(&mut self) {
        if self.large_only {
            self.large_only = self.approvals.as_ref().is_ok_and(|link| {
                std::process::Command::new(&link.program)
                    .args(["approvals", "interactive-caller"])
                    .current_dir(&link.workspace)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
            });
        }
    }

    /// The reasons this list goes to the operator; empty when it does not.
    pub fn cases(&self, items: &[Item], unlisted: &[String]) -> Vec<Case> {
        let mut cases = Vec::new();
        if let Err(e) = &self.configured {
            cases.push(Case::NotConfigured(e.clone()));
        }
        if items.len() > MAX_ITEMS {
            cases.push(Case::TooMany(items.len()));
        }
        if self.large_only {
            return cases;
        }
        let mut outside = Vec::new();
        let mut protected = Vec::new();
        let mut external = Vec::new();
        for it in items {
            if let Some(why) = &it.external {
                external.push(format!("{} ({why})", it.line));
            }
            if let Some(loc) = &it.location {
                if !self.allowed.iter().any(|a| loc.starts_with(a)) {
                    outside.push(loc.clone());
                }
            }
            for p in &it.paths {
                if self.protected.iter().any(|prot| prot.starts_with(p)) {
                    protected.push(p.clone());
                }
                if !self.allowed.iter().any(|a| p.starts_with(a)) {
                    outside.push(p.clone());
                }
            }
        }
        outside.sort();
        outside.dedup();
        protected.sort();
        protected.dedup();
        if !outside.is_empty() {
            cases.push(Case::Outside(outside));
        }
        if !protected.is_empty() {
            cases.push(Case::Protected(protected));
        }
        if !external.is_empty() {
            cases.push(Case::External(external));
        }
        if !unlisted.is_empty() {
            cases.push(Case::Unlisted(unlisted.to_vec()));
        }
        cases
    }
}

/// Why a delete goes to the operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Case {
    TooMany(usize),
    Outside(Vec<PathBuf>),
    Protected(Vec<PathBuf>),
    /// Targets outside every folder by nature (a remote, a database server,
    /// a docker volume).
    External(Vec<String>),
    /// Parts the dry run cannot list exactly.
    Unlisted(Vec<String>),
    NotConfigured(String),
}

impl Case {
    pub fn describe(&self) -> String {
        fn some(v: &[impl std::fmt::Display]) -> String {
            let shown: Vec<String> = v.iter().take(5).map(|x| x.to_string()).collect();
            let more = if v.len() > 5 {
                format!(" and {} more", v.len() - 5)
            } else {
                String::new()
            };
            format!("{}{more}", shown.join(", "))
        }
        match self {
            Case::TooMany(n) => format!("more than {MAX_ITEMS} items: the list has {n}"),
            Case::Outside(p) => format!(
                "paths outside the working folder, /tmp and the allowed folders: {}",
                some(&p.iter().map(|p| p.display()).collect::<Vec<_>>())
            ),
            Case::Protected(p) => format!(
                "a protected top-level folder: {}",
                some(&p.iter().map(|p| p.display()).collect::<Vec<_>>())
            ),
            Case::External(e) => format!("targets outside every folder: {}", some(e)),
            Case::Unlisted(u) => format!("parts the dry run cannot list exactly: {}", some(u)),
            Case::NotConfigured(e) => {
                format!("this machine has no delete-guard configuration ({e})")
            }
        }
    }
}
