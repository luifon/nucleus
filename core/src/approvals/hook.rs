//! The approval hook (ADR-040 §2): `nucleus approvals hook`, wired as a
//! Claude Code `PreToolUse` and `UserPromptSubmit` hook in the user-level
//! settings, so it runs in every session on the machine, bots included.
//!
//! **PreToolUse.** A call outside the scope passes at once ([`resolve::candidate`]
//! needs no settings). A call in scope is resolved; a call that cannot be
//! resolved is refused with a rewrite request; a resolved call goes to the
//! store, which allows it (a grant for exactly this action, used once, or a
//! saved rule) or records a request and refuses it with "end your turn with
//! `waiting for approval #N`". Any error after the call was found in scope
//! refuses the call (fail closed).
//!
//! **Answers in an interactive session's chat.** The operator answers a
//! request of his own session in its chat: `allow #N` or `deny #N`. The
//! answer is taken only from the `UserPromptSubmit` hook input, which Claude
//! Code produces when a prompt is submitted; the hook records the decision in
//! the store under the approvals key. Text in the session transcript never
//! counts (review H1): the session can write that file. Any other prompt ends
//! the session's pending requests (ADR-040 §5).
//!
//! **Protected files.** Before anything else, a call that writes a file the
//! approvals depend on (the store, the epoch marker, the hook's installed
//! files, the Claude Code settings files, git's hooks folder, `nucleus.toml`
//! and `.env` while the settings are not sealed), reads one of the secrets,
//! or runs the approval hook itself is refused ([`protected_refusal`],
//! review H3). Programs and inline code that build such a path at run time
//! are the write sandbox's case (ADR-041 §2).

use super::identity::{ActionIdentity, PayloadPart};
use super::resolve::{self, Resolution};
use super::expand;
use super::seal::Protected;
use super::shell::{self, Arg};
use super::store::{self, NewAttempt, Outcome};
use super::{epoch, route, Delivery, Route};
use crate::caller::{self, Role};
use crate::config::ApprovalsConfig;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// What Claude Code sends a hook on stdin (the fields used here).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct HookInput {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub transcript_path: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub hook_event_name: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_input: Option<serde_json::Value>,
    #[serde(default)]
    pub prompt: Option<String>,
}

/// What the hook answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Nothing to say: the normal permission flow continues.
    Pass,
    /// Refuse the tool call with this reason (shown to the session).
    Deny(String),
    /// A note added to the session's context (UserPromptSubmit).
    Context(String),
    /// Bound the executor while retaining its normal permission decision.
    Update(serde_json::Value),
    /// Allow the call with a rewritten input: the approved command runs on
    /// private copies of the files it reads (review M3).
    Allow { updated_input: serde_json::Value, reason: String },
}

impl Reply {
    /// The JSON Claude Code reads from the hook's stdout; `None` for
    /// [`Reply::Pass`].
    pub fn to_json(&self, event: &str) -> Option<String> {
        let v = match self {
            Reply::Pass => return None,
            Reply::Deny(reason) => serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": reason,
                }
            }),
            Reply::Context(text) => serde_json::json!({
                "hookSpecificOutput": { "hookEventName": event, "additionalContext": text }
            }),
            Reply::Update(updated_input) => serde_json::json!({
                "hookSpecificOutput": { "hookEventName": "PreToolUse", "updatedInput": updated_input }
            }),
            Reply::Allow { updated_input, reason } => serde_json::json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow",
                    "permissionDecisionReason": reason,
                    "updatedInput": updated_input,
                }
            }),
        };
        Some(v.to_string())
    }
}

/// Who is calling, decided from the process tree ([`crate::caller`]).
#[derive(Debug, Clone)]
pub struct CallerContext {
    pub route: Route,
    /// The registry agent (`main` for the operator's own sessions).
    pub agent: String,
    pub delivery: Delivery,
    /// True for an interactive session the operator works in.
    pub operator: bool,
    /// The automation the caller runs for (`reminder:<id>`), from the start
    /// environment of its Nucleus session (review M5).
    pub automation: Option<String>,
    /// The session id the process tree names (the `claude` ancestor's
    /// arguments), when it names one.
    pub tree_session: Option<String>,
    /// The caller is the operator's terminal (no Claude session above it).
    pub terminal: bool,
}

impl CallerContext {
    /// The context of this process's caller. `TMUX_PANE` and the socket in
    /// `TMUX` (inherited from the session's pane) are where a decision
    /// message is typed.
    pub async fn detect(workspace_root: &Path) -> Result<CallerContext> {
        let origin = tokio::task::spawn_blocking(crate::proc_tree::origin).await?;
        let env_session = std::env::var(crate::caller::ENV_CLAUDE_SESSION).ok().filter(|s| !s.trim().is_empty());
        let c = caller::caller_for(workspace_root, &origin, env_session.as_deref()).await;
        let pane = std::env::var("TMUX_PANE").ok().filter(|p| p.starts_with('%'));
        let socket = std::env::var("TMUX").ok().and_then(|t| t.split(',').next().map(str::to_string)).filter(|s| !s.is_empty());
        let mut ctx = Self::from_role(&c.role, c.agent.as_deref(), pane);
        if let Delivery::Pane(_, sock) = &mut ctx.delivery {
            *sock = socket;
        }
        ctx.automation = match &origin {
            crate::proc_tree::Origin::Nucleus(n) => n.automation.clone().filter(|a| super::is_automation_id(a)),
            _ => None,
        };
        ctx.tree_session = match &origin {
            crate::proc_tree::Origin::Nucleus(n) => n.session_id.clone(),
            crate::proc_tree::Origin::OperatorSession { session_id } => session_id.clone(),
            _ => None,
        };
        ctx.terminal = matches!(origin, crate::proc_tree::Origin::Terminal);
        // A worker a node daemon runs for a control plane (ADR-047): its
        // requests and their answers go through the daemon (`remote`).
        if let crate::proc_tree::Origin::Nucleus(n) = &origin {
            if let (Some(_), Some(task)) = (&n.node, &n.worker) {
                ctx.delivery = Delivery::Task(task.clone());
                ctx.route = Route::Background;
                ctx.operator = false;
            }
        }
        Ok(ctx)
    }

    pub fn from_role(role: &Role, agent: Option<&str>, pane: Option<String>) -> CallerContext {
        let pane_delivery = pane.map(|p| Delivery::Pane(p, None)).unwrap_or(Delivery::None);
        let base = |route, agent: String, delivery, operator| CallerContext {
            route,
            agent,
            delivery,
            operator,
            automation: None,
            tree_session: None,
            terminal: false,
        };
        match role {
            Role::Operator => base(Route::Chat, agent.unwrap_or(crate::agent_msg::OPERATOR_SENDER).to_string(), pane_delivery, true),
            Role::Chat { origin, .. } if origin == "whatsapp-dm" => {
                base(Route::Background, agent.unwrap_or("whatsapp").to_string(), Delivery::WhatsappDm, false)
            }
            // The turn engine owns the other chat windows (ADR-033): nothing
            // is typed into them.
            Role::Chat { .. } | Role::UnscopedChat => base(Route::Background, agent.unwrap_or("whatsapp").to_string(), Delivery::None, false),
            Role::Worker { .. } => {
                base(Route::Background, agent.unwrap_or(crate::tasks::TASKS_AGENT_LABEL).to_string(), pane_delivery, false)
            }
            Role::Session { kind } => base(Route::Background, agent.unwrap_or(kind).to_string(), pane_delivery, false),
            Role::Detached | Role::Unknown(_) => base(Route::Background, agent.unwrap_or("unknown").to_string(), Delivery::None, false),
        }
    }
}

/// Settings the hook needs; loaded only for a call that may be in scope.
#[derive(Debug, Clone)]
pub struct HookSettings {
    pub cfg: ApprovalsConfig,
    pub public_url: Option<String>,
    /// Every address that is the operator (lower-case).
    pub operator_emails: Vec<String>,
    /// Where private copies of pinned files go (review M3).
    pub copies_dir: PathBuf,
}

impl HookSettings {
    pub fn from_settings(s: &crate::config::Settings) -> HookSettings {
        Self::new(s.approvals.clone(), s.public_urls.nucleus.clone())
    }

    pub fn new(cfg: ApprovalsConfig, public_url: Option<String>) -> HookSettings {
        let copies_dir = super::seal::key_path()
            .ok()
            .and_then(|_| std::env::var_os("HOME"))
            .map(|h| PathBuf::from(h).join(super::seal::COPIES_DIR))
            .unwrap_or_else(|| PathBuf::from("/nonexistent"));
        let operator_emails = cfg.operator_emails.iter().map(|e| e.to_ascii_lowercase()).collect();
        HookSettings { cfg, public_url, operator_emails, copies_dir }
    }
}

/// Record an attempt and decide it; queue the WhatsApp notice of a new
/// background request.
///
/// A worker a node daemon runs (`Delivery::Task` on the node) records
/// nothing here, and never sends a resolved identity to the daemon: the
/// daemon resolves the raw call itself (`super::remote`). Its hook and
/// delete requests take their own paths ([`pre_tool_use`],
/// `super::request_delete`); an identity that reaches this function for
/// such a caller is refused.
pub async fn submit(
    workspace_root: &Path,
    cfg: &ApprovalsConfig,
    identity: &ActionIdentity,
    manifest: Option<&[String]>,
    carried: Option<i64>,
    ctx: &CallerContext,
) -> Result<Outcome> {
    if let Delivery::Task(_) = ctx.delivery {
        return Ok(Outcome::Refused {
            request: None,
            reason: "Refused (ADR-040): this session runs on a node, and its requests go to the control plane only \
                     as the call itself, through the node daemon. The action was not run."
                .into(),
        });
    }
    submit_local(workspace_root, cfg, None, identity, manifest, carried, ctx).await
}

/// Record an attempt in this machine's store and decide it. The control
/// plane also calls it for the requests of its remote task workers
/// (`super::remote::decide`).
pub async fn submit_local(
    workspace_root: &Path,
    cfg: &ApprovalsConfig,
    public_url: Option<&str>,
    identity: &ActionIdentity,
    manifest: Option<&[String]>,
    carried: Option<i64>,
    ctx: &CallerContext,
) -> Result<Outcome> {
    let ep = epoch::current(workspace_root)?;
    let pool = store::open(workspace_root).await?;
    let attempt = NewAttempt { identity, manifest, route: ctx.route, delivery: ctx.delivery.clone(), carried };
    let outcome = store::submit(&pool, &ep.token, cfg, &attempt).await?;
    if let Outcome::Pending { request, created: true } = outcome {
        if ctx.route == Route::Background {
            if let Some(req) = store::get(&pool, request).await? {
                if let Err(e) = route::notify_whatsapp(workspace_root, &pool, cfg, public_url, &req).await {
                    // The tick retries a notice that was not queued.
                    tracing::warn!(request, err = %format!("{e:#}"), "approvals: queuing the WhatsApp notice failed");
                }
            }
        }
    }
    pool.close().await;
    Ok(outcome)
}

/// The production PreToolUse path (`nucleus approvals hook`), testable:
/// the candidate filter, the settings that were loaded (or why they were
/// not), protected files, `enabled`, the caller, then [`pre_tool_use`].
pub async fn entry<F>(input: &HookInput, loaded: Result<(PathBuf, HookSettings)>, detect: F) -> Reply
where
    F: std::future::Future<Output = Result<CallerContext>>,
{
    let tool = input.tool_name.as_deref().unwrap_or("");
    let null = serde_json::Value::Null;
    let tool_input = input.tool_input.as_ref().unwrap_or(&null);
    // ADR-049 S3 fix round, S3-01: an outward tool call of a session Nucleus
    // started takes a permit of the send gate for its maximum; without one
    // it is refused (the operator's own sessions and terminal: D-S3.1).
    let outward = !crate::swarm::gate::off_before_hooks() && super::outward::needs_permit(tool);
    if !outward && !resolve::candidate(tool, tool_input) {
        return Reply::Pass;
    }
    let cwd = PathBuf::from(input.cwd.clone().unwrap_or_else(|| ".".into()));
    let mut detect = Some(detect);
    let mut ctx_cache: Option<CallerContext> = None;
    let mut take_again = false;
    if outward {
        let ctx = match detect.take().expect("detect once").await {
            Ok(ctx) => ctx,
            Err(error) => return Reply::Deny(format!("The approval hook could not identify its caller ({error:#}); the action was not run.")),
        };
        if !ctx.operator && !ctx.terminal {
            let Ok((ws, _)) = &loaded else {
                return Reply::Deny("The approval hook could not load the settings needed to bound this action.".into());
            };
            if let Some(sid) = ctx.tree_session.as_deref().or(input.session_id.as_deref()) {
                match crate::tasks::session_hidden_by_transfer(ws, sid).await {
                    Ok(false) => {}
                    Ok(true) => return Reply::Deny("The task's return transfer is still in progress. Retry after it completes.".into()),
                    Err(error) => return Reply::Deny(format!("The task transfer state could not be checked ({error:#}).")),
                }
            }
            if let Err(why) = super::outward::authorize(ws) {
                return Reply::Deny(why);
            }
            take_again = true;
        }
        ctx_cache = Some(ctx);
        if !resolve::candidate(tool, tool_input) {
            return Reply::Pass;
        }
    }
    let (ws, hs) = match loaded {
        Ok(x) => x,
        Err(e) => {
            // Without settings nothing can be recorded: an action in scope
            // (read with the default scope), or a call on a protected file,
            // is refused.
            let cfg = ApprovalsConfig::default();
            if let Some(why) = protected_refusal(tool, tool_input, &Protected::for_workspace(&cwd, &cfg), &cwd) {
                return Reply::Deny(why);
            }
            let env = resolve::Env { cfg: &cfg, cwd: &cwd, transcript: None, operator_emails: vec![] };
            return match resolve::resolve(tool, tool_input, &env) {
                Resolution::NotInScope => Reply::Pass,
                _ => Reply::Deny(format!(
                    "This action needs the operator's approval (ADR-040), and the approval hook could not load Nucleus's \
                     settings ({e:#}). The action was not run."
                )),
            };
        }
    };
    if !hs.cfg.enabled {
        // The reminder-command store and the key that signs it stay
        // protected (review round 2 N1).
        let reply = match protected_refusal(tool, tool_input, &Protected::while_disabled(&ws), &cwd) {
            Some(why) => Reply::Deny(why),
            None => Reply::Pass,
        };
        return reply;
    }
    if let Some(why) = protected_refusal(tool, tool_input, &Protected::for_workspace(&ws, &hs.cfg), &cwd) {
        return Reply::Deny(why);
    }
    // File tools never resolve to an action.
    if resolve::FILE_TOOLS.contains(&tool) {
        return Reply::Pass;
    }
    let ctx = match ctx_cache {
        Some(c) => c,
        None => match detect.take().expect("detect once").await {
            Ok(c) => c,
            Err(e) => return Reply::Deny(format!("The approval hook could not identify its caller ({e:#}); the action was not run.")),
        },
    };
    let reply = pre_tool_use(&ws, &hs, input, &ctx).await;
    // The approval may have waited for the operator. Confirm the
    // connector's act permit again before handing off the approved call.
    if take_again && matches!(reply, Reply::Pass | Reply::Allow { .. }) {
        if let Err(why) = super::outward::authorize(&ws) {
            return Reply::Deny(why);
        }
    }
    reply
}

const FILE_READS: &[&str] = &[
    "cat", "less", "more", "head", "tail", "grep", "egrep", "fgrep", "rg", "ls", "stat", "wc", "file",
    "diff", "cmp", "md5sum", "sha256sum", "sha1sum", "shasum", "du", "test", "[", "realpath",
    "readlink", "basename", "dirname", "echo", "printf", "true",
];

const GIT_READS: &[&str] = &["diff", "log", "show", "status", "blame"];
const NUCLEUS_READS: &[(&str, &str)] = &[
    ("tasks", "list"), ("tasks", "status"), ("tasks", "output"),
    ("work", "list"), ("work", "show"), ("swarm", "status"),
];
const GH_READS: &[(&str, &str)] = &[
    ("pr", "view"), ("pr", "list"), ("repo", "view"), ("issue", "view"),
];

/// Recognize a read when protecting local approval files.
fn protected_shell_read(program: &str, args: &[&str]) -> bool {
    let has_option = |blocked: &[&str]| args.iter().any(|arg| {
        blocked.iter().any(|option| *arg == *option || arg.strip_prefix(*option).is_some_and(|rest| rest.starts_with('=')))
    });
    let pair = || args.first().copied().zip(args.get(1).copied());
    match program {
        "git" => args.first().is_some_and(|verb| GIT_READS.contains(verb))
            && !has_option(&["--ext-diff", "--textconv", "--output", "--paginate"]),
        "gh" => pair().is_some_and(|verbs| GH_READS.contains(&verbs)),
        "nucleus" => matches!(args, ["--version"] | ["--help"])
            || pair().is_some_and(|verbs| NUCLEUS_READS.contains(&verbs)),
        "rg" => !has_option(&["--pre", "--pre-glob", "--hostname-bin"]),
        "less" => !args.iter().any(|arg| arg.starts_with('-') && *arg != "--"),
        other => FILE_READS.contains(&other),
    }
}

/// Why a call on the files the approvals depend on is refused, if it is
/// (review H3). See the module documentation.
/// Review DA-1: a program call that reads a folder tree: `rg`, `ag`, `ack`,
/// `find`, `tar`, `zip`, `rsync`, `tree`, `du` always; `grep` with `-r`, `-R`
/// or `--recursive`; `cp` with `-r`, `-R` or `-a`; `ls` with `-R`.
fn recursive_reader_follows_links(program: &str, words: &[&str]) -> bool {
    let any = |short: char, long: &str| words.iter().skip(1).any(|word| {
        *word == long || (word.starts_with('-') && !word.starts_with("--") && word[1..].contains(short))
    });
    match program {
        "grep" | "egrep" | "fgrep" => any('R', "--dereference-recursive"),
        "rg" | "ag" | "ack" | "find" | "tree" => any('L', "--follow"),
        "tar" => any('h', "--dereference") || words.get(1).is_some_and(|options| {
            options.bytes().all(|b| b.is_ascii_alphabetic()) && options.contains('h')
        }),
        "cp" | "ls" | "du" | "rsync" => any('L', "--dereference") || any('L', "--copy-links"),
        "zip" => !any('y', "--symlinks"),
        _ => false,
    }
}

fn recursive_reader(prog: &str, words: &[&str]) -> bool {
    let flag = |f: &[&str]| words.iter().any(|w| f.contains(w) || (w.starts_with('-') && !w.starts_with("--") && f.iter().any(|x| x.len() == 2 && w.contains(&x[1..]))));
    match prog {
        "rg" | "ag" | "ack" | "find" | "tar" | "zip" | "rsync" | "tree" | "du" => true,
        "grep" | "egrep" | "fgrep" => flag(&["-r", "-R", "--recursive", "--dereference-recursive"]),
        "cp" => flag(&["-r", "-R", "-a", "--recursive"]),
        "ls" => flag(&["-R", "--recursive"]),
        _ => false,
    }
}

fn expand_tilde(w: &str) -> String {
    match w.strip_prefix("~/") {
        Some(rest) => std::env::var("HOME").map(|h| format!("{h}/{rest}")).unwrap_or_else(|_| w.to_string()),
        None if w == "~" => std::env::var("HOME").unwrap_or_else(|_| w.to_string()),
        None => w.to_string(),
    }
}

pub fn protected_refusal(tool: &str, input: &serde_json::Value, p: &Protected, cwd: &Path) -> Option<String> {
    let refuse = |why: String| {
        Some(format!(
            "Refused (ADR-040): {why}. Sessions do not change the files that approvals depend on; the operator does \
             that from his terminal."
        ))
    };
    if resolve::FILE_TOOLS.contains(&tool) {
        // Review DA-1: Grep and Glob search recursively, from `path` or,
        // without one, from the working folder; an ancestor of a secret
        // folder is refused.
        let given = ["file_path", "notebook_path", "path"].iter().find_map(|k| input.get(*k).and_then(|v| v.as_str()));
        let recursive = matches!(tool, "Grep" | "Glob");
        let path = match given {
            Some(path) => {
                if Path::new(path).is_absolute() {
                    PathBuf::from(path)
                } else {
                    cwd.join(path)
                }
            }
            None if recursive => cwd.to_path_buf(),
            None => return None,
        };
        // A Glob pattern names files below the path too.
        let pattern_root = (tool == "Glob")
            .then(|| input.get("pattern").and_then(|v| v.as_str()))
            .flatten()
            .filter(|pat| Path::new(pat).is_absolute())
            .map(|pat| PathBuf::from(pat.split(['*', '?', '[', '{']).next().unwrap_or(pat)));
        let hit = if recursive {
            p.recursive_read_hit(&path).or_else(|| pattern_root.and_then(|r| p.recursive_read_hit(&r)))
        } else if tool == "Read" {
            p.read_hit(&path)
        } else {
            p.write_hit(&path)
        };
        return hit.and_then(refuse);
    }
    let command = resolve::command_of(tool, input)?;
    let lower = command.to_ascii_lowercase();
    // Running the hook by hand forges its input (a prompt answer).
    if lower.contains("approvals-hook") || lower.contains("approvals-pre-push") {
        return refuse("the command runs the approval hook itself".into());
    }
    // Review round 3 F1: the files a command uses are the words the shell
    // passes, after brace, tilde, variable and glob expansion. A part the
    // hook cannot know counts only when the known rest can fall inside a
    // protected path; code the hook cannot read (`eval "$X"`, a command that
    // does not parse as bash) counts only when its text names one. A script
    // file the session runs reads what it wants (the ADR-041 residual), so
    // refusing such code would add little.
    let a = match shell::analyze_in(command, cwd) {
        Ok(a) => a,
        Err(e) => {
            return mentions_protected(&lower, p).and_then(|m| {
                refuse(format!(
                    "the hook cannot read this command as shell ({e}) and it names {m}. Write it in plain bash syntax"
                ))
            })
        }
    };
    if let Some(o) = a.opaque.first() {
        if let Some(m) = mentions_protected(&lower, p) {
            return refuse(cannot_analyse(&format!("{o}, in a command that names {m}")));
        }
    }
    for c in &a.commands {
        let argv = shell::unwrap_command(&c.argv);
        let off = c.argv.len() - argv.len();
        let prog = argv.first().and_then(Arg::lit).map(shell::program_name).unwrap_or_default();
        let words: Vec<&str> = argv.iter().filter_map(Arg::lit).collect();
        if prog == "nucleus" && words.contains(&"approvals") && words.iter().any(|w| *w == "hook" || *w == "pre-push") {
            return refuse("the command runs the approval hook itself".into());
        }
        // Review H1: enrolling or removing a passkey is the operator's, in
        // his terminal; also when a session wraps it (`tmux new-session
        // '…'`, `sh -c '…'`). The TOTP code these commands ask for is the
        // real check; this refusal only keeps sessions from trying.
        let passkey_cmd = |w: &str| w.contains("passkey-enroll") || w.contains("passkey-remove");
        if (prog == "nucleus" && words.contains(&"approvals") && words.iter().any(|w| passkey_cmd(w)))
            || words.iter().any(|w| w.contains("approvals") && passkey_cmd(w))
        {
            return refuse("the command enrolls or removes a passkey, which only the operator does in his terminal".into());
        }
        if prog == "git" && words.iter().any(|w| w.to_ascii_lowercase().contains("hookspath")) {
            return refuse("the command changes git's hooks folder, where the pre-push approval check runs".into());
        }
        if prog == "tmux"
            && words.iter().any(|w| matches!(*w, "send-keys" | "send" | "paste-buffer" | "pasteb" | "set-buffer" | "setb" | "load-buffer" | "loadb"))
            && words.iter().any(|w| {
                let l = w.to_ascii_lowercase();
                l.contains("allow") || l.contains("approve") || l.contains("deny")
            })
        {
            return refuse("the command types an approval answer into a session".into());
        }
        // Review DA-1: a recursive search, listing or copy whose start is an
        // ancestor of a secret folder (or, given no folder, the working
        // folder) is refused.
        if recursive_reader(&prog, &words) {
            if recursive_reader_follows_links(&prog, &words) {
                return refuse("Recursive reads must leave symbolic links unresolved.".into());
            }
            let starts: Vec<PathBuf> = words
                .iter()
                .skip(1)
                .filter(|w| !w.starts_with('-'))
                .map(|w| {
                    let w = expand_tilde(w);
                    if Path::new(&w).is_absolute() {
                        PathBuf::from(w)
                    } else {
                        cwd.join(w)
                    }
                })
                .collect();
            let starts = if starts.iter().any(|s| s.exists()) { starts } else { vec![cwd.to_path_buf()] };
            if let Some(why) = starts.iter().find_map(|s| p.recursive_read_hit(s)) {
                return refuse(why);
            }
        }
        let read_only = protected_shell_read(&prog, words.get(1..).unwrap_or_default());
        let no_open = !argv.is_empty() && argv[0].lit().is_some() && NO_OPEN.contains(&prog.as_str());
        let check = |w: &expand::Word, write: bool| -> Option<String> {
            match expand::reach(w, &c.cwds, cwd, p, write) {
                expand::Reach::No => None,
                expand::Reach::Hit(why) => refuse(why),
                expand::Reach::Unknown(why) => refuse(cannot_analyse(&why)),
            }
        };
        for (i, alts) in c.words.iter().enumerate() {
            // The program names (wrapper and command) are not data files.
            if i == 0 || i == off || (i > off && no_open) {
                continue;
            }
            if c.find_roots.is_some() && c.argv.get(i).is_some_and(|x| x.raw().contains("{}")) {
                let roots = c.find_roots.as_deref().unwrap_or_default();
                for write in [false, true] {
                    if write && read_only {
                        continue;
                    }
                    match expand::reach_under(roots, &c.cwds, cwd, p, write) {
                        expand::Reach::No => {}
                        expand::Reach::Hit(why) => return refuse(why),
                        expand::Reach::Unknown(why) => return refuse(cannot_analyse(&why)),
                    }
                }
                continue;
            }
            for w in alts {
                for part in path_parts(w) {
                    if let Some(r) = check(&part, false) {
                        return Some(r);
                    }
                    if !read_only {
                        if let Some(r) = check(&part, true) {
                            return Some(r);
                        }
                    }
                }
            }
        }
        for w in c.reads.iter().flatten() {
            if let Some(r) = check(w, false) {
                return Some(r);
            }
        }
        for w in c.write_words.iter().flatten() {
            if let Some(r) = check(w, true) {
                return Some(r);
            }
        }
    }
    // A name of a protected file anywhere in a command that is not a plain
    // read (a path built from pieces is the sandbox's case).
    let only_reads = a.commands.iter().all(|c| {
        let argv = shell::unwrap_command(&c.argv);
        let words: Vec<_> = argv.iter().filter_map(Arg::lit).collect();
        words.split_first().is_some_and(|(program, args)| protected_shell_read(&shell::program_name(program), args))
    });
    if !only_reads || READ_BY_NAME.iter().any(|n| lower.contains(n)) {
        if let Some(n) = p.names.iter().find(|n| lower.contains(*n)) {
            return refuse(format!("the command names {n}, a file the approvals depend on"));
        }
    }
    None
}

/// The secrets (no-read files) a read-only command may not name anywhere,
/// also outside their configured place: a copy is as secret as the file.
const READ_BY_NAME: &[&str] = &["approvals-key", "operator-totp", "operator-passkeys", "approvals-settings"];

/// Programs that never open the files their operands name: their operands
/// are not checked (their redirections are).
const NO_OPEN: &[&str] = &[
    "echo", "printf", "true", "false", ":", "test", "[", "basename", "dirname", "expr", "sleep", "seq", "export", "local",
    "declare", "typeset", "readonly", "unset", "set", "shift", "exit", "return", "kill", "wait", "type", "which", "hash",
    "let", "read", "cd", "pushd", "popd", "ls", "stat", "du", "realpath", "readlink",
];

/// The refusal text for a command whose files the hook cannot tell.
fn cannot_analyse(why: &str) -> String {
    format!(
        "the hook cannot tell which files this command uses ({why}), and they could be files the approvals depend on. \
         Write each file name out in the command (no variable, command substitution or command output in a path, no \
         code the hook cannot read)"
    )
}

/// A protected path or file name in the command text (lowercase), for
/// code the hook cannot read: the protected file names, and each protected
/// path as written from the home folder (`.config/nucleus/…`, also its
/// folder) or, in the workspace, by its own name.
fn mentions_protected(lower: &str, p: &Protected) -> Option<String> {
    if let Some(n) = p.names.iter().find(|n| lower.contains(*n)) {
        return Some((*n).to_string());
    }
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty()).map(PathBuf::from);
    let bounded = |needle: &str| {
        lower.match_indices(needle).any(|(i, _)| {
            let after = lower[i + needle.len()..].chars().next();
            !after.is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
        })
    };
    for e in p.no_read.iter().chain(p.no_write.iter()) {
        let mut needles: Vec<String> = Vec::new();
        if let Some(rel) = home.as_ref().and_then(|h| e.strip_prefix(h).ok()) {
            needles.push(rel.to_string_lossy().to_ascii_lowercase());
            if let Some(dir) = rel.parent().filter(|d| d.components().count() >= 2) {
                needles.push(dir.to_string_lossy().to_ascii_lowercase());
            }
        } else if let Some(name) = e.file_name() {
            needles.push(name.to_string_lossy().to_ascii_lowercase());
        }
        if let Some(n) = needles.iter().find(|n| !n.is_empty() && bounded(n)) {
            return Some(n.clone());
        }
    }
    None
}

/// The parts of one argument that can be a path: the word; after `=` the
/// value (`--file=PATH`, `if=PATH`, with `~` there too); after a leading
/// `@` the rest (`curl -d @PATH`); an option's attached value (`-oPATH`)
/// when it is not plain text.
fn path_parts(w: &expand::Word) -> Vec<expand::Word> {
    use expand::Tok;
    let mut w = w.as_slice();
    if matches!(w.first(), Some(Tok::Ch('@', _))) {
        w = &w[1..];
    }
    if w.is_empty() {
        return Vec::new();
    }
    let eq = w.iter().position(|t| matches!(t, Tok::Ch('=', _)));
    let value: Option<&[Tok]> = eq.map(|i| &w[i + 1..]).filter(|v| !v.is_empty());
    let mut out: Vec<expand::Word> = Vec::new();
    let push_value = |v: &[Tok], out: &mut Vec<expand::Word>| {
        out.push(v.to_vec());
        if matches!(v.first(), Some(Tok::Ch('~', _))) {
            if let Ok(h) = std::env::var("HOME") {
                let mut x: expand::Word = h.chars().map(|c| Tok::Ch(c, false)).collect();
                x.extend(v[1..].iter().cloned());
                out.push(x);
            }
        }
    };
    let plain = !w.iter().any(|t| matches!(t, Tok::Any | Tok::Wild | Tok::Ch('*' | '?' | '[', true)));
    if matches!(w.first(), Some(Tok::Ch('-', _))) {
        match value {
            Some(v) => push_value(v, &mut out),
            None if !plain && w.len() > 2 => out.push(w[2..].to_vec()),
            None => {}
        }
        return out;
    }
    match value {
        Some(v) => push_value(v, &mut out),
        None => out.push(w.to_vec()),
    }
    out
}

fn hook_scope_for(cfg: &ApprovalsConfig, ctx: &CallerContext) -> crate::config::ApprovalHookScope {
    if ctx.operator && !ctx.terminal {
        cfg.hook_scope
    } else {
        Default::default()
    }
}

/// The PreToolUse hook for one call that [`resolve::candidate`] accepted.
pub async fn pre_tool_use(workspace_root: &Path, hs: &HookSettings, input: &HookInput, ctx: &CallerContext) -> Reply {
    let tool = input.tool_name.as_deref().unwrap_or("");
    let null = serde_json::Value::Null;
    let tool_input = input.tool_input.as_ref().unwrap_or(&null);
    let cwd = PathBuf::from(input.cwd.clone().unwrap_or_else(|| ".".into()));
    let transcript = input.transcript_path.as_deref().map(PathBuf::from);
    let mut cfg = hs.cfg.clone();
    cfg.hook_scope = hook_scope_for(&cfg, ctx);
    let env = resolve::Env { cfg: &cfg, cwd: &cwd, transcript: transcript.as_deref(), operator_emails: hs.operator_emails.clone() };
    let resolved = match resolve::resolve(tool, tool_input, &env) {
        Resolution::NotInScope => return Reply::Pass,
        Resolution::Unresolvable { kind, reason } => {
            return Reply::Deny(format!(
                "This action ({}) needs the operator's approval (ADR-040), and the approval hook cannot resolve it: \
                 {reason} The action was not run and no request was recorded.",
                kind.as_str()
            ))
        }
        Resolution::Action(r) => r,
    };
    // Pinned files: copied first, so the run reads exactly the bytes that
    // were hashed (review M3).
    let copies = match pin_copies(&hs.copies_dir, &resolved.pins) {
        Ok(c) => c,
        Err(e) => {
            return Reply::Deny(format!(
                "This action ({}) needs the operator's approval (ADR-040), and the approval hook could not take a private \
                 copy of the files it reads ({e:#}). The action was not run.",
                resolved.kind.as_str()
            ))
        }
    };
    let identity = ActionIdentity {
        kind: resolved.kind,
        tool: tool.to_string(),
        input: tool_input.clone(),
        destinations: resolved.destinations.clone(),
        payload: resolved.payload.clone(),
        cwd: cwd.to_string_lossy().to_string(),
        session_id: input.session_id.clone().unwrap_or_default(),
        agent: ctx.agent.clone(),
        site: resolved.site.clone(),
        fields_hash: resolved.fields_hash.clone(),
        notes: resolved.notes.clone(),
        automation: ctx.automation.clone(),
    };
    let reply = match decide_attempt(workspace_root, hs, &identity, ctx).await {
        Ok(Reply::Pass) if !copies.pairs.is_empty() => match &resolved.rewrite {
            Some(rw) => {
                let mut updated = tool_input.clone();
                updated["command"] = serde_json::Value::String(rw.render(&copies.pairs));
                return Reply::Allow {
                    updated_input: updated,
                    reason: "approved by the operator (ADR-040); runs on private copies of the approved files".into(),
                };
            }
            None => Reply::Deny("The approved action reads files the hook cannot pin; the action was not run.".into()),
        },
        Ok(reply) => reply,
        Err(e) => Reply::Deny(format!(
            "This action ({}) needs the operator's approval (ADR-040), and the approval check failed: {e:#}. The action \
             was not run.",
            identity.kind.as_str()
        )),
    };
    copies.discard();
    reply
}

/// Private copies of pinned files.
struct Copies {
    dir: Option<PathBuf>,
    /// (original path, copy path).
    pairs: Vec<(PathBuf, PathBuf)>,
}

impl Copies {
    fn discard(&self) {
        if let Some(d) = &self.dir {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

/// Copy every pinned file into a new private folder and check that each copy
/// has the hash the action was resolved with.
fn pin_copies(root: &Path, pins: &[resolve::Pin]) -> Result<Copies> {
    if pins.is_empty() {
        return Ok(Copies { dir: None, pairs: Vec::new() });
    }
    std::fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))?;
    }
    // Copies of approved runs are kept a day, then removed.
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() > 86_400);
            if old {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    let dir = root.join(super::random_hex(12)?);
    std::fs::create_dir(&dir)?;
    let mut copies = Copies { dir: Some(dir.clone()), pairs: Vec::new() };
    for (i, pin) in pins.iter().enumerate() {
        let name = pin.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
        let target = dir.join(format!("{i}-{name}"));
        let bytes = std::fs::read(&pin.path).with_context(|| format!("reading {}", pin.path.display()))?;
        if PayloadPart::of("", &bytes).sha256 != pin.sha256 {
            copies.discard();
            anyhow::bail!("{} changed while the hook read it; run the action again", pin.path.display());
        }
        std::fs::write(&target, &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o400))?;
        }
        copies.pairs.push((pin.path.clone(), target));
    }
    Ok(copies)
}

async fn decide_attempt(workspace_root: &Path, hs: &HookSettings, identity: &ActionIdentity, ctx: &CallerContext) -> Result<Reply> {
    if let Delivery::Task(_) = ctx.delivery {
        // A node's worker: the control plane records and decides it; its
        // answer carries the code-written text the session reads.
        // The daemon resolves the call again itself; the hook sends only the
        // call and the hash of its own resolution, so the files the hook
        // pinned are the ones the operator approves.
        let ask = super::remote::NodeAsk::Tool {
            tool: identity.tool.clone(),
            input: identity.input.clone(),
            cwd: identity.cwd.clone(),
            resolution: super::remote::resolution_hash(identity),
        };
        return Ok(match super::remote::ask_daemon(workspace_root, &ask, super::remote::HOOK_WAIT).await {
            Ok(a) if a.outcome == "granted" => Reply::Pass,
            Ok(a) if a.message.trim().is_empty() => Reply::Deny("The control plane refused this action (ADR-040); it was not run.".into()),
            Ok(a) => Reply::Deny(a.message),
            Err(e) => Reply::Deny(super::remote::unreachable_text(&e)),
        });
    }
    let outcome = submit_local(workspace_root, &hs.cfg, hs.public_url.as_deref(), identity, None, None, ctx).await?;
    Ok(match outcome {
        Outcome::Granted { .. } => Reply::Pass,
        Outcome::Refused { reason, .. } => Reply::Deny(reason),
        Outcome::Pending { request, .. } => Reply::Deny(pending_text(&hs.cfg, identity, request, ctx.route)),
    })
}

/// The refusal text of a waiting request.
pub fn pending_text(cfg: &ApprovalsConfig, identity: &ActionIdentity, n: i64, route: Route) -> String {
    let wait = super::waiting_line(n);
    match route {
        Route::Chat => {
            let mut details = String::new();
            if !identity.destinations.is_empty() {
                details.push_str(&format!("\nDestinations: {}", identity.destinations.join(", ")));
            }
            for p in &identity.payload {
                details.push_str(&format!("\nPayload: {} (sha256 {})", p.label, &p.sha256[..p.sha256.len().min(12)]));
            }
            format!(
                "Approval needed (ADR-040): request #{n}, {what}.{details}\nThe operator answers in this chat with \
                 \"allow #{n}\" or \"deny #{n}\"; without an answer here it also goes to WhatsApp after {m} minutes. \
                 End your turn now with exactly: {wait}\nDo not retry the action and do not work around it. After the \
                 operator allows it, run exactly the same action again, unchanged; any change makes it a new request.",
                what = identity.what(),
                m = cfg.chat_whatsapp_after_minutes,
            )
        }
        Route::Background => format!(
            "Approval needed (ADR-040): request #{n}, {what}. The operator was asked on WhatsApp and on the dashboard; \
             the request expires after {m} minutes without an answer. End your turn now with exactly: {wait}\nDo not \
             retry the action and do not work around it. Nucleus types the operator's answer into this session; after \
             an approval, run exactly the same action again, unchanged; any change makes it a new request.",
            what = identity.what(),
            m = cfg.background_expiry_minutes,
        ),
    }
}

/// An operator answer typed in an interactive session's chat.
pub fn parse_chat_answer(text: &str) -> Option<(bool, i64)> {
    let t = text.trim().trim_end_matches(['.', '!']).trim();
    let mut parts = t.split_whitespace();
    let verb = parts.next()?.to_ascii_lowercase();
    let num = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let allow = match verb.as_str() {
        "allow" | "approve" => true,
        "deny" => false,
        _ => return None,
    };
    let n: i64 = num.strip_prefix('#').unwrap_or(num).parse().ok()?;
    (n > 0).then_some((allow, n))
}

/// The UserPromptSubmit hook: only for the operator's interactive sessions.
/// Claude Code runs it with the prompt the operator submitted; this input,
/// not the transcript, is what an answer is read from (review H1). An
/// `allow #N` or `deny #N` decides request N of this session's chat; any
/// other prompt ends the session's pending requests.
pub async fn user_prompt_submit(workspace_root: &Path, cfg: &ApprovalsConfig, input: &HookInput, ctx: &CallerContext) -> Result<Reply> {
    if !cfg.enabled || !ctx.operator {
        return Ok(Reply::Pass);
    }
    let Some(session) = input.session_id.as_deref().filter(|s| !s.is_empty()) else { return Ok(Reply::Pass) };
    if !workspace_root.join(super::APPROVALS_DB_PATH).exists() {
        return Ok(Reply::Pass);
    }
    let prompt = input.prompt.clone().unwrap_or_default();
    let trimmed = prompt.trim_start();
    if trimmed.starts_with("[agent-msg") || trimmed.starts_with(route::TYPED_PREFIX) {
        return Ok(Reply::Pass);
    }
    let pool = store::open(workspace_root).await?;
    let reply = match parse_chat_answer(&prompt) {
        Some((allow, n)) => {
            // The process tree names the session this hook runs for; an
            // input naming another session decides nothing.
            if ctx.tree_session.as_deref().is_some_and(|t| t != session) {
                pool.close().await;
                return Ok(Reply::Context(format!("This answer was not applied: it does not come from the session of request #{n}.")));
            }
            let ended = store::end_chat_requests(&pool, session, Some(n)).await?;
            let ep = epoch::current(workspace_root)?;
            let cause = format!("chat-prompt:{session}:{n}:{}", super::random_hex(6)?);
            let d = store::Decision { allow, expected_hash: None, via: "chat", cause: &cause, notify: false, chat_session: Some(session) };
            let result = store::decide(&pool, &ep.token, cfg, n, &d).await?;
            if result.is_ok() {
                let _ = store::mark_chat_answer(&pool, session, n).await;
            }
            let mut note = match (&result, allow) {
                (Ok(_), true) => format!(
                    "The operator answered allow #{n}. Run exactly the same action again now, unchanged; it is allowed once \
                     within {} minutes.",
                    cfg.grant_minutes
                ),
                (Ok(_), false) => format!("The operator denied request #{n}. Do not run that action; stop or choose another path."),
                (Err(e), _) => format!("Request #{n} was not decided: {e}."),
            };
            if !ended.is_empty() {
                note.push_str(&format!(" {}", ended_note(&ended)));
            }
            Reply::Context(note)
        }
        None => {
            let ended = store::end_chat_requests(&pool, session, None).await?;
            if ended.is_empty() {
                Reply::Pass
            } else {
                Reply::Context(ended_note(&ended))
            }
        }
    };
    pool.close().await;
    Ok(reply)
}

fn ended_note(ended: &[i64]) -> String {
    let list: Vec<String> = ended.iter().map(|n| format!("#{n}")).collect();
    format!(
        "Approval request(s) {} ended because the operator sent a new message. If the action is still needed, run it \
         again to create a new request.",
        list.join(", ")
    )
}

#[cfg(test)]
mod tests;
