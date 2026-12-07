//! `nucleus backup offsite` — the off-site copy of the homelab's restic
//! repositories (ADR-039 amendment, 2026-11-11).
//!
//! `run` is the homelab job. A systemd timer starts it nightly: a
//! root-owned copy of the binary, running as root or a dedicated OS user,
//! never the workspace user. One run:
//!
//! 1. reads its configuration file, which must be owned by root or the
//!    consumer user and not writable by anyone else, nor any directory
//!    above it ([`load_config`]); the workspace's `nucleus.toml` and `.env`
//!    are not read, so the workspace user cannot redirect the upload.
//!    `restic_bin` must be an absolute path that only root can change;
//! 2. checks each source repository without writing to it (restic
//!    `--no-lock`, so no lock file ever lands in a source repository and
//!    the ADR-039 backup is never blocked by this job): it exists, its
//!    `config` id is the one recorded at the last good run, it lists at
//!    least one snapshot, every snapshot file is readable, no snapshot is
//!    dated in the future, and it did not lose the newest recorded snapshot
//!    or more than half of the recorded ones ([`verify_source`]). Any of
//!    these stops the run before anything is uploaded or pruned;
//! 3. reads the bucket's key id and application key from the key file
//!    ([`KeyFile`]): by default the systemd credential
//!    `backup-offsite-key` (`LoadCredential=`, so the source file stays
//!    root-only and the job sees a copy only it can read). A missing file, a
//!    file others can read or change, or an invalid one stops the run;
//! 4. reads the bucket's real usage from the provider with that key
//!    ([`s3::bucket_usage`]: every object version, unfinished uploads),
//!    opens each off-site repository (`<destination>/<name>`) and estimates
//!    what the copy uploads (the source data of the snapshots it lacks). The
//!    stored bytes plus the estimate above `limit_bytes` stop the run before
//!    anything is uploaded; at or above the warning level it is reported;
//! 5. for each source repository: creates the off-site repository the first
//!    time (never again once it was created: the record in the state
//!    directory turns a missing `config` into a failure), `restic copy
//!    --no-lock`, then the off-site repository's own age-based retention
//!    (`forget --keep-daily/weekly/monthly --prune`, repacking at most what
//!    stays under the limit). The off-site retention never looks at what the
//!    source still holds, so a source that loses snapshots cannot delete
//!    them off-site;
//! 6. writes the status file ([`nucleus_core::backup_offsite::Status`]):
//!    code-owned fields only. Details (repository names, restic's stderr) go
//!    to the journal.
//!
//! The key reaches restic only through the environment of its processes
//! that talk to the bucket (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`),
//! and the job's own usage requests only through their signature; the
//! restic passwords through `--password-file` / `--from-password-file`, read
//! by restic.
//!
//! `report` is the workspace side: it reads the status file (here or over
//! SSH on the homelab) and applies it to `memory/backup_offsite.db`
//! ([`nucleus_core::backup_offsite::observe`]), then queues the alerts
//! through the ADR-039 alert path. Every wake of the scheduled ADR-039 job
//! runs it.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, Utc};
use nucleus_core::backup_offsite::{Failure, KeyRefusal, SizeCheck, SizeLevel, Status, STATUS_VERSION};
use nucleus_core::secret::Secret;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;

pub mod s3;

pub const DEFAULT_CONFIG: &str = nucleus_core::backup_offsite::DEFAULT_CONFIG;
/// systemd's `StateDirectory=nucleus-backup-offsite`.
pub const DEFAULT_STATE_DIR: &str = "/var/lib/nucleus-backup-offsite";
pub const STATUS_FILE: &str = "status.json";
const LOCK_FILE: &str = "run.lock";
const CACHE_DIR: &str = "cache";
/// Per-repository records: `<name>.source.json` (the accepted source) and
/// `<name>.offsite.json` (the off-site repository was created).
pub const RECORDS_DIR: &str = "repositories";
/// 9 GB, below the provider's 10 GB free tier (decimal, as it bills).
pub const DEFAULT_LIMIT_BYTES: u64 = 9_000_000_000;
pub const DEFAULT_WARN_PERCENT: u8 = 80;
/// The systemd credential that holds the storage key
/// (`LoadCredential=backup-offsite-key:<file>` in the unit).
pub const KEY_CREDENTIAL: &str = "backup-offsite-key";
pub const DEFAULT_RESTIC: &str = "/usr/bin/restic";
/// Bytes kept free of repacking for the index and snapshot files a prune
/// and a copy write.
const METADATA_RESERVE: u64 = 4_000_000;

/// The homelab job's configuration file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OffsiteConfig {
    /// The bucket as a restic S3 repository prefix:
    /// `s3:https://<endpoint>/<bucket>[/<prefix>]`. Each source repository
    /// goes to `<destination>/<name>`.
    pub destination: String,
    /// `s3.region` for restic and the usage requests' signature (default
    /// `us-east-1`).
    #[serde(default)]
    pub region: Option<String>,
    /// The key file (absolute). Default: the systemd credential
    /// [`KEY_CREDENTIAL`] under `$CREDENTIALS_DIRECTORY`.
    #[serde(default)]
    pub key_file: Option<PathBuf>,
    /// The limit of the bucket's usage (all versions, unfinished uploads)
    /// plus one run's upload.
    #[serde(default = "default_limit")]
    pub limit_bytes: u64,
    /// The warning level, in percent of `limit_bytes`.
    #[serde(default = "default_warn_percent")]
    pub warn_percent: u8,
    /// restic, as an absolute path that only root can change (it receives
    /// the key).
    #[serde(default = "default_restic")]
    pub restic_bin: PathBuf,
    /// `PATH` for restic (its environment is cleared).
    #[serde(default = "default_path")]
    pub path_env: String,
    /// Where the status file, the lock, the records and restic's cache go.
    /// Default: `$STATE_DIRECTORY` (systemd), else [`DEFAULT_STATE_DIR`].
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    /// `restic prune --max-unused` for the off-site repositories.
    #[serde(default = "default_max_unused")]
    pub prune_max_unused: String,
    /// The off-site repositories' own retention.
    #[serde(default)]
    pub retention: Retention,
    /// The listing page size of the usage requests (tests use a small one).
    #[serde(default = "default_page")]
    pub list_page_size: u32,
    #[serde(rename = "repository")]
    pub repositories: Vec<SourceRepo>,
}

/// The off-site retention: restic's `--keep-*`, by snapshot time, per host
/// and paths. Independent of what the source still holds.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Retention {
    #[serde(default = "default_keep_daily")]
    pub keep_daily: u32,
    #[serde(default = "default_keep_weekly")]
    pub keep_weekly: u32,
    #[serde(default = "default_keep_monthly")]
    pub keep_monthly: u32,
}

impl Default for Retention {
    fn default() -> Self {
        Retention { keep_daily: default_keep_daily(), keep_weekly: default_keep_weekly(), keep_monthly: default_keep_monthly() }
    }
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

fn default_limit() -> u64 {
    DEFAULT_LIMIT_BYTES
}
fn default_warn_percent() -> u8 {
    DEFAULT_WARN_PERCENT
}
fn default_restic() -> PathBuf {
    PathBuf::from(DEFAULT_RESTIC)
}
fn default_path() -> String {
    "/usr/local/bin:/usr/bin:/bin".into()
}
fn default_max_unused() -> String {
    "5%".into()
}
fn default_page() -> u32 {
    1000
}
// The ADR-039 repository's own defaults ([backup] keep_*).
fn default_keep_daily() -> u32 {
    7
}
fn default_keep_weekly() -> u32 {
    4
}
fn default_keep_monthly() -> u32 {
    12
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
        s3::Endpoint::parse(d)?;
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
        if self.key_file.as_ref().is_some_and(|p| !p.is_absolute()) {
            bail!("key_file must be an absolute path");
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
        if self.prune_max_unused.is_empty() || !self.prune_max_unused.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '%' | '.')) {
            bail!("prune_max_unused is not a restic size or percentage");
        }
        if !self.restic_bin.is_absolute() {
            bail!("restic_bin must be an absolute path");
        }
        let k = self.retention;
        if k.keep_daily == 0 && k.keep_weekly == 0 && k.keep_monthly == 0 {
            bail!("[retention] must keep something");
        }
        if self.list_page_size == 0 {
            bail!("list_page_size must be above 0");
        }
        Ok(())
    }

    pub fn warn_bytes(&self) -> u64 {
        ((self.limit_bytes as u128 * self.warn_percent as u128) / 100) as u64
    }

    fn destination_of(&self, r: &SourceRepo) -> String {
        format!("{}/{}", self.destination, r.name)
    }

    fn region(&self) -> &str {
        self.region.as_deref().unwrap_or("us-east-1")
    }
}

/// Read the configuration file after checking that only root or this
/// process's user can change it or any directory above it.
pub fn load_config(path: &Path) -> Result<OffsiteConfig> {
    // SAFETY: getuid has no failure mode.
    let me = unsafe { libc::getuid() };
    nucleus_core::protected_path::check_protected_path(path, &[0, me])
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

/// Where the key comes from. Production: [`KeyFile`]; tests: a fake.
#[async_trait::async_trait]
pub trait KeySource: Send + Sync {
    async fn key(&self) -> std::result::Result<StorageKey, KeyRefusal>;
}

/// The key from a TOML file with two keys, `key_id` and `application_key`.
/// The file and every directory above it must be owned by root or this
/// process's user and not writable by others, and the file must not be
/// readable by group or others. With systemd's `LoadCredential=` the copy
/// under `$CREDENTIALS_DIRECTORY` meets this while the source file stays
/// root-only.
pub struct KeyFile {
    /// `None`: no `key_file` and no `$CREDENTIALS_DIRECTORY`.
    pub path: Option<PathBuf>,
    /// Trusted owners of the file and its directories.
    pub owners: Vec<u32>,
}

/// The key file's path: `key_file` from the configuration, else
/// [`KEY_CREDENTIAL`] under `credentials_dir` (systemd's
/// `$CREDENTIALS_DIRECTORY`).
pub fn key_file_path(configured: Option<&Path>, credentials_dir: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    configured
        .map(Path::to_path_buf)
        .or_else(|| credentials_dir.filter(|d| !d.is_empty()).map(|d| PathBuf::from(d).join(KEY_CREDENTIAL)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFileContent {
    key_id: Secret,
    application_key: Secret,
}

impl KeyFile {
    pub fn from_config(cfg: &OffsiteConfig) -> Self {
        // SAFETY: getuid has no failure mode.
        let me = unsafe { libc::getuid() };
        let credentials = std::env::var_os("CREDENTIALS_DIRECTORY");
        Self { path: key_file_path(cfg.key_file.as_deref(), credentials.as_deref()), owners: vec![0, me] }
    }

    /// Read and check the file. Logs only the path and the reason, never
    /// the file's text (a TOML error message can quote it).
    pub fn read(&self) -> std::result::Result<StorageKey, KeyRefusal> {
        use std::os::unix::fs::MetadataExt;
        let Some(path) = &self.path else {
            tracing::warn!("offsite: no key_file and no systemd credentials directory");
            return Err(KeyRefusal::Missing);
        };
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(path = %path.display(), "offsite: the key file does not exist");
                return Err(KeyRefusal::Missing);
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), "offsite: the key file cannot be read: {e}");
                return Err(KeyRefusal::Other);
            }
        };
        if let Err(e) = nucleus_core::protected_path::check_protected_path(path, &self.owners) {
            tracing::warn!(path = %path.display(), "offsite: the key file is not protected: {e:#}");
            return Err(KeyRefusal::Unprotected);
        }
        if meta.mode() & 0o077 != 0 {
            tracing::warn!(path = %path.display(), "offsite: the key file is readable by group or others");
            return Err(KeyRefusal::Unprotected);
        }
        let text = match std::fs::read_to_string(path) {
            Ok(t) => Secret::new(t),
            Err(e) => {
                tracing::warn!(path = %path.display(), "offsite: the key file cannot be read: {e}");
                return Err(KeyRefusal::Other);
            }
        };
        let content: KeyFileContent = toml::from_str(text.expose()).map_err(|_| {
            tracing::warn!(path = %path.display(), "offsite: the key file is not TOML with exactly key_id and application_key");
            KeyRefusal::Malformed
        })?;
        if content.key_id.is_empty() || content.application_key.is_empty() {
            tracing::warn!(path = %path.display(), "offsite: the key file has an empty value");
            return Err(KeyRefusal::Malformed);
        }
        Ok(StorageKey { id: content.key_id, secret: content.application_key })
    }
}

#[async_trait::async_trait]
impl KeySource for KeyFile {
    async fn key(&self) -> std::result::Result<StorageKey, KeyRefusal> {
        self.read()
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
    /// Only the processes that talk to the bucket get it.
    key: Option<&'a StorageKey>,
}

struct Out {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Out {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

impl Restic<'_> {
    /// restic against the bucket (`repo` is an off-site repository): the
    /// key in its environment, the job's cache, `--retry-lock`.
    async fn offsite(&self, repo: &str, password_file: &Path, args: &[String]) -> Result<Out> {
        let key = self.key.context("no key for an off-site command")?;
        let mut pre: Vec<String> = vec!["--repo".into(), repo.into(), "--password-file".into(), password_file.to_string_lossy().into_owned()];
        pre.extend(["--cache-dir".into(), self.cache.to_string_lossy().into_owned(), "--retry-lock".into(), "10m".into()]);
        pre.extend(["--option".into(), format!("s3.region={}", self.cfg.region())]);
        self.exec(&pre, args, Some(key)).await
    }

    /// restic reading a source repository: no key, no cache, no lock (the
    /// source is never written).
    async fn source(&self, r: &SourceRepo, args: &[String]) -> Result<Out> {
        let pre: Vec<String> = vec![
            "--repo".into(),
            r.path.to_string_lossy().into_owned(),
            "--password-file".into(),
            r.password_file.to_string_lossy().into_owned(),
            "--no-lock".into(),
            "--no-cache".into(),
            "--quiet".into(),
        ];
        self.exec(&pre, args, None).await
    }

    async fn exec(&self, pre: &[String], args: &[String], key: Option<&StorageKey>) -> Result<Out> {
        let mut cmd = tokio::process::Command::new(&self.cfg.restic_bin);
        cmd.env_clear().env("PATH", &self.cfg.path_env).env("HOME", self.cache.parent().unwrap_or(&self.cache));
        if let Some(k) = key {
            cmd.env("AWS_ACCESS_KEY_ID", k.id.expose()).env("AWS_SECRET_ACCESS_KEY", k.secret.expose());
        }
        cmd.args(pre).args(args).stdin(Stdio::null()).kill_on_drop(true);
        let out = cmd.output().await.with_context(|| format!("starting {}", self.cfg.restic_bin.display()))?;
        Ok(Out {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    /// restic's stderr to the journal, without the key (restic does not
    /// print it; this keeps it so).
    fn log_stderr(&self, what: &str, name: &str, out: &Out) {
        for line in out.stderr.lines().filter(|l| !l.trim().is_empty()).take(20) {
            let mut line = line.to_string();
            if let Some(k) = self.key {
                for s in [k.id.expose(), k.secret.expose()] {
                    if !s.is_empty() {
                        line = line.replace(s, "[key]");
                    }
                }
            }
            tracing::warn!(repository = name, "offsite {what}: restic: {line}");
        }
    }
}

/// The parts of `restic snapshots --json` this job reads.
#[derive(Debug, Clone, Deserialize)]
struct Snap {
    id: String,
    time: DateTime<FixedOffset>,
    #[serde(default)]
    original: Option<String>,
}

impl Snap {
    /// The snapshot this one is (a copy keeps its source's id in `original`).
    fn origin(&self) -> &str {
        self.original.as_deref().unwrap_or(&self.id)
    }
}

/// The parts of `restic cat config` this job reads.
#[derive(Debug, Deserialize)]
struct RepoConfig {
    id: String,
}

/// restic exit code for "the repository does not exist" (0.17 and later).
const RESTIC_NO_REPOSITORY: i32 = 10;
/// restic exit code for a wrong password (0.17 and later).
const RESTIC_WRONG_PASSWORD: i32 = 12;

/// The accepted state of a source at the last good run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRecord {
    /// The repository's `config` id: it changes when the repository is
    /// re-initialised or replaced.
    pub config_id: String,
    /// The snapshot ids it listed.
    pub snapshots: Vec<String>,
    /// The newest of them (by time). A source's retention never forgets it.
    pub newest: String,
}

/// The off-site repository was created (or found) with this `config` id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OffsiteRecord {
    pub config_id: String,
}

fn record_path(state: &Path, name: &str, kind: &str) -> PathBuf {
    state.join(RECORDS_DIR).join(format!("{name}.{kind}.json"))
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(serde_json::from_str(&t).with_context(|| format!("{} is not valid", path.display()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_record<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = path.parent().context("a record without a directory")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let tmp = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(serde_json::to_string_pretty(value)?.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Why a source is not accepted (journal only; the status counts them).
#[derive(Debug, PartialEq, Eq)]
enum SourceProblem {
    Unreadable,
    Replaced,
    Empty,
    FutureSnapshot,
    LostNewest,
    LostMany { lost: usize, of: usize },
}

/// A source that passed [`verify_source`].
struct VerifiedSource {
    record: SourceRecord,
    snapshots: Vec<Snap>,
}

/// Check a source against its record, reading it without a lock. `Err` is a
/// job error; `Ok(Err(_))` a source that must not be copied or pruned.
async fn verify_source(restic: &Restic<'_>, r: &SourceRepo, record: Option<&SourceRecord>, now: DateTime<Utc>) -> Result<std::result::Result<VerifiedSource, SourceProblem>> {
    let out = restic.source(r, &["cat".into(), "config".into()]).await?;
    let config: RepoConfig = match (out.ok(), serde_json::from_str(&out.stdout)) {
        (true, Ok(c)) => c,
        _ => {
            restic.log_stderr("source config", &r.name, &out);
            return Ok(Err(SourceProblem::Unreadable));
        }
    };
    let out = restic.source(r, &["snapshots".into(), "--json".into()]).await?;
    // restic skips a snapshot file it cannot read with exit 0 and an
    // `Ignoring "<id>"` line: any stderr output fails the source.
    let snapshots: Vec<Snap> = match (out.ok() && out.stderr.trim().is_empty(), serde_json::from_str(&out.stdout)) {
        (true, Ok(s)) => s,
        _ => {
            restic.log_stderr("source snapshots", &r.name, &out);
            return Ok(Err(SourceProblem::Unreadable));
        }
    };
    if let Some(rec) = record {
        if rec.config_id != config.id {
            return Ok(Err(SourceProblem::Replaced));
        }
    }
    let Some(newest) = snapshots.iter().max_by_key(|s| s.time) else {
        return Ok(Err(SourceProblem::Empty));
    };
    if newest.time.with_timezone(&Utc) > now + chrono::Duration::days(1) {
        return Ok(Err(SourceProblem::FutureSnapshot));
    }
    let ids: BTreeSet<&str> = snapshots.iter().map(|s| s.id.as_str()).collect();
    if let Some(rec) = record {
        if !ids.contains(rec.newest.as_str()) {
            return Ok(Err(SourceProblem::LostNewest));
        }
        let lost = rec.snapshots.iter().filter(|id| !ids.contains(id.as_str())).count();
        if lost * 2 > rec.snapshots.len() {
            return Ok(Err(SourceProblem::LostMany { lost, of: rec.snapshots.len() }));
        }
    }
    let record = SourceRecord { config_id: config.id, snapshots: snapshots.iter().map(|s| s.id.clone()).collect(), newest: newest.id.clone() };
    Ok(Ok(VerifiedSource { record, snapshots }))
}

/// One source repository's plan, made before anything is uploaded.
struct Plan<'a> {
    repo: &'a SourceRepo,
    /// The off-site repository does not exist yet (and never did).
    create: bool,
    /// An upper bound of what its copy uploads.
    upload: u64,
}

/// Why a repository's plan failed (counted into the status).
enum PlanFailure {
    Unreachable,
    Init,
    Source,
}

/// An upper bound of the copy's upload: the stored size of the source data
/// of the snapshots the off-site repository lacks (deduplicated among them;
/// blobs it already holds are counted again), plus a margin for pack
/// headers, the index and the snapshot files.
async fn upload_estimate(restic: &Restic<'_>, r: &SourceRepo, pending: &[&Snap]) -> Result<Option<u64>> {
    if pending.is_empty() {
        return Ok(Some(0));
    }
    #[derive(Deserialize)]
    struct Stats {
        total_size: u64,
    }
    let mut args: Vec<String> = vec!["stats".into(), "--mode".into(), "raw-data".into(), "--json".into(), "--".into()];
    args.extend(pending.iter().map(|s| s.id.clone()));
    let out = restic.source(r, &args).await?;
    match (out.ok(), serde_json::from_str::<Stats>(&out.stdout)) {
        (true, Ok(s)) => Ok(Some(s.total_size.saturating_add(s.total_size / 50).saturating_add(1_000_000))),
        _ => {
            restic.log_stderr("source stats", &r.name, &out);
            Ok(None)
        }
    }
}

async fn plan_one<'a>(cfg: &OffsiteConfig, restic: &Restic<'_>, state: &Path, r: &'a SourceRepo, source: &VerifiedSource) -> Result<std::result::Result<Plan<'a>, PlanFailure>> {
    let dest = cfg.destination_of(r);
    let created: Option<OffsiteRecord> = read_record(&record_path(state, &r.name, "offsite"))?;
    let probe = restic.offsite(&dest, &r.password_file, &["--no-lock".into(), "cat".into(), "config".into()]).await?;
    let create = match probe.code {
        Some(0) => {
            let Ok(c) = serde_json::from_str::<RepoConfig>(&probe.stdout) else {
                restic.log_stderr("open", &r.name, &probe);
                return Ok(Err(PlanFailure::Init));
            };
            match &created {
                Some(rec) if rec.config_id != c.id => {
                    tracing::error!(repository = %r.name, "offsite: the off-site repository's config id changed since it was created; not touched");
                    return Ok(Err(PlanFailure::Init));
                }
                Some(_) => {}
                None => write_record(&record_path(state, &r.name, "offsite"), &OffsiteRecord { config_id: c.id })?,
            }
            false
        }
        Some(RESTIC_NO_REPOSITORY) if created.is_some() => {
            // Created before, and its `config` is gone: an init would write a
            // new config and key next to the old data.
            tracing::error!(repository = %r.name, "offsite: the off-site repository was created before and its config is missing; not re-created");
            return Ok(Err(PlanFailure::Init));
        }
        Some(RESTIC_NO_REPOSITORY) => true,
        Some(RESTIC_WRONG_PASSWORD) => {
            restic.log_stderr("open", &r.name, &probe);
            return Ok(Err(PlanFailure::Init));
        }
        _ => {
            restic.log_stderr("open", &r.name, &probe);
            return Ok(Err(PlanFailure::Unreachable));
        }
    };
    let have: BTreeSet<String> = if create {
        BTreeSet::new()
    } else {
        // `--no-lock`: a listing needs no lock file in the bucket (the run
        // lock keeps this job's own writes apart).
        let out = restic.offsite(&dest, &r.password_file, &["--no-lock".into(), "snapshots".into(), "--json".into()]).await?;
        match (out.ok(), serde_json::from_str::<Vec<Snap>>(&out.stdout)) {
            (true, Ok(s)) => s.iter().map(|s| s.origin().to_string()).collect(),
            _ => {
                restic.log_stderr("off-site snapshots", &r.name, &out);
                return Ok(Err(PlanFailure::Unreachable));
            }
        }
    };
    let pending: Vec<&Snap> = source.snapshots.iter().filter(|s| !have.contains(s.origin())).collect();
    let Some(upload) = upload_estimate(restic, r, &pending).await? else {
        return Ok(Err(PlanFailure::Source));
    };
    Ok(Ok(Plan { repo: r, create, upload }))
}

/// What happened to one repository in the upload phase.
#[derive(Debug, PartialEq, Eq)]
enum RepoResult {
    Done,
    Init,
    Copy,
    Retention,
}

/// Create (the first time) and copy one repository.
async fn copy_one(cfg: &OffsiteConfig, restic: &Restic<'_>, state: &Path, plan: &Plan<'_>) -> Result<RepoResult> {
    let r = plan.repo;
    let dest = cfg.destination_of(r);
    let from = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = extra.iter().map(|s| s.to_string()).collect();
        v.extend([
            "--from-repo".into(),
            r.path.to_string_lossy().into_owned(),
            "--from-password-file".into(),
            r.password_file.to_string_lossy().into_owned(),
        ]);
        v
    };

    // 1. Create the off-site repository the first time, and record it.
    if plan.create {
        tracing::info!(repository = %r.name, "offsite: creating the off-site repository");
        let out = restic.offsite(&dest, &r.password_file, &from(&["--no-lock", "init", "--copy-chunker-params"])).await?;
        if !out.ok() {
            restic.log_stderr("init", &r.name, &out);
            return Ok(RepoResult::Init);
        }
        let probe = restic.offsite(&dest, &r.password_file, &["--no-lock".into(), "cat".into(), "config".into()]).await?;
        let Ok(c) = serde_json::from_str::<RepoConfig>(&probe.stdout) else {
            restic.log_stderr("open", &r.name, &probe);
            return Ok(RepoResult::Init);
        };
        write_record(&record_path(state, &r.name, "offsite"), &OffsiteRecord { config_id: c.id })?;
    }

    // 2. Copy the snapshots the off-site repository lacks. `--no-lock`: the
    // source is read without a lock file (the job's own run lock keeps its
    // off-site writes apart).
    let out = restic.offsite(&dest, &r.password_file, &from(&["--no-lock", "copy", "--quiet"])).await?;
    if !out.ok() || !out.stderr.trim().is_empty() {
        restic.log_stderr("copy", &r.name, &out);
        return Ok(RepoResult::Copy);
    }
    Ok(RepoResult::Done)
}

/// The off-site repository's own retention, repacking at most `room` bytes.
async fn retain_one(cfg: &OffsiteConfig, restic: &Restic<'_>, r: &SourceRepo, room: u64) -> Result<RepoResult> {
    let dest = cfg.destination_of(r);
    let k = cfg.retention;
    let args: Vec<String> = vec![
        "forget".into(),
        "--quiet".into(),
        "--keep-daily".into(),
        k.keep_daily.to_string(),
        "--keep-weekly".into(),
        k.keep_weekly.to_string(),
        "--keep-monthly".into(),
        k.keep_monthly.to_string(),
        "--prune".into(),
        "--max-unused".into(),
        cfg.prune_max_unused.clone(),
        "--max-repack-size".into(),
        room.to_string(),
    ];
    let out = restic.offsite(&dest, &r.password_file, &args).await?;
    if !out.ok() {
        restic.log_stderr("forget", &r.name, &out);
        return Ok(RepoResult::Retention);
    }
    tracing::info!(repository = %r.name, repack_limit = room, "offsite: retention applied");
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
        if !st.failures.contains(&Failure::Internal) {
            st.failures.push(Failure::Internal);
        }
    }
    st.finished_at = Utc::now().to_rfc3339();
    st
}

/// The bucket's usage (`None` when the provider could not be read).
async fn bucket_total(cfg: &OffsiteConfig, key: &StorageKey) -> Result<Option<u64>> {
    let endpoint = s3::Endpoint::parse(&cfg.destination)?;
    let creds = s3::Credentials { id: key.id.expose(), secret: key.secret.expose(), region: cfg.region() };
    Ok(match s3::bucket_usage(&endpoint, &creds, cfg.list_page_size).await {
        Ok(u) => {
            tracing::info!(versions = u.versions, uploads = u.uploads, "offsite: bucket usage");
            Some(u.total())
        }
        Err(e) => {
            tracing::error!("offsite: reading the bucket's usage: {e:#}");
            None
        }
    })
}

async fn steps(cfg: &OffsiteConfig, keys: &dyn KeySource, state: &Path, st: &mut Status) -> Result<()> {
    // 0. restic receives the key: only root may be able to change it.
    if let Err(e) = nucleus_core::protected_path::check_protected_path(&cfg.restic_bin, &[0]) {
        tracing::error!("offsite: restic_bin {} is not protected: {e:#}", cfg.restic_bin.display());
        st.failures.push(Failure::Config);
        return Ok(());
    }

    // 1. The sources exist (an unmounted disk leaves an empty mount point).
    let missing = cfg.repositories.iter().filter(|r| !r.path.join("config").is_file()).inspect(|r| tracing::warn!(repository = %r.name, "offsite: the source repository is missing")).count();
    if missing > 0 {
        st.failures.push(Failure::SourceMissing { count: missing as u32 });
        return Ok(());
    }

    // 2. Each source is the one accepted before, readable and complete,
    // read without a lock and without the key.
    let cache = state.join(CACHE_DIR);
    std::fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
    let reader = Restic { cfg, cache: cache.clone(), key: None };
    let now = Utc::now();
    let mut verified = Vec::new();
    let mut changed = 0u32;
    for r in &cfg.repositories {
        let record: Option<SourceRecord> = read_record(&record_path(state, &r.name, "source"))?;
        match verify_source(&reader, r, record.as_ref(), now).await? {
            Ok(v) => verified.push((r, v)),
            Err(problem) => {
                tracing::error!(repository = %r.name, ?problem, "offsite: the source is not the one accepted before; nothing uploaded or pruned");
                changed += 1;
            }
        }
    }
    if changed > 0 {
        st.failures.push(Failure::SourceChanged { count: changed });
        return Ok(());
    }
    // Each source as seen now is the one the next run compares with, even
    // when this run stops later (a week without a copy must not make the
    // source's own retention look like a loss).
    for (r, v) in &verified {
        write_record(&record_path(state, &r.name, "source"), &v.record)?;
    }

    // 3. The key, only from the key file.
    let key = match keys.key().await {
        Ok(k) => k,
        Err(reason) => {
            tracing::error!(?reason, "offsite: no storage key; nothing uploaded");
            st.failures.push(Failure::KeyUnavailable { reason });
            return Ok(());
        }
    };
    let restic = Restic { cfg, cache, key: Some(&key) };

    // 4. What the bucket holds, and what each copy would add.
    let Some(stored) = bucket_total(cfg, &key).await? else {
        st.failures.push(Failure::Unreachable);
        return Ok(());
    };
    let mut plans = Vec::new();
    let (mut unreachable, mut init, mut source) = (0u32, 0u32, 0u32);
    for (r, v) in &verified {
        match plan_one(cfg, &restic, state, r, v).await? {
            Ok(p) => plans.push(p),
            Err(PlanFailure::Unreachable) => unreachable += 1,
            Err(PlanFailure::Init) => init += 1,
            Err(PlanFailure::Source) => source += 1,
        }
    }
    if unreachable > 0 {
        st.failures.push(Failure::Unreachable);
    }
    if init > 0 {
        st.failures.push(Failure::Init { count: init });
    }
    if source > 0 {
        st.failures.push(Failure::SourceChanged { count: source });
    }
    if !st.failures.is_empty() {
        // Without every repository's estimate the upload has no bound.
        return Ok(());
    }
    let upload = plans.iter().fold(0u64, |a, p| a.saturating_add(p.upload));
    let size = SizeCheck { stored_bytes: stored, upload_bytes: upload, total_bytes: stored.saturating_add(upload), limit_bytes: cfg.limit_bytes, warn_bytes: cfg.warn_bytes() };
    st.size = Some(size);
    match size.level() {
        SizeLevel::Over => {
            tracing::error!(stored, upload, limit = cfg.limit_bytes, "offsite: the bucket's usage plus the upload passes the limit; nothing uploaded");
            st.failures.push(Failure::SizeLimit);
            return Ok(());
        }
        SizeLevel::Warn => tracing::warn!(stored, upload, limit = cfg.limit_bytes, "offsite: the bucket is near the limit"),
        SizeLevel::Below => {}
    }

    // 5. Each repository: create, copy, retention. A job error in one
    // repository is counted and the others go on.
    let (mut copy, mut retention, mut internal) = (0u32, 0u32, false);
    for (i, plan) in plans.iter().enumerate() {
        let later: u64 = plans[i + 1..].iter().fold(0u64, |a, p| a.saturating_add(p.upload));
        let result = match copy_one(cfg, &restic, state, plan).await {
            Ok(RepoResult::Done) => {
                // What a prune may repack: the room left under the limit
                // after the bucket's present usage and the later copies.
                match bucket_total(cfg, &key).await {
                    Ok(Some(now)) => {
                        let room = cfg.limit_bytes.saturating_sub(now).saturating_sub(later).saturating_sub(METADATA_RESERVE);
                        retain_one(cfg, &restic, plan.repo, room).await
                    }
                    Ok(None) => Ok(RepoResult::Retention),
                    Err(e) => Err(e),
                }
            }
            other => other,
        };
        match result {
            Ok(RepoResult::Done) => st.copied += 1,
            Ok(RepoResult::Init) => init += 1,
            Ok(RepoResult::Copy) => copy += 1,
            Ok(RepoResult::Retention) => retention += 1,
            Err(e) => {
                tracing::error!(repository = %plan.repo.name, "offsite: internal error: {e:#}");
                internal = true;
            }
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
    if internal {
        st.failures.push(Failure::Internal);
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
    run_job_with(config, None, &|cfg| Box::new(KeyFile::from_config(cfg))).await.map(|_| ())
}

/// [`run_job`] with the state directory (when the configuration gives
/// none) and the key source chosen by the caller (tests).
async fn run_job_with(config: &Path, default_state: Option<&Path>, keys: &(dyn Fn(&OffsiteConfig) -> Box<dyn KeySource> + Sync)) -> Result<Status> {
    let started = Utc::now();
    let cfg = load_config(config);
    let state = match (cfg.as_ref().ok().and_then(|c| c.state_dir.clone()), default_state) {
        (Some(d), _) => d,
        (None, Some(d)) => d.to_path_buf(),
        (None, None) => state_dir(None),
    };
    let Some(_lock) = lock(&state)? else {
        // The running job writes its own status; this one writes none.
        bail!("another off-site run holds {}", state.join(LOCK_FILE).display());
    };
    let st = match &cfg {
        Ok(cfg) => run_with(cfg, keys(cfg).as_ref(), &state, started).await,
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
    if st.ok() { Ok(st) } else { bail!("off-site backup failed: {}", st.reason()) }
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
        let host = match crate::guard::parse_repo(repo)? {
            crate::guard::Repo::Sftp(r) => r.host,
            crate::guard::Repo::Local { .. } => {
                bail!("[backup] offsite_status: the repository is local (this is the homelab); give the status file's absolute path, not ssh:")
            }
        };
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

/// The scheduled status source belongs to this machine's own configuration.
pub fn scheduled_report_setting(cfg: &nucleus_core::config::BackupConfig) -> Option<&str> {
    cfg.offsite_status.as_deref()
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
