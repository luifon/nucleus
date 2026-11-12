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
//!   around the key shows that it is a browser key ([`google_browser_context`]),
//!   and only evidence a server key cannot have counts (a Maps JavaScript
//!   URL, a public bundler name, the `apiKey` of a Firebase web
//!   configuration).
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
///
/// `anon` (review M3): only an API key, never a user's access token, which
/// is a bearer secret whatever role a custom access-token hook gave it.
/// The issuer must be `supabase` with a `ref` claim, or `supabase-demo`
/// (the self-hosted defaults, which have no `ref`), and no session claim
/// may be present (`sub`, `session_id`, `email`, `phone`, `aud`, `amr`,
/// `aal`, `is_anonymous`, `user_metadata`, `app_metadata`). A user token
/// carries the project's auth URL as its issuer; that issuer never makes
/// a key `anon`.
///
/// `service_role`: also with the auth URL issuer (the conservative
/// direction: a high-confidence decision).
pub fn supabase_key(v: &str) -> Option<PublicKind> {
    use serde::de::IgnoredAny;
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
    // Only `iss` and `role` are read; the other claims are only checked
    // for presence, never copied. A claim present with the value `null`
    // reads as absent (`Option`); a token whose session claims are all null
    // is not a user's session token (review round 2 N8).
    #[derive(serde::Deserialize)]
    struct Claims {
        iss: Option<String>,
        role: Option<String>,
        #[serde(rename = "ref")]
        project_ref: Option<IgnoredAny>,
        sub: Option<IgnoredAny>,
        session_id: Option<IgnoredAny>,
        email: Option<IgnoredAny>,
        phone: Option<IgnoredAny>,
        aud: Option<IgnoredAny>,
        amr: Option<IgnoredAny>,
        aal: Option<IgnoredAny>,
        is_anonymous: Option<IgnoredAny>,
        user_metadata: Option<IgnoredAny>,
        app_metadata: Option<IgnoredAny>,
    }
    let c: Claims = serde_json::from_slice(&bytes).ok()?;
    let iss = c.iss.as_deref()?;
    match c.role.as_deref()? {
        "anon" => {
            let api_issuer = (iss == "supabase" && c.project_ref.is_some()) || iss == "supabase-demo";
            let session = c.sub.is_some()
                || c.session_id.is_some()
                || c.email.is_some()
                || c.phone.is_some()
                || c.aud.is_some()
                || c.amr.is_some()
                || c.aal.is_some()
                || c.is_anonymous.is_some()
                || c.user_metadata.is_some()
                || c.app_metadata.is_some();
            (api_issuer && !session).then_some(PublicKind::SupabaseAnon)
        }
        "service_role" => supabase_issuer(iss).then_some(PublicKind::SupabaseServiceRole),
        _ => None,
    }
}

/// The issuers that make a `service_role` claim a Supabase key:
/// `supabase` (hosted projects), `supabase-demo` (the self-hosted
/// defaults), and the auth URL of a project
/// (`https://<ref>.supabase.co/auth/v1`).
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
/// How far around a key the enclosing object or `.env` block is read.
const BLOCK: usize = 2000;
/// Lines of a `FIREBASE_*` block read on each side of the key.
const ENV_BLOCK_LINES: usize = 12;

/// Prefixes that bundlers expose to the browser (review M2).
const PUBLIC_PREFIXES: &[&str] = &["next_public_", "vite_", "react_app_", "expo_public_"];
/// Words that name a server-side Google key (review M2).
const SERVER_WORDS: &[&str] = &["server", "backend", "geocod", "places", "routes", "secret", "private", "admin"];

/// `label` (lowercase, as [`label_words`] returns it) with `-` and `.`
/// read as `_`.
fn norm(label: &str) -> String {
    label.replace(['-', '.'], "_")
}

/// A label of a client-side Maps key: a bundler's public prefix and a name
/// ending in `maps_api_key` (`NEXT_PUBLIC_GOOGLE_MAPS_API_KEY`), or
/// `googleMapsApiKey` (a property of a web app's configuration); never a
/// name with a server word.
fn maps_browser_label(label: &str) -> bool {
    let l = norm(label);
    if SERVER_WORDS.iter().any(|w| l.contains(w)) {
        return false;
    }
    let last = l.rsplit('_').next().unwrap_or("");
    (PUBLIC_PREFIXES.iter().any(|p| l.starts_with(p)) && l.ends_with("maps_api_key")) || last == "googlemapsapikey" || l == "googlemapsapikey"
}

/// A `.env` variable name that names a browser key whatever the text
/// around it: a public Maps name ([`maps_browser_label`]) or a name ending
/// in `firebase_api_key` without a server word. Only such a name lets a
/// browser key drop its `env-credential` reason (review M1).
pub fn browser_key_env_name(name: &str) -> bool {
    let l = norm(&name.to_ascii_lowercase());
    maps_browser_label(&l) || (l.ends_with("firebase_api_key") && !SERVER_WORDS.iter().any(|w| l.contains(w)))
}

/// Why the Google key at `r` in `text` is a browser key, or `None`. Only
/// evidence that a server key cannot have counts; in doubt the key keeps
/// its other reasons (reviews M1, M2):
///
/// - `maps-js`: it is the `key` parameter of a Maps JavaScript API URL
///   (`maps.googleapis.com/maps/api/js?…key=`), or its label is a
///   client-side Maps name ([`maps_browser_label`]);
/// - `firebase-web`: it is the `apiKey` property of a Firebase web
///   configuration object (label `apiKey`, in the same braces as an
///   `authDomain` on `firebaseapp.com` or `web.app`), or a
///   `*FIREBASE_API_KEY=` line in a block of adjacent `*FIREBASE_*=` lines
///   that holds such an `*FIREBASE_AUTH_DOMAIN`.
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
    if maps_browser_label(&label) {
        return Some("maps-js");
    }
    let l = norm(&label);
    let last = l.rsplit('_').next().unwrap_or("");
    if last == "apikey" && firebase_object(text, r) {
        return Some("firebase-web");
    }
    if l.ends_with("firebase_api_key") && !SERVER_WORDS.iter().any(|w| l.contains(w)) && firebase_env_block(text, r) {
        return Some("firebase-web");
    }
    None
}

/// The key at `r` is inside a `{ … }` object (at most [`BLOCK`] bytes on
/// each side) that also has an `authDomain` on `firebaseapp.com` or
/// `web.app`.
fn firebase_object(text: &str, r: &Range<usize>) -> bool {
    let bytes = text.as_bytes();
    let lo = r.start.saturating_sub(BLOCK);
    let hi = (r.end + BLOCK).min(bytes.len());
    // Braces inside strings and comments do not count (review round 2 N8).
    let code = code_mask(text, hi);
    let mut depth = 0i32;
    let mut open = None;
    for i in (lo..r.start).rev() {
        if !code[i] {
            continue;
        }
        match bytes[i] {
            b'}' => depth += 1,
            b'{' if depth == 0 => {
                open = Some(i);
                break;
            }
            b'{' => depth -= 1,
            _ => {}
        }
    }
    let Some(open) = open else { return false };
    let mut depth = 0i32;
    let mut close = None;
    for (i, b) in bytes.iter().enumerate().take(hi).skip(r.end) {
        if !code[i] {
            continue;
        }
        match b {
            b'{' => depth += 1,
            b'}' if depth == 0 => {
                close = Some(i);
                break;
            }
            b'}' => depth -= 1,
            _ => {}
        }
    }
    let Some(close) = close else { return false };
    let block = text[open..=close].to_ascii_lowercase();
    static AUTH: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let auth = AUTH.get_or_init(|| {
        regex::Regex::new(r#"["']?authdomain["']?\s*[:=]\s*["'`][a-z0-9.-]+\.(?:firebaseapp\.com|web\.app)["'`]"#).unwrap()
    });
    auth.is_match(&block)
}

/// For each byte of `text[..end]`, whether it is code: not inside a
/// quoted string (`"`, `'`, `` ` ``, with backslash escapes) or a `//` or
/// `/* */` comment. Read from the start of the text, so the state at any
/// byte is the state a JavaScript or JSON reader has there.
fn code_mask(text: &str, end: usize) -> Vec<bool> {
    let b = text.as_bytes();
    let mut out = vec![true; end];
    #[derive(Clone, Copy, PartialEq)]
    enum S {
        Code,
        Str(u8),
        Line,
        Block,
    }
    let mut st = S::Code;
    let mut i = 0;
    while i < end {
        let c = b[i];
        match st {
            S::Code => match c {
                b'"' | b'\'' | b'`' => {
                    st = S::Str(c);
                    out[i] = false;
                }
                b'/' if b.get(i + 1) == Some(&b'/') => {
                    st = S::Line;
                    out[i] = false;
                }
                b'/' if b.get(i + 1) == Some(&b'*') => {
                    st = S::Block;
                    out[i] = false;
                }
                _ => {}
            },
            S::Str(q) => {
                out[i] = false;
                if c == b'\\' {
                    if i + 1 < end {
                        out[i + 1] = false;
                    }
                    i += 2;
                    continue;
                }
                if c == q {
                    st = S::Code;
                }
            }
            S::Line => {
                out[i] = false;
                if c == b'\n' {
                    st = S::Code;
                }
            }
            S::Block => {
                out[i] = false;
                if c == b'*' && b.get(i + 1) == Some(&b'/') {
                    if i + 1 < end {
                        out[i + 1] = false;
                    }
                    i += 2;
                    st = S::Code;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

/// The key's line is a `*FIREBASE_API_KEY=` line in a block of adjacent
/// `*FIREBASE_*=` lines that holds a `*FIREBASE_AUTH_DOMAIN=` on
/// `firebaseapp.com` or `web.app`.
fn firebase_env_block(text: &str, r: &Range<usize>) -> bool {
    static LINE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static AUTH: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let line_re = LINE.get_or_init(|| regex::Regex::new(r"^\s*(?:export\s+)?[a-z0-9_]*firebase_[a-z0-9_]*\s*=").unwrap());
    let auth = AUTH.get_or_init(|| {
        regex::Regex::new(r#"^\s*(?:export\s+)?[a-z0-9_]*firebase_auth_domain\s*=\s*["']?[a-z0-9.-]+\.(?:firebaseapp\.com|web\.app)["']?\s*$"#).unwrap()
    });
    let line_start = text[..r.start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = text[r.end..].find('\n').map(|i| r.end + i).unwrap_or(text.len());
    let own = text[line_start..line_end].to_ascii_lowercase();
    if !line_re.is_match(&own) {
        return false;
    }
    let up: Vec<String> = text[..line_start].lines().rev().take(ENV_BLOCK_LINES).map(str::to_ascii_lowercase).collect();
    let down: Vec<String> = text[line_end..].lines().skip(usize::from(line_end < text.len())).take(ENV_BLOCK_LINES).map(str::to_ascii_lowercase).collect();
    up.iter()
        .take_while(|l| line_re.is_match(l))
        .chain(down.iter().take_while(|l| line_re.is_match(l)))
        .any(|l| auth.is_match(l))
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
        let t = jwt(r#"{"iss":"supabase","ref":"abcdefghijklmnopqrst","role":"anon"}"#);
        assert_eq!(supabase_key(&t), Some(PublicKind::SupabaseAnon));
        assert_eq!(supabase_key(&format!("{t}.extra")), None);
        assert_eq!(supabase_key(t.rsplit_once('.').unwrap().0), None);
        assert_eq!(supabase_key("eyJhbGciOiJIUzI1NiJ9.%%%.abc"), None);
    }

    /// Review M3: a user's access token with role `anon` (a custom access
    /// token hook can set any role) is a bearer secret, never `anon`.
    #[test]
    fn user_tokens_with_the_anon_role_are_not_anon_keys() {
        for p in [
            // The project's auth URL issues user tokens.
            r#"{"iss":"https://abcdefghijklmnopqrst.supabase.co/auth/v1","ref":"abcdefghijklmnopqrst","role":"anon"}"#,
            // Session claims.
            r#"{"iss":"supabase","ref":"abcdefghijklmnopqrst","role":"anon","sub":"6b1f0c1e-0000-4000-8000-000000000000"}"#,
            r#"{"iss":"supabase","ref":"abcdefghijklmnopqrst","role":"anon","session_id":"s"}"#,
            r#"{"iss":"supabase","ref":"abcdefghijklmnopqrst","role":"anon","aud":"authenticated"}"#,
            r#"{"iss":"supabase","ref":"abcdefghijklmnopqrst","role":"anon","email":"x"}"#,
            r#"{"iss":"supabase","ref":"abcdefghijklmnopqrst","role":"anon","is_anonymous":true}"#,
            r#"{"iss":"supabase-demo","role":"anon","sub":"u"}"#,
            // A `supabase` issuer without the project reference.
            r#"{"iss":"supabase","role":"anon"}"#,
            // Duplicate claims are refused.
            r#"{"iss":"supabase","ref":"r","role":"service_role","role":"anon"}"#,
        ] {
            assert_eq!(supabase_key(&jwt(p)), None, "{p}");
        }
    }

    /// Reviews M1, M2: a server key near browser-key words stays what its
    /// other reasons say.
    #[test]
    fn server_keys_near_browser_key_words_are_not_browser_keys() {
        let k = google_key('s');
        let at = |text: &str| {
            let s = text.find(&k).unwrap();
            google_browser_context(text, &(s..s + k.len()))
        };
        // M2: labels that name maps without being a client-side name.
        for label in [
            "GOOGLE_MAPS_SERVER_KEY",
            "MAPS_GEOCODING_KEY",
            "maps.serverKey",
            "SITEMAPS_KEY",
            "ROADMAPS_TOKEN",
            "GOOGLE_MAPS_API_KEY",
            "NEXT_PUBLIC_MAPS_SERVER_API_KEY",
            "VITE_PLACES_MAPS_API_KEY",
        ] {
            assert_eq!(at(&format!("{label}={k}")), None, "{label}");
        }
        // M1: a `.env` with a Firebase auth domain and a Gemini key.
        assert_eq!(at(&format!("FIREBASE_AUTH_DOMAIN=app.firebaseapp.com\nFIREBASE_PROJECT_ID=app\n\nGEMINI_API_KEY={k}\n")), None);
        assert_eq!(at(&format!("FIREBASE_AUTH_DOMAIN=app.firebaseapp.com\nGEMINI_API_KEY={k}\n")), None);
        // M1: an `apiKey` in another object than the `authDomain`.
        assert_eq!(at(&format!("const fb = {{ authDomain: \"app.firebaseapp.com\" }};\nconst ai = {{ apiKey: \"{k}\" }};")), None);
        // M1: a Firebase name outside a Firebase block, a server Firebase name.
        assert_eq!(at(&format!("FIREBASE_API_KEY={k}\n")), None);
        assert_eq!(at(&format!("FIREBASE_AUTH_DOMAIN=app.firebaseapp.com\nFIREBASE_ADMIN_API_KEY={k}\n")), None);
        // The same shapes that are browser keys.
        assert_eq!(at(&format!("NEXT_PUBLIC_FIREBASE_AUTH_DOMAIN=app.firebaseapp.com\nNEXT_PUBLIC_FIREBASE_API_KEY={k}\nNEXT_PUBLIC_FIREBASE_PROJECT_ID=app\n")), Some("firebase-web"));
        assert_eq!(at(&format!("FIREBASE_API_KEY={k}\nFIREBASE_AUTH_DOMAIN=app.web.app\n")), Some("firebase-web"));
        assert_eq!(at(&format!("VITE_GOOGLE_MAPS_API_KEY={k}")), Some("maps-js"));
        assert!(browser_key_env_name("NEXT_PUBLIC_FIREBASE_API_KEY"));
        assert!(browser_key_env_name("EXPO_PUBLIC_GOOGLE_MAPS_API_KEY"));
        assert!(!browser_key_env_name("GEMINI_API_KEY"));
        assert!(!browser_key_env_name("GOOGLE_MAPS_SERVER_KEY"));
    }

    /// Review round 2 N8: a brace inside a string or a comment does not
    /// close the object, so a server key in a nested object stays outside
    /// the Firebase config.
    #[test]
    fn braces_in_strings_and_comments_do_not_count() {
        let k = google_key('s');
        let at = |text: &str| {
            let s = text.find(&k).unwrap();
            google_browser_context(text, &(s..s + k.len()))
        };
        for text in [
            format!("const cfg = {{ authDomain: \"a.firebaseapp.com\", gemini: {{ note: \"}}\", apiKey: \"{k}\" }} }};"),
            format!("const cfg = {{ authDomain: 'a.firebaseapp.com', gemini: {{ note: '}}', apiKey: '{k}' }} }};"),
            format!("const cfg = {{ authDomain: \"a.firebaseapp.com\", gemini: {{ // }}\n apiKey: \"{k}\" }} }};"),
            format!("const cfg = {{ authDomain: \"a.firebaseapp.com\", gemini: {{ /* }} */ apiKey: \"{k}\" }} }};"),
            format!("const cfg = {{ authDomain: \"a.firebaseapp.com\", gemini: {{ note: \"a\\\"}}\", apiKey: \"{k}\" }} }};"),
        ] {
            assert_eq!(at(&text), None, "{text}");
        }
        // The Firebase object itself, with braces in its strings and a URL.
        let ok = format!("const cfg = {{ note: \"{{x}}\", url: \"https://a.example\", authDomain: \"a.firebaseapp.com\", apiKey: \"{k}\" }};");
        assert_eq!(at(&ok), Some("firebase-web"), "{ok}");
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
