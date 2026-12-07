//! Route labelled issues and explicit starts to configured repositories.

use super::store::{Arrival, Assignment, Origin};
use super::Kind;
use crate::config::WorkRepo;

/// A rule's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ruled {
    /// Assigned by the named rule.
    Assign(Assignment, &'static str),
    /// The arrival cannot start work.
    Unassigned(Unassigned),
    /// The operator's words: the model reads them.
    Model,
}

/// Why no rule assigns an arrival (texts in `[work.texts]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unassigned {
    NoRepository,
    NoOwner,
    NoAgent,
    /// The alert's emitter may not make it start work (review C11-02).
    EmitterNotAllowed,
}

pub fn rule_for(arrival: &Arrival, repos: &[WorkRepo]) -> Ruled {
    match Origin::parse(&arrival.origin) {
        Some(origin @ (Origin::Issue | Origin::WorkStart)) => {
            let Some(repo) = arrival.repo.as_deref()
                .and_then(|name| repos.iter().find(|repo| repo.repo.eq_ignore_ascii_case(name)))
                .map(|repo| repo.repo.clone())
            else {
                return Ruled::Unassigned(Unassigned::NoRepository);
            };
            let rule = match origin {
                Origin::Issue => "issue-repository",
                _ => "work-start-repository",
            };
            Ruled::Assign(Assignment { kind: Kind::Run, profile: repo.clone(), level: "lead".into(), repo: Some(repo) }, rule)
        }
        Some(Origin::Alert) if !arrival.may_start => Ruled::Unassigned(Unassigned::EmitterNotAllowed),
        Some(Origin::Alert) => Ruled::Unassigned(Unassigned::NoOwner),
        Some(Origin::Words) => Ruled::Model,
        Some(Origin::Scheduled) | None => Ruled::Unassigned(Unassigned::NoAgent),
    }
}
