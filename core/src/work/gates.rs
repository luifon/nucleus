//! The three gates of a run's joined work (ADR-049 P9): one pure function
//! over stored results, each bound to the commit it is about. It reads no
//! session text, no file and no database: the run driver passes the values
//! stored in `runs` and `run_reviews` ([`crate::work::store::GateFacts`]).
//!
//! - Tests: passed on exactly the integration commit (`not_run`, a
//!   repository with no test command, passes; P10 refuses merge for it).
//! - Review: the latest review is of exactly the integration commit and has
//!   no high finding.
//! - Secrets: the secret guard passed over the added lines of
//!   `base..integration` and every join commit's header, scanned for
//!   exactly the integration commit.
//!
//! A result about another commit is no result: the gate is pending.

use super::store::GateFacts;

/// One gate's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// Passed on the integration commit.
    Passed,
    /// Failed on the integration commit.
    Failed,
    /// No result for the integration commit (none, or one about another
    /// commit).
    Pending,
}

/// The three gates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gates {
    pub tests: Gate,
    pub review: Gate,
    pub secrets: Gate,
}

impl Gates {
    /// Every gate passed: the run may be published (P10).
    pub fn all_passed(&self) -> bool {
        self.tests == Gate::Passed && self.review == Gate::Passed && self.secrets == Gate::Passed
    }
}

/// The value `tests_status` has when the tests passed.
pub const TESTS_PASSED: &str = "passed";
/// The value `tests_status` has when the repository has no test command
/// (`run_command` ran nothing). It passes the tests gate: there is nothing to
/// run. P10 must refuse result mode merge for such a run (plan §3.5: a merge
/// needs passing tests on the exact commit).
pub const TESTS_NOT_RUN: &str = "not_run";
/// The value `secrets_status` has when the guard found nothing.
pub const SECRETS_CLEAN: &str = "clean";

/// The gates of a run from its stored facts.
pub fn evaluate(f: &GateFacts) -> Gates {
    let Some(integ) = f.integration_sha.as_deref().filter(|s| !s.is_empty()) else {
        return Gates { tests: Gate::Pending, review: Gate::Pending, secrets: Gate::Pending };
    };
    let on = |sha: &Option<String>| sha.as_deref() == Some(integ);
    let tests = match (on(&f.tested_sha), f.tests_status.as_deref()) {
        (true, Some(TESTS_PASSED | TESTS_NOT_RUN)) => Gate::Passed,
        (true, Some(_)) => Gate::Failed,
        _ => Gate::Pending,
    };
    let review = match (on(&f.review_sha), f.review_high) {
        (true, Some(0)) => Gate::Passed,
        (true, Some(_)) => Gate::Failed,
        _ => Gate::Pending,
    };
    let secrets = match (on(&f.secrets_sha), f.secrets_status.as_deref()) {
        (true, Some(SECRETS_CLEAN)) => Gate::Passed,
        (true, Some(_)) => Gate::Failed,
        _ => Gate::Pending,
    };
    Gates { tests, review, secrets }
}

#[cfg(test)]
mod tests {
    use super::*;

    const I: &str = "1111111111111111111111111111111111111111";
    const O: &str = "2222222222222222222222222222222222222222";

    /// Every combination of the three inputs: each input absent, on another
    /// commit, or on the integration commit with a passing or failing value.
    #[test]
    fn the_gate_table_over_every_combination() {
        // (sha, value, expected) per input.
        let tests: [(Option<&str>, Option<&str>, Gate); 8] = [
            (None, None, Gate::Pending),
            (Some(O), Some("passed"), Gate::Pending), // tested another commit
            (Some(O), Some("failed"), Gate::Pending),
            (Some(I), Some("passed"), Gate::Passed),
            (Some(I), Some("failed"), Gate::Failed),
            (Some(I), Some("timeout"), Gate::Failed),
            (Some(I), Some("not_run"), Gate::Passed), // no test command configured
            (Some(O), Some("not_run"), Gate::Pending),
        ];
        let reviews: [(Option<&str>, Option<i64>, Gate); 5] = [
            (None, None, Gate::Pending),
            (Some(O), Some(0), Gate::Pending), // reviewed another commit
            (Some(O), Some(2), Gate::Pending),
            (Some(I), Some(0), Gate::Passed),
            (Some(I), Some(1), Gate::Failed),
        ];
        let secrets: [(Option<&str>, Option<&str>, Gate); 5] = [
            (None, None, Gate::Pending),
            (Some(O), Some("clean"), Gate::Pending),
            (Some(O), Some("hit"), Gate::Pending),
            (Some(I), Some("clean"), Gate::Passed),
            (Some(I), Some("hit: credential-github"), Gate::Failed),
        ];
        let mut n = 0;
        for t in &tests {
            for r in &reviews {
                for s in &secrets {
                    let f = GateFacts {
                        integration_sha: Some(I.into()),
                        tested_sha: t.0.map(str::to_string),
                        tests_status: t.1.map(str::to_string),
                        review_sha: r.0.map(str::to_string),
                        review_high: r.1,
                        secrets_sha: s.0.map(str::to_string),
                        secrets_status: s.1.map(str::to_string),
                        ..Default::default()
                    };
                    let g = evaluate(&f);
                    assert_eq!(g, Gates { tests: t.2.clone(), review: r.2.clone(), secrets: s.2.clone() }, "{f:?}");
                    assert_eq!(g.all_passed(), t.2 == Gate::Passed && r.2 == Gate::Passed && s.2 == Gate::Passed);
                    n += 1;
                }
            }
        }
        assert_eq!(n, 200);
        // No integration commit: nothing passes.
        let g = evaluate(&GateFacts { tested_sha: Some(I.into()), tests_status: Some("passed".into()), ..Default::default() });
        assert_eq!(g, Gates { tests: Gate::Pending, review: Gate::Pending, secrets: Gate::Pending });
    }
}
