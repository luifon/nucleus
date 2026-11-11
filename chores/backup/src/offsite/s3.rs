//! The bucket's real usage, read from the provider's S3 API with the job's
//! key (ADR-039 amendment, review M1).
//!
//! restic's own view of the off-site repositories misses what the provider
//! bills on top of it: data a prune left unused, hidden versions of deleted
//! or overwritten objects (a bucket that keeps every version), and the parts
//! of unfinished multipart uploads. [`bucket_usage`] adds up all three for
//! the whole bucket with `ListObjectVersions`, `ListMultipartUploads` and
//! `ListParts`, each request signed with AWS Signature Version 4
//! ([`sign`]). Only the bucket in the job's destination is read; nothing is
//! written.

use anyhow::{Context, Result, bail};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

/// `s3:<scheme>://<host>/<bucket>[/<prefix>]` (restic's form; no scheme is
/// HTTPS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub base: String,
    pub bucket: String,
}

impl Endpoint {
    pub fn parse(destination: &str) -> Result<Self> {
        let rest = destination.strip_prefix("s3:").context("the destination is not an s3: repository")?;
        let (scheme, rest) = if let Some(r) = rest.strip_prefix("https://") {
            ("https", r)
        } else if let Some(r) = rest.strip_prefix("http://") {
            ("http", r)
        } else {
            ("https", rest)
        };
        let mut parts = rest.split('/');
        let host = parts.next().unwrap_or_default();
        let bucket = parts.next().unwrap_or_default();
        if host.is_empty() || bucket.is_empty() || !bucket.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')) {
            bail!("the destination needs an endpoint and a bucket: s3:https://<endpoint>/<bucket>");
        }
        Ok(Endpoint { base: format!("{scheme}://{host}"), bucket: bucket.to_string() })
    }
}

/// What the bucket holds, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Every version of every object, current and noncurrent.
    pub versions: u64,
    /// The uploaded parts of unfinished multipart uploads.
    pub uploads: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.versions.saturating_add(self.uploads)
    }
}

pub struct Credentials<'a> {
    pub id: &'a str,
    pub secret: &'a str,
    pub region: &'a str,
}

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

/// The SigV4 signing key of `date` (`YYYYMMDD`).
pub fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> Vec<u8> {
    let k = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, service.as_bytes());
    hmac(&k, b"aws4_request")
}

/// RFC 3986 encoding as SigV4 wants it (`/` kept when `keep_slash`).
pub fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The canonical query string of decoded pairs.
pub fn canonical_query(pairs: &[(String, String)]) -> String {
    let mut enc: Vec<(String, String)> = pairs.iter().map(|(k, v)| (uri_encode(k, false), uri_encode(v, false))).collect();
    enc.sort();
    enc.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
}

/// One request's SigV4 signature.
///
/// `path` is the canonical (already encoded) URI; `headers` are the signed
/// headers as (lower-case name, value), in any order.
#[allow(clippy::too_many_arguments)]
pub fn sign(secret: &str, amz_date: &str, region: &str, method: &str, path: &str, query: &str, headers: &[(String, String)], payload_hash: &str) -> (String, String) {
    let mut h: Vec<(String, String)> =
        headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.split_whitespace().collect::<Vec<_>>().join(" "))).collect();
    h.sort();
    let canonical_headers: String = h.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed_headers = h.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let canonical = format!("{method}\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
    let date = &amz_date[..8];
    let scope = format!("{date}/{region}/s3/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", sha256_hex(canonical.as_bytes()));
    let sig = hex(&hmac(&signing_key(secret, date, region, "s3"), to_sign.as_bytes()));
    (sig, signed_headers)
}

/// One signed GET; the body as text. Errors carry the status and the S3
/// error code only (never the body, never the key).
async fn get(client: &reqwest::Client, ep: &Endpoint, creds: &Credentials<'_>, path: &str, query: &[(String, String)]) -> Result<String> {
    let url_base = reqwest::Url::parse(&ep.base).context("the destination's endpoint is not a URL")?;
    let host = match url_base.port() {
        Some(p) => format!("{}:{p}", url_base.host_str().unwrap_or_default()),
        None => url_base.host_str().unwrap_or_default().to_string(),
    };
    let q = canonical_query(query);
    let amz_date = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let headers = vec![
        ("host".to_string(), host.clone()),
        ("x-amz-content-sha256".to_string(), EMPTY_SHA256.to_string()),
        ("x-amz-date".to_string(), amz_date.clone()),
    ];
    let (sig, signed) = sign(creds.secret, &amz_date, creds.region, "GET", path, &q, &headers, EMPTY_SHA256);
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={}/{}/{}/s3/aws4_request, SignedHeaders={signed}, Signature={sig}",
        creds.id,
        &amz_date[..8],
        creds.region
    );
    let url = if q.is_empty() { format!("{}{path}", ep.base) } else { format!("{}{path}?{q}", ep.base) };
    let resp = client
        .get(&url)
        .header("x-amz-content-sha256", EMPTY_SHA256)
        .header("x-amz-date", &amz_date)
        .header("authorization", auth)
        .send()
        .await
        .context("the bucket did not answer")?;
    let status = resp.status();
    let body = resp.text().await.context("reading the bucket's answer")?;
    if !status.is_success() {
        let code = first(&body, "Code").unwrap_or_default();
        let code: String = code.chars().filter(char::is_ascii_alphanumeric).take(64).collect();
        bail!("the bucket answered {status} {code}");
    }
    Ok(body)
}

/// The inner text of each `<tag>…</tag>` (not nested in itself).
fn blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(a) = rest.find(&open) {
        let after = &rest[a + open.len()..];
        let Some(b) = after.find(&close) else { break };
        out.push(&after[..b]);
        rest = &after[b + close.len()..];
    }
    out
}

fn first(xml: &str, tag: &str) -> Option<String> {
    blocks(xml, tag).first().map(|s| unescape(s))
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

fn truncated(xml: &str) -> bool {
    first(xml, "IsTruncated").is_some_and(|v| v.trim() == "true")
}

fn size_of(block: &str) -> Result<u64> {
    first(block, "Size").context("an entry without a size")?.trim().parse().context("a size that is not a number")
}

/// How many pages one listing may take before the job gives up (a provider
/// that never stops paging).
const MAX_PAGES: usize = 100_000;

/// The bucket's usage: every object version, and the parts of unfinished
/// multipart uploads. `page` is the listing page size (`max-keys`).
pub async fn bucket_usage(ep: &Endpoint, creds: &Credentials<'_>, page: u32) -> Result<Usage> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let bucket_path = format!("/{}", uri_encode(&ep.bucket, false));
    let mut usage = Usage::default();

    // ListObjectVersions: current and noncurrent versions (delete markers
    // have no size).
    let (mut key_marker, mut version_marker) = (None::<String>, None::<String>);
    for n in 0.. {
        if n == MAX_PAGES {
            bail!("the version listing did not end");
        }
        let mut q = vec![("versions".to_string(), String::new()), ("max-keys".to_string(), page.to_string())];
        if let Some(k) = &key_marker {
            q.push(("key-marker".into(), k.clone()));
        }
        if let Some(v) = &version_marker {
            q.push(("version-id-marker".into(), v.clone()));
        }
        let xml = get(&client, ep, creds, &bucket_path, &q).await?;
        if !xml.contains("<ListVersionsResult") {
            bail!("the version listing is not a ListVersionsResult");
        }
        for v in blocks(&xml, "Version") {
            usage.versions = usage.versions.saturating_add(size_of(v)?);
        }
        if !truncated(&xml) {
            break;
        }
        let next_key = first(&xml, "NextKeyMarker").context("a truncated version listing without NextKeyMarker")?;
        let next_version = first(&xml, "NextVersionIdMarker");
        if key_marker.as_deref() == Some(next_key.as_str()) && version_marker == next_version {
            bail!("the version listing does not advance");
        }
        key_marker = Some(next_key);
        version_marker = next_version;
    }

    // ListMultipartUploads, then ListParts of each.
    let mut uploads: Vec<(String, String)> = Vec::new();
    let (mut key_marker, mut upload_marker) = (None::<String>, None::<String>);
    for n in 0.. {
        if n == MAX_PAGES {
            bail!("the upload listing did not end");
        }
        let mut q = vec![("uploads".to_string(), String::new()), ("max-uploads".to_string(), page.to_string())];
        if let Some(k) = &key_marker {
            q.push(("key-marker".into(), k.clone()));
        }
        if let Some(u) = &upload_marker {
            q.push(("upload-id-marker".into(), u.clone()));
        }
        let xml = get(&client, ep, creds, &bucket_path, &q).await?;
        if !xml.contains("<ListMultipartUploadsResult") {
            bail!("the upload listing is not a ListMultipartUploadsResult");
        }
        for u in blocks(&xml, "Upload") {
            let key = first(u, "Key").context("an upload without a key")?;
            let id = first(u, "UploadId").context("an upload without an id")?;
            uploads.push((key, id));
        }
        if !truncated(&xml) {
            break;
        }
        let next_key = first(&xml, "NextKeyMarker").context("a truncated upload listing without NextKeyMarker")?;
        let next_upload = first(&xml, "NextUploadIdMarker");
        if key_marker.as_deref() == Some(next_key.as_str()) && upload_marker == next_upload {
            bail!("the upload listing does not advance");
        }
        key_marker = Some(next_key);
        upload_marker = next_upload;
    }
    for (key, id) in uploads {
        let path = format!("{bucket_path}/{}", uri_encode(&key, true));
        let mut part_marker: Option<String> = None;
        for n in 0.. {
            if n == MAX_PAGES {
                bail!("the part listing did not end");
            }
            let mut q = vec![("uploadId".to_string(), id.clone()), ("max-parts".to_string(), page.to_string())];
            if let Some(p) = &part_marker {
                q.push(("part-number-marker".into(), p.clone()));
            }
            let xml = get(&client, ep, creds, &path, &q).await?;
            for p in blocks(&xml, "Part") {
                usage.uploads = usage.uploads.saturating_add(size_of(p)?);
            }
            if !truncated(&xml) {
                break;
            }
            let next = first(&xml, "NextPartNumberMarker").context("a truncated part listing without NextPartNumberMarker")?;
            if part_marker.as_deref() == Some(next.as_str()) {
                bail!("the part listing does not advance");
            }
            part_marker = Some(next);
        }
    }
    Ok(usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The "GET Object" example of AWS's Signature Version 4 documentation
    /// for S3 (its published example credentials, not a real key).
    #[test]
    fn the_signature_matches_the_published_example() {
        let headers = vec![
            ("host".to_string(), "examplebucket.s3.amazonaws.com".to_string()),
            ("range".to_string(), "bytes=0-9".to_string()),
            ("x-amz-content-sha256".to_string(), EMPTY_SHA256.to_string()),
            ("x-amz-date".to_string(), "20130524T000000Z".to_string()),
        ];
        let (sig, signed) = sign(
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "20130524T000000Z",
            "us-east-1",
            "GET",
            "/test.txt",
            "",
            &headers,
            EMPTY_SHA256,
        );
        assert_eq!(signed, "host;range;x-amz-content-sha256;x-amz-date");
        assert_eq!(sig, "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41");
    }

    #[test]
    fn endpoints_and_queries() {
        assert_eq!(
            Endpoint::parse("s3:https://s3.example.com/bucket/prefix").unwrap(),
            Endpoint { base: "https://s3.example.com".into(), bucket: "bucket".into() }
        );
        assert_eq!(Endpoint::parse("s3:http://127.0.0.1:9000/b").unwrap().base, "http://127.0.0.1:9000");
        assert_eq!(Endpoint::parse("s3:s3.example.com/b").unwrap().base, "https://s3.example.com");
        assert!(Endpoint::parse("s3:https://s3.example.com").is_err());
        assert!(Endpoint::parse("s3:https://s3.example.com/b?x").is_err());
        let q = canonical_query(&[("versions".into(), String::new()), ("key-marker".into(), "a b/c".into())]);
        assert_eq!(q, "key-marker=a%20b%2Fc&versions=");
    }
}
