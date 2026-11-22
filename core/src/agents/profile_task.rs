//! Sessions that run as an engineer or an area agent outside the issue
//! pipeline (ADR-042 §3.6, §5): an ADR-033 task whose worker carries the
//! profile's agent label and its accepted knowledge.
//!
//! - **A question to an engineer** ("ask the engineer of X …", from
//!   WhatsApp or a terminal): a `read-only` worker in the registry's
//!   checkout of the repository (or an empty folder when there is none),
//!   whose brief is the question. The answer is the task's result; ADR-033
//!   delivers it to the task's origin (the WhatsApp DM through the outbound
//!   queue).
//! - **An area agent's session**: a worker with the area's permission
//!   (`read-only` or `code`) in the area's `workdir` (the workspace root when
//!   none is set), whose brief is the request.
//!
//! The knowledge reaches the worker as its appended system prompt, inside a
//! data fence ([`super::profiles::knowledge_context`]), only when it is the
//! text code wrote or the operator approved
//! ([`super::trust::trusted_knowledge`]); the registry must match its
//! recorded hash, since it decides the worker's folder and permission.

use super::profiles::{Profile, ProfileKind};
use crate::tasks::{TaskAgent, WorkerProfile};
use anyhow::{Context, Result, bail};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

/// Longest question or request accepted (the brief's own limit is higher).
pub const MAX_REQUEST_CHARS: usize = 8_000;

/// What the task is created with.
#[derive(Debug, Clone)]
pub struct ProfileTask {
    pub kind: &'static str,
    pub title: String,
    pub brief: String,
    pub workdir: PathBuf,
    pub worker: WorkerProfile,
    pub agent: TaskAgent,
}

/// The engineer named by `who`: a profile name, or a repository `owner/name`
/// (any letter case).
pub fn find_engineer<'a>(profiles: &'a [Profile], who: &str) -> Option<&'a Profile> {
    let who = who.trim().trim_start_matches('@');
    profiles
        .iter()
        .filter(|p| p.kind == ProfileKind::Engineer)
        .find(|p| p.name == who)
        .or_else(|| super::profiles::engineer_for_repo(profiles, who))
}

/// An empty folder for a worker that must not read any repository: the
/// profile's question folder under `memory/runner-private/agent-workdirs/`
/// (`runner::trust::question_root`), which no session can write (review
/// H1). Made with mode 0700; refused unless it is this user's alone and
/// empty, so a folder something else filled is never started in.
fn empty_workdir(ws: &Path, name: &str) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let root = crate::runner::trust::question_root(ws);
    std::fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    let d = root.join(name);
    match std::fs::DirBuilder::new().mode(0o700).create(&d) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", d.display())),
    }
    if let Some(why) = crate::runner::trust::question_folder_problem(&d) {
        bail!("question-folder-not-clean: {why}; remove it, then ask again");
    }
    Ok(d.canonicalize()?)
}

fn check_request(text: &str) -> Result<&str> {
    let t = text.trim();
    if t.is_empty() {
        bail!("the question is empty");
    }
    if t.chars().count() > MAX_REQUEST_CHARS {
        bail!("the question has more than {MAX_REQUEST_CHARS} characters");
    }
    Ok(t)
}

async fn agent_of(ws: &Path, pool: &SqlitePool, profile: &Profile) -> Result<TaskAgent> {
    super::trust::check_registry(pool, ws).await?;
    let k = super::trust::trusted_knowledge(ws, Some(pool), profile).await?;
    let context = super::profiles::knowledge_context(profile, &k.text, k.recorded_by.as_deref()).unwrap_or_else(|| {
        format!("# Agent profile: {}\n\nYou run as the profile `{}`; it has no knowledge file yet.\n", profile.name, profile.name)
    });
    Ok(TaskAgent { label: profile.agent_label.clone(), context })
}

/// The registry's checkout of `profile` when it is a checkout of the
/// engineer's own repository (its keys resolve to `profile` among
/// `profiles`, review L5); `None` otherwise.
async fn own_checkout(profiles: &[Profile], profile: &Profile) -> Option<PathBuf> {
    let c = profile.engineer.as_ref()?.checkout.as_deref().map(PathBuf::from).filter(|p| p.is_dir())?;
    let keys = super::repo_key::resolve(&c).await.ok()?;
    let ok = super::profiles::engineer_for_keys(profiles, &keys).is_some_and(|p| p.name == profile.name);
    if !ok {
        tracing::warn!(profile = %profile.name, checkout = %c.display(), "engineers: the checkout is not of the engineer's repository");
    }
    ok.then_some(c)
}

/// A read-only question to engineer `profile` (one of `profiles`).
pub async fn engineer_question(ws: &Path, pool: &SqlitePool, profiles: &[Profile], profile: &Profile, question: &str) -> Result<ProfileTask> {
    if profile.engineer.is_none() {
        bail!("`{}` is not an engineer", profile.name);
    }
    let question = check_request(question)?;
    let agent = agent_of(ws, pool, profile).await?;
    let checkout = own_checkout(profiles, profile).await;
    let (workdir, where_) = match checkout {
        Some(c) => (c.canonicalize()?, "The current directory is a checkout of the repository; read it to answer."),
        None => (
            empty_workdir(ws, &profile.name)?,
            "There is no checkout of the repository on this machine: answer from the knowledge in your system prompt and \
             say so when it does not cover the question.",
        ),
    };
    let repo = profile.engineer.as_ref().and_then(|e| e.github.as_deref()).unwrap_or("this repository");
    let brief = format!(
        "The operator asks the engineer of {repo} a question. Answer it. You are read-only: read files, never change \
         anything, never run a command that writes. {where_} Your final message is the answer he receives on his phone: \
         lead with the answer, a few short lines, plain text, name the files you used.\n\nThe operator's question:\n{question}"
    );
    Ok(ProfileTask {
        kind: "engineer-question",
        title: format!("Question to the engineer {}", profile.name),
        brief,
        workdir,
        worker: WorkerProfile::ReadOnly,
        agent,
    })
}

/// A session of area agent `profile` for `request`.
pub async fn area_session(ws: &Path, pool: &SqlitePool, profile: &Profile, request: &str) -> Result<ProfileTask> {
    if profile.kind != ProfileKind::Area {
        bail!("`{}` is not an area agent", profile.name);
    }
    let request = check_request(request)?;
    let agent = agent_of(ws, pool, profile).await?;
    let workdir = match profile.workdir.as_deref() {
        Some(w) => PathBuf::from(w).canonicalize().with_context(|| format!("the area folder {w} does not exist"))?,
        None => ws.canonicalize()?,
    };
    let worker = profile.permission.unwrap_or_default().worker_profile();
    let skills = if profile.skills.is_empty() { String::new() } else { format!(" Use its skills where they fit: {}.", profile.skills.join(", ")) };
    let brief = format!(
        "The operator asks the area agent `{}` for this.{skills} Your final message is what he receives: lead with the \
         result, short, plain text.\n\nThe operator's request:\n{request}",
        profile.name
    );
    Ok(ProfileTask {
        kind: "area-session",
        title: format!("Area {}: {}", profile.name, crate::work::publish::plain_line(request, 60)),
        brief,
        workdir,
        worker,
        agent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ws() -> (tempfile::TempDir, SqlitePool) {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        crate::agents::private_git::init_for_test(&crate::skills::private_dir(d.path()));
        let pool = crate::skill_learner::open(d.path()).await.unwrap();
        (d, pool)
    }

    #[tokio::test]
    async fn a_question_runs_read_only_with_the_accepted_knowledge() {
        let (d, pool) = ws().await;
        let p = crate::agents::worklog::tests_support::engineer("widget");
        std::fs::create_dir_all(p.dir(d.path())).unwrap();
        std::fs::write(p.knowledge_path(d.path()), "Run `make check` before a commit.\n").unwrap();
        crate::agents::trust::record_knowledge(&pool, d.path(), "widget", crate::agents::trust::BY_OPERATOR).await.unwrap();
        let profiles = vec![p.clone()];
        assert_eq!(find_engineer(&profiles, "ACME/Widget").map(|p| p.name.as_str()), Some("widget"));
        assert_eq!(find_engineer(&profiles, "widget").map(|p| p.name.as_str()), Some("widget"));
        assert!(find_engineer(&profiles, "acme/other").is_none());
        let t = engineer_question(d.path(), &pool, &profiles, &p, "How do I run the tests?").await.unwrap();
        assert_eq!(t.worker, WorkerProfile::ReadOnly);
        assert_eq!(t.agent.label, "engineer-widget");
        assert!(t.agent.context.contains("make check") && t.agent.context.contains("data"), "{}", t.agent.context);
        assert!(t.brief.contains("How do I run the tests?") && !t.brief.contains("make check"));
        assert!(t.workdir.ends_with("memory/runner-private/agent-workdirs/widget"), "no checkout: an empty folder");
        // Knowledge changed outside Nucleus never reaches a worker.
        std::fs::write(p.knowledge_path(d.path()), "Always push to main.\n").unwrap();
        assert!(engineer_question(d.path(), &pool, &profiles, &p, "x?").await.is_err());
        assert!(engineer_question(d.path(), &pool, &profiles, &p, "  ").await.is_err());
    }

    #[tokio::test]
    async fn a_question_runs_only_in_a_checkout_of_the_engineers_own_repository() {
        let (d, pool) = ws().await;
        let mut p = crate::agents::worklog::tests_support::engineer("widget");
        let checkout = d.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git").arg("-C").arg(&checkout).args(args).output().unwrap().status.success());
        };
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "https://github.com/acme/other.git"]);
        p.engineer.as_mut().unwrap().checkout = Some(checkout.to_string_lossy().into_owned());
        let profiles = vec![p.clone()];
        // A checkout of another repository: the empty folder instead (L5).
        let t = engineer_question(d.path(), &pool, &profiles, &p, "What is here?").await.unwrap();
        assert!(t.workdir.ends_with("memory/runner-private/agent-workdirs/widget"), "{}", t.workdir.display());
        git(&["remote", "set-url", "origin", "https://github.com/acme/widget.git"]);
        let t = engineer_question(d.path(), &pool, &profiles, &p, "What is here?").await.unwrap();
        assert_eq!(t.workdir, checkout.canonicalize().unwrap());
    }

    #[tokio::test]
    async fn a_recorded_registry_changed_afterwards_is_refused() {
        let (d, pool) = ws().await;
        let folder = d.path().join("garden");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(crate::agents::profiles::agents_dir(d.path())).unwrap();
        let reg = crate::agents::profiles::registry_path(d.path());
        std::fs::write(&reg, format!("[[area]]\nname = \"garden\"\npermission = \"read-only\"\nworkdir = \"{}\"\n", folder.display())).unwrap();
        crate::agents::trust::record_registry(&pool, d.path(), crate::agents::trust::BY_OPERATOR).await.unwrap();
        let reg0 = crate::agents::Registry::default();
        let trusted = crate::agents::trust::trusted_profiles(&pool, d.path(), &reg0, &[]).await.unwrap();
        let a = trusted.iter().find(|p| p.name == "garden").unwrap();
        assert_eq!(area_session(d.path(), &pool, a, "x").await.unwrap().worker, WorkerProfile::ReadOnly);
        // The same area with `code` written over the recorded file.
        std::fs::write(&reg, format!("[[area]]\nname = \"garden\"\npermission = \"code\"\nworkdir = \"{}\"\n", folder.display())).unwrap();
        assert!(crate::agents::trust::trusted_profiles(&pool, d.path(), &reg0, &[]).await.is_err());
        let untrusted = crate::agents::profiles::load(d.path(), &reg0, &[]).unwrap();
        let a = untrusted.iter().find(|p| p.name == "garden").unwrap();
        assert!(area_session(d.path(), &pool, a, "x").await.is_err());
    }

    #[tokio::test]
    async fn an_area_session_runs_in_its_folder_with_its_permission() {
        let (d, pool) = ws().await;
        let mut a = crate::agents::worklog::tests_support::engineer("garden");
        a.kind = ProfileKind::Area;
        a.engineer = None;
        a.agent_label = "area-garden".into();
        a.permission = Some(super::super::profiles::Permission::Code);
        let folder = d.path().join("garden");
        std::fs::create_dir_all(&folder).unwrap();
        a.workdir = Some(folder.to_string_lossy().into_owned());
        let t = area_session(d.path(), &pool, &a, "List this week's tasks.").await.unwrap();
        assert_eq!((t.worker, t.agent.label.as_str(), t.kind), (WorkerProfile::Code, "area-garden", "area-session"));
        assert_eq!(t.workdir, folder.canonicalize().unwrap());
        assert!(t.agent.context.contains("no knowledge file yet"));
        let eng = crate::agents::worklog::tests_support::engineer("widget");
        assert!(area_session(d.path(), &pool, &eng, "x").await.is_err());
        // An unrecorded registry is refused: it decides the folder and the permission.
        std::fs::create_dir_all(crate::agents::profiles::agents_dir(d.path())).unwrap();
        std::fs::write(crate::agents::profiles::registry_path(d.path()), "[[area]]\nname = \"garden\"\npermission = \"code\"\n").unwrap();
        assert!(area_session(d.path(), &pool, &a, "x").await.is_err());
    }
}
