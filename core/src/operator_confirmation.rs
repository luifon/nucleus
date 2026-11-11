//! The operator confirmation of ADR-040 §6, as one named check.
//!
//! Dashboard routes that change state on the operator's behalf (the broker
//! unlock and the live login view's input of ADR-045, and later the
//! approval and accept routes) call [`require_operator_confirmation`]
//! before doing anything. ADR-040 (passkey or TOTP confirmation, a
//! 15-minute HttpOnly same-site cookie) is not built yet, so the check
//! refuses every request: the routes fail closed until it is. When ADR-040
//! is built, this function is the one place that changes.

/// A route that needs the confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmedRoute {
    /// ADR-045 §4: unlock the machine's broker from the dashboard.
    BrokerUnlock,
    /// ADR-045 §6: input into the live view of the broker's login page.
    LiveLoginInput,
}

impl ConfirmedRoute {
    pub fn name(&self) -> &'static str {
        match self {
            ConfirmedRoute::BrokerUnlock => "broker unlock",
            ConfirmedRoute::LiveLoginInput => "live login view input",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{route} needs the ADR-040 operator confirmation: {reason}")]
pub struct ConfirmationRefused {
    pub route: &'static str,
    pub reason: &'static str,
}

/// Check that the request carries a valid operator confirmation.
/// `cookie_header` is the request's `Cookie` header. Refuses every request
/// in this build.
pub fn require_operator_confirmation(route: ConfirmedRoute, cookie_header: Option<&str>) -> Result<(), ConfirmationRefused> {
    let _ = cookie_header;
    Err(ConfirmationRefused { route: route.name(), reason: "the confirmation (ADR-040) is not built yet, so this route is refused" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fails_closed_until_adr040() {
        for r in [ConfirmedRoute::BrokerUnlock, ConfirmedRoute::LiveLoginInput] {
            assert!(require_operator_confirmation(r, None).is_err());
            assert!(require_operator_confirmation(r, Some("nucleus_confirm=anything")).is_err());
        }
    }
}
