//! The level of an item (ADR-049 §4.1: `lead`, `hard`, `simple`). The
//! runner and model a level's sessions start with come from the one table
//! of models (`crate::models`, package C2), chosen at dispatch.

/// The task link that carries a task's level.
pub const LEVEL_LINK: &str = "level";

/// The levels an item can have.
pub const LEVELS: [&str; 3] = ["lead", "hard", "simple"];
