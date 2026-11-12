//! The vault on every node (ADR-047 §5): Syncthing keeps a full copy of the
//! vault on each machine; this module is Nucleus's side of it. Nucleus never
//! installs or configures Syncthing.
//!
//! - [`syncthing`] — the read-only REST client (connections, folder status,
//!   completion against a peer), loopback only.
//! - [`gate`] — the sync gate (no vault work until synced, peers in
//!   hierarchy order, a timeout to the local copy) and the monitor that
//!   notices a drop or a reconnect.
//! - [`state`] — the gate's state file and the guard every vault read calls:
//!   wait during the gate, report the local copy's age when no peer is
//!   reachable.
//! - [`conflict`] — the primary's resolver for `.sync-conflict` copies:
//!   appends merged in time order, everything else reported
//!   (`memory/vault_sync.db`, listed by the ADR-035 vault check).
//! - [`stignore`] — the `.stignore` block that keeps credential notes out
//!   of the sync.
//! - [`history`] — the primary's scheduled git history of the vault.
//!
//! Everything is off unless `[vault_sync] enabled` and `[nodes] enabled`
//! are both true.

pub mod conflict;
pub mod gate;
pub mod history;
pub mod state;
pub mod stignore;
pub mod syncthing;
