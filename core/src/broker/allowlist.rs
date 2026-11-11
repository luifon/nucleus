//! The broker's allowlist (ADR-045 §3, ADR-028 §2).
//!
//! A TOML file the workspace user cannot edit: it must be owned by root or
//! by the broker's own user and not writable by group or others, and so
//! must its directory. It names:
//!
//! - `client_uids`: the users whose processes may log in through the broker
//!   (the workspace user). They never unlock, lock or receive a value;
//! - `operator_uid`: the separate OS user whose processes may unlock and
//!   lock the broker (the operator's own account, not the workspace user, so
//!   the master password is never typed into a client or a shell the
//!   workspace user can write). It must not be a client uid;
//! - `session_executables` (optional): more executables that count as an
//!   agent session in a process ancestry, by basename (`codex`) or by
//!   absolute directory (`/opt/agents/`), in addition to the built-in list
//!   ([`super::peer::SessionExecutables`]);
//! - `[[login]]` references: a vault item, its permitted HTTPS origins and
//!   its login URL (on one of those origins). The caller names only the
//!   reference;
//! - `[dashboard]` (optional, ADR-045 §4 and §6): a dashboard that runs as
//!   **its own OS user** (never a client, the operator or a consumer, so no
//!   process of the workspace user can pass for it) from a protected
//!   executable (the root-owned copy of `nucleus`). It may lock the broker
//!   and use the live login view; it may unlock only with `unlock = true`
//!   (off by default: the unlock stays in a terminal of the operator's OS
//!   user). Without the section the broker refuses every dashboard;
//! - `[[value]]` references: a vault item field, the OS user the consumer
//!   runs as (`consumer_uid`, never a client uid or the operator uid, so no
//!   process of the workspace user can receive the value), and the
//!   executables (absolute, canonical paths) allowed to receive it.
//!
//! ```toml
//! client_uids = [501]
//! operator_uid = 502
//!
//! [[login]]
//! reference = "jobsite-a"
//! item = "00000000-0000-0000-0000-000000000000"
//! origins = ["https://login.example.com", "https://www.example.com"]
//! login_url = "https://login.example.com/signin"
//!
//! [[value]]
//! reference = "backup-repository-key"
//! item = "00000000-0000-0000-0000-000000000001"
//! field = "password"
//! consumer_uid = 0
//! consumers = ["/usr/local/libexec/nucleus/backup"]
//!
//! [store]                       # the machine's operational account
//! url = "https://vault.example.com"
//! email = "machine-a@example.com"
//! organization_id = "00000000-0000-0000-0000-000000000002"
//! kdf = "argon2id"              # the account's KDF, pinned: "pbkdf2" or "argon2id"
//! kdf_iterations = 3            # minimums; PBKDF2 needs at least 600000
//! kdf_memory_mib = 64           # argon2id only
//! kdf_parallelism = 4           # argon2id only
//!
//! [browser]                     # the broker's own Chrome
//! executable = "/opt/google/chrome/chrome"
//!
//! [dashboard]                   # live view (and lock) from the dashboard user
//! uid = 281                     # the dashboard's own OS user
//! executable = "/usr/local/libexec/nucleus/nucleus"
//! unlock = false                # true: also unlock from that dashboard
//! ```

use super::origin::HttpsOrigin;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use url::Url;

#[derive(Debug, Clone)]
pub struct Allowlist {
    pub client_uids: Vec<u32>,
    pub operator_uid: u32,
    pub session_executables: super::peer::SessionExecutables,
    pub logins: Vec<LoginRef>,
    pub values: Vec<ValueRef>,
    /// The machine's operational account (`[store]`). Without it the broker
    /// runs with a store that is always unreachable.
    pub store: Option<StoreConfig>,
    /// The broker's own browser (`[browser]`). Without it every login fails.
    pub browser: Option<BrowserConfig>,
    /// The dashboard (`[dashboard]`). Without it the dashboard can neither
    /// unlock nor use the live view.
    pub dashboard: Option<DashboardConfig>,
}

/// `[dashboard]`: the dashboard process the broker accepts for the lock,
/// the live login view and (with `unlock`) the unlock (ADR-045 §4, §6).
/// `uid` is the dashboard's own OS user: the allowlist refuses a client
/// uid, the operator uid and a consumer uid, so the boundary is the uid
/// (review H2), not the executable path or the ancestry, which a process of
/// the workspace user controls. The executable (protected, checked at each
/// request) and an ancestry without an agent are further layers.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DashboardConfig {
    pub uid: u32,
    pub executable: PathBuf,
    /// The dashboard may also unlock (the master password is then typed
    /// into that dashboard's page). Off by default (review H1).
    #[serde(default)]
    pub unlock: bool,
}

/// `[store]`: where the machine's operational account lives (ADR-045 §2).
/// The file is protected, so a workspace user cannot point the broker (and
/// the master-password hash it sends) at another server.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreConfig {
    /// The server's base URL; `https` only.
    pub url: Url,
    /// The operational account's e-mail (the KDF salt and the login name).
    pub email: String,
    /// The organization whose collection this machine's account sees.
    /// Items outside it are refused even when the account can read them.
    pub organization_id: String,
    /// A stable device identifier for the token request (not secret). A
    /// random one is used when absent.
    #[serde(default)]
    pub device_id: Option<String>,
    /// A PEM file of extra certificate authorities (for a tailnet CA),
    /// protected like the allowlist. When set, it replaces the built-in
    /// public roots (review L7): only those authorities are trusted.
    #[serde(default)]
    pub ca_file: Option<PathBuf>,
    /// The account's KDF, pinned (review M2): `"pbkdf2"` or `"argon2id"`.
    /// A prelogin answer of another kind or with less work than the pin is
    /// refused before the master password is derived. Required.
    pub kdf: String,
    /// Minimum iterations (PBKDF2, at least 600 000) or passes (Argon2id).
    pub kdf_iterations: u32,
    /// Argon2id only: minimum memory in MiB and lanes.
    #[serde(default)]
    pub kdf_memory_mib: Option<u32>,
    #[serde(default)]
    pub kdf_parallelism: Option<u32>,
}

impl StoreConfig {
    /// The pinned KDF ([`super::vaultwarden::crypto::Kdf::pin`]).
    pub fn kdf_pin(&self) -> Result<super::vaultwarden::crypto::Kdf> {
        super::vaultwarden::crypto::Kdf::pin(&self.kdf, self.kdf_iterations, self.kdf_memory_mib, self.kdf_parallelism)
            .map_err(|e| anyhow::anyhow!("[store] kdf pin: {e}"))
    }
}

/// `[browser]`: the Chrome or Chromium executable the broker starts for each
/// login (ADR-045 §3), an absolute path protected like the allowlist.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserConfig {
    pub executable: PathBuf,
}

#[derive(Debug, Clone)]
pub struct LoginRef {
    pub reference: String,
    pub item: String,
    pub origins: Vec<HttpsOrigin>,
    pub login_url: Url,
}

#[derive(Debug, Clone)]
pub struct ValueRef {
    pub reference: String,
    pub item: String,
    pub field: String,
    /// The OS user every consumer of this reference runs as.
    pub consumer_uid: u32,
    pub consumers: Vec<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    client_uids: Vec<u32>,
    operator_uid: u32,
    #[serde(default)]
    session_executables: Vec<String>,
    #[serde(default)]
    login: Vec<RawLogin>,
    #[serde(default)]
    value: Vec<RawValue>,
    #[serde(default)]
    store: Option<StoreConfig>,
    #[serde(default)]
    browser: Option<BrowserConfig>,
    #[serde(default)]
    dashboard: Option<DashboardConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLogin {
    reference: String,
    item: String,
    origins: Vec<String>,
    login_url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawValue {
    reference: String,
    item: String,
    field: String,
    consumer_uid: u32,
    consumers: Vec<String>,
}

impl Allowlist {
    /// Parse and validate the allowlist text.
    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawFile = toml::from_str(text).context("the broker allowlist is not valid TOML")?;
        if raw.client_uids.is_empty() {
            bail!("client_uids is empty");
        }
        if raw.client_uids.contains(&raw.operator_uid) {
            bail!("operator_uid is a client uid: the unlock must come from an OS user other than the workspace user");
        }
        let session_executables = super::peer::SessionExecutables::new(&raw.session_executables)?;
        let mut names = BTreeSet::new();
        let mut check_ref = |r: &str, item: &str| -> Result<()> {
            if r.is_empty() || !r.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
                bail!("reference {r:?}: use letters, digits, '-', '_' and '.'");
            }
            if item.trim().is_empty() {
                bail!("reference {r}: item is empty");
            }
            if !names.insert(r.to_string()) {
                bail!("reference {r} is listed twice");
            }
            Ok(())
        };
        let mut logins = Vec::new();
        for l in raw.login {
            check_ref(&l.reference, &l.item)?;
            if l.origins.is_empty() {
                bail!("login {}: origins is empty", l.reference);
            }
            let origins = l
                .origins
                .iter()
                .map(|o| HttpsOrigin::parse(o).map_err(|e| anyhow::anyhow!("login {}: {e}", l.reference)))
                .collect::<Result<Vec<_>>>()?;
            let login_url = Url::parse(&l.login_url).with_context(|| format!("login {}: login_url", l.reference))?;
            if !super::origin::permitted(&login_url, &origins) {
                bail!("login {}: login_url is not an https URL on one of its origins", l.reference);
            }
            logins.push(LoginRef { reference: l.reference, item: l.item, origins, login_url });
        }
        let mut values = Vec::new();
        for v in raw.value {
            check_ref(&v.reference, &v.item)?;
            if v.field.trim().is_empty() {
                bail!("value {}: field is empty", v.reference);
            }
            if v.consumers.is_empty() {
                bail!("value {}: consumers is empty", v.reference);
            }
            if raw.client_uids.contains(&v.consumer_uid) || v.consumer_uid == raw.operator_uid {
                bail!(
                    "value {}: consumer_uid {} is a client or the operator; a value goes only to a consumer that runs as another OS user",
                    v.reference,
                    v.consumer_uid
                );
            }
            let consumers: Vec<PathBuf> = v.consumers.iter().map(PathBuf::from).collect();
            if let Some(c) = consumers.iter().find(|c| !c.is_absolute()) {
                bail!("value {}: consumer {} is not an absolute path", v.reference, c.display());
            }
            if let Some(c) = consumers
                .iter()
                .find(|c| c.components().any(|p| matches!(p, std::path::Component::ParentDir | std::path::Component::CurDir)))
            {
                bail!("value {}: consumer {} is not a canonical path", v.reference, c.display());
            }
            values.push(ValueRef { reference: v.reference, item: v.item, field: v.field, consumer_uid: v.consumer_uid, consumers });
        }
        if let Some(st) = &raw.store {
            if st.url.scheme() != "https" || st.url.host_str().is_none() {
                bail!("[store] url must be an https URL");
            }
            if !st.url.username().is_empty() || st.url.password().is_some() || st.url.query().is_some() {
                bail!("[store] url must not carry credentials or a query");
            }
            if st.email.trim().is_empty() || st.organization_id.trim().is_empty() {
                bail!("[store] email and organization_id are required");
            }
            if st.ca_file.as_ref().is_some_and(|p| !p.is_absolute()) {
                bail!("[store] ca_file must be an absolute path");
            }
            st.kdf_pin()?;
        }
        if raw.browser.as_ref().is_some_and(|b| !b.executable.is_absolute()) {
            bail!("[browser] executable must be an absolute path");
        }
        if let Some(d) = &raw.dashboard {
            if raw.client_uids.contains(&d.uid) || d.uid == raw.operator_uid || d.uid == 0 || values.iter().any(|v: &ValueRef| v.consumer_uid == d.uid)
            {
                bail!(
                    "[dashboard] uid {} is a client, the operator, root or a consumer; the dashboard that may use the broker runs as its own OS user",
                    d.uid
                );
            }
            if !d.executable.is_absolute()
                || d.executable.components().any(|p| matches!(p, std::path::Component::ParentDir | std::path::Component::CurDir))
            {
                bail!("[dashboard] executable must be an absolute, canonical path");
            }
        }
        Ok(Self {
            client_uids: raw.client_uids,
            operator_uid: raw.operator_uid,
            session_executables,
            logins,
            values,
            store: raw.store,
            browser: raw.browser,
            dashboard: raw.dashboard,
        })
    }

    /// Read the allowlist at `path`. The file and every directory above it
    /// must be owned by one of `trusted_owners` (root and the broker's own
    /// user) and not writable by group or others ([`check_protected_path`]).
    pub fn load(path: &Path, trusted_owners: &[u32]) -> Result<Self> {
        check_protected_path(path, trusted_owners)?;
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text)
    }

    pub fn login(&self, reference: &str) -> Option<&LoginRef> {
        self.logins.iter().find(|l| l.reference == reference)
    }

    pub fn value(&self, reference: &str) -> Option<&ValueRef> {
        self.values.iter().find(|v| v.reference == reference)
    }
}

/// `path` is a regular file protected by [`check_protected`], and so is
/// every directory above it up to `/`: owned by one of `owners` and not
/// writable by group or others. A directory that others may write is
/// accepted only with the sticky bit and a trusted owner (`/tmp`): there
/// nobody but an entry's owner can rename or remove it. Otherwise a user who
/// can write an ancestor (for example a `/usr/local` owned by the workspace
/// user) could move the checked file aside and put another file at its path. The
/// path must be canonical (no symbolic link in it, no `.` or `..`).
pub fn check_protected_path(path: &Path, owners: &[u32]) -> Result<()> {
    let canonical = std::fs::canonicalize(path).with_context(|| format!("reading {}", path.display()))?;
    if canonical != path {
        bail!("{} is not a canonical path (it resolves to {})", path.display(), canonical.display());
    }
    check_protected(path, owners, false)?;
    match path.parent() {
        Some(d) => check_protected_dirs(d, owners),
        None => Ok(()),
    }
}

/// `dir` and every directory above it are owned by one of `owners` and not
/// writable by group or others (sticky directories excepted, see
/// [`check_protected_path`]). `dir` must be canonical.
pub fn check_protected_dirs(dir: &Path, owners: &[u32]) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut dir = Some(dir);
    while let Some(d) = dir {
        let meta = std::fs::symlink_metadata(d).with_context(|| format!("reading {}", d.display()))?;
        if !meta.is_dir() {
            bail!("{} is not a directory", d.display());
        }
        if !owners.contains(&meta.uid()) {
            bail!("{} is owned by uid {}, not by a trusted owner", d.display(), meta.uid());
        }
        let sticky = meta.mode() & 0o1000 != 0;
        if meta.mode() & 0o022 != 0 && !sticky {
            bail!("{} is writable by group or others", d.display());
        }
        dir = d.parent();
    }
    Ok(())
}

/// `path` is not a symbolic link, is a file (or a directory when `dir`),
/// is owned by one of `owners`, and is not writable by group or others.
pub fn check_protected(path: &Path, owners: &[u32], dir: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("{} is a symbolic link", path.display());
    }
    if dir != meta.is_dir() || (!dir && !meta.is_file()) {
        bail!("{} is not a {}", path.display(), if dir { "directory" } else { "regular file" });
    }
    if !owners.contains(&meta.uid()) {
        bail!("{} is owned by uid {}, not by a trusted owner", path.display(), meta.uid());
    }
    if meta.mode() & 0o022 != 0 {
        bail!("{} is writable by group or others", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = r#"
client_uids = [501]
operator_uid = 502
[[login]]
reference = "site-a"
item = "i1"
origins = ["https://login.example.com", "https://www.example.com"]
login_url = "https://login.example.com/signin"
[[value]]
reference = "backup-key"
item = "i2"
field = "password"
consumer_uid = 0
consumers = ["/usr/local/libexec/nucleus/backup"]
"#;

    #[test]
    fn parses_and_validates() {
        let a = Allowlist::parse(OK).unwrap();
        assert_eq!(a.login("site-a").unwrap().origins.len(), 2);
        assert!(a.value("backup-key").is_some());
        assert!(a.login("backup-key").is_none());
        assert!(a.dashboard.is_none());
        let d = Allowlist::parse(&format!("{OK}[dashboard]\nuid = 281\nexecutable = \"/usr/local/libexec/nucleus/nucleus\"\n")).unwrap();
        let d = d.dashboard.unwrap();
        assert_eq!((d.uid, d.unlock), (281, false), "the dashboard unlock is off by default");
        let d = Allowlist::parse(&format!("{OK}[dashboard]\nuid = 281\nexecutable = \"/usr/local/libexec/nucleus/nucleus\"\nunlock = true\n")).unwrap();
        assert!(d.dashboard.unwrap().unlock);
        for (bad, why) in [
            (OK.replace("https://login.example.com/signin", "http://login.example.com/signin"), "http login url"),
            (OK.replace("https://login.example.com/signin", "https://other.example.com/signin"), "login url off origin"),
            (OK.replace("\"https://login.example.com\", ", "\"http://login.example.com\", "), "http origin"),
            (OK.replace("/usr/local/libexec/nucleus/backup", "backup"), "relative consumer"),
            (OK.replace("backup-key", "site-a"), "duplicate reference"),
            (OK.replace("field = \"password\"", "field = \"password\"\nurl = \"x\""), "unknown field"),
            (OK.replace("operator_uid = 502", "operator_uid = 501"), "operator is the workspace user"),
            (OK.replace("consumer_uid = 0", "consumer_uid = 501"), "consumer runs as the workspace user"),
            (OK.replace("consumer_uid = 0", "consumer_uid = 502"), "consumer runs as the operator"),
            (OK.replace("consumer_uid = 0\n", ""), "consumer uid missing"),
            (OK.replace("/usr/local/libexec/nucleus/backup", "/usr/local/libexec/../nucleus/backup"), "non-canonical consumer"),
            (format!("{OK}[dashboard]\nuid = 502\nexecutable = \"/usr/local/libexec/nucleus/nucleus\"\n"), "dashboard as the operator"),
            // Review H2: the workspace user's dashboard is refused; only a
            // dashboard of its own OS user can be told apart by uid.
            (format!("{OK}[dashboard]\nuid = 501\nexecutable = \"/usr/local/libexec/nucleus/nucleus\"\n"), "dashboard as the workspace user"),
            (format!("{OK}[dashboard]\nuid = 0\nexecutable = \"/usr/local/libexec/nucleus/nucleus\"\n"), "dashboard as root (the consumer here)"),
            (format!("{OK}[dashboard]\nuid = 281\nexecutable = \"nucleus\"\n"), "relative dashboard executable"),
            (format!("{OK}[dashboard]\nuid = 281\nexecutable = \"/a/../nucleus\"\n"), "non-canonical dashboard executable"),
            (format!("{OK}[dashboard]\nuid = 281\nexecutable = \"/a/nucleus\"\nport = 1\n"), "unknown dashboard field"),
        ] {
            assert!(Allowlist::parse(&bad).is_err(), "{why}");
        }
    }

    /// Review M2: `[store]` without a full KDF pin, or with one below the
    /// floor, is an allowlist error.
    #[test]
    fn store_needs_a_kdf_pin() {
        let store = "[store]\nurl = \"https://vault.example.com\"\nemail = \"machine-a@example.com\"\norganization_id = \"o\"\n";
        let a = Allowlist::parse(&format!("{OK}{store}kdf = \"argon2id\"\nkdf_iterations = 3\nkdf_memory_mib = 64\nkdf_parallelism = 4\n")).unwrap();
        assert!(a.store.unwrap().kdf_pin().is_ok());
        assert!(Allowlist::parse(&format!("{OK}{store}kdf = \"pbkdf2\"\nkdf_iterations = 600000\n")).is_ok());
        for (bad, why) in [
            (String::new(), "no pin"),
            ("kdf = \"pbkdf2\"\n".to_string(), "no iterations"),
            ("kdf = \"pbkdf2\"\nkdf_iterations = 100000\n".to_string(), "PBKDF2 below 600 000"),
            ("kdf = \"argon2id\"\nkdf_iterations = 3\n".to_string(), "Argon2id without memory"),
            ("kdf = \"argon2id\"\nkdf_iterations = 1\nkdf_memory_mib = 64\nkdf_parallelism = 4\n".to_string(), "Argon2id below the minimum"),
            ("kdf = \"none\"\nkdf_iterations = 3\n".to_string(), "unknown kind"),
        ] {
            assert!(Allowlist::parse(&format!("{OK}{store}{bad}")).is_err(), "{why}");
        }
    }

    #[test]
    fn load_refuses_files_others_can_write() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let me = unsafe { libc::getuid() };
        let owners = [0, me];
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dir = root.join("etc");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let p = dir.join("allowlist.toml");
        std::fs::write(&p, OK).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Allowlist::load(&p, &owners).is_ok());
        assert!(Allowlist::load(&p, &[0]).is_err(), "owner not trusted");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(Allowlist::load(&p, &owners).is_err(), "world-writable");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.join("link.toml");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        assert!(Allowlist::load(&link, &owners).is_err(), "symlink");
    }

    /// Review L2: a directory above the file that others can write lets
    /// them swap the file, so it is refused even when the file itself is
    /// protected.
    #[test]
    fn load_refuses_a_writable_ancestor() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let me = unsafe { libc::getuid() };
        let owners = [0, me];
        let outer = root.join("usr-local");
        let inner = outer.join("etc");
        std::fs::create_dir_all(&inner).unwrap();
        for d in [&root, &outer, &inner] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let p = inner.join("allowlist.toml");
        std::fs::write(&p, OK).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Allowlist::load(&p, &owners).is_ok());
        // Two levels up, writable by the group: refused.
        std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o775)).unwrap();
        let err = Allowlist::load(&p, &owners).unwrap_err().to_string();
        assert!(err.contains("usr-local") && err.contains("writable"), "{err}");
        // Writable by others but sticky (like /tmp): accepted.
        std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(Allowlist::load(&p, &owners).is_ok());
        // An ancestor owned by an untrusted user: refused (the file's owner
        // is trusted but the directory's owner is checked too).
        assert!(check_protected_path(&p, &[me]).is_err(), "/ is owned by root, not trusted here");
        // A path through a symbolic link is not canonical.
        let link = root.join("via-link");
        std::os::unix::fs::symlink(&inner, &link).unwrap();
        assert!(Allowlist::load(&link.join("allowlist.toml"), &owners).is_err());
    }
}
