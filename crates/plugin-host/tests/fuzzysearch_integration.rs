//! Hermetic integration tests for the `plugins/fuzzysearch/` Python tagger.
//!
//! Each test spins up a minimal in-process HTTP stub server (TCP listener in a
//! background thread) that serves canned FuzzySearch API responses. The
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

/// Path to the fuzzysearch plugin directory (workspace root / plugins / fuzzysearch).
fn fuzzysearch_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .join("plugins/fuzzysearch")
}

fn load_fuzzysearch_manifest() -> Manifest {
    let toml_path = fuzzysearch_dir().join("plugin.toml");
    let text =
        std::fs::read_to_string(&toml_path).unwrap_or_else(|e| panic!("read {toml_path:?}: {e}"));
    Manifest::parse(&text)
        .expect("fuzzysearch manifest is valid")
        .with_dir(fuzzysearch_dir())
}

fn make_fuzzysearch_host(settings: HashMap<String, serde_json::Value>) -> PluginHost {
    let manifest = load_fuzzysearch_manifest();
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

/// Recorded HTTP request (method, path+query, User-Agent header, x-api-key header).
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub user_agent: String,
    pub x_api_key: String,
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
        // Drain remaining request headers (stop at blank line), capturing UA and api key.
        let mut user_agent = String::new();
        let mut x_api_key = String::new();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if lower.starts_with("user-agent:") {
                        user_agent = line["user-agent:".len()..].trim().to_owned();
                    } else if lower.starts_with("x-api-key:") {
                        x_api_key = line["x-api-key:".len()..].trim().to_owned();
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
                x_api_key,
            });
        }

        let (status_code, body) = &self.responses[response_idx % self.responses.len()];
        let status_text = match status_code {
            200 => "200 OK",
            400 => "400 Bad Request",
            401 => "401 Unauthorized",
            429 => "429 Too Many Requests",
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

const FS_MATCH: &str = r#"[{
  "id": 12345678, "artist": "ArtistName", "deleted": false,
  "filename": "1466103868.artistname_original.jpg",
  "posted_at": "2016-06-16T18:24:28Z", "rating": "adult",
  "tags": ["wolf", "male", "digital"]
}]"#;

const FS_EMPTY: &str = "[]";

const FS_AMBIG: &str = r#"[
  {"id": 111, "deleted": false, "filename": "other_a.jpg", "tags": ["x"]},
  {"id": 222, "deleted": false, "filename": "other_b.jpg", "tags": ["y"]}
]"#;

const TEST_API_KEY: &str = "test-fuzzysearch-key-99999";

fn base_settings(base_url: &str) -> HashMap<String, serde_json::Value> {
    let mut settings = HashMap::new();
    settings.insert("base_url".into(), serde_json::json!(base_url));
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

/// Happy path: all tag namespaces map correctly; request carries the right
/// search parameter and the x-api-key header equals the configured key.
#[test]
fn happy_path_full_tag_mapping() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_stub(200, FS_MATCH, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "aa", "filenames": ["1466103868.artistname_original.jpg"]},
            "runtime": {}
        }),
    );
    let val = result.expect("tags_for failed");
    let tags = val["tags"].as_array().expect("tags array");
    let strs = tag_strings(&val);

    for expected in [
        "wolf",
        "male",
        "digital",
        "artist:artistname",
        "rating:adult",
        "furaffinity id:12345678",
        "posted:2016-06-16",
    ] {
        assert!(
            strs.contains(&expected.to_owned()),
            "expected tag {expected:?} missing, got: {strs:?}"
        );
    }

    for t in tags {
        if t.is_object() {
            assert_eq!(
                t["origin"].as_str(),
                Some("fuzzysearch"),
                "origin must be fuzzysearch"
            );
        }
    }

    let reqs = requests.lock().unwrap();
    let r = reqs.first().expect("plugin must issue an HTTP request");
    assert!(
        r.path.contains("search=1466103868.artistname_original.jpg"),
        "recorded path must contain urlencoded search param, got: {}",
        r.path
    );
    assert_eq!(
        r.x_api_key, TEST_API_KEY,
        "x-api-key header must equal the configured api_key"
    );
}

/// Non-FA filename: empty tags AND zero HTTP requests (politeness invariant).
#[test]
fn non_fa_filename_makes_no_http_call() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_stub(200, FS_MATCH, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["vacation_photo_2016.jpg"]},
                "runtime": {}
            }),
        )
        .expect("non-FA filename must not be an error");

    assert!(
        val["tags"].as_array().expect("tags array").is_empty(),
        "non-FA filename must return empty tags, got: {val:?}"
    );
    assert!(
        requests.lock().unwrap().is_empty(),
        "no HTTP request expected for non-FA filename"
    );
}

/// Downloader prefix before the FA pattern: canonical reconstructed correctly.
#[test]
fn downloader_prefix_reconstructs_canonical() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_stub(200, FS_MATCH, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {
                    "blake3": "aa",
                    "filenames": ["gallery_12_1466103868.artistname_original.jpg"]
                },
                "runtime": {}
            }),
        )
        .expect("tags_for with prefix failed");

    let strs = tag_strings(&val);
    assert!(
        strs.contains(&"wolf".to_owned()),
        "should return tags, got: {strs:?}"
    );

    let reqs = requests.lock().unwrap();
    let r = reqs.first().expect("must issue HTTP request");
    // The search= param must be the canonical form without the gallery prefix.
    assert!(
        r.path.contains("1466103868.artistname_original.jpg"),
        "search param must be canonical (no gallery_ prefix), got: {}",
        r.path
    );
}

/// Ambiguous multi-match (two different submission ids): empty tags, no error.
#[test]
fn ambiguous_multi_match_returns_empty() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, FS_AMBIG, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["1466103868.artistname_original.jpg"]},
                "runtime": {}
            }),
        )
        .expect("ambiguous multi-match must not be an error");

    assert!(
        val["tags"].as_array().expect("tags array").is_empty(),
        "ambiguous multi-match must return empty tags, got: {val:?}"
    );
}

/// Deleted entry still yields tags (tags remain valid for a local archive).
#[test]
fn deleted_entry_still_tags() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    const FS_DELETED: &str = r#"[{
      "id": 12345678, "artist": "ArtistName", "deleted": true,
      "filename": "1466103868.artistname_original.jpg",
      "posted_at": "2016-06-16T18:24:28Z", "rating": "adult",
      "tags": ["wolf", "male", "digital"]
    }]"#;

    let (port, _requests) = start_stub(200, FS_DELETED, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["1466103868.artistname_original.jpg"]},
                "runtime": {}
            }),
        )
        .expect("deleted entry must not be an error");

    let strs = tag_strings(&val);
    assert!(
        strs.contains(&"wolf".to_owned()),
        "deleted entry must still produce tags, got: {strs:?}"
    );
    assert!(
        strs.contains(&"rating:adult".to_owned()),
        "deleted entry must still produce rating tag, got: {strs:?}"
    );
}

/// Empty array response: empty tags, not an error.
#[test]
fn no_results_empty_array() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, FS_EMPTY, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["1466103868.artistname_original.jpg"]},
                "runtime": {}
            }),
        )
        .expect("empty array must not be an error");

    assert!(
        val["tags"].as_array().expect("tags array").is_empty(),
        "empty array must return empty tags, got: {val:?}"
    );
}

/// HTTP 429 → back off and retry once; on second attempt succeed. Exactly 2 requests recorded.
#[test]
fn http_429_retries_once_then_succeeds() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_multi_stub(vec![(429, "".into()), (200, FS_MATCH.into())], 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["1466103868.artistname_original.jpg"]},
                "runtime": {}
            }),
        )
        .expect("429-then-200 must succeed after retry");

    let strs = tag_strings(&val);
    assert!(
        strs.contains(&"wolf".to_owned()),
        "should return tags after retry, got: {strs:?}"
    );

    let reqs = requests.lock().unwrap();
    assert_eq!(
        reqs.len(),
        2,
        "exactly 2 HTTP requests expected (429 + retry), got: {}",
        reqs.len()
    );
}

/// HTTP 401 → auth_failed error; message mentions api_key but does not echo the key value.
#[test]
fn http_401_maps_to_auth_failed() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(401, r#"{"error": "unauthorized"}"#, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "aa", "filenames": ["1466103868.artistname_original.jpg"]},
            "runtime": {}
        }),
    );

    assert!(result.is_err(), "HTTP 401 must produce an error");
    let msg = format!("{:?}", result.unwrap_err());
    assert!(
        msg.contains("api_key"),
        "error must mention api_key setting, got: {msg}"
    );
    assert!(
        !msg.contains(TEST_API_KEY),
        "api_key value must not appear in error message, got: {msg}"
    );
}

/// FileRef with no `filenames` field: empty tags, zero HTTP requests.
#[test]
fn missing_filenames_field_empty() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, requests) = start_stub(200, FS_MATCH, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "aa"}, "runtime": {}}),
        )
        .expect("missing filenames must not be an error");

    assert!(
        val["tags"].as_array().expect("tags array").is_empty(),
        "missing filenames must return empty tags, got: {val:?}"
    );
    assert!(
        requests.lock().unwrap().is_empty(),
        "no HTTP request expected when filenames field absent"
    );
}

/// Null artist in API response: fall back to artist parsed from the filename.
#[test]
fn null_artist_falls_back_to_filename_artist() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    const FS_NO_ARTIST: &str = r#"[{
      "id": 12345678, "artist": null, "deleted": false,
      "filename": "1466103868.artistname_original.jpg",
      "posted_at": "2016-06-16T18:24:28Z", "rating": "adult",
      "tags": ["wolf", "male", "digital"]
    }]"#;

    let (port, _requests) = start_stub(200, FS_NO_ARTIST, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["1466103868.artistname_original.jpg"]},
                "runtime": {}
            }),
        )
        .expect("null artist must not be an error");

    let strs = tag_strings(&val);
    assert!(
        strs.contains(&"artist:artistname".to_owned()),
        "null artist must fall back to filename-parsed artist, got: {strs:?}"
    );
}

/// Non-JSON body (e.g. HTML error page with HTTP 200) maps to parse_failed,
/// not lookup_failed. The api_key must not appear in the error message.
#[test]
fn non_json_body_maps_to_parse_failed() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, "<html>oops</html>", 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "aa", "filenames": ["1466103868.artistname_original.jpg"]},
            "runtime": {}
        }),
    );

    assert!(result.is_err(), "non-JSON body must produce an error");
    let msg = format!("{:?}", result.unwrap_err());
    assert!(
        msg.to_ascii_lowercase().contains("parse"),
        "error must mention 'parse' (got parse_failed code), got: {msg}"
    );
    assert!(
        !msg.contains(TEST_API_KEY),
        "api_key value must not appear in error message, got: {msg}"
    );
}

// ── M3: URL extraction tests ──────────────────────────────────────────────────

/// M3: a resolved single submission id yields the derived FA view URL.
#[test]
fn fuzzysearch_emits_fa_view_url_from_submission_id() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, FS_MATCH, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["1466103868.artistname_original.jpg"]},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");

    let urls = val["urls"].as_array().expect("urls must be an array");
    assert_eq!(urls.len(), 1, "expected 1 url, got: {urls:?}");

    let url_str = urls[0].as_str().expect("url must be a bare string");
    // FS_MATCH has id = 12345678.
    assert_eq!(
        url_str, "https://www.furaffinity.net/view/12345678/",
        "fa view url must be derived from the submission id"
    );
}

/// M3: ambiguous multi-match (two distinct ids) must yield no urls.
#[test]
fn fuzzysearch_ambiguous_match_emits_no_urls() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, FS_AMBIG, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    // FS_AMBIG has two different ids — pick_entries returns None, so we get empty tags and no urls.
    // We need a filename that matches both ambiguous entries' filenames or none — since
    // FS_AMBIG filenames ("other_a.jpg", "other_b.jpg") won't match an FA CDN pattern,
    // pick_entries won't be reached. Use an FA-patterned filename that doesn't match exactly,
    // so pick_entries falls through to the ambiguous-ids check.
    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "bb", "filenames": ["1466103868.someartist_pic.jpg"]},
                "runtime": {}
            }),
        )
        .expect("tags_for should not error on ambiguous match");

    // No urls key expected (ambiguous → pool is None → empty result).
    let urls = &val["urls"];
    let is_absent_or_empty = urls.is_null() || urls.as_array().is_some_and(|a| a.is_empty());
    assert!(
        is_absent_or_empty,
        "ambiguous match must yield no urls, got: {urls:?}"
    );
}

/// M3: empty API response (no match) must yield no urls.
#[test]
fn fuzzysearch_empty_response_emits_no_urls() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let (port, _requests) = start_stub(200, FS_EMPTY, 4);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "cc", "filenames": ["1466103868.someartist_pic.jpg"]},
                "runtime": {}
            }),
        )
        .expect("tags_for must not error for empty response");

    let urls = &val["urls"];
    let is_absent_or_empty = urls.is_null() || urls.as_array().is_some_and(|a| a.is_empty());
    assert!(
        is_absent_or_empty,
        "empty response must yield no urls, got: {urls:?}"
    );
}

/// M3: a non-FA filename returns immediately without a network request
/// and also emits no urls.
#[test]
fn fuzzysearch_non_fa_filename_emits_no_urls() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    // Stub won't be reached since the plugin short-circuits on non-FA filenames.
    let (port, _requests) = start_stub(200, FS_MATCH, 2);
    let host = make_fuzzysearch_host(base_settings(&format!("http://127.0.0.1:{port}")));

    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "dd", "filenames": ["vacation_photo.jpg"]},
                "runtime": {}
            }),
        )
        .expect("tags_for must not error for non-FA filename");

    let urls = &val["urls"];
    let is_absent_or_empty = urls.is_null() || urls.as_array().is_some_and(|a| a.is_empty());
    assert!(
        is_absent_or_empty,
        "non-FA filename must yield no urls, got: {urls:?}"
    );
}
