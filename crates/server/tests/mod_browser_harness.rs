//! Live-browser break-it harness for the server moderation UI
//! (`crates/server/src/stats/mod_page.html`, 947 lines total, of which
//! roughly 780 are the page's own JS). Unlike `tests/mod_e2e.rs` (asserts
//! over raw HTTP), this file exists to be driven by a REAL headless browser
//! (`scripts/mod-ui-browser/run.mjs`, Playwright) so that JS gets exercised
//! by real DOM events, not just fetch()-shaped assertions.
//!
//! Deliberately a single `#[ignore]`d test — `cargo test -p naiad-server`
//! (no `--ignored`) never runs it; only
//! `cargo test -p naiad-server --test mod_browser_harness -- --ignored
//! --nocapture --test-threads=1` does, which is exactly what
//! `scripts/mod-ui-browser/run.mjs` spawns as a child process.
//!
//! ## Composition
//! Reuses the exact `spawn_main`/`spawn_mod`/`spawn_composed` pattern from
//! `mod_e2e.rs` (copied, not imported — `tests/*.rs` files are separate
//! crates): the main serving router on one port-0 listener, and the
//! production `stats_http_app` + real-`mod_gate`-gated `mod_router` merge on
//! a second port-0 listener, both sharing one `Arc<Mutex<RepoStore>>` writer.
//!
//! ## Timestamp control
//! The spec for this harness calls for two batches from the same author more
//! than 900s apart (`groupBatches(rows, 900)` in `mod_page.html`), so the UI
//! renders them as two separate collapsible groups. `RepoStore::apply_submission`
//! stamps every row with `now()` server-side — there is no way to back-date a
//! submission over HTTP, and literally sleeping 900+ real seconds would blow
//! the 15-minute hard cap below to nothing. That two-batch author is the ONE
//! seed row set that strictly *needs* back-dating.
//!
//! Every seed row below (pagination, author_a, two_batch, hostile,
//! acct_banned, acct_noted) goes through `RepoStore::apply_submission_at`
//! (added alongside this harness, store.rs) — identical to
//! `apply_submission` but takes an explicit `created_at` instead of
//! `now()` — not because every row needs a specific timestamp, but because
//! it's the same hook, it's faster (no real signed HTTP round-trip per row),
//! and it keeps seeding uniform. It's a test/tooling-only hook; no
//! production HTTP handler calls it. The signed-wire-submission path itself
//! (real HTTP POST, real signature verification end to end) is already
//! covered by `tests/mod_e2e.rs` and by this harness's own `submit <tag>`
//! command (S7), which does go over a real signed HTTP POST.
//!
//! ## Wire protocol with the driver
//! Prints exactly two lines early, then flushes:
//! ```text
//! MAIN_URL=http://127.0.0.1:<port>
//! MOD_URL=http://127.0.0.1:<port>
//! ```
//! Then reads stdin line by line as a command loop:
//! - `submit <tag>` — one fresh signed submission (new hash each call) from
//!   the harness's "basic" author, via a real signed HTTP POST on the main
//!   listener. Prints `SUBMITTED` (or `ERR <message>` on failure), flushes.
//! - `quit` — exits the loop (and so the test function returns, tearing the
//!   whole process down).
//! - EOF on stdin also exits the loop.
//!
//! A background task force-exits the whole process after 15 minutes
//! regardless of stdin state, so a driver that crashes without sending
//! `quit` can never wedge this harness forever.

use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use naiad_core::{Tag, hash_bytes};
use naiad_netproto::{Account, Op, RepoClient, Report};
use naiad_server::settings::StatsConfig;
use naiad_server::{
    ModHttpState, RepoStore, StatsDb, StatsHttpState, app, mod_gate, mod_router, stats_http_app,
};
use tokio::sync::mpsc;

// ── Harness: real-socket composition (copied/adapted from mod_e2e.rs) ──────────

/// Bind the main serving router on `127.0.0.1:0` and return its base URL.
/// `into_make_service_with_connect_info` because several main-router handlers
/// extract `ConnectInfo<SocketAddr>`, only populated over a real socket.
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
/// mirroring `stats/mod.rs::spawn_stats`'s production composition: the stats
/// router is always mounted; `mod_router` is merged onto it only when the
/// REAL `mod_gate(&cfg, false)` returns `Ok(())`. See `mod_e2e.rs`'s copy of
/// this helper for the full rationale.
async fn spawn_mod(shared: Arc<Mutex<RepoStore>>) -> (String, tempfile::TempDir) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let stats_dir = tempfile::tempdir().unwrap();
    let db_path = stats_dir.path().join("stats.db");
    drop(StatsDb::open(&db_path).expect("StatsDb::open must succeed"));
    let stats_state = Arc::new(
        StatsHttpState::open(&db_path, Instant::now()).expect("StatsHttpState::open must succeed"),
    );
    let stats_router = stats_http_app(stats_state);

    let cfg = StatsConfig {
        enabled: true,
        listen: addr,
        allow_non_loopback: false,
        db_path,
        mod_enabled: true,
    };

    let router = match mod_gate(&cfg, /* read_only */ false) {
        Ok(()) => {
            let state = Arc::new(ModHttpState::new(Arc::clone(&shared), shared));
            stats_router.merge(mod_router(state))
        }
        Err(reason) => panic!("mod_gate unexpectedly denied the mount: {reason}"),
    };

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{addr}"), stats_dir)
}

async fn spawn_composed(
    store: RepoStore,
) -> (String, String, Arc<Mutex<RepoStore>>, tempfile::TempDir) {
    let shared = Arc::new(Mutex::new(store));
    let main_base = spawn_main(Arc::clone(&shared)).await;
    let (mod_base, stats_dir) = spawn_mod(Arc::clone(&shared)).await;
    (main_base, mod_base, shared, stats_dir)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn t(s: &str) -> Tag {
    Tag::parse(s).unwrap_or_else(|e| panic!("bad seed tag {s:?}: {e}"))
}

// ── Entry point ──────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
#[ignore = "manual: drives a real headless browser against this server; run via scripts/mod-ui-browser/run.mjs, not the normal suite"]
async fn serve_for_browser() {
    // Safety net: force-exit regardless of stdin state so a crashed/hung
    // driver can never wedge this process forever.
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(15 * 60)).await;
        eprintln!("serve_for_browser: 15-minute safety cap reached; exiting");
        std::process::exit(1);
    });

    let store = RepoStore::open_in_memory().expect("open_in_memory");
    let t_now = unix_now();

    // ── Authors ──────────────────────────────────────────────────────────────
    let author_a = Account::generate(); // basic author: render + S2 (single-row delete) + report auto-close (S8)
    let author_two_batch = Account::generate(); // S3: two time-separated batches
    let author_hostile = Account::generate(); // S4: hostile tag content
    let author_paginate = Account::generate(); // S11: 220 rows, one author
    let acct_banned = Account::generate(); // pre-seeded banned account
    let acct_noted = Account::generate(); // pre-seeded account with an existing note
    let acct_reporter = Account::generate(); // files the two open reports

    // ── author_paginate: 220 rows, one file each, same author — feed default
    // page size is 200 (mod_page.html's loadFeed), so filtering to just this
    // author already exceeds one page. Seeded FIRST (lowest seq / oldest) so
    // this bulk block sits at the tail of the unfiltered feed instead of
    // burying the small, scenario-distinguishing groups seeded below it
    // beyond page 1. ─────────────────────────────────────────────────────────
    for i in 0..220u32 {
        let h = hash_bytes(format!("pagination-file-{i}").as_bytes());
        let tag = t("test:pagination");
        let sub = author_paginate.sign(Op::Add, &h, &tag);
        store
            .apply_submission_at(&sub, t_now)
            .expect("seed pagination row");
        if i % 50 == 0 {
            eprintln!("serve_for_browser: seeding pagination rows {i}/220");
        }
    }

    // ── author_a: 4 rows across 3 files ─────────────────────────────────────
    let h_a1 = hash_bytes(b"author-a-file-1");
    let h_a2 = hash_bytes(b"author-a-file-2");
    let h_a3 = hash_bytes(b"author-a-file-3"); // reported (report1), then deleted in S8
    let tag_a1_1 = t("character:alpha"); // deleted in S2 (single-row delete, group stays expanded)
    let tag_a1_2 = t("character:beta");
    let tag_a2_1 = t("creator:gamma");
    let tag_a3_1 = t("creator:delta");
    for (h, tag) in [
        (&h_a1, &tag_a1_1),
        (&h_a1, &tag_a1_2),
        (&h_a2, &tag_a2_1),
        (&h_a3, &tag_a3_1),
    ] {
        let sub = author_a.sign(Op::Add, h, tag);
        store
            .apply_submission_at(&sub, t_now)
            .expect("seed author_a row");
    }

    // ── author_two_batch: two batches, >900s apart, older batch inserted
    // first so DESC-by-seq ordering lists the newer batch first — matching
    // "submitted, then a long time later, submitted again" ─────────────────
    let batch1_ts = t_now - 2000;
    let batch2_ts = t_now - 500; // gap = 1500s > groupBatches' 900s threshold
    for i in 0..3u32 {
        let h = hash_bytes(format!("two-batch-file-1-{i}").as_bytes());
        let tag = t(&format!("batch:one-{i}"));
        let sub = author_two_batch.sign(Op::Add, &h, &tag);
        store
            .apply_submission_at(&sub, batch1_ts)
            .expect("seed two_batch batch1 row");
    }
    for i in 0..3u32 {
        let h = hash_bytes(format!("two-batch-file-2-{i}").as_bytes());
        let tag = t(&format!("batch:two-{i}"));
        let sub = author_two_batch.sign(Op::Add, &h, &tag);
        store
            .apply_submission_at(&sub, batch2_ts)
            .expect("seed two_batch batch2 row");
    }

    // ── author_hostile: one file, three hostile tags. Each parses/normalizes
    // to itself byte-for-byte (lowercase already, single-spaced, no leading
    // colon ambiguity) so Tag::parse/verify() accept them unmodified — the
    // nastiest strings the tag domain actually admits. A literal newline is
    // NOT reachable here: Tag::parse's normalize() collapses any whitespace
    // run (including \n) to a single space before Account::sign ever signs
    // it, so a validly-signed submission can never carry a raw newline in
    // its tag — there is nothing to seed for that case. ──────────────────────
    let h_hostile = hash_bytes(b"hostile-file");
    let hostile_tags = [
        "<img src=x onerror=window.__xss=1>",
        "\"><script>window.__xss=2</script>",
        "creator:it's \"quoted\" & <b>bold</b>",
    ];
    for raw in hostile_tags {
        let tag = t(raw);
        assert_eq!(tag.to_string(), raw, "hostile tag must round-trip exactly");
        let sub = author_hostile.sign(Op::Add, &h_hostile, &tag);
        store
            .apply_submission_at(&sub, t_now)
            .expect("seed hostile tag row");
    }

    // ── acct_banned / acct_noted: one submission each so they show up with
    // real activity, then flip the flag/note directly. ──────────────────────
    let h_banned = hash_bytes(b"banned-account-file");
    let sub = acct_banned.sign(Op::Add, &h_banned, &t("creator:zzz-banned"));
    store
        .apply_submission_at(&sub, t_now)
        .expect("seed banned-account row");
    store
        .set_banned(&acct_banned.public_hex(), true)
        .expect("pre-ban acct_banned");

    let h_noted = hash_bytes(b"noted-account-file");
    let sub = acct_noted.sign(Op::Add, &h_noted, &t("creator:zzz-noted"));
    store
        .apply_submission_at(&sub, t_now)
        .expect("seed noted-account row");
    store
        .set_account_note(&acct_noted.public_hex(), Some("pre-existing operator note"))
        .expect("pre-seed acct_noted's note");

    eprintln!(
        "serve_for_browser: seed complete — author_a={} author_two_batch={} author_hostile={} author_paginate={} acct_banned={} acct_noted={} acct_reporter={}",
        author_a.public_hex(),
        author_two_batch.public_hex(),
        author_hostile.public_hex(),
        author_paginate.public_hex(),
        acct_banned.public_hex(),
        acct_noted.public_hex(),
        acct_reporter.public_hex(),
    );

    // ── Spin up the real composed HTTP surface ──────────────────────────────
    let (main_base, mod_base, _shared, _stats_dir) = spawn_composed(store).await;

    // ── Reports (must be real signed HTTP calls on the main listener) ───────
    // report1: targets author_a's h_a3/tag_a3_1 — a file that ALSO has a live
    // feed row, so deleting it from the feed (S8) exercises the auto-close.
    let report1 = Report {
        version: naiad_netproto::PROTOCOL_VERSION,
        hash: h_a3.to_hex(),
        tag: tag_a3_1.to_string(),
        note: Some("looks like spam".to_string()),
    };
    // report2: targets author_hostile's first hostile tag — dismissed (not
    // deleted) in S8, to cover the other closure path.
    let report2 = Report {
        version: naiad_netproto::PROTOCOL_VERSION,
        hash: h_hostile.to_hex(),
        tag: hostile_tags[0].to_string(),
        note: None,
    };
    // report3: a "phantom" report — `insert_report` never validates that
    // (hash, tag) has any corresponding mapping (a moderator may be told
    // about a hash from outside the repo), so this pair was NEVER a real
    // submission. `moderator_delete_mapping`'s UPDATE...WHERE matches on
    // hash_id/tag_id existing at all (not on current status), so re-deleting
    // an already-deleted REAL mapping is idempotent-"deleted" — deleting a
    // pair that was never interned in the first place is the one path that
    // genuinely returns "not_found" every time. S6 uses this pair (not
    // literal cross-page raciness) to deterministically pin the
    // 200-with-failures-rendering-as-success bug.
    let phantom_hash = hash_bytes(b"never-submitted-file").to_hex();
    let report3 = Report {
        version: naiad_netproto::PROTOCOL_VERSION,
        hash: phantom_hash,
        tag: "creator:phantom".to_string(),
        note: Some("hash reported from outside this repo".to_string()),
    };
    {
        let main_base_c = main_base.clone();
        let (r1, r2, r3) = tokio::task::spawn_blocking(move || {
            let client = RepoClient::new(&main_base_c);
            let r1 = client.report(&acct_reporter, &report1);
            let r2 = client.report(&acct_reporter, &report2);
            let r3 = client.report(&acct_reporter, &report3);
            (r1, r2, r3)
        })
        .await
        .expect("report task join");
        r1.expect("report1 must be accepted");
        r2.expect("report2 must be accepted");
        r3.expect("report3 must be accepted");
    }

    println!("MAIN_URL={main_base}");
    println!("MOD_URL={mod_base}");
    std::io::stdout().flush().expect("flush stdout");

    // ── Command loop ─────────────────────────────────────────────────────────
    // naiad-server's tokio dependency doesn't enable the `io-std` feature (no
    // production code needs async stdin), so a plain OS thread reads stdin
    // synchronously and forwards each line over a channel to this async loop
    // — cheaper than pulling in a tokio feature solely for a test harness.
    let author_a = Arc::new(author_a);
    let mut submit_counter: u64 = 0;
    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            match line {
                Ok(l) => {
                    if line_tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        // tx dropped here on EOF/error, so line_rx.recv() below yields None.
    });
    loop {
        let line = match line_rx.recv().await {
            Some(l) => l,
            None => break, // EOF
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "quit" {
            break;
        } else if let Some(tag_text) = line.strip_prefix("submit ") {
            submit_counter += 1;
            let tag_text = tag_text.trim();
            let tag = match Tag::parse(tag_text) {
                Ok(t) => t,
                Err(e) => {
                    println!("ERR bad tag {tag_text:?}: {e}");
                    std::io::stdout().flush().ok();
                    continue;
                }
            };
            let h = hash_bytes(format!("live-submit-target-{submit_counter}").as_bytes());
            let sub = author_a.sign(Op::Add, &h, &tag);
            let acct_c = Arc::clone(&author_a);
            let main_base_c = main_base.clone();
            let res = tokio::task::spawn_blocking(move || {
                let client = RepoClient::new(&main_base_c);
                client.submit(&acct_c, &sub)
            })
            .await
            .expect("submit task join");
            match res {
                Ok(()) => println!("SUBMITTED"),
                Err(e) => println!("ERR submit failed: {e}"),
            }
            std::io::stdout().flush().ok();
        } else {
            println!("ERR unknown command: {line:?}");
            std::io::stdout().flush().ok();
        }
    }
}
