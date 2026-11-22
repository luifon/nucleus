//! Exhaustive tests of the two tables: every (state, event, actor) is
//! either a listed transition, written out below in the plan's terms
//! independently of the tables, or a refusal; and every listed transition
//! can be reached from the first state.

use super::*;
use std::collections::{BTreeSet, HashSet, VecDeque};

fn all_run_events() -> Vec<RunEvent> {
    use RunEvent as E;
    let mut v = vec![
        E::Prepared,
        E::HiddenFound,
        E::PlanProposed,
        E::LeadReplied,
        E::OperatorWrote,
        E::PlanRefused,
        E::PlanRefusedNoRetryLeft,
        E::PlanApproved,
        E::ChangeRequested,
        E::AllItemsJoined,
        E::ItemFailed,
        E::LeadBlocked,
        E::TestsPassed,
        E::TestsFailedRoundLeft,
        E::TestsFailedNoRound,
        E::ReviewClean,
        E::ReviewHighRoundLeft,
        E::ReviewHighNoRound,
        E::ReviewInvalidNoRetry,
        E::PublishRefused,
        E::SecretsFound,
        E::DefaultBranchMoved,
        E::RepoConfigChanged,
        E::BranchPushed,
        E::DraftPrOpened,
        E::SandboxSetup,
        E::EarlierPrFound,
        E::PublicationUnclear,
        E::TakeoverJoinLost,
        E::TakeoverJoinRebuilt,
        E::MergePushed,
        E::PrMerged,
        E::PrClosed,
        E::PrReopened,
        E::Cancel,
        E::SourceClosed,
        E::LabelRemoved,
        E::TextChanged,
        E::StepFailed,
    ];
    for s in RunState::ALL {
        v.push(E::Released { held_in: s });
        v.push(E::Retry { stopped_in: s });
    }
    // Every kind is covered (a new event must be added here).
    let kinds: HashSet<RunEventKind> = v.iter().map(|e| e.kind()).collect();
    assert_eq!(kinds.len(), 41, "a run event kind is missing from the test list");
    v
}

type RunKey = (&'static str, String, &'static str);

/// The run transitions of plan §2.5, written out: (state, event, actor) →
/// next state.
fn expected_run() -> BTreeSet<(RunKey, &'static str)> {
    use RunEvent as E;
    use RunState::*;
    let mut out = BTreeSet::new();
    let mut add = |from: &[RunState], ev: RunEvent, who: &[Who], to: RunState| {
        for f in from {
            for w in who {
                out.insert(((f.as_str(), format!("{ev:?}"), w.as_str()), to.as_str()));
            }
        }
    };
    let code = &[Who::Code][..];
    let op = &[Who::Operator][..];
    add(&[Queued], E::Prepared, code, Planning);
    add(&[Queued, Planning, Building, Reviewing, Publishing], E::HiddenFound, code, Held);
    for s in [Queued, Planning, Building, Reviewing, Publishing] {
        add(&[Held], E::Released { held_in: s }, op, s);
    }
    add(&[Planning], E::PlanProposed, &[Who::Lead], Planning);
    add(&[Planning], E::LeadReplied, &[Who::Lead], Planning);
    add(&[Planning], E::OperatorWrote, op, Planning);
    add(&[Planning], E::PlanRefused, code, Planning);
    add(&[Planning], E::PlanRefusedNoRetryLeft, code, Blocked);
    add(&[Building], E::ChangeRequested, op, Planning);
    add(&[Planning], E::PlanApproved, &[Who::Operator, Who::Code], Building);
    add(&[Building], E::AllItemsJoined, code, Testing);
    add(&[Building], E::ItemFailed, code, Blocked);
    add(&[Building], E::LeadBlocked, &[Who::Lead], Blocked);
    add(&[Testing], E::TestsPassed, code, Reviewing);
    add(&[Testing], E::TestsFailedRoundLeft, code, Building);
    add(&[Testing], E::TestsFailedNoRound, code, Blocked);
    add(&[Reviewing], E::ReviewClean, code, Publishing);
    add(&[Reviewing], E::ReviewHighRoundLeft, code, Building);
    add(&[Reviewing], E::ReviewHighNoRound, code, Blocked);
    add(&[Reviewing], E::ReviewInvalidNoRetry, code, Blocked);
    add(&[Publishing], E::SecretsFound, code, Blocked);
    add(&[Publishing], E::PublishRefused, code, Blocked);
    add(&[Publishing], E::DefaultBranchMoved, code, Building);
    add(&[Publishing], E::BranchPushed, code, Finished);
    add(&[Publishing], E::DraftPrOpened, code, InReview);
    // The P11 fix round: a sandbox setup failure (P11-05) and migration
    // 26's publication lookup (P11-02).
    add(&[Building, Testing], E::SandboxSetup, code, Blocked);
    add(&[Testing, Reviewing], E::RepoConfigChanged, code, Blocked);
    add(&[Queued, Planning, Building, Testing, Reviewing, Publishing], E::EarlierPrFound, code, InReview);
    add(&[Queued, Planning, Building, Testing, Reviewing, Publishing], E::PublicationUnclear, code, Blocked);
    add(&[Building, Testing, Reviewing, Publishing], E::TakeoverJoinLost, code, Blocked);
    add(&[Building], E::TakeoverJoinRebuilt, code, Building);
    add(&[Testing, Reviewing, Publishing], E::TakeoverJoinRebuilt, code, Testing);
    add(&[Publishing], E::MergePushed, code, Merged);
    add(&[InReview, NotMerged], E::PrMerged, code, Merged);
    add(&[InReview], E::PrClosed, code, NotMerged);
    add(&[NotMerged], E::PrReopened, code, InReview);
    let non_terminal = [Queued, Planning, Building, Testing, Reviewing, Publishing, InReview, Held, Blocked, Failed];
    add(&non_terminal, E::Cancel, op, Cancelled);
    let before_publishing = [Queued, Planning, Building, Testing, Reviewing, Held, Blocked, Failed];
    add(&before_publishing, E::SourceClosed, code, Closed);
    add(&before_publishing, E::LabelRemoved, code, Cancelled);
    add(&before_publishing, E::TextChanged, code, Stale);
    let stepping = [Queued, Planning, Building, Testing, Reviewing, Publishing];
    for s in stepping {
        add(&[Failed], E::Retry { stopped_in: s }, op, s);
    }
    for s in [Planning, Building, Testing, Reviewing, Publishing] {
        add(&[Blocked], E::Retry { stopped_in: s }, op, s);
    }
    add(&stepping, E::StepFailed, code, Failed);
    out
}

#[test]
fn every_run_state_event_and_actor_is_a_listed_transition_or_a_refusal() {
    let mut got = BTreeSet::new();
    for s in RunState::ALL {
        for ev in all_run_events() {
            for who in Who::ALL {
                if let Ok(to) = run_transition(s, &ev, who) {
                    got.insert(((s.as_str(), format!("{ev:?}"), who.as_str()), to.as_str()));
                }
            }
        }
    }
    let want = expected_run();
    let extra: Vec<_> = got.difference(&want).collect();
    let missing: Vec<_> = want.difference(&got).collect();
    assert!(extra.is_empty() && missing.is_empty(), "allowed but not in the plan: {extra:?}\nin the plan but refused: {missing:?}");
}

#[test]
fn each_state_and_event_has_at_most_one_row() {
    for (i, a) in RUN_TRANSITIONS.iter().enumerate() {
        for b in &RUN_TRANSITIONS[i + 1..] {
            assert!(!(a.event == b.event && a.from.iter().any(|f| b.from.contains(f))), "two run rows for {:?}", a.event);
        }
    }
    for (i, a) in ITEM_TRANSITIONS.iter().enumerate() {
        for b in &ITEM_TRANSITIONS[i + 1..] {
            assert!(!(a.event == b.event && a.from.iter().any(|f| b.from.contains(f))), "two item rows for {:?}", a.event);
        }
    }
}

#[test]
fn refusals_say_why() {
    use RunState::*;
    assert_eq!(
        run_transition(Queued, &RunEvent::TestsPassed, Who::Code),
        Err(Refusal::NotApplicable { state: "queued", event: "tests_passed" })
    );
    assert!(matches!(
        run_transition(Planning, &RunEvent::PlanApproved, Who::Lead),
        Err(Refusal::WrongActor { who: Who::Lead, .. })
    ));
    assert!(matches!(run_transition(Building, &RunEvent::Cancel, Who::Code), Err(Refusal::WrongActor { .. })));
    assert_eq!(
        run_transition(Held, &RunEvent::Released { held_in: Testing }, Who::Operator),
        Err(Refusal::BadState { state: "held", event: "released", named: "testing" })
    );
    assert!(matches!(run_transition(Blocked, &RunEvent::Retry { stopped_in: Queued }, Who::Operator), Err(Refusal::BadState { .. })));
    assert_eq!(run_transition(Blocked, &RunEvent::Retry { stopped_in: Planning }, Who::Operator), Ok(Planning));
    for t in RunState::ALL.into_iter().filter(|s| s.is_terminal() && *s != NotMerged) {
        for ev in all_run_events() {
            for who in Who::ALL {
                assert!(run_transition(t, &ev, who).is_err(), "{} is terminal", t.as_str());
            }
        }
    }
    assert!(item_transition(ItemState::Joined, ItemEvent::TaskDone, Who::Code).is_err());
    assert!(matches!(
        item_transition(ItemState::Conflict, ItemEvent::ResolutionJoined, Who::Code),
        Err(Refusal::WrongActor { .. })
    ));
    assert!(item_transition(ItemState::Cancelled, ItemEvent::RunCancelled, Who::Operator).is_err());
}

#[test]
fn every_listed_run_transition_is_reachable_from_queued() {
    let mut seen = HashSet::from([RunState::Queued]);
    let mut queue = VecDeque::from([RunState::Queued]);
    while let Some(s) = queue.pop_front() {
        for ev in all_run_events() {
            for who in Who::ALL {
                if let Ok(to) = run_transition(s, &ev, who) {
                    if seen.insert(to) {
                        queue.push_back(to);
                    }
                }
            }
        }
    }
    for s in RunState::ALL {
        assert!(seen.contains(&s), "run state {} cannot be reached", s.as_str());
    }
    for row in RUN_TRANSITIONS {
        assert!(row.from.iter().all(|f| seen.contains(f)), "a row of {:?} starts in an unreachable state", row.event);
    }
}

type ItemKey = (&'static str, &'static str, &'static str);

fn expected_item() -> BTreeSet<(ItemKey, &'static str)> {
    use ItemEvent as E;
    use ItemState::*;
    let mut out = BTreeSet::new();
    let mut add = |from: &[ItemState], ev: ItemEvent, who: Who, to: ItemState| {
        for f in from {
            out.insert(((f.as_str(), ev.as_str(), who.as_str()), to.as_str()));
        }
    };
    add(&[Waiting], E::DependenciesJoined, Who::Code, Ready);
    add(&[Ready], E::BuilderStarted, Who::Code, Building);
    add(&[Building], E::TaskDone, Who::Code, Collected);
    add(&[Building], E::TaskEndedAttemptsLeft, Who::Code, Ready);
    add(&[Building, Collected, Built], E::TakeoverArtifactsLost, Who::Code, Ready);
    add(&[Building, Collected], E::GaveUp, Who::Code, Failed);
    add(&[Collected], E::BuildPassed, Who::Code, Built);
    add(&[Collected], E::BuildFailedAttemptsLeft, Who::Code, Ready);
    add(&[Built], E::JoinedClean, Who::Code, Joined);
    add(&[Built], E::JoinConflict, Who::Code, Conflict);
    add(&[Conflict], E::ResolutionJoined, Who::Lead, Joined);
    add(&[Conflict], E::CannotResolve, Who::Lead, Failed);
    add(&[Waiting, Ready, Building, Collected, Built, Joined, Conflict, Failed], E::RunCancelled, Who::Operator, Cancelled);
    add(&[Failed], E::RunRetried, Who::Operator, Ready);
    out
}

#[test]
fn every_item_state_event_and_actor_is_a_listed_transition_or_a_refusal() {
    let mut got = BTreeSet::new();
    for s in ItemState::ALL {
        for ev in ItemEvent::ALL {
            for who in Who::ALL {
                if let Ok(to) = item_transition(s, ev, who) {
                    got.insert(((s.as_str(), ev.as_str(), who.as_str()), to.as_str()));
                }
            }
        }
    }
    let want = expected_item();
    let extra: Vec<_> = got.difference(&want).collect();
    let missing: Vec<_> = want.difference(&got).collect();
    assert!(extra.is_empty() && missing.is_empty(), "allowed but not in the plan: {extra:?}\nin the plan but refused: {missing:?}");
}

#[test]
fn every_listed_item_transition_is_reachable_from_waiting() {
    let mut seen = HashSet::from([ItemState::Waiting]);
    let mut queue = VecDeque::from([ItemState::Waiting]);
    while let Some(s) = queue.pop_front() {
        for ev in ItemEvent::ALL {
            for who in Who::ALL {
                if let Ok(to) = item_transition(s, ev, who) {
                    if seen.insert(to) {
                        queue.push_back(to);
                    }
                }
            }
        }
    }
    for s in ItemState::ALL {
        assert!(seen.contains(&s), "item state {} cannot be reached", s.as_str());
    }
    for row in ITEM_TRANSITIONS {
        assert!(row.from.iter().all(|f| seen.contains(f)), "a row of {:?} starts in an unreachable state", row.event);
    }
}

#[test]
fn names_round_trip() {
    for s in RunState::ALL {
        assert_eq!(RunState::parse(s.as_str()), Some(s));
    }
    for s in ItemState::ALL {
        assert_eq!(ItemState::parse(s.as_str()), Some(s));
    }
}
