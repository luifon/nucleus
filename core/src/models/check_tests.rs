//! ADR-049 C6: the list reader against a local fake endpoint, the list
//! store, the model comparison record and recommendation,
//! the comparison's input and the recommendation. Every name is invented.

use super::*;
use std::sync::{Arc, Mutex};

async fn limited<F: std::future::Future<Output = ()>>(f: F) {
    tokio::time::timeout(Duration::from_secs(60), f).await.expect("test timed out");
}

/// A local HTTP endpoint answering each path with a fixed response.
struct Fake {
    url: String,
    routes: Arc<Mutex<Vec<(String, String)>>>,
    hits: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    async fn start() -> Fake {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let routes: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let (r, h) = (routes.clone(), hits.clone());
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let (r, h) = (r.clone(), h.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut got = Vec::new();
                    while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = sock.read(&mut buf).await else { return };
                        if n == 0 {
                            return;
                        }
                        got.extend_from_slice(&buf[..n]);
                    }
                    let head = String::from_utf8_lossy(&got).to_string();
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                    h.lock().unwrap().push(head.clone());
                    let resp = r.lock().unwrap().iter().find(|(p, _)| *p == path).map(|(_, x)| x.clone());
                    let resp = resp.unwrap_or_else(|| "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into());
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        Fake { url, routes, hits }
    }

    fn serve(&self, path: &str, body: &str) {
        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        self.set(path, resp);
    }

    fn set(&self, path: &str, resp: String) {
        let mut r = self.routes.lock().unwrap();
        r.retain(|(p, _)| p != path);
        r.push((path.to_string(), resp));
    }
}

fn table(providers: &str) -> super::super::ModelsConfig {
    toml::from_str(providers).unwrap()
}

fn ws() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("memory")).unwrap();
    d
}

#[test]
fn each_format_yields_only_model_ids() {
    let ids = |f, p: Option<&str>, b: &str| parse_list(f, p, b).unwrap();
    assert_eq!(ids(ListFormat::Lines, None, "# list\nprobe-a\n\nprobe-b\nprobe-a\nnot an id\n"), ["probe-a", "probe-b"]);
    assert_eq!(ids(ListFormat::Json, None, r#"["probe-a", "<b>x</b>", 3]"#), ["probe-a"]);
    assert_eq!(ids(ListFormat::Json, None, r#"{"data": [{"id": "probe-a"}, {"slug": "probe-b"}, {"name": "probe-c"}]}"#), ["probe-a", "probe-b"]);
    assert_eq!(ids(ListFormat::Json, Some("probe-"), r#"{"models": ["probe-a", "other-b"]}"#), ["probe-a"]);
    let md = "| Model | API id |\n| Probe | `probe-large-2` |\nRun `npm test` or `probe-small-1`; see [probe-in-text](x).\n`probe-large-2`\n";
    assert_eq!(ids(ListFormat::MarkdownCode, Some("probe-"), md), ["probe-large-2", "probe-small-1"]);
    assert!(parse_list(ListFormat::Json, None, "<html>").is_err());
    assert!(valid_id("probe-1.5[x]_y") && !valid_id("-probe") && !valid_id("probe a") && !valid_id(&"m".repeat(101)));
    let many: String = (0..800).map(|i| format!("probe-{i}\n")).collect();
    assert_eq!(ids(ListFormat::Lines, None, &many).len(), MAX_IDS);
}

#[test]
fn a_source_setting_is_checked() {
    let ok = |s: &str| toml::from_str::<super::super::Provider>(&format!("name = \"p\"\nrunner = \"codex\"\nmodel_list = {s}\n")).unwrap().model_list.unwrap().validate();
    assert!(ok("\"none\"").is_ok());
    assert!(ok("{ url = \"https://docs.example.com/models.md\", format = \"markdown-code\", prefix = \"probe-\" }").is_ok());
    assert!(ok("\"some\"").unwrap_err().contains("none"));
    assert!(ok("{ url = \"https://docs.example.com/models.md\", format = \"markdown-code\" }").unwrap_err().contains("prefix"));
    assert!(ok("{ url = \"ftp://docs.example.com/x\", format = \"lines\" }").is_err());
    assert!(ok("{ url = \"https://u:p@docs.example.com/x\", format = \"lines\" }").is_err());
    assert!(toml::from_str::<super::super::Provider>("name = \"p\"\nrunner = \"codex\"\nmodel_list = { url = \"https://x.example/l\", format = \"lines\", key = \"k\" }\n").is_err());
}


/// The daily read against a local endpoint: the list is stored, a model
/// added later is marked new once, a provider without a source is "not
/// available", and the reader's limits hold.
#[tokio::test]
async fn the_daily_read_stores_a_local_list_and_marks_a_new_model_once() {
    limited(async {
        let d = ws();
        let fake = Fake::start().await;
        fake.serve("/models.txt", "probe-a\nprobe-b\n");
        let t = table(&format!(
            "[[provider]]\nname = \"probe\"\nrunner = \"codex\"\nmodel_list = {{ url = \"{}/models.txt\", format = \"lines\" }}\n\n[[provider]]\nname = \"quiet\"\nrunner = \"claude-code\"\n",
            fake.url
        ));
        let now = chrono::Utc::now();
        let r = check(d.path(), &t, true, now).await.unwrap();
        assert_eq!((r[0].status.as_str(), r[0].models, r[0].new_models.len()), ("ok", 2, 0), "the first read marks nothing new");
        assert_eq!(r[1].status, "not-available");
        let req = fake.hits.lock().unwrap()[0].to_lowercase();
        assert!(req.contains(&format!("user-agent: {CLIENT_NAME}")) && !req.contains("authorization") && !req.contains("cookie"), "{req}");
        fake.serve("/models.txt", "probe-a\nprobe-b\nprobe-c\n");
        // Review C6R-2: new only when two consecutive daily reads show it.
        let r = check(d.path(), &t, true, now + chrono::Duration::days(1)).await.unwrap();
        assert!(r[0].new_models.is_empty(), "seen once: not new yet");
        let r = check(d.path(), &t, true, now + chrono::Duration::days(2)).await.unwrap();
        assert_eq!(r[0].new_models, ["probe-c"]);
        let r = check(d.path(), &t, true, now + chrono::Duration::days(3)).await.unwrap();
        assert!(r[0].new_models.is_empty(), "marked once");
        let pool = open(d.path()).await.unwrap();
        assert_eq!(lists(&pool).await.unwrap()["probe"], ["probe-a", "probe-b", "probe-c"]);
        let (first, last): (String, String) =
            sqlx::query_as("SELECT first_seen, last_seen FROM provider_models WHERE model = 'probe-a'").fetch_one(&pool).await.unwrap();
        assert!(first < last, "first seen on day 0, last seen on day 3");
        assert!(due(&pool, now, chrono_tz::UTC).await.unwrap(), "a new model makes the comparison due");
        start_comparison(&pool, now).await.unwrap();
        assert!(!due(&pool, now, chrono_tz::UTC).await.unwrap());
        assert!(due(&pool, now + chrono::Duration::days(40), chrono_tz::UTC).await.unwrap(), "another month");
        pool.close().await;
        // A failed read keeps the stored list and says why.
        fake.set("/models.txt", "HTTP/1.1 302 Found\r\nLocation: http://other.example/list\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into());
        let r = check(d.path(), &t, true, now).await.unwrap();
        assert_eq!(r[0].status, "failed");
        assert!(r[0].detail.contains("302"), "no redirect to another host: {}", r[0].detail);
    })
    .await
}

#[tokio::test]
async fn the_reader_refuses_outside_hosts_plain_http_and_large_bodies() {
    limited(async {
        let e = fetch(std::path::Path::new("/nonexistent-ws"), "https://docs.example.com/models.md", true).await.unwrap_err();
        assert!(format!("{e:#}").contains("localhost"), "{e:#}");
        let fake = Fake::start().await;
        let e = fetch(std::path::Path::new("/nonexistent-ws"), &format!("{}/x", fake.url), false).await.unwrap_err();
        assert!(format!("{e:#}").contains("https"), "{e:#}");
        let big = "p".repeat(MAX_LIST_BYTES + 10);
        fake.serve("/big", &big);
        let e = fetch(std::path::Path::new("/nonexistent-ws"), &format!("{}/big", fake.url), true).await.unwrap_err();
        assert!(format!("{e:#}").contains("larger"), "{e:#}");
        fake.set("/same", format!("HTTP/1.1 302 Found\r\nLocation: {}/list\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", fake.url));
        fake.serve("/list", "probe-a\n");
        assert_eq!(fetch(std::path::Path::new("/nonexistent-ws"), &format!("{}/same", fake.url), true).await.unwrap(), "probe-a\n", "a redirect on the same host is followed");
        // Mutation M5: at most three redirects are followed; a redirect
        // loop on the same host stops.
        let hop = |from: &str, to: &str| fake.set(from, format!("HTTP/1.1 302 Found\r\nLocation: {}{to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", fake.url));
        hop("/h1", "/h2");
        hop("/h2", "/h3");
        hop("/h3", "/list");
        assert_eq!(fetch(std::path::Path::new("/nonexistent-ws"), &format!("{}/h1", fake.url), true).await.unwrap(), "probe-a\n", "three redirects are followed");
        hop("/h0", "/h1");
        assert!(fetch(std::path::Path::new("/nonexistent-ws"), &format!("{}/h0", fake.url), true).await.is_err(), "a fourth redirect is not followed");
        hop("/loop", "/loop");
        assert!(fetch(std::path::Path::new("/nonexistent-ws"), &format!("{}/loop", fake.url), true).await.is_err(), "a redirect loop stops");
    })
    .await
}

#[tokio::test]
async fn the_comparison_gets_the_ids_in_a_data_fence_and_one_recommendation_is_open() {
    limited(async {
        let d = ws();
        let mut l = BTreeMap::new();
        l.insert("probe".to_string(), vec!["probe-a".to_string(), "probe-b".to_string()]);
        let input = comparison_input(&l);
        let open_at = input.find("<<<DATA-").unwrap();
        let end = input.find("<<<END-DATA-").unwrap();
        assert!(input[open_at..end].contains("probe: probe-a, probe-b"), "{input}");
        // Filed, replaced, dismissed.
        let a = file_recommendation(d.path(), "Move level hard to probe-b.").await.unwrap();
        let b = file_recommendation(d.path(), &format!("Prefer probe-b. {}", "x".repeat(5000))).await.unwrap();
        let pool = open(d.path()).await.unwrap();
        let (id, text, _) = open_recommendation(&pool).await.unwrap().unwrap();
        assert_eq!(id, b);
        assert_ne!(a, b);
        assert_eq!(text.chars().count(), MAX_RECOMMENDATION_CHARS);
        assert!(dismiss_recommendation(&pool).await.unwrap());
        assert!(open_recommendation(&pool).await.unwrap().is_none());
        assert!(file_recommendation(d.path(), "  ").await.is_err());
        pool.close().await;
    })
    .await
}


/// Review C6R-2: a model the provider no longer lists leaves the
/// comparison's input at once and the store after 90 days; an id seen only
/// once is never new; at most one new-model comparison per 7 days.
#[tokio::test]
async fn retired_and_one_day_ids_are_not_current_and_new_models_cause_one_comparison_a_week() {
    limited(async {
        let d = ws();
        let pool = open(d.path()).await.unwrap();
        let day = |n: i64| (chrono::Utc::now() + chrono::Duration::days(n)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        store_list(&pool, "probe", &ids(&["a", "b"]), &day(0)).await.unwrap();
        store_list(&pool, "probe", &ids(&["a", "x1"]), &day(1)).await.unwrap(); // b retired, x1 once
        assert_eq!(lists(&pool).await.unwrap()["probe"], ["a", "x1"]);
        let new = store_list(&pool, "probe", &ids(&["a", "x2"]), &day(2)).await.unwrap();
        assert!(new.is_empty(), "x1 seen on one day only, x2 not yet twice");
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM provider_models WHERE new = 1").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0);
        store_list(&pool, "probe", &ids(&["a"]), &day(95)).await.unwrap();
        let kept: Vec<String> = sqlx::query_scalar("SELECT model FROM provider_models ORDER BY model").fetch_all(&pool).await.unwrap();
        assert_eq!(kept, ["a"], "not seen for 90 days: removed");
        // New models cause at most one comparison per 7 days.
        let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&chrono::Utc);
        start_comparison(&pool, at("2027-03-02T10:00:00Z")).await.unwrap();
        sqlx::query("UPDATE provider_models SET new = 1").execute(&pool).await.unwrap();
        let tz = chrono_tz::UTC;
        assert!(!due(&pool, at("2027-03-05T10:00:00Z"), tz).await.unwrap(), "a new model, 3 days after the last comparison: not yet");
        assert!(due(&pool, at("2027-03-10T10:00:00Z"), tz).await.unwrap(), "8 days after: due");
    })
    .await
}
