//! Diagnostics for the work pipeline command sandbox.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    /// A requirement is not met: the sandbox will not start.
    Missing,
    /// It may start, with a limit the operator should know.
    Warn,
    Info,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub detail: String,
    /// What the operator would run to fix it (never run by the doctor).
    pub fix: Option<String>,
}

pub fn passed(checks: &[Check]) -> bool {
    checks.iter().all(|c| c.status != Status::Missing)
}
