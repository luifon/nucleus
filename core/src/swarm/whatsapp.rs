//! S9: device credentials are per machine; the backlog ledger is shared.
use anyhow::Result;
use serde::Serialize;
use std::path::Path;

pub const AUTH_DIR: &str = "messaging/whatsapp/auth";
pub fn linked(ws: &Path) -> bool {
    if ws.join(AUTH_DIR).join("unlinked.json").exists() {
        return false;
    }
    std::fs::read(ws.join(AUTH_DIR).join("creds.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|value| {
            value["registered"] == true
                && value["me"]["id"].as_str().is_some_and(|id| !id.is_empty())
        })
}

/// The test transports link no physical account. On live nodes this is a
/// preference, like returning, not a new election rule (D-S2's fallback).
pub fn qualify(ws: &Path, instance: super::wire::InstanceKind, state: &mut super::wire::NodeState) {
    if instance != super::wire::InstanceKind::Test && !linked(ws) {
        state.may_be_primary = false;
        state.why.push(super::wire::Reason::NoWhatsAppDevice);
    }
}

#[derive(Debug, Serialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export)]
pub struct WhatsAppBacklogRow {
    pub chat_id: String,
    pub wa_msg_id: String,
    #[ts(type = "number | null")]
    pub wa_timestamp: Option<i64>,
    pub received_at: String,
    pub text_preview: String,
    pub reason: String,
}

/// An existing replica can be read on every node. The bot owns schema
/// creation; a node whose replica predates S9 has an empty list until its
/// next clone, rather than migrating a worker's serving database.
pub async fn backlog(ws: &Path) -> Result<Vec<WhatsAppBacklogRow>> {
    let path = ws.join("memory/whatsapp.db");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let pool = crate::db::open_read_only(&path).await?;
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='whatsapp_backlog'",
    )
    .fetch_optional(&pool)
    .await?;
    let result = if exists.is_some() {
        sqlx::query_as("SELECT chat_id,wa_msg_id,wa_timestamp,received_at,text_preview,reason FROM whatsapp_backlog ORDER BY received_at DESC,chat_id,wa_msg_id LIMIT 200").fetch_all(&pool).await.map_err(Into::into)
    } else {
        Ok(Vec::new())
    };
    pool.close().await;
    result
}

/// Starts only the fixed local pairing module. That module owns the bot /
/// device locks and checks S3 immediately before its socket construction.
pub async fn link(ws: &Path) -> Result<()> {
    let local = super::role::Local::load(ws)?;
    anyhow::ensure!(
        local.instance != super::wire::InstanceKind::Test,
        "a test instance uses the fake/file transport and links no WhatsApp device"
    );
    let script = ws.join("messaging/whatsapp/dist/link_device.js");
    anyhow::ensure!(
        script.is_file(),
        "build the local WhatsApp package before linking this machine's device"
    );
    let timings = local.cfg.timing()?;
    let mut command = tokio::process::Command::new("node");
    command
        .arg(script)
        .arg("--workspace")
        .arg(ws)
        .env("NUCLEUS_WORKSPACE_ROOT", ws)
        .env("NUCLEUS_WHATSAPP_NUCLEUS_BIN", std::env::current_exe()?)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    let status = tokio::time::timeout(
        timings.whatsapp_link_timeout + timings.whatsapp_stop_timeout,
        command.status(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the bounded WhatsApp linking window ended"))??;
    anyhow::ensure!(
        status.success(),
        "the device was not linked ({status}); read the pairing module's refusal above"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_device_must_be_linked_in_this_instances_own_auth_folder() {
        let root = tempfile::tempdir().unwrap();
        assert!(!linked(root.path()));
        let dir = root.path().join(AUTH_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("creds.json");
        std::fs::write(&file, r#"{"registered":false,"me":{"id":"fixture"}}"#).unwrap();
        assert!(!linked(root.path()));
        std::fs::write(&file, r#"{"registered":true,"me":{"id":"fixture"}}"#).unwrap();
        assert!(linked(root.path()));
        let other = tempfile::tempdir().unwrap();
        assert!(
            !linked(other.path()),
            "a second node has no copied credentials"
        );
    }
    #[test]
    fn missing_device_is_a_live_preference_and_auth_guards_are_per_machine() {
        let root = tempfile::tempdir().unwrap();
        let state = super::super::wire::NodeState {
            working: true,
            may_be_primary: true,
            why: Vec::new(),
            copy: None,
        };
        let mut live = state.clone();
        qualify(
            root.path(),
            super::super::wire::InstanceKind::Live,
            &mut live,
        );
        assert!(!live.may_be_primary);
        assert_eq!(live.why, vec![super::super::wire::Reason::NoWhatsAppDevice]);
        assert!(live.working);
        let mut test = state;
        qualify(
            root.path(),
            super::super::wire::InstanceKind::Test,
            &mut test,
        );
        assert!(test.may_be_primary);
        for name in ["bot.guard.db", "device.guard.db"] {
            assert!(matches!(
                super::super::shared::kind_of(&root.path().join(AUTH_DIR).join(name)),
                Some(super::super::shared::Kind::Machine(_))
            ));
            assert!(super::super::shared::shared_name(name).is_none());
        }
    }
    #[tokio::test]
    async fn an_old_or_missing_replica_has_no_backlog_and_reading_creates_nothing() {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let root = tempfile::tempdir().unwrap();
            assert!(backlog(root.path()).await.unwrap().is_empty());
            assert!(!root.path().join("memory").exists());
            std::fs::create_dir_all(root.path().join("memory")).unwrap();
            let pool = crate::db::open(&root.path().join("memory/whatsapp.db"))
                .await
                .unwrap();
            sqlx::query("CREATE TABLE legacy(id INTEGER)")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
            assert!(backlog(root.path()).await.unwrap().is_empty());
        })
        .await
        .unwrap();
    }
    #[test]
    fn s9_timings_have_shared_defaults_and_never_allow_an_older_than_day_turn() {
        let mut config = crate::config::SwarmConfig::default();
        let timing = config.timing().unwrap();
        assert_eq!(
            timing.whatsapp_backlog_max_age,
            std::time::Duration::from_secs(24 * 60 * 60)
        );
        assert_eq!(
            timing.whatsapp_keepalive_every,
            std::time::Duration::from_secs(7 * 24 * 60 * 60)
        );
        assert_eq!(
            timing.whatsapp_keepalive_for,
            std::time::Duration::from_secs(10)
        );
        assert_eq!(
            timing.whatsapp_connect_timeout,
            std::time::Duration::from_secs(30)
        );
        assert_eq!(
            timing.whatsapp_link_timeout,
            std::time::Duration::from_secs(120)
        );
        assert_eq!(
            timing.whatsapp_stop_timeout,
            std::time::Duration::from_secs(5)
        );
        config.whatsapp_backlog_max_age = "25h".into();
        assert!(config.validate_timing().is_err());
        config.whatsapp_backlog_max_age = "24h".into();
        config.whatsapp_keepalive_every = "720h".into();
        assert!(config.validate_timing().is_err());
    }

    #[tokio::test]
    async fn reconciliation_keeps_a_completed_seen_status_and_the_old_backlog_ledger() {
        tokio::time::timeout(std::time::Duration::from_secs(20),async {
            use crate::swarm::{changes::{ChangeRecord,Applied},rules};
            use serde_json::json;
            let root=tempfile::tempdir().unwrap();let private=root.path().join("memory/swarm/return-base/schema/current-whatsapp.db");
            std::fs::create_dir_all(private.parent().unwrap()).unwrap();crate::db::open(&private).await.unwrap().close().await;
            super::super::base_schema::migrate_copy(root.path(),"whatsapp.db",&private).await.unwrap();
            let path=root.path().join("memory/whatsapp.db");std::fs::copy(&private,&path).unwrap();
            let pool=crate::db::open(&path).await.unwrap();
            sqlx::query("INSERT INTO seen_messages(chat_id,wa_msg_id,seen_at,status) VALUES('fixture-chat','fixture-message','now','received')").execute(&pool).await.unwrap();pool.close().await;
            let mut record:ChangeRecord=serde_json::from_value(json!({"id":"ab".repeat(16),"db":"whatsapp.db","table":"seen_messages","op":"update","key":{"chat_id":"fixture-chat","wa_msg_id":"fixture-message"},"before":{"status":"received"},"after":{"chat_id":"fixture-chat","wa_msg_id":"fixture-message","seen_at":"now","status":"handled"}})).unwrap();
            let rule=rules::rule_of("whatsapp.db","seen_messages").unwrap().rule;
            assert_eq!(crate::whatsapp_queue::apply_change(root.path(),&record,rule).await.unwrap(),Applied::Applied);
            record.id="ac".repeat(16);record.after.as_mut().unwrap().insert("status".into(),json!("received"));
            assert_eq!(crate::whatsapp_queue::apply_change(root.path(),&record,rule).await.unwrap(),Applied::Already);
            let mut old:ChangeRecord=serde_json::from_value(json!({"id":"ad".repeat(16),"db":"whatsapp.db","table":"whatsapp_backlog","op":"insert","key":{"chat_id":"fixture-chat","wa_msg_id":"old"},"before":null,"after":{"chat_id":"fixture-chat","wa_msg_id":"old","wa_timestamp":1,"received_at":"now","text_preview":"old question","reason":"older-than-backlog-limit"}})).unwrap();
            let rule=rules::rule_of("whatsapp.db","whatsapp_backlog").unwrap().rule;
            crate::whatsapp_queue::apply_change(root.path(),&old,rule).await.unwrap();old.id="ae".repeat(16);crate::whatsapp_queue::apply_change(root.path(),&old,rule).await.unwrap();
            let pool=crate::db::open_read_only(&path).await.unwrap();
            let status:String=sqlx::query_scalar("SELECT status FROM seen_messages").fetch_one(&pool).await.unwrap();assert_eq!(status,"handled");
            let count:i64=sqlx::query_scalar("SELECT COUNT(*) FROM whatsapp_backlog").fetch_one(&pool).await.unwrap();assert_eq!(count,1);pool.close().await;
        }).await.expect("S9 owning-applier time limit");
    }
}
