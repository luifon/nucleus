//! The broker's allowlist (ADR-045 §3, ADR-028 §2).
//!
//! A TOML file the workspace user cannot edit: it must be owned by root or
//! by the broker's own user and not writable by group or others, and so
//! must its directory. It names:
//!
//! - `client_uids`: the users whose processes may call the broker at all
//!   (the workspace user);
//! - `operator_uid`: the user whose processes may unlock and lock the broker,
//!   when no Claude session is in the caller's process ancestry;
//! - `[[login]]` references: a vault item, its permitted HTTPS origins and
//!   its login URL (on one of those origins). The caller names only the
//!   reference;
//! - `[[value]]` references: a vault item field and the executables
//!   (absolute paths) allowed to receive it.
//!
//! ```toml
//! client_uids = [501]
//! operator_uid = 501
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
//! consumers = ["/usr/local/libexec/nucleus/backup"]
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
    pub logins: Vec<LoginRef>,
    pub values: Vec<ValueRef>,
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
    pub consumers: Vec<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    client_uids: Vec<u32>,
    operator_uid: u32,
    #[serde(default)]
    login: Vec<RawLogin>,
    #[serde(default)]
    value: Vec<RawValue>,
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
    consumers: Vec<String>,
}

impl Allowlist {
    /// Parse and validate the allowlist text.
    pub fn parse(text: &str) -> Result<Self> {
        let raw: RawFile = toml::from_str(text).context("the broker allowlist is not valid TOML")?;
        if raw.client_uids.is_empty() {
            bail!("client_uids is empty");
        }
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
            let consumers: Vec<PathBuf> = v.consumers.iter().map(PathBuf::from).collect();
            if let Some(c) = consumers.iter().find(|c| !c.is_absolute()) {
                bail!("value {}: consumer {} is not an absolute path", v.reference, c.display());
            }
            values.push(ValueRef { reference: v.reference, item: v.item, field: v.field, consumers });
        }
        Ok(Self { client_uids: raw.client_uids, operator_uid: raw.operator_uid, logins, values })
    }

    /// Read the allowlist at `path`. The file and its directory must be
    /// owned by one of `trusted_owners` (root and the broker's own user)
    /// and not writable by group or others; symbolic links are refused.
    pub fn load(path: &Path, trusted_owners: &[u32]) -> Result<Self> {
        check_protected(path, trusted_owners, false)?;
        if let Some(dir) = path.parent() {
            check_protected(dir, trusted_owners, true)?;
        }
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
operator_uid = 501
[[login]]
reference = "site-a"
item = "i1"
origins = ["https://login.example.com", "https://www.example.com"]
login_url = "https://login.example.com/signin"
[[value]]
reference = "backup-key"
item = "i2"
field = "password"
consumers = ["/usr/local/libexec/nucleus/backup"]
"#;

    #[test]
    fn parses_and_validates() {
        let a = Allowlist::parse(OK).unwrap();
        assert_eq!(a.login("site-a").unwrap().origins.len(), 2);
        assert!(a.value("backup-key").is_some());
        assert!(a.login("backup-key").is_none());
        for (bad, why) in [
            (OK.replace("https://login.example.com/signin", "http://login.example.com/signin"), "http login url"),
            (OK.replace("https://login.example.com/signin", "https://other.example.com/signin"), "login url off origin"),
            (OK.replace("\"https://login.example.com\", ", "\"http://login.example.com\", "), "http origin"),
            (OK.replace("/usr/local/libexec/nucleus/backup", "backup"), "relative consumer"),
            (OK.replace("backup-key", "site-a"), "duplicate reference"),
            (OK.replace("field = \"password\"", "field = \"password\"\nurl = \"x\""), "unknown field"),
        ] {
            assert!(Allowlist::parse(&bad).is_err(), "{why}");
        }
    }

    #[test]
    fn load_refuses_files_others_can_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let me = unsafe { libc::getuid() };
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let p = dir.path().join("allowlist.toml");
        std::fs::write(&p, OK).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Allowlist::load(&p, &[me]).is_ok());
        assert!(Allowlist::load(&p, &[0]).is_err(), "owner not trusted");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(Allowlist::load(&p, &[me]).is_err(), "world-writable");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        assert!(Allowlist::load(&link, &[me]).is_err(), "symlink");
    }
}
