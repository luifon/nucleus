//! The pipeline driver (ADR-036): [`tick`] polls the sources, reads
//! operator replies, and advances every open run one step; the operator
//! actions ([`approve_plan`], [`reply`], [`cancel`], [`retry`],
//! [`release`]) are the functions the CLI,
//! the dashboard and the WhatsApp path call. Text typed on the dashboard
//! goes through [`dashboard_message`] (the WhatsApp interpreter path,
//! limited to the run), and a Yes or No on its board through
//! [`dashboard_answer`].
//!
//! Concurrency: a tick takes an advisory lock per part (`poll`,
//! `inbound`) and per run (`item-<n>`, [`run_lock_name`]), under `memory/work-locks/`, and
//! skips what another tick holds. So a long step of one run (a test run)
//! never delays the others, and one run is never advanced by two
//! processes. Every state change is also guarded in the database
//! ([`store::advance_run`]).
//!
//! Every run moves on the run states ([`run_state`], ADR-049 §3): issue runs
//! and runs started from the terminal take the same steps
//! ([`run_states::step_run`]). For an issue run, every agent start reads the
//! issue live and runs the hidden-content check first ([`agent_source`]),
//! and its brief carries the issue only inside the data fence.

use super::briefs;
use super::decide::{self, Decision, Origin, Reading};
use super::event::{Discussion, Event, NewEvent, SourceAdapter};
use super::git;
use super::github::{self, GhRunner, GithubIssues};
use super::hidden;
use super::publish::{self, SecretGuard, Verdict};
use super::run_state;
use super::run_state::{RunEvent as RE, RunState as RS, Who};
use super::store::{self, Notice, NoticeKey, NoticeKind, Run, NewMessage, Val};
use super::{clip, fill, fill_once, one_line};
use crate::config::{WorkConfig, WorkRepo, Settings, TasksConfig};
use crate::tasks::{self, NewTask, Scope, TaskStatus, WorkerProfile};
use anyhow::{anyhow, bail, Context, Result};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Steps of one run that fail this many times in a row fail the run.
const MAX_STEP_ERRORS: i64 = 3;

/// Starts the worker of a created task. The real launcher detaches a
/// `nucleus tasks run` process; tests use one that starts nothing.
#[async_trait::async_trait]
pub trait Launcher: Send + Sync {
    async fn launch(&self, workspace_root: &Path, tasks_db: &SqlitePool, task_id: &str) -> Result<()>;
}

/// [`tasks::launch_worker`].
pub struct WorkerLauncher;

#[async_trait::async_trait]
impl Launcher for WorkerLauncher {
    async fn launch(&self, workspace_root: &Path, tasks_db: &SqlitePool, task_id: &str) -> Result<()> {
        tasks::launch_worker(workspace_root, tasks_db, task_id).await.map(|_| ())
    }
}

/// Everything a tick and the operator actions use.
pub struct Ctx {
    pub ws: PathBuf,
    pub cfg: WorkConfig,
    pub tasks_cfg: TasksConfig,
    /// work.db.
    pub db: SqlitePool,
    pub tasks_db: SqlitePool,
    /// whatsapp.db (queue inserts, reads of the bot's work tables).
    pub wa: SqlitePool,
    pub gh: Arc<dyn GhRunner>,
    pub launcher: Arc<dyn Launcher>,
    /// Scans every diff and text before it is published.
    pub guard: Arc<dyn SecretGuard>,
    /// `git` and `gh`, pinned when this process started.
    pub tools: Arc<super::tools::ToolPins>,
    /// The account `gh` acts as, read once per process (`gh api user`).
    pub viewer: tokio::sync::OnceCell<String>,
    /// Reads the operator's WhatsApp messages ([`decide::SessionInterpreter`]).
    pub interpreter: Arc<dyn decide::Interpreter>,
    /// `NUCLEUS_PUBLIC_URL`: the dashboard's public address, for the run
    /// link in every WhatsApp notice. `None`: notices carry no link.
    pub public_url: Option<String>,
    /// `[approvals]` (ADR-040): open approval requests join the list of
    /// pending decisions the operator's DM messages are read with.
    pub approvals: crate::config::ApprovalsConfig,
    /// `[agents]` (ADR-042): the limits of the engineers' repository output.
    pub agents: crate::config::AgentsConfig,
    /// The reviewer of another vendor (review P9-04): the Codex runner with
    /// the binary the operator recorded (`nucleus agents trust reviewer`).
    /// A merge by code needs its review of the exact integration commit;
    /// `None` (not recorded or changed): no run is merged.
    pub merge_reviewer: Option<Arc<dyn crate::skill_learner::auto_edit::Reviewer>>,
    /// `[instance] test`: this process entered the test-instance spawn guard
    /// ([`super::tools::TestInstanceGuard`]); the tick reads no GitHub source
    /// and only runs `nucleus work start` created are stepped.
    pub test_instance: bool,
    /// The nodes an item's clone and builder may be placed on (ADR-049 P8).
    /// Disabled (the default): every item builds on the control plane.
    pub nodes: NodeAccess,
    /// The usage guard's probe (ADR-049 C5 fix round): a one-shot no-tools
    /// session in production.
    pub usage_probe: Arc<dyn crate::usage::guard::UsageProbe>,
}

/// The node settings and clients of a work context (ADR-049 P8).
#[derive(Clone, Default)]
pub struct NodeAccess {
    pub cfg: crate::config::NodesConfig,
    /// One client per configured peer; requests are signed by the signer
    /// broker (`node::client::clients`).
    pub clients: Vec<crate::node::client::NodeClient>,
    /// Time this context (one tick) spent waiting for node capability reads
    /// and deletions (bounded by `remote::TICK_NODE_BUDGET`).
    pub spent: Arc<std::sync::Mutex<std::time::Duration>>,
}

impl NodeAccess {
    /// From settings: empty when `[nodes]` is off, has no peers, or the
    /// clients cannot be built (then items build on the control plane, and
    /// the reason is logged).
    pub fn from_settings(settings: &Settings) -> NodeAccess {
        let cfg = settings.nodes.clone();
        if !cfg.enabled || cfg.peers.is_empty() {
            return NodeAccess { cfg, ..Default::default() };
        }
        match crate::node::client::clients(settings) {
            Ok(clients) => NodeAccess { cfg, clients, ..Default::default() },
            Err(e) => {
                tracing::warn!(err = %format!("{e:#}"), "work: node clients unavailable; items build on the control plane");
                NodeAccess { cfg, ..Default::default() }
            }
        }
    }

    pub fn client(&self, node: &str) -> Option<&crate::node::client::NodeClient> {
        self.clients.iter().find(|c| c.node() == node)
    }
}

/// The pinned tools and the gh client of a work context. In a test instance
/// the process first enters the spawn guard: every repository's remote must
/// be a scratch repository inside the workspace root, gh is never started,
/// and git talks only to those remotes and the work clones folder.
pub fn work_tools(ws: &Path, work: &WorkConfig, test_instance: bool) -> Result<(super::tools::ToolPins, Arc<dyn GhRunner>)> {
    if test_instance {
        let mut remotes = Vec::new();
        for r in &work.repos {
            let url = work.github.remote_url.replace("{repo}", &r.repo);
            if !crate::instance::scratch_repository(ws, &url) {
                bail!("work cannot start in a test instance: the remote of {} is not a scratch repository inside the workspace root", r.repo);
            }
            let real = crate::instance::resolve(Path::new(&url)).context("resolving a scratch remote")?;
            let git = super::tools::git_pin()?;
            if let Err(why) = super::tools::verify_local_remote(git, &real, ws) {
                bail!("work cannot start in a test instance: the scratch remote of {}: {why}", r.repo);
            }
            remotes.push(real);
        }
        let clones = work.clones_dir_path();
        std::fs::create_dir_all(&clones).with_context(|| format!("creating {}", clones.display()))?;
        let clones_dir = crate::instance::resolve(&clones).context("resolving the work clones folder")?;
        let workspace_root = crate::instance::resolve(ws).context("resolving the workspace root")?;
        super::tools::enter_test_instance(super::tools::TestInstanceGuard { remotes, clones_dir, workspace_root })?;
    }
    // With the pipeline off no gh client exists at all, whether or not gh is
    // installed (review P2-01): nothing of the pipeline runs then.
    if !work.enabled {
        super::tools::git_pin()?;
        return Ok((super::tools::ToolPins { gh: None }, Arc::new(github::NoGh)));
    }
    let need_gh = !test_instance && !work.repos.is_empty();
    let tools = super::tools::ToolPins::pin(&work.github.gh_bin, need_gh)?;
    let gh: Arc<dyn GhRunner> = match &tools.gh {
        Some(pin) => Arc::new(github::GhCli { pin: pin.clone(), gate_root: ws.to_path_buf() }),
        None => Arc::new(github::NoGh),
    };
    Ok((tools, gh))
}

impl Ctx {
    /// The login of the account Nucleus posts as.
    pub async fn viewer(&self) -> Result<&str> {
        self.viewer.get_or_try_init(|| github::viewer(&*self.gh)).await.map(String::as_str)
    }
}

impl Ctx {
    /// The production context: the configured `gh`, detached workers.
    pub async fn open(ws: &Path, settings: &Settings) -> Result<Ctx> {
        // Pinned first, before this process reads anything a worker wrote.
        let (tools, gh) = work_tools(ws, &settings.work, settings.instance.test)?;
        // The folders git never runs in (ADR-049 P10).
        register_live_folders(ws, &settings.generations.dir_path(ws), &settings.work);
        let merge_reviewer: Option<Arc<dyn crate::skill_learner::auto_edit::Reviewer>> = match crate::skill_learner::open(ws).await {
            Ok(pool) => crate::skill_learner::auto_edit::CodexReviewer::trusted(
                &pool,
                ws,
                &settings.agents,
                Duration::from_secs(settings.agents.reviewer_timeout_secs.max(30)),
            )
            .await
            .ok()
            .map(|r| Arc::new(r) as Arc<dyn crate::skill_learner::auto_edit::Reviewer>),
            Err(_) => None,
        };
        Ok(Ctx {
            merge_reviewer,
            ws: ws.to_path_buf(),
            cfg: settings.work.clone(),
            tasks_cfg: settings.tasks.clone(),
            db: store::open(ws).await?,
            tasks_db: tasks::open(ws).await?,
            wa: crate::whatsapp_queue::open(ws).await?,
            gh,
            launcher: Arc::new(WorkerLauncher),
            guard: Arc::new(publish::ScriptGuard { workspace_root: ws.to_path_buf() }),
            tools: Arc::new(tools),
            viewer: tokio::sync::OnceCell::new(),
            interpreter: Arc::new(decide::SessionInterpreter { workspace_root: ws.to_path_buf(), claude: settings.claude.clone() }),
            public_url: settings.public_urls.nucleus.clone(),
            approvals: settings.approvals.clone(),
            agents: settings.agents.clone(),
            test_instance: settings.instance.test,
            nodes: NodeAccess::from_settings(settings),
            usage_probe: Arc::new(crate::usage::guard::SessionProbe { workspace_root: ws.to_path_buf(), claude: settings.claude.clone() }),
        })
    }
}

/// [`git::maintain_mirror`] for every configured repository with no active
/// run.
async fn maintain_mirrors(ctx: &Ctx) -> Result<()> {
    let Ok(wd) = clones_dir(ctx) else { return Ok(()) };
    let active: Vec<String> = sqlx::query_scalar(&format!("SELECT DISTINCT repo FROM runs WHERE stage NOT IN {} AND error IS NOT ?1", RS::terminal_sql()))
        .bind(crate::swarm::changes::TRANSFER_PENDING)
        .fetch_all(&ctx.db)
        .await?;
    for repo in &ctx.cfg.repos {
        if active.iter().any(|a| a.eq_ignore_ascii_case(&repo.repo)) {
            continue;
        }
        let mirror = git::mirror_path(&wd, &repo.repo);
        if mirror.is_dir() {
            git::maintain_mirror(&mirror).await?;
        }
    }
    Ok(())
}

/// Register the folders a live system runs from (the workspace root, the
/// generation folder, every repository's `live_paths`) with the guarded git
/// start ([`git::add_live_folders`]).
pub fn register_live_folders(ws: &Path, generations: &Path, cfg: &WorkConfig) {
    let mut v = vec![ws.to_path_buf(), generations.to_path_buf()];
    v.extend(cfg.live_paths());
    git::add_live_folders(v);
}

/// An error the operator caused and can read (a refused approval): shown
/// in the thread and returned to the dashboard as a conflict, never a
/// step failure.
#[derive(Debug)]
pub struct Refusal(pub String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Refusal {}

/// A step error that retrying cannot fix (the repo is no longer
/// configured): the run fails at once.
#[derive(Debug)]
struct Fatal(String);

impl std::fmt::Display for Fatal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Fatal {}

// ── locks ────────────────────────────────────────────────────────────────

/// An advisory lock held until drop (the OS releases it when the process
/// exits, so a crashed tick never leaves a stale lock).
pub struct PartLock {
    _file: std::fs::File,
}

/// Take lock `name`; `None` when another process holds it. A few short
/// retries (about 200 ms in total) absorb a lock that only looks held: a
/// child process this process is starting holds a copy of every descriptor
/// between its fork and its exec (close-on-exec closes it then).
pub fn try_lock(ws: &Path, name: &str) -> Result<Option<PartLock>> {
    let dir = ws.join("memory/work-locks");
    std::fs::create_dir_all(&dir)?;
    for attempt in 0..20 {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{name}.lock")))?;
        match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(Some(PartLock { _file: file })),
            Err(e) if e == rustix::io::Errno::WOULDBLOCK || e == rustix::io::Errno::AGAIN => {
                drop(file);
                if attempt < 19 {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            Err(e) => return Err(anyhow!("locking {name}: {e}")),
        }
    }
    Ok(None)
}

// ── tick ─────────────────────────────────────────────────────────────────

/// What one tick did (printed by `nucleus work tick`).
#[derive(Debug, Default)]
pub struct TickReport {
    pub polled: Vec<String>,
    pub new_runs: Vec<i64>,
    pub steps: Vec<String>,
    pub errors: Vec<String>,
    pub skipped_locked: usize,
}

/// The part of a tick that reads the operator's DM messages and publishes
/// the DM session's decision block, for when the issue pipeline is off but
/// approvals are on (ADR-040: approval answers use the same path).
pub async fn tick_inbound(ctx: &Ctx) -> Result<TickReport> {
    let mut r = TickReport::default();
    if let Some(_l) = try_lock(&ctx.ws, "inbound")? {
        if let Err(e) = ingest_whatsapp(ctx).await {
            r.errors.push(format!("reading WhatsApp replies: {e:#}"));
        }
        if let Err(e) = report_interrupted(ctx).await {
            r.errors.push(format!("reporting interrupted DM messages: {e:#}"));
        }
    }
    if let Err(e) = publish_chat_block(ctx).await {
        r.errors.push(format!("publishing the DM session's decision list: {e:#}"));
    }
    Ok(r)
}

/// One pass: poll due sources, read operator replies, advance every open
/// run, deliver thread messages, clean up closed runs.
pub async fn tick(ctx: &Ctx, force_poll: bool) -> Result<TickReport> {
    let mut r = TickReport::default();
    // Only the primary runs the control jobs (ADR-049 §3.8, review C11-10).
    if !ctx.cfg.enabled {
        return Ok(r);
    }
    // Review S2-01: a permit for the tick's maximum duration, which reads
    // the answer's remaining validity and the promise.
    let tick = match crate::intake::control_permit(&ctx.ws) {
        Ok(p) => p,
        Err(why) => {
            tracing::info!("work tick: no control permit: {}", why.text());
            return Ok(r);
        }
    };
    // Review S2-01r: each unit of the tick starts only while the permit
    // covers it; the tick ends when it does not.
    let ends = |why: crate::swarm::gate::Refusal| tracing::info!("work tick: the control permit ends ({}); the tick stops", why.text());
    // A test instance has no GitHub source: its repositories are scratch
    // repositories, and only runs `nucleus work start` created exist there.
    // The spawn guard refuses every gh start anyway; this skips the steps
    // that would try one.
    if let Err(why) = tick.covers_unit() {
        ends(why);
        return Ok(r);
    }
    let poll_lock = if ctx.test_instance { None } else { try_lock(&ctx.ws, "poll")? };
    if let Some(_l) = poll_lock {
        poll_sources(ctx, force_poll, &mut r).await;
        if let Err(e) = admit_events(ctx, &mut r).await {
            r.errors.push(format!("admitting events: {e:#}"));
        }
        if let Err(e) = poll_reverts(ctx, &mut r).await {
            r.errors.push(format!("looking for reverted pull requests: {e:#}"));
        }
        engineer_outputs(ctx, force_poll, &mut r).await;
    }
    if let Err(why) = tick.covers_unit() {
        ends(why);
        return Ok(r);
    }
    // Intake (ADR-049 C11): the single entry point of its control job,
    // under its own lock, on a test instance too (review C11-07).
    if let Err(e) = crate::intake::tick(ctx).await {
        r.errors.push(format!("intake: {e:#}"));
    }
    if let Some(_l) = try_lock(&ctx.ws, "inbound")? {
        if let Err(e) = ingest_whatsapp(ctx).await {
            r.errors.push(format!("reading WhatsApp replies: {e:#}"));
        }
        if let Err(e) = report_interrupted(ctx).await {
            r.errors.push(format!("reporting interrupted DM messages: {e:#}"));
        }
    }
    if let Err(why) = tick.covers_unit() {
        ends(why);
        return Ok(r);
    }
    // Mirror maintenance (review P9-07): once a day per mirror, when no run
    // of its repository is active.
    if let Err(e) = maintain_mirrors(ctx).await {
        r.errors.push(format!("mirror maintenance: {e:#}"));
    }
    // Tasks of the old stages that were running at migration 25.
    if let Err(e) = cancel_migrated_tasks(ctx).await {
        r.errors.push(format!("cancelling tasks of migrated runs: {e:#}"));
    }
    // The work ledger can contain a remote builder whose task row was
    // newer than the cloned tasks ledger. Discover it before following
    // builder states, so the running session is not replaced.
    if let Ok(local) = crate::swarm::role::Local::load(&ctx.ws) {
        if local.cfg.enabled {
            match tokio::time::timeout(
                crate::swarm::gate::TICK_UNIT_MAX,
                tasks::refresh_after_takeover(&ctx.ws, &ctx.tasks_db, &local.node, &ctx.nodes.clients),
            ).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => r.errors.push(format!("recovering takeover tasks: {error:#}")),
                Err(_) => r.errors.push("takeover task discovery reached the work unit limit".into()),
            }
        }
    }
    let mut ids: Vec<i64> = store::active_run_ids(&ctx.db).await?;
    ids.extend(store::cleanup_candidates(&ctx.db).await?);
    // A PR closed without a merge is read again for a while (reopened or
    // merged later).
    ids.extend(store::not_merged_watch_ids(&ctx.db, NOT_MERGED_WATCH_DAYS).await?);
    // A merged run whose work-log entry failed is tried again.
    ids.extend(store::work_log_pending_ids(&ctx.db, NOT_MERGED_WATCH_DAYS).await?);
    // Runs whose clones on nodes are still to be deleted (P8 fix round, L4).
    ids.extend(remote::runs_with_node_clones(ctx).await?);
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        let Some(_l) = try_lock(&ctx.ws, &run_lock_name(id))? else {
            r.skipped_locked += 1;
            continue;
        };
        // A step that changes the state is followed at once by the next
        // state's step, a few times at most. A test instance steps no
        // issue run (one from a copied database needs GitHub).
        let first = store::run(&ctx.db, id).await?;
        if ctx.test_instance && store::event(&ctx.db, first.event_id).await?.source == "github" {
            continue;
        }
        // A finished run's items are reconciled first (review P5-04).
        if first.run_state().is_some_and(|s| s.is_terminal()) {
            if let Err(e) = run::reconcile_finished(ctx, &first).await {
                r.errors.push(format!("#{id} reconciling items: {e:#}"));
            }
        }
        for _ in 0..4 {
            if let Err(why) = tick.covers_unit() {
                ends(why);
                return Ok(r);
            }
            let run = store::run(&ctx.db, id).await?;
            run_states::step_run(ctx, &run, &mut r).await;
            let after = store::run(&ctx.db, id).await?;
            if after.stage == run.stage || after.run_state().is_none_or(|s| s.is_terminal() || s == RS::Failed) {
                break;
            }
        }
        let run = store::run(&ctx.db, id).await?;
        if let Err(e) = record_work_log(ctx, &run).await {
            r.errors.push(format!("#{id} work log: {e:#}"));
        }
        if let Err(e) = flush_whatsapp(ctx, &run).await {
            r.errors.push(format!("#{id} WhatsApp delivery: {e:#}"));
        }
        if run.run_state().is_some_and(|s| s.is_terminal()) {
            if let Err(e) = run_states::cleanup(ctx, &run).await {
                r.errors.push(format!("#{id} cleanup: {e:#}"));
            }
        }
    }
    if let Err(e) = publish_chat_block(ctx).await {
        r.errors.push(format!("publishing the DM session's decision list: {e:#}"));
    }
    Ok(r)
}

// ── sources ──────────────────────────────────────────────────────────────

fn github_adapter(ctx: &Ctx, repo: &WorkRepo) -> GithubIssues {
    GithubIssues {
        repo: repo.repo.clone(),
        gate_label: ctx.cfg.label.clone(),
        poll_interval: Duration::from_secs(ctx.cfg.github.poll_interval_secs.max(30)),
        max_pages: ctx.cfg.github.max_pages,
        collaborator_cache_secs: ctx.cfg.github.collaborator_cache_secs,
        gh: ctx.gh.clone(),
        db: ctx.db.clone(),
    }
}

/// The adapter that can read the discussion of `ev` and reply to it, if its
/// source has one.
fn adapter_for(ctx: &Ctx, ev: &Event) -> Option<GithubIssues> {
    if ev.source != "github" {
        return None;
    }
    let (repo, _) = github::parse_external_id(&ev.external_id).ok()?;
    ctx.cfg.repo(&repo).map(|r| github_adapter(ctx, r))
}

/// The trusted discussion of the run's event, bound to the run: every
/// comment's content is recorded on first use and compared on every later
/// read. `Err(reason)` inside the result means a comment the run used
/// changed or disappeared (the run must go stale). Collaborator status is
/// checked live (never from the cache): every brief is built from it.
async fn bound_discussion(ctx: &Ctx, run: &Run, ev: &Event) -> Result<std::result::Result<Discussion, String>> {
    let Some(a) = adapter_for(ctx, ev) else { return Ok(Ok(Discussion::default())) };
    let d = a.discussion(ev, true).await?;
    for c in &d.trusted {
        let hash = super::event::comment_hash(&c.body);
        if store::bind_comment(&ctx.db, run.id, &c.id, &c.author, &hash).await? == store::CommentBinding::Changed {
            return Ok(Err(format!("comment {} by {} changed after the item used it", c.id, c.author)));
        }
    }
    let present: std::collections::HashSet<&str> = d.trusted.iter().map(|c| c.id.as_str()).collect();
    for id in store::bound_comments(&ctx.db, run.id).await? {
        if !present.contains(id.as_str()) {
            return Ok(Err(format!(
                "comment {id}, which the item used, was removed or its author is no longer a collaborator"
            )));
        }
    }
    Ok(Ok(d))
}

async fn poll_sources(ctx: &Ctx, force: bool, r: &mut TickReport) {
    for repo in &ctx.cfg.repos {
        let a = github_adapter(ctx, repo);
        let last_key = format!("lastpoll:{}", a.cursor_key());
        if !force {
            let due = match store::meta(&ctx.db, &last_key).await {
                Ok(Some(t)) => chrono::DateTime::parse_from_rfc3339(&t)
                    .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds() >= a.poll_interval().as_secs() as i64)
                    .unwrap_or(true),
                _ => true,
            };
            if !due {
                continue;
            }
        }
        match poll_one(ctx, &a).await {
            Ok(n) => r.polled.push(format!("{} ({n} events)", repo.repo)),
            Err(e) => r.errors.push(format!("polling {}: {e:#}", repo.repo)),
        }
        let _ = store::set_meta(&ctx.db, &last_key, &crate::timestamp::now()).await;
    }
}

async fn poll_one(ctx: &Ctx, a: &dyn SourceAdapter) -> Result<usize> {
    let key = a.cursor_key();
    let cursor = crate::chore_state::watermark(&ctx.ws, &key).await?;
    let batch = a.poll(cursor.as_deref()).await?;
    let n = batch.events.len();
    for e in &batch.events {
        record_event(ctx, e).await?;
    }
    if let Some(c) = batch.next_cursor {
        crate::chore_state::set_watermark(&ctx.ws, &key, &c).await?;
    }
    Ok(n)
}

/// Store an event (deduplicated). GitHub events become runs only through
/// [`admit_events`], which checks the gate at the source. An event from a
/// source without an adapter becomes work only through intake (ADR-049
/// C11): an open `alert` is an arrival for the owner of its service. No
/// event of a script becomes a run (`--accept` was removed in C11). Changes
/// to an existing run's event (closed, label removed, text edited) are
/// acted on by the run's own step.
pub async fn record_event(ctx: &Ctx, e: &NewEvent) -> Result<Event> {
    record_event_from(ctx, e, false).await
}

/// [`record_event`] for `nucleus events emit`: `may_start` is whether the
/// caller may make an alert start work (the operator's terminal or a
/// Nucleus job, review C11-02), decided by the command from the process
/// tree.
pub async fn record_event_from(ctx: &Ctx, e: &NewEvent, may_start: bool) -> Result<Event> {
    let (ev, _, _) = store::upsert_event(&ctx.db, e).await?;
    // An event of a script becomes work only through intake's rules
    // (ADR-049 C11, ruling D11.2): an open `alert` naming a service is an
    // arrival for the service's owner. `--accept` is gone.
    if ev.source != "github" && ev.kind == "alert" && ev.state == "open" {
        crate::intake::record_alert(ctx, &ev, may_start).await?;
    }
    Ok(ev)
}

/// The event source of a goal the operator typed (`nucleus work start`):
/// the only goal a brief carries outside the data fence, and the only one
/// the hidden-content check does not read.
pub const TERMINAL_SOURCE: &str = "terminal";
const OUTSIDE_INTAKE_SOURCE: &str = "intake-outside";

/// Longest goal `nucleus work start` takes.
pub const MAX_GOAL_CHARS: usize = 8_000;

/// `nucleus work start` (ADR-049 P3): a run on the run states for the
/// operator's goal on a configured repository, from his terminal. The goal
/// becomes an operator event (source `terminal`) that the run is bound to;
/// the run starts in `queued`, and the next tick makes the lead's clone.
pub async fn start_run(ctx: &Ctx, repo: &str, goal: &str) -> Result<Run> {
    check_goal(ctx, repo, goal)?;
    // Through intake (ADR-049 C11): the rule work start → the repository's
    // engineer records the arrival and its assignment and starts the run.
    crate::intake::start_work(ctx, repo, goal.trim()).await
}

/// The checks of `nucleus work start` before anything is recorded.
fn check_goal(ctx: &Ctx, repo: &str, goal: &str) -> Result<()> {
    pipeline_on(ctx)?;
    let goal = goal.trim();
    if goal.is_empty() {
        return refuse("The goal is empty.".into());
    }
    if goal.chars().count() > MAX_GOAL_CHARS {
        return refuse(format!("The goal is longer than {MAX_GOAL_CHARS} characters."));
    }
    if ctx.cfg.repo(repo).is_none() {
        return refuse(format!("{repo} is not a [[work.repos]] repository."));
    }
    Ok(())
}

/// A run for the operator's `goal` on `repo` bound to the operator event
/// `external_id` (source `terminal`): a second call with the same
/// reference returns the run it made (intake's at-most-once start).
pub(crate) async fn start_run_as(ctx: &Ctx, repo: &str, goal: &str, external_id: &str, operator_words: bool) -> Result<Run> {
    check_goal(ctx, repo, goal)?;
    let goal = goal.trim();
    let cfg = ctx.cfg.repo(repo).context("a configured repository")?;
    let source = if operator_words { TERMINAL_SOURCE } else { OUTSIDE_INTAKE_SOURCE };
    if let Some(ev) = store::event_by_ref(&ctx.db, source, external_id).await? {
        if let Some(run) = store::runs_for_event(&ctx.db, ev.id).await?.into_iter().next() {
            return Ok(run);
        }
    }
    let title = clip(goal.lines().next().unwrap_or(goal).trim(), 200);
    let now = crate::timestamp::now();
    let (ev, _, _) = store::upsert_event(
        &ctx.db,
        &NewEvent {
            source: source.into(),
            external_id: external_id.to_string(),
            project: Some(cfg.repo.clone()),
            kind: if operator_words { "goal" } else { "outside-goal" }.into(),
            title: title.clone(),
            body: goal.to_string(),
            author: Some("operator".into()),
            labels: vec![],
            url: None,
            state: "open".into(),
            created_at: Some(now.clone()),
            updated_at: Some(now),
            raw: serde_json::json!({}),
            accepted: true,
        },
    )
    .await?;
    let run = store::create_started_run(&ctx.db, &store::NewStartedRun { event: &ev, repo: &cfg.repo, title: &title, goal }).await?;
    note(ctx, run.id, &fill(&ctx.cfg.texts.run_started, &[("n", &run.id.to_string()), ("repo", &cfg.repo)]), None).await?;
    tracing::info!(run = run.id, repo = %cfg.repo, "work: run started from the terminal");
    Ok(run)
}

/// Create runs for GitHub events whose gate is open at the source. For
/// each accepted, open event with no open run that changed since its last
/// check, the issue is read live: the latest label event (and a reopen
/// after it) must come from collaborators (checked live), the text must
/// not have changed after the label was added, and the gate event must not
/// have produced a run before. The run is bound to the live title and
/// body. A failed read leaves the event for the next tick.
async fn admit_events(ctx: &Ctx, r: &mut TickReport) -> Result<()> {
    let projects: Vec<String> = ctx.cfg.repos.iter().map(|r| r.repo.clone()).collect();
    for ev in store::gate_candidates(&ctx.db, "github", &projects).await? {
        match admit_one(ctx, &ev).await {
            Ok(Some(run)) => {
                tracing::info!(run = run.id, event = %ev.external_id, "work: new item");
                r.new_runs.push(run.id);
            }
            Ok(None) => {}
            Err(e) => r.errors.push(format!("checking the gate of {}: {e:#}", ev.external_id)),
        }
    }
    Ok(())
}

async fn admit_one(ctx: &Ctx, ev: &Event) -> Result<Option<Run>> {
    let Some(a) = adapter_for(ctx, ev) else { return Ok(None) };
    let refuse = |note: String| async move {
        tracing::info!(event = %ev.external_id, note, "work: no item");
        store::set_gate_checked(&ctx.db, ev.id, Some(&note)).await.map(|_| None)
    };
    let st = a.live_state(ev).await?;
    if !st.open || !st.accepted {
        return refuse("the issue is not open with the label at GitHub".into()).await;
    }
    let Some(g) = st.gate else {
        return refuse("the timeline has no event that added the label".into()).await;
    };
    if !g.trusted {
        return refuse(format!(
            "the label was added by {} (or the issue reopened by {}), and that account is not a collaborator",
            g.label_actor, g.opener
        ))
        .await;
    }
    if let Some(prior) = store::runs_for_event(&ctx.db, ev.id).await?.into_iter().find(|i| i.gate_event_id.as_deref() == Some(&g.event_id)) {
        // A run made before its arrival was recorded (a crash): recorded now
        // (review C11-08).
        if let Some(repo) = ev.project.as_deref().and_then(|p| ctx.cfg.repo(p)) {
            crate::intake::record_issue(ctx, ev, &g.event_id, &repo.repo, prior.id).await?;
        }
        return refuse(format!("this label event already produced item #{}; add the label again for a new item", prior.id)).await;
    }
    if st.edited_after_gate {
        return refuse("the title or body changed after the label was added; remove and add the label again".into()).await;
    }
    let Some(repo) = ev.project.as_deref().and_then(|p| ctx.cfg.repo(p)) else { return Ok(None) };
    store::set_event_content(&ctx.db, ev.id, &st.title, &st.body).await?;
    let ev = store::event(&ctx.db, ev.id).await?;
    let run = store::create_run(
        &ctx.db,
        &store::NewRun {
            event: &ev,
            repo: &repo.repo,
            rev_title: &st.title,
            rev_body: &st.body,
            gate_event_id: &g.event_id,
            label_event_id: Some(&g.label_event_id),
            gate_actor: &g.label_actor,
            gate_at: &g.label_at,
        },
    )
    .await?;
    let Some(run) = run else {
        return refuse("the event already has an open item".into()).await;
    };
    // Intake (ADR-049 C11): the issue is an arrival, assigned by the rule
    // issue → the repository's engineer and started as this run; one
    // arrival per label event.
    crate::intake::record_issue(ctx, &ev, &g.event_id, &repo.repo, run.id).await?;
    Ok(Some(run))
}

// ── operator messages from WhatsApp ──────────────────────────────────────

const WA_INBOUND_WATERMARK: &str = "wa_inbound_last_id";
/// An operator message whose application fails this many times (not a
/// refusal: a database error, an interpreter that cannot start) is given
/// up and reported.
const MAX_INBOUND_ATTEMPTS: i64 = 5;
/// A confirmation question waits this long for its answer.
pub const CONFIRMATION_MINUTES: i64 = 15;

/// Read the operator messages the bot routed to the pipeline since the
/// last read. Each message has a processing state in work.db (`received`
/// → `applied` / `failed`, [`store::inbound_receive`]); a message is applied
/// once, keyed by its WhatsApp id, and the watermark moves only past
/// messages that are applied or failed for good. A message that fails for
/// another reason stops the read (later messages wait, so their order is
/// kept) and is tried again at the next tick.
async fn ingest_whatsapp(ctx: &Ctx) -> Result<()> {
    let after: i64 = store::meta(&ctx.db, WA_INBOUND_WATERMARK).await?.and_then(|v| v.parse().ok()).unwrap_or(0);
    let rows = crate::whatsapp_queue::work_inbound_after(&ctx.wa, after, 200).await?;
    report_group_rows(ctx, &rows).await?;
    for row in rows {
        // An operator DM message that went to the chat session: it is
        // interpreted only when the session asks (`interpret-latest`).
        if row.item_key == crate::whatsapp_queue::WORK_CHAT_KEY {
            store::set_meta(&ctx.db, WA_INBOUND_WATERMARK, &row.id.to_string()).await?;
            continue;
        }
        let msg_ref = format!("wa:{}:{}", row.chat_id, row.wa_msg_id);
        let state = store::inbound_receive(&ctx.db, &msg_ref, row.id, &row.item_key).await?;
        if !state.is_final() {
            if let Err(e) = apply_inbound(ctx, &row, &msg_ref).await {
                let err = format!("{e:#}");
                let st = store::inbound_attempt_failed(&ctx.db, &msg_ref, &clip(&err, 1_000)).await?;
                tracing::warn!(msg = %msg_ref, attempts = st.attempts, err, "work: applying an operator message failed");
                if st.attempts < MAX_INBOUND_ATTEMPTS {
                    return Err(e.context(format!("operator message {} (attempt {})", row.id, st.attempts)));
                }
                store::inbound_finish(&ctx.db, &msg_ref, "failed", Some(&clip(&err, 1_000))).await?;
                crate::whatsapp_queue::enqueue_text_once(
                    &ctx.wa,
                    crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
                    &format!(
                        "Your message about the issue pipeline could not be handled after {} attempts, so nothing \
                         was done. Check the item on the dashboard and send the message again.",
                        st.attempts
                    ),
                    "work",
                    &format!("work:inbound-failed:{}", row.id),
                )
                .await?;
            }
        }
        store::set_meta(&ctx.db, WA_INBOUND_WATERMARK, &row.id.to_string()).await?;
    }
    Ok(())
}

/// Operator messages the bot stored from a run's WhatsApp group while
/// groups existed and that were never interpreted: the pipeline reads only
/// the DM now, so they are not applied. They are reported in one DM message
/// with short previews ("send it again"), then marked final, like the
/// messages of an interrupted chat turn ([`report_interrupted`]). The report
/// is queued before the rows are marked, under a key of the first row, so a
/// crash in between queues it once.
async fn report_group_rows(ctx: &Ctx, rows: &[crate::whatsapp_queue::WorkInbound]) -> Result<()> {
    let mut lost = Vec::new();
    for row in rows.iter().filter(|r| r.chat_id.ends_with("@g.us") && r.sender == "operator") {
        let msg_ref = format!("wa:{}:{}", row.chat_id, row.wa_msg_id);
        if !store::inbound_state(&ctx.db, &msg_ref).await?.is_some_and(|s| s.is_final()) {
            lost.push((row, msg_ref));
        }
    }
    let Some((first, _)) = lost.first() else { return Ok(()) };
    let previews: Vec<String> =
        lost.iter().map(|(r, _)| format!("\"{}\"", clip(&publish::plain_line(&r.text, 500), TURN_PREVIEW_CHARS))).collect();
    queue_reports(ctx, &ctx.cfg.texts.group_messages_dropped, &previews, &format!("work:group-dropped:{}", first.id)).await?;
    for (row, msg_ref) in &lost {
        store::inbound_receive(&ctx.db, msg_ref, row.id, &row.item_key).await?;
        store::inbound_finish(&ctx.db, msg_ref, "failed", Some("a message from an item's old WhatsApp group; reported to the operator"))
            .await?;
    }
    Ok(())
}

/// Longest report message about unhandled operator messages.
pub const REPORT_MAX_CHARS: usize = 1_500;
/// Most report messages one report sends; the rest is counted in the last.
pub const REPORT_MAX_MESSAGES: usize = 5;

/// `template` (with `{messages}`) filled with `previews`, split into
/// messages of at most [`REPORT_MAX_CHARS`] characters, at most
/// [`REPORT_MAX_MESSAGES`] of them; when the previews do not fit, the last
/// message ends with "and N more, see the dashboard".
pub fn bounded_reports(template: &str, previews: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < previews.len() && out.len() < REPORT_MAX_MESSAGES {
        let last = out.len() + 1 == REPORT_MAX_MESSAGES;
        let mut j = i;
        let mut body = String::new();
        while j < previews.len() {
            let rest = previews.len() - (j + 1);
            let mut list = previews[i..=j].join("; ");
            if last && rest > 0 {
                list.push_str(&format!("; and {rest} more, see the dashboard"));
            }
            let candidate = fill(template, &[("messages", &list)]);
            // One preview always goes in (a preview is short).
            if candidate.chars().count() > REPORT_MAX_CHARS && j > i {
                break;
            }
            body = candidate;
            j += 1;
        }
        out.push(body);
        i = j;
    }
    out
}

/// Queue a report ([`bounded_reports`]) in the operator's DM, each message
/// keyed from `key`, so a crash before the rows are marked queues none twice.
async fn queue_reports(ctx: &Ctx, template: &str, previews: &[String], key: &str) -> Result<()> {
    for (i, body) in bounded_reports(template, previews).iter().enumerate() {
        let dedup = if i == 0 { key.to_string() } else { format!("{key}:{i}") };
        crate::whatsapp_queue::enqueue_text_once(&ctx.wa, crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM, body, "work:note", &dedup)
            .await?;
    }
    Ok(())
}

/// Where one routed message came from, then [`operator_message`]. A row the
/// bot did not mark as the operator's own message is never interpreted.
async fn apply_inbound(ctx: &Ctx, row: &crate::whatsapp_queue::WorkInbound, msg_ref: &str) -> Result<()> {
    if row.sender != "operator" {
        tracing::warn!(msg = %msg_ref, sender = %row.sender, "work: a message not from the operator's identity was ignored");
        return store::inbound_finish(&ctx.db, msg_ref, "failed", Some("not from the operator's identity; not interpreted")).await;
    }
    let key = row.item_key.trim().trim_start_matches('#');
    // A row from a group chat was stored while per-run groups existed; the
    // pipeline reads only the operator's DM now.
    let origin = if row.chat_id.ends_with("@g.us") {
        return store::inbound_finish(&ctx.db, msg_ref, "failed", Some("a group message; work groups were removed")).await;
    } else if key == crate::whatsapp_queue::WORK_DM_KEY {
        Origin::Dm { run: None }
    } else {
        match key.parse() {
            Ok(n) => Origin::Dm { run: Some(n) },
            Err(_) => return store::inbound_finish(&ctx.db, msg_ref, "failed", Some("no item")).await,
        }
    };
    operator_message(ctx, &origin, &row.text, msg_ref, &row.input_kind, &row.received_at, row.wa_ts).await
}

/// One operator message (ADR-036, "Operator decisions"). The interpreter
/// ([`decide::Interpreter`]) reads it with the list of pending decisions;
/// code then decides what happens:
///
/// - a decision runs only for a run of the list and a decision that run
///   allows, bound to the plan version or hold fingerprint the list showed.
///   A release, a cancel, a decision from a voice note or a forwarded
///   message, and a decision whose run was inferred in the DM while
///   several runs wait, get a confirmation question first; a typed plan
///   approval that names the run (or when it is the only waiting run)
///   runs at once;
/// - a discussion message goes to the run's thread, and to the refinement
///   agent during refinement;
/// - anything else gets the interpreter's question (cleaned) or a fixed
///   text, and the list of what each run waits for and what each option
///   does.
///
/// `msg_ref` is the message's [`store::inbound_receive`] key: the thread
/// keeps the message once, and every effect and the `applied` mark are one
/// transaction, so a message handled again after a crash is applied once.
pub async fn operator_message(
    ctx: &Ctx,
    origin: &Origin,
    text: &str,
    msg_ref: &str,
    input_kind: &str,
    received_at: &str,
    wa_ts: Option<i64>,
) -> Result<()> {
    let arrived = Arrived { at: received_at, wa_ts };
    handle_message(ctx, origin, text, msg_ref, input_kind, arrived, Trigger::Routed).await.map(|_| ())
}

/// What handling one operator message did. The dashboard reports it to the
/// operator; WhatsApp gets the same texts as DM replies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A decision ran for `run`.
    Decided { run: i64, decision: Decision },
    /// A confirmation question was asked (`question`: its text).
    Asked { run: i64, question: String },
    /// Kept as discussion in `run`'s thread; `to_agent` when the refinement
    /// agent reads it. `answer`: what the operator was told, if anything.
    Discussed { run: i64, to_agent: bool, answer: Option<String> },
    /// Not understood: the interpreter's question (or the fixed text) and the
    /// option list.
    Unclear { answer: String },
    /// The operator answered no to a confirmation question.
    Declined { answer: String },
    /// An approval request (ADR-040) was allowed or denied.
    Approval { request: i64, allow: bool, answer: String },
    /// The decision was refused (the run does not allow it now, or the
    /// operator action refused it), with the reason and the option list.
    Refused { answer: String },
}

/// What [`handle_message`] did with one operator message.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Handled {
    /// The pipeline handled it.
    Done(Outcome),
    /// Not for the pipeline now: the chat session answers it.
    NotADecision,
    /// Applied or refused before.
    Earlier,
}

/// What a dashboard action on run `run` did: the run after it, and the
/// outcome.
#[derive(Debug, Clone)]
pub struct DashboardOutcome {
    pub run: Run,
    pub outcome: Outcome,
}

/// Text typed on run `n`'s dashboard page (ADR-036, "The decision board").
/// The dashboard is the operator's own authenticated surface, so its text is
/// his, as his WhatsApp DM messages are. While the run waits for him (the
/// `waiting` flag of its pending entry: a plan to approve, a reply, a
/// release) or a confirmation question of this page is open, the text goes
/// through the same interpreter path as a WhatsApp message
/// ([`handle_message`]), with a pending list of this run only: a decision
/// runs with the same binding and confirmation rules, a confirmation
/// question is stored for this page (scope `dashboard:<n>`) and shown in the
/// thread and on the board, discussion reaches the refinement agent, and an
/// unclear message gets the question and the option list, in the thread.
/// Otherwise no interpreter runs and the text is discussion ([`reply`]); so
/// is every canvas answer (a click on a question the agent asked): the
/// dashboard marks it (`kind = Canvas`), and as a second guard any text that
/// carries a canvas-response tag, parsed or not
/// ([`decide::is_canvas_discussion`]), is discussion too.
///
/// The message has no WhatsApp timestamps: it can answer a question stored
/// before its arrival stamp, taken before anything else.
pub async fn dashboard_message(ctx: &Ctx, n: i64, text: &str, kind: ReplyKind) -> Result<DashboardOutcome> {
    pipeline_on(ctx)?;
    let arrived_at = crate::timestamp::now();
    let text = reply_text(text)?;
    let run = store::run(&ctx.db, n).await?;
    let origin = Origin::Dashboard { run: n };
    let scope = origin.scope();
    let waiting = pending_for(ctx, &run).await.is_some_and(|p| p.waiting);
    let question = store::open_confirmation(&ctx.db, &scope, "", &arrived_at, epoch(ctx)?).await?.is_some();
    let canvas = kind == ReplyKind::Canvas || decide::is_canvas_discussion(text);
    if canvas || !(waiting || question) {
        let r = reply(ctx, n, text, "dashboard").await?;
        let outcome = Outcome::Discussed { run: n, to_agent: r.reaches_agent, answer: r.note };
        return Ok(DashboardOutcome { run: r.run, outcome });
    }
    let msg_ref = dashboard_ref(n)?;
    store::inbound_receive(&ctx.db, &msg_ref, 0, &scope).await?;
    let arrived = Arrived { at: &arrived_at, wa_ts: None };
    let outcome = match handle_message(ctx, &origin, text, &msg_ref, "text", arrived, Trigger::Routed).await {
        Ok(Handled::Done(o)) => o,
        Ok(other) => bail!("a dashboard message was handled as {other:?}"),
        // Package S3: the interpreter waited at the send gate: the message
        // is not marked failed; the page shows the wait.
        Err(e) if crate::swarm::gate::waits(&e).is_some() => return Err(e),
        Err(e) => {
            let err = format!("{e:#}");
            let _ = store::inbound_finish(&ctx.db, &msg_ref, "failed", Some(&clip(&err, 1_000))).await;
            return Err(e.context("the message could not be read, so nothing was done; send it again"));
        }
    };
    Ok(DashboardOutcome { run: store::run(&ctx.db, n).await?, outcome })
}

/// What the dashboard says a reply is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplyKind {
    /// Typed in the composer.
    #[default]
    Text,
    /// A canvas answer: a click on a question the agent asked. Always
    /// discussion.
    Canvas,
}

/// The operator's Yes or No on the dashboard board for confirmation
/// question `question` of run `n`'s page: the same effect as a typed yes or
/// no that the interpreter reads as an answer ([`settle`]). Refused when the
/// question is no longer open (answered, replaced or expired).
pub async fn dashboard_answer(ctx: &Ctx, n: i64, question: i64, yes: bool) -> Result<DashboardOutcome> {
    pipeline_on(ctx)?;
    let now = crate::timestamp::now();
    let origin = Origin::Dashboard { run: n };
    let msg_ref = dashboard_ref(n)?;
    let open = store::open_confirmation(&ctx.db, &origin.scope(), &msg_ref, &now, epoch(ctx)?).await?.filter(|c| c.id == question);
    let Some(c) = open else {
        return refuse(format!("The question about item #{n} is no longer open (answered, replaced or expired); nothing was done."));
    };
    store::inbound_receive(&ctx.db, &msg_ref, 0, &origin.scope()).await?;
    let pending = pending_list(ctx, &origin).await?;
    let outcome = settle(ctx, &origin, &pending, &[], c, yes, if yes { "yes" } else { "no" }, &msg_ref, None).await?;
    Ok(DashboardOutcome { run: store::run(&ctx.db, n).await?, outcome })
}

/// The open confirmation question of run `n`'s dashboard page, if any.
pub async fn dashboard_question(db: &SqlitePool, ws: &std::path::Path, n: i64) -> Result<Option<store::Confirmation>> {
    let epoch = crate::authz_epoch::current(ws)?;
    store::open_confirmation(db, &decide::dashboard_scope(n), "", &crate::timestamp::now(), epoch).await
}

/// The current authorization epoch (ADR-043 §4). An unreadable epoch file
/// is an error, so no confirmation is treated as open (fail closed).
fn epoch(ctx: &Ctx) -> Result<u64> {
    crate::authz_epoch::current(&ctx.ws)
}

/// The [`store::inbound_receive`] key of one dashboard message or answer.
fn dashboard_ref(n: i64) -> Result<String> {
    Ok(format!("dashboard:{n}:{}", random_hex(8)?))
}

/// How an operator message reached the interpreter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger<'a> {
    /// The bot routed it to the pipeline (a `#n` marker, a quoted pipeline
    /// message, an answer within the window).
    Routed,
    /// The DM chat session ran `nucleus work interpret-latest` on the
    /// operator's latest DM message: only a decision (or the answer to a
    /// question) is handled here; anything else goes back to the session.
    /// `asked`: the operator message whose confirmation question this same
    /// run asked (its `asked_by`). A later message of the turn arrived
    /// before that question was sent, so it cannot answer it; a decision in
    /// it is not run but reported under the question, and anything else is
    /// left to the session.
    ChatSession { asked: Option<&'a str> },
}

/// What [`interpret_latest`] did with the operator's latest DM message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Latest {
    /// The pipeline took the message as a decision (or an answer to its
    /// question) and replied to the operator itself.
    Handled,
    /// The chat session's turn: what happened to each operator message it
    /// covers, in order.
    Turn(Vec<TurnMessage>),
    /// The interpreter did not read a decision; the chat session answers.
    NotADecision,
    /// No operator DM message from the last 15 minutes waits for an
    /// interpretation (none, too old, or already interpreted).
    NoMessage(String),
}

/// One operator message of the chat session's turn, for
/// `interpret-latest`'s output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnMessage {
    /// 1-based position in the turn.
    pub position: usize,
    /// The first words of the message (the operator's own text).
    pub preview: String,
    pub outcome: TurnOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcome {
    /// The pipeline handled it and answered the operator.
    Handled,
    /// Not a decision (or not an answer to the question asked in this
    /// turn): the chat session answers it.
    ForSession,
    /// Interpreted by an earlier run of the command.
    Earlier,
}

/// Characters of a message shown in `interpret-latest`'s output.
const TURN_PREVIEW_CHARS: usize = 60;

/// The line a chat session ends its turn with after [`Latest::Handled`]:
/// the turn engine sends no reply for a turn whose final text is exactly
/// this line (the pipeline already answered). Mirrors `WORK_HANDLED` in
/// messaging/whatsapp/src/chat_engine.ts.
pub const WORK_HANDLED: &str = "[handled by the issue pipeline]";

/// An operator DM message older than this is not interpreted on the chat
/// session's request.
const LATEST_MAX_AGE_MINUTES: i64 = 15;

/// `nucleus work interpret-latest`: interpret operator DM messages as the
/// bot stored them (`work_inbound`, `item_key = chat`, `sender =
/// operator`), never text the caller supplies. A row is interpreted at most
/// once: a row with a final state is not taken again.
///
/// From the DM chat session (`chat` = its chat id), the messages are the
/// ones the session's current turn covers (the running `chat_turns` row
/// and its `chat_inbound` rows, which the turn engine records), so a
/// follow-up that arrived before the command ran does not take the place
/// of the message that started the turn. Every one is interpreted, in
/// order: running a decision does not stop the loop, so a second decision
/// in the same turn is not lost. A confirmation question does: once the
/// loop has asked one, a later message is handled only when it answers
/// that question, and left to the session otherwise. From the operator's
/// terminal (`chat` = None), the newest stored message of the last 15
/// minutes.
pub async fn interpret_latest(ctx: &Ctx, chat: Option<&str>) -> Result<Latest> {
    let Some(chat) = chat else { return interpret_newest(ctx).await };
    let rows = crate::whatsapp_queue::current_turn_messages(&ctx.wa, chat).await?;
    if rows.is_empty() {
        return Ok(Latest::NoMessage("the session's current turn covers no stored operator message".into()));
    }
    let mut asked: Option<(i64, String)> = None;
    let mut out = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let before = open_dm_question(ctx).await?;
        let still_open = asked.as_ref().filter(|(id, _)| before == Some(*id)).map(|(_, by)| by.as_str());
        let outcome = match interpret_row(ctx, row, still_open).await? {
            Latest::Handled => TurnOutcome::Handled,
            Latest::NoMessage(_) => TurnOutcome::Earlier,
            _ => TurnOutcome::ForSession,
        };
        if outcome == TurnOutcome::Handled {
            if let Some(after) = open_dm_question(ctx).await?.filter(|a| Some(*a) != before) {
                asked = Some((after, store::confirmation(&ctx.db, after).await?.asked_by));
            }
        }
        out.push(TurnMessage { position: i + 1, preview: clip(&publish::plain_line(&row.text, 500), TURN_PREVIEW_CHARS), outcome });
    }
    Ok(Latest::Turn(out))
}

/// Operator DM messages the chat session never got to hand to the
/// interpreter, or whose interpretation had started without finishing,
/// because a restart interrupted their turn. While runs are
/// open (one of them could have been a decision), the operator is told
/// once, with short previews, and asked to send them again. Either way they
/// are marked final, so no later `interpret-latest` takes them.
async fn report_interrupted(ctx: &Ctx) -> Result<()> {
    let mut lost = Vec::new();
    for row in crate::whatsapp_queue::interrupted_chat_messages(&ctx.wa).await? {
        let msg_ref = format!("wa:{}:{}", row.chat_id, row.wa_msg_id);
        // Never read, or read but not finished (the restart came while it
        // was being interpreted).
        if !store::inbound_state(&ctx.db, &msg_ref).await?.is_some_and(|s| s.is_final()) {
            lost.push((row, msg_ref));
        }
    }
    if lost.is_empty() {
        return Ok(());
    }
    if !pending_decisions(ctx).await?.is_empty() {
        let previews: Vec<String> = lost
            .iter()
            .map(|(r, _)| format!("\"{}\"", clip(&publish::plain_line(&r.text, 500), TURN_PREVIEW_CHARS)))
            .collect();
        queue_reports(ctx, &ctx.cfg.texts.interrupted_messages, &previews, &format!("work:interrupted:{}", lost[0].0.id)).await?;
    }
    for (row, msg_ref) in &lost {
        store::inbound_receive(&ctx.db, msg_ref, row.id, &row.item_key).await?;
        store::inbound_finish(&ctx.db, msg_ref, "failed", Some("the chat turn was interrupted by a restart before interpretation")).await?;
    }
    Ok(())
}

/// The confirmation question open in the DM, if any.
async fn open_dm_question(ctx: &Ctx) -> Result<Option<i64>> {
    Ok(store::open_confirmation(&ctx.db, "dm", "", &crate::timestamp::now(), epoch(ctx)?).await?.map(|c| c.id))
}

/// Interpret one stored row once, on the chat session's request.
async fn interpret_row(ctx: &Ctx, row: &crate::whatsapp_queue::WorkInbound, asked: Option<&str>) -> Result<Latest> {
    let msg_ref = format!("wa:{}:{}", row.chat_id, row.wa_msg_id);
    let state = store::inbound_receive(&ctx.db, &msg_ref, row.id, &row.item_key).await?;
    if state.is_final() {
        return Ok(Latest::NoMessage("already interpreted".into()));
    }
    let r = handle_message(
        ctx,
        &Origin::Dm { run: None },
        &row.text,
        &msg_ref,
        &row.input_kind,
        Arrived { at: &row.received_at, wa_ts: row.wa_ts },
        Trigger::ChatSession { asked },
    )
    .await;
    match r {
        Ok(Handled::Done(_)) => Ok(Latest::Handled),
        Ok(Handled::NotADecision) => Ok(Latest::NotADecision),
        Ok(Handled::Earlier) => Ok(Latest::NoMessage("already interpreted".into())),
        // Package S3: a wait is not an attempt.
        Err(e) if crate::swarm::gate::waits(&e).is_some() => Err(e),
        Err(e) => {
            let _ = store::inbound_attempt_failed(&ctx.db, &msg_ref, &clip(&format!("{e:#}"), 1_000)).await;
            Err(e)
        }
    }
}

/// The operator's terminal: the newest stored DM message, at most 15
/// minutes old.
async fn interpret_newest(ctx: &Ctx) -> Result<Latest> {
    let Some(row) = crate::whatsapp_queue::latest_chat_message(&ctx.wa, None).await? else {
        return Ok(Latest::NoMessage("no operator DM message is stored".into()));
    };
    let age = chrono::DateTime::parse_from_rfc3339(&row.received_at)
        .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_minutes())
        .unwrap_or(i64::MAX);
    if age > LATEST_MAX_AGE_MINUTES {
        return Ok(Latest::NoMessage(format!("the operator's latest DM message is older than {LATEST_MAX_AGE_MINUTES} minutes")));
    }
    match interpret_row(ctx, &row, None).await? {
        Latest::NoMessage(_) => Ok(Latest::NoMessage("the operator's latest DM message was already interpreted".into())),
        other => Ok(other),
    }
}

/// When an operator message arrived.
#[derive(Debug, Clone, Copy)]
struct Arrived<'a> {
    /// The arrival stamp (the bot's, or the dashboard's), taken before the
    /// message was handled.
    at: &'a str,
    /// WhatsApp's `messageTimestamp` in seconds, when known (none for a
    /// dashboard message).
    wa_ts: Option<i64>,
}

/// Whether a message can answer the confirmation question it came after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// Sent before the message arrived, by the bot's clock and by
    /// WhatsApp's timestamps (for the dashboard: stored before it arrived).
    Yes,
    /// Not sent yet, or sent after the message arrived.
    No,
    /// Sent before the message by the bot's clock, but a WhatsApp timestamp
    /// is missing: the order cannot be confirmed, so it does not count; the
    /// question is asked again.
    Unverified,
}

/// Whether confirmation question `c` was shown before the message arrived.
/// On WhatsApp its `sent_at` must be earlier than the message's arrival
/// stamp and the question's server timestamp earlier than the message's
/// (whole seconds: equal is not earlier); a missing WhatsApp timestamp fails
/// closed ([`Seen::Unverified`]). On the dashboard there are no WhatsApp
/// timestamps: the question must have been stored (`created_at`) before the
/// message's arrival stamp.
async fn question_seen(ctx: &Ctx, origin: &Origin, c: &store::Confirmation, arrived: Arrived<'_>) -> Result<Seen> {
    use crate::timestamp::to_sortable;
    if let Origin::Dashboard { .. } = origin {
        return Ok(if to_sortable(&c.created_at) < to_sortable(arrived.at) { Seen::Yes } else { Seen::No });
    }
    let Some((sent_at, q_ts)) = crate::whatsapp_queue::sent_by_dedup(&ctx.wa, &format!("work:answer:{}", c.asked_by)).await? else {
        return Ok(Seen::No);
    };
    if to_sortable(&sent_at) >= to_sortable(arrived.at) {
        return Ok(Seen::No);
    }
    Ok(match (q_ts, arrived.wa_ts) {
        (Some(q), Some(m)) if q < m => Seen::Yes,
        (Some(_), Some(_)) => Seen::No,
        _ => Seen::Unverified,
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_message(
    ctx: &Ctx,
    origin: &Origin,
    text: &str,
    msg_ref: &str,
    input_kind: &str,
    arrived: Arrived<'_>,
    trigger: Trigger<'_>,
) -> Result<Handled> {
    if store::inbound_state(&ctx.db, msg_ref).await?.map(|s| s.is_final()).unwrap_or(false) {
        return Ok(Handled::Earlier); // applied or refused before
    }
    let t = &ctx.cfg.texts;
    // A restore started a new authorization epoch (ADR-043 §4): questions
    // asked before it are asked again.
    if let Some(ep) = crate::approvals::epoch::existing(&ctx.ws) {
        store::close_confirmations_before(&ctx.db, &ep.started_at).await?;
    }
    if let Some(n) = origin.run() {
        let open = matches!(store::run(&ctx.db, n).await, Ok(it) if it.run_state().is_some_and(|s| !s.is_terminal()));
        if !open {
            let body = fill(&t.unknown_item, &[("n", &n.to_string())]);
            answer(ctx, origin, &body, msg_ref, false).await?;
            store::inbound_finish(&ctx.db, msg_ref, "failed", Some("no open item")).await?;
            return Ok(Handled::Done(Outcome::Refused { answer: body }));
        }
    }
    let now = crate::timestamp::now();
    let scope = origin.scope();
    let late: Option<String> = store::expire_confirmations(&ctx.db, &scope, &now).await?.last().map(|c| match c.approval_id {
        Some(a) => fill(&ctx.approvals.texts.confirmation_expired, &[("n", &a.to_string())]),
        None => fill(&t.confirmation_expired, &[("n", &c.run_id.to_string()), ("minutes", &CONFIRMATION_MINUTES.to_string())]),
    });
    // A question counts for this message only when it was sent before the
    // message arrived; otherwise it is neither shown nor replaced. One whose
    // order cannot be confirmed (a missing WhatsApp timestamp) is shown, so
    // an answer to it is recognized and the question asked again.
    let (open, unverified) = match store::open_confirmation(&ctx.db, &scope, msg_ref, &now, epoch(ctx)?).await? {
        Some(c) => match question_seen(ctx, origin, &c, arrived).await? {
            Seen::Yes => (Some(c), false),
            Seen::Unverified => (Some(c), true),
            Seen::No => (None, false),
        },
        None => (None, false),
    };
    let pending = pending_list(ctx, origin).await?;
    let approvals = approval_pending(ctx, origin).await?;
    let not_a_decision = |why: &'static str| async move {
        store::inbound_finish(&ctx.db, msg_ref, "applied", Some(why)).await.map(|_| Handled::NotADecision)
    };
    if pending.is_empty() && approvals.is_empty() && open.is_none() {
        // Nothing waits for a decision: no model is asked.
        if matches!(trigger, Trigger::ChatSession { .. }) {
            return not_a_decision(store::FOR_THE_SESSION[0]).await;
        }
        let body = paragraphs(&[late.as_deref(), Some(&options_all(ctx, &pending, &approvals))]);
        answer(ctx, origin, &body, msg_ref, false).await?;
        store::inbound_finish(&ctx.db, msg_ref, "applied", None).await?;
        return Ok(Handled::Done(Outcome::Unclear { answer: body }));
    }
    let request = decide::Request {
        message: text.to_string(),
        origin: origin.describe(),
        pending: pending
            .iter()
            .map(decide::pending_line)
            .chain(approvals.iter().map(|a| decide::approval_line(&ctx.approvals.texts, a)))
            .collect(),
        confirmation: open.as_ref().map(|c| c.question.clone()),
    };
    let reading = decide::parse_reading(&ctx.interpreter.interpret(&request).await?);
    tracing::info!(msg = %msg_ref, ?reading, "work: operator message interpreted");
    let typed = input_kind == "text";
    if unverified {
        if let (Reading::Confirm | Reading::Decline, Some(c)) = (&reading, &open) {
            // Fail closed: not taken as an answer. The same question is
            // sent again and becomes the one the next answer is checked
            // against.
            if c.approval_id.is_none() {
                keep_message(ctx, origin, c.run_id, text, msg_ref).await?;
            }
            answer(ctx, origin, &c.question, msg_ref, true).await?;
            store::reask_confirmation(&ctx.db, c.id, msg_ref).await?;
            return Ok(Handled::Done(Outcome::Asked { run: c.run_id, question: c.question.clone() }));
        }
    }
    // A question whose order is unconfirmed is neither answered nor replaced
    // by another kind of message.
    let open = if unverified { None } else { open };
    // From the chat session, only a decision or an answer to the open
    // question belongs to the pipeline; anything else is the session's to
    // answer, and the pipeline sends nothing.
    if let Trigger::ChatSession { asked } = trigger {
        let answer = matches!((&reading, &open), (Reading::Confirm, Some(_)) | (Reading::Decline, Some(_)));
        let decision = matches!(reading, Reading::Decision { .. } | Reading::Approval { .. });
        if let (Some(asked_by), false, true) = (asked, answer, decision) {
            // A decision after the question this run asked: not run, and not
            // left silently to the session; the operator reads it under the
            // question and sends it again after answering.
            let line = fill(&t.also_received, &[("preview", &clip(&publish::plain_line(text, 500), TURN_PREVIEW_CHARS))]);
            let key = format!("work:answer:{asked_by}");
            if !crate::whatsapp_queue::append_to_pending(&ctx.wa, &key, &line).await? {
                answer_line(ctx, &line, msg_ref).await?;
            }
            store::inbound_finish(&ctx.db, msg_ref, "failed", Some("a decision after a question in the same turn; the operator was asked to send it again")).await?;
            return Ok(Handled::Done(Outcome::Refused { answer: line }));
        }
        if !(answer || (asked.is_none() && decision)) {
            // Not for the pipeline now; a question asked earlier in this
            // turn stays open.
            return not_a_decision(store::FOR_THE_SESSION[1]).await;
        }
    }
    let outcome = match (reading, open) {
        (Reading::Confirm, Some(c)) => settle(ctx, origin, &pending, &approvals, c, true, text, msg_ref, late).await,
        (Reading::Decline, Some(c)) => settle(ctx, origin, &pending, &approvals, c, false, text, msg_ref, late).await,
        (reading, open) => {
            // Any other message ends an open question: a later "yes" does
            // not answer it.
            if open.is_some() {
                store::replace_confirmations(&ctx.db, &scope).await?;
            }
            match reading {
                Reading::Decision { run, decision } => {
                    decided(ctx, origin, &pending, run, decision, typed, text, msg_ref).await
                }
                Reading::Approval { request, allow } => {
                    approval_decided(ctx, origin, &pending, &approvals, request, allow, typed, text, msg_ref).await
                }
                Reading::Discussion { run } => discussed(ctx, origin, &pending, run, text, msg_ref).await,
                Reading::Unclear { question } => unclear(ctx, origin, &pending, &approvals, question, late, text, msg_ref).await,
                Reading::Confirm | Reading::Decline => {
                    unclear(ctx, origin, &pending, &approvals, None, late, text, msg_ref).await
                }
            }
        }
    };
    outcome.map(Handled::Done)
}

/// The operator answered confirmation question `c`: yes runs the decision
/// bound to what the question showed (the plan version, the hold
/// fingerprint), no declines it. `text` is his answer, kept in the thread.
#[allow(clippy::too_many_arguments)]
/// Intake's answer to the operator's DM message `msg_ref` (ADR-049 C12): a
/// code-owned text through the outbound queue, once per message.
pub async fn intake_reply(ctx: &Ctx, text: &str, msg_ref: &str) -> Result<()> {
    answer(ctx, &Origin::Dm { run: None }, text, msg_ref, false).await
}

/// Ask the operator to confirm intake arrival `arrival` (his voice note,
/// ADR-049 C12) with the work interpreter's confirmation rule: one
/// `confirmations` row in the DM scope for 15 minutes, bound to the stored
/// transcript's hash `words_hash` (review C12-01); his answer reaches the
/// work interpreter (an answer within the window), which calls
/// [`crate::intake::surfaces::confirmed`].
pub async fn ask_intake_confirmation(ctx: &Ctx, arrival: i64, question: &str, msg_ref: &str, words_hash: &str) -> Result<()> {
    answer(ctx, &Origin::Dm { run: None }, question, msg_ref, true).await?;
    let expires = (chrono::Utc::now() + chrono::Duration::minutes(CONFIRMATION_MINUTES)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    store::ask_confirmation(
        &ctx.db,
        &store::NewConfirmation {
            scope: &Origin::Dm { run: None }.scope(),
            run_id: None,
            approval_id: None,
            action_hash: Some(words_hash),
            decision: "intake",
            plan_version: None,
            hold_hash: None,
            question,
            asked_by: msg_ref,
            expires_at: &expires,
            epoch: epoch(ctx)?,
            arrival_id: Some(arrival),
        },
    )
    .await?;
    Ok(())
}

async fn settle(
    ctx: &Ctx,
    origin: &Origin,
    pending: &[decide::Pending],
    approvals: &[decide::ApprovalPending],
    c: store::Confirmation,
    yes: bool,
    text: &str,
    msg_ref: &str,
    late: Option<String>,
) -> Result<Outcome> {
    if let Some(request) = c.approval_id {
        // A question about an approval request (ADR-040).
        if !yes {
            let body = fill(&ctx.approvals.texts.declined, &[("n", &request.to_string())]);
            answer(ctx, origin, &body, msg_ref, false).await?;
            store::decline_confirmation(&ctx.db, c.id, msg_ref).await?;
            return Ok(Outcome::Declined { answer: body });
        }
        if !store::claim_confirmation(&ctx.db, c.id, msg_ref, epoch(ctx)?).await? {
            return unclear(ctx, origin, pending, approvals, None, late, text, msg_ref).await;
        }
        let allow = c.decision == "allow";
        let Some(hash) = c.action_hash.as_deref() else { bail!("confirmation {} has no action hash", c.id) };
        return run_approval(ctx, origin, request, allow, hash, msg_ref).await;
    }
    if let Some(arrival) = c.arrival_id {
        // A question about an intake arrival (ADR-049 C12).
        if !yes {
            store::decline_confirmation(&ctx.db, c.id, msg_ref).await?;
        } else if !store::claim_confirmation(&ctx.db, c.id, msg_ref, epoch(ctx)?).await? {
            return unclear(ctx, origin, pending, approvals, None, late, text, msg_ref).await;
        }
        let body = crate::intake::surfaces::confirmed(ctx, arrival, yes, c.action_hash.as_deref()).await?;
        answer(ctx, origin, &body, msg_ref, false).await?;
        return Ok(Outcome::Declined { answer: body });
    }
    keep_message(ctx, origin, c.run_id, text, msg_ref).await?;
    if !yes {
        let body = fill(&ctx.cfg.texts.declined, &[("n", &c.run_id.to_string())]);
        answer(ctx, origin, &body, msg_ref, false).await?;
        store::decline_confirmation(&ctx.db, c.id, msg_ref).await?;
        return Ok(Outcome::Declined { answer: body });
    }
    if !store::claim_confirmation(&ctx.db, c.id, msg_ref, epoch(ctx)?).await? {
        return unclear(ctx, origin, pending, approvals, None, late, text, msg_ref).await;
    }
    let Some(decision) = Decision::parse(&c.decision) else { bail!("confirmation {} has an unknown decision", c.id) };
    run_decision(ctx, origin, c.run_id, decision, c.plan_version, c.hold_hash.as_deref(), msg_ref).await
}

/// The code-owned block the WhatsApp DM chat session is given with every
/// operator message (ADR-036): what waits for a decision, one line per
/// run, and when to run `nucleus work interpret-latest`. Empty when
/// nothing waits. No issue text: the lines are the interpreter's pending
/// lines.
pub async fn chat_block(ctx: &Ctx) -> Result<String> {
    let pending = pending_decisions(ctx).await?;
    let approvals = approval_pending(ctx, &Origin::Dm { run: None }).await?;
    let t = &ctx.cfg.texts;
    let mut out = Vec::new();
    if !pending.is_empty() {
        out.push(t.chat_block_header.clone());
        out.extend(pending.iter().map(|p| format!("- {}", decide::pending_line(p))));
        out.push(fill(&t.chat_block_instruction, &[("handled", WORK_HANDLED)]));
    }
    if !approvals.is_empty() {
        let a = &ctx.approvals.texts;
        out.push(a.chat_block_header.clone());
        out.extend(approvals.iter().map(|p| format!("- {}", decide::approval_line(a, p))));
        out.push(fill(&a.chat_block_instruction, &[("handled", WORK_HANDLED)]));
    }
    Ok(out.join("\n"))
}

/// Write [`chat_block`] where the bot reads it (`work_chat_block` in
/// whatsapp.db).
async fn publish_chat_block(ctx: &Ctx) -> Result<()> {
    let block = chat_block(ctx).await?;
    crate::whatsapp_queue::set_work_chat_block(&ctx.wa, &block).await
}

/// Non-empty parts joined by a blank line.
fn paragraphs(parts: &[Option<&str>]) -> String {
    parts.iter().flatten().filter(|p| !p.trim().is_empty()).copied().collect::<Vec<_>>().join("\n\n")
}

/// Keep the operator's message in run `n`'s thread (once, by its
/// reference), with `via` from where it came. It is not sent to WhatsApp.
async fn keep_message(ctx: &Ctx, origin: &Origin, n: i64, text: &str, msg_ref: &str) -> Result<()> {
    store::add_message(
        &ctx.db,
        n,
        NewMessage { author: "operator", via: origin.via(), body: text, external_ref: Some(msg_ref), pending_agent: false, notice: None },
    )
    .await?;
    Ok(())
}

/// A code-owned reply to an operator message, where the message came from.
/// WhatsApp: in the operator's DM, through the outbound queue (target
/// policy, secret filter); `question` marks a reply that waits for an answer
/// (`work:ask`): the bot routes the operator's next DM message to the
/// pipeline for 15 minutes after it was sent. Dashboard: a Nucleus note in
/// the run's thread, with no WhatsApp notice (the page also shows it and
/// the open question on the board).
async fn answer(ctx: &Ctx, origin: &Origin, body: &str, msg_ref: &str, question: bool) -> Result<()> {
    if let Origin::Dashboard { run } = origin {
        return note_once(ctx, *run, body, &format!("answer:{msg_ref}"), None).await;
    }
    let source = if question { "work:ask" } else { "work:note" };
    crate::whatsapp_queue::enqueue_text_once(
        &ctx.wa,
        crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
        body,
        source,
        &format!("work:answer:{msg_ref}"),
    )
    .await?;
    Ok(())
}

/// A code-owned line sent on its own, when it could not be added to the
/// question it belongs to (the question was already sent).
async fn answer_line(ctx: &Ctx, line: &str, msg_ref: &str) -> Result<()> {
    crate::whatsapp_queue::enqueue_text_once(
        &ctx.wa,
        crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
        line,
        "work:note",
        &format!("work:also:{msg_ref}"),
    )
    .await?;
    Ok(())
}

/// The list of pending decisions, built by code from each run's stage:
/// every open run (the ones that wait for the operator are marked
/// `waiting`; any open run can be cancelled from the DM).
async fn pending_decisions(ctx: &Ctx) -> Result<Vec<decide::Pending>> {
    let mut out = Vec::new();
    // With the pipeline off no run decision is offered (approval answers
    // still use this path).
    if !ctx.cfg.enabled {
        return Ok(out);
    }
    for id in store::active_run_ids(&ctx.db).await? {
        let Ok(run) = store::run(&ctx.db, id).await else { continue };
        if let Some(p) = pending_for(ctx, &run).await {
            out.push(p);
        }
    }
    Ok(out)
}

/// The pending list an operator message is read with: every open run for
/// a WhatsApp message, the page's own run for a dashboard message.
async fn pending_list(ctx: &Ctx, origin: &Origin) -> Result<Vec<decide::Pending>> {
    match origin {
        Origin::Dm { .. } => pending_decisions(ctx).await,
        Origin::Dashboard { run } => {
            let it = store::run(&ctx.db, *run).await?;
            Ok(pending_for(ctx, &it).await.into_iter().collect())
        }
    }
}

/// What `run` waits for and the decisions it allows now; `None` for a
/// closed run.
async fn pending_for(ctx: &Ctx, run: &Run) -> Option<decide::Pending> {
    run_states::pending(ctx, run).await
}

/// The interpreter read a decision.
#[allow(clippy::too_many_arguments)]
async fn decided(
    ctx: &Ctx,
    origin: &Origin,
    pending: &[decide::Pending],
    run: i64,
    decision: Decision,
    typed: bool,
    text: &str,
    msg_ref: &str,
) -> Result<Outcome> {
    let t = &ctx.cfg.texts;
    let Some(p) = pending.iter().find(|p| p.run == run && p.allowed.contains(&decision)) else {
        if let Some(n) = origin.run() {
            keep_message(ctx, origin, n, text, msg_ref).await?;
        }
        let refused = fill(&t.decision_refused, &[("n", &run.to_string())]);
        let body = paragraphs(&[Some(&refused), Some(&decide::options_text(t, pending))]);
        answer(ctx, origin, &body, msg_ref, true).await?;
        store::inbound_finish(&ctx.db, msg_ref, "failed", Some(&format!("{} is not allowed for item #{run} now", decision.as_str())))
            .await?;
        return Ok(Outcome::Refused { answer: body });
    };
    keep_message(ctx, origin, run, text, msg_ref).await?;
    let named = origin.run() == Some(run);
    let waiting = pending.iter().filter(|p| p.waiting).count();
    // A merge plan is always confirmed by the fixed question, whatever the
    // input kind (ADR-049 P3).
    let confirm = decision != Decision::ApprovePlan || !typed || (!named && waiting > 1) || p.confirm_always;
    if !confirm {
        return run_decision(ctx, origin, run, decision, p.plan_version, p.hold_hash.as_deref(), msg_ref).await;
    }
    // On the dashboard the operator is on the run's page: no link.
    let link = match origin {
        Origin::Dm { .. } => run_link(ctx.public_url.as_deref(), run),
        Origin::Dashboard { .. } => String::new(),
    };
    let question = decide::confirm_text(t, p, decision, &link);
    answer(ctx, origin, &question, msg_ref, true).await?;
    let expires = (chrono::Utc::now() + chrono::Duration::minutes(CONFIRMATION_MINUTES))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    store::ask_confirmation(
        &ctx.db,
        &store::NewConfirmation {
            scope: &origin.scope(),
            run_id: Some(run),
            approval_id: None,
            action_hash: None,
            decision: decision.as_str(),
            plan_version: p.plan_version,
            hold_hash: p.hold_hash.as_deref(),
            question: &question,
            asked_by: msg_ref,
            expires_at: &expires,
            epoch: epoch(ctx)?,
            arrival_id: None,
        },
    )
    .await?;
    Ok(Outcome::Asked { run, question })
}

/// Run a decision through the operator actions, bound to the plan version
/// or hold fingerprint the operator was shown, with `msg_ref` as its cause
/// and the origin's `via`. A refusal is answered with the reason and the
/// current list.
async fn run_decision(
    ctx: &Ctx,
    origin: &Origin,
    run: i64,
    decision: Decision,
    plan_version: Option<i64>,
    hold_hash: Option<&str>,
    msg_ref: &str,
) -> Result<Outcome> {
    let cause = Some(msg_ref);
    let via = origin.via();
    let outcome = match decision {
        Decision::ApprovePlan => match plan_version.and_then(|v| u32::try_from(v).ok()) {
            Some(v) => approve_plan_caused(ctx, run, Some(v), via, cause).await,
            None => refuse(fill(&ctx.cfg.texts.no_plan, &[("n", &run.to_string())])),
        },
        Decision::Release => match hold_hash {
            Some(h) => release_caused(ctx, run, Some(h), via, cause).await,
            None => refuse(format!("Item #{run} has no record of what it was held for.")),
        },
        Decision::Cancel => cancel_caused(ctx, run, via, cause).await,
    };
    match outcome {
        Ok(_) => {
            // The result note goes to the run's thread; its notice reaches
            // the operator's DM.
            store::inbound_finish(&ctx.db, msg_ref, "applied", None).await?;
            Ok(Outcome::Decided { run, decision })
        }
        Err(e) if e.downcast_ref::<Refusal>().is_some() => {
            let pending = pending_list(ctx, origin).await?;
            let body = paragraphs(&[Some(&e.to_string()), Some(&decide::options_text(&ctx.cfg.texts, &pending))]);
            answer(ctx, origin, &body, msg_ref, true).await?;
            store::inbound_finish(&ctx.db, msg_ref, "failed", Some(&e.to_string())).await?;
            Ok(Outcome::Refused { answer: body })
        }
        Err(e) => Err(e),
    }
}

/// The interpreter read a discussion message: it goes to the thread of the
/// run it is about, and to the refinement agent during refinement. The
/// run is the one the message came from or names, the one the interpreter
/// named (from the list), or the only waiting run; otherwise the operator
/// is asked which run he means.
async fn discussed(
    ctx: &Ctx,
    origin: &Origin,
    pending: &[decide::Pending],
    run: Option<i64>,
    text: &str,
    msg_ref: &str,
) -> Result<Outcome> {
    let t = &ctx.cfg.texts;
    let waiting: Vec<&decide::Pending> = pending.iter().filter(|p| p.waiting).collect();
    let target = origin
        .run()
        .or_else(|| run.filter(|n| pending.iter().any(|p| p.run == *n)))
        .or_else(|| (waiting.len() == 1).then(|| waiting[0].run));
    let Some(n) = target else {
        let body = paragraphs(&[Some(&t.which_item), Some(&decide::options_text(t, pending))]);
        answer(ctx, origin, &body, msg_ref, true).await?;
        store::inbound_finish(&ctx.db, msg_ref, "applied", None).await?;
        return Ok(Outcome::Unclear { answer: body });
    };
    let entry = pending.iter().find(|p| p.run == n);
    // With the pipeline off no inbound discussion is stored or applied
    // (review P3-06); approval answers do not come here.
    if !ctx.cfg.enabled {
        answer(ctx, origin, PIPELINE_OFF, msg_ref, true).await?;
        store::inbound_finish(&ctx.db, msg_ref, "failed", Some(PIPELINE_OFF)).await?;
        return Ok(Outcome::Refused { answer: PIPELINE_OFF.into() });
    }
    let target_run = store::run(&ctx.db, n).await?;
    // In planning the lead reads it; in building it is a change request.
    match run_states::message(ctx, &target_run, text, origin.via(), Some(msg_ref), Some(msg_ref)).await {
        Ok(o) => {
            if let Some(note) = &o.note {
                let options: Vec<decide::Pending> = entry.cloned().into_iter().collect();
                let body = paragraphs(&[Some(note), Some(&t.message_saved), Some(&decide::options_text(t, &options))]);
                answer(ctx, origin, &body, msg_ref, true).await?;
            }
            store::inbound_finish(&ctx.db, msg_ref, "applied", None).await?;
            Ok(Outcome::Discussed { run: n, to_agent: o.reaches_agent, answer: o.note })
        }
        Err(e) if e.downcast_ref::<Refusal>().is_some() => {
            let body = paragraphs(&[Some(&e.to_string()), Some(&decide::options_text(t, pending))]);
            answer(ctx, origin, &body, msg_ref, true).await?;
            store::inbound_finish(&ctx.db, msg_ref, "failed", Some(&e.to_string())).await?;
            Ok(Outcome::Refused { answer: body })
        }
        Err(e) => Err(e),
    }
}

/// The interpreter did not understand the message: its question (one plain
/// line that passed the secret guard) or the fixed `unclear` text, then
/// what each run waits for and what each option does.
#[allow(clippy::too_many_arguments)]
async fn unclear(
    ctx: &Ctx,
    origin: &Origin,
    pending: &[decide::Pending],
    approvals: &[decide::ApprovalPending],
    question: Option<String>,
    late: Option<String>,
    text: &str,
    msg_ref: &str,
) -> Result<Outcome> {
    let t = &ctx.cfg.texts;
    let mut asked = question.and_then(|q| decide::clean_question(&q, decide::MAX_QUESTION_CHARS));
    if let Some(q) = &asked {
        if let Verdict::Hit(cats) = ctx.guard.scan(q).await {
            tracing::warn!(msg = %msg_ref, ?cats, "work: the interpreter's question was dropped by the secret guard");
            asked = None;
        }
    }
    let head = asked.unwrap_or_else(|| t.unclear.clone());
    let body = paragraphs(&[late.as_deref(), Some(&head), Some(&options_all(ctx, pending, approvals))]);
    if let Some(n) = origin.run() {
        keep_message(ctx, origin, n, text, msg_ref).await?;
    }
    answer(ctx, origin, &body, msg_ref, true).await?;
    store::inbound_finish(&ctx.db, msg_ref, "applied", None).await?;
    Ok(Outcome::Unclear { answer: body })
}

// ── approval requests (ADR-040) ──────────────────────────────────────────

/// The open approval requests a DM message is read with: only for the
/// operator's DM, only while approvals are on. Code-built lines only.
async fn approval_pending(ctx: &Ctx, origin: &Origin) -> Result<Vec<decide::ApprovalPending>> {
    if !ctx.approvals.enabled || !matches!(origin, Origin::Dm { .. }) {
        return Ok(Vec::new());
    }
    if !ctx.ws.join(crate::approvals::APPROVALS_DB_PATH).exists() {
        return Ok(Vec::new());
    }
    let ep = crate::approvals::epoch::current(&ctx.ws)?;
    let pool = crate::approvals::store::open(&ctx.ws).await?;
    crate::approvals::store::close_due(&pool, &ep.token).await?;
    let rows = crate::approvals::store::open_requests(&pool, &ep.token).await?;
    pool.close().await;
    Ok(rows
        .into_iter()
        .map(|r| decide::ApprovalPending {
            request: r.id,
            dashboard_only: crate::approvals::identity::allow_needs_dashboard(&r.tool),
            agent: r.agent,
            what: r.what,
            action_hash: r.action_hash,
        })
        .collect())
}

/// The option list for the runs and the open approval requests.
fn options_all(ctx: &Ctx, pending: &[decide::Pending], approvals: &[decide::ApprovalPending]) -> String {
    let t = &ctx.cfg.texts;
    if approvals.is_empty() {
        return decide::options_text(t, pending);
    }
    let mut parts = Vec::new();
    if !pending.is_empty() {
        parts.push(decide::options_text(t, pending));
    }
    let mut lines = vec![ctx.approvals.texts.options_header.clone()];
    lines.extend(decide::approval_options(&ctx.approvals.texts, approvals));
    if pending.is_empty() {
        lines.push(t.options_footer.clone());
    }
    parts.push(lines.join("\n"));
    parts.join("\n\n")
}

/// The interpreter read an answer to approval request `request`. It runs
/// only for a request of the list, bound to the hash the list showed.
/// ADR-036's confirmation rules apply: an answer from a voice note or a
/// forwarded message, and a request the operator did not name while
/// several wait, are confirmed first.
#[allow(clippy::too_many_arguments)]
async fn approval_decided(
    ctx: &Ctx,
    origin: &Origin,
    pending: &[decide::Pending],
    approvals: &[decide::ApprovalPending],
    request: i64,
    allow: bool,
    typed: bool,
    text: &str,
    msg_ref: &str,
) -> Result<Outcome> {
    let a_texts = &ctx.approvals.texts;
    let Some(a) = approvals.iter().find(|a| a.request == request) else {
        let refused = fill(&a_texts.not_open, &[("n", &request.to_string())]);
        let body = paragraphs(&[Some(&refused), Some(&options_all(ctx, pending, approvals))]);
        answer(ctx, origin, &body, msg_ref, true).await?;
        store::inbound_finish(&ctx.db, msg_ref, "failed", Some(&format!("approval request #{request} is not open"))).await?;
        return Ok(Outcome::Refused { answer: body });
    };
    // A publication is allowed only where its diff is shown (review N2):
    // a WhatsApp "allow" is refused with the dashboard link, before any
    // confirmation question.
    if allow && a.dashboard_only {
        let link = crate::approvals::route::request_link(ctx.public_url.as_deref(), request);
        let body = fill(&a_texts.dashboard_only, &[("n", &request.to_string()), ("link", &link)]);
        answer(ctx, origin, &body, msg_ref, false).await?;
        store::inbound_finish(&ctx.db, msg_ref, "failed", Some(&format!("approval request #{request} can be allowed only on the dashboard"))).await?;
        return Ok(Outcome::Refused { answer: body });
    }
    // Named only when the number cannot also be a run's (review M4); and
    // "several wait" counts the runs and the requests together, so a bare
    // "approve" meant for a plan is never run as an approval unconfirmed.
    let confirm = approval_needs_confirmation(text, request, typed, pending, approvals);
    if !confirm {
        return run_approval(ctx, origin, request, allow, &a.action_hash, msg_ref).await;
    }
    let link = crate::approvals::route::request_link(ctx.public_url.as_deref(), request);
    let template = if allow { &a_texts.confirm_allow } else { &a_texts.confirm_deny };
    let question = crate::work::one_line(&crate::work::fill_once(
        template,
        &[("n", &request.to_string()), ("agent", &a.agent), ("what", &a.what), ("link", &link)],
    ));
    answer(ctx, origin, &question, msg_ref, true).await?;
    let expires =
        (chrono::Utc::now() + chrono::Duration::minutes(CONFIRMATION_MINUTES)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    store::ask_confirmation(
        &ctx.db,
        &store::NewConfirmation {
            scope: &origin.scope(),
            run_id: None,
            approval_id: Some(request),
            action_hash: Some(&a.action_hash),
            decision: if allow { "allow" } else { "deny" },
            plan_version: None,
            hold_hash: None,
            question: &question,
            asked_by: msg_ref,
            expires_at: &expires,
            epoch: epoch(ctx)?,
            arrival_id: None,
        },
    )
    .await?;
    Ok(Outcome::Asked { run: 0, question })
}

/// ADR-036's confirmation rule for an approval answer read by the
/// interpreter: a voice note or a forward, a request that was not named
/// unambiguously while anything else waits, and a number that is also a
/// run's are confirmed first.
pub(crate) fn approval_needs_confirmation(
    text: &str,
    request: i64,
    typed: bool,
    pending: &[decide::Pending],
    approvals: &[decide::ApprovalPending],
) -> bool {
    let clash = pending.iter().any(|p| p.run == request);
    let named = decide::names_number(text, request) && !clash;
    let waiting = pending.len() + approvals.len();
    !typed || clash || (!named && waiting > 1)
}

/// Apply the operator's answer to approval request `request`, bound to
/// `hash`, then type it into the waiting session.
async fn run_approval(ctx: &Ctx, origin: &Origin, request: i64, allow: bool, hash: &str, msg_ref: &str) -> Result<Outcome> {
    use crate::approvals::store as ast;
    let ep = crate::approvals::epoch::current(&ctx.ws)?;
    let pool = ast::open(&ctx.ws).await?;
    let d = ast::Decision { allow, expected_hash: Some(hash), via: origin.via(), cause: msg_ref, notify: true, chat_session: None };
    let result = ast::decide(&pool, &ep.token, &ctx.approvals, request, &d).await?;
    let n = request.to_string();
    let t = &ctx.approvals.texts;
    let outcome = match result {
        Ok(r) => {
            let body = if allow {
                fill(&t.allowed, &[("n", &n), ("minutes", &ctx.approvals.grant_minutes.to_string())])
            } else {
                fill(&t.denied, &[("n", &n)])
            };
            answer(ctx, origin, &body, msg_ref, false).await?;
            store::inbound_finish(&ctx.db, msg_ref, "applied", None).await?;
            if let Err(e) = crate::approvals::route::deliver(&ctx.ws, &pool, &ctx.approvals, &r).await {
                tracing::warn!(request, err = %format!("{e:#}"), "approvals: typing the decision now failed; the tick retries");
            }
            Outcome::Approval { request, allow, answer: body }
        }
        Err(ast::NotDecided::DashboardOnly) => {
            let link = crate::approvals::route::request_link(ctx.public_url.as_deref(), request);
            let body = fill(&t.dashboard_only, &[("n", &n), ("link", &link)]);
            answer(ctx, origin, &body, msg_ref, false).await?;
            store::inbound_finish(&ctx.db, msg_ref, "failed", Some(&ast::NotDecided::DashboardOnly.to_string())).await?;
            Outcome::Refused { answer: body }
        }
        Err(why) => {
            let body = fill(&t.not_open, &[("n", &n)]);
            answer(ctx, origin, &body, msg_ref, false).await?;
            store::inbound_finish(&ctx.db, msg_ref, "failed", Some(&why.to_string())).await?;
            Outcome::Refused { answer: body }
        }
    };
    pool.close().await;
    Ok(outcome)
}

// ── operator actions ─────────────────────────────────────────────────────

/// The text every command or route that changes a run answers while the
/// pipeline is off (review P2-01). Reading runs keeps working.
pub const PIPELINE_OFF: &str = "The work pipeline is off ([work] enabled = false); nothing was changed.";

/// Refuse a change to a run while the pipeline is off.
fn pipeline_on(ctx: &Ctx) -> Result<()> {
    if ctx.cfg.enabled {
        Ok(())
    } else {
        refuse(PIPELINE_OFF.into())
    }
}

fn refuse<T>(msg: String) -> Result<T> {
    Err(anyhow::Error::new(Refusal(msg)))
}

/// Approve the run's latest plan. `version` is the plan the operator
/// read; it must be the latest. Refused while a lead turn runs (its reply
/// may replace the plan) and when there is no plan.
pub async fn approve_plan(ctx: &Ctx, n: i64, version: Option<u32>, via: &str) -> Result<Run> {
    approve_plan_caused(ctx, n, version, via, None).await
}

async fn approve_plan_caused(ctx: &Ctx, n: i64, version: Option<u32>, via: &str, cause: Option<&str>) -> Result<Run> {
    pipeline_on(ctx)?;
    let run = store::run(&ctx.db, n).await?;
    // Every approval names the version the operator read; there is no
    // default to the latest (review P3-02).
    if version.is_none() {
        return refuse(format!(
            "Name the plan version you read: the latest plan of #{n} is v{v}. Read it with `nucleus work show {n}`, \
             then approve with `nucleus work approve-plan {n} --version {v}`.",
            v = run.plan_version
        ));
    }
    run_states::approve(ctx, &run, version, via, cause).await
}

/// What an operator message from the dashboard or the CLI did.
#[derive(Debug, Clone)]
pub struct ReplyOutcome {
    pub run: Run,
    /// The lead reads the message at its next turn (now, or after the
    /// release of a run held in planning).
    pub reaches_agent: bool,
    /// Why no agent reads it: the run is not in planning. `None` when one
    /// does.
    pub note: Option<String>,
}

/// A discussion message, kept in the run's thread in every stage: from the
/// CLI (which keeps explicit decision commands and never interprets text),
/// or from the dashboard when nothing waits for the operator
/// ([`dashboard_message`]). In planning (or while held in planning) the
/// lead reads it at its next turn; in building it is a change request; in
/// any other state it is saved and the outcome says that no agent reads it.
/// It is not sent to WhatsApp.
pub async fn reply(ctx: &Ctx, n: i64, text: &str, via: &str) -> Result<ReplyOutcome> {
    pipeline_on(ctx)?;
    let text = reply_text(text)?;
    let run = store::run(&ctx.db, n).await?;
    run_states::message(ctx, &run, text, via, None, None).await
}

/// An operator message from the dashboard or the CLI, trimmed; refused when
/// empty or longer than 8000 characters.
fn reply_text(text: &str) -> Result<&str> {
    let text = text.trim();
    if text.is_empty() {
        return refuse("The message is empty.".into());
    }
    if text.chars().count() > 8_000 {
        return refuse("The message is longer than 8000 characters.".into());
    }
    Ok(text)
}

/// Stop a run: cancel its running task and close it.
pub async fn cancel(ctx: &Ctx, n: i64, via: &str) -> Result<Run> {
    cancel_caused(ctx, n, via, None).await
}

async fn cancel_caused(ctx: &Ctx, n: i64, via: &str, cause: Option<&str>) -> Result<Run> {
    pipeline_on(ctx)?;
    // The same per-run lock the tick's steps hold (review P10-01): a step
    // and a cancel never interleave.
    let mut lock = None;
    for _ in 0..60 {
        if let Some(l) = try_lock(&ctx.ws, &run_lock_name(n))? {
            lock = Some(l);
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let Some(_lock) = lock else {
        return refuse(format!("#{n} is in a step that has not ended; cancel it again in a minute."));
    };
    let run = store::run(&ctx.db, n).await?;
    run_states::cancel(ctx, &run, via, cause).await
}

/// Resume a failed or blocked run in the state it stopped in.
pub async fn retry(ctx: &Ctx, n: i64, via: &str) -> Result<Run> {
    pipeline_on(ctx)?;
    let run = store::run(&ctx.db, n).await?;
    run_states::retry(ctx, &run, via).await
}

/// Release a run held for hidden content: it continues at the stage it
/// was held in, and its briefs say that the operator released the hidden
/// content. `hold` is the hold the operator reviewed: the full fingerprint
/// (the dashboard, and a WhatsApp decision bound to the hold its list
/// showed) or its short code (CLI `--hold`). It must name the current hold; this is checked before the live
/// read and again in the transaction that changes the stage, so a release
/// of an earlier hold never releases a later one. The issue is then read
/// again: when it or a comment the run uses changed since the findings
/// were computed, the release is refused and the run goes stale.
pub async fn release(ctx: &Ctx, n: i64, hold: Option<&str>, via: &str) -> Result<Run> {
    release_caused(ctx, n, hold, via, None).await
}

async fn release_caused(ctx: &Ctx, n: i64, hold: Option<&str>, via: &str, cause: Option<&str>) -> Result<Run> {
    pipeline_on(ctx)?;
    let run = store::run(&ctx.db, n).await?;
    if run.run_state() != Some(RS::Held) {
        return refuse(format!("Item #{n} is not held (it is {}); there is nothing to release.", run.stage));
    }
    let (Some(shown), Some(held_in)) = (run.hold_hash.clone(), run.hold_stage.as_deref().and_then(RS::parse)) else {
        return refuse(format!("Item #{n} has no record of what it was held for; cancel it and add the label again."));
    };
    let code = hidden::hold_code(&shown).to_string();
    match hold {
        None => {
            return refuse(format!(
                "Item #{n}: name the hold you reviewed. Its current code is {code}; read the findings on the dashboard \
                 or with `nucleus work show {n} --hidden` first."
            ))
        }
        Some(h) if !hidden::names_hold(h, &shown) => {
            return refuse(format!(
                "Item #{n} was not released: {h:?} is not its current hold. The item was held again since; its current \
                 code is {code}. Read the new findings, then release with that code."
            ))
        }
        Some(_) => {}
    }
    let d = match live_gate(ctx, &run, "the release", None).await? {
        Gate::Pass { discussion, .. } => discussion,
        Gate::Stopped | Gate::Changed => {
            let now = store::run(&ctx.db, n).await?;
            return refuse(format!(
                "Item #{n} was not released: {}. It is {} now.",
                now.stale_reason.or(now.error).unwrap_or_else(|| "its source changed".into()),
                now.stage
            ));
        }
    };
    let (title, body) = revision_text(&run);
    if hidden::fingerprint(&hidden::scan_revision(title, body, &d.trusted)) != shown {
        let why = "the issue or a comment it uses changed after the hidden content was shown; the release was refused";
        stop_by_source(ctx, &run, SourceStop::TextChanged, why).await?;
        return refuse(format!("Item #{n} was not released: {why}. It is stale now."));
    }
    let moved = store::release_run(
        &ctx.db,
        n,
        RE::Released { held_in },
        &format!("released via {via} (hold {code})"),
        vec![
            ("released_hash", shown.clone().into()),
            ("released_at", crate::timestamp::now().into()),
            ("released_via", via.into()),
        ],
        cause,
        &shown,
    )
    .await?;
    if !moved {
        return refuse(format!("Item #{n} changed while releasing (held again or stopped); look at it again."));
    }
    let run = store::run(&ctx.db, n).await?;
    note(ctx, n, &fill_run(&ctx.cfg.texts.item_released, &run_vars(ctx, &run), &[("via", via), ("code", &code)]), None)
        .await?;
    tracing::info!(run = n, via, "work: held item released");
    Ok(run)
}

async fn stop_task(ctx: &Ctx, run: &Run) {
    if let Some(t) = &run.current_task_id {
        if let Ok(task) = tasks::get(&ctx.tasks_db, t, &Scope::Operator).await {
            if !task.status().is_terminal() {
                if let Err(e) = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, t, &Scope::Operator).await {
                    tracing::warn!(run = run.id, err = %format!("{e:#}"), "work: cancelling the item's task failed");
                }
            }
        }
    }
}

// ── run steps ───────────────────────────────────────────────────────────

fn run_vars(ctx: &Ctx, run: &Run) -> Vec<(&'static str, String)> {
    vec![
        ("n", run.id.to_string()),
        ("title", run.title.clone()),
        ("stage", run.stage.clone()),
        ("version", run.plan_version.to_string()),
        ("pr_url", run.pr_url.clone().unwrap_or_default()),
        ("error", run.error.clone().unwrap_or_default()),
        ("classification", run.classification.clone().unwrap_or_default()),
        ("failed_in", run.failed_stage.clone().unwrap_or_default()),
        ("label", ctx.cfg.label.clone()),
    ]
}

fn fill_run(template: &str, vars: &[(&'static str, String)], extra: &[(&str, &str)]) -> String {
    let mut all: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
    all.extend_from_slice(extra);
    fill(template, &all)
}

fn fill_vars(template: &str, vars: &[(&'static str, String)]) -> String {
    fill_run(template, vars, &[])
}

/// A message from Nucleus in the run's thread (the dashboard), with the
/// short `notice` it sends to the operator's WhatsApp DM (`None`: nothing).
async fn note(ctx: &Ctx, n: i64, text: &str, notice: Option<Notice>) -> Result<()> {
    store::add_message(
        &ctx.db,
        n,
        NewMessage { author: "nucleus", via: "pipeline", body: text, external_ref: None, pending_agent: false, notice },
    )
    .await?;
    Ok(())
}

/// `note` with a dedup reference, for notes a crashed step could repeat.
async fn note_once(ctx: &Ctx, n: i64, text: &str, external_ref: &str, notice: Option<Notice>) -> Result<()> {
    store::add_message(
        &ctx.db,
        n,
        NewMessage { author: "nucleus", via: "pipeline", body: text, external_ref: Some(external_ref), pending_agent: false, notice },
    )
    .await?;
    Ok(())
}

fn event_ref(ev: &Event) -> String {
    ev.external_id.clone()
}

/// A change at the source of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SourceStop {
    /// The issue was closed.
    Closed,
    /// The gate label was removed.
    LabelRemoved,
    /// The issue text, a comment the run used, or the label event changed.
    TextChanged,
}

/// The source changed under `run` (read live or from the stored event).
/// Before publishing the run stops (closed, cancelled or stale) and its
/// running task is cancelled; its items' builders stop when the finished
/// run is reconciled. In publishing nothing more is published: the run is
/// blocked with the reason, and the operator cancels it. A run in review or
/// later is not moved by its source.
async fn stop_by_source(ctx: &Ctx, run: &Run, stop: SourceStop, why: &str) -> Result<()> {
    let Some(from) = run.run_state() else { bail!("run #{} has an unknown state {:?}", run.id, run.stage) };
    if from == RS::Publishing {
        return run::refuse_publish(ctx, run, &format!("source-changed: {why}; nothing more is published")).await;
    }
    let (ev, text) = match stop {
        SourceStop::Closed => (RE::SourceClosed, &ctx.cfg.texts.item_closed),
        SourceStop::LabelRemoved => (RE::LabelRemoved, &ctx.cfg.texts.item_cancelled),
        SourceStop::TextChanged => (RE::TextChanged, &ctx.cfg.texts.item_stale),
    };
    if run_state::run_transition(from, &ev, Who::Code).is_err() {
        return Ok(());
    }
    stop_task(ctx, run).await;
    let mut set = vec![("current_task_id", Val::Text(None)), ("error", why.into())];
    if stop == SourceStop::TextChanged {
        set.push(("stale_reason", why.into()));
    }
    if store::advance_run(&ctx.db, run.id, from, ev, Who::Code, why, set, None).await? {
        tracing::warn!(run = run.id, why, "work: the run's source changed");
        let it = store::run(&ctx.db, run.id).await?;
        note(ctx, run.id, &fill_vars(text, &run_vars(ctx, &it)), None).await?;
    }
    Ok(())
}

/// The stored event (what the last poll saw) no longer matches the run:
/// closed, the gate label removed, or the bound text edited. Checked before
/// every step of a run that is not in review or finished; the live source
/// is read again before every agent start and every write.
pub(super) async fn stored_source_moved(ctx: &Ctx, run: &Run) -> Result<bool> {
    let ev = store::event(&ctx.db, run.event_id).await?;
    let stop = if ev.state == "closed" {
        Some((SourceStop::Closed, "the issue was closed at its source".to_string()))
    } else if !ev.accepted {
        Some((SourceStop::LabelRemoved, "the gate label was removed".to_string()))
    } else {
        revision_mismatch(run, &ev.title, &ev.body).map(|why| (SourceStop::TextChanged, why))
    };
    match stop {
        Some((stop, why)) => {
            stop_by_source(ctx, run, stop, &why).await?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// The goal of a run for an agent's brief, read just before the agent
/// starts (Rule 14): the issue is read live ([`live_gate`]) and, unless
/// the operator typed the goal, the hidden-content check runs on the bound title, body and
/// the collaborator comments the brief will carry ([`hold_check`]).
/// Returns the goal and what the read saw (the next read before the start
/// must see the same, [`source_unchanged`]); `None` when the run stopped,
/// was held, or its source changed.
pub(super) async fn agent_source(ctx: &Ctx, run: &Run, what: &str) -> Result<Option<(briefs::Goal, Revision)>> {
    let ev = store::event(&ctx.db, run.event_id).await?;
    let (discussion, rev) = match live_gate(ctx, run, what, None).await? {
        Gate::Pass { discussion, rev } => (discussion, rev),
        Gate::Stopped | Gate::Changed => return Ok(None),
    };
    if ev.source == TERMINAL_SOURCE {
        // The operator's own goal (a run started from the terminal): there
        // is no issue text.
        return Ok(Some((briefs::Goal::Operator(ev.body.clone()), rev)));
    }
    // An issue, or an event a script emitted: text the operator did not
    // type.
    if !hold_check(ctx, run, &discussion).await? {
        return Ok(None);
    }
    Ok(Some((briefs::Goal::Issue { event: Box::new(ev), discussion }, rev)))
}

/// The goal of a run for a reviewer's brief (the run's reviewer, the
/// independent review of a merge), after a live read of the issue: the
/// bound title and body inside the data fence, without the comments. The
/// hidden-content check runs on that input as before every other agent
/// start (review P11-08): a finding holds the run and no reviewer starts.
pub(super) async fn review_source(ctx: &Ctx, run: &Run, what: &str) -> Result<Option<(briefs::Goal, Revision)>> {
    let ev = store::event(&ctx.db, run.event_id).await?;
    let rev = match live_gate(ctx, run, what, None).await? {
        Gate::Pass { rev, .. } => rev,
        Gate::Stopped | Gate::Changed => return Ok(None),
    };
    if ev.source == TERMINAL_SOURCE {
        return Ok(Some((briefs::Goal::Operator(ev.body.clone()), rev)));
    }
    let discussion = Discussion::default();
    if !hold_check(ctx, run, &discussion).await? {
        return Ok(None);
    }
    Ok(Some((briefs::Goal::Issue { event: Box::new(ev), discussion }, rev)))
}

/// The last read before an agent start or a write: the source must be what
/// the first read saw ([`agent_source`], `first_read!`). The authorization
/// point. False when the run stopped or the source changed (the step waits
/// for the next tick).
pub(super) async fn source_unchanged(ctx: &Ctx, run: &Run, what: &str, first: &Revision) -> Result<bool> {
    Ok(match live_gate(ctx, run, what, Some(first)).await? {
        Gate::Pass { .. } => true,
        Gate::Stopped => false,
        Gate::Changed => {
            source_moved(ctx, run, what).await?;
            false
        }
    })
}

/// Cancel the tasks of the old stages that were running when migration 25
/// moved their runs onto the run states (`migrated_tasks`). A claim (a task
/// slot claimed before its task was recorded) cancels the tasks created
/// under it.
async fn cancel_migrated_tasks(ctx: &Ctx) -> Result<()> {
    for (task, run) in store::v25::pending_cancels(&ctx.db).await? {
        let ids: Vec<String> = if task.starts_with(store::CLAIM_PREFIX) {
            sqlx::query_scalar("SELECT task_id FROM task_links WHERE rel = 'claim' AND target = ?1").bind(&task).fetch_all(&ctx.tasks_db).await?
        } else {
            vec![task.clone()]
        };
        for id in ids {
            if let Ok(t) = tasks::get(&ctx.tasks_db, &id, &Scope::Operator).await {
                if !t.status().is_terminal() {
                    tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, &id, &Scope::Operator).await?;
                    tracing::info!(run, task = id, "work: a task of the old stages was cancelled after migration 25");
                }
            }
        }
        store::v25::mark_cancelled(&ctx.db, &task).await?;
    }
    Ok(())
}

/// Why `title`/`body` do not match the revision the run is bound to.
fn revision_mismatch(run: &Run, title: &str, body: &str) -> Option<String> {
    match run.revision_hash.as_deref() {
        None => Some("the item is bound to no revision of its issue".into()),
        Some(h) if h != super::event::revision_hash(title, body) => {
            Some("the issue title or body changed after the gate was satisfied".into())
        }
        Some(_) => None,
    }
}

/// The title and body the run is bound to.
fn revision_text(run: &Run) -> (&str, &str) {
    (run.rev_title.as_deref().unwrap_or(&run.title), run.rev_body.as_deref().unwrap_or(""))
}

/// The hidden-content check, run before every agent start of an issue run
/// (and before its clone): scan the bound title and body and the comments
/// the brief uses.
/// Returns `true` when the step may go on: the hold is off, nothing is
/// hidden, or the operator released exactly this hidden content. Otherwise
/// the run moves to `held` and the operator gets the findings; returns
/// `false`.
async fn hold_check(ctx: &Ctx, run: &Run, d: &Discussion) -> Result<bool> {
    if !ctx.cfg.hidden_content_hold {
        return Ok(true);
    }
    let (title, body) = revision_text(run);
    let found = hidden::scan_revision(title, body, &d.trusted);
    if found.findings.is_empty() {
        return Ok(true);
    }
    let fp = hidden::fingerprint(&found);
    if run.released_hash.as_deref() == Some(fp.as_str()) {
        return Ok(true);
    }
    hold(ctx, run, &found, &fp).await?;
    Ok(false)
}

/// Findings listed in the WhatsApp message; the dashboard and `nucleus
/// work show <n> --hidden` show all of them in full.
const HELD_MESSAGE_FINDINGS: usize = 3;

async fn hold(ctx: &Ctx, run: &Run, found: &hidden::Hold, fp: &str) -> Result<()> {
    let findings = &found.findings;
    let kinds = hidden::summary(findings);
    let set = vec![
        ("hold_json", Val::from(serde_json::to_string(found)?)),
        ("hold_hash", fp.into()),
        ("held_at", crate::timestamp::now().into()),
        ("hold_stage", run.stage.clone().into()),
    ];
    let Some(from) = run.run_state() else { bail!("run #{} has an unknown state {:?}", run.id, run.stage) };
    let code = hidden::hold_code(fp);
    let reason = format!("held (hold {code}): {} piece(s) of content GitHub's page does not show ({kinds})", findings.len());
    if store::advance_run(&ctx.db, run.id, from, RE::HiddenFound, Who::Code, &reason, set, None).await? {
        tracing::warn!(run = run.id, kinds, "work: item held for hidden content");
        let it = store::run(&ctx.db, run.id).await?;
        let mut lines: Vec<String> =
            findings.iter().take(HELD_MESSAGE_FINDINGS).map(|f| format!("- {}", hidden::describe(f, 80))).collect();
        if findings.len() > HELD_MESSAGE_FINDINGS {
            lines.push(format!("- … and {} more", findings.len() - HELD_MESSAGE_FINDINGS));
        }
        let text = fill_run(
            &ctx.cfg.texts.item_held,
            &run_vars(ctx, &it),
            &[("count", &findings.len().to_string()), ("kinds", &kinds), ("findings", &lines.join("\n")), ("code", code)],
        );
        let notice = stop_notice(ctx, &it, super::notice::StopReason::Hidden).await;
        note_once(ctx, run.id, &text, &format!("held:{}:{fp}", run.id), Some(notice)).await?;
    }
    Ok(())
}

/// What a live read of the source saw, beyond what the run is bound to:
/// two reads around a preparation must see the same revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Revision {
    updated_at: Option<String>,
    last_edited_at: Option<String>,
    label_event_id: Option<String>,
    /// (comment id, content hash) of every trusted comment.
    comments: Vec<(String, String)>,
}

/// The outcome of [`live_gate`].
enum Gate {
    /// The source matches the run; the verified discussion and what the
    /// read saw.
    Pass { discussion: Discussion, rev: Revision },
    /// The run was stopped (closed, cancelled or stale).
    Stopped,
    /// The source changed since the first read of this step (`expect`):
    /// nothing is done now; the step starts again at the next tick.
    Changed,
}

/// Read the source live around an irreversible step (`what`): the issue
/// must be open, carry the label from the same label event, set by an
/// account that is a collaborator now, with the bound title, body and
/// comments. A step reads twice: once before its preparation (mirror,
/// clone, import, scan) and once as its last step before the action, with
/// `expect` = the first read; any difference in the issue's `updated_at`,
/// `lastEditedAt`, label event or comments returns [`Gate::Changed`]. A
/// failed read is an error: the step does not run and is retried (fail
/// closed).
async fn live_gate(ctx: &Ctx, run: &Run, what: &str, expect: Option<&Revision>) -> Result<Gate> {
    let ev = store::event(&ctx.db, run.event_id).await?;
    let Some(a) = adapter_for(ctx, &ev) else {
        // No adapter (an operator-accepted event): the stored event is the
        // only record of the source.
        if ev.state != "open" {
            stop_by_source(ctx, run, SourceStop::Closed, "the event is closed").await?;
            return Ok(Gate::Stopped);
        }
        if !ev.accepted {
            stop_by_source(ctx, run, SourceStop::LabelRemoved, "the event is no longer accepted").await?;
            return Ok(Gate::Stopped);
        }
        if let Some(why) = revision_mismatch(run, &ev.title, &ev.body) {
            stop_by_source(ctx, run, SourceStop::TextChanged, &why).await?;
            return Ok(Gate::Stopped);
        }
        let rev = Revision { updated_at: ev.updated_at.clone(), last_edited_at: None, label_event_id: None, comments: vec![] };
        if expect.is_some_and(|e| *e != rev) {
            return Ok(Gate::Changed);
        }
        return Ok(Gate::Pass { discussion: Discussion::default(), rev });
    };
    let st = a.live_state(&ev).await.with_context(|| format!("reading the issue live before {what}"))?;
    if !st.open {
        stop_by_source(ctx, run, SourceStop::Closed, &format!("the issue was closed at its source (read before {what})")).await?;
        return Ok(Gate::Stopped);
    }
    if !st.accepted {
        stop_by_source(ctx, run, SourceStop::LabelRemoved, &format!("the gate label was removed (read before {what})")).await?;
        return Ok(Gate::Stopped);
    }
    let stale = if let Some(why) = revision_mismatch(run, &st.title, &st.body) {
        Some(why)
    } else {
        match &st.gate {
            None => Some("the timeline no longer shows who added the label".to_string()),
            Some(g) if Some(g.label_event_id.as_str()) != run.label_event_id.as_deref() => {
                Some("the label was removed and added again; a new item takes over".into())
            }
            Some(g) if !g.trusted => Some(format!("{} added the label and is no longer a collaborator", g.label_actor)),
            Some(_) => None,
        }
    };
    if let Some(why) = stale {
        stop_by_source(ctx, run, SourceStop::TextChanged, &format!("{why} (read before {what})")).await?;
        return Ok(Gate::Stopped);
    }
    let d = match bound_discussion(ctx, run, &ev).await? {
        Ok(d) => d,
        Err(why) => {
            stop_by_source(ctx, run, SourceStop::TextChanged, &format!("{why} (read before {what})")).await?;
            return Ok(Gate::Stopped);
        }
    };
    let rev = Revision {
        updated_at: st.updated_at.clone(),
        last_edited_at: st.last_edited_at.clone(),
        label_event_id: st.gate.as_ref().map(|g| g.label_event_id.clone()),
        comments: d.trusted.iter().map(|c| (c.id.clone(), super::event::comment_hash(&c.body))).collect(),
    };
    if expect.is_some_and(|e| *e != rev) {
        return Ok(Gate::Changed);
    }
    Ok(Gate::Pass { discussion: d, rev })
}

/// The source changed while a step prepared: the step waits for the next
/// tick, which reads it again from the start.
async fn source_moved(ctx: &Ctx, run: &Run, what: &str) -> Result<()> {
    let why = format!("the issue changed while Nucleus prepared {what}; it is read again at the next tick");
    tracing::info!(run = run.id, why, "work: step postponed");
    if let Some(s) = run.run_state() {
        store::update_run_in(&ctx.db, run.id, s, vec![("error", why.into())]).await?;
    }
    Ok(())
}

/// The first of a step's two live reads.
macro_rules! first_read {
    ($ctx:expr, $run:expr, $what:expr) => {
        match live_gate($ctx, $run, $what, None).await? {
            Gate::Pass { rev, .. } => rev,
            Gate::Stopped | Gate::Changed => return Ok(()),
        }
    };
}

fn repo_cfg<'a>(ctx: &'a Ctx, run: &Run) -> Result<&'a WorkRepo> {
    ctx.cfg
        .repo(&run.repo)
        .ok_or_else(|| anyhow::Error::new(Fatal(format!("{} is no longer in [[work.repos]]", run.repo))))
}

fn clones_dir(ctx: &Ctx) -> Result<PathBuf> {
    let wd = ctx.cfg.clones_dir_path();
    git::check_clones_dir(&wd, &ctx.ws).map_err(|e| anyhow::Error::new(Fatal(format!("{e:#}"))))?;
    Ok(wd)
}

/// The state of the run's current stage task.
enum TaskState {
    None,
    Running,
    Done { id: String, result: String },
    Ended { id: String, why: String },
    /// The task's recorded choice could not start as recorded (review
    /// C2-01, C2-04): not an answer and not a failure of the run; the next
    /// dispatch makes a new choice.
    Refused { id: String, why: String },
    /// An install stopped the task's worker (ADR-049 C1 fix round M2): the
    /// step starts again; no attempt or refusal is counted.
    StoppedByInstall { id: String },
}

/// Record how a dispatched task ended in its `level_choices` row (review
/// C2-01, C2-05, C2-09): the outcome, the model that answered, and an
/// answered model outside its provider's `allowed` list for an entry
/// without `model`. Returns the refusal the task's error names, if any.
pub(super) async fn settle_task_choice(ctx: &Ctx, t: &tasks::Task) -> Result<Option<crate::models::ChoiceRefusal>> {
    let refusal = match t.status() {
        TaskStatus::Queued | TaskStatus::Running | TaskStatus::Done => None,
        _ => crate::models::ChoiceRefusal::of(t.error.as_deref().unwrap_or_default()),
    };
    let outcome = match (t.status(), refusal) {
        (TaskStatus::Queued | TaskStatus::Running, _) => None,
        (_, Some(r)) => Some(r.as_str()),
        (TaskStatus::Done, None) => Some("done"),
        // Package S3: the session never started (the send gate).
        _ if t.error.as_deref() == Some(tasks::INTERRUPTED_BY_SEND_GATE) => Some("waited"),
        _ => Some("ended"),
    };
    let answered: Option<String> =
        sqlx::query_scalar("SELECT answered_model FROM tasks WHERE id = ?1").bind(&t.id).fetch_optional(&ctx.tasks_db).await?.flatten();
    if outcome.is_none() && answered.is_none() {
        return Ok(None);
    }
    store::settle_choice(&ctx.db, &t.id, outcome, answered.as_deref()).await?;
    if let (Some(m), Some((Some(provider), recorded))) = (&answered, store::choice_of_task(&ctx.db, &t.id).await?) {
        if recorded == crate::models::DEFAULT_MODEL {
            if let Ok(table) = crate::models::table_at(&ctx.ws) {
                if crate::models::allowed_of(&table, &provider).is_some_and(|a| !a.iter().any(|x| x == m)) {
                    store::record_unlisted_model(&ctx.db, m, &provider, &t.id).await?;
                }
            }
        }
    }
    Ok(refusal)
}

async fn task_state(ctx: &Ctx, run: &Run) -> Result<TaskState> {
    let Some(id) = &run.current_task_id else { return Ok(TaskState::None) };
    // Another process claimed the slot and is creating its task; a claim
    // left by a crash is cleared after a while and the step starts again.
    if let Some(age) = store::claim_age_secs(id) {
        if age > store::CLAIM_STALE_SECS {
            store::release_claim(&ctx.db, run.id, id).await?;
            return Ok(TaskState::Running);
        }
        return Ok(TaskState::Running);
    }
    let t = match tasks::get(&ctx.tasks_db, id, &Scope::Operator).await {
        Ok(t) => t,
        Err(_) => return Ok(TaskState::Ended { id: id.clone(), why: "the task is missing from the ledger".into() }),
    };
    let refusal = settle_task_choice(ctx, &t).await?;
    Ok(match t.status() {
        TaskStatus::Queued | TaskStatus::Running => TaskState::Running,
        _ if refusal.is_some() => TaskState::Refused { id: t.id.clone(), why: t.error.clone().unwrap_or_default() },
        TaskStatus::Done => TaskState::Done { id: t.id.clone(), result: t.result.clone().unwrap_or_default() },
        // An install or the send gate (package S3): the step starts again.
        _ if tasks::ended_to_restart(&t) => TaskState::StoppedByInstall { id: t.id.clone() },
        s => TaskState::Ended {
            id: t.id.clone(),
            why: format!("the task {} ended as {}: {}", t.short_id(), s.as_str(), t.error.as_deref().unwrap_or("no reason")),
        },
    })
}

/// The runner and model for a run session of `level` (ADR-049 C2): the
/// workspace's table of models (`[models]` in `nucleus.toml`) over the
/// sessions each provider runs now, without the entries whose model could
/// not start for this session slot (`role`, the run, the item; review
/// C2-01). Made at dispatch; the task's links record it and the worker
/// starts exactly it. `None`: the session waits for a later tick, because
/// every provider left is at its session limit, or because no entry is
/// left (then `choice_waits` holds it for the needs-you line).
pub(super) async fn choose_session(
    ctx: &Ctx,
    run_id: i64,
    item_id: Option<i64>,
    role: store::ChoiceRole,
    level: &str,
) -> Result<Option<crate::models::Choice>> {
    let table = crate::models::table_at(&ctx.ws)?;
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT l.target, COUNT(*) FROM task_links l JOIN tasks t ON t.id = l.task_id
          WHERE l.rel = ?1 AND t.origin = 'pipeline' AND t.requested_by = 'pipeline' AND t.status IN ('queued','running') GROUP BY l.target",
    )
    .bind(crate::models::PROVIDER_LINK)
    .fetch_all(&ctx.tasks_db)
    .await?;
    let guard_level = if role == store::ChoiceRole::Reviewer { "hard" } else { level };
    let guard = session_guard(ctx, run_id, item_id, role, &table, guard_level).await?;
    let outside_goal = restrict_windowless_for_run(&ctx.ws, &ctx.db, run_id).await?;
    let facts = crate::models::Facts { sessions: rows.into_iter().map(|(p, n)| (p, n.max(0) as u32)).collect(), guard, outside_goal };
    let skip = store::skipped_choices(&ctx.db, run_id, item_id, role).await?;
    // The reviewer is not the vendor that built, when the table allows it
    // (ADR-049 §3.3, C3): decided from the builders' recorded choices.
    let chosen = if role == store::ChoiceRole::Reviewer {
        let builders = store::builder_runners(&ctx.db, run_id).await?;
        crate::models::choose_reviewer(&table, &facts, &skip, &builders)
    } else {
        crate::models::choose(&table, level, &facts, &skip)
    };
    match chosen {
        crate::models::Chosen::Use(c) => {
            store::clear_choice_wait(&ctx.db, run_id, item_id, role).await?;
            if facts.guard.is_some() {
                store::clear_usage_wait(&ctx.db, run_id).await?;
            }
            Ok(Some(c))
        }
        crate::models::Chosen::Held(why) => {
            // ADR-049 C5: the session waits (an item stays `ready`, no task,
            // no attempt); one row per run carries the reason for the run
            // page and one needs-you line. No WhatsApp notice.
            tracing::info!(run = run_id, level, why, "work: the usage guard holds the session");
            let cause = match &facts.guard {
                Some(crate::usage::guard::Verdict::Unknown { cause, .. }) => cause.map(|c| c.as_str()),
                Some(crate::usage::guard::Verdict::PeriodUnclear { .. }) => Some(crate::usage::guard::ProbeCause::PeriodUnclear.as_str()),
                _ => None,
            };
            store::set_usage_wait(&ctx.db, run_id, &why, cause).await?;
            Ok(None)
        }
        crate::models::Chosen::Wait => {
            tracing::info!(level, "work: every provider of the level is at its session limit; the session waits");
            Ok(None)
        }
        crate::models::Chosen::UsedUp => {
            tracing::warn!(run = run_id, level, "work: no entry of the level can start for this session; it waits for the operator");
            if outside_goal {
                tracing::info!(run = run_id, level, reason = crate::models::OUTSIDE_GOAL_RESTRICTION);
            }
            store::set_choice_wait(&ctx.db, run_id, item_id, role, level).await?;
            Ok(None)
        }
    }
}

/// Whether this swarm run carries a goal from outside the operator's own words.
pub async fn restrict_windowless_for_run(ws: &Path, db: &SqlitePool, run_id: i64) -> Result<bool> {
    if !crate::config::load_swarm(ws)?.0.enabled {
        return Ok(false);
    }
    let event = store::event(db, store::run(db, run_id).await?.event_id).await?;
    Ok(event.source != TERMINAL_SOURCE || event.kind != "goal" || event.author.as_deref() != Some("operator"))
}

/// The usage guard's fact for a run session (ADR-049 §4.3, C5). Only run
/// sessions come here (ruling D5.4: the guard covers run tasks only). `None`
/// (not guarded) for the dispatches of a run that is already going (ruling
/// D5.3: it has an approved plan) that §4.3 lets continue: the lead's turns,
/// the reviewer and a resolve item's builder. Builders of plan and fix items
/// are guarded in every run. With no recent reading (ruling D5.2) the first
/// lead turn of a run may start: its session produces a reading.
///
/// C5 fix round (review C5-1): before deciding, the pending reading files
/// are stored (`usage::ingest_limits`); when the reading is still too old
/// and the level has a guarded entry, one usage probe runs
/// (`usage::guard::probe_if_due`, at most one per
/// `probe_interval_minutes`, never two at once) and the verdict is read
/// again; a probe that gave no reading names its cause.
pub(super) async fn session_guard(
    ctx: &Ctx,
    run_id: i64,
    item_id: Option<i64>,
    role: store::ChoiceRole,
    table: &crate::models::ModelsConfig,
    level: &str,
) -> Result<Option<crate::usage::guard::Verdict>> {
    let going = store::run(&ctx.db, run_id).await?.approved_version.is_some();
    match role {
        store::ChoiceRole::Reviewer => return Ok(None),
        store::ChoiceRole::Lead if going => return Ok(None),
        store::ChoiceRole::Builder => {
            if let Some(id) = item_id {
                if store::item(&ctx.db, id).await?.kind == "resolve" {
                    return Ok(None);
                }
            }
        }
        store::ChoiceRole::Lead => {}
    }
    if let Err(e) = crate::usage::ingest_limits(&ctx.ws).await {
        tracing::warn!(err = %format!("{e:#}"), "work: the limit readings were not stored before the guard's decision");
    }
    let (cfg, mut v) = crate::usage::guard::verdict_at(&ctx.ws, chrono::Utc::now()).await?;
    // Review C5R-2: a probe when there is no reading (at most one per
    // probe interval) or the share is over (at most one per hour); none while
    // the period is unclear.
    let probe_every = match v {
        crate::usage::guard::Verdict::Unknown { .. } => Some(cfg.probe_interval_minutes),
        crate::usage::guard::Verdict::Over { .. } => Some(crate::usage::guard::OVER_PROBE_INTERVAL_MINUTES),
        _ => None,
    };
    if matches!(v, crate::usage::guard::Verdict::Unknown { .. }) && role == store::ChoiceRole::Lead && !store::has_lead_choice(&ctx.db, run_id).await? {
        return Ok(None);
    }
    if let Some(every) = probe_every {
        if crate::models::level_has_guarded(table, level) {
            match crate::usage::guard::probe_if_due(&ctx.ws, &cfg, every, ctx.usage_probe.as_ref(), chrono::Utc::now()).await {
                Ok(crate::usage::guard::ProbeRun::Ran(_)) => v = crate::usage::guard::verdict_at(&ctx.ws, chrono::Utc::now()).await?.1,
                Ok(crate::usage::guard::ProbeRun::Skipped) => {}
                Err(e) => tracing::warn!(err = %format!("{e:#}"), "work: the usage probe failed"),
            }
        }
    }
    Ok(Some(v))
}

/// Whether run `run` was started for an intake arrival the model read
/// (review C11-06): its event is the operator event `intake:<arrival>` and
/// the arrival's assignment was decided by the model.
pub(super) async fn from_model_reading(ctx: &Ctx, run: &Run) -> Result<bool> {
    let ev = store::event(&ctx.db, run.event_id).await?;
    let Some(n) = ev.external_id.strip_prefix("intake:").and_then(|n| n.parse::<i64>().ok()).filter(|_| ev.source == TERMINAL_SOURCE) else {
        return Ok(false);
    };
    let db = crate::intake::store::open(&ctx.ws).await?;
    let a = crate::intake::store::assignment(&db, n).await;
    db.close().await;
    Ok(a?.is_some_and(|s| s.decided_by == "model"))
}

/// Another process claimed the run's task slot first: this step creates
/// nothing (review P2-02). Not a step error.
#[derive(Debug)]
pub(crate) struct SlotTaken;

impl std::fmt::Display for SlotTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another process started this run's task")
    }
}
impl std::error::Error for SlotTaken {}

fn agent_profiles(ctx: &Ctx) -> Result<Vec<crate::agents::profiles::Profile>> {
    let path = ctx.ws.join("agents.toml");
    let registry =
        if path.exists() { crate::agents::Registry::load_from(&path)? } else { crate::agents::Registry::default() };
    let repos: Vec<String> = ctx.cfg.repos.iter().map(|r| r.repo.clone()).collect();
    crate::agents::profiles::load(&ctx.ws, &registry, &repos)
}

/// [`agent_profiles`] from the private registry bytes whose hash was
/// checked (review M1): what decides where an engineer writes.
pub(crate) async fn trusted_agent_profiles(ctx: &Ctx, pool: &SqlitePool) -> Result<Vec<crate::agents::profiles::Profile>> {
    let path = ctx.ws.join("agents.toml");
    let registry =
        if path.exists() { crate::agents::Registry::load_from(&path)? } else { crate::agents::Registry::default() };
    let repos: Vec<String> = ctx.cfg.repos.iter().map(|r| r.repo.clone()).collect();
    crate::agents::trust::trusted_profiles(pool, &ctx.ws, &registry, &repos).await
}

/// The engineer of the run's repository, from the registry bytes whose
/// hash was checked (review L5), like every other path the registry
/// decides.
async fn run_engineer(ctx: &Ctx, run: &Run) -> Result<Option<crate::agents::profiles::Profile>> {
    let pool = crate::skill_learner::open(&ctx.ws).await?;
    let profiles = trusted_agent_profiles(ctx, &pool).await;
    pool.close().await;
    let profiles = profiles.context("loading the agent profiles (ADR-042)")?;
    Ok(crate::agents::profiles::engineer_for_repo(&profiles, &run.repo).cloned())
}

/// The agent a stage task runs as: the engineer of the run's repository,
/// with its knowledge appended to the worker's system prompt (ADR-042
/// §3.6), inside a data fence. Every pipeline repository has an engineer
/// (a retired one's repository runs without). An error (a broken private
/// registry, a knowledge file changed outside Nucleus, a directory of
/// another repository) fails the step: knowledge that code cannot vouch
/// for never reaches a worker.
async fn engineer_agent(ctx: &Ctx, run: &Run) -> Result<Option<tasks::TaskAgent>> {
    let Some(p) = run_engineer(ctx, run).await? else { return Ok(None) };
    let pool = crate::skill_learner::open(&ctx.ws).await?;
    // The accepted knowledge and, only here (the profile's own pipeline
    // sessions), its automatic knowledge (ADR-049 C10 fix round, C10-4).
    let k = crate::agents::trust::pipeline_knowledge(&ctx.ws, Some(&pool), &p).await;
    pool.close().await;
    let k = k?;
    let context = crate::agents::profiles::pipeline_context(&p, &k).unwrap_or_default();
    Ok(Some(tasks::TaskAgent { label: p.agent_label.clone(), context }))
}

/// Append the run's result to its engineer's work log once (ADR-042
/// §3.5): run, plan version, result, and the review comments of
/// collaborators on its pull request. The entry is recorded in work.db's
/// meta so it is written once per result, and retried on the next tick
/// when it fails.
async fn record_work_log(ctx: &Ctx, run: &Run) -> Result<()> {
    let result = match run.run_state() {
        Some(RS::Merged) => "merged",
        Some(RS::NotMerged) => "not_merged",
        _ => return Ok(()),
    };
    let key = format!("worklog:{}:{result}", run.id);
    if store::meta(&ctx.db, &key).await?.is_some() {
        return Ok(());
    }
    let Some(profile) = run_engineer(ctx, run).await? else {
        store::set_meta(&ctx.db, &key, "no-engineer").await?;
        return Ok(());
    };
    let mut comments = Vec::new();
    if let Some(url) = &run.pr_url {
        let number: u64 = pr_number(url).parse().with_context(|| format!("no pull request number in {url}"))?;
        let viewer = ctx.viewer().await?.to_string();
        let gate = ctx.cfg.repo(&run.repo).map(|r| github_adapter(ctx, r)).context("the item's repository is not configured")?;
        for c in github::pr_comments(&*ctx.gh, &run.repo, number).await? {
            // Nucleus's own comments are code-owned text; anyone who is not
            // a collaborator never reaches a profile (ADR-042 §3.7).
            if c.author.eq_ignore_ascii_case(&viewer) || !gate.is_collaborator(&c.author, true).await.unwrap_or(false) {
                continue;
            }
            comments.push(crate::agents::worklog::ReviewComment {
                author: c.author,
                body: c.body,
                kind: c.kind.to_string(),
                url: c.url,
                at: c.at,
            });
        }
    }
    let entry = crate::agents::worklog::WorkLogEntry {
        key: crate::agents::worklog::WorkLogEntry::key_for(run.id, result),
        at: crate::timestamp::now(),
        item: run.id,
        repo: run.repo.clone(),
        plan_version: run.approved_version,
        result: result.into(),
        pr_url: run.pr_url.clone(),
        tests: run.tests_status.clone(),
        classification: match &run.classification {
            Some(c) => Some(c.clone()),
            None => plan_classification(ctx, run).await,
        },
        review_comments: comments,
    };
    let pool = crate::skill_learner::open(&ctx.ws).await?;
    let appended = crate::agents::worklog::append(&pool, &ctx.ws, &profile, entry).await;
    pool.close().await;
    appended?;
    store::set_meta(&ctx.db, &key, &crate::timestamp::now()).await?;
    Ok(())
}

/// A run's classification for the work log when it has no stored one (a
/// run since ADR-049 P11, review P11-10): from its approved plan, its item
/// levels and its result mode (`2 items (hard, simple), draft_pr`).
async fn plan_classification(ctx: &Ctx, run: &Run) -> Option<String> {
    let json = store::plan_json(&ctx.db, run.id, run.approved_version?).await.ok().flatten()?;
    let plan: super::planning::Plan = serde_json::from_str(&json).ok()?;
    let levels: Vec<&str> = plan.items.iter().map(|i| i.level.as_str()).collect();
    let n = levels.len();
    Some(format!("{n} item{} ({}), {}", if n == 1 { "" } else { "s" }, levels.join(", "), plan.result_mode.as_str()))
}

/// The configured remote of the run's repo (never read from a clone).
fn remote_for(ctx: &Ctx, repo: &str) -> Result<git::Remote> {
    git::Remote::for_repo(&ctx.cfg.github.remote_url, repo, ctx.tools.gh.as_ref(), &ctx.ws)
        .map_err(|e| anyhow::Error::new(Fatal(format!("{e:#}"))))
}

/// A plan refused for a rule (its length, its JSON, a check) is followed by
/// this many automatic lead turns that ask for a corrected plan; after that
/// the run is blocked.
const MAX_PLAN_RETRIES: i64 = 2;

fn random_hex(n: usize) -> Result<String> {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom").context("opening /dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// The author and committer email of the one commit Nucleus publishes, as
/// written into the commit (`[work] commit_author_email`).
fn configured_author_email(ctx: &Ctx) -> String {
    publish::plain_line(&ctx.cfg.commit_author_email, 200).replace('＠', "@")
}

/// The commit header as the secret guard reads it. The operator chose the
/// configured author email for publishing, and the guard flags every email
/// address, so exactly that address (in `<...>`) is replaced by a fixed
/// label. Any other address in the header is still scanned.
fn header_for_guard(header: &str, author_email: &str) -> String {
    if author_email.is_empty() {
        return header.to_string();
    }
    header.replace(&format!("<{author_email}>"), "<configured commit author email>")
}

/// The line that links the pull request to its source.
fn pr_link(run: &Run, ev: &Event, repo: &WorkRepo) -> String {
    match (ev.source.as_str(), github::parse_external_id(&ev.external_id)) {
        ("github", Ok((r, n))) if r.eq_ignore_ascii_case(&run.repo) => format!("{} #{n}", publish::plain_line(&repo.pr_issue_keyword, 20)),
        ("github", Ok((r, n))) => format!("Refs {r}#{n}"),
        _ => format!("Source: {}", publish::plain_line(&format!("{} {}", ev.source, ev.external_id), 200)),
    }
}

/// What posting the issue comment of a draft pull request recorded: the run
/// columns set with the change to `in_review`, and the thread note.
pub(super) struct Commented {
    pub set: Vec<(&'static str, Val)>,
    pub note: String,
}

/// The last write of a draft-pull-request publication: one code-owned
/// comment on the issue with the pull request link (`[work.texts]
/// pr_comment`). No approval: the text holds no model output and no issue
/// text. The protections of every write still apply: the secret guard, a
/// random per-comment marker found only on a comment by the account Nucleus
/// posts as (so a retry never posts twice), the live read right before the
/// write ([`source_unchanged`] against the publication's first read), and
/// the pinned `gh`. An event with no reply channel (a run started from the
/// terminal) records `skipped`. `None` when nothing may be posted now: the
/// run was blocked, or the issue changed and the next tick reads it again.
pub(super) async fn post_issue_comment(ctx: &Ctx, run: &Run, ev: &Event, url: &str, first: &Revision) -> Result<Option<Commented>> {
    let vars = run_vars(ctx, run);
    let Some(a) = adapter_for(ctx, ev) else {
        return Ok(Some(Commented { set: vec![("comment_state", "skipped".into())], note: fill_vars(&ctx.cfg.texts.comment_skipped, &vars) }));
    };
    let text = fill(&ctx.cfg.texts.pr_comment, &[("pr_url", url)]);
    if let Verdict::Hit(cats) = ctx.guard.scan(&text).await {
        run::refuse_publish(ctx, run, &format!("the secret guard found {} in the issue comment", cats.join(", "))).await?;
        return Ok(None);
    }
    // A random operation id, stored before the post: its exact marker line,
    // on a comment by the account Nucleus posts as, is the only proof of an
    // earlier post.
    let op = match &run.comment_op {
        Some(op) => op.clone(),
        None => {
            let op = random_hex(16)?;
            // Publishing, or the state migration 26's lookup runs in.
            let state = run.run_state().unwrap_or(RS::Publishing);
            if !store::update_run_in(&ctx.db, run.id, state, vec![("comment_op", op.clone().into())]).await? {
                return Ok(None);
            }
            op
        }
    };
    let marker = format!("{}item-{}:comment:{op}", github::COMMENT_MARKER_PREFIX, run.id);
    let viewer = ctx.viewer().await?.to_string();
    // The lookup (a retry must not post twice), then a fresh read, then the
    // write. A comment posted before the rename carries the old prefix.
    let legacy = format!("{}item-{}:comment:{op}", github::LEGACY_MARKER_PREFIX, run.id);
    let earlier = match a.find_reply(ev, &marker, &viewer).await? {
        Some(u) => Some(u),
        None => a.find_reply(ev, &legacy, &viewer).await?,
    };
    let posted = match earlier {
        Some(u) => Some(u),
        None => {
            if !source_unchanged(ctx, run, "the issue comment", first).await? {
                return Ok(None);
            }
            if let Err(why) = ctx.tools.verify() {
                run::refuse_publish(ctx, run, &format!("{why} (checked before the issue comment); nothing was run")).await?;
                return Ok(None);
            }
            a.post_reply(ev, &text, &marker).await?
        }
    };
    Ok(Some(Commented {
        set: vec![("comment_state", "posted".into()), ("comment_url", Val::Text(posted)), ("comment_posted_at", crate::timestamp::now().into())],
        note: fill_run(&ctx.cfg.texts.comment_posted, &vars, &[("ref", &event_ref(ev))]),
    }))
}

/// A run whose dashboard page was open this recently (the page records
/// it every 10 s while open) gets no WhatsApp notice.
pub const VIEWING_WINDOW_SECS: i64 = 120;

/// The number at the end of a pull request URL (`…/pull/11` → `11`), or
/// the URL when it has none.
fn pr_number(url: &str) -> &str {
    url.trim_end_matches('/').rsplit('/').next().filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())).unwrap_or(url)
}

/// A run in review: read its pull request's state once per poll interval
/// of its repo (`gh pr view`, the pinned `gh`, the pull request Nucleus
/// opened as the account it acts as) and move the run to `merged` or
/// `not_merged`. A failed read leaves the run in review with the error
/// recorded; it never fails the run.
pub(super) async fn step_in_review(ctx: &Ctx, run: &Run) -> Result<()> {
    let key = format!("prpoll:{}", run.id);
    let interval = ctx.cfg.github.poll_interval_secs.max(30) as i64;
    if let Some(t) = store::meta(&ctx.db, &key).await? {
        if let Ok(t) = chrono::DateTime::parse_from_rfc3339(&t) {
            if (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds() < interval {
                return Ok(());
            }
        }
    }
    store::set_meta(&ctx.db, &key, &crate::timestamp::now()).await?;
    let (Some(url), Some(branch)) = (run.pr_url.clone(), run.branch.clone()) else {
        return Ok(());
    };
    let read = async {
        let viewer = ctx.viewer().await?.to_string();
        github::pr_state(&*ctx.gh, &run.repo, &url, &branch, &viewer).await
    };
    let Some(stage) = run.run_state() else { return Ok(()) };
    let state = match read.await {
        Ok(s) => s,
        Err(e) => {
            let why = format!("reading the pull request's state failed: {e:#}");
            tracing::warn!(run = run.id, why, "work: review poll");
            store::update_run_in(&ctx.db, run.id, stage, vec![("error", clip(&why, 1_000).into())]).await?;
            return Ok(());
        }
    };
    let vars = run_vars(ctx, run);
    let t = &ctx.cfg.texts;
    let (ev, reason, text) = match (stage, state) {
        (RS::InReview, github::PrState::Open) | (RS::NotMerged, github::PrState::Closed) => {
            if run.error.is_some() {
                store::update_run_in(&ctx.db, run.id, stage, vec![("error", Val::Text(None))]).await?;
            }
            return Ok(());
        }
        (RS::NotMerged, github::PrState::Open) => {
            // Back in review, unless the event has another open run by now
            // (a new label): then this run stays as it is.
            if store::open_run_for_event(&ctx.db, run.event_id).await?.is_some() {
                tracing::info!(run = run.id, "work: the PR was reopened, but the event has another open item");
                return Ok(());
            }
            (RE::PrReopened, "the pull request was reopened", &t.pr_reopened)
        }
        (_, github::PrState::Merged) => (RE::PrMerged, "the pull request was merged", &t.pr_merged),
        (_, github::PrState::Closed) => (RE::PrClosed, "the pull request was closed without a merge", &t.pr_not_merged),
        (_, github::PrState::Open) => return Ok(()),
    };
    let mut set = vec![("error", Val::Text(None))];
    if matches!(ev, RE::PrReopened) {
        set.push(("closed_at", Val::Text(None)));
    }
    if store::advance_run(&ctx.db, run.id, stage, ev, Who::Code, reason, set, None).await? {
        note(ctx, run.id, &fill_vars(text, &vars), None).await?;
    }
    Ok(())
}

/// Whether a run closed without a merge is still read (its pull request
/// may be reopened or merged): for [`NOT_MERGED_WATCH_DAYS`] after it closed.
pub(super) fn not_merged_watched(run: &Run) -> bool {
    run.closed_at
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .is_none_or(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_days() < NOT_MERGED_WATCH_DAYS)
}

/// Merged runs of the last [`NOT_MERGED_WATCH_DAYS`] days: once per poll
/// interval each, look for a merged pull request that reverts the run's
/// pull request ([`github::find_revert`]) and record it in the run's meta
/// (`revert:<id>`, the reverting pull request's URL). The agents' track
/// record counts these (ADR-042 §8). A failed read is retried later; it
/// never changes the run.
async fn poll_reverts(ctx: &Ctx, r: &mut TickReport) -> Result<()> {
    let interval = ctx.cfg.github.poll_interval_secs.max(30) as i64;
    let watched = store::merged_watch_ids(&ctx.db, NOT_MERGED_WATCH_DAYS).await?;
    store::prune_revert_polls(&ctx.db, &watched).await?;
    for id in watched {
        let key = format!("revertpoll:{id}");
        if let Some(t) = store::meta(&ctx.db, &key).await? {
            if chrono::DateTime::parse_from_rfc3339(&t)
                .is_ok_and(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds() < interval)
            {
                continue;
            }
        }
        store::set_meta(&ctx.db, &key, &crate::timestamp::now()).await?;
        let run = store::run(&ctx.db, id).await?;
        let (Some(url), Some(branch)) = (run.pr_url.as_deref(), run.branch.as_deref()) else { continue };
        let Ok(number) = pr_number(url).parse::<u64>() else { continue };
        match github::find_revert(&*ctx.gh, &run.repo, number, branch).await {
            Ok(Some(revert)) => {
                store::set_meta(&ctx.db, &format!("revert:{id}"), &revert).await?;
                tracing::info!(run = id, revert, "work: the merged pull request was reverted");
                r.steps.push(format!("#{id}: reverted by {revert}"));
            }
            Ok(None) => {}
            Err(e) => r.errors.push(format!("#{id} revert lookup: {e:#}")),
        }
    }
    Ok(())
}

/// The engineers' repository output (ADR-042 §3.4), at most once per
/// `[agents] output_check_secs` (every tick with `--force`): each engineer
/// whose accepted knowledge changed gets its draft pull request or its
/// `CLAUDE.local.md` ([`super::engineer_pr::run_all`]).
async fn engineer_outputs(ctx: &Ctx, force: bool, r: &mut TickReport) {
    let key = "engineer-output:last";
    // An approval the operator just granted is used before it expires.
    let granted = match crate::skill_learner::open_read_only(&ctx.ws).await {
        Ok(Some(pool)) => {
            let g = super::engineer_pr::granted_waiting(&ctx.ws, &pool).await;
            pool.close().await;
            g
        }
        _ => false,
    };
    if !force && !granted {
        if let Ok(Some(t)) = store::meta(&ctx.db, key).await {
            if chrono::DateTime::parse_from_rfc3339(&t)
                .is_ok_and(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds() < ctx.agents.output_check_secs as i64)
            {
                return;
            }
        }
    }
    let _ = store::set_meta(&ctx.db, key, &crate::timestamp::now()).await;
    // A cheap look first: most workspaces have no engineer with output.
    match agent_profiles(ctx) {
        Ok(p) if !p.iter().any(|p| p.engineer.as_ref().is_some_and(|e| e.output != crate::agents::profiles::RepoOutput::Off)) => {
            return;
        }
        _ => {}
    }
    let pool = match crate::skill_learner::open(&ctx.ws).await {
        Ok(p) => p,
        Err(e) => {
            r.errors.push(format!("engineers' output: {e:#}"));
            return;
        }
    };
    // The profiles used are parsed from the registry bytes that were checked.
    let profiles = match trusted_agent_profiles(ctx, &pool).await {
        Ok(p) => p,
        Err(e) => {
            r.errors.push(format!("engineers' output: {e:#}"));
            pool.close().await;
            return;
        }
    };
    for line in super::engineer_pr::run_all(ctx, &pool, &profiles, None, false).await {
        if line.contains(": failed (") || line.contains(": blocked (") {
            r.errors.push(format!("engineer output {line}"));
        } else if !line.ends_with(": unchanged") {
            r.steps.push(format!("engineer output {line}"));
        }
    }
    pool.close().await;
}

/// How long the review poll keeps reading a pull request closed without a
/// merge, in case it is reopened or merged later.
pub const NOT_MERGED_WATCH_DAYS: i64 = 30;

// ── WhatsApp surface ─────────────────────────────────────────────────────


/// The run's dashboard page, `<NUCLEUS_PUBLIC_URL>/work?run=<n>`; empty
/// when `NUCLEUS_PUBLIC_URL` is unset. (Links sent before ADR-049 P12 say
/// `?item=<n>`; the dashboard redirects them.)
pub fn run_link(public_url: Option<&str>, n: i64) -> String {
    match public_url.map(|u| u.trim().trim_end_matches('/')).filter(|u| !u.is_empty()) {
        Some(base) => format!("{base}/work?run={n}"),
        None => String::new(),
    }
}

/// A WhatsApp notice for `run` (ADR-049 P13 and its fix round): `template`
/// with `{n}`, `{link}` and `extra` filled in one pass, on one line. Every
/// `extra` value is a text of a closed list (`work::notice`), never text
/// from a command, a file, git, gh, a task, an agent or an issue. `{title}`
/// is not filled with the run's title (it can be an issue's title): it is
/// empty. The secret guard reads the finished notice (without the link,
/// which comes from the operator's own `.env`); a hit sends the fixed
/// `notice_withheld` text.
async fn notice(ctx: &Ctx, template: &str, run: &Run, extra: &[(&str, &str)]) -> String {
    let scanned = build_notice(None, template, run.id, extra);
    if matches!(ctx.guard.scan(&scanned).await, Verdict::Hit(_)) {
        tracing::warn!(run = run.id, "work: a notice was replaced by the fixed text after the secret guard");
        return build_notice(ctx.public_url.as_deref(), &ctx.cfg.texts.notice_withheld, run.id, &[]);
    }
    build_notice(ctx.public_url.as_deref(), template, run.id, extra)
}

/// A notice filled without a context and without the guard (the notice
/// tests; [`notice`] adds the guard).
pub fn build_notice(public_url: Option<&str>, template: &str, n: i64, extra: &[(&str, &str)]) -> String {
    let n_s = n.to_string();
    let link = run_link(public_url, n);
    let mut vars: Vec<(&str, &str)> = vec![("n", &n_s), ("title", ""), ("link", &link)];
    vars.extend_from_slice(extra);
    one_line(&fill_once(template, &vars))
}

/// The plan-ready notice: the run waits for the operator in planning after
/// lead turn `task`. One per lead turn: the key is the turn.
async fn plan_ready_notice(ctx: &Ctx, run: &Run, task: &str, waiting: super::notice::WaitKind) -> Notice {
    let t = &ctx.cfg.texts;
    Notice {
        kind: NoticeKind::PlanReady,
        key: NoticeKey::Text(format!("lead:{task}")),
        text: notice(ctx, &t.notice_plan_ready, run, &[("waiting", waiting.text(&t.notice_waits))]).await,
    }
}

/// The stop notice of `run`, now held, failed or blocked, for `reason`:
/// its state from the run states and the reason kind's text. Keyed by the
/// stop's transition, so one per stop. The stop's detail stays in the
/// stored reason and on the run page.
async fn stop_notice(ctx: &Ctx, run: &Run, reason: super::notice::StopReason) -> Notice {
    let t = &ctx.cfg.texts;
    let state = super::notice::stop_state(run.run_state(), run.failed_stage.as_deref());
    Notice {
        kind: NoticeKind::Blocked,
        key: NoticeKey::LatestStop,
        text: notice(ctx, &t.notice_blocked, run, &[("state", &state), ("reason", reason.text(&t.notice_reasons))]).await,
    }
}

/// The finished notice: the run's result kind. One per run: an in-review
/// run merged later sends nothing more.
async fn finished_notice(ctx: &Ctx, run: &Run, result: super::notice::ResultKind) -> Notice {
    let t = &ctx.cfg.texts;
    Notice {
        kind: NoticeKind::Finished,
        key: NoticeKey::Text("result".into()),
        text: notice(ctx, &t.notice_finished, run, &[("result", result.text(&t.notice_results))]).await,
    }
}

/// Send the notices not yet on WhatsApp to the operator's DM. A thread
/// message without a notice sends nothing. Every notice goes through the
/// outbound queue (source `work:<n>`, so a reply to it reaches the run),
/// where the bot's target policy and secret filter apply. The first notice
/// marks the run's surface `dm`.
async fn flush_whatsapp(ctx: &Ctx, run: &Run) -> Result<()> {
    let mut sent = false;
    // The operator has the run's page open: the event shows there, and the
    // notice waits. It goes out once the page has not been viewed for the
    // window, unless the operator acted on the event meanwhile (the run
    // left the stage or plan version the notice was about, or he wrote in
    // the thread after it): then it no longer applies and is dropped.
    let watching = store::viewed_within(&ctx.db, run.id, VIEWING_WINDOW_SECS).await?;
    let now_key = format!("viewed:{}:{}", run.stage, run.plan_version);
    for m in store::messages(&ctx.db, run.id).await? {
        if m.wa_state.is_some() {
            continue;
        }
        let Some(notice) = m.notice.as_deref().filter(|n| !n.trim().is_empty()) else {
            store::set_wa_none(&ctx.db, m.id).await?;
            continue;
        };
        if let Some(hold) = m.wa_hold.as_deref() {
            if hold != now_key || store::operator_wrote_after(&ctx.db, run.id, m.id).await? {
                store::drop_wa_notice(&ctx.db, m.id).await?;
                continue;
            }
        }
        if watching {
            if m.wa_hold.is_none() {
                store::set_wa_hold(&ctx.db, m.id, &now_key).await?;
            }
            continue;
        }
        let id = crate::whatsapp_queue::enqueue_text_once(
            &ctx.wa,
            crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
            notice,
            &format!("work:{}", run.id),
            &format!("work:{}:m{}", run.id, m.id),
        )
        .await?;
        store::set_wa_queued(&ctx.db, m.id, id).await?;
        sent = true;
    }
    if sent && run.surface != "dm" {
        if let Some(s) = run.run_state() {
            store::update_run_in(&ctx.db, run.id, s, vec![("surface", "dm".into())]).await?;
        }
    }
    Ok(())
}

/// Why run `run` is not merged by code, for the run page (review
/// P12-01): the reasons of [`super::gates::merge_blocks`], the one
/// function `decide_mode` also takes them from, over the run's stored
/// facts, the repository's settings and the forced-branch check of its
/// joined work (read in the mirror, nothing fetched). Empty when the plan
/// asked for no merge. Once the run is finished, in review or merged, the
/// pipeline's decision as stored (`forced_reason`).
pub async fn merge_statement(db: &SqlitePool, cfg: &WorkConfig, run: &Run) -> Result<Vec<String>> {
    let integ = store::integration(db, run.id).await?;
    let requested = integ.result_mode.clone().or_else(|| run.plan_result_mode.clone());
    if requested.as_deref() != Some("merge") {
        return Ok(Vec::new());
    }
    // Published (finished, in review, merged or closed): the pipeline's
    // decision as stored. `result_applied` is written at the approval too,
    // so the state decides.
    if run.run_state().is_some_and(|st| st.is_terminal() || st == RS::InReview || st == RS::NotMerged) {
        return Ok(match integ.result_applied.as_deref() {
            Some("merge") => Vec::new(),
            _ => integ.forced_reason.clone().into_iter().collect(),
        });
    }
    let Some(repo) = cfg.repo(&run.repo) else {
        return Ok(vec![format!("{} is no longer in [[work.repos]]", run.repo)]);
    };
    let facts = store::gate_facts(db, run.id).await?;
    let forced = match (facts.integration_sha.as_deref(), run.base_sha.as_deref()) {
        (Some(i), Some(b)) => {
            let mirror = git::mirror_path(&cfg.clones_dir_path(), &run.repo);
            if mirror.is_dir() {
                match super::merge::forced_branch(&mirror, b, i, &repo.install_paths, repo.migration_paths.as_deref().unwrap_or(&[])).await {
                    Ok(f) => f,
                    Err(e) => Some(format!("the changed paths of the joined work could not be read ({})", clip(&format!("{e:#}"), 200))),
                }
            } else {
                None
            }
        }
        _ => None,
    };
    let inputs = super::gates::MergeInputs { allow_merge: repo.allow_merge, unsandboxed: cfg.merge_blocked_by_unsandboxed(), forced };
    Ok(super::gates::merge_blocks(&inputs, &facts).iter().map(|b| b.text()).collect())
}

/// The advisory lock of run `id` under `memory/work-locks/`. The file keeps
/// the name `item-<n>` it had before runs were named runs (ADR-049 P1): a
/// process of an older build takes the same file, so the two never step
/// the same run at once.
pub(crate) fn run_lock_name(id: i64) -> String {
    format!("item-{id}")
}

mod remote;
mod run;
mod run_states;

#[cfg(test)]
mod tests;
