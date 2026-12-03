//! The HDD guard (ADR-039): before every backup, the filesystem that holds
//! the repository path on the homelab must be the configured one (by UUID)
//! and must not be the homelab's root filesystem.
//!
//! On the homelab itself (ADR-047: the control plane runs there) the
//! repository is a local path on the HDD, and the same probe runs locally.
//!
//! When the HDD is not mounted, its mount point is an ordinary directory on
//! the system disk. restic would then write the repository to the system
//! disk without an error, so the guard asks the homelab which filesystem
//! the path is on before restic runs, and refuses on any mismatch.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// An `sftp:[user@]host:/absolute/path` restic repository.
#[derive(Debug, Clone, PartialEq)]
pub struct SftpRepo {
    /// What `ssh` connects to: a `~/.ssh/config` alias or `user@host`.
    pub host: String,
    /// The repository's absolute path on that host.
    pub path: String,
}

/// Parse the repository string. Only the `sftp:host:/path` form is
/// accepted: the guard needs the absolute path, and the URL form
/// (`sftp://host//path`) has relative-path forms that would hide it.
pub fn parse_sftp_repo(repo: &str) -> Result<SftpRepo> {
    let repo = repo.trim();
    let Some(rest) = repo.strip_prefix("sftp:") else {
        bail!("NUCLEUS_BACKUP_REPOSITORY must be an sftp repository (sftp:host:/absolute/path)");
    };
    if rest.starts_with("//") {
        bail!("NUCLEUS_BACKUP_REPOSITORY: use the sftp:host:/absolute/path form, not sftp://");
    }
    let Some((host, path)) = rest.split_once(':') else {
        bail!("NUCLEUS_BACKUP_REPOSITORY: expected sftp:host:/absolute/path");
    };
    if host.is_empty() || host.starts_with('-') || host.chars().any(|c| c.is_whitespace()) {
        bail!("NUCLEUS_BACKUP_REPOSITORY: invalid host {host:?}");
    }
    if !path.starts_with('/') || path.split('/').any(|c| c == "..") {
        bail!("NUCLEUS_BACKUP_REPOSITORY: the path must be absolute and contain no `..`");
    }
    if path.trim_end_matches('/').is_empty() {
        bail!("NUCLEUS_BACKUP_REPOSITORY: the path cannot be /");
    }
    Ok(SftpRepo { host: host.to_string(), path: path.trim_end_matches('/').to_string() })
}

/// Where the repository is: on the homelab over SFTP (the Mac), or a local
/// path (the homelab, ADR-047).
#[derive(Debug, Clone, PartialEq)]
pub enum Repo {
    Sftp(SftpRepo),
    Local { path: String },
}

impl Repo {
    pub fn path(&self) -> &str {
        match self {
            Repo::Sftp(r) => &r.path,
            Repo::Local { path } => path,
        }
    }
    pub fn is_local(&self) -> bool {
        matches!(self, Repo::Local { .. })
    }
}

/// `sftp:host:/absolute/path`, or an absolute local path.
pub fn parse_repo(repo: &str) -> Result<Repo> {
    let r = repo.trim();
    if r.starts_with('/') {
        if r.split('/').any(|c| c == "..") {
            bail!("NUCLEUS_BACKUP_REPOSITORY: the path must contain no `..`");
        }
        let path = r.trim_end_matches('/');
        if path.is_empty() {
            bail!("NUCLEUS_BACKUP_REPOSITORY: the path cannot be /");
        }
        return Ok(Repo::Local { path: path.to_string() });
    }
    if r.starts_with("sftp:") {
        return Ok(Repo::Sftp(parse_sftp_repo(r)?));
    }
    bail!("NUCLEUS_BACKUP_REPOSITORY must be sftp:host:/absolute/path or an absolute local path")
}

/// One `findmnt -P` line.
#[derive(Debug, Clone, PartialEq)]
pub struct Mount {
    pub uuid: String,
    pub source: String,
    pub target: String,
}

impl Mount {
    /// The block device without a btrfs subvolume suffix
    /// (`/dev/nvme0n1p6[/@/var]` → `/dev/nvme0n1p6`).
    pub fn device(&self) -> &str {
        self.source.split('[').next().unwrap_or(&self.source)
    }
}

/// Parse `KEY="value"` pairs as `findmnt -P` prints them (`\xHH` escapes
/// inside values).
pub fn parse_findmnt_pairs(line: &str) -> Result<Mount> {
    let mut uuid = None;
    let mut source = None;
    let mut target = None;
    let mut rest = line.trim();
    while !rest.is_empty() {
        let (key, after) = rest.split_once("=\"").with_context(|| format!("unexpected findmnt output: {line:?}"))?;
        let end = after.find('"').with_context(|| format!("unterminated value in findmnt output: {line:?}"))?;
        let value = unescape_hex(&after[..end])?;
        match key.trim() {
            "UUID" => uuid = Some(value),
            "SOURCE" => source = Some(value),
            "TARGET" => target = Some(value),
            _ => {}
        }
        rest = after[end + 1..].trim_start();
    }
    match (uuid, source, target) {
        (Some(uuid), Some(source), Some(target)) => Ok(Mount { uuid, source, target }),
        _ => bail!("findmnt output lacks UUID, SOURCE or TARGET: {line:?}"),
    }
}

fn unescape_hex(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() && bytes[i + 1] == b'x' {
            let hex = std::str::from_utf8(&bytes[i + 2..i + 4])?;
            out.push(u8::from_str_radix(hex, 16).with_context(|| format!("bad escape in {s:?}"))?);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(String::from_utf8(out)?)
}

/// The guard's decision.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// The repository path is on the configured filesystem.
    Pass(Mount),
    /// The path does not exist (typically: the HDD is not mounted and the
    /// repository directory lives on it).
    Missing,
    /// The path is on the homelab's root filesystem.
    RootFilesystem(Mount),
    /// The path is on another filesystem than the configured one.
    WrongFilesystem(Mount),
    /// A test instance's scratch repository (ADR-049): the path exists and
    /// is inside the instance's workspace root; the separate-disk rule does
    /// not apply to it.
    Scratch(Mount),
    /// [`Policy::Scratch`], but the probed path is not a scratch path.
    NotScratch,
}

impl Verdict {
    pub fn passed(&self) -> bool {
        matches!(self, Verdict::Pass(_) | Verdict::Scratch(_))
    }

    /// One code-owned line, safe for an alert (no paths or UUIDs).
    pub fn reason(&self) -> &'static str {
        match self {
            Verdict::Pass(_) => "on the HDD",
            Verdict::Missing => "the repository path does not exist on the homelab (HDD not mounted?)",
            Verdict::RootFilesystem(_) => "the repository path is on the homelab's system disk, not the HDD",
            Verdict::WrongFilesystem(_) => "the repository path is not on the configured HDD filesystem",
            Verdict::Scratch(_) => "a test instance's scratch repository inside its workspace root",
            Verdict::NotScratch => "in a test instance the path must be a scratch path inside the workspace root",
        }
    }

    pub fn reason_for(&self, repo: &Repo) -> &'static str {
        if !repo.is_local() {
            return self.reason();
        }
        match self {
            Self::Missing => "the local repository path does not exist",
            Self::RootFilesystem(_) => "the local repository path is on the system filesystem",
            Self::WrongFilesystem(_) => "the local repository path is on a different filesystem from the configured UUID",
            Self::Pass(_) => "on the configured local backup filesystem",
            _ => self.reason(),
        }
    }

}

/// Which rule the guard applies.
#[derive(Debug, Clone, PartialEq)]
pub enum Policy {
    /// ADR-039: the repository must be on the configured HDD filesystem
    /// (`NUCLEUS_BACKUP_HDD_UUID`), never on the filesystem of `/`.
    Hdd { uuid: String },
    /// ADR-049 §6 step 2: a test instance's scratch repository
    /// (`nucleus_core::instance::scratch_repository`). It only has to exist
    /// and be inside the workspace root: it is a test of backup and restore,
    /// not a copy that must survive the system disk.
    Scratch { root: PathBuf },
}

/// The guard's rule for `repository`. A test instance whose repository is a
/// scratch repository gets [`Policy::Scratch`] and needs no HDD UUID; every
/// other case (any live instance, a test instance with another repository)
/// gets [`Policy::Hdd`] and needs `NUCLEUS_BACKUP_HDD_UUID`.
pub fn policy_for(test_instance: bool, workspace_root: &Path, repository: &str, hdd_uuid: Option<&str>) -> Result<Policy> {
    if test_instance && nucleus_core::instance::scratch_repository(workspace_root, repository) {
        return Ok(Policy::Scratch { root: workspace_root.to_path_buf() });
    }
    let uuid = hdd_uuid.filter(|u| !u.trim().is_empty()).context("NUCLEUS_BACKUP_HDD_UUID is not set (.env)")?;
    Ok(Policy::Hdd { uuid: uuid.to_string() })
}

/// [`evaluate`] under `policy` for the probed `path`.
pub fn evaluate_for(policy: &Policy, path: &str, repo: Option<&Mount>, root: &Mount) -> Verdict {
    match policy {
        Policy::Hdd { uuid } => evaluate(repo, root, uuid),
        Policy::Scratch { root: ws } => {
            if !nucleus_core::instance::scratch_repository(ws, path) {
                return Verdict::NotScratch;
            }
            match repo {
                None => Verdict::Missing,
                Some(m) => Verdict::Scratch(m.clone()),
            }
        }
    }
}

/// Decide from the two probes. The root check comes first: a configured
/// UUID that is (by mistake) the root filesystem's still refuses.
pub fn evaluate(repo: Option<&Mount>, root: &Mount, expected_uuid: &str) -> Verdict {
    let Some(repo) = repo else { return Verdict::Missing };
    let same_uuid = |a: &str, b: &str| !a.is_empty() && a.eq_ignore_ascii_case(b);
    if repo.target == "/" || same_uuid(&repo.uuid, &root.uuid) || repo.device() == root.device() {
        return Verdict::RootFilesystem(repo.clone());
    }
    if !same_uuid(&repo.uuid, expected_uuid.trim()) {
        return Verdict::WrongFilesystem(repo.clone());
    }
    Verdict::Pass(repo.clone())
}

const MISSING_MARK: &str = "NUCLEUS_BACKUP_PATH_MISSING";

/// Quote for a POSIX shell (the remote side of `ssh` runs the command
/// through one).
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The remote command: the repository path's filesystem (or a marker when
/// the path does not exist), then the root filesystem, one line each.
pub fn probe_command(path: &str) -> String {
    let q = shell_quote(path);
    format!(
        "if [ -d {q} ]; then findmnt -n -P -o UUID,SOURCE,TARGET --target {q}; else echo {MISSING_MARK}; fi; \
         findmnt -n -P -o UUID,SOURCE,TARGET --target /"
    )
}

/// Parse the probe's stdout into (repository mount, root mount).
pub fn parse_probe(out: &str) -> Result<(Option<Mount>, Mount)> {
    let lines: Vec<&str> = out.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.len() != 2 {
        bail!("unexpected guard probe output ({} lines)", lines.len());
    }
    let repo = if lines[0] == MISSING_MARK { None } else { Some(parse_findmnt_pairs(lines[0])?) };
    Ok((repo, parse_findmnt_pairs(lines[1])?))
}

#[cfg(target_os = "macos")]
fn mac_mount(path: &Path) -> Result<Mount> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // statfs initializes the structure, including both NUL-terminated names.
    let stat = unsafe {
        if libc::statfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error()).context("statfs");
        }
        stat.assume_init()
    };
    Ok(Mount {
        source: unsafe { CStr::from_ptr(stat.f_mntfromname.as_ptr()) }.to_str()?.into(),
        target: unsafe { CStr::from_ptr(stat.f_mntonname.as_ptr()) }.to_str()?.into(),
        uuid: String::new(),
    })
}

#[cfg(target_os = "macos")]
async fn mac_volume_uuid(source: &str) -> Result<String> {
    use tokio::io::AsyncWriteExt;
    let info = tokio::process::Command::new("/usr/sbin/diskutil")
        .args(["info", "-plist", source]).kill_on_drop(true).output().await
        .context("starting diskutil info")?;
    anyhow::ensure!(info.status.success(), "diskutil info exited with {}: {}", info.status, String::from_utf8_lossy(&info.stderr).trim());
    let mut child = tokio::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "VolumeUUID", "raw", "-o", "-", "-"])
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped()).kill_on_drop(true).spawn()
        .context("starting plutil")?;
    child.stdin.take().unwrap().write_all(&info.stdout).await.context("sending diskutil output to plutil")?;
    let uuid = child.wait_with_output().await.context("reading diskutil VolumeUUID")?;
    anyhow::ensure!(uuid.status.success(), "diskutil reported no VolumeUUID: {}", String::from_utf8_lossy(&uuid.stderr).trim());
    let uuid = String::from_utf8(uuid.stdout)?.trim().to_owned();
    anyhow::ensure!(!uuid.is_empty(), "diskutil reported an empty VolumeUUID");
    Ok(uuid)
}

#[cfg(target_os = "macos")]
async fn mac_local_check(path: &str, policy: &Policy) -> Result<Verdict> {
    if let Policy::Scratch { root } = policy {
        if !nucleus_core::instance::scratch_repository(root, path) {
            return Ok(Verdict::NotScratch);
        }
    }
    let path_ref = Path::new(path);
    match tokio::fs::metadata(path_ref).await {
        Ok(meta) => anyhow::ensure!(meta.is_dir(), "the local repository path is not a directory"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Verdict::Missing),
        Err(e) => return Err(e).context("reading the local repository path"),
    }
    let mut repo = mac_mount(path_ref)?;
    if let Policy::Scratch { .. } = policy {
        return Ok(Verdict::Scratch(repo));
    }
    let root = mac_mount(Path::new("/"))?;
    // Modern macOS mounts its writable system volume separately from /.
    if repo.target == "/" || repo.device() == root.device() || repo.target == "/System/Volumes/Data" {
        return Ok(Verdict::RootFilesystem(repo));
    }
    repo.uuid = mac_volume_uuid(&repo.source).await?;
    Ok(evaluate_for(policy, path, Some(&repo), &root))
}

/// Why the guard could not decide.
#[derive(Debug)]
pub enum ProbeError {
    /// ssh failed to connect or the remote command failed.
    Ssh(String),
    /// Local filesystem probe failed.
    Local(String),
    /// The output did not parse.
    Output(anyhow::Error),
}

/// Run the probe for `path` of `repo` (over SSH, or locally for a local
/// repository) and decide.
pub async fn check(
    repo: &Repo,
    path: &str,
    policy: &Policy,
    connect_timeout_secs: u32,
) -> std::result::Result<Verdict, ProbeError> {
    let limit = Duration::from_secs(u64::from(connect_timeout_secs) + 60);
    #[cfg(target_os = "macos")]
    if repo.is_local() {
        return match tokio::time::timeout(limit, mac_local_check(path, policy)).await {
            Ok(result) => result.map_err(|e| ProbeError::Local(format!("{e:#}"))),
            Err(_) => Err(ProbeError::Local(format!("local filesystem probe timed out after {}s", limit.as_secs()))),
        };
    }
    let probe_error = |details| if repo.is_local() { ProbeError::Local(details) } else { ProbeError::Ssh(details) };
    let probe_name = if repo.is_local() { "local findmnt probe" } else { "ssh" };
    let mut cmd = match repo {
        Repo::Sftp(r) => {
            let mut c = tokio::process::Command::new("ssh");
            c.args(["-o", "BatchMode=yes", "-o", &format!("ConnectTimeout={connect_timeout_secs}"), "--", &r.host])
                .arg(probe_command(path));
            c
        }
        Repo::Local { .. } => {
            let mut c = tokio::process::Command::new("/bin/sh");
            c.arg("-c").arg(probe_command(path));
            c
        }
    };
    cmd.stdin(std::process::Stdio::null()).kill_on_drop(true);
    let out = match tokio::time::timeout(limit, cmd.output()).await {
        Err(_) => return Err(probe_error(format!("{probe_name} did not finish within {}s", limit.as_secs()))),
        Ok(Err(e)) => return Err(probe_error(format!("could not start {probe_name}: {e}"))),
        Ok(Ok(o)) => o,
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(probe_error(format!("{probe_name} exited with {}: {}", out.status, stderr.trim())));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (repo, root) = parse_probe(&stdout).map_err(|e| {
        if repo.is_local() { ProbeError::Local(format!("local findmnt output: {e:#}")) } else { ProbeError::Output(e) }
    })?;
    Ok(evaluate_for(policy, path, repo.as_ref(), &root))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HDD: &str = "c0ffee00-1111-2222-3333-444455556666";
    const ROOT: &str = "deadbeef-aaaa-bbbb-cccc-ddddeeeeffff";

    fn m(uuid: &str, source: &str, target: &str) -> Mount {
        Mount { uuid: uuid.into(), source: source.into(), target: target.into() }
    }

    #[test]
    fn repository_strings() {
        assert_eq!(
            parse_sftp_repo("sftp:backup-host:/srv/backups/restic-nucleus").unwrap(),
            SftpRepo { host: "backup-host".into(), path: "/srv/backups/restic-nucleus".into() }
        );
        assert_eq!(parse_sftp_repo("sftp:root@10.0.0.2:/data/r/").unwrap().host, "root@10.0.0.2");
        assert_eq!(parse_sftp_repo("sftp:root@10.0.0.2:/data/r/").unwrap().path, "/data/r");
        assert!(parse_sftp_repo("/local/repo").is_err());
        assert!(parse_sftp_repo("sftp://host//srv/r").is_err());
        assert!(parse_sftp_repo("sftp:host:relative/r").is_err());
        assert!(parse_sftp_repo("sftp:host:/").is_err());
        assert!(parse_sftp_repo("sftp:host:/srv/../etc").is_err());
        assert!(parse_sftp_repo("sftp:-oProxyCommand=x:/srv").is_err());
        assert!(parse_sftp_repo("sftp::/srv").is_err());
    }

    #[test]
    fn local_and_sftp_repositories() {
        assert_eq!(parse_repo("/srv/backups/r/").unwrap(), Repo::Local { path: "/srv/backups/r".into() });
        assert!(parse_repo("/srv/backups/r").unwrap().is_local());
        assert!(matches!(parse_repo("sftp:backup-host:/srv/r").unwrap(), Repo::Sftp(_)));
        assert!(parse_repo("/").is_err());
        assert!(parse_repo("/srv/../etc").is_err());
        assert!(parse_repo("relative/r").is_err());
        assert!(parse_repo("s3:https://x/b").is_err());
    }

    /// The local probe runs the same findmnt lines on this machine; on a
    /// machine with findmnt it refuses the fixture because the mount cannot
    /// match the synthetic HDD UUID.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn local_probe_refuses_a_mount_without_the_expected_hdd_uuid() {
        if std::process::Command::new("findmnt").arg("--version").output().is_err() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let repo = parse_repo(t.path().to_str().unwrap()).unwrap();
        let policy = Policy::Hdd { uuid: HDD.into() };
        let v = check(&repo, repo.path(), &policy, 5).await.unwrap();
        assert!(!v.passed(), "{v:?}");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn mac_scratch_repository_uses_the_local_filesystem() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("repository");
        std::fs::create_dir(&path).unwrap();
        let repo = parse_repo(path.to_str().unwrap()).unwrap();
        let policy = Policy::Scratch { root: root.path().to_path_buf() };
        assert!(matches!(check(&repo, repo.path(), &policy, 1).await.unwrap(), Verdict::Scratch(_)));
    }

    #[tokio::test]
    async fn a_local_probe_launch_failure_is_not_reported_as_ssh() {
        let repo = parse_repo("/repository").unwrap();
        let policy = Policy::Hdd { uuid: HDD.into() };
        let error = check(&repo, "/invalid\0path", &policy, 1).await.unwrap_err();
        assert!(matches!(error, ProbeError::Local(_)), "{error:?}");
    }

    #[test]
    fn a_missing_local_repository_is_reported_as_local() {
        let repo = parse_repo("/missing/repository").unwrap();
        assert_eq!(Verdict::Missing.reason_for(&repo), "the local repository path does not exist");
    }

    #[test]
    fn findmnt_pairs() {
        let line = format!(r#"UUID="{HDD}" SOURCE="/dev/sdb1" TARGET="/srv/data""#);
        assert_eq!(parse_findmnt_pairs(&line).unwrap(), m(HDD, "/dev/sdb1", "/srv/data"));
        let sub = format!(r#"UUID="{ROOT}" SOURCE="/dev/nvme0n1p6[/@/var]" TARGET="/var""#);
        let sub = parse_findmnt_pairs(&sub).unwrap();
        assert_eq!(sub.device(), "/dev/nvme0n1p6");
        let esc = parse_findmnt_pairs(r#"UUID="" SOURCE="tmpfs" TARGET="/mnt/a\x20b""#).unwrap();
        assert_eq!(esc, m("", "tmpfs", "/mnt/a b"));
        assert!(parse_findmnt_pairs("garbage").is_err());
        assert!(parse_findmnt_pairs(r#"UUID="x" SOURCE="y""#).is_err());
    }

    #[test]
    fn verdicts() {
        let root = m(ROOT, "/dev/nvme0n1p6[/@/.snapshots/1/snapshot]", "/");
        let hdd = m(HDD, "/dev/sdb1", "/srv/data");
        assert!(evaluate(Some(&hdd), &root, HDD).passed());
        assert!(evaluate(Some(&hdd), &root, &HDD.to_uppercase()).passed(), "UUIDs compare case-insensitively");
        // HDD unmounted: the mount point is a directory on a subvolume of
        // the system disk.
        let nvme = m(ROOT, "/dev/nvme0n1p6[/@/srv]", "/srv");
        assert!(matches!(evaluate(Some(&nvme), &root, HDD), Verdict::RootFilesystem(_)));
        // The same, if the subvolume reported another UUID: same device.
        let nvme2 = m("other", "/dev/nvme0n1p6[/@/srv]", "/srv");
        assert!(matches!(evaluate(Some(&nvme2), &root, HDD), Verdict::RootFilesystem(_)));
        // A configured UUID that is the root filesystem's still refuses.
        assert!(matches!(evaluate(Some(&nvme), &root, ROOT), Verdict::RootFilesystem(_)));
        // Another disk that is not the configured one.
        let usb = m("1234-5678", "/dev/sdc1", "/mnt/usb");
        assert!(matches!(evaluate(Some(&usb), &root, HDD), Verdict::WrongFilesystem(_)));
        // A filesystem with no UUID never matches.
        let tmp = m("", "tmpfs", "/tmp");
        assert!(matches!(evaluate(Some(&tmp), &root, ""), Verdict::WrongFilesystem(_)));
        assert_eq!(evaluate(None, &root, HDD), Verdict::Missing);
    }

    #[test]
    fn probe_output() {
        let out = format!("UUID=\"{HDD}\" SOURCE=\"/dev/sdb1\" TARGET=\"/srv/data\"\nUUID=\"{ROOT}\" SOURCE=\"/dev/nvme0n1p6\" TARGET=\"/\"\n");
        let (repo, root) = parse_probe(&out).unwrap();
        assert_eq!(repo.unwrap().target, "/srv/data");
        assert_eq!(root.target, "/");
        let (repo, _) = parse_probe(&format!("{MISSING_MARK}\nUUID=\"{ROOT}\" SOURCE=\"/dev/x\" TARGET=\"/\"\n")).unwrap();
        assert!(repo.is_none());
        assert!(parse_probe("").is_err());
        assert!(parse_probe("one line only").is_err());
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("/srv/a b"), "'/srv/a b'");
        assert_eq!(shell_quote("/srv/it's"), r"'/srv/it'\''s'");
        assert!(probe_command("/srv/x").contains("--target '/srv/x'"));
    }

    // ── ADR-049 §6 step 2: a test instance's scratch repository ───────────

    /// A workspace root with a scratch repository folder, on the test
    /// machine's root filesystem (the probes below say so).
    fn scratch_ws() -> (tempfile::TempDir, String) {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("restic")).unwrap();
        let repo = d.path().join("restic").to_string_lossy().into_owned();
        (d, repo)
    }

    #[test]
    fn test_instance_scratch_repository_passes_on_the_root_filesystem() {
        let (d, repo) = scratch_ws();
        let policy = policy_for(true, d.path(), &repo, None).unwrap();
        assert!(matches!(policy, Policy::Scratch { .. }), "{policy:?}");
        let root = m(ROOT, "/dev/nvme0n1p6[/@]", "/");
        let home = m(ROOT, "/dev/nvme0n1p6[/@/home]", "/home");
        let v = evaluate_for(&policy, &repo, Some(&home), &root);
        assert!(v.passed(), "{v:?}");
        // The rest of the guard stays: a missing path is refused, and so is
        // a probed path that is not a scratch path.
        assert_eq!(evaluate_for(&policy, &repo, None, &root), Verdict::Missing);
        assert_eq!(evaluate_for(&policy, "/srv/elsewhere", Some(&home), &root), Verdict::NotScratch);
    }

    #[test]
    fn test_instance_other_repository_keeps_the_hdd_rule() {
        let (d, _) = scratch_ws();
        let other = tempfile::tempdir().unwrap();
        let repo = other.path().join("restic").to_string_lossy().into_owned();
        // Outside the root: not scratch. No UUID: refused at once.
        assert!(policy_for(true, d.path(), &repo, None).is_err());
        let policy = policy_for(true, d.path(), &repo, Some(HDD)).unwrap();
        assert_eq!(policy, Policy::Hdd { uuid: HDD.into() });
        let root = m(ROOT, "/dev/sda2", "/");
        assert!(matches!(evaluate_for(&policy, &repo, Some(&m(ROOT, "/dev/sda2", "/")), &root), Verdict::RootFilesystem(_)));
        assert!(policy_for(true, d.path(), "sftp:backup-host:/srv/r", Some(HDD)).unwrap() == Policy::Hdd { uuid: HDD.into() });
    }

    #[test]
    fn live_instance_is_refused_on_the_root_filesystem() {
        // The same path a test instance may use: a live instance gets the
        // ADR-039 rule and needs the UUID.
        let (d, repo) = scratch_ws();
        assert!(policy_for(false, d.path(), &repo, None).is_err());
        let policy = policy_for(false, d.path(), &repo, Some(HDD)).unwrap();
        let root = m(ROOT, "/dev/nvme0n1p6[/@]", "/");
        let home = m(ROOT, "/dev/nvme0n1p6[/@/home]", "/home");
        assert!(matches!(evaluate_for(&policy, &repo, Some(&home), &root), Verdict::RootFilesystem(_)));
    }

    #[test]
    fn live_instance_on_the_hdd_passes() {
        let policy = policy_for(false, Path::new("/w"), "sftp:backup-host:/srv/backups/r", Some(HDD)).unwrap();
        let root = m(ROOT, "/dev/sda2", "/");
        let hdd = m(HDD, "/dev/sdb1", "/srv/backups");
        assert!(matches!(evaluate_for(&policy, "/srv/backups/r", Some(&hdd), &root), Verdict::Pass(_)));
        assert!(matches!(evaluate_for(&policy, "/srv/backups/r", Some(&m("other", "/dev/sdc1", "/srv")), &root), Verdict::WrongFilesystem(_)));
    }

}
