//! The level of an item (ADR-049 §4.1: `lead`, `hard`, `simple`) and the
//! runner and model its sessions start with. This is the ONE place that
//! maps a level to a runner: a builder task carries its item's level as
//! the task link `level:<level>` (written by the run driver), and the task
//! worker asks [`session_for_level`] for the runner id and model it passes
//! to the session start.

use crate::runner::RunnerId;

/// The task link that carries an item's level.
pub const LEVEL_LINK: &str = "level";

/// The levels an item can have.
pub const LEVELS: [&str; 3] = ["lead", "hard", "simple"];

/// The runner and model a session of `level` starts with. `None` for the
/// model: the program's configured default.
///
/// The model-table package (ADR-049 §4.2) replaces this body with the table
/// of models per level and its fallbacks. Until then every level starts in
/// today's runner with no model, as every other session does.
pub fn session_for_level(level: &str) -> (RunnerId, Option<String>) {
    #[cfg(test)]
    if let Some(f) = OVERRIDE.with(|o| o.get()) {
        return f(level);
    }
    let _ = level;
    (RunnerId::ClaudeCode, None)
}

/// Tests replace the mapping to see it reach the session start.
#[cfg(test)]
pub(crate) type Mapping = fn(&str) -> (RunnerId, Option<String>);

#[cfg(test)]
thread_local! {
    pub(crate) static OVERRIDE: std::cell::Cell<Option<Mapping>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_level_starts_in_todays_runner_with_no_model() {
        for l in LEVELS {
            assert_eq!(session_for_level(l), (RunnerId::ClaudeCode, None));
        }
    }
}
