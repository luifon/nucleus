//! Operator authentication for dashboard and login service actions.

use anyhow::Result;
use std::path::Path;

pub mod device;
pub mod passkey;
pub mod totp;

/// `n` random bytes as hex, from the system's random source.
pub fn random_hex(n: usize) -> Result<String> {
    use anyhow::Context;
    use std::io::Read;
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .context("opening /dev/urandom")?
        .read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// A code-written notice to the operator's DM that is not about one request
/// (a dashboard or terminal code lockout, review M6). Queued once per key.
pub async fn notify_operator(workspace_root: &Path, body: &str, key: &str) -> Result<()> {
    let wa = crate::whatsapp_queue::open(workspace_root).await?;
    crate::whatsapp_queue::enqueue_text_once(
        &wa,
        crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
        body,
        "operator-auth",
        key,
    )
    .await?;
    wa.close().await;
    Ok(())
}

/// The lockout notice text (code-built only).
pub fn lockout_text(where_: &str, lockout: u32, hard: bool, until: u64) -> String {
    if hard {
        format!(
            "Nucleus operator-auth: too many wrong confirmation codes on the {where_}. Code checks are locked until you run              `nucleus operator-auth totp-unlock` in your terminal. If this was not you, something is guessing your code."
        )
    } else {
        let mins = until.saturating_sub(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        ) / 60;
        format!(
            "Nucleus operator-auth: wrong confirmation codes on the {where_} (lockout {lockout}); code checks are locked for              about {mins} minutes. If this was not you, something is guessing your code."
        )
    }
}
