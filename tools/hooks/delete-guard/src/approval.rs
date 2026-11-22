//! The integration point for ADR-040 operator approvals.
//!
//! Every delete that ADR-041 §1.5 sends to the operator reaches
//! [`operator_approval`] with the shared request record of ADR-040 §2: the
//! command, the working folder, the session and the dry-run manifest. The
//! guard does not link the approval store: it runs the configured Nucleus
//! binary as `<program> approvals request --kind delete` (ADR-040
//! implementation notes, "The delete guard integration point") in the
//! configured workspace, writes the request as JSON on its stdin and reads
//! one JSON line back. The store computes the action hash and the manifest
//! hash from those fields itself, so a grant is used only when the command,
//! the folder, the session and the dry-run list all match what the operator
//! approved, once, within the grant's time.
//!
//! The program and the workspace come from the `[approvals]` table of the
//! machine's configuration (`delete-guard.toml`, one of the guard's own
//! files). Without it, when the program cannot run, does not answer within
//! [`REQUEST_LIMIT`] or within the guard's own time limit, or answers
//! anything but the expected JSON, nothing is granted (fails closed).

use crate::deadline;
use crate::policy::Case;
use serde::Deserialize;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Longest wait for the approval program's answer.
pub const REQUEST_LIMIT: Duration = Duration::from_secs(10);

/// The request record ADR-040 and ADR-041 share.
#[derive(Debug)]
pub struct ApprovalRequest<'a> {
    pub session_id: Option<&'a str>,
    pub cwd: &'a Path,
    /// The command, without the guard's token comment.
    pub command: &'a str,
    /// SHA-256 over the tool name, the command, the working folder and the
    /// session (the guard's own record; the store computes its own hash).
    pub action_hash: String,
    /// The dry-run list, one line per item, sorted.
    pub manifest: &'a [String],
    /// SHA-256 over the manifest lines (the guard's own record).
    pub manifest_hash: String,
    pub cases: &'a [Case],
}

/// Where the ADR-040 request command is: `[approvals]` in the guard's
/// configuration.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ApprovalsLink {
    /// Absolute path of a `nucleus` binary that has `approvals request`
    /// (the installed copy, `~/.local/share/nucleus/hooks/nucleus-approvals`).
    pub program: String,
    /// Absolute path of the Nucleus workspace whose approval store decides.
    pub workspace: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum OperatorDecision {
    /// The operator approved exactly this action; the grant is used now.
    Granted,
    /// The request is recorded and routed to the operator; the text tells
    /// the session to end its turn with "waiting for approval #N".
    Pending(String),
    /// No approval; the text says why.
    NotGranted(String),
}

#[derive(Debug, Deserialize)]
struct Answer {
    outcome: String,
    #[serde(default)]
    request: Option<i64>,
    #[serde(default)]
    message: String,
}

/// ADR-040: decide a delete that needs the operator.
pub fn operator_approval(req: &ApprovalRequest, link: &Result<ApprovalsLink, String>) -> OperatorDecision {
    let link = match link {
        Ok(l) => l,
        Err(why) => {
            return OperatorDecision::NotGranted(format!(
                "operator approval (ADR-040) is required, and this machine's guard configuration does not name the approval program ({why})"
            ))
        }
    };
    let body = serde_json::json!({
        "command": req.command,
        "cwd": req.cwd.to_string_lossy(),
        "session_id": req.session_id,
        "manifest": req.manifest,
        "request": serde_json::Value::Null,
        "reasons": req.cases.iter().map(Case::describe).collect::<Vec<_>>(),
    })
    .to_string();
    let limit = REQUEST_LIMIT.min(deadline::remaining());
    match run(link, &body, limit) {
        Ok(a) => decide(a),
        Err(e) => OperatorDecision::NotGranted(format!(
            "operator approval (ADR-040) is required, and the approval request could not be made ({e})"
        )),
    }
}

fn decide(a: Answer) -> OperatorDecision {
    match a.outcome.as_str() {
        "granted" => OperatorDecision::Granted,
        "pending" if a.request.is_some() && !a.message.trim().is_empty() => OperatorDecision::Pending(a.message),
        "refused" => OperatorDecision::NotGranted(if a.message.trim().is_empty() {
            "the operator's approval was refused".to_string()
        } else {
            a.message
        }),
        other => OperatorDecision::NotGranted(format!(
            "operator approval (ADR-040) is required, and the approval program gave an answer the guard does not know ({other})"
        )),
    }
}

/// Run the request command with `body` on stdin; its first stdout line is
/// the answer.
fn run(link: &ApprovalsLink, body: &str, limit: Duration) -> Result<Answer, String> {
    if !link.program.starts_with('/') || !link.workspace.starts_with('/') {
        return Err("the program and the workspace must be absolute paths".into());
    }
    if limit.is_zero() {
        return Err("the guard's time limit has passed".into());
    }
    let mut child = Command::new(&link.program)
        .args(["approvals", "request", "--kind", "delete"])
        .current_dir(&link.workspace)
        .env("NUCLEUS_WORKSPACE_ROOT", &link.workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {e}", link.program))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;
    // Readers in threads: a full pipe never blocks the child.
    let out = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let wrote = stdin.write_all(body.as_bytes());
    drop(stdin);
    let end = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() >= end => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("no answer within {}s", limit.as_secs_f32()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(format!("waiting for the program: {e}")),
        }
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    if let Err(e) = wrote {
        return Err(format!("writing the request: {e}"));
    }
    if !status.success() {
        let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        let last: String = last.chars().take(300).collect();
        return Err(format!("the program failed ({status}): {last}"));
    }
    let line = out.lines().find(|l| !l.trim().is_empty()).ok_or("the program printed nothing")?;
    serde_json::from_str(line).map_err(|e| format!("the answer is not the expected JSON: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(dir: &Path, body: &str) -> String {
        let p = dir.join("nucleus-approvals");
        std::fs::write(
            &p,
            format!("#!/bin/sh\n[ \"$1\" != --fixture-ready ] || exit 0\n{body}\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(target_os = "linux")]
        {
            // A concurrent fork can briefly hold the script's writable descriptor.
            // Wait for the fixture to become executable before sending a real request.
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match Command::new(&p).arg("--fixture-ready").status() {
                    Ok(status) => {
                        assert!(status.success(), "approval fixture readiness probe: {status}");
                        break;
                    }
                    Err(error)
                        if error.raw_os_error() == Some(libc::ETXTBSY)
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("could not start approval fixture: {error}"),
                }
            }
        }
        p.to_string_lossy().into_owned()
    }

    fn req<'a>(cwd: &'a Path, manifest: &'a [String], cases: &'a [Case]) -> ApprovalRequest<'a> {
        ApprovalRequest {
            session_id: Some("s1"),
            cwd,
            command: "rm -r big",
            action_hash: String::new(),
            manifest,
            manifest_hash: String::new(),
            cases,
        }
    }

    #[test]
    fn the_request_carries_the_shared_record_and_each_outcome_maps() {
        let d = tempfile::tempdir().unwrap();
        let seen = d.path().join("seen.json");
        let manifest = vec!["file /w/big/a".to_string(), "file /w/big/b".to_string()];
        let cases = vec![Case::TooMany(21)];
        let cwd = Path::new("/w");
        // The program records its arguments, folder and stdin, then answers.
        let prog = |answer: &str| {
            script(
                d.path(),
                &format!(
                    "echo \"$@\" > '{0}.args'; pwd -P > '{0}.cwd'; echo \"$NUCLEUS_WORKSPACE_ROOT\" >> '{0}.cwd'; cat > '{0}'; echo '{answer}'",
                    seen.display()
                ),
            )
        };
        let link = |program: String| Ok(ApprovalsLink { program, workspace: d.path().canonicalize().unwrap().to_string_lossy().into_owned() });

        let l = link(prog(r#"{"outcome":"granted","request":4,"message":""}"#));
        assert_eq!(operator_approval(&req(cwd, &manifest, &cases), &l), OperatorDecision::Granted);
        assert_eq!(std::fs::read_to_string(seen.with_extension("json.args")).unwrap().trim(), "approvals request --kind delete");
        let ws = d.path().canonicalize().unwrap().to_string_lossy().into_owned();
        assert_eq!(std::fs::read_to_string(seen.with_extension("json.cwd")).unwrap(), format!("{ws}\n{ws}\n"));
        let sent: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&seen).unwrap()).unwrap();
        assert_eq!(sent["command"], "rm -r big");
        assert_eq!(sent["cwd"], "/w");
        assert_eq!(sent["session_id"], "s1");
        assert_eq!(sent["manifest"], serde_json::json!(manifest));
        assert!(sent["request"].is_null());
        assert!(sent["reasons"][0].as_str().unwrap().contains("more than 20 items"));

        let l = link(prog(r#"{"outcome":"pending","request":7,"message":"Approval needed. End your turn now with exactly: waiting for approval #7"}"#));
        match operator_approval(&req(cwd, &manifest, &cases), &l) {
            OperatorDecision::Pending(m) => assert!(m.ends_with("waiting for approval #7"), "{m}"),
            o => panic!("{o:?}"),
        }
        let l = link(prog(r#"{"outcome":"refused","request":null,"message":"approvals are disabled"}"#));
        assert_eq!(operator_approval(&req(cwd, &manifest, &cases), &l), OperatorDecision::NotGranted("approvals are disabled".into()));
    }

    #[test]
    fn every_failure_grants_nothing() {
        let d = tempfile::tempdir().unwrap();
        let manifest = vec!["file /w/a".to_string()];
        let cases = vec![Case::TooMany(21)];
        let cwd = Path::new("/w");
        let ws = d.path().to_string_lossy().into_owned();
        let not_granted = |l: Result<ApprovalsLink, String>| {
            let o = operator_approval(&req(cwd, &manifest, &cases), &l);
            assert!(matches!(o, OperatorDecision::NotGranted(_)), "{o:?}");
        };
        // No configuration.
        not_granted(Err("no [approvals] table".into()));
        // A program that is missing, relative, fails, prints nothing, prints
        // something else, or answers "pending" without a request number.
        not_granted(Ok(ApprovalsLink { program: "/nonexistent/nucleus".into(), workspace: ws.clone() }));
        not_granted(Ok(ApprovalsLink { program: "nucleus".into(), workspace: ws.clone() }));
        for body in [
            "echo boom >&2; exit 3",
            "true",
            "echo granted",
            r#"echo '{"outcome":"maybe"}'"#,
            r#"echo '{"outcome":"pending","request":null,"message":"x"}'"#,
        ] {
            not_granted(Ok(ApprovalsLink { program: script(d.path(), body), workspace: ws.clone() }));
        }
    }

    #[test]
    fn a_program_that_does_not_answer_in_time_is_stopped() {
        let d = tempfile::tempdir().unwrap();
        let manifest = vec!["file /w/a".to_string()];
        let cases = vec![Case::TooMany(21)];
        let link = Ok(ApprovalsLink {
            program: script(d.path(), r#"sleep 30; echo '{"outcome":"granted"}'"#),
            workspace: d.path().to_string_lossy().into_owned(),
        });
        deadline::start(Duration::from_millis(300));
        let t = Instant::now();
        let o = operator_approval(&req(Path::new("/w"), &manifest, &cases), &link);
        assert!(matches!(o, OperatorDecision::NotGranted(ref m) if m.contains("no answer")), "{o:?}");
        assert!(t.elapsed() < Duration::from_secs(5));
    }
}
