//! The login broker (ADR-045 §3 and §4; ADR-028 §2 as amended).
//!
//! One broker runs on each machine, as its own OS user, and is the only
//! Nucleus process that opens the machine's operational Vaultwarden account.
//!
//! - **Memory only.** The unlocked store handle (which holds the account
//!   key) lives in the process's memory and nowhere else. The broker caches
//!   no item and writes no file; a value is fetched for one request and
//!   zeroed when the request ends ([`secret::Secret`]). Core dumps are off
//!   and debugger attachment is refused ([`harden`]).
//! - **Starts locked.** After a start the broker answers every secret verb
//!   with `locked` until the operator unlocks it from a terminal on the
//!   machine ([`service::Broker::handle`], verb `unlock`), or from the
//!   dashboard when the allowlist names it (`[dashboard]`), behind ADR-040's
//!   operator confirmation there.
//! - **Operator steps (ADR-045 §6).** A login that stops at a second step
//!   keeps its page open; the dashboard alone sees its screencast and sends
//!   the operator's input to that page; the waiting login client collects
//!   the storage state when the page moves past the login
//!   ([`service`], verbs `steps`, `step_frame`, `step_input`,
//!   `login_continue`).
//! - **Refuses while the store is unreachable.** Each secret verb and the
//!   unlock first check that the store answers; there is no cache to fall
//!   back to.
//! - **Two secret verbs.** `login` names a credential reference; the broker
//!   logs in inside its own browser context, at the reference's own login
//!   URL, checking the page and frame origins at entry and after every
//!   redirect ([`login`]), and returns only the resulting storage state,
//!   limited to the reference's origins ([`storage_state`]); every request
//!   to another origin is failed before it is sent and the form's
//!   destination is checked before anything is typed. `value` returns a
//!   value only to the reference's consumer OS user (never the workspace
//!   user or the operator), running a registered executable the workspace
//!   user cannot replace, with no agent session in its ancestry ([`peer`]).
//! - **Separate OS users.** The workspace user only logs in; the operator's
//!   own account unlocks and locks; each value reference names its consumer
//!   user ([`allowlist`]).
//!
//! The Vaultwarden adapter ([`vaultwarden`]) and the real browser (a
//! Chrome process of the broker's own user per login, driven over its own
//! CDP pipe, [`chrome`]) implement [`store::SecretStore`] and
//! [`browser::LoginBrowser`]; the allowlist's `[store]` and `[browser]`
//! sections turn them on. The behaviour above is tested against the fakes
//! in [`testing`], the adapter against a fake server, and the browser driver
//! against a scripted protocol peer; [`alert`] reports a locked broker with
//! a waiting consumer.
//!
//! The OS user setup is in `docs/ADR-045-implementation-notes.md`.

pub mod alert;
pub mod allowlist;
pub mod browser;
pub mod client;
pub mod harden;
pub mod login;
pub mod origin;
pub mod peer;
pub mod protocol;
pub mod secret;
pub mod server;
pub mod service;
pub mod steps;
pub mod storage_state;
pub mod store;
pub mod chrome;
pub mod vaultwarden;
#[cfg(test)]
pub mod testing;
#[cfg(test)]
mod live_tests;
