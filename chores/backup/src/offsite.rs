//! `nucleus backup offsite` — the off-site copy of the homelab's restic
//! repositories (ADR-039 amendment, 2026-11-11).
//!
//! `run` is the homelab job. A systemd timer starts it nightly as the
//! broker's registered value consumer (ADR-045 §3): a root-owned copy of
//! the binary, running as the reference's consumer OS user, never the
//! workspace user. One run:
//!
//! 1. reads its configuration file, which must be owned by root or the
//!    consumer user and not writable by anyone else, nor any directory
//!    above it ([`load_config`]); the workspace's `nucleus.toml` and `.env`
//!    are not read, so the workspace user cannot redirect the upload;
//! 2. measures the source repositories (the bytes on disk; an upper bound of
//!    what their off-site copies hold after retention). A missing source, or
//!    a total above `limit_bytes`, stops the run before anything is
//!    uploaded; a total at or above the warning level is reported;
//! 3. asks the broker for the bucket's key id and application key through
//!    the value verb ([`BrokerKeys`]). A locked broker, an unreachable store
//!    or a missing reference stops the run: there is no other source;
//! 4. for each source repository: opens its off-site repository
//!    (`<destination>/<name>`), creating it the first time with the source's
//!    chunker parameters and password; `restic copy`; then forgets the
//!    off-site snapshots whose source snapshot is gone and prunes, so the
//!    copy keeps the source's retention;
//! 5. writes the status file ([`nucleus_core::backup_offsite::Status`]):
//!    code-owned fields only. Details (repository names, restic's stderr) go
//!    to the journal.
//!
//! The key reaches restic only through the environment of its processes
//! (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`); the restic passwords
//! through `--password-file` / `--from-password-file`, read by restic.
//!
//! `report` is the workspace side: it reads the status file (here or over
//! SSH on the homelab) and applies it to `memory/backup_offsite.db`
//! ([`nucleus_core::backup_offsite::observe`]), then queues the alerts
//! through the ADR-039 alert path. Every wake of the scheduled ADR-039 job
//! runs it.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use nucleus_core::backup_offsite::{Failure, KeyRefusal, SizeCheck, SizeLevel, Status, STATUS_VERSION};
use nucleus_core::broker::secret::Secret;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;

pub const DEFAULT_CONFIG: &str = "/etc/nucleus-backup/offsite.toml";
/// systemd's `StateDirectory=nucleus-backup-offsite`.
pub const DEFAULT_STATE_DIR: &str = "/var/lib/nucleus-backup-offsite";
pub const STATUS_FILE: &str = "status.json";
const LOCK_FILE: &str = "run.lock";
const CACHE_DIR: &str = "cache";
/// 9 GB, below the provider's 10 GB free tier (decimal, as it bills).
pub const DEFAULT_LIMIT_BYTES: u64 = 9_000_000_000;
pub const DEFAULT_WARN_PERCENT: u8 = 80;
pub const DEFAULT_KEY_ID_REFERENCE: &str = "backup-offsite-key-id";
pub const DEFAULT_KEY_REFERENCE: &str = "backup-offsite-key";

/// The homelab job's configuration file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OffsiteConfig {
    /// The bucket as a restic S3 repository prefix:
    /// `s3:https://<endpoint>/<bucket>[/<prefix>]`. Each source repository
    /// goes to `<destination>/<name>`.
    pub destination: String,
    /// `s3.region` for restic, when the endpoint needs it.
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default = "default_socket")]
    pub broker_socket: PathBuf,
    /// The broker's `[[value]]` reference of the key id.
    #[serde(default = "default_key_id_reference")]
    pub key_id_reference: String,
    /// The broker's `[[value]]` reference of the application key.
    #[serde(default = "default_key_reference")]
    pub key_reference: String,
    #[serde(default = "default_limit")]
    pub limit_bytes: u64,
    /// The warning level, in percent of `limit_bytes`.
    #[serde(default = "default_warn_percent")]
    pub warn_percent: u8,
    #[serde(default = "default_restic")]
    pub restic_bin: String,
    /// `PATH` for restic (its environment is cleared).
    #[serde(default = "default_path")]
    pub path_env: String,
    /// Where the status file, the lock and restic's cache go. Default:
    /// `$STATE_DIRECTORY` (systemd), else [`DEFAULT_STATE_DIR`].
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    /// `restic prune --max-unused` for the off-site repositories.
    #[serde(default = "default_max_unused")]
    pub prune_max_unused: String,
    #[serde(rename = "repository")]
    pub repositories: Vec<SourceRepo>,
}

/// One source repository on the homelab.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRepo {
    /// The off-site repository's path under the destination
    /// (letters, digits, `-`, `_`).
    pub name: String,
    /// The local repository directory (absolute).
    pub path: PathBuf,
    /// The file that holds its restic password (absolute; read by restic).
    /// The off-site repository uses the same password.
    pub password_file: PathBuf,
}

fn default_socket() -> PathBuf {
    PathBuf::from(nucleus_core::broker::client::DEFAULT_SOCKET)
}
fn default_key_id_reference() -> String {
    DEFAULT_KEY_ID_REFERENCE.into()
}
fn default_key_reference() -> String {
    DEFAULT_KEY_REFERENCE.into()
}
fn default_limit() -> u64 {
    DEFAULT_LIMIT_BYTES
}
fn default_warn_percent() -> u8 {
    DEFAULT_WARN_PERCENT
}
fn default_restic() -> String {
    "restic".into()
}
fn default_path() -> String {
    "/usr/local/bin:/usr/bin:/bin".into()
}
fn default_max_unused() -> String {
    "10%".into()
}

fn plain(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

impl OffsiteConfig {
    pub fn parse(text: &str) -> Result<Self> {
        let c: OffsiteConfig = toml::from_str(text).context("the off-site configuration is not valid TOML")?;
        c.validate()?;
        Ok(c)
    }

    fn validate(&self) -> Result<()> {
        let d = &self.destination;
        if !d.starts_with("s3:") || d.len() <= 3 || d.chars().any(char::is_whitespace) || d.ends_with('/') {
            bail!("destination must be `s3:<endpoint>/<bucket>` without spaces or a trailing `/`");
        }
        if self.repositories.is_empty() {
            bail!("no [[repository]]");
        }
        let mut names = BTreeSet::new();
        for r in &self.repositories {
            if !r.name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) || r.name.is_empty() {
                bail!("repository name {:?}: use letters, digits, '-' and '_'", r.name);
            }
            if !names.insert(r.name.as_str()) {
                bail!("repository name {:?} is used twice", r.name);
            }
            if !r.path.is_absolute() || !r.password_file.is_absolute() {
                bail!("repository {}: path and password_file must be absolute", r.name);
            }
        }
        if !plain(&self.key_id_reference) || !plain(&self.key_reference) {
            bail!("key references may hold only letters, digits, '-', '_' and '.'");
        }
        if self.limit_bytes == 0 {
            bail!("limit_bytes must be above 0");
        }
        if !(1..=100).contains(&self.warn_percent) {
            bail!("warn_percent must be between 1 and 100");
        }
        if let Some(r) = &self.region {
            if !plain(r) {
                bail!("region may hold only letters, digits, '-', '_' and '.'");
            }
        }
        if !self.prune_max_unused.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '%' | '.')) {
            bail!("prune_max_unused is not a restic size or percentage");
        }
        Ok(())
    }

    pub fn warn_bytes(&self) -> u64 {
        ((self.limit_bytes as u128 * self.warn_percent as u128) / 100) as u64
    }

    fn destination_of(&self, r: &SourceRepo) -> String {
        format!("{}/{}", self.destination, r.name)
    }
}

/// Read the configuration file after checking that only root or this
/// process's user can change it or any directory above it.
pub fn load_config(path: &Path) -> Result<OffsiteConfig> {
    // SAFETY: getuid has no failure mode.
    let me = unsafe { libc::getuid() };
    nucleus_core::broker::allowlist::check_protected_path(path, &[0, me])
        .with_context(|| format!("the off-site configuration {} is not protected", path.display()))?;
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    OffsiteConfig::parse(&text)
}

/// The state directory: the configuration's, else systemd's
/// `$STATE_DIRECTORY`, else [`DEFAULT_STATE_DIR`].
pub fn state_dir(cfg: Option<&OffsiteConfig>) -> PathBuf {
    if let Some(d) = cfg.and_then(|c| c.state_dir.clone()) {
        return d;
    }
    std::env::var_os("STATE_DIRECTORY")
        .map(|v| PathBuf::from(v.to_string_lossy().split(':').next().unwrap_or_default().to_string()))
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_DIR))
}

/// The bucket's credentials, held only for one run.
pub struct StorageKey {
    pub id: Secret,
    pub secret: Secret,
}

/// Where the key comes from. Production: [`BrokerKeys`]; tests: a fake.
#[async_trait::async_trait]
pub trait KeySource: Send + Sync {
    async fn key(&self) -> std::result::Result<StorageKey, KeyRefusal>;
}

/// The key through the broker's value verb, as a registered consumer.
pub struct BrokerKeys {
    pub socket: PathBuf,
    pub id_reference: String,
    pub key_reference: String,
}

impl BrokerKeys {
    pub fn from_config(cfg: &OffsiteConfig) -> Self {
        Self { socket: cfg.broker_socket.clone(), id_reference: cfg.key_id_reference.clone(), key_reference: cfg.key_reference.clone() }
    }

    async fn one(&self, reference: &str) -> std::result::Result<Secret, KeyRefusal> {
        use nucleus_core::broker::{client, protocol::OutRequest};
        let uid = client::broker_uid(&self.socket).map_err(|e| {
            tracing::warn!("offsite: broker socket: {e:#}");
            KeyRefusal::BrokerUnreachable
        })?;
        let resp = client::request_to_broker(&self.socket, uid, &OutRequest::Value { reference }).await.map_err(|e| {
            tracing::warn!("offsite: broker request: {e:#}");
            KeyRefusal::BrokerUnreachable
        })?;
        match resp.value {
            Some(v) if resp.ok && !v.is_empty() => Ok(Secret::new(v)),
            Some(_) if resp.ok => Err(KeyRefusal::Missing),
            _ => {
                let code = resp.error.unwrap_or_default();
                tracing::warn!(reference, code = %code, "offsite: the broker refused the value request");
                Err(KeyRefusal::from_code(&code))
            }
        }
    }
}

#[async_trait::async_trait]
impl KeySource for BrokerKeys {
    async fn key(&self) -> std::result::Result<StorageKey, KeyRefusal> {
        let id = self.one(&self.id_reference).await?;
        let secret = self.one(&self.key_reference).await?;
        Ok(StorageKey { id, secret })
    }
}

/// Bytes of the files under `dir` (symbolic links are not followed).
pub fn dir_size(dir: &Path) -> Result<u64> {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).with_context(|| format!("reading {}", d.display()))? {
            let entry = entry?;
            let meta = entry.path().symlink_metadata()?;
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    Ok(total)
}

/// A restic invocation with a cleared environment.
struct Restic<'a> {
    cfg: &'a OffsiteConfig,
    cache: PathBuf,
    key: &'a StorageKey,
}

struct Out {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Restic<'_> {
    async fn run(&self, repo: &str, password_file: &Path, args: &[String]) -> Result<Out> {
        let mut cmd = tokio::process::Command::new(&self.cfg.restic_bin);
        cmd.env_clear()
            .env("PATH", &self.cfg.path_env)
            .env("HOME", self.cache.parent().unwrap_or(&self.cache))
            .env("AWS_ACCESS_KEY_ID", self.key.id.expose())
            .env("AWS_SECRET_ACCESS_KEY", self.key.secret.expose())
            .arg("--repo")
            .arg(repo)
            .arg("--password-file")
            .arg(password_file)
            .arg("--cache-dir")
            .arg(&self.cache)
            .args(["--retry-lock", "10m"]);
        if let Some(region) = &self.cfg.region {
            cmd.arg("--option").arg(format!("s3.region={region}"));
        }
        cmd.args(args).stdin(Stdio::null()).kill_on_drop(true);
        let out = cmd.output().await.with_context(|| format!("starting {}", self.cfg.restic_bin))?;
        Ok(Out {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

fn log_stderr(what: &str, name: &str, out: &Out) {
    for line in out.stderr.lines().filter(|l| !l.trim().is_empty()).take(20) {
        tracing::warn!(repository = name, "offsite {what}: restic: {line}");
    }
}

/// The parts of `restic snapshots --json` this job reads.
#[derive(Debug, Deserialize)]
struct Snap {
    id: String,
    #[serde(default)]
    original: Option<String>,
}

impl Snap {
    /// The snapshot this one is (a copy keeps its source's id in `original`).
    fn origin(&self) -> &str {
        self.original.as_deref().unwrap_or(&self.id)
    }
}

/// restic exit code for "the repository does not exist" (0.17 and later).
const RESTIC_NO_REPOSITORY: i32 = 10;

/// The off-site snapshots whose source snapshot is gone.
fn to_forget(source: &[Snap], offsite: &[Snap]) -> Vec<String> {
    let kept: BTreeSet<&str> = source.iter().map(Snap::origin).collect();
    offsite.iter().filter(|s| !kept.contains(s.origin())).map(|s| s.id.clone()).collect()
}

#[derive(Debug, PartialEq, Eq)]
enum RepoResult {
    Done,
    Init,
    Copy,
    Retention,
}

async fn copy_one(cfg: &OffsiteConfig, restic: &Restic<'_>, r: &SourceRepo) -> Result<RepoResult> {
    let dest = cfg.destination_of(r);
    let src = r.path.to_string_lossy().into_owned();
    let pw = r.password_file.to_string_lossy().into_owned();
    let from = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = extra.iter().map(|s| s.to_string()).collect();
        v.extend(["--from-repo".into(), src.clone(), "--from-password-file".into(), pw.clone()]);
        v
    };

    // 1. Open the off-site repository, or create it the first time.
    let probe = restic.run(&dest, &r.password_file, &["cat".into(), "config".into()]).await?;
    match probe.code {
        Some(0) => {}
        Some(RESTIC_NO_REPOSITORY) => {
            tracing::info!(repository = %r.name, "offsite: creating the off-site repository");
            let out = restic.run(&dest, &r.password_file, &from(&["init", "--copy-chunker-params"])).await?;
            if out.code != Some(0) {
                log_stderr("init", &r.name, &out);
                return Ok(RepoResult::Init);
            }
        }
        _ => {
            log_stderr("open", &r.name, &probe);
            return Ok(RepoResult::Init);
        }
    }

    // 2. Copy the snapshots the off-site repository does not have.
    let out = restic.run(&dest, &r.password_file, &from(&["copy", "--quiet"])).await?;
    if out.code != Some(0) {
        log_stderr("copy", &r.name, &out);
        return Ok(RepoResult::Copy);
    }

    // 3. Retention: forget the off-site snapshots whose source is gone.
    let snaps = |out: &Out| -> Result<Vec<Snap>> {
        if out.code != Some(0) {
            bail!("restic snapshots exited with {:?}", out.code);
        }
        Ok(serde_json::from_str(&out.stdout)?)
    };
    let source_out = restic
        .run(&src, &r.password_file, &["snapshots".into(), "--json".into(), "--no-lock".into()])
        .await?;
    let offsite_out = restic.run(&dest, &r.password_file, &["snapshots".into(), "--json".into()]).await?;
    let (source, offsite) = match (snaps(&source_out), snaps(&offsite_out)) {
        (Ok(s), Ok(o)) => (s, o),
        (s, o) => {
            tracing::warn!(repository = %r.name, "offsite retention: listing snapshots failed: {:?} / {:?}", s.err(), o.err());
            log_stderr("snapshots", &r.name, &source_out);
            log_stderr("snapshots", &r.name, &offsite_out);
            return Ok(RepoResult::Retention);
        }
    };
    if source.is_empty() {
        // Never empty the off-site copy because the source shows nothing.
        tracing::warn!(repository = %r.name, "offsite retention: the source has no snapshot; nothing forgotten");
        return Ok(RepoResult::Done);
    }
    let forget = to_forget(&source, &offsite);
    if forget.is_empty() {
        return Ok(RepoResult::Done);
    }
    let mut args: Vec<String> =
        vec!["forget".into(), "--quiet".into(), "--prune".into(), "--max-unused".into(), cfg.prune_max_unused.clone(), "--".into()];
    args.extend(forget.iter().cloned());
    let out = restic.run(&dest, &r.password_file, &args).await?;
    if out.code != Some(0) {
        log_stderr("forget", &r.name, &out);
        return Ok(RepoResult::Retention);
    }
    tracing::info!(repository = %r.name, forgotten = forget.len(), "offsite: retention applied");
    Ok(RepoResult::Done)
}

/// One run with a loaded configuration. Never returns early without a
/// status: every failure is recorded in it.
pub async fn run_with(cfg: &OffsiteConfig, keys: &dyn KeySource, state: &Path, started: DateTime<Utc>) -> Status {
    let mut st = Status {
        version: STATUS_VERSION,
        run_id: started.to_rfc3339(),
        finished_at: String::new(),
        failures: Vec::new(),
        size: None,
        repositories: cfg.repositories.len() as u32,
        copied: 0,
    };
    if let Err(e) = steps(cfg, keys, state, &mut st).await {
        tracing::error!("offsite: internal error: {e:#}");
        st.failures.push(Failure::Internal);
    }
    st.finished_at = Utc::now().to_rfc3339();
    st
}

async fn steps(cfg: &OffsiteConfig, keys: &dyn KeySource, state: &Path, st: &mut Status) -> Result<()> {
    // 1. The sources and their size.
    let mut total = 0u64;
    let mut missing = 0u32;
    for r in &cfg.repositories {
        // A restic repository has a `config` file; an unmounted disk leaves
        // an empty mount point.
        if !r.path.join("config").is_file() {
            tracing::warn!(repository = %r.name, "offsite: the source repository is missing");
            missing += 1;
            continue;
        }
        match dir_size(&r.path) {
            Ok(n) => total += n,
            Err(e) => {
                tracing::warn!(repository = %r.name, "offsite: measuring the source: {e:#}");
                missing += 1;
            }
        }
    }
    if missing > 0 {
        st.failures.push(Failure::SourceMissing { count: missing });
        return Ok(());
    }
    let size = SizeCheck { total_bytes: total, limit_bytes: cfg.limit_bytes, warn_bytes: cfg.warn_bytes() };
    st.size = Some(size);
    match size.level() {
        SizeLevel::Over => {
            tracing::error!(total, limit = cfg.limit_bytes, "offsite: the sources pass the limit; nothing uploaded");
            st.failures.push(Failure::SizeLimit);
            return Ok(());
        }
        SizeLevel::Warn => tracing::warn!(total, limit = cfg.limit_bytes, "offsite: the sources are near the limit"),
        SizeLevel::Below => {}
    }

    // 2. The key, only through the broker.
    let key = match keys.key().await {
        Ok(k) => k,
        Err(reason) => {
            tracing::error!(?reason, "offsite: no storage key; nothing uploaded");
            st.failures.push(Failure::KeyUnavailable { reason });
            return Ok(());
        }
    };

    // 3. Each repository.
    let cache = state.join(CACHE_DIR);
    std::fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
    let restic = Restic { cfg, cache, key: &key };
    let (mut init, mut copy, mut retention) = (0u32, 0u32, 0u32);
    for r in &cfg.repositories {
        match copy_one(cfg, &restic, r).await? {
            RepoResult::Done => st.copied += 1,
            RepoResult::Init => init += 1,
            RepoResult::Copy => copy += 1,
            RepoResult::Retention => retention += 1,
        }
    }
    if init > 0 {
        st.failures.push(Failure::Init { count: init });
    }
    if copy > 0 {
        st.failures.push(Failure::Copy { count: copy });
    }
    if retention > 0 {
        st.failures.push(Failure::Retention { count: retention });
    }
    Ok(())
}

/// Write the status file atomically, readable by the workspace user.
pub fn write_status(state: &Path, st: &Status) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(state)?;
    let tmp = state.join(format!(".{STATUS_FILE}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o644).open(&tmp)?;
    f.write_all(serde_json::to_string_pretty(st)?.as_bytes())?;
    f.write_all(b"\n")?;
    f.sync_all()?;
    std::fs::rename(&tmp, state.join(STATUS_FILE))?;
    Ok(())
}

/// The run lock: `None` when another run holds it.
fn lock(state: &Path) -> Result<Option<std::fs::File>> {
    std::fs::create_dir_all(state)?;
    let path = state.join(LOCK_FILE);
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e).with_context(|| format!("locking {}", path.display())),
    }
}

/// `nucleus backup offsite run`: the homelab job. Exits non-zero when the
/// run failed, so systemd shows it.
pub async fn run_job(config: &Path) -> Result<()> {
    let started = Utc::now();
    let cfg = load_config(config);
    let state = state_dir(cfg.as_ref().ok());
    let Some(_lock) = lock(&state)? else {
        // The running job writes its own status; this one writes none.
        bail!("another off-site run holds {}", state.join(LOCK_FILE).display());
    };
    let st = match &cfg {
        Ok(cfg) => run_with(cfg, &BrokerKeys::from_config(cfg), &state, started).await,
        Err(e) => {
            tracing::error!("offsite: configuration: {e:#}");
            Status {
                version: STATUS_VERSION,
                run_id: started.to_rfc3339(),
                finished_at: Utc::now().to_rfc3339(),
                failures: vec![Failure::Config],
                size: None,
                repositories: 0,
                copied: 0,
            }
        }
    };
    write_status(&state, &st)?;
    let size = st.size.map(|s| format!("{} of {}", nucleus_core::backup_offsite::bytes(s.total_bytes), nucleus_core::backup_offsite::bytes(s.limit_bytes)));
    println!(
        "offsite {}: {}/{} repositories copied, size {}{}",
        if st.ok() { "ok" } else { "FAILED" },
        st.copied,
        st.repositories,
        size.as_deref().unwrap_or("not measured"),
        if st.ok() { String::new() } else { format!(" — {}", st.reason()) }
    );
    if st.ok() { Ok(()) } else { bail!("off-site backup failed: {}", st.reason()) }
}

/// Where the workspace side reads the status file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusLocation {
    Local(PathBuf),
    /// On `host` over SSH.
    Ssh { host: String, path: String },
}

/// `[backup] offsite_status`: an absolute path, or `ssh:/absolute/path` on
/// the host of `NUCLEUS_BACKUP_REPOSITORY`.
pub fn status_location(setting: &str, repository: Option<&str>) -> Result<StatusLocation> {
    if let Some(path) = setting.strip_prefix("ssh:") {
        if !path.starts_with('/') {
            bail!("[backup] offsite_status: `ssh:` needs an absolute path");
        }
        let repo = repository.context("[backup] offsite_status uses ssh: but NUCLEUS_BACKUP_REPOSITORY is not set")?;
        let host = crate::guard::parse_sftp_repo(repo)?.host;
        return Ok(StatusLocation::Ssh { host, path: path.to_string() });
    }
    let p = PathBuf::from(setting);
    if !p.is_absolute() {
        bail!("[backup] offsite_status must be an absolute path or ssh:/absolute/path");
    }
    Ok(StatusLocation::Local(p))
}

/// The status file's text; `None` when there is none yet.
pub async fn read_status_text(loc: &StatusLocation, connect_timeout_secs: u32) -> Result<Option<String>> {
    match loc {
        StatusLocation::Local(p) => match std::fs::read_to_string(p) {
            Ok(t) => Ok(Some(t)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
        },
        StatusLocation::Ssh { host, path } => {
            let remote = format!("test ! -e {q} || cat -- {q}", q = crate::guard::shell_quote(path));
            let mut cmd = tokio::process::Command::new("ssh");
            cmd.args(["-o", "BatchMode=yes", "-o", &format!("ConnectTimeout={connect_timeout_secs}"), "--", host])
                .arg(remote)
                .stdin(Stdio::null())
                .kill_on_drop(true);
            let limit = std::time::Duration::from_secs(u64::from(connect_timeout_secs) + 30);
            let out = tokio::time::timeout(limit, cmd.output()).await.context("ssh did not finish in time")??;
            if !out.status.success() {
                bail!("ssh exited with {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim());
            }
            let text = String::from_utf8(out.stdout).context("the status file is not UTF-8")?;
            Ok(if text.trim().is_empty() { None } else { Some(text) })
        }
    }
}

/// The workspace side: read the status, update the items, queue the
/// alerts. A status that cannot be read still lets the overdue check run.
pub async fn report(ws: &Path, loc: &StatusLocation, cfg: &nucleus_core::config::BackupConfig, alerts: &crate::Alerts, now: DateTime<Utc>) -> Result<usize> {
    let status = match read_status_text(loc, cfg.ssh_connect_timeout_secs).await {
        Ok(Some(t)) => match Status::parse(&t) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!("offsite report: {e:#}");
                None
            }
        },
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("offsite report: reading the status: {e:#}");
            None
        }
    };
    let pool = nucleus_core::backup_offsite::open(ws).await?;
    let out = nucleus_core::backup_offsite::observe(&pool, status.as_ref(), now, chrono::Duration::hours(cfg.offsite_overdue_hours.max(1))).await;
    pool.close().await;
    let mut queued = 0;
    for a in out? {
        if crate::notify(ws, alerts, &a.source, &a.text).await? {
            queued += 1;
        }
    }
    Ok(queued)
}

#[cfg(test)]
mod tests;
