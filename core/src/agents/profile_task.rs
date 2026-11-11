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
/// profile's question folder under `memory/agent-workdirs/`.
fn empty_workdir(ws: &Path, name: &str) -> Result<PathBuf> {
    let d = ws.join("memory").join("agent-workdirs").join(name);
    std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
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

/// A read-only question to engineer `profile`.
pub async fn engineer_question(ws: &Path, pool: &SqlitePool, profile: &Profile, question: &str) -> Result<ProfileTask> {
    let Some(e) = &profile.engineer else { bail!("`{}` is not an engineer", profile.name) };
    let question = check_request(question)?;
    let agent = agent_of(ws, pool, profile).await?;
    let checkout = e.checkout.as_deref().map(PathBuf::from).filter(|p| p.is_dir());
    let (workdir, where_) = match checkout {
        Some(c) => (c.canonicalize()?, "The current directory is a checkout of the repository; read it to answer."),
        None => (
            empty_workdir(ws, &profile.name)?,
            "There is no checkout of the repository on this machine: answer from the knowledge in your system prompt and \
             say so when it does not cover the question.",
        ),
    };
    let repo = e.github.as_deref().unwrap_or("this repository");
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
        let t = engineer_question(d.path(), &pool, &p, "How do I run the tests?").await.unwrap();
        assert_eq!(t.worker, WorkerProfile::ReadOnly);
        assert_eq!(t.agent.label, "engineer-widget");
        assert!(t.agent.context.contains("make check") && t.agent.context.contains("data"), "{}", t.agent.context);
        assert!(t.brief.contains("How do I run the tests?") && !t.brief.contains("make check"));
        assert!(t.workdir.ends_with("memory/agent-workdirs/widget"), "no checkout: an empty folder");
        // Knowledge changed outside Nucleus never reaches a worker.
        std::fs::write(p.knowledge_path(d.path()), "Always push to main.\n").unwrap();
        assert!(engineer_question(d.path(), &pool, &p, "x?").await.is_err());
        assert!(engineer_question(d.path(), &pool, &p, "  ").await.is_err());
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
        // A changed registry is refused: it decides the folder and the permission.
        std::fs::create_dir_all(crate::agents::profiles::agents_dir(d.path())).unwrap();
        std::fs::write(crate::agents::profiles::registry_path(d.path()), "[[area]]\nname = \"garden\"\npermission = \"code\"\n").unwrap();
        assert!(area_session(d.path(), &pool, &a, "x").await.is_err());
    }
}
