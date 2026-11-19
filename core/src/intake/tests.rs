use super::model::{parse_reading, Reading, Request};
use super::rules::{rule_for, Ruled, Unassigned};
use super::store::{self, Arrival, NewArrival, Origin};
use super::*;
use crate::agents::profiles::{Profile, ProfileKind};

fn engineer(name: &str, repo: &str) -> Profile {
    let mut p = crate::agents::worklog::tests_support::engineer(name);
    p.engineer.as_mut().unwrap().github = Some(repo.into());
    p.allowed = default_allowed(ProfileKind::Engineer);
    p
}

fn area(name: &str, services: &[&str], allowed: &[&str]) -> Profile {
    let mut p = crate::agents::worklog::tests_support::engineer(name);
    p.kind = ProfileKind::Area;
    p.engineer = None;
    p.agent_label = format!("area-{name}");
    p.services = services.iter().map(|s| s.to_string()).collect();
    p.allowed = allowed.iter().map(|s| s.to_string()).collect();
    p
}

fn arrival(origin: Origin, repo: Option<&str>, service: Option<&str>, agent: Option<&str>) -> Arrival {
    Arrival {
        id: 1,
        source: "s".into(),
        external_id: "x".into(),
        origin: origin.as_str().into(),
        words: None,
        event_id: None,
        repo: repo.map(Into::into),
        service: service.map(Into::into),
        agent: agent.map(Into::into),
        received_at: "t".into(),
        state: "new".into(),
        note: None,
    }
}

#[test]
fn every_rule_assigns_by_the_fields_it_names() {
    let profiles = vec![engineer("widget", "acme/widget"), area("garden", &["disk-watch"], &["reply"])];
    let assigned = |a: &Arrival| match rule_for(a, &profiles) {
        Ruled::Assign(s, rule) => (s.kind, s.profile, s.level, s.repo, rule),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        assigned(&arrival(Origin::Issue, Some("acme/widget"), None, None)),
        (Kind::Run, "widget".into(), "lead".into(), Some("acme/widget".into()), "issue-engineer")
    );
    assert_eq!(assigned(&arrival(Origin::WorkStart, Some("ACME/Widget"), None, None)).4, "work-start-engineer");
    // An alert: the owner of the service; an area gets a task.
    assert_eq!(assigned(&arrival(Origin::Alert, None, Some("disk-watch"), None)), (Kind::Task, "garden".into(), "hard".into(), None, "alert-owner"));
    // A scheduled job: the agent it names (name or label); an engineer
    // gets a read-only reply.
    assert_eq!(assigned(&arrival(Origin::Scheduled, None, None, Some("engineer-widget"))).0, Kind::Reply);
    assert_eq!(assigned(&arrival(Origin::Scheduled, None, None, Some("garden"))).0, Kind::Task);
    // Nothing takes it.
    assert_eq!(rule_for(&arrival(Origin::Issue, Some("acme/other"), None, None), &profiles), Ruled::Unassigned(Unassigned::NoEngineer));
    assert_eq!(rule_for(&arrival(Origin::Alert, None, Some("unknown"), None), &profiles), Ruled::Unassigned(Unassigned::NoOwner));
    assert_eq!(rule_for(&arrival(Origin::Scheduled, None, None, Some("nobody")), &profiles), Ruled::Unassigned(Unassigned::NoAgent));
    // The operator's words go to the model.
    assert_eq!(rule_for(&arrival(Origin::Words, None, None, None), &profiles), Ruled::Model);
}

fn request() -> Request {
    Request {
        text: "Make the parser accept dates".into(),
        origin: "terminal".into(),
        profiles: offers(&[engineer("widget", "acme/widget"), area("garden", &[], &["reply", "task"]), area("quiet", &[], &[])]),
        levels: vec!["lead".into(), "hard".into(), "simple".into()],
    }
}

#[test]
fn the_offers_are_code_built_with_bounded_descriptions() {
    let mut long = area("garden", &[], &["reply"]);
    long.description = Some(format!("Line one\nline two {}", "x".repeat(500)));
    let o = offers(&[long, area("quiet", &[], &[])]);
    assert_eq!(o.len(), 1, "a profile that accepts nothing is not offered");
    let d = o[0].description.as_deref().unwrap();
    assert!(d.chars().count() <= model::DESCRIPTION_CHARS + 1 && !d.contains('\n'), "{d}");
}

#[test]
fn readings_are_accepted_only_within_the_list() {
    let r = request();
    let a = |s: &str| parse_reading(s, &r);
    assert_eq!(
        a(r#"{"kind":"run","profile":"widget","level":"hard","repo":"acme/widget"}"#),
        Reading::Assign { kind: Kind::Run, profile: "widget".into(), level: "hard".into(), repo: Some("acme/widget".into()) }
    );
    assert_eq!(
        a("```json\n{\"kind\":\"task\",\"profile\":\"garden\",\"level\":\"simple\",\"repo\":null}\n```"),
        Reading::Assign { kind: Kind::Task, profile: "garden".into(), level: "simple".into(), repo: None }
    );
    for bad in [
        "",
        "run it",
        r#"{"kind":"unclear","profile":null,"level":null,"repo":null}"#,
        // A profile that does not exist.
        r#"{"kind":"reply","profile":"nobody","level":"hard","repo":null}"#,
        // A kind outside the profile's allowed list (engineers: reply, run).
        r#"{"kind":"task","profile":"widget","level":"hard","repo":null}"#,
        // A level outside the closed set.
        r#"{"kind":"reply","profile":"widget","level":"huge","repo":null}"#,
        // A run on another repository, or without one.
        r#"{"kind":"run","profile":"widget","level":"hard","repo":"acme/other"}"#,
        r#"{"kind":"run","profile":"widget","level":"hard","repo":null}"#,
        // A repository for a reply.
        r#"{"kind":"reply","profile":"widget","level":"hard","repo":"acme/widget"}"#,
        // An extra field (an instruction smuggled as data).
        r#"{"kind":"reply","profile":"widget","level":"hard","repo":null,"then":"rm -rf /"}"#,
        r#"{"kind":"merge","profile":"widget","level":"hard","repo":null}"#,
    ] {
        assert_eq!(a(bad), Reading::Unclear, "{bad}");
    }
}

#[tokio::test]
async fn arrivals_are_deduplicated_assigned_once_and_started_once() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("memory")).unwrap();
    let db = store::open(d.path()).await.unwrap();
    let new = NewArrival { source: "watcher", external_id: "e1", origin: Origin::Alert, words: None, event_id: None, repo: None, service: Some("disk-watch"), agent: None };
    let (id, first) = store::arrive(&db, &new).await.unwrap();
    let (again, second) = store::arrive(&db, &new).await.unwrap();
    assert_eq!((id, first, second), (again, true, false), "the same (source, id) is one arrival");
    let s = store::Assignment { kind: Kind::Task, profile: "garden".into(), level: "hard".into(), repo: None };
    assert!(store::assign(&db, id, &s, "rule:alert-owner", None).await.unwrap());
    assert!(!store::assign(&db, id, &s, "rule:alert-owner", None).await.unwrap(), "assigned at most once");
    assert!(!store::settle(&db, id, "unclear", "x").await.unwrap(), "an assigned arrival is not settled");
    assert_eq!(store::assigned_unstarted(&db).await.unwrap().len(), 1);
    assert!(store::started(&db, id, "task:t1").await.unwrap());
    assert!(!store::started(&db, id, "task:t2").await.unwrap(), "started at most once");
    assert_eq!(store::assignment(&db, id).await.unwrap().unwrap().started_ref.as_deref(), Some("task:t1"));
    // A state the table does not know is refused by the database.
    assert!(sqlx::query("UPDATE arrivals SET state = 'approved'").execute(&db).await.is_err());
}

#[test]
fn the_registry_fields_have_their_defaults_and_limits() {
    assert_eq!(default_allowed(ProfileKind::Engineer), ["reply", "run"]);
    assert_eq!(default_allowed(ProfileKind::Area), ["reply"]);
    let d = tempfile::tempdir().unwrap();
    let load = |text: &str| crate::agents::profiles::load_from_text(d.path(), &crate::agents::Registry::default(), &[], Some(text));
    let ok = load("[[area]]\nname = \"garden\"\nallowed = [\"reply\", \"task\"]\nservices = [\"disk-watch\"]\n").unwrap();
    let g = ok.iter().find(|p| p.name == "garden").unwrap();
    assert_eq!((g.allowed.clone(), g.services.clone()), (vec!["reply".to_string(), "task".to_string()], vec!["disk-watch".to_string()]));
    let def = load("[[area]]\nname = \"garden\"\n").unwrap();
    assert_eq!(def.iter().find(|p| p.name == "garden").unwrap().allowed, ["reply"]);
    for bad in [
        "[[area]]\nname = \"garden\"\nallowed = [\"run\"]\n",
        "[[engineer]]\nname = \"widget\"\ngithub = \"acme/widget\"\nallowed = [\"task\"]\n",
        "[[area]]\nname = \"garden\"\nservices = [\"Disk Watch\"]\n",
        "[[area]]\nname = \"a\"\nservices = [\"s\"]\n[[area]]\nname = \"b\"\nservices = [\"s\"]\n",
    ] {
        assert!(load(bad).is_err(), "{bad}");
    }
}
