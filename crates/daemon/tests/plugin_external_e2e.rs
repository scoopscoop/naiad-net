//! In-process HTTP E2E tests for the **external** plugin path (M5 / M7).
//!
//! These drive the daemon HTTP surface against the in-repo Python fixture
//! plugin (`crates/plugin-host/testdata/fixture`), copied into a temp plugins
//! directory so the run is hermetic. They assert:
//!
//! - `GET /api/plugins` enumerates the discovered external with `kind =
//!   "external"` and its manifest capabilities (deferred in M3 and again in
//!   M5 — landed here);
//! - `POST /api/plugins/reload` re-scans without dropping the external;
//! - the full `tags_for → apply → origin-in-DB` chain: an `apply = true`
//!   lookup stamps `mappings.origin_id`, provable through the real
//!   `system:origin=<name>` consume-side search path (#165), which keys on
//!   `mappings.origin_id`;
//! - `POST /api/source/import` drives the fixture's `bulk_import`, which
//!   emits one mapping batch and one relation (sibling) batch; the response
//!   must report `siblings ≥ 1` and `parents = 0` (M7 carry-over: the
//!   docstring previously mentioned relations but the assertions were absent).
//!
//! All tests are gated on `python3` availability (like the other fixture-driven
//! tests) and skip cleanly when it is absent, matching the cross-platform CI
//! policy in the design doc.
//!
//! Uses `tower::ServiceExt::oneshot` — no socket is bound.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use naiad_core::FileRecord;
use naiad_daemon::plugins::{DaemonRegistry, RegistryHandle};
use naiad_daemon::{AppState, ThumbStore, app};
use naiad_db::Db;
use naiad_plugin_host::secrets::InMemorySecretStore;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

/// The well-known SHA-256 the fixture's `tags_for` keys its canned tag set to.
const FIXTURE_SHA_HEX: &str = "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899";

/// True when a working Python 3 is resolvable; the fixture is a Python
/// entrypoint, so the whole suite skips without it.
fn python3_available() -> bool {
    // Verified probe: on Windows a bare `python3` spawn check passes on the
    // Store alias stub and every fixture then fails.
    naiad_plugin_host::runtime::python_available()
}

/// Copy the in-repo fixture plugin into `<plugins_dir>/fixture/` so discovery
/// (which scans subdirs for a `plugin.toml` whose dir name equals the id) finds
/// it, without the daemon ever writing into the source tree.
fn install_fixture(plugins_dir: &std::path::Path) {
    let src =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin-host/testdata/fixture");
    let dst = plugins_dir.join("fixture");
    std::fs::create_dir_all(&dst).unwrap();
    for name in ["plugin.toml", "entry.py"] {
        std::fs::copy(src.join(name), dst.join(name)).unwrap();
    }
}

/// Seed a file into the naiad DB and set its sha256 to the fixture's key, so a
/// `tags_for` on its BLAKE3 returns the canned tag set. Returns the BLAKE3 hex.
fn seed_fixture_file(db: &Db) -> String {
    let (blake, _) = naiad_core::hash_reader_dual(&b"external-plugin-e2e"[..]).unwrap();
    let rec = FileRecord::new(blake, std::path::PathBuf::from("e2e.jpg"), 19, None);
    db.insert_file(&rec, 1).unwrap();
    let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();
    db.set_sha256(file_id, FIXTURE_SHA_HEX).unwrap();
    blake.to_hex()
}

/// Build an `AppState` with a real `DaemonRegistry` pointed at `plugins_dir`.
///
/// The registry's own DB/secret-store back the per-plugin settings resolver
/// only; the fixture declares no settings, so a throwaway in-memory DB and an
/// in-memory secret store are sufficient. The apply path writes to the seeded
/// `db` passed here (the handler threads `state.db`, not the registry's DB).
fn make_state_with_registry(
    db: Db,
    plugins_dir: &std::path::Path,
) -> (AppState, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let store = ThumbStore::open(&tmp.path().join("thumbs.db")).unwrap();

    let resolver_db = Arc::new(Mutex::new(Db::open_in_memory().unwrap()));
    let secret_store = Arc::new(InMemorySecretStore::new());
    let registry =
        RegistryHandle::new(DaemonRegistry::load(plugins_dir, resolver_db, secret_store));

    let state = AppState::new(db, store, 64)
        .with_settings_path(tmp.path().join("naiad.toml"))
        .with_plugin_registry(registry, plugins_dir.to_path_buf());
    (state, tmp)
}

async fn send(state: &AppState, req: Request<Body>) -> (StatusCode, Vec<u8>) {
    let resp = app(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn get(state: &AppState, uri: &str) -> (StatusCode, Vec<u8>) {
    send(
        state,
        Request::builder().uri(uri).body(Body::empty()).unwrap(),
    )
    .await
}

async fn post(state: &AppState, uri: &str, body: Value) -> (StatusCode, Vec<u8>) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(state, req).await
}

fn json_of(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("response is valid JSON")
}

/// `GET /api/plugins` lists the discovered external fixture with `kind` =
/// `"external"` alongside the compiled-in Hydrus plugin, and `POST
/// /api/plugins/reload` re-scans without dropping it.
#[tokio::test]
async fn external_plugin_appears_in_list_and_survives_reload() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let plugins_dir = tempfile::tempdir().unwrap();
    install_fixture(plugins_dir.path());
    let db = Db::open_in_memory().unwrap();
    let (state, _tmp) = make_state_with_registry(db, plugins_dir.path());

    // The fixture must be enumerated as an external plugin.
    let (status, body) = get(&state, "/api/plugins").await;
    assert_eq!(status, StatusCode::OK);
    let plugins = json_of(&body);
    let plugins = plugins.as_array().unwrap();
    let fixture = plugins
        .iter()
        .find(|p| p["id"] == "fixture")
        .expect("fixture plugin must be listed");
    assert_eq!(
        fixture["kind"], "external",
        "fixture must report kind=external"
    );
    assert_eq!(fixture["tagger"], true);
    assert_eq!(fixture["processor"], true);
    assert_eq!(fixture["source"], true);
    // The compiled-in Hydrus plugin is still present and reports kind=builtin.
    let hydrus = plugins
        .iter()
        .find(|p| p["id"] == "hydrus")
        .expect("hydrus must still be listed");
    assert_eq!(hydrus["kind"], "builtin");

    // Reload re-scans the same dir; the fixture must still be present after.
    let (status, _) = post(&state, "/api/plugins/reload", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = get(&state, "/api/plugins").await;
    assert_eq!(status, StatusCode::OK);
    let plugins = json_of(&body);
    assert!(
        plugins
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "fixture"),
        "fixture must survive a reload"
    );
}

/// The full external tagger chain: `tags_for` over the pipe, `apply = true`
/// stamps `mappings.origin_id`, and the origin is provable through the real
/// `system:origin=fixture` search (which keys on `mappings.origin_id`).
#[tokio::test]
async fn external_tagger_apply_stamps_origin_in_db() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let plugins_dir = tempfile::tempdir().unwrap();
    install_fixture(plugins_dir.path());
    let db = Db::open_in_memory().unwrap();
    let blake3_hex = seed_fixture_file(&db);
    let (state, _tmp) = make_state_with_registry(db, plugins_dir.path());

    // Before apply: no raw tags.
    let (s, body) = get(&state, &format!("/api/tags?file={blake3_hex}&raw=true")).await;
    assert_eq!(s, StatusCode::OK);
    let before: Vec<String> = serde_json::from_slice(&body).unwrap();
    assert!(before.is_empty(), "no tags before apply, got {before:?}");

    // Lookup + apply via the external fixture plugin.
    let (s, body) = post(
        &state,
        "/api/tagger/lookup",
        json!({
            "plugin_id": "fixture",
            "files": [blake3_hex],
            "apply": true
        }),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "external apply lookup failed: {}",
        String::from_utf8_lossy(&body)
    );
    let mut applied: Vec<String> = json_of(&body)[0]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    applied.sort();
    assert_eq!(
        applied,
        vec!["character:test".to_string(), "meta:fixture".to_string()],
        "fixture returns its canned tag set for the well-known sha"
    );

    // The tags are stored on the file.
    let (s, body) = get(&state, &format!("/api/tags?file={blake3_hex}&raw=true")).await;
    assert_eq!(s, StatusCode::OK);
    let mut stored: Vec<String> = serde_json::from_slice(&body).unwrap();
    stored.sort();
    assert_eq!(stored, applied, "applied tags must be stored on the file");

    // Origin stamping: `system:origin=fixture` matches the file — this search
    // keys on `mappings.origin_id`, so a hit proves origin_id was stamped on
    // INSERT (not merely the service origin column).
    let (s, body) = get(&state, "/api/search?q=system:origin%3Dfixture").await;
    assert_eq!(
        s,
        StatusCode::OK,
        "origin search failed: {}",
        String::from_utf8_lossy(&body)
    );
    let hits = json_of(&body);
    let hits = hits.as_array().unwrap();
    assert!(
        hits.iter().any(|f| f["hash"] == blake3_hex),
        "system:origin=fixture must match the tagged file (origin_id stamped), got {hits:?}"
    );

    // A different origin must NOT match — proves the stamp is the real origin.
    let (s, body) = get(&state, "/api/search?q=system:origin%3Dhydrus").await;
    assert_eq!(s, StatusCode::OK);
    let miss = json_of(&body);
    assert!(
        !miss
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["hash"] == blake3_hex),
        "the fixture-tagged file must not carry a hydrus origin"
    );
}

/// An unknown plugin id is a clean client error (not a 500).
#[tokio::test]
async fn unknown_plugin_id_is_clean_error() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let plugins_dir = tempfile::tempdir().unwrap();
    install_fixture(plugins_dir.path());
    let db = Db::open_in_memory().unwrap();
    let blake3_hex = seed_fixture_file(&db);
    let (state, _tmp) = make_state_with_registry(db, plugins_dir.path());

    let (s, _body) = post(
        &state,
        "/api/tagger/lookup",
        json!({
            "plugin_id": "does-not-exist",
            "files": [blake3_hex],
            "apply": false
        }),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::BAD_REQUEST,
        "unknown plugin id must be a 4xx client error, never a 500"
    );
    assert_ne!(s, StatusCode::INTERNAL_SERVER_ERROR);
}

/// Bulk import via `POST /api/source/import` drives the fixture's
/// `bulk_import` path end-to-end and asserts that sibling relations are
/// counted in the response.
///
/// The fixture plugin emits:
///   - 1 mapping batch  (`character:test` for the well-known sha256)
///   - 1 relation batch (sibling: `test` → `character:test`)
///   - 1 progress notification
///   - terminal result: `{mappings: 1, siblings: 1, parents: 0}`
///
/// The HTTP response must reflect non-zero `siblings` and zero `parents`,
/// proving the Source path threads relation records through the `BatchSink`
/// and into the DB, not just mappings.
#[tokio::test]
async fn bulk_import_e2e_asserts_siblings_and_parents() {
    if !python3_available() {
        eprintln!("skipping: python3 not available");
        return;
    }
    let plugins_dir = tempfile::tempdir().unwrap();
    install_fixture(plugins_dir.path());
    let db = Db::open_in_memory().unwrap();
    let (state, _tmp) = make_state_with_registry(db, plugins_dir.path());

    let (s, body) = post(
        &state,
        "/api/source/import",
        json!({"plugin_id": "fixture"}),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "bulk import must succeed: {}",
        String::from_utf8_lossy(&body)
    );

    let summary = json_of(&body);

    // The fixture emits 1 sibling relation and 0 parents. Verify that the
    // relation counts are correctly threaded through the Source → BatchSink →
    // DB → SourceImportSummary path, not just the mapping count.
    let siblings = summary["siblings"].as_u64().unwrap_or(0);
    let parents = summary["parents"].as_u64().unwrap_or(0);
    assert!(
        siblings >= 1,
        "bulk import must report at least 1 sibling (fixture emits one), got: {summary}"
    );
    assert_eq!(
        parents, 0,
        "fixture emits no parent relations, expected 0 parents, got: {summary}"
    );
}
