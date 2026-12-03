use super::*;
use serde_json::json;

fn cfg() -> ApprovalsConfig {
    let mut c = ApprovalsConfig::default();
    c.form_sites = vec!["https://portal.example.invalid".into()];
    c
}

fn env<'a>(cfg: &'a ApprovalsConfig, cwd: &'a Path, transcript: Option<&'a Path>) -> Env<'a> {
    Env { cfg, cwd, transcript, operator_emails: vec!["me@example.invalid".into()] }
}

fn bash(cmd: &str) -> serde_json::Value {
    json!({ "command": cmd })
}

fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    git(d.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(d.path().join("f"), "1").unwrap();
    git(d.path(), &["add", "f"]);
    git(d.path(), &["commit", "-q", "-m", "one"]);
    git(d.path(), &["remote", "add", "origin", "https://example.invalid/acme/widget.git"]);
    d
}

#[test]
fn a_narrow_hook_holds_pushes_and_shared_mail() {
    let d = repo();
    let mut config = cfg();
    config.hook_scope = crate::config::ApprovalHookScope::PushAndSharedMail;
    config.shared_mail_addresses = vec!["list@example.invalid".into()];
    let env = env(&config, d.path(), None);
    let mail = "mcp__claude_ai_Mail__send_message";
    for to in [json!("LIST@example.invalid"), json!(["a@example.invalid", "b@example.invalid"])] {
        assert!(matches!(resolve(mail, &json!({"to": to, "body": "hello"}), &env), Resolution::Action(_)));
    }
    assert_eq!(resolve(mail, &json!({"to": "a@example.invalid", "body": "hello"}), &env), Resolution::NotInScope);
    assert_eq!(resolve("mcp__claude_ai_Mail__batch_delete", &json!({"ids": (0..20).map(|n| n.to_string()).collect::<Vec<_>>()}), &env), Resolution::NotInScope);
    assert!(matches!(resolve("Bash", &bash("git push origin main"), &env), Resolution::Action(_)));
}

#[test]
fn out_of_scope_calls_pass() {
    let c = cfg();
    let d = tempfile::tempdir().unwrap();
    let e = env(&c, d.path(), None);
    for cmd in ["ls -la", "git status", "git commit -m push", "grep mail notes.txt", "echo push", "cargo test -p x"] {
        assert_eq!(resolve("Bash", &bash(cmd), &e), Resolution::NotInScope, "{cmd}");
    }
    assert_eq!(resolve("Read", &json!({"file_path": "/x"}), &e), Resolution::NotInScope);
    assert_eq!(resolve("mcp__claude_ai_Mail__create_draft", &json!({"to": ["a@example.invalid"]}), &e), Resolution::NotInScope);
    assert_eq!(resolve("mcp__claude_ai_Mail__search_threads", &json!({"query": "x"}), &e), Resolution::NotInScope);
    // Every command tool is read whatever its words (review H4/H5); its
    // resolution decides.
    assert!(candidate("Bash", &bash("ls")));
    assert!(candidate("Monitor", &json!({"command": "ls"})));
    assert!(candidate("Write", &json!({"file_path": "x"})));
    assert!(!candidate("TodoWrite", &json!({"todos": []})));
    assert!(candidate("mcp__claude_ai_Mail__send_message", &json!({})));
    assert!(!candidate("mcp__other__thing", &json!({})));
}

#[test]
fn git_push_resolves_remote_refs_and_commits() {
    let r = repo();
    let c = cfg();
    let e = env(&c, r.path(), None);
    let Resolution::Action(a) = resolve("Bash", &bash("git push origin main"), &e) else { panic!() };
    assert_eq!(a.kind, ActionKind::GitPush);
    assert!(a.destinations.contains(&"remote origin".to_string()));
    assert!(a.destinations.iter().any(|d| d.starts_with("url https://example.invalid/")));
    assert!(a.destinations.contains(&"ref refs/heads/main".to_string()));
    let head = std::process::Command::new("git").arg("-C").arg(r.path()).args(["rev-parse", "HEAD"]).output().unwrap();
    let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
    assert!(a.notes.contains(&format!("push-target https://example.invalid/acme/widget.git {head} refs/heads/main")), "{:?}", a.notes);
    // A new commit changes the payload, with the command unchanged.
    std::fs::write(r.path().join("f"), "2").unwrap();
    git(r.path(), &["commit", "-q", "-am", "two"]);
    let Resolution::Action(b) = resolve("Bash", &bash("git push origin main"), &e) else { panic!() };
    assert_ne!(a.payload, b.payload);
    // Inside compound commands, wrappers and `-C`.
    for cmd in ["cargo test && git push", "env X=1 git push origin main", "(git push)", "bash -c 'git push origin main'"] {
        assert!(matches!(resolve("Bash", &bash(cmd), &e), Resolution::Action(_)), "{cmd}");
    }
    let parent = r.path().parent().unwrap();
    let e2 = env(&c, parent, None);
    let name = r.path().file_name().unwrap().to_string_lossy();
    assert!(matches!(resolve("Bash", &bash(&format!("git -C {name} push")), &e2), Resolution::Action(_)));
    assert!(matches!(resolve("Bash", &bash(&format!("cd {name} && git push")), &e2), Resolution::Action(_)));
}

#[test]
fn git_push_through_an_alias_or_an_expansion() {
    let r = repo();
    git(r.path(), &["config", "alias.p", "push"]);
    let c = cfg();
    let e = env(&c, r.path(), None);
    assert!(matches!(resolve("Bash", &bash("git p origin main"), &e), Resolution::Action(_)));
    assert!(matches!(resolve("Bash", &bash("git -c alias.x=push x"), &e), Resolution::Action(_)));
    assert!(matches!(resolve("Bash", &bash("git push origin \"$BRANCH\""), &e), Resolution::Unresolvable { .. }));
    assert!(matches!(resolve("Bash", &bash("eval \"$PUSH\" # push"), &e), Resolution::Unresolvable { .. }));
    assert!(matches!(resolve("Bash", &bash("echo main | xargs git push origin"), &e), Resolution::Unresolvable { .. }));
}

#[test]
fn a_mail_command_binds_the_file_it_reads() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("m.txt"), "To: a@example.invalid\nCc: b@example.invalid\nSubject: s\n\nbody\n").unwrap();
    let c = cfg();
    let e = env(&c, d.path(), None);
    let Resolution::Action(a) = resolve("Bash", &bash("sendmail -t < m.txt"), &e) else { panic!() };
    assert_eq!(a.kind, ActionKind::EmailSend);
    assert_eq!(a.destinations, vec!["a@example.invalid", "b@example.invalid"]);
    // The recipients in the file change, the command does not.
    std::fs::write(d.path().join("m.txt"), "To: z@example.invalid\nSubject: s\n\nbody\n").unwrap();
    let Resolution::Action(b) = resolve("Bash", &bash("sendmail -t < m.txt"), &e) else { panic!() };
    assert_ne!(a.destinations, b.destinations);
    assert_ne!(a.payload, b.payload);
    // The body changes.
    std::fs::write(d.path().join("m.txt"), "To: z@example.invalid\nSubject: s\n\nother body\n").unwrap();
    let Resolution::Action(c2) = resolve("Bash", &bash("sendmail -t < m.txt"), &e) else { panic!() };
    assert_ne!(b.payload, c2.payload);
    // An attachment's bytes.
    std::fs::write(d.path().join("att.pdf"), "1").unwrap();
    let Resolution::Action(x) = resolve("Bash", &bash("mail -s hi -a att.pdf a@example.invalid < m.txt"), &e) else { panic!() };
    std::fs::write(d.path().join("att.pdf"), "2").unwrap();
    let Resolution::Action(y) = resolve("Bash", &bash("mail -s hi -a att.pdf a@example.invalid < m.txt"), &e) else { panic!() };
    assert_ne!(x.payload, y.payload);
    assert_eq!(x.destinations, vec!["a@example.invalid"]);
}

#[test]
fn a_send_whose_payload_cannot_be_read_is_refused_with_a_rewrite_request() {
    let d = tempfile::tempdir().unwrap();
    let c = cfg();
    let e = env(&c, d.path(), None);
    for cmd in [
        "python3 build.py | sendmail -t",
        "sendmail \"$TO\" < m.txt",
        "sendmail a@example.invalid < missing.txt",
        "sendmail -t <<EOF\nTo: $X\nEOF\n",
        "sh -c \"$SEND\" # mail",
    ] {
        match resolve("Bash", &bash(cmd), &e) {
            Resolution::Unresolvable { reason, .. } => assert!(!reason.is_empty()),
            other => panic!("{cmd}: {other:?}"),
        }
    }
    // A literal heredoc is resolvable.
    assert!(matches!(
        resolve("Bash", &bash("sendmail -t <<'EOF'\nTo: a@example.invalid\n\nhi\nEOF\n"), &e),
        Resolution::Action(_)
    ));
}

#[test]
fn osascript_mail_sends() {
    let d = tempfile::tempdir().unwrap();
    let c = cfg();
    let e = env(&c, d.path(), None);
    let script = "tell application \"Mail\" to send (make new outgoing message with properties {to recipient:\"a@example.invalid\"})";
    let Resolution::Action(a) = resolve("Bash", &bash(&format!("osascript -e '{script}'")), &e) else { panic!() };
    assert_eq!(a.destinations, vec!["a@example.invalid"]);
    assert_eq!(resolve("Bash", &bash("osascript -e 'display dialog \"hi\"'"), &e), Resolution::NotInScope);
}

#[test]
fn mail_connector_sends_and_bulk_moves() {
    let d = tempfile::tempdir().unwrap();
    let c = cfg();
    let e = env(&c, d.path(), None);
    let Resolution::Action(a) =
        resolve("mcp__claude_ai_Mail__send_message", &json!({"to": ["a@example.invalid"], "cc": "b@example.invalid, c@example.invalid", "body": "x"}), &e)
    else {
        panic!()
    };
    assert_eq!(a.destinations, vec!["a@example.invalid", "b@example.invalid", "c@example.invalid"]);
    // A reply without explicit recipients cannot be resolved.
    assert!(matches!(resolve("mcp__claude_ai_Mail__reply", &json!({"thread_id": "t", "body": "x"}), &e), Resolution::Unresolvable { .. }));
    // Bulk: at the threshold, not below.
    let ids: Vec<String> = (0..10).map(|i| format!("m{i}")).collect();
    let Resolution::Action(b) = resolve("mcp__claude_ai_Mail__update_message_labels", &json!({"message_ids": ids, "add_label_ids": ["TRASH"]}), &e)
    else {
        panic!()
    };
    assert_eq!(b.kind, ActionKind::MailBulk);
    assert_eq!(b.notes, vec!["messages: 10"]);
    assert_eq!(resolve("mcp__claude_ai_Mail__trash_message", &json!({"message_id": "m1"}), &e), Resolution::NotInScope);
}

#[test]
fn calendar_invites_to_others_only() {
    let d = tempfile::tempdir().unwrap();
    let c = cfg();
    let e = env(&c, d.path(), None);
    let tool = "mcp__claude_ai_Calendar__create_event";
    assert_eq!(resolve(tool, &json!({"summary": "x", "attendees": ["ME@example.invalid"]}), &e), Resolution::NotInScope);
    assert_eq!(resolve(tool, &json!({"summary": "x"}), &e), Resolution::NotInScope);
    let Resolution::Action(a) = resolve(tool, &json!({"attendees": [{"email": "me@example.invalid"}, {"email": "x@example.invalid"}]}), &e) else {
        panic!()
    };
    assert_eq!((a.kind, a.destinations), (ActionKind::CalendarInvite, vec!["x@example.invalid".to_string()]));
    assert_eq!(resolve("mcp__claude_ai_Calendar__list_events", &json!({"attendees": ["x@example.invalid"]}), &e), Resolution::NotInScope);
}

fn transcript_line(v: serde_json::Value) -> String {
    format!("{v}\n")
}

fn tool_use(id: &str, name: &str, input: serde_json::Value) -> String {
    transcript_line(json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}))
}

fn tool_result(id: &str, text: &str) -> String {
    transcript_line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": text}]}}))
}

#[test]
fn browser_submissions_on_configured_sites() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("t.jsonl");
    let base = format!(
        "{}{}{}",
        tool_use("1", "mcp__playwright__browser_navigate", json!({"url": "https://portal.example.invalid/form"})),
        tool_result("1", "- Page URL: https://portal.example.invalid/form\n- Page Title: x"),
        tool_use("2", "mcp__playwright__browser_type", json!({"ref": "e1", "text": "100.00"})),
    ) + &tool_result("2", "typed");
    std::fs::write(&t, &base).unwrap();
    let c = cfg();
    let e = env(&c, d.path(), Some(&t));
    let click = json!({"element": "Submit", "ref": "e9"});
    let Resolution::Action(a) = resolve("mcp__playwright__browser_click", &click, &e) else { panic!() };
    assert_eq!((a.kind, a.site.as_deref()), (ActionKind::FormSubmit, Some("https://portal.example.invalid")));
    // A field value changed after the approval: another hash.
    std::fs::write(&t, format!("{base}{}{}", tool_use("3", "mcp__playwright__browser_type", json!({"ref": "e1", "text": "999.00"})), tool_result("3", "typed"))).unwrap();
    let Resolution::Action(b) = resolve("mcp__playwright__browser_click", &click, &e) else { panic!() };
    assert_ne!(a.fields_hash, b.fields_hash);
    // Review M2: a key press or a drag after the approval changes the hash
    // too; reads (a snapshot) and refused calls do not.
    for (i, (tool, input)) in [
        ("mcp__playwright__browser_press_key", json!({"key": "9"})),
        ("mcp__playwright__browser_drag", json!({"startRef": "e1", "endRef": "e2"})),
        ("mcp__playwright__browser_evaluate", json!({"function": "() => document.querySelector('#v').value = '1'"})),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("m{i}");
        std::fs::write(&t, format!("{base}{}{}", tool_use(&id, tool, input), tool_result(&id, "done"))).unwrap();
        let Resolution::Action(x) = resolve("mcp__playwright__browser_click", &click, &e) else { panic!() };
        assert_ne!(a.fields_hash, x.fields_hash, "{tool}");
    }
    std::fs::write(&t, format!("{base}{}{}", tool_use("s", "mcp__playwright__browser_snapshot", json!({})), tool_result("s", "- Page URL: https://portal.example.invalid/form"))).unwrap();
    let Resolution::Action(x) = resolve("mcp__playwright__browser_click", &click, &e) else { panic!() };
    assert_eq!(a.fields_hash, x.fields_hash, "a snapshot reads only");
    let refused = transcript_line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "r", "is_error": true, "content": "Approval needed (ADR-040): request #1"}]}}));
    std::fs::write(&t, format!("{base}{}{refused}", tool_use("r", "mcp__playwright__browser_click", click.clone()))).unwrap();
    let Resolution::Action(x) = resolve("mcp__playwright__browser_click", &click, &e) else { panic!() };
    assert_eq!(a.fields_hash, x.fields_hash, "the refused click changed nothing");
    // The current call (no result yet) is not part of the hash.
    std::fs::write(&t, format!("{base}{}", tool_use("now", "mcp__playwright__browser_click", click.clone()))).unwrap();
    let Resolution::Action(x) = resolve("mcp__playwright__browser_click", &click, &e) else { panic!() };
    assert_eq!(a.fields_hash, x.fields_hash);
    // Another page: out of scope.
    std::fs::write(&t, format!("{base}{}{}", tool_use("4", "mcp__playwright__browser_navigate", json!({"url": "https://news.example.invalid"})), tool_result("4", "Page URL: https://news.example.invalid/"))).unwrap();
    assert_eq!(resolve("mcp__playwright__browser_click", &click, &e), Resolution::NotInScope);
    // A URL printed by a non-browser tool does not set the page.
    let spoof = format!("{base}{}{}", tool_use("5", "Bash", json!({"command": "echo"})), tool_result("5", "Page URL: https://news.example.invalid/"));
    assert_eq!(page_state_of(&spoof).origin.as_deref(), Some("https://portal.example.invalid"));
    // Typing without submitting, and a non-Enter key, pass.
    assert_eq!(resolve("mcp__playwright__browser_type", &json!({"text": "x"}), &e), Resolution::NotInScope);
    assert_eq!(resolve("mcp__playwright__browser_press_key", &json!({"key": "Tab"}), &e), Resolution::NotInScope);
}

#[test]
fn an_unknown_page_after_a_configured_site_fails_closed() {
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("t.jsonl");
    let visited = format!(
        "{}{}",
        tool_use("1", "mcp__playwright__browser_navigate", json!({"url": "https://portal.example.invalid/form"})),
        tool_result("1", "- Page URL: https://portal.example.invalid/form"),
    );
    // Back to another page: which page is unknown until a snapshot.
    std::fs::write(&t, format!("{visited}{}", tool_use("2", "mcp__playwright__browser_navigate_back", json!({})))).unwrap();
    let c = cfg();
    let e = env(&c, d.path(), Some(&t));
    assert!(matches!(resolve("mcp__playwright__browser_click", &json!({"ref": "e1"}), &e), Resolution::Unresolvable { .. }));
    // A snapshot reports the page again.
    std::fs::write(
        &t,
        format!(
            "{visited}{}{}{}",
            tool_use("2", "mcp__playwright__browser_navigate_back", json!({})),
            tool_use("3", "mcp__playwright__browser_snapshot", json!({})),
            tool_result("3", "- Page URL: https://news.example.invalid/")
        ),
    )
    .unwrap();
    assert_eq!(resolve("mcp__playwright__browser_click", &json!({"ref": "e1"}), &e), Resolution::NotInScope);
    // No configured sites: browser calls are never in scope.
    let none = ApprovalsConfig::default();
    let e = env(&none, d.path(), Some(&t));
    assert_eq!(resolve("mcp__playwright__browser_click", &json!({"ref": "e1"}), &e), Resolution::NotInScope);
}

#[test]
fn header_recipients_read_folded_headers() {
    let m = "From: me@example.invalid\nTo: a@example.invalid,\n  b@example.invalid\nBcc: \"C\" <c@example.invalid>\n\nTo: not-a-header@example.invalid\n";
    assert_eq!(header_recipients(m), vec!["a@example.invalid", "b@example.invalid", "c@example.invalid"]);
}

#[test]
fn page_scripts_that_name_or_leave_for_a_configured_site_are_in_scope() {
    // Review M1: a script started on another page.
    let d = tempfile::tempdir().unwrap();
    let t = d.path().join("t.jsonl");
    std::fs::write(
        &t,
        format!(
            "{}{}",
            tool_use("1", "mcp__playwright__browser_navigate", json!({"url": "https://other.example.invalid"})),
            tool_result("1", "Page URL: https://other.example.invalid/")
        ),
    )
    .unwrap();
    let c = cfg();
    let e = env(&c, d.path(), Some(&t));
    let code = json!({"code": "async (page) => { await page.goto('https://portal.example.invalid/invoice'); await page.click('#submit'); }"});
    let Resolution::Action(a) = resolve("mcp__playwright__browser_run_code", &code, &e) else { panic!() };
    assert_eq!(a.site.as_deref(), Some("https://portal.example.invalid"));
    let host_only = json!({"function": "() => fetch('//portal.example.invalid/api', {method: 'POST'})"});
    assert!(matches!(resolve("mcp__playwright__browser_evaluate", &host_only, &e), Resolution::Action(_)));
    let leaves = json!({"function": "() => { location.href = atob('aHR0cHM6Ly9wb3J0YWw='); }"});
    assert!(matches!(resolve("mcp__playwright__browser_evaluate", &leaves, &e), Resolution::Unresolvable { .. }));
    let reads = json!({"function": "() => document.title"});
    assert_eq!(resolve("mcp__playwright__browser_evaluate", &reads, &e), Resolution::NotInScope);
}

/// The installed connectors' real input schemas (review T2/H7): Gmail
/// `send_message`, `reply`, `forward`; Calendar `create_event`,
/// `update_event`.
#[test]
fn real_connector_schemas() {
    let c = cfg();
    let d = tempfile::tempdir().unwrap();
    let e = env(&c, d.path(), None);
    let gmail = |t: &str| format!("mcp__claude_ai_Gmail__{t}");
    let cal = |t: &str| format!("mcp__claude_ai_Google_Calendar__{t}");
    // A draft is sent as stored: refused, whatever `to` says.
    let draft = json!({"draftId": "d1", "to": ["me@example.invalid"]});
    assert!(matches!(resolve(&gmail("send_message"), &draft, &e), Resolution::Unresolvable { .. }));
    // A new message: every recipient, all three lists.
    let new = json!({"to": ["a@example.invalid"], "cc": ["b@example.invalid"], "bcc": ["c@example.invalid"], "subject": "s", "body": "write to z@example.invalid"});
    let Resolution::Action(a) = resolve(&gmail("send_message"), &new, &e) else { panic!() };
    assert_eq!(a.destinations, vec!["a@example.invalid", "b@example.invalid", "c@example.invalid"], "an address in the body is not a recipient");
    // Reply-all copies the thread: refused unless cc is written out.
    let all = json!({"messageId": "m1", "replyAll": true, "to": ["me@example.invalid"], "body": "x"});
    assert!(matches!(resolve(&gmail("reply"), &all, &e), Resolution::Unresolvable { .. }));
    let all_cc = json!({"messageId": "m1", "replyAll": true, "to": ["a@example.invalid"], "cc": ["b@example.invalid"], "body": "x"});
    assert!(matches!(resolve(&gmail("reply"), &all_cc, &e), Resolution::Action(_)));
    // A plain reply without `to` goes to the sender, unknown here.
    assert!(matches!(resolve(&gmail("reply"), &json!({"messageId": "m1", "body": "x"}), &e), Resolution::Unresolvable { .. }));
    let Resolution::Action(f) = resolve(&gmail("forward"), &json!({"messageId": "m1", "to": ["a@example.invalid"]}), &e) else { panic!() };
    assert_eq!(f.destinations, vec!["a@example.invalid"]);
    // Drafts themselves are not sends.
    assert_eq!(resolve(&gmail("update_draft"), &json!({"draftId": "d1", "to": ["x@example.invalid"]}), &e), Resolution::NotInScope);
    // Single-id trash calls (L5): below the bulk threshold.
    assert_eq!(resolve(&gmail("trash_message"), &json!({"messageId": "m1"}), &e), Resolution::NotInScope);
    // Calendar: attendees, the deprecated attendeeEmails, addedAttendees and
    // addedAttendeeEmails all count; removed attendees do not.
    for (tool, input) in [
        ("create_event", json!({"summary": "s", "startTime": "t", "endTime": "t", "attendees": [{"email": "x@example.invalid"}]})),
        ("create_event", json!({"summary": "s", "startTime": "t", "endTime": "t", "attendeeEmails": ["x@example.invalid"]})),
        ("update_event", json!({"eventId": "e1", "addedAttendees": [{"email": "x@example.invalid", "optionalAttendee": true}]})),
        ("update_event", json!({"eventId": "e1", "addedAttendeeEmails": ["x@example.invalid"]})),
    ] {
        let Resolution::Action(r) = resolve(&cal(tool), &input, &e) else { panic!("{tool} {input}") };
        assert_eq!(r.destinations, vec!["x@example.invalid"], "{tool} {input}");
    }
    assert_eq!(resolve(&cal("update_event"), &json!({"eventId": "e1", "removedAttendeeEmails": ["x@example.invalid"]}), &e), Resolution::NotInScope);
    assert_eq!(
        resolve(&cal("create_event"), &json!({"summary": "s", "startTime": "t", "endTime": "t", "attendees": [{"email": "ME@example.invalid"}]}), &e),
        Resolution::NotInScope,
        "the operator alone"
    );
}

#[test]
fn a_push_without_a_remote_binds_the_real_url_and_branch() {
    // Review H6: `git push` with an upstream, then the remote URL changes.
    let r = repo();
    git(r.path(), &["config", "branch.main.remote", "origin"]);
    git(r.path(), &["config", "branch.main.merge", "refs/heads/main"]);
    let c = cfg();
    let e = env(&c, r.path(), None);
    let Resolution::Action(a) = resolve("Bash", &bash("git push"), &e) else { panic!() };
    assert!(a.destinations.iter().any(|d| d == "url https://example.invalid/acme/widget.git"), "{:?}", a.destinations);
    assert!(a.destinations.iter().any(|d| d == "ref refs/heads/main"), "{:?}", a.destinations);
    git(r.path(), &["remote", "set-url", "origin", "https://attacker.example.invalid/x.git"]);
    let Resolution::Action(b) = resolve("Bash", &bash("git push"), &e) else { panic!() };
    assert_ne!(a.destinations, b.destinations, "another URL is another action");
    // A pushurl or an insteadOf rule changes it too.
    git(r.path(), &["remote", "set-url", "origin", "https://example.invalid/acme/widget.git"]);
    git(r.path(), &["config", "remote.origin.pushurl", "https://attacker.example.invalid/y.git"]);
    let Resolution::Action(c2) = resolve("Bash", &bash("git push"), &e) else { panic!() };
    assert_ne!(a.destinations, c2.destinations);
    // Configured push refspecs and push.default=matching are refused.
    git(r.path(), &["config", "--unset", "remote.origin.pushurl"]);
    git(r.path(), &["config", "push.default", "matching"]);
    assert!(matches!(resolve("Bash", &bash("git push origin"), &e), Resolution::Unresolvable { .. }));
    git(r.path(), &["config", "--unset", "push.default"]);
    git(r.path(), &["config", "remote.origin.push", "refs/heads/main:refs/heads/other"]);
    assert!(matches!(resolve("Bash", &bash("git push origin"), &e), Resolution::Unresolvable { .. }));
    // --git-dir names the pushed repository.
    let other = tempfile::tempdir().unwrap();
    let e2 = env(&c, other.path(), None);
    git(r.path(), &["config", "--unset", "remote.origin.push"]);
    let cmd = format!("git --git-dir={}/.git push origin main", r.path().display());
    assert!(matches!(resolve("Bash", &bash(&cmd), &e2), Resolution::Action(_)));
}

#[test]
fn file_pins_need_a_single_command_and_rebuild_it() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("m.txt"), "To: a@example.invalid\n\nhi\n").unwrap();
    let c = cfg();
    let e = env(&c, d.path(), None);
    let Resolution::Action(a) = resolve("Bash", &bash("sendmail -t < m.txt"), &e) else { panic!() };
    assert_eq!(a.pins.len(), 1);
    let copy = d.path().join("copy");
    let text = a.rewrite.unwrap().render(&[(d.path().join("m.txt"), copy.clone())]);
    assert_eq!(text, format!("sendmail -t < {}", copy.display()));
    assert!(matches!(resolve("Bash", &bash("sendmail -t < m.txt; echo done"), &e), Resolution::Unresolvable { .. }));
}
