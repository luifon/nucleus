//! The ADR-040 §6 operator confirmation of the dashboard's operator-mutation
//! routes (ADR-042 §4.2): accepting a skill or knowledge suggestion needs a
//! fresh passkey or TOTP confirmation that unlocks that browser for 15
//! minutes.
//!
//! ADR-040 is built on another branch. Until it lands, every route calls
//! [`require_fresh_operator_confirmation`] with [`Adr040NotBuilt`], which
//! refuses every request: the dashboard cannot accept, and the operator
//! accepts from the terminal (`nucleus skills suggestions accept`,
//! `nucleus agents knowledge accept`). ADR-040 replaces `Adr040NotBuilt`
//! with its cookie check; the routes do not change.

use axum::http::HeaderMap;

/// Decides whether a request carries a fresh operator confirmation.
pub trait OperatorConfirmation: Send + Sync {
    fn check(&self, headers: &HeaderMap) -> Result<(), String>;
}

/// The check before ADR-040 exists: refuses every request (fails closed).
pub struct Adr040NotBuilt;

impl OperatorConfirmation for Adr040NotBuilt {
    fn check(&self, _headers: &HeaderMap) -> Result<(), String> {
        Err("accepting on the dashboard needs the operator confirmation of ADR-040 (passkey or TOTP), which this \
             build does not have yet; accept from the terminal instead"
            .into())
    }
}

/// The one check every operator-mutation route calls.
pub fn require_fresh_operator_confirmation(check: &dyn OperatorConfirmation, headers: &HeaderMap) -> Result<(), String> {
    check.check(headers)
}

/// Tests of the routes behind the check.
#[cfg(test)]
pub struct ConfirmedForTest;

#[cfg(test)]
impl OperatorConfirmation for ConfirmedForTest {
    fn check(&self, _headers: &HeaderMap) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn before_adr_040_every_request_is_refused() {
        let mut h = HeaderMap::new();
        h.insert("cookie", "nucleus_confirm=anything".parse().unwrap());
        assert!(require_fresh_operator_confirmation(&Adr040NotBuilt, &h).is_err());
        assert!(require_fresh_operator_confirmation(&Adr040NotBuilt, &HeaderMap::new()).is_err());
    }
}
