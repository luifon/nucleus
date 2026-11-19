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
//! A voice note or a forwarded message may not be his words: its reading is
//! stored and the operator confirms it first (the work interpreter's
//! confirmation rule: a `confirmations` row, 15 minutes). Every answer to
//! him is a code-owned text with the run or task number and its dashboard
//! link; nothing of the model's answer is sent.

use super::store::{self, NewArrival, Origin};
use super::{run_once, IntakeCtx, IntakeLock, Outcome};
use anyhow::Result;

/// A reading of these input kinds is confirmed before it starts work.
pub fn needs_confirmation(input_kind: &str) -> bool {
    input_kind != "text"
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
    let (id, new) = store::arrive(
        &ctx.db,
        &NewArrival {
            source,
            external_id,
            origin: Origin::Words,
            words: Some(text),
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
    let out = run_once(ctx, lock, Some(id)).await?;
    if let Some(o) = out.into_iter().find(|o| outcome_arrival(o) == id) {
        return Ok((id, o));
    }
    // Assigned and held for the operator's confirmation.
    let a = store::arrival(&ctx.db, id).await?;
    match store::assignment(&ctx.db, id).await? {
        Some(s) if a.confirm => {
            let text = crate::work::fill(&t.intake_confirm, &[("kind", &s.kind), ("profile", &s.profile)]);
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
        let (arrival, o) = from_words(ctx, lock, "whatsapp-dm", &msg_ref, &row.text, &row.input_kind).await?;
        match &o {
            Outcome::Confirm { text, .. } => crate::work::pipeline::ask_intake_confirmation(ctx.work, arrival, text, &msg_ref).await?,
            other => crate::work::pipeline::intake_reply(ctx.work, outcome_text(other), &msg_ref).await?,
        }
        out.push(LatestRow::Taken(o));
    }
    Ok(out)
}

/// The operator answered the confirmation of arrival `arrival` (from the
/// work interpreter's confirmation path): `yes` starts its stored reading,
/// `no` drops it. Returns the code-owned answer.
pub async fn confirmed(work: &crate::work::pipeline::Ctx, arrival: i64, yes: bool) -> Result<String> {
    let t = &work.cfg.texts;
    let db = store::open(&work.ws).await?;
    if !yes {
        store::decline_arrival(&db, arrival, &t.intake_declined).await?;
        return Ok(t.intake_declined.clone());
    }
    if !store::confirm_arrival(&db, arrival).await? {
        return Ok(t.intake_already.clone());
    }
    let lock = super::lock(&work.ws, std::time::Duration::from_secs(120)).await?.ok_or_else(|| anyhow::anyhow!("intake is busy"))?;
    let ctx = IntakeCtx::open(work).await?;
    let out = run_once(&ctx, &lock, None).await?;
    Ok(out.iter().find(|o| outcome_arrival(o) == arrival).map(|o| outcome_text(o).to_string()).unwrap_or_else(|| t.intake_failed.clone()))
}
