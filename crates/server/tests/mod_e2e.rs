//! Task 8 — E2E regression + adversarial pass for the server moderation UI.
//!
//! Unlike `tests/mod_http.rs` (in-process `tower::ServiceExt::oneshot` against
//! `mod_router` alone), this file drives a **faithful composition** over real
//! TCP sockets: the main serving router (`app`, http.rs) bound on one
//! port-0 listener, and — on a second port-0 listener — the exact production
//! composition of `stats/mod.rs::spawn_stats`: the stats router
//! (`stats_http_app`) always bound, with `mod_router` merged onto it **only
//! when the real `mod_gate(&cfg, read_only)` returns `Ok(())`**. The mount
//! decision on the wire is therefore driven by the production gate function
//! itself, not by test-side branching — a broken `mod_gate` fails these
//! tests, not just the gate's own unit tests in
//! `stats/mod_http.rs::gate_tests`. (The composed-listener helpers below
//! replicate `spawn_stats`'s merge arm rather than invoking it, for speed
//! and isolation from stats.db's flush/sampler tasks; the
//! `spawn_stats_real_merge_arm_*` tests in section C invoke the real
//! `spawn_stats` end-to-end instead, over its `StatsHandle::local_addr`
//! accessor.) Both listeners share one `Arc<Mutex<RepoStore>>` writer,
//! exactly as `naiad-repo serve` composes them (main.rs decides the gate,
//! then hands `Some(ModHttpState)` into `spawn_stats`, which does the same
//! conditional merge). Client-side signing reuses the patterns from
//! `tests/accounts_reports.rs` (`Account::sign`, `RepoClient::submit/report`)
//! rather than reimplementing them.
//!
//! Section A is the spec §Testing regression scenario end-to-end. Section B
//! is the break-it pass: each test's doc comment names the exact guard it
//! pins, so a regression that removes the guard fails this test, not just
//! the in-process `mod_http.rs` suite. Section C drives the real
//! `spawn_stats` (not the replicated composition) to close the testability
//! gap noted above.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use naiad_core::{Tag, hash_bytes};
use naiad_netproto::{Account, Op, PROTOCOL_VERSION, REPO_SNAPSHOT, RepoClient, Report};
use naiad_server::settings::StatsConfig;
use naiad_server::{
    ModHttpState, RepoStore, StatsDb, StatsHttpState, app, mod_gate, mod_router, spawn_stats,
    stats_http_app,
};

// ── Harness: real-socket composition ────────────────────────────────────────────

/// Bind the main serving router on `127.0.0.1:0` and return its base URL.
/// Uses `into_make_service_with_connect_info` — several main-router handlers
/// (rate limiting, etc.) extract `ConnectInfo<SocketAddr>`, which is only
/// populated over a real socket (matches `tests/relations.rs`/`buckets.rs`).
async fn spawn_main(shared: Arc<Mutex<RepoStore>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app(shared, 1000).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    format!("http://{addr}")
}

/// Bind the stats+moderation listener on a second `127.0.0.1:0` socket,
/// mirroring `stats/mod.rs::spawn_stats`'s production composition exactly:
/// the stats router (`stats_http_app`) is always mounted; `mod_router` is
/// merged onto it **only when `mod_gate(&cfg, read_only)` returns `Ok(())`**.
/// `mount_intended` drives `cfg.mod_enabled` — the one gate field these tests
/// toggle — so the merge decision on the wire comes from the real gate
/// function, not a test-side `if`. `reader` and `writer` are the same `Arc`
/// (an in-memory `RepoStore` cannot be reopened read-only from a second
/// connection — same convention as `mod_http.rs`'s
/// `router_over`/`router_and_store` helpers).
///
/// Returns `(base_url, stats_dir)`: the caller must hold `stats_dir` for the
/// listener's lifetime — `StatsHttpState` keeps a read-only connection open
/// against the `stats.db` file inside it.
async fn spawn_mod(
    shared: Arc<Mutex<RepoStore>>,
    mount_intended: bool,
) -> (String, tempfile::TempDir) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    // A real stats.db, exactly like production's spawn_stats: StatsDb::open
    // runs migrations (writer), then StatsHttpState::open reopens read-only.
    let stats_dir = tempfile::tempdir().unwrap();
    let db_path = stats_dir.path().join("stats.db");
    drop(StatsDb::open(&db_path).expect("StatsDb::open must succeed"));
    let stats_state = Arc::new(
        StatsHttpState::open(&db_path, Instant::now()).expect("StatsHttpState::open must succeed"),
    );
    let stats_router = stats_http_app(stats_state);

    // Same `StatsConfig` shape `naiad-repo serve` resolves from `[stats]`;
    // `listen` is loopback and `allow_non_loopback` is unset so the only gate
    // field under test is `mod_enabled`.
    let cfg = StatsConfig {
        enabled: true,
        listen: addr,
        allow_non_loopback: false,
        db_path,
        mod_enabled: mount_intended,
    };

    // The real gate — not a test-side bool — decides whether mod_router
    // merges onto the stats router.
    let router = match mod_gate(&cfg, /* read_only */ false) {
        Ok(()) => {
            let state = Arc::new(ModHttpState::new(Arc::clone(&shared), shared));
            stats_router.merge(mod_router(state))
        }
        Err(_reason) => stats_router,
    };

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}"), stats_dir)
}

/// Spawn both listeners over one shared writer. Returns `(main_base,
/// mod_base, shared, stats_dir)` — `shared` lets tests inspect/seed store
/// state directly alongside driving it over HTTP; `stats_dir` must be held
/// for the test's lifetime (see `spawn_mod`).
async fn spawn_composed(
    store: RepoStore,
    mount_mod: bool,
) -> (String, String, Arc<Mutex<RepoStore>>, tempfile::TempDir) {
    let shared = Arc::new(Mutex::new(store));
    let main_base = spawn_main(Arc::clone(&shared)).await;
    let (mod_base, stats_dir) = spawn_mod(Arc::clone(&shared), mount_mod).await;
    (main_base, mod_base, shared, stats_dir)
}

// ── Harness: blocking HTTP helpers (ureq is a real `[dependencies]` entry of
// naiad-server, not just dev — same crate other socket tests already pull
// `RepoClient` from) ─────────────────────────────────────────────────────────

/// `(status, body)` for a plain GET.
fn sync_get(url: &str) -> (u16, String) {
    match ureq::get(url).call() {
        Ok(resp) => {
            let status = resp.status();
            (status, resp.into_string().unwrap_or_default())
        }
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
        Err(e) => panic!("GET {url} transport error: {e}"),
    }
}

/// `(status, body)` for a GET with query params (ureq handles the encoding —
/// safe for `%`, `_`, `'`, `\`, and arbitrary-length values).
fn sync_get_q(url: &str, params: &[(&str, &str)]) -> (u16, String) {
    let mut req = ureq::get(url);
    for (k, v) in params {
        req = req.query(k, v);
    }
    match req.call() {
        Ok(resp) => {
            let status = resp.status();
            (status, resp.into_string().unwrap_or_default())
        }
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
        Err(e) => panic!("GET {url} transport error: {e}"),
    }
}

/// `(status, body)` for a POST with a raw string body and
/// `content-type: application/json` — used both for well-formed JSON
/// (caller serializes) and deliberately malformed bodies.
fn sync_post_raw(url: &str, body: &str) -> (u16, String) {
    match ureq::post(url)
        .set("content-type", "application/json")
        .send_string(body)
    {
        Ok(resp) => {
            let status = resp.status();
            (status, resp.into_string().unwrap_or_default())
        }
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
        Err(e) => panic!("POST {url} transport error: {e}"),
    }
}

fn sync_post_json(url: &str, body: &serde_json::Value) -> (u16, String) {
    sync_post_raw(url, &serde_json::to_string(body).unwrap())
}

/// `(status, body)` for a POST with a raw string body and **no**
/// `content-type` header set by the caller. ureq fills in
/// `text/plain; charset=utf-8` by default when a body is sent without one —
/// never `application/json` — so this reliably exercises axum's
/// `MissingJsonContentType` rejection path for a syntactically valid JSON
/// body that never even reaches the `Json<T>` deserializer.
fn sync_post_no_ct(url: &str, body: &str) -> (u16, String) {
    match ureq::post(url).send_string(body) {
        Ok(resp) => {
            let status = resp.status();
            (status, resp.into_string().unwrap_or_default())
        }
        Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
        Err(e) => panic!("POST {url} transport error: {e}"),
    }
}

async fn bget(url: String) -> (u16, String) {
    tokio::task::spawn_blocking(move || sync_get(&url))
        .await
        .unwrap()
}

async fn bget_q(url: String, params: Vec<(String, String)>) -> (u16, String) {
    tokio::task::spawn_blocking(move || {
        let refs: Vec<(&str, &str)> = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        sync_get_q(&url, &refs)
    })
    .await
    .unwrap()
}

async fn bpost_raw(url: String, body: String) -> (u16, String) {
    tokio::task::spawn_blocking(move || sync_post_raw(&url, &body))
        .await
        .unwrap()
}

async fn bpost_json(url: String, body: serde_json::Value) -> (u16, String) {
    tokio::task::spawn_blocking(move || sync_post_json(&url, &body))
        .await
        .unwrap()
}

async fn bpost_no_ct(url: String, body: String) -> (u16, String) {
    tokio::task::spawn_blocking(move || sync_post_no_ct(&url, &body))
        .await
        .unwrap()
}

// ── A. E2E regression scenario (spec §Testing) ──────────────────────────────────

/// Full round trip over real sockets, both listeners: signed `POST
/// /repo/submit` on the main listener → the row appears in
/// `GET /api/mod/submissions` on the mod listener with `mapping_status:
/// "current"` → the author files a report via the signed `/repo/report`
/// endpoint → the report appears in `GET /api/mod/reports` → moderator
/// `POST /api/mod/delete` for the `(hash, tag)` pair → the same feed row is
/// now `"deleted"` AND the report no longer appears in `/api/mod/reports`
/// (auto-close, spec §3). This is the exact regression scenario named in the
/// plan's Task 8 acceptance criteria and spec §Testing, proven over the real
/// composed HTTP surface rather than in-process.
#[tokio::test(flavor = "multi_thread")]
async fn e2e_submit_appears_report_delete_closes() {
    let store = RepoStore::open_in_memory().unwrap();
    let (main_base, mod_base, _shared, _stats_dir) = spawn_composed(store, true).await;

    // With the mod router merged, the stats dashboard on the same listener
    // must keep serving: `Router::merge` makes the two routers share a
    // fallback, so the mod router's Host-guard layer reaching the dashboard's
    // real routes would only be caught here, not by the gate-off test.
    let (status, body) = bget(format!("{mod_base}/")).await;
    assert_eq!(
        status, 200,
        "stats dashboard GET / must still serve with the mod router merged: {body}"
    );
    assert!(
        body.contains("<!--naiad-stats-dashboard-->"),
        "expected the stats dashboard's stable marker, got: {body}"
    );

    let acct = Account::generate();
    let h = hash_bytes(b"mod-e2e-regression-file");
    let h_hex = h.to_hex();
    let tag = "character:samus";

    let sub = acct.sign(Op::Add, &h, &Tag::parse(tag).unwrap());
    let report = Report {
        version: PROTOCOL_VERSION,
        hash: h_hex.clone(),
        tag: tag.to_string(),
        note: Some("spam".to_string()),
    };

    // Signed submit, then signed report — same account, same closure (Account
    // is not Clone; RepoClient's methods borrow it, so both calls happen
    // inside one spawn_blocking that owns `acct`).
    let main_base_c = main_base.clone();
    let (submit_res, report_res) = tokio::task::spawn_blocking(move || {
        let client = RepoClient::new(&main_base_c);
        let submit_res = client.submit(&acct, &sub);
        let report_res = client.report(&acct, &report);
        (submit_res, report_res)
    })
    .await
    .unwrap();
    submit_res.expect("signed submit must be accepted");
    report_res.expect("signed report must be accepted");

    // The row appears in the mod feed as "current".
    let (status, body) = bget(format!("{mod_base}/api/mod/submissions")).await;
    assert_eq!(status, 200);
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rows = j["rows"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|r| r["hash"] == h_hex && r["tag"] == tag)
        .expect("submitted row must appear in the feed");
    assert_eq!(row["mapping_status"], "current");

    // The report appears in the moderator queue.
    let (status, body) = bget(format!("{mod_base}/api/mod/reports")).await;
    assert_eq!(status, 200);
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    let reports = j["rows"].as_array().unwrap();
    assert!(
        reports
            .iter()
            .any(|r| r["hash"] == h_hex && r["tag"] == tag),
        "filed report must appear in /api/mod/reports"
    );

    // Moderator deletes the (hash, tag) pair via the mod HTTP surface.
    let del_body = serde_json::json!({"pairs": [{"hash": h_hex, "tag": tag}]});
    let (status, body) = bpost_json(format!("{mod_base}/api/mod/delete"), del_body).await;
    assert_eq!(status, 200, "delete body: {body}");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(j["results"][0]["outcome"], "deleted");

    // The feed row now reads "deleted".
    let (status, body) = bget(format!("{mod_base}/api/mod/submissions")).await;
    assert_eq!(status, 200);
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rows = j["rows"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|r| r["hash"] == h_hex && r["tag"] == tag)
        .expect("row must still appear (log is append-only) — deleted, not gone");
    assert_eq!(row["mapping_status"], "deleted");

    // The report is auto-closed: no longer listed.
    let (status, body) = bget(format!("{mod_base}/api/mod/reports")).await;
    assert_eq!(status, 200);
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    let reports = j["rows"].as_array().unwrap();
    assert!(
        !reports
            .iter()
            .any(|r| r["hash"] == h_hex && r["tag"] == tag),
        "report must be auto-closed by DeleteMapping (spec §3)"
    );
}

// ── B. Break-it cases ────────────────────────────────────────────────────────────

/// Pins the batch-size guard in `api_delete` (`mod_http.rs`): `pairs.len()`
/// must accept exactly 1000 and reject 1001, over the real socket (not just
/// in-process, cf. `mod_http.rs::delete_oversize_batch_is_400`).
#[tokio::test(flavor = "multi_thread")]
async fn delete_batch_exactly_1000_ok_1001_rejected() {
    let store = RepoStore::open_in_memory().unwrap();
    let (_main_base, mod_base, _shared, _stats_dir) = spawn_composed(store, true).await;

    let pairs_1000: Vec<_> = (0..1000)
        .map(|i| serde_json::json!({"hash": format!("{i:064x}"), "tag": "creator:foo"}))
        .collect();
    let (status, body) = bpost_json(
        format!("{mod_base}/api/mod/delete"),
        serde_json::json!({"pairs": pairs_1000}),
    )
    .await;
    assert_eq!(status, 200, "1000 pairs must succeed: {body}");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(j["results"].as_array().unwrap().len(), 1000);

    let pairs_1001: Vec<_> = (0..1001)
        .map(|i| serde_json::json!({"hash": format!("{i:064x}"), "tag": "creator:foo"}))
        .collect();
    let (status, body) = bpost_json(
        format!("{mod_base}/api/mod/delete"),
        serde_json::json!({"pairs": pairs_1001}),
    )
    .await;
    assert_eq!(status, 400, "1001 pairs must be rejected");
    assert!(
        body.contains("between 1 and 1000"),
        "expected the batch-size guard's own message, got: {body}"
    );
}

/// Pins `RepoStore::escape_like_pattern` (store.rs): hostile `q` substrings
/// (`%`, `_`, `\`, a lone `'`, and a 10 KiB payload) must not panic, must not
/// 500, and — critically — must not act as `LIKE` wildcards. Seeds one row
/// with a plain alnum tag; if `%`/`_` were left unescaped they'd match every
/// row (wildcard blowup), so asserting the filtered result stays empty
/// proves the escape held, not just that the server didn't crash.
#[tokio::test(flavor = "multi_thread")]
async fn q_filter_hostile_inputs_no_panic_no_wildcard_blowup() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    let sub = acct.sign(
        Op::Add,
        &hash_bytes(b"mod-e2e-qfilter"),
        &Tag::parse("creator:foo").unwrap(),
    );
    store.apply_submission(&sub).unwrap();
    let (_main_base, mod_base, _shared, _stats_dir) = spawn_composed(store, true).await;

    for needle in ["%", "_", "'", "\\"] {
        let (status, body) = bget_q(
            format!("{mod_base}/api/mod/submissions"),
            vec![("q".to_string(), needle.to_string())],
        )
        .await;
        assert_eq!(status, 200, "q={needle:?} must not error: {body}");
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        let rows = j["rows"].as_array().unwrap();
        assert!(
            rows.is_empty(),
            "q={needle:?} must not wildcard-match the seeded row (escape must hold): {body}"
        );
    }

    // 10 KiB needle: no panic, no 500, no match (definitely not a substring
    // of any real tag).
    let huge = "a".repeat(10 * 1024);
    let (status, body) = bget_q(
        format!("{mod_base}/api/mod/submissions"),
        vec![("q".to_string(), huge)],
    )
    .await;
    assert_eq!(status, 200, "10 KiB q must not error: {body}");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(j["rows"].as_array().unwrap().is_empty());
}

/// Positive control for `q_filter_hostile_inputs_no_panic_no_wildcard_blowup`:
/// an empty result for a hostile needle proves nothing if the escape logic
/// broke by matching NOTHING rather than by wildcard-matching everything.
/// Seeds two rows whose tags contain a literal `%` and a literal `_`
/// respectively (same fixtures as
/// `store.rs::list_submissions_tag_filter_escapes_percent_and_underscore`)
/// and asserts, over HTTP, that `q=bar_baz` and `q=100%mine` each return
/// exactly their own matching row and not the other — proving the escape
/// lets a literal special character through as a real substring match.
#[tokio::test(flavor = "multi_thread")]
async fn q_filter_positive_control_matches_exact_row_not_other() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    let sub_percent = acct.sign(
        Op::Add,
        &hash_bytes(b"mod-e2e-qfilter-percent"),
        &Tag::parse("creator:100%mine").unwrap(),
    );
    store.apply_submission(&sub_percent).unwrap();
    let sub_underscore = acct.sign(
        Op::Add,
        &hash_bytes(b"mod-e2e-qfilter-underscore"),
        &Tag::parse("character:bar_baz").unwrap(),
    );
    store.apply_submission(&sub_underscore).unwrap();
    let (_main_base, mod_base, _shared, _stats_dir) = spawn_composed(store, true).await;

    let (status, body) = bget_q(
        format!("{mod_base}/api/mod/submissions"),
        vec![("q".to_string(), "bar_baz".to_string())],
    )
    .await;
    assert_eq!(status, 200, "q=bar_baz must not error: {body}");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rows = j["rows"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        1,
        "q=bar_baz must match exactly the one row containing it, not zero and not both: {body}"
    );
    assert_eq!(rows[0]["tag"], "character:bar_baz");

    let (status, body) = bget_q(
        format!("{mod_base}/api/mod/submissions"),
        vec![("q".to_string(), "100%mine".to_string())],
    )
    .await;
    assert_eq!(status, 200, "q=100%mine must not error: {body}");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rows = j["rows"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        1,
        "q=100%mine must match exactly the one row containing it, not zero and not both: {body}"
    );
    assert_eq!(rows[0]["tag"], "creator:100%mine");
}

/// Pins the `WHERE (?1 IS NULL OR s.seq < ?1)` boundary in `list_submissions`
/// (store.rs): `before_seq=0` and a negative `before_seq` must both return
/// 200 with empty rows (seq is always >= 1), not an error and not "ignore
/// the filter and return everything".
#[tokio::test(flavor = "multi_thread")]
async fn before_seq_zero_and_negative_return_empty_rows() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    let sub = acct.sign(
        Op::Add,
        &hash_bytes(b"mod-e2e-beforeseq"),
        &Tag::parse("creator:foo").unwrap(),
    );
    store.apply_submission(&sub).unwrap();
    let (_main_base, mod_base, _shared, _stats_dir) = spawn_composed(store, true).await;

    for before_seq in ["0", "-1", "-999999"] {
        let (status, body) = bget_q(
            format!("{mod_base}/api/mod/submissions"),
            vec![("before_seq".to_string(), before_seq.to_string())],
        )
        .await;
        assert_eq!(status, 200, "before_seq={before_seq} must be 200: {body}");
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            j["rows"].as_array().unwrap().is_empty(),
            "before_seq={before_seq} must yield empty rows (exclusive cursor, seq always >= 1): {body}"
        );
    }
}

/// Pins the hash-shape guard in `api_file` (`mod_http.rs`): non-hex text and
/// an overlong (but all-hex) string must both 400, not panic on
/// `hex::decode`/`hash_bytes.len() == 32` downstream in the store.
#[tokio::test(flavor = "multi_thread")]
async fn file_nonhex_and_overlong_hash_is_400() {
    let store = RepoStore::open_in_memory().unwrap();
    let (_main_base, mod_base, _shared, _stats_dir) = spawn_composed(store, true).await;

    let (status, body) = bget_q(
        format!("{mod_base}/api/mod/file"),
        vec![("hash".to_string(), "not-hex-at-all".to_string())],
    )
    .await;
    assert_eq!(status, 400, "non-hex hash must 400: {body}");
    assert!(
        body.contains("exactly 64 hex"),
        "expected the hash-shape guard's own message, got: {body}"
    );

    let overlong = "a".repeat(128); // valid hex chars, but 2x the required length
    let (status, body) = bget_q(
        format!("{mod_base}/api/mod/file"),
        vec![("hash".to_string(), overlong)],
    )
    .await;
    assert_eq!(status, 400, "overlong hash must 400: {body}");
    assert!(
        body.contains("exactly 64 hex"),
        "expected the hash-shape guard's own message, got: {body}"
    );
}

/// Pins `json_body()` in `mod_http.rs`: a syntactically-invalid JSON body on
/// every one of the four POST routes must map to 400, never axum's default
/// 500/panic path, over the real socket. `mod_http.rs` covers this
/// in-process for `/api/mod/delete` only; this exercises all four.
///
/// Note: axum's own default for a syntax error (`JsonSyntaxError`) is
/// *already* 400, independent of `json_body()` — so this test alone would
/// still pass with `json_body()` deleted. It's kept as a baseline case;
/// `post_route_wrong_shape_and_missing_content_type_are_400_not_422_or_415`
/// below covers the two `JsonRejection` variants whose axum defaults are
/// NOT 400 (422 and 415) and therefore actually pin `json_body()`'s
/// collapsing behavior (review finding C1).
#[tokio::test(flavor = "multi_thread")]
async fn malformed_json_on_every_post_route_is_400_not_500() {
    let store = RepoStore::open_in_memory().unwrap();
    let (_main_base, mod_base, _shared, _stats_dir) = spawn_composed(store, true).await;

    for route in ["delete", "ban", "dismiss", "account-note"] {
        let (status, body) = bpost_raw(
            format!("{mod_base}/api/mod/{route}"),
            "not json".to_string(),
        )
        .await;
        assert_eq!(
            status, 400,
            "POST /api/mod/{route} with malformed JSON must 400, got {status}: {body}"
        );
        assert!(
            body.contains("Failed to parse the request body as JSON"),
            "/api/mod/{route}: expected axum's JsonSyntaxError body text, got: {body}"
        );
    }
}

/// Pins the two `JsonRejection` variants whose axum defaults are NOT 400
/// (`JsonDataError` → 422, `MissingJsonContentType` → 415) through
/// `json_body()` in `mod_http.rs`, over the real socket, for all four POST
/// routes. Unlike a syntax error (see
/// `malformed_json_on_every_post_route_is_400_not_500`), these two cases
/// would visibly regress to 422/415 if `json_body()` were deleted and each
/// handler took a plain `Json<T>` directly — so asserting 400 here actually
/// pins the collapsing behavior (review finding C1).
#[tokio::test(flavor = "multi_thread")]
async fn post_route_wrong_shape_and_missing_content_type_are_400_not_422_or_415() {
    let store = RepoStore::open_in_memory().unwrap();
    let (_main_base, mod_base, _shared, _stats_dir) = spawn_composed(store, true).await;

    // (route, well-formed-but-wrong-shaped body, a validly-shaped body for
    // the missing-content-type case)
    let cases: &[(&str, serde_json::Value, serde_json::Value)] = &[
        (
            "delete",
            serde_json::json!({"pairs": "nope"}),
            serde_json::json!({"pairs": [{"hash": "0".repeat(64), "tag": "creator:foo"}]}),
        ),
        (
            "ban",
            serde_json::json!({"pubkey": 5, "banned": true}),
            serde_json::json!({"pubkey": "deadbeef", "banned": true}),
        ),
        (
            "dismiss",
            serde_json::json!({"report_id": "x"}),
            serde_json::json!({"report_id": 1}),
        ),
        (
            "account-note",
            serde_json::json!({"pubkey": "deadbeef", "note": []}),
            serde_json::json!({"pubkey": "deadbeef", "note": "hi"}),
        ),
    ];

    for (route, wrong_shape, valid_body) in cases {
        // Well-formed JSON, wrong shape: a bare `Json<T>` extractor would
        // reject this as `JsonDataError` → 422.
        let (status, body) =
            bpost_json(format!("{mod_base}/api/mod/{route}"), wrong_shape.clone()).await;
        assert_eq!(
            status, 400,
            "POST /api/mod/{route} with wrong-shaped JSON must 400 (not 422), got {status}: {body}"
        );
        assert!(
            body.contains("Failed to deserialize the JSON body into the target type"),
            "/api/mod/{route}: expected axum's JsonDataError body text, got: {body}"
        );

        // Validly-shaped JSON, no Content-Type header: a bare `Json<T>`
        // extractor would reject this as `MissingJsonContentType` → 415.
        let (status, body) = bpost_no_ct(
            format!("{mod_base}/api/mod/{route}"),
            serde_json::to_string(valid_body).unwrap(),
        )
        .await;
        assert_eq!(
            status, 400,
            "POST /api/mod/{route} with no Content-Type must 400 (not 415), got {status}: {body}"
        );
        assert!(
            body.contains("Content-Type: application/json"),
            "/api/mod/{route}: expected axum's MissingJsonContentType body text, got: {body}"
        );
    }
}

/// Pins the `LEFT JOIN accounts a` + `COALESCE(a.banned, 0)` shape in
/// `list_submissions` (store.rs): banning an author must NOT hide their rows
/// from the feed — moderation history for a banned author must stay
/// visible, only flagged via `author_banned: true`.
#[tokio::test(flavor = "multi_thread")]
async fn banned_authors_rows_stay_visible_with_flag() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    let h = hash_bytes(b"mod-e2e-bannedauthor");
    let tag = "character:samus";

    let sub = acct.sign(Op::Add, &h, &Tag::parse(tag).unwrap());
    store.apply_submission(&sub).unwrap();
    let (_main_base, mod_base, _shared, _stats_dir) = spawn_composed(store, true).await;

    let (status, body) = bpost_json(
        format!("{mod_base}/api/mod/ban"),
        serde_json::json!({"pubkey": acct.public_hex(), "banned": true}),
    )
    .await;
    assert_eq!(status, 204, "ban must succeed: {body}");

    let (status, body) = bget(format!("{mod_base}/api/mod/submissions")).await;
    assert_eq!(status, 200);
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rows = j["rows"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|r| r["hash"] == h.to_hex() && r["tag"] == tag)
        .expect("banned author's row must still be visible in the feed");
    assert_eq!(row["author_banned"], true);
}

/// Pins `Arc<Mutex<RepoStore>>` concurrency safety across the two listeners:
/// 8 tasks x 50 interleaved reads and writes against the SAME shared store
/// must all complete without deadlock or panic, AND leave the store in a
/// correct, still-serving state afterward. Wrapped in a 60 s timeout so a
/// regression that reintroduces a double-lock or a blocking-in-async-context
/// bug fails loud instead of hanging the suite.
///
/// Task 0's writes target 25 pre-seeded REAL `(hash, tag)` mappings (one per
/// write iteration, each targeted exactly once) instead of synthetic
/// not-found hashes, so its deletes run the FULL `moderator_delete_mapping`
/// commit path (interned-status flip) while the other 7 tasks hammer the
/// same `Arc<Mutex<RepoStore>>` concurrently — under contention, not just
/// the not-found short-circuit that every delete hit before this fix. Tasks
/// 1-7 keep targeting synthetic not-found hashes, so that path stays
/// exercised too. Reads alternate between the mod listener's feed and the
/// main listener's real `/repo/*` surface (`_main_base` is used, not just
/// bound and discarded), so both listeners see contention. After the hammer,
/// every one of task 0's real mappings is asserted deleted and the feed is
/// asserted still serving 200 — proving the hammer left the store correct,
/// not just "didn't crash" (review finding I5).
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_hammer_reads_and_writes_no_deadlock() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    let real_pairs: Vec<(String, String)> = (0..25u32)
        .map(|i| {
            let h = hash_bytes(format!("hammer-real-{i}").as_bytes());
            let sub = acct.sign(Op::Add, &h, &Tag::parse("creator:foo").unwrap());
            store.apply_submission(&sub).unwrap();
            (h.to_hex(), "creator:foo".to_string())
        })
        .collect();

    let (main_base, mod_base, _shared, _stats_dir) = spawn_composed(store, true).await;

    // Not `async move`: `mod_base`, `main_base`, and `real_pairs` are only
    // borrowed here (each spawned task below clones its own owned copy), so
    // all three stay usable in the post-hammer assertions after this future
    // resolves.
    let hammer = async {
        let mut tasks = Vec::new();
        for t in 0..8u32 {
            let mod_base = mod_base.clone();
            let main_base = main_base.clone();
            let real_pairs = if t == 0 {
                real_pairs.clone()
            } else {
                Vec::new()
            };
            tasks.push(tokio::spawn(async move {
                for i in 0..50u32 {
                    if i % 2 == 0 {
                        // Alternate the read target so both listeners
                        // see concurrent traffic while the writes run.
                        if i % 4 == 0 {
                            let (status, body) =
                                bget(format!("{mod_base}/api/mod/submissions")).await;
                            assert_eq!(status, 200, "hammer mod-listener read failed: {body}");
                        } else {
                            let (status, body) = bget(format!("{main_base}{REPO_SNAPSHOT}")).await;
                            assert_eq!(status, 200, "hammer main-listener read failed: {body}");
                        }
                    } else {
                        // Task 0: each odd `i` (1, 3, .., 49 — 25 values)
                        // targets one distinct real seeded mapping, so
                        // every real delete is a first (and only) hit —
                        // no accidental double-delete landing "not_found".
                        let idx = (i / 2) as usize;
                        let (hash, tag) = if t == 0 && idx < real_pairs.len() {
                            real_pairs[idx].clone()
                        } else {
                            (format!("{:064x}", t * 1000 + i), "creator:foo".to_string())
                        };
                        let (status, body) = bpost_json(
                            format!("{mod_base}/api/mod/delete"),
                            serde_json::json!({"pairs": [{"hash": hash, "tag": tag}]}),
                        )
                        .await;
                        assert_eq!(status, 200, "hammer delete failed: {body}");
                    }
                }
            }));
        }
        for task in tasks {
            task.await.expect("hammer task panicked");
        }
    };

    tokio::time::timeout(Duration::from_secs(60), hammer)
        .await
        .expect("concurrent hammer did not complete within 60s — possible deadlock");

    // Post-hammer state: every real mapping task 0 targeted must now read
    // back as deleted (not merely "the request returned 200"), and the feed
    // must still serve 200 — proving the store isn't left wedged or
    // half-committed by the concurrent commit-path traffic.
    for (hash, tag) in &real_pairs {
        let (status, body) = bget_q(
            format!("{mod_base}/api/mod/file"),
            vec![("hash".to_string(), hash.clone())],
        )
        .await;
        assert_eq!(status, 200, "post-hammer file lookup failed: {body}");
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        let current_tags = j["current_tags"].as_array().unwrap();
        assert!(
            !current_tags.iter().any(|t| t == tag),
            "post-hammer: {hash}/{tag} must be deleted (not in current_tags): {body}"
        );
    }
    let (status, body) = bget(format!("{mod_base}/api/mod/submissions")).await;
    assert_eq!(
        status, 200,
        "feed must still serve 200 after the hammer: {body}"
    );
}

/// Pins the mount gate itself (Task 6), driven end to end: `spawn_mod`
/// builds a `StatsConfig` with `mod_enabled = false` and calls the REAL
/// `mod_gate(&cfg, false)`, which returns `Err("mod_enabled = false")`, so
/// `mod_router` is never merged onto the stats router — this is the same
/// code path `stats/mod.rs::spawn_stats` runs in production, not a
/// test-side stand-in (review findings C2/I3). Asserts three things on ONE
/// listener at once: `/mod` and `/api/mod/*` 404 (the merge never
/// happened), while `GET /` — the stats dashboard, mounted unconditionally —
/// still serves 200, proving the gate denies only the mod merge and never
/// takes the stats router down with it. The main `/repo/*` surface on the
/// OTHER listener keeps serving 200 throughout, proving moderation-gate
/// failure never affects serving.
#[tokio::test(flavor = "multi_thread")]
async fn gate_off_mod_routes_404_main_still_serves() {
    let store = RepoStore::open_in_memory().unwrap();
    let (main_base, mod_base, _shared, _stats_dir) = spawn_composed(store, false).await;

    let (status, _) = bget(format!("{mod_base}/mod")).await;
    assert_eq!(
        status, 404,
        "/mod must 404 when the mount gate denies mounting"
    );

    let (status, _) = bget(format!("{mod_base}/api/mod/submissions")).await;
    assert_eq!(
        status, 404,
        "/api/mod/submissions must 404 when the mount gate denies mounting"
    );

    // The stats dashboard on the SAME listener is mounted unconditionally —
    // the gate denying the mod merge must not take it down.
    let (status, body) = bget(format!("{mod_base}/")).await;
    assert_eq!(
        status, 200,
        "stats dashboard GET / must still serve on the same listener when the mod gate denies the mount: {body}"
    );
    assert!(
        body.contains("<!--naiad-stats-dashboard-->"),
        "expected the stats dashboard's stable marker, got: {body}"
    );

    let (status, _) = bget(format!("{main_base}{REPO_SNAPSHOT}")).await;
    assert_eq!(
        status, 200,
        "main /repo/* surface must keep serving regardless of the mod mount gate"
    );
}

// ── C. Real `spawn_stats` merge arm ─────────────────────────────────────────────

/// Seed one signed `Add` submission directly through the store — mirrors
/// `tests/mod_http.rs`'s `add` helper (this file's sections A/B seed over
/// HTTP against a real `RepoClient` instead, which section C's harness has
/// no main-router listener to drive).
fn seed_submission(store: &RepoStore, acct: &Account, hash: &naiad_core::Hash, tag: &str) {
    let sub = acct.sign(Op::Add, hash, &Tag::parse(tag).unwrap());
    store.apply_submission(&sub).unwrap();
}

/// Drives the REAL `spawn_stats` (not the replicated composition `spawn_mod`
/// builds above) end-to-end for the first time: a port-0 `StatsConfig`,
/// `mod_state: Some(..)`, and the new `StatsHandle::local_addr()` accessor to
/// recover the OS-assigned port. Pins that `spawn_stats`'s own
/// `mod_state`-merge arm — `stats_router.merge(mod_router(...))`, gated
/// internally only on `mod_state.is_some()` — produces a live listener
/// serving both the stats dashboard and the mod routes together, and that
/// the seeded row is reachable through it.
#[tokio::test(flavor = "multi_thread")]
async fn spawn_stats_real_merge_arm_mounts_mod_routes() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    let h = hash_bytes(b"real-spawn-stats-merge-arm");
    seed_submission(&store, &acct, &h, "character:samus");
    let shared = Arc::new(Mutex::new(store));

    let stats_dir = tempfile::tempdir().unwrap();
    let cfg = StatsConfig {
        enabled: true,
        listen: "127.0.0.1:0".parse().unwrap(),
        allow_non_loopback: false,
        db_path: stats_dir.path().join("stats.db"),
        mod_enabled: true, // inert here: spawn_stats never reads this field, the gate ran upstream in main.rs — what drives mounting below is the `Some(mod_state)` passed to spawn_stats
    };
    // No repo.db is ever written here: spawn_stats only hands this path to
    // the samplers, which tolerate a missing file with a `warn` (verified in
    // `sampler.rs`: `store_disk_bytes`/`db_file_size` return 0 on a missing
    // file, and the gauge sampler's `RepoStore::open_readonly` failure path
    // is a `warn`, not a panic).
    let repo_db = stats_dir.path().join("repo.db");
    let mod_state = ModHttpState::new(Arc::clone(&shared), shared);

    let handle = spawn_stats(&cfg, &repo_db, None, None, Some(mod_state))
        .await
        .expect("spawn_stats must return Some when enabled and the listener binds");
    let addr = handle
        .local_addr()
        .expect("local_addr must be Some: the stats listener bound on 127.0.0.1:0");
    let base = format!("http://{addr}");

    // The stats dashboard is still live on the same listener through the
    // real merge.
    let (status, body) = bget(format!("{base}/")).await;
    assert_eq!(status, 200, "stats dashboard body: {body}");
    assert!(
        body.contains("<!--naiad-stats-dashboard-->"),
        "expected the stats dashboard's stable marker, got: {body}"
    );

    // `/mod` serves the real mod page over the real spawn_stats merge.
    let (status, body) = bget(format!("{base}/mod")).await;
    assert_eq!(status, 200, "mod page body: {body}");
    assert!(
        body.contains("<!--naiad-mod-page-->"),
        "expected the mod page's stable marker, got: {body}"
    );

    // The seeded row is reachable through the same real listener.
    let (status, body) = bget(format!("{base}/api/mod/submissions")).await;
    assert_eq!(status, 200, "submissions body: {body}");
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    let rows = j["rows"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|r| r["hash"] == h.to_hex() && r["tag"] == "character:samus"),
        "seeded row must appear in the feed served by the real spawn_stats merge, got: {body}"
    );
}

/// The mirror image of the test above: `mod_state: None` through the REAL
/// `spawn_stats`. This isn't constructible evidence that the merge itself
/// became "unconditional" (there's no `mod_state` present here to merge in
/// the first place) — what it actually pins is that no mod route leaks onto
/// the live listener from any other source when `spawn_stats` is called with
/// `mod_state: None`, and that the stats dashboard on that same listener is
/// untouched. It's the control for the test above: together they show `/mod`
/// tracks `mod_state.is_some()` and nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn spawn_stats_real_merge_arm_no_mod_state_leaves_mod_routes_unmounted() {
    let stats_dir = tempfile::tempdir().unwrap();
    let cfg = StatsConfig {
        enabled: true,
        listen: "127.0.0.1:0".parse().unwrap(),
        allow_non_loopback: false,
        db_path: stats_dir.path().join("stats.db"),
        mod_enabled: false, // inert here: spawn_stats never reads this field, the gate ran upstream in main.rs — what drives the None arm below is passing `None` for mod_state
    };
    let repo_db = stats_dir.path().join("repo.db");

    let handle = spawn_stats(&cfg, &repo_db, None, None, None)
        .await
        .expect("spawn_stats must return Some when enabled and the listener binds");
    let addr = handle
        .local_addr()
        .expect("local_addr must be Some: the stats listener bound on 127.0.0.1:0");
    let base = format!("http://{addr}");

    let (status, _) = bget(format!("{base}/mod")).await;
    assert_eq!(
        status, 404,
        "/mod must 404 on the real spawn_stats listener when mod_state is None"
    );

    let (status, body) = bget(format!("{base}/")).await;
    assert_eq!(
        status, 200,
        "stats dashboard must still serve when mod_state is None: {body}"
    );
    assert!(body.contains("<!--naiad-stats-dashboard-->"));
}
