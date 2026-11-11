//! Agent profiles (ADR-042 §1–§3): one format for every agent.
//!
//! Three kinds:
//!
//! - `venue` — an agent of the committed `agents.toml` with a persona
//!   (WhatsApp, Discord, the dashboard chat). Its entry and persona file are
//!   unchanged; the parts it does not have yet (a knowledge file) are empty.
//! - `engineer` — one repository.
//! - `area` — one area of the operator's life.
//!
//! Engineers and areas name the operator's repositories and life, which
//! never go in a tracked file (CLAUDE.md Rules 1 and 14), so they live in
//! the private registry `.nucleus/agents/registry.toml`. Every profile's
//! files live in `.nucleus/agents/<name>/`: `knowledge.md` (changed only
//! through suggestions, §4) and `worklog.jsonl` (written by code only,
//! §3.5). `.nucleus/` is its own git repository (ADR-032); every change is
//! a commit there.
//!
//! A repository the ADR-036 pipeline handles gets an engineer without an
//! entry: [`load`] adds one for every configured `[[work.repos]]` repository
//! that no registry entry names. `nucleus engineers add owner/repo` writes
//! an entry ([`add_engineer`]).
//!
//! The registry format:
//!
//! ```toml
//! [[engineer]]
//! name = "widget"              # kebab-case; the files live in agents/widget/
//! github = "acme/widget"       # the GitHub remote (any remote name)
//! root_commit = "<sha>"        # the key when there is no GitHub remote
//! output = "off"               # off | draft-pr | local (§3.4)
//! related = ["other-engineer"] # "related profiles" links
//! skills = ["some-skill"]
//! description = "…"
//!
//! [[area]]
//! name = "some-area"
//! description = "…"
//! permission = "read-only"     # read-only | code
//! skills = []
//! ```

use super::Registry;
use super::repo_key::{RepoKeys, valid_commit};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// `.nucleus/agents/`.
pub const AGENTS_DIR: &str = "agents";
pub const REGISTRY_FILE: &str = "registry.toml";
pub const KNOWLEDGE_FILE: &str = "knowledge.md";
pub const WORKLOG_FILE: &str = "worklog.jsonl";
/// Retired profiles' directories are moved here, never deleted.
pub const ARCHIVE_DIR: &str = ".archive";
/// Longest profile name.
pub const MAX_NAME_CHARS: usize = 48;
/// Largest private registry file read.
const MAX_REGISTRY_BYTES: u64 = 256 * 1024;
/// Largest knowledge file read (the limit itself is checked at write; this
/// only bounds the read of a file someone edited by hand).
pub const MAX_KNOWLEDGE_READ_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum ProfileKind {
    Venue,
    Engineer,
    Area,
}

impl ProfileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Venue => "venue",
            Self::Engineer => "engineer",
            Self::Area => "area",
        }
    }
}

/// Where a profile is defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "kebab-case")]
#[ts(export)]
pub enum ProfileSource {
    /// The committed `agents.toml`.
    AgentsToml,
    /// The private registry.
    Registry,
    /// A `[[work.repos]]` repository without a registry entry.
    Pipeline,
}

/// What Nucleus writes into an engineer's repository (§3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "kebab-case")]
#[ts(export)]
pub enum RepoOutput {
    /// Nothing.
    #[default]
    Off,
    /// CLAUDE.md changes, proposed as a draft pull request by Nucleus code.
    DraftPr,
    /// A `CLAUDE.local.md` in the checkout, excluded through
    /// `.git/info/exclude`, never committed.
    Local,
}

impl RepoOutput {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "draft-pr" => Some(Self::DraftPr),
            "local" => Some(Self::Local),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::DraftPr => "draft-pr",
            Self::Local => "local",
        }
    }
}

/// The tool profile an area agent's sessions run with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "kebab-case")]
#[ts(export)]
pub enum Permission {
    #[default]
    ReadOnly,
    Code,
}

impl Permission {
    pub fn worker_profile(self) -> crate::tasks::WorkerProfile {
        match self {
            Self::ReadOnly => crate::tasks::WorkerProfile::ReadOnly,
            Self::Code => crate::tasks::WorkerProfile::Code,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateRegistry {
    #[serde(default)]
    engineer: Vec<EngineerEntry>,
    #[serde(default)]
    area: Vec<AreaEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct EngineerEntry {
    name: String,
    #[serde(default)]
    github: Option<String>,
    #[serde(default)]
    root_commit: Option<String>,
    #[serde(default)]
    output: RepoOutput,
    #[serde(default)]
    related: Vec<String>,
    #[serde(default)]
    skills: Vec<String>,
    #[serde(default)]
    description: Option<String>,
    /// A checkout of the repository on this machine (absolute; `~/` is
    /// expanded): the knowledge reviews read it.
    #[serde(default)]
    checkout: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AreaEntry {
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    permission: Permission,
    #[serde(default)]
    skills: Vec<String>,
}

/// The repository side of an engineer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct EngineerRepo {
    /// `owner/name`, lowercase.
    pub github: Option<String>,
    pub root_commit: Option<String>,
    pub output: RepoOutput,
    /// Names of related profiles.
    pub related: Vec<String>,
    /// A checkout on this machine, for the knowledge reviews.
    pub checkout: Option<String>,
}

/// One agent profile.
#[derive(Debug, Clone, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct Profile {
    /// Unique across every kind.
    pub name: String,
    pub kind: ProfileKind,
    pub source: ProfileSource,
    /// The label the profile's sessions are spawned with (ADR-016 run log,
    /// ADR-034 attribution): the agent name for a venue, `engineer-<name>`
    /// or `area-<name>` otherwise.
    pub agent_label: String,
    pub description: Option<String>,
    pub skills: Vec<String>,
    /// Area agents only; an engineer's tool profile is its step's role.
    pub permission: Option<Permission>,
    pub engineer: Option<EngineerRepo>,
}

impl Profile {
    pub fn dir(&self, workspace_root: &Path) -> PathBuf {
        profile_dir(workspace_root, &self.name)
    }
    pub fn knowledge_path(&self, workspace_root: &Path) -> PathBuf {
        self.dir(workspace_root).join(KNOWLEDGE_FILE)
    }
    pub fn worklog_path(&self, workspace_root: &Path) -> PathBuf {
        self.dir(workspace_root).join(WORKLOG_FILE)
    }
    /// The knowledge file's path relative to `.nucleus/`, for commits.
    pub fn knowledge_rel(&self) -> String {
        format!("{AGENTS_DIR}/{}/{KNOWLEDGE_FILE}", self.name)
    }
    pub fn worklog_rel(&self) -> String {
        format!("{AGENTS_DIR}/{}/{WORKLOG_FILE}", self.name)
    }
}

/// `.nucleus/agents/`.
pub fn agents_dir(workspace_root: &Path) -> PathBuf {
    crate::skills::private_dir(workspace_root).join(AGENTS_DIR)
}

pub fn registry_path(workspace_root: &Path) -> PathBuf {
    agents_dir(workspace_root).join(REGISTRY_FILE)
}

pub fn profile_dir(workspace_root: &Path, name: &str) -> PathBuf {
    agents_dir(workspace_root).join(name)
}

/// A profile name: lowercase kebab-case, at most [`MAX_NAME_CHARS`].
pub fn valid_name(name: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"^[a-z0-9]+(?:-[a-z0-9]+)*$").expect("valid regex"));
    name.len() <= MAX_NAME_CHARS && re.is_match(name)
}

/// Read a regular file without following a symlink at its last component,
/// at most `max` bytes. `None` when it does not exist.
pub(crate) fn read_regular(path: &Path, max: u64) -> Result<Option<String>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path);
    let f = match f {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => bail!("{} is a symlink; Nucleus reads only real files", path.display()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let meta = f.metadata()?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.len() > max {
        bail!("{} is {} bytes; at most {max} are read", path.display(), meta.len());
    }
    let mut s = String::new();
    f.take(max).read_to_string(&mut s).with_context(|| format!("reading {} as UTF-8", path.display()))?;
    Ok(Some(s))
}

/// Refuse when `.nucleus`, `.nucleus/agents` or the profile's directory is
/// a symlink: a write through one would land outside the private tree.
pub(crate) fn ensure_real_dirs(workspace_root: &Path, name: Option<&str>) -> Result<()> {
    let private = crate::skills::private_dir(workspace_root);
    let agents = agents_dir(workspace_root);
    let mut dirs = vec![private, agents.clone()];
    if let Some(n) = name {
        dirs.push(agents.join(n));
    }
    for d in dirs {
        if std::fs::symlink_metadata(&d).is_ok_and(|m| m.file_type().is_symlink()) {
            bail!("{} is a symlink; profile files are written only into real directories", d.display());
        }
    }
    Ok(())
}

/// The knowledge file of profile `name` (empty when it has none).
pub fn read_knowledge(workspace_root: &Path, name: &str) -> Result<String> {
    if !valid_name(name) {
        bail!("{name:?} is not a profile name");
    }
    ensure_real_dirs(workspace_root, Some(name))?;
    Ok(read_regular(&profile_dir(workspace_root, name).join(KNOWLEDGE_FILE), MAX_KNOWLEDGE_READ_BYTES)?
        .unwrap_or_default())
}

/// The profile name derived from a pipeline repository `owner/name`: the
/// repository name in kebab-case, or `owner-name` when that is taken.
fn derived_name(repo: &str, taken: &HashSet<String>) -> Option<String> {
    let kebab = |s: &str| {
        let mut out = String::new();
        for c in s.chars() {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() {
                out.push(c);
            } else if !out.ends_with('-') {
                out.push('-');
            }
        }
        out.trim_matches('-').to_string()
    };
    let (owner, name) = repo.split_once('/')?;
    let short: String = kebab(name).chars().take(MAX_NAME_CHARS).collect();
    let short = short.trim_end_matches('-').to_string();
    if valid_name(&short) && !taken.contains(&short) {
        return Some(short);
    }
    let long: String = kebab(&format!("{owner}-{name}")).chars().take(MAX_NAME_CHARS).collect();
    let long = long.trim_end_matches('-').to_string();
    (valid_name(&long) && !taken.contains(&long)).then_some(long)
}

fn normalize_github(g: &str) -> Result<String> {
    let g = g.trim().to_ascii_lowercase();
    crate::work::git::check_repo_name(&g)?;
    Ok(g)
}

/// Parse and check the private registry text.
fn parse_registry(text: &str) -> Result<PrivateRegistry> {
    toml::from_str(text).context("parsing the private agent registry")
}

/// Build the profile list: the venue agents of `registry` (entries with a
/// persona), the private registry's engineers and areas, and an engineer
/// for each pipeline repository no registry engineer names.
fn build(registry: &Registry, private: Option<PrivateRegistry>, pipeline_repos: &[String]) -> Result<Vec<Profile>> {
    let mut out = Vec::new();
    let mut names: HashSet<String> = registry.agents.iter().map(|a| a.name.clone()).collect();
    for a in registry.agents.iter().filter(|a| a.persona_venue.is_some()) {
        out.push(Profile {
            name: a.name.clone(),
            kind: ProfileKind::Venue,
            source: ProfileSource::AgentsToml,
            agent_label: a.name.clone(),
            description: None,
            skills: vec![],
            permission: None,
            engineer: None,
        });
    }
    let private = private.unwrap_or(PrivateRegistry { engineer: vec![], area: vec![] });
    let mut githubs: HashSet<String> = HashSet::new();
    let mut roots: HashSet<String> = HashSet::new();
    for e in private.engineer {
        if !valid_name(&e.name) {
            bail!("engineer name {:?} is not lowercase kebab-case (at most {MAX_NAME_CHARS} characters)", e.name);
        }
        if !names.insert(e.name.clone()) {
            bail!("the profile name `{}` is used twice (or by an agent of agents.toml)", e.name);
        }
        let github = e.github.as_deref().map(normalize_github).transpose()
            .with_context(|| format!("engineer `{}`", e.name))?;
        let root_commit = e.root_commit.map(|r| r.trim().to_ascii_lowercase());
        if let Some(r) = &root_commit {
            if !valid_commit(r) {
                bail!("engineer `{}`: root_commit {r:?} is not a commit id", e.name);
            }
            if !roots.insert(r.clone()) {
                bail!("engineer `{}`: another engineer has the root commit {r}", e.name);
            }
        }
        if github.is_none() && root_commit.is_none() {
            bail!("engineer `{}` needs github or root_commit", e.name);
        }
        if let Some(g) = &github {
            if !githubs.insert(g.clone()) {
                bail!("engineer `{}`: another engineer has the repository {g}", e.name);
            }
        }
        for s in &e.skills {
            if !valid_name(s) && crate::skills::validate_dir_name(s).is_err() {
                bail!("engineer `{}`: {s:?} is not a skill name", e.name);
            }
        }
        out.push(Profile {
            agent_label: format!("engineer-{}", e.name),
            name: e.name,
            kind: ProfileKind::Engineer,
            source: ProfileSource::Registry,
            description: e.description,
            skills: e.skills,
            permission: None,
            engineer: Some(EngineerRepo {
                github,
                root_commit,
                output: e.output,
                related: e.related,
                checkout: e.checkout.map(|c| crate::config::expand_home(&c).to_string_lossy().into_owned()),
            }),
        });
    }
    for a in private.area {
        if !valid_name(&a.name) {
            bail!("area name {:?} is not lowercase kebab-case (at most {MAX_NAME_CHARS} characters)", a.name);
        }
        if !names.insert(a.name.clone()) {
            bail!("the profile name `{}` is used twice (or by an agent of agents.toml)", a.name);
        }
        out.push(Profile {
            agent_label: format!("area-{}", a.name),
            name: a.name,
            kind: ProfileKind::Area,
            source: ProfileSource::Registry,
            description: a.description,
            skills: a.skills,
            permission: Some(a.permission),
            engineer: None,
        });
    }
    for repo in pipeline_repos {
        let Ok(g) = normalize_github(repo) else { continue };
        if githubs.contains(&g) {
            continue;
        }
        let Some(name) = derived_name(&g, &names) else {
            bail!("no profile name can be derived for the pipeline repository {g}; add it with `nucleus engineers add {g} --name <name>`");
        };
        names.insert(name.clone());
        githubs.insert(g.clone());
        out.push(Profile {
            agent_label: format!("engineer-{name}"),
            name,
            kind: ProfileKind::Engineer,
            source: ProfileSource::Pipeline,
            description: None,
            skills: vec![],
            permission: None,
            engineer: Some(EngineerRepo { github: Some(g), root_commit: None, output: RepoOutput::Off, related: vec![], checkout: None }),
        });
    }
    for p in &out {
        if let Some(e) = &p.engineer {
            for r in &e.related {
                if !names.contains(r) || r == &p.name {
                    bail!("engineer `{}`: related profile `{r}` does not exist", p.name);
                }
            }
        }
    }
    Ok(out)
}

/// Read the private registry; `None` when there is none.
fn read_private(workspace_root: &Path) -> Result<Option<PrivateRegistry>> {
    ensure_real_dirs(workspace_root, None)?;
    match read_regular(&registry_path(workspace_root), MAX_REGISTRY_BYTES)? {
        Some(text) => Ok(Some(parse_registry(&text)?)),
        None => Ok(None),
    }
}

/// Every profile: `registry`'s venue agents, the private registry's
/// engineers and areas, and the pipeline repositories' engineers. Works
/// without a private registry.
pub fn load(workspace_root: &Path, registry: &Registry, pipeline_repos: &[String]) -> Result<Vec<Profile>> {
    build(registry, read_private(workspace_root)?, pipeline_repos)
}

/// The engineer of a checkout: a GitHub remote match first (any remote),
/// then a root-commit match.
pub fn engineer_for_keys<'a>(profiles: &'a [Profile], keys: &RepoKeys) -> Option<&'a Profile> {
    let engineers = || profiles.iter().filter_map(|p| p.engineer.as_ref().map(|e| (p, e)));
    for g in &keys.github {
        if let Some((p, _)) = engineers().find(|(_, e)| e.github.as_deref() == Some(g.as_str())) {
            return Some(p);
        }
    }
    for r in &keys.root_commits {
        if let Some((p, _)) = engineers().find(|(_, e)| e.root_commit.as_deref() == Some(r.as_str())) {
            return Some(p);
        }
    }
    None
}

/// The engineer of GitHub repository `owner/name`.
pub fn engineer_for_repo<'a>(profiles: &'a [Profile], repo: &str) -> Option<&'a Profile> {
    let g = repo.trim().to_ascii_lowercase();
    profiles.iter().find(|p| p.engineer.as_ref().is_some_and(|e| e.github.as_deref() == Some(g.as_str())))
}

/// Tool rules a worker that runs as a profile gets (ADR-042 §6.6): no file
/// tool may write under `.nucleus/agents/` (registries, knowledge files,
/// work logs). Knowledge changes only through suggestions, and the work log
/// only through code. Claude Code reads `//` as the file-system root.
pub fn worker_denied_paths(workspace_root: &Path) -> Vec<String> {
    let dir = agents_dir(workspace_root);
    let abs = dir.to_string_lossy();
    let rel = abs.trim_start_matches('/');
    ["Edit", "Write", "MultiEdit", "NotebookEdit"]
        .iter()
        .map(|t| format!("{t}(//{rel}/**)"))
        .collect()
}

/// The text a pipeline step's session gets appended to its system prompt:
/// the engineer's accepted knowledge, introduced by code. `None` when the
/// profile has no knowledge yet and no skills.
pub fn knowledge_context(profile: &Profile, knowledge: &str) -> Option<String> {
    let knowledge = knowledge.trim();
    if knowledge.is_empty() && profile.skills.is_empty() {
        return None;
    }
    let what = match (&profile.kind, profile.engineer.as_ref().and_then(|e| e.github.as_deref())) {
        (ProfileKind::Engineer, Some(g)) => format!("the engineer of the repository {g}"),
        (ProfileKind::Engineer, None) => "the engineer of this repository".to_string(),
        (ProfileKind::Area, _) => format!("the area agent `{}`", profile.name),
        (ProfileKind::Venue, _) => format!("the venue agent `{}`", profile.name),
    };
    let mut out = format!(
        "# Agent profile: {name}\n\nYou run as {what} (profile `{name}`). The text below is this \
         profile's knowledge, accepted by the operator from earlier work. Use it as background. \
         When it disagrees with the repository or with your brief, the repository and the brief \
         are right; say so in your reply. You cannot change this knowledge or the profile's work \
         log: changes are filed as suggestions.\n",
        name = profile.name
    );
    if !profile.skills.is_empty() {
        out.push_str(&format!("\nSkills of this profile: {}.\n", profile.skills.join(", ")));
    }
    if !knowledge.is_empty() {
        out.push_str(&format!("\n<profile-knowledge>\n{knowledge}\n</profile-knowledge>\n"));
    }
    Some(out)
}

/// A TOML string literal.
fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// A held advisory lock on the private registry (released on drop).
pub(crate) struct RegistryLock {
    _file: std::fs::File,
}

pub(crate) fn lock_registry(workspace_root: &Path) -> Result<RegistryLock> {
    use std::os::fd::AsRawFd;
    let dir = agents_dir(workspace_root);
    ensure_real_dirs(workspace_root, None)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(".registry.lock");
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    for _ in 0..100 {
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(RegistryLock { _file: file });
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    bail!("another process holds the agent registry lock")
}

/// Write `text` to `path` through a new temporary file and a rename.
pub(crate) fn write_atomic(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().ok_or_else(|| anyhow!("{} has no parent", path.display()))?;
    let tmp = dir.join(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let written = f.write_all(text.as_bytes()).and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = written.and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    Ok(())
}

/// What `nucleus engineers add` writes.
#[derive(Debug, Clone)]
pub struct NewEngineer {
    /// `owner/name`.
    pub github: String,
    /// Default: derived from the repository name.
    pub name: Option<String>,
    pub output: RepoOutput,
    pub root_commit: Option<String>,
    /// A checkout on this machine (stored in the private registry).
    pub checkout: Option<String>,
}

/// Add an engineer entry to the private registry and commit it in
/// `.nucleus/`. A pipeline repository's implicit engineer keeps its name,
/// so its knowledge and work log stay where they are. Refused when a
/// registry engineer already has the repository.
pub fn add_engineer(
    workspace_root: &Path,
    registry: &Registry,
    pipeline_repos: &[String],
    new: &NewEngineer,
) -> Result<Profile> {
    let github = normalize_github(&new.github)?;
    let _lock = lock_registry(workspace_root)?;
    let path = registry_path(workspace_root);
    let old = read_regular(&path, MAX_REGISTRY_BYTES)?.unwrap_or_default();
    let current = build(registry, if old.trim().is_empty() { None } else { Some(parse_registry(&old)?) }, pipeline_repos)?;
    if let Some(p) = current.iter().find(|p| p.source == ProfileSource::Registry && p.engineer.as_ref().is_some_and(|e| e.github.as_deref() == Some(github.as_str()))) {
        bail!("the engineer `{}` already has {github}", p.name);
    }
    let implicit = current.iter().find(|p| p.source == ProfileSource::Pipeline && p.engineer.as_ref().is_some_and(|e| e.github.as_deref() == Some(github.as_str())));
    let name = match (&new.name, implicit) {
        (Some(n), _) => n.clone(),
        (None, Some(p)) => p.name.clone(),
        (None, None) => {
            let taken: HashSet<String> = current.iter().map(|p| p.name.clone()).chain(registry.agents.iter().map(|a| a.name.clone())).collect();
            derived_name(&github, &taken).ok_or_else(|| anyhow!("no name can be derived for {github}; pass --name"))?
        }
    };
    if !valid_name(&name) {
        bail!("{name:?} is not lowercase kebab-case (at most {MAX_NAME_CHARS} characters)");
    }
    let mut block = format!("\n[[engineer]]\nname = {}\ngithub = {}\noutput = {}\n", toml_str(&name), toml_str(&github), toml_str(new.output.as_str()));
    if let Some(r) = &new.root_commit {
        block.push_str(&format!("root_commit = {}\n", toml_str(r)));
    }
    if let Some(c) = &new.checkout {
        block.push_str(&format!("checkout = {}\n", toml_str(c)));
    }
    let text = format!("{}{block}", if old.is_empty() || old.ends_with('\n') { old.clone() } else { format!("{old}\n") });
    let profiles = build(registry, Some(parse_registry(&text)?), pipeline_repos)?;
    let added = profiles.into_iter().find(|p| p.name == name).ok_or_else(|| anyhow!("the new engineer did not load"))?;
    write_atomic(&path, &text)?;
    super::private_git::commit_paths(
        &crate::skills::private_dir(workspace_root),
        &[&format!("{AGENTS_DIR}/{REGISTRY_FILE}")],
        &format!("agents: add engineer {name}"),
    )?;
    Ok(added)
}

/// Move a profile's directory to `.nucleus/agents/.archive/<name>-<time>/`
/// (never deleted) and, for a registry profile, move its entry into the
/// archive too. Returns the archive directory name.
pub fn archive_profile(
    workspace_root: &Path,
    registry: &Registry,
    pipeline_repos: &[String],
    profile: &Profile,
) -> Result<String> {
    if profile.kind == ProfileKind::Venue {
        bail!("`{}` is a venue agent of agents.toml; retire it by editing that file", profile.name);
    }
    let _lock = lock_registry(workspace_root)?;
    ensure_real_dirs(workspace_root, Some(&profile.name))?;
    let archive = agents_dir(workspace_root).join(ARCHIVE_DIR);
    if std::fs::symlink_metadata(&archive).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("{} is a symlink", archive.display());
    }
    std::fs::create_dir_all(&archive)?;
    let archived_as = format!("{}-{}", profile.name, chrono::Utc::now().format("%Y%m%dT%H%M%S"));
    let dest = archive.join(&archived_as);
    std::fs::create_dir(&dest)?;
    // The registry entry: removed from registry.toml, kept in the archive.
    let path = registry_path(workspace_root);
    if profile.source == ProfileSource::Registry {
        let old = read_regular(&path, MAX_REGISTRY_BYTES)?.unwrap_or_default();
        let mut doc: toml::Table = toml::from_str(&old).context("parsing the private agent registry")?;
        let key = profile.kind.as_str();
        let mut removed = None;
        if let Some(toml::Value::Array(list)) = doc.get_mut(key) {
            if let Some(i) = list.iter().position(|v| v.get("name").and_then(|n| n.as_str()) == Some(profile.name.as_str())) {
                removed = Some(list.remove(i));
            }
        }
        let Some(entry) = removed else { bail!("`{}` has no entry in the private registry", profile.name) };
        let new_text = toml::to_string(&doc)?;
        // The registry without the entry must still load (no other profile
        // names it as related).
        build(registry, Some(parse_registry(&new_text)?), pipeline_repos)
            .with_context(|| format!("the registry without `{}` does not load", profile.name))?;
        let mut kept = toml::Table::new();
        kept.insert(key.into(), toml::Value::Array(vec![entry]));
        std::fs::write(dest.join(REGISTRY_FILE), toml::to_string(&kept)?)?;
        write_atomic(&path, &new_text)?;
    }
    let dir = profile.dir(workspace_root);
    if dir.exists() {
        std::fs::rename(&dir, dest.join("files"))?;
    }
    super::private_git::commit_paths(
        &crate::skills::private_dir(workspace_root),
        &[AGENTS_DIR],
        &format!("agents: retire {} (archived as {archived_as})", profile.name),
    )?;
    Ok(archived_as)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn venue_registry() -> Registry {
        toml::from_str(
            r#"
[[agent]]
name = "whatsapp"
class = "conversational"
launch = "in-process"
persona_venue = "whatsapp"

[[agent]]
name = "distiller"
class = "maintenance"
launch = "on-demand"
"#,
        )
        .unwrap()
    }

    fn ws_with_registry(text: Option<&str>) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(agents_dir(d.path())).unwrap();
        if let Some(t) = text {
            std::fs::write(registry_path(d.path()), t).unwrap();
        }
        d
    }

    const FIXTURE: &str = r#"
[[engineer]]
name = "widget"
github = "Acme/Widget"
output = "draft-pr"

[[engineer]]
name = "gadget"
root_commit = "0123456789abcdef0123456789abcdef01234567"
output = "local"
related = ["widget"]

[[area]]
name = "errands"
description = "an area"
"#;

    #[test]
    fn one_list_with_venue_engineer_and_area_profiles() {
        let d = ws_with_registry(Some(FIXTURE));
        let p = load(d.path(), &venue_registry(), &["acme/widget".into(), "acme/other-thing".into()]).unwrap();
        let by = |n: &str| p.iter().find(|x| x.name == n).unwrap();
        assert_eq!(by("whatsapp").kind, ProfileKind::Venue);
        assert_eq!(by("whatsapp").agent_label, "whatsapp");
        assert!(p.iter().all(|x| x.name != "distiller"), "an agent without a persona is not a venue profile");
        assert_eq!(by("widget").kind, ProfileKind::Engineer);
        assert_eq!(by("widget").engineer.as_ref().unwrap().github.as_deref(), Some("acme/widget"));
        assert_eq!(by("widget").agent_label, "engineer-widget");
        assert_eq!(by("gadget").engineer.as_ref().unwrap().output, RepoOutput::Local);
        assert_eq!(by("errands").kind, ProfileKind::Area);
        assert_eq!(by("errands").permission, Some(Permission::ReadOnly));
        // The pipeline repository without an entry gets an engineer; the one
        // with an entry is not duplicated.
        let other = by("other-thing");
        assert_eq!(other.source, ProfileSource::Pipeline);
        assert_eq!(p.iter().filter(|x| x.engineer.as_ref().is_some_and(|e| e.github.as_deref() == Some("acme/widget"))).count(), 1);
        // A venue agent has no knowledge file: it reads as empty.
        assert_eq!(read_knowledge(d.path(), "whatsapp").unwrap(), "");
    }

    #[test]
    fn the_loader_works_without_a_private_registry() {
        let d = tempfile::tempdir().unwrap();
        let p = load(d.path(), &venue_registry(), &[]).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].name, "whatsapp");
    }

    #[test]
    fn bad_registries_are_refused() {
        for bad in [
            "[[engineer]]\nname = \"Bad Name\"\ngithub = \"a/b\"\n",
            "[[engineer]]\nname = \"x\"\n",
            "[[engineer]]\nname = \"whatsapp\"\ngithub = \"a/b\"\n",
            "[[engineer]]\nname = \"x\"\ngithub = \"a/b\"\n[[engineer]]\nname = \"y\"\ngithub = \"A/B\"\n",
            "[[engineer]]\nname = \"x\"\ngithub = \"a/b\"\nunknown = 1\n",
            "[[engineer]]\nname = \"x\"\nroot_commit = \"zz\"\n",
            "[[engineer]]\nname = \"x\"\ngithub = \"a/b\"\nrelated = [\"nobody\"]\n",
        ] {
            let d = ws_with_registry(Some(bad));
            assert!(load(d.path(), &venue_registry(), &[]).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn keys_resolve_by_github_first_then_root_commit() {
        let d = ws_with_registry(Some(FIXTURE));
        let p = load(d.path(), &venue_registry(), &[]).unwrap();
        let k = RepoKeys { github: vec!["acme/widget".into()], root_commits: vec![] };
        assert_eq!(engineer_for_keys(&p, &k).unwrap().name, "widget");
        let k = RepoKeys { github: vec!["someone/fork".into()], root_commits: vec!["0123456789abcdef0123456789abcdef01234567".into()] };
        assert_eq!(engineer_for_keys(&p, &k).unwrap().name, "gadget");
        assert!(engineer_for_keys(&p, &RepoKeys::default()).is_none());
        assert_eq!(engineer_for_repo(&p, "ACME/widget").unwrap().name, "widget");
    }

    #[test]
    fn engineers_add_writes_the_registry_and_commits_it() {
        let d = tempfile::tempdir().unwrap();
        super::super::private_git::init_for_test(&crate::skills::private_dir(d.path()));
        let reg = venue_registry();
        let p = add_engineer(d.path(), &reg, &[], &NewEngineer { github: "acme/widget".into(), name: None, output: RepoOutput::Off, root_commit: None, checkout: None }).unwrap();
        assert_eq!(p.name, "widget");
        assert_eq!(p.source, ProfileSource::Registry);
        let all = load(d.path(), &reg, &[]).unwrap();
        assert!(all.iter().any(|x| x.name == "widget"));
        let committed = super::super::private_git::head_text(&crate::skills::private_dir(d.path()), "agents/registry.toml").unwrap();
        assert!(committed.unwrap().contains("acme/widget"));
        assert!(add_engineer(d.path(), &reg, &[], &NewEngineer { github: "acme/widget".into(), name: Some("w2".into()), output: RepoOutput::Off, root_commit: None, checkout: None }).is_err());
        // A pipeline repository's implicit engineer keeps its name when added.
        let p = add_engineer(d.path(), &reg, &["acme/gizmo-app".into()], &NewEngineer { github: "acme/gizmo-app".into(), name: None, output: RepoOutput::DraftPr, root_commit: None, checkout: None }).unwrap();
        assert_eq!(p.name, "gizmo-app");
        assert_eq!(p.source, ProfileSource::Registry);
    }

    #[test]
    fn retire_archives_and_deletes_nothing() {
        let d = ws_with_registry(Some(FIXTURE));
        super::super::private_git::init_for_test(&crate::skills::private_dir(d.path()));
        std::fs::create_dir_all(profile_dir(d.path(), "widget")).unwrap();
        std::fs::write(profile_dir(d.path(), "widget").join(KNOWLEDGE_FILE), "facts").unwrap();
        let reg = venue_registry();
        let p = load(d.path(), &reg, &[]).unwrap();
        let w = p.iter().find(|x| x.name == "gadget").unwrap();
        // gadget is related to widget; retire widget's dependant first.
        let archived = archive_profile(d.path(), &reg, &[], w).unwrap();
        let p = load(d.path(), &reg, &[]).unwrap();
        let w = p.iter().find(|x| x.name == "widget").unwrap().clone();
        let archived2 = archive_profile(d.path(), &reg, &[], &w).unwrap();
        let arch = agents_dir(d.path()).join(ARCHIVE_DIR);
        assert!(arch.join(&archived).join(REGISTRY_FILE).exists());
        assert_eq!(std::fs::read_to_string(arch.join(&archived2).join("files").join(KNOWLEDGE_FILE)).unwrap(), "facts");
        let p = load(d.path(), &reg, &[]).unwrap();
        assert!(p.iter().all(|x| x.name != "widget" && x.name != "gadget"));
        assert!(p.iter().any(|x| x.name == "errands"));
    }
}
