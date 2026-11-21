//! Dashboard-owned push secrets, separated per canonical instance root.
//! Read routes never return a subscription, endpoint, auth or private key.
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use swarm_proto::{
    push,
    wire::{self, PushSubscription, Subscribe},
};
#[derive(Serialize, Deserialize)]
struct Private {
    vapid_pkcs8: String,
    #[serde(default)]
    subscriptions: Vec<PushSubscription>,
}
pub fn secret_dir(totp: &str) -> PathBuf {
    crate::approvals::totp::expand(totp)
        .parent()
        .unwrap_or(Path::new("."))
        .join("swarm-push")
}
fn file(ws: &Path, totp: &str) -> Result<PathBuf> {
    let root = ws.canonicalize()?;
    let hash = Sha256::digest(root.as_os_str().as_encoded_bytes());
    Ok(secret_dir(totp).join(format!("{:x}.json", hash)))
}
fn load(path: &Path) -> Result<Private> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}
fn save(path: &Path, p: &Private) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().context("push secret folder")?)?;
    std::fs::set_permissions(
        path.parent().unwrap(),
        std::fs::Permissions::from_mode(0o700),
    )?;
    super::role::write_private(path, &serde_json::to_vec(p)?)
}
/// Act route only: key generation is an operator action.
pub fn prepare(ws: &Path, totp: &str) -> Result<String> {
    let _lock = super::state::role_lock(ws)?;
    let path = file(ws, totp)?;
    let p = match std::fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => load(&path)?,
        Ok(_) => bail!("push-secret-not-a-file"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let p = Private {
                vapid_pkcs8: push::generate().map_err(anyhow::Error::msg)?,
                subscriptions: vec![],
            };
            save(&path, &p)?;
            p
        }
        Err(e) => return Err(e.into()),
    };
    push::public_key(&p.vapid_pkcs8).map_err(anyhow::Error::msg)
}
/// The primary signs and forwards the subscription. Its local private copy
/// survives a failed upload, so another click can retry without losing it.
pub async fn subscribe(ws: &Path, totp: &str, subscription: PushSubscription) -> Result<()> {
    let local = super::role::Local::load(ws)?;
    if !local.cfg.enabled {
        bail!("push-needs-swarm")
    }
    push::encrypt(&subscription, "validation").map_err(anyhow::Error::msg)?;
    let private = {
        let _lock = super::state::role_lock(ws)?;
        let path = file(ws, totp)?;
        let mut private = load(&path)?;
        private
            .subscriptions
            .retain(|s| s.endpoint != subscription.endpoint);
        private.subscriptions.push(subscription.clone());
        if private.subscriptions.len() > 16 {
            bail!("push-phone-limit")
        }
        save(&path, &private)?;
        private
    };
    let dashboard_link =
        super::notices::dashboard_link(ws).context("push-dashboard-link-missing")?;
    let q = Subscribe {
        node: local.node.clone(),
        instance_kind: local.instance,
        sent_at_wall: swarm_proto::clock::wall_ms(),
        subscription,
        vapid_pkcs8: private.vapid_pkcs8,
        notice_text: local
            .cfg
            .texts
            .no_primary
            .replace("{link}", &dashboard_link),
        dashboard_link,
    };
    let key = swarm_proto::keys::SigningKey::load(&crate::config::expand_home(&local.cfg.key_file))
        .map_err(anyhow::Error::msg)?;
    let url = super::report::decider_url(ws, local.instance == wire::InstanceKind::Test)?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let permit = super::gate::act(
        ws,
        &super::gate::Action {
            kind: super::gate::ActionKind::NodeCall,
            max: local.cfg.timing()?.request_timeout,
        },
    )?;
    let response = client
        .post(format!(
            "{}/v1/push-subscription",
            url.trim_end_matches('/')
        ))
        .timeout(permit.max())
        .json(&wire::seal(&key, &q))
        .send()
        .await?;
    if !response.status().is_success() {
        bail!("push-subscription-refused")
    }
    Ok(())
}
