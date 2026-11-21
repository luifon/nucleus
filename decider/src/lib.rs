//! The decider of the takeover half (ADR-049 §2.2, package S1).
//!
//! "A small service on the public machine, reached over HTTPS on the public
//! internet. It holds the ordered list and, for each node, the time and
//! content of its last report. It holds no data of the operator and no
//! WhatsApp device." It runs as its own binary (decision D-S1.1), a system
//! unit under its own unprivileged user, on a loopback port behind the public
//! machine's reverse proxy (`tools/decider/`).
//!
//! What it holds: its settings (node names, public keys, timing values), its
//! own signing key, and the state file ([`state`]: the term, the primary,
//! node names and keys, report numbers, times, the history of changes).
//! Closed report metadata and problem identities are durable; private push
//! subscriptions live in a separate, permission-restricted instance database.
//! No message body, task content or operator data is copied from reports.
//! Whoever controls the public machine can
//! make the decider name two primaries or none (duplicates or an outage), but
//! finds no operator data on it.

pub mod config;
pub mod rule;
pub mod server;
pub mod state;

pub mod push;
