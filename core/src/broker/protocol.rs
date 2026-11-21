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
    /// session in its ancestry, or the dashboard of `[dashboard]` with
    /// `unlock = true`. Refused while unlocked (`already_unlocked`).
    Unlock { master: Secret },
    /// Forget the unlocked store and end every operator step. The operator
    /// or the dashboard of `[dashboard]`.
    Lock,
    /// Log in for `reference` in the broker's own browser and return the
    /// storage state.
    Login {
        reference: String,
        /// ADR-049 S3 fix round, S3-07: the act's maximum; the broker ends
        /// the login at it (absent: no limit, an older client).
        #[serde(default)]
        limit_ms: Option<u64>,
    },
    /// Return the value of `reference` to a registered executable running
    /// as the reference's consumer OS user.
    Value { reference: String },
    /// Wait for the end of operator step `step` (a login that answered
    /// `needs_operator` with a step id) and return its storage state, as
    /// `login` does. Clients only.
    LoginContinue { step: String },
    /// The open operator steps (ADR-045 §6). The dashboard only.
    Steps,
    /// The newest screencast frame of step `step` after frame `after`,
    /// waiting briefly for one. The dashboard only.
    StepFrame { step: String, after: u64 },
    /// The operator's clicks and keystrokes, for step `step`'s page only.
    /// The dashboard only.
    StepInput { step: String, events: Vec<InputEvent> },
}

/// One input event of the live login view, in the page's CSS pixels.
/// Every field is bounded ([`InputEvent::check`]); unknown fields are
/// refused.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum InputEvent {
    /// `action`: `move`, `down`, `up` or `wheel`.
    Mouse {
        action: String,
        x: f64,
        y: f64,
        #[serde(default)]
        button: Option<String>,
        #[serde(default)]
        clicks: u8,
        #[serde(default)]
        delta_x: f64,
        #[serde(default)]
        delta_y: f64,
        #[serde(default)]
        modifiers: u8,
    },
    /// `action`: `down` or `up`. `key` and `code` as in a DOM
    /// `KeyboardEvent`; `text` the character a key down types.
    Key {
        action: String,
        key: String,
        #[serde(default)]
        code: String,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        modifiers: u8,
    },
    /// Text typed at once (a paste, an input method).
    Text { text: String },
}

/// Most events in one `step_input`.
pub const MAX_INPUT_EVENTS: usize = 64;
/// Longest `Text` event.
pub const MAX_INPUT_TEXT: usize = 256;
/// Largest coordinate accepted (the viewport is smaller).
pub const MAX_COORDINATE: f64 = 8192.0;

impl InputEvent {
    /// The event is within its bounds.
    pub fn check(&self) -> Result<(), String> {
        let short = |s: &str, what: &str| -> Result<(), String> {
            if s.chars().count() > 32 || s.chars().any(char::is_control) {
                return Err(format!("{what} is not a key name"));
            }
            Ok(())
        };
        match self {
            InputEvent::Mouse { action, x, y, button, clicks, delta_x, delta_y, modifiers } => {
                if !matches!(action.as_str(), "move" | "down" | "up" | "wheel") {
                    return Err("unknown mouse action".into());
                }
                let coord = |v: &f64| v.is_finite() && (0.0..=MAX_COORDINATE).contains(v);
                if !coord(x) || !coord(y) {
                    return Err("mouse position out of range".into());
                }
                let delta = |v: &f64| v.is_finite() && v.abs() <= MAX_COORDINATE;
                if !delta(delta_x) || !delta(delta_y) {
                    return Err("wheel delta out of range".into());
                }
                if !matches!(button.as_deref(), None | Some("left" | "middle" | "right" | "none")) {
                    return Err("unknown mouse button".into());
                }
                if *clicks > 3 || *modifiers > 15 {
                    return Err("click count or modifiers out of range".into());
                }
            }
            InputEvent::Key { action, key, code, text, modifiers } => {
                if !matches!(action.as_str(), "down" | "up") {
                    return Err("unknown key action".into());
                }
                short(key, "key")?;
                short(code, "code")?;
                if key.is_empty() {
                    return Err("key is empty".into());
                }
                if text.as_ref().is_some_and(|t| t.chars().count() > 4 || t.chars().any(|c| c.is_control() && c != '\r')) {
                    return Err("key text out of range".into());
                }
                if *modifiers > 15 {
                    return Err("modifiers out of range".into());
                }
            }
            InputEvent::Text { text } => {
                if text.chars().count() > MAX_INPUT_TEXT || text.chars().any(char::is_control) {
                    return Err("text out of range".into());
                }
            }
        }
        Ok(())
    }
}

/// One screencast frame of an operator step's page.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Frame {
    /// Increases with every frame of the step.
    pub seq: u64,
    /// JPEG, base64.
    pub jpeg: String,
    /// The page's viewport in CSS pixels (input coordinates use these).
    pub width: u32,
    pub height: u32,
}

/// An open operator step, as the dashboard lists it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StepInfo {
    pub id: String,
    pub reference: String,
    /// Seconds since the login stopped at the step.
    pub age_secs: u64,
    /// Seconds until the step is given up.
    pub expires_in_secs: u64,
}

impl Request {
    pub fn verb(&self) -> &'static str {
        match self {
            Request::Status => "status",
            Request::Unlock { .. } => "unlock",
            Request::Lock => "lock",
            Request::Login { .. } => "login",
            Request::Value { .. } => "value",
            Request::LoginContinue { .. } => "login_continue",
            Request::Steps => "steps",
            Request::StepFrame { .. } => "step_frame",
            Request::StepInput { .. } => "step_input",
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
    Login {
        reference: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        limit_ms: Option<u64>,
    },
    Value { reference: &'a str },
    LoginContinue { step: &'a str },
    Steps,
    StepFrame { step: &'a str, after: u64 },
    StepInput { step: &'a str, events: &'a [InputEvent] },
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
    /// With `needs_operator`: the operator step the login waits in
    /// (`login_continue` collects its end). Absent when the broker could
    /// not hold the page (too many open steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// `steps`: the open operator steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<StepInfo>>,
    /// `step_frame`: the newest frame, when there is one newer than asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<Frame>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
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
    /// Failed unlocks in this locked period (ADR-045 §4 review M3: the
    /// failed-unlock item). 0 while unlocked.
    #[serde(default)]
    pub failed_in_episode: u64,
    /// Open operator steps (logins waiting in the live view).
    #[serde(default)]
    pub operator_steps: u64,
    /// Whether the broker accepts **the caller** as its dashboard
    /// (`[dashboard]`: the dashboard's own OS user and executable): the
    /// lock and the live view. Always false for the workspace user's
    /// dashboard (review H2).
    #[serde(default)]
    pub dashboard: bool,
    /// Whether the caller may also unlock as the dashboard (`[dashboard]
    /// unlock = true`). Off by default: unlock in a terminal of the
    /// operator's OS user.
    #[serde(default)]
    pub dashboard_unlock: bool,
}

impl Response {
    pub fn ok() -> Self {
        Self {
            ok: true,
            error: None,
            message: None,
            state: None,
            storage_state: None,
            origins: None,
            value: None,
            step: None,
            steps: None,
            frame: None,
        }
    }

    pub fn refuse(code: &str, message: impl Into<String>) -> Self {
        Self { ok: false, error: Some(code.into()), message: Some(message.into()), ..Self::ok() }
    }
}
