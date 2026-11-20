//! A permit for a unit test of a caller (`#[cfg(test)]`): production
//! permits come only from `gate::permit`.

use std::time::Duration;

use super::{ActionKind, Permit};

pub(crate) fn test_permit(kind: ActionKind, term: u64, deadline: Option<Duration>) -> Permit {
    Permit { kind, term, deadline, max: Duration::ZERO, long: None }
}
