//! Recorded hashes for the skill learner's reviewer and checks against the
//! committed credential scanner. The operator records the reviewer with
//! `nucleus agents trust reviewer`.

use anyhow::{Context, Result, bail};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

/// Who recorded a hash.
pub const BY_OPERATOR: &str = "operator";
pub const BY_AUTO: &str = "auto";

pub fn reviewer_key(path: &Path) -> String {
    format!("reviewer:codex:{}", path.display())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn file_sha256(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Record `sha256` for `key`.
pub async fn record(pool: &SqlitePool, key: &str, sha256: &str, by: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO trusted_files (path, sha256, recorded_by, recorded_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(path) DO UPDATE SET sha256 = excluded.sha256, recorded_by = excluded.recorded_by,
                                          recorded_at = excluded.recorded_at",
    )
    .bind(key)
    .bind(sha256)
    .bind(by)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(())
}

/// The record of `key`: (sha256, recorded_by).
pub async fn recorded(pool: &SqlitePool, key: &str) -> Result<Option<(String, String)>> {
    Ok(sqlx::query_as("SELECT sha256, recorded_by FROM trusted_files WHERE path = ?1").bind(key).fetch_optional(pool).await?)
}

/// Resolve the reviewer binary to its canonical path.
pub fn reviewer_path(bin: &str) -> Result<PathBuf> {
    let p = crate::work::tools::resolve_bin(bin)?;
    p.canonicalize().with_context(|| format!("resolving {}", p.display()))
}

/// The reviewer binary at its canonical path when its hash is the one the
/// operator recorded; an error otherwise (never recorded, changed, gone).
pub async fn check_reviewer(pool: &SqlitePool, bin: &str) -> Result<PathBuf> {
    let path = reviewer_path(bin)?;
    let Some((sha, _)) = recorded(pool, &reviewer_key(&path)).await? else {
        bail!("the reviewer binary {} is not recorded; run `nucleus agents trust reviewer` from a terminal", path.display());
    };
    if file_sha256(&path)? != sha {
        bail!("the reviewer binary {} changed since the operator recorded it; check it and record it again", path.display());
    }
    Ok(path)
}

/// Record the reviewer binary `bin` as it is now.
pub async fn record_reviewer(pool: &SqlitePool, bin: &str) -> Result<(PathBuf, String)> {
    let path = reviewer_path(bin)?;
    let sha = file_sha256(&path)?;
    record(pool, &reviewer_key(&path), &sha, BY_OPERATOR).await?;
    Ok((path, sha))
}

/// The hash of `path` (for the immediate check before a spawn).
pub fn hash_file(path: &Path) -> Result<String> {
    file_sha256(path)
}

/// `tools/check-secrets.sh` must be the version committed at the
/// workspace's HEAD: a modified copy is not trusted to judge an automatic
/// edit. Git runs without the global or system configuration and hooks.
pub async fn check_secrets_script_committed(workspace_root: &Path) -> Result<()> {
    let rel = "tools/check-secrets.sh";
    let run = |args: Vec<String>| {
        let ws = workspace_root.to_path_buf();
        async move {
            let mut cmd = tokio::process::Command::new("git");
            for (k, _) in std::env::vars_os() {
                let k = k.to_string_lossy().into_owned();
                if k.starts_with("GIT_") {
                    cmd.env_remove(k);
                }
            }
            let out = cmd
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_OPTIONAL_LOCKS", "0")
                .arg("-C")
                .arg(&ws)
                .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"])
                .args(&args)
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output()
                .await
                .context("running git")?;
            anyhow::Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
        }
    };
    let committed = run(vec!["rev-parse".into(), format!("HEAD:{rel}")]).await?;
    let current = run(vec!["hash-object".into(), "--no-filters".into(), "--".into(), rel.into()]).await?;
    match (committed, current) {
        (Some(a), Some(b)) if a == b && !a.is_empty() => Ok(()),
        _ => bail!("{rel} differs from the workspace's last commit (or is missing); the automatic edits run only with the committed version"),
    }
}
