//! Git operations the pipeline's own code performs (ADR-036). Network steps
//! (fetch, push) happen here, never in an agent session.
//!
//! Layout under the configured work directory, outside the Nucleus checkout:
//!
//! - `<clones_dir>/<owner>__<name>/mirror.git` — a bare repository that only
//!   Nucleus uses. It fetches from and pushes to the configured remote URL.
//!   Before every network step Nucleus writes its `config` file again from
//!   a fixed template and removes hooks, alternates and similar files, so a
//!   change an agent made to it has no effect.
//! - `<clones_dir>/<owner>__<name>/item-<n>` — a separate clone of the mirror
//!   for one item. The item's agents work there. After an agent could have
//!   written to it, Nucleus runs no git command against it: no fetch from
//!   it, no command with its `.git` as git directory. [`import`] reads only
//!   its file tree, into the mirror, with a Nucleus-owned temporary index
//!   (`--git-dir=<mirror> --work-tree=<clone>`), and makes one commit with
//!   a fixed identity and a code-owned message on the trusted base. None of
//!   the agent's commits, authors or messages is published.
//!
//! Every git process Nucleus starts runs with [`HARDENING`] and no
//! configuration file except the mirror's own template: no system and no
//! global configuration (`GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`;
//! the implementation agent runs as the same OS user and can edit
//! `~/.gitconfig`), no global attributes or excludes file, inherited
//! `GIT_*` variables removed. Network steps name the remote by its
//! configured HTTPS URL, never by a remote name, and authenticate only
//! through the `gh` credential helper at its absolute path.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Output of one git command.
#[derive(Debug, Clone)]
pub struct GitOut {
    pub ok: bool,
    /// The exit code (`None` when a signal ended git).
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// `-c` options on every git command Nucleus runs. Command-line options
/// take precedence over every configuration file, so a repository's own
/// configuration cannot turn these back on.
pub const HARDENING: &[&str] = &[
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "credential.helper=",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "core.askPass=",
    "-c",
    "core.pager=cat",
    "-c",
    "core.editor=true",
    "-c",
    "commit.gpgSign=false",
    "-c",
    "tag.gpgSign=false",
    "-c",
    "diff.external=",
    "-c",
    "core.attributesFile=/dev/null",
    "-c",
    "core.excludesFile=/dev/null",
    "-c",
    "advice.detachedHead=false",
    // No automatic maintenance (`git maintenance run --auto`, `gc --auto`),
    // which fetch and other commands start as a detached process that keeps
    // writing in the repository after the command returned (a clone could
    // not be deleted while it ran).
    "-c",
    "maintenance.auto=false",
    "-c",
    "gc.auto=0",
];

/// The git subcommands that talk to a remote; every other command runs with
/// every transport refused.
pub const NETWORK_SUBCOMMANDS: &[&str] = &["fetch", "push", "ls-remote", "clone", "pull"];

/// A repository Nucleus reads is a partial or shallow clone (review P5-03):
/// its missing objects would need a fetch, and Nucleus starts no automatic
/// fetch. Not supported for the workspace repository or a mirror.
#[derive(Debug)]
pub struct PartialRepository(pub String);

impl std::fmt::Display for PartialRepository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "partial-or-shallow-repository: {} is a partial or shallow clone, which Nucleus does not support; make it a complete clone", self.0)
    }
}
impl std::error::Error for PartialRepository {}

/// Refuse a git directory that is shallow or partial, from git's own
/// answers through the guarded start (review P7-04): `rev-parse
/// --is-shallow-repository`; `extensions.partialClone`, any
/// `remote.<name>.promisor` that git reads as true, and any
/// `remote.<name>.partialCloneFilter`, read with `git config` (so git's own
/// rules for case, whitespace, includes and booleans apply, and comments,
/// section names and values of other keys never count); and a `.promisor`
/// pack in its object folder.
pub async fn refuse_partial(git_dir: &Path) -> Result<()> {
    let pre = vec![format!("--git-dir={}", git_dir.display())];
    let refuse = || Err(anyhow::Error::new(PartialRepository(git_dir.display().to_string())));
    let shallow = run(git_dir, &pre, &["rev-parse", "--is-shallow-repository"], &[]).await?;
    if !shallow.ok {
        bail!("reading whether {} is shallow failed: {}", git_dir.display(), shallow.stderr);
    }
    if shallow.stdout.trim() == "true" {
        return refuse();
    }
    // Exit 1 from `config --get*`: the key is not set.
    let read = |args: Vec<&'static str>| {
        let pre = pre.clone();
        async move {
            let o = run(git_dir, &pre, &args, &[]).await?;
            match o.code {
                Some(0) => Ok(o.stdout),
                Some(1) => Ok(String::new()),
                _ => bail!("reading the partial-clone settings of {} failed: {}", git_dir.display(), o.stderr),
            }
        }
    };
    if !read(vec!["config", "--get-regexp", r"^extensions\.partialclone$"]).await?.trim().is_empty() {
        return refuse();
    }
    if read(vec!["config", "--type=bool", "--get-regexp", r"^remote\..*\.promisor$"]).await?.lines().any(|l| l.trim_end().ends_with(" true")) {
        return refuse();
    }
    if !read(vec!["config", "--get-regexp", r"^remote\..*\.partialclonefilter$"]).await?.trim().is_empty() {
        return refuse();
    }
    let promisor_pack = std::fs::read_dir(git_dir.join("objects/pack"))
        .map(|d| d.flatten().any(|e| e.file_name().to_string_lossy().ends_with(".promisor")))
        .unwrap_or(false);
    if promisor_pack {
        return refuse();
    }
    Ok(())
}

/// What the secret-check script and the machine-wide commit-guard scanner
/// would read with git, read here through the pinned and guarded git
/// (reviews P3-01, P5-02): the script's top folder, main checkout and
/// committed skill names, and the scanner's three queries (is this a
/// repository, `commit-guard.enabled`, `commit-guard.allow`), with their
/// output and whether they succeeded. A read that fails is an error, never
/// an empty value (review P5-03); a workspace that is not a git repository
/// gets the values the script's normal mode computes for one.
#[derive(Debug, Default)]
pub struct SecretGuardInputs {
    pub workspace_root: String,
    pub main_checkout: String,
    pub repo_skills: String,
    /// The scanner's `git rev-parse --git-dir` output; `None` when the
    /// workspace is not a repository.
    pub git_dir: Option<String>,
    /// `git config --local --type=bool --get commit-guard.enabled`; `None`
    /// when unset.
    pub guard_enabled: Option<String>,
    /// `git config --local --get-all commit-guard.allow`; `None` when unset.
    pub guard_allow: Option<String>,
}

/// A read of the guard inputs failed.
fn read_failed(what: &str, out: &GitOut) -> anyhow::Error {
    anyhow::anyhow!("secret-guard-input-unreadable: {what} failed: {}", out.stderr.trim())
}

pub async fn secret_guard_inputs(ws: &Path) -> Result<SecretGuardInputs> {
    let gd = git(ws, &["rev-parse", "--git-dir"]).await?;
    if !gd.ok {
        if gd.stderr.contains("not a git repository") {
            return Ok(SecretGuardInputs { workspace_root: ws.to_string_lossy().into_owned(), ..Default::default() });
        }
        return Err(read_failed("git rev-parse --git-dir", &gd));
    }
    let git_dir = gd.stdout.trim().to_string();
    let abs_git_dir = git(ws, &["rev-parse", "--absolute-git-dir"]).await?;
    if !abs_git_dir.ok {
        return Err(read_failed("git rev-parse --absolute-git-dir", &abs_git_dir));
    }
    refuse_partial(Path::new(abs_git_dir.stdout.trim())).await?;
    let top = git(ws, &["rev-parse", "--show-toplevel"]).await?;
    let workspace_root = if top.ok && !top.stdout.trim().is_empty() { top.stdout.trim().to_string() } else { ws.to_string_lossy().into_owned() };
    let root = Path::new(&workspace_root);
    let common = git(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).await?;
    if !common.ok {
        return Err(read_failed("git rev-parse --git-common-dir", &common));
    }
    let main_checkout = common.stdout.trim().trim_end_matches("/.git").to_string();
    refuse_partial(Path::new(common.stdout.trim())).await?;
    // Committed skill names: an unborn HEAD has none; any other failure
    // stops the check (fail closed).
    let mut repo_skills = String::new();
    if git(root, &["rev-parse", "-q", "--verify", "HEAD"]).await?.ok {
        let listed = git(root, &["ls-tree", "-r", "--name-only", "HEAD", "--", ".claude/skills"]).await?;
        if !listed.ok {
            return Err(read_failed("listing the committed skills (git ls-tree HEAD -- .claude/skills)", &listed));
        }
        let mut names: Vec<&str> = listed.stdout.lines().filter_map(|l| l.split('/').nth(2)).collect();
        names.sort_unstable();
        names.dedup();
        repo_skills = names.join("\n");
    }
    // The scanner's own queries, from the folder it runs in; exit 1 = unset.
    let setting = |out: GitOut, what: &str| -> Result<Option<String>> {
        if out.ok {
            Ok(Some(out.stdout))
        } else if out.stderr.trim().is_empty() {
            Ok(None)
        } else {
            Err(read_failed(what, &out))
        }
    };
    let guard_enabled = setting(git(ws, &["config", "--local", "--type=bool", "--get", "commit-guard.enabled"]).await?, "reading commit-guard.enabled")?;
    let guard_allow = setting(git(ws, &["config", "--local", "--get-all", "commit-guard.allow"]).await?, "reading commit-guard.allow")?;
    Ok(SecretGuardInputs { workspace_root, main_checkout, repo_skills, git_dir: Some(git_dir), guard_enabled, guard_allow })
}

/// The identity and message of the one commit Nucleus publishes for an
/// item (from `nucleus.toml`, never from an agent or a git config).
#[derive(Debug, Clone)]
pub struct CommitSpec {
    pub author_name: String,
    pub author_email: String,
    pub message: String,
}

/// Branch names Nucleus never pushes to, besides the repository's default
/// branch.
pub const PROTECTED_BRANCHES: &[&str] = &["main", "master", "develop", "development", "trunk", "production", "release", "gh-pages"];

/// Where Nucleus fetches from and pushes to, and how it authenticates.
#[derive(Debug, Clone)]
pub struct Remote {
    /// The configured repository's URL (never read from a clone).
    pub url: String,
    /// The pinned `gh`, the only credential helper, for an HTTPS URL;
    /// `None` for a local repository path (tests).
    pub gh: Option<Pin>,
    /// Package S3: the workspace root whose send gate an HTTPS remote's
    /// network commands take a permit from (`None` for a local path, which
    /// reaches no network).
    pub gate_root: Option<PathBuf>,
}

impl Remote {
    /// The URL of `repo` from the configured template (`{repo}` is
    /// replaced by `owner/name`). Only HTTPS URLs are accepted (and a local
    /// absolute path, used by tests): SSH would need an ssh command, and
    /// git would read it from a configuration file the agent can write.
    /// `gh_bin` is resolved to an absolute path through `PATH` when it is a
    /// bare name.
    pub fn for_repo(template: &str, repo: &str, gh: Option<&Pin>, gate_root: &Path) -> Result<Remote> {
        check_repo_name(repo)?;
        let url = template.replace("{repo}", repo);
        if url.trim().is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace() || c == '"' || c == '\\' || c == '\'') {
            bail!("the remote URL for {repo} is empty or contains a character that is not allowed");
        }
        if url.starts_with("https://") {
            let gh = gh.context("an HTTPS remote needs gh, and no gh is pinned")?;
            return Ok(Remote { url, gh: Some(gh.clone()), gate_root: Some(gate_root.to_path_buf()) });
        }
        if url.starts_with('/') {
            return Ok(Remote { url, gh: None, gate_root: None });
        }
        bail!("the remote URL for {repo} must start with https:// (SSH and other transports are not supported)")
    }

    /// The `-c` options that set the pinned `gh` as credential helper
    /// (after [`HARDENING`] reset the list), after checking its hash: git
    /// runs the helper itself, so the check happens right before the git
    /// process that may run it starts.
    /// Package S3: the permit of a network command to this remote. A local
    /// path reaches no network: no permit. A read (fetch, ls-remote) takes
    /// maximum 0 ("this node is primary now") and keeps its own limit; a
    /// push is a long act ([`PUSH_MAX`]) keyed by `push_key`.
    fn net_permit(&self, push_key: Option<&str>) -> Result<Option<crate::swarm::gate::Permit>> {
        if self.url.starts_with('/') {
            return Ok(None);
        }
        let ws = self.gate_root.as_deref().context("a network remote without the workspace root of its send gate")?;
        use crate::swarm::gate::{act, act_long, Action, ActionKind};
        Ok(Some(match push_key {
            Some(key) => act_long(ws, &Action { kind: ActionKind::GitNetwork, max: PUSH_MAX }, key)?,
            None => act(ws, &Action::read())?,
        }))
    }

    fn credential_args(&self) -> Result<Vec<String>> {
        match &self.gh {
            Some(gh) => {
                gh.verify().map_err(|why| anyhow::Error::new(super::tools::ToolChanged(why)))?;
                let quoted = format!("'{}'", gh.path.to_string_lossy().replace('\'', r"'\''"));
                Ok(vec!["-c".into(), format!("credential.helper=!{quoted} auth git-credential")])
            }
            None => Ok(vec![]),
        }
    }
}

pub use super::tools::resolve_bin;
use super::tools::Pin;

/// `owner/name` with GitHub's characters only.
pub fn check_repo_name(repo: &str) -> Result<()> {
    let ok_part = |p: &str| {
        !p.is_empty() && p != "." && p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    match repo.split_once('/') {
        Some((o, n)) if ok_part(o) && ok_part(n) => Ok(()),
        _ => bail!("{repo:?} is not a repository name of the form owner/name"),
    }
}

/// Run git in `cwd` with [`HARDENING`], extra `-c` options and extra
/// environment. Every inherited `GIT_*` variable is removed, so a caller's
/// `GIT_DIR` or `GIT_INDEX_FILE` (a git hook's environment) cannot redirect
/// the command, and no system or global configuration is read.
/// The one way work builds a git process: the pinned git (hash checked
/// right before), [`HARDENING`], no system or global configuration, no
/// inherited `GIT_*` variable, then `env`.
pub(super) fn git_command(cwd: &Path, pre: &[String], args: &[&str], env: &[(&str, &str)]) -> Result<tokio::process::Command> {
    git_command_net(cwd, pre, args, env, None)
}

/// The time limit of a push (package S3: a long act, at most
/// `config::SWARM_LONG_ACT_MAX`, the permit's maximum).
pub const PUSH_MAX: Duration = crate::config::SWARM_LONG_ACT_MAX;
/// The time limit of every other git command (a read keeps it).
pub const GIT_LIMIT: Duration = Duration::from_secs(600);

/// The remote a network subcommand in `args` names (its first argument that
/// is not an option), when it is not a local absolute path: such a command
/// reaches the network and needs a permit (package S3).
fn network_remote<'a>(args: &[&'a str]) -> Option<&'a str> {
    let sub = args.iter().position(|a| !a.starts_with('-'))?;
    if !NETWORK_SUBCOMMANDS.contains(&args[sub]) {
        return None;
    }
    let remote = args[sub + 1..].iter().find(|a| !a.starts_with('-')).copied().unwrap_or("");
    (!remote.starts_with('/')).then_some(remote)
}

/// [`git_command`] with the permit of a network command (package S3): a
/// network subcommand to a remote that is not a local path is refused
/// without one.
fn git_command_net(cwd: &Path, pre: &[String], args: &[&str], env: &[(&str, &str)], net: Option<&crate::swarm::gate::Permit>) -> Result<tokio::process::Command> {
    check_live_folders(cwd, pre, args, env)?;
    // The test instance's spawn guard stays first (Pin::start), then the
    // send gate's permit (package S3).
    let mut cmd = super::tools::git_pin()?.start(super::tools::Tool::Git, args)?;
    if let (Some(remote), None) = (network_remote(args), net) {
        bail!("git {} to {remote:?} without a permit of the send gate", args.iter().find(|a| !a.starts_with('-')).unwrap_or(&""));
    }
    // The environment, in this order (review P5-01): every inherited `GIT_*`
    // variable is removed first, then the final values are set, so an
    // inherited variable can never remove one of them.
    clear_inherited_git(&mut cmd, std::env::vars_os().map(|(key, _)| key));
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_NO_LAZY_FETCH", "1");
    for (k, v) in env {
        cmd.env(k, v);
    }
    // No automatic network activity (reviews P3-01, P5-01): no lazy fetch of
    // a promisor's missing objects (the variable above and the option), no
    // submodule recursion, and for a command that is not a network command
    // every transport denied on the command line, the general setting and
    // each protocol by name: a command-line setting overrides the
    // repository's configuration files, so a repository's own
    // `protocol.<name>.allow` cannot turn one back on.
    let network = args.iter().find(|a| !a.starts_with('-')).is_some_and(|s| NETWORK_SUBCOMMANDS.contains(s));
    let mut extra: Vec<&str> =
        vec!["--no-lazy-fetch", "-c", "fetch.recurseSubmodules=false", "-c", "submodule.recurse=false", "-c", "fetch.writeCommitGraph=false"];
    if !network {
        extra.extend(LOCAL_ONLY);
    }
    cmd.current_dir(cwd).args(HARDENING).args(&extra).args(pre).args(args).kill_on_drop(true);
    Ok(cmd)
}

/// Remove every inherited Git setting before installing the pinned settings.
fn clear_inherited_git(cmd: &mut tokio::process::Command, keys: impl Iterator<Item = std::ffi::OsString>) {
    for key in keys {
        if key.to_string_lossy().starts_with("GIT_") { cmd.env_remove(key); }
    }
}

/// The settings that deny every transport to a command that is not a
/// network command: the general policy and each protocol git names.
pub const LOCAL_ONLY: &[&str] = &[
    "-c",
    "protocol.allow=never",
    "-c",
    "protocol.file.allow=never",
    "-c",
    "protocol.http.allow=never",
    "-c",
    "protocol.https.allow=never",
    "-c",
    "protocol.ssh.allow=never",
    "-c",
    "protocol.git.allow=never",
    "-c",
    "protocol.ext.allow=never",
];

/// Run git in `cwd` with [`HARDENING`], extra `-c` options and extra
/// environment (see [`git_command`]).
pub(super) async fn run(cwd: &Path, pre: &[String], args: &[&str], env: &[(&str, &str)]) -> Result<GitOut> {
    run_net(cwd, pre, args, env, None, GIT_LIMIT).await
}

/// [`run`] with a network command's permit and its time limit.
async fn run_net(cwd: &Path, pre: &[String], args: &[&str], env: &[(&str, &str)], net: Option<&crate::swarm::gate::Permit>, limit: Duration) -> Result<GitOut> {
    let mut cmd = git_command_net(cwd, pre, args, env, net)?;
    cmd.stdin(std::process::Stdio::null());
    // S3-02: git and its helpers (remote-https, send-pack) end together at
    // the limit (the permit's maximum for a push).
    let out = super::tools::output_with_containment(cmd, limit, "git", net.is_some_and(|p| p.deadline().is_some() && p.max() > Duration::ZERO)).await?;
    Ok(GitOut {
        ok: out.status.success(),
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

/// A hardened git command in `dir`.
pub async fn git(dir: &Path, args: &[&str]) -> Result<GitOut> {
    run(dir, &[], args, &[]).await
}

async fn git_ok(dir: &Path, args: &[&str]) -> Result<String> {
    let out = git(dir, args).await?;
    if !out.ok {
        bail!("git {} failed: {}", args.join(" "), out.stderr);
    }
    Ok(out.stdout)
}

/// A hardened git command on the mirror (`--git-dir=<mirror>`).
pub(super) async fn mirror_git(mirror: &Path, pre: &[String], args: &[&str], env: &[(&str, &str)]) -> Result<GitOut> {
    let mut all = vec![format!("--git-dir={}", mirror.display())];
    all.extend(pre.iter().cloned());
    run(mirror, &all, args, env).await
}

/// A network command on the mirror against `remote` (package S3): the
/// permit is taken immediately before the command; a push is a long act
/// keyed by `push_key` and runs at most its permit's maximum, a read keeps
/// [`GIT_LIMIT`].
async fn mirror_git_remote(mirror: &Path, remote: &Remote, args: &[&str], push_key: Option<&str>) -> Result<GitOut> {
    let mut all = vec![format!("--git-dir={}", mirror.display())];
    all.extend(remote.credential_args()?);
    let permit = remote.net_permit(push_key)?;
    let limit = match (&permit, push_key) {
        (Some(p), Some(_)) => p.max(),
        (None, Some(_)) => PUSH_MAX,
        _ => GIT_LIMIT,
    };
    run_net(mirror, &all, args, &[], permit.as_ref(), limit).await
}

/// A hardened git command on the mirror whose standard output is kept as
/// bytes (paths that are not UTF-8 survive; review P7-06), with `input` on
/// its standard input when given. Returns the exit code and the output.
pub(super) async fn mirror_git_raw(mirror: &Path, pre: &[String], args: &[&str], input: Option<&[u8]>) -> Result<(Option<i32>, Vec<u8>, String)> {
    use tokio::io::AsyncWriteExt;
    let mut all = vec![format!("--git-dir={}", mirror.display())];
    all.extend(pre.iter().cloned());
    let mut cmd = git_command(mirror, &all, args, &[])?;
    cmd.stdin(if input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().context("running git")?;
    if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
        let data = data.to_vec();
        tokio::spawn(async move {
            let _ = stdin.write_all(&data).await;
        });
    }
    let out = tokio::time::timeout(Duration::from_secs(600), child.wait_with_output()).await.context("git did not finish within 600 s")??;
    Ok((out.status.code(), out.stdout, String::from_utf8_lossy(&out.stderr).trim().to_string()))
}

pub(super) async fn mirror_ok(mirror: &Path, args: &[&str]) -> Result<String> {
    let out = mirror_git(mirror, &[], args, &[]).await?;
    if !out.ok {
        bail!("git {} failed: {}", args.join(" "), out.stderr);
    }
    Ok(out.stdout)
}

/// The directory of one repo under the work dir.
pub fn repo_dir(clones_dir: &Path, repo: &str) -> PathBuf {
    clones_dir.join(repo.replace('/', "__"))
}

pub fn mirror_path(clones_dir: &Path, repo: &str) -> PathBuf {
    repo_dir(clones_dir, repo).join("mirror.git")
}

/// The item's clone.
pub fn worktree_path(clones_dir: &Path, repo: &str, item: i64) -> PathBuf {
    repo_dir(clones_dir, repo).join(format!("item-{item}"))
}

/// The mirror ref that holds the commit Nucleus collected from item `n`.
pub fn item_ref(item: i64) -> String {
    format!("refs/nucleus/item-{item}")
}

/// Refuse a work dir inside the Nucleus checkout: the agents' clones must
/// not be part of the Nucleus repo.
pub fn check_clones_dir(clones_dir: &Path, workspace_root: &Path) -> Result<()> {
    if !clones_dir.is_absolute() {
        bail!("[work] clones_dir must be an absolute path (or start with ~/), got {}", clones_dir.display());
    }
    let ws = canonical_lenient(workspace_root);
    let wd = canonical_lenient(clones_dir);
    if wd.starts_with(&ws) {
        bail!("[work] clones_dir {} is inside the Nucleus checkout; choose a directory outside it", wd.display());
    }
    // Review of the first real run, L6: never the file-system root, the
    // home folder, a folder that holds the workspace, or a folder others
    // can write (another user could plant a clone-shaped folder there).
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| canonical_lenient(Path::new(&h)));
    if wd == Path::new("/") || home.as_deref() == Some(wd.as_path()) || ws.starts_with(&wd) {
        bail!("[work] clones_dir {} is the file-system root, the home folder or a folder above the workspace; choose a folder of its own", wd.display());
    }
    if let Ok(m) = std::fs::metadata(&wd) {
        use std::os::unix::fs::PermissionsExt;
        if m.permissions().mode() & 0o002 != 0 {
            bail!("[work] clones_dir {} can be written by other users; choose a folder only this user can write", wd.display());
        }
    }
    Ok(())
}

/// Folders a live system runs from (ADR-049 P10): the workspace root, the
/// generation folder (ADR-043) and every `[[work.repos]] live_paths` entry,
/// registered when a pipeline context is built. The configured path is
/// kept as given and resolved again at every check (review P10-06), with
/// every target it was seen to resolve to. The set only grows within a
/// process.
static LIVE_FOLDERS: std::sync::RwLock<Vec<(PathBuf, Vec<PathBuf>)>> = std::sync::RwLock::new(Vec::new());

/// Register folders git must never run in ([`check_live_folders`]).
pub fn add_live_folders(paths: impl IntoIterator<Item = PathBuf>) {
    let mut v = LIVE_FOLDERS.write().unwrap_or_else(|e| e.into_inner());
    for p in paths {
        let c = canonical_lenient(&p);
        match v.iter_mut().find(|(raw, _)| *raw == p) {
            Some((_, seen)) if !seen.contains(&c) => seen.push(c),
            Some(_) => {}
            None => v.push((p, vec![c])),
        }
    }
}

/// The (device, inode) of an existing path.
fn dev_ino(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

/// The live folder `p` (links resolved) is or lies inside, resolving every
/// registered live path again now (review P10-06): by path prefix against
/// its current and every earlier-seen target, and by device and inode of
/// `p` and each of its existing parents against the live folder's.
pub fn in_live_folder(p: &Path) -> Option<PathBuf> {
    let c = canonical_lenient(p);
    let mut ancestors: Vec<(u64, u64)> = Vec::new();
    let mut a = Some(c.as_path());
    while let Some(x) = a {
        if let Some(di) = dev_ino(x) {
            ancestors.push(di);
        }
        a = x.parent();
    }
    let mut v = LIVE_FOLDERS.write().unwrap_or_else(|e| e.into_inner());
    for (raw, seen) in v.iter_mut() {
        let now = canonical_lenient(raw);
        if !seen.contains(&now) {
            seen.push(now.clone());
        }
        if seen.iter().any(|t| c.starts_with(t)) {
            return Some(now);
        }
        if let Some(di) = dev_ino(&now) {
            if ancestors.contains(&di) {
                return Some(now);
            }
        }
    }
    None
}

/// A git command would run in a live folder (ADR-049 P10).
#[derive(Debug)]
pub struct LiveFolderRefused(pub String);

impl std::fmt::Display for LiveFolderRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "live-folder: {}", self.0)
    }
}
impl std::error::Error for LiveFolderRefused {}

/// The environment variables by which git selects a repository, a work
/// tree or its object and index storage (git(1), "ENVIRONMENT VARIABLES",
/// "The Git Repository"): checked by the live-folder rule when a caller
/// sets one.
const FOLDER_ENV: &[&str] = &["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"];

/// The guarded start's live-folder rule (ADR-049 P10, review P10-05): no
/// git command runs in a live folder. The folders git would use are
/// computed from everything that selects them (git(1)): the working folder;
/// `--git-dir=<p>` and `--work-tree=<p>` (a relative path resolved against
/// the working folder, as git does); the variables of [`FOLDER_ENV`] the
/// caller sets (inherited `GIT_*` are removed before); a `.git` file in the
/// working folder or work tree (its `gitdir:` and that folder's
/// `commondir`); a clone's or init's destination. `-C` and the separate
/// forms `--git-dir <p>`, `--work-tree <p>` are refused: work does not use
/// them. Links are resolved. The only exception is the reads the secret
/// check and the push checks make (`rev-parse`, `ls-tree`, `for-each-ref`,
/// `symbolic-ref -q <name>`, `config` with a `--get` form), which change
/// nothing. A remote named as an argument is not a folder git runs in; the
/// test-instance guard checks it.
fn check_live_folders(cwd: &Path, pre: &[String], args: &[&str], env: &[(&str, &str)]) -> Result<()> {
    let refuse = |what: String| Err(anyhow::Error::new(LiveFolderRefused(what)));
    let all: Vec<&str> = pre.iter().map(String::as_str).chain(args.iter().copied()).collect();
    for (i, a) in all.iter().enumerate() {
        if *a == "-C" || (*a == "--git-dir" || *a == "--work-tree") && all.get(i + 1).is_some_and(|n| !n.starts_with('-')) {
            return refuse(format!("git option {a} with a separate value is not started by Nucleus"));
        }
    }
    let sub = args.iter().find(|a| !a.starts_with('-')).copied().unwrap_or("");
    let read_only = matches!(sub, "rev-parse" | "ls-tree" | "for-each-ref")
        || (sub == "symbolic-ref" && args.contains(&"-q") && args.iter().filter(|a| !a.starts_with('-')).count() == 2)
        || (sub == "config" && args.iter().any(|a| matches!(*a, "--get" | "--get-all" | "--get-regexp")));
    if read_only {
        return Ok(());
    }
    let at = |v: &str| {
        let p = Path::new(v);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        }
    };
    let mut places: Vec<PathBuf> = vec![cwd.to_path_buf()];
    for a in &all {
        for flag in ["--git-dir=", "--work-tree="] {
            if let Some(v) = a.strip_prefix(flag) {
                places.push(at(v));
            }
        }
    }
    for (k, v) in env {
        if FOLDER_ENV.contains(k) {
            places.extend(v.split(':').filter(|x| !x.is_empty()).map(at));
        }
    }
    if matches!(sub, "clone" | "init") {
        let after: Vec<&&str> = args.iter().skip_while(|a| **a != sub).skip(1).collect();
        if let Some(dst) = after.into_iter().rev().find(|a| !a.starts_with('-')) {
            places.push(at(dst));
        }
    }
    // `-c core.worktree=<path>` selects the work tree (review S-14).
    for (i, a) in all.iter().enumerate() {
        if *a == "-c" {
            if let Some(v) = all.get(i + 1).and_then(|n| n.strip_prefix("core.worktree=")) {
                places.push(at(v));
            }
        }
    }
    // Discovery (review S-14): git walks up from the working folder to the
    // first `.git`, so every folder above it counts as a place.
    let mut up = cwd.parent();
    while let Some(d) = up {
        if d.join(".git").exists() {
            places.push(d.to_path_buf());
            break;
        }
        up = d.parent();
    }
    // A `.git` file redirects to another git folder (a linked worktree or a
    // submodule): that folder and its common folder count too. A `.git`
    // folder with a `commondir` file has a common folder elsewhere, and the
    // repository's `core.worktree` names a work tree (review S-14).
    let mut more = Vec::new();
    let common_and_worktree = |gd: &Path, more: &mut Vec<PathBuf>| {
        if let Ok(cd) = std::fs::read_to_string(gd.join("commondir")) {
            let cd = cd.trim();
            more.push(if Path::new(cd).is_absolute() { PathBuf::from(cd) } else { gd.join(cd) });
        }
        if let Ok(cfg) = std::fs::read_to_string(gd.join("config")) {
            for line in cfg.lines() {
                let l = line.trim();
                if let Some(v) = l.strip_prefix("worktree").map(str::trim_start).and_then(|r| r.strip_prefix('=')) {
                    let v = v.trim().trim_matches('"');
                    more.push(if Path::new(v).is_absolute() { PathBuf::from(v) } else { gd.join(v) });
                }
            }
        }
    };
    for p in &places {
        let dotgit = p.join(".git");
        if let Ok(t) = std::fs::read_to_string(&dotgit) {
            if let Some(g) = t.lines().find_map(|l| l.strip_prefix("gitdir:")).map(|g| g.trim()) {
                let gd = if Path::new(g).is_absolute() { PathBuf::from(g) } else { p.join(g) };
                common_and_worktree(&gd, &mut more);
                more.push(gd);
            }
        } else if dotgit.is_dir() {
            common_and_worktree(&dotgit, &mut more);
        } else if p.join("HEAD").is_file() {
            // A bare repository or a git folder named directly.
            common_and_worktree(p, &mut more);
        }
    }
    places.extend(more);
    for p in places {
        if let Some(live) = in_live_folder(&p) {
            return refuse(format!("git {sub} would use {}, inside the live folder {}; Nucleus runs no git there", p.display(), live.display()));
        }
    }
    Ok(())
}

/// `p` with its longest existing prefix canonicalized (symlinks such as
/// macOS's `/var` → `/private/var` resolved) and the rest appended.
pub fn canonical_lenient(p: &Path) -> PathBuf {
    let mut existing = p.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (existing.file_name().map(|n| n.to_os_string()), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
    let mut out = existing.canonicalize().unwrap_or(existing);
    for name in rest.into_iter().rev() {
        out.push(name);
    }
    out
}

/// The only configuration the mirror has: written again before every
/// network step.
fn mirror_config(url: &str) -> String {
    format!(
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = true\n\
         [remote \"origin\"]\n\turl = {url}\n\tfetch = +refs/heads/*:refs/heads/*\n"
    )
}

/// Name prefix of an import's scratch directory inside the mirror (its
/// temporary object directory, index and snapshot).
pub const SCRATCH_PREFIX: &str = "nucleus-import-";
/// Scratch directories older than this are left by a stopped import and
/// removed when the mirror is opened.
pub const SCRATCH_MAX_AGE: Duration = Duration::from_secs(6 * 60 * 60);

/// Remove scratch directories older than [`SCRATCH_MAX_AGE`].
pub fn sweep_scratch(mirror: &Path) -> Result<usize> {
    let mut removed = 0;
    let Ok(entries) = std::fs::read_dir(mirror) else { return Ok(0) };
    for e in entries.flatten() {
        if !e.file_name().to_string_lossy().starts_with(SCRATCH_PREFIX) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|age| age > SCRATCH_MAX_AGE)
            .unwrap_or(false);
        if old && std::fs::remove_dir_all(e.path()).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Files in a git directory that can run commands, redirect object or ref
/// lookups, or add configuration. Removed from the mirror before every use.
const MIRROR_STRAY: &[&str] = &["hooks", "objects/info/alternates", "objects/info/http-alternates", "commondir", "config.worktree", "info/attributes", "gitdir"];

/// Put the mirror back into the state Nucleus defines: its `config` is the
/// template for `remote`, and hooks, alternates and similar files are
/// gone. A mirror path that is a symlink or not a directory is removed and
/// created again. Returns true when the stored remote URL differed (the
/// mirror was changed by someone else).
pub async fn reset_mirror(mirror: &Path, remote: &Remote) -> Result<bool> {
    let meta = std::fs::symlink_metadata(mirror);
    let usable = matches!(&meta, Ok(m) if m.is_dir()) && mirror.join("objects").is_dir() && mirror.join("HEAD").is_file();
    if !usable {
        if let Ok(m) = &meta {
            if m.is_dir() {
                std::fs::remove_dir_all(mirror).with_context(|| format!("removing {}", mirror.display()))?;
            } else {
                std::fs::remove_file(mirror).with_context(|| format!("removing {}", mirror.display()))?;
            }
        }
        let parent = mirror.parent().context("the mirror path has no parent")?;
        std::fs::create_dir_all(parent)?;
        let out = run(parent, &[], &["init", "--quiet", "--bare", "--template=", &mirror.to_string_lossy()], &[]).await?;
        if !out.ok {
            bail!("git init --bare {} failed: {}", mirror.display(), out.stderr);
        }
    }
    let config_path = mirror.join("config");
    let before = std::fs::read_to_string(&config_path).unwrap_or_default();
    let changed = usable && !before.contains(&format!("\turl = {}\n", remote.url));
    let wanted = mirror_config(&remote.url);
    if before != wanted {
        if std::fs::symlink_metadata(&config_path).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            std::fs::remove_file(&config_path)?;
        }
        std::fs::write(&config_path, wanted)?;
    }
    for stray in MIRROR_STRAY {
        let p = mirror.join(stray);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&p)?,
            Ok(_) => std::fs::remove_file(&p)?,
            Err(_) => {}
        }
    }
    if changed {
        tracing::warn!(mirror = %mirror.display(), "work: the mirror's remote was changed; it was reset to the configured URL");
    }
    // A mirror Nucleus made is a complete clone (`init --bare`, a fetch with
    // no filter and no depth); a partial or shallow one is refused (review
    // P5-03).
    refuse_partial(mirror).await?;
    sweep_scratch(mirror)?;
    Ok(changed)
}

/// The mirror, reset (no network step). Every use of the mirror goes
/// through this or [`sync_mirror`].
pub async fn open_mirror(clones_dir: &Path, repo: &str, remote: &Remote) -> Result<PathBuf> {
    let mirror = mirror_path(clones_dir, repo);
    reset_mirror(&mirror, remote).await?;
    Ok(mirror)
}

/// Create or reset the mirror and fetch every branch from the configured
/// remote. Returns the mirror path.
pub async fn sync_mirror(clones_dir: &Path, repo: &str, remote: &Remote) -> Result<PathBuf> {
    let mirror = mirror_path(clones_dir, repo);
    reset_mirror(&mirror, remote).await?;
    let out = mirror_git_remote(&mirror, remote, &["fetch", "--quiet", "--prune", "--no-tags", "--update-head-ok", &remote.url, "+refs/heads/*:refs/heads/*"], None).await?;
    if !out.ok {
        bail!("fetching {} failed: {}", repo, out.stderr);
    }
    Ok(mirror)
}

/// The branch pull requests target: configured, or the remote's HEAD
/// (asked from the configured URL).
pub async fn default_branch(mirror: &Path, remote: &Remote, configured: Option<&str>) -> Result<String> {
    if let Some(b) = configured.filter(|b| !b.trim().is_empty()) {
        return Ok(b.trim().to_string());
    }
    remote_head(mirror, remote).await
}

/// The remote's HEAD branch, read live.
pub async fn remote_head(mirror: &Path, remote: &Remote) -> Result<String> {
    let out = mirror_git_remote(mirror, remote, &["ls-remote", "--symref", &remote.url, "HEAD"], None).await?;
    if !out.ok {
        bail!("reading the remote's HEAD failed: {}", out.stderr);
    }
    out.stdout
        .lines()
        .find_map(|l| l.strip_prefix("ref: refs/heads/").and_then(|r| r.split_whitespace().next()).map(str::to_string))
        .context("cannot tell the remote's default branch")
}

/// The commit the remote's exact ref `refs/heads/<branch>` holds now
/// (`ls-remote` against the configured URL), or `None` when it does not
/// exist.
pub async fn remote_branch(mirror: &Path, remote: &Remote, branch: &str) -> Result<Option<String>> {
    check_branch_name(branch)?;
    reset_mirror(mirror, remote).await?;
    let want = format!("refs/heads/{branch}");
    let out = mirror_git_remote(mirror, remote, &["ls-remote", &remote.url, &want], None).await?;
    if !out.ok {
        bail!("reading {want} at the remote failed: {}", out.stderr);
    }
    Ok(out.stdout.lines().find_map(|l| {
        let (sha, name) = l.split_once('\t')?;
        (name == want).then(|| sha.trim().to_string())
    }))
}

/// Create the item's clone again from the mirror, detached at `base_ref`.
/// Used for the read-only lead, and again right
/// before implementation so the work starts from the newest base. When the
/// mirror holds collected work for the item (`refs/nucleus/item-<n>`,
/// a retry after the clone was lost) and `branch` is given, the clone is
/// put on `branch` at that work; otherwise `branch` is created at the base.
/// Returns the base commit the clone starts from (the commit Nucleus's one
/// commit for the item will have as its parent), and whether collected
/// work was restored (then the item keeps the base that work was built on).
/// A clone of the mirror for one item of a run (ADR-049 P5), checked out
/// detached at `base_sha`. The commit is pinned in the mirror under
/// `base_ref` (a `refs/nucleus/` ref, which the fetch's prune never
/// removes) and fetched into the clone from the mirror by its path, so the
/// clone has it even when no branch contains it any more. Git runs in the
/// clone only here, before an agent works in it.
pub async fn prepare_clone_at(mirror: &Path, wt: &Path, base_sha: &str, base_ref: &str) -> Result<()> {
    if !base_sha.chars().all(|c| c.is_ascii_hexdigit()) || base_sha.len() < 40 {
        bail!("{base_sha:?} is not a commit id");
    }
    if !base_ref.starts_with("refs/nucleus/") || base_ref.contains("..") {
        bail!("{base_ref:?} is not a Nucleus ref");
    }
    mirror_ok(mirror, &["update-ref", base_ref, base_sha]).await?;
    if std::fs::symlink_metadata(wt).is_ok() {
        remove_clone(wt)?;
    }
    let parent = wt.parent().context("the clone path has no parent")?;
    std::fs::create_dir_all(parent)?;
    let out = run(
        parent,
        &[],
        &["clone", "--quiet", "--no-hardlinks", "--template=", "--no-checkout", &mirror.to_string_lossy(), &wt.to_string_lossy()],
        &[],
    )
    .await?;
    if !out.ok {
        bail!("cloning the mirror into {} failed: {}", wt.display(), out.stderr);
    }
    git_ok(wt, &["fetch", "--quiet", "--no-tags", &mirror.to_string_lossy(), &format!("+{base_ref}:refs/nucleus/base")]).await?;
    git_ok(wt, &["checkout", "--quiet", "--detach", base_sha]).await?;
    Ok(())
}

/// Remove a folder Nucleus made when the value goes out of scope.
pub struct RemoveOnDrop(pub PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.0).is_ok() {
            if let Err(e) = remove_clone(&self.0) {
                tracing::warn!(dir = %self.0.display(), "work: removing a checkout failed: {e:#}");
            }
        }
    }
}

/// Point the Nucleus ref `name` at `sha` in the mirror.
pub async fn set_ref(mirror: &Path, name: &str, sha: &str) -> Result<()> {
    if !name.starts_with("refs/nucleus/") || name.contains("..") {
        bail!("{name:?} is not a Nucleus ref");
    }
    mirror_ok(mirror, &["update-ref", name, sha]).await?;
    Ok(())
}

/// Write the tree of the mirror commit `conflict_ref` (a join's conflicted
/// tree, ADR-049 §3.3) into the working files and index of a clone that
/// [`prepare_clone_at`] just made, before any agent starts in it: the
/// commit is fetched from the mirror and `read-tree -u --reset` writes its
/// tree. HEAD stays at the clone's base.
pub async fn write_tree_into_clone(mirror: &Path, wt: &Path, conflict_ref: &str) -> Result<()> {
    if !conflict_ref.starts_with("refs/nucleus/") || conflict_ref.contains("..") {
        bail!("{conflict_ref:?} is not a Nucleus ref");
    }
    git_ok(wt, &["fetch", "--quiet", "--no-tags", &mirror.to_string_lossy(), &format!("+{conflict_ref}:refs/nucleus/conflict")]).await?;
    git_ok(wt, &["read-tree", "-u", "--reset", "refs/nucleus/conflict^{tree}"]).await?;
    Ok(())
}

pub async fn prepare_clone(mirror: &Path, wt: &Path, base_ref: &str, item: i64, branch: Option<&str>) -> Result<(String, bool)> {
    if let Some(b) = branch {
        check_branch_name(b)?;
    }
    if std::fs::symlink_metadata(wt).is_ok() {
        remove_clone(wt)?;
    }
    let parent = wt.parent().context("the clone path has no parent")?;
    std::fs::create_dir_all(parent)?;
    let out = run(
        parent,
        &[],
        &["clone", "--quiet", "--no-hardlinks", "--template=", "--no-checkout", &mirror.to_string_lossy(), &wt.to_string_lossy()],
        &[],
    )
    .await?;
    if !out.ok {
        bail!("cloning the mirror into {} failed: {}", wt.display(), out.stderr);
    }
    git_ok(wt, &["checkout", "--quiet", "--detach", &format!("origin/{base_ref}")]).await?;
    let base_sha = mirror_ok(mirror, &["rev-parse", "--verify", &format!("refs/heads/{base_ref}^{{commit}}")]).await?.trim().to_string();
    let mut restored = false;
    if let Some(b) = branch {
        let saved = mirror_git(mirror, &[], &["rev-parse", "--verify", "--quiet", &format!("{}^{{commit}}", item_ref(item))], &[]).await?;
        if saved.ok {
            // The mirror by its path (the clone's origin), so the test-instance
            // guard sees which repository the fetch reads.
            git_ok(wt, &["fetch", "--quiet", "--no-tags", &mirror.to_string_lossy(), &format!("+{}:refs/heads/{b}", item_ref(item))]).await?;
            git_ok(wt, &["switch", "--quiet", b]).await?;
            restored = true;
        } else {
            git_ok(wt, &["switch", "--quiet", "-c", b]).await?;
        }
    }
    Ok((base_sha, restored))
}

/// A git branch name Nucleus may create: letters, digits, `/`, `-`, `_`,
/// `.`, no `..`, no leading `-`.
pub fn check_branch_name(b: &str) -> Result<()> {
    let ok = !b.is_empty()
        && !b.starts_with('-')
        && !b.contains("..")
        && !b.ends_with('/')
        && !b.ends_with(".lock")
        && b.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'));
    if !ok {
        bail!("{b:?} is not a branch name Nucleus uses");
    }
    Ok(())
}

/// A policy refusal of an import (a limit, a file type, a nested repository,
/// a submodule change): retrying cannot fix it; the pipeline blocks the
/// item with this reason.
#[derive(Debug)]
pub struct ImportRefused(pub String);

impl std::fmt::Display for ImportRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ImportRefused {}

macro_rules! refuse {
    ($($t:tt)*) => {
        return Err(anyhow::Error::new(ImportRefused(format!($($t)*))))
    };
}

/// Size limits checked before anything is read into git.
#[derive(Debug, Clone, Copy)]
pub struct ImportLimits {
    /// Most paths (tracked plus untracked, not ignored) in the clone.
    pub max_files: usize,
    /// Largest file, by its length (a sparse file counts by its length).
    pub max_file_bytes: u64,
    /// Sum of all file lengths (ignore files included).
    pub max_total_bytes: u64,
    /// Largest ignore file (`.gitignore`) read to decide what is ignored.
    pub max_ignore_bytes: u64,
    /// Most directory entries the walk reads, counted as they are read.
    pub max_entries: usize,
}

/// Import the agent's file tree into the mirror as one commit on
/// `base_sha`, with `spec`'s fixed identity and code-owned message. No git
/// command runs against the clone: git reads its files as a work tree of
/// the mirror (`--git-dir=<mirror> --work-tree=<clone>`) with a temporary
/// index. Paths named `.git` are never read (git refuses them), so the
/// clone's own repository, whatever it contains, is ignored; symlinks are
/// stored as symlinks (their target text), never followed. The clone's
/// `.gitignore` files decide which untracked files are left out, and its
/// `.gitattributes` can only name drivers, which resolve to nothing: the
/// only configuration is the mirror's template, checked here to define no
/// filter, diff or merge driver.
///
/// Before `git add` reads any file, every path git would consider is
/// checked with `lstat` (symlinks not followed): only regular files and
/// symlinks are accepted (a FIFO, socket or device is refused), and
/// `limits` caps the number of paths, each file's length and the total. A
/// new directory that is a repository is refused. After `git add`, the
/// staged submodule entries (gitlinks) must equal the base's exactly.
///
/// Objects are written into a temporary object directory (the mirror's
/// objects as an alternate) and moved into the mirror only when the commit
/// exists; a failed import leaves no loose object and no index behind.
/// Returns `None` when the tree equals the base (no change).
pub async fn import(
    mirror: &Path,
    remote: &Remote,
    wt: &Path,
    base_sha: &str,
    item: i64,
    spec: &CommitSpec,
    limits: &ImportLimits,
) -> Result<Option<String>> {
    import_to(mirror, remote, wt, base_sha, &item_ref(item), &item.to_string(), spec, limits).await
}

#[cfg(test)]
thread_local! {
    /// Imports started on this thread (tests count them).
    pub(crate) static IMPORTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`import`] into the mirror ref `target_ref` (one item of a run, ADR-049
/// P5); `tag` names the scratch folder. The same walk, limits, single
/// commit with one parent and code-owned identity.
#[allow(clippy::too_many_arguments)]
pub async fn import_to(
    mirror: &Path,
    remote: &Remote,
    wt: &Path,
    base_sha: &str,
    target_ref: &str,
    tag: &str,
    spec: &CommitSpec,
    limits: &ImportLimits,
) -> Result<Option<String>> {
    import_tracked(mirror, remote, wt, base_sha, None, target_ref, tag, spec, limits).await
}

/// [`import_to`] whose tracked paths come from `tracked` (a tree or commit
/// Nucleus made) instead of the parent `base_sha` (review P7-01): a resolve
/// item's import reads the recorded conflicted tree as its baseline, so a
/// file that one item added and that another item's ignore rule now
/// matches is still collected. The commit's only parent stays `base_sha`.
#[allow(clippy::too_many_arguments)]
pub async fn import_tracked(
    mirror: &Path,
    remote: &Remote,
    wt: &Path,
    base_sha: &str,
    tracked: Option<&str>,
    target_ref: &str,
    tag: &str,
    spec: &CommitSpec,
    limits: &ImportLimits,
) -> Result<Option<String>> {
    if !target_ref.starts_with("refs/nucleus/") || target_ref.contains("..") || target_ref.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("{target_ref:?} is not a Nucleus ref");
    }
    reset_mirror(mirror, remote).await?;
    #[cfg(test)]
    IMPORTS.with(|c| c.set(c.get() + 1));
    let root = super::snapshot::open_root(wt)?;
    let drivers = mirror_git(mirror, &[], &["config", "--get-regexp", r"^(filter|diff|merge)\.[^.]+\."], &[]).await?;
    if !drivers.stdout.trim().is_empty() {
        bail!("the mirror's configuration defines a filter, diff or merge driver");
    }
    let scratch = mirror.join(format!("{SCRATCH_PREFIX}{tag}-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(scratch.join("objects"))?;
    std::fs::create_dir_all(scratch.join("tree"))?;
    let result = import_in(mirror, &root, base_sha, tracked.unwrap_or(base_sha), target_ref, spec, limits, &scratch).await;
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

#[allow(clippy::too_many_arguments)]
async fn import_in(
    mirror: &Path,
    root: &std::os::fd::OwnedFd,
    base_sha: &str,
    tracked: &str,
    target_ref: &str,
    spec: &CommitSpec,
    limits: &ImportLimits,
    scratch: &Path,
) -> Result<Option<String>> {
    let index_s = scratch.join("index").to_string_lossy().into_owned();
    let objects_s = scratch.join("objects").to_string_lossy().into_owned();
    let snapshot = scratch.join("tree");
    let mirror_objects = mirror.join("objects").to_string_lossy().into_owned();
    let env = [
        ("GIT_INDEX_FILE", index_s.as_str()),
        ("GIT_OBJECT_DIRECTORY", objects_s.as_str()),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", mirror_objects.as_str()),
    ];
    let out = mirror_git(mirror, &[], &["read-tree", tracked], &env).await?;
    if !out.ok {
        bail!("git read-tree failed: {}", out.stderr);
    }
    // The tracked tree (the parent's, or the one the caller names), read
    // through the capped reader.
    let cap = limits.max_files.saturating_mul(1024).saturating_add(1 << 20);
    let Some(base_listing) =
        run_capped(mirror, &[format!("--git-dir={}", mirror.display())], &["ls-tree", "-r", "-z", tracked], &[], cap).await?
    else {
        refuse!("the base tree lists more than the import limits allow; nothing was imported");
    };
    // Letter case as the clone's file system treats it, probed in a private
    // directory on the same file system (the scratch directory).
    let ignore_case = super::snapshot::fs_ignores_case(scratch)?;
    let base = BaseTree::parse(&base_listing, ignore_case);

    // Walk the clone ourselves (no git command reads it): descriptor-
    // relative, no-follow, one directory level at a time. Ignore files go
    // into a private rules directory under their own limit; `git
    // check-ignore --no-index` decides, from those copies only, which
    // entries of the next level are ignored; ignored directories are not
    // entered (unless the base tracks something inside them).
    let rules = scratch.join("rules");
    std::fs::create_dir_all(&rules)?;
    let mut budget = super::snapshot::Budget { files: 0, bytes: 0 };
    let candidates = walk_clone(mirror, root, &rules, &base, limits, &mut budget, ignore_case).await?;

    // The private snapshot: every candidate copied with descriptor-
    // relative, no-follow operations and read limits (snapshot.rs).
    for (rel, gitlink) in &candidates {
        super::snapshot::copy_path(root, rel, &snapshot, limits, &mut budget, *gitlink)?;
    }

    // git add reads only the snapshot, with the same letter-case rule.
    let pre = vec![format!("--work-tree={}", snapshot.display()), "-c".into(), format!("core.ignoreCase={ignore_case}")];
    let out = mirror_git(mirror, &pre, &["add", "--all", "--", "."], &env).await?;
    if !out.ok {
        bail!("git add failed: {}", out.stderr);
    }
    keep_base_local_md(mirror, &base_listing, &env).await?;
    let tree = mirror_git(mirror, &pre, &["write-tree"], &env).await?;
    if !tree.ok {
        bail!("git write-tree failed: {}", tree.stderr);
    }
    let tree = tree.stdout.trim().to_string();
    // The rules of every imported tree, the same function the control plane
    // applies to a commit a node returns (`bundle::verify_and_install`):
    // submodules, `.gitmodules`, `CLAUDE.local.md`, path names, modes and
    // limits.
    let Some(listing) = run_capped(mirror, &[format!("--git-dir={}", mirror.display())], &["ls-tree", "-r", "-t", "-l", "-z", &tree], &env, tree_listing_cap(limits)).await?
    else {
        refuse!("the imported tree lists more than the import limits allow; nothing was imported");
    };
    check_tree_rules(&listing, &base_listing, limits)?;
    let base_tree = mirror_ok(mirror, &["rev-parse", &format!("{base_sha}^{{tree}}")]).await?;
    if tree == base_tree.trim() {
        return Ok(None);
    }
    let ident = [
        ("GIT_AUTHOR_NAME", spec.author_name.as_str()),
        ("GIT_AUTHOR_EMAIL", spec.author_email.as_str()),
        ("GIT_COMMITTER_NAME", spec.author_name.as_str()),
        ("GIT_COMMITTER_EMAIL", spec.author_email.as_str()),
        ("GIT_OBJECT_DIRECTORY", objects_s.as_str()),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", mirror_objects.as_str()),
    ];
    let commit = mirror_git(mirror, &[], &["commit-tree", &tree, "-p", base_sha, "-m", &spec.message], &ident).await?;
    if !commit.ok {
        bail!("creating the item's commit failed: {}", commit.stderr);
    }
    let sha = commit.stdout.trim().to_string();
    install_pack(mirror, &scratch.join("objects")).await?;
    mirror_ok(mirror, &["update-ref", target_ref, &sha]).await?;
    Ok(Some(sha))
}

/// Largest `ls-tree -r -t -l -z` output read for a tree within `limits`.
pub fn tree_listing_cap(limits: &ImportLimits) -> usize {
    limits.max_files.saturating_mul(2048).saturating_add(1 << 20)
}

/// The path-name rules of every imported path (`rel`: `/`-separated
/// bytes): no empty, `.` or `..` component, no `.git` component in any
/// letter case, and no letter-case variant of `.gitmodules`. Used by the
/// walk, the snapshot copy and [`check_tree_rules`].
pub fn check_path_name(rel: &[u8]) -> Result<()> {
    let parts: Vec<&[u8]> = rel.split(|b| *b == b'/').collect();
    if rel.is_empty() || parts.iter().any(|p| p.is_empty() || *p == b"." || *p == b".." || super::snapshot::is_dot_git(p)) {
        refuse!("{} is not a path Nucleus imports; nothing was imported", String::from_utf8_lossy(rel));
    }
    let leaf = parts[parts.len() - 1];
    if leaf.eq_ignore_ascii_case(b".gitmodules") && leaf != b".gitmodules" {
        refuse!("{} is a case variant of .gitmodules; nothing was imported", String::from_utf8_lossy(rel));
    }
    Ok(())
}

/// The rules of an imported tree, applied by the local import to the tree
/// it wrote and by the control plane to the tree of a commit a node
/// returned (`super::bundle`). `listing` is `ls-tree -r -t -l -z` of the
/// new tree, `base_listing` `ls-tree -r -z` of the base:
///
/// - every entry counts against `max_entries`, and every path passes
///   [`check_path_name`];
/// - modes: regular files (644, 755), symlinks, directories and submodule
///   entries only;
/// - files and symlinks (except `CLAUDE.local.md`, which keeps the base's)
///   count against `max_files`, each length against `max_file_bytes`, the
///   sum against `max_total_bytes`;
/// - the submodule entries equal the base's (none added, moved or
///   deleted);
/// - `.gitmodules` equals the base's when the base has submodules or
///   either tree has the file;
/// - every `CLAUDE.local.md` (any letter case) equals the base's.
pub fn check_tree_rules(listing: &[u8], base_listing: &[u8], limits: &ImportLimits) -> Result<()> {
    struct Rec<'a> {
        mode: &'a str,
        oid: &'a str,
        size: Option<u64>,
        path: &'a [u8],
    }
    fn parse(listing: &[u8], with_size: bool) -> Result<Vec<Rec<'_>>> {
        let mut out = Vec::new();
        for rec in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let Some(tab) = rec.iter().position(|b| *b == b'\t') else { bail!("unexpected ls-tree record") };
            let head = std::str::from_utf8(&rec[..tab]).context("unexpected ls-tree record")?;
            let mut f = head.split_whitespace();
            let (Some(mode), Some(_kind), Some(oid)) = (f.next(), f.next(), f.next()) else { bail!("unexpected ls-tree record") };
            let size = if with_size { f.next().and_then(|s| s.parse::<u64>().ok()) } else { None };
            out.push(Rec { mode, oid, size, path: &rec[tab + 1..] });
        }
        Ok(out)
    }
    let new = parse(listing, true)?;
    let base = parse(base_listing, false)?;
    let mut entries = super::snapshot::EntryBudget { seen: 0, max: limits.max_entries };
    let mut budget = super::snapshot::Budget { files: 0, bytes: 0 };
    for r in &new {
        entries.charge()?;
        check_path_name(r.path)?;
        match r.mode {
            "040000" | "160000" => {}
            "100644" | "100755" | "120000" => {
                if !is_local_md(r.path) {
                    budget.count_file(limits)?;
                    let Some(size) = r.size else { bail!("ls-tree gave no size for {}", String::from_utf8_lossy(r.path)) };
                    budget.add_known(size, r.path, limits)?;
                }
            }
            _ => refuse!("{} is not a regular file or a symlink (a FIFO, socket or device); nothing was imported", String::from_utf8_lossy(r.path)),
        }
    }
    let keyed = |v: &[Rec], f: &dyn Fn(&Rec) -> bool| -> Vec<(String, String)> {
        let mut x: Vec<_> = v.iter().filter(|r| f(r)).map(|r| (String::from_utf8_lossy(r.path).into_owned(), r.oid.to_string())).collect();
        x.sort();
        x
    };
    let links = |r: &Rec| r.mode == "160000";
    let (new_links, base_links) = (keyed(&new, &links), keyed(&base, &links));
    for link in &new_links {
        match base_links.iter().find(|(p, _)| *p == link.0) {
            None => refuse!("the change adds a submodule at {}; Nucleus does not publish submodule changes", link.0),
            Some((_, sha)) if *sha != link.1 => {
                refuse!("the change moves the submodule {} to another commit; Nucleus does not publish submodule changes", link.0)
            }
            Some(_) => {}
        }
    }
    if let Some((p, _)) = base_links.iter().find(|(p, _)| !new_links.iter().any(|(q, _)| q == p)) {
        refuse!("the change deletes the submodule {p}; Nucleus does not publish submodule changes");
    }
    // `.gitmodules` stays byte-identical to the base when the base has
    // submodules or either tree has the file (a changed URL is a submodule
    // change).
    let modules = |v: &[Rec]| v.iter().find(|r| r.path == b".gitmodules").map(|r| (r.mode.to_string(), r.oid.to_string()));
    let (base_mod, new_mod) = (modules(&base), modules(&new));
    if (!base_links.is_empty() || base_mod.is_some() || new_mod.is_some()) && base_mod != new_mod {
        refuse!("the change modifies .gitmodules; Nucleus does not publish submodule changes");
    }
    let local = |v: &[Rec]| -> Vec<(Vec<u8>, String, String)> {
        let mut x: Vec<_> = v.iter().filter(|r| is_local_md(r.path)).map(|r| (r.path.to_vec(), r.mode.to_string(), r.oid.to_string())).collect();
        x.sort();
        x
    };
    if local(&new) != local(&base) {
        refuse!("the change modifies a {LOCAL_MD}; it keeps the base version");
    }
    Ok(())
}

/// Every loose object id in an object directory.
fn loose_ids(objects: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for d in std::fs::read_dir(objects)? {
        let d = d?;
        let dn = d.file_name().to_string_lossy().into_owned();
        if dn.len() != 2 || !dn.chars().all(|c| c.is_ascii_hexdigit()) || !d.file_type()?.is_dir() {
            continue;
        }
        for f in std::fs::read_dir(d.path())? {
            let f = f?.file_name().to_string_lossy().into_owned();
            if f.chars().all(|c| c.is_ascii_hexdigit()) {
                out.push(format!("{dn}{f}"));
            }
        }
    }
    Ok(out)
}

/// Pack the new objects of a temporary object directory and install the
/// pack in the mirror: the `.pack` (and `.rev`) first, the `.idx` last, each
/// by rename. Git ignores a pack without its index, so a crash leaves no
/// half-visible objects.
pub(super) async fn install_pack(mirror: &Path, objects: &Path) -> Result<()> {
    let ids = loose_ids(objects)?;
    install_pack_of(mirror, objects, &ids).await.map(|_| ())
}

/// Pack the objects `ids` (read from the object directory `objects`, the
/// mirror's objects as an alternate) and install the pack in the mirror
/// as [`install_pack`] does. Returns the installed files (empty for no
/// ids), so a caller can remove them again.
pub(super) async fn install_pack_of(mirror: &Path, objects: &Path, ids: &[String]) -> Result<Vec<PathBuf>> {
    use tokio::io::AsyncWriteExt;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let out_dir = objects.join("nucleus-pack");
    std::fs::create_dir_all(&out_dir)?;
    let objects_s = objects.to_string_lossy().into_owned();
    let mirror_objects = mirror.join("objects").to_string_lossy().into_owned();
    let base = out_dir.join("pack").to_string_lossy().into_owned();
    let mut cmd = git_command(
        mirror,
        &[format!("--git-dir={}", mirror.display())],
        &["pack-objects", "-q", &base],
        &[("GIT_OBJECT_DIRECTORY", objects_s.as_str()), ("GIT_ALTERNATE_OBJECT_DIRECTORIES", mirror_objects.as_str())],
    )?;
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().context("running git pack-objects")?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    stdin.write_all(format!("{}\n", ids.join("\n")).as_bytes()).await?;
    drop(stdin);
    let out = tokio::time::timeout(Duration::from_secs(600), child.wait_with_output()).await.context("git pack-objects timed out")??;
    if !out.status.success() {
        bail!("git pack-objects failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let hash = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let dest = mirror.join("objects/pack");
    std::fs::create_dir_all(&dest)?;
    let mut installed = Vec::new();
    for ext in ["pack", "rev", "idx"] {
        let from = out_dir.join(format!("pack-{hash}.{ext}"));
        if from.exists() {
            let to = dest.join(format!("pack-{hash}.{ext}"));
            std::fs::rename(&from, &to).with_context(|| format!("installing pack-{hash}.{ext}"))?;
            installed.push(to);
        } else if ext != "rev" {
            bail!("git pack-objects wrote no .{ext}");
        }
    }
    Ok(installed)
}

/// The paths of the base tree: tracked files and links, their parent
/// directories, and submodule paths.
struct BaseTree {
    tracked: std::collections::HashSet<Vec<u8>>,
    dirs: std::collections::HashSet<Vec<u8>>,
    gitlinks: std::collections::HashSet<Vec<u8>>,
    /// Keys are ASCII-lowercased (a case-insensitive file system).
    ignore_case: bool,
}

impl BaseTree {
    /// The lookup key of a path.
    fn key(&self, path: &[u8]) -> Vec<u8> {
        if self.ignore_case {
            path.to_ascii_lowercase()
        } else {
            path.to_vec()
        }
    }

    /// From `ls-tree -r -z` output (records `mode type id\tpath`).
    fn parse(listing: &[u8], ignore_case: bool) -> BaseTree {
        let mut t = BaseTree { tracked: Default::default(), dirs: Default::default(), gitlinks: Default::default(), ignore_case };
        for rec in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let Some(tab) = rec.iter().position(|b| *b == b'\t') else { continue };
            let (head, path) = (&rec[..tab], t.key(&rec[tab + 1..]));
            if head.starts_with(b"160000 ") {
                t.gitlinks.insert(path.clone());
            }
            let mut end = path.len();
            while let Some(p) = path[..end].iter().rposition(|b| *b == b'/') {
                t.dirs.insert(path[..p].to_vec());
                end = p;
            }
            t.tracked.insert(path);
        }
        t
    }
}

/// The file name Claude Code reads as the operator's local instructions.
pub const LOCAL_MD: &str = "CLAUDE.local.md";

/// True when the last component of `rel` is `CLAUDE.local.md` in any
/// letter case (on a case-insensitive file system every variant is the
/// same file; on a case-sensitive one a variant is skipped too, which only
/// leaves out more).
pub fn is_local_md(rel: &[u8]) -> bool {
    let name = rel.rsplit(|b| *b == b'/').next().unwrap_or(rel);
    name.eq_ignore_ascii_case(LOCAL_MD.as_bytes())
}

/// Put every `CLAUDE.local.md` of the base tree back into the import's
/// index with its base mode and object, so the item's commit neither
/// changes nor deletes one (ADR-042 §3.4, footnote 7: the base version is
/// kept). A path that is not UTF-8 refuses the import.
async fn keep_base_local_md(mirror: &Path, base_listing: &[u8], env: &[(&str, &str)]) -> Result<()> {
    for rec in base_listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let Some(tab) = rec.iter().position(|b| *b == b'\t') else { continue };
        let (head, path) = (&rec[..tab], &rec[tab + 1..]);
        if !is_local_md(path) {
            continue;
        }
        let head = String::from_utf8_lossy(head);
        let mut parts = head.split(' ');
        let (Some(mode), Some(_kind), Some(sha)) = (parts.next(), parts.next(), parts.next()) else {
            bail!("unexpected ls-tree record for a CLAUDE.local.md");
        };
        let Ok(path) = std::str::from_utf8(path) else {
            refuse!("the base tracks a CLAUDE.local.md whose path is not UTF-8; nothing was imported");
        };
        let info = format!("{mode},{sha},{path}");
        let out = mirror_git(mirror, &[], &["update-index", "--add", "--cacheinfo", &info], env).await?;
        if !out.ok {
            bail!("keeping the base {path} failed: {}", out.stderr);
        }
    }
    Ok(())
}

fn join_rel(parent: &[u8], name: &[u8]) -> Vec<u8> {
    if parent.is_empty() {
        name.to_vec()
    } else {
        [parent, b"/", name].concat()
    }
}

/// Walk the clone and return the paths to import (with a flag for base
/// submodule directories). See [`import`].
async fn walk_clone(
    mirror: &Path,
    root: &std::os::fd::OwnedFd,
    rules: &Path,
    base: &BaseTree,
    limits: &ImportLimits,
    budget: &mut super::snapshot::Budget,
    ignore_case: bool,
) -> Result<Vec<(Vec<u8>, bool)>> {
    use super::snapshot::Kind;
    use std::os::unix::ffi::OsStrExt;
    let mut entries = super::snapshot::EntryBudget { seen: 0, max: limits.max_entries };
    let mut out: Vec<(Vec<u8>, bool)> = Vec::new();
    let is_name = |name: &[u8], want: &[u8]| if ignore_case { name.eq_ignore_ascii_case(want) } else { name == want };
    // (directory, whether only base-tracked paths are kept below it)
    let mut level: Vec<(Vec<u8>, bool)> = vec![(Vec::new(), false)];
    while !level.is_empty() {
        let mut children: Vec<(Vec<u8>, Kind, bool, bool)> = Vec::new(); // rel, kind, tracked_only parent, is repo dir
        for (dir, tracked_only) in &level {
            let fd = super::snapshot::open_rel_dir(root, dir)?;
            for (name, kind) in super::snapshot::read_entries(&fd, &mut entries)? {
                let rel = join_rel(dir, &name);
                // The name git reads as the directory's ignore file (any
                // case on a case-insensitive file system), copied under
                // its canonical name.
                if is_name(&name, b".gitignore") && kind == Kind::File && !tracked_only {
                    let canon = join_rel(dir, b".gitignore");
                    super::snapshot::copy_ignore_file(&fd, &rel, &rules.join(std::ffi::OsStr::from_bytes(&canon)), limits.max_ignore_bytes, limits, budget)?;
                }
                // The path-name rules of every imported tree (a case variant
                // of `.gitmodules` would be read as `.gitmodules` on a
                // case-insensitive checkout).
                check_path_name(&rel)?;
                let mut repo = false;
                if kind == Kind::Dir {
                    std::fs::create_dir_all(rules.join(std::ffi::OsStr::from_bytes(&rel)))?;
                    let sub = super::snapshot::open_rel_dir(root, &rel)?;
                    repo = super::snapshot::holds_repo(&sub);
                }
                children.push((rel, kind, *tracked_only, repo));
            }
        }
        let asked: Vec<&[u8]> = children.iter().filter(|c| !c.2).map(|c| c.0.as_slice()).collect();
        let ignored = check_ignore(mirror, rules, &asked, ignore_case, CHECK_IGNORE_TIMEOUT).await?;
        let mut next = Vec::new();
        for (rel, kind, tracked_only, repo) in children {
            let is_ignored = tracked_only || ignored.contains(&rel);
            let key = base.key(&rel);
            let tracked = base.tracked.contains(&key);
            match kind {
                Kind::Dir if base.gitlinks.contains(&key) => out.push((rel, true)),
                Kind::Dir => {
                    let holds_tracked = base.dirs.contains(&key);
                    if is_ignored && !holds_tracked {
                        continue;
                    }
                    if repo {
                        refuse!("the clone contains a nested repository at {}; Nucleus does not publish one", String::from_utf8_lossy(&rel));
                    }
                    next.push((rel, is_ignored));
                }
                Kind::File | Kind::Symlink => {
                    // A CLAUDE.local.md is never imported (ADR-042 §3.4):
                    // an engineer may write one into a checkout, excluded
                    // only through `.git/info/exclude`, which this walk does
                    // not read. A tracked one keeps its base version
                    // (restored after `git add`, see `keep_base_local_md`).
                    if is_local_md(&rel) {
                        continue;
                    }
                    if !is_ignored || tracked {
                        out.push((rel, false));
                    }
                }
                Kind::Special => {
                    if !is_ignored || tracked {
                        refuse!("{} is not a regular file or a symlink (a FIFO, socket or device); nothing was imported", String::from_utf8_lossy(&rel));
                    }
                }
            }
            if out.len() > limits.max_files {
                refuse!("the clone has more than {} files; nothing was imported", limits.max_files);
            }
        }
        level = next;
    }
    Ok(out)
}

/// How long one `git check-ignore` may take (write, read and wait).
pub const CHECK_IGNORE_TIMEOUT: Duration = Duration::from_secs(120);

/// The paths among `paths` that the ignore files in `rules` exclude
/// (`git check-ignore --no-index --stdin -z`, pinned git, trusted
/// configuration, no global excludes file). Directories exist in `rules` as
/// empty directories so that directory-only patterns apply. Input is
/// written and output read concurrently; the output is capped by the input
/// size.
pub async fn check_ignore(
    mirror: &Path,
    rules: &Path,
    paths: &[&[u8]],
    ignore_case: bool,
    timeout: Duration,
) -> Result<std::collections::HashSet<Vec<u8>>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if paths.is_empty() {
        return Ok(Default::default());
    }
    let input: Vec<u8> = paths.iter().flat_map(|p| p.iter().copied().chain(std::iter::once(0))).collect();
    let cap = input.len() + 4096;
    let mut cmd = git_command(
        mirror,
        &[
            format!("--git-dir={}", mirror.display()),
            format!("--work-tree={}", rules.display()),
            "-c".into(),
            format!("core.ignoreCase={ignore_case}"),
        ],
        &["check-ignore", "--no-index", "--stdin", "-z"],
        &[],
    )?;
    cmd.current_dir(rules).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().context("running git check-ignore")?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    let mut stdout = child.stdout.take().context("no stdout")?;
    let mut stderr = child.stderr.take().context("no stderr")?;
    let exchange = async {
        let writer = async {
            let r = stdin.write_all(&input).await;
            drop(stdin);
            r
        };
        let reader = async {
            let mut buf = Vec::new();
            let mut chunk = vec![0u8; 1 << 16];
            loop {
                let n = stdout.read(&mut chunk).await?;
                if n == 0 {
                    return Ok::<Option<Vec<u8>>, std::io::Error>(Some(buf));
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > cap {
                    return Ok(None);
                }
            }
        };
        let mut err = Vec::new();
        let (w, r, _) = tokio::join!(writer, reader, stderr.read_to_end(&mut err));
        let _ = w;
        let status = child.wait().await?;
        Ok::<_, anyhow::Error>((r?, status, err))
    };
    let (buf, status, err) = match tokio::time::timeout(timeout, exchange).await {
        Ok(r) => r?,
        Err(_) => {
            // The exchange (which borrowed the child) is dropped: kill and
            // reap the process.
            let _ = child.kill().await;
            return Err(anyhow::Error::new(ImportRefused(format!(
                "deciding which files are ignored took longer than {} s; nothing was imported",
                timeout.as_secs()
            ))));
        }
    };
    let Some(buf) = buf else {
        bail!("git check-ignore printed more than it was given");
    };
    // Exit 1: no path is ignored.
    match status.code() {
        Some(0) | Some(1) => {}
        _ => bail!("git check-ignore failed: {}", String::from_utf8_lossy(&err).trim()),
    }
    Ok(buf.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| p.to_vec()).collect())
}

#[cfg(test)]
fn walk_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let e = e?;
            let t = e.file_type()?;
            if t.is_dir() {
                stack.push(e.path());
            } else if t.is_file() {
                out.push(e.path());
            }
        }
    }
    Ok(out)
}

/// Run git and read at most `max_bytes` of its output; `None` when the
/// output is longer (the process is stopped). A failure is an error.
pub(super) async fn run_capped(cwd: &Path, pre: &[String], args: &[&str], env: &[(&str, &str)], max_bytes: usize) -> Result<Option<Vec<u8>>> {
    use tokio::io::AsyncReadExt;
    let mut cmd = git_command(cwd, pre, args, env)?;
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().context("running git")?;
    let mut stdout = child.stdout.take().context("no stdout")?;
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 1 << 16];
    let read = async {
        loop {
            let n = stdout.read(&mut chunk).await?;
            if n == 0 {
                return Ok::<bool, std::io::Error>(true);
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > max_bytes {
                return Ok(false);
            }
        }
    };
    let complete = tokio::time::timeout(Duration::from_secs(600), read).await.context("git did not finish within 600 s")??;
    if !complete {
        let _ = child.kill().await;
        return Ok(None);
    }
    let out = child.wait_with_output().await?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(Some(buf))
}

/// The author line and message of `sha` (what the push would publish
/// besides the diff).
/// The paths `git diff --numstat` reports as binary between `base` and
/// `sha` (review P9-08), and their blob at `sha` (`None` when deleted).
pub async fn binary_changes(mirror: &Path, base: &str, sha: &str) -> Result<Vec<(String, Option<Vec<u8>>)>> {
    let out = mirror_ok(mirror, &["diff", "--numstat", "-z", "--no-renames", "--no-ext-diff", "--no-textconv", base, sha]).await?;
    let mut v = Vec::new();
    for rec in out.split('\0').filter(|r| !r.is_empty()) {
        let mut f = rec.splitn(3, '\t');
        let (Some(a), Some(b), Some(path)) = (f.next(), f.next(), f.next()) else { continue };
        if a == "-" && b == "-" {
            let (code, blob, _) = mirror_git_raw(mirror, &[], &["cat-file", "blob", &format!("{sha}:{path}")], None).await?;
            v.push((path.to_string(), (code == Some(0)).then_some(blob)));
        }
    }
    Ok(v)
}

/// UTF-16 text (a byte-order mark, or NUL bytes in most odd or even
/// positions) decoded; `None` for other content.
pub fn decode_utf16(b: &[u8]) -> Option<String> {
    if b.len() < 4 {
        return None;
    }
    let (le, start) = match (b[0], b[1]) {
        (0xFF, 0xFE) => (true, 2),
        (0xFE, 0xFF) => (false, 2),
        _ => {
            let odd = b.iter().skip(1).step_by(2).filter(|x| **x == 0).count();
            let even = b.iter().step_by(2).filter(|x| **x == 0).count();
            let half = b.len() / 2;
            if odd * 10 >= half * 8 {
                (true, 0)
            } else if even * 10 >= half * 8 {
                (false, 0)
            } else {
                return None;
            }
        }
    };
    let units: Vec<u16> = b[start..].as_chunks::<2>().0.iter().map(|c| if le { u16::from_le_bytes(*c) } else { u16::from_be_bytes(*c) }).collect();
    Some(String::from_utf16_lossy(&units))
}

/// A mirror's maintenance (review P9-07): automatic maintenance is off for
/// every work git command, so Nucleus runs `git gc --quiet
/// --prune=2.weeks.ago` itself, at most once a day per mirror, when no run
/// of its repository is active. The time is kept in the mirror's
/// `nucleus-maintenance` file.
pub async fn maintain_mirror(mirror: &Path) -> Result<bool> {
    let stamp = mirror.join("nucleus-maintenance");
    let due = std::fs::metadata(&stamp).and_then(|m| m.modified()).map(|t| t.elapsed().map(|e| e.as_secs() > 86_400).unwrap_or(true)).unwrap_or(true);
    if !due || !mirror.join("objects").is_dir() {
        return Ok(false);
    }
    let out = mirror_git(mirror, &[], &["gc", "--quiet", "--prune=2.weeks.ago"], &[]).await?;
    if !out.ok {
        bail!("git gc on the mirror failed: {}", out.stderr);
    }
    std::fs::write(&stamp, crate::timestamp::now())?;
    Ok(true)
}

/// The commits of `base..sha`, oldest first.
pub async fn rev_list(mirror: &Path, base: &str, sha: &str) -> Result<Vec<String>> {
    let out = mirror_ok(mirror, &["rev-list", "--reverse", &format!("{base}..{sha}")]).await?;
    Ok(out.split_whitespace().map(str::to_string).collect())
}

pub async fn commit_header(mirror: &Path, sha: &str) -> Result<String> {
    mirror_ok(mirror, &["log", "-1", "--format=%an <%ae>%n%cn <%ce>%n%B", sha]).await
}

/// What [`delete_ref`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefOutcome {
    /// The ref does not exist.
    Absent,
    /// The ref pointed to the expected commit and was deleted.
    Deleted,
    /// The ref exists and was kept: no expected commit was recorded for it,
    /// or it points elsewhere (review P7-08).
    Kept,
}

/// Delete the mirror ref `name` only while it points to `expected`, the
/// commit this run recorded for it (`update-ref -d <ref> <old>`). With no
/// recorded commit the ref is never deleted by its name alone.
pub async fn delete_ref(mirror: &Path, name: &str, expected: Option<&str>) -> Result<RefOutcome> {
    let exists = mirror_git(mirror, &[], &["rev-parse", "-q", "--verify", name], &[]).await?;
    if !exists.ok {
        return Ok(RefOutcome::Absent);
    }
    let Some(e) = expected else { return Ok(RefOutcome::Kept) };
    let out = mirror_git(mirror, &[], &["update-ref", "-d", name, e], &[]).await?;
    Ok(if out.ok { RefOutcome::Deleted } else { RefOutcome::Kept })
}

/// The refs under `prefix` (`for-each-ref`), to find what a run left.
pub async fn refs_under(mirror: &Path, prefix: &str) -> Result<Vec<String>> {
    let out = mirror_ok(mirror, &["for-each-ref", "--format=%(refname)", prefix]).await?;
    Ok(out.lines().map(str::to_string).collect())
}

pub async fn changed_files(mirror: &Path, base_sha: &str, sha: &str) -> Result<Vec<String>> {
    let out = mirror_ok(mirror, &["diff", "--name-only", "-z", "--no-renames", "--no-ext-diff", "--no-textconv", base_sha, sha]).await?;
    Ok(out.split('\0').filter(|p| !p.is_empty()).map(str::to_string).collect())
}

/// Every line the commit `sha` adds relative to its parent `base_sha`, with
/// every file name it touches (what a push would publish; symlink targets
/// appear as added lines). The diff is read through a bounded reader:
/// `None` when it is longer than `max_bytes` (the caller blocks the item;
/// a diff is never cut and passed on).
pub async fn added_text(mirror: &Path, base_sha: &str, sha: &str, max_bytes: usize) -> Result<Option<String>> {
    let Some(raw) = run_capped(
        mirror,
        &[format!("--git-dir={}", mirror.display())],
        &["diff", "-U0", "--no-color", "--no-renames", "--no-ext-diff", "--no-textconv", "--text", base_sha, sha],
        &[],
        max_bytes,
    )
    .await?
    else {
        return Ok(None);
    };
    let diff = String::from_utf8_lossy(&raw);
    let mut out = diff_additions(&diff);
    // The whole bounded diff goes to the guard as well (removed lines
    // included), so a parsing mistake cannot hide an added line.
    out.push_str("\n--- full diff ---\n");
    out.push_str(&diff);
    Ok(Some(out))
}

/// The whole diff of `sha` against `base_sha` (three lines of context, as
/// a reviewer reads it), at most `max_bytes`; `None` when longer.
pub async fn diff_text(mirror: &Path, base_sha: &str, sha: &str, max_bytes: usize) -> Result<Option<String>> {
    let Some(raw) = run_capped(
        mirror,
        &[format!("--git-dir={}", mirror.display())],
        &["diff", "--no-color", "--no-renames", "--no-ext-diff", "--no-textconv", "--text", base_sha, sha],
        &[],
        max_bytes,
    )
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(String::from_utf8_lossy(&raw).into_owned()))
}

/// The tree id of commit `sha`.
pub async fn tree_of(mirror: &Path, sha: &str) -> Result<String> {
    Ok(mirror_ok(mirror, &["rev-parse", &format!("{sha}^{{tree}}")]).await?.trim().to_string())
}

/// The file names and added lines of a `git diff -U0` text. `---` / `+++`
/// are file headers only outside a hunk (after `diff --git`, before the
/// first `@@`); inside a hunk every line starting with `+` is an added line,
/// including one whose content starts with `++`.
pub fn diff_additions(diff: &str) -> String {
    let mut out = String::new();
    let mut in_hunk = false;
    for l in diff.lines() {
        if l.starts_with("diff --git ") {
            in_hunk = false;
            continue;
        }
        if !in_hunk {
            if let Some(path) = l.strip_prefix("--- a/").or_else(|| l.strip_prefix("+++ b/")) {
                out.push_str("file: ");
                out.push_str(path);
                out.push('\n');
            } else if l.starts_with("@@") {
                in_hunk = true;
            }
            continue;
        }
        if l.starts_with("@@") {
            continue;
        }
        if let Some(added) = l.strip_prefix('+') {
            out.push_str(added);
            out.push('\n');
        }
    }
    out
}

/// The branch a run publishes to (ADR-049 P10, modes `branch` and
/// `draft_pr`).
pub fn run_branch(run: i64) -> String {
    format!("nucleus/run-{run}")
}

/// Refuse to push a run anywhere but its own branch `nucleus/run-<r>`, and
/// never to the remote's default branch or a protected name.
pub fn check_run_push_target(branch: &str, run: i64, default_branch: &str) -> Result<()> {
    check_branch_name(branch)?;
    if branch != run_branch(run) {
        bail!("refusing to push to {branch:?}: a run publishes only to {}", run_branch(run));
    }
    let leaf = branch.rsplit('/').next().unwrap_or(branch);
    if branch.eq_ignore_ascii_case(default_branch)
        || PROTECTED_BRANCHES.iter().any(|p| branch.eq_ignore_ascii_case(p) || leaf.eq_ignore_ascii_case(p))
    {
        bail!("refusing to push to the protected branch {branch:?}");
    }
    Ok(())
}

/// Push exactly `sha` to `refs/heads/<branch>` at the configured URL, no
/// other ref, no hook, leased on `lease` (`""`: the branch must not exist).
/// The caller has checked the target; the mirror is reset first.
pub async fn push_leased(mirror: &Path, remote: &Remote, sha: &str, branch: &str, lease: &str) -> Result<()> {
    reset_mirror(mirror, remote).await?;
    check_branch_name(branch)?;
    for id in std::iter::once(sha).chain((!lease.is_empty()).then_some(lease)) {
        if !id.chars().all(|c| c.is_ascii_hexdigit()) || id.len() < 40 {
            bail!("{id:?} is not a commit id");
        }
    }
    let out = mirror_git_remote(
        mirror,
        remote,
        &[
            "push",
            "--quiet",
            "--no-verify",
            "--no-follow-tags",
            &format!("--force-with-lease=refs/heads/{branch}:{lease}"),
            &remote.url,
            &format!("{sha}:refs/heads/{branch}"),
        ],
        Some(&format!("git-push {branch}")),
    )
    .await?;
    if !out.ok {
        bail!("pushing {branch} failed: {}", out.stderr);
    }
    Ok(())
}

/// A push whose result at the remote is not exactly the intended one
/// (review P10-08): another ref changed, or the target does not hold the
/// pushed commit. Lists the refs; the caller blocks the run and retries
/// nothing.
#[derive(Debug)]
pub struct PushUnverified(pub String);

impl std::fmt::Display for PushUnverified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "push-unverified: {}", self.0)
    }
}
impl std::error::Error for PushUnverified {}

/// The bytes of `path` in commit `sha` in the mirror; `None` when the path
/// is not a file there.
pub async fn file_at(mirror: &Path, sha: &str, path: &str) -> Result<Option<Vec<u8>>> {
    let (code, listing, err) = mirror_git_raw(mirror, &[], &["ls-tree", "-z", sha, "--", path], None).await?;
    if code != Some(0) {
        bail!("git ls-tree failed: {err}");
    }
    if listing.is_empty() {
        return Ok(None);
    }
    let (code, blob, err) = mirror_git_raw(mirror, &[], &["cat-file", "blob", &format!("{sha}:{path}")], None).await?;
    if code != Some(0) {
        bail!("git cat-file failed: {err}");
    }
    Ok(Some(blob))
}

/// Whether `ancestor` is `descendant` or one of its ancestors, in the
/// mirror (`merge-base --is-ancestor`).
pub async fn is_ancestor(mirror: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let o = mirror_git(mirror, &[], &["merge-base", "--is-ancestor", ancestor, descendant], &[]).await?;
    match o.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("git merge-base --is-ancestor failed: {}", o.stderr),
    }
}

/// The branches the remote advertises (`git ls-remote <url> refs/heads/*`):
/// name to commit.
pub async fn remote_heads(mirror: &Path, remote: &Remote) -> Result<std::collections::BTreeMap<String, String>> {
    reset_mirror(mirror, remote).await?;
    let out = mirror_git_remote(mirror, remote, &["ls-remote", &remote.url, "refs/heads/*"], None).await?;
    if !out.ok {
        bail!("reading the remote's branches failed: {}", out.stderr);
    }
    Ok(out.stdout.lines().filter_map(|l| l.split_once('\t')).map(|(sha, r)| (r.to_string(), sha.to_string())).collect())
}

/// [`push_leased`] with the checks of review P10-08. A local remote (a test
/// instance's scratch repository) is read through git before the push: no
/// symbolic ref at the target name ([`super::tools::check_target_not_symbolic`]).
/// For every remote the advertised branches are read immediately before and
/// immediately after the push: when a branch other than the target changed,
/// or the target does not hold `sha`, the result is [`PushUnverified`]
/// listing the refs. A client cannot see a dangling symbolic ref or a
/// server-side hook of a network remote; these reads only show the
/// advertised result.
pub async fn push_checked(mirror: &Path, remote: &Remote, sha: &str, branch: &str, lease: &str) -> Result<()> {
    if remote.url.starts_with('/') {
        let git = super::tools::git_pin()?;
        super::tools::check_target_not_symbolic(git, Path::new(&remote.url), branch).map_err(|why| anyhow::Error::new(PushUnverified(why)))?;
    }
    let before = remote_heads(mirror, remote).await?;
    push_leased(mirror, remote, sha, branch, lease).await?;
    let after = remote_heads(mirror, remote).await?;
    let target = format!("refs/heads/{branch}");
    let mut changed: Vec<String> = before
        .keys()
        .chain(after.keys())
        .filter(|r| **r != target && before.get(*r) != after.get(*r))
        .cloned()
        .collect();
    changed.sort();
    changed.dedup();
    if after.get(&target).map(String::as_str) != Some(sha) {
        changed.insert(0, format!("{target} does not hold the pushed commit"));
    }
    if !changed.is_empty() {
        return Err(anyhow::Error::new(PushUnverified(format!("the remote changed beyond the intended ref: {}", changed.join(", ")))));
    }
    Ok(())
}

/// The branch an engineer's CLAUDE.md draft pull request lives on
/// (ADR-042 §3.4).
pub fn engineer_branch(profile: &str) -> String {
    format!("nucleus/engineer-{profile}")
}

/// Refuse to push an engineer's change anywhere but its own branch
/// ([`engineer_branch`]), and never to the default branch or a protected
/// name.
pub fn check_engineer_push_target(branch: &str, profile: &str, default_branch: &str) -> Result<()> {
    check_branch_name(branch)?;
    if branch != engineer_branch(profile) {
        bail!("refusing to push to {branch:?}: an engineer's change goes only to {}", engineer_branch(profile));
    }
    let leaf = branch.rsplit('/').next().unwrap_or(branch);
    if branch.eq_ignore_ascii_case(default_branch)
        || PROTECTED_BRANCHES.iter().any(|p| branch.eq_ignore_ascii_case(p) || leaf.eq_ignore_ascii_case(p))
    {
        bail!("refusing to push to the protected branch {branch:?}");
    }
    Ok(())
}

/// The text of `path` at commit `rev` in the mirror, at most `max` bytes;
/// `None` when the path does not exist there or is not a regular file.
pub async fn show_file(mirror: &Path, rev: &str, path: &str, max: usize) -> Result<Option<String>> {
    let spec = format!("{rev}:{path}");
    let kind = mirror_git(mirror, &[], &["cat-file", "-t", &spec], &[]).await?;
    if !kind.ok || kind.stdout.trim() != "blob" {
        return Ok(None);
    }
    let mode = mirror_ok(mirror, &["ls-tree", rev, "--", path]).await?;
    if !mode.starts_with("100644") && !mode.starts_with("100755") {
        bail!("{path} at {rev} is not a regular file");
    }
    let Some(raw) = run_capped(mirror, &[format!("--git-dir={}", mirror.display())], &["cat-file", "blob", &spec], &[], max).await? else {
        bail!("{path} at {rev} has more than {max} bytes");
    };
    Ok(Some(String::from_utf8(raw).with_context(|| format!("{path} at {rev} is not UTF-8"))?))
}

/// The commit `refs/heads/<branch>` of the mirror holds.
pub async fn branch_sha(mirror: &Path, branch: &str) -> Result<String> {
    check_branch_name(branch)?;
    Ok(mirror_ok(mirror, &["rev-parse", "--verify", &format!("refs/heads/{branch}^{{commit}}")]).await?.trim().to_string())
}

/// The file paths directly under `dir` at commit `rev`.
pub async fn list_dir(mirror: &Path, rev: &str, dir: &str) -> Result<Vec<String>> {
    let out = mirror_git(mirror, &[], &["ls-tree", "--name-only", "-z", rev, "--", &format!("{dir}/")], &[]).await?;
    if !out.ok {
        return Ok(vec![]);
    }
    Ok(out.stdout.split('\0').filter(|p| !p.is_empty()).map(str::to_string).collect())
}

/// One commit on `base_sha` that writes each `(path, Some(text))` and
/// removes each `(path, None)`, built in a private index in a scratch
/// directory of the mirror, with the configured identity and `spec`'s
/// message. `None` when the result equals the base's tree. Nothing reads a
/// working tree: the texts come from the caller.
/// The mode `commit_files` gives `path`, decided by code from the path
/// alone (review N3): a Nucleus hook script (`.claude/hooks/nucleus-*.sh`)
/// is executable, so Claude Code can run it; every other file is not.
pub fn file_mode(path: &str) -> &'static str {
    let hook = path
        .strip_prefix(".claude/hooks/nucleus-")
        .is_some_and(|leaf| leaf.ends_with(".sh") && !leaf.contains('/'));
    if hook { "100755" } else { "100644" }
}

pub async fn commit_files(mirror: &Path, base_sha: &str, files: &[(String, Option<String>)], spec: &CommitSpec) -> Result<Option<String>> {
    if !base_sha.chars().all(|c| c.is_ascii_hexdigit()) || base_sha.len() < 40 {
        bail!("{base_sha:?} is not a commit id");
    }
    for (p, _) in files {
        let bad = p.is_empty()
            || p.starts_with('/')
            || p.split('/').any(|c| c.is_empty() || c == "." || c == ".." || c.eq_ignore_ascii_case(".git"))
            || p.chars().any(|c| c.is_control());
        if bad {
            bail!("{p:?} is not a path Nucleus writes");
        }
    }
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let scratch = Scratch(mirror.join(format!("{SCRATCH_PREFIX}engineer-{}", uuid::Uuid::new_v4().simple())));
    std::fs::create_dir(&scratch.0)?;
    let index = scratch.0.join("index");
    let index_s = index.to_string_lossy().into_owned();
    let env = [("GIT_INDEX_FILE", index_s.as_str())];
    let out = mirror_git(mirror, &[], &["read-tree", base_sha], &env).await?;
    if !out.ok {
        bail!("git read-tree failed: {}", out.stderr);
    }
    for (i, (path, text)) in files.iter().enumerate() {
        match text {
            Some(t) => {
                let f = scratch.0.join(format!("blob-{i}"));
                std::fs::write(&f, t)?;
                let blob = mirror_git(mirror, &[], &["hash-object", "-w", "--no-filters", "--", &f.to_string_lossy()], &[]).await?;
                if !blob.ok {
                    bail!("git hash-object failed: {}", blob.stderr);
                }
                let info = format!("{},{},{path}", file_mode(path), blob.stdout.trim());
                let up = mirror_git(mirror, &[], &["update-index", "--add", "--cacheinfo", &info], &env).await?;
                if !up.ok {
                    bail!("git update-index failed: {}", up.stderr);
                }
            }
            None => {
                // `--force-remove` needs a working tree; a zero mode through
                // `--index-info` removes the entry from the private index.
                use tokio::io::AsyncWriteExt;
                let mut cmd = git_command(mirror, &[format!("--git-dir={}", mirror.display())], &["update-index", "--index-info"], &env)?;
                cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
                let mut child = cmd.spawn().context("running git update-index")?;
                let mut stdin = child.stdin.take().context("no stdin")?;
                stdin.write_all(format!("0 0000000000000000000000000000000000000000\t{path}\n").as_bytes()).await?;
                drop(stdin);
                let out = tokio::time::timeout(Duration::from_secs(600), child.wait_with_output()).await.context("git update-index timed out")??;
                if !out.status.success() {
                    bail!("git update-index failed: {}", String::from_utf8_lossy(&out.stderr).trim());
                }
            }
        }
    }
    let tree = mirror_git(mirror, &[], &["write-tree"], &env).await?;
    if !tree.ok {
        bail!("git write-tree failed: {}", tree.stderr);
    }
    let tree = tree.stdout.trim().to_string();
    let base_tree = mirror_ok(mirror, &["rev-parse", &format!("{base_sha}^{{tree}}")]).await?;
    if tree == base_tree.trim() {
        return Ok(None);
    }
    let ident = [
        ("GIT_AUTHOR_NAME", spec.author_name.as_str()),
        ("GIT_AUTHOR_EMAIL", spec.author_email.as_str()),
        ("GIT_COMMITTER_NAME", spec.author_name.as_str()),
        ("GIT_COMMITTER_EMAIL", spec.author_email.as_str()),
    ];
    let commit = mirror_git(mirror, &[], &["commit-tree", &tree, "-p", base_sha, "-m", &spec.message], &ident).await?;
    if !commit.ok {
        bail!("creating the engineer's commit failed: {}", commit.stderr);
    }
    Ok(Some(commit.stdout.trim().to_string()))
}

/// Push exactly `sha` to the engineer's own branch at the configured URL,
/// leased like [`push`]: `last_pushed` `None` only creates the branch.
pub async fn push_engineer(
    mirror: &Path,
    remote: &Remote,
    sha: &str,
    profile: &str,
    remote_default: &str,
    last_pushed: Option<&str>,
) -> Result<()> {
    reset_mirror(mirror, remote).await?;
    let branch = engineer_branch(profile);
    check_engineer_push_target(&branch, profile, remote_default)?;
    for id in std::iter::once(sha).chain(last_pushed) {
        if !id.chars().all(|c| c.is_ascii_hexdigit()) || id.len() < 40 {
            bail!("{id:?} is not a commit id");
        }
    }
    let out = mirror_git_remote(
        mirror,
        remote,
        &[
            "push",
            "--quiet",
            "--no-verify",
            "--no-follow-tags",
            &format!("--force-with-lease=refs/heads/{branch}:{}", last_pushed.unwrap_or("")),
            &remote.url,
            &format!("{sha}:refs/heads/{branch}"),
        ],
        Some(&format!("git-push {branch}")),
    )
    .await?;
    if !out.ok {
        bail!("pushing {branch} failed: {}", out.stderr);
    }
    Ok(())
}

/// Package S3: whether a push of `branch` to `remote` would get its permit
/// now (taken and released; a long answer is asked for when needed).
pub fn push_permit(remote: &Remote, branch: &str) -> Result<()> {
    remote.net_permit(Some(&format!("git-push {branch}"))).map(|_| ())
}

/// Remove the item's clone (the collected commit stays in the mirror and on
/// the remote).
pub fn remove_clone(wt: &Path) -> Result<()> {
    match std::fs::symlink_metadata(wt) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(wt).with_context(|| format!("removing {}", wt.display())),
        Ok(_) => std::fs::remove_file(wt).with_context(|| format!("removing {}", wt.display())),
        Err(_) => Ok(()),
    }
}

/// Result of a command Nucleus runs in a clone: the repository's tests or
/// its build check.
#[derive(Debug)]
pub struct CommandRun {
    /// `passed`, `failed`, `timeout`, `not_run`.
    pub status: &'static str,
    /// The end of the combined output.
    pub output: String,
    /// The command ran sandboxed in the sense a merge by code requires: it
    /// ran inside the operating-system sandbox (`inside_sandbox`) and that
    /// sandbox counts as proof ([`crate::sandbox::command::Mechanism::counts_for_merge`]:
    /// not on macOS, not on Linux with the network on). Set only by the code
    /// path that started the sandbox and saw it apply (review P9-01).
    pub sandboxed: bool,
    /// The command ran inside the operating-system sandbox, which the probe
    /// saw apply.
    pub inside_sandbox: bool,
}

/// Most bytes of test output kept in memory: the tail (stdout and stderr
/// interleaved as they arrive). Older output is dropped while reading.
pub const TEST_OUTPUT_TAIL_BYTES: usize = 256 * 1024;

/// Keep the last `cap` bytes appended to it.
struct Tail {
    buf: std::collections::VecDeque<u8>,
    cap: usize,
}

impl Tail {
    fn push(&mut self, data: &[u8]) {
        let data = if data.len() > self.cap { &data[data.len() - self.cap..] } else { data };
        let over = (self.buf.len() + data.len()).saturating_sub(self.cap);
        self.buf.drain(..over);
        self.buf.extend(data);
    }
}

/// The environment variables a command in a clone keeps from Nucleus's own
/// (ADR-049 P6): what a build tool needs to find itself and a home folder.
/// Everything else (tokens, session variables, Nucleus's own settings) is
/// left out.
pub const COMMAND_ENV: &[&str] = &["PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE", "TZ"];

/// Most characters of a command's output kept in its result (the end).
pub const COMMAND_OUTPUT_CHARS: usize = 4_000;

/// The variable every process of a repository command carries: a random
/// marker set for that command and kept in its record (review P11-01,
/// [`crate::sandbox::command::CommandRecord`]).
pub const COMMAND_MARKER: &str = "NUCLEUS_WORK_COMMAND";


/// A variable listed in `env_pass` holds a credential (review P7-07): the
/// command was not started. Names the variable, never its value.
#[derive(Debug)]
pub struct EnvRefused(pub String);

impl std::fmt::Display for EnvRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "env-pass-credential: the value of {} (listed in env_pass) holds a credential; the command was not started", self.0)
    }
}
impl std::error::Error for EnvRefused {}

/// Whether an environment value is a credential: a URL with user
/// information (`scheme://user[:password]@host`), a credential shape of the
/// secret filter, or the value of a variable of this process whose name the
/// credential rule matches.
pub fn credential_value(v: &str) -> bool {
    if let Some((_, rest)) = v.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            return true;
        }
    }
    if !crate::secret_filter::credential_spans(v).is_empty() {
        return true;
    }
    std::env::vars_os().any(|(k, val)| {
        let k = k.to_string_lossy();
        crate::secret_filter::is_credential_key(&k) && val.len() >= 8 && val.to_string_lossy() == v
    })
}

/// Run a repository's configured command in a clone (`sh -c`): its tests,
/// or its build check (ADR-049 P6). The command comes from the operator's
/// configuration (`[[work.repos]]`), never from an agent, a plan or an
/// issue. It runs with a minimal environment ([`COMMAND_ENV`] and the
/// repository's `env_pass` names, values from this process), in its own
/// process group, with a time limit; stdout and stderr are drained at once
/// into a buffer that keeps the last [`TEST_OUTPUT_TAIL_BYTES`], and the
/// result keeps the last [`COMMAND_OUTPUT_CHARS`] characters; on timeout
/// the whole group is killed and the shell reaped. No command: `not_run`.
pub async fn run_command(
    wt: &Path,
    command: Option<&str>,
    timeout: Duration,
    env_pass: &[String],
    policy: &crate::sandbox::command::CommandPolicy,
) -> Result<CommandRun> {
    use tokio::io::AsyncReadExt;
    let Some(command) = command.filter(|c| !c.trim().is_empty()) else {
        return Ok(CommandRun { status: "not_run", output: String::new(), sandboxed: false, inside_sandbox: false });
    };
    // The sandbox (package "sandboxed commands"): the command runs inside it
    // only after the probe saw it apply; else, only where the repository
    // allows unsandboxed commands.
    use crate::sandbox::command as sbx;
    let wt_c = wt.canonicalize().with_context(|| format!("the checkout {}", wt.display()))?;
    let mut private: Option<sbx::Private> = None;
    let (program, args, sandboxed, inside_sandbox) = match sbx::mechanism() {
        Some(m) => {
            let p = sbx::Private::new(&wt_c)?;
            match sbx::probe(&m, &wt_c, &p.0, policy).await {
                Ok(()) => {
                    #[cfg(test)]
                    let extra: Vec<PathBuf> = sbx::EXTRA_WRITE.with(|e| e.borrow().clone());
                    #[cfg(not(test))]
                    let extra: Vec<PathBuf> = Vec::new();
                    let (_, args) = sbx::wrapped(&m, &wt_c, &p.0, policy, &extra, command);
                    // The pinned tool's hash, right before the start.
                    let prog = m.program()?;
                    private = Some(p);
                    (prog, args, m.counts_for_merge(policy), true)
                }
                Err(e) if policy.allow_unsandboxed => {
                    tracing::warn!("work: the command sandbox did not apply ({e:#}); running unsandboxed as the repository allows");
                    (PathBuf::from("/bin/sh"), vec!["-c".to_string(), command.to_string()], false, false)
                }
                Err(e) => return Err(anyhow::Error::new(sbx::SandboxRefused(format!("{e:#}")))),
            }
        }
        None if policy.allow_unsandboxed => (PathBuf::from("/bin/sh"), vec!["-c".to_string(), command.to_string()], false, false),
        None => return Err(anyhow::Error::new(sbx::SandboxRefused("no sandbox tool on this machine".into()))),
    };
    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&args)
        .current_dir(wt)
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    // The repository's `env_pass` names (review P6-01), checked again here:
    // a name the settings check refuses is never passed. The value of each
    // passed name is checked too (review P7-07): a URL with user
    // information, a credential shape, or the value of a credential-named
    // variable of this process stops the command before it starts.
    let extra: Vec<&str> = env_pass.iter().map(String::as_str).filter(|n| crate::config::env_pass_refusal(n).is_none()).collect();
    for name in &extra {
        if let Some(v) = std::env::var_os(name) {
            if credential_value(&v.to_string_lossy()) {
                return Err(anyhow::Error::new(EnvRefused((*name).to_string())));
            }
        }
    }
    for (k, v) in std::env::vars_os() {
        if COMMAND_ENV.iter().chain(extra.iter()).any(|keep| k == *keep) {
            cmd.env(k, v);
        }
    }
    // A random marker every process the command starts inherits: the
    // run-level clean-up finds leftovers by it (review P11-01).
    let token = sbx::new_token();
    cmd.env(COMMAND_MARKER, &token);
    // Inside the sandbox the temporary and cache folders are the private
    // folder's.
    if let Some(p) = &private {
        cmd.env("TMPDIR", p.0.join("tmp")).env("XDG_CACHE_HOME", p.0.join("cache"));
    }
    let mut child = cmd.spawn().context("running the command")?;
    let pgid = child.id().map(|p| p as i32);
    // The command's record, next to its checkout: the run's clean-up ends
    // only what it names (review P11-01). Without it nothing could find
    // the command's leftovers later, so the command does not go on.
    let record = pgid.map(|g| sbx::CommandRecord { token: token.clone(), ..sbx::CommandRecord::new(g) });
    if let Some(r) = &record {
        if let Err(e) = r.write(&wt_c) {
            sbx::end_group(r.pgid, r.leader_start);
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(anyhow::anyhow!("writing the command record {}: {e}", sbx::CommandRecord::path(&wt_c).display()));
        }
    }
    let tail = std::sync::Arc::new(std::sync::Mutex::new(Tail { buf: Default::default(), cap: TEST_OUTPUT_TAIL_BYTES }));
    let mut readers = Vec::new();
    let out: Box<dyn tokio::io::AsyncRead + Unpin + Send> = Box::new(child.stdout.take().context("no stdout")?);
    let err: Box<dyn tokio::io::AsyncRead + Unpin + Send> = Box::new(child.stderr.take().context("no stderr")?);
    for mut r in [out, err] {
        let tail = tail.clone();
        readers.push(tokio::spawn(async move {
            let mut chunk = vec![0u8; 1 << 16];
            while let Ok(n) = r.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                tail.lock().unwrap().push(&chunk[..n]);
            }
        }));
    }
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(s) => Some(s.context("waiting for the command")?),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            None
        }
    };
    // The whole process group ends when the command returns, in every case
    // (review P9-03): a background process of the command does not outlive
    // it. A process that left the group (`setsid`) is found by the marker
    // at the run's clean-up ([`sbx::end_leftovers`]).
    if let Some(r) = &record {
        sbx::end_group(r.pgid, r.leader_start);
    }
    // Readers end when every writer in the group is gone; a stray process
    // that keeps a pipe open cannot hold the tick for long.
    for r in readers {
        let _ = tokio::time::timeout(Duration::from_secs(5), r).await;
    }
    let bytes: Vec<u8> = tail.lock().unwrap().buf.iter().copied().collect();
    let text = String::from_utf8_lossy(&bytes);
    let chars: Vec<char> = text.chars().collect();
    let kept: String = chars[chars.len().saturating_sub(COMMAND_OUTPUT_CHARS)..].iter().collect();
    Ok(match status {
        None => CommandRun { status: "timeout", output: format!("stopped after {} s\n{kept}", timeout.as_secs()), sandboxed, inside_sandbox },
        Some(s) => CommandRun { status: if s.success() { "passed" } else { "failed" }, output: kept, sandboxed, inside_sandbox },
    })
}

#[cfg(test)]
pub(super) use tests::{assert_cleared_git_environment, inherited_git_case, GIT_TEST_ROOT};

#[cfg(test)]
mod tests {
    use super::*;

    pub(in crate::work) const GIT_TEST_ROOT: &str = "NUCLEUS_TEST_INHERITED_GIT_ROOT";

    pub(in crate::work) fn inherited_git_case(test: &str, root: &Path) {
        let poison = root.join("live");
        // Re-run the in-use executable on Linux even if Cargo has replaced
        // its pathname while the full suite is running.
        let executable = if cfg!(target_os = "linux") {
            PathBuf::from("/proc/self/exe")
        } else {
            std::env::current_exe().unwrap()
        };
        let output = std::process::Command::new(executable)
            .current_dir(root)
            .args(["--exact", test, "--test-threads=1"])
            .env(GIT_TEST_ROOT, root)
            .env("GIT_WORK_TREE", &poison)
            .env("GIT_DIR", poison.join(".git"))
            .env("GIT_COMMON_DIR", poison.join(".git"))
            .env("GIT_INDEX_FILE", poison.join("foreign-index"))
            .env("GIT_CONFIG_GLOBAL", poison.join("foreign-config"))
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.worktree")
            .env("GIT_CONFIG_VALUE_0", &poison)
            .env("GIT_OBJECT_DIRECTORY", poison.join(".git/objects"))
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", poison.join(".git/objects"))
            .env("GIT_CONFIG_NOSYSTEM", "0")
            .env("GIT_NO_LAZY_FETCH", "0")
            .output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("test result: ok. 1 passed"),
            "{test}: {stdout}{}", String::from_utf8_lossy(&output.stderr));
    }

    pub(in crate::work) fn assert_cleared_git_environment(command: &tokio::process::Command) {
        let cmd = command.as_std();
        let vars: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE",
            "GIT_CONFIG_COUNT", "GIT_CONFIG_KEY_0", "GIT_CONFIG_VALUE_0", "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES"]
        {
            assert!(std::env::var_os(name).is_some(), "{name} must exist in the test process");
            assert_eq!(vars.get(std::ffi::OsStr::new(name)), Some(&None), "the pinned Git start must remove {name}");
        }
        for (name, expected) in [("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_NO_LAZY_FETCH", "1")] {
            let child_value = vars.get(std::ffi::OsStr::new(name)).copied().flatten();
            assert_eq!(child_value, Some(std::ffi::OsStr::new(expected)), "{name} must take its pinned value");
        }
    }

    /// A checkout one level inside temporary folder `d`, so the command
    /// record beside it (`<checkout>.command`) is removed with `d`.
    fn checkout_in(d: &tempfile::TempDir) -> PathBuf {
        let c = d.path().join("checkout");
        std::fs::create_dir_all(&c).unwrap();
        c
    }

    fn sh(dir: &Path, script: &str) {
        // Other guard tests deliberately alter process-wide git folder
        // variables. A fixture always belongs to its explicit directory.
        let mut cmd=std::process::Command::new("sh");
        for name in FOLDER_ENV {cmd.env_remove(name);}
        let out = cmd.arg("-c").arg(script).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn out(dir: &Path, args: &[&str]) -> String {
        let mut cmd=std::process::Command::new("git");
        for name in FOLDER_ENV {cmd.env_remove(name);}
        let o = cmd.args(args).current_dir(dir).output().unwrap();
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// A bare "remote" with one commit on `main`.
    fn fixture() -> (tempfile::TempDir, PathBuf, Remote) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        sh(&root, "git init -q --bare -b main remote.git && git clone -q remote.git seed 2>/dev/null");
        sh(
            &root.join("seed"),
            "git config user.email t@example.invalid && git config user.name T && echo one > a.txt && git add a.txt \
             && git commit -qm init && git push -q origin HEAD:main",
        );
        let remote = Remote { url: root.join("remote.git").to_string_lossy().into_owned(), gh: None, gate_root: None };
        (d, root, remote)
    }

    const LIMITS: ImportLimits = ImportLimits { max_files: 1000, max_file_bytes: 1 << 20, max_total_bytes: 8 << 20, max_ignore_bytes: 1 << 16, max_entries: 100_000 };

    fn object_files(mirror: &Path) -> usize {
        walk_files(&mirror.join("objects")).unwrap().len()
    }

    fn spec() -> CommitSpec {
        CommitSpec { author_name: "Pipeline".into(), author_email: "pipeline@example.invalid".into(), message: "Implement #1\n\nNucleus-Item: 1".into() }
    }

    fn remote_branches(root: &Path) -> String {
        out(&root.join("remote.git"), &["branch", "--list"])
    }

    /// Review P10-05: the guarded start computes the folders git would use:
    /// `-C`, a relative `--git-dir=`, a caller's `GIT_DIR` and a `.git` file
    /// that points into a live folder are refused; inherited `GIT_*` are
    /// removed.
    #[tokio::test]
    async fn the_guard_sees_every_way_into_a_live_folder() {
        if let Some(root) = std::env::var_os(GIT_TEST_ROOT) {
            let root = PathBuf::from(root);
            let safe = root.join("safe");
            add_live_folders([root.join("live")]);
            let mut command = git_command_net(&safe, &[], &["rev-parse", "--show-toplevel"], &[], None).unwrap();
            assert_cleared_git_environment(&command);
            let output = command.output().await.unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert_eq!(Path::new(String::from_utf8_lossy(&output.stdout).trim()).canonicalize().unwrap(), safe);
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        for dir in ["live", "safe", "linked"] {
            std::process::Command::new("git").args(["init", "-q"]).arg(root.join(dir)).status().unwrap();
        }
        add_live_folders([root.join("live")]);
        let safe = root.join("safe");
        let live_s = root.join("live").to_string_lossy().into_owned();
        let refused = |e: anyhow::Error| e.downcast_ref::<LiveFolderRefused>().is_some() || format!("{e:#}").contains("live-folder");
        assert!(refused(git(&safe, &["-C", &live_s, "config", "x.y", "z"]).await.unwrap_err()));
        assert!(refused(run(&safe, &["--git-dir=../live/.git".into()], &["config", "x.y", "z"], &[]).await.unwrap_err()));
        assert!(refused(run(&safe, &[], &["config", "x.y", "z"], &[("GIT_DIR", &format!("{live_s}/.git"))]).await.unwrap_err()));
        // A `.git` file that points into the live folder.
        std::fs::remove_dir_all(root.join("linked/.git")).unwrap();
        std::fs::write(root.join("linked/.git"), format!("gitdir: {live_s}/.git\n")).unwrap();
        assert!(refused(git(&root.join("linked"), &["config", "x.y", "z"]).await.unwrap_err()));
        assert!(std::fs::read_to_string(root.join("live/.git/config")).unwrap().find("[x]").is_none(), "the live repository was not written");
        // Review S-14: `-c core.worktree=`, a `.git` folder with `commondir`,
        // the repository's own core.worktree, and discovery from a folder
        // below a live work tree.
        assert!(refused(run(&safe, &["-c".into(), format!("core.worktree={live_s}")], &["status"], &[]).await.unwrap_err()));
        std::fs::write(safe.join(".git/commondir"), format!("{live_s}/.git\n")).unwrap();
        assert!(refused(git(&safe, &["config", "x.y", "z"]).await.unwrap_err()));
        std::fs::remove_file(safe.join(".git/commondir")).unwrap();
        std::process::Command::new("git").arg("--git-dir").arg(safe.join(".git")).args(["config", "core.worktree", &live_s]).status().unwrap();
        assert!(refused(git(&safe, &["status"]).await.unwrap_err()));
        std::process::Command::new("git").arg("--git-dir").arg(safe.join(".git")).args(["config", "--unset", "core.worktree"]).status().unwrap();
        std::fs::create_dir_all(root.join("live/sub")).unwrap();
        assert!(refused(git(&root.join("live/sub"), &["status"]).await.unwrap_err()), "discovery from below the live folder");
        inherited_git_case("work::git::tests::the_guard_sees_every_way_into_a_live_folder", &root);
    }

    /// Review P9-03: a background process of the command ends when the
    /// command returns. Review P11-01: the run's clean-up ends a process
    /// that left the group only by the command's marker; a process of the
    /// same user that only works in a run folder, or has a file open there,
    /// survives it.
    #[tokio::test]
    async fn no_process_of_a_command_outlives_it() {
        use crate::sandbox::command::{end_leftovers, CommandRecord};
        let alive = |pid: i32| unsafe { libc::kill(pid, 0) } == 0;
        let d = tempfile::tempdir().unwrap();
        let repo_dir = d.path().canonicalize().unwrap().join("acme__widget");
        let wt = repo_dir.join("run-7-tests-0123abcd");
        std::fs::create_dir_all(&wt).unwrap();
        let mark = wt.join("mark");
        let r = run_command(&wt, Some("(sleep 2; touch mark) &"), Duration::from_secs(10), &[], &Default::default()).await.unwrap();
        assert_eq!(r.status, "passed");
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!mark.exists(), "the background process was ended with the command");
        assert!(CommandRecord::path(&wt).exists(), "the command's record is next to its checkout");

        // A process of the operator's user that works in a run folder and
        // has a file open there, with no marker: not a leftover.
        let other_dir = repo_dir.join("run-7-item-1");
        std::fs::create_dir_all(&other_dir).unwrap();
        std::fs::write(other_dir.join("open.txt"), "x").unwrap();
        let spawn_plain = |args: &[&str]| {
            let mut c = std::process::Command::new(args[0]);
            {
                use std::os::unix::process::CommandExt;
                c.process_group(0);
            }
            c.args(&args[1..]).current_dir(&other_dir).spawn().unwrap()
        };
        let mut shell = spawn_plain(&["sleep", "30"]);
        let mut reader = spawn_plain(&["tail", "-f", "open.txt"]);
        // A leftover that left the command's group and so outlived it:
        // found by the marker.
        let wt2 = repo_dir.join("run-7-tests-4567cdef");
        std::fs::create_dir_all(&wt2).unwrap();
        // macOS does not report the start environment of Apple-signed
        // programs to other processes (`/bin/sleep` among them): the
        // leftover is a copy of `sleep` signed ad hoc, as a build's own
        // programs (compilers, test binaries) are.
        if cfg!(target_os = "macos") {
            std::fs::copy("/bin/sleep", wt2.join("sleep")).unwrap();
            let signed = std::process::Command::new("/usr/bin/codesign").args(["-f", "-s", "-"]).arg(wt2.join("sleep")).output().unwrap();
            assert!(signed.status.success(), "{}", String::from_utf8_lossy(&signed.stderr));
        }
        let r = run_command(
            &wt2,
            // With job control on, the shell puts the background job in a
            // process group of its own.
            Some("set -m; S=sleep; [ -x ./sleep ] && S=./sleep; $S 30 >/dev/null 2>&1 &\necho $! > pid; sleep 1"),
            Duration::from_secs(10),
            &[],
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(r.status, "passed", "{}", r.output);
        let leftover: i32 = std::fs::read_to_string(wt2.join("pid")).unwrap().trim().parse().unwrap();
        // On Linux the sandbox's process namespace already ended it; on
        // macOS it is still there.
        if cfg!(target_os = "macos") {
            assert!(alive(leftover), "the leftover left the group and outlived the command");
        }
        // The checkouts are removed as after a command; the records stay.
        std::fs::remove_dir_all(&wt).unwrap();
        std::fs::remove_dir_all(&wt2).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        end_leftovers(&repo_dir, 7);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!alive(leftover) || std::fs::read_to_string(format!("/proc/{leftover}/stat")).is_ok_and(|s| s.contains(") Z")), "the marked leftover was ended");
        assert!(shell.try_wait().unwrap().is_none(), "a process that only works in a run folder survives");
        assert!(reader.try_wait().unwrap().is_none(), "a process with a file open in a run folder survives");
        assert!(!CommandRecord::path(&wt2).exists(), "the clean-up removes the records it read");
        // Another run's records are not read.
        assert_eq!(end_leftovers(&repo_dir, 70), 0);
        let _ = shell.kill();
        let _ = reader.kill();
        let _ = shell.wait();
        let _ = reader.wait();
    }

    /// Review P11-01: a group number that is now another process's is not
    /// signalled.
    #[test]
    fn a_reused_group_number_is_not_signalled() {
        use crate::sandbox::command::{end_group, process_start};
        let mut c = std::process::Command::new("sleep");
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        let mut child = c.arg("30").spawn().unwrap();
        let pid = child.id() as i32;
        let start = process_start(pid).expect("its start time");
        assert!(!end_group(pid, Some(start + 1)), "another start time: another process");
        assert!(child.try_wait().unwrap().is_none());
        assert!(end_group(pid, Some(start)));
        assert!(!child.wait().unwrap().success());
    }

    /// Review P9-07: a mirror is maintained once a day.
    #[tokio::test]
    async fn a_mirror_is_maintained_once_a_day() {
        let d = tempfile::tempdir().unwrap();
        let m = d.path().join("m.git");
        std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(&m).status().unwrap();
        assert!(maintain_mirror(&m).await.unwrap());
        assert!(!maintain_mirror(&m).await.unwrap(), "not again within a day");
        assert!(decode_utf16(&"ab".encode_utf16().flat_map(|u| u.to_le_bytes()).collect::<Vec<_>>()).is_some());
        assert!(decode_utf16(b"plain ascii text").is_none());
    }

    /// Review P7-04: the partial/shallow decision comes from git's answers.
    /// A complete repository whose configuration merely contains the words
    /// (a comment, a section name, a URL, another key's value) is accepted;
    /// a real partial clone and a real shallow clone are refused.
    #[tokio::test]
    async fn partial_and_shallow_are_decided_by_git_not_by_text() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let sh = |dir: &Path, script: &str| {
            let o = std::process::Command::new("sh").arg("-c").arg(script).current_dir(dir).output().unwrap();
            assert!(o.status.success(), "{script}: {}", String::from_utf8_lossy(&o.stderr));
        };
        sh(&root, "git init -q src && cd src && echo a > a && echo b > b && git add . && git -c user.name=T -c user.email=t@example.invalid commit -q -m one \
                   && echo c > a && git -c user.name=T -c user.email=t@example.invalid commit -q -am two && git config uploadpack.allowFilter true");
        sh(&root, "git init -q complete && cd complete && printf '# partialclone is deliberately not enabled; promisor = true\\n[remote \"partialclone\"]\\n\\turl = /srv/partialclone.git\\n[core]\\n\\tcomment = extensions.partialClone\\n' >> .git/config");
        refuse_partial(&root.join("complete/.git")).await.unwrap();
        sh(&root, &format!("git clone -q --no-local --filter=blob:none file://{}/src partial", root.display()));
        let e = refuse_partial(&root.join("partial/.git")).await.unwrap_err();
        assert!(e.downcast_ref::<PartialRepository>().is_some(), "{e:#}");
        sh(&root, &format!("git clone -q --depth 1 file://{}/src shallow", root.display()));
        let e = refuse_partial(&root.join("shallow/.git")).await.unwrap_err();
        assert!(e.downcast_ref::<PartialRepository>().is_some(), "{e:#}");
    }

    /// Review P5-03: a mirror that is partial or shallow is refused with the
    /// named error when it is prepared.
    #[tokio::test]
    async fn a_partial_or_shallow_mirror_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let remote = Remote { url: root.join("remote.git").to_string_lossy().into_owned(), gh: None, gate_root: None };
        let mirror = root.join("m.git");
        reset_mirror(&mirror, &remote).await.unwrap();
        std::fs::write(mirror.join("shallow"), "0000000000000000000000000000000000000000\n").unwrap();
        let e = reset_mirror(&mirror, &remote).await.unwrap_err();
        assert!(e.downcast_ref::<PartialRepository>().is_some(), "{e:#}");
        std::fs::remove_file(mirror.join("shallow")).unwrap();
        std::fs::write(mirror.join("objects/pack/pack-1.promisor"), "").unwrap();
        let e = reset_mirror(&mirror, &remote).await.unwrap_err();
        assert!(format!("{e:#}").contains("partial-or-shallow-repository"), "{e:#}");
    }

    #[tokio::test]
    async fn mirror_clone_import_push_cycle() {
        let (_d, root, remote) = fixture();
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        assert_eq!(default_branch(&mirror, &remote, None).await.unwrap(), "main");
        assert_eq!(default_branch(&mirror, &remote, Some("develop")).await.unwrap(), "develop");
        let wt = worktree_path(&work, "acme/widget", 1);
        let (base, restored) = prepare_clone(&mirror, &wt, "main", 1, Some("nucleus/item-1")).await.unwrap();
        assert!(!restored && wt.join("a.txt").exists());
        // Nothing changed: no commit.
        assert_eq!(import(&mirror, &remote, &wt, &base, 1, &spec(), &LIMITS).await.unwrap(), None);
        // The agent commits once and leaves changes uncommitted, a symlink to
        // a file outside the tree, and an ignored file.
        sh(
            &wt,
            "echo two > a.txt && git -c user.email=a@example.invalid -c user.name=A commit -qam agent \
             && echo new > b.txt && ln -s /etc/hosts link && echo x > skip.log && echo '*.log' > .gitignore",
        );
        let sha = import(&mirror, &remote, &wt, &base, 1, &spec(), &LIMITS).await.unwrap().unwrap();
        let mut files = changed_files(&mirror, &base, &sha).await.unwrap();
        files.sort();
        assert_eq!(files, [".gitignore", "a.txt", "b.txt", "link"]);
        let modes = out(&mirror, &["--git-dir=.", "ls-tree", &sha, "link"]);
        assert!(modes.starts_with("120000 "), "the symlink is stored as a symlink: {modes}");
        assert_eq!(added_text(&mirror, &base, &sha, 10).await.unwrap(), None, "a diff over the limit is not returned cut");
        let added = added_text(&mirror, &base, &sha, 1 << 20).await.unwrap().unwrap();
        assert!(added.contains("file: a.txt\ntwo\n") && added.contains("/etc/hosts"), "{added}");
        // One commit on the base, with the fixed identity and message.
        assert_eq!(out(&mirror, &["--git-dir=.", "rev-parse", &format!("{sha}^")]).trim(), base);
        let header = commit_header(&mirror, &sha).await.unwrap();
        assert!(header.starts_with("Pipeline <pipeline@example.invalid>\nPipeline <pipeline@example.invalid>\nImplement #1"), "{header}");
        push_leased(&mirror, &remote, &sha, "nucleus/item-1", "").await.unwrap();
        assert!(remote_branches(&root).contains("nucleus/item-1"));
        // A lost clone comes back on the branch with the imported work.
        let (_, restored) = prepare_clone(&mirror, &wt, "main", 1, Some("nucleus/item-1")).await.unwrap();
        assert!(restored);
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "two\n");
        remove_clone(&wt).unwrap();
        assert!(!wt.exists());
    }

    #[tokio::test]
    async fn the_agent_clone_is_never_run_as_a_repository() {
        let (_d, root, remote) = fixture();
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 2);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 2, Some("nucleus/item-2")).await.unwrap();
        let marker = root.join("hook-ran");
        let hook = format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display());
        sh(&root, "git init -q --bare decoy.git");
        let decoy = root.join("decoy.git");
        // Hooks, hooksPath, fsmonitor, a clean filter for every file,
        // upload-pack settings and rewritten remotes, in the agent clone's
        // .git and in the mirror.
        for gitdir in [wt.join(".git"), mirror.clone()] {
            std::fs::create_dir_all(gitdir.join("hooks")).unwrap();
            for name in ["pre-push", "pre-commit", "post-checkout", "reference-transaction", "pre-auto-gc"] {
                let p = gitdir.join("hooks").join(name);
                std::fs::write(&p, &hook).unwrap();
                sh(&root, &format!("chmod +x '{}'", p.display()));
            }
            sh(
                &root,
                &format!(
                    "git --git-dir='{g}' config core.hooksPath '{g}/hooks' && git --git-dir='{g}' config core.fsmonitor '{h}' \
                     && git --git-dir='{g}' config filter.x.clean 'touch {m}; cat' && git --git-dir='{g}' config filter.x.required true \
                     && git --git-dir='{g}' config diff.x.command 'touch {m}' && git --git-dir='{g}' config uploadpack.packObjectsHook 'touch {m};' \
                     && git --git-dir='{g}' config remote.origin.url '{d}' && git --git-dir='{g}' config remote.origin.pushurl '{d}' \
                     && git --git-dir='{g}' config url.'{d}'.insteadOf '{r}'",
                    g = gitdir.display(),
                    h = gitdir.join("hooks/pre-push").display(),
                    m = marker.display(),
                    d = decoy.display(),
                    r = remote.url,
                ),
            );
        }
        std::fs::write(wt.join(".gitattributes"), "* filter=x diff=x merge=x\n").unwrap();
        std::fs::write(wt.join("a.txt"), "changed\n").unwrap();
        let sha = import(&mirror, &remote, &wt, &base, 2, &spec(), &LIMITS).await.unwrap().unwrap();
        push_leased(&mirror, &remote, &sha, "nucleus/item-2", "").await.unwrap();
        assert!(!marker.exists(), "no hook, fsmonitor, filter or driver ran");
        assert!(remote_branches(&root).contains("nucleus/item-2"), "pushed to the configured remote");
        assert!(out(&decoy, &["for-each-ref"]).is_empty(), "nothing reached the rewritten origin");
        // The imported file is the work tree's bytes (no filter applied).
        assert_eq!(out(&mirror, &["--git-dir=.", "show", &format!("{sha}:a.txt")]), "changed\n");
        let cfg = std::fs::read_to_string(mirror.join("config")).unwrap();
        assert!(!cfg.contains("hooksPath") && !cfg.contains("insteadOf") && !cfg.contains("filter") && cfg.contains(&remote.url), "{cfg}");
        assert!(!mirror.join("hooks").exists());
    }

    #[tokio::test]
    async fn nested_repositories_and_a_replaced_clone_are_refused() {
        let (_d, root, remote) = fixture();
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 3);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 3, Some("nucleus/item-3")).await.unwrap();
        sh(&wt, "mkdir sub && cd sub && git init -q && echo z > z && git add z && git -c user.email=a@example.invalid -c user.name=A commit -qm z");
        let e = import(&mirror, &remote, &wt, &base, 3, &spec(), &LIMITS).await.unwrap_err();
        assert!(format!("{e:#}").contains("nested repository"), "{e:#}");
        // The clone directory replaced by a symlink to elsewhere.
        std::fs::remove_dir_all(&wt).unwrap();
        std::os::unix::fs::symlink(root.join("seed"), &wt).unwrap();
        let e = import(&mirror, &remote, &wt, &base, 3, &spec(), &LIMITS).await.unwrap_err();
        assert!(format!("{e:#}").contains("not a directory"), "{e:#}");
        // A .git file at the top of the tree is never read or published.
        std::fs::remove_file(&wt).unwrap();
        let (base, _) = prepare_clone(&mirror, &wt, "main", 3, Some("nucleus/item-3")).await.unwrap();
        std::fs::remove_dir_all(wt.join(".git")).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", root.join("seed/.git").display())).unwrap();
        std::fs::write(wt.join("a.txt"), "three\n").unwrap();
        let sha = import(&mirror, &remote, &wt, &base, 3, &spec(), &LIMITS).await.unwrap().unwrap();
        assert_eq!(changed_files(&mirror, &base, &sha).await.unwrap(), ["a.txt"]);
    }

    #[tokio::test]
    async fn oversized_trees_and_special_files_are_refused_before_git_add() {
        let (_d, root, remote) = fixture();
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 6);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 6, Some("nucleus/item-6")).await.unwrap();
        let before = object_files(&mirror);
        let refused = |e: anyhow::Error| e.downcast_ref::<ImportRefused>().map(|r| r.0.clone()).unwrap_or_else(|| format!("not a refusal: {e:#}"));
        // A file over the per-file limit.
        std::fs::write(wt.join("big.bin"), vec![b'x'; (LIMITS.max_file_bytes + 1) as usize]).unwrap();
        let e = refused(import(&mirror, &remote, &wt, &base, 6, &spec(), &LIMITS).await.unwrap_err());
        assert!(e.contains("big.bin") && e.contains("per-file limit"), "{e}");
        std::fs::remove_file(wt.join("big.bin")).unwrap();
        // A sparse file: small on disk, long by its length.
        let f = std::fs::File::create(wt.join("sparse.bin")).unwrap();
        f.set_len(1 << 40).unwrap();
        let e = refused(import(&mirror, &remote, &wt, &base, 6, &spec(), &LIMITS).await.unwrap_err());
        assert!(e.contains("sparse.bin") && e.contains("per-file limit"), "{e}");
        std::fs::remove_file(wt.join("sparse.bin")).unwrap();
        // Too many files.
        std::fs::create_dir_all(wt.join("many")).unwrap();
        for i in 0..20 {
            std::fs::write(wt.join(format!("many/{i}.txt")), "x").unwrap();
        }
        let few = ImportLimits { max_files: 10, ..LIMITS };
        let e = refused(import(&mirror, &remote, &wt, &base, 6, &spec(), &few).await.unwrap_err());
        assert!(e.contains("more than") && e.contains("10"), "{e}");
        std::fs::remove_dir_all(wt.join("many")).unwrap();
        // A FIFO.
        sh(&wt, "mkfifo pipe");
        let e = refused(import(&mirror, &remote, &wt, &base, 6, &spec(), &LIMITS).await.unwrap_err());
        assert!(e.contains("pipe") && e.contains("FIFO"), "{e}");
        std::fs::remove_file(wt.join("pipe")).unwrap();
        // The total limit.
        for i in 0..3 {
            std::fs::write(wt.join(format!("part{i}.bin")), vec![b'y'; 700 * 1024]).unwrap();
        }
        let small_total = ImportLimits { max_total_bytes: 1 << 20, ..LIMITS };
        let e = refused(import(&mirror, &remote, &wt, &base, 6, &spec(), &small_total).await.unwrap_err());
        assert!(e.contains("total limit"), "{e}");
        // Nothing was written into the mirror, and no scratch directory is left.
        assert_eq!(object_files(&mirror), before);
        assert!(std::fs::read_dir(&mirror).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with("nucleus-import")));
        // Within the limits the import works and moves its objects in.
        let sha = import(&mirror, &remote, &wt, &base, 6, &spec(), &LIMITS).await.unwrap().unwrap();
        assert!(object_files(&mirror) > before);
        assert_eq!(out(&mirror, &["--git-dir=.", "cat-file", "-t", &sha]).trim(), "commit");
    }

    #[tokio::test]
    async fn the_snapshot_refuses_hard_links_and_never_follows_symlinks() {
        let (_d, root, remote) = fixture();
        let seed = root.join("seed");
        sh(&seed, "mkdir dir && echo f > dir/f.txt && git add dir && git commit -qm dir && git push -q origin HEAD:main");
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 8);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 8, Some("nucleus/item-8")).await.unwrap();
        // A hard link (to a file outside the tree).
        std::fs::write(root.join("outside.txt"), "secret\n").unwrap();
        std::fs::hard_link(root.join("outside.txt"), wt.join("linked.txt")).unwrap();
        let e = import(&mirror, &remote, &wt, &base, 8, &spec(), &LIMITS).await.unwrap_err();
        assert!(e.downcast_ref::<ImportRefused>().unwrap().0.contains("linked.txt has more than one hard link"), "{e:#}");
        std::fs::remove_file(wt.join("linked.txt")).unwrap();
        // A tracked directory replaced by a symlink to elsewhere: stored as a
        // symlink, never followed (nothing from the target is read).
        std::fs::remove_dir_all(wt.join("dir")).unwrap();
        std::os::unix::fs::symlink(&seed, wt.join("dir")).unwrap();
        let sha = import(&mirror, &remote, &wt, &base, 8, &spec(), &LIMITS).await.unwrap().unwrap();
        assert!(out(&mirror, &["--git-dir=.", "ls-tree", &sha, "dir"]).starts_with("120000 "));
        let all = out(&mirror, &["--git-dir=.", "ls-tree", "-r", "--name-only", &sha]);
        assert!(!all.contains("dir/"), "{all}");
    }

    #[tokio::test]
    async fn claude_local_md_is_never_imported_and_a_tracked_one_keeps_its_base() {
        let (_d, root, remote) = fixture();
        let seed = root.join("seed");
        sh(&seed, "mkdir -p sub && echo base > sub/CLAUDE.local.md && git add sub && git commit -qm local && git push -q origin HEAD:main");
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 9);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 9, Some("nucleus/item-9")).await.unwrap();
        // An engineer's local file (untracked), a letter-case variant in
        // another directory, a change to the tracked one, and a real change.
        std::fs::write(wt.join("CLAUDE.local.md"), "private notes\n").unwrap();
        std::fs::create_dir_all(wt.join("other")).unwrap();
        std::fs::write(wt.join("other/claude.LOCAL.md"), "variant\n").unwrap();
        std::fs::write(wt.join("sub/CLAUDE.local.md"), "changed\n").unwrap();
        std::fs::write(wt.join("a.txt"), "real change\n").unwrap();
        let sha = import(&mirror, &remote, &wt, &base, 9, &spec(), &LIMITS).await.unwrap().unwrap();
        assert_eq!(changed_files(&mirror, &base, &sha).await.unwrap(), ["a.txt"]);
        assert_eq!(out(&mirror, &["--git-dir=.", "show", &format!("{sha}:sub/CLAUDE.local.md")]), "base\n");
        // A deleted tracked one is kept too.
        std::fs::remove_file(wt.join("sub/CLAUDE.local.md")).unwrap();
        let sha = import(&mirror, &remote, &wt, &base, 9, &spec(), &LIMITS).await.unwrap().unwrap();
        assert_eq!(changed_files(&mirror, &base, &sha).await.unwrap(), ["a.txt"]);
        // Only a CLAUDE.local.md changed: no commit at all.
        std::fs::write(wt.join("a.txt"), std::fs::read(seed.join("a.txt")).unwrap()).unwrap();
        assert_eq!(import(&mirror, &remote, &wt, &base, 9, &spec(), &LIMITS).await.unwrap(), None);
        assert!(is_local_md(b"x/Claude.Local.MD") && !is_local_md(b"CLAUDE.md") && !is_local_md(b"CLAUDE.local.md.bak"));
    }

    #[tokio::test]
    async fn a_huge_sparse_gitignore_is_refused_without_being_parsed() {
        let (_d, root, remote) = fixture();
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 12);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 12, Some("nucleus/item-12")).await.unwrap();
        std::fs::create_dir_all(wt.join("deep")).unwrap();
        std::fs::File::create(wt.join("deep/.gitignore")).unwrap().set_len(4 << 30).unwrap();
        let started = std::time::Instant::now();
        let e = import(&mirror, &remote, &wt, &base, 12, &spec(), &LIMITS).await.unwrap_err();
        let why = e.downcast_ref::<ImportRefused>().map(|r| r.0.clone()).unwrap_or_else(|| format!("{e:#}"));
        assert!(why.contains("deep/.gitignore") && why.contains("per-file limit"), "{why}");
        assert!(started.elapsed() < Duration::from_secs(10), "refused quickly: {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn ignore_rules_match_git_and_tracked_files_stay() {
        let (_d, root, remote) = fixture();
        let seed = root.join("seed");
        // The base tracks vendor.log although *.log is ignored.
        sh(&seed, "printf '*.log\\n!keep.log\\nbuild/\\n' > .gitignore && echo v1 > vendor.log && git add .gitignore && git add -f vendor.log && git commit -qm rules && git push -q origin HEAD:main");
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 13);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 13, Some("nucleus/item-13")).await.unwrap();
        sh(
            &wt,
            "echo a > a.log && echo k > keep.log && mkdir -p sub build/inner && printf 'secret.txt\\n' > sub/.gitignore \
             && echo s > sub/secret.txt && echo o > sub/ok.txt && echo b > build/out.bin && mkfifo build/inner/pipe \
             && echo v2 > vendor.log",
        );
        // What git itself would add, for comparison.
        let git_view = std::process::Command::new("git")
            .args(["ls-files", "--others", "--exclude-standard"])
            .current_dir(&wt)
            .output()
            .unwrap();
        let mut expected: Vec<String> = String::from_utf8_lossy(&git_view.stdout).lines().map(str::to_string).collect();
        expected.push("vendor.log".into());
        expected.sort();
        let sha = import(&mirror, &remote, &wt, &base, 13, &spec(), &LIMITS).await.unwrap().unwrap();
        let mut changed = changed_files(&mirror, &base, &sha).await.unwrap();
        changed.sort();
        assert_eq!(changed, expected, "the same files git would add, plus the tracked vendor.log");
        assert_eq!(changed, ["keep.log", "sub/.gitignore", "sub/ok.txt", "vendor.log"]);
        assert_eq!(out(&mirror, &["--git-dir=.", "show", &format!("{sha}:vendor.log")]), "v2\n", "a tracked file matching a rule is imported");
    }

    #[tokio::test]
    async fn letter_case_follows_the_clone_file_system_like_git() {
        let (_d, root, remote) = fixture();
        let seed = root.join("seed");
        sh(&seed, "printf 'secrets/\\n*.tmp\\n' > .gitignore && git add .gitignore && git commit -qm rules && git push -q origin HEAD:main");
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 14);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 14, Some("nucleus/item-14")).await.unwrap();
        let folds = crate::work::snapshot::fs_ignores_case(&root).unwrap();
        sh(
            &wt,
            "mkdir -p Secrets sub && echo t > Secrets/token && echo x > A.TMP && printf '*.bak\\n' > sub/.GitIgnore \
             && echo b > sub/x.bak && echo k > sub/keep.txt",
        );
        // git's own view in the clone (its core.ignorecase was set by the
        // clone for this file system).
        let git_view = std::process::Command::new("git")
            .args(["ls-files", "--others", "--exclude-standard"])
            .current_dir(&wt)
            .output()
            .unwrap();
        let mut expected: Vec<String> = String::from_utf8_lossy(&git_view.stdout).lines().map(str::to_string).collect();
        expected.sort();
        let sha = import(&mirror, &remote, &wt, &base, 14, &spec(), &LIMITS).await.unwrap().unwrap();
        let mut changed = changed_files(&mirror, &base, &sha).await.unwrap();
        changed.sort();
        assert_eq!(changed, expected, "the same files git would add on this file system (case-insensitive: {folds})");
        if folds {
            assert!(!changed.iter().any(|c| c.starts_with("Secrets/") || c.ends_with(".bak")), "{changed:?}");
            // A `.GIT` directory is a repository on this file system.
            sh(&wt, "mkdir -p nested/.GIT && echo n > nested/file");
            let e = import(&mirror, &remote, &wt, &base, 14, &spec(), &LIMITS).await.unwrap_err();
            assert!(format!("{e:#}").contains("nested repository at nested"), "{e:#}");
            std::fs::remove_dir_all(wt.join("nested")).unwrap();
        }
        // A letter-case variant of .git is refused on any file system (git
        // cannot store it), never dropped: a nested repository where the
        // file system folds case, a refused name where it does not.
        sh(&wt, "mkdir -p odd && echo c > odd/.Git");
        let e = format!("{:#}", import(&mirror, &remote, &wt, &base, 14, &spec(), &LIMITS).await.unwrap_err());
        assert!(e.contains("nested repository at odd") || e.contains("letter-case variant of .git"), "{e}");
        std::fs::remove_dir_all(wt.join("odd")).unwrap();
        // A case variant of .gitmodules is refused on any file system.
        std::fs::write(wt.join(".GitModules"), "x").unwrap();
        let e = import(&mirror, &remote, &wt, &base, 14, &spec(), &LIMITS).await.unwrap_err();
        assert!(format!("{e:#}").contains("case variant of .gitmodules"), "{e:#}");
    }

    #[tokio::test]
    async fn gitmodules_must_stay_as_in_the_base() {
        let (_d, root, remote) = fixture();
        let seed = root.join("seed");
        sh(&seed, "printf '[submodule \"lib\"]\\n\\turl = https://example.invalid/lib.git\\n' > .gitmodules && git add .gitmodules && git commit -qm m && git push -q origin HEAD:main");
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 9);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 9, Some("nucleus/item-9")).await.unwrap();
        std::fs::write(wt.join(".gitmodules"), "[submodule \"lib\"]\n\turl = https://example.invalid/other.git\n").unwrap();
        let e = import(&mirror, &remote, &wt, &base, 9, &spec(), &LIMITS).await.unwrap_err();
        assert!(format!("{e:#}").contains("modifies .gitmodules"), "{e:#}");
        // A new .gitmodules in a repo without one is refused too.
        let (_d2, root2, remote2) = fixture();
        let work2 = root2.join("work");
        let mirror2 = sync_mirror(&work2, "acme/widget", &remote2).await.unwrap();
        let wt2 = worktree_path(&work2, "acme/widget", 9);
        let (base2, _) = prepare_clone(&mirror2, &wt2, "main", 9, Some("nucleus/item-9")).await.unwrap();
        std::fs::write(wt2.join(".gitmodules"), "x").unwrap();
        assert!(import(&mirror2, &remote2, &wt2, &base2, 9, &spec(), &LIMITS).await.is_err());
    }

    #[tokio::test]
    async fn objects_arrive_as_one_pack_and_old_scratch_is_swept() {
        let (_d, root, remote) = fixture();
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 10);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 10, Some("nucleus/item-10")).await.unwrap();
        let loose_before = loose_ids(&mirror.join("objects")).unwrap().len();
        std::fs::write(wt.join("new.txt"), "new\n").unwrap();
        let sha = import(&mirror, &remote, &wt, &base, 10, &spec(), &LIMITS).await.unwrap().unwrap();
        assert_eq!(loose_ids(&mirror.join("objects")).unwrap().len(), loose_before, "no loose object is added");
        let packs: Vec<String> = std::fs::read_dir(mirror.join("objects/pack")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(packs.iter().any(|p| p.ends_with(".pack")) && packs.iter().any(|p| p.ends_with(".idx")), "{packs:?}");
        assert_eq!(out(&mirror, &["--git-dir=.", "cat-file", "-t", &sha]).trim(), "commit");
        // Scratch left by a stopped import: an old one is removed on open, a
        // recent one is kept.
        let old = mirror.join(format!("{SCRATCH_PREFIX}1-old"));
        let fresh = mirror.join(format!("{SCRATCH_PREFIX}1-fresh"));
        std::fs::create_dir_all(old.join("objects")).unwrap();
        std::fs::create_dir_all(&fresh).unwrap();
        sh(&mirror, &format!("touch -t 200001010000 '{}'", old.display()));
        open_mirror(&work, "acme/widget", &remote).await.unwrap();
        assert!(!old.exists() && fresh.exists());
    }

    #[tokio::test]
    async fn non_utf8_file_names_survive_an_import() {
        use std::os::unix::ffi::OsStrExt;
        let (_d, root, remote) = fixture();
        let seed = root.join("seed");
        // Listing keeps bytes whatever the file system allows.
        let listed = b"100644 blob 0123\ta.txt\x00100644 blob 4567\tdir/caf\xe9.txt\x00";
        let t = BaseTree::parse(listed, false);
        assert!(t.tracked.contains(&b"dir/caf\xe9.txt"[..]) && t.dirs.contains(&b"dir"[..]));
        let folded = BaseTree::parse(b"100644 blob 0\tDocs/README.md\x00", true);
        assert!(folded.tracked.contains(&folded.key(b"docs/readme.MD")) && folded.dirs.contains(&folded.key(b"DOCS")));
        assert_eq!(crate::work::snapshot::dest_of(Path::new("/s"), b"caf\xe9.txt").as_os_str().as_bytes(), b"/s/caf\xe9.txt");
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
        if let Err(e) = std::fs::write(seed.join(name), "latin-1 name\n") {
            // APFS refuses names that are not UTF-8 (EILSEQ): such a file
            // cannot exist in a clone there.
            eprintln!("skipping the on-disk part: {e}");
            return;
        }
        sh(&seed, "git add -A && git commit -qm latin1 && git push -q origin HEAD:main");
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 11);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 11, Some("nucleus/item-11")).await.unwrap();
        assert!(wt.join(name).exists());
        std::fs::write(wt.join("a.txt"), "ascii edit\n").unwrap();
        let sha = import(&mirror, &remote, &wt, &base, 11, &spec(), &LIMITS).await.unwrap().unwrap();
        assert_eq!(changed_files(&mirror, &base, &sha).await.unwrap(), ["a.txt"], "the non-UTF-8 file is unchanged");
        let tree = std::process::Command::new("git").args(["--git-dir=.", "ls-tree", "-z", "--name-only", &sha]).current_dir(&mirror).output().unwrap();
        assert!(tree.stdout.split(|b| *b == 0).any(|n| n == b"caf\xe9.txt"));
    }

    #[tokio::test]
    async fn submodules_of_the_base_may_stay_but_not_change() {
        let (_d, root, remote) = fixture();
        // The base gets a submodule entry (a gitlink to some commit).
        let seed = root.join("seed");
        let head = out(&seed, &["rev-parse", "HEAD"]);
        sh(
            &seed,
            &format!(
                "printf '[submodule \"lib\"]\\n\\tpath = lib\\n\\turl = https://example.invalid/lib.git\\n' > .gitmodules \
                 && git add .gitmodules && git update-index --add --cacheinfo 160000,{},lib \
                 && git commit -qm submodule && git push -q origin HEAD:main",
                head.trim()
            ),
        );
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 7);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 7, Some("nucleus/item-7")).await.unwrap();
        // An ordinary change keeps the unchanged gitlink.
        std::fs::write(wt.join("a.txt"), "changed\n").unwrap();
        let sha = import(&mirror, &remote, &wt, &base, 7, &spec(), &LIMITS).await.unwrap().unwrap();
        assert!(out(&mirror, &["--git-dir=.", "ls-tree", &sha, "lib"]).starts_with("160000 "));
        // Deleting the submodule is refused.
        std::fs::remove_dir_all(wt.join("lib")).unwrap();
        let e = import(&mirror, &remote, &wt, &base, 7, &spec(), &LIMITS).await.unwrap_err();
        assert!(format!("{e:#}").contains("deletes the submodule lib"), "{e:#}");
        std::fs::create_dir_all(wt.join("lib")).unwrap();
        // Moving it to another commit is refused.
        sh(&wt.join("lib"), "git init -q && git -c user.email=a@example.invalid -c user.name=A commit -q --allow-empty -m other");
        let e = import(&mirror, &remote, &wt, &base, 7, &spec(), &LIMITS).await.unwrap_err();
        assert!(format!("{e:#}").contains("touches the submodule lib"), "{e:#}");
        std::fs::remove_dir_all(wt.join("lib")).unwrap();
        std::fs::create_dir_all(wt.join("lib")).unwrap();
        // Adding one is refused.
        sh(&wt, "mkdir vendor && cd vendor && git init -q && git -c user.email=a@example.invalid -c user.name=A commit -q --allow-empty -m v");
        let e = import(&mirror, &remote, &wt, &base, 7, &spec(), &LIMITS).await.unwrap_err();
        assert!(format!("{e:#}").contains("nested repository at vendor"), "{e:#}");
    }

    #[test]
    fn added_lines_starting_with_plus_plus_are_kept() {
        let diff = "diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n@@ -1 +1,2 @@\n-old\n+++HIDDEN\n+normal\n\
                    diff --git a/y b/y\nnew file mode 100644\n--- /dev/null\n+++ b/y\n@@ -0,0 +1 @@\n+--- a/fake\n";
        let out = diff_additions(diff);
        assert!(out.contains("file: x\n") && out.contains("file: y\n"), "{out}");
        assert!(out.contains("\n++HIDDEN\n") && out.contains("\nnormal\n"), "{out}");
        assert!(out.contains("--- a/fake"), "an added line that looks like a header is an added line: {out}");
        assert!(!out.contains("old"), "{out}");
    }

    #[test]
    fn push_targets_names_and_remotes() {
        assert!(check_run_push_target("nucleus/run-4", 4, "main").is_ok());
        assert!(check_run_push_target("nucleus/run-40", 4, "main").is_err(), "another run's branch");
        assert!(check_run_push_target("nucleus/item-4", 4, "main").is_err(), "the per-item branch is gone (P11)");
        assert!(check_run_push_target("main", 4, "main").is_err());
        assert!(check_run_push_target("nucleus/run-4", 4, "nucleus/run-4").is_err(), "the default branch");
        assert!(check_branch_name("-x").is_err());
        let sh_bin = resolve_bin("sh").unwrap();
        assert!(sh_bin.is_absolute());
        let pin = Pin::new(&sh_bin).unwrap();
        let r = Remote::for_repo("https://github.com/{repo}.git", "acme/widget", Some(&pin), Path::new("/ws")).unwrap();
        assert_eq!(r.gh.as_ref().map(|p| p.path.clone()), Some(sh_bin.canonicalize().unwrap()));
        assert!(Remote::for_repo("https://github.com/{repo}.git", "acme/widget", None, Path::new("/ws")).is_err(), "HTTPS needs a pinned gh");
        assert!(Remote::for_repo("https://github.com/{repo}.git", "acme/../x", Some(&pin), Path::new("/ws")).is_err());
        let scp_style = format!("{}@{}:{{repo}}.git", "git", "github.com");
        assert!(Remote::for_repo(&scp_style, "acme/widget", Some(&pin), Path::new("/ws")).is_err(), "no SSH");
        assert!(Remote::for_repo("ssh://github.com/{repo}.git", "acme/widget", Some(&pin), Path::new("/ws")).is_err());
        assert!(Remote::for_repo("ext::sh -c touch% /tmp/x", "acme/widget", Some(&pin), Path::new("/ws")).is_err());
        assert_eq!(item_ref(7), "refs/nucleus/item-7");
    }

    #[tokio::test]
    async fn the_remote_default_branch_is_read_live() {
        let (_d, root, remote) = fixture();
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        sh(&root.join("remote.git"), "git branch nucleus/run-1 main && git symbolic-ref HEAD refs/heads/nucleus/run-1");
        let head = remote_head(&mirror, &remote).await.unwrap();
        assert_eq!(head, "nucleus/run-1");
        let e = check_run_push_target("nucleus/run-1", 1, &head).unwrap_err();
        assert!(format!("{e:#}").contains("protected"), "{e:#}");
    }

    #[tokio::test]
    async fn pushes_are_leased_on_the_exact_ref() {
        let (_d, root, remote) = fixture();
        let work = root.join("work");
        let mirror = sync_mirror(&work, "acme/widget", &remote).await.unwrap();
        let wt = worktree_path(&work, "acme/widget", 5);
        let (base, _) = prepare_clone(&mirror, &wt, "main", 5, Some("nucleus/item-5")).await.unwrap();
        std::fs::write(wt.join("a.txt"), "first\n").unwrap();
        let first = import(&mirror, &remote, &wt, &base, 5, &spec(), &LIMITS).await.unwrap().unwrap();
        // The branch already exists on the remote (someone else's): the
        // first push, create-only, fails.
        sh(&root.join("remote.git"), "git branch nucleus/item-5 main");
        let e = push_leased(&mirror, &remote, &first, "nucleus/item-5", "").await.unwrap_err();
        assert!(format!("{e:#}").contains("pushing nucleus/item-5 failed"), "{e:#}");
        sh(&root.join("remote.git"), "git branch -D nucleus/item-5");
        push_leased(&mirror, &remote, &first, "nucleus/item-5", "").await.unwrap();
        // A later push (a new commit on the base, not a fast-forward) leases
        // on the commit pushed last.
        std::fs::write(wt.join("a.txt"), "second\n").unwrap();
        let second = import(&mirror, &remote, &wt, &base, 5, &spec(), &LIMITS).await.unwrap().unwrap();
        push_leased(&mirror, &remote, &second, "nucleus/item-5", &first).await.unwrap();
        assert_eq!(out(&root.join("remote.git"), &["rev-parse", "nucleus/item-5"]).trim(), second);
        // The branch moved to another commit: the next push fails closed.
        sh(&root.join("remote.git"), "git update-ref refs/heads/nucleus/item-5 refs/heads/main");
        std::fs::write(wt.join("a.txt"), "third\n").unwrap();
        let third = import(&mirror, &remote, &wt, &base, 5, &spec(), &LIMITS).await.unwrap().unwrap();
        assert!(push_leased(&mirror, &remote, &third, "nucleus/item-5", &second).await.is_err());
        assert_ne!(out(&root.join("remote.git"), &["rev-parse", "nucleus/item-5"]).trim(), third);
    }

    #[tokio::test]
    async fn tests_run_with_a_status_and_a_limit() {
        let d = tempfile::tempdir().unwrap();
        let r = run_command(&checkout_in(&d), Some("echo ok"), Duration::from_secs(10), &[], &Default::default()).await.unwrap();
        assert_eq!((r.status, r.output.trim()), ("passed", "ok"));
        let r = run_command(&checkout_in(&d), Some("echo bad >&2; exit 3"), Duration::from_secs(10), &[], &Default::default()).await.unwrap();
        assert_eq!((r.status, r.output.trim()), ("failed", "bad"));
        let r = run_command(&checkout_in(&d), Some("sleep 5"), Duration::from_millis(200), &[], &Default::default()).await.unwrap();
        assert_eq!(r.status, "timeout");
        // Endless output: stopped at the timeout, the tail kept, memory
        // bounded by the tail buffer.
        let started = std::time::Instant::now();
        let r = run_command(&checkout_in(&d), Some("while :; do echo endless-line; done"), Duration::from_millis(800), &[], &Default::default()).await.unwrap();
        assert_eq!(r.status, "timeout");
        assert!(r.output.contains("endless-line") && r.output.len() < 5_000, "{}", r.output.len());
        assert!(started.elapsed() < Duration::from_secs(10));
        // The whole process group is killed, not only the shell.
        let pidfile = checkout_in(&d).join("pid");
        let r = run_command(&checkout_in(&d), Some(&format!("sleep 30 & echo $! > {}; wait", pidfile.display())), Duration::from_millis(500), &[], &Default::default())
            .await
            .unwrap();
        assert_eq!(r.status, "timeout");
        let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        // SAFETY: signal 0 only checks that the process exists.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "the background sleep was killed with its group");
        let mut t = Tail { buf: Default::default(), cap: 8 };
        t.push(b"0123456789");
        t.push(b"ab");
        assert_eq!(t.buf.iter().copied().collect::<Vec<_>>(), b"456789ab");
        assert_eq!(run_command(&checkout_in(&d), None, Duration::from_secs(1), &[], &Default::default()).await.unwrap().status, "not_run");
        // (P5-01) every protocol git names is denied by name for a local
        // command, besides the general setting.
        for proto in ["file", "http", "https", "ssh", "git", "ext"] {
            assert!(LOCAL_ONLY.contains(&format!("protocol.{proto}.allow=never").as_str()), "{proto}");
        }
        assert!(LOCAL_ONLY.contains(&"protocol.allow=never"));
        // A minimal environment (ADR-049 P6): only the listed variables, plus
        // what the shell sets itself.
        // Sentinels (review P6-03): a default-list variable and an
        // `env_pass` name arrive with their values; an unlisted name and a
        // listed name the settings refuse do not.
        std::env::set_var("P6_KEPT_SENTINEL", "kept-value-1");
        std::env::set_var("P6_FORBIDDEN_SENTINEL", "forbidden-value-2");
        std::env::set_var("P6_SERVICE_PASSWORD", "refused-value-3");
        let passed = ["P6_KEPT_SENTINEL".to_string(), "P6_SERVICE_PASSWORD".to_string()];
        let r = run_command(&checkout_in(&d), Some("env"), Duration::from_secs(10), &passed, &Default::default()).await.unwrap();
        assert!(r.output.lines().any(|l| l == "P6_KEPT_SENTINEL=kept-value-1"), "{}", r.output);
        assert!(r.output.lines().any(|l| l == format!("HOME={}", std::env::var("HOME").unwrap())), "{}", r.output);
        assert!(!r.output.contains("forbidden-value-2") && !r.output.contains("refused-value-3"), "{}", r.output);
        let r = run_command(&checkout_in(&d), Some("env"), Duration::from_secs(10), &[], &Default::default()).await.unwrap();
        for line in r.output.lines().filter(|l| l.contains('=')) {
            let key = line.split('=').next().unwrap();
            assert!(COMMAND_ENV.contains(&key) || ["PWD", "SHLVL", "_", "OLDPWD", COMMAND_MARKER, "XDG_CACHE_HOME"].contains(&key), "{key} reached the command");
            assert!(key != "P6_KEPT_SENTINEL", "an unlisted name reached the command");
        }
    }

    #[test]
    fn clones_dir_must_be_outside_the_checkout() {
        let ws = tempfile::tempdir().unwrap();
        assert!(check_clones_dir(&ws.path().join("work"), ws.path()).is_err());
        let other = tempfile::tempdir().unwrap();
        assert!(check_clones_dir(other.path(), ws.path()).is_ok());
        assert!(check_clones_dir(Path::new("relative"), ws.path()).is_err());
        // Review L6: never `/`, the home folder, a folder above the
        // workspace, or a world-writable folder.
        assert!(check_clones_dir(Path::new("/"), ws.path()).is_err());
        assert!(check_clones_dir(ws.path().parent().unwrap(), ws.path()).is_err());
        if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            assert!(check_clones_dir(Path::new(&h), ws.path()).is_err());
        }
        let open = tempfile::tempdir().unwrap();
        std::fs::set_permissions(open.path(), std::os::unix::fs::PermissionsExt::from_mode(0o777)).unwrap();
        assert!(check_clones_dir(open.path(), ws.path()).is_err());
        assert_eq!(repo_dir(Path::new("/w"), "acme/widget"), PathBuf::from("/w/acme__widget"));
    }

    /// Package S3: a network command to an HTTPS remote takes its permit
    /// before git starts (a read: maximum 0; a push: a long act whose limit
    /// is its permit's maximum); without one nothing runs. A local path
    /// reaches no network and takes none.
    #[tokio::test]
    async fn a_network_command_to_a_remote_takes_its_permit_first() {
        use crate::swarm::test_support::{waits_code, ws, Gate, PRIMARY};
        tokio::time::timeout(Duration::from_secs(60), async {
            let w = ws(Gate::NotPrimary);
            let d = tempfile::tempdir().unwrap();
            let remote = Remote { url: "https://127.0.0.1:9/acme/widget.git".into(), gh: None, gate_root: Some(w.path().to_path_buf()) };
            let e = sync_mirror(d.path(), "acme/widget", &remote).await.unwrap_err();
            assert_eq!(waits_code(&e), Some("names-other"), "{e:#}");
            let mirror = mirror_path(d.path(), "acme/widget");
            let e = push_permit(&remote, "nucleus/run-1").unwrap_err();
            assert_eq!(waits_code(&e), Some("names-other"));
            let e = remote_heads(&mirror, &remote).await.unwrap_err();
            assert_eq!(waits_code(&e), Some("names-other"), "{e:#}");
            // A remote without its gate's root is refused, and git refuses a
            // network command without a permit.
            let bare = Remote { url: "https://127.0.0.1:9/acme/widget.git".into(), gh: None, gate_root: None };
            assert!(format!("{:#}", sync_mirror(d.path(), "acme/widget", &bare).await.unwrap_err()).contains("workspace root of its send gate"));
            let e = git_command(d.path(), &[], &["fetch", "https://127.0.0.1:9/x.git"], &[]).unwrap_err();
            assert!(format!("{e:#}").contains("without a permit of the send gate"), "{e:#}");
            assert!(network_remote(&["fetch", "--quiet", "/local/mirror", "x"]).is_none(), "a local path is not network");
            assert_eq!(network_remote(&["push", "--quiet", "--force-with-lease=a:b", "https://h/x", "c"]), Some("https://h/x"));
            // With the permit or [swarm] off, git runs (and fails to connect).
            for g in [Gate::Off, PRIMARY] {
                let w = ws(g);
                let r = Remote { url: "https://127.0.0.1:9/acme/widget.git".into(), gh: None, gate_root: Some(w.path().to_path_buf()) };
                let d = tempfile::tempdir().unwrap();
                let e = sync_mirror(d.path(), "acme/widget", &r).await.unwrap_err();
                assert_eq!(waits_code(&e), None, "{g:?}: past the gate: {e:#}");
            }
            assert_eq!(PUSH_MAX, Duration::from_secs(280), "the push's limit is the long-act maximum");
        })
        .await
        .unwrap();
    }

}
