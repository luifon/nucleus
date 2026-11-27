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
}

const DAY_MS: i64 = 86_400_000;

/// Probe `url` (the decider's base URL): its `/v1/health` route with the
/// system's trust roots (and `extra_root`, for tests). When the certificate
/// is not accepted, a second request that accepts any certificate reads
/// only its end; nothing else is sent.
pub async fn probe(url: &str, extra_root: Option<reqwest::Certificate>, timeout: Duration, now_ms: i64) -> Probe {
    let health = format!("{}/v1/health", url.trim().trim_end_matches('/'));
    let https = url.trim().starts_with("https://");
    let client = |accept_any: bool| {
        let mut b = reqwest::Client::builder().timeout(timeout).tls_info(true).redirect(reqwest::redirect::Policy::none());
        if let Some(c) = extra_root.clone() {
            b = b.add_root_certificate(c);
        }
        if accept_any {
            b = b.danger_accept_invalid_certs(true);
        }
        b.build()
    };
    let days = |r: &reqwest::Response| {
        r.extensions()
            .get::<reqwest::tls::TlsInfo>()
            .and_then(|t| t.peer_certificate())
            .and_then(der_not_after)
            .map(|end| (end - now_ms).div_euclid(DAY_MS))
    };
    let first = match client(false) {
        Ok(c) => c.get(&health).send().await,
        Err(e) => return Probe { reachable: Err(format!("no HTTP client: {e}")), days_left: None },
    };
    match first {
        Ok(r) if r.status().is_success() => Probe { reachable: Ok(()), days_left: days(&r) },
        Ok(r) => Probe { reachable: Err(format!("the health route answered {}", r.status())), days_left: days(&r) },
        Err(e) => {
            let why = format!("{}", error_chain(&e));
            let mut days_left = None;
            if https {
                if let Ok(c) = client(true) {
                    if let Ok(r) = c.get(&health).send().await {
                        days_left = days(&r);
                    }
                }
            }
            Probe { reachable: Err(why), days_left }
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
        let p = Probe { reachable: Ok(()), days_left: Some(3) };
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
        let p = Probe { reachable: Ok(()), days_left: None };
        let (r, w) = row(&Ok("http://127.0.0.1:7390".into()), Some(&p));
        assert_eq!(r.detail, "not https (a test decider only), reachable");
        assert_eq!(w, None);
        let p = Probe { reachable: Err("connection refused".into()), days_left: Some(-2) };
        let (r, w) = row(&Ok("https://decider.example.com:8443".into()), Some(&p));
        assert!(r.detail.contains("EXPIRED") && r.waiting);
        assert!(w.unwrap().contains("has expired"));
    }
}
