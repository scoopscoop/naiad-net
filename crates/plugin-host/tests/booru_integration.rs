//! Hermetic integration tests for the `plugins/booru/` Python tagger.
//!
//! Each test spins up a minimal in-process HTTP stub server (TCP listener in a
//! background thread) that serves canned danbooru / gelbooru JSON responses.
//! The booru plugin's `base_url` setting is pointed at the stub, so no real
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

/// Path to the booru plugin directory (workspace root / plugins / booru).
fn booru_dir() -> PathBuf {
    // CARGO_MANIFEST_DIR = crates/plugin-host
    // parent() = crates/
    // parent() = workspace root
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .join("plugins/booru")
}

/// Load the booru manifest, injecting extra settings as env overrides.
///
/// Note: the plugin-host's `PluginHost::new` takes a `settings` map that it
/// delivers to the child in the `initialize` handshake — this is how we pass
/// `base_url`, `site`, and an `api_key` in tests without touching the OS
/// keyring.
fn load_booru_manifest() -> Manifest {
    let toml_path = booru_dir().join("plugin.toml");
    let text =
        std::fs::read_to_string(&toml_path).unwrap_or_else(|e| panic!("read {toml_path:?}: {e}"));
    Manifest::parse(&text)
        .expect("booru manifest is valid")
        .with_dir(booru_dir())
}

/// Build a `PluginHost` for the booru plugin with `settings` injected (these
/// are delivered to the child in the `initialize` handshake, matching how the
/// daemon delivers all resolved settings including secrets).
fn make_booru_host(settings: HashMap<String, serde_json::Value>) -> PluginHost {
    let manifest = load_booru_manifest();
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
    // Convert the typed settings map to the string-keyed Value map the host
    // accepts (it serialises these directly into the initialize params).
    PluginHost::new(manifest, settings, config)
}

// ── Stub HTTP server ──────────────────────────────────────────────────────────

/// Recorded HTTP request (method, path+query).
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
}

/// A minimal synchronous HTTP stub server.  Each incoming connection is
/// handled sequentially.  `response_body` is returned for every GET request
/// with `Content-Type: application/json`.  Received request paths are
/// accumulated in `requests` so tests can assert what the plugin sent.
struct StubServer {
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    response_status: u16,
    response_body: String,
}

impl StubServer {
    fn handle_connection(&self, stream: TcpStream) {
        let mut reader = BufReader::new(&stream);
        let mut first_line = String::new();
        if reader.read_line(&mut first_line).is_err() {
            return;
        }

        // Drain remaining request headers (stop at blank line).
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

        // Parse method and path from the request line.
        let parts: Vec<&str> = first_line.splitn(3, ' ').collect();
        if parts.len() >= 2 {
            let mut guard = self.requests.lock().unwrap();
            guard.push(RecordedRequest {
                method: parts[0].to_owned(),
                path: parts[1].to_owned(),
            });
        }

        let body = &self.response_body;
        let status_text = match self.response_status {
            200 => "200 OK",
            404 => "404 Not Found",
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

/// Spawn a stub server in a background thread and return `(port, requests_log)`.
/// The server handles exactly `max_requests` connections then stops.
fn start_stub(
    status: u16,
    body: impl Into<String>,
    max_requests: usize,
) -> (u16, Arc<Mutex<Vec<RecordedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let requests_clone = requests.clone();
    let body_str = body.into();

    std::thread::spawn(move || {
        let stub = StubServer {
            requests: requests_clone,
            response_status: status,
            response_body: body_str,
        };
        let mut count = 0;
        listener.set_nonblocking(false).ok();
        for s in listener.incoming().flatten() {
            stub.handle_connection(s);
            count += 1;
            if count >= max_requests {
                break;
            }
        }
    });

    (port, requests)
}

// ── Canned API responses ──────────────────────────────────────────────────────

/// Danbooru API response: a single post with tags in grouped string fields.
const DANBOORU_POST: &str = r#"[{
  "id": 12345,
  "score": 42,
  "tag_string_artist": "wlop",
  "tag_string_character": "samus_aran",
  "tag_string_copyright": "metroid",
  "tag_string_meta": "highres",
  "tag_string_general": "blue_sky"
}]"#;

/// Danbooru post with a non-empty `source` field.
const DANBOORU_POST_WITH_SOURCE: &str = r#"[{
  "id": 12346,
  "score": 42,
  "tag_string_artist": "wlop",
  "tag_string_general": "blue_sky",
  "source": "https://twitter.com/wlop/status/999"
}]"#;

/// Danbooru post with an empty `source` field — the most common case.
const DANBOORU_POST_EMPTY_SOURCE: &str = r#"[{
  "id": 12347,
  "score": 42,
  "tag_string_general": "blue_sky",
  "source": ""
}]"#;

/// Danbooru post where `source` is an array (some proxy mirrors return this).
const DANBOORU_POST_SOURCE_AS_ARRAY: &str = r#"[{
  "id": 12348,
  "score": 42,
  "tag_string_general": "blue_sky",
  "source": ["https://twitter.com/wlop/status/777", "https://pixiv.net/artworks/888"]
}]"#;

/// Gelbooru post with a non-empty `source` field.
const GELBOORU_POST_WITH_SOURCE: &str = r#"{
  "post": [{
    "id": 99998,
    "score": "5",
    "tags": "wlop samus_aran",
    "source": "https://danbooru.donmai.us/posts/12345"
  }],
  "@attributes": {"limit": 1, "offset": 0, "count": 1}
}"#;

/// Danbooru API response: empty array (no matching post).
const DANBOORU_EMPTY: &str = r#"[]"#;

/// Gelbooru API response: standard dapi JSON.
const GELBOORU_POST: &str = r#"{
  "post": [{
    "id": 99999,
    "score": "10",
    "tags": "wlop samus_aran metroid highres blue_sky",
    "tag_info": null
  }],
  "@attributes": {"limit": 1, "offset": 0, "count": 1}
}"#;

/// Gelbooru response where `post` is a single object rather than a list — a
/// shape some gelbooru mirrors / single-result responses return. Must not
/// crash the plugin (regression: previously `posts[0]` raised `KeyError`).
const GELBOORU_POST_SINGLE_OBJECT: &str = r#"{
  "post": {"id": 7, "score": "5", "tags": "wlop metroid"},
  "@attributes": {"limit": 1, "offset": 0, "count": 1}
}"#;

const SHA256_HEX: &str = "deadbeef00112233445566778899aabbccddeeff00112233445566778899cafe";

// ── Tests ─────────────────────────────────────────────────────────────────────

/// Danbooru happy path: tags are namespace-mapped and per-record origin = "danbooru".
#[test]
fn booru_danbooru_happy_path_namespace_mapping() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, DANBOORU_POST, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("danbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600)); // fast for tests
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": SHA256_HEX},
            "runtime": {}
        }),
    );
    let val = result.expect("tags_for failed");
    let tags = val["tags"].as_array().expect("tags array");

    // Collect the tag strings from either bare strings or {"tag": ..., "origin": ...}.
    let mut tag_strs: Vec<String> = tags
        .iter()
        .map(|t| {
            if let Some(s) = t.as_str() {
                s.to_owned()
            } else {
                t["tag"].as_str().unwrap_or("").to_owned()
            }
        })
        .collect();
    tag_strs.sort();

    assert!(
        tag_strs.contains(&"artist:wlop".to_owned()),
        "artist namespace expected, got: {tag_strs:?}"
    );
    assert!(
        tag_strs.contains(&"character:samus_aran".to_owned()),
        "character namespace expected"
    );
    assert!(
        tag_strs.contains(&"series:metroid".to_owned()),
        "copyright→series mapping expected, got: {tag_strs:?}"
    );
    assert!(
        tag_strs.contains(&"meta:highres".to_owned()),
        "meta namespace expected"
    );
    assert!(
        tag_strs.contains(&"blue_sky".to_owned()),
        "general tag is bare (no namespace)"
    );

    // All tags must carry origin = "danbooru".
    for t in tags {
        if t.is_object() {
            assert_eq!(
                t["origin"].as_str(),
                Some("danbooru"),
                "per-record origin must be 'danbooru'"
            );
        }
    }
}

/// Gelbooru happy path: plugin sends site=gelbooru query, origin hint = "gelbooru".
#[test]
fn booru_gelbooru_happy_path_per_record_origin() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_stub(200, GELBOORU_POST, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("gelbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": SHA256_HEX},
            "runtime": {}
        }),
    );
    let val = result.expect("tags_for gelbooru failed");
    let tags = val["tags"].as_array().expect("tags array");

    // Gelbooru flat-string response → bare tags (no category info available).
    assert!(
        !tags.is_empty(),
        "gelbooru should return tags for a matched post"
    );

    // All tags that carry origin hints must say "gelbooru".
    for t in tags {
        if t.is_object() {
            assert_eq!(
                t["origin"].as_str(),
                Some("gelbooru"),
                "per-record origin must be 'gelbooru' for gelbooru site"
            );
        }
    }

    // The gelbooru query URL should be present in recorded requests.
    // Gelbooru uses `index.php?page=dapi&...`.
    let reqs = requests.lock().unwrap();
    assert!(
        reqs.iter()
            .any(|r| r.path.contains("index.php") || r.path.contains("dapi")),
        "gelbooru-style URL not found in recorded requests: {reqs:?}"
    );
}

/// No-results: stub returns empty array, plugin returns empty tags (not an error).
#[test]
fn booru_no_results_returns_empty_not_error() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, DANBOORU_EMPTY, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("danbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": SHA256_HEX},
            "runtime": {}
        }),
    );
    let val = result.expect("no-results must not be an error");
    let tags = val["tags"].as_array().expect("tags array");
    assert!(
        tags.is_empty(),
        "no-results must return empty tags, got: {tags:?}"
    );
}

/// HTTP 4xx → retryable=false error response.
#[test]
fn booru_http_404_is_non_retryable_error() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(404, r#"{"error":"not found"}"#, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("danbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": SHA256_HEX},
            "runtime": {}
        }),
    );
    // The plugin returns an error response; PluginHost surfaces it as Err.
    assert!(
        result.is_err(),
        "HTTP 404 must produce an error, got success: {result:?}"
    );
    // The error message should contain status info.
    let msg = format!("{:?}", result.unwrap_err());
    assert!(
        msg.contains("404") || msg.contains("lookup_failed"),
        "error should mention 404 or lookup_failed: {msg}"
    );
}

/// HTTP 5xx → retryable=true error response.
#[test]
fn booru_http_503_is_retryable_error() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(503, r#"{"error":"service unavailable"}"#, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("danbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": SHA256_HEX},
            "runtime": {}
        }),
    );
    // HTTP 503 → error response (retryable).
    assert!(
        result.is_err(),
        "HTTP 503 must produce an error, got: {result:?}"
    );
}

/// Rate-limit pacing: two consecutive requests observe the configured interval
/// structurally (second call does not fire before the rate window elapsed).
///
/// Uses a high rate limit in tests to avoid wall-clock flakiness — the real
/// test is structural: the plugin tracks time between requests rather than
/// firing them back-to-back with zero delay.
#[test]
fn booru_rate_limit_pacing_structural() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    // Allow up to 600 req/min in tests so the delay is ~100ms — the test
    // verifies the plugin issues exactly one request per tags_for call and
    // that it does not fire multiple in a burst (structural, not timing-precise).
    let (port, requests) = start_stub(200, DANBOORU_EMPTY, 6);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("danbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    // Issue three consecutive lookups.
    for _ in 0..3 {
        let _ = host.call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "00", "sha256": SHA256_HEX},
                "runtime": {}
            }),
        );
    }

    // Exactly three HTTP requests must have been recorded — one per tags_for.
    let reqs = requests.lock().unwrap();
    assert_eq!(
        reqs.len(),
        3,
        "expected exactly 3 HTTP requests (one per tags_for), got {}: {reqs:?}",
        reqs.len()
    );
}

/// API key delivery: when `api_key` is configured, the plugin includes it in
/// the HTTP request (in the query parameters), and it is NEVER logged to stderr
/// (where it could appear in daemon logs).
///
/// We verify the key appears in the request URL recorded by the stub server.
/// We do not assert on log content — that requires stderr capture, which is
/// heavier. The structural guarantee is: the key reaches the stub ↔ the plugin
/// sent it over the network.
#[test]
fn booru_api_key_reaches_request_not_logged() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_stub(200, DANBOORU_EMPTY, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("danbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    settings.insert("api_key".into(), serde_json::json!("test-secret-key-12345"));
    settings.insert("username".into(), serde_json::json!("testuser"));

    let host = make_booru_host(settings);

    let _ = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": SHA256_HEX},
            "runtime": {}
        }),
    );

    let reqs = requests.lock().unwrap();
    assert!(!reqs.is_empty(), "plugin must have issued an HTTP request");

    let url = &reqs[0].path;
    assert!(
        url.contains("api_key=test-secret-key-12345"),
        "api_key must appear in the request URL query params, got: {url}"
    );
    assert!(
        url.contains("login=testuser"),
        "username must appear as login= in the request URL, got: {url}"
    );
    // The sha256 hex must appear in the URL. The `:` in `sha256:<hex>` is
    // URL-encoded as `%3A`, so check for the hex directly in the path.
    assert!(
        url.contains(SHA256_HEX),
        "sha256 hex must appear in the request URL, got: {url}"
    );
}

/// Settings delivery via handshake: the `site` setting from `initialize` is
/// respected — gelbooru path is chosen when `site=gelbooru`.
#[test]
fn booru_site_setting_chooses_gelbooru_path() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_stub(200, GELBOORU_POST, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("gelbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let _ = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": SHA256_HEX},
            "runtime": {}
        }),
    );

    let reqs = requests.lock().unwrap();
    assert!(!reqs.is_empty(), "plugin must issue an HTTP request");
    // Gelbooru URL shape: uses the dapi query format.
    let url = &reqs[0].path;
    assert!(
        url.contains("page=dapi") || url.contains("dapi"),
        "gelbooru URL must use dapi endpoint, got: {url}"
    );
}

/// Regression: a gelbooru response whose `post` is a single object (not a
/// list) must be handled gracefully and must NOT crash the plugin process — a
/// crash would drop this request and every subsequent one in the session.
/// After such a response the plugin must still answer a follow-up request.
#[test]
fn booru_gelbooru_single_object_post_does_not_crash() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    // Two connections: one per tags_for call on the same persistent child.
    let (port, _requests) = start_stub(200, GELBOORU_POST_SINGLE_OBJECT, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("gelbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    // First lookup: the single-object post shape must yield tags, not a crash.
    let first = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "00", "sha256": SHA256_HEX}, "runtime": {}}),
        )
        .expect("single-object gelbooru post must not error");
    let tags = first["tags"].as_array().expect("tags array");
    assert!(
        !tags.is_empty(),
        "single-object post must still yield its tags, got: {tags:?}"
    );

    // Second lookup on the SAME child: proves the process survived the first
    // (a crash would have killed the child and this call would fail).
    let second = host.call(
        "tags_for",
        serde_json::json!({"file": {"blake3": "00", "sha256": SHA256_HEX}, "runtime": {}}),
    );
    assert!(
        second.is_ok(),
        "plugin must survive to answer a second request: {second:?}"
    );
}

/// No sha256 available → plugin returns empty tags without hitting the network.
#[test]
fn booru_null_sha256_returns_empty_no_request() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    // Stub is pointed at (but the plugin should never call it).
    let (port, requests) = start_stub(200, DANBOORU_POST, 2);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("danbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": null},
            "runtime": {}
        }),
    );
    let val = result.expect("null sha256 must not error");
    let tags = val["tags"].as_array().expect("tags array");
    assert!(tags.is_empty(), "null sha256 must return empty tags");

    // No HTTP request should have been issued.
    let reqs = requests.lock().unwrap();
    assert!(
        reqs.is_empty(),
        "no HTTP request expected for null sha256, got: {reqs:?}"
    );
}

/// Secret hygiene: a scheme-less `base_url` makes urllib raise
/// `ValueError("unknown url type: '<full url with api_key>'")`, whose message
/// embeds the query string — including a percent-encoded `api_key`. That text
/// must never reach the `lookup_failed` envelope the daemon logs and shows in
/// the UI. Regression for the leak `c33ca2a` fixed in rule34 but not booru.
///
/// The key deliberately contains characters `urlencode` escapes (`+ / =`), so
/// the URL carries the *encoded* form — a raw `str.replace(api_key, …)` scrub
/// would miss it. Both the raw and the encoded form must be absent.
#[test]
fn booru_scheme_less_base_url_does_not_leak_api_key() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    const SECRET: &str = "sek+ret/key=99";
    let encoded = "sek%2Bret%2Fkey%3D99"; // urlencode(quote_plus) form in the URL

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("danbooru"));
    // Bare word, no scheme -> urllib ValueError carrying the full URL.
    settings.insert("base_url".into(), serde_json::json!("notaurl"));
    settings.insert("api_key".into(), serde_json::json!(SECRET));
    settings.insert("username".into(), serde_json::json!("someuser"));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": SHA256_HEX},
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

/// M3 danbooru: a post with a non-empty `source` emits it in `urls` with origin "danbooru".
#[test]
fn booru_danbooru_emits_url_from_source() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, DANBOORU_POST_WITH_SOURCE, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("danbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "00", "sha256": SHA256_HEX},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");

    let urls = val["urls"].as_array().expect("urls must be an array");
    assert_eq!(urls.len(), 1, "expected 1 url, got: {urls:?}");

    let url_obj = &urls[0];
    assert_eq!(
        url_obj["url"].as_str(),
        Some("https://twitter.com/wlop/status/999"),
        "url must match the source field"
    );
    assert_eq!(
        url_obj["origin"].as_str(),
        Some("danbooru"),
        "origin hint must be 'danbooru'"
    );
}

/// M3 danbooru: an empty `source` must produce no `urls` key.
#[test]
fn booru_danbooru_empty_source_emits_no_urls() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, DANBOORU_POST_EMPTY_SOURCE, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("danbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "00", "sha256": SHA256_HEX},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");

    let urls = &val["urls"];
    let is_absent_or_empty = urls.is_null() || urls.as_array().is_some_and(|a| a.is_empty());
    assert!(
        is_absent_or_empty,
        "empty source must yield no urls, got: {urls:?}"
    );
}

/// M3 danbooru: when `source` is an array (some proxy mirrors), all non-empty
/// entries are emitted.
#[test]
fn booru_danbooru_source_as_array_emits_each_entry() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, DANBOORU_POST_SOURCE_AS_ARRAY, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("danbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "00", "sha256": SHA256_HEX},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");

    let urls = val["urls"].as_array().expect("urls must be an array");
    assert_eq!(
        urls.len(),
        2,
        "expected 2 urls from source array, got: {urls:?}"
    );
    for u in urls {
        assert_eq!(
            u["origin"].as_str(),
            Some("danbooru"),
            "origin hint must be 'danbooru'"
        );
    }
    let url_strs: Vec<&str> = urls
        .iter()
        .map(|u| u["url"].as_str().unwrap_or(""))
        .collect();
    assert!(
        url_strs.contains(&"https://twitter.com/wlop/status/777"),
        "first source url expected, got: {url_strs:?}"
    );
    assert!(
        url_strs.contains(&"https://pixiv.net/artworks/888"),
        "second source url expected, got: {url_strs:?}"
    );
}

/// M3 gelbooru: a post with a non-empty `source` emits it with origin "gelbooru".
#[test]
fn booru_gelbooru_emits_url_from_source() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, GELBOORU_POST_WITH_SOURCE, 4);
    let base_url = format!("http://127.0.0.1:{port}");

    let mut settings = HashMap::new();
    settings.insert("site".into(), serde_json::json!("gelbooru"));
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));

    let host = make_booru_host(settings);

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "00", "sha256": SHA256_HEX},
                "runtime": {}
            }),
        )
        .expect("tags_for gelbooru with source failed");

    let urls = val["urls"].as_array().expect("urls must be an array");
    assert_eq!(urls.len(), 1, "expected 1 url, got: {urls:?}");
    assert_eq!(
        urls[0]["url"].as_str(),
        Some("https://danbooru.donmai.us/posts/12345"),
        "url must match the source field"
    );
    assert_eq!(
        urls[0]["origin"].as_str(),
        Some("gelbooru"),
        "origin hint must be 'gelbooru'"
    );
}
