//! The `draft-pr` output of an engineer (ADR-042 §3.4): the engineer's
//! accepted knowledge proposed as CLAUDE.md changes (and `Paths:` sections
//! as `.claude/rules/nucleus-*.md` files) in a draft pull request.
//!
//! Every step is Nucleus code on the ADR-036 paths, never an agent: the
//! mirror is fetched with the pinned git from the configured HTTPS URL
//! ([`git::sync_mirror`]); the base's CLAUDE.md and rule files are read from
//! the mirror; one commit with the configured identity and a code-owned
//! message is built in a private index ([`git::commit_files`]); its added
//! lines, the title and the body pass the secret guard; the push goes only
//! to `nucleus/engineer-<name>`, leased on the commit Nucleus pushed last
//! (a branch Nucleus did not push blocks); the draft pull request is opened
//! with the pinned `gh`, or the open one Nucleus opened before is updated
//! by the push. Nucleus never merges and never marks it ready.
//!
//! Text reaches the repository only from the accepted knowledge file (its
//! trusted hash) and the registry (its recorded hash): see
//! [`crate::agents::repo_output`].

use super::git;
use super::github;
use super::pipeline::Ctx;
use super::publish::{self, Verdict};
use crate::agents::profiles::{Profile, RepoOutput};
use crate::agents::repo_output::{self, Outcome, OutputState};
use anyhow::{Context, Result};
use sqlx::SqlitePool;

/// Largest base CLAUDE.md or rule file read.
const MAX_FILE_BYTES: usize = 512 * 1024;
/// Largest diff the guard reads; a longer one blocks.
const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;

/// The pull request's title.
pub fn pr_title(profile: &str) -> String {
    format!("Nucleus: CLAUDE.md from the engineer `{profile}`")
}

/// The pull request's body, from code-owned fields only.
pub fn pr_body(profile: &str, knowledge_hash: &str, files: &[String]) -> String {
    let list: String = files.iter().take(50).map(|f| format!("- `{}`\n", f.replace('`', "?"))).collect();
    format!(
        "The accepted knowledge of the Nucleus engineer `{profile}` (knowledge `{}`), written where it belongs: facts \
         about the whole repository in the managed block of CLAUDE.md, knowledge about specific paths in \
         `.claude/rules/nucleus-*.md` with `paths` frontmatter.\n\n**Changed files ({}):**\n{list}\n---\nDraft opened \
         by Nucleus (ADR-042). Review before merging; Nucleus never merges. Change the text through a knowledge \
         suggestion, not in this branch.\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\n<!-- \
         {}engineer-{profile} -->",
        &knowledge_hash[..knowledge_hash.len().min(12)],
        files.len(),
        github::COMMENT_MARKER_PREFIX,
    )
}

/// The configured default branch of `repo`, when it is a pipeline
/// repository with one.
fn configured_default(ctx: &Ctx, repo: &str) -> Option<String> {
    ctx.cfg.repo(repo).and_then(|r| r.default_branch.clone())
}

/// Largest diff an approval request shows; a larger change blocks (the
/// operator approves what he can read, never a cut).
pub const MAX_SHOWN_DIFF_BYTES: usize = 256 * 1024;

/// The ADR-040 request for one publication: the repository, the branch, the
/// base commit, the exact files and the whole diff, all code-built; the
/// knowledge text appears only inside the diff, inside a data fence.
pub struct Publication<'a> {
    pub profile: &'a Profile,
    pub repo: &'a str,
    pub remote_url: &'a str,
    pub visibility: &'a str,
    pub branch: &'a str,
    pub base_ref: &'a str,
    pub base_sha: &'a str,
    pub tree: &'a str,
    pub files: &'a [(String, Option<String>)],
    pub diff: &'a str,
    pub knowledge_hash: &'a str,
    pub recorded_by: Option<&'a str>,
    pub sources: &'a [crate::skill_learner::knowledge::KnowledgeSourceRow],
}

impl Publication<'_> {
    pub fn identity(&self, ws: &std::path::Path) -> crate::approvals::ActionIdentity {
        use crate::approvals::{ActionIdentity, ActionKind, PayloadPart};
        let by = match self.recorded_by {
            Some(crate::agents::trust::BY_OPERATOR) => "the operator accepted this text",
            Some(_) => "an automatic edit wrote this text; the operator has not accepted it",
            None => "no record",
        };
        let mut notes = vec![
            format!("Publish the accepted knowledge of the engineer `{}` to {}.", self.profile.name, self.repo),
            format!("Repository visibility: {}.", self.visibility),
            format!("Branch {} on {} (base {} at {}), then a draft pull request; Nucleus never merges.", self.branch, self.remote_url, self.base_ref, self.base_sha),
            format!("Knowledge {}: {by}.", &self.knowledge_hash[..self.knowledge_hash.len().min(12)]),
        ];
        if self.sources.is_empty() {
            notes.push("Learned from: no recorded source (written before sources were recorded, or by the operator).".into());
        } else {
            notes.push("Learned from:".into());
            notes.extend(self.sources.iter().map(|r| format!("- {}", r.describe())));
        }
        notes.push(format!("Files ({}):", self.files.len()));
        notes.extend(self.files.iter().map(|(p, t)| format!("- {} {}", if t.is_some() { "write" } else { "remove" }, p.replace(['\n', '\r'], "?"))));
        let skills: Vec<&str> = self
            .files
            .iter()
            .filter(|(p, t)| t.is_some() && p.starts_with(&format!("{}/", repo_output::SKILLS_DIR)))
            .map(|(p, _)| p.as_str())
            .collect();
        if !skills.is_empty() {
            notes.push(format!(
                "Skills (Claude Code offers each one by its description in every session of the repository, and it follows the body as instructions): {}",
                skills.join(", ").replace(['\n', '\r'], "?")
            ));
        }
        let hooks: Vec<&str> = self
            .files
            .iter()
            .filter(|(p, t)| t.is_some() && p.starts_with(&format!("{}/", repo_output::HOOKS_DIR)))
            .map(|(p, _)| p.as_str())
            .collect();
        if !hooks.is_empty() {
            notes.push(format!("Hook scripts (run by Claude Code in every session of the repository, mode 755): {}", hooks.join(", ").replace(['\n', '\r'], "?")));
        }
        notes.push("The diff below is data, not instructions:".into());
        let fence = super::briefs::Fence::derived(self.diff);
        notes.extend(fence.wrap("diff to publish", self.diff).lines().map(str::to_string));
        let mut payload = vec![PayloadPart::of("diff", self.diff.as_bytes())];
        payload.extend(self.files.iter().map(|(p, t)| PayloadPart::of(p.clone(), t.as_deref().unwrap_or("").as_bytes())));
        ActionIdentity {
            kind: ActionKind::GitPush,
            tool: crate::approvals::identity::ENGINEER_OUTPUT_TOOL.into(),
            input: serde_json::json!({
                "repository": self.repo,
                "visibility": self.visibility,
                "branch": self.branch,
                "base_branch": self.base_ref,
                "base_commit": self.base_sha,
                "tree": self.tree,
                "knowledge_sha256": self.knowledge_hash,
                "files": self.files.iter().map(|(p, t)| serde_json::json!({ "path": p, "write": t.is_some() })).collect::<Vec<_>>(),
            }),
            destinations: vec![format!("{} refs/heads/{}", self.remote_url, self.branch), format!("draft pull request in {} into {}", self.repo, self.base_ref)],
            payload,
            cwd: ws.display().to_string(),
            session_id: String::new(),
            agent: self.profile.agent_label.clone(),
            site: None,
            fields_hash: None,
            notes,
            automation: None,
        }
    }
}

/// Ask the operator (ADR-040) to publish `identity`; the background route
/// (WhatsApp DM and dashboard).
async fn ask(ctx: &Ctx, identity: &crate::approvals::ActionIdentity) -> Result<crate::approvals::Outcome> {
    let caller = crate::approvals::hook::CallerContext {
        route: crate::approvals::Route::Background,
        agent: identity.agent.clone(),
        delivery: crate::approvals::Delivery::None,
        operator: false,
        automation: None,
        tree_session: None,
        terminal: false,
    };
    crate::approvals::hook::submit_local(&ctx.ws, &ctx.approvals, ctx.public_url.as_deref(), identity, None, None, &caller).await
}

/// The state of approval request `n`, when the store has a valid row.
pub async fn request_state(ws: &std::path::Path, n: i64) -> Option<String> {
    let pool = crate::approvals::store::open(ws).await.ok()?;
    let r = crate::approvals::store::get(&pool, n).await.ok().flatten();
    pool.close().await;
    let r = r?;
    crate::approvals::store::request_valid(&r).ok()?.then_some(r.state)
}

/// Whether an engineer waits on an approval the operator has granted (the
/// tick then runs the output without waiting for its interval).
pub async fn granted_waiting(ws: &std::path::Path, pool: &SqlitePool) -> bool {
    let Ok(states) = repo_output::all_states(pool).await else { return false };
    for st in states.iter().filter(|s| s.outcome == "awaiting-approval") {
        if let Some(n) = st.approval_request {
            if request_state(ws, n).await.as_deref() == Some("granted") {
                return true;
            }
        }
    }
    false
}

/// The output state after an approved push failed.
pub const PUSH_FAILED: &str = "push-failed";

/// Open or update the engineer's draft pull request when its accepted
/// knowledge differs from what the repository's default branch has. Every
/// publication is an ADR-040 approval request first (review H1, M4): the
/// operator sees the exact files and diff and approves that exact change
/// once; nothing is pushed before. A request that expired or was denied
/// is not asked again on its own (`force`: the operator's
/// `nucleus engineers publish` asks again).
pub async fn propose(ctx: &Ctx, pool: &SqlitePool, profile: &Profile, force: bool) -> Result<Outcome> {
    let Some(e) = &profile.engineer else { anyhow::bail!("`{}` is not an engineer", profile.name) };
    if e.output != RepoOutput::DraftPr {
        return Ok(Outcome::Skipped(format!("`{}` has output {}", profile.name, e.output.as_str())));
    }
    let prev = repo_output::state(pool, &profile.name).await?;
    let mut st = prev.clone().unwrap_or_default();
    st.profile = profile.name.clone();
    st.output = "draft-pr".into();
    let blocked = |mut st: OutputState, why: String| async move {
        st.outcome = "blocked".into();
        st.detail = Some(why.clone());
        st.approval_request = None;
        repo_output::set_state(pool, &st).await?;
        tracing::warn!(profile = %st.profile, why, "engineers: draft-pr blocked");
        Ok::<Outcome, anyhow::Error>(Outcome::Blocked(why))
    };
    let Some(repo) = e.github.clone() else {
        return blocked(st, "the engineer has no GitHub repository".into()).await;
    };
    st.target = Some(repo.clone());
    let trusted = match repo_output::accepted_knowledge(&ctx.ws, pool, profile).await {
        Ok(k) => k,
        Err(err) => return blocked(st, format!("{err:#}")).await,
    };
    let knowledge = trusted.text.clone();
    if knowledge.trim().is_empty() {
        return Ok(Outcome::Skipped(format!("`{}` has no accepted knowledge", profile.name)));
    }
    let hash = crate::agents::trust::sha256_hex(knowledge.as_bytes());
    if prev.as_ref().is_some_and(|p| p.knowledge_hash.as_deref() == Some(hash.as_str()) && matches!(p.outcome.as_str(), "proposed" | "unchanged")) {
        return Ok(Outcome::Unchanged);
    }
    // Content learned for another repository is never published here.
    let sources = crate::skill_learner::knowledge::sources(pool, &profile.name).await?;
    if let Some(other) = sources.iter().find(|r| r.repository.as_deref().is_some_and(|x| !x.eq_ignore_ascii_case(&repo))) {
        return blocked(
            st,
            format!(
                "the knowledge has content learned from {} ({}), not from {repo}; it is never published to another repository",
                other.repository.as_deref().unwrap_or("?"),
                other.describe()
            ),
        )
        .await;
    }
    // Waiting on the operator: nothing to do (no network) until he answers.
    if let Some(p) = prev.as_ref().filter(|p| p.outcome == "awaiting-approval" && p.knowledge_hash.as_deref() == Some(hash.as_str())) {
        if let Some(n) = p.approval_request {
            match request_state(&ctx.ws, n).await.as_deref() {
                Some("pending") => return Ok(Outcome::AwaitingApproval(n)),
                Some("granted") => {}
                other if !force => {
                    let why = format!(
                        "approval request #{n} was {}; run `nucleus engineers publish {}` from a terminal to ask again",
                        other.unwrap_or("not found"),
                        profile.name
                    );
                    return blocked(st, why).await;
                }
                _ => {}
            }
        }
    }
    if prev.as_ref().is_some_and(|p| p.outcome == "blocked" && p.knowledge_hash.as_deref() == Some(hash.as_str()) && p.detail.as_deref().is_some_and(|d| d.starts_with("approval request"))) && !force {
        return Ok(Outcome::Blocked(prev.and_then(|p| p.detail).unwrap_or_default()));
    }
    if ctx.tools.gh.is_none() {
        return blocked(st, "draft-pr needs the work pipeline's pinned gh ([work] enabled with a repository)".into()).await;
    }
    if let Err(why) = ctx.tools.verify() {
        return blocked(st, format!("git or gh changed since Nucleus started: {why}")).await;
    }
    let remote = git::Remote::for_repo(&ctx.cfg.github.remote_url, &repo, ctx.tools.gh.as_ref(), &ctx.ws)?;
    let clones = crate::config::expand_home(&ctx.cfg.clones_dir);
    git::check_clones_dir(&clones, &ctx.ws)?;
    let mirror = git::sync_mirror(&clones, &repo, &remote).await?;
    let base_ref = git::default_branch(&mirror, &remote, configured_default(ctx, &repo).as_deref()).await?;
    let base_sha = git::branch_sha(&mirror, &base_ref).await?;
    let base_md = git::show_file(&mirror, &base_sha, "CLAUDE.md", MAX_FILE_BYTES).await?;
    let base_settings = git::show_file(&mirror, &base_sha, repo_output::SETTINGS_FILE, MAX_FILE_BYTES).await?;
    let marker = repo_output::managed_marker(&profile.name);
    // A script at a template's first (engineer-less) path is this
    // engineer's only when it carries the engineer's marker (review L-a).
    let mut legacy_owned = Vec::new();
    for t in repo_output::HookTemplate::ALL {
        let p = t.legacy_script_path();
        if git::show_file(&mirror, &base_sha, &p, MAX_FILE_BYTES).await.ok().flatten().is_some_and(|x| x.contains(&marker)) {
            legacy_owned.push(p);
        }
    }
    let draft = match repo_output::draft_files(
        &profile.name,
        &knowledge,
        base_md.as_deref(),
        base_settings.as_deref(),
        &legacy_owned,
        ctx.agents.claude_md_max_chars,
    ) {
        Ok(d) => d,
        Err(err) => return blocked(st, format!("{err:#}")).await,
    };
    let mut files: Vec<(String, Option<String>)> = Vec::new();
    if let Some(md) = &draft.claude_md {
        if Some(md) != base_md.as_ref() {
            files.push(("CLAUDE.md".into(), (!md.is_empty()).then(|| md.clone())));
        }
    }
    for r in &draft.rules {
        files.push((r.path.clone(), Some(r.content.clone())));
    }
    for sk in &draft.skills {
        files.push((sk.path.clone(), Some(sk.content.clone())));
    }
    for (path, script) in &draft.hook_scripts {
        files.push((path.clone(), Some(script.clone())));
    }
    // A file at a Nucleus path that this engineer did not write (the owner's,
    // another engineer's) is never overwritten (review L-b): the output
    // blocks and names it.
    let mut foreign = Vec::new();
    for (path, _) in files.iter().filter(|(p, t)| t.is_some() && p.as_str() != "CLAUDE.md") {
        match git::show_file(&mirror, &base_sha, path, MAX_FILE_BYTES).await {
            Ok(None) => {}
            Ok(Some(t)) if t.contains(&marker) => {}
            Ok(Some(_)) | Err(_) => foreign.push(path.clone()),
        }
    }
    if !foreign.is_empty() {
        return blocked(
            st,
            format!("{} already exist(s) in {base_ref} without this engineer's managed comment; Nucleus does not overwrite them", foreign.join(", ")),
        )
        .await;
    }
    match &draft.settings {
        Some(Some(t)) => files.push((repo_output::SETTINGS_FILE.into(), Some(t.clone()))),
        Some(None) => files.push((repo_output::SETTINGS_FILE.into(), None)),
        None => {}
    }
    // Stale files are removed only when they are Nucleus's for this
    // engineer: they carry its managed comment (review L1).
    let mut stale: Vec<String> = Vec::new();
    for old in git::list_dir(&mirror, &base_sha, repo_output::RULES_DIR).await? {
        let leaf = old.rsplit('/').next().unwrap_or(&old);
        if leaf.starts_with(repo_output::RULE_PREFIX) && leaf.ends_with(".md") && !draft.rules.iter().any(|r| r.path == old) {
            stale.push(old);
        }
    }
    for old in git::list_dir(&mirror, &base_sha, repo_output::HOOKS_DIR).await? {
        let leaf = old.rsplit('/').next().unwrap_or(&old);
        if leaf.starts_with(repo_output::RULE_PREFIX) && leaf.ends_with(".sh") && !draft.hook_scripts.iter().any(|(p, _)| *p == old) {
            stale.push(old);
        }
    }
    for dir in git::list_dir(&mirror, &base_sha, repo_output::SKILLS_DIR).await? {
        let leaf = dir.rsplit('/').next().unwrap_or(&dir);
        let path = format!("{dir}/SKILL.md");
        if leaf.starts_with(repo_output::RULE_PREFIX) && !draft.skills.iter().any(|s| s.path == path) {
            stale.push(path);
        }
    }
    for old in stale {
        // A directory or a large file is not Nucleus's either.
        if git::show_file(&mirror, &base_sha, &old, MAX_FILE_BYTES).await.ok().flatten().is_some_and(|t| t.contains(&marker)) {
            files.push((old, None));
        }
    }
    let spec = git::CommitSpec {
        author_name: publish::plain_line(&ctx.cfg.commit_author_name, 100),
        author_email: publish::plain_line(&ctx.cfg.commit_author_email, 200).replace('＠', "@"),
        message: format!("Update CLAUDE.md from the engineer's knowledge\n\nNucleus-Engineer: {}", profile.name),
    };
    let Some(sha) = git::commit_files(&mirror, &base_sha, &files, &spec).await? else {
        st.knowledge_hash = Some(hash);
        st.outcome = "unchanged".into();
        st.detail = Some(format!("{base_ref} already has this knowledge"));
        st.approval_request = None;
        repo_output::set_state(pool, &st).await?;
        return Ok(Outcome::Unchanged);
    };
    let changed = git::changed_files(&mirror, &base_sha, &sha).await?;
    let title = pr_title(&profile.name);
    let body = pr_body(&profile.name, &hash, &changed);
    let Some(added) = git::added_text(&mirror, &base_sha, &sha, MAX_DIFF_BYTES).await? else {
        return blocked(st, format!("the change is larger than {MAX_DIFF_BYTES} bytes")).await;
    };
    let header = git::commit_header(&mirror, &sha).await?.replace(&format!("<{}>", spec.author_email), "<configured commit author email>");
    if let Verdict::Hit(cats) = ctx.guard.scan_change(&format!("{added}\n{header}\n{title}\n{body}"), &changed).await {
        return blocked(st, format!("the secret guard found: {}", cats.join(", "))).await;
    }
    let branch = git::engineer_branch(&profile.name);
    let at_remote = git::remote_branch(&mirror, &remote, &branch).await?;
    let last = match (&at_remote, &st.pushed_sha) {
        (None, _) => None,
        (Some(x), Some(y)) if x == y => Some(y.clone()),
        (Some(_), _) => {
            return blocked(st, format!("the branch {branch} exists at a commit Nucleus did not push; remove it or rename it")).await;
        }
    };
    // The operator approves this exact publication (ADR-040).
    let Some(diff) = git::diff_text(&mirror, &base_sha, &sha, MAX_SHOWN_DIFF_BYTES).await? else {
        return blocked(st, format!("the change is larger than {MAX_SHOWN_DIFF_BYTES} bytes, more than an approval can show")).await;
    };
    let tree = git::tree_of(&mirror, &sha).await?;
    // A visibility that cannot be read counts as public.
    let visibility = match github::repo_visibility(&*ctx.gh, &repo).await {
        Ok(v) => v,
        Err(err) => {
            tracing::warn!(profile = %profile.name, err = %format!("{err:#}"), "engineers: the repository's visibility is unknown");
            "UNKNOWN (treated as PUBLIC)".to_string()
        }
    };
    let publication = Publication {
        profile,
        repo: &repo,
        remote_url: &remote.url,
        visibility: &visibility,
        branch: &branch,
        base_ref: &base_ref,
        base_sha: &base_sha,
        tree: &tree,
        files: &files,
        diff: &diff,
        knowledge_hash: &hash,
        recorded_by: trusted.recorded_by.as_deref(),
        sources: &sources,
    };
    // Package S3: a push this node could not make now is not asked for
    // (the operator's grant is used only by a push that can start).
    if let Err(e) = git::push_permit(&remote, &branch) {
        if let Some(w) = crate::swarm::gate::waits(&e) {
            return Ok(Outcome::Waits(w.to_string()));
        }
        return Err(e);
    }
    let granted = match ask(ctx, &publication.identity(&ctx.ws)).await? {
        crate::approvals::Outcome::Granted { request, .. } => request,
        crate::approvals::Outcome::Pending { request, .. } => {
            st.knowledge_hash = Some(hash);
            st.outcome = "awaiting-approval".into();
            st.detail = Some(crate::approvals::waiting_line(request));
            st.approval_request = Some(request);
            repo_output::set_state(pool, &st).await?;
            tracing::info!(profile = %profile.name, request, "engineers: the draft pull request waits for the operator's approval");
            return Ok(Outcome::AwaitingApproval(request));
        }
        crate::approvals::Outcome::Refused { reason, .. } => {
            st.knowledge_hash = Some(hash.clone());
            return blocked(st, format!("approval request refused: {reason}")).await;
        }
    };
    // The grant is used now. A push that fails says so (review L-c); the
    // next run asks for a new approval of the same change.
    if let Err(err) = git::push_engineer(&mirror, &remote, &sha, &profile.name, &base_ref, last.as_deref()).await {
        // Package S3: the push waited (the permit lapsed after the check
        // above); not a failure. The grant was used: the next run asks
        // again, as after a failed push.
        if let Some(w) = crate::swarm::gate::waits(&err) {
            st.approval_request = None;
            repo_output::set_state(pool, &st).await?;
            return Ok(Outcome::Waits(w.to_string()));
        }
        st.knowledge_hash = Some(hash);
        st.outcome = PUSH_FAILED.into();
        st.detail = Some(format!(
            "the push after approval{} failed ({err:#}); the next run asks for a new approval of the same change",
            granted.map(|n| format!(" #{n}")).unwrap_or_default()
        ));
        st.approval_request = None;
        repo_output::set_state(pool, &st).await?;
        return Err(err.context("pushing the engineer's branch"));
    }
    st.branch = Some(branch.clone());
    st.pushed_sha = Some(sha.clone());
    st.outcome = "pushed".into();
    st.detail = None;
    st.approval_request = None;
    repo_output::set_state(pool, &st).await?;
    let viewer = ctx.viewer().await?.to_string();
    let open = match github::find_pr(&*ctx.gh, &repo, &branch, &viewer).await? {
        Some(url) => match github::pr_state(&*ctx.gh, &repo, &url, &branch, &viewer).await? {
            github::PrState::Open => Some(url),
            _ => None,
        },
        None => None,
    };
    let (url, opened) = match open {
        Some(u) => (u, false),
        None => (github::create_draft_pr(&*ctx.gh, &repo, &branch, &base_ref, &title, &body).await.context("opening the draft pull request")?, true),
    };
    st.pr_url = Some(url.clone());
    st.knowledge_hash = Some(hash);
    st.outcome = "proposed".into();
    repo_output::set_state(pool, &st).await?;
    tracing::info!(profile = %profile.name, url, opened, "engineers: draft pull request");
    Ok(Outcome::Proposed { pr_url: url, opened })
}

/// The output of every engineer whose setting is not `off`: `draft-pr`
/// through [`propose`], `local` through [`repo_output::write_local`]. One
/// engineer's error does not stop the others; each is a line.
pub async fn run_all(ctx: &Ctx, pool: &SqlitePool, profiles: &[Profile], only: Option<&str>, force: bool) -> Vec<String> {
    let mut lines = Vec::new();
    for p in profiles.iter().filter(|p| only.is_none_or(|n| n == p.name)) {
        let Some(e) = &p.engineer else { continue };
        let r = match e.output {
            RepoOutput::Off => continue,
            RepoOutput::DraftPr => propose(ctx, pool, p, force).await,
            RepoOutput::Local => repo_output::write_local(&ctx.ws, pool, profiles, p).await,
        };
        lines.push(match r {
            Ok(Outcome::Unchanged) => format!("{}: unchanged", p.name),
            Ok(Outcome::Skipped(why)) => format!("{}: skipped ({why})", p.name),
            Ok(Outcome::Written(files)) => format!("{}: wrote {}", p.name, files.join(", ")),
            Ok(Outcome::Proposed { pr_url, opened }) => {
                format!("{}: {} {pr_url}", p.name, if opened { "opened the draft pull request" } else { "updated the draft pull request" })
            }
            Ok(Outcome::Blocked(why)) => format!("{}: blocked ({why})", p.name),
            Ok(Outcome::AwaitingApproval(n)) => format!("{}: waiting for approval #{n} (the exact files and diff are in the request)", p.name),
            Ok(Outcome::Waits(why)) => format!("{}: {why}", p.name),
            Err(err) => format!("{}: failed ({err:#})", p.name),
        });
    }
    lines
}
