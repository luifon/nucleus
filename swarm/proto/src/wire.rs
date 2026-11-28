//! What a node sends to the decider and what the decider answers (ADR-049
//! §2.2), and the signed envelope both travel in.
//!
//! Every message is a [`Signed`] envelope: `body` is the message's exact
//! JSON text and `sig` the Ed25519 signature of `<domain>\n<body>`. The
//! domain names the message kind and the instance kind, so a test node's
//! report never verifies at a live decider, a live decider's answer never
//! verifies at a test node, and a report can never be taken for an answer
//! (the rule of the node protocol, `nucleus-node-v1-test`). The body also
//! carries the instance kind, checked after the signature.
//!
//! Reports and answers carry node names (from the decider's own settings
//! and `[nodes] name`), public keys, terms, times, counts, booleans and
//! code-owned reason words. The separate private push registration also
//! carries the browser endpoint, its encryption keys and the VAPID private
//! signing key; never a dashboard address or node-supplied notice text.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::keys::{self, SigningKey};

/// A live or a test instance (`[instance] test`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstanceKind {
    Live,
    Test,
}

impl InstanceKind {
    pub fn of(test: bool) -> Self {
        if test {
            Self::Test
        } else {
            Self::Live
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Test => "test",
        }
    }
}

/// The message kinds, each with its own signature domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Report,
    Answer,
    HistoryRequest,
    HistoryAnswer,
    /// A node asks another for a promise (package S2b).
    PromiseRequest,
    /// The other node's answer.
    PromiseReply,
    /// A clone receiver's result (package S5, fix round of S4b F2).
    CloneReceipt,
    /// The primary's answer to a change record of a returning node (S10).
    ChangeAnswer,
    ReturnAck,
    TakeOver,
    PushSubscription,
}

/// The signature domain of `kind` for `instance`.
pub fn domain(kind: Kind, instance: InstanceKind) -> &'static str {
    use InstanceKind::*;
    match (kind, instance) {
        (Kind::Report, Live) => "nucleus-swarm-report-v1",
        (Kind::Report, Test) => "nucleus-swarm-report-test-v1",
        (Kind::Answer, Live) => "nucleus-swarm-answer-v1",
        (Kind::Answer, Test) => "nucleus-swarm-answer-test-v1",
        (Kind::HistoryRequest, Live) => "nucleus-swarm-history-v1",
        (Kind::HistoryRequest, Test) => "nucleus-swarm-history-test-v1",
        (Kind::HistoryAnswer, Live) => "nucleus-swarm-history-answer-v1",
        (Kind::HistoryAnswer, Test) => "nucleus-swarm-history-answer-test-v1",
        (Kind::PromiseRequest, Live) => "nucleus-swarm-promise-v1",
        (Kind::PromiseRequest, Test) => "nucleus-swarm-promise-test-v1",
        (Kind::PromiseReply, Live) => "nucleus-swarm-promise-reply-v1",
        (Kind::PromiseReply, Test) => "nucleus-swarm-promise-reply-test-v1",
        (Kind::CloneReceipt, Live) => "nucleus-swarm-clone-receipt-v1",
        (Kind::CloneReceipt, Test) => "nucleus-swarm-clone-receipt-test-v1",
        (Kind::ChangeAnswer, Live) => "nucleus-swarm-change-answer-v1",
        (Kind::ChangeAnswer, Test) => "nucleus-swarm-change-answer-test-v1",
        (Kind::ReturnAck, Live) => "nucleus-swarm-return-ack-v1",
        (Kind::ReturnAck, Test) => "nucleus-swarm-return-ack-test-v1",
        (Kind::PushSubscription, Live) => "nucleus-swarm-push-v1",
        (Kind::PushSubscription, Test) => "nucleus-swarm-push-test-v1",
        (Kind::TakeOver, Live) => "nucleus-swarm-take-over-v1",
        (Kind::TakeOver, Test) => "nucleus-swarm-take-over-test-v1",
    }
}

/// A signed message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
    /// The message's JSON text, exactly as signed.
    pub body: String,
    /// Base64 Ed25519 signature of `<domain>\n<body>`.
    pub sig: String,
}

/// Why a signed message was not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// The signature does not verify for this kind and instance kind.
    Signature,
    /// The body is not the expected message.
    Body,
    /// The body names another instance kind than its signature domain.
    InstanceKind,
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Signature => "the signature does not verify",
            Self::Body => "the message is not well formed",
            Self::InstanceKind => "the message names another instance kind",
        })
    }
}

fn message(kind: Kind, instance: InstanceKind, body: &str) -> Vec<u8> {
    format!("{}\n{body}", domain(kind, instance)).into_bytes()
}

/// A message that names its instance kind.
pub trait Message: Serialize + DeserializeOwned {
    const KIND: Kind;
    fn instance_kind(&self) -> InstanceKind;
}

/// Sign `value` with `key`.
pub fn seal<M: Message>(key: &SigningKey, value: &M) -> Signed {
    let body = serde_json::to_string(value).expect("a wire message serializes");
    let sig = key.sign(&message(M::KIND, value.instance_kind(), &body));
    Signed { body, sig }
}

/// Verify `signed` with `public_key` as a message of `instance` kind and
/// parse it.
pub fn open<M: Message>(public_key: &str, instance: InstanceKind, signed: &Signed) -> Result<M, OpenError> {
    if !keys::verify(public_key, &message(M::KIND, instance, &signed.body), &signed.sig) {
        return Err(OpenError::Signature);
    }
    let m: M = serde_json::from_str(&signed.body).map_err(|_| OpenError::Body)?;
    if m.instance_kind() != instance {
        return Err(OpenError::InstanceKind);
    }
    Ok(m)
}

/// Read a message's body without verifying it: only to find which node
/// claims to have sent it, so that the right key can verify it.
pub fn claimed_node(signed: &Signed) -> Option<String> {
    #[derive(Deserialize)]
    struct N {
        node: String,
    }
    serde_json::from_str::<N>(&signed.body).ok().map(|n| n.node)
}

/// The result of one self-check item (decision D-S2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    Ok,
    Failed,
    /// Not checked in this node's role (a worker runs no ticks and keeps
    /// its WhatsApp device disconnected).
    NotChecked,
}

/// A node's self-check (ADR-049 §2.2: "internet, WhatsApp connected, the
/// ticks run"; decision D-S2.1 adds the disk and the node's own jobs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelfCheck {
    pub internet: Check,
    pub disk: Check,
    pub jobs: Check,
    pub ticks: Check,
    pub whatsapp: Check,
}

/// A code-owned reason in a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    NoInternet,
    DiskLow,
    JobsNotRunning,
    TicksNotRunning,
    WhatsAppDown,
    /// S9: this machine has not linked its own WhatsApp device.
    NoWhatsAppDevice,
    /// The node is reconciling its data after a return (package S10).
    Reconciling,
}

/// A node's state (§2.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeState {
    pub working: bool,
    pub may_be_primary: bool,
    pub why: Vec<Reason>,
    /// The rare cases, rule A (operator decision of 2026-11-23): whether
    /// this node has ever received a confirmed copy of the primary's data
    /// (or was declared the installation's origin). A node without one
    /// reports `working = false` with `missing`, so no decider names it.
    /// Not a [`Reason`]: a decider of an older build would refuse an
    /// unknown reason and the report with it; it ignores this field.
    /// Absent from reports of older builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<CopyState>,
}

/// Rule A: a node's confirmed copy (see [`NodeState::copy`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CopyState {
    /// The node has the record of a confirmed copy.
    Confirmed,
    /// It has none: it may not be named primary.
    Missing,
}

impl NodeState {
    /// Rule A: the report says that this node has never received a
    /// confirmed copy (and so is not eligible).
    pub fn copy_missing(&self) -> bool {
        self.copy == Some(CopyState::Missing)
    }
}

/// The data clone's last transfers (package S5), wall-clock milliseconds,
/// for the dashboard only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneInfo {
    pub last_sent_wall: Option<i64>,
    pub last_received_wall: Option<i64>,
}

/// A node's report about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    #[serde(default)]
    pub operator: OperatorStatus,
    pub node: String,
    pub instance_kind: InstanceKind,
    /// Increases with every report of this node (the replay check).
    pub seq: u64,
    /// The node's wall clock at sending (the replay window only).
    pub sent_at_wall: i64,
    pub self_check: SelfCheck,
    pub state: NodeState,
    /// The highest term this node has seen in a stored answer.
    pub term_seen: u64,
    /// The list version of the node's last answer (assumption A9).
    pub list_version: Option<String>,
    pub clone: CloneInfo,
    /// Package S3, a long act: the validity this node asks for (an act whose
    /// maximum is longer than an ordinary act's). The decider gives it only
    /// to the node it names as primary, at most [`MAX_VALIDITY_MS`]; absent
    /// for the normal validity (and in reports of older builds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub want_validity_ms: Option<u64>,
    /// While the node reconciles after its return (package S10): counts
    /// only, never a table name or a row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciling: Option<ReconcileCounts>,
    /// Review of the takeover fixes, M1: the nonce this node's signer broker
    /// issued immediately before this report (32 lowercase hex digits,
    /// random, single use). The decider echoes it in its answer
    /// ([`Answer::broker_nonce`]); the broker counts the answer's validity
    /// from the moment it issued the nonce. Absent from a node without a
    /// broker and from reports of older builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_nonce: Option<String>,
}

/// Whether `n` has the form of a report's broker nonce (32 lowercase hex
/// digits).
pub fn valid_broker_nonce(n: &str) -> bool {
    n.len() == 32 && n.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

/// The counts of a return's change records (package S10).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileCounts {
    /// Records to send to the primary.
    pub open: u64,
    /// Records waiting for package S11 (the agent) or the operator.
    pub waiting: u64,
    /// Records closed (applied, kept by a rule, or answered).
    pub closed: u64,
    /// Fix round of S10, L4: outbound rows whose send is unknown (claimed,
    /// no send recorded) that the primary sends again: the duplicate ADR-049
    /// §2.4 accepts, counted.
    #[serde(default)]
    pub unknown_sends: u64,
}

/// The largest validity a decider gives or accepts in its settings (review
/// S1-01; package S3's long answers are bounded by it too).
pub const MAX_VALIDITY_MS: u64 = 300_000;

/// The longest promise a node makes (review S2b-03): `[swarm] promise_for`
/// is refused above it, and a promise record of another boot, unreadable or
/// of an unknown format binds its node for this long from the moment it is
/// found.
pub const MAX_PROMISE_MS: u64 = 300_000;

/// The largest clock-rate difference from real time the design assumes
/// (A1), for the decider's and the nodes' load checks.
pub const RHO: f64 = 0.001;

impl Message for Report {
    const KIND: Kind = Kind::Report;
    fn instance_kind(&self) -> InstanceKind {
        self.instance_kind
    }
}

/// A node of the ordered list with its public key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeKey {
    pub name: String,
    pub public_key: String,
}

/// The version of an ordered list: the first 16 hex digits of the SHA-256
/// of its `name public_key` lines in order.
pub fn list_version(nodes: &[NodeKey]) -> String {
    let mut h = Sha256::new();
    for n in nodes {
        h.update(n.name.as_bytes());
        h.update(b" ");
        h.update(n.public_key.trim().as_bytes());
        h.update(b"\n");
    }
    h.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Why an answer names nobody, or names the primary while a change waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Note {
    /// No node is working.
    NoWorkingNode,
    /// The primary lost the job; the next is named after the old primary's
    /// validity and the grace have passed.
    HandoverWaiting,
    /// The decider restarted; it names no other node until the validity and
    /// the grace have passed since its start (assumption A3).
    RestartWaiting,
    /// The decider's state file is missing.
    StateMissing,
    /// The decider's state file cannot be read.
    StateDamaged,
    /// The decider's state file was written by a newer version.
    StateNewer,
}

impl Note {
    pub fn text(self) -> &'static str {
        match self {
            Self::NoWorkingNode => "no node of the list is working",
            Self::HandoverWaiting => "the primary lost the job; the next is named after its validity and the grace",
            Self::RestartWaiting => "the decider restarted; it names no other node until the validity and the grace have passed",
            Self::StateMissing => "the decider's state file is missing; it names nobody until the operator restores it or runs init",
            Self::StateDamaged => "the decider's state file cannot be read; it names nobody",
            Self::StateNewer => "the decider's state file is from a newer version; it names nobody and never guesses a conversion. To roll back: stop the decider and all nodes; record the greatest term in the state and every node; move the state and push store aside privately; run the selected binary init --term-floor with a value above that greatest term; start the decider, wait its full startup hold, then start nodes. Do not relabel the file. Open problem identities and push registrations are lost and must be restored or registered again; open problems may be announced again once",
        }
    }
}

/// The decider's answer to one report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    #[serde(default)]
    pub push_receipts: Vec<PushReceipt>,
    #[serde(default)]
    pub history: Vec<HistoryEntry>,
    #[serde(default)]
    pub observations: Vec<Observation>,
    /// The node whose report this answers.
    pub to: String,
    /// The `seq` of the report this answers.
    pub seq: u64,
    pub instance_kind: InstanceKind,
    /// The primary, or nobody.
    pub primary: Option<String>,
    pub term: u64,
    /// How long, from the moment the node SENT its report, the answer may
    /// be used (§6: measured on the node's own sleep-counting clock).
    pub validity_ms: u64,
    /// The newest list's version and its nodes with their keys; while a
    /// list change waits (A9), the nodes of both lists.
    pub list_version: String,
    pub nodes: Vec<NodeKey>,
    /// The decider's wall clock, for display only.
    pub as_of_wall: i64,
    pub note: Option<Note>,
    /// Review of the takeover fixes, M1: the report's
    /// [`Report::broker_nonce`], echoed (absent when the report had none,
    /// and in answers of older deciders, which the broker then refuses as a
    /// proof of the role).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_nonce: Option<String>,
}

impl Message for Answer {
    const KIND: Kind = Kind::Answer;
    fn instance_kind(&self) -> InstanceKind {
        self.instance_kind
    }
}

/// A node's request for the decider's term history (for the dashboard,
/// package S13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRequest {
    pub node: String,
    pub instance_kind: InstanceKind,
    pub sent_at_wall: i64,
    /// Entries with a term at or above this one.
    pub since_term: u64,
}

impl Message for HistoryRequest {
    const KIND: Kind = Kind::HistoryRequest;
    fn instance_kind(&self) -> InstanceKind {
        self.instance_kind
    }
}

/// Why the decider changed what it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// The first primary.
    First,
    /// The primary stopped reporting "working"; another node took over.
    Takeover,
    /// A higher node of the list worked for the stable period and got the
    /// job back.
    Return,
    /// The primary reported "not allowed to be primary" and an allowed node
    /// works.
    NotAllowed,
    /// The primary lost the job; the decider names nobody until the next
    /// may be named.
    Withdrawn,
    /// The withdrawn primary works again before another was named.
    Reinstated,
    /// A changed node list took effect.
    ListApplied,
    /// The operator created the state file.
    Init,
}

/// One entry of the decider's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub term: u64,
    pub primary: Option<String>,
    pub at_wall: i64,
    pub change: Change,
    /// Finding 4 after the acceptance on the final build: the entry is of
    /// the decider's own restart (it named nobody to a node that reported
    /// before the stored primary did, and named the stored primary again
    /// once it reported); not a withdrawal of the primary. Absent from older
    /// deciders; ignored by older nodes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restart: bool,
}

/// The name of a restart's wait in the history, the journal and the status.
pub const RESTART_WAITING_LABEL: &str = "restart: waiting for the stored primary's report";
/// The name of its end, when the stored primary reported.
pub const RESTART_REPORTED_LABEL: &str = "restart: the stored primary reported";

impl HistoryEntry {
    /// The entry's name for people: the change, or a restart's own name.
    pub fn label(&self) -> String {
        match (self.change, self.restart) {
            (Change::Withdrawn, true) => RESTART_WAITING_LABEL.into(),
            (Change::Reinstated, true) => RESTART_REPORTED_LABEL.into(),
            (c, _) => format!("{c:?}"),
        }
    }
}

/// The decider's answer to a history request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryAnswer {
    pub to: String,
    pub instance_kind: InstanceKind,
    pub entries: Vec<HistoryEntry>,
    pub as_of_wall: i64,
}

impl Message for HistoryAnswer {
    const KIND: Kind = Kind::HistoryAnswer;
    fn instance_kind(&self) -> InstanceKind {
        self.instance_kind
    }
}

/// A node continuing on promises asks every other node of its list to take
/// no permit for a stated time (package S2b). Signed with the asking node's
/// reporter key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromiseRequest {
    /// The asking node.
    pub node: String,
    /// The node asked.
    pub to: String,
    pub instance_kind: InstanceKind,
    /// The term of the asking node's last answer, which names it.
    pub term: u64,
    /// The list version of that answer (review S2b-01): a node whose own
    /// stored answer has another version refuses.
    #[serde(default)]
    pub list_version: String,
    /// The asking node's wall clock (the replay window only).
    pub sent_at_wall: i64,
    /// Random, so that two requests are never the same message.
    pub nonce: String,
}

impl Message for PromiseRequest {
    const KIND: Kind = Kind::PromiseRequest;
    fn instance_kind(&self) -> InstanceKind {
        self.instance_kind
    }
}

/// Why a node did not promise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromiseRefusal {
    /// This node reached the decider in its probe.
    ReachesDecider,
    /// This node's last answer names it with a term equal to or higher than
    /// the requester's.
    NamesMe,
    /// This node is itself continuing on promises.
    OnPath,
    /// This node has stored an answer of a higher term than the requester's
    /// (whoever it names; review S2b-01).
    HigherTerm,
    /// This node's stored answer has another list version than the
    /// requester's (review S2b-01).
    OtherList,
}

impl PromiseRefusal {
    pub fn text(self) -> &'static str {
        match self {
            Self::ReachesDecider => "refused: I can reach the decider",
            Self::NamesMe => "refused: my last answer names me with an equal or higher term",
            Self::OnPath => "refused: I am continuing on promises myself",
            Self::HigherTerm => "refused: I have seen an answer of a higher term",
            Self::OtherList => "refused: my answer has another node list",
        }
    }
}

/// The answer to a [`PromiseRequest`], signed with the answering node's
/// reporter key. A refused promise is still stored by the answering node and
/// binds it until its end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromiseReply {
    /// The answering node.
    pub node: String,
    /// The asking node.
    pub to: String,
    pub instance_kind: InstanceKind,
    /// The requester's term, echoed.
    pub term: u64,
    /// The request's nonce, echoed.
    pub nonce: String,
    /// The promise's length in milliseconds, when promised.
    pub promised_ms: Option<u64>,
    pub refused: Option<PromiseRefusal>,
}

impl Message for PromiseReply {
    const KIND: Kind = Kind::PromiseReply;
    fn instance_kind(&self) -> InstanceKind {
        self.instance_kind
    }
}

/// A clone receiver's result, signed with its reporter key: the database,
/// the content hash of the file it installed (or would have), its term, and
/// whether its final step installed it or refused with the named reason.
/// The sender keeps its candidate as "what the peer has" only on an
/// installed receipt for that hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloneReceipt {
    /// The receiving node.
    pub node: String,
    /// The sending node.
    pub to: String,
    pub instance_kind: InstanceKind,
    pub db: String,
    pub sha256: String,
    pub term: u64,
    /// Fix round of S6 (L2): the sender's random value for this transfer;
    /// a receipt confirms only the transfer that carried it.
    pub nonce: String,
    pub installed: bool,
    pub refusal: Option<String>,
    pub at_wall: i64,
}

/// The primary's answer to one change record (package S10), signed with
/// its reporter key: the record is closed on the returning node only on
/// this answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeAnswer {
    /// The answering node (the primary).
    pub node: String,
    /// The returning node.
    pub to: String,
    pub instance_kind: InstanceKind,
    pub record: String,
    /// `applied`, `already` (applied before, or the primary has the row) or
    /// `refused` (the owning module's validation; `reason`).
    pub outcome: String,
    pub reason: Option<String>,
    /// D-S10.1: the row's old and new id when the primary used the id for
    /// another row.
    pub new_id: Option<(String, String)>,
}

impl Message for ChangeAnswer {
    const KIND: Kind = Kind::ChangeAnswer;
    fn instance_kind(&self) -> InstanceKind {
        self.instance_kind
    }
}

/// A primary's signed acknowledgement that it holds the completed return.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReturnAck {
    pub primary_term: u64,
    pub node: String,
    pub to: String,
    pub instance_kind: InstanceKind,
    pub return_term: u64,
    pub completion: std::collections::BTreeMap<String, String>,
}

impl Message for ReturnAck {
    const KIND: Kind = Kind::ReturnAck;

    fn instance_kind(&self) -> InstanceKind {
        self.instance_kind
    }
}

/// Fix round of S10, H4: the content hashes of the files `node` took over
/// with (per shared database) in `term`, for the returning node `to`,
/// signed with `node`'s reporter key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TakeOver {
    pub node: String,
    pub to: String,
    pub instance_kind: InstanceKind,
    pub term: u64,
    /// Compatibility projection of the hash entries in `databases`.
    pub hashes: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub databases: std::collections::BTreeMap<String, TakeOverDatabase>,
}

/// Explicit promotion evidence for every shared database (S10 F3/F5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag="state", rename_all="kebab-case", deny_unknown_fields)]
pub enum TakeOverDatabase { Hash { sha256: String }, Absent, Unknown }

impl Message for TakeOver {
    const KIND: Kind = Kind::TakeOver;
    fn instance_kind(&self) -> InstanceKind {
        self.instance_kind
    }
}

impl Message for CloneReceipt {
    const KIND: Kind = Kind::CloneReceipt;
    fn instance_kind(&self) -> InstanceKind {
        self.instance_kind
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SigningKey {
        SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap()
    }

    fn report(kind: InstanceKind) -> Report {
        let ok = Check::Ok;
        Report {
            operator: Default::default(),
            node: "node-a".into(),
            instance_kind: kind,
            seq: 1,
            sent_at_wall: 1,
            self_check: SelfCheck { internet: ok, disk: ok, jobs: ok, ticks: Check::NotChecked, whatsapp: Check::NotChecked },
            state: NodeState { working: true, may_be_primary: true, why: vec![], copy: None },
            term_seen: 0,
            list_version: None,
            clone: CloneInfo::default(),
            want_validity_ms: None,
            reconciling: None,
            broker_nonce: None,
        }
    }

    #[test]
    fn a_signature_binds_the_kind_and_the_instance_kind() {
        let k = key();
        let pk = k.public_key_b64();
        let s = seal(&k, &report(InstanceKind::Test));
        assert_eq!(open::<Report>(&pk, InstanceKind::Test, &s).unwrap().node, "node-a");
        assert_eq!(open::<Report>(&pk, InstanceKind::Live, &s).unwrap_err(), OpenError::Signature);
        assert_eq!(open::<Answer>(&pk, InstanceKind::Test, &s).unwrap_err(), OpenError::Signature, "a report is not an answer");
        // A changed body does not verify.
        let mut forged = s.clone();
        forged.body = forged.body.replace("\"working\":true", "\"working\":false");
        assert_eq!(open::<Report>(&pk, InstanceKind::Test, &forged).unwrap_err(), OpenError::Signature);
        // Another key does not verify.
        assert_eq!(open::<Report>(&key().public_key_b64(), InstanceKind::Test, &s).unwrap_err(), OpenError::Signature);
        assert_eq!(claimed_node(&s).as_deref(), Some("node-a"));
    }

    #[test]
    fn a_body_that_names_another_instance_kind_is_refused() {
        // Signed under the test domain, body says live.
        let k = key();
        let body = serde_json::to_string(&report(InstanceKind::Live)).unwrap();
        let sig = k.sign(&message(Kind::Report, InstanceKind::Test, &body));
        let s = Signed { body, sig };
        assert_eq!(open::<Report>(&k.public_key_b64(), InstanceKind::Test, &s).unwrap_err(), OpenError::InstanceKind);
    }

    #[test]
    fn the_list_version_follows_names_keys_and_order() {
        let a = NodeKey { name: "a".into(), public_key: "K1".into() };
        let b = NodeKey { name: "b".into(), public_key: "K2".into() };
        let v = list_version(&[a.clone(), b.clone()]);
        assert_eq!(v.len(), 16);
        assert_ne!(v, list_version(&[b.clone(), a.clone()]));
        assert_ne!(v, list_version(&[a.clone(), NodeKey { public_key: "K3".into(), ..b }]));
        assert_eq!(v, list_version(&[a, NodeKey { name: "b".into(), public_key: " K2 ".into() }]));
    }
}

/// Closed vocabulary only: a worker never sends an error body or agent text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind { LinkDevice, RenewTailnetKey, Backup, OffsiteBackup, Generations, Disk, Jobs, Ticks, WhatsApp, Approvals }
pub const ALERT_KINDS: &[AlertKind] = &[
    AlertKind::LinkDevice,AlertKind::RenewTailnetKey,AlertKind::Backup,AlertKind::OffsiteBackup,
    AlertKind::Generations,AlertKind::Disk,AlertKind::Jobs,AlertKind::Ticks,AlertKind::WhatsApp,AlertKind::Approvals,
];
impl AlertKind {
    pub fn word(self) -> &'static str { match self {
        Self::LinkDevice=>"link-device", Self::RenewTailnetKey=>"renew-tailnet-key", Self::Backup=>"backup", Self::OffsiteBackup=>"offsite-backup",
        Self::Generations=>"generations", Self::Disk=>"disk", Self::Jobs=>"jobs", Self::Ticks=>"ticks", Self::WhatsApp=>"whatsapp", Self::Approvals=>"approvals",
    }}
    pub fn text(self) -> &'static str { match self {
        Self::LinkDevice=>"link its WhatsApp device", Self::RenewTailnetKey=>"renew its private network key",
        Self::Backup=>"check its backup", Self::OffsiteBackup=>"check its off-site backup", Self::Generations=>"check its update", Self::Disk=>"make disk space",
        Self::Jobs=>"check its local jobs", Self::Ticks=>"check its control jobs", Self::WhatsApp=>"check its WhatsApp connection", Self::Approvals=>"review approvals after the takeover",
    }}
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorStatus {
    /// Timestamp of a repeated local signer-inspector loss episode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer_inspector_episode: Option<i64>,
    /// Unknown is not a clear condition. Other independent kinds still report.
    #[serde(default)]
    pub unknown_alerts: Vec<AlertKind>,
    #[serde(default)]
    pub return_unknown: bool,
    /// Decider-owned snapshot, taken once at promotion, never from a later count.
    #[serde(default)]
    pub approval_review: Option<ApprovalReview>,
    /// A failed local read is unknown, never evidence of zero pending requests.
    #[serde(default)]
    pub approval_count_error: bool,
    #[serde(default)]
    pub sent_notices: Vec<SentNotice>,
    #[serde(default)]
    pub episodes: Vec<AlertEpisode>,
    #[serde(default)]
    pub pending_approvals: u64,
    #[serde(default)]
    pub answer_remaining_ms: Option<u64>,
    pub alerts: Vec<AlertKind>,
    pub tailnet_key_expiry_wall: Option<i64>,
    pub return_id: Option<String>,
    #[serde(default)]
    pub return_started_wall: Option<i64>,
    /// F-S (after the third upgrade): why this node's window supervisor
    /// (the rollback target's binary) cannot run, from a closed list, and
    /// since when. Absent when it runs, and in reports of older builds (an
    /// older reader ignores it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<SupervisorProblem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whatsapp_role_problem: Option<WhatsAppRoleProblem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_problem: Option<CopyProblem>,
    /// The decider's certificate, when it has [`DECIDER_CERT_WARN_DAYS`]
    /// days or less left: as the decider's front served it on this node's
    /// own connections, or (when none was seen lately) as delivered by the
    /// certificate job on this node's machine
    /// (`tools/deploy/setup-decider-cert.sh`). Its renewal or delivery has
    /// failed. Absent otherwise, and in reports of older builds (an older
    /// reader ignores it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decider_certificate: Option<DeciderCertificate>,
    /// M4 (review after the acceptance): the notices this node owes for
    /// returns it closed because a later serving term interrupted them. A
    /// worker has no permit to send, so the primary sends them for it, keyed
    /// by this node's key; the node drops one once its (cloned) queue shows
    /// it sent. Absent in reports of older builds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub superseded: Vec<SupersededOwed>,
}
/// Days before the end of the decider's certificate at which a node whose
/// machine renews it reports it (one needs-you line and one notice).
pub const DECIDER_CERT_WARN_DAYS: i64 = 14;
/// The decider's certificate that a node's machine renews and delivers:
/// the end of the delivered certificate's validity (Unix milliseconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeciderCertificate {
    pub not_after_wall: i64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyProblem {
    pub since_wall: i64,
    pub damaged: bool,
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhatsAppRoleProblem {
    pub since_wall: i64,
    pub cause: WhatsAppRoleCause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WhatsAppRoleCause {
    DeciderUrlOverride,
    ClockTimeout,
    ClockReadFailed,
    SettingsRefused,
}

/// M4: one owed notice of a closed interrupted return, in closed words and
/// counts (the primary renders the text).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupersededOwed {
    /// `swarm:superseded:<this node>:<return id>`.
    pub key: String,
    /// The node whose return it was (empty: several, from an earlier build).
    #[serde(default)]
    pub return_node: String,
    #[serde(default)]
    pub returns: u64,
    /// Records not applied, kept in `file`.
    pub kept: u64,
    #[serde(default)]
    pub file: Option<String>,
    /// The operator's decisions in it: applied since, could not be applied
    /// (kept in `decided_file` with the reason), still waiting.
    #[serde(default)]
    pub applied: u64,
    #[serde(default)]
    pub failed: u64,
    #[serde(default)]
    pub waiting: u64,
    #[serde(default)]
    pub decided_file: Option<String>,
}
/// F-S: a window supervisor that cannot run, and since when (the episode).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorProblem {
    pub cause: SupervisorCause,
    pub since_wall: i64,
    /// M1 (review after the acceptance): when an install refused to start
    /// because of this cause (the supervisor it would use could not run).
    /// The problem then needs the operator: it is a notice, not only a line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_refused_wall: Option<i64>,
}
/// F-S: the closed list of why the window supervisor cannot run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SupervisorCause {
    /// The supervisor binary refuses `nucleus.toml` because of a key it
    /// does not know (a key of a newer build).
    SettingsRefused { key: String },
    /// `<generations dir>/supervisor/nucleus` is missing or not executable.
    SupervisorMissing,
    /// It did not start, or ended at once with this status, for another
    /// reason (from the job's own line, finding 5).
    StartFailed { status: Option<i32> },
}
impl SupervisorCause {
    /// Whether the key has the form of a TOML key path this code names.
    pub fn key_ok(key: &str) -> bool {
        !key.is_empty() && key.len() <= 64 && key.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
    }
    /// One code-owned phrase.
    pub fn text(&self) -> String {
        match self {
            Self::SettingsRefused { key } if Self::key_ok(key) => format!("refuses nucleus.toml because of the key `{key}` (and possibly others of this build), which its older build does not know"),
            Self::SettingsRefused { .. } => "refuses nucleus.toml because of a key its older build does not know".into(),
            Self::SupervisorMissing => "is missing (the generations folder has no supervisor/nucleus)".into(),
            Self::StartFailed { status: Some(n) } => format!("did not start or ended at once with status {n}"),
            Self::StartFailed { status: None } => "did not start".into(),
        }
    }
    /// Whether two causes are of the same kind (L3: an episode is keyed by
    /// the kind, so removing the one key the older loader named and
    /// meeting the next is the same problem).
    pub fn same_kind(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
    /// The two causes the node's own check finds before the job fails.
    pub fn found_by_check(&self) -> bool {
        matches!(self, Self::SettingsRefused { .. } | Self::SupervisorMissing)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem { pub kind: AlertKind, pub key: String, pub since_wall: i64 }
/// Signed by the decider as part of its answer; display/notice input only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub report: Report,
    pub received_wall: i64,
    pub problems: Vec<Problem>,
    pub down_since_wall: Option<i64>,
    pub return_since_wall: Option<i64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushSubscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
}
/// The operator's act route uploads this private material over signed HTTPS.
/// It is never included in an answer, report, history or dashboard read.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subscribe {
    pub node: String,
    pub instance_kind: InstanceKind,
    pub sent_at_wall: i64,
    pub subscription: PushSubscription,
    pub vapid_pkcs8: String,
}
impl Message for Subscribe {
    const KIND: Kind = Kind::PushSubscription;
    fn instance_kind(&self)->InstanceKind { self.instance_kind }
}

#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct PushReceipt {pub at_wall:i64,pub state:String}

#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct AlertEpisode {pub kind:AlertKind,pub key:String}

#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(rename_all="kebab-case")]
pub enum NoticeKind {Blocked,Action,FirstDown,DeciderOutage}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
pub struct SentNotice {pub kind:NoticeKind,pub at_wall:i64}

/// Only node names, a term and a count; no approval contents or grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalReview {
    pub term: u64,
    pub primary: String,
    pub previous: String,
    pub pending: Option<u64>,
}
/// Closed push texts. No registration carries a node's text or dashboard address.
pub const NO_REPORTS_NOTICE: &str = "Nucleus: the decider receives no report from any node. If Nucleus still answers on WhatsApp, a node is serving and only the decider connection is affected. Open this dashboard to check the nodes.";
/// Rule A (operator decision of 2026-11-23): the no-primary push when the
/// nodes that report have never received a confirmed copy, so none may
/// serve.
pub const NO_WORKING_REPORTS_NOTICE: &str = "Nucleus: no node reports working to the decider. If Nucleus still answers on WhatsApp, a node is serving and only the decider connection is affected. Open this dashboard to check the nodes.";
