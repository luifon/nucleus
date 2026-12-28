//! The same-origin check of the dashboard's mutating routes (the ADR-033 §7
//! threat model). It lived in the tasks handler until the tasks page was
//! removed (ADR-052, third round).

use axum::http::{header, HeaderMap};

/// Why a request is cross-site, or `None` when it is not. Every current
/// browser sends `Sec-Fetch-Site` to https and loopback addresses. Without
/// it, only `Origin` can show that a request is cross-site, and some requests
/// carry no `Origin`: for example a GET navigation, a GET for an image, a
/// script or a stylesheet without CORS, a HEAD without CORS, and a
/// same-origin GET. A request with neither header passes: for example curl on
/// the tailnet, or a cross-site GET navigation over plain http to a host that
/// is not loopback.
pub(crate) fn cross_site_reason(headers: &HeaderMap) -> Option<String> {
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if !matches!(site, "same-origin" | "none") {
            return Some(format!("cross-site request ({site})"));
        }
    }
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let origin_host = origin.split("://").nth(1).unwrap_or("");
        let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
        if origin_host.is_empty() || origin_host != host {
            return Some(format!("origin {origin} is not this dashboard"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn cross_site_requests_are_named() {
        assert!(cross_site_reason(&headers(&[])).is_none(), "curl on the tailnet");
        assert!(cross_site_reason(&headers(&[("sec-fetch-site", "same-origin")])).is_none());
        assert!(cross_site_reason(&headers(&[("sec-fetch-site", "cross-site")])).is_some());
        assert!(cross_site_reason(&headers(&[("sec-fetch-site", "same-site")])).is_some());
        assert!(cross_site_reason(&headers(&[("origin", "http://127.0.0.1:3000"), ("host", "127.0.0.1:3000")])).is_none());
        assert!(cross_site_reason(&headers(&[("origin", "https://attacker.example"), ("host", "127.0.0.1:3000")])).is_some());
    }
}
