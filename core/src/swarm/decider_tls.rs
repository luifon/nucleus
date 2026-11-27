//! `nucleus instance check`'s row for the decider this node reports to
//! (ADR-049 §2.2; the installation is `tools/deploy/setup-decider.sh`): the
//! URL is https, the decider answers its health route, and the days left on
//! the certificate its TLS front serves, when the certificate can be read.
//! Under [`wire::DECIDER_CERT_WARN_DAYS`] days the check warns: the renewal
//! or the delivery of the certificate has failed.

use std::time::Duration;

use super::wire;

/// What one probe of the decider's URL found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    /// The health route answered (`Err`: why not, code-owned words and the
    /// transport's error).
    pub reachable: Result<(), String>,
    /// Whole days until the served certificate ends (negative after), when
    /// the certificate could be read.
    pub days_left: Option<i64>,
    /// The served leaf certificate (DER), when it could be read.
    pub served_der: Option<Vec<u8>>,
}

const DAY_MS: i64 = 86_400_000;

/// The certificate the decider's front presented to this node (review M5),
/// in `memory/`: written by the reporter from the connection of its reports
/// and from a daily probe (`check_served_daily`), read by
/// `swarm::notices`. Every node raises the line under the warning bound from
/// what it is really served, whatever the certificate machine reports.
pub const SERVED_FILE: &str = "memory/swarm/decider-cert-served.json";

/// What `SERVED_FILE` holds: the end of the served certificate and when it
/// was seen (Unix ms).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Served {
    pub not_after_wall: i64,
    pub seen_wall: i64,
}

/// Record a certificate seen on a connection to the decider (DER of the
/// peer's leaf). Unchanged ends are rewritten at most once an hour.
pub fn record_served(ws: &std::path::Path, der: &[u8], now_ms: i64) {
    let Some(not_after_wall) = der_not_after(der) else { return };
    if served(ws).is_some_and(|s| s.not_after_wall == not_after_wall && now_ms.saturating_sub(s.seen_wall) < 3_600_000) {
        return;
    }
    let v = serde_json::json!({ "format": 1, "not_after_wall": not_after_wall, "seen_wall": now_ms });
    let path = ws.join(SERVED_FILE);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = super::role::write_private(&path, v.to_string().as_bytes());
}

/// The recorded served certificate, if any (read as the status file is:
/// no link, no FIFO, small, bounded in time).
pub fn served(ws: &std::path::Path) -> Option<Served> {
    #[derive(serde::Deserialize)]
    struct F {
        format: u32,
        not_after_wall: i64,
        seen_wall: i64,
    }
    let b = super::notices::read_small_file(&ws.join(SERVED_FILE), 4096, Duration::from_secs(2))?;
    let f: F = serde_json::from_slice(&b).ok()?;
    (f.format == 1 && f.not_after_wall > 0).then_some(Served { not_after_wall: f.not_after_wall, seen_wall: f.seen_wall })
}

/// The peer certificate of a response's connection, DER.
pub fn peer_der(r: &reqwest::Response) -> Option<Vec<u8>> {
    r.extensions().get::<reqwest::tls::TlsInfo>().and_then(|t| t.peer_certificate()).map(<[u8]>::to_vec)
}

/// The daily check of the served certificate (review M5), for the case the
/// reports cannot read it (the certificate no longer verifies: no report
/// connection completes): one probe, bounded by `timeout`, when nothing was
/// recorded for a day. Only for an https URL.
pub async fn check_served_daily(ws: &std::path::Path, url: &str, timeout: Duration, now_ms: i64) {
    if !url.trim().starts_with("https://") || served(ws).is_some_and(|s| now_ms.saturating_sub(s.seen_wall) < DAY_MS) {
        return;
    }
    let p = tokio::time::timeout(timeout * 2 + Duration::from_secs(1), probe(url, None, timeout, now_ms)).await;
    if let Ok(Probe { served_der: Some(der), .. }) = p {
        record_served(ws, &der, now_ms);
    }
}

/// Probe `url` (the decider's base URL): its `/v1/health` route with the
/// system's trust roots (and `extra_root`, for tests). When the certificate
/// is not accepted, a second request that accepts any certificate reads
/// only its end; nothing else is sent.
pub async fn probe(url: &str, extra_root: Option<reqwest::Certificate>, timeout: Duration, now_ms: i64) -> Probe {
    let health = format!("{}/v1/health", url.trim().trim_end_matches('/'));
    let https = url.trim().starts_with("https://");
    let client = |accept_any: bool| {
        // No proxy (review L11): the probe goes straight to the decider.
        let mut b = reqwest::Client::builder().timeout(timeout).tls_info(true).no_proxy().redirect(reqwest::redirect::Policy::none());
        if let Some(c) = extra_root.clone() {
            b = b.add_root_certificate(c);
        }
        if accept_any {
            b = b.danger_accept_invalid_certs(true);
        }
        b.build()
    };
    let days = |der: &Option<Vec<u8>>| der.as_deref().and_then(der_not_after).map(|end| (end - now_ms).div_euclid(DAY_MS));
    let first = match client(false) {
        Ok(c) => c.get(&health).send().await,
        Err(e) => return Probe { reachable: Err(format!("no HTTP client: {e}")), days_left: None, served_der: None },
    };
    match first {
        Ok(r) => {
            let der = peer_der(&r);
            let reachable = if r.status().is_success() { Ok(()) } else { Err(format!("the health route answered {}", r.status())) };
            Probe { reachable, days_left: days(&der), served_der: der }
        }
        Err(e) => {
            let why = format!("{}", error_chain(&e));
            let mut der = None;
            if https {
                if let Ok(c) = client(true) {
                    if let Ok(r) = c.get(&health).send().await {
                        der = peer_der(&r);
                    }
                }
            }
            Probe { reachable: Err(why), days_left: days(&der), served_der: der }
        }
    }
}

fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        s.push_str(": ");
        s.push_str(&c.to_string());
        src = c.source();
    }
    s
}

/// The check's row and, under the warning bound, its warning line.
pub fn row(url: &Result<String, String>, probe: Option<&Probe>) -> (crate::instance::StateRow, Option<String>) {
    let name = "Swarm decider";
    let url = match url {
        Ok(u) => u,
        Err(e) => {
            return (crate::instance::StateRow { name, waiting: true, detail: format!("no decider URL: {e}") }, None);
        }
    };
    let https = url.trim().starts_with("https://");
    let mut parts = vec![if https { "https".to_string() } else { "not https (a test decider only)".to_string() }];
    let mut waiting = false;
    match probe.map(|p| &p.reachable) {
        Some(Ok(())) => parts.push("reachable".into()),
        Some(Err(e)) => {
            waiting = true;
            parts.push(format!("NOT reachable ({e})"));
        }
        None => {
            waiting = true;
            parts.push("not probed".into());
        }
    }
    let days = probe.and_then(|p| p.days_left);
    let mut warning = None;
    match days {
        Some(d) if d < 0 => parts.push("the certificate has EXPIRED".into()),
        Some(d) => parts.push(format!("certificate valid for {d} more day(s)")),
        None if https => parts.push("certificate not read".into()),
        None => {}
    }
    if let Some(d) = days.filter(|d| *d < wire::DECIDER_CERT_WARN_DAYS) {
        let when = if d < 0 { "has expired".to_string() } else { format!("ends in {d} day(s)") };
        warning = Some(format!(
            "The decider's certificate {when} (under {} days): its renewal or delivery has failed; see tools/deploy/README.md, The decider.",
            wire::DECIDER_CERT_WARN_DAYS
        ));
        waiting = true;
    }
    (crate::instance::StateRow { name, waiting, detail: parts.join(", ") }, warning)
}

/// Add the row to `report` when the swarm is on (no row when it is off).
pub async fn add_to(report: &mut crate::instance::Report) {
    let Ok(settings) = crate::config::Settings::load() else { return };
    if !settings.swarm.enabled {
        return;
    }
    let root = settings.identity.workspace_root.clone();
    let url = super::report::decider_url(&root, settings.instance.test).map_err(|e| format!("{e:#}"));
    let found = match &url {
        Ok(u) => Some(probe(u, None, Duration::from_secs(10), chrono::Utc::now().timestamp_millis()).await),
        Err(_) => None,
    };
    push_row(report, true, &url, found.as_ref());
}

/// The row and its warning into `report`; nothing when the swarm is off.
pub fn push_row(report: &mut crate::instance::Report, swarm_enabled: bool, url: &Result<String, String>, probe: Option<&Probe>) {
    if !swarm_enabled {
        return;
    }
    let (row, warning) = row(url, probe);
    report.states.push(row);
    report.warnings.extend(warning);
}

/// The end of a DER X.509 certificate's validity (Unix milliseconds):
/// `Certificate → tbsCertificate → validity → notAfter`.
pub fn der_not_after(der: &[u8]) -> Option<i64> {
    let (tag, cert, _) = tlv(der)?;
    if tag != 0x30 {
        return None;
    }
    let (tag, tbs, _) = tlv(cert)?;
    if tag != 0x30 {
        return None;
    }
    let mut rest = tbs;
    if rest.first() == Some(&0xa0) {
        rest = tlv(rest)?.2; // [0] version
    }
    for _ in 0..3 {
        rest = tlv(rest)?.2; // serialNumber, signature, issuer
    }
    let (tag, validity, _) = tlv(rest)?;
    if tag != 0x30 {
        return None;
    }
    let after_not_before = tlv(validity)?.2;
    let (tag, value, _) = tlv(after_not_before)?;
    let text = std::str::from_utf8(value).ok()?;
    let full = match tag {
        0x17 if text.len() == 13 => {
            let yy: i32 = text.get(0..2)?.parse().ok()?;
            format!("{}{}", if yy < 50 { 2000 + yy } else { 1900 + yy }, &text[2..])
        }
        0x18 if text.len() == 15 => text.to_string(),
        _ => return None,
    };
    let t = chrono::NaiveDateTime::parse_from_str(full.strip_suffix('Z')?, "%Y%m%d%H%M%S").ok()?;
    Some(t.and_utc().timestamp_millis())
}

/// One DER element: (tag, content, the bytes after it).
fn tlv(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *b.first()?;
    let first = *b.get(1)?;
    let (len, head) = if first < 0x80 {
        (first as usize, 2)
    } else {
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *b.get(2 + i)? as usize;
        }
        (len, 2 + n)
    };
    let end = head.checked_add(len)?;
    Some((tag, b.get(head..end)?, b.get(end..)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn date(ms: i64) -> (i32, u8, u8) {
        use chrono::Datelike;
        let d = chrono::DateTime::from_timestamp_millis(ms).unwrap();
        (d.year(), d.month() as u8, d.day() as u8)
    }

    /// A CA and a leaf for `localhost` that ends at `not_after_ms` (midnight
    /// of that day, UTC).
    fn certs(not_after_ms: i64) -> (rcgen::Certificate, rcgen::Certificate, rcgen::KeyPair) {
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = ca.self_signed(&ca_key).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let mut leaf = rcgen::CertificateParams::new(vec!["localhost".into()]).unwrap();
        let (y, m, d) = date(not_after_ms);
        leaf.not_after = rcgen::date_time_ymd(y, m, d);
        let leaf = leaf.signed_by(&key, &ca, &ca_key).unwrap();
        (ca, leaf, key)
    }

    /// A one-route HTTPS server on loopback that answers `ok`.
    async fn serve(leaf: &rcgen::Certificate, key: &rcgen::KeyPair) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_rustls::rustls;
        let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                rustls_pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((s, _)) = listener.accept().await else { return };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut s) = acceptor.accept(s).await {
                        let mut buf = [0u8; 2048];
                        let _ = s.read(&mut buf).await;
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok").await;
                        let _ = s.shutdown().await;
                    }
                });
            }
        });
        port
    }

    #[test]
    fn the_end_of_validity_is_read_from_the_certificate() {
        let now = chrono::Utc::now().timestamp_millis();
        let (_, leaf, _) = certs(now + 40 * DAY_MS);
        let end = der_not_after(leaf.der()).unwrap();
        let (y, m, d) = date(now + 40 * DAY_MS);
        assert_eq!(date(end), (y, m, d));
        assert_eq!(der_not_after(b"\x30\x03\x02\x01\x01"), None);
        assert_eq!(der_not_after(&[]), None);
    }

    #[tokio::test]
    async fn a_reachable_decider_with_ten_days_left_is_a_warning() {
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let now = chrono::Utc::now().timestamp_millis();
        let (ca, leaf, key) = certs(now + 10 * DAY_MS + DAY_MS / 2);
        let port = serve(&leaf, &key).await;
        let url = format!("https://localhost:{port}");
        let root = reqwest::Certificate::from_der(ca.der()).unwrap();
        let p = probe(&url, Some(root), Duration::from_secs(5), now).await;
        assert_eq!(p.reachable, Ok(()));
        let days = p.days_left.unwrap();
        assert!((9..=10).contains(&days), "{days}");
        let (r, w) = row(&Ok(url.clone()), Some(&p));
        assert!(r.detail.starts_with("https, reachable, certificate valid for"), "{}", r.detail);
        assert!(r.waiting);
        assert!(w.unwrap().contains("under 14 days"));
        // Without its CA the certificate is not accepted; its end is still read.
        let p = probe(&url, None, Duration::from_secs(5), now).await;
        assert!(p.reachable.is_err());
        assert!(p.days_left.is_some());
        let (r, _) = row(&Ok(url), Some(&p));
        assert!(r.detail.contains("NOT reachable"), "{}", r.detail);
    }

    /// Review M5: the daily check records the served certificate's end even
    /// when it does not verify (no report's connection can then see it).
    #[tokio::test]
    async fn the_daily_check_records_what_the_front_serves() {
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let now = chrono::Utc::now().timestamp_millis();
        let (_ca, leaf, key) = certs(now + 5 * DAY_MS);
        let port = serve(&leaf, &key).await;
        let ws = tempfile::tempdir().unwrap();
        let url = format!("https://localhost:{port}");
        check_served_daily(ws.path(), &url, Duration::from_secs(5), now).await;
        let s = served(ws.path()).expect("recorded");
        assert_eq!(date(s.not_after_wall), date(now + 5 * DAY_MS));
        assert_eq!(s.seen_wall, now);
        // Seen within the day: no second probe (the record is unchanged).
        check_served_daily(ws.path(), &url, Duration::from_secs(5), now + 3_600_000).await;
        assert_eq!(served(ws.path()).unwrap().seen_wall, now);
        // Not https: never probed.
        let other = tempfile::tempdir().unwrap();
        check_served_daily(other.path(), "http://127.0.0.1:1", Duration::from_secs(1), now).await;
        assert!(served(other.path()).is_none());
    }

    #[tokio::test]
    async fn a_certificate_with_time_left_is_no_warning() {
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let now = chrono::Utc::now().timestamp_millis();
        let (ca, leaf, key) = certs(now + 60 * DAY_MS);
        let port = serve(&leaf, &key).await;
        let url = format!("https://localhost:{port}");
        let p = probe(&url, Some(reqwest::Certificate::from_der(ca.der()).unwrap()), Duration::from_secs(5), now).await;
        let (r, w) = row(&Ok(url), Some(&p));
        assert!(!r.waiting, "{}", r.detail);
        assert_eq!(w, None);
    }

    #[test]
    fn no_row_when_the_swarm_is_off() {
        let mut report = crate::instance::Report { test: false, actions: vec![], paths: vec![], states: vec![], warnings: vec![] };
        let p = Probe { reachable: Ok(()), days_left: Some(3), served_der: None };
        push_row(&mut report, false, &Ok("https://decider.example.com:8443".into()), Some(&p));
        assert!(report.states.is_empty() && report.warnings.is_empty());
        push_row(&mut report, true, &Ok("https://decider.example.com:8443".into()), Some(&p));
        assert_eq!(report.states.len(), 1);
        assert_eq!(report.warnings.len(), 1);
        assert!(report.render().contains("Swarm decider"));
    }

    #[test]
    fn rows_without_a_url_or_without_tls() {
        let (r, w) = row(&Err("NUCLEUS_DECIDER_URL is not set".into()), None);
        assert!(r.waiting && r.detail.contains("NUCLEUS_DECIDER_URL"));
        assert_eq!(w, None);
        let p = Probe { reachable: Ok(()), days_left: None, served_der: None };
        let (r, w) = row(&Ok("http://127.0.0.1:7390".into()), Some(&p));
        assert_eq!(r.detail, "not https (a test decider only), reachable");
        assert_eq!(w, None);
        let p = Probe { reachable: Err("connection refused".into()), days_left: Some(-2), served_der: None };
        let (r, w) = row(&Ok("https://decider.example.com:8443".into()), Some(&p));
        assert!(r.detail.contains("EXPIRED") && r.waiting);
        assert!(w.unwrap().contains("has expired"));
    }
}
