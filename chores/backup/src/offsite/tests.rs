//! Off-site job tests: temporary restic repositories (synthetic data and
//! passwords) copied to an in-process fake S3 endpoint. Nothing here reaches
//! a real provider or reads a real repository or password. The restic
//! integration tests are skipped when `restic` is not installed.

use super::*;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const KEY_ID: &str = "TESTKEYID0000000000";
const KEY_SECRET: &str = "test-secret-not-a-real-key-0000000000000";
const MARKER: &str = "PLAINTEXT-MARKER-6f1d9c2e-offsite-test";

// ---------------------------------------------------------------- fake S3

#[derive(Default)]
struct S3State {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    requests: AtomicUsize,
    /// Requests whose Authorization header named another key id.
    wrong_key: AtomicUsize,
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

fn query(q: Option<&str>) -> BTreeMap<String, String> {
    q.unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

/// The body of a PUT: plain, or AWS's chunked upload encoding
/// (`<hex size>[;chunk-signature=…]\r\n<data>\r\n` … `0…\r\n[trailers]\r\n`).
fn decode_body(headers: &HeaderMap, body: &[u8]) -> Vec<u8> {
    let streaming = headers.get("x-amz-content-sha256").and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("STREAMING-"));
    if !streaming {
        return body.to_vec();
    }
    let mut out = Vec::new();
    let mut rest = body;
    loop {
        let Some(nl) = rest.windows(2).position(|w| w == b"\r\n") else { break };
        let line = std::str::from_utf8(&rest[..nl]).unwrap();
        let size = usize::from_str_radix(line.split(';').next().unwrap().trim(), 16).unwrap();
        rest = &rest[nl + 2..];
        if size == 0 {
            break;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
    out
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

async fn handle(State(st): State<Arc<S3State>>, req: Request) -> Response {
    st.requests.fetch_add(1, Ordering::SeqCst);
    let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if !auth.contains(&format!("Credential={KEY_ID}/")) {
        st.wrong_key.fetch_add(1, Ordering::SeqCst);
        return (StatusCode::FORBIDDEN, "<Error><Code>InvalidAccessKeyId</Code></Error>").into_response();
    }
    let method = req.method().clone();
    let path = percent_decode(req.uri().path());
    let q = query(req.uri().query());
    let headers = req.headers().clone();
    let body = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap_or_default();
    let path = path.trim_start_matches('/').to_string();
    let (bucket, key) = match path.split_once('/') {
        Some((b, k)) => (b.to_string(), k.to_string()),
        None => (path.clone(), String::new()),
    };
    if key.is_empty() {
        return bucket_op(&st, &method, &bucket, &q);
    }
    let full = format!("{bucket}/{key}");
    match method {
        Method::PUT => {
            let data = decode_body(&headers, &body);
            let tag = etag(&data);
            st.objects.lock().unwrap().insert(full, data);
            ([("ETag", tag)], "").into_response()
        }
        Method::HEAD | Method::GET => {
            let Some(data) = st.objects.lock().unwrap().get(&full).cloned() else {
                return (StatusCode::NOT_FOUND, [("Content-Type", "application/xml")], "<Error><Code>NoSuchKey</Code><Message>no such key</Message></Error>")
                    .into_response();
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
            st.objects.lock().unwrap().remove(&full);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn bucket_op(st: &S3State, method: &Method, bucket: &str, q: &BTreeMap<String, String>) -> Response {
    if method == Method::HEAD || (method == Method::PUT) {
        return StatusCode::OK.into_response();
    }
    if q.contains_key("location") {
        return (
            [("Content-Type", "application/xml")],
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><LocationConstraint xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">us-east-1</LocationConstraint>",
        )
            .into_response();
    }
    // ListObjectsV2.
    let prefix = q.get("prefix").cloned().unwrap_or_default();
    let delimiter = q.get("delimiter").cloned().filter(|d| !d.is_empty());
    let after = q.get("continuation-token").or_else(|| q.get("start-after")).cloned().unwrap_or_default();
    let max: usize = q.get("max-keys").and_then(|m| m.parse().ok()).unwrap_or(1000).max(1);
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
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>{}</Name><Prefix>{}</Prefix><KeyCount>{}</KeyCount><MaxKeys>{max}</MaxKeys><IsTruncated>{truncated}</IsTruncated>",
        xml_escape(bucket),
        xml_escape(&prefix),
        contents.len() + prefixes.len()
    );
    if let Some(d) = &delimiter {
        xml.push_str(&format!("<Delimiter>{}</Delimiter>", xml_escape(d)));
    }
    if truncated {
        xml.push_str(&format!("<NextContinuationToken>{}</NextContinuationToken>", xml_escape(&last)));
    }
    for c in contents {
        xml.push_str(&c);
    }
    for p in prefixes {
        xml.push_str(&format!("<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>", xml_escape(&p)));
    }
    xml.push_str("</ListBucketResult>");
    ([("Content-Type", "application/xml")], xml).into_response()
}

// ---------------------------------------------------------------- keys

struct FakeKeys {
    answer: std::result::Result<(), KeyRefusal>,
    asked: AtomicUsize,
}

impl FakeKeys {
    fn ok() -> Self {
        FakeKeys { answer: Ok(()), asked: AtomicUsize::new(0) }
    }
    fn refusing(r: KeyRefusal) -> Self {
        FakeKeys { answer: Err(r), asked: AtomicUsize::new(0) }
    }
}

#[async_trait::async_trait]
impl KeySource for FakeKeys {
    async fn key(&self) -> std::result::Result<StorageKey, KeyRefusal> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.answer?;
        Ok(StorageKey { id: Secret::new(KEY_ID.into()), secret: Secret::new(KEY_SECRET.into()) })
    }
}

// ---------------------------------------------------------------- repos

fn restic_installed() -> bool {
    std::process::Command::new("restic").arg("version").output().is_ok_and(|o| o.status.success())
}

fn restic(args: &[&str]) -> std::process::Output {
    let out = std::process::Command::new("restic").args(args).env("RESTIC_PROGRESS_FPS", "0").output().unwrap();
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

fn backup_again(repo: &Path, pw: &Path, data: &Path) {
    std::fs::write(data.join("more.txt"), format!("{MARKER} second\n")).unwrap();
    restic(&["-r", repo.to_str().unwrap(), "--password-file", pw.to_str().unwrap(), "backup", "-q", "--host", "test", data.to_str().unwrap()]);
}

fn config(s3: &str, root: &Path, repos: &[(&str, &Path, &Path)]) -> OffsiteConfig {
    let mut text = format!(
        "destination = \"s3:{s3}/bucket\"\nregion = \"us-east-1\"\nstate_dir = \"{}\"\n",
        root.join("state").display()
    );
    for (name, path, pw) in repos {
        text.push_str(&format!(
            "[[repository]]\nname = \"{name}\"\npath = \"{}\"\npassword_file = \"{}\"\n",
            path.display(),
            pw.display()
        ));
    }
    OffsiteConfig::parse(&text).unwrap()
}

fn snapshot_ids(repo: &str, pw: &Path, env: &[(&str, &str)]) -> Vec<String> {
    let out = std::process::Command::new("restic")
        .args(["-r", repo, "--password-file", pw.to_str().unwrap(), "snapshots", "--json", "--no-lock"])
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    v.iter().map(|s| s["id"].as_str().unwrap().to_string()).collect()
}

fn s3_env() -> [(&'static str, &'static str); 2] {
    [("AWS_ACCESS_KEY_ID", KEY_ID), ("AWS_SECRET_ACCESS_KEY", KEY_SECRET)]
}

// ---------------------------------------------------------------- tests

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_each_repository_encrypted_restores_and_keeps_the_source_retention() {
    if !restic_installed() {
        eprintln!("restic is not installed; skipped");
        return;
    }
    let s3 = FakeS3::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let (a, pa) = make_repo(tmp.path(), "a");
    let (b, pb) = make_repo(tmp.path(), "b");
    let cfg = config(&s3.url, tmp.path(), &[("mac", &a, &pa), ("homelab", &b, &pb)]);
    let keys = FakeKeys::ok();
    let state = tmp.path().join("state");

    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    assert_eq!((st.repositories, st.copied), (2, 2));
    let size = st.size.unwrap();
    assert_eq!(size.total_bytes, dir_size(&a).unwrap() + dir_size(&b).unwrap());
    assert_eq!((size.limit_bytes, size.warn_bytes), (DEFAULT_LIMIT_BYTES, 7_200_000_000));
    assert_eq!(s3.state.wrong_key.load(Ordering::SeqCst), 0, "every request carried the broker's key id");

    // One off-site repository per source, under its name, and no plaintext.
    let objects = s3.objects();
    assert!(objects.keys().any(|k| k.starts_with("bucket/mac/") && k.ends_with("/config") || k == "bucket/mac/config"));
    assert!(objects.keys().any(|k| k == "bucket/homelab/config"));
    assert!(objects.keys().all(|k| k.starts_with("bucket/mac/") || k.starts_with("bucket/homelab/")));
    for (k, v) in &objects {
        assert!(!v.windows(MARKER.len()).any(|w| w == MARKER.as_bytes()), "plaintext in {k}");
        assert!(!v.windows(KEY_SECRET.len()).any(|w| w == KEY_SECRET.as_bytes()), "the key in {k}");
    }
    // Nothing of the key in the state directory either.
    for e in std::fs::read_dir(&state).unwrap() {
        let p = e.unwrap().path();
        if p.is_file() {
            assert!(!std::fs::read_to_string(&p).unwrap_or_default().contains(KEY_SECRET));
        }
    }

    // A restore from the off-site copy, with only the restic password.
    let dest_a = format!("s3:{}/bucket/mac", s3.url);
    let target = tmp.path().join("restored");
    let out = std::process::Command::new("restic")
        .args(["-r", &dest_a, "--password-file", pa.to_str().unwrap(), "-o", "s3.region=us-east-1", "restore", "latest", "--target"])
        .arg(&target)
        .envs(s3_env())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let restored = target.join(tmp.path().strip_prefix("/").unwrap()).join("data-a/note.txt");
    assert_eq!(std::fs::read_to_string(restored).unwrap(), format!("{MARKER} a\n"));

    // A second run copies nothing new and still succeeds.
    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    assert_eq!(snapshot_ids(&dest_a, &pa, &s3_env()).len(), 1);

    // The source makes a new snapshot and forgets the old one: the off-site
    // copy follows after the next run.
    backup_again(&a, &pa, &tmp.path().join("data-a"));
    let before = snapshot_ids(a.to_str().unwrap(), &pa, &[]);
    assert_eq!(before.len(), 2);
    restic(&["-r", a.to_str().unwrap(), "--password-file", pa.to_str().unwrap(), "forget", "-q", &before[0]]);
    let st = run_with(&cfg, &keys, &state, Utc::now()).await;
    assert!(st.ok(), "{st:?}");
    let off = snapshot_ids(&dest_a, &pa, &s3_env());
    assert_eq!(off.len(), 1, "the forgotten snapshot is gone off-site too");

    // The status file round-trips through the workspace parser.
    write_status(&state, &st).unwrap();
    let text = std::fs::read_to_string(state.join(STATUS_FILE)).unwrap();
    assert_eq!(Status::parse(&text).unwrap(), st);
    assert!(!text.contains("mac") && !text.contains(tmp.path().to_str().unwrap()), "no names or paths in the status");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_broker_or_a_missing_key_uploads_nothing() {
    if !restic_installed() {
        eprintln!("restic is not installed; skipped");
        return;
    }
    let s3 = FakeS3::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let (a, pa) = make_repo(tmp.path(), "a");
    let cfg = config(&s3.url, tmp.path(), &[("mac", &a, &pa)]);
    for refusal in [KeyRefusal::Locked, KeyRefusal::Missing, KeyRefusal::BrokerUnreachable] {
        let keys = FakeKeys::refusing(refusal);
        let st = run_with(&cfg, &keys, &tmp.path().join("state"), Utc::now()).await;
        assert_eq!(st.failures, vec![Failure::KeyUnavailable { reason: refusal }]);
        assert_eq!(st.copied, 0);
        assert_eq!(keys.asked.load(Ordering::SeqCst), 1);
    }
    assert_eq!(s3.state.requests.load(Ordering::SeqCst), 0, "nothing reached the bucket");
}

#[tokio::test]
async fn the_size_limit_stops_the_upload_and_the_warning_level_reports() {
    let tmp = tempfile::tempdir().unwrap();
    // A directory with a `config` file stands for a repository: the size
    // check runs before restic.
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("data/00")).unwrap();
    std::fs::write(repo.join("config"), vec![0u8; 100]).unwrap();
    std::fs::write(repo.join("data/00/pack"), vec![0u8; 900]).unwrap();
    std::os::unix::fs::symlink("/", repo.join("loop")).unwrap();
    assert_eq!(dir_size(&repo).unwrap(), 1000, "links are not followed");
    let pw = tmp.path().join("pw");
    let mut cfg = config("http://127.0.0.1:9", tmp.path(), &[("x", &repo, &pw)]);

    cfg.limit_bytes = 999;
    let keys = FakeKeys::refusing(KeyRefusal::Locked);
    let st = run_with(&cfg, &keys, &tmp.path().join("state"), Utc::now()).await;
    assert_eq!(st.failures, vec![Failure::SizeLimit]);
    assert_eq!(st.size.unwrap().level(), SizeLevel::Over);
    assert_eq!(keys.asked.load(Ordering::SeqCst), 0, "the key is not even asked for");

    // At 80 % of the limit: a warning, and the run goes on (here to the
    // key, which is refused).
    cfg.limit_bytes = 1200;
    let st = run_with(&cfg, &keys, &tmp.path().join("state"), Utc::now()).await;
    assert_eq!(st.size.unwrap().level(), SizeLevel::Warn);
    assert_eq!(st.failures, vec![Failure::KeyUnavailable { reason: KeyRefusal::Locked }]);

    // A missing source (an unmounted disk leaves an empty mount point).
    let empty = tmp.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let cfg = config("http://127.0.0.1:9", tmp.path(), &[("x", &repo, &pw), ("y", &empty, &pw)]);
    let st = run_with(&cfg, &keys, &tmp.path().join("state"), Utc::now()).await;
    assert_eq!(st.failures, vec![Failure::SourceMissing { count: 1 }]);
    assert!(st.size.is_none());
}

#[test]
fn the_configuration_is_validated() {
    let ok = "destination = \"s3:https://s3.example.com/bucket\"\n[[repository]]\nname = \"a\"\npath = \"/srv/a\"\npassword_file = \"/root/a\"\n";
    let c = OffsiteConfig::parse(ok).unwrap();
    assert_eq!((c.limit_bytes, c.warn_percent, c.key_reference.as_str()), (9_000_000_000, 80, DEFAULT_KEY_REFERENCE));
    assert_eq!(c.destination_of(&c.repositories[0]), "s3:https://s3.example.com/bucket/a");
    for bad in [
        ok.replace("s3:https", "sftp:https"),
        ok.replace("/bucket\"", "/bucket/\""),
        ok.replace("name = \"a\"", "name = \"../a\""),
        ok.replace("/srv/a", "srv/a"),
        ok.replace("/root/a", "a"),
        format!("{ok}[[repository]]\nname = \"a\"\npath = \"/srv/b\"\npassword_file = \"/root/b\"\n"),
        format!("limit_bytes = 0\n{ok}"),
        format!("warn_percent = 0\n{ok}"),
        format!("key_reference = \"a b\"\n{ok}"),
        format!("unknown = 1\n{ok}"),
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
    // Whether the system temp directory's ancestors pass depends on the
    // machine; the file's own mode is what this test changes.
    let base = load_config(&path);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o620)).unwrap();
    let err = load_config(&path).unwrap_err();
    assert!(format!("{err:#}").contains("not protected"), "{err:#}");
    if let Err(e) = base {
        eprintln!("the temp directory's ancestors are not protected here: {e:#}");
    }
}

#[tokio::test]
async fn the_broker_client_fails_closed_without_a_broker() {
    let tmp = tempfile::tempdir().unwrap();
    let keys = BrokerKeys { socket: tmp.path().join("broker.sock"), id_reference: "a".into(), key_reference: "b".into() };
    assert_eq!(keys.key().await.err(), Some(KeyRefusal::BrokerUnreachable));
    // A socket of this user is not the broker's (it runs as its own user).
    let path = tmp.path().join("mine.sock");
    let _listener = tokio::net::UnixListener::bind(&path).unwrap();
    let keys = BrokerKeys { socket: path, ..keys };
    assert_eq!(keys.key().await.err(), Some(KeyRefusal::BrokerUnreachable));
}

#[test]
fn retention_forgets_only_copies_whose_source_is_gone() {
    let s = |id: &str, original: Option<&str>| Snap { id: id.into(), original: original.map(Into::into) };
    let source = vec![s("s2", None), s("s3", Some("o3"))];
    let offsite = vec![s("c1", Some("s1")), s("c2", Some("s2")), s("c3", Some("o3")), s("c4", None)];
    assert_eq!(to_forget(&source, &offsite), vec!["c1".to_string(), "c4".to_string()]);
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
        failures: vec![Failure::KeyUnavailable { reason: KeyRefusal::Locked }],
        size: None,
        repositories: 2,
        copied: 0,
    };
    write_status(&state, &st).unwrap();
    let loc = StatusLocation::Local(state.join(STATUS_FILE));
    let cfg = nucleus_core::config::BackupConfig::default();
    let alerts = crate::Alerts { enabled: true, target: Some("5511999999999@s.whatsapp.net".into()) };
    let now = DateTime::parse_from_rfc3339("2026-11-11T04:00:00Z").unwrap().with_timezone(&Utc);
    assert_eq!(report(&ws, &loc, &cfg, &alerts, now).await.unwrap(), 1);
    assert_eq!(report(&ws, &loc, &cfg, &alerts, now).await.unwrap(), 0, "the same run alerts once");
    let items = nucleus_core::backup_offsite::open_items(&ws).await.unwrap();
    assert_eq!(items.len(), 1);
    let pool = nucleus_core::whatsapp_queue::open(&ws).await.unwrap();
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT target, body FROM outbound_queue").fetch_all(&pool).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].1.contains("the login broker is locked"), "{}", rows[0].1);

    // The ADR-046 view lists it.
    let src = nucleus_core::needs_you::sources::OffsiteBackup { workspace_root: ws.clone() };
    let list = nucleus_core::needs_you::collect(&[Box::new(src) as Box<dyn nucleus_core::needs_you::Source>], &Default::default()).await;
    assert_eq!(list.lines.len(), 1);
    assert_eq!(list.lines[0].kind, nucleus_core::needs_you::Kind::Backup);

    // A good run: closed, one recovery note.
    let ok = Status { run_id: "2026-11-12T03:30:00+00:00".into(), failures: vec![], copied: 2, ..st };
    write_status(&state, &ok).unwrap();
    assert_eq!(report(&ws, &loc, &cfg, &alerts, now + chrono::Duration::days(1)).await.unwrap(), 1);
    assert!(nucleus_core::backup_offsite::open_items(&ws).await.unwrap().is_empty());
}
