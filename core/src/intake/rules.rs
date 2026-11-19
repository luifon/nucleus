//! The intake rules (ADR-049 §3.1, C11): everything that states its
//! origin is assigned by code. A rule reads only the fields it names (the
//! repository, the service id, the agent's name), never outside text.
//!
//! | Origin | Assigned to | Kind |
//! |---|---|---|
//! | a labelled issue | the repository's engineer | run |
//! | `nucleus work start` | the repository's engineer | run |
//! | an `alert` event naming a service | the profile whose `services` lists it | task (area) or reply (engineer) |
//! | a scheduled job naming an agent | that agent | task (area) or reply (engineer) |
//! | the operator's own words | the model's reading ([`super::model`]) | its kind |
//!
//! The allowed lists govern what the model may assign; a rule assigns by
//! origin, as the operator configured the repository, the service list or
//! the job.

use super::store::{Arrival, Assignment, Origin};
use super::Kind;
use crate::agents::profiles::{Profile, ProfileKind};

/// A rule's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ruled {
    /// Assigned by the named rule.
    Assign(Assignment, &'static str),
    /// No profile takes it; the reason is a code-owned text key.
    Unassigned(Unassigned),
    /// The operator's words: the model reads them.
    Model,
}

/// Why no rule assigns an arrival (texts in `[work.texts]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unassigned {
    NoEngineer,
    NoOwner,
    NoAgent,
    /// The alert's emitter may not make it start work (review C11-02).
    EmitterNotAllowed,
    /// The owner's allowed list lacks the kind the rule would start.
    KindNotAllowed,
}

/// The rule for an arrival.
pub fn rule_for(a: &Arrival, profiles: &[Profile]) -> Ruled {
    match Origin::parse(&a.origin) {
        Some(Origin::Issue) | Some(Origin::WorkStart) => {
            let rule = if a.origin == Origin::Issue.as_str() { "issue-engineer" } else { "work-start-engineer" };
            match a.repo.as_deref().and_then(|r| crate::agents::profiles::engineer_for_repo(profiles, r)) {
                Some(p) => Ruled::Assign(
                    Assignment { kind: Kind::Run, profile: p.name.clone(), level: "lead".into(), repo: a.repo.clone() },
                    rule,
                ),
                None => Ruled::Unassigned(Unassigned::NoEngineer),
            }
        }
        // An alert starts work only when (review C11-02) its emitter may
        // make it start work (`may_start`: the operator's terminal or a
        // Nucleus job, decided at emit from the process tree), the service
        // is in the registry's list, and the owner's allowed list contains
        // the kind the rule starts.
        Some(Origin::Alert) => {
            if !a.may_start {
                return Ruled::Unassigned(Unassigned::EmitterNotAllowed);
            }
            let owner = a.service.as_deref().and_then(|s| profiles.iter().find(|p| p.services.iter().any(|x| x == s)));
            match owner {
                Some(p) => {
                    let w = work_for(p);
                    if !p.allowed.iter().any(|k| k == w.kind.as_str()) {
                        return Ruled::Unassigned(Unassigned::KindNotAllowed);
                    }
                    Ruled::Assign(w, "alert-owner")
                }
                None => Ruled::Unassigned(Unassigned::NoOwner),
            }
        }
        Some(Origin::Scheduled) => {
            let agent = a.agent.as_deref().and_then(|n| profiles.iter().find(|p| p.kind != ProfileKind::Venue && (p.name == n || p.agent_label == n)));
            match agent {
                // The agent's allowed list must contain the kind (ADR-049
                // C12, as for alerts).
                Some(p) => {
                    let w = work_for(p);
                    if !p.allowed.iter().any(|k| k == w.kind.as_str()) {
                        return Ruled::Unassigned(Unassigned::KindNotAllowed);
                    }
                    Ruled::Assign(w, "scheduled-agent")
                }
                None => Ruled::Unassigned(Unassigned::NoAgent),
            }
        }
        Some(Origin::Words) => Ruled::Model,
        None => Ruled::Unassigned(Unassigned::NoAgent),
    }
}

/// One piece of work for profile `p`: a task for an area agent, a
/// read-only reply for an engineer (an engineer changes a repository only
/// through a run).
fn work_for(p: &Profile) -> Assignment {
    let kind = if p.kind == ProfileKind::Engineer { Kind::Reply } else { Kind::Task };
    Assignment { kind, profile: p.name.clone(), level: "hard".into(), repo: None }
}
