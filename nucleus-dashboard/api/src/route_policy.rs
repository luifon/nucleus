//! The dashboard's routes that do NOT require the operator gate, each with
//! its group and the reason (the ruling on the dashboard's routes, after
//! review C12-02).
//!
//! Every route that changes state requires the operator gate (ADR-040 §6:
//! an unlock cookie of this browser, issued after a one-time code or a
//! passkey; a local process or another device of the tailnet does not have
//! it). Of the read routes, those that return material a local process could
//! not read from the workspace's files and that is secret in itself are
//! gated too: the approvals' full request (shown redacted without the
//! unlock) and the login broker's steps and frames. Every other route is
//! listed here. `nucleus-dashboard/api/tests/route_checks.rs` reads every
//! route of the handlers and fails for a route that is neither gated nor
//! listed, and for a state-changing route listed in any group but
//! [`Group::GateOwn`].
//!
//! Open decision for the operator (recorded in the implementation notes):
//! every read route below, the private-content group included, can be read
//! today by every device of the tailnet and by every local process without
//! the unlock; putting the unlock (default 15 minutes) in front of the
//! private-content group is the alternative not built.

/// Why a route is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// The gate's own routes: they report, create or end the unlock.
    GateOwn,
    /// Health and status checks with no content.
    Health,
    /// Read-only; private content of the operator that any process of the
    /// workspace user can read from the workspace files.
    PrivateContent,
    /// Read-only views of Nucleus's own state, readable by any process of
    /// the workspace user from `memory/` and the registry.
    OperationalView,
}

/// One open route: `<handler module>:<path>`, its group and the reason.
pub struct OpenRoute {
    pub route: &'static str,
    pub group: Group,
    pub reason: &'static str,
}

const SAME_FILES: &str = "read-only; the same content is readable by any process of the workspace user from the workspace files";
const OWN_STATE: &str = "read-only view of Nucleus's own state; the same rows are readable by any process of the workspace user from memory/";

const fn open(route: &'static str, group: Group, reason: &'static str) -> OpenRoute {
    OpenRoute { route, group, reason }
}

pub const OPEN_ROUTES: &[OpenRoute] = &[
    // The gate's own routes.
    open("approvals:/unlock", Group::GateOwn, "reports whether this browser is unlocked, or unlocks it with a one-time code"),
    open("approvals:/lock", Group::GateOwn, "ends this browser's unlock; same-site only"),
    open("approvals:/passkey/options", Group::GateOwn, "the challenge for a passkey unlock, bound to this browser's ceremony cookie"),
    open("approvals:/passkey/unlock", Group::GateOwn, "unlocks this browser with a passkey assertion"),
    open("approvals:/passkey/register/options", Group::GateOwn, "the registration challenge; registering needs the terminal's enrollment code"),
    open("approvals:/passkey/register", Group::GateOwn, "registers a passkey with the terminal's enrollment code"),
    // Health and status.
    open("dashboard:/health", Group::Health, "the health of this machine's services; no content"),
    open("broker:/state", Group::Health, "the login broker's status: available, unlocked, counters; no login content"),
    open("usage:/status", Group::Health, "whether usage data and a refresh exist; no content"),
    open("chat:/info", Group::Health, "the chat surface's persona name and limits; no content"),
    // Private content.
    open("vault:/recent", Group::PrivateContent, SAME_FILES),
    open("vault:/file", Group::PrivateContent, SAME_FILES),
    open("vault:/buckets", Group::PrivateContent, SAME_FILES),
    open("vault:/search", Group::PrivateContent, SAME_FILES),
    open("vault:/conflicts", Group::PrivateContent, SAME_FILES),
    open("diary:/agents", Group::PrivateContent, SAME_FILES),
    open("diary:/recent", Group::PrivateContent, SAME_FILES),
    open("diary:/entry", Group::PrivateContent, SAME_FILES),
    open("chat:/chats", Group::PrivateContent, SAME_FILES),
    open("chat:/chats/{id}", Group::PrivateContent, SAME_FILES),
    open("tasks:/turns", Group::PrivateContent, SAME_FILES),
    open("documents:/list", Group::PrivateContent, SAME_FILES),
    open("documents:/audit", Group::PrivateContent, SAME_FILES),
    // Operational views.
    open("vault:/check/latest", Group::OperationalView, OWN_STATE),
    open("vault:/check/runs", Group::OperationalView, OWN_STATE),
    open("dashboard:/glances", Group::OperationalView, OWN_STATE),
    open("dashboard:/docker", Group::OperationalView, OWN_STATE),
    open("dashboard:/tunnel", Group::OperationalView, OWN_STATE),
    open("work:/list", Group::OperationalView, OWN_STATE),
    open("work:/detail", Group::OperationalView, OWN_STATE),
    open("tasks:/list", Group::OperationalView, OWN_STATE),
    open("tasks:/detail", Group::OperationalView, OWN_STATE),
    open("reminders:/list", Group::OperationalView, OWN_STATE),
    open("reminders:/history", Group::OperationalView, OWN_STATE),
    open("news:/items", Group::OperationalView, OWN_STATE),
    open("news:/items/notable", Group::OperationalView, OWN_STATE),
    open("news:/sources", Group::OperationalView, OWN_STATE),
    open("news:/runs", Group::OperationalView, OWN_STATE),
    open("news:/brief", Group::OperationalView, OWN_STATE),
    open("usage:/summary", Group::OperationalView, OWN_STATE),
    open("usage:/projects", Group::OperationalView, OWN_STATE),
    open("usage:/nucleus", Group::OperationalView, OWN_STATE),
    open("usage:/limits", Group::OperationalView, OWN_STATE),
    open("usage:/sessions", Group::OperationalView, OWN_STATE),
    open("skills:/list", Group::OperationalView, OWN_STATE),
    open("skills:/body", Group::OperationalView, OWN_STATE),
    open("skills:/suggestions", Group::OperationalView, OWN_STATE),
    open("skills:/suggestions/detail", Group::OperationalView, OWN_STATE),
    open("needs_you:/list", Group::OperationalView, OWN_STATE),
    open("agents:/list", Group::OperationalView, OWN_STATE),
    open("agents:/runs", Group::OperationalView, OWN_STATE),
    open("agents:/log", Group::OperationalView, OWN_STATE),
    open("agents:/profiles", Group::OperationalView, OWN_STATE),
    open("agents:/knowledge", Group::OperationalView, OWN_STATE),
    open("agents:/auto-edits", Group::OperationalView, OWN_STATE),
    open("agents:/knowledge/detail", Group::OperationalView, OWN_STATE),
    open("approvals:/list", Group::OperationalView, "the open requests' summaries; the full request is gated (approvals:/detail)"),
    open("approvals:/rules", Group::OperationalView, OWN_STATE),
];
