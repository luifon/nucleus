// GENERATED from tools/jobs.toml by `nucleus deploy units write`; do not edit.

/// The command words (after `nucleus`) of every control job that starts,
/// runs and ends, from `tools/jobs.toml` (`swarm = "control"`, not
/// `keep_alive`): the role gate at the start of each (ADR-049 S6).
pub const CONTROL_JOB_COMMANDS: &[&[&str]] = &[&["distiller"], &["gmail-metabolism"], &["models", "check"], &["news-fetcher"], &["reminders", "due"], &["services", "check"], &["skill-gap-learner", "learn"], &["vault-check", "--scheduled"], &["work", "tick"]];
