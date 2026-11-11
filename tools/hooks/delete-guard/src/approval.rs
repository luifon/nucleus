//! The integration point for ADR-040 operator approvals.
//!
//! Every delete that ADR-041 §1.5 sends to the operator reaches
//! [`operator_approval`] with the shared request record of ADR-040 §2: the
//! action hash of the resolved command and the dry-run manifest with its
//! manifest hash. ADR-040 is not built yet, so the function grants nothing:
//! the guard refuses every such delete and says that operator approval is
//! required.
//!
//! When ADR-040 is built, this function is the only code to change. It
//! records the request (first attempt) or looks up the grant named by the
//! attempt (a later attempt carries the request number), and returns
//! `Granted` only when the stored action hash and manifest hash both equal
//! the ones in `req`, within the grant's time limit, once.

use crate::policy::Case;
use std::path::Path;

/// The request record ADR-040 and ADR-041 share.
#[derive(Debug)]
pub struct ApprovalRequest<'a> {
    pub session_id: Option<&'a str>,
    pub cwd: &'a Path,
    /// The command, without the guard's token comment.
    pub command: &'a str,
    /// SHA-256 over the tool name, the command, the working folder and the
    /// session (ADR-040 §2 "the approved object").
    pub action_hash: String,
    /// The dry-run list, one line per item, sorted.
    pub manifest: &'a [String],
    /// SHA-256 over the manifest lines.
    pub manifest_hash: String,
    pub cases: &'a [Case],
}

#[derive(Debug, PartialEq, Eq)]
pub enum OperatorDecision {
    /// The operator approved exactly this action hash and manifest hash.
    Granted,
    /// No approval; the text says why.
    NotGranted(String),
}

/// ADR-040: decide a delete that needs the operator. Not built yet: never
/// grants.
pub fn operator_approval(_req: &ApprovalRequest) -> OperatorDecision {
    OperatorDecision::NotGranted(
        "operator approval (ADR-040) is required, and the approval mechanism is not built yet"
            .into(),
    )
}
