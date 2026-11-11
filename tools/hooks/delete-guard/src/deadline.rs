//! One time limit over the whole decision (ADR-041, review finding H14).
//!
//! `guard::decide` starts the limit; every loop that reads the file system,
//! hashes files or waits on a program checks it. When the limit passes, the
//! part that was being listed becomes "not listed", so the command goes to the
//! operator: it is refused. `lib::run` also stops waiting for the decision
//! after `HARD_LIMIT` and refuses (see `lib.rs`).

use std::cell::Cell;
use std::time::{Duration, Instant};

/// The time `guard::decide` has for one command.
pub const DECIDE_LIMIT: Duration = Duration::from_secs(15);
/// The time `lib::run` waits for a decision before it refuses.
pub const HARD_LIMIT: Duration = Duration::from_secs(20);

thread_local! {
    static AT: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Start the limit for this thread.
pub fn start(limit: Duration) {
    AT.with(|a| a.set(Some(Instant::now() + limit)));
}

/// Time left; a full limit when none was started (unit tests of parts).
pub fn remaining() -> Duration {
    AT.with(|a| match a.get() {
        Some(t) => t.saturating_duration_since(Instant::now()),
        None => DECIDE_LIMIT,
    })
}

/// `Err` once the limit has passed.
pub fn check() -> Result<(), String> {
    if remaining().is_zero() {
        Err(format!(
            "the guard did not finish listing within {}s",
            DECIDE_LIMIT.as_secs()
        ))
    } else {
        Ok(())
    }
}
