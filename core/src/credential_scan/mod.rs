//! Credential cleanup scan (ADR-045 §5, ADR-028 Gate −1).
//!
//! `nucleus secrets scan` reads every store that keeps a copy of what a
//! session saw or wrote ([`scan::Sources::discover`]), read-only: the
//! Claude Code project folders of the workspace and its git worktrees, the
//! Claude Code and Codex prompt histories, the Codex sessions, the Tier-2
//! notes, every `memory/session_index*.db`, the text columns of every other
//! `memory/*.db`, and the Obsidian vault.
//!
//! Detection ([`detect`]) uses the credential shapes of
//! [`crate::secret_filter`], the credential values of `.env`, the
//! `label: value` rule of the vault's credential-note detector
//! ([`crate::vault::exclude::credential_value_spans`]) and a recovery-code
//! rule. A value captured after a label is trimmed and dropped when it is
//! code or a placeholder ([`detect::code_or_placeholder`]). A second pass
//! searches every store for the first-pass values that are credentials by
//! shape, `.env` or credential note (never a label-only match), as whole
//! tokens, so a value found in a vault note is also found where a
//! transcript quotes it.
//!
//! No value leaves the process. A finding has a kind, a location (file and
//! line, JSON pointer, or index row), a masked form (kinds and length) and a
//! keyed fingerprint: HMAC-SHA256 of the value under a per-machine key
//! ([`fingerprint`]). Findings with the same fingerprint form one group. The
//! report and a marks template are written under `.nucleus/secrets/`
//! (gitignored in this repository, and ignored inside the private
//! `.nucleus` repository by a `.gitignore` the scan writes).
//!
//! Groups are ordered by tier (needs a decision, other, personal
//! information, auto-classified as not a secret), decision groups by
//! confidence, and named after their `.env` variable and label where known.
//! A label-only match in a session transcript or index is not a decision.
//! Keys that are public by design ([`public_keys`]) are classified by what
//! they are: a Supabase `anon` key is pre-marked `not_secret`, a Supabase
//! `service_role` key is a decision of high confidence, a Google browser key
//! (Maps JavaScript API, Firebase web configuration) is tier `review`. `nucleus secrets cleanup`
//! ([`cleanup`]) reads the operator's marks (important, unimportant or
//! not_secret for every group) and writes a dry-run plan: the transcript
//! lines, index rows and database cells that the cleanup would redact, and
//! what happens to each vault note. With `--apply --bots-stopped` it then
//! redacts those values in place ([`redact`]); without the operator's
//! complete marks file it refuses before reading or writing anything.

pub mod cleanup;
pub mod detect;
pub mod fingerprint;
pub mod public_keys;
pub mod redact;
pub mod scan;

use std::path::{Path, PathBuf};

/// Directory under the workspace root that holds the key, the reports, the
/// marks and the plans. Mode 0700.
pub const DIR: &str = ".nucleus/secrets";

/// The secrets directory, created with mode 0700 and a `.gitignore` that
/// ignores everything in it.
pub fn private_dir(workspace_root: &Path) -> anyhow::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let dir = workspace_root.join(DIR);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() {
        anyhow::bail!("{} is not a directory", dir.display());
    }
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        write_private(&ignore, b"*\n")?;
    }
    Ok(dir)
}

/// Write a file with mode 0600 through a temporary file and a rename.
pub fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Replace the panic message with its location only. A panic message can
/// quote the text being processed (a `str` slicing panic prints up to 256
/// characters of it), and the commands that hold credentials in memory
/// (`nucleus secrets`, `nucleus broker`) must not print one (review L6).
pub fn quiet_panics() {
    std::panic::set_hook(Box::new(|info| {
        let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_else(|| "unknown".into());
        eprintln!("internal error at {at} (message withheld: it may quote the text being read)");
    }));
}
