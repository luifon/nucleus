//! Keys that are public by design (ADR-045 §5): a scan finding that matches
//! a provider shape but is meant to be shipped to every browser.
//!
//! - **Supabase API keys** are JWTs whose payload names the issuer
//!   (`supabase`) and a `role`. The `anon` key is embedded in every web
//!   client of the project and only grants what row-level security allows:
//!   [`PublicKind::SupabaseAnon`], pre-marked `not_secret`. The
//!   `service_role` key bypasses row-level security:
//!   [`PublicKind::SupabaseServiceRole`], a decision of high confidence.
//!   The role claim is inside the signed part of the token, so a token
//!   whose role was edited no longer verifies and grants nothing; reading
//!   the claim without the signature is enough to classify it. A user's
//!   session token (role `authenticated`) is neither and stays a provider
//!   shape.
//! - **Google browser keys** (`AIza…`) used by the Maps JavaScript API or a
//!   Firebase web configuration are written into web pages and restricted
//!   by HTTP referrer in the Google Cloud console. The key does not show
//!   whether that restriction is set, so such a key is tier `review`, not
//!   `not_secret`: the operator checks the restriction. Only the text
//!   around the key shows that it is a browser key ([`google_browser_context`]).
//!
//! Nothing here returns, logs or stores a value or a claim: the result is a
//! fixed kind.

use base64::Engine;
use std::ops::Range;

/// What a public-by-design check found about a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicKind {
    /// A Supabase `anon` API key: public by design.
    SupabaseAnon,
    /// A Supabase `service_role` API key: a secret that bypasses row-level
    /// security.
    SupabaseServiceRole,
}

impl PublicKind {
    /// The reason written into the report and the marks file.
    pub fn reason(self) -> &'static str {
        match self {
            PublicKind::SupabaseAnon => "supabase-anon",
            PublicKind::SupabaseServiceRole => "supabase-service-role",
        }
    }
}

/// The largest JWT payload decoded (the token is already a finding; this
/// bounds the work for a long one).
const MAX_PAYLOAD: usize = 8 * 1024;

/// The Supabase role of a JWT, or `None` when `v` is not a JWT, its payload
/// is not JSON, its issuer is not Supabase, or its role is another one.
pub fn supabase_key(v: &str) -> Option<PublicKind> {
    let mut parts = v.split('.');
    let (Some(header), Some(payload), Some(sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if !header.starts_with("eyJ") || sig.is_empty() || payload.len() > MAX_PAYLOAD {
        return None;
    }
    let bytes = zeroize::Zeroizing::new(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload.trim_end_matches('='))
            .ok()?,
    );
    #[derive(serde::Deserialize)]
    struct Claims {
        iss: Option<String>,
        role: Option<String>,
    }
    let claims: Claims = serde_json::from_slice(&bytes).ok()?;
    if !supabase_issuer(claims.iss.as_deref()?) {
        return None;
    }
    match claims.role.as_deref()? {
        "anon" => Some(PublicKind::SupabaseAnon),
        "service_role" => Some(PublicKind::SupabaseServiceRole),
        _ => None,
    }
}

/// The issuers of Supabase API keys: `supabase` (hosted projects),
/// `supabase-demo` (the self-hosted defaults), and the auth URL of a project
/// (`https://<ref>.supabase.co/auth/v1`), which newer API keys carry.
fn supabase_issuer(iss: &str) -> bool {
    if iss == "supabase" || iss == "supabase-demo" {
        return true;
    }
    let Some(rest) = iss.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    host.ends_with(".supabase.co") && host.len() > ".supabase.co".len()
}

/// How far before a key the context is read, in bytes.
const BEFORE: usize = 160;
/// How far around a key a Firebase web configuration is looked for.
const FIREBASE_AROUND: usize = 400;

/// Why the Google key at `r` in `text` is a browser key, or `None`:
///
/// - `maps-js`: it is the `key` parameter of a Maps JavaScript API URL
///   (`maps.googleapis.com/maps/api/js?…key=`), or the label just before it
///   names maps (`GOOGLE_MAPS_API_KEY=`, `googleMapsApiKey:`,
///   `VITE_MAPS_KEY=`);
/// - `firebase-web`: it is the `apiKey` of a Firebase web configuration
///   (an `authDomain` on `firebaseapp.com` or `web.app` near it).
///
/// The caller passes the range of a `credential-google` hit.
pub fn google_browser_context(text: &str, r: &Range<usize>) -> Option<&'static str> {
    let start = floor_char(text, r.start.saturating_sub(BEFORE));
    let before = &text[start..r.start];
    // Only the current line counts.
    let line = before.rsplit('\n').next().unwrap_or(before);
    let lower = line.to_ascii_lowercase();
    if let Some(i) = lower.rfind("maps.googleapis.com/maps/api/js") {
        let tail = &lower[i..];
        if (tail.ends_with("key=") || tail.ends_with("key%3d"))
            && !tail.contains(char::is_whitespace)
        {
            return Some("maps-js");
        }
    }
    let label = label_words(line);
    if label.contains("maps") {
        return Some("maps-js");
    }
    if label.ends_with("apikey") || label.ends_with("api_key") {
        let a = floor_char(text, r.start.saturating_sub(FIREBASE_AROUND));
        let b = ceil_char(text, (r.end + FIREBASE_AROUND).min(text.len()));
        let around = text[a..b].to_ascii_lowercase();
        if around.contains("authdomain")
            && (around.contains(".firebaseapp.com") || around.contains(".web.app"))
        {
            return Some("firebase-web");
        }
    }
    None
}

/// The identifier directly before a value, lowercase: the text before the
/// value with its separator (`=`, `:`, quotes, spaces) removed, back to the
/// previous character that cannot be in a name.
fn label_words(line: &str) -> String {
    let t = line
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '=' | ':'));
    let t = t.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`'));
    let start = t
        .char_indices()
        .rev()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    t[start..].to_ascii_lowercase()
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A synthetic JWT with the given payload JSON and a random-looking
    /// signature. Never a real token.
    pub fn jwt(payload: &str) -> String {
        let e = |s: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        format!(
            "{}.{}.{}",
            e(br#"{"alg":"HS256","typ":"JWT"}"#),
            e(payload.as_bytes()),
            e(b"synthetic-signature-for-tests-only-0123456789")
        )
    }

    /// A synthetic Google key shape (`AIza` + 35 characters).
    pub fn google_key(seed: char) -> String {
        format!(
            "AIza{}",
            std::iter::repeat_n(seed, 10)
                .chain("Synthetic0123456789Ab-_XYZ".chars())
                .take(35)
                .collect::<String>()
        )
    }

    #[test]
    fn supabase_roles_are_read_from_the_claim() {
        let anon = jwt(
            r#"{"iss":"supabase","ref":"abcdefghijklmnopqrst","role":"anon","iat":1700000000,"exp":2000000000}"#,
        );
        let service = jwt(
            r#"{"iss":"supabase","ref":"abcdefghijklmnopqrst","role":"service_role","iat":1700000000}"#,
        );
        let demo = jwt(r#"{"iss":"supabase-demo","role":"anon","exp":1983812996}"#);
        let url_iss = jwt(
            r#"{"iss":"https://abcdefghijklmnopqrst.supabase.co/auth/v1","role":"service_role"}"#,
        );
        assert_eq!(supabase_key(&anon), Some(PublicKind::SupabaseAnon));
        assert_eq!(
            supabase_key(&service),
            Some(PublicKind::SupabaseServiceRole)
        );
        assert_eq!(supabase_key(&demo), Some(PublicKind::SupabaseAnon));
        assert_eq!(
            supabase_key(&url_iss),
            Some(PublicKind::SupabaseServiceRole)
        );
    }

    #[test]
    fn other_tokens_are_not_supabase_keys() {
        // A user's session token, another issuer, no issuer, a look-alike
        // host, not JSON, not three parts.
        for p in [
            r#"{"iss":"https://abcdefghijklmnopqrst.supabase.co/auth/v1","role":"authenticated","sub":"x"}"#,
            r#"{"iss":"https://accounts.example.com","role":"anon"}"#,
            r#"{"role":"anon"}"#,
            r#"{"iss":"https://supabase.co.example.com/auth/v1","role":"anon"}"#,
            r#"{"iss":"https://.supabase.co/auth/v1","role":"anon"}"#,
            r#"not json"#,
        ] {
            assert_eq!(supabase_key(&jwt(p)), None, "{p}");
        }
        let t = jwt(r#"{"iss":"supabase","role":"anon"}"#);
        assert_eq!(supabase_key(&format!("{t}.extra")), None);
        assert_eq!(supabase_key(t.rsplit_once('.').unwrap().0), None);
        assert_eq!(supabase_key("eyJhbGciOiJIUzI1NiJ9.%%%.abc"), None);
    }

    #[test]
    fn google_browser_keys_are_recognized_by_their_context() {
        let k = google_key('m');
        let at = |text: &str| {
            let s = text.find(&k).unwrap();
            google_browser_context(text, &(s..s + k.len()))
        };
        let script = format!(
            r#"<script src="https://maps.googleapis.com/maps/api/js?libraries=places&key={k}&callback=init"></script>"#
        );
        assert_eq!(at(&script), Some("maps-js"));
        assert_eq!(
            at(&format!("NEXT_PUBLIC_GOOGLE_MAPS_API_KEY={k}")),
            Some("maps-js")
        );
        assert_eq!(
            at(&format!("  googleMapsApiKey: \"{k}\",")),
            Some("maps-js")
        );
        let firebase = format!(
            "const firebaseConfig = {{\n  apiKey: \"{k}\",\n  authDomain: \"demo-project.firebaseapp.com\",\n  projectId: \"demo-project\",\n}};"
        );
        assert_eq!(at(&firebase), Some("firebase-web"));
        // Not browser keys: a bare key, a server label, an apiKey without a
        // Firebase web configuration, another Google API URL, a maps URL on
        // an earlier line.
        assert_eq!(at(&format!("the key is {k}")), None);
        assert_eq!(at(&format!("GOOGLE_API_KEY={k}")), None);
        assert_eq!(at(&format!("apiKey: \"{k}\"")), None);
        assert_eq!(
            at(&format!(
                "https://www.googleapis.com/youtube/v3/search?key={k}"
            )),
            None
        );
        assert_eq!(
            at(&format!(
                "https://maps.googleapis.com/maps/api/js?key=\nother {k}"
            )),
            None
        );
    }
}
