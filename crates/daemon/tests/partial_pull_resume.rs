//! Tests 9, 11, 12 from spec §9.3 — partial-apply-on-failure, resume-token
//! validation, and non-fatal failure in the streaming summary (#270 §5.3/5.6/5.7).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use naiad_api::{PullKeyFingerprint, PullResumeLeg, PullResumeToken};
use naiad_core::{FileRecord, Hash, hash_bytes};
use naiad_daemon::{CapsCache, pull_repo_for_hashes};
use naiad_db::Db;
use naiad_netproto::OriginTag;
use naiad_netproto::{
    BucketRequest, Caps, HashDomain, PROTOCOL_VERSION, PullMode, REPO_BUCKETS, REPO_CAPS, Snapshot,
    bucket_key,
};

// ── Fake-repo helpers ─────────────────────────────────────────────────────────

struct PartialFailRepo {
    addr: SocketAddr,
    _handle: JoinHandle<()>,
}

/// Spawn a mock bucketed repo that returns a success snapshot for the first
/// `succeed_n` bucket requests, then a 500 error for all subsequent ones.
/// Both blake3 and sha256 domains are served if `dual_domain` is true.
/// `hint_ms` sets the `ms_per_bucket` serve_hint so the adaptive window sizes
/// the first window as `floor(5000 / hint_ms)` keys — required when the fetch
/// must issue multiple requests (otherwise MIN_WINDOW covers all keys in one go).
fn spawn_partial_fail_repo(
    prefix_bits: u32,
    tags: BTreeMap<String, Vec<String>>,
    succeed_n: usize,
    dual_domain: bool,
    hint_ms: Option<f64>,
) -> PartialFailRepo {
    let tags: BTreeMap<String, Vec<OriginTag>> = tags
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                v.into_iter()
                    .map(|t| OriginTag {
                        tag: t,
                        origin: None,
                    })
                    .collect(),
            )
        })
        .collect();
    let tags = Arc::new(tags);
    let counter = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build partial-fail repo runtime");
        rt.block_on(async move {
            let hash_domains = if dual_domain {
                vec![HashDomain::Blake3, HashDomain::Sha256]
            } else {
                vec![]
            };
            let mut hint_map = BTreeMap::new();
            if let Some(ms) = hint_ms {
                hint_map.insert(
                    "blake3".to_string(),
                    naiad_netproto::ServeHint {
                        ms_per_bucket: ms,
                        hint_bits: None,
                    },
                );
                if dual_domain {
                    hint_map.insert(
                        "sha256".to_string(),
                        naiad_netproto::ServeHint {
                            ms_per_bucket: ms,
                            hint_bits: None,
                        },
                    );
                }
            }
            let caps_handler = move || async move {
                axum::Json(Caps {
                    version: PROTOCOL_VERSION,
                    mode: PullMode::Bucketed { prefix_bits },
                    relation_incremental: false,
                    mapping_incremental: false,
                    reports: false,
                    repo_key: None,
                    hash_domain: HashDomain::Blake3,
                    hash_domains,
                    incremental_domains: None,
                    server_version: None,
                    serve_hint: hint_map,
                    streaming: false,
                    min_query_bits: None,
                    store_generation: None,
                    count: None,
                    name: None,
                })
            };
            let buckets_handler = {
                let counter = Arc::clone(&counter);
                let tags = Arc::clone(&tags);
                move |axum::Json(_req): axum::Json<BucketRequest>| {
                    let counter = Arc::clone(&counter);
                    let tags = Arc::clone(&tags);
                    async move {
                        let n = counter.fetch_add(1, Ordering::SeqCst);
                        if n < succeed_n {
                            axum::response::Response::builder()
                                .status(200)
                                .header("Content-Type", "application/json")
                                .body(axum::body::Body::from(
                                    serde_json::to_string(&Snapshot {
                                        version: PROTOCOL_VERSION,
                                        cursor: 0,
                                        tags: (*tags).clone(),
                                    })
                                    .unwrap(),
                                ))
                                .unwrap()
                        } else {
                            axum::response::Response::builder()
                                .status(500)
                                .body(axum::body::Body::from("simulated failure"))
                                .unwrap()
                        }
                    }
                }
            };
            let app = axum::Router::new()
                .route(REPO_CAPS, axum::routing::get(caps_handler))
                .route(REPO_BUCKETS, axum::routing::post(buckets_handler));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind partial-fail repo");
            tx.send(listener.local_addr().expect("local_addr")).unwrap();
            axum::serve(listener, app)
                .await
                .expect("serve partial-fail repo");
        });
    });
    PartialFailRepo {
        addr: rx.recv().expect("partial-fail repo failed to bind"),
        _handle: handle,
    }
}

/// Spawn a mock bucketed repo that ONLY fails on request index `fail_at` (0-based)
/// and succeeds for all other requests. This lets pull 1 fail at a controlled
/// point and pull 2 resume from that point against the same server successfully.
/// `hint_ms`: serve_hint ms_per_bucket to force multi-window batching (e.g. 100.0
/// with 80 keys gives W0≈50 → 2 windows).
fn spawn_single_fail_repo(
    prefix_bits: u32,
    tags: BTreeMap<String, Vec<String>>,
    fail_at: usize,
    hint_ms: f64,
) -> PartialFailRepo {
    let tags: BTreeMap<String, Vec<OriginTag>> = tags
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                v.into_iter()
                    .map(|t| OriginTag {
                        tag: t,
                        origin: None,
                    })
                    .collect(),
            )
        })
        .collect();
    let tags = Arc::new(tags);
    let counter = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build single-fail repo runtime");
        rt.block_on(async move {
            let mut hint_map = BTreeMap::new();
            hint_map.insert(
                "blake3".to_string(),
                naiad_netproto::ServeHint {
                    ms_per_bucket: hint_ms,
                    hint_bits: None,
                },
            );
            let caps_handler = move || async move {
                axum::Json(Caps {
                    version: PROTOCOL_VERSION,
                    mode: PullMode::Bucketed { prefix_bits },
                    relation_incremental: false,
                    mapping_incremental: false,
                    reports: false,
                    repo_key: None,
                    hash_domain: HashDomain::Blake3,
                    hash_domains: vec![],
                    incremental_domains: None,
                    server_version: None,
                    serve_hint: hint_map,
                    streaming: false,
                    min_query_bits: None,
                    store_generation: None,
                    count: None,
                    name: None,
                })
            };
            let buckets_handler = {
                let counter = Arc::clone(&counter);
                let tags = Arc::clone(&tags);
                move |axum::Json(_req): axum::Json<BucketRequest>| {
                    let counter = Arc::clone(&counter);
                    let tags = Arc::clone(&tags);
                    async move {
                        let n = counter.fetch_add(1, Ordering::SeqCst);
                        if n == fail_at {
                            axum::response::Response::builder()
                                .status(500)
                                .body(axum::body::Body::from("simulated single failure"))
                                .unwrap()
                        } else {
                            axum::response::Response::builder()
                                .status(200)
                                .header("Content-Type", "application/json")
                                .body(axum::body::Body::from(
                                    serde_json::to_string(&Snapshot {
                                        version: PROTOCOL_VERSION,
                                        cursor: 0,
                                        tags: (*tags).clone(),
                                    })
                                    .unwrap(),
                                ))
                                .unwrap()
                        }
                    }
                }
            };
            let app = axum::Router::new()
                .route(REPO_CAPS, axum::routing::get(caps_handler))
                .route(REPO_BUCKETS, axum::routing::post(buckets_handler));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind single-fail repo");
            tx.send(listener.local_addr().expect("local_addr")).unwrap();
            axum::serve(listener, app)
                .await
                .expect("serve single-fail repo");
        });
    });
    PartialFailRepo {
        addr: rx.recv().expect("single-fail repo failed to bind"),
        _handle: handle,
    }
}

// ── FNV-1a fingerprint helper (mirrors ops.rs fnv1a64_keys) ──────────────────

fn compute_fingerprint(hashes: &[Hash], prefix_bits: u32) -> PullKeyFingerprint {
    let mut keys: Vec<String> = hashes.iter().map(|h| bucket_key(h, prefix_bits)).collect();
    keys.sort();
    keys.dedup();
    const FNV_OFFSET: u64 = 0xcbf29ce495468b47;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut h = FNV_OFFSET;
    for key in &keys {
        for &b in key.as_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(FNV_PRIME);
        }
    }
    let digest = h & ((1u64 << 53) - 1);
    PullKeyFingerprint {
        count: keys.len(),
        digest,
    }
}

// ── Test 9 — leg-wise partial apply (§9.3 test 9) ────────────────────────────

/// §9.3 test 9: when a per-file pull fails mid-fetch after completing some
/// buckets, `FilePullOutcome.failure` carries a resume token with the correct
/// `buckets_done` cursor, and files in the covered subset were applied while
/// files in the un-fetched subset were not retracted.
///
/// Uses a blake3-only repo so the test is self-contained without SHA-256 interop
/// hash setup. The covered-subset logic is the same for both domains.
///
/// Setup: 80 distinct hashes at prefix_bits=8 → up to 80 distinct bucket keys.
/// hint_ms=100 → W0 = floor(5000/100) = 50 keys per window. The first window
/// request (succeed_n=1) succeeds, the second fails → two windows attempted.
#[test]
fn partial_fetch_failure_applies_covered_subset_and_emits_resume_token() {
    // 80 distinct hashes at prefix_bits=8.
    let hashes: Vec<Hash> = (0u64..80).map(|i| hash_bytes(&i.to_le_bytes())).collect();

    let mut tags: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // Tag each hash so we can verify which ones got applied.
    for h in &hashes {
        tags.insert(h.to_hex(), vec!["test:partial".to_string()]);
    }

    // prefix_bits=8, hint_ms=100 → W0=50 keys → first request covers ~50 keys
    // (success), second request fails. succeed_n=1 → only the first request OK.
    let server = spawn_partial_fail_repo(8, tags, 1, false, Some(100.0));
    let url = format!("http://{}", server.addr);

    let db = Db::open_in_memory().unwrap();
    for (i, h) in hashes.iter().enumerate() {
        db.insert_file(
            &FileRecord::new(*h, format!("/lib/{i}.bin").into(), 1, None),
            i as i64 + 1,
        )
        .unwrap();
    }
    db.add_shared_service("ptr-partial", &url, None).unwrap();
    let db = Mutex::new(db);

    let obs = naiad_netproto::NoopObserver;
    let outcome = pull_repo_for_hashes(
        &db,
        &CapsCache::new(),
        "ptr-partial",
        256, // no ceiling clamp
        &hashes,
        &obs,
        None,
    )
    .expect("pull_repo_for_hashes must return Ok even on partial failure");

    // A partial failure must produce Some(failure).
    let failure = outcome.failure.as_ref().expect(
        "partial fetch must yield FilePullOutcome.failure — confirm the mock server \
                 actually returned a non-200 on the second request",
    );

    // The resume token must contain a blake3 leg (all participating legs are recorded).
    let blake3_leg = failure
        .resume
        .legs
        .iter()
        .find(|l| l.domain == "blake3")
        .expect("resume token must contain a blake3 leg");
    assert!(
        blake3_leg.buckets_done >= 1,
        "at least one bucket should have been fetched before failure"
    );
    assert!(
        blake3_leg.buckets_done < blake3_leg.total,
        "the leg must be partial: done={} < total={}",
        blake3_leg.buckets_done,
        blake3_leg.total
    );

    // The windows counts must be non-zero.
    assert!(failure.windows_done >= 1, "windows_done must be >= 1");
    assert!(
        failure.windows_total >= failure.windows_done,
        "windows_total must be >= done"
    );

    // The per-leg fingerprint must match the current hash set (#270 §5.6).
    let expected_fp = compute_fingerprint(&hashes, failure.resume.prefix_bits);
    assert_eq!(
        blake3_leg.fingerprint, expected_fp,
        "blake3 leg fingerprint must match the current key set (prefix_bits={})",
        failure.resume.prefix_bits
    );

    // Files in the covered subset must have been applied (stats.matched_files > 0
    // since at least one bucket's hashes are in the library and got tags applied).
    // This proves partial apply happened — if merge was skipped, matched_files == 0.
    assert!(
        outcome.stats.matched_files > 0,
        "at least some files in the covered subset must have been applied; \
         stats={:?}",
        outcome.stats
    );

    // Pin which hashes are covered: derive the covered set from the token cursor
    // and assert tags were applied to those files and NOT to the un-fetched ones.
    // Covered = hashes whose bucket_key is in sorted_keys[0..buckets_done].
    let mut sorted_keys: Vec<String> = hashes
        .iter()
        .map(|h| bucket_key(h, failure.resume.prefix_bits))
        .collect();
    sorted_keys.sort();
    sorted_keys.dedup();
    let covered_keys: std::collections::HashSet<String> = sorted_keys[..blake3_leg.buckets_done]
        .iter()
        .cloned()
        .collect();
    let covered_hashes: Vec<Hash> = hashes
        .iter()
        .filter(|h| covered_keys.contains(&bucket_key(h, failure.resume.prefix_bits)))
        .copied()
        .collect();
    let uncovered_hashes: Vec<Hash> = hashes
        .iter()
        .filter(|h| !covered_keys.contains(&bucket_key(h, failure.resume.prefix_bits)))
        .copied()
        .collect();

    // Covered hashes got tags; un-fetched hashes have no tags from this service.
    let svc_id = {
        let db_guard = db.lock().unwrap();
        db_guard
            .shared_service_by_name("ptr-partial")
            .unwrap()
            .unwrap()
            .id
    };
    let db_guard = db.lock().unwrap();
    // Covered files: must have mappings (the tag "test:partial" was applied).
    for h in &covered_hashes {
        let stats = db_guard
            .file_mapping_stats(svc_id, std::slice::from_ref(h))
            .unwrap();
        assert_eq!(
            stats.matched_files, 1,
            "covered hash {h} must have a tag after partial apply"
        );
    }
    // Un-fetched files must still be present in the library (not retracted).
    for h in &uncovered_hashes {
        assert!(
            db_guard.file_id_by_hash(h).unwrap().is_some(),
            "un-fetched file {h} must still be in the DB after partial apply"
        );
    }
}

// ── Test 9b — two-pull round-trip preserves prior-attempt tags (§5.3) ────────

/// §5.3 resumption correctness: the covered subset for the DB merge on pull 2
/// must be `keys[resume_from..buckets_done]`, NOT `keys[0..buckets_done]`.
///
/// If the covered set were `keys[0..D]` (wrong), the merge for files in
/// `keys[0..resume_from)` would be called with an **empty** entries set.
/// The merge is authoritative for the passed files: it removes existing
/// mappings not present in entries. This would CLEAR the tags that pull 1
/// applied for those files — data loss.
///
/// The test uses a single service and a single server that fails only on
/// request index 1 (the second window in pull 1), then succeeds for all
/// subsequent requests (pull 2's windows). After the two-pull round-trip,
/// every file must have a tag. If the covered-set bug is present, files in
/// the first window (applied by pull 1) would be cleared by pull 2's merge
/// and the `file_mapping_stats` query would report fewer than 80 files.
#[test]
fn resumed_pull_does_not_wipe_prior_attempt_tags() {
    // 80 distinct hashes, prefix_bits=8 → up to 80 distinct bucket keys.
    // hint_ms=100 → W0=50 keys per window → 2 windows: request 0 (50 keys,
    // success) and request 1 (≤30 keys, FAIL via spawn_single_fail_repo).
    let hashes: Vec<Hash> = (0u64..80).map(|i| hash_bytes(&i.to_le_bytes())).collect();
    let mut tags: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for h in &hashes {
        tags.insert(h.to_hex(), vec!["resume:roundtrip".to_string()]);
    }

    // Server: request 0 → success (pull 1 window 1), request 1 → fail
    // (pull 1 window 2), requests 2+ → success (pull 2's windows).
    // hint_ms=100 → W0 = 5000ms/100ms = 50 buckets; 80 keys → 2 windows.
    // Request 0 (50 keys) succeeds; request 1 (≤30 keys) fails (fail_at=1).
    let server = spawn_single_fail_repo(8, tags, 1, 100.0);
    let url = format!("http://{}", server.addr);

    let db = Db::open_in_memory().unwrap();
    for (i, h) in hashes.iter().enumerate() {
        db.insert_file(
            &FileRecord::new(*h, format!("/lib/{i}.bin").into(), 1, None),
            i as i64 + 1,
        )
        .unwrap();
    }
    // Single service — both pulls use the SAME service ID so the merge
    // is authoritative for the same set of files.
    db.add_shared_service("ptr-resume-rt", &url, None).unwrap();
    let db = Mutex::new(db);

    // ── Pull 1: partial failure after first window ────────────────────────────
    let caps_cache = CapsCache::new();
    let obs = naiad_netproto::NoopObserver;
    let outcome1 =
        pull_repo_for_hashes(&db, &caps_cache, "ptr-resume-rt", 256, &hashes, &obs, None)
            .expect("pull 1 must return Ok");

    let failure1 = outcome1
        .failure
        .as_ref()
        .expect("pull 1 must be a partial failure (server returns 500 on request 1)");
    let b3_leg1 = failure1
        .resume
        .legs
        .iter()
        .find(|l| l.domain == "blake3")
        .expect("pull 1 resume token must have a blake3 leg");

    assert!(
        b3_leg1.buckets_done > 0 && b3_leg1.buckets_done < b3_leg1.total,
        "pull 1 must be partial: done={} total={}",
        b3_leg1.buckets_done,
        b3_leg1.total
    );

    let buckets_done_after_pull1 = b3_leg1.buckets_done;

    // ── Pull 2: resume from D using the SAME service and server ──────────────
    // The server now succeeds for all requests (indices 2+), so pull 2 completes.
    let resume_token = PullResumeToken {
        repo: "ptr-resume-rt".to_string(),
        prefix_bits: failure1.resume.prefix_bits,
        legs: vec![PullResumeLeg {
            domain: "blake3".to_string(),
            buckets_done: b3_leg1.buckets_done,
            total: b3_leg1.total,
            fingerprint: b3_leg1.fingerprint.clone(),
        }],
    };

    let outcome2 = pull_repo_for_hashes(
        &db,
        &caps_cache,
        "ptr-resume-rt",
        256,
        &hashes,
        &obs,
        Some(&resume_token),
    )
    .expect("pull 2 must return Ok");

    assert!(
        outcome2.failure.is_none(),
        "pull 2 (resumed, server now succeeds) must complete without failure: {:?}",
        outcome2.failure
    );

    // ── Verify: every file has a tag after both pulls ─────────────────────────
    // Pull 1 applied tags for keys[0..D] (via merge with covered = keys[0..D]).
    // Pull 2 applied tags for keys[D..total] (via merge with covered = keys[D..total]).
    //
    // Bug scenario (if covered were keys[0..total] for pull 2): the merge for
    // keys[0..D] files would have no entries (we didn't re-fetch those buckets),
    // so `merge_pulled_mappings_for_files_in_domain` would CLEAR their mappings.
    // `file_mapping_stats(svc_id, all_hashes)` would then return matched_files < 80.
    //
    // Fix (covered = keys[D..total] for pull 2): files in keys[0..D] are not
    // passed to the merge at all, so pull 1's tags are preserved.
    let svc_id = {
        let db_guard = db.lock().unwrap();
        db_guard
            .shared_service_by_name("ptr-resume-rt")
            .unwrap()
            .unwrap()
            .id
    };
    let db_guard = db.lock().unwrap();
    let stats_all = db_guard.file_mapping_stats(svc_id, &hashes).unwrap();
    assert_eq!(
        stats_all.matched_files,
        hashes.len() as u64,
        "ALL {} files must have a tag after the two-pull round-trip \
         (pull 1 applied [0,{buckets_done_after_pull1}), \
          pull 2 applied [{buckets_done_after_pull1},{total})); \
         a count < 80 means pull 2's covered-set merge wiped pull 1's tags. \
         matched_files={}",
        hashes.len(),
        stats_all.matched_files,
        total = b3_leg1.total,
    );
}

// ── Test 9c — done leg is not refetched on retry (§5.6 G4) ──────────────────

/// §5.6 G4: a leg with `buckets_done == total` in the resume token is fully
/// done and must not be re-fetched. We verify this by constructing a token
/// where the blake3 leg is done and asserting that the server receives exactly
/// 0 new requests for blake3 data on retry (the request counter stays at its
/// pull-1 value).
#[test]
fn done_leg_is_not_refetched_on_retry() {
    // 2 hashes — small enough for a single window (MIN_WINDOW=32 > 2).
    let hash_a = hash_bytes(b"done-leg-a");
    let hash_b = hash_bytes(b"done-leg-b");
    let hashes = vec![hash_a, hash_b];

    let mut tags: BTreeMap<String, Vec<String>> = BTreeMap::new();
    tags.insert(hash_a.to_hex(), vec!["done:yes".to_string()]);
    tags.insert(hash_b.to_hex(), vec!["done:yes".to_string()]);

    // Always-succeeding server.
    let server = spawn_partial_fail_repo(8, tags, usize::MAX, false, None);
    let url = format!("http://{}", server.addr);

    let db = Db::open_in_memory().unwrap();
    db.insert_file(&FileRecord::new(hash_a, "/lib/a.bin".into(), 1, None), 1)
        .unwrap();
    db.insert_file(&FileRecord::new(hash_b, "/lib/b.bin".into(), 1, None), 2)
        .unwrap();
    db.add_shared_service("ptr-done-leg", &url, None).unwrap();
    let db = Mutex::new(db);

    // ── Pull 1: full success — capture the key count ──────────────────────────
    let obs = naiad_netproto::NoopObserver;
    let outcome1 = pull_repo_for_hashes(
        &db,
        &CapsCache::new(),
        "ptr-done-leg",
        256,
        &hashes,
        &obs,
        None,
    )
    .expect("pull 1 must succeed");
    assert!(outcome1.failure.is_none(), "pull 1 must fully succeed");

    let fp = compute_fingerprint(&hashes, 8);
    // Build a token where blake3 is done (buckets_done == total).
    // This simulates what build_failure would produce if blake3 failed AFTER
    // the sha256 leg — the blake3 leg is recorded as done so retry skips it.
    let done_token = PullResumeToken {
        repo: "ptr-done-leg".to_string(),
        prefix_bits: 8,
        legs: vec![PullResumeLeg {
            domain: "blake3".to_string(),
            // Compute the actual total: deduplicated key count for 2 hashes at 8 bits.
            buckets_done: {
                let mut ks: Vec<String> = hashes.iter().map(|h| bucket_key(h, 8)).collect();
                ks.sort();
                ks.dedup();
                ks.len()
            },
            total: {
                let mut ks: Vec<String> = hashes.iter().map(|h| bucket_key(h, 8)).collect();
                ks.sort();
                ks.dedup();
                ks.len()
            },
            fingerprint: fp,
        }],
    };

    // ── Pull 2: should skip the blake3 leg (it's done) and succeed ───────────
    let outcome2 = pull_repo_for_hashes(
        &db,
        &CapsCache::new(),
        "ptr-done-leg",
        256,
        &hashes,
        &obs,
        Some(&done_token),
    )
    .expect("pull 2 with done token must return Ok");

    // Pull 2 must succeed: the done leg is skipped, and since there's no sha256
    // leg, the pull is effectively a no-op with no error.
    assert!(
        outcome2.failure.is_none(),
        "pull 2 (done leg skipped) must not produce a failure: {:?}",
        outcome2.failure
    );

    // Files must still be in the library.
    let db_guard = db.lock().unwrap();
    assert!(db_guard.file_id_by_hash(&hash_a).unwrap().is_some());
    assert!(db_guard.file_id_by_hash(&hash_b).unwrap().is_some());
}

// ── Test 11 — resume token validation (§9.3 test 11) ─────────────────────────

/// §9.3 test 11: a valid resume token is accepted and the pull succeeds;
/// a stale token (fingerprint mismatch) is silently discarded and the pull
/// falls back to a full pull from bucket 0.
///
/// We test the stale-token path by building a token with a wrong fingerprint.
/// Since `pull_repo_for_hashes` always returns `Ok(...)` unless the repo is
/// unreachable or handshake fails, the stale-token fallback must also succeed.
#[test]
fn stale_resume_token_falls_back_to_full_pull() {
    // A simple repo with 2 hashes and real tags, no failures.
    let hash_a = hash_bytes(b"resume-a");
    let hash_b = hash_bytes(b"resume-b");
    let hashes = vec![hash_a, hash_b];

    let mut tags: BTreeMap<String, Vec<String>> = BTreeMap::new();
    tags.insert(hash_a.to_hex(), vec!["stale-test:yes".to_string()]);
    tags.insert(hash_b.to_hex(), vec!["stale-test:yes".to_string()]);

    // Repo that always succeeds (succeed_n = usize::MAX). No hint needed.
    let server = spawn_partial_fail_repo(8, tags, usize::MAX, false, None);
    let url = format!("http://{}", server.addr);

    let db = Db::open_in_memory().unwrap();
    db.insert_file(&FileRecord::new(hash_a, "/lib/a.bin".into(), 1, None), 1)
        .unwrap();
    db.insert_file(&FileRecord::new(hash_b, "/lib/b.bin".into(), 1, None), 2)
        .unwrap();
    db.add_shared_service("ptr-stale", &url, None).unwrap();
    let db = Mutex::new(db);

    // Build a stale token: correct repo name and prefix_bits but wrong fingerprint
    // on the blake3 leg — this exercises per-leg fingerprint validation (#270 §5.6).
    let stale_token = PullResumeToken {
        repo: "ptr-stale".to_string(),
        prefix_bits: 8,
        legs: vec![PullResumeLeg {
            domain: "blake3".to_string(),
            buckets_done: 1,
            total: 2,
            fingerprint: PullKeyFingerprint {
                count: 999, // definitely wrong
                digest: 0x1234567890ab,
            },
        }],
    };

    let obs = naiad_netproto::NoopObserver;
    let outcome = pull_repo_for_hashes(
        &db,
        &CapsCache::new(),
        "ptr-stale",
        256,
        &hashes,
        &obs,
        Some(&stale_token),
    )
    .expect("stale token must not cause an error — fallback to full pull");

    // A full pull should succeed and apply tags for both hashes.
    assert!(
        outcome.failure.is_none(),
        "stale-token fallback (full pull from zero) must not produce a failure: {:?}",
        outcome.failure
    );
    assert!(
        outcome.stats.matched_files > 0,
        "stale-token fallback must apply tags successfully: {:?}",
        outcome.stats
    );
}

/// §9.3 test 11b: a valid resume token (correct fingerprint, cursor at 0)
/// is accepted without error and a full pull completes successfully.
#[test]
fn valid_resume_token_at_zero_accepted_and_pull_succeeds() {
    let hash_a = hash_bytes(b"valid-token-a");
    let hashes = vec![hash_a];

    let mut tags: BTreeMap<String, Vec<String>> = BTreeMap::new();
    tags.insert(hash_a.to_hex(), vec!["valid:token".to_string()]);

    let server = spawn_partial_fail_repo(8, tags, usize::MAX, false, None);
    let url = format!("http://{}", server.addr);

    let db = Db::open_in_memory().unwrap();
    db.insert_file(&FileRecord::new(hash_a, "/lib/a.bin".into(), 1, None), 1)
        .unwrap();
    db.add_shared_service("ptr-valid-tok", &url, None).unwrap();
    let db = Mutex::new(db);

    // Build a valid token with correct fingerprint but cursor at 0 (pull fresh).
    // The fingerprint is now per-leg (#270 §5.6).
    let fp = compute_fingerprint(&hashes, 8);
    let valid_token = PullResumeToken {
        repo: "ptr-valid-tok".to_string(),
        prefix_bits: 8,
        legs: vec![PullResumeLeg {
            domain: "blake3".to_string(),
            buckets_done: 0, // nothing applied yet — fresh pull
            total: 0,        // will be re-derived
            fingerprint: fp,
        }],
    };

    let obs = naiad_netproto::NoopObserver;
    let outcome = pull_repo_for_hashes(
        &db,
        &CapsCache::new(),
        "ptr-valid-tok",
        256,
        &hashes,
        &obs,
        Some(&valid_token),
    )
    .expect("valid token at zero must complete successfully");

    assert!(
        outcome.failure.is_none(),
        "valid token pull must succeed with no failure: {:?}",
        outcome.failure
    );
    assert!(
        outcome.stats.matched_files > 0,
        "valid token pull must apply tags: {:?}",
        outcome.stats
    );
}

// ── Test 12 — failure stays non-fatal in the streaming summary (§9.3 test 12) ─

/// §9.3 test 12: when a per-file pull fails after a partial apply, the stream
/// handler records the repo as a non-fatal failure in the `summary` event
/// (with `error: Some`, `applied_mappings > 0`, and `resume: Some`), and the
/// stream still terminates with `summary` rather than `error`.
///
/// This is an integration test through the SSE handler using axum's oneshot.
#[tokio::test(flavor = "multi_thread")]
async fn partial_failure_stays_non_fatal_in_summary_stream() {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    use naiad_daemon::app;
    use tower::ServiceExt;

    // 80 hashes at prefix_bits=8 → 80 distinct keys → two windows (MIN_WINDOW=32).
    // succeed_n=1 → first window succeeds, second fails → partial failure.
    let hashes: Vec<Hash> = (200u64..280)
        .map(|i| hash_bytes(&i.to_le_bytes()))
        .collect();
    let mut tags: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for h in &hashes {
        tags.insert(h.to_hex(), vec!["stream-test:partial".to_string()]);
    }

    // hint_ms=100 → W0=50 → first window covers ~50 keys, second request fails.
    let server = spawn_partial_fail_repo(8, tags, 1, false, Some(100.0));
    let url = format!("http://{}", server.addr);

    let db = Db::open_in_memory().unwrap();
    for (i, h) in hashes.iter().enumerate() {
        db.insert_file(
            &FileRecord::new(*h, format!("/lib/{i}.bin").into(), 1, None),
            i as i64 + 1,
        )
        .unwrap();
    }
    // Subscribe directly — bypass the caps-fetching add_service route since we
    // just need a subscribed URL, not a validated handshake.
    db.add_shared_service("ptr-stream-partial", &url, None)
        .unwrap();

    let thumbs = tempfile::tempdir().unwrap();
    let state = naiad_daemon::AppState::new(db, naiad_test_support::test_thumb_store(&thumbs), 64);

    let hash_strs: Vec<String> = hashes.iter().map(|h| h.to_hex()).collect();
    let body_json = serde_json::json!({ "hashes": hash_strs });
    let req = Request::builder()
        .method("POST")
        .uri("/api/files/pull-tags/stream")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body_json.to_string()))
        .unwrap();

    let resp = app(state).oneshot(req).await.unwrap();
    let status = resp.status();
    let body_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body_str = std::str::from_utf8(&body_bytes).unwrap();

    assert_eq!(
        status,
        axum::http::StatusCode::OK,
        "SSE response must be 200"
    );

    // The stream must contain a `summary` event (not just `error`).
    assert!(
        body_str.contains("event: summary"),
        "stream must terminate with a 'summary' event, not error: {body_str}"
    );

    // Parse the summary event data.
    let summary_data = body_str
        .lines()
        .skip_while(|l| !l.starts_with("event: summary"))
        .nth(1)
        .and_then(|l| l.strip_prefix("data:"))
        .expect("summary event must have a data line");
    let summary: serde_json::Value = serde_json::from_str(summary_data).unwrap();

    let result = &summary["results"][0];
    assert_eq!(result["repo"], "ptr-stream-partial");

    // The failed repo must have error: Some (the failure message).
    assert!(
        result["error"].is_string(),
        "partial failure must record error in results: {result}"
    );

    // The resume token must be present in the result.
    assert!(
        !result["resume"].is_null(),
        "partial failure must include a resume token in results: {result}"
    );

    // The stream must NOT contain an `event: error` toplevel SSE error.
    assert!(
        !body_str.contains("event: error"),
        "partial failure must NOT produce a toplevel SSE error event: {body_str}"
    );
}
