//! The takeover half on a node (ADR-049 §2).
//!
//! - [`wire`]: the report, the answer and their signed envelope, shared with
//!   the decider (package S1; the `swarm-proto` crate).
//! - [`report`]: the resident reporter and the self-check (package S2).
//! - [`role`]: the stored answer, this node's role, `is_primary`.
//! - [`gate`]: the permit every outward action takes (S2; called at every
//!   outward call site from package S3 on).
//! - [`beat`]: the job runs the self-check reads.
//!
//! The decider itself is the `nucleus-decider` binary (`decider/`). With
//! `[swarm] enabled = false` (the default) none of this runs or refuses
//! anything.

pub mod beat;
pub mod gate;
pub mod long_act;
pub mod outage;
#[cfg(test)]
pub(crate) mod outward_sites;
pub mod promise;
pub mod report;
pub mod role;
pub mod shared;
/// ADR-049 fix round of S6, N2: whether this build's takeover half is
/// complete. False until the last package of the takeover half sets it (its
/// acceptance flips it). While it is false, `[swarm] enabled = true` is
/// refused at load on a workspace that is not a test instance
/// ([`check_takeover`]): with a partial build a worker would still run the
/// resident control jobs (the bots) with no role gate.
pub const TAKEOVER_COMPLETE: bool = false;

/// The load check of [`TAKEOVER_COMPLETE`]. `test_build`: core's own unit
/// tests only (`cfg(test)` is set when this crate's own unit-test executable
/// is compiled, never when the library is linked into another binary, so no
/// product build passes it; fix round of S10, H7: no cargo feature does).
pub fn check_takeover(enabled: bool, test_instance: bool, complete: bool, test_build: bool) -> anyhow::Result<()> {
    if enabled && !test_instance && !complete && !test_build {
        anyhow::bail!(
            "swarm-incomplete: this build's takeover half is incomplete; [swarm] enabled = true is refused on a workspace that is not a test instance ([instance] test = true)"
        );
    }
    Ok(())
}

/// [`check_takeover`] for this build.
pub fn check_takeover_here(enabled: bool, test_instance: bool) -> anyhow::Result<()> {
    check_takeover(enabled, test_instance, TAKEOVER_COMPLETE, cfg!(test))
}

pub mod rules;
pub mod compare;
pub mod changes;
pub mod agent;
pub mod control_jobs;
pub mod state;
pub mod switch;
pub mod store;
pub mod clone;
pub mod receive;
pub mod forward;
pub mod wire;

/// Per-machine state of the takeover half (never cloned; not writable by
/// sessions' sandboxes).
pub const SWARM_DIR: &str = "memory/swarm";
/// The decider's last answer as stored ([`role::StoredAnswer`]).
pub const ANSWER_FILE: &str = "memory/swarm/answer.json";
/// A promise this node made (package S2b writes it; the gate reads it).
pub const PROMISE_FILE: &str = "memory/swarm/promise.json";
/// The reporter's last report number and attempt.
pub const REPORTER_FILE: &str = "memory/swarm/reporter.json";
/// The outage path's state ([`outage`], package S2b).
pub const OUTAGE_FILE: &str = "memory/swarm/outage.json";
/// The job runs ([`beat`]).
pub const BEATS_DIR: &str = "memory/swarm/beats";

#[cfg(test)]
pub(crate) mod permit_cases;
/// The gate's test helpers; other crates' tests use them through the
/// `test-soft` feature (never in a release build).
#[cfg(any(test, feature = "test-soft"))]
pub mod test_support;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod s2b_tests;
#[cfg(test)]
mod sim_tests;
#[cfg(test)]
#[path = "s10/tests.rs"]
mod s10_tests;
#[cfg(test)]
#[path = "s10/fix_tests.rs"]
mod s10_fix_tests;
#[cfg(test)]
#[path = "s11/tests.rs"]
mod s11_tests;
