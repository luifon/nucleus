//! Operator-facing subcommands of the `nucleus` binary that live in core
//! because they operate on core's own data (the ADR-023 session index, the
//! ADR-021 session-messaging primitive, the ADR-035 vault index, the
//! ADR-033 task ledger, the ADR-036 work store, the ADR-038 skill
//! suggestions) rather than on a service's state.

pub mod operator_auth;
pub mod actions;
pub mod agents;
mod agents_more;
pub mod engineers;
pub mod areas;
pub mod broker;
pub mod attention;
pub mod events;
pub mod instance;
pub mod intake;
pub mod services;
pub mod swarm;
pub mod models;
pub mod node;
pub mod work;
pub mod secrets;
pub mod sandbox;
pub mod session_search;
pub mod session_send;
pub mod skills;
pub mod usage;
pub mod vault_search;
pub mod vault_sync;
pub mod tasks;
pub mod home;
