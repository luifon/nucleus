//! Work runs and the issue pipeline (ADR-036).
//!
//! **Work.** Every source (GitHub issues today; email, WhatsApp, homelab
//! alerts later) is an adapter ([`event::SourceAdapter`]) that turns its
//! runs into one common record, [`event::NewEvent`]. The core stores each
//! record once per `(source, external_id)` in `memory/work.db` and updates
//! it when the source reports a change. Scripts add events with
//! `nucleus events emit`. An adapter also decides whether an event passes
//! its gate (GitHub: the issue carries the configured label).
//!
//! **Pipeline.** An accepted event on a configured repo becomes a *run*
//! (`#<n>`) on the run states ([`run_state::RunState`], ADR-049 §3):
//! `queued` → `planning` → `building` → `testing` → `reviewing` →
//! `publishing` → `in_review` / `finished` / `merged`, or `failed`,
//! `blocked`, `held`, `cancelled`, `closed`, `stale`. A run started from the
//! terminal moves the same way. The lead plans in a read-only clone, the
//! operator approves the plan once (or code does, under the auto-start
//! rule), builders build its items in their own clones, Nucleus joins,
//! tests and reviews the joined work and publishes it in the approved
//! result mode. The operator's WhatsApp decisions are read in [`decide`].
//! Every agent step is a task in the ADR-033 ledger (`origin = pipeline`).
//! Nucleus code, not an agent, does every network step: clone and fetch,
//! push, the draft pull request and the issue comment.
//!
//! **Driver.** [`pipeline::tick`] (`nucleus work tick`, every minute from
//! launchd, and on demand after an operator reply) polls the sources when
//! their interval has passed, reads operator replies, and advances every
//! open run a few steps at most. Ticks serialize on an advisory lock per
//! run; every run change is one `BEGIN IMMEDIATE` transaction that
//! re-checks the state it moves from.
//!
//! **Write ownership (ADR-020).** work.db is written only through this
//! module, inside the `nucleus` binary (the CLI, the tick, the dashboard's
//! write routes). whatsapp.db is the bot's: Rust inserts into its queue
//! table `outbound_queue`, writes the one-row `work_chat_block`, and reads
//! `work_inbound`.

pub mod briefs;
pub mod bundle;
pub mod decide;
pub mod engineer_pr;
pub mod event;
pub mod gates;
pub mod git;
pub mod github;
pub mod hidden;
pub mod notice;
pub mod join;
pub mod levels;
pub mod merge;
pub mod pipeline;
pub mod planning;
pub mod publish;
pub mod review;
pub mod run_state;
pub mod snapshot;
pub mod store;
pub mod tools;

pub use event::{Event, NewEvent};
pub use run_state::RunState;
pub use store::{Run, RunMessage, RunTransition, PlanVersion};

/// Relative to the workspace root.
pub const WORK_DB_PATH: &str = "memory/work.db";

/// Fill `{key}` placeholders of an operator-facing text.
pub fn fill(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

/// `template` with each `{key}` of `vars` replaced in one pass: text a value
/// brings in is not filled again, so an issue title that contains `{link}`
/// stays as written. An unknown `{key}` is kept.
pub fn fill_once(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let known = after.find('}').and_then(|close| vars.iter().find(|(k, _)| *k == &after[..close]).map(|(_, v)| (close, *v)));
        match known {
            Some((close, v)) => {
                out.push_str(v);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `s` on one line: every run of whitespace (line breaks included) becomes
/// one space, and the ends are trimmed. A notice whose `{link}` is empty
/// keeps no trailing space.
pub fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cut `s` to at most `max` characters, marking the cut.
pub(crate) fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}
