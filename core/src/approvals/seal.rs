//! Integrity of the approval state against the sessions it constrains
//! (review H3).
//!
//! Sessions run as the operator's OS user. Until the ADR-041 write sandbox
//! is on, a session can write every file of the workspace: the request store
//! (`memory/approvals.db`), the epoch marker, `nucleus.toml` and `.env`. This
//! module makes those writes unable to *grant* anything:
//!
//! - **The approvals key** (`~/.config/nucleus/approvals-key`, 32 random
//!   bytes, mode 0600, outside the workspace, never configurable from the
//!   workspace). Every request row, every saved rule and the epoch marker
//!   carry an HMAC-SHA256 under this key ([`mac`]). A row whose MAC does not
//!   verify is never used: no grant, no rule, not listed to the operator. A
//!   session that writes the store without the key can only deny service.
//! - **The sealed settings** (`~/.config/nucleus/approvals-settings.seal`).
//!   `nucleus approvals seal` (the operator's terminal, with a TOTP code when
//!   one is set up) stores the settings that decide approvals (`enabled`, the
//!   scope, the times, the operator's addresses, the dashboard confirmation
//!   and its secret file) with their MAC. Once sealed, those values come from
//!   the seal, never from `nucleus.toml` or `.env`; a seal that does not
//!   verify keeps approvals on with the default scope (fail closed).
//! - **Protected paths** ([`Protected`]): the approval hook refuses tool calls
//!   that write these files or read the secrets (`hook::protected_refusal`).
//!
//! What a key the session can read does not stop: until the sandbox denies
//! reads of `~/.config/nucleus/` to sessions, a session that reads the key can
//! compute MACs. The sandbox's `denyRead`/`denyWrite` entries for these
//! paths are listed in `docs/ADR-040-implementation-notes.md`; hooks run
//! outside the sandbox and keep their access.

use anyhow::{bail, Context, Result};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Relative to `$HOME`. Fixed: a path from the workspace could point the hook
/// at a key the session wrote.
pub const KEY_FILE: &str = ".config/nucleus/approvals-key";
/// Relative to `$HOME`.
pub const SEAL_FILE: &str = ".config/nucleus/approvals-settings.seal";
/// Relative to `$HOME`: private copies of the files an approved action reads
/// (review M3).
pub const COPIES_DIR: &str = ".config/nucleus/approved-files";
/// Relative to `$HOME`: where the installer puts the hook binary and wrapper.
pub const HOOK_DIR: &str = ".local/share/nucleus/hooks";

static TEST_KEY: OnceLock<Vec<u8>> = OnceLock::new();

/// Use a fixed key instead of the key file, for test processes of other
/// crates (the dashboard). The first call wins.
pub fn use_key_for_tests(key: &[u8]) {
    let _ = TEST_KEY.set(key.to_vec());
}

fn home() -> Result<PathBuf> {
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => Ok(PathBuf::from(h)),
        _ => bail!("HOME is not set"),
    }
}

pub fn key_path() -> Result<PathBuf> {
    private_path(KEY_FILE, Path::new("."))
}

pub fn seal_path() -> Result<PathBuf> {
    private_path(SEAL_FILE, Path::new("."))
}

pub(crate) fn copies_dir() -> Result<PathBuf> {
    private_path(COPIES_DIR, Path::new("."))
}

fn private_path(relative: &str, workspace: &Path) -> Result<PathBuf> {
    let workspace = std::path::absolute(workspace)?;
    if let Some(dir) = crate::instance::claude_config_dir(&workspace, None) {
        let path = dir.join("approvals").join(Path::new(relative).file_name().unwrap());
        let root = dir.parent().context("test instance has no workspace")?;
        anyhow::ensure!(crate::instance::inside(root, &dir) && crate::instance::inside(&dir, &path),
            "approval files must stay inside the test instance's Claude configuration");
        return Ok(path);
    }
    Ok(home()?.join(relative))
}

/// The approvals key; created (mode 0600, folder 0700) on first use.
pub fn key() -> Result<Vec<u8>> {
    if let Some(k) = TEST_KEY.get() {
        return Ok(k.clone());
    }
    #[cfg(test)]
    {
        return Ok(b"nucleus approvals unit-test key, never used outside tests".to_vec());
    }
    #[allow(unreachable_code)]
    load_or_create(&key_path()?)
}

fn check_private(path: &Path, meta: &std::fs::Metadata) -> Result<()> {
    if !meta.file_type().is_file() {
        bail!("{} is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            bail!("{} must be readable by its owner only (chmod 600)", path.display());
        }
    }
    Ok(())
}

pub fn load_or_create(path: &Path) -> Result<Vec<u8>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            check_private(path, &meta)?;
            let text = std::fs::read_to_string(path)?;
            let k = hex_decode(text.trim()).with_context(|| format!("{} is not a valid approvals key", path.display()))?;
            if k.len() < 32 {
                bail!("{} is not a valid approvals key", path.display());
            }
            Ok(k)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
            }
            let hex = super::random_hex(32)?;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(path) {
                Ok(mut f) => {
                    use std::io::Write;
                    f.write_all(format!("{hex}\n").as_bytes())?;
                    f.sync_all()?;
                    hex_decode(&hex)
                }
                // Another process created it first: use that one.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => load_or_create(path),
                Err(e) => Err(e).with_context(|| format!("creating {}", path.display())),
            }
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn hex_decode(h: &str) -> Result<Vec<u8>> {
    if !h.len().is_multiple_of(2) || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("not hex");
    }
    Ok((0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap_or(0)).collect())
}

/// HMAC-SHA256 under the approvals key over `domain`, a zero byte and
/// `data`; hex.
pub fn mac(domain: &str, data: &str) -> Result<String> {
    Ok(mac_with(&key()?, domain, data))
}

pub fn mac_with(key: &[u8], domain: &str, data: &str) -> String {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    m.update(domain.as_bytes());
    m.update(&[0]);
    m.update(data.as_bytes());
    m.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// Constant-time comparison of two hex MACs.
pub fn verify(domain: &str, data: &str, given: Option<&str>) -> Result<bool> {
    let Some(given) = given else { return Ok(false) };
    let expected = mac(domain, data)?;
    if expected.len() != given.len() {
        return Ok(false);
    }
    Ok(expected.bytes().zip(given.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0)
}

// ── sealed settings ──────────────────────────────────────────────────────

/// The settings that decide approvals. Once sealed they come from the seal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedSettings {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "crate::config::ApprovalHookScope::is_standard")]
    pub hook_scope: crate::config::ApprovalHookScope,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_mail_addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dashboard_reads: Option<crate::config::DashboardReads>,
    pub grant_minutes: u32,
    pub background_expiry_minutes: u32,
    pub chat_whatsapp_after_minutes: u32,
    pub bulk_mail_threshold: usize,
    pub form_sites: Vec<String>,
    /// Every address that counts as the operator (NUCLEUS_OPERATOR_EMAILS,
    /// NUCLEUS_PERSONAL_EMAIL, NUCLEUS_GMAIL_ACCOUNT), lower-case, sorted.
    pub operator_emails: Vec<String>,
    pub confirmation: String,
    pub unlock_minutes: u32,
    pub totp_secret_file: String,
    /// The passkey store and relying party (ADR-040 §6). Left out of the
    /// sealed text when empty, so a seal written before passkeys existed
    /// still verifies; it then leaves passkeys without a relying party
    /// (refused) until the operator seals again.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub passkey_file: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub passkey_origin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub passkey_rp_id: String,
}

impl SealedSettings {
    pub fn of(cfg: &crate::config::ApprovalsConfig) -> SealedSettings {
        let mut sites: Vec<String> =
            cfg.form_sites.iter().map(|s| super::store::normalize_origin(s).unwrap_or_else(|| s.trim().to_string())).collect();
        sites.sort();
        sites.dedup();
        let mut emails: Vec<String> = cfg.operator_emails.iter().map(|e| e.trim().to_ascii_lowercase()).filter(|e| !e.is_empty()).collect();
        emails.sort();
        emails.dedup();
        SealedSettings {
            enabled: cfg.enabled,
            hook_scope: cfg.hook_scope,
            shared_mail_addresses: cfg.shared_mail_addresses.clone(),
            dashboard_reads: Some(cfg.dashboard.reads),
            grant_minutes: cfg.grant_minutes,
            background_expiry_minutes: cfg.background_expiry_minutes,
            chat_whatsapp_after_minutes: cfg.chat_whatsapp_after_minutes,
            bulk_mail_threshold: cfg.bulk_mail_threshold,
            form_sites: sites,
            operator_emails: emails,
            confirmation: cfg.dashboard.confirmation.clone(),
            unlock_minutes: cfg.dashboard.unlock_minutes,
            totp_secret_file: cfg.dashboard.totp_secret_file.clone(),
            passkey_file: cfg.dashboard.passkey_file.clone(),
            passkey_origin: cfg.dashboard.passkey_origin.clone(),
            passkey_rp_id: cfg.dashboard.passkey_rp_id.clone(),
        }
    }

    fn apply(&self, cfg: &mut crate::config::ApprovalsConfig) {
        cfg.enabled = self.enabled;
        cfg.hook_scope = self.hook_scope;
        cfg.shared_mail_addresses.clone_from(&self.shared_mail_addresses);
        if let Some(reads) = self.dashboard_reads {
            cfg.dashboard.reads = reads;
        }
        cfg.grant_minutes = self.grant_minutes;
        cfg.background_expiry_minutes = self.background_expiry_minutes;
        cfg.chat_whatsapp_after_minutes = self.chat_whatsapp_after_minutes;
        cfg.bulk_mail_threshold = self.bulk_mail_threshold;
        cfg.form_sites = self.form_sites.clone();
        cfg.operator_emails = self.operator_emails.clone();
        cfg.dashboard.confirmation = self.confirmation.clone();
        cfg.dashboard.unlock_minutes = self.unlock_minutes;
        cfg.dashboard.totp_secret_file = self.totp_secret_file.clone();
        cfg.dashboard.passkey_file = if self.passkey_file.is_empty() {
            crate::approvals::passkey::DEFAULT_FILE.into()
        } else {
            self.passkey_file.clone()
        };
        cfg.dashboard.passkey_origin = self.passkey_origin.clone();
        cfg.dashboard.passkey_rp_id = self.passkey_rp_id.clone();
    }

    fn canonical(&self) -> String {
        super::identity::canonical(&serde_json::to_value(self).unwrap_or(serde_json::Value::Null))
    }
}

const SEAL_DOMAIN: &str = "nucleus approvals settings v1";

/// Where the approval settings came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SealState {
    /// No seal: the workspace's `nucleus.toml` and `.env` decide (an install
    /// that was not sealed yet).
    #[default]
    Unsealed,
    /// The sealed values replaced the workspace's.
    Sealed,
    /// A seal exists and does not verify: approvals stay on with the
    /// workspace's form sites and the default times (fail closed).
    Broken(String),
}

#[derive(Serialize, Deserialize)]
struct SealFile {
    settings: SealedSettings,
    mac: String,
}

/// Write the seal for `cfg` (the operator's terminal only; the caller checks).
pub fn write_seal(path: &Path, cfg: &crate::config::ApprovalsConfig) -> Result<SealedSettings> {
    let s = SealedSettings::of(cfg);
    let file = SealFile { mac: mac(SEAL_DOMAIN, &s.canonical())?, settings: s.clone() };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(serde_json::to_string_pretty(&file)?.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(s)
}

static READ_WORKSPACE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Make the next `Settings::load` in this process return the workspace's
/// values unsealed (`nucleus approvals seal`, which seals them).
pub fn read_workspace_values() {
    READ_WORKSPACE.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Replace the approval settings in `cfg` by the sealed ones (see the module
/// documentation). Called by `Settings::load`.
pub fn overlay(cfg: &mut crate::config::ApprovalsConfig) {
    overlay_for(Path::new("."), cfg);
}

pub(crate) fn overlay_for(_workspace: &Path, cfg: &mut crate::config::ApprovalsConfig) {
    if READ_WORKSPACE.load(std::sync::atomic::Ordering::SeqCst) {
        cfg.seal = SealState::Unsealed;
        return;
    }
    #[cfg(test)]
    {
        cfg.seal = SealState::Unsealed;
        return;
    }
    #[allow(unreachable_code)]
    match private_path(SEAL_FILE, _workspace) {
        Ok(p) => overlay_from(&p, cfg),
        Err(e) => {
            cfg.seal = SealState::Broken(format!("{e:#}"));
            cfg.enabled = true;
        }
    }
}

/// [`overlay`] with an explicit seal file.
pub fn overlay_from(path: &Path, cfg: &mut crate::config::ApprovalsConfig) {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            cfg.seal = SealState::Unsealed;
            return;
        }
        Err(e) => return broken(cfg, format!("reading {}: {e}", path.display())),
    };
    let file: SealFile = match serde_json::from_str(&text) {
        Ok(f) => f,
        Err(e) => return broken(cfg, format!("{} is not a valid seal: {e}", path.display())),
    };
    match verify(SEAL_DOMAIN, &file.settings.canonical(), Some(&file.mac)) {
        Ok(true) => {
            file.settings.apply(cfg);
            cfg.seal = SealState::Sealed;
        }
        Ok(false) => broken(cfg, format!("{} does not verify against the approvals key", path.display())),
        Err(e) => broken(cfg, format!("the approvals key is not usable: {e:#}")),
    }
}

fn broken(cfg: &mut crate::config::ApprovalsConfig, why: String) {
    let defaults = crate::config::ApprovalsConfig::default();
    cfg.enabled = true;
    cfg.grant_minutes = defaults.grant_minutes;
    cfg.background_expiry_minutes = defaults.background_expiry_minutes;
    cfg.bulk_mail_threshold = cfg.bulk_mail_threshold.min(defaults.bulk_mail_threshold);
    cfg.dashboard.confirmation = "none".into();
    cfg.seal = SealState::Broken(why);
}

// ── protected paths ──────────────────────────────────────────────────────

/// The file-name prefix of the reminder-command store and its journal
/// files (`memory/reminder-commands.db`, `-wal`, `-shm`, `-journal`).
pub const REMINDER_COMMANDS_NAME: &str = "reminder-commands";

/// Files a session must not write (and, for the secrets, not read): what an
/// approval depends on.
#[derive(Debug, Clone, Default)]
pub struct Protected {
    /// Must not be written; a path equal to one or under one counts.
    pub no_write: Vec<PathBuf>,
    /// Must not be read either (the secrets).
    pub no_read: Vec<PathBuf>,
    /// File-name prefixes that count wherever they are (the store and its
    /// journal files, the epoch marker).
    pub names: Vec<&'static str>,
    /// Review DA-1: the folders that hold secrets (the one-time-code secret
    /// with the device key and epoch; the approvals key): no file in them is
    /// read, and no recursive search or copy starts at one of their
    /// ancestors.
    pub secret_dirs: Vec<PathBuf>,
}

impl Protected {
    /// The protected paths for this workspace. `sealed`: once the settings
    /// are sealed, `nucleus.toml` and `.env` no longer decide approvals, so
    /// they are not protected any more.
    pub fn for_workspace(ws: &Path, cfg: &crate::config::ApprovalsConfig) -> Protected {
        let mut no_write = vec![
            ws.join(super::APPROVALS_DB_PATH),
            ws.join(super::epoch::EPOCH_PATH),
            // The commands reminders run outside every sandbox (review round
            // 2 N1): protected here so the hook refuses writes with the
            // sandbox on or off.
            ws.join(crate::sandbox::REMINDER_COMMANDS_DB_PATH),
        ];
        // Review C10R-2: the whole .git folder of the private tree.
        no_write.push(crate::skills::private_dir(ws).join(".git"));
        if cfg.seal != SealState::Sealed {
            no_write.push(ws.join("nucleus.toml"));
            no_write.push(ws.join(".env"));
        }
        // Older installations can still contain credentials in an export
        // directory. Retiring its tools leaves those files private.
        let legacy_exports = ws.join("memory/moved-out");
        let mut no_read = vec![legacy_exports.clone()];
        no_write.push(legacy_exports.clone());
        if let Ok(h) = home() {
            no_write.push(h.join(HOOK_DIR));
            no_write.push(h.join(".config/git/hooks"));
            no_read.push(h.join(KEY_FILE));
            no_read.push(h.join(SEAL_FILE));
            no_read.push(h.join(COPIES_DIR));
        }
        if let Some(dir) = crate::instance::claude_config_dir(ws, None) {
            no_write.push(dir.join("hooks"));
            no_read.extend([KEY_FILE, SEAL_FILE, COPIES_DIR].into_iter()
                .filter_map(|name| private_path(name, ws).ok()));
        }
        // The dashboard's device-cookie key and epoch (ruled 2026-11-20):
        // never read, never written by a session.
        let push_secrets = crate::swarm::push::secret_dir(&cfg.dashboard.totp_secret_file);
        no_read.push(push_secrets.clone());
        no_write.push(push_secrets.clone());
        no_read.push(super::device::key_path(&cfg.dashboard.totp_secret_file));
        no_write.push(super::device::epoch_path(&cfg.dashboard.totp_secret_file));
        let totp = super::totp::expand(&cfg.dashboard.totp_secret_file);
        no_read.push(totp.clone());
        no_read.extend(super::totp::SIDECARS.iter().map(|ext| super::totp::sidecar(&totp, ext)));
        no_read.push(super::totp::temp_path(&totp));
        let mut secret_dirs = vec![push_secrets];
        if legacy_exports.exists() {
            secret_dirs.push(legacy_exports);
        }
        secret_dirs.extend(totp.parent().map(Path::to_path_buf));
        if let Ok(h) = home() {
            if let Some(d) = h.join(KEY_FILE).parent() {
                secret_dirs.push(d.to_path_buf());
            }
        }
        let passkeys = super::passkey::Store::from_config(&cfg.dashboard).path;
        no_read.extend(super::passkey::SIDECARS.iter().map(|ext| super::passkey::sidecar(&passkeys, ext)));
        no_read.push(passkeys);
        let both = |v: Vec<PathBuf>| -> Vec<PathBuf> {
            let mut out = Vec::new();
            for p in v {
                let c = canonical_prefix(&p);
                if c != p {
                    out.push(c);
                }
                out.push(p);
            }
            out
        };
        Protected {
            no_write: both(no_write),
            no_read: both(no_read),
            secret_dirs: both(secret_dirs),
            names: vec![
                "approvals.db",
                "authorization-epoch",
                "approvals-key",
                "approvals-settings.seal",
                "operator-totp",
                "operator-passkeys",
                REMINDER_COMMANDS_NAME,
            ],
        }
    }

    /// What stays protected while approvals are off (`enabled = false`):
    /// the reminder-command store, the approvals key, whose MAC makes a
    /// record of that store valid, and the authorization epoch marker and
    /// its lock, whose token every record MAC covers (review round 3 F4: a
    /// marker written back after `epoch bump` would make the ended records
    /// verify again; a broken marker stops every command). The reminders
    /// tick gates every command on that store whether or not approvals are
    /// on (review round 2 N1).
    pub fn while_disabled(ws: &Path) -> Protected {
        let mut no_write = vec![
            ws.join(crate::sandbox::REMINDER_COMMANDS_DB_PATH),
            ws.join(super::epoch::EPOCH_PATH),
            ws.join(crate::authz_epoch::LOCK_PATH),
        ];
        let legacy_exports = ws.join("memory/moved-out");
        let mut no_read = vec![legacy_exports.clone()];
        if let Ok(h) = home() {
            no_read.push(h.join(KEY_FILE));
            no_write.push(h.join(HOOK_DIR));
        }
        if let Some(dir) = crate::instance::claude_config_dir(ws, None) {
            no_write.push(dir.join("hooks"));
            no_read.extend(private_path(KEY_FILE, ws));
        }
        let both = |v: Vec<PathBuf>| -> Vec<PathBuf> {
            let mut out = Vec::new();
            for p in v {
                let c = canonical_prefix(&p);
                if c != p {
                    out.push(c);
                }
                out.push(p);
            }
            out
        };
        let mut secret_dirs: Vec<PathBuf> = home().ok().and_then(|h| h.join(KEY_FILE).parent().map(Path::to_path_buf)).into_iter().collect();
        if legacy_exports.exists() {
            secret_dirs.push(legacy_exports);
        }
        Protected {
            no_write: both(no_write),
            no_read: both(no_read),
            secret_dirs: both(secret_dirs),
            names: vec!["approvals-key", "authorization-epoch", REMINDER_COMMANDS_NAME],
        }
    }

    /// Why writing `p` is refused, if it is.
    pub fn write_hit(&self, p: &Path) -> Option<String> {
        let c = canonical_prefix(p);
        for cand in [p, c.as_path()] {
            if let Some(r) = self.no_read.iter().chain(self.no_write.iter()).find(|r| cand.starts_with(r)) {
                return Some(format!("{} is a file the approvals depend on ({})", p.display(), r.display()));
            }
            if is_claude_settings(cand) {
                return Some(format!("{} is a Claude Code settings file, which holds the approval hook", p.display()));
            }
        }
        self.name_hit(p)
    }

    /// Why reading `p` is refused, if it is.
    pub fn read_hit(&self, p: &Path) -> Option<String> {
        let c = canonical_prefix(p);
        for cand in [p, c.as_path()] {
            if let Some(r) = self.no_read.iter().find(|r| cand.starts_with(r)) {
                return Some(format!("{} is an approvals secret ({})", p.display(), r.display()));
            }
            // Review DA-1: any file in a folder that holds secrets.
            if let Some(r) = self.secret_dirs.iter().find(|r| cand.starts_with(r)) {
                return Some(format!("{} is in {}, the folder of the approvals secrets", p.display(), r.display()));
            }
        }
        None
    }

    /// Review DA-1: why a recursive search, listing or copy starting at `p`
    /// is refused: `p` is a folder of secrets, inside one, or an ancestor of
    /// one (the search would reach it; the hook does not rely on a tool's
    /// own exclusions).
    pub fn recursive_read_hit(&self, p: &Path) -> Option<String> {
        if let Some(why) = self.read_hit(p) {
            return Some(why);
        }
        let c = canonical_prefix(p);
        for cand in [p, c.as_path()] {
            if let Some(r) = self.secret_dirs.iter().find(|r| r.starts_with(cand)) {
                return Some(format!("a recursive read of {} would reach {}, an approvals secret", p.display(), r.display()));
            }
        }
        None
    }

    fn name_hit(&self, p: &Path) -> Option<String> {
        let name = p.file_name()?.to_string_lossy().to_string();
        self.names
            .iter()
            .find(|n| name.starts_with(*n))
            .map(|n| format!("{} is named like an approvals file ({n})", p.display()))
    }
}

/// `…/.claude/settings*.json`, or the same file in a test instance's own
/// Claude folder `…/claude-config/` (ADR-049 package 2 fix round, P2-09).
pub fn is_claude_settings(p: &Path) -> bool {
    let parent_is_claude = p
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|n| n == ".claude" || n == crate::instance::CLAUDE_CONFIG_DIR_NAME);
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
    parent_is_claude && name.is_some_and(|n| n.starts_with("settings") && n.ends_with(".json"))
}

/// The longest existing prefix of `p` canonicalized (symlinks followed),
/// with the rest appended; `.` and `..` folded lexically first.
pub fn canonical_prefix(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut lexical = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            other => lexical.push(other.as_os_str()),
        }
    }
    let mut existing = lexical.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(c) = std::fs::canonicalize(&existing) {
            let mut out = c;
            for r in rest.iter().rev() {
                out.push(r);
            }
            return out;
        }
        match (existing.file_name().map(|n| n.to_os_string()), existing.parent().map(Path::to_path_buf)) {
            (Some(n), Some(parent)) => {
                rest.push(n);
                existing = parent;
            }
            _ => return lexical,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macs_bind_domain_and_data() {
        let a = mac("d1", "x").unwrap();
        assert_ne!(a, mac("d2", "x").unwrap());
        assert_ne!(a, mac("d1", "y").unwrap());
        assert!(verify("d1", "x", Some(&a)).unwrap());
        assert!(!verify("d1", "x", Some("00")).unwrap());
        assert!(!verify("d1", "x", None).unwrap());
    }

    #[test]
    fn key_file_is_created_private_and_reused() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("cfg/approvals-key");
        let k = load_or_create(&p).unwrap();
        assert_eq!(k.len(), 32);
        assert_eq!(load_or_create(&p).unwrap(), k);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(load_or_create(&p).is_err(), "a key readable by others is refused");
        }
    }

    #[test]
    fn a_sealed_setting_wins_over_the_workspace_and_a_forged_seal_fails_closed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("seal");
        let mut cfg = crate::config::ApprovalsConfig { form_sites: vec!["https://portal.example.invalid".into()], ..Default::default() };
        write_seal(&p, &cfg).unwrap();
        // A session edits nucleus.toml: approvals off, no form sites.
        cfg.enabled = false;
        cfg.form_sites.clear();
        overlay_from(&p, &mut cfg);
        assert_eq!(cfg.seal, SealState::Sealed);
        assert!(cfg.enabled);
        assert_eq!(cfg.form_sites, vec!["https://portal.example.invalid".to_string()]);
        // A session rewrites the seal without the key.
        let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        v["settings"]["enabled"] = serde_json::json!(false);
        std::fs::write(&p, v.to_string()).unwrap();
        let mut cfg2 = crate::config::ApprovalsConfig { enabled: false, ..Default::default() };
        overlay_from(&p, &mut cfg2);
        assert!(matches!(cfg2.seal, SealState::Broken(_)));
        assert!(cfg2.enabled, "a broken seal keeps approvals on");
        // No seal: the workspace decides.
        let mut cfg3 = crate::config::ApprovalsConfig { enabled: false, ..Default::default() };
        overlay_from(&d.path().join("none"), &mut cfg3);
        assert_eq!(cfg3.seal, SealState::Unsealed);
        assert!(!cfg3.enabled);
    }

    #[test]
    fn protected_paths_cover_the_store_secrets_and_settings() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        let cfg = crate::config::ApprovalsConfig::default();
        let p = Protected::for_workspace(ws, &cfg);
        assert!(p.write_hit(&ws.join("memory/approvals.db-wal")).is_some());
        assert!(p.write_hit(&ws.join("memory/../memory/approvals.db")).is_some());
        assert!(p.write_hit(&ws.join("nucleus.toml")).is_some(), "unsealed: nucleus.toml is protected");
        assert!(p.write_hit(&PathBuf::from("/x/.claude/settings.local.json")).is_some());
        assert!(p.write_hit(&ws.join("src/main.rs")).is_none());
        let sealed = crate::config::ApprovalsConfig { seal: SealState::Sealed, ..Default::default() };
        assert!(Protected::for_workspace(ws, &sealed).write_hit(&ws.join("nucleus.toml")).is_none());
        let totp = super::super::totp::expand(&cfg.dashboard.totp_secret_file);
        assert!(p.read_hit(&totp).is_some());
        // The dashboard's device-cookie key: a read is refused like the
        // secret's (dashboard access, ruled 2026-11-20).
        assert!(p.read_hit(&super::super::device::key_path(&cfg.dashboard.totp_secret_file)).is_some());
        assert!(p.read_hit(&ws.join("nucleus.toml")).is_none());
        // The passkey store and its sidecars (ADR-040 §6).
        let passkeys = super::super::passkey::Store::from_config(&cfg.dashboard).path;
        assert!(p.read_hit(&passkeys).is_some());
        assert!(p.write_hit(&super::super::passkey::sidecar(&passkeys, "tmp")).is_some());
        assert!(p.write_hit(&super::super::passkey::sidecar(&passkeys, "lock")).is_some());
        assert!(p.write_hit(&PathBuf::from("/elsewhere/operator-passkeys")).is_some(), "by name too");
    }

    #[test]
    fn the_passkey_relying_party_is_sealed_and_an_older_seal_still_verifies() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("seal");
        let mut cfg = crate::config::ApprovalsConfig::default();
        cfg.dashboard.confirmation = "totp,passkey".into();
        cfg.dashboard.passkey_origin = "https://dash.example.test".into();
        cfg.dashboard.passkey_rp_id = "dash.example.test".into();
        write_seal(&p, &cfg).unwrap();
        // A session points the relying party at its own site.
        let mut changed = cfg.clone();
        changed.dashboard.passkey_origin = "https://evil.example.test".into();
        changed.dashboard.passkey_rp_id = "evil.example.test".into();
        changed.dashboard.passkey_file = "/tmp/its-own-passkeys".into();
        overlay_from(&p, &mut changed);
        assert_eq!(changed.seal, SealState::Sealed);
        assert_eq!(changed.dashboard.passkey_origin, "https://dash.example.test");
        assert_eq!(changed.dashboard.passkey_rp_id, "dash.example.test");
        assert_eq!(changed.dashboard.passkey_file, crate::approvals::passkey::DEFAULT_FILE);

        // A seal written before the passkey fields existed: its text has
        // none of them and its MAC still verifies.
        let mut old = crate::config::ApprovalsConfig::default();
        old.dashboard.confirmation = "totp".into();
        old.dashboard.passkey_file.clear();
        write_seal(&p, &old).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("passkey"), "{text}");
        let mut now = crate::config::ApprovalsConfig::default();
        now.dashboard.passkey_origin = "https://dash.example.test".into();
        overlay_from(&p, &mut now);
        assert_eq!(now.seal, SealState::Sealed);
        assert_eq!(now.dashboard.passkey_file, crate::approvals::passkey::DEFAULT_FILE);
        assert_eq!(now.dashboard.passkey_origin, "", "no sealed relying party: passkeys are refused until a new seal");
    }
}
