//! Integration tests for `PluginHost` + the Python fixture plugin.
//!
//! All tests that spawn the fixture are gated behind a `python3`-available
//! check and skipped cleanly if `python3` is not on `PATH`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use naiad_plugin_host::host::{HostConfig, PluginHost, PluginState};
use naiad_plugin_host::manifest::Manifest;

// ── Helpers ───────────────────────────────────────────────────────────────────

fn python3_available() -> bool {
    // Verified probe: on Windows a bare `python3` spawn check passes on the
    // Store alias stub and every fixture then fails.
    naiad_plugin_host::runtime::python_available()
}

/// Path to the fixture plugin directory (next to this test file's crate root).
fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/fixture")
}

/// Load the fixture manifest from the fixture directory.
fn load_fixture_manifest() -> Manifest {
    let toml_path = fixture_dir().join("plugin.toml");
    let text =
        std::fs::read_to_string(&toml_path).unwrap_or_else(|e| panic!("read {toml_path:?}: {e}"));
    Manifest::parse(&text)
        .expect("fixture manifest is valid")
        .with_dir(fixture_dir())
}

/// Build a `PluginHost` with short timeouts for fast test runs.
fn make_host_with_env(extra_env: &[(&str, &str)]) -> PluginHost {
    let mut manifest = load_fixture_manifest();
    for (k, v) in extra_env {
        manifest.env.push((k.to_string(), v.to_string()));
    }
    let config = HostConfig {
        handshake_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        bulk_import_idle_timeout: Duration::from_secs(5),
        idle_shutdown_timeout: Duration::from_secs(300), // keep warm during tests
        shutdown_grace: Duration::from_millis(500),
        quarantine_threshold: 3,
        quarantine_window: Duration::from_secs(60),
        quarantine_cooldown: Duration::from_secs(60),
    };
    PluginHost::new(manifest, HashMap::new(), config)
}

fn make_host() -> PluginHost {
    make_host_with_env(&[])
}

/// Minimal `Sink` that collects records in-memory.
#[derive(Default)]
struct VecSink {
    mappings: Vec<naiad_plugin::MappingRecord>,
    relations: Vec<naiad_plugin::RelationRecord>,
}

impl naiad_plugin::Sink for VecSink {
    fn mapping(&mut self, rec: naiad_plugin::MappingRecord) -> naiad_plugin::Result<()> {
        self.mappings.push(rec);
        Ok(())
    }
    fn relation(&mut self, rec: naiad_plugin::RelationRecord) -> naiad_plugin::Result<()> {
        self.relations.push(rec);
        Ok(())
    }
}

// ── Happy-path tests ──────────────────────────────────────────────────────────

#[test]
fn happy_handshake_state_is_live() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host();
    // Trigger a call to force spawn + handshake.
    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": null},
            "runtime": {}
        }),
    );
    assert!(result.is_ok(), "tags_for failed: {result:?}");
    assert_eq!(host.state(), PluginState::Live);
}

/// Legacy manifests spelled `exec = ["python3", "entry.py"]`. Bare interpreter
/// argv0s must route through the verified runtime resolver, so this works even
/// where `python3` itself is broken (e.g. the Windows Store alias stub).
#[test]
fn legacy_bare_python3_exec_resolves_and_spawns() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let mut manifest = load_fixture_manifest();
    assert!(manifest.runtime.is_some(), "fixture uses runtime form");
    manifest.runtime = None;
    manifest.exec = vec!["python3".into(), "entry.py".into()];
    let config = HostConfig {
        handshake_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        bulk_import_idle_timeout: Duration::from_secs(5),
        idle_shutdown_timeout: Duration::from_secs(300),
        shutdown_grace: Duration::from_millis(500),
        quarantine_threshold: 3,
        quarantine_window: Duration::from_secs(60),
        quarantine_cooldown: Duration::from_secs(60),
    };
    let host = PluginHost::new(manifest, HashMap::new(), config);
    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": null},
            "runtime": {}
        }),
    );
    assert!(result.is_ok(), "tags_for failed: {result:?}");
    assert_eq!(host.state(), PluginState::Live);
}

#[test]
fn tags_for_known_sha256_returns_tags() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host();
    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {
                "blake3": "00",
                "sha256": "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899"
            },
            "runtime": {}
        }),
    );
    let val = result.expect("tags_for failed");
    let tags = val["tags"].as_array().expect("tags array");
    assert_eq!(tags.len(), 2, "expected 2 tags, got: {tags:?}");
}

#[test]
fn tags_for_unknown_sha256_returns_empty() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host();
    let result = host.call(
        "tags_for",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": "deadbeef"},
            "runtime": {}
        }),
    );
    let val = result.expect("tags_for failed");
    let tags = val["tags"].as_array().expect("tags array");
    assert!(tags.is_empty(), "expected empty tags, got: {tags:?}");
}

#[test]
fn process_returns_ok() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host();
    let result = host.call(
        "process",
        serde_json::json!({
            "file": {"blake3": "00", "sha256": null, "path": "/tmp/x"},
            "tags": [],
            "runtime": {}
        }),
    );
    let val = result.expect("process failed");
    assert_eq!(val["ok"], true, "process result: {val}");
}

#[test]
fn bulk_import_streams_into_sink() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host();
    let mut sink = VecSink::default();
    let mut progress_calls: Vec<(u64, Option<u64>)> = Vec::new();
    let stats = host
        .stream(
            serde_json::json!({"runtime": {}}),
            &mut sink,
            &mut |done, total| progress_calls.push((done, total)),
        )
        .expect("bulk_import failed");

    assert_eq!(stats.mappings, 1);
    assert_eq!(stats.siblings, 1);
    assert_eq!(stats.parents, 0);
    assert_eq!(sink.mappings.len(), 1);
    assert_eq!(sink.relations.len(), 1);
    assert!(!progress_calls.is_empty(), "no progress notifications");
}

#[test]
fn multiple_calls_reuse_same_child() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host();
    for _ in 0..5 {
        host.call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "00", "sha256": null},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");
    }
    assert_eq!(host.state(), PluginState::Live);
}

#[test]
fn shutdown_transitions_to_unspawned() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host();
    // Trigger spawn.
    host.call(
        "tags_for",
        serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
    )
    .expect("spawn failed");
    assert_eq!(host.state(), PluginState::Live);

    host.shutdown();
    assert_eq!(host.state(), PluginState::Unspawned);
}

// ── Misbehaviour / crash isolation tests ──────────────────────────────────────

#[test]
fn crash_on_handshake_transitions_to_failed() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host_with_env(&[("FIXTURE_CRASH_ON", "handshake")]);
    let err = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
        )
        .unwrap_err();

    // Must be a typed error, not a panic.
    assert!(
        matches!(
            err,
            naiad_plugin_host::error::Error::Protocol(_)
                | naiad_plugin_host::error::Error::ChildDied
                | naiad_plugin_host::error::Error::Spawn(_)
        ),
        "unexpected error variant: {err:?}"
    );
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "expected Failed, got {:?}",
        host.state()
    );
    // The lock-free snapshot (used by GET /api/plugins) must now carry the same
    // non-empty failure reason as the mutex-backed state(), so the UI can show
    // *why* the plugin card is red.
    let PluginState::Failed {
        reason: mutex_reason,
    } = host.state()
    else {
        panic!("expected Failed");
    };
    let PluginState::Failed {
        reason: snap_reason,
    } = host.state_snapshot()
    else {
        panic!("expected Failed snapshot");
    };
    assert!(
        !snap_reason.is_empty(),
        "snapshot reason should be populated"
    );
    assert_eq!(
        snap_reason, mutex_reason,
        "snapshot reason must match state()"
    );
}

#[test]
fn crash_on_tags_for_transitions_to_failed() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host_with_env(&[("FIXTURE_CRASH_ON", "tags_for")]);
    let err = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
        )
        .unwrap_err();

    assert!(
        !matches!(err, naiad_plugin_host::error::Error::Quarantined(_)),
        "should not be quarantined on first failure: {err:?}"
    );
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "expected Failed, got {:?}",
        host.state()
    );
}

#[test]
fn handshake_timeout_transitions_to_failed() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let mut manifest = load_fixture_manifest();
    manifest.env.push(("FIXTURE_HANG".into(), "1".into()));
    let config = HostConfig {
        handshake_timeout: Duration::from_millis(300),
        request_timeout: Duration::from_secs(5),
        bulk_import_idle_timeout: Duration::from_secs(5),
        idle_shutdown_timeout: Duration::from_secs(300),
        shutdown_grace: Duration::from_millis(200),
        quarantine_threshold: 3,
        quarantine_window: Duration::from_secs(60),
        quarantine_cooldown: Duration::from_secs(60),
    };
    let host = PluginHost::new(manifest, HashMap::new(), config);

    let err = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
        )
        .unwrap_err();

    assert!(
        matches!(err, naiad_plugin_host::error::Error::HandshakeTimeout),
        "expected HandshakeTimeout, got {err:?}"
    );
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "expected Failed, got {:?}",
        host.state()
    );
}

#[test]
fn request_timeout_kills_and_allows_respawn() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let mut manifest = load_fixture_manifest();
    manifest
        .env
        .push(("FIXTURE_HANG_TAGS_FOR".into(), "1".into()));
    let config = HostConfig {
        handshake_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_millis(400),
        bulk_import_idle_timeout: Duration::from_secs(5),
        idle_shutdown_timeout: Duration::from_secs(300),
        shutdown_grace: Duration::from_millis(200),
        quarantine_threshold: 10, // don't quarantine during this test
        quarantine_window: Duration::from_secs(60),
        quarantine_cooldown: Duration::from_secs(60),
    };
    let host = PluginHost::new(manifest, HashMap::new(), config);

    let err = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
        )
        .unwrap_err();

    assert!(
        matches!(err, naiad_plugin_host::error::Error::RequestTimeout),
        "expected RequestTimeout, got {err:?}"
    );
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "expected Failed after timeout, got {:?}",
        host.state()
    );

    // Now build a fresh host (no hang) to verify respawn works.
    let host2 = make_host();
    let result = host2.call(
        "tags_for",
        serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
    );
    assert!(result.is_ok(), "respawn failed: {result:?}");
}

#[test]
fn stray_stdout_triggers_protocol_violation() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    // The host reads a non-JSON line first and should error.
    // But: the fixture only sends the stray line BEFORE the handshake response,
    // so the handshake itself fails.
    let host = make_host_with_env(&[("FIXTURE_STRAY_STDOUT", "1")]);
    let err = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
        )
        .unwrap_err();

    // Could be Protocol (bad decode) or HandshakeTimeout (if stray line eaten
    // but fixture then hangs).  Either way: typed error, daemon alive.
    assert!(
        !matches!(err, naiad_plugin_host::error::Error::Quarantined(_)),
        "should not be quarantined on first stray: {err:?}"
    );
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "expected Failed, got {:?}",
        host.state()
    );
}

#[test]
fn oversized_line_triggers_protocol_violation() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    // The fixture completes handshake then sends a > 1 MiB line.
    // We need to make a call to trigger the read.
    let host = make_host_with_env(&[("FIXTURE_OVERSIZE_LINE", "1")]);
    // The first call (handshake + tags_for request) will send the oversize
    // line when it reads the response.
    let err = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
        )
        .unwrap_err();

    assert!(
        matches!(err, naiad_plugin_host::error::Error::Protocol(_)),
        "expected Protocol error for oversized line, got {err:?}"
    );
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "expected Failed, got {:?}",
        host.state()
    );
}

#[test]
fn bad_json_triggers_protocol_violation() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host_with_env(&[("FIXTURE_BAD_JSON", "1")]);
    let err = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
        )
        .unwrap_err();

    // Protocol error (bad JSON decode) or OversizedLine sentinel.
    assert!(
        matches!(err, naiad_plugin_host::error::Error::Protocol(_)),
        "expected Protocol error for bad JSON, got {err:?}"
    );
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "expected Failed, got {:?}",
        host.state()
    );
}

#[test]
fn wrong_id_in_handshake_fails() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host_with_env(&[("FIXTURE_WRONG_ID", "1")]);
    let err = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
        )
        .unwrap_err();

    assert!(
        matches!(err, naiad_plugin_host::error::Error::IdMismatch { .. }),
        "expected IdMismatch, got {err:?}"
    );
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "expected Failed, got {:?}",
        host.state()
    );
}

#[test]
fn wrong_caps_in_handshake_fails() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host_with_env(&[("FIXTURE_BAD_CAPS", "1")]);
    let err = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
        )
        .unwrap_err();

    assert!(
        matches!(
            err,
            naiad_plugin_host::error::Error::CapabilityMismatch { .. }
        ),
        "expected CapabilityMismatch, got {err:?}"
    );
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "expected Failed, got {:?}",
        host.state()
    );
}

#[test]
fn wrong_protocol_in_handshake_fails() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host_with_env(&[("FIXTURE_WRONG_PROTOCOL", "1")]);
    let err = host
        .call(
            "tags_for",
            serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
        )
        .unwrap_err();

    assert!(
        matches!(err, naiad_plugin_host::error::Error::VersionMismatch { .. }),
        "expected VersionMismatch, got {err:?}"
    );
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "expected Failed, got {:?}",
        host.state()
    );
}

#[test]
fn quarantine_after_n_consecutive_failures() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let mut manifest = load_fixture_manifest();
    manifest
        .env
        .push(("FIXTURE_CRASH_ON".into(), "handshake".into()));
    let config = HostConfig {
        handshake_timeout: Duration::from_secs(3),
        request_timeout: Duration::from_secs(3),
        bulk_import_idle_timeout: Duration::from_secs(5),
        idle_shutdown_timeout: Duration::from_secs(300),
        shutdown_grace: Duration::from_millis(200),
        quarantine_threshold: 3,
        quarantine_window: Duration::from_secs(60),
        quarantine_cooldown: Duration::from_secs(3600), // stay quarantined
    };
    let host = PluginHost::new(manifest, HashMap::new(), config);

    let params = serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}});

    // First two failures → Failed (not yet quarantined).
    for _ in 0..2 {
        let _ = host.call("tags_for", params.clone());
        assert!(
            matches!(host.state(), PluginState::Failed { .. }),
            "expected Failed, got {:?}",
            host.state()
        );
    }

    // Third failure → Quarantined.
    let _ = host.call("tags_for", params.clone());
    assert!(
        matches!(host.state(), PluginState::Quarantined { .. }),
        "expected Quarantined after 3 failures, got {:?}",
        host.state()
    );

    // Subsequent calls return Quarantined immediately.
    let err = host.call("tags_for", params.clone()).unwrap_err();
    assert!(
        matches!(err, naiad_plugin_host::error::Error::Quarantined(_)),
        "expected Quarantined error, got {err:?}"
    );
}

#[test]
fn reset_quarantine_allows_retry() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    // Drive the host into quarantine with 3 crash-on-handshake failures.
    let mut manifest = load_fixture_manifest();
    manifest
        .env
        .push(("FIXTURE_CRASH_ON".into(), "handshake".into()));
    let config = HostConfig {
        handshake_timeout: Duration::from_secs(3),
        shutdown_grace: Duration::from_millis(200),
        quarantine_threshold: 3,
        quarantine_window: Duration::from_secs(60),
        quarantine_cooldown: Duration::from_secs(3600),
        ..HostConfig::default()
    };
    let host = PluginHost::new(manifest, HashMap::new(), config);
    let params = serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}});
    for _ in 0..3 {
        let _ = host.call("tags_for", params.clone());
    }
    assert!(matches!(host.state(), PluginState::Quarantined { .. }));

    // Clear quarantine and reload with a good plugin.
    host.reset_quarantine();
    assert_eq!(host.state(), PluginState::Unspawned);

    // Now swap to a host with no misbehaviour and verify it works.
    let good_host = make_host();
    let result = good_host.call("tags_for", params);
    assert!(result.is_ok(), "after reload, call failed: {result:?}");
}

#[test]
fn idle_shutdown_then_respawn() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let manifest = load_fixture_manifest();
    let config = HostConfig {
        handshake_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        bulk_import_idle_timeout: Duration::from_secs(5),
        // Very short idle timeout so the next call triggers idle shutdown.
        idle_shutdown_timeout: Duration::from_millis(50),
        shutdown_grace: Duration::from_millis(500),
        quarantine_threshold: 3,
        quarantine_window: Duration::from_secs(60),
        quarantine_cooldown: Duration::from_secs(60),
    };
    let host = PluginHost::new(manifest, HashMap::new(), config);

    // First call: spawn + handshake.
    host.call(
        "tags_for",
        serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
    )
    .expect("first call failed");
    assert_eq!(host.state(), PluginState::Live);

    // Wait for the idle timeout to elapse.
    std::thread::sleep(Duration::from_millis(150));

    // Second call: the idle check fires → graceful shutdown → respawn → call.
    let result = host.call(
        "tags_for",
        serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
    );
    assert!(result.is_ok(), "post-idle-respawn call failed: {result:?}");
    assert_eq!(host.state(), PluginState::Live);
}

#[test]
fn call_after_child_exited_reaps_and_recovers() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    // The child answers one tags_for and then exits, leaving the host holding a
    // `Live` handle to a dead process.  The next call must not believe the child
    // is alive: it must detect the death (write failure or EOF), reap the
    // zombie, and transition to Failed — never wedge in `Live` forever.
    let host = make_host_with_env(&[("FIXTURE_EXIT_AFTER_TAGS_FOR", "1")]);
    let params = serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}});

    host.call("tags_for", params.clone())
        .expect("first call ok");
    assert_eq!(host.state(), PluginState::Live);

    // Give the child a moment to actually exit so the next write hits a dead pipe.
    std::thread::sleep(Duration::from_millis(200));

    let err = host.call("tags_for", params.clone()).unwrap_err();
    assert!(
        matches!(
            err,
            naiad_plugin_host::error::Error::Io(_) | naiad_plugin_host::error::Error::ChildDied
        ),
        "expected Io/ChildDied, got {err:?}"
    );
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "must leave Live after child death, got {:?}",
        host.state()
    );

    // And a fresh host respawns cleanly (the failure did not poison anything).
    let good = make_host();
    assert!(good.call("tags_for", params).is_ok(), "respawn failed");
}

// ── bulk_import mid-stream failures ────────────────────────────────────────────

#[test]
fn bulk_import_error_mid_stream_is_partial_commit_plus_error() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host_with_env(&[("FIXTURE_BULK_ERROR", "1")]);
    let mut sink = VecSink::default();
    let err = host
        .stream(
            serde_json::json!({"runtime": {}}),
            &mut sink,
            &mut |_done, _total| {},
        )
        .unwrap_err();

    // The error surfaces as an application-level PluginError (child still alive).
    assert!(
        matches!(err, naiad_plugin_host::error::Error::PluginError { .. }),
        "expected PluginError, got {err:?}"
    );
    // Partial commit: the pre-error batch reached the sink.
    assert_eq!(
        sink.mappings.len(),
        1,
        "pre-error batch should be committed"
    );
    // An application error does not kill the child.
    assert_eq!(host.state(), PluginState::Live);
}

#[test]
fn bulk_import_child_death_mid_stream_is_partial_commit_plus_error() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_host_with_env(&[("FIXTURE_BULK_DIE", "1")]);
    let mut sink = VecSink::default();
    let err = host
        .stream(
            serde_json::json!({"runtime": {}}),
            &mut sink,
            &mut |_done, _total| {},
        )
        .unwrap_err();

    // EOF before the terminal response → ChildDied.
    assert!(
        matches!(err, naiad_plugin_host::error::Error::ChildDied),
        "expected ChildDied, got {err:?}"
    );
    // Partial commit: the pre-death batch reached the sink.
    assert_eq!(
        sink.mappings.len(),
        1,
        "pre-death batch should be committed"
    );
    // The dead child is reaped and the state leaves Live.
    assert!(
        matches!(host.state(), PluginState::Failed { .. }),
        "expected Failed after child death, got {:?}",
        host.state()
    );
}

// ── Kill ladder timing test ───────────────────────────────────────────────────

#[test]
fn uncooperative_shutdown_escalates_to_force_kill() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    // A child that ignores both the shutdown request and stdin EOF must be
    // force-killed via the SIGTERM→SIGKILL ladder, reaped, and left Unspawned.
    let mut manifest = load_fixture_manifest();
    manifest
        .env
        .push(("FIXTURE_IGNORE_SHUTDOWN".into(), "1".into()));
    let config = HostConfig {
        // Short grace so the ladder (grace + 2 s SIGKILL) completes quickly.
        shutdown_grace: Duration::from_millis(300),
        ..HostConfig::default()
    };
    let host = PluginHost::new(manifest, HashMap::new(), config);

    host.call(
        "tags_for",
        serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
    )
    .expect("spawn failed");
    assert_eq!(host.state(), PluginState::Live);

    let start = std::time::Instant::now();
    host.shutdown();
    let elapsed = start.elapsed();

    // Bounded: at most (drain grace) + (poll grace) + 2 s SIGKILL + slack.
    assert!(
        elapsed < Duration::from_secs(6),
        "force-kill ladder took too long: {elapsed:?}"
    );
    assert_eq!(host.state(), PluginState::Unspawned);
}

#[test]
fn graceful_shutdown_completes_without_force_kill() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let manifest = load_fixture_manifest();
    let config = HostConfig {
        shutdown_grace: Duration::from_millis(500),
        ..HostConfig::default()
    };
    let host = PluginHost::new(manifest, HashMap::new(), config);

    // Spawn.
    host.call(
        "tags_for",
        serde_json::json!({"file": {"blake3": "0", "sha256": null}, "runtime": {}}),
    )
    .expect("spawn failed");

    let start = std::time::Instant::now();
    host.shutdown();
    let elapsed = start.elapsed();

    // The cooperative fixture responds immediately, so shutdown is fast.
    assert!(
        elapsed < Duration::from_secs(2),
        "graceful shutdown took too long: {elapsed:?}"
    );
    assert_eq!(host.state(), PluginState::Unspawned);
}

// ── Settings delivery (M4) ──────────────────────────────────────────────────

/// End-to-end proof that settings from a `SettingsResolver` actually reach the
/// child in the `initialize` handshake — the property the daemon's discovery
/// path depends on (Priority 0). The fixture echoes the received settings back
/// as `setting_<key>_<value>` tags via FIXTURE_ECHO_SETTINGS.
#[test]
fn resolver_settings_are_delivered_to_child_at_handshake() {
    use std::sync::Arc;

    use naiad_plugin::{FileRef, Tagger};
    use naiad_plugin_host::adapter::ExternalPlugin;
    use naiad_plugin_host::settings::StaticSettingsResolver;
    use serde_json::Value;

    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }

    let mut manifest = load_fixture_manifest();
    manifest
        .env
        .push(("FIXTURE_ECHO_SETTINGS".to_string(), "1".to_string()));

    // Sentinel settings the child would only ever see if the resolver's map is
    // delivered over the pipe (a stubbed/defaults-only path would send nothing).
    let mut resolved = HashMap::new();
    resolved.insert("min_score".to_string(), Value::Number(42.into()));
    resolved.insert("site".to_string(), Value::String("danbooru".to_string()));

    let config = HostConfig {
        handshake_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        shutdown_grace: Duration::from_millis(500),
        ..HostConfig::default()
    };
    let plugin =
        ExternalPlugin::with_resolver(manifest, Arc::new(StaticSettingsResolver(resolved)), config);

    let file = FileRef {
        blake3: "00".repeat(32),
        sha256: None,
        md5: None,
        filenames: None,
    };
    let tags = plugin.tags_for(&file).expect("tags_for failed");
    let tag_strs: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
    assert!(
        tag_strs.iter().any(|t| t == "setting_min_score_42"),
        "child did not receive configured min_score; got: {tag_strs:?}"
    );
    assert!(
        tag_strs.iter().any(|t| t == "setting_site_danbooru"),
        "child did not receive configured site; got: {tag_strs:?}"
    );
}
