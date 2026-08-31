//! Hermetic integration tests for the `plugins/fa-filename/` Python tagger.
//!
//! This plugin is fully offline — no HTTP stub server is needed. Tests spin up
//! a PluginHost pointed at the plugin directory and exercise the recognition
//! table for FurAffinity CDN filenames.
//!
//! Gate: all tests skip cleanly when `python3` is not available, matching the
//! cross-platform CI policy from the design doc.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use naiad_plugin_host::host::{HostConfig, PluginHost};
use naiad_plugin_host::manifest::Manifest;

// ── Helpers ───────────────────────────────────────────────────────────────────

fn python3_available() -> bool {
    naiad_plugin_host::runtime::python_available()
}

/// Path to the fa-filename plugin directory (workspace root / plugins / fa-filename).
fn fa_filename_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .join("plugins/fa-filename")
}

fn load_fa_filename_manifest() -> Manifest {
    let toml_path = fa_filename_dir().join("plugin.toml");
    let text =
        std::fs::read_to_string(&toml_path).unwrap_or_else(|e| panic!("read {toml_path:?}: {e}"));
    Manifest::parse(&text)
        .expect("fa-filename manifest is valid")
        .with_dir(fa_filename_dir())
}

fn make_fa_filename_host(settings: HashMap<String, serde_json::Value>) -> PluginHost {
    let manifest = load_fa_filename_manifest();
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

// ── Tests ─────────────────────────────────────────────────────────────────────

/// Happy path: a canonical FA CDN filename yields artist:<name> with origin fa-filename.
#[test]
fn fa_filename_happy_path() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_fa_filename_host(HashMap::new());
    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["1466103868.artistname_original.jpg"]},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");
    let tags = val["tags"].as_array().expect("tags array");
    assert_eq!(tags.len(), 1, "expected exactly 1 tag, got: {val:?}");
    assert_eq!(tags[0]["tag"], "artist:artistname");
    assert_eq!(tags[0]["origin"], "fa-filename");
}

/// Downloader prefix before the FA pattern: still recognized.
#[test]
fn fa_filename_downloader_prefix() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_fa_filename_host(HashMap::new());
    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["gallery_12_1466103868.artistname_pic.png"]},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");
    let tags = val["tags"].as_array().expect("tags array");
    assert_eq!(tags.len(), 1, "expected 1 tag, got: {val:?}");
    assert_eq!(tags[0]["tag"], "artist:artistname");
}

/// Uppercase artist segment is lowercased in the emitted tag.
#[test]
fn fa_filename_uppercase_artist_lowercased() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_fa_filename_host(HashMap::new());
    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["1466103868.ARTISTNAME_pic.jpg"]},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");
    let tags = val["tags"].as_array().expect("tags array");
    assert_eq!(tags.len(), 1, "expected 1 tag, got: {val:?}");
    assert_eq!(tags[0]["tag"], "artist:artistname");
}

/// 9-digit timestamp in year 2001 (pre-FA epoch) → empty tags, not an error.
#[test]
fn fa_filename_pre_fa_epoch_returns_empty() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_fa_filename_host(HashMap::new());
    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["999999999.someone_early.jpg"]},
                "runtime": {}
            }),
        )
        .expect("tags_for must not error for pre-FA timestamp");
    let tags = val["tags"].as_array().expect("tags array");
    assert!(
        tags.is_empty(),
        "pre-FA timestamp must yield empty tags, got: {val:?}"
    );
}

/// Ordinary vacation photo filename — no FA pattern → empty tags.
#[test]
fn fa_filename_non_fa_name_returns_empty() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_fa_filename_host(HashMap::new());
    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["vacation_photo_2016.jpg"]},
                "runtime": {}
            }),
        )
        .expect("tags_for must not error for non-FA name");
    let tags = val["tags"].as_array().expect("tags array");
    assert!(
        tags.is_empty(),
        "non-FA name must yield empty tags, got: {val:?}"
    );
}

/// Short timestamp (5 digits) → not an FA timestamp, empty tags.
#[test]
fn fa_filename_short_timestamp_returns_empty() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_fa_filename_host(HashMap::new());
    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["12345.artist_x.jpg"]},
                "runtime": {}
            }),
        )
        .expect("tags_for must not error for short timestamp");
    let tags = val["tags"].as_array().expect("tags array");
    assert!(
        tags.is_empty(),
        "short timestamp must yield empty tags, got: {val:?}"
    );
}

/// Multiple filenames: first non-matching, second matches → second candidate wins.
#[test]
fn fa_filename_second_candidate_wins() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_fa_filename_host(HashMap::new());
    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["cat.jpg", "1466103868.artistname_a.jpg"]},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");
    let tags = val["tags"].as_array().expect("tags array");
    assert_eq!(tags.len(), 1, "expected 1 tag, got: {val:?}");
    assert_eq!(tags[0]["tag"], "artist:artistname");
}

/// FileRef with no filenames key at all → empty tags, no error.
#[test]
fn fa_filename_no_filenames_key_returns_empty() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_fa_filename_host(HashMap::new());
    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa"},
                "runtime": {}
            }),
        )
        .expect("tags_for must not error when filenames key is absent");
    let tags = val["tags"].as_array().expect("tags array");
    assert!(
        tags.is_empty(),
        "absent filenames key must yield empty tags, got: {val:?}"
    );
}

// ── M3: URL extraction tests ──────────────────────────────────────────────────

/// M3: fa-filename is offline and never has a resolved submission id,
/// so it must never emit a `urls` key — not even for a valid FA CDN filename.
#[test]
fn fa_filename_never_emits_urls() {
    if !python3_available() {
        eprintln!("skip: python3 not available");
        return;
    }
    let host = make_fa_filename_host(HashMap::new());
    // A valid FA CDN filename — the plugin emits artist: tag but no URL
    // because there is no resolved submission id (the unix timestamp in the
    // filename is the upload time, NOT the FA submission id).
    let val = host
        .call(
            "tags_for",
            serde_json::json!({
                "file": {"blake3": "aa", "filenames": ["1466103868.artistname_original.jpg"]},
                "runtime": {}
            }),
        )
        .expect("tags_for failed");

    // Must yield an artist tag.
    let tags = val["tags"].as_array().expect("tags array");
    assert!(
        !tags.is_empty(),
        "FA filename must yield artist tag, got: {val:?}"
    );

    // Must NOT yield a urls key (or must be empty).
    let urls = &val["urls"];
    let is_absent_or_empty = urls.is_null() || urls.as_array().is_some_and(|a| a.is_empty());
    assert!(
        is_absent_or_empty,
        "fa-filename must not emit urls (no resolved submission id), got: {urls:?}"
    );
}
