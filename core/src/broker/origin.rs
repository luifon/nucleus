//! HTTPS origins and the destination check of ADR-045 §3.

use url::Url;

/// An HTTPS origin: scheme `https`, a host, and a port (443 when the URL
/// has none). Compared exactly; hosts are lowercase as `url` parses them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HttpsOrigin {
    pub host: String,
    pub port: u16,
}

impl HttpsOrigin {
    /// The origin of an HTTPS URL; `None` for any other scheme, a URL with
    /// user information, or a URL without a host.
    pub fn of(url: &Url) -> Option<Self> {
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        let host = url.host_str()?.to_ascii_lowercase();
        Some(Self { host, port: url.port_or_known_default()? })
    }

    /// Parse an origin written as `https://host[:port]` (no path other than
    /// `/`, no query, no fragment).
    pub fn parse(s: &str) -> Result<Self, String> {
        let url = Url::parse(s).map_err(|e| format!("{s:?} is not a URL: {e}"))?;
        if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
            return Err(format!("{s:?} is not an origin (it has a path, query or fragment)"));
        }
        Self::of(&url).ok_or_else(|| format!("{s:?} is not an https origin"))
    }

    pub fn serialize(&self) -> String {
        if self.port == 443 {
            format!("https://{}", self.host)
        } else {
            format!("https://{}:{}", self.host, self.port)
        }
    }
}

/// True when `url` is an HTTPS URL whose origin is one of `permitted`.
pub fn permitted(url: &Url, permitted: &[HttpsOrigin]) -> bool {
    HttpsOrigin::of(url).is_some_and(|o| permitted.contains(&o))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        let o = HttpsOrigin::parse("https://Login.Example.com").unwrap();
        assert_eq!(o.serialize(), "https://login.example.com");
        assert!(HttpsOrigin::parse("http://login.example.com").is_err());
        assert!(HttpsOrigin::parse("https://login.example.com/path").is_err());
        let set = vec![o];
        assert!(permitted(&Url::parse("https://login.example.com/a?b").unwrap(), &set));
        assert!(permitted(&Url::parse("https://login.example.com:443/").unwrap(), &set));
        assert!(!permitted(&Url::parse("https://login.example.com:8443/").unwrap(), &set));
        assert!(!permitted(&Url::parse("http://login.example.com/").unwrap(), &set));
        assert!(!permitted(&Url::parse("https://login.example.com.evil.test/").unwrap(), &set));
        assert!(!permitted(&Url::parse("https://user@login.example.com/").unwrap(), &set));
        assert!(!permitted(&Url::parse("about:blank").unwrap(), &set));
    }
}
