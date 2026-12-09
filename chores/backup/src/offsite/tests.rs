//! Off-site job tests: temporary restic repositories (synthetic data and
//! passwords) copied to an in-process fake S3 endpoint that checks every
//! request's full SigV4 signature (chunk signatures included). Nothing here
//! reaches a real provider or reads a real repository or password. The
//! restic integration tests are skipped when `/usr/bin/restic` is not
//! installed.

use super::*;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const KEY_ID: &str = "TESTKEYID0000000000";
const KEY_SECRET: &str = "test-secret-not-a-real-key-0000000000000";
const MARKER: &str = "PLAINTEXT-MARKER-6f1d9c2e-offsite-test";

// ---------------------------------------------------------------- fake S3

#[derive(Default)]
struct S3State {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Sizes of noncurrent versions (`bucket/key`), kept when versioning is
    /// on and an object is overwritten or deleted.
    noncurrent: Mutex<Vec<(String, u64)>>,
    versioning: AtomicBool,
    /// Unfinished multipart uploads: (`bucket/key`, upload id, part sizes).
    uploads: Mutex<Vec<(String, String, Vec<u64>)>>,
    requests: AtomicUsize,
    /// PUT and DELETE requests that were accepted.
    writes: AtomicUsize,
    /// Requests whose Authorization header named another key id.
    wrong_key: AtomicUsize,
    /// Requests whose signature (or a chunk's, or the payload hash) did not
    /// verify.
    bad_signature: AtomicUsize,
    /// Payload modes seen (`x-amz-content-sha256` kinds).
    payload_modes: Mutex<BTreeSet<String>>,
    /// Refuse every write with 403 (a key without write permission).
    refuse_writes: AtomicBool,
}

struct FakeS3 {
    url: String,
    state: Arc<S3State>,
    _task: tokio::task::JoinHandle<()>,
}

impl FakeS3 {
    async fn start() -> Self {
        let state = Arc::new(S3State::default());
        let app = axum::Router::new()
            .fallback(handle)
            .with_state(state.clone())
            .layer(axum::extract::DefaultBodyLimit::disable());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        FakeS3 { url: format!("http://{addr}"), state, _task: task }
    }

    fn objects(&self) -> BTreeMap<String, Vec<u8>> {
        self.state.objects.lock().unwrap().clone()
    }

    fn current_bytes(&self) -> u64 {
        self.state.objects.lock().unwrap().values().map(|v| v.len() as u64).sum()
    }

    fn noncurrent_bytes(&self) -> u64 {
        self.state.noncurrent.lock().unwrap().iter().map(|(_, n)| n).sum()
    }

    fn assert_signed(&self) {
        assert_eq!(self.state.wrong_key.load(Ordering::SeqCst), 0, "every request carried the key file's key id");
        assert_eq!(self.state.bad_signature.load(Ordering::SeqCst), 0, "every signature verified");
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_pairs(q: Option<&str>) -> Vec<(String, String)> {
    q.unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(&k.replace('+', " ")), percent_decode(&v.replace('+', " ")))
        })
        .collect()
}

/// Check a request's SigV4 signature against [`KEY_SECRET`] as S3 does:
/// the canonical request from the method, the raw path, the query, the
/// signed headers and the payload hash; the payload hash against the body;
/// and, for a streaming upload, each chunk's signature in sequence. Returns
/// the decoded body.
fn verify(st: &S3State, method: &Method, raw_path: &str, raw_query: Option<&str>, headers: &HeaderMap, body: &[u8]) -> std::result::Result<Vec<u8>, &'static str> {
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).ok_or("no authorization")?;
    let rest = auth.strip_prefix("AWS4-HMAC-SHA256 ").ok_or("not SigV4")?;
    let mut fields = BTreeMap::new();
    for part in rest.split(',') {
        let (k, v) = part.trim().split_once('=').ok_or("bad authorization")?;
        fields.insert(k.to_string(), v.to_string());
    }
    let credential = fields.get("Credential").ok_or("no credential")?;
    let mut cred = credential.splitn(2, '/');
    if cred.next() != Some(KEY_ID) {
        st.wrong_key.fetch_add(1, Ordering::SeqCst);
        return Err("InvalidAccessKeyId");
    }
    let scope = cred.next().ok_or("no scope")?.to_string();
    let mut sc = scope.split('/');
    let (date, region) = (sc.next().unwrap_or(""), sc.next().unwrap_or(""));
    let amz_date = headers.get("x-amz-date").and_then(|v| v.to_str().ok()).ok_or("no x-amz-date")?;
    if !amz_date.starts_with(date) {
        return Err("date mismatch");
    }
    let signed: Vec<&str> = fields.get("SignedHeaders").ok_or("no signed headers")?.split(';').collect();
    if !signed.contains(&"host") || !signed.contains(&"x-amz-date") || !signed.contains(&"x-amz-content-sha256") {
        return Err("required headers not signed");
    }
    let mut hs = Vec::new();
    for name in &signed {
        let vals: Vec<&str> = headers.get_all(*name).iter().filter_map(|v| v.to_str().ok()).collect();
        if vals.is_empty() {
            return Err("a signed header is missing");
        }
        hs.push((name.to_string(), vals.join(",")));
    }
    let payload = headers.get("x-amz-content-sha256").and_then(|v| v.to_str().ok()).ok_or("no payload hash")?.to_string();
    let query = s3::canonical_query(&query_pairs(raw_query));
    let (sig, signed_again) = s3::sign(KEY_SECRET, amz_date, region, method.as_str(), raw_path, &query, &hs, &payload);
    if signed_again != signed.join(";") || Some(&sig) != fields.get("Signature") {
        return Err("SignatureDoesNotMatch");
    }
    let mode = if payload.len() == 64 { "sha256".to_string() } else { payload.clone() };
    st.payload_modes.lock().unwrap().insert(mode);
    match payload.as_str() {
        p if p.len() == 64 => {
            if s3::sha256_hex(body) != p {
                return Err("XAmzContentSHA256Mismatch");
            }
            Ok(body.to_vec())
        }
        "UNSIGNED-PAYLOAD" => Ok(body.to_vec()),
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD" | "STREAMING-AWS4-HMAC-SHA256-PAYLOAD-TRAILER" => {
            let key = s3::signing_key(KEY_SECRET, date, region, "s3");
            decode_chunks(body, Some((&key, amz_date, &scope, sig)))
        }
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER" => decode_chunks(body, None),
        _ => Err("unknown payload mode"),
    }
}

/// AWS's chunked upload encoding (`<hex size>[;chunk-signature=…]\r\n<data>\r\n`
/// … `0…\r\n[trailers]\r\n`), each chunk signature checked in sequence when
/// `signing` is given.
fn decode_chunks(body: &[u8], signing: Option<(&[u8], &str, &str, String)>) -> std::result::Result<Vec<u8>, &'static str> {
    use hmac::Mac;
    let mut prev = signing.as_ref().map(|s| s.3.clone());
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let nl = rest.windows(2).position(|w| w == b"\r\n").ok_or("bad chunk")?;
        let line = std::str::from_utf8(&rest[..nl]).map_err(|_| "bad chunk")?;
        let mut parts = line.split(';');
        let size = usize::from_str_radix(parts.next().unwrap_or("").trim(), 16).map_err(|_| "bad chunk size")?;
        let chunk_sig = parts.find_map(|p| p.strip_prefix("chunk-signature=")).map(str::to_string);
        rest = &rest[nl + 2..];
        if rest.len() < size {
            return Err("short chunk");
        }
        let data = &rest[..size];
        if let Some((key, amz_date, scope, _)) = &signing {
            let to_sign = format!(
                "AWS4-HMAC-SHA256-PAYLOAD\n{amz_date}\n{scope}\n{}\n{}\n{}",
                prev.as_deref().unwrap_or(""),
                s3::sha256_hex(b""),
                s3::sha256_hex(data)
            );
            let mut m = hmac::Hmac::<sha2::Sha256>::new_from_slice(key).unwrap();
            m.update(to_sign.as_bytes());
            let expect = s3::hex(&m.finalize().into_bytes());
            if chunk_sig.as_deref() != Some(expect.as_str()) {
                return Err("chunk SignatureDoesNotMatch");
            }
            prev = Some(expect);
        }
        if size == 0 {
            return Ok(out);
        }
        out.extend_from_slice(data);
        rest = &rest[size..];
        rest = rest.strip_prefix(b"\r\n").ok_or("bad chunk end")?;
    }
}

fn etag(data: &[u8]) -> String {
    // Not an MD5; restic does not check it.
    let mut h: u64 = 1469598103934665603;
    for b in data {
        h = (h ^ *b as u64).wrapping_mul(1099511628211);
    }
    format!("\"{h:032x}\"")
}

const LAST_MODIFIED: &str = "Wed, 11 Nov 2026 00:00:00 GMT";

fn s3_error(status: StatusCode, code: &str) -> Response {
    (status, [("Content-Type", "application/xml")], format!("<Error><Code>{code}</Code><Message>{code}</Message></Error>")).into_response()
}

async fn handle(State(st): State<Arc<S3State>>, req: Request) -> Response {
    st.requests.fetch_add(1, Ordering::SeqCst);
    let method = req.method().clone();
    let raw_path = req.uri().path().to_string();
    let raw_query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();
    let body = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap_or_default();
    let body = match verify(&st, &method, &raw_path, raw_query.as_deref(), &headers, &body) {
        Ok(b) => b,
        Err("InvalidAccessKeyId") => return s3_error(StatusCode::FORBIDDEN, "InvalidAccessKeyId"),
        Err(e) => {
            st.bad_signature.fetch_add(1, Ordering::SeqCst);
            eprintln!("fake S3: {method} {raw_path}: {e}");
            return s3_error(StatusCode::FORBIDDEN, "SignatureDoesNotMatch");
        }
    };
    let q: BTreeMap<String, String> = query_pairs(raw_query.as_deref()).into_iter().collect();
    let path = percent_decode(&raw_path);
    let path = path.trim_start_matches('/').to_string();
    let (bucket, key) = match path.split_once('/') {
        Some((b, k)) => (b.to_string(), k.to_string()),
        None => (path.clone(), String::new()),
    };
    if key.is_empty() {
        return bucket_op(&st, &method, &bucket, &q);
    }
    let full = format!("{bucket}/{key}");
    if matches!(method, Method::PUT | Method::DELETE) && st.refuse_writes.load(Ordering::SeqCst) {
        return s3_error(StatusCode::FORBIDDEN, "AccessDenied");
    }
    match method {
        Method::PUT => {
            st.writes.fetch_add(1, Ordering::SeqCst);
            let tag = etag(&body);
            if let Some(old) = st.objects.lock().unwrap().insert(full.clone(), body) {
                if st.versioning.load(Ordering::SeqCst) {
                    st.noncurrent.lock().unwrap().push((full, old.len() as u64));
                }
            }
            ([("ETag", tag)], "").into_response()
        }
        Method::GET if q.contains_key("uploadId") => list_parts(&st, &full, &q),
        Method::HEAD | Method::GET => {
            let Some(data) = st.objects.lock().unwrap().get(&full).cloned() else {
                return s3_error(StatusCode::NOT_FOUND, "NoSuchKey");
            };
            let range = headers.get("range").and_then(|v| v.to_str().ok()).and_then(|r| r.strip_prefix("bytes=")).map(|r| {
                let (a, b) = r.split_once('-').unwrap();
                let a: usize = a.parse().unwrap_or(0);
                let b: usize = if b.is_empty() { data.len().saturating_sub(1) } else { b.parse::<usize>().unwrap().min(data.len().saturating_sub(1)) };
                (a, b)
            });
            let common = [("ETag", etag(&data)), ("Last-Modified", LAST_MODIFIED.to_string())];
            if method == Method::HEAD {
                return (common, [("Content-Length", data.len().to_string())]).into_response();
            }
            match range {
                Some((a, b)) if a < data.len() => (
                    StatusCode::PARTIAL_CONTENT,
                    common,
                    [("Content-Range", format!("bytes {a}-{b}/{}", data.len()))],
                    Bytes::from(data[a..=b].to_vec()),
                )
                    .into_response(),
                Some(_) => StatusCode::RANGE_NOT_SATISFIABLE.into_response(),
                None => (common, Bytes::from(data)).into_response(),
            }
        }
        Method::DELETE => {
            st.writes.fetch_add(1, Ordering::SeqCst);
            if let Some(old) = st.objects.lock().unwrap().remove(&full) {
                if st.versioning.load(Ordering::SeqCst) {
                    st.noncurrent.lock().unwrap().push((full, old.len() as u64));
                }
            }
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn xml(body: String) -> Response {
    ([("Content-Type", "application/xml")], format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>{body}")).into_response()
}

/// `max-keys`-style page size from the query (default 1000).
fn page(q: &BTreeMap<String, String>, name: &str) -> usize {
    q.get(name).and_then(|m| m.parse().ok()).unwrap_or(1000).max(1)
}

fn bucket_op(st: &S3State, method: &Method, bucket: &str, q: &BTreeMap<String, String>) -> Response {
    if method == Method::HEAD || (method == Method::PUT) {
        return StatusCode::OK.into_response();
    }
    if q.contains_key("location") {
        return xml("<LocationConstraint xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">us-east-1</LocationConstraint>".into());
    }
    if q.contains_key("versions") {
        return list_versions(st, bucket, q);
    }
    if q.contains_key("uploads") {
        return list_uploads(st, bucket, q);
    }
    // ListObjectsV2.
    let prefix = q.get("prefix").cloned().unwrap_or_default();
    let delimiter = q.get("delimiter").cloned().filter(|d| !d.is_empty());
    let after = q.get("continuation-token").or_else(|| q.get("start-after")).cloned().unwrap_or_default();
    let max = page(q, "max-keys");
    let objects = st.objects.lock().unwrap();
    let mut contents = Vec::new();
    let mut prefixes = std::collections::BTreeSet::new();
    let mut truncated = false;
    let mut last = String::new();
    for (k, v) in objects.range(format!("{bucket}/")..) {
        let Some(key) = k.strip_prefix(&format!("{bucket}/")) else { break };
        if !key.starts_with(&prefix) || key <= after.as_str() {
            continue;
        }
        if contents.len() + prefixes.len() >= max {
            truncated = true;
            break;
        }
        if let Some(d) = &delimiter {
            if let Some(pos) = key[prefix.len()..].find(d.as_str()) {
                prefixes.insert(key[..prefix.len() + pos + d.len()].to_string());
                last = key.to_string();
                continue;
            }
        }
        contents.push(format!(
            "<Contents><Key>{}</Key><LastModified>2026-11-11T00:00:00.000Z</LastModified><ETag>{}</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>",
            xml_escape(key),
            xml_escape(&etag(v)),
            v.len()
        ));
        last = key.to_string();
    }
    let mut body = format!(
        "<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{}</Name><Prefix>{}</Prefix><KeyCount>{}</KeyCount><MaxKeys>{max}</MaxKeys><IsTruncated>{truncated}</IsTruncated>",
        xml_escape(bucket),
        xml_escape(&prefix),
        contents.len() + prefixes.len()
    );
    if let Some(d) = &delimiter {
        body.push_str(&format!("<Delimiter>{}</Delimiter>", xml_escape(d)));
    }
    if truncated {
        body.push_str(&format!("<NextContinuationToken>{}</NextContinuationToken>", xml_escape(&last)));
    }
    for c in contents {
        body.push_str(&c);
    }
    for p in prefixes {
        body.push_str(&format!("<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>", xml_escape(&p)));
    }
    body.push_str("</ListBucketResult>");
    xml(body)
}

/// ListObjectVersions: current objects and noncurrent versions, ordered by
/// (key, version id), paged with key-marker / version-id-marker.
fn list_versions(st: &S3State, bucket: &str, q: &BTreeMap<String, String>) -> Response {
    let pre = format!("{bucket}/");
    let mut all: Vec<(String, String, u64, bool)> = Vec::new();
    for (k, v) in st.objects.lock().unwrap().iter() {
        if let Some(key) = k.strip_prefix(&pre) {
            all.push((key.to_string(), "v-current".into(), v.len() as u64, true));
        }
    }
    for (i, (k, n)) in st.noncurrent.lock().unwrap().iter().enumerate() {
        if let Some(key) = k.strip_prefix(&pre) {
            all.push((key.to_string(), format!("v-old-{i:06}"), *n, false));
        }
    }
    all.sort();
    let km = q.get("key-marker").cloned();
    let vm = q.get("version-id-marker").cloned();
    let start = all.iter().position(|(k, v, _, _)| match (&km, &vm) {
        (None, _) => true,
        (Some(m), None) => k > m,
        (Some(m), Some(vmk)) => (k, v) > (m, vmk),
    });
    let max = page(q, "max-keys");
    let rest = start.map(|s| &all[s..]).unwrap_or(&[]);
    let shown = &rest[..rest.len().min(max)];
    let truncated = rest.len() > max;
    let mut body = format!("<ListVersionsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{}</Name><IsTruncated>{truncated}</IsTruncated>", xml_escape(bucket));
    if truncated {
        let (k, v, _, _) = shown.last().unwrap();
        body.push_str(&format!("<NextKeyMarker>{}</NextKeyMarker><NextVersionIdMarker>{v}</NextVersionIdMarker>", xml_escape(k)));
    }
    for (k, v, n, latest) in shown {
        body.push_str(&format!("<Version><Key>{}</Key><VersionId>{v}</VersionId><IsLatest>{latest}</IsLatest><Size>{n}</Size></Version>", xml_escape(k)));
    }
    body.push_str("<DeleteMarker><Key>gone</Key><VersionId>dm</VersionId><IsLatest>true</IsLatest></DeleteMarker>");
    body.push_str("</ListVersionsResult>");
    xml(body)
}

fn list_uploads(st: &S3State, bucket: &str, q: &BTreeMap<String, String>) -> Response {
    let pre = format!("{bucket}/");
    let mut all: Vec<(String, String)> =
        st.uploads.lock().unwrap().iter().filter_map(|(k, id, _)| k.strip_prefix(&pre).map(|k| (k.to_string(), id.clone()))).collect();
    all.sort();
    let after = q.get("key-marker").map(|k| (k.clone(), q.get("upload-id-marker").cloned().unwrap_or_default()));
    let rest: Vec<_> = all.into_iter().filter(|u| after.as_ref().is_none_or(|a| u > a)).collect();
    let max = page(q, "max-uploads");
    let truncated = rest.len() > max;
    let shown = &rest[..rest.len().min(max)];
    let mut body = format!("<ListMultipartUploadsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Bucket>{}</Bucket><IsTruncated>{truncated}</IsTruncated>", xml_escape(bucket));
    if truncated {
        let (k, id) = shown.last().unwrap();
        body.push_str(&format!("<NextKeyMarker>{}</NextKeyMarker><NextUploadIdMarker>{id}</NextUploadIdMarker>", xml_escape(k)));
    }
    for (k, id) in shown {
        body.push_str(&format!("<Upload><Key>{}</Key><UploadId>{id}</UploadId></Upload>", xml_escape(k)));
    }
    body.push_str("</ListMultipartUploadsResult>");
    xml(body)
}

fn list_parts(st: &S3State, full: &str, q: &BTreeMap<String, String>) -> Response {
    let id = q.get("uploadId").cloned().unwrap_or_default();
    let Some(parts) = st.uploads.lock().unwrap().iter().find(|(k, i, _)| k == full && *i == id).map(|u| u.2.clone()) else {
        return s3_error(StatusCode::NOT_FOUND, "NoSuchUpload");
    };
    let after: usize = q.get("part-number-marker").and_then(|m| m.parse().ok()).unwrap_or(0);
    let max = page(q, "max-parts");
    let rest: Vec<(usize, u64)> = parts.iter().enumerate().map(|(i, n)| (i + 1, *n)).filter(|(i, _)| *i > after).collect();
    let truncated = rest.len() > max;
    let shown = &rest[..rest.len().min(max)];
    let mut body = format!("<ListPartsResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><IsTruncated>{truncated}</IsTruncated>");
    if truncated {
        body.push_str(&format!("<NextPartNumberMarker>{}</NextPartNumberMarker>", shown.last().unwrap().0));
    }
    for (i, n) in shown {
        body.push_str(&format!("<Part><PartNumber>{i}</PartNumber><Size>{n}</Size></Part>"));
    }
    body.push_str("</ListPartsResult>");
    xml(body)
}

// ---------------------------------------------------------------- keys

struct FakeKeys {
    answer: std::result::Result<(), KeyRefusal>,
    secret: &'static str,
    asked: AtomicUsize,
}

impl FakeKeys {
    fn ok() -> Self {
        FakeKeys { answer: Ok(()), secret: KEY_SECRET, asked: AtomicUsize::new(0) }
    }
    fn refusing(r: KeyRefusal) -> Self {
        FakeKeys { answer: Err(r), secret: KEY_SECRET, asked: AtomicUsize::new(0) }
    }
    /// The right key id with a wrong application key.
    fn wrong_secret() -> Self {
        FakeKeys { answer: Ok(()), secret: "another-secret-not-the-bucket-key-00000", asked: AtomicUsize::new(0) }
    }
}

#[async_trait::async_trait]
impl KeySource for FakeKeys {
    async fn key(&self) -> std::result::Result<StorageKey, KeyRefusal> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.answer?;
        Ok(StorageKey { id: Secret::new(KEY_ID.into()), secret: Secret::new(self.secret.into()) })
    }
}

// ---------------------------------------------------------------- repos

const RESTIC: &str = DEFAULT_RESTIC;

fn restic_installed() -> bool {
    std::process::Command::new(RESTIC).arg("version").output().is_ok_and(|o| o.status.success())
}

macro_rules! need_restic {
    () => {
        if !restic_installed() {
            eprintln!("{RESTIC} is not installed; skipped");
            return;
        }
    };
}

fn restic(args: &[&str]) -> std::process::Output {
    let out = std::process::Command::new(RESTIC)
        .arg("--no-cache")
        .args(args)
        .env("RESTIC_PROGRESS_FPS", "0")
        .output()
        .unwrap();
    assert!(out.status.success(), "restic {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    out
}

/// A temporary source repository with one snapshot of a file that holds
/// [`MARKER`]; returns (repo dir, password file).
fn make_repo(root: &Path, name: &str) -> (PathBuf, PathBuf) {
    let repo = root.join(format!("src-{name}"));
    let pw = root.join(format!("pw-{name}"));
    std::fs::write(&pw, format!("synthetic-password-{name}\n")).unwrap();
    let data = root.join(format!("data-{name}"));
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("note.txt"), format!("{MARKER} {name}\n")).unwrap();
    let (r, p, d) = (repo.to_str().unwrap(), pw.to_str().unwrap(), data.to_str().unwrap());
    restic(&["-r", r, "--password-file", p, "init", "-q"]);
    restic(&["-r", r, "--password-file", p, "backup", "-q", "--host", "test", d]);
    (repo, pw)
}

/// One more snapshot of the source's data, at `time` (restic's format) or now.
fn backup_at(repo: &Path, pw: &Path, data: &Path, time: Option<&str>) {
    std::fs::write(data.join(format!("more-{}.txt", time.unwrap_or("now").replace([' ', ':'], "-"))), format!("{MARKER} {time:?}\n")).unwrap();
    let mut args = vec!["-r", repo.to_str().unwrap(), "--password-file", pw.to_str().unwrap(), "backup", "-q", "--host", "test"];
    if let Some(t) = time {
        args.extend(["--time", t]);
    }
    args.push(data.to_str().unwrap());
    restic(&args);
}

/// Make a source read-only (or writable again): the job must never write
/// to it, a lock file included.
fn read_only(dir: &Path, on: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let meta = std::fs::symlink_metadata(&d).unwrap();
        let mode = meta.permissions().mode();
        let new = if on { mode & !0o222 } else { mode | 0o200 };
        if meta.is_dir() {
            if !on {
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(new)).unwrap();
            }
            for e in std::fs::read_dir(&d).unwrap() {
                stack.push(e.unwrap().path());
            }
            if on {
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(new)).unwrap();
            }
        } else {
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(new)).unwrap();
        }
    }
}

fn config_text(s3: &str, root: &Path, repos: &[(&str, &Path, &Path)], extra: &str) -> String {
    let mut text = format!(
        "destination = \"s3:{s3}/bucket\"\nregion = \"us-east-1\"\nstate_dir = \"{}\"\nlist_page_size = 3\n{extra}\n",
        root.join("state").display()
    );
    for (name, path, pw) in repos {
        text.push_str(&format!("[[repository]]\nname = \"{name}\"\npath = \"{}\"\npassword_file = \"{}\"\n", path.display(), pw.display()));
    }
    text
}

fn config(s3: &str, root: &Path, repos: &[(&str, &Path, &Path)]) -> OffsiteConfig {
    OffsiteConfig::parse(&config_text(s3, root, repos, "")).unwrap()
}

fn snaps_json(repo: &str, pw: &Path, env: &[(&str, &str)]) -> Vec<serde_json::Value> {
    let out = std::process::Command::new(RESTIC)
        .args(["-r", repo, "--password-file", pw.to_str().unwrap(), "-o", "s3.region=us-east-1", "snapshots", "--json", "--no-lock"])
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn snapshot_ids(repo: &str, pw: &Path, env: &[(&str, &str)]) -> Vec<String> {
    snaps_json(repo, pw, env).iter().map(|s| s["id"].as_str().unwrap().to_string()).collect()
}

/// The source snapshot ids the off-site copies stand for, sorted.
fn offsite_originals(repo: &str, pw: &Path) -> Vec<String> {
    let mut v: Vec<String> = snaps_json(repo, pw, &s3_env()).iter().map(|s| s["original"].as_str().unwrap_or(s["id"].as_str().unwrap()).to_string()).collect();
    v.sort();
    v
}

fn s3_env() -> [(&'static str, &'static str); 2] {
    [("AWS_ACCESS_KEY_ID", KEY_ID), ("AWS_SECRET_ACCESS_KEY", KEY_SECRET)]
}

/// Every file under `dir`, recursively, as bytes.
fn all_files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let meta = std::fs::symlink_metadata(&p).unwrap();
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                out.push((p.clone(), std::fs::read(&p).unwrap()));
            }
        }
    }
    out
}

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

// ---------------------------------------------------------------- tests

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_each_repository_encrypted_without_writing_the_source_and_restores() {
    need_restic!();
    let s3 = FakeS3::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let (a, pa) = make_repo(tmp.path(), "a");
    let (b, pb) = make_repo(tmp.path(), "b");
    let cfg = config(&s3.url, tmp.path(), &[("mac", &a, &pa), ("homelab", &b, &pb)]);
    let keys = FakeKeys::ok();
    let state = tmp.path().join("state");

    // The sources are read-only: a lock file (or any write) would fail.
    read_only(&a, true);
    read_only(&b, true);
    let before: Vec<_> = all_files(&a);
    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    assert_eq!((st.repositories, st.copied), (2, 2));
    assert_eq!(all_files(&a), before, "the source is unchanged");
    s3.assert_signed();
    let modes = s3.state.payload_modes.lock().unwrap().clone();
    assert!(modes.iter().any(|m| m.starts_with("STREAMING-") || m == "sha256"), "uploads carried a verified payload: {modes:?}");

    // The size check: the bucket was empty; the estimate bounds the upload.
    let size = st.size.unwrap();
    assert_eq!(size.stored_bytes, 0);
    assert!(size.upload_bytes >= s3.current_bytes(), "estimate {} < uploaded {}", size.upload_bytes, s3.current_bytes());
    assert_eq!(size.total_bytes, size.upload_bytes);
    assert_eq!((size.limit_bytes, size.warn_bytes), (DEFAULT_LIMIT_BYTES, 7_200_000_000));

    // One off-site repository per source, under its name, and no plaintext.
    let objects = s3.objects();
    assert!(objects.keys().any(|k| k == "bucket/mac/config"));
    assert!(objects.keys().any(|k| k == "bucket/homelab/config"));
    assert!(objects.keys().all(|k| k.starts_with("bucket/mac/") || k.starts_with("bucket/homelab/")));
    for (k, v) in &objects {
        assert!(!contains(v, MARKER), "plaintext in {k}");
        assert!(!contains(v, KEY_SECRET) && !contains(v, KEY_ID), "the key in {k}");
    }
    // Nothing of the key anywhere in the state directory (cache included).
    let files = all_files(&state);
    assert!(files.iter().any(|(p, _)| p.starts_with(state.join(CACHE_DIR))), "the cache was used");
    for (p, v) in files {
        assert!(!contains(&v, KEY_SECRET) && !contains(&v, KEY_ID), "the key in {}", p.display());
    }
    // Both records were written.
    assert!(record_path(&state, "mac", "source").is_file() && record_path(&state, "mac", "offsite").is_file());

    // A restore from the off-site copy, with only the restic password.
    let dest_a = format!("s3:{}/bucket/mac", s3.url);
    let target = tmp.path().join("restored");
    let out = std::process::Command::new(RESTIC)
        .args(["-r", &dest_a, "--password-file", pa.to_str().unwrap(), "-o", "s3.region=us-east-1", "restore", "latest", "--target"])
        .arg(&target)
        .envs(s3_env())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let restored = target.join(tmp.path().strip_prefix("/").unwrap()).join("data-a/note.txt");
    assert_eq!(std::fs::read_to_string(restored).unwrap(), format!("{MARKER} a\n"));

    // A second run copies nothing new, counts what is stored, and succeeds.
    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    let size = st.size.unwrap();
    assert_eq!(size.upload_bytes, 0);
    assert_eq!(size.stored_bytes, s3.current_bytes());
    assert_eq!(snapshot_ids(&dest_a, &pa, &s3_env()).len(), 1);
    s3.assert_signed();

    // The status file round-trips through the workspace parser.
    write_status(&state, &st).unwrap();
    let text = std::fs::read_to_string(state.join(STATUS_FILE)).unwrap();
    assert_eq!(Status::parse(&text).unwrap(), st);
    assert!(!text.contains("mac") && !text.contains(tmp.path().to_str().unwrap()), "no names or paths in the status");
    read_only(&a, false);
    read_only(&b, false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_offsite_retention_is_its_own_and_ignores_what_the_source_forgets() {
    need_restic!();
    let s3 = FakeS3::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let (a, pa) = make_repo(tmp.path(), "a");
    let data = tmp.path().join("data-a");
    for t in ["2026-01-01 12:00:00", "2026-01-05 12:00:00", "2026-01-09 12:00:00"] {
        backup_at(&a, &pa, &data, Some(t));
    }
    let src = |n: &str| -> String {
        snaps_json(a.to_str().unwrap(), &pa, &[]).iter().find(|s| s["time"].as_str().unwrap().starts_with(n)).unwrap()["id"].as_str().unwrap().to_string()
    };
    let (jan5, jan9) = (src("2026-01-05"), src("2026-01-09"));
    let newest = snaps_json(a.to_str().unwrap(), &pa, &[]).iter().max_by_key(|s| s["time"].as_str().unwrap().to_string()).unwrap()["id"].as_str().unwrap().to_string();
    let text = config_text(&s3.url, tmp.path(), &[("mac", &a, &pa)], "[retention]\nkeep_daily = 3\nkeep_weekly = 0\nkeep_monthly = 0\n");
    let cfg = OffsiteConfig::parse(&text).unwrap();
    let keys = FakeKeys::ok();
    let state = tmp.path().join("state");
    let dest = format!("s3:{}/bucket/mac", s3.url);

    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    let mut want = vec![jan5.clone(), jan9.clone(), newest.clone()];
    want.sort();
    assert_eq!(offsite_originals(&dest, &pa), want, "the three newest days are kept off-site; the oldest is forgotten by age");

    // The source forgets jan9 and jan5 (its own retention, or a loss): the
    // off-site copies stay, because the off-site retention is by age only.
    restic(&["-r", a.to_str().unwrap(), "--password-file", pa.to_str().unwrap(), "forget", "-q", &jan9]);
    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    restic(&["-r", a.to_str().unwrap(), "--password-file", pa.to_str().unwrap(), "forget", "-q", &jan5]);
    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    assert_eq!(offsite_originals(&dest, &pa), want, "nothing forgotten in the source is forgotten off-site");
    s3.assert_signed();
}

/// A source that changed under the job: the run fails before the key is
/// asked for, and the bucket receives no request at all.
async fn assert_stops(s3: &FakeS3, cfg: &OffsiteConfig, state: &Path, what: &str) {
    let keys = FakeKeys::ok();
    let requests = s3.state.requests.load(Ordering::SeqCst);
    let objects = s3.objects();
    let st = run_with(cfg, &keys, state, Utc::now()).await;
    assert_eq!(st.failures, vec![Failure::SourceChanged { count: 1 }], "{what}");
    assert!(!st.ok() && st.copied == 0 && st.size.is_none(), "{what}");
    assert_eq!(keys.asked.load(Ordering::SeqCst), 0, "{what}: the key is not asked for");
    assert_eq!(s3.state.requests.load(Ordering::SeqCst), requests, "{what}: nothing reached the bucket");
    assert_eq!(s3.objects(), objects, "{what}: the bucket is unchanged");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_emptied_or_damaged_source_stops_the_run_and_prunes_nothing() {
    need_restic!();
    let s3 = FakeS3::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let keys = FakeKeys::ok();

    // Each case: a first good run records the source; then it changes.
    type Change = fn(&Path, &Path, &Path);
    let cases: [(&str, Change); 6] = [
        ("re-initialised at the same path", |repo, pw, data| {
            std::fs::remove_dir_all(repo).unwrap();
            let (r, p) = (repo.to_str().unwrap(), pw.to_str().unwrap());
            restic(&["-r", r, "--password-file", p, "init", "-q"]);
            backup_at(repo, pw, data, None);
        }),
        ("emptied", |repo, pw, _| {
            for id in snapshot_ids(repo.to_str().unwrap(), pw, &[]) {
                restic(&["-r", repo.to_str().unwrap(), "--password-file", pw.to_str().unwrap(), "forget", "-q", &id]);
            }
        }),
        ("lost its newest snapshot", |repo, pw, _| {
            let snaps = snaps_json(repo.to_str().unwrap(), pw, &[]);
            let newest = snaps.iter().max_by_key(|s| s["time"].as_str().unwrap().to_string()).unwrap()["id"].as_str().unwrap().to_string();
            restic(&["-r", repo.to_str().unwrap(), "--password-file", pw.to_str().unwrap(), "forget", "-q", &newest]);
        }),
        ("lost most snapshots", |repo, pw, _| {
            let mut snaps = snaps_json(repo.to_str().unwrap(), pw, &[]);
            snaps.sort_by_key(|s| s["time"].as_str().unwrap().to_string());
            for s in &snaps[..snaps.len() - 1] {
                restic(&["-r", repo.to_str().unwrap(), "--password-file", pw.to_str().unwrap(), "forget", "-q", s["id"].as_str().unwrap()]);
            }
        }),
        ("holds an unreadable snapshot file", |repo, _, _| {
            use std::os::unix::fs::PermissionsExt;
            let dir = repo.join("snapshots");
            let f = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::write(&f, b"garbage").unwrap();
        }),
        ("holds a snapshot dated in the future", |repo, pw, data| backup_at(repo, pw, data, Some("2099-01-01 00:00:00"))),
    ];
    for (i, (what, change)) in cases.into_iter().enumerate() {
        let root = tmp.path().join(format!("case{i}"));
        std::fs::create_dir_all(&root).unwrap();
        let (a, pa) = make_repo(&root, "a");
        let data = root.join("data-a");
        backup_at(&a, &pa, &data, Some("2026-01-01 12:00:00"));
        backup_at(&a, &pa, &data, Some("2026-01-02 12:00:00"));
        let cfg = OffsiteConfig::parse(&config_text(&s3.url, &root, &[(&format!("r{i}"), &a, &pa)], "")).unwrap();
        let state = root.join("state");
        let st = run_with(&cfg, &keys, &state, Utc::now()).await;
        assert!(st.ok(), "{what}: {st:?}");
        let dest = format!("s3:{}/bucket/r{i}", s3.url);
        let off = offsite_originals(&dest, &pa);
        assert_eq!(off.len(), 3);

        change(&a, &pa, &data);
        assert_stops(&s3, &cfg, &state, what).await;
        // The next night too, until the operator accepts the source.
        assert_stops(&s3, &cfg, &state, what).await;
        assert_eq!(offsite_originals(&dest, &pa), off, "{what}: the off-site history is intact");
    }

    // Accepting a re-initialised source (removing its record) lets the copy
    // go on, and the old off-site snapshots are still there.
    let root = tmp.path().join("case0");
    let (a, pa) = (root.join("src-a"), root.join("pw-a"));
    let cfg = OffsiteConfig::parse(&config_text(&s3.url, &root, &[("r0", &a, &pa)], "")).unwrap();
    let dest = format!("s3:{}/bucket/r0", s3.url);
    let dated: Vec<String> = snaps_json(&dest, &pa, &s3_env())
        .iter()
        .filter(|s| s["time"].as_str().unwrap().starts_with("2026-01-0"))
        .map(|s| s["original"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(dated.len(), 2);
    std::fs::remove_file(record_path(&root.join("state"), "r0", "source")).unwrap();
    let st = run_with(&cfg, &keys, &root.join("state"), Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    let now = offsite_originals(&dest, &pa);
    let new_source = snapshot_ids(a.to_str().unwrap(), &pa, &[]);
    assert!(dated.iter().all(|o| now.contains(o)), "the old history survives: {dated:?} → {now:?}");
    assert!(now.contains(&new_source[0]), "the new source's snapshot was copied");
    s3.assert_signed();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_whose_retention_forgets_a_few_snapshots_is_accepted() {
    need_restic!();
    let s3 = FakeS3::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let (a, pa) = make_repo(tmp.path(), "a");
    let data = tmp.path().join("data-a");
    for t in ["2026-01-01 12:00:00", "2026-01-02 12:00:00", "2026-01-03 12:00:00"] {
        backup_at(&a, &pa, &data, Some(t));
    }
    let cfg = config(&s3.url, tmp.path(), &[("mac", &a, &pa)]);
    let state = tmp.path().join("state");
    assert!(run_with(&cfg, &FakeKeys::ok(), &state, Utc::now()).await.ok());
    // The source's own nightly retention: the oldest goes, a new one comes.
    let mut snaps = snaps_json(a.to_str().unwrap(), &pa, &[]);
    snaps.sort_by_key(|s| s["time"].as_str().unwrap().to_string());
    restic(&["-r", a.to_str().unwrap(), "--password-file", pa.to_str().unwrap(), "forget", "-q", snaps[0]["id"].as_str().unwrap()]);
    backup_at(&a, &pa, &data, None);
    let st = run_with(&cfg, &FakeKeys::ok(), &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_size_check_counts_stored_versions_and_unfinished_uploads_and_refuses_to_cross_the_limit() {
    need_restic!();
    let s3 = FakeS3::start().await;
    s3.state.versioning.store(true, Ordering::SeqCst);
    let tmp = tempfile::tempdir().unwrap();
    let (a, pa) = make_repo(tmp.path(), "a");
    let mut cfg = config(&s3.url, tmp.path(), &[("mac", &a, &pa)]);
    let state = tmp.path().join("state");
    let keys = FakeKeys::ok();

    // What other uploads left in the bucket: hidden versions (a bucket that
    // keeps every version) and an unfinished multipart upload, over several
    // listing pages (the page size is 3).
    {
        let mut nc = s3.state.noncurrent.lock().unwrap();
        for i in 0..7 {
            nc.push((format!("bucket/old/{i}"), 1_000_000));
        }
        s3.state.uploads.lock().unwrap().push(("bucket/mac/data/00/pending".into(), "upload-1".into(), vec![300_000; 5]));
        s3.state.uploads.lock().unwrap().push(("bucket/mac/data/01/pending".into(), "upload-2".into(), vec![100_000]));
    }
    let hidden = 7_000_000 + 1_500_000 + 100_000;

    // The limit just under what is stored plus this upload: nothing goes up.
    cfg.limit_bytes = hidden + 1_000;
    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert_eq!(st.failures, vec![Failure::SizeLimit]);
    let size = st.size.unwrap();
    assert_eq!(size.stored_bytes, hidden, "every version and every part is counted");
    assert!(size.upload_bytes > 1_000 && size.level() == SizeLevel::Over);
    assert_eq!(s3.state.writes.load(Ordering::SeqCst), 0, "nothing was uploaded");
    assert!(s3.objects().is_empty());

    // Room for it: the copy runs, and a later run counts what the copy and
    // the prune left (current objects and the versions they replaced).
    cfg.limit_bytes = DEFAULT_LIMIT_BYTES;
    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    backup_at(&a, &pa, &tmp.path().join("data-a"), None);
    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    assert!(st.size.unwrap().stored_bytes > hidden);
    // The usage as the job reads it: current objects, the versions the copy
    // and the prune replaced or deleted (lock files included), the parts.
    assert!(s3.noncurrent_bytes() > 7_000_000, "restic's deletes left versions");
    let creds = s3::Credentials { id: KEY_ID, secret: KEY_SECRET, region: "us-east-1" };
    let usage = s3::bucket_usage(&s3::Endpoint::parse(&cfg.destination).unwrap(), &creds, 3).await.unwrap();
    assert_eq!(usage.uploads, 1_600_000);
    assert_eq!(usage.total(), s3.current_bytes() + s3.noncurrent_bytes() + 1_600_000);
    let after = run_with(&cfg, &keys, &state, Utc::now()).await.size.unwrap();
    assert_eq!(after.stored_bytes, usage.total(), "the run measured the same before writing anything");

    // At the warning level: reported, and the run goes on.
    cfg.limit_bytes = after.stored_bytes + after.stored_bytes / 10;
    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    assert_eq!(st.size.unwrap().level(), SizeLevel::Warn);
    s3.assert_signed();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_or_unprotected_key_uploads_nothing() {
    need_restic!();
    let s3 = FakeS3::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let (a, pa) = make_repo(tmp.path(), "a");
    let cfg = config(&s3.url, tmp.path(), &[("mac", &a, &pa)]);
    for refusal in [KeyRefusal::Missing, KeyRefusal::Unprotected, KeyRefusal::Malformed] {
        let keys = FakeKeys::refusing(refusal);
        let st = run_with(&cfg, &keys, &tmp.path().join("state"), Utc::now()).await;
        assert_eq!(st.failures, vec![Failure::KeyUnavailable { reason: refusal }]);
        assert_eq!(st.copied, 0);
        assert_eq!(keys.asked.load(Ordering::SeqCst), 1);
    }
    assert_eq!(s3.state.requests.load(Ordering::SeqCst), 0, "nothing reached the bucket");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_key_an_unreachable_endpoint_or_a_refused_write_fails_the_run() {
    need_restic!();
    let s3 = FakeS3::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let (a, pa) = make_repo(tmp.path(), "a");
    let cfg = config(&s3.url, tmp.path(), &[("mac", &a, &pa)]);
    let state = tmp.path().join("state");

    // The right key id with a wrong application key: the signature fails.
    let st = run_with(&cfg, &FakeKeys::wrong_secret(), &state, Utc::now()).await;
    assert_eq!(st.failures, vec![Failure::Unreachable]);
    assert!(st.reason().contains("could not be reached or refused the key"));
    assert!(s3.state.bad_signature.load(Ordering::SeqCst) > 0, "the fake checked the signature, not only the key id");
    assert!(s3.objects().is_empty());

    // Nothing listens at the endpoint.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let cfg_dead = config(&dead, tmp.path(), &[("mac", &a, &pa)]);
    let st = run_with(&cfg_dead, &FakeKeys::ok(), &state, Utc::now()).await;
    assert_eq!(st.failures, vec![Failure::Unreachable]);

    // The key may list but not write: the off-site repository cannot be
    // created.
    s3.state.refuse_writes.store(true, Ordering::SeqCst);
    let st = run_with(&cfg, &FakeKeys::ok(), &state, Utc::now()).await;
    assert_eq!(st.failures, vec![Failure::Init { count: 1 }], "{st:?}");
    // Created, then the writes are refused: the copy fails.
    s3.state.refuse_writes.store(false, Ordering::SeqCst);
    assert!(run_with(&cfg, &FakeKeys::ok(), &state, Utc::now()).await.ok());
    backup_at(&a, &pa, &tmp.path().join("data-a"), None);
    s3.state.refuse_writes.store(true, Ordering::SeqCst);
    let st = run_with(&cfg, &FakeKeys::ok(), &state, Utc::now()).await;
    assert_eq!(st.failures, vec![Failure::Copy { count: 1 }], "{st:?}");
    s3.state.refuse_writes.store(false, Ordering::SeqCst);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_created_offsite_repository_whose_config_is_gone_is_not_created_again() {
    need_restic!();
    let s3 = FakeS3::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let (a, pa) = make_repo(tmp.path(), "a");
    let cfg = config(&s3.url, tmp.path(), &[("mac", &a, &pa)]);
    let state = tmp.path().join("state");
    assert!(run_with(&cfg, &FakeKeys::ok(), &state, Utc::now()).await.ok());
    let keys_before: Vec<String> = s3.objects().keys().filter(|k| k.starts_with("bucket/mac/keys/")).cloned().collect();
    s3.state.objects.lock().unwrap().remove("bucket/mac/config");
    let st = run_with(&cfg, &FakeKeys::ok(), &state, Utc::now()).await;
    assert_eq!(st.failures, vec![Failure::Init { count: 1 }]);
    assert!(!s3.objects().contains_key("bucket/mac/config"), "no new config was written");
    let keys_after: Vec<String> = s3.objects().keys().filter(|k| k.starts_with("bucket/mac/keys/")).cloned().collect();
    assert_eq!(keys_before, keys_after, "no new key was written");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_source_or_an_unprotected_restic_stops_the_run_before_the_key() {
    let tmp = tempfile::tempdir().unwrap();
    let empty = tmp.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let pw = tmp.path().join("pw");
    let keys = FakeKeys::ok();
    // A missing source (an unmounted disk leaves an empty mount point).
    // restic_bin is a root-owned file present on every machine: the default
    // /usr/bin/restic does not exist on a Mac, and the run stops at the
    // source check before restic would start. The check wants a canonical
    // path, and /bin/sh is a symbolic link on usr-merged Linux systems
    // (/bin -> usr/bin, sh -> bash or dash), so the test uses what it
    // resolves to (on a Mac, /bin/sh itself).
    let sh = std::fs::canonicalize("/bin/sh").unwrap();
    let text = config_text("http://127.0.0.1:9", tmp.path(), &[("y", &empty, &pw)], &format!("restic_bin = \"{}\"", sh.display()));
    let cfg = OffsiteConfig::parse(&text).unwrap();
    let st = run_with(&cfg, &keys, &tmp.path().join("state"), Utc::now()).await;
    assert_eq!(st.failures, vec![Failure::SourceMissing { count: 1 }]);
    assert!(st.size.is_none());

    // restic in a directory this user can write receives no key.
    let fake = tmp.path().join("restic");
    std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
    let text = config_text("http://127.0.0.1:9", tmp.path(), &[("y", &empty, &pw)], &format!("restic_bin = \"{}\"", fake.display()));
    let cfg = OffsiteConfig::parse(&text).unwrap();
    let st = run_with(&cfg, &keys, &tmp.path().join("state"), Utc::now()).await;
    assert_eq!(st.failures, vec![Failure::Config]);
    assert_eq!(keys.asked.load(Ordering::SeqCst), 0, "the key is not even asked for");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_job_writes_a_config_failure_and_a_held_lock_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("state");
    let keys = |_: &OffsiteConfig| -> Box<dyn KeySource> { Box::new(FakeKeys::ok()) };

    // No configuration file: a failed run with a `config` status, non-zero.
    let err = run_job_with(&tmp.path().join("missing.toml"), Some(&state), &keys).await.unwrap_err();
    assert!(format!("{err:#}").contains("the off-site configuration is invalid"), "{err:#}");
    let st = Status::parse(&std::fs::read_to_string(state.join(STATUS_FILE)).unwrap()).unwrap();
    assert_eq!(st.failures, vec![Failure::Config]);

    // Another run holds the lock: this one fails and writes no status.
    // A state directory of its own: re-locking the file the run above just
    // unlocked can find it busy, because a child that another test of this
    // binary spawns meanwhile keeps a copy of every descriptor until its
    // exec, and a flock belongs to the open file, not to the descriptor.
    let state = tmp.path().join("state-held");
    let held = lock(&state).unwrap().expect("a lock file nothing has opened yet is free");
    let err = run_job_with(&tmp.path().join("missing.toml"), Some(&state), &keys).await.unwrap_err();
    assert!(format!("{err:#}").contains("another off-site run holds"), "{err:#}");
    assert!(!state.join(STATUS_FILE).exists());
    drop(held);
}

#[test]
fn the_configuration_is_validated() {
    let ok = "destination = \"s3:https://s3.example.com/bucket\"\n[[repository]]\nname = \"a\"\npath = \"/srv/a\"\npassword_file = \"/root/a\"\n";
    let c = OffsiteConfig::parse(ok).unwrap();
    assert_eq!((c.limit_bytes, c.warn_percent, c.key_file.as_ref()), (9_000_000_000, 80, None));
    assert_eq!(c.restic_bin, PathBuf::from(DEFAULT_RESTIC));
    assert_eq!(c.retention, Retention { keep_daily: 7, keep_weekly: 4, keep_monthly: 12 });
    assert_eq!(c.destination_of(&c.repositories[0]), "s3:https://s3.example.com/bucket/a");
    for bad in [
        ok.replace("s3:https", "sftp:https"),
        ok.replace("/bucket\"", "/bucket/\""),
        ok.replace("s3.example.com/bucket", "s3.example.com"),
        ok.replace("name = \"a\"", "name = \"../a\""),
        ok.replace("/srv/a", "srv/a"),
        ok.replace("/root/a", "a"),
        format!("{ok}[[repository]]\nname = \"a\"\npath = \"/srv/b\"\npassword_file = \"/root/b\"\n"),
        format!("limit_bytes = 0\n{ok}"),
        format!("warn_percent = 0\n{ok}"),
        format!("key_file = \"key.toml\"\n{ok}"),
        // The broker settings of the earlier key source are refused.
        format!("key_reference = \"backup-offsite-key\"\n{ok}"),
        format!("broker_socket = \"/var/run/nucleus-broker/broker.sock\"\n{ok}"),
        format!("restic_bin = \"restic\"\n{ok}"),
        format!("unknown = 1\n{ok}"),
        format!("prune_max_unused = \"\"\n{ok}"),
        format!("list_page_size = 0\n{ok}"),
        format!("{ok}[retention]\nkeep_daily = 0\nkeep_weekly = 0\nkeep_monthly = 0\n"),
        "destination = \"s3:https://s3.example.com/bucket\"\nrepository = []\n".to_string(),
    ] {
        assert!(OffsiteConfig::parse(&bad).is_err(), "accepted: {bad}");
    }
}

#[test]
fn the_configuration_file_must_be_protected() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(tmp.path()).unwrap();
    let path = dir.join("offsite.toml");
    std::fs::write(&path, "destination = \"s3:https://s3.example.com/b\"\n[[repository]]\nname = \"a\"\npath = \"/srv/a\"\npassword_file = \"/root/a\"\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    // The baseline must pass, or the 0620 case below would fail for another
    // reason: on a machine whose temp directory's ancestors are not
    // protected, the test is skipped, not passed.
    if let Err(e) = load_config(&path) {
        eprintln!("SKIPPED: the temp directory's ancestors are not protected here: {e:#}");
        return;
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o620)).unwrap();
    let err = load_config(&path).unwrap_err();
    assert!(format!("{err:#}").contains("not protected"), "{err:#}");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(load_config(&path).is_ok());
}

#[test]
fn the_key_file_path_is_the_configured_file_else_the_systemd_credential() {
    let creds = std::ffi::OsStr::new("/run/credentials/nucleus-backup-offsite.service");
    assert_eq!(
        key_file_path(None, Some(creds)),
        Some(PathBuf::from("/run/credentials/nucleus-backup-offsite.service/backup-offsite-key"))
    );
    assert_eq!(key_file_path(Some(Path::new("/etc/k.toml")), Some(creds)), Some(PathBuf::from("/etc/k.toml")));
    assert_eq!(key_file_path(None, Some(std::ffi::OsStr::new(""))), None);
    assert_eq!(key_file_path(None, None), None);
}

/// The key file: read when only its owner can read it and nobody else can
/// change it or a folder above it; refused with a fixed reason otherwise,
/// and no refusal or log carries the file's text.
#[tokio::test]
async fn the_key_file_is_read_only_when_protected() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(tmp.path()).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join("backup-offsite-key");
    // SAFETY: getuid has no failure mode.
    let me = unsafe { libc::getuid() };
    let keys = |p: Option<PathBuf>| KeyFile { path: p, owners: vec![0, me] };

    assert_eq!(keys(None).key().await.err(), Some(KeyRefusal::Missing), "no path");
    assert_eq!(keys(Some(path.clone())).key().await.err(), Some(KeyRefusal::Missing), "no file");

    std::fs::write(&path, "key_id = \"kid-1\"\napplication_key = \"app-secret-1\"\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
    // The temp directory's ancestors must be protected for the baseline;
    // on a machine where they are not, the test is skipped, not passed.
    if let Err(e) = nucleus_core::protected_path::check_protected_path(&path, &[0, me]) {
        eprintln!("SKIPPED: the temp directory's ancestors are not protected here: {e:#}");
        return;
    }
    let k = keys(Some(path.clone())).key().await.unwrap();
    assert_eq!((k.id.expose(), k.secret.expose()), ("kid-1", "app-secret-1"));

    // Readable or writable by others: refused.
    for mode in [0o440, 0o404, 0o620] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(keys(Some(path.clone())).key().await.err(), Some(KeyRefusal::Unprotected), "{mode:o}");
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    // A folder above it that the group can write: refused.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o770)).unwrap();
    assert_eq!(keys(Some(path.clone())).key().await.err(), Some(KeyRefusal::Unprotected));
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    // An owner that is not trusted: refused.
    if me != 0 {
        assert_eq!(KeyFile { path: Some(path.clone()), owners: vec![0] }.key().await.err(), Some(KeyRefusal::Unprotected));
    }
    // A symbolic link to it: refused.
    let link = dir.join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert_eq!(keys(Some(link)).key().await.err(), Some(KeyRefusal::Unprotected));

    // Not exactly the two keys, or an empty value: malformed.
    for text in [
        "key_id = \"kid-1\"\n",
        "key_id = \"kid-1\"\napplication_key = \"\"\n",
        "key_id = \"kid-1\"\napplication_key = \"s\"\nextra = 1\n",
        "not toml at all: app-secret-2",
    ] {
        std::fs::write(&path, text).unwrap();
        assert_eq!(keys(Some(path.clone())).key().await.err(), Some(KeyRefusal::Malformed), "{text}");
    }
}

#[test]
fn status_locations() {
    assert_eq!(status_location("/var/lib/x/status.json", None).unwrap(), StatusLocation::Local("/var/lib/x/status.json".into()));
    assert_eq!(
        status_location("ssh:/var/lib/x/status.json", Some("sftp:homelab:/srv/backup/repo")).unwrap(),
        StatusLocation::Ssh { host: "homelab".into(), path: "/var/lib/x/status.json".into() }
    );
    assert!(status_location("ssh:relative", Some("sftp:homelab:/srv/backup/repo")).is_err());
    assert!(status_location("ssh:/x", None).is_err());
    assert!(status_location("relative", None).is_err());
}

#[tokio::test]
async fn the_report_turns_a_failed_status_into_an_item_and_one_alert() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let state = tmp.path().join("state");
    let st = Status {
        version: STATUS_VERSION,
        run_id: "2026-11-11T03:30:00+00:00".into(),
        finished_at: "2026-11-11T03:31:00+00:00".into(),
        failures: vec![Failure::KeyUnavailable { reason: KeyRefusal::Missing }],
        size: None,
        repositories: 2,
        copied: 0,
    };
    write_status(&state, &st).unwrap();
    let loc = StatusLocation::Local(state.join(STATUS_FILE));
    let cfg = nucleus_core::config::BackupConfig::default();
    let alerts = crate::Alerts { enabled: true, target: Some("5511999999999@s.whatsapp.net".into()), channels: vec!["whatsapp-dm".into()], ntfy: None };
    let now = DateTime::parse_from_rfc3339("2026-11-11T04:00:00Z").unwrap().with_timezone(&Utc);
    assert_eq!(report(&ws, &loc, &cfg, &alerts, now).await.unwrap(), 1);
    assert_eq!(report(&ws, &loc, &cfg, &alerts, now).await.unwrap(), 0, "the same run alerts once");
    let items = nucleus_core::backup_offsite::open_items(&ws).await.unwrap();
    assert_eq!(items.len(), 1);
    let pool = nucleus_core::whatsapp_queue::open(&ws).await.unwrap();
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT target, body FROM outbound_queue").fetch_all(&pool).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].1.contains("the storage key file is missing"), "{}", rows[0].1);

    // `nucleus backup offsite report` prints the open items from the store.
    let items = nucleus_core::backup_offsite::open_items(&ws).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].problem, nucleus_core::backup_offsite::Problem::Failed { runs: 1 });
    assert_eq!(items[0].since, "2026-11-11T04:00:00+00:00", "opened when the report saw it");

    // A good run: closed, one recovery note.
    let ok = Status { run_id: "2026-11-12T03:30:00+00:00".into(), failures: vec![], copied: 2, ..st };
    write_status(&state, &ok).unwrap();
    assert_eq!(report(&ws, &loc, &cfg, &alerts, now + chrono::Duration::days(1)).await.unwrap(), 1);
    assert!(nucleus_core::backup_offsite::open_items(&ws).await.unwrap().is_empty());
}

#[test]
fn offsite_reporting_depends_only_on_this_machines_configuration() {
    let mut cfg = nucleus_core::config::BackupConfig::default();
    assert_eq!(scheduled_report_setting(&cfg), None);
    cfg.offsite_status = Some("/private-backup/status.json".into());
    assert_eq!(
        scheduled_report_setting(&cfg),
        cfg.offsite_status.as_deref()
    );
}
