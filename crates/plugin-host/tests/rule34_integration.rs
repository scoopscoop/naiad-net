//! Hermetic integration tests for the `plugins/rule34/` Python tagger.
//!
//! Each test spins up a minimal in-process HTTP stub server (TCP listener in a
//! background thread) that serves canned rule34 dapi JSON responses.
//! The rule34 plugin's `base_url` setting is pointed at the stub, so no real
//! network traffic leaves the test machine and CI stays deterministic.
//!
//! Gate: all tests skip cleanly when `python3` is not on PATH, matching the
//! cross-platform CI policy from the design doc.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use naiad_plugin_host::host::{HostConfig, PluginHost};
use naiad_plugin_host::manifest::Manifest;

// ── Helpers ───────────────────────────────────────────────────────────────────

fn python3_available() -> bool {
    // Verified probe: on Windows a bare `python3` spawn check passes on the
    // Store alias stub and every fixture then fails.
    naiad_plugin_host::runtime::python_available()
}

/// Path to the rule34 plugin directory (workspace root / plugins / rule34).
fn rule34_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .join("plugins/rule34")
}

/// Load the rule34 manifest.
fn load_rule34_manifest() -> Manifest {
    let toml_path = rule34_dir().join("plugin.toml");
    let text =
        std::fs::read_to_string(&toml_path).unwrap_or_else(|e| panic!("read {toml_path:?}: {e}"));
    Manifest::parse(&text)
        .expect("rule34 manifest is valid")
        .with_dir(rule34_dir())
}

/// Build a `PluginHost` for the rule34 plugin with `settings` injected.
fn make_rule34_host(settings: HashMap<String, serde_json::Value>) -> PluginHost {
    let manifest = load_rule34_manifest();
    let config = HostConfig {
        handshake_timeout: Duration::from_secs(15),
        request_timeout: Duration::from_secs(15),
        bulk_import_idle_timeout: Duration::from_secs(15),
        idle_shutdown_timeout: Duration::from_secs(300),
        shutdown_grace: Duration::from_millis(500),
        quarantine_threshold: 3,
        quarantine_window: Duration::from_secs(60),
        quarantine_cooldown: Duration::from_secs(60),
    };
    PluginHost::new(manifest, settings, config)
}

// ── Stub HTTP server ──────────────────────────────────────────────────────────

/// Recorded HTTP request (method, path+query).
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
}

/// A stub server that cycles through a list of `(status, body)` responses in
/// order.  The `n`-th connection gets the `n`-th response (wrapping around).
struct MultiStubServer {
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    responses: Vec<(u16, String)>,
}

impl MultiStubServer {
    fn handle_connection(&self, stream: TcpStream, response_idx: usize) {
        let mut reader = BufReader::new(&stream);
        let mut first_line = String::new();
        if reader.read_line(&mut first_line).is_err() {
            return;
        }
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                }
            }
        }
        let parts: Vec<&str> = first_line.splitn(3, ' ').collect();
        if parts.len() >= 2 {
            let mut guard = self.requests.lock().unwrap();
            guard.push(RecordedRequest {
                method: parts[0].to_owned(),
                path: parts[1].to_owned(),
            });
        }

        let (status_code, body) = &self.responses[response_idx % self.responses.len()];
        let status_text = match status_code {
            200 => "200 OK",
            429 => "429 Too Many Requests",
            503 => "503 Service Unavailable",
            _ => "500 Internal Server Error",
        };
        let response = format!(
            "HTTP/1.1 {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut writer = &stream;
        let _ = writer.write_all(response.as_bytes());
    }
}

/// Spawn a single-response stub: all connections get the same `(status, body)`.
fn start_stub(
    status: u16,
    body: impl Into<String>,
    max_requests: usize,
) -> (u16, Arc<Mutex<Vec<RecordedRequest>>>) {
    start_multi_stub(vec![(status, body.into())], max_requests)
}

/// Spawn a multi-response stub: the n-th connection gets responses[n % len].
fn start_multi_stub(
    responses: Vec<(u16, String)>,
    max_requests: usize,
) -> (u16, Arc<Mutex<Vec<RecordedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let requests_clone = requests.clone();

    std::thread::spawn(move || {
        let stub = MultiStubServer {
            requests: requests_clone,
            responses,
        };
        let mut count = 0;
        for s in listener.incoming().flatten() {
            stub.handle_connection(s, count);
            count += 1;
            if count >= max_requests {
                break;
            }
        }
    });

    (port, requests)
}

// ── Canned API responses ──────────────────────────────────────────────────────

/// Successful rule34 dapi response: array of one post.
const RULE34_POST: &str = r#"[{
  "id": 42,
  "hash": "deadbeef00112233445566778899aabb",
  "tags": "1girl solo long_hair blue_eyes",
  "rating": "explicit",
  "score": 100
}]"#;

/// Post with a non-empty `source` URL.
const RULE34_POST_WITH_SOURCE: &str = r#"[{
  "id": 43,
  "hash": "deadbeef00112233445566778899aabb",
  "tags": "1girl solo",
  "rating": "safe",
  "score": 10,
  "source": "https://twitter.com/example/status/12345"
}]"#;

/// Post with an empty `source` string — the most common case.
const RULE34_POST_EMPTY_SOURCE: &str = r#"[{
  "id": 44,
  "hash": "deadbeef00112233445566778899aabb",
  "tags": "1girl solo",
  "rating": "safe",
  "score": 10,
  "source": ""
}]"#;

/// Empty result: no matching post.
const RULE34_EMPTY: &str = r#"[]"#;

/// Auth failure: bare string (not an array/object).
const RULE34_AUTH_FAIL: &str =
    r#""Missing authentication. Go to api.rule34.xxx for more information""#;

const TEST_MD5: &str = "deadbeef00112233445566778899aabb";
const TEST_API_KEY: &str = "test-api-key-99999";
const TEST_USER_ID: &str = "12345";

// ── Tests ─────────────────────────────────────────────────────────────────────

/// Happy path: md5 lookup returns expected content tags + rating tag.
#[test]
fn rule34_happy_path_tags_and_rating() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, RULE34_POST, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("api_key".into(), serde_json::json!(TEST_API_KEY));
    settings.insert("user_id".into(), serde_json::json!(TEST_USER_ID));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    settings.insert("retry_sleep_s".into(), serde_json::json!(0));

    let host = make_rule34_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "aa", "md5": TEST_MD5},
            "runtime": {}
        }),
    );
    let val = result.expect("tags_for failed");
    let tags = val["tags"].as_array().expect("tags array");

    let tag_strs: Vec<String> = tags
        .iter()
        .map(|t| {
            if let Some(s) = t.as_str() {
                s.to_owned()
            } else {
                t["tag"].as_str().unwrap_or("").to_owned()
            }
        })
        .collect();

    assert!(
        tag_strs.contains(&"1girl".to_owned()),
        "bare content tag expected, got: {tag_strs:?}"
    );
    assert!(
        tag_strs.contains(&"solo".to_owned()),
        "bare content tag expected, got: {tag_strs:?}"
    );
    assert!(
        tag_strs.contains(&"rating:explicit".to_owned()),
        "rating tag expected as 'rating:explicit', got: {tag_strs:?}"
    );

    // All tags carry origin = "rule34".
    for t in tags {
        if t.is_object() {
            assert_eq!(
                t["origin"].as_str(),
                Some("rule34"),
                "per-record origin must be 'rule34'"
            );
        }
    }
}

/// md5 absent in FileRef → plugin returns empty tags without hitting the network.
#[test]
fn rule34_null_md5_returns_empty_no_request() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_stub(200, RULE34_POST, 2);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("api_key".into(), serde_json::json!(TEST_API_KEY));
    settings.insert("user_id".into(), serde_json::json!(TEST_USER_ID));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    settings.insert("retry_sleep_s".into(), serde_json::json!(0));

    let host = make_rule34_host(settings);

    // md5 absent (None — field omitted from JSON per serde skip_serializing_if).
    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "bb"},
            "runtime": {}
        }),
    );
    let val = result.expect("missing md5 must not be an error");
    let tags = val["tags"].as_array().expect("tags array");
    assert!(
        tags.is_empty(),
        "missing md5 must return empty tags, got: {tags:?}"
    );

    // No HTTP request should have been issued.
    let reqs = requests.lock().unwrap();
    assert!(
        reqs.is_empty(),
        "no HTTP request expected for missing md5, got: {reqs:?}"
    );
}

/// rule34's dapi returns an EMPTY body (HTTP 200, Content-Length: 0) when no
/// post matches the md5 — a "no results" signal, not a failure. The plugin must
/// treat it as empty tags, never as a `lookup_failed` error.
#[test]
fn rule34_empty_body_returns_empty_tags() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    // 200 OK with a zero-length body — the real rule34 no-results shape.
    let (port, requests) = start_stub(200, "", 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("api_key".into(), serde_json::json!(TEST_API_KEY));
    settings.insert("user_id".into(), serde_json::json!(TEST_USER_ID));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    settings.insert("retry_sleep_s".into(), serde_json::json!(0));

    let host = make_rule34_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "ff", "md5": TEST_MD5},
            "runtime": {}
        }),
    );

    let val = result.expect("empty body (no results) must not be an error");
    let tags = val["tags"].as_array().expect("tags array");
    assert!(
        tags.is_empty(),
        "empty body must return empty tags, got: {tags:?}"
    );

    // The request was still issued (this is a real network reply, not the
    // short-circuit for a missing md5).
    let reqs = requests.lock().unwrap();
    assert_eq!(reqs.len(), 1, "exactly one HTTP request expected");
}

/// Auth failure: bare-string response → clean error mentioning api_key/user_id.
#[test]
fn rule34_auth_failure_returns_clean_error() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, RULE34_AUTH_FAIL, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("api_key".into(), serde_json::json!("bad-key"));
    settings.insert("user_id".into(), serde_json::json!(TEST_USER_ID));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    settings.insert("retry_sleep_s".into(), serde_json::json!(0));

    let host = make_rule34_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "cc", "md5": TEST_MD5},
            "runtime": {}
        }),
    );
    assert!(result.is_err(), "auth failure must produce an error");
    let msg = format!("{:?}", result.unwrap_err());
    // Error must mention the settings to check, but must NOT echo the api_key value.
    assert!(
        msg.contains("api_key") || msg.contains("user_id") || msg.contains("auth"),
        "error should mention api_key/user_id, got: {msg}"
    );
    assert!(
        !msg.contains("bad-key"),
        "api_key value must not appear in error message, got: {msg}"
    );
}

/// HTTP 429 → backoff + retry path: stub returns 429 once then 200.
#[test]
fn rule34_http_429_backoff_and_retry() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    // First request: 429. Second request: 200 with real post.
    let (port, requests) = start_multi_stub(
        vec![
            (429, r#""Too Many Requests""#.to_owned()),
            (200, RULE34_POST.to_owned()),
        ],
        6,
    );
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("api_key".into(), serde_json::json!(TEST_API_KEY));
    settings.insert("user_id".into(), serde_json::json!(TEST_USER_ID));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    // Tiny sleep so the test finishes in ms, not seconds.
    settings.insert("retry_sleep_s".into(), serde_json::json!(0));

    let host = make_rule34_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "dd", "md5": TEST_MD5},
            "runtime": {}
        }),
    );

    // After the 429+retry the plugin should succeed and return tags.
    let val = result.expect("429 then 200 should succeed after retry");
    let tags = val["tags"].as_array().expect("tags array");
    assert!(
        !tags.is_empty(),
        "should return tags after retry, got empty"
    );

    // Exactly 2 HTTP requests: the 429 and the retry.
    let reqs = requests.lock().unwrap();
    assert_eq!(
        reqs.len(),
        2,
        "expected 2 HTTP requests (429 + retry), got {}: {reqs:?}",
        reqs.len()
    );
}

/// md5 appears in the request URL so the lookup actually uses it.
#[test]
fn rule34_md5_appears_in_request_url() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_stub(200, RULE34_EMPTY, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("api_key".into(), serde_json::json!(TEST_API_KEY));
    settings.insert("user_id".into(), serde_json::json!(TEST_USER_ID));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    settings.insert("retry_sleep_s".into(), serde_json::json!(0));

    let host = make_rule34_host(settings);

    let _ = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "ee", "md5": TEST_MD5},
            "runtime": {}
        }),
    );

    let reqs = requests.lock().unwrap();
    assert!(!reqs.is_empty(), "plugin must issue an HTTP request");
    let url = &reqs[0].path;
    // The URL must include the md5 in tags=md5:<hash> and the api_key.
    assert!(
        url.contains(TEST_MD5),
        "md5 hex must appear in request URL, got: {url}"
    );
    assert!(
        url.contains("user_id"),
        "user_id must appear in request URL, got: {url}"
    );
}

/// Secret hygiene (Finding 2): rule34 scrubs the *raw* api_key from error text,
/// but a scheme-less `base_url` leaks the URL with the key in its
/// `urlencode`d form. If the key contains characters urlencode escapes
/// (`+ / =`), the raw-string scrub misses the encoded form. Both forms must be
/// absent from the surfaced error.
#[test]
fn rule34_scheme_less_base_url_does_not_leak_encoded_api_key() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    const SECRET: &str = "sek+ret/key=99";
    let encoded = "sek%2Bret%2Fkey%3D99";

    let mut settings = HashMap::new();
    // Bare word, no scheme -> urllib ValueError carrying the full URL.
    settings.insert("base_url".into(), serde_json::json!("notaurl"));
    settings.insert("api_key".into(), serde_json::json!(SECRET));
    settings.insert("user_id".into(), serde_json::json!(TEST_USER_ID));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    settings.insert("retry_sleep_s".into(), serde_json::json!(0));

    let host = make_rule34_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "cc", "md5": TEST_MD5},
            "runtime": {}
        }),
    );
    assert!(
        result.is_err(),
        "scheme-less base_url must produce an error"
    );
    let msg = format!("{:?}", result.unwrap_err());
    assert!(
        !msg.contains(SECRET),
        "raw api_key must not appear in error message, got: {msg}"
    );
    assert!(
        !msg.contains(encoded),
        "percent-encoded api_key must not appear in error message, got: {msg}"
    );
}

// ── M3: URL extraction tests ──────────────────────────────────────────────────

/// M3: a post with a non-empty `source` URL emits it in `urls`.
#[test]
fn rule34_emits_url_from_source() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, RULE34_POST_WITH_SOURCE, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("api_key".into(), serde_json::json!(TEST_API_KEY));
    settings.insert("user_id".into(), serde_json::json!(TEST_USER_ID));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    settings.insert("retry_sleep_s".into(), serde_json::json!(0));

    let host = make_rule34_host(settings);

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "md5": TEST_MD5},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");

    let urls = val["urls"].as_array().expect("urls must be an array");
    assert_eq!(urls.len(), 1, "expected 1 url, got: {urls:?}");

    let url_str = urls[0].as_str().expect("url must be a bare string");
    assert_eq!(
        url_str, "https://twitter.com/example/status/12345",
        "url must match the source field"
    );
}

/// M3: a post with an empty `source` field must emit no `urls` key.
#[test]
fn rule34_empty_source_emits_no_urls() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, RULE34_POST_EMPTY_SOURCE, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("api_key".into(), serde_json::json!(TEST_API_KEY));
    settings.insert("user_id".into(), serde_json::json!(TEST_USER_ID));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    settings.insert("retry_sleep_s".into(), serde_json::json!(0));

    let host = make_rule34_host(settings);

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "bb", "md5": TEST_MD5},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");

    // Empty source must produce no urls key (or an empty array).
    let urls = &val["urls"];
    let is_absent_or_empty = urls.is_null() || urls.as_array().is_some_and(|a| a.is_empty());
    assert!(
        is_absent_or_empty,
        "empty source must yield no urls, got: {urls:?}"
    );
}

/// M3: the plugin never emits its own request URL (which carries the api_key).
/// Structural: the source URL from the API response (not the request URL) is what's emitted.
#[test]
fn rule34_url_is_source_not_request_url() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, RULE34_POST_WITH_SOURCE, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("api_key".into(), serde_json::json!(TEST_API_KEY));
    settings.insert("user_id".into(), serde_json::json!(TEST_USER_ID));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    settings.insert("retry_sleep_s".into(), serde_json::json!(0));

    let host = make_rule34_host(settings);

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "cc", "md5": TEST_MD5},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");

    let urls = val["urls"].as_array().expect("urls array");
    for u in urls {
        let url_str = u.as_str().unwrap_or("");
        // The emitted URL must NOT be the stub's base URL (the request URL).
        assert!(
            !url_str.contains(&format!("127.0.0.1:{port}")),
            "plugin must not emit its own request URL, got: {url_str}"
        );
        assert!(
            !url_str.contains(TEST_API_KEY),
            "emitted URL must not contain api_key, got: {url_str}"
        );
    }
}
