//! Intake from every surface (ADR-049 §3.6, package C12): WhatsApp, the
//! dashboard and the terminal call [`from_words`] with the operator's own
//! words; nothing else reaches intake's model.
//!
//! - WhatsApp: the DM chat session runs `nucleus intake latest`, which takes
//!   no text: [`latest`] reads the stored operator DM rows its current turn
//!   covers (`work_inbound`, `sender = operator` as `isOperatorId` decided,
//!   stamped when they arrived), each once, in order. A row the work
//!   interpreter handled is never taken, and a row intake takes is never
//!   handled by the work interpreter afterwards
//!   ([`crate::work::store::claim_for_intake`]).
//! - The dashboard: `POST /work/api/start` with the operator's text.
//! - The terminal: `nucleus intake --words -`.
//!
//! Review C12-01. A forwarded message is another person's text: it never
//! reaches intake's model and never becomes a request; intake answers with a
//! code-owned text that asks him to write what he wants done (the forwarded
//! text is not stored or used). A voice note is his words through a
//! transcription that can be wrong: its reading is stored, and the question
//! shows the transcript (one plain line, through the secret guard, cut at
//! [`TRANSCRIPT_PREVIEW_CHARS`] with the count of the rest) and the reading
//! (kind, profile, repository). Only his confirmation of that exact stored
//! transcript (its SHA-256 is the confirmation's bound hash) starts it; then
//! it is treated as his typed words. Every answer to him is a code-owned
//! text with the run or task number and its dashboard link; nothing of the
//! model's answer is sent.

use super::store::{self, NewArrival, Origin};
use super::{run_once, IntakeCtx, IntakeLock, Outcome};
use anyhow::Result;

/// A reading of these input kinds is confirmed before it starts work: a
/// voice note (a forwarded message is never read).
pub fn needs_confirmation(input_kind: &str) -> bool {
    input_kind != "text" && input_kind != FORWARDED
}

/// The input kind of a forwarded message (the WhatsApp bot's `typedKind`).
pub const FORWARDED: &str = "forwarded";

/// How much of a voice transcript the confirmation question shows.
pub const TRANSCRIPT_PREVIEW_CHARS: usize = 300;

/// The SHA-256 of a stored transcript: the hash a confirmation is bound to.
pub fn words_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// The transcript as the question shows it: credentials redacted (the
/// secret guard's rules of the workspace's `.env` and the credential
/// shapes), one plain line, cut at [`TRANSCRIPT_PREVIEW_CHARS`] with the
/// count of the rest.
pub fn transcript_preview(ws: &std::path::Path, text: &str) -> String {
    let red = crate::secret_filter::CredentialRules::from_workspace(ws).redact(text).text;
    let line = crate::work::publish::plain_line(&red, usize::MAX);
    let n = line.chars().count();
    if n <= TRANSCRIPT_PREVIEW_CHARS {
        return line;
    }
    let head: String = line.chars().take(TRANSCRIPT_PREVIEW_CHARS).collect();
    format!("{head}… (+{} more characters)", n - TRANSCRIPT_PREVIEW_CHARS)
}

/// The operator's words from `source` (`terminal`, `whatsapp-dm`,
/// `dashboard`) as one arrival (`external_id` unique per message), read by
/// the model and started, or held for his confirmation. Returns the
/// arrival and what happened to it.
pub async fn from_words(
    ctx: &IntakeCtx<'_>,
    lock: &IntakeLock,
    source: &str,
    external_id: &str,
    text: &str,
    input_kind: &str,
) -> Result<(i64, Outcome)> {
    let confirm = needs_confirmation(input_kind);
    let forwarded = input_kind == FORWARDED;
    let (id, new) = store::arrive(
        &ctx.db,
        &NewArrival {
            source,
            external_id,
            origin: Origin::Words,
            // A forwarded message's text is not stored: nothing may read it.
            words: (!forwarded).then_some(text),
            event_id: None,
            repo: None,
            service: None,
            agent: None,
            may_start: true,
            confirm,
        },
    )
    .await?;
    let t = &ctx.work.cfg.texts;
    if !new {
        return Ok((id, Outcome::Unclear { arrival: id, text: t.intake_already.clone() }));
    }
    if forwarded {
        store::settle_unread(&ctx.db, id, &t.intake_forwarded).await?;
        return Ok((id, Outcome::Unclear { arrival: id, text: t.intake_forwarded.clone() }));
    }
    let out = run_once(ctx, lock, Some(id)).await?;
    if let Some(o) = out.into_iter().find(|o| outcome_arrival(o) == id) {
        return Ok((id, o));
    }
    // Assigned and held for the operator's confirmation.
    let a = store::arrival(&ctx.db, id).await?;
    match store::assignment(&ctx.db, id).await? {
        Some(s) if a.confirm => {
            let repo = s.repo.as_deref().map(|r| format!(" in {r}")).unwrap_or_default();
            let transcript = transcript_preview(&ctx.work.ws, a.words.as_deref().unwrap_or_default());
            let text = crate::work::fill(&t.intake_confirm, &[("transcript", &transcript), ("kind", &s.kind), ("profile", &s.profile), ("repo", &repo)]);
            Ok((id, Outcome::Confirm { arrival: id, text }))
        }
        _ => Ok((id, Outcome::Unclear { arrival: id, text: t.intake_unclear.clone() })),
    }
}

pub fn outcome_arrival(o: &Outcome) -> i64 {
    match o {
        Outcome::Started { arrival, .. }
        | Outcome::Unassigned { arrival, .. }
        | Outcome::Unclear { arrival, .. }
        | Outcome::Failed { arrival, .. }
        | Outcome::Confirm { arrival, .. } => *arrival,
    }
}

pub fn outcome_text(o: &Outcome) -> &str {
    match o {
        Outcome::Started { text, .. }
        | Outcome::Unassigned { text, .. }
        | Outcome::Unclear { text, .. }
        | Outcome::Failed { text, .. }
        | Outcome::Confirm { text, .. } => text,
    }
}

/// What `intake latest` did with one stored DM row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LatestRow {
    /// The work interpreter handled it (a decision or an answer), or intake
    /// took it before: not taken.
    NotTaken,
    /// Intake read it: what happened, as sent to the operator.
    Taken(Outcome),
}

/// An operator DM message older than this is not taken from the terminal.
const TERMINAL_MAX_AGE_MINUTES: i64 = 15;

/// `nucleus intake latest`: the stored operator DM rows of the chat
/// session's current turn (`chat` = its chat id), or from the operator's
/// terminal (`chat` = None) the newest one of the last 15 minutes. Each row
/// is claimed first ([`crate::work::store::claim_for_intake`]); a taken
/// row's answer goes to the operator through the outbound queue
/// (code-owned), a reading that needs his confirmation asks him.
pub async fn latest(ctx: &IntakeCtx<'_>, lock: &IntakeLock, chat: Option<&str>) -> Result<Vec<LatestRow>> {
    let rows = match chat {
        Some(c) => crate::whatsapp_queue::current_turn_messages(&ctx.work.wa, c).await?,
        None => {
            let newest = crate::whatsapp_queue::latest_chat_message(&ctx.work.wa, None).await?;
            newest
                .into_iter()
                .filter(|r| {
                    chrono::DateTime::parse_from_rfc3339(&r.received_at)
                        .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_minutes() <= TERMINAL_MAX_AGE_MINUTES)
                        .unwrap_or(false)
                })
                .collect()
        }
    };
    let mut out = Vec::new();
    for row in rows {
        if row.sender != "operator" {
            continue;
        }
        let msg_ref = format!("wa:{}:{}", row.chat_id, row.wa_msg_id);
        if !crate::work::store::claim_for_intake(&ctx.work.db, &msg_ref, row.id, &row.item_key).await? {
            out.push(LatestRow::NotTaken);
            continue;
        }
        out.push(LatestRow::Taken(take_row(ctx, lock, &row, &msg_ref).await?));
    }
    Ok(out)
}

/// A claimed row: its arrival, the reading, the answer or the question.
async fn take_row(ctx: &IntakeCtx<'_>, lock: &IntakeLock, row: &crate::whatsapp_queue::WorkInbound, msg_ref: &str) -> Result<Outcome> {
    let (arrival, o) = from_words(ctx, lock, "whatsapp-dm", msg_ref, &row.text, &row.input_kind).await?;
    match &o {
        Outcome::Confirm { text, .. } => {
            crate::work::pipeline::ask_intake_confirmation(ctx.work, arrival, text, msg_ref, &words_hash(&row.text)).await?
        }
        other => crate::work::pipeline::intake_reply(ctx.work, outcome_text(other), msg_ref).await?,
    }
    Ok(o)
}

/// How far back the tick looks for claims without an arrival.
const LOST_CLAIM_MINUTES: i64 = 60;

/// Review C12-04: a row `intake latest` claimed whose arrival was not
/// stored (an error or a crash between the two databases) is answered by the
/// next tick: the tick has no intake model, so the arrival is recorded
/// unread (its text is not stored) and the operator gets the code-owned
/// `intake_retry` text, once (the arrival is unique by its message
/// reference). Returns the rows answered.
pub async fn take_lost_claims(ctx: &IntakeCtx<'_>, _lock: &IntakeLock) -> Result<usize> {
    let since = (chrono::Utc::now() - chrono::Duration::minutes(LOST_CLAIM_MINUTES)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let t = &ctx.work.cfg.texts;
    let mut n = 0;
    for (msg_ref, _) in crate::work::store::intake_claims_since(&ctx.work.db, &since).await? {
        if store::arrival_by_ref(&ctx.db, "whatsapp-dm", &msg_ref).await?.is_some() {
            continue;
        }
        let (id, new) = store::arrive(
            &ctx.db,
            &NewArrival {
                source: "whatsapp-dm",
                external_id: &msg_ref,
                origin: Origin::Words,
                words: None,
                event_id: None,
                repo: None,
                service: None,
                agent: None,
                may_start: true,
                confirm: false,
            },
        )
        .await?;
        if new {
            store::settle_unread(&ctx.db, id, &t.intake_retry).await?;
            crate::work::pipeline::intake_reply(ctx.work, &t.intake_retry, &msg_ref).await?;
            n += 1;
        }
    }
    Ok(n)
}

/// Whether any claim of the last hour lacks its arrival (cheap check for
/// the tick before it opens intake's context).
pub async fn has_lost_claims(work: &crate::work::pipeline::Ctx, db: &sqlx::SqlitePool) -> Result<bool> {
    let since = (chrono::Utc::now() - chrono::Duration::minutes(LOST_CLAIM_MINUTES)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for (msg_ref, _) in crate::work::store::intake_claims_since(&work.db, &since).await? {
        if store::arrival_by_ref(db, "whatsapp-dm", &msg_ref).await?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The operator answered the confirmation of arrival `arrival` (from the
/// work interpreter's confirmation path): `yes` starts its stored reading
/// when the stored transcript still has the hash the question was bound to
/// (`bound`, review C12-01), `no` drops it. Returns the code-owned answer.
pub async fn confirmed(work: &crate::work::pipeline::Ctx, arrival: i64, yes: bool, bound: Option<&str>) -> Result<String> {
    let t = &work.cfg.texts;
    let db = store::open(&work.ws).await?;
    if !yes {
        store::decline_arrival(&db, arrival, &t.intake_declined).await?;
        return Ok(t.intake_declined.clone());
    }
    let words = store::arrival(&db, arrival).await?.words.unwrap_or_default();
    if bound != Some(words_hash(&words).as_str()) {
        store::decline_arrival(&db, arrival, &t.intake_changed).await?;
        return Ok(t.intake_changed.clone());
    }
    if !store::confirm_arrival(&db, arrival).await? {
        return Ok(t.intake_already.clone());
    }
    let lock = super::lock(&work.ws, std::time::Duration::from_secs(120)).await?.ok_or_else(|| anyhow::anyhow!("intake is busy"))?;
    let ctx = IntakeCtx::open(work).await?;
    let out = run_once(&ctx, &lock, None).await?;
    Ok(out.iter().find(|o| outcome_arrival(o) == arrival).map(|o| outcome_text(o).to_string()).unwrap_or_else(|| t.intake_failed.clone()))
}
