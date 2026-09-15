//! End-to-end tests for the #292 push endpoints: the preview's counts, kinds
//! and ordering, the stream's frames, idempotence through the ledger, the tick
//! filter, origin persistence, and fail-fast on a dead repo.

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use naiad_core::{FileRecord, Tag, hash_bytes};
use naiad_daemon::plugins::{DaemonRegistry, RegistryHandle};
use naiad_daemon::{AppState, ThumbStore, app};
use naiad_db::Db;
use naiad_plugin_host::secrets::InMemorySecretStore;
use naiad_server::RepoStore;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn send(state: &AppState, req: Request<Body>) -> (StatusCode, Vec<u8>) {
    let resp = app(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn post(state: &AppState, uri: &str, body: Value) -> (StatusCode, Vec<u8>) {
    send(
        state,
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

async fn get(state: &AppState, uri: &str) -> (StatusCode, Vec<u8>) {
    send(
        state,
        Request::builder().uri(uri).body(Body::empty()).unwrap(),
    )
    .await
}

/// Every `data:` payload for one SSE event name, in stream order.
fn frames(body: &str, event: &str) -> Vec<Value> {
    let head = format!("event: {event}");
    let lines: Vec<&str> = body.lines().collect();
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if *l == head
            && let Some(data) = lines.get(i + 1).and_then(|d| d.strip_prefix("data:"))
        {
            out.push(serde_json::from_str(data.trim()).expect("SSE data is JSON"));
        }
    }
    out
}

/// Everything a push test needs, with every temp directory kept alive by the
/// struct rather than leaked with `std::mem::forget`.
struct Fx {
    state: AppState,
    /// BLAKE3 hex of the one library file.
    hex: String,
    /// "my tags" — manual, priority 1000.
    my_tags: i64,
    /// A plugin service with origin `wd14-tagger`, priority 2000 so it sorts
    /// FIRST in `local_services()`' attribution order (spec §6.2).
    plugin: i64,
    _dirs: Vec<tempfile::TempDir>,
}

/// Write a manifest declaring `generated = true` for origin `wd14-tagger`, so
/// the daemon's derived kind (§5.2) is really exercised rather than defaulting
/// to "scraped" against an empty registry. Discovery only *parses* the
/// manifest — nothing is spawned — so the `exec` need not exist.
fn install_generated_plugin(plugins_dir: &std::path::Path) {
    let dir = plugins_dir.join("wd14-tagger");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("plugin.toml"),
        r#"
[plugin]
id        = "wd14-tagger"
name      = "WD14 tagger"
version   = "1.0.0"
protocol  = 1
origin    = "wd14-tagger"
generated = true

[entry]
exec = ["python3", "entry.py"]

[capabilities]
tagger = true
"#,
    )
    .unwrap();
}

/// A daemon with one library file carrying two manual tags and one plugin tag,
/// and a registry that marks `wd14-tagger` generated.
///
/// `direct_url`: when `Some`, the repo is subscribed straight on the `Db`
/// (`add_shared_service`), bypassing `POST /api/repos`' caps handshake — the
/// only way to have a subscription pointing at a dead address
/// (`partial_pull_resume.rs:845` uses the same trick and says why). When
/// `None`, the caller subscribes over HTTP afterwards.
fn build_fx(direct_url: Option<&str>) -> Fx {
    let bytes: &[u8] = b"push-e2e-file";
    let hash = hash_bytes(bytes);

    // The Db is finished BEFORE AppState takes ownership of it — there is no
    // public accessor to reach back in afterwards, and adding one just for a
    // test would widen the daemon's API for no other caller.
    let db = Db::open_in_memory().unwrap();
    db.insert_file(
        &FileRecord::new(hash, "/lib/a.png".into(), bytes.len() as u64, None),
        1,
    )
    .unwrap();
    let file_id = db.file_id_by_hash(&hash).unwrap().unwrap();

    let my_tags = db.local_service_id().unwrap();
    let plugin = db
        .add_local_service("Plugin: wd14-tagger", Some("wd14-tagger"))
        .unwrap();
    // Attribution order is `priority DESC, id ASC`; pin the plugin above
    // "my tags" (priority 1000) so the preview's array order is deterministic.
    db.set_service_priority(plugin, 2000).unwrap();

    for t in ["character:samus", "series:metroid"] {
        let id = db.intern_tag(&Tag::parse(t).unwrap()).unwrap();
        db.add_mapping(file_id, id, my_tags).unwrap();
    }
    let auto = db
        .intern_tag(&Tag::parse("meta:autotagged").unwrap())
        .unwrap();
    db.add_mapping(file_id, auto, plugin).unwrap();

    if let Some(url) = direct_url {
        db.add_shared_service("ptr", url, None).unwrap();
    }

    let thumbs = tempfile::tempdir().unwrap();
    let keys = tempfile::tempdir().unwrap();
    let plugins = tempfile::tempdir().unwrap();
    install_generated_plugin(plugins.path());

    let registry = RegistryHandle::new(DaemonRegistry::load(
        plugins.path(),
        Arc::new(Mutex::new(Db::open_in_memory().unwrap())),
        Arc::new(InMemorySecretStore::new()),
    ));

    let state = AppState::new(
        db,
        ThumbStore::open(&thumbs.path().join("thumbs.db")).unwrap(),
        64,
    )
    .with_key_path(keys.path().join("naiad.key"))
    .with_plugin_registry(registry, plugins.path().to_path_buf());

    Fx {
        state,
        hex: hash.to_hex(),
        my_tags,
        plugin,
        _dirs: vec![thumbs, keys, plugins],
    }
}

/// The normal fixture: subscribe over HTTP so the caps handshake really runs.
async fn fixture(repo_url: &str) -> Fx {
    let fx = build_fx(None);
    let (s, _) = post(
        &fx.state,
        "/api/repos",
        json!({ "name": "ptr", "url": repo_url }),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "subscribe must succeed");
    fx
}

/// A subscription pointing at an address nothing is listening on.
fn fixture_unreachable(url: &str) -> Fx {
    build_fx(Some(url))
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_lists_local_services_with_kinds_and_counts() {
    let repo = naiad_test_support::spawn_test_repo(RepoStore::open_in_memory().unwrap());
    let fx = fixture(&format!("http://{}", repo.addr)).await;
    let (state, hex, my_tags, plugin) = (fx.state.clone(), fx.hex.clone(), fx.my_tags, fx.plugin);

    let (s, body) = post(
        &state,
        "/api/repos/push/preview",
        json!({ "repo": "ptr", "hashes": [hex] }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let p: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(p["repo"], "ptr");
    assert_eq!(p["files"], 1);
    assert_eq!(p["skipped_files"], 0);

    let svcs = p["services"].as_array().unwrap();
    assert_eq!(svcs.len(), 2);
    // §6.2: attribution order, `priority DESC, id ASC`. The fixture pins the
    // plugin at 2000 and "my tags" is the seeded 1000, so the list must read
    // plugin-first — "who wins what", top-down. Asserted on the array, not
    // via `.find`, because the ordering IS the contract.
    assert_eq!(
        svcs.iter()
            .map(|s| s["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        vec![plugin, my_tags],
        "services come back in attribution order: {p}"
    );

    let manual = svcs.iter().find(|s| s["id"] == my_tags).unwrap();
    assert_eq!(manual["kind"], "manual");
    assert_eq!(manual["mappings"], 2);
    assert_eq!(manual["pushed"], 0);
    assert_eq!(manual["selected"], true, "manual is ticked by default (D4)");
    assert!(manual.get("origin").is_none(), "manual omits origin");

    // The registry loaded a manifest declaring `generated = true` for this
    // origin, so §5.2's derived kind must say so — and D4 must leave it
    // unticked. This is the ONLY place the daemon's own generated path is
    // proven; the dialog's vitest asserts a hand-built fixture.
    let plug = svcs.iter().find(|s| s["id"] == plugin).unwrap();
    assert_eq!(plug["kind"], "generated");
    assert_eq!(plug["origin"], "wd14-tagger");
    assert_eq!(plug["mappings"], 1);
    assert_eq!(
        plug["selected"], false,
        "a generated service is opt-in, never ticked by default (D4): {plug}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_reports_unresolvable_hashes() {
    let repo = naiad_test_support::spawn_test_repo(RepoStore::open_in_memory().unwrap());
    let fx = fixture(&format!("http://{}", repo.addr)).await;
    let (state, hex) = (fx.state.clone(), fx.hex.clone());
    let ghost = "b".repeat(64);

    let (s, body) = post(
        &state,
        "/api/repos/push/preview",
        json!({ "repo": "ptr", "hashes": [hex, ghost] }),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "an unknown hash must not fail the request"
    );
    let p: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(p["files"], 1);
    assert_eq!(p["skipped_files"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn push_stream_sends_every_row_and_records_the_ledger() {
    let repo = naiad_test_support::spawn_test_repo(RepoStore::open_in_memory().unwrap());
    let fx = fixture(&format!("http://{}", repo.addr)).await;
    let (state, hex, my_tags, plugin) = (fx.state.clone(), fx.hex.clone(), fx.my_tags, fx.plugin);

    let (s, body) = post(
        &state,
        "/api/repos/push/stream",
        json!({ "repo": "ptr", "hashes": [hex], "services": [my_tags, plugin] }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();

    let conn = frames(&text, "connecting");
    assert_eq!(conn.len(), 1, "connecting fires once: {text}");
    assert_eq!(conn[0]["rows_total"], 3);
    assert_eq!(conn[0]["skipped"], 0);
    assert!(
        !frames(&text, "progress").is_empty(),
        "at least one progress frame"
    );
    let sum = frames(&text, "summary");
    assert_eq!(sum.len(), 1);
    assert_eq!(sum[0]["pushed"], 3);
    assert_eq!(sum[0]["failed"], 0);
    assert!(
        !text.contains("event: error"),
        "a clean push emits no error frame"
    );

    // The ledger is visible through the preview's `pushed` counts.
    let (_, body) = post(
        &state,
        "/api/repos/push/preview",
        json!({ "repo": "ptr", "hashes": [hex] }),
    )
    .await;
    let p: Value = serde_json::from_slice(&body).unwrap();
    let total_pushed: u64 = p["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["pushed"].as_u64().unwrap())
        .sum();
    assert_eq!(total_pushed, 3, "every sent row is in the ledger");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_push_of_the_same_selection_sends_nothing() {
    let repo = naiad_test_support::spawn_test_repo(RepoStore::open_in_memory().unwrap());
    let fx = fixture(&format!("http://{}", repo.addr)).await;
    let (state, hex, my_tags, plugin) = (fx.state.clone(), fx.hex.clone(), fx.my_tags, fx.plugin);
    let req = json!({ "repo": "ptr", "hashes": [hex], "services": [my_tags, plugin] });

    let (_, _) = post(&state, "/api/repos/push/stream", req.clone()).await;
    let (s, body) = post(&state, "/api/repos/push/stream", req).await;
    assert_eq!(s, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();

    // G3, the core idempotence claim: the ledger, not the network.
    assert_eq!(frames(&text, "connecting")[0]["rows_total"], 0);
    let sum = &frames(&text, "summary")[0];
    assert_eq!(sum["pushed"], 0);
    assert_eq!(sum["skipped"], 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn unticked_services_are_not_pushed() {
    let repo = naiad_test_support::spawn_test_repo(RepoStore::open_in_memory().unwrap());
    let fx = fixture(&format!("http://{}", repo.addr)).await;
    let (state, hex, my_tags) = (fx.state.clone(), fx.hex.clone(), fx.my_tags);

    let (s, body) = post(
        &state,
        "/api/repos/push/stream",
        json!({ "repo": "ptr", "hashes": [hex], "services": [my_tags] }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();
    assert_eq!(frames(&text, "summary")[0]["pushed"], 2);

    // Pull everything back: the generated tag must not be upstream.
    let (s, _) = post(&state, "/api/repos/pull", json!({ "name": "ptr" })).await;
    assert_eq!(s, StatusCode::OK);
    let (_, body) = get(&state, &format!("/api/tags/detailed?file={hex}")).await;
    let rows: Vec<Value> = serde_json::from_slice(&body).unwrap();
    let auto = rows.iter().find(|t| t["tag"] == "meta:autotagged").unwrap();
    assert_eq!(
        auto["presence"], "local",
        "an unticked service's tag never left the machine"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pushed_tags_come_back_with_their_origin() {
    let repo = naiad_test_support::spawn_test_repo(RepoStore::open_in_memory().unwrap());
    let fx = fixture(&format!("http://{}", repo.addr)).await;
    let (state, hex, my_tags, plugin) = (fx.state.clone(), fx.hex.clone(), fx.my_tags, fx.plugin);

    let (s, _) = post(
        &state,
        "/api/repos/push/stream",
        json!({ "repo": "ptr", "hashes": [hex], "services": [my_tags, plugin] }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = post(&state, "/api/repos/pull", json!({ "name": "ptr" })).await;
    assert_eq!(s, StatusCode::OK);

    let (_, body) = get(&state, &format!("/api/tags/detailed?file={hex}")).await;
    let rows: Vec<Value> = serde_json::from_slice(&body).unwrap();
    // INTENT: origin persists through the upload, at bulk scale.
    let auto = rows.iter().find(|t| t["tag"] == "meta:autotagged").unwrap();
    assert_eq!(auto["origin"], "wd14-tagger");
    let manual = rows.iter().find(|t| t["tag"] == "character:samus").unwrap();
    assert!(
        manual.get("origin").is_none(),
        "a manual tag publishes as manual: {manual}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_repo_fails_before_connecting() {
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", dead.local_addr().unwrap());
    drop(dead);
    let fx = fixture_unreachable(&url);
    let (state, hex, my_tags) = (fx.state.clone(), fx.hex.clone(), fx.my_tags);

    let (s, body) = post(
        &state,
        "/api/repos/push/stream",
        json!({ "repo": "ptr", "hashes": [hex], "services": [my_tags] }),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "SSE always answers 200; the failure is a frame"
    );
    let text = String::from_utf8(body).unwrap();
    assert!(
        !text.contains("event: connecting"),
        "a dead repo must fail before connecting: {text}"
    );
    let err = frames(&text, "error");
    assert_eq!(err.len(), 1);
    let msg = err[0]["message"].as_str().unwrap();
    assert!(
        msg.contains("Couldn't reach ptr"),
        "the user-facing sentence, not the anyhow chain: {msg}"
    );

    // Nothing reached the ledger.
    let (_, body) = post(
        &state,
        "/api/repos/push/preview",
        json!({ "repo": "ptr", "hashes": [hex] }),
    )
    .await;
    let p: Value = serde_json::from_slice(&body).unwrap();
    let pushed: u64 = p["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["pushed"].as_u64().unwrap())
        .sum();
    assert_eq!(pushed, 0);
}
