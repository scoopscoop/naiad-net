//! Ops-level tests for the #292 push job: the work list, idempotence, the
//! tick filter, and fail-fast. The SSE handler's own tests live in `push.rs`.

use std::sync::Mutex;

use naiad_core::{FileRecord, Hash, Tag, hash_bytes};
use naiad_daemon::{CapsCache, PushObserver, PushScope, push_to_repo};
use naiad_db::Db;
use naiad_server::RepoStore;

/// Records every observer callback so a test can assert the phase order.
#[derive(Default)]
struct Rec {
    connecting: Mutex<Vec<(u64, u64, u64, u64)>>,
    progress: Mutex<Vec<(u64, u64, u64, u64)>>,
}
impl PushObserver for Rec {
    fn connecting(&self, files: u64, services: u64, rows_total: u64, skipped: u64) {
        self.connecting
            .lock()
            .unwrap()
            .push((files, services, rows_total, skipped));
    }
    fn progress(&self, done: u64, total: u64, pushed: u64, failed: u64) {
        self.progress
            .lock()
            .unwrap()
            .push((done, total, pushed, failed));
    }
}

/// A library with one file carrying `n` tags on "my tags" and one tag on a
/// plugin service, plus a subscribed repo. Returns
/// `(db, hash, my_tags_id, plugin_svc_id)`.
///
/// Generalises the fixture over the tag count so the breaker test (which
/// needs more rows than both the breaker limit and the error sample) and the
/// ordinary tests (which need a small, known-shape library) share one body.
fn fixture_with_tags(repo_url: &str, n: usize) -> (Mutex<Db>, Hash, i64, i64) {
    let bytes: &[u8] = b"push-ops-file";
    let hash = hash_bytes(bytes);
    let db = Db::open_in_memory().unwrap();
    db.insert_file(
        &FileRecord::new(hash, "/lib/a.txt".into(), bytes.len() as u64, None),
        1,
    )
    .unwrap();
    let my_tags = db.local_service_id().unwrap();
    let plugin = db
        .add_local_service("Plugin: wd14", Some("wd14-tagger"))
        .unwrap();
    db.add_shared_service("ptr", repo_url, None).unwrap();

    let file_id = db.file_id_by_hash(&hash).unwrap().unwrap();
    for i in 0..n {
        let id = db
            .intern_tag(&Tag::parse(&format!("meta:t{i}")).unwrap())
            .unwrap();
        db.add_mapping(file_id, id, my_tags).unwrap();
    }
    let gen_id = db
        .intern_tag(&Tag::parse("meta:autotagged").unwrap())
        .unwrap();
    db.add_mapping(file_id, gen_id, plugin).unwrap();

    (Mutex::new(db), hash, my_tags, plugin)
}

/// A library with one file carrying two tags on "my tags" and one on a
/// plugin service, plus a subscribed repo. Returns
/// `(db, hash, my_tags_id, plugin_svc_id)`.
fn fixture(repo_url: &str) -> (Mutex<Db>, Hash, i64, i64) {
    fixture_with_tags(repo_url, 2)
}

#[test]
fn push_ops_sends_every_row_and_records_the_ledger() {
    let repo = naiad_test_support::spawn_test_repo(RepoStore::open_in_memory().unwrap());
    let url = format!("http://{}", repo.addr);
    let (db, hash, my_tags, plugin) = fixture(&url);
    let keys = tempfile::tempdir().unwrap();
    let cache = CapsCache::new();
    let rec = Rec::default();

    let out = push_to_repo(
        &db,
        &cache,
        &keys.path().join("naiad.key"),
        "ptr",
        PushScope::Files(&[hash]),
        &[my_tags, plugin],
        &rec,
    )
    .map_err(|e| anyhow::anyhow!("{e:?}"))
    .unwrap();

    assert_eq!(out.pushed, 3, "three (file, tag) pairs");
    assert_eq!(out.failed, 0);
    assert_eq!(out.skipped, 0);
    assert!(!out.aborted);
    let c = rec.connecting.lock().unwrap();
    assert_eq!(c.len(), 1, "connecting fires exactly once");
    assert_eq!(c[0], (1, 2, 3, 0), "(files, services, rows_total, skipped)");
    drop(c);

    // `Db` exposes no row count for `pushed_mappings` and `raw_conn_for_test`
    // is `pub(crate)`, so assert the ledger through the public surface: every
    // row that was just sent must now come back marked `pushed`.
    let guard = db.lock().unwrap();
    let repo_id = guard.shared_service_by_name("ptr").unwrap().unwrap().id;
    let file_id = guard.file_id_by_hash(&hash).unwrap().unwrap();
    let rows = guard.push_rows_for_files(repo_id, &[file_id]).unwrap();
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter().all(|r| r.pushed),
        "every submitted row is now in the ledger"
    );
}

#[test]
fn push_ops_second_run_sends_nothing() {
    let repo = naiad_test_support::spawn_test_repo(RepoStore::open_in_memory().unwrap());
    let url = format!("http://{}", repo.addr);
    let (db, hash, my_tags, plugin) = fixture(&url);
    let keys = tempfile::tempdir().unwrap();
    let key = keys.path().join("naiad.key");
    let cache = CapsCache::new();
    let svcs = [my_tags, plugin];

    let rec = Rec::default();
    push_to_repo(
        &db,
        &cache,
        &key,
        "ptr",
        PushScope::Files(&[hash]),
        &svcs,
        &rec,
    )
    .map_err(|e| anyhow::anyhow!("{e:?}"))
    .unwrap();

    let rec2 = Rec::default();
    let out = push_to_repo(
        &db,
        &cache,
        &key,
        "ptr",
        PushScope::Files(&[hash]),
        &svcs,
        &rec2,
    )
    .map_err(|e| anyhow::anyhow!("{e:?}"))
    .unwrap();

    // G3: the ledger, not the network, is what makes this true.
    assert_eq!(out.pushed, 0);
    assert_eq!(out.skipped, 3);
    assert_eq!(rec2.connecting.lock().unwrap()[0].2, 0, "rows_total is 0");
}

#[test]
fn push_ops_unticked_services_are_not_pushed() {
    let repo = naiad_test_support::spawn_test_repo(RepoStore::open_in_memory().unwrap());
    let url = format!("http://{}", repo.addr);
    let (db, hash, my_tags, _plugin) = fixture(&url);
    let keys = tempfile::tempdir().unwrap();
    let cache = CapsCache::new();
    let rec = Rec::default();

    let out = push_to_repo(
        &db,
        &cache,
        &keys.path().join("naiad.key"),
        "ptr",
        PushScope::Files(&[hash]),
        &[my_tags],
        &rec,
    )
    .map_err(|e| anyhow::anyhow!("{e:?}"))
    .unwrap();

    assert_eq!(out.pushed, 2, "only the two manual tags leave the machine");
    assert_eq!(rec.connecting.lock().unwrap()[0].1, 1, "one service");
}

#[test]
fn push_ops_unreachable_repo_fails_before_connecting() {
    // Bind and immediately drop, so the port is (almost certainly) dead.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", dead.local_addr().unwrap());
    drop(dead);

    let (db, hash, my_tags, plugin) = fixture(&url);
    let keys = tempfile::tempdir().unwrap();
    let cache = CapsCache::new();
    let rec = Rec::default();

    let err = push_to_repo(
        &db,
        &cache,
        &keys.path().join("naiad.key"),
        "ptr",
        PushScope::Files(&[hash]),
        &[my_tags, plugin],
        &rec,
    )
    .expect_err("a dead repo must fail the whole job");
    assert!(
        matches!(err, naiad_daemon::SubmitError::Upstream(_)),
        "an unreachable repo is Upstream, not BadRequest: {err:?}"
    );
    assert!(
        rec.connecting.lock().unwrap().is_empty(),
        "nothing may fail-fast after connecting has fired"
    );
}

#[test]
fn push_ops_rejects_an_empty_service_set() {
    let repo = naiad_test_support::spawn_test_repo(RepoStore::open_in_memory().unwrap());
    let url = format!("http://{}", repo.addr);
    let (db, hash, _my_tags, _plugin) = fixture(&url);
    let keys = tempfile::tempdir().unwrap();
    let cache = CapsCache::new();
    let rec = Rec::default();

    let err = push_to_repo(
        &db,
        &cache,
        &keys.path().join("naiad.key"),
        "ptr",
        PushScope::Files(&[hash]),
        &[],
        &rec,
    )
    .expect_err("no ticked services is a bad request");
    assert!(matches!(err, naiad_daemon::SubmitError::BadRequest(_)));
}

/// Spawn a read-only repo (#202): caps succeed, every submit is refused.
/// Mirrors `naiad_test_support::spawn_test_repo_with_k`'s thread shape, but
/// goes through `app_domains_budget` so `read_only` can be set.
fn spawn_readonly_repo() -> (String, std::thread::JoinHandle<()>) {
    use std::sync::{Arc, Mutex};
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build readonly repo runtime");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind readonly repo");
            tx.send(listener.local_addr().expect("local_addr")).unwrap();
            let store = Arc::new(Mutex::new(RepoStore::open_in_memory().unwrap()));
            let app = naiad_server::app_domains_budget(
                store,
                None,
                1000,
                None,
                None,
                naiad_server::DomainConfig::native_only(naiad_server::HashDomain::Blake3),
                1 << 20,
                true, // read_only: every write handler answers 403
            );
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .expect("serve readonly repo");
        });
    });
    let addr: std::net::SocketAddr = rx.recv().expect("readonly repo failed to bind");
    (format!("http://{addr}"), handle)
}

#[test]
fn push_ops_breaker_abandons_a_repo_that_refuses_everything() {
    let (url, _h) = spawn_readonly_repo();
    // More rows than both the breaker limit and the error sample, so the
    // truncation counter is exercised too.
    let (db, hash, my_tags, _plugin) = fixture_with_tags(&url, 30);
    let keys = tempfile::tempdir().unwrap();
    let cache = CapsCache::new();
    let rec = Rec::default();

    let out = push_to_repo(
        &db,
        &cache,
        &keys.path().join("naiad.key"),
        "ptr",
        PushScope::Files(&[hash]),
        &[my_tags],
        &rec,
    )
    .map_err(|e| anyhow::anyhow!("{e:?}"))
    .unwrap();

    assert!(
        out.aborted,
        "ten consecutive refusals must trip the breaker"
    );
    assert_eq!(out.pushed, 0);
    assert!(
        out.failed >= 10,
        "at least the breaker limit failed: {out:?}"
    );
    assert!(
        out.errors.len() <= 20,
        "the error sample is capped at PUSH_ERROR_SAMPLE: {}",
        out.errors.len()
    );
    assert!(
        !rec.connecting.lock().unwrap().is_empty(),
        "a mid-job breaker fires AFTER connecting — it is not a fail-fast"
    );
}

// ── #292 follow-up: 429 rate-limit path coverage ───────────────────────────
//
// `spawn_readonly_repo` above always answers 403, so it never reaches the 429
// branch — the retry loop, the verbatim `Retry-After` sleep, and the one-way
// concurrency latch have no coverage without a repo that (a) answers `GET
// /repo/caps` validly, so `contributor_account_for` and the phase-2
// reachability probe both pass, and (b) controls `POST /repo/submit`'s status
// per call. Neither `naiad_server`'s real router nor `spawn_test_repo` expose
// that knob, so this is a small hand-rolled stub, mirroring the pattern
// `naiad-netproto`'s own `submit_typed` tests use (`stub_status_multi`): one
// pre-built raw HTTP response served per accepted connection, in order.

/// The smallest body `RepoClient::fetch_caps` accepts: `version` and `mode`
/// are the only non-defaulted `Caps` fields (every other field carries
/// `#[serde(default)]`), and `8` is the only value `ensure_supported` allows
/// right now (`MIN_SUPPORTED_VERSION..=PROTOCOL_VERSION` is `8..=8`).
const STUB_CAPS_JSON: &str = r#"{"version":8,"mode":"wholerepo"}"#;

/// One raw HTTP/1.1 response. `connection: close` so ureq opens a fresh
/// socket per request, keeping `stub_sequence`'s one-response-per-accept
/// model exact.
fn http_response(
    status: u16,
    extra_header: Option<&str>,
    content_type: &str,
    body: &str,
) -> String {
    let extra = extra_header.map(|h| format!("{h}\r\n")).unwrap_or_default();
    format!(
        "HTTP/1.1 {status} status\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n{body}",
        body.len()
    )
}

/// Serve `responses` in order, one per accepted connection, then stop.
/// Ordering is safe to rely on here (rather than routing on method/path)
/// because every test below drives a fully serialised request sequence: the
/// two-phase handshake happens on the single main thread before any worker
/// runs, and each fixture is sized so exactly one submission is in flight at
/// a time.
fn stub_sequence(responses: Vec<String>) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stub_sequence");
    let addr = listener.local_addr().expect("stub_sequence local_addr");
    std::thread::spawn(move || {
        for resp in responses {
            let (mut sock, _) = match listener.accept() {
                Ok(s) => s,
                Err(_) => break,
            };
            let mut reader = BufReader::new(sock.try_clone().expect("clone stub_sequence socket"));
            let mut body_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    body_len = v.trim().parse().unwrap_or(0);
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
            }
            let mut drain = vec![0u8; body_len];
            let _ = reader.read_exact(&mut drain);
            let _ = sock.write_all(resp.as_bytes());
            let _ = sock.flush();
        }
    });
    format!("http://{addr}")
}

/// A repo that 429s the first submission (`Retry-After: 1`) and then accepts
/// the retry: the row must land as pushed, the wait must be the server's
/// value (not skipped, not clamped), and the job must complete `Ok` with no
/// abort. Request sequence against the stub: `GET /repo/caps` ×2 (once from
/// `contributor_account_for`'s cache miss, once from the phase-2 probe), then
/// `POST /repo/submit` ×2 (429, then success) — exactly the four responses
/// queued below, because the fixture has exactly one pushable row.
#[test]
fn push_ops_retries_a_429_verbatim_and_then_succeeds() {
    let caps = http_response(200, None, "application/json", STUB_CAPS_JSON);
    let rate_limited = http_response(429, Some("Retry-After: 1"), "text/plain", "slow down");
    let ok = http_response(200, None, "text/plain", "");
    let url = stub_sequence(vec![caps.clone(), caps, rate_limited, ok]);

    let (db, hash, my_tags, _plugin) = fixture_with_tags(&url, 1);
    let keys = tempfile::tempdir().unwrap();
    let cache = CapsCache::new();
    let rec = Rec::default();

    let started = std::time::Instant::now();
    let out = push_to_repo(
        &db,
        &cache,
        &keys.path().join("naiad.key"),
        "ptr",
        PushScope::Files(&[hash]),
        &[my_tags],
        &rec,
    )
    .map_err(|e| anyhow::anyhow!("{e:?}"))
    .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(out.pushed, 1, "the retried row eventually succeeds");
    assert_eq!(out.failed, 0);
    assert!(!out.aborted);
    assert!(
        elapsed >= std::time::Duration::from_secs(1),
        "the server's Retry-After: 1 must be slept verbatim, not skipped: {elapsed:?}"
    );

    let guard = db.lock().unwrap();
    let repo_id = guard.shared_service_by_name("ptr").unwrap().unwrap().id;
    let file_id = guard.file_id_by_hash(&hash).unwrap().unwrap();
    let rows = guard.push_rows_for_files(repo_id, &[file_id]).unwrap();
    // `push_rows_for_files` returns one winning row per (file, tag) pair
    // regardless of which services were ticked for this job — `fixture_with_tags`
    // also puts one tag on the (here, unticked) plugin service, so two rows
    // exist. Only the ticked `my_tags` row is expected to be pushed.
    let my_row = rows
        .iter()
        .find(|r| r.service_id == my_tags)
        .expect("the my_tags row must exist");
    assert!(
        my_row.pushed,
        "the row lands in the ledger once the retry succeeds"
    );
}

/// A `Retry-After` above `PUSH_RATE_RETRY_AFTER_CEILING` (300s) must fail
/// every row immediately (no sleep) with the exact `repo asked us to wait
/// Ns` reason, and — unlike an ordinary rate limit — must count toward the
/// consecutive-failure breaker. Ten rows, each hitting the ceiling, is
/// exactly `PUSH_CONSECUTIVE_FAILURE_LIMIT`, so this both proves the reason
/// text and proves the breaker trips on it.
#[test]
fn push_ops_over_ceiling_retry_after_fails_every_row_and_trips_the_breaker() {
    let caps = http_response(200, None, "application/json", STUB_CAPS_JSON);
    let over_ceiling = http_response(
        429,
        Some("Retry-After: 400"),
        "text/plain",
        "come back later",
    );
    let mut responses = vec![caps.clone(), caps];
    responses.extend(std::iter::repeat_n(over_ceiling, 10));
    let url = stub_sequence(responses);

    let (db, hash, my_tags, _plugin) = fixture_with_tags(&url, 10);
    let keys = tempfile::tempdir().unwrap();
    let cache = CapsCache::new();
    let rec = Rec::default();

    let started = std::time::Instant::now();
    let out = push_to_repo(
        &db,
        &cache,
        &keys.path().join("naiad.key"),
        "ptr",
        PushScope::Files(&[hash]),
        &[my_tags],
        &rec,
    )
    .map_err(|e| anyhow::anyhow!("{e:?}"))
    .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(out.pushed, 0);
    assert_eq!(
        out.failed, 10,
        "every row fails, none retried: over-ceiling is not slept on"
    );
    assert!(
        out.aborted,
        "ten over-ceiling failures must trip the breaker, same as any other refusal"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "a Retry-After above the ceiling is never slept on: {elapsed:?}"
    );
    assert_eq!(
        out.errors.len(),
        10,
        "under the PUSH_ERROR_SAMPLE cap, so untruncated"
    );
    assert!(
        out.errors
            .iter()
            .all(|e| e.message.contains("repo asked us to wait 400s")),
        "the reason must name the exact wait: {:?}",
        out.errors
    );
}
