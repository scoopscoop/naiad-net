//! Hermetic integration tests for the `plugins/e621/` Python tagger.
//!
//! Each test spins up a minimal in-process HTTP stub server (TCP listener in a
//! background thread) that serves canned e621 `posts.json` responses. The
//! plugin's `base_url` setting is pointed at the stub, so no real network
//! traffic leaves the test machine and CI stays deterministic.
//!
//! Gate: all tests skip cleanly when `python3` is not available, matching the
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
    naiad_plugin_host::runtime::python_available()
}

/// Path to the e621 plugin directory (workspace root / plugins / e621).
fn e621_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .join("plugins/e621")
}

fn load_e621_manifest() -> Manifest {
    let toml_path = e621_dir().join("plugin.toml");
    let text =
        std::fs::read_to_string(&toml_path).unwrap_or_else(|e| panic!("read {toml_path:?}: {e}"));
    Manifest::parse(&text)
        .expect("e621 manifest is valid")
        .with_dir(e621_dir())
}

fn make_e621_host(settings: HashMap<String, serde_json::Value>) -> PluginHost {
    let manifest = load_e621_manifest();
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

/// Recorded HTTP request (method, path+query, User-Agent header).
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub user_agent: String,
}

/// A stub server that cycles through a list of `(status, body)` responses in
/// order. The `n`-th connection gets the `n`-th response (wrapping around).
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
        // Drain remaining request headers (stop at blank line), capturing UA.
        let mut user_agent = String::new();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    if let Some(rest) = line
                        .to_ascii_lowercase()
                        .strip_prefix("user-agent:")
                        .map(|_| line["user-agent:".len()..].trim().to_owned())
                    {
                        user_agent = rest;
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
                user_agent,
            });
        }

        let (status_code, body) = &self.responses[response_idx % self.responses.len()];
        let status_text = match status_code {
            200 => "200 OK",
            401 => "401 Unauthorized",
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

fn start_stub(
    status: u16,
    body: impl Into<String>,
    max_requests: usize,
) -> (u16, Arc<Mutex<Vec<RecordedRequest>>>) {
    start_multi_stub(vec![(status, body.into())], max_requests)
}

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

/// Successful e621 posts.json response: an object with a `posts` array whose
/// single post has categorised tags, an `e` rating, and a score.
const E621_POST: &str = r#"{
  "posts": [{
    "id": 12345,
    "file": {"md5": "deadbeef00112233445566778899aabb", "ext": "png"},
    "tags": {
      "general": ["solo", "looking_at_viewer"],
      "artist": ["some_artist"],
      "copyright": ["nintendo"],
      "character": ["pikachu"],
      "species": ["pokemon"],
      "meta": ["digital_media_artwork"],
      "lore": ["set_after_events"],
      "invalid": ["should_be_dropped"]
    },
    "rating": "e",
    "score": {"total": 200, "up": 210, "down": -10}
  }]
}"#;

/// e621 post with a `sources` array that includes empty strings (e621 pads with them)
/// and duplicate entries — the plugin must filter empties and dedup.
const E621_POST_WITH_SOURCES: &str = r#"{
  "posts": [{
    "id": 12346,
    "file": {"md5": "deadbeef00112233445566778899aabb", "ext": "png"},
    "tags": {"general": ["solo"], "artist": ["some_artist"]},
    "rating": "s",
    "score": {"total": 50},
    "sources": [
      "",
      "https://e621.net/posts/12346",
      "https://twitter.com/some_artist/status/999",
      "https://twitter.com/some_artist/status/999",
      ""
    ]
  }]
}"#;

/// e621 post with an empty `sources` array — must emit no urls.
const E621_POST_EMPTY_SOURCES: &str = r#"{
  "posts": [{
    "id": 12347,
    "file": {"md5": "deadbeef00112233445566778899aabb", "ext": "png"},
    "tags": {"general": ["solo"]},
    "rating": "s",
    "score": {"total": 10},
    "sources": []
  }]
}"#;

/// e621 post with all-empty-string sources — must emit no urls.
const E621_POST_ALL_EMPTY_SOURCES: &str = r#"{
  "posts": [{
    "id": 12348,
    "file": {"md5": "deadbeef00112233445566778899aabb", "ext": "png"},
    "tags": {"general": ["solo"]},
    "rating": "s",
    "score": {"total": 10},
    "sources": ["", "", ""]
  }]
}"#;

/// No matching post: an object with an empty `posts` array.
const E621_EMPTY: &str = r#"{"posts": []}"#;

/// Auth failure body (e621 pairs this with HTTP 401).
const E621_AUTH_FAIL: &str = r#"{"success": false, "reason": "Access denied"}"#;

const TEST_MD5: &str = "deadbeef00112233445566778899aabb";
const TEST_API_KEY: &str = "test-api-key-99999";
const TEST_USERNAME: &str = "testuser";

fn base_settings(base_url: &str) -> HashMap<String, serde_json::Value> {
    let mut settings = HashMap::new();
    settings.insert("base_url".into(), serde_json::json!(base_url));
    settings.insert("username".into(), serde_json::json!(TEST_USERNAME));
    settings.insert("api_key".into(), serde_json::json!(TEST_API_KEY));
    settings.insert("rate_limit_per_min".into(), serde_json::json!(600));
    settings.insert("timeout_s".into(), serde_json::json!(10));
    settings.insert("retry_sleep_s".into(), serde_json::json!(0));
    settings
}

fn tag_strings(val: &serde_json::Value) -> Vec<String> {
    val["tags"]
        .as_array()
        .expect("tags array")
        .iter()
        .map(|t| {
            if let Some(s) = t.as_str() {
                s.to_owned()
            } else {
                t["tag"].as_str().unwrap_or("").to_owned()
            }
        })
        .collect()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

/// Happy path: categorised tags map to naiad namespaces, rating expands,
/// invalid tags are dropped, and every tag carries origin = "e621".
#[test]
fn e621_happy_path_namespace_mapping() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, E621_POST, 4);
    let host = make_e621_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let result = host.call(
        "tags_for",
        serde_json::json!({"file": {"blake3": "aa", "md5": TEST_MD5}, "runtime": {}}),
    );
    let val = result.expect("tags_for failed");
    let tags = val["tags"].as_array().expect("tags array");
    let strs = tag_strings(&val);

    for expected in [
        "solo",                       // general -> bare
        "looking_at_viewer",          // general -> bare
        "artist:some_artist",         // artist
        "series:nintendo",            // copyright -> series
        "character:pikachu",          // character
        "species:pokemon",            // species
        "meta:digital_media_artwork", // meta
        "lore:set_after_events",      // lore
        "rating:explicit",            // e -> explicit
    ] {
        assert!(
            strs.contains(&expected.to_owned()),
            "expected tag {expected:?} missing, got: {strs:?}"
        );
    }
    assert!(
        !strs.iter().any(|t| t.contains("should_be_dropped")),
        "invalid-category tags must be dropped, got: {strs:?}"
    );

    for t in tags {
        if t.is_object() {
            assert_eq!(t["origin"].as_str(), Some("e621"), "origin must be e621");
        }
    }
}

/// No-results: an empty `posts` array yields empty tags, not an error.
#[test]
fn e621_no_results_returns_empty_not_error() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, E621_EMPTY, 4);
    let host = make_e621_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "aa", "md5": TEST_MD5}, "runtime": {}}),
        )
        .expect("no-results must not be an error");
    assert!(
        val["tags"].as_array().expect("tags array").is_empty(),
        "no-results must return empty tags, got: {val:?}"
    );
}

/// A FileRef without an md5 returns empty tags and issues no HTTP request.
#[test]
fn e621_null_md5_returns_empty_no_request() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_stub(200, E621_POST, 4);
    let host = make_e621_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "aa"}, "runtime": {}}),
        )
        .expect("null md5 must not be an error");
    assert!(
        val["tags"].as_array().expect("tags array").is_empty(),
        "missing md5 must return empty tags, got: {val:?}"
    );
    assert!(
        requests.lock().unwrap().is_empty(),
        "no HTTP request expected for null md5"
    );
}

/// HTTP 503 (e621's rate-limit signal) → back off and retry once, then succeed.
#[test]
fn e621_http_503_backoff_and_retry() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    // First connection: 503. Second: 200 with a post.
    let (port, _requests) = start_multi_stub(vec![(503, "".into()), (200, E621_POST.into())], 4);
    let host = make_e621_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "aa", "md5": TEST_MD5}, "runtime": {}}),
        )
        .expect("503-then-200 must succeed after retry");
    let strs = tag_strings(&val);
    assert!(
        strs.contains(&"rating:explicit".to_owned()),
        "should return tags after retry, got: {strs:?}"
    );
}

/// HTTP 401 → clean auth error that never echoes the api_key.
#[test]
fn e621_auth_failure_returns_clean_error() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(401, E621_AUTH_FAIL, 4);
    let host = make_e621_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let result = host.call(
        "tags_for",
        serde_json::json!({"file": {"blake3": "aa", "md5": TEST_MD5}, "runtime": {}}),
    );
    assert!(result.is_err(), "HTTP 401 must produce an error");
    let msg = format!("{:?}", result.unwrap_err());
    assert!(
        msg.contains("auth") || msg.contains("401") || msg.contains("username"),
        "error should point at auth/credentials, got: {msg}"
    );
    assert!(
        !msg.contains(TEST_API_KEY),
        "api_key value must not appear in error message, got: {msg}"
    );
}

/// The request URL carries the md5 tag and login credentials, and the
/// User-Agent identifies the app + username (e621 blocks generic UAs).
#[test]
fn e621_request_shape_md5_login_and_user_agent() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_stub(200, E621_POST, 4);
    let host = make_e621_host(base_settings(&format!("http://127.0.0.1:{port}")));

    host.call(
        "tags_for",
        serde_json::json!({"file": {"blake3": "aa", "md5": TEST_MD5}, "runtime": {}}),
    )
    .expect("tags_for failed");

    let reqs = requests.lock().unwrap();
    let r = reqs.first().expect("plugin must issue an HTTP request");
    assert!(
        r.path.contains("posts.json"),
        "must hit posts.json, got: {}",
        r.path
    );
    assert!(
        r.path.contains(&format!("md5%3A{TEST_MD5}"))
            || r.path.contains(&format!("md5:{TEST_MD5}")),
        "md5 tag must be in the query, got: {}",
        r.path
    );
    assert!(
        r.path.contains(&format!("login={TEST_USERNAME}")),
        "login must be in the query, got: {}",
        r.path
    );
    assert!(
        r.user_agent.contains(TEST_USERNAME) && !r.user_agent.is_empty(),
        "User-Agent must identify the username, got: {:?}",
        r.user_agent
    );
    assert!(
        !r.user_agent.contains(TEST_API_KEY),
        "api_key must never appear in the User-Agent, got: {:?}",
        r.user_agent
    );
}

/// Secret hygiene: a scheme-less `base_url` makes urllib raise a ValueError
/// carrying the full URL — including the api_key in its urlencoded form. Neither
/// the raw nor the percent-encoded key may reach the surfaced error.
#[test]
fn e621_scheme_less_base_url_does_not_leak_api_key() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    const SECRET: &str = "sek+ret/key=99";
    let encoded = "sek%2Bret%2Fkey%3D99";

    let mut settings = base_settings("notaurl");
    settings.insert("api_key".into(), serde_json::json!(SECRET));

    let host = make_e621_host(settings);
    let result = host.call(
        "tags_for",
        serde_json::json!({"file": {"blake3": "aa", "md5": TEST_MD5}, "runtime": {}}),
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

/// M3: a `sources` array with empty strings and duplicates yields only the
/// deduplicated non-empty entries.
#[test]
fn e621_sources_array_filtered_and_deduped() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, E621_POST_WITH_SOURCES, 4);
    let host = make_e621_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "aa", "md5": TEST_MD5}, "runtime": {}}),
        )
        .expect("tags_for failed");

    let urls = val["urls"].as_array().expect("urls must be an array");
    // 2 distinct non-empty entries after dedup (empty strings and duplicates removed).
    assert_eq!(urls.len(), 2, "expected 2 deduped urls, got: {urls:?}");

    let url_strs: Vec<&str> = urls
        .iter()
        .map(|u| {
            // e621 emits bare strings (single-origin plugin).
            u.as_str().unwrap_or("")
        })
        .collect();
    assert!(
        url_strs.contains(&"https://e621.net/posts/12346"),
        "first source url expected, got: {url_strs:?}"
    );
    assert!(
        url_strs.contains(&"https://twitter.com/some_artist/status/999"),
        "second source url expected, got: {url_strs:?}"
    );
}

/// M3: an empty `sources` array must produce no `urls` key.
#[test]
fn e621_empty_sources_array_emits_no_urls() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, E621_POST_EMPTY_SOURCES, 4);
    let host = make_e621_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "bb", "md5": TEST_MD5}, "runtime": {}}),
        )
        .expect("tags_for failed");

    let urls = &val["urls"];
    let is_absent_or_empty = urls.is_null() || urls.as_array().is_some_and(|a| a.is_empty());
    assert!(
        is_absent_or_empty,
        "empty sources array must yield no urls, got: {urls:?}"
    );
}

/// M3: a `sources` array containing only empty strings must produce no `urls`.
#[test]
fn e621_all_empty_strings_in_sources_emits_no_urls() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, E621_POST_ALL_EMPTY_SOURCES, 4);
    let host = make_e621_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "cc", "md5": TEST_MD5}, "runtime": {}}),
        )
        .expect("tags_for failed");

    let urls = &val["urls"];
    let is_absent_or_empty = urls.is_null() || urls.as_array().is_some_and(|a| a.is_empty());
    assert!(
        is_absent_or_empty,
        "all-empty sources must yield no urls, got: {urls:?}"
    );
}
