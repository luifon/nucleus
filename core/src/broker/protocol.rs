//! The broker's socket protocol: one JSON request line, one JSON response
//! line, per connection.
//!
//! A request names a verb and, for the secret verbs, only a reference. It
//! has no field for a URL, an origin or an item: unknown fields are
//! refused, so a caller cannot choose a destination.

use super::secret::Secret;
use super::storage_state::StorageState;
use serde::{Deserialize, Serialize};

/// Requests longer than this are refused.
pub const MAX_REQUEST_BYTES: usize = 16 * 1024;

#[derive(Debug, Deserialize)]
#[serde(tag = "verb", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Locked or unlocked, and whether the store answers.
    Status,
    /// Unlock with the operational account's master password. Only the
    /// operator's OS user (never a client), from a process with no agent
    /// session in its ancestry.
    Unlock { master: Secret },
    /// Forget the unlocked store. Operator only.
    Lock,
    /// Log in for `reference` in the broker's own browser and return the
    /// storage state.
    Login { reference: String },
    /// Return the value of `reference` to a registered executable running
    /// as the reference's consumer OS user.
    Value { reference: String },
}

impl Request {
    pub fn verb(&self) -> &'static str {
        match self {
            Request::Status => "status",
            Request::Unlock { .. } => "unlock",
            Request::Lock => "lock",
            Request::Login { .. } => "login",
            Request::Value { .. } => "value",
        }
    }
}

/// The client side of a request (the client serializes; the server only
/// deserializes [`Request`], which holds the master password as a
/// [`Secret`]).
#[derive(Serialize)]
#[serde(tag = "verb", rename_all = "snake_case")]
pub enum OutRequest<'a> {
    Status,
    Unlock { master: &'a str },
    Lock,
    Login { reference: &'a str },
    Value { reference: &'a str },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub ok: bool,
    /// Stable refusal code (`locked`, `store_unreachable`, `not_allowed`,
    /// `unknown_reference`, `destination_refused`, …) when `ok` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// A human-readable reason, without values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<BrokerState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_state: Option<StorageState>,
    /// The origins the storage state belongs to (`https://host[:port]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origins: Option<Vec<String>>,
    /// Only in a `value` response to a registered executable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokerState {
    pub unlocked: bool,
    pub store_reachable: bool,
    /// Secret requests refused because the broker was locked, since start.
    pub refused_while_locked: u64,
    /// Failed unlocks since start (an audit counter; guesses show here).
    #[serde(default)]
    pub failed_unlocks: u64,
    /// Seconds until the next unlock is accepted (0: not blocked).
    #[serde(default)]
    pub unlock_blocked_secs: u64,
    /// While locked: an id of this locked period, new at each start and
    /// each lock (ADR-045 §4). `None` while unlocked.
    #[serde(default)]
    pub locked_episode: Option<String>,
    /// Secret requests refused in this locked period: consumers that wait
    /// for the unlock.
    #[serde(default)]
    pub waiting: u64,
}

impl Response {
    pub fn ok() -> Self {
        Self { ok: true, error: None, message: None, state: None, storage_state: None, origins: None, value: None }
    }

    pub fn refuse(code: &str, message: impl Into<String>) -> Self {
        Self { ok: false, error: Some(code.into()), message: Some(message.into()), ..Self::ok() }
    }
}
