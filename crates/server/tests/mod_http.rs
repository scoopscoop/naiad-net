//! Integration tests for the moderation HTTP surface: state, router, the five
//! GET read endpoints (`/mod`, `/api/mod/submissions`, `/api/mod/file`,
//! `/api/mod/accounts`, `/api/mod/reports` — Task 4) and the four POST write
//! endpoints (`/api/mod/delete`, `/api/mod/ban`, `/api/mod/dismiss`,
//! `/api/mod/account-note` — Task 5). Seeds a fresh in-memory `RepoStore`,
//! drives the router with `tower::ServiceExt::oneshot` (copying the
//! request-building convention from `tests/stats_http.rs`), and asserts JSON
//! shape field-by-field per the spec.

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use naiad_core::{Tag, hash_bytes};
use naiad_netproto::{Account, Op};
use naiad_server::{ModHttpState, RepoStore, mod_router};
use tower::ServiceExt;

// ── helpers ────────────────────────────────────────────────────────────────────

fn add(store: &RepoStore, acct: &Account, hash: &naiad_core::Hash, tag: &str) {
    let sub = acct.sign(Op::Add, hash, &Tag::parse(tag).unwrap());
    store.apply_submission(&sub).unwrap();
}

fn remove_sub(store: &RepoStore, acct: &Account, hash: &naiad_core::Hash, tag: &str) {
    let sub = acct.sign(Op::Remove, hash, &Tag::parse(tag).unwrap());
    store.apply_submission(&sub).unwrap();
}

/// Build a router over a freshly seeded in-memory store. Both `reader` and
/// `writer` point at the SAME store (an in-memory `RepoStore` cannot be
/// reopened read-only from a second connection) — fine for Task 4, which
/// exercises only the read routes.
fn router_over(store: RepoStore) -> axum::Router {
    let shared = Arc::new(Mutex::new(store));
    let state = Arc::new(ModHttpState::new(Arc::clone(&shared), shared));
    mod_router(state)
}

/// Like `router_over`, but also hands back the shared `Arc<Mutex<RepoStore>>`
/// so a write-endpoint test can inspect store state (e.g. `open_reports()`)
/// after driving the router (Task 5).
fn router_and_store(store: RepoStore) -> (axum::Router, Arc<Mutex<RepoStore>>) {
    let shared = Arc::new(Mutex::new(store));
    let state = Arc::new(ModHttpState::new(Arc::clone(&shared), Arc::clone(&shared)));
    (mod_router(state), shared)
}

/// Every request-building helper here sends `Host: 127.0.0.1` — the router
/// now runs a Host-header guard (DNS-rebinding hardening; see
/// `require_local_host` in mod_http.rs) that 403s any request without a
/// local `Host`, and `tower::ServiceExt::oneshot` requests carry no `Host`
/// by default the way a real HTTP/1.1 client connection would. The guard's
/// own behavior is exercised separately in the "Host-header guard" section
/// below.
const LOCAL_HOST: &str = "127.0.0.1";

async fn get_json(router: axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
    let resp = router
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", LOCAL_HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("oneshot must not error");
    let status = resp.status();
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body read must succeed");
    let j: serde_json::Value = serde_json::from_slice(&body).expect("body must be valid JSON");
    (status, j)
}

async fn get_text(router: axum::Router, uri: &str) -> (StatusCode, String) {
    let resp = router
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", LOCAL_HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("oneshot must not error");
    let status = resp.status();
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body read must succeed");
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// POST `body` (JSON-serialized) to `uri` and return `(status, json)`. Used
/// by the write-endpoint tests (Task 5). For endpoints that reply 204 with
/// an empty body, callers should use `post_status` instead.
async fn post_json(
    router: axum::Router,
    uri: &str,
    body: &serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("host", LOCAL_HOST)
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .expect("oneshot must not error");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body read must succeed");
    let j: serde_json::Value = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
    };
    (status, j)
}

/// POST `body` (JSON-serialized) to `uri` and return `(status, text)` — for
/// endpoints whose success response is a bodyless 204 and whose error
/// response is plain text (not JSON).
async fn post_status(
    router: axum::Router,
    uri: &str,
    body: &serde_json::Value,
) -> (StatusCode, String) {
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header("host", LOCAL_HOST)
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .expect("oneshot must not error");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body read must succeed");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

// ── /api/mod/submissions ──────────────────────────────────────────────────────

/// Row shape must match the spec exactly, field-by-field, and paging via
/// `before_seq` must be an exclusive cursor.
#[tokio::test]
async fn submissions_row_shape_and_paging() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    let h = hash_bytes(b"mod-http-file1");
    add(&store, &acct, &h, "creator:foo");

    let router = router_over(store);
    let (status, j) = get_json(router, "/api/mod/submissions").await;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(j["total_submissions"], 1);
    let rows = j["rows"].as_array().expect("rows must be an array");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["seq"], 1);
    assert_eq!(row["op"], "add");
    assert_eq!(row["hash"], h.to_hex());
    assert_eq!(row["tag"], "creator:foo");
    assert_eq!(row["author"], acct.public_hex());
    assert!(row["origin"].is_null());
    assert!(row["created_at"].is_number());
    assert_eq!(row["mapping_status"], "current");
    assert!(row["author_note"].is_null());
    assert_eq!(row["author_banned"], false);
}

/// `before_seq` is an exclusive cursor: rows with `seq < before_seq`.
#[tokio::test]
async fn submissions_before_seq_is_exclusive() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    for i in 0..3 {
        add(
            &store,
            &acct,
            &hash_bytes(format!("mod-http-page{i}").as_bytes()),
            "creator:foo",
        );
    }
    let router = router_over(store);
    let (status, j) = get_json(router, "/api/mod/submissions?before_seq=3&limit=10").await;
    assert_eq!(status, StatusCode::OK);
    let rows = j["rows"].as_array().unwrap();
    let seqs: Vec<i64> = rows.iter().map(|r| r["seq"].as_i64().unwrap()).collect();
    assert_eq!(seqs, vec![2, 1], "seq=3 itself must be excluded");
}

/// `limit=0` clamps to 1; `limit=5000` clamps to 1000 (verified indirectly:
/// with only 2 rows seeded, an out-of-range limit=5000 must not error and
/// must return all seeded rows, proving the clamp path accepted the value
/// rather than rejecting it).
#[tokio::test]
async fn submissions_limit_clamps() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    add(
        &store,
        &acct,
        &hash_bytes(b"mod-http-clamp1"),
        "creator:foo",
    );
    add(
        &store,
        &acct,
        &hash_bytes(b"mod-http-clamp2"),
        "creator:bar",
    );

    let router = router_over(store);
    let (status, j) = get_json(router.clone(), "/api/mod/submissions?limit=0").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        j["rows"].as_array().unwrap().len(),
        1,
        "limit=0 must clamp to 1, not return 0 rows"
    );

    let (status, j) = get_json(router, "/api/mod/submissions?limit=5000").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        j["rows"].as_array().unwrap().len(),
        2,
        "limit=5000 must clamp to 1000 (well above the 2 seeded rows) and succeed"
    );
}

/// `author` and `q` query params filter the feed.
#[tokio::test]
async fn submissions_filters_by_author_and_q() {
    let store = RepoStore::open_in_memory().unwrap();
    let a1 = Account::generate();
    let a2 = Account::generate();
    add(&store, &a1, &hash_bytes(b"mod-http-filt1"), "creator:foo");
    add(&store, &a2, &hash_bytes(b"mod-http-filt2"), "character:bar");

    let router = router_over(store);
    let uri = format!("/api/mod/submissions?author={}", a1.public_hex());
    let (status, j) = get_json(router.clone(), &uri).await;
    assert_eq!(status, StatusCode::OK);
    let rows = j["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["author"], a1.public_hex());

    let (status, j) = get_json(router, "/api/mod/submissions?q=creator").await;
    assert_eq!(status, StatusCode::OK);
    let rows = j["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["tag"], "creator:foo");
}

// ── /api/mod/file ──────────────────────────────────────────────────────────────

/// Happy path: current tags + full submissions history for the hash.
#[tokio::test]
async fn file_happy_path_returns_current_tags_and_history() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    let h = hash_bytes(b"mod-http-file-ctx");
    add(&store, &acct, &h, "character:samus");
    add(&store, &acct, &h, "series:metroid");
    remove_sub(&store, &acct, &h, "series:metroid");

    let router = router_over(store);
    let uri = format!("/api/mod/file?hash={}", h.to_hex());
    let (status, j) = get_json(router, &uri).await;
    assert_eq!(status, StatusCode::OK);

    assert_eq!(j["current_tags"], serde_json::json!(["character:samus"]));
    let subs = j["submissions"].as_array().unwrap();
    assert_eq!(subs.len(), 3);
    assert_eq!(subs[0]["op"], "remove", "newest first");
    assert_eq!(subs[0]["tag"], "series:metroid");
}

/// Missing `hash` param must 400 with a plain-text reason (not JSON).
#[tokio::test]
async fn file_missing_hash_is_400_plain_text() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let (status, body) = get_text(router, "/api/mod/file").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        serde_json::from_str::<serde_json::Value>(&body).is_err(),
        "400 body must be plain text, not JSON: {body}"
    );
    assert!(!body.is_empty(), "400 body must carry a reason");
}

/// A hash that isn't 64 lowercase hex chars must 400 with a plain-text reason.
#[tokio::test]
async fn file_bad_hash_is_400_plain_text() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let (status, body) = get_text(router, "/api/mod/file?hash=not-hex").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!body.is_empty());
}

/// Uppercase hex must be accepted (lowercased before querying) — same
/// contract as `RepoStore::file_context` itself.
#[tokio::test]
async fn file_uppercase_hash_is_accepted() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    let h = hash_bytes(b"mod-http-file-upper");
    add(&store, &acct, &h, "creator:foo");

    let router = router_over(store);
    let uri = format!("/api/mod/file?hash={}", h.to_hex().to_ascii_uppercase());
    let (status, j) = get_json(router, &uri).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(j["current_tags"], serde_json::json!(["creator:foo"]));
}

// ── /api/mod/accounts ──────────────────────────────────────────────────────────

/// Happy path: account rows carry the documented fields, including
/// zero-activity accounts.
#[tokio::test]
async fn accounts_happy_path() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    add(&store, &acct, &hash_bytes(b"mod-http-acct1"), "creator:foo");
    store.ensure_account("zero-activity", 12_345).unwrap();

    let router = router_over(store);
    let (status, j) = get_json(router, "/api/mod/accounts").await;
    assert_eq!(status, StatusCode::OK);

    let rows = j["rows"].as_array().unwrap();
    let active = rows
        .iter()
        .find(|r| r["pubkey"] == acct.public_hex())
        .expect("active account present");
    assert_eq!(active["role"], "contributor");
    assert_eq!(active["banned"], false);
    assert!(active["created_at"].is_number());
    assert!(active["note"].is_null());
    assert_eq!(active["submissions"], 1);
    assert!(active["last_seen"].is_number());
    assert_eq!(active["open_reports_filed"], 0);

    let zero = rows
        .iter()
        .find(|r| r["pubkey"] == "zero-activity")
        .expect("zero-activity account present");
    assert_eq!(zero["submissions"], 0);
    assert!(zero["last_seen"].is_null());
    assert_eq!(zero["created_at"], 12_345);
}

// ── /api/mod/reports ────────────────────────────────────────────────────────────

/// Happy path: `open_reports()` verbatim, and there must be no protocol
/// `version` field wrapping the rows (unlike `/repo/reports`'s `ReportList`).
#[tokio::test]
async fn reports_happy_path_no_version_field() {
    let store = RepoStore::open_in_memory().unwrap();
    store.ensure_account("reporter-acct", 100).unwrap();
    let h = hash_bytes(b"mod-http-report-target");
    store
        .insert_report(&h.to_hex(), "creator:foo", "reporter-acct", None, 500)
        .unwrap();

    let router = router_over(store);
    let (status, j) = get_json(router, "/api/mod/reports").await;
    assert_eq!(status, StatusCode::OK);

    assert!(
        j.get("version").is_none(),
        "reports response must have no protocol version field"
    );
    let rows = j["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert!(row["id"].is_number());
    assert_eq!(row["hash"], h.to_hex());
    assert_eq!(row["tag"], "creator:foo");
    assert_eq!(row["reporter"], "reporter-acct");
    assert!(row["note"].is_null());
    assert_eq!(row["created_at"], 500);
    assert_eq!(row["status"], "open");
}

// ── /api/mod/delete ──────────────────────────────────────────────────────────

/// Batch delete: one existing pair (with a matching open report) and one
/// pair that doesn't exist. Both are reported back with per-pair outcomes in
/// a single 200 response, and the matching open report is auto-closed as a
/// side effect of the successful delete.
#[tokio::test]
async fn delete_batch_mixed_outcomes_and_report_auto_close() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    let h1 = hash_bytes(b"mod-http-del1");
    let h2 = hash_bytes(b"mod-http-del2");
    add(&store, &acct, &h1, "creator:foo");
    add(&store, &acct, &h2, "creator:bar");
    store.ensure_account("reporter-acct", 100).unwrap();
    store
        .insert_report(&h1.to_hex(), "creator:foo", "reporter-acct", None, 500)
        .unwrap();

    let (router, shared) = router_and_store(store);
    let body = serde_json::json!({"pairs": [
        {"hash": h1.to_hex(), "tag": "creator:foo"},
        {"hash": h2.to_hex(), "tag": "nonexistent:tag"},
    ]});
    let (status, j) = post_json(router, "/api/mod/delete", &body).await;
    assert_eq!(status, StatusCode::OK);
    let results = j["results"].as_array().expect("results must be an array");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["hash"], h1.to_hex());
    assert_eq!(results[0]["tag"], "creator:foo");
    assert_eq!(results[0]["outcome"], "deleted");
    assert_eq!(results[1]["hash"], h2.to_hex());
    assert_eq!(results[1]["tag"], "nonexistent:tag");
    assert_eq!(results[1]["outcome"], "not_found");

    let store = shared.lock().unwrap();
    assert!(
        store.open_reports().unwrap().is_empty(),
        "the open report matching the deleted (hash, tag) must be auto-closed"
    );
}

/// Empty `pairs` array must 400.
#[tokio::test]
async fn delete_empty_batch_is_400() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let body = serde_json::json!({"pairs": []});
    let (status, text) = post_status(router, "/api/mod/delete", &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!text.is_empty(), "400 body must carry a reason");
}

/// More than 1000 pairs in one batch must 400.
#[tokio::test]
async fn delete_oversize_batch_is_400() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let pairs: Vec<_> = (0..1001)
        .map(|i| serde_json::json!({"hash": format!("{i:064x}"), "tag": "creator:foo"}))
        .collect();
    let body = serde_json::json!({"pairs": pairs});
    let (status, text) = post_status(router, "/api/mod/delete", &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!text.is_empty(), "400 body must carry a reason");
}

/// Malformed JSON body (invalid syntax) must 400 (not panic, not 500).
#[tokio::test]
async fn delete_malformed_json_is_400() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/mod/delete")
                .header("content-type", "application/json")
                .header("host", LOCAL_HOST)
                .body(Body::from("not json"))
                .unwrap(),
        )
        .await
        .expect("oneshot must not error");
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

/// Syntactically valid JSON that doesn't match `DeleteBody`'s shape (missing
/// `tag` field) must still 400 — axum's default `Json<T>` extractor would
/// otherwise reply 422 for this case (`JsonDataError`), which disagrees with
/// the "malformed input → 400" contract. Exercises the `json_body` rejection
/// mapping directly, distinct from the invalid-syntax case above.
#[tokio::test]
async fn delete_wrong_shaped_json_is_400_not_422() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/mod/delete")
                .header("content-type", "application/json")
                .header("host", LOCAL_HOST)
                .body(Body::from(r#"{"pairs":[{"hash":"aa"}]}"#))
                .unwrap(),
        )
        .await
        .expect("oneshot must not error");
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "wrong-shaped-but-valid JSON must map to 400, not axum's default 422"
    );
}

/// An uppercase-hex hash in a delete pair must still delete the mapping AND
/// auto-close the matching open report. `moderator_delete_mapping` itself is
/// case-insensitive (it hex-decodes the hash to bytes before comparing), but
/// the report auto-close inside it compares the hex *text* column, which
/// `insert_report` always stores lowercase — so the handler must normalize
/// case before calling the store, or the report silently stays open.
#[tokio::test]
async fn delete_uppercase_hash_still_autocloses_report() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    let h = hash_bytes(b"mod-http-del-upper");
    add(&store, &acct, &h, "creator:foo");
    store.ensure_account("reporter-acct", 100).unwrap();
    store
        .insert_report(&h.to_hex(), "creator:foo", "reporter-acct", None, 500)
        .unwrap();

    let (router, shared) = router_and_store(store);
    let body = serde_json::json!({"pairs": [
        {"hash": h.to_hex().to_ascii_uppercase(), "tag": "creator:foo"},
    ]});
    let (status, j) = post_json(router, "/api/mod/delete", &body).await;
    assert_eq!(status, StatusCode::OK);
    let results = j["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0]["outcome"], "deleted",
        "uppercase-hex hash must still resolve to the mapping"
    );

    let store = shared.lock().unwrap();
    assert!(
        store.open_reports().unwrap().is_empty(),
        "the open report must be auto-closed even when the delete request used uppercase hex"
    );
}

// ── /api/mod/ban ─────────────────────────────────────────────────────────────

/// Ban then unban a pubkey; each transition must be reflected in
/// `/api/mod/accounts`.
#[tokio::test]
async fn ban_round_trip_reflected_in_accounts() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    add(&store, &acct, &hash_bytes(b"mod-http-ban1"), "creator:foo");
    let router = router_over(store);

    let body = serde_json::json!({"pubkey": acct.public_hex(), "banned": true});
    let (status, _) = post_status(router.clone(), "/api/mod/ban", &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, j) = get_json(router.clone(), "/api/mod/accounts").await;
    assert_eq!(status, StatusCode::OK);
    let rows = j["rows"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|r| r["pubkey"] == acct.public_hex())
        .unwrap();
    assert_eq!(row["banned"], true);

    let body = serde_json::json!({"pubkey": acct.public_hex(), "banned": false});
    let (status, _) = post_status(router.clone(), "/api/mod/ban", &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, j) = get_json(router, "/api/mod/accounts").await;
    assert_eq!(status, StatusCode::OK);
    let rows = j["rows"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|r| r["pubkey"] == acct.public_hex())
        .unwrap();
    assert_eq!(row["banned"], false);
}

/// Banning an unknown pubkey must 400 with the store's plain-text message.
#[tokio::test]
async fn ban_unknown_pubkey_is_400() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let body = serde_json::json!({"pubkey": "does-not-exist", "banned": true});
    let (status, text) = post_status(router, "/api/mod/ban", &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!text.is_empty());
    assert!(
        serde_json::from_str::<serde_json::Value>(&text).is_err(),
        "400 body must be plain text, not JSON: {text}"
    );
}

// ── /api/mod/dismiss ─────────────────────────────────────────────────────────

/// Dismissing an open report closes it.
#[tokio::test]
async fn dismiss_closes_report() {
    let store = RepoStore::open_in_memory().unwrap();
    store.ensure_account("reporter-acct", 100).unwrap();
    let h = hash_bytes(b"mod-http-dismiss1");
    store
        .insert_report(&h.to_hex(), "creator:foo", "reporter-acct", None, 500)
        .unwrap();
    let (router, shared) = router_and_store(store);

    let report_id = {
        let store = shared.lock().unwrap();
        store.open_reports().unwrap()[0].id
    };

    let body = serde_json::json!({"report_id": report_id});
    let (status, _) = post_status(router, "/api/mod/dismiss", &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let store = shared.lock().unwrap();
    assert!(store.open_reports().unwrap().is_empty());
}

/// Dismissing an unknown report id must 400.
#[tokio::test]
async fn dismiss_unknown_id_is_400() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let body = serde_json::json!({"report_id": 999_999});
    let (status, text) = post_status(router, "/api/mod/dismiss", &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!text.is_empty());
}

// ── /api/mod/account-note ────────────────────────────────────────────────────

/// Set then clear a note; each state must be reflected in
/// `/api/mod/accounts`.
#[tokio::test]
async fn account_note_set_and_clear_round_trip() {
    let store = RepoStore::open_in_memory().unwrap();
    let acct = Account::generate();
    add(&store, &acct, &hash_bytes(b"mod-http-note1"), "creator:foo");
    let router = router_over(store);

    let body = serde_json::json!({"pubkey": acct.public_hex(), "note": "dave"});
    let (status, _) = post_status(router.clone(), "/api/mod/account-note", &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, j) = get_json(router.clone(), "/api/mod/accounts").await;
    assert_eq!(status, StatusCode::OK);
    let rows = j["rows"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|r| r["pubkey"] == acct.public_hex())
        .unwrap();
    assert_eq!(row["note"], "dave");

    let body = serde_json::json!({"pubkey": acct.public_hex(), "note": null});
    let (status, _) = post_status(router.clone(), "/api/mod/account-note", &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let (status, j) = get_json(router, "/api/mod/accounts").await;
    assert_eq!(status, StatusCode::OK);
    let rows = j["rows"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|r| r["pubkey"] == acct.public_hex())
        .unwrap();
    assert!(row["note"].is_null());
}

/// Setting a note on an unknown pubkey must 400.
#[tokio::test]
async fn account_note_unknown_pubkey_is_400() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let body = serde_json::json!({"pubkey": "does-not-exist", "note": "x"});
    let (status, text) = post_status(router, "/api/mod/account-note", &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!text.is_empty());
}

// ── /mod ───────────────────────────────────────────────────────────────────────

/// `GET /mod` must serve the embedded moderation page with the stable marker
/// and `text/html; charset=utf-8`.
#[tokio::test]
async fn mod_page_serves_html_with_marker() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);

    let resp = router
        .oneshot(
            Request::builder()
                .uri("/mod")
                .header("host", LOCAL_HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("oneshot must not error");
    assert_eq!(resp.status(), StatusCode::OK);

    let ct = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ct.contains("text/html"),
        "Content-Type must be text/html, got: {ct}"
    );

    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let html = std::str::from_utf8(&body).unwrap();
    assert!(
        html.starts_with("<!--naiad-mod-page-->"),
        "page must start with the stable marker comment"
    );
    assert!(
        html.contains("<title>naiad-repo moderation</title>"),
        "page must contain the documented <title>"
    );
    assert!(
        html.contains("groupBatches"),
        "page must ship the real Feed/Reports/Accounts UI (groupBatches), not the Task 4 stub"
    );
}

// ── Host-header guard (DNS-rebinding hardening) ─────────────────────────────────
//
// `require_local_host` (mod_http.rs) sits in front of every route in this
// router, GET and POST alike. These tests build requests by hand (not via
// the `get_json`/`post_status` helpers above, which always send a local
// `Host`) so each one controls the `Host` header directly.

/// A GET read endpoint with a non-local `Host` must 403, not serve data.
#[tokio::test]
async fn host_guard_rejects_non_local_host_on_get() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/mod/submissions")
                .header("host", "evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("oneshot must not error");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// A destructive POST write with a non-local `Host` must also 403 — the
/// guard covers writes, not just reads.
#[tokio::test]
async fn host_guard_rejects_non_local_host_on_post_delete() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let body = serde_json::json!({"pairs": [{"hash": "a".repeat(64), "tag": "creator:foo"}]});
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/mod/delete")
                .header("content-type", "application/json")
                .header("host", "evil.example")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .expect("oneshot must not error");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// Every accepted local-`Host` shape (bare loopback IP with a port,
/// `localhost` with no port, bracketed IPv6 `[::1]` with a port, and a
/// non-canonical `127.0.0.0/8` address — the whole range `mod_gate` accepts
/// as a bind address) must pass through to the handler.
#[tokio::test]
async fn host_guard_accepts_local_host_shapes() {
    for host in ["127.0.0.1:9821", "localhost", "[::1]:80", "127.0.0.2:9092"] {
        let store = RepoStore::open_in_memory().unwrap();
        let router = router_over(store);
        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/api/mod/submissions")
                    .header("host", host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("oneshot must not error");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "Host: {host} must be accepted"
        );
    }
}

/// A request with no `Host` header at all must 403 — real HTTP/1.1 clients
/// (browsers, `ureq`) always send one, so rejecting its absence is correct
/// production behavior, not an overly strict test artifact.
#[tokio::test]
async fn host_guard_rejects_missing_host() {
    let store = RepoStore::open_in_memory().unwrap();
    let router = router_over(store);
    let resp = router
        .oneshot(
            Request::builder()
                .uri("/api/mod/submissions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("oneshot must not error");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}
