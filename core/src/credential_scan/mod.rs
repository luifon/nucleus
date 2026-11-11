//! Credential cleanup scan (ADR-045 §5, ADR-028 Gate −1).
//!
//! `nucleus secrets scan` reads three stores read-only and finds the
//! credentials in them:
//!
//! - the Claude Code transcripts of this workspace
//!   ([`crate::session_index::transcripts_dir`], every regular file below
//!   it, so subagent transcripts and saved tool results are included);
//! - the session search index (`memory/session_index.db`, ADR-023), opened
//!   read-only;
//! - the Obsidian vault, every text file including the notes vault search
//!   excludes (`.git/` is skipped).
//!
//! Detection ([`detect`]) uses the credential shapes of
//! [`crate::secret_filter`], the credential values of `.env`, the
//! `label: value` rule of the vault's credential-note detector
//! ([`crate::vault::exclude::credential_value_spans`]) and a recovery-code
//! rule. A second pass searches every store for every value the first pass
//! found, so a value found in a vault note is also found where a transcript
//! quotes it.
//!
//! No value leaves the process. A finding has a kind, a location (file and
//! line, JSON pointer, or index row), a masked form (kinds and length) and a
//! keyed fingerprint: HMAC-SHA256 of the value under a per-machine key
//! ([`fingerprint`]). Findings with the same fingerprint form one group. The
//! report and a marks template are written under `.nucleus/secrets/`
//! (gitignored in this repository, and ignored inside the private
//! `.nucleus` repository by a `.gitignore` the scan writes).
//!
//! `nucleus secrets cleanup` ([`cleanup`]) reads the operator's marks
//! (important or unimportant for every group) and writes a dry-run plan: the
//! transcript lines and index rows that the cleanup would redact, and what
//! happens to each vault note. In this build it never modifies a store.

pub mod cleanup;
pub mod detect;
pub mod fingerprint;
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
