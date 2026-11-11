//! The git `pre-push` check (review H4, H6, M3).
//!
//! The PreToolUse hook reads a push from the command text, and a command can
//! be spelled or wrapped in ways a reader of the text misses (a script, an
//! interpreter, a shell function). Git itself knows what is pushed: before a
//! push it runs the `pre-push` hook with the remote's name and URL and one
//! line per ref update on stdin (`<local ref> <local sha> <remote ref>
//! <remote sha>`). `tools/hooks/approvals-pre-push.sh` runs
//! `nucleus approvals pre-push <remote> <url>` from the machine-wide hooks
//! folder, so every push of every spelling reaches this check.
//!
//! A push from the operator's terminal passes. A push from anything else (a
//! session, a detached process) passes only when:
//!
//! - an approval the PreToolUse hook used in the last `grant_minutes` covers
//!   exactly this URL and every ref update (the commit and the remote ref,
//!   recorded as `push-target` lines when the push was approved); each such
//!   approval covers one push; or
//! - this check's own request for exactly these updates was approved (a
//!   push the PreToolUse hook did not recognise asks here instead).
//!
//! The commit pushed is the one approved: a ref moved after the approval
//! changes the local sha and the push is refused.
//!
//! The work pipeline's pushes run git with hooks disabled and no global
//! config (CLAUDE.md Rule 14); they never reach this check. A push that
//! turns hooks off (`--no-verify`, `core.hooksPath`, `GIT_CONFIG_*`) is
//! refused by the PreToolUse hook when it is written in the command; one
//! hidden in a program is the write sandbox's case.

use super::identity::{ActionIdentity, ActionKind, PayloadPart};
use super::store::{self, Outcome};
use super::{epoch, hook::CallerContext};
use crate::config::ApprovalsConfig;
use anyhow::Result;
use std::path::Path;

/// One ref update git reports to `pre-push`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub local_ref: String,
    pub local_sha: String,
    pub remote_ref: String,
    pub remote_sha: String,
}

pub fn parse_updates(stdin: &str) -> Vec<Update> {
    stdin
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() == 4).then(|| Update {
                local_ref: f[0].into(),
                local_sha: f[1].into(),
                remote_ref: f[2].into(),
                remote_sha: f[3].into(),
            })
        })
        .collect()
}

/// The note line that records one approved ref update of a push.
pub fn target_note(url: &str, sha: &str, remote_ref: &str) -> String {
    format!("push-target {url} {sha} {remote_ref}")
}

/// A deleted ref's local sha.
pub const ZERO: &str = "0000000000000000000000000000000000000000";

fn note_targets(notes: &[String]) -> Option<Vec<(String, String, String)>> {
    notes
        .iter()
        .filter(|n| n.starts_with("push-target "))
        .map(|n| {
            let mut f = n["push-target ".len()..].split(' ');
            let t = (f.next()?.to_string(), f.next()?.to_string(), f.next()?.to_string());
            f.next().is_none().then_some(t)
        })
        .collect()
}

/// Whether a push identity's `push-target` notes come from the same
/// resolution the operator is shown (review H1): every target's URL is the
/// one `url` destination, its ref is a `ref` destination, and its commit
/// is the payload of that ref. A note that says anything else is not the
/// resolver's, and the identity is refused or never matched.
pub fn targets_consistent(identity: &ActionIdentity) -> bool {
    let Some(targets) = note_targets(&identity.notes) else { return false };
    let urls: Vec<&str> = identity.destinations.iter().filter_map(|d| d.strip_prefix("url ")).collect();
    targets.iter().all(|(url, sha, r)| {
        urls.len() == 1
            && urls[0] == url
            && identity.destinations.iter().any(|d| d.strip_prefix("ref ") == Some(r.as_str()))
            && identity.payload.iter().any(|p| p.label.strip_prefix("ref ") == Some(r.as_str()) && &p.sha256 == sha)
    })
}

/// The approved targets of a used push row, `[]` unless its notes are
/// consistent with its destinations ([`targets_consistent`]).
fn targets_of(identity_json: &str) -> Vec<(String, String, String)> {
    let Ok(identity) = serde_json::from_str::<ActionIdentity>(identity_json) else { return Vec::new() };
    if !targets_consistent(&identity) {
        tracing::warn!("approvals: a used push request's targets do not match its destinations; not claimed");
        return Vec::new();
    }
    note_targets(&identity.notes).unwrap_or_default()
}

/// Whether the approved targets cover every update to `url`.
pub fn covers(targets: &[(String, String, String)], url: &str, updates: &[Update]) -> bool {
    !updates.is_empty()
        && updates.iter().all(|u| {
            targets.iter().any(|(tu, sha, r)| {
                tu == url && r == &u.remote_ref && (sha == &u.local_sha || (u.local_sha.chars().all(|c| c == '0') && sha == ZERO))
            })
        })
}

/// What the check decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    /// Refused, with the text git prints to the session.
    Refuse(String),
}

/// Decide one push. `terminal`: the caller is the operator's terminal.
#[allow(clippy::too_many_arguments)]
pub async fn check(
    workspace_root: &Path,
    cfg: &ApprovalsConfig,
    ctx: &CallerContext,
    terminal: bool,
    repo: &Path,
    remote: &str,
    url: &str,
    updates: &[Update],
) -> Result<Verdict> {
    if !cfg.enabled || terminal || updates.is_empty() {
        return Ok(Verdict::Pass);
    }
    // A worker a node daemon runs (ADR-047): the control plane decides,
    // against its own store (`super::remote`), for the session the daemon
    // identifies.
    if let super::Delivery::Task(_) = ctx.delivery {
        let ask = super::remote::NodeAsk::PrePush {
            remote: remote.to_string(),
            url: url.to_string(),
            repo: repo.to_string_lossy().to_string(),
            updates: updates.iter().map(|u| format!("{} {} {} {}", u.local_ref, u.local_sha, u.remote_ref, u.remote_sha)).collect(),
        };
        return Ok(match super::remote::ask_daemon(workspace_root, &ask, super::remote::HOOK_WAIT).await {
            Ok(a) if a.outcome == "granted" => Verdict::Pass,
            Ok(a) => Verdict::Refuse(if a.message.trim().is_empty() { "Approvals (ADR-040): the control plane refused this push.".into() } else { a.message }),
            Err(e) => Verdict::Refuse(super::remote::unreachable_text(&e)),
        });
    }
    let at = Pushing { session: ctx.tree_session.as_deref(), node: None };
    check_local(workspace_root, cfg, ctx, repo, remote, url, updates, at).await
}

/// Who pushes, as [`check_local`] binds it (review M1, M2, L5).
#[derive(Debug, Clone, Copy, Default)]
pub struct Pushing<'a> {
    /// The session the push runs in: the process tree's on this machine,
    /// the task's recorded session for a node's worker. A request records
    /// it (the worker waits on it), and only a grant of this session's hook
    /// covers the push. `None`: a caller whose tree names no session; it
    /// claims only grants recorded without one.
    pub session: Option<&'a str>,
    /// The node a remote task's push runs on (the control plane decides it
    /// for that node's worker); its note is part of the request.
    pub node: Option<&'a str>,
}

/// [`check`] against this machine's store.
#[allow(clippy::too_many_arguments)]
pub async fn check_local(
    workspace_root: &Path,
    cfg: &ApprovalsConfig,
    ctx: &CallerContext,
    repo: &Path,
    remote: &str,
    url: &str,
    updates: &[Update],
    at: Pushing<'_>,
) -> Result<Verdict> {
    if updates.is_empty() {
        return Ok(Verdict::Refuse("Approvals (ADR-040): git reported no ref update; the push was stopped.".into()));
    }
    let session = at.session.unwrap_or("");
    let ep = epoch::current(workspace_root)?;
    let pool = store::open(workspace_root).await?;
    // An approval this session's PreToolUse hook used for exactly this push.
    if let Some(n) =
        store::claim_prepush(&pool, &ep.token, cfg, session, |identity_json| covers(&targets_of(identity_json), url, updates)).await?
    {
        pool.close().await;
        tracing::info!(request = n, "approvals: pre-push matched the approved push");
        return Ok(Verdict::Pass);
    }
    // Otherwise this check asks for exactly these updates.
    let mut notes: Vec<String> = updates.iter().map(|u| target_note(url, &u.local_sha, &u.remote_ref)).collect();
    notes.sort();
    if let Some(n) = at.node {
        notes.push(super::remote::node_note(n));
    }
    let identity = ActionIdentity {
        kind: ActionKind::GitPush,
        tool: "git pre-push".into(),
        input: serde_json::json!({
            "remote": remote,
            "url": url,
            "updates": updates.iter().map(|u| format!("{} {} {} {}", u.local_ref, u.local_sha, u.remote_ref, u.remote_sha)).collect::<Vec<_>>(),
        }),
        destinations: std::iter::once(format!("url {url}")).chain(updates.iter().map(|u| format!("ref {}", u.remote_ref))).collect(),
        payload: updates.iter().map(|u| PayloadPart { label: format!("ref {}", u.local_ref), sha256: u.local_sha.clone(), bytes: 0 }).collect(),
        cwd: repo.to_string_lossy().to_string(),
        session_id: session.to_string(),
        agent: ctx.agent.clone(),
        site: None,
        fields_hash: None,
        notes,
        automation: ctx.automation.clone(),
    };
    pool.close().await;
    let outcome = super::hook::submit_local(workspace_root, cfg, None, &identity, None, None, ctx).await?;
    Ok(match outcome {
        Outcome::Granted { .. } => Verdict::Pass,
        Outcome::Refused { reason, .. } => Verdict::Refuse(reason),
        Outcome::Pending { request, .. } => Verdict::Refuse(format!(
            "Approval needed (ADR-040): request #{request}, git push to {url}. This push was not recognised before it \
             ran, so git asked. The operator answers on WhatsApp, on the dashboard{} End your turn now with exactly: {}\n\
             After the approval, run the same push again, unchanged.",
            if ctx.route == super::Route::Chat { format!(" or in this chat (\"allow #{request}\").") } else { ".".into() },
            super::waiting_line(request)
        )),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_needs_the_url_the_commit_and_the_ref() {
        let sha = "a".repeat(40);
        let t = vec![("https://example.invalid/acme/widget.git".to_string(), sha.clone(), "refs/heads/main".to_string())];
        let u = parse_updates(&format!("refs/heads/main {sha} refs/heads/main {ZERO}\n"));
        assert!(covers(&t, "https://example.invalid/acme/widget.git", &u));
        assert!(!covers(&t, "https://attacker.example.invalid/x.git", &u), "another URL");
        let moved = parse_updates(&format!("refs/heads/main {} refs/heads/main {ZERO}\n", "b".repeat(40)));
        assert!(!covers(&t, "https://example.invalid/acme/widget.git", &moved), "a ref moved after the approval");
        let other = parse_updates(&format!("refs/heads/main {sha} refs/heads/release {ZERO}\n"));
        assert!(!covers(&t, "https://example.invalid/acme/widget.git", &other), "another remote ref");
        assert!(!covers(&t, "https://example.invalid/acme/widget.git", &[]));
    }

    #[tokio::test]
    async fn a_push_the_hook_approved_passes_once_and_any_other_push_asks() {
        use crate::approvals::hook::{self, HookInput, Reply};
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let o = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(o.status.success(), "git {args:?}");
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("f"), "1").unwrap();
        git(&["add", "f"]);
        git(&["commit", "-q", "-m", "one"]);
        git(&["remote", "add", "origin", "https://example.invalid/acme/widget.git"]);
        let head = git(&["rev-parse", "HEAD"]);
        let url = "https://example.invalid/acme/widget.git";
        let cfg = ApprovalsConfig::default();
        let mut hs = hook::HookSettings::new(cfg.clone(), None);
        hs.copies_dir = d.path().join("copies");
        let ctx = CallerContext {
            route: super::super::Route::Chat,
            agent: "main".into(),
            delivery: super::super::Delivery::None,
            operator: true,
            automation: None,
            // The session the process tree names: the hook's grant is this
            // session's (review M1, L5).
            tree_session: Some("s".into()),
            terminal: false,
        };
        let input = HookInput {
            session_id: Some("s".into()),
            cwd: Some(repo.to_string_lossy().to_string()),
            hook_event_name: Some("PreToolUse".into()),
            tool_name: Some("Bash".into()),
            tool_input: Some(serde_json::json!({"command": "git push origin main"})),
            ..Default::default()
        };
        // The hook asks; the operator allows; the hook lets it run.
        assert!(matches!(hook::pre_tool_use(&ws, &hs, &input, &ctx).await, Reply::Deny(_)));
        let pool = store::open(&ws).await.unwrap();
        let ep = epoch::current(&ws).unwrap();
        let d1 = store::Decision { allow: true, expected_hash: None, via: "terminal", cause: "t", notify: false, chat_session: None };
        store::decide(&pool, &ep.token, &cfg, 1, &d1).await.unwrap().unwrap();
        assert_eq!(hook::pre_tool_use(&ws, &hs, &input, &ctx).await, Reply::Pass);
        // git's pre-push check sees the same URL, commit and ref: from
        // another session it does not pass on this session's grant; from
        // this one it passes, once.
        let line = parse_updates(&format!("refs/heads/main {head} refs/heads/main {ZERO}\n"));
        let elsewhere = CallerContext { tree_session: Some("other".into()), ..ctx.clone() };
        let Verdict::Refuse(other) = check(&ws, &cfg, &elsewhere, false, &repo, "origin", url, &line).await.unwrap() else { panic!() };
        assert!(other.contains("waiting for approval #2"), "{other}");
        assert_eq!(check(&ws, &cfg, &ctx, false, &repo, "origin", url, &line).await.unwrap(), Verdict::Pass);
        let Verdict::Refuse(again) = check(&ws, &cfg, &ctx, false, &repo, "origin", url, &line).await.unwrap() else { panic!() };
        assert!(again.contains("waiting for approval #3"), "{again}");
        // A push the hook never saw (another URL): its own request.
        let Verdict::Refuse(other) = check(&ws, &cfg, &ctx, false, &repo, "x", "https://attacker.example.invalid/x.git", &line).await.unwrap()
        else {
            panic!()
        };
        assert!(other.contains("waiting for approval #4"), "{other}");
        // After the operator allows #4, exactly that push passes.
        store::decide(&pool, &ep.token, &cfg, 4, &store::Decision { cause: "t3", ..d1 }).await.unwrap().unwrap();
        assert_eq!(check(&ws, &cfg, &ctx, false, &repo, "x", "https://attacker.example.invalid/x.git", &line).await.unwrap(), Verdict::Pass);
        // Once: the check's own approval is not claimed a second time.
        let Verdict::Refuse(again) =
            check(&ws, &cfg, &ctx, false, &repo, "x", "https://attacker.example.invalid/x.git", &line).await.unwrap()
        else {
            panic!("an approved pre-push request allowed a second push")
        };
        assert!(again.contains("waiting for approval #5"), "{again}");
        // The operator's terminal pushes freely.
        assert_eq!(check(&ws, &cfg, &ctx, true, &repo, "origin", url, &line).await.unwrap(), Verdict::Pass);
    }
}
