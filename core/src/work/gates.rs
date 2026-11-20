//! The three gates of a run's joined work (ADR-049 P9): one pure function
//! over stored results, each bound to the commit it is about. It reads no
//! session text, no file and no database: the run driver passes the values
//! stored in `runs` and `run_reviews` ([`crate::work::store::GateFacts`]).
//!
//! - Tests: passed on exactly the integration commit; `not run` (a
//!   repository with no test command) is its own value, publishable only in
//!   a mode that does not merge.
//! - Review: the latest review is of exactly the integration commit and has
//!   no high finding.
//! - Secrets: the secret guard passed over the added lines of
//!   `base..integration` and every join commit's header, scanned for
//!   exactly the integration commit.
//!
//! A result about another commit is no result: the gate is pending.

use super::store::GateFacts;

/// The version of the proof behind a "ran sandboxed" fact (review P11-03):
/// stored with each fact (`runs.tests_sandbox_rule`,
/// `items.build_sandbox_rule`) and stated by a node with its build check;
/// a merge by code accepts only facts of this version. Raise it whenever
/// what makes a command count as sandboxed changes (the profile, the
/// bubblewrap line, the probe, `counts_for_merge`). 1: the sandbox fix
/// round (macOS never counts; Linux only with the network off).
pub const SANDBOX_PROOF_VERSION: i64 = 1;

/// One gate's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// Passed on the integration commit.
    Passed,
    /// Failed on the integration commit.
    Failed,
    /// Tests only: no test command ran on the integration commit (the
    /// repository has none; review P9-05). A run may then be published as
    /// `branch` or `draft_pr`, never merged.
    NotRun,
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
    /// Merge only: the latest review of the integration commit by a runner
    /// of another vendor than every builder (review P9-04).
    pub independent: Gate,
    /// Merge only: every build check and the test run were recorded as
    /// having run sandboxed (review P9-01).
    pub sandboxed: bool,
}

impl Gates {
    /// The run may be published in a mode that merges (`merge`) or in one
    /// that does not (`branch`, `draft_pr`): the review and the secrets
    /// passed on the integration commit, and the tests passed — or, for a
    /// mode that does not merge, no test command ran (review P9-05).
    pub fn publishable(&self, merge: bool) -> bool {
        let tests = match self.tests {
            Gate::Passed => true,
            Gate::NotRun => !merge,
            _ => false,
        };
        let merge_extra = !merge || (self.independent == Gate::Passed && self.sandboxed);
        tests && self.review == Gate::Passed && self.secrets == Gate::Passed && merge_extra
    }
}

/// The value `tests_status` has when the tests passed.
pub const TESTS_PASSED: &str = "passed";
/// The value `tests_status` has when the repository has no test command
/// (`run_command` ran nothing): [`Gate::NotRun`].
pub const TESTS_NOT_RUN: &str = "not_run";
/// The value `secrets_status` has when the guard found nothing.
pub const SECRETS_CLEAN: &str = "clean";

/// The gates of a run from its stored facts.
pub fn evaluate(f: &GateFacts) -> Gates {
    let Some(integ) = f.integration_sha.as_deref().filter(|s| !s.is_empty()) else {
        return Gates { tests: Gate::Pending, review: Gate::Pending, secrets: Gate::Pending, independent: Gate::Pending, sandboxed: false };
    };
    let on = |sha: &Option<String>| sha.as_deref() == Some(integ);
    let tests = match (on(&f.tested_sha), f.tests_status.as_deref()) {
        (true, Some(TESTS_PASSED)) => Gate::Passed,
        (true, Some(TESTS_NOT_RUN)) => Gate::NotRun,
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
    let independent = match f.independent_high {
        Some(0) => Gate::Passed,
        Some(_) => Gate::Failed,
        None => Gate::Pending,
    };
    Gates { tests, review, secrets, independent, sandboxed: f.tests_sandboxed && f.builds_sandboxed }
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
            (Some(I), Some("not_run"), Gate::NotRun), // no test command configured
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
                  for ind in [None, Some(0), Some(1)] {
                    for (ts, bs) in [(false, false), (true, false), (false, true), (true, true)] {
                    let f = GateFacts {
                        integration_sha: Some(I.into()),
                        tested_sha: t.0.map(str::to_string),
                        tests_status: t.1.map(str::to_string),
                        review_sha: r.0.map(str::to_string),
                        review_high: r.1,
                        secrets_sha: s.0.map(str::to_string),
                        secrets_status: s.1.map(str::to_string),
                        independent_high: ind,
                        tests_sandboxed: ts,
                        builds_sandboxed: bs,
                        ..Default::default()
                    };
                    let g = evaluate(&f);
                    let ig = match ind { Some(0) => Gate::Passed, Some(_) => Gate::Failed, None => Gate::Pending };
                    assert_eq!(g, Gates { tests: t.2.clone(), review: r.2.clone(), secrets: s.2.clone(), independent: ig.clone(), sandboxed: ts && bs }, "{f:?}");
                    let others = r.2 == Gate::Passed && s.2 == Gate::Passed;
                    assert_eq!(g.publishable(true), t.2 == Gate::Passed && others && ig == Gate::Passed && ts && bs, "merge: {f:?}");
                    assert_eq!(g.publishable(false), matches!(t.2, Gate::Passed | Gate::NotRun) && others, "branch: {f:?}");
                    n += 1;
                    }
                  }
                }
            }
        }
        assert_eq!(n, 2400);
        // No integration commit: nothing passes.
        let g = evaluate(&GateFacts { tested_sha: Some(I.into()), tests_status: Some("passed".into()), ..Default::default() });
        assert_eq!(g, Gates { tests: Gate::Pending, review: Gate::Pending, secrets: Gate::Pending, independent: Gate::Pending, sandboxed: false });
    }
}

/// One reason a run whose plan asked for a merge is not merged by code
/// (ADR-049 P10, the sandbox fix round, P12 fix round finding P12-01). The
/// pipeline's `decide_mode` and the run page both take the reasons from
/// [`merge_blocks`]; the page shows all of them, the pipeline publishes as
/// branch with the first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeBlock {
    /// `allow_merge = false` for the repository.
    NotAllowed,
    /// A repository of the instance allows unsandboxed commands (S-09).
    Unsandboxed(String),
    /// The joined work touches an install or migration path, or adds a
    /// migration (`merge::forced_branch`).
    Forced(String),
    /// The tests did not pass on the joined work.
    Tests(Gate),
    /// A build check or the test run was not recorded as sandboxed under
    /// the current proof version.
    NotSandboxed,
    ThirdRunner,
    /// No independent review of the joined work yet: it runs when the run
    /// is published.
    IndependentPending,
    /// The independent review has high findings.
    IndependentFailed(i64),
}

impl MergeBlock {
    /// The code-owned text.
    pub fn text(&self) -> String {
        match self {
            MergeBlock::NotAllowed => "merge is not allowed for this repository (allow_merge = false)".into(),
            MergeBlock::Unsandboxed(why) | MergeBlock::Forced(why) => why.clone(),
            MergeBlock::Tests(Gate::Failed) => "the tests failed on the joined work; a merge needs passing tests".into(),
            MergeBlock::Tests(Gate::Pending) => "the tests have not run on the current joined work; a merge needs passing tests".into(),
            MergeBlock::Tests(_) => "no test command ran on the joined work; a merge needs passing tests".into(),
            MergeBlock::ThirdRunner => "a builder used the third runner; this run requires the operator and is never merged by code".into(),
            MergeBlock::NotSandboxed => {
                "the build checks or the test run did not run sandboxed; a merge needs sandboxed commands".into()
            }
            MergeBlock::IndependentPending => "no independent review of the joined work exists yet; it runs when the run is published".into(),
            MergeBlock::IndependentFailed(n) => format!("the independent review found {n} high finding(s)"),
        }
    }
}

/// What [`merge_blocks`] decides from besides the stored facts.
#[derive(Debug, Clone, Default)]
pub struct MergeInputs {
    pub allow_merge: bool,
    /// `WorkConfig::merge_blocked_by_unsandboxed`.
    pub unsandboxed: Option<String>,
    /// `merge::forced_branch` on `base..integration`.
    pub forced: Option<String>,
}

/// Every reason a merge-mode run is not merged by code, in the order the
/// pipeline checks them, from the inputs and the run's stored facts only
/// (never the machine's or the settings' state now beyond `inputs`).
pub fn merge_blocks(inputs: &MergeInputs, facts: &GateFacts) -> Vec<MergeBlock> {
    let g = evaluate(facts);
    let mut out = Vec::new();
    if facts.third_runner {out.push(MergeBlock::ThirdRunner);}
    if !inputs.allow_merge {
        out.push(MergeBlock::NotAllowed);
    }
    if let Some(why) = &inputs.unsandboxed {
        out.push(MergeBlock::Unsandboxed(why.clone()));
    }
    if let Some(why) = &inputs.forced {
        out.push(MergeBlock::Forced(why.clone()));
    }
    if g.tests != Gate::Passed {
        out.push(MergeBlock::Tests(g.tests.clone()));
    }
    if !g.sandboxed {
        out.push(MergeBlock::NotSandboxed);
    }
    match g.independent {
        Gate::Passed => {}
        Gate::Failed => out.push(MergeBlock::IndependentFailed(facts.independent_high.unwrap_or(0))),
        _ => out.push(MergeBlock::IndependentPending),
    }
    out
}

#[cfg(test)]
mod third_runner_tests {
    use super::*;
    #[test]
    fn third_runner_build_never_merges_by_code() {
        let f=GateFacts{third_runner:true,..Default::default()};
        assert!(merge_blocks(&MergeInputs{allow_merge:true,..Default::default()},&f).contains(&MergeBlock::ThirdRunner));
    }
}
