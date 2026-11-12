use super::*;
use crate::approvals::identity::PayloadPart;

fn cfg() -> ApprovalsConfig {
    ApprovalsConfig::default()
}

fn identity(kind: ActionKind, command: &str) -> ActionIdentity {
    ActionIdentity {
        kind,
        tool: "Bash".into(),
        input: serde_json::json!({ "command": command }),
        destinations: vec!["remote origin".into()],
        payload: vec![PayloadPart::of("HEAD", b"abc")],
        cwd: "/w".into(),
        session_id: "sess-1".into(),
        agent: "main".into(),
        site: None,
        fields_hash: None,
        notes: vec![],
        automation: None,
    }
}

async fn fixture() -> (tempfile::TempDir, SqlitePool, String) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("memory")).unwrap();
    let pool = open(dir.path()).await.unwrap();
    let ep = crate::approvals::epoch::current(dir.path()).unwrap();
    (dir, pool, ep.token)
}

fn attempt<'a>(id: &'a ActionIdentity, manifest: Option<&'a [String]>, route: Route) -> NewAttempt<'a> {
    NewAttempt { identity: id, manifest, route, delivery: Delivery::Pane("%1".into(), None), carried: None }
}

fn decision(allow: bool, hash: Option<&str>) -> Decision<'_> {
    Decision { allow, expected_hash: hash, via: "terminal", cause: "test", notify: true, chat_session: None }
}

async fn set(pool: &SqlitePool, n: i64, col: &str, value: &str) {
    sqlx::query(&format!("UPDATE requests SET {col} = ?2 WHERE id = ?1")).bind(n).bind(value).execute(pool).await.unwrap();
    reseal_for_tests(pool, n).await;
}

#[tokio::test]
async fn first_attempt_records_one_request_and_repeats_do_not_duplicate() {
    let (_d, pool, ep) = fixture().await;
    let id = identity(ActionKind::GitPush, "git push origin main");
    let a = submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Chat)).await.unwrap();
    assert_eq!(a, Outcome::Pending { request: 1, created: true });
    let b = submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Chat)).await.unwrap();
    assert_eq!(b, Outcome::Pending { request: 1, created: false });
    let r = get(&pool, 1).await.unwrap().unwrap();
    assert_eq!((r.state.as_str(), r.route.as_str(), r.what.as_str()), ("pending", "chat", "run git push"));
    assert_eq!(r.action_hash, action_hash(&id));
    assert!(r.expires_at.is_none(), "a chat request has no time expiry");
}

#[tokio::test]
async fn an_approval_allows_the_same_action_once() {
    let (_d, pool, ep) = fixture().await;
    let id = identity(ActionKind::GitPush, "git push");
    submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Background)).await.unwrap();
    let r = decide(&pool, &ep, &cfg(), 1, &decision(true, Some(&action_hash(&id)))).await.unwrap().unwrap();
    assert_eq!((r.state.as_str(), r.notify.as_str()), ("granted", "pending"));
    assert_eq!(submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Background)).await.unwrap(), Outcome::Granted { request: Some(1), rule: None });
    // A second attempt is a new request.
    assert_eq!(
        submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Background)).await.unwrap(),
        Outcome::Pending { request: 2, created: true }
    );
}

#[tokio::test]
async fn a_different_hash_is_a_new_request_and_the_grant_stays_unused() {
    let (_d, pool, ep) = fixture().await;
    let id = identity(ActionKind::EmailSend, "sendmail -t < m.txt");
    submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Background)).await.unwrap();
    decide(&pool, &ep, &cfg(), 1, &decision(true, None)).await.unwrap().unwrap();
    // The same command, a changed file behind it.
    let mut changed = id.clone();
    changed.payload = vec![PayloadPart::of("HEAD", b"abd")];
    assert_eq!(
        submit(&pool, &ep, &cfg(), &attempt(&changed, None, Route::Background)).await.unwrap(),
        Outcome::Pending { request: 2, created: true }
    );
    assert_eq!(get(&pool, 1).await.unwrap().unwrap().state, "granted");
}

#[tokio::test]
async fn a_grant_older_than_the_window_is_not_used() {
    let (_d, pool, ep) = fixture().await;
    let id = identity(ActionKind::GitPush, "git push");
    submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Chat)).await.unwrap();
    decide(&pool, &ep, &cfg(), 1, &decision(true, None)).await.unwrap().unwrap();
    set(&pool, 1, "grant_expires_at", "2020-01-01T00:00:00.000Z").await;
    assert_eq!(
        submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Chat)).await.unwrap(),
        Outcome::Pending { request: 2, created: true }
    );
    assert_eq!(get(&pool, 1).await.unwrap().unwrap().state, "expired");
}

#[tokio::test]
async fn the_grant_window_is_the_configured_value() {
    let (_d, pool, ep) = fixture().await;
    let mut c = cfg();
    c.grant_minutes = 3;
    let id = identity(ActionKind::GitPush, "git push");
    submit(&pool, &ep, &c, &attempt(&id, None, Route::Chat)).await.unwrap();
    let r = decide(&pool, &ep, &c, 1, &decision(true, None)).await.unwrap().unwrap();
    let granted = chrono::DateTime::parse_from_rfc3339(r.decided_at.as_deref().unwrap()).unwrap();
    let until = chrono::DateTime::parse_from_rfc3339(r.grant_expires_at.as_deref().unwrap()).unwrap();
    assert_eq!((until - granted).num_minutes(), 3);
}

#[tokio::test]
async fn a_delete_grant_needs_both_hashes() {
    let (_d, pool, ep) = fixture().await;
    let id = identity(ActionKind::Delete, "rm -r /data/old");
    let m1: Vec<String> = vec!["/data/old/a".into(), "/data/old/b".into()];
    submit(&pool, &ep, &cfg(), &attempt(&id, Some(&m1), Route::Background)).await.unwrap();
    decide(&pool, &ep, &cfg(), 1, &decision(true, None)).await.unwrap().unwrap();
    // Same command, the dry run now lists another file.
    let m2: Vec<String> = vec!["/data/old/a".into(), "/data/old/c".into()];
    assert_eq!(
        submit(&pool, &ep, &cfg(), &attempt(&id, Some(&m2), Route::Background)).await.unwrap(),
        Outcome::Pending { request: 2, created: true }
    );
    // Another command, the same list.
    let other = identity(ActionKind::Delete, "rm -r /data/old/a /data/old/b");
    assert_eq!(
        submit(&pool, &ep, &cfg(), &attempt(&other, Some(&m1), Route::Background)).await.unwrap(),
        Outcome::Pending { request: 3, created: true }
    );
    // A request without a manifest never matches a delete grant either.
    assert!(matches!(submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Background)).await.unwrap(), Outcome::Pending { .. }));
    // The approved command with the approved list, in another order: used.
    let m1r: Vec<String> = vec!["/data/old/b".into(), "/data/old/a".into()];
    assert_eq!(
        submit(&pool, &ep, &cfg(), &attempt(&id, Some(&m1r), Route::Background)).await.unwrap(),
        Outcome::Granted { request: Some(1), rule: None }
    );
}

#[tokio::test]
async fn background_requests_expire_and_the_value_is_configured() {
    let (_d, pool, ep) = fixture().await;
    let mut c = cfg();
    c.background_expiry_minutes = 7;
    let id = identity(ActionKind::GitPush, "git push");
    submit(&pool, &ep, &c, &attempt(&id, None, Route::Background)).await.unwrap();
    let r = get(&pool, 1).await.unwrap().unwrap();
    let created = chrono::DateTime::parse_from_rfc3339(&r.created_at).unwrap();
    let expires = chrono::DateTime::parse_from_rfc3339(r.expires_at.as_deref().unwrap()).unwrap();
    assert_eq!((expires - created).num_minutes(), 7);
    set(&pool, 1, "expires_at", "2020-01-01T00:00:00.000Z").await;
    close_due(&pool, &ep).await.unwrap();
    let r = get(&pool, 1).await.unwrap().unwrap();
    assert_eq!((r.state.as_str(), r.notify.as_str()), ("expired", "pending"));
    assert_eq!(decide(&pool, &ep, &c, 1, &decision(true, None)).await.unwrap().unwrap_err(), NotDecided::NotOpen("expired".into()));
    assert!(open_requests(&pool, &ep).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_new_chat_message_ends_chat_requests() {
    let (_d, pool, ep) = fixture().await;
    let a = identity(ActionKind::GitPush, "git push a");
    let b = identity(ActionKind::GitPush, "git push b");
    submit(&pool, &ep, &cfg(), &attempt(&a, None, Route::Chat)).await.unwrap();
    submit(&pool, &ep, &cfg(), &attempt(&b, None, Route::Chat)).await.unwrap();
    assert_eq!(end_chat_requests(&pool, "sess-1", Some(2)).await.unwrap(), vec![1]);
    assert_eq!(get(&pool, 1).await.unwrap().unwrap().state, "ended");
    assert_eq!(get(&pool, 2).await.unwrap().unwrap().state, "pending");
    assert_eq!(end_chat_requests(&pool, "other-session", None).await.unwrap(), Vec::<i64>::new());
}

#[tokio::test]
async fn a_decision_binds_to_the_hash_shown_and_is_idempotent_per_cause() {
    let (_d, pool, ep) = fixture().await;
    let id = identity(ActionKind::GitPush, "git push");
    submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Background)).await.unwrap();
    assert_eq!(decide(&pool, &ep, &cfg(), 1, &decision(true, Some("not-the-hash"))).await.unwrap().unwrap_err(), NotDecided::Changed);
    assert_eq!(decide(&pool, &ep, &cfg(), 9, &decision(true, None)).await.unwrap().unwrap_err(), NotDecided::Unknown);
    let first = decide(&pool, &ep, &cfg(), 1, &decision(false, None)).await.unwrap().unwrap();
    assert_eq!(first.state, "denied");
    // The same cause again: the same result, no error.
    assert_eq!(decide(&pool, &ep, &cfg(), 1, &decision(false, None)).await.unwrap().unwrap().state, "denied");
    // A denied action is refused, not asked again at once.
    assert!(matches!(submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Background)).await.unwrap(), Outcome::Refused { request: Some(1), .. }));
}

#[tokio::test]
async fn an_epoch_bump_revokes_grants_even_restored_unconsumed_ones() {
    let (d, pool, ep) = fixture().await;
    let id = identity(ActionKind::GitPush, "git push");
    submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Background)).await.unwrap();
    decide(&pool, &ep, &cfg(), 1, &decision(true, None)).await.unwrap().unwrap();
    // Snapshot with the grant unconsumed …
    let snap = d.path().join("snapshot.db");
    sqlx::query(&format!("VACUUM INTO '{}'", snap.display())).execute(&pool).await.unwrap();
    // … the grant is used after the snapshot …
    assert!(matches!(submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Background)).await.unwrap(), Outcome::Granted { .. }));
    pool.close().await;
    // … then the snapshot is restored and the epoch bumped (ADR-043 §4).
    let db = d.path().join(crate::approvals::APPROVALS_DB_PATH);
    for ext in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", db.display()));
    }
    std::fs::copy(&snap, &db).unwrap();
    let new = crate::approvals::epoch::bump(d.path()).unwrap().token;
    let pool = open(d.path()).await.unwrap();
    assert_eq!(get(&pool, 1).await.unwrap().unwrap().state, "granted", "the restored row looks unconsumed");
    assert_eq!(
        submit(&pool, &new, &cfg(), &attempt(&id, None, Route::Background)).await.unwrap(),
        Outcome::Pending { request: 2, created: true }
    );
    assert_eq!(get(&pool, 1).await.unwrap().unwrap().state, "revoked");
}

#[tokio::test]
async fn saved_rules_are_per_automation_and_site() {
    let (_d, pool, ep) = fixture().await;
    let mut form = identity(ActionKind::FormSubmit, "");
    form.tool = "mcp__playwright__browser_click".into();
    form.site = Some("https://jobs.example.invalid".into());
    form.agent = "reminders-fire".into();
    form.automation = Some("reminder:12".into());
    add_rule(&pool, "reminder:12", "https://JOBS.example.invalid/apply", ActionKind::FormSubmit, "terminal", None).await.unwrap();
    assert!(matches!(submit(&pool, &ep, &cfg(), &attempt(&form, None, Route::Background)).await.unwrap(), Outcome::Granted { rule: Some(1), .. }));
    // Another reminder fire shares the agent label, not the automation
    // (review M5): an injected session that schedules its own reminder asks.
    let mut other_fire = form.clone();
    other_fire.automation = Some("reminder:99".into());
    assert!(matches!(submit(&pool, &ep, &cfg(), &attempt(&other_fire, None, Route::Background)).await.unwrap(), Outcome::Pending { .. }));
    let mut interactive = form.clone();
    interactive.agent = "main".into();
    interactive.automation = None;
    assert!(matches!(submit(&pool, &ep, &cfg(), &attempt(&interactive, None, Route::Chat)).await.unwrap(), Outcome::Pending { .. }));
    let mut other_site = form.clone();
    other_site.site = Some("https://elsewhere.example.invalid".into());
    assert!(matches!(submit(&pool, &ep, &cfg(), &attempt(&other_site, None, Route::Background)).await.unwrap(), Outcome::Pending { .. }));
    assert!(revoke_rule(&pool, 1).await.unwrap());
    assert!(matches!(submit(&pool, &ep, &cfg(), &attempt(&form, None, Route::Background)).await.unwrap(), Outcome::Pending { .. }));
    assert!(add_rule(&pool, "reminder:12", "not a url", ActionKind::FormSubmit, "terminal", None).await.is_err());
    // Shared labels are not automations.
    for label in ["main", "reminders-fire", "reminder:", "reminder:1 2"] {
        assert!(add_rule(&pool, label, "https://jobs.example.invalid", ActionKind::FormSubmit, "terminal", None).await.is_err(), "{label}");
    }
}

#[tokio::test]
async fn rows_written_without_the_key_grant_nothing() {
    // Review H3: a session that writes approvals.db directly.
    let (_d, pool, ep) = fixture().await;
    let id = identity(ActionKind::GitPush, "git push origin main");
    submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Chat)).await.unwrap();
    sqlx::query("UPDATE requests SET state = 'granted', grant_expires_at = '2099-01-01T00:00:00.000Z' WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!request_valid(&get(&pool, 1).await.unwrap().unwrap()).unwrap());
    let again = submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Chat)).await.unwrap();
    assert!(matches!(again, Outcome::Pending { request: 2, created: true }), "{again:?}");
    // A row inserted by hand is never listed to the operator nor decided.
    sqlx::query(
        "INSERT INTO requests (kind, state, route, session_id, agent, cwd, tool, what, identity_json, action_hash, epoch, created_at)
         VALUES ('git_push', 'pending', 'background', 's', 'x', '/', 'Bash', 'run git push', '{}', 'h', ?1, '2026-01-01T00:00:00.000Z')",
    )
    .bind(&ep)
    .execute(&pool)
    .await
    .unwrap();
    let open: Vec<i64> = open_requests(&pool, &ep).await.unwrap().iter().map(|r| r.id).collect();
    assert_eq!(open, vec![2]);
    assert_eq!(decide(&pool, &ep, &cfg(), 3, &decision(true, None)).await.unwrap().unwrap_err(), NotDecided::Tampered);
    // A saved rule inserted by hand is not used.
    sqlx::query("INSERT INTO rules (agent, site, kind, created_at, created_via, automation) VALUES ('reminder:1', 'https://jobs.example.invalid', 'form_submit', 'x', 'x', 'reminder:1')")
        .execute(&pool)
        .await
        .unwrap();
    let mut form = identity(ActionKind::FormSubmit, "");
    form.site = Some("https://jobs.example.invalid".into());
    form.automation = Some("reminder:1".into());
    assert!(matches!(submit(&pool, &ep, &cfg(), &attempt(&form, None, Route::Background)).await.unwrap(), Outcome::Pending { .. }));
}

#[tokio::test]
async fn a_chat_answer_decides_only_its_own_sessions_chat_request() {
    let (_d, pool, ep) = fixture().await;
    let id = identity(ActionKind::GitPush, "git push origin main");
    submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Chat)).await.unwrap();
    let other = Decision { chat_session: Some("sess-2"), ..decision(true, None) };
    assert_eq!(decide(&pool, &ep, &cfg(), 1, &other).await.unwrap().unwrap_err(), NotDecided::NotThisChat);
    let own = Decision { chat_session: Some("sess-1"), ..decision(true, None) };
    assert_eq!(decide(&pool, &ep, &cfg(), 1, &own).await.unwrap().unwrap().state, "granted");
}

#[tokio::test]
async fn a_used_push_approval_covers_one_pre_push_check() {
    let (_d, pool, ep) = fixture().await;
    let mut id = identity(ActionKind::GitPush, "git push origin main");
    id.notes = vec![crate::approvals::prepush::target_note("https://example.invalid/r.git", &"a".repeat(40), "refs/heads/main")];
    submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Chat)).await.unwrap();
    decide(&pool, &ep, &cfg(), 1, &decision(true, None)).await.unwrap().unwrap();
    assert!(matches!(submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Chat)).await.unwrap(), Outcome::Granted { .. }));
    let fits = |j: &str| j.contains("push-target https://example.invalid/r.git");
    // Only the session whose hook used the grant claims it (review M1, L5).
    assert_eq!(claim_prepush(&pool, &ep, &cfg(), "sess-2", fits).await.unwrap(), None, "another session");
    assert_eq!(claim_prepush(&pool, &ep, &cfg(), "", fits).await.unwrap(), None, "a caller with no session");
    assert_eq!(claim_prepush(&pool, &ep, &cfg(), &id.session_id, fits).await.unwrap(), Some(1));
    assert_eq!(claim_prepush(&pool, &ep, &cfg(), &id.session_id, fits).await.unwrap(), None, "one push per approval");
}

#[tokio::test]
async fn whatsapp_escalation_waits_for_chat_requests_only() {
    let (_d, pool, ep) = fixture().await;
    let a = identity(ActionKind::GitPush, "git push a");
    let b = identity(ActionKind::GitPush, "git push b");
    submit(&pool, &ep, &cfg(), &attempt(&a, None, Route::Chat)).await.unwrap();
    submit(&pool, &ep, &cfg(), &attempt(&b, None, Route::Background)).await.unwrap();
    let due: Vec<i64> = due_for_whatsapp(&pool, &ep, &cfg()).await.unwrap().iter().map(|r| r.id).collect();
    assert_eq!(due, vec![2], "background at once, chat not yet");
    set(&pool, 1, "created_at", "2020-01-01T00:00:00.000Z").await;
    let due: Vec<i64> = due_for_whatsapp(&pool, &ep, &cfg()).await.unwrap().iter().map(|r| r.id).collect();
    assert_eq!(due, vec![1, 2]);
    mark_whatsapp(&pool, 2).await.unwrap();
    assert!(mark_chat_answer(&pool, "sess-1", 1).await.unwrap());
    assert!(due_for_whatsapp(&pool, &ep, &cfg()).await.unwrap().is_empty());
}

#[tokio::test]
async fn notifications_retry_then_give_up() {
    let (_d, pool, ep) = fixture().await;
    let id = identity(ActionKind::GitPush, "git push");
    submit(&pool, &ep, &cfg(), &attempt(&id, None, Route::Background)).await.unwrap();
    decide(&pool, &ep, &cfg(), 1, &decision(true, None)).await.unwrap().unwrap();
    for _ in 0..MAX_NOTIFY_ATTEMPTS {
        assert_eq!(due_notifications(&pool).await.unwrap().len(), 1);
        mark_notified(&pool, 1, Some("pane gone")).await.unwrap();
    }
    assert!(due_notifications(&pool).await.unwrap().is_empty());
    assert_eq!(get(&pool, 1).await.unwrap().unwrap().notify, "failed");
}

/// ADR-041 M7: grants Nucleus code carries out itself (a reminder command)
/// are listed only while usable and used once, bound to their hash.
#[tokio::test]
async fn usable_grants_are_used_once_bound_to_their_hash_and_time() {
    let (_d, pool, ep) = fixture().await;
    let rc = |c: &str| crate::approvals::ReminderCommand { reminder: 3, kind: "condition".into(), command: c.into(), files: Default::default() }.identity("/w", "s", "main", None);
    let a = rc("true");
    let b = rc("false");
    submit(&pool, &ep, &cfg(), &attempt(&a, None, Route::Background)).await.unwrap();
    submit(&pool, &ep, &cfg(), &attempt(&b, None, Route::Background)).await.unwrap();
    assert!(usable_grants(&pool, &ep, ActionKind::ReminderCommand).await.unwrap().is_empty(), "pending is not a grant");
    decide(&pool, &ep, &cfg(), 1, &decision(true, None)).await.unwrap().unwrap();
    decide(&pool, &ep, &cfg(), 2, &decision(true, None)).await.unwrap().unwrap();
    // Another kind's grant is not listed.
    let push = identity(ActionKind::GitPush, "git push");
    submit(&pool, &ep, &cfg(), &attempt(&push, None, Route::Background)).await.unwrap();
    decide(&pool, &ep, &cfg(), 3, &decision(true, None)).await.unwrap().unwrap();
    let ids: Vec<i64> = usable_grants(&pool, &ep, ActionKind::ReminderCommand).await.unwrap().iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![1, 2]);

    assert!(!use_grant(&pool, &ep, 1, &action_hash(&b), "x").await.unwrap(), "another action's hash");
    assert!(use_grant(&pool, &ep, 1, &action_hash(&a), "recorded").await.unwrap());
    assert!(!use_grant(&pool, &ep, 1, &action_hash(&a), "recorded").await.unwrap(), "once");
    assert_eq!(get(&pool, 1).await.unwrap().unwrap().state, "used");

    set(&pool, 2, "grant_expires_at", "2020-01-01T00:00:00.000Z").await;
    assert!(!use_grant(&pool, &ep, 2, &action_hash(&b), "x").await.unwrap(), "past its time");
    assert!(usable_grants(&pool, &ep, ActionKind::ReminderCommand).await.unwrap().is_empty());
}
