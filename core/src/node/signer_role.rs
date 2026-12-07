//! The signer broker's own proof of the role (takeover acceptance
//! preparation, F-B; its review, M1; the design is in the ADR-049
//! implementation notes, "The broker's own proof of the role").
//!
//! The broker runs as its own OS user and cannot read the workspace's
//! settings, stored answer or outage state (each mode 0600). It decides
//! whether this node is the primary from what it can verify itself:
//!
//! - its root-owned configuration copy (`[swarm]` with the decider's key
//!   and the timing, `[nodes] name`, `[instance] test`);
//! - its own sleep-counting clock and boot identity;
//! - what it created or recorded itself: each report nonce it issued (the
//!   reporter asks for one immediately before it sends a report; the report
//!   carries it and the decider's signed answer echoes it) and each promise
//!   request it signed;
//! - the proof a primary-only request carries: the decider's signed answer
//!   and, on the outage path, the other nodes' signed promise replies.
//!
//! An answer counts from the issue of the nonce it echoes, never from when
//! the broker first sees it: the nonce is random and made by the broker
//! before the report exists, so no answer can be older than the broker's
//! knowledge of it, and an answer held back gains nothing. The state
//! survives a broker restart in `role-state.json` beside the key (the
//! signer user's 0700 folder); after a reboot only the highest term is
//! kept.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use swarm_proto::clock::Clock;
use swarm_proto::wire::{self, Answer, PromiseReply, PromiseRequest, Signed};

use crate::config::SwarmTiming;
use crate::swarm::role::Local;

/// The state file's name, beside the broker's key.
pub const STATE_FILE: &str = "role-state.json";
/// Format 2: report nonces (review M1). A format-1 file (report notices)
/// keeps only its highest term.
const STATE_FORMAT: u32 = 2;
/// The report nonces and promise records kept (the newest). A reporter
/// asks for one nonce per report; 64 cover far more than the longest
/// validity at the shortest report interval.
const KEEP: usize = 64;
/// The length of a report nonce in hex digits (128 random bits).
pub const NONCE_HEX: usize = 32;

/// What a primary-only request carries: the stored answer exactly as the
/// decider signed it, and on the outage path the latest counted promise
/// reply of every other node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleProof {
    pub answer: Signed,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub promises: Vec<Signed>,
}

impl RoleProof {
    /// The proof of the workspace at `ws` (read by the client, a process of
    /// the workspace user): None when no answer is stored.
    pub fn of_workspace(ws: &Path) -> Option<RoleProof> {
        // Review nit-2: an answer that cannot be read is named here; the
        // broker then only sees "no proof".
        let stored = match crate::swarm::role::load(ws) {
            Ok(s) => s?,
            Err(e) => {
                tracing::warn!(err = %format!("{e:#}"), "signer client: the stored answer cannot be read; the request goes without a proof of the role");
                return None;
            }
        };
        let outage = crate::swarm::outage::load(ws);
        let promises = if outage.active { outage.peers.iter().filter_map(|p| p.reply.clone()).collect() } else { Vec::new() };
        Some(RoleProof { answer: stored.answer, promises })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PromiseRecord {
    peer: String,
    nonce: String,
    term: u64,
    at_ms: u64,
}

/// A report nonce this broker issued.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct NonceRecord {
    nonce: String,
    /// The broker's sleep-counting clock at the issue, in ms.
    at_ms: u64,
    /// The SHA-256 of the one answer's body that used it (single use: no
    /// other answer may echo it afterwards).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    used_by: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    format: u32,
    /// The boot the clock readings below belong to.
    #[serde(default)]
    boot_id: String,
    #[serde(default)]
    highest_term: u64,
    /// The report nonces of this boot.
    #[serde(default)]
    nonces: Vec<NonceRecord>,
    #[serde(default)]
    promise_requests: Vec<PromiseRecord>,
}

fn sha256_hex(s: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// The broker's role check (`[swarm] enabled` in its own copy).
pub struct BrokerRole {
    local: Local,
    timing: SwarmTiming,
    state_path: PathBuf,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
}

impl BrokerRole {
    /// The role check from the broker's own configuration folder (its
    /// `nucleus.toml` copy): None with `[swarm]` off there (the broker then
    /// signs as before the swarm).
    pub fn open(config_dir: &Path, state_path: PathBuf, clock: Arc<dyn Clock>) -> Result<Option<Arc<BrokerRole>>> {
        let local = Local::load(config_dir).context("reading the broker's own [swarm] settings")?;
        if !local.cfg.enabled {
            return Ok(None);
        }
        Ok(Some(Arc::new(Self::with(local, state_path, clock)?)))
    }

    /// With given settings (`[swarm]` on).
    pub fn with(local: Local, state_path: PathBuf, clock: Arc<dyn Clock>) -> Result<BrokerRole> {
        let timing = local.cfg.timing()?;
        let boot = clock.boot_id().unwrap_or_default();
        let read = std::fs::read(&state_path).ok().and_then(|b| serde_json::from_slice::<State>(&b).ok());
        let state = match read {
            Some(mut s) if s.format == STATE_FORMAT || s.format == 1 => {
                if s.boot_id != boot || s.format != STATE_FORMAT {
                    // Another boot (the clock readings mean nothing now), or
                    // a format-1 file of report notices: only the highest
                    // term is kept.
                    s = State { format: STATE_FORMAT, boot_id: boot, highest_term: s.highest_term, ..Default::default() };
                }
                s
            }
            // A missing or unreadable state starts empty: no nonce issued
            // before this start is known, so no answer from before it counts.
            _ => State { format: STATE_FORMAT, boot_id: boot, ..Default::default() },
        };
        let r = BrokerRole { local, timing, state_path, clock, state: Mutex::new(state) };
        r.save(&r.state.lock().unwrap_or_else(|p| p.into_inner()))?;
        Ok(r)
    }

    fn save(&self, s: &State) -> Result<()> {
        crate::swarm::role::write_private(&self.state_path, &serde_json::to_vec(s)?)
    }

    /// Save `next` and only then make it the state in memory (review L3:
    /// a failed save leaves memory as the file is).
    fn commit(&self, current: &mut State, next: State) -> Result<(), String> {
        if *current != next {
            self.save(&next).map_err(|e| format!("{e:#}"))?;
            *current = next;
        }
        Ok(())
    }

    fn now_ms(&self) -> u64 {
        self.clock.now().as_millis() as u64
    }

    /// A new report nonce (review M1): random, recorded with this broker's
    /// clock reading now, for one report the reporter sends next.
    pub fn issue_nonce(&self) -> Result<String, String> {
        let nonce = crate::operator_auth::random_hex(NONCE_HEX / 2).map_err(|e| format!("{e:#}"))?;
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.clock.boot_id().as_deref() != Some(s.boot_id.as_str()) {
            return Err("this machine's boot identity cannot be read or changed".into());
        }
        let mut next = s.clone();
        next.nonces.push(NonceRecord { nonce: nonce.clone(), at_ms: self.now_ms(), used_by: None });
        let n = next.nonces.len();
        if n > KEEP {
            next.nonces.drain(..n - KEEP);
        }
        self.commit(&mut s, next)?;
        Ok(nonce)
    }

    /// A promise request this broker signs now (its body: the signed
    /// request the asked node verifies).
    pub fn record_promise_request(&self, target: &str, body: &str) -> Result<(), String> {
        let env: Signed = serde_json::from_str(body).map_err(|_| "not a signed promise request".to_string())?;
        let r: PromiseRequest = serde_json::from_str(&env.body).map_err(|_| "not a promise request".to_string())?;
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut next = s.clone();
        next.promise_requests.push(PromiseRecord { peer: target.to_string(), nonce: r.nonce, term: r.term, at_ms: self.now_ms() });
        let n = next.promise_requests.len();
        if n > KEEP {
            next.promise_requests.drain(..n - KEEP);
        }
        self.commit(&mut s, next)
    }

    /// Whether this node is the primary now, from `proof` alone: its term,
    /// or why not (code-owned words).
    pub fn verify(&self, proof: Option<&RoleProof>) -> Result<u64, String> {
        let Some(proof) = proof else { return Err("the request carries no proof of the role".into()) };
        let local = &self.local;
        if !swarm_proto::keys::valid_public_key(&local.cfg.decider_key) {
            return Err("[swarm] decider_key is not set to the decider's public key".into());
        }
        let a: Answer = wire::open(&local.cfg.decider_key, local.instance, &proof.answer)
            .map_err(|_| "the answer's signature does not verify with the decider's key".to_string())?;
        if a.to != local.node {
            return Err("the answer is for another node".into());
        }
        match a.primary.as_deref() {
            Some(p) if p == local.node => {}
            Some(p) => return Err(format!("the decider names {p} in term {}", a.term)),
            None => return Err(format!("the decider names nobody in term {}", a.term)),
        }
        let Some(nonce) = a.broker_nonce.as_deref() else {
            return Err(format!(
                "the answer to report {} echoes no nonce of this broker (a decider of an older build does not echo it: upgrade the decider; \
                 or the report was sent without one: see the reporter's log)",
                a.seq
            ));
        };
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.clock.boot_id().as_deref() != Some(s.boot_id.as_str()) {
            return Err("this machine's boot identity cannot be read or changed".into());
        }
        if a.term < s.highest_term {
            return Err(format!("the answer's term {} is lower than the highest term seen, {}", a.term, s.highest_term));
        }
        let Some(i) = s.nonces.iter().position(|r| r.nonce == nonce) else {
            return Err(format!("the answer to report {} echoes a nonce this broker did not issue in this boot", a.seq));
        };
        let body = sha256_hex(&proof.answer.body);
        if s.nonces[i].used_by.as_deref().is_some_and(|u| u != body) {
            return Err(format!("the nonce of the answer to report {} was already used by another answer", a.seq));
        }
        let n = s.nonces[i].at_ms;
        let mut next = s.clone();
        next.highest_term = next.highest_term.max(a.term);
        next.nonces[i].used_by = Some(body);
        self.commit(&mut s, next)?;
        let now = self.clock.now();
        let margin = self.timing.send_margin;
        let until = Duration::from_millis(n) + Duration::from_millis(a.validity_ms);
        if now + margin < until {
            return Ok(a.term);
        }
        // Decision B: the decider is out; the primary continues on every
        // other node's promise.
        if !local.cfg.outage_path {
            return Err(format!("the answer of term {} is no longer valid", a.term));
        }
        let e = self.outage_end(&a, n, &proof.promises, &s)?;
        if now + margin < e {
            Ok(a.term)
        } else {
            Err(format!("the answer of term {} is no longer valid and the promises' end has passed", a.term))
        }
    }

    /// `E = min(s_i + min(promised, promise_for) - promise_grace)` over every
    /// other node of the answer's list, each from a verified promise.
    fn outage_end(&self, a: &Answer, issued_ms: u64, promises: &[Signed], s: &State) -> Result<Duration, String> {
        let peers: Vec<_> = a.nodes.iter().filter(|n| n.name != self.local.node).collect();
        if peers.is_empty() {
            return Err("no other node can promise".into());
        }
        let mut end: Option<Duration> = None;
        for peer in peers {
            let reply = promises
                .iter()
                .filter(|p| wire::claimed_node(p).as_deref() == Some(peer.name.as_str()))
                .find_map(|p| wire::open::<PromiseReply>(&peer.public_key, self.local.instance, p).ok())
                .ok_or_else(|| format!("no verified promise of {}", peer.name))?;
            if reply.node != peer.name || reply.to != self.local.node || reply.term != a.term || reply.refused.is_some() {
                return Err(format!("{}'s reply is not a promise to this node in term {}", peer.name, a.term));
            }
            let Some(promised) = reply.promised_ms else { return Err(format!("{} promised nothing", peer.name)) };
            let Some(rec) = s.promise_requests.iter().find(|r| r.peer == peer.name && r.nonce == reply.nonce && r.term == a.term) else {
                return Err(format!("{}'s promise answers no request this broker signed in this boot", peer.name));
            };
            if rec.at_ms < issued_ms {
                return Err(format!("{}'s promise answers a request from before the answer's report", peer.name));
            }
            let len = Duration::from_millis(promised).min(self.timing.promise_for);
            let e = (Duration::from_millis(rec.at_ms) + len).saturating_sub(self.timing.promise_grace);
            end = Some(end.map_or(e, |x| x.min(e)));
        }
        end.ok_or_else(|| "no promise".into())
    }
}

/// The reporter's request for a report nonce on the broker's socket:
/// `{"report_nonce":{}}`; the broker answers `{"nonce":"<32 hex>"}`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NonceRequest {}

/// Ask the broker at `socket` for a report nonce (the reporter,
/// immediately before it builds a report). Blocking, with a short time
/// limit.
pub fn request_nonce(socket: &Path) -> Result<String> {
    use std::io::{BufRead, Read, Write};
    let s = std::os::unix::net::UnixStream::connect(socket).with_context(|| format!("connecting to the signer broker at {}", socket.display()))?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    s.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut line = serde_json::to_vec(&serde_json::json!({ "report_nonce": NonceRequest {} }))?;
    line.push(b'\n');
    (&s).write_all(&line)?;
    let mut out = String::new();
    std::io::BufReader::new((&s).take(4096)).read_line(&mut out)?;
    let v: serde_json::Value = serde_json::from_str(out.trim()).context("the signer broker's answer is not JSON")?;
    if let Some(n) = v.get("nonce").and_then(|e| e.as_str()).filter(|n| valid_nonce(n)) {
        return Ok(n.to_string());
    }
    match v.get("error").and_then(|e| e.as_str()) {
        // A broker of an older build reads the request as a signature
        // request and refuses it.
        Some(e) if e.contains("not a signature request") => anyhow::bail!(
            "the signer broker issues no report nonces (it is of an older build: {e}); install this build for it with tools/deploy/setup-signer-user.sh --apply"
        ),
        Some(e) => anyhow::bail!("the signer broker refused a report nonce: {e}"),
        None => anyhow::bail!("the signer broker gave no report nonce"),
    }
}

/// Whether `n` has a report nonce's form.
pub fn valid_nonce(n: &str) -> bool {
    n.len() == NONCE_HEX && wire::valid_broker_nonce(n)
}

/// The reporter's nonce for the workspace at `ws`: from the broker its
/// `[nodes] signer_socket` names; None without one. A failure is logged and
/// gives None: the report still goes (the broker then refuses primary-only
/// requests that rest on that report's answer).
pub fn nonce_for_workspace(ws: &Path) -> Option<String> {
    let (nodes, _) = crate::config::load_vault_sync(ws).ok()?;
    let socket = nodes.signer_socket.as_deref()?;
    match request_nonce(&crate::config::expand_home(socket)) {
        Ok(n) => Some(n),
        Err(e) => {
            tracing::warn!(err = %format!("{e:#}"), "swarm report: the signer broker issued no report nonce; primary-only requests are refused until a report carries one");
            None
        }
    }
}
