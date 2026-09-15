//! The daemon's operation layer: synchronous functions over `&Db` that wire the
//! indexer and database together. HTTP handlers call these inside
//! `spawn_blocking`; ops tests call them directly. Kept free of HTTP/async.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use naiad_api::{PullKeyFingerprint, PullResumeLeg, PullResumeToken, PushRowError};
use naiad_core::{FileMetadata, FileRecord, Hash, Tag};
use naiad_db::{
    BlockKind, BlockRule, Db, DeltaEdgeInput, EdgeKind, Expansion, FileListing, LocalService,
    MergeProgress, MergeStats, MergeSub, PushRow, ReadScope, RelationEdgeRow, RelationMergeStats,
    ServiceRelationStatus, SharedService,
};
use naiad_indexer::{ScanError, extract_metadata, fingerprint, hash_file, walk};
use naiad_netproto::{
    Account, ApplySub, AuthoredEdge, Caps, DeltaEdge, DeltaMapping, EdgeStatus, HashDomain,
    MappingStatus, Op, PullMode, RelKind, RepoClient, Report, SubmitFailure, bucket_key,
    bucket_upper, effective_prefix_bits, effective_prefix_bits_floored,
};
use rayon::iter::{ParallelBridge, ParallelIterator};

use crate::lock::LockRecover;

// ── Caps cache ────────────────────────────────────────────────────────────────

/// Fetch-once cache for per-service `GET /repo/caps` responses. Avoids a
/// network round-trip on every reject or report for the same service. No TTL:
/// caps are stable once advertised (pre-alpha, so cache lives with the daemon).
///
/// Also owns the per-process SHA-256 backfill skip set (#152): file IDs that
/// failed to open during a backfill pass are added here and bypassed on
/// subsequent passes so repeated pulls don't re-incur open-timeout costs.
/// The skip set is owned here (not a `static`) so integration tests that
/// create a fresh [`CapsCache::new()`] get a clean skip set with no
/// cross-test contamination.
///
/// Used from `spawn_blocking` (sync context); no async primitives here.
pub struct CapsCache {
    inner: Mutex<HashMap<i64, Caps>>,
    /// Count of actual network fetches — useful for asserting cache deduplication
    /// in tests.
    fetch_count: AtomicUsize,
    /// File IDs that failed to open during a sha256 backfill pass in this
    /// process session. Bypassed on subsequent passes to avoid re-paying
    /// open-timeout costs for persistently unreadable files (e.g., files on a
    /// disconnected SMB share). Resets to empty on process restart or when a
    /// new `CapsCache` is created for tests.
    pub(crate) sha256_backfill_skip: Mutex<HashSet<i64>>,
    /// (service_id, domain) pairs already warned about an out-of-reach floor this
    /// session (#179). Gates the one-shot sync-log line and toast so a repeated
    /// pull does not re-warn. Session lifetime (cleared on process restart / a
    /// fresh CapsCache), same as sha256_backfill_skip.
    pub(crate) floor_clamp_warned: Mutex<HashSet<(i64, HashDomain)>>,
    /// Per-service pending clamp notices (#179), drained by the pull handler to
    /// populate the response DTO's advisory field so the UI can toast. A notice
    /// is pushed only on the first clamp (gated by floor_clamp_warned), so
    /// draining yields at most one notice per repo+domain per session.
    pub(crate) pending_notices: Mutex<HashMap<i64, Vec<String>>>,
    /// Per-service-URL client cache. One
    /// `RepoClient` (hence one ureq connection pool) is shared by the caps
    /// fetch and every pull cycle for a given URL, so within a session the
    /// TCP+TLS handshake is paid once, not once per pull. Keyed by the
    /// trimmed service URL — the same key space `RepoClient::new` normalises
    /// to (`base_url.trim_end_matches('/')`). Session lifetime, cleared with a
    /// fresh `CapsCache` (test isolation), same as the other fields here.
    clients: Mutex<HashMap<String, Arc<RepoClient>>>,
}

impl CapsCache {
    /// Create a new, empty caps cache.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(HashMap::new()),
            fetch_count: AtomicUsize::new(0),
            sha256_backfill_skip: Mutex::new(HashSet::new()),
            floor_clamp_warned: Mutex::new(HashSet::new()),
            pending_notices: Mutex::new(HashMap::new()),
            clients: Mutex::new(HashMap::new()),
        })
    }

    /// Cached caps for `service_id` without a network fetch. `None` if the repo
    /// has not been handshaken yet this session.
    #[must_use]
    pub fn peek(&self, service_id: i64) -> Option<Caps> {
        self.inner.lock().unwrap().get(&service_id).cloned()
    }

    /// Return the number of actual `/repo/caps` network fetches performed so far.
    ///
    /// Gated to test/debug builds only. Integration tests compile in debug mode
    /// (`debug_assertions = true`), so this is visible in all test configurations.
    #[cfg(any(test, debug_assertions))]
    #[must_use]
    pub fn fetch_count(&self) -> usize {
        self.fetch_count.load(Ordering::Relaxed)
    }

    /// Seed the cache with pre-built caps, bypassing a network fetch.
    ///
    /// Test-only: lets integration tests plant known caps (e.g. a specific
    /// `PullMode::Bucketed { prefix_bits }` and `count`) without starting a real
    /// repo server. Production code always uses `get_or_fetch`.
    #[cfg(test)]
    pub fn seed(&self, service_id: i64, caps: Caps) {
        self.inner.lock().unwrap().insert(service_id, caps);
    }

    /// Drain the first pending notice for `service_id` (#179). Returns `None`
    /// when the queue is empty (the common case) or no floor notice has been
    /// raised for this service yet this session.
    ///
    /// Used by pull handlers to surface the advisory in their response DTO, and
    /// by integration tests to verify warn-once behaviour. At most one notice
    /// per (service, domain) per session, so draining the first is sufficient.
    pub fn drain_pending_notice(&self, service_id: i64) -> Option<String> {
        self.pending_notices
            .lock_recover()
            .get_mut(&service_id)
            .and_then(|v| {
                if v.is_empty() {
                    None
                } else {
                    Some(v.remove(0))
                }
            })
    }

    /// Return a shared client for `url`, constructing and caching one on first
    /// use. The returned `Arc<RepoClient>` shares its ureq connection pool with
    /// every other caller for the same URL this session.
    #[must_use]
    pub fn client(&self, url: &str) -> Arc<RepoClient> {
        // Key on the same normalised form RepoClient stores internally so
        // "http://h/" and "http://h" collapse to one entry.
        let key = url.trim_end_matches('/').to_string();
        let mut map = self.clients.lock_recover();
        map.entry(key)
            .or_insert_with(|| Arc::new(RepoClient::new(url)))
            .clone()
    }

    /// Return cached caps for `service_id`, or fetch from `url` and cache the
    /// result. A fetch failure is not cached — the next call will retry.
    pub fn get_or_fetch(&self, service_id: i64, url: &str) -> anyhow::Result<Caps> {
        // Fast path: already cached.
        if let Some(caps) = self.inner.lock().unwrap().get(&service_id) {
            return Ok(caps.clone());
        }
        // Slow path: fetch off-lock.
        self.fetch_count.fetch_add(1, Ordering::Relaxed);
        let caps = self
            .client(url)
            .fetch_caps()
            .with_context(|| format!("fetching caps from {url}"))?;
        tracing::debug!(target: "sync", service_id, %url, mode = ?caps.mode, "caps fetched (cache miss)");
        self.inner.lock().unwrap().insert(service_id, caps.clone());
        Ok(caps)
    }
}

impl Default for CapsCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            fetch_count: AtomicUsize::new(0),
            sha256_backfill_skip: Mutex::new(HashSet::new()),
            floor_clamp_warned: Mutex::new(HashSet::new()),
            pending_notices: Mutex::new(HashMap::new()),
            clients: Mutex::new(HashMap::new()),
        }
    }
}

/// How a scan shares the machine. `Interactive` (user-invoked `/api/scan`)
/// uses every core and pays a pre-count pass for progress totals.
/// `Background` (startup catch-up) caps hashing threads and skips the
/// pre-count so it cannot monopolize the disk the UI is reading from (#50).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanProfile {
    Interactive,
    Background,
}

/// Hashing threads for a background scan: a fraction of the machine, never
/// fewer than 2 (hashing overlaps I/O) and never more than 4.
fn background_scan_threads() -> usize {
    std::thread::available_parallelism().map_or(2, |n| (n.get() / 4).clamp(2, 4))
}

/// How many classified files to accumulate before taking the DB lock to write
/// them. Bounds how long any single scan holds the lock, so other requests
/// (search, thumbnails, tag edits) interleave between bursts.
const SCAN_WRITE_BATCH: usize = 256;

/// Emit a progress log line every this many processed files during a scan.
const SCAN_PROGRESS_INTERVAL: u64 = 1000;

/// A snapshot of present locations' `(size, mtime)` keyed by path, used to skip
/// re-hashing unchanged files. See [`Db::present_fingerprints`].
type Known = HashMap<PathBuf, (u64, Option<i64>)>;

/// Per-file tag entries from a snapshot or bucket response, keyed by blake3 identity.
/// Each row is `(blake3_hash, [(tag, optional_origin_url)])`.
type TaggedEntries = Vec<(Hash, Vec<(Tag, Option<String>)>)>;

/// Outcome of importing a folder.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImportSummary {
    /// Files successfully hashed and stored (a location touched this scan).
    pub imported: u64,
    /// Entries that could not be read (reported, not fatal).
    pub errors: u64,
    /// Locations marked missing by the post-scan reconcile pass.
    pub marked_missing: u64,
}

/// One file's resolved write action, produced lock-free in [`classify`] and
/// applied under the DB lock in [`persist`].
enum Pending {
    /// Unchanged since the last scan: re-stamp its location, no content rewrite.
    Touch {
        path: PathBuf,
        created_at: Option<i64>,
    },
    /// New or changed: insert/upsert the content row + location, with metadata.
    Store(Box<FileRecord>, FileMetadata),
}

/// Classify one walked path **without holding the DB lock**: a file whose
/// stat'd `(size, mtime)` matches `known` is unchanged and skips the re-hash
/// (`Touch`); otherwise it is hashed and its metadata extracted (`Store`). This
/// is where the expensive, I/O-bound work lives, so callers can run it off-lock.
fn classify(path: PathBuf, known: &Known) -> std::result::Result<Pending, ScanError> {
    let fp = fingerprint(&path)?;
    if known.get(&path) == Some(&(fp.size, fp.mtime)) {
        return Ok(Pending::Touch {
            path,
            created_at: fp.created_at,
        });
    }
    let rec = hash_file(&path)?;
    let meta = extract_metadata(&rec.path);
    Ok(Pending::Store(Box::new(rec), meta))
}

/// Walk `root` and [`classify`] every entry **in parallel** on the rayon pool,
/// delivering each result to `on_result` sequentially on the calling thread.
///
/// Hashing is the scan's bottleneck and modern drives serve concurrent reads
/// well, so classification fans out across cores; the consumer side (DB writes,
/// progress callbacks) stays single-threaded, preserving the callers' locking
/// discipline. Results arrive in no particular order. The channel is bounded so
/// hashers stall rather than buffer unboundedly when the consumer is flushing.
///
/// `num_threads` is passed to rayon's [`ThreadPoolBuilder::num_threads`]; `0`
/// means rayon's default (all logical cores). Pass a small value for
/// background scans that must not starve interactive requests.
///
/// # Errors
/// Propagates the first error returned by `on_result` (a database failure);
/// per-file classify errors are delivered as `Err(ScanError)` items instead.
fn classify_walk(
    root: &Path,
    known: &Known,
    num_threads: usize,
    mut on_result: impl FnMut(std::result::Result<Pending, ScanError>) -> naiad_db::Result<()>,
) -> naiad_db::Result<()> {
    let (tx, rx) = std::sync::mpsc::sync_channel(SCAN_WRITE_BATCH);
    // A private pool, not the global one: these workers park on `tx.send`
    // whenever the DB flush is the bottleneck, and parked workers on the
    // global pool starve every other rayon user in the process — progressive
    // JPEG thumbnail decodes wedged behind a slow scan for its whole
    // duration (#65).
    let pool = rayon::ThreadPoolBuilder::new()
        .thread_name(|i| format!("naiad-scan-{i}"))
        .num_threads(num_threads)
        .build();
    std::thread::scope(|s| {
        s.spawn(move || {
            let fan_out = move || {
                walk(root).par_bridge().for_each_with(tx, |tx, entry| {
                    // A send error means the consumer bailed on a DB error and
                    // dropped the receiver; nothing to do but stop caring.
                    let _ = tx.send(entry.and_then(|p| classify(p, known)));
                });
            };
            match pool {
                Ok(pool) => pool.install(fan_out),
                // Pool creation failing (thread spawn refusal) is unheard of;
                // degrade to the old shared-pool behavior rather than failing
                // the scan.
                Err(e) => {
                    tracing::warn!(target: "scan", "scan: private rayon pool unavailable, using global: {e}");
                    // Degraded path: runs on the global rayon pool, so Background's
                    // thread cap is NOT enforced here (pool creation failed).
                    fan_out();
                }
            }
        });
        for res in rx {
            on_result(res)?;
        }
        Ok(())
    })
}

/// Apply one classified item to `db` (the caller holds the lock). Stamps the
/// touched/stored location with `marker`.
fn persist(db: &Db, item: &Pending, marker: i64) -> naiad_db::Result<()> {
    match item {
        Pending::Touch { path, created_at } => {
            db.touch_location(path, marker, *created_at)?;
        }
        Pending::Store(rec, meta) => {
            db.insert_file(rec, marker)?;
            // Best-effort metadata pass; only write when something was found so
            // non-image imports don't issue a pointless UPDATE.
            if *meta != FileMetadata::default() {
                db.update_metadata(&rec.hash, meta)?;
            }
        }
    }
    Ok(())
}

/// Emit a `scan progress` info line every [`SCAN_PROGRESS_INTERVAL`] files.
/// `last_logged` is updated to `processed` on each emission so the gate rearms.
fn log_scan_progress(root: &Path, processed: u64, last_logged: &mut u64, started: Instant) {
    if processed - *last_logged >= SCAN_PROGRESS_INTERVAL {
        let elapsed = started.elapsed().as_secs_f64();
        let rate = (processed as f64 / elapsed.max(0.001)) as u64;
        tracing::info!(
            target: "scan",
            root = %root.display(),
            processed,
            elapsed_secs = elapsed,
            rate_per_sec = rate,
            "scan progress"
        );
        *last_logged = processed;
    }
}

/// Scan `root`, hashing each file and storing it in `db`.
///
/// Unchanged files (matching size + mtime) skip the re-hash. Unreadable entries
/// are counted in [`ImportSummary::errors`] and their paths are passed to
/// `on_error`; they do not abort the import.
///
/// This direct-`&Db` form runs the whole scan against one handle (used by the
/// CLI-less in-process tests); the daemon's HTTP handler uses
/// [`scan_streaming`], which hashes off-lock.
///
/// # Errors
/// Returns an error only on a database failure (an indexing failure of a single
/// file is non-fatal and reported via `on_error`).
pub fn import_path(
    db: &Db,
    root: impl AsRef<Path>,
    mut on_error: impl FnMut(&ScanError),
) -> naiad_db::Result<ImportSummary> {
    // Absolutize so stored location paths match live watch-event paths, and
    // register the folder as a watched root.
    let root = std::path::absolute(root.as_ref()).unwrap_or_else(|_| root.as_ref().to_path_buf());
    db.add_root(&root)?;

    let known = db.present_fingerprints()?;
    // Allocate a monotonic scan marker: strictly greater than every existing
    // location's last_seen. Every location touched this scan is stamped with it,
    // so the reconcile below cleanly flips anything older.
    let marker = db.next_scan_marker()?;

    let mut summary = ImportSummary::default();
    let scan_start = Instant::now();
    let mut processed_total: u64 = 0;
    let mut last_progress_log: u64 = 0;
    // 0 = rayon default (all cores): import_path is a direct-&Db call used by
    // tests and the CLI, neither of which competes with interactive HTTP requests.
    classify_walk(&root, &known, 0, |res| {
        match res {
            Ok(item) => {
                persist(db, &item, marker)?;
                summary.imported += 1;
            }
            Err(err) => {
                on_error(&err);
                summary.errors += 1;
            }
        }
        processed_total += 1;
        log_scan_progress(&root, processed_total, &mut last_progress_log, scan_start);
        Ok(())
    })?;
    // Reconcile only this root's subtree: scanning one folder must never flip
    // another watched folder's locations to missing.
    summary.marked_missing = db.mark_missing_under_before(&root, marker)?;
    let elapsed = scan_start.elapsed().as_secs_f64();
    tracing::info!(
        target: "scan",
        root = %root.display(),
        imported = summary.imported,
        errors = summary.errors,
        marked_missing = summary.marked_missing,
        elapsed_secs = elapsed,
        "import finished"
    );
    Ok(summary)
}

/// Scan `root` while holding the DB lock only in short bursts.
///
/// The walk, hashing, and metadata extraction — the slow, I/O-bound work — run
/// entirely off-lock and fan out across the rayon pool ([`classify_walk`]); the
/// lock is taken only to snapshot fingerprints up front,
/// to flush each [`SCAN_WRITE_BATCH`]-sized batch of writes, and to reconcile at
/// the end. This keeps a long scan from freezing every other request behind the
/// single `Mutex<Db>`. Same semantics and [`ImportSummary`] as [`import_path`].
///
/// `profile` controls how the scan shares the machine:
/// - [`ScanProfile::Interactive`]: uses all cores, pays a pre-count traversal
///   so `on_progress`'s `total` argument carries an accurate file count.
/// - [`ScanProfile::Background`]: caps hashing threads (see
///   [`background_scan_threads`]) and skips the pre-count; `on_progress`'s
///   `total` is always `0` (meaning "unknown") to avoid monopolizing the disk.
///
/// # Errors
/// Returns an error only on a database failure; per-file indexing failures are
/// reported via `on_error` and do not abort the scan.
pub fn scan_streaming(
    db: &Mutex<Db>,
    root: impl AsRef<Path>,
    profile: ScanProfile,
    mut on_error: impl FnMut(&ScanError),
    mut on_progress: impl FnMut(u64, u64, u64),
) -> naiad_db::Result<ImportSummary> {
    let root = std::path::absolute(root.as_ref()).unwrap_or_else(|_| root.as_ref().to_path_buf());

    // Resolve profile → (rayon thread cap, pre-count total) together so the
    // tradeoffs are co-located. threads=0 is rayon's default (all cores).
    // total=0 means "unknown" (Background skips the extra traversal).
    let (threads, total) = match profile {
        ScanProfile::Interactive => (0, walk(&root).filter(Result::is_ok).count() as u64),
        ScanProfile::Background => (background_scan_threads(), 0),
    };

    tracing::info!(target: "scan", root = %root.display(), total, threads, "scan started");

    // Brief lock: register the root, snapshot known fingerprints, take a marker.
    let (known, marker) = {
        let db = db.lock_recover();
        db.add_root(&root)?;
        (db.present_fingerprints()?, db.next_scan_marker()?)
    };

    let mut summary = ImportSummary::default();
    let scan_start = Instant::now();
    let mut processed_total: u64 = 0;
    let mut last_progress_log: u64 = 0;
    let mut batch: Vec<Pending> = Vec::with_capacity(SCAN_WRITE_BATCH);
    classify_walk(&root, &known, threads, |res| {
        match res {
            Ok(item) => batch.push(item),
            Err(err) => {
                on_error(&err);
                summary.errors += 1;
                on_progress(summary.imported, summary.errors, total);
            }
        }
        processed_total += 1;
        log_scan_progress(&root, processed_total, &mut last_progress_log, scan_start);
        if batch.len() >= SCAN_WRITE_BATCH {
            flush(db, &batch, marker)?;
            summary.imported += batch.len() as u64;
            batch.clear();
            on_progress(summary.imported, summary.errors, total);
        }
        Ok(())
    })?;
    if !batch.is_empty() {
        flush(db, &batch, marker)?;
        summary.imported += batch.len() as u64;
        on_progress(summary.imported, summary.errors, total);
    }

    summary.marked_missing = {
        let db = db.lock_recover();
        db.mark_missing_under_before(&root, marker)?
    };
    let elapsed = scan_start.elapsed().as_secs_f64();
    tracing::info!(
        target: "scan",
        root = %root.display(),
        imported = summary.imported,
        errors = summary.errors,
        marked_missing = summary.marked_missing,
        elapsed_secs = elapsed,
        "scan finished"
    );
    Ok(summary)
}

/// A single progress observation emitted by [`rescan_roots`], at write-batch
/// cadence within a root and once at each root boundary. Carries a running,
/// cross-root tally so a caller can surface catch-up scan progress without
/// tracking per-root state itself.
#[derive(Clone, Debug)]
pub struct RescanProgress {
    /// Registered roots fully scanned so far.
    pub roots_done: usize,
    /// Total registered roots to scan.
    pub roots_total: usize,
    /// Files imported across all roots so far.
    pub imported: u64,
    /// Per-file indexing errors across all roots so far.
    pub errors: u64,
    /// The root currently being scanned, or `None` at a root boundary.
    pub current: Option<PathBuf>,
}

/// Catch-up rescan of every registered root, run at startup: picks up files an
/// interrupted import never flushed and files added while the daemon was down —
/// the live watcher only sees events that happen while it is running. Rescans
/// via [`scan_streaming`], so unchanged files take the fingerprint-only fast
/// path and other requests interleave between write bursts.
///
/// A root whose directory is currently unavailable (unmounted drive, detached
/// share) is skipped with a warning: scanning it would walk nothing and then
/// reconcile the whole subtree to missing. Per-file scan errors are logged and
/// counted, not fatal.
///
/// Progress ticks are emitted via `on_progress` at write-batch cadence within
/// each root and once at each root boundary.
///
/// # Errors
/// Returns an error only on a database failure.
pub fn rescan_roots(
    db: &Mutex<Db>,
    mut on_progress: impl FnMut(RescanProgress),
) -> naiad_db::Result<ImportSummary> {
    let roots = db.lock_recover().list_roots()?;
    let roots_total = roots.len();
    tracing::info!(target: "scan", roots = roots_total, "catch-up scan started");
    let mut total = ImportSummary::default();
    let mut roots_done = 0usize;
    for root in roots {
        if !root.is_dir() {
            tracing::warn!(target: "scan", root = %root.display(), "catch-up scan: root unavailable, skipping");
            roots_done += 1;
            on_progress(RescanProgress {
                roots_done,
                roots_total,
                imported: total.imported,
                errors: total.errors,
                current: None,
            });
            continue;
        }
        // Base tallies for this root, so the per-batch closure can report a
        // running cross-root total (scan_streaming's counts are per-root).
        let base_imported = total.imported;
        let base_errors = total.errors;
        let current = Some(root.clone());
        let s = scan_streaming(
            db,
            &root,
            ScanProfile::Background,
            |e| tracing::warn!(target: "scan", "catch-up scan: {e}"),
            |imported, errors, _total| {
                on_progress(RescanProgress {
                    roots_done,
                    roots_total,
                    imported: base_imported + imported,
                    errors: base_errors + errors,
                    current: current.clone(),
                });
            },
        )?;
        total.imported += s.imported;
        total.errors += s.errors;
        total.marked_missing += s.marked_missing;
        roots_done += 1;
        on_progress(RescanProgress {
            roots_done,
            roots_total,
            imported: total.imported,
            errors: total.errors,
            current: None,
        });
    }
    Ok(total)
}

/// Flush a batch of classified items under one brief lock acquisition, inside
/// a single transaction — one WAL commit per batch instead of one per
/// statement, which is what makes imports write-bound-cheap rather than
/// fsync-bound.
fn flush(db: &Mutex<Db>, batch: &[Pending], marker: i64) -> naiad_db::Result<()> {
    let db = db.lock_recover();
    db.with_tx(|db| {
        for item in batch {
            persist(db, item, marker)?;
        }
        Ok(())
    })
}

/// Reindex a single created/modified path: hash it and upsert its location. If
/// the file vanished between the watch event and now, fall through to marking it
/// missing (handling the rename/delete race).
///
/// # Errors
/// Returns an error on a hash/IO failure that is not "file not found", or on a
/// database failure.
pub fn reindex_upsert(db: &Db, path: &Path) -> Result<()> {
    match hash_file(path) {
        Ok(record) => {
            db.insert_file(&record, db.next_scan_marker()?)?;
            let meta = extract_metadata(&record.path);
            if meta != FileMetadata::default() {
                db.update_metadata(&record.hash, &meta)?;
            }
            Ok(())
        }
        Err(e) if e.source.kind() == std::io::ErrorKind::NotFound => {
            db.mark_missing_path(path)?;
            Ok(())
        }
        Err(e) => Err(anyhow!(e).context(format!("reindexing {}", path.display()))),
    }
}

/// Reindex a removed path: mark its location, and any descendants, missing.
///
/// # Errors
/// Returns an error on a database failure.
pub fn reindex_remove(db: &Db, path: &Path) -> Result<()> {
    db.mark_missing_path(path)?;
    Ok(())
}

/// Register `path` as a watched root.
///
/// # Errors
/// Returns an error on a database failure.
pub fn register_root(db: &Db, path: &Path) -> Result<()> {
    db.add_root(path)?;
    tracing::info!(target: "scan", root = %path.display(), "root registered");
    Ok(())
}

/// List watched roots.
///
/// # Errors
/// Returns an error on a database failure.
pub fn list_roots(db: &Db) -> Result<Vec<PathBuf>> {
    Ok(db.list_roots()?)
}

/// Stop watching `path`. Returns whether a root was removed.
///
/// # Errors
/// Returns an error on a database failure.
pub fn remove_root(db: &Db, path: &Path) -> Result<bool> {
    let removed = db.remove_root(path)?;
    if removed {
        tracing::info!(target: "scan", root = %path.display(), "root removed");
    }
    Ok(removed)
}

/// Mark every indexed location under `path` missing (`present = 0`) so it drops
/// out of search results. Reversible via a re-scan; never deletes rows. Returns
/// the number of locations newly hidden.
///
/// # Errors
/// Returns an error on a database failure.
pub fn mark_missing_under(db: &Db, path: &Path) -> Result<u64> {
    Ok(db.mark_missing_path(path)?)
}

/// Resolve a file reference to a `files.id`. A 64-char lowercase-hex string is
/// treated as a BLAKE3 hash; anything else is treated as a filesystem path.
///
/// # Errors
/// Returns an error if the reference is an invalid hash, the query fails, or no
/// file matches (the file must be scanned into the library first).
pub fn resolve_file(db: &Db, reference: &str) -> Result<i64> {
    let is_hash = reference.len() == 64
        && reference
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase() && b <= b'f');
    let found = if is_hash {
        let hash = reference
            .parse::<Hash>()
            .with_context(|| format!("parsing hash {reference}"))?;
        db.file_id_by_hash(&hash)?
    } else {
        db.file_id_by_path(Path::new(reference))?
    };
    found.ok_or_else(|| anyhow!("{reference}: not in library; scan it first"))
}

/// Add each tag in `tags` to the referenced file, in the local service.
/// Tags are normalized via [`naiad_core::Tag::parse`]; re-adding is idempotent.
///
/// # Errors
/// Returns an error if the file cannot be resolved, a tag fails to parse, or a
/// database operation fails.
pub fn add_tags(db: &Db, reference: &str, tags: &[String]) -> Result<()> {
    let file_id = resolve_file(db, reference)?;
    let service_id = db.local_service_id()?;
    for raw in tags {
        let tag = Tag::parse(raw).with_context(|| format!("parsing tag {raw:?}"))?;
        let tag_id = db.intern_tag(&tag)?;
        db.add_mapping(file_id, tag_id, service_id)?;
    }
    tracing::info!(target: "tags", file = %reference, ?tags, "tags added");
    Ok(())
}

/// Remove each tag in `tags` from the referenced file's local-service mappings.
/// Removing a tag the file does not have is a no-op.
///
/// # Errors
/// Returns an error if the file cannot be resolved, a tag fails to parse, or a
/// database operation fails.
pub fn remove_tags(db: &Db, reference: &str, tags: &[String]) -> Result<()> {
    let file_id = resolve_file(db, reference)?;
    let service_id = db.local_service_id()?;
    for raw in tags {
        let tag = Tag::parse(raw).with_context(|| format!("parsing tag {raw:?}"))?;
        let tag_id = db.intern_tag(&tag)?;
        db.remove_mapping(file_id, tag_id, service_id)?;
    }
    tracing::info!(target: "tags", file = %reference, ?tags, "tags removed");
    Ok(())
}

/// List the referenced file's tags, ordered by namespace then subtag.
///
/// # Errors
/// Returns an error if the file cannot be resolved or the query fails.
pub fn list_tags(db: &Db, reference: &str) -> Result<Vec<Tag>> {
    let file_id = resolve_file(db, reference)?;
    Ok(db.tags_of(file_id)?)
}

/// [`list_tags`] with provenance: one row per literal stored mapping, carrying
/// the storing service's display name and the row status.
///
/// # Errors
/// Returns an error if the file cannot be resolved or the query fails.
pub fn list_tags_with_provenance(db: &Db, reference: &str) -> Result<Vec<naiad_db::RawMappingRow>> {
    let file_id = resolve_file(db, reference)?;
    Ok(db.tags_of_with_provenance(file_id)?)
}

/// Parse and intern a tag string, returning its id.
fn intern_ref(db: &Db, raw: &str) -> Result<i64> {
    let tag = Tag::parse(raw).with_context(|| format!("parsing tag {raw:?}"))?;
    Ok(db.intern_tag(&tag)?)
}

/// List the referenced file's effective (computed) tags under `scope`, each
/// rendered as a display string. Pulled-only tags are prefixed with `*` so the
/// CLI/gallery can show provenance without a richer wire type.
///
/// # Errors
/// Returns an error if the file cannot be resolved or a query fails.
pub fn display_tags(db: &Db, reference: &str, scope: ReadScope) -> Result<Vec<String>> {
    let file_id = resolve_file(db, reference)?;
    let tags = db.display_tags_of(file_id, scope)?;
    Ok(tags.into_iter().map(render_tag).collect())
}

/// Render an effective tag with a leading `*` iff it is pulled-only.
fn render_tag(t: naiad_db::TagWithPresence) -> String {
    match t.presence {
        naiad_db::TagPresence::Pulled => format!("*{}", t.tag),
        _ => t.tag.to_string(),
    }
}

/// The referenced file's effective tags with per-tag supporting authors and
/// their current trust weights — the detailed analogue of [`display_tags`].
///
/// # Errors
/// Returns an error if the file cannot be resolved or a query fails.
pub fn display_tags_detailed(
    db: &Db,
    reference: &str,
    scope: ReadScope,
) -> Result<Vec<naiad_db::TagDetail>> {
    let file_id = resolve_file(db, reference)?;
    Ok(db.display_tags_detailed(file_id, scope)?)
}

/// Relation sections for one tag: aliases, parents, and children, each capped
/// to `cap` items (clamped to `1..=10` by the caller). Optionally anchored to
/// `file` (a 64-char hex hash string) to determine `via_alias`.
///
/// A malformed or unknown file hash resolves to `None` — not an error. A
/// malformed `tag` propagates as an error (maps to 400 by the HTTP layer).
///
/// # Errors
/// Returns an error if `tag` fails to parse or a database query fails.
pub fn tag_relations(
    db: &Db,
    tag: &str,
    file: Option<&str>,
    scope: ReadScope,
    cap: usize,
) -> Result<naiad_db::TagRelations> {
    let tag = Tag::parse(tag).with_context(|| format!("parsing tag {tag:?}"))?;
    // Optional file: parse as a hex hash; silently map unknown refs to None.
    let file_id: Option<i64> = match file {
        Some(hex) => {
            if let Ok(hash) = hex.parse::<Hash>() {
                db.file_id_by_hash(&hash)?
            } else {
                None
            }
        }
        None => None,
    };
    Ok(db.tag_relations(&tag, file_id, scope, cap)?)
}

/// Alias `bad` to `ideal` on the local service.
///
/// # Errors
/// Returns an error if a tag fails to parse, the tags are equal, or a database
/// operation fails.
pub fn add_sibling(db: &Db, bad: &str, ideal: &str) -> Result<()> {
    let service_id = db.local_service_id()?;
    let bad_id = intern_ref(db, bad)?;
    let ideal_id = intern_ref(db, ideal)?;
    db.add_sibling(bad_id, ideal_id, service_id)?;
    Ok(())
}

/// Remove the sibling alias for `bad` on the local service.
///
/// # Errors
/// Returns an error if the tag fails to parse or a database operation fails.
pub fn remove_sibling(db: &Db, bad: &str) -> Result<()> {
    let service_id = db.local_service_id()?;
    let bad_id = intern_ref(db, bad)?;
    db.remove_sibling(bad_id, service_id)?;
    Ok(())
}

/// List the local service's sibling aliases as `(bad, ideal)` pairs.
///
/// # Errors
/// Returns an error if a query fails.
pub fn list_siblings(db: &Db) -> Result<Vec<(Tag, Tag)>> {
    let service_id = db.local_service_id()?;
    Ok(db.list_siblings(service_id)?)
}

/// Imply `parent` from `child` on the local service.
///
/// # Errors
/// Returns an error if a tag fails to parse, the tags are equal, or a database
/// operation fails.
pub fn add_parent(db: &Db, child: &str, parent: &str) -> Result<()> {
    let service_id = db.local_service_id()?;
    let child_id = intern_ref(db, child)?;
    let parent_id = intern_ref(db, parent)?;
    db.add_parent(child_id, parent_id, service_id)?;
    Ok(())
}

/// Remove the implication `child -> parent` on the local service.
///
/// # Errors
/// Returns an error if a tag fails to parse or a database operation fails.
pub fn remove_parent(db: &Db, child: &str, parent: &str) -> Result<()> {
    let service_id = db.local_service_id()?;
    let child_id = intern_ref(db, child)?;
    let parent_id = intern_ref(db, parent)?;
    db.remove_parent(child_id, parent_id, service_id)?;
    Ok(())
}

/// List the local service's parent implications as `(child, parent)` pairs.
///
/// # Errors
/// Returns an error if a query fails.
pub fn list_parents(db: &Db) -> Result<Vec<(Tag, Tag)>> {
    let service_id = db.local_service_id()?;
    Ok(db.list_parents(service_id)?)
}

/// Every relation edge across all services, with provenance (`relation list`).
///
/// # Errors
/// Returns an error if a query fails.
pub fn list_relations(db: &Db) -> Result<Vec<RelationEdgeRow>> {
    Ok(db.list_relation_edges()?)
}

/// Per-service relation counts and last-pull time (`relation status`).
///
/// # Errors
/// Returns an error if a query fails.
pub fn relation_status(db: &Db) -> Result<Vec<ServiceRelationStatus>> {
    Ok(db.relation_status()?)
}

/// Add a block rule. `kind` is `"tag"`, `"tag_pattern"`, or `"author"`.
///
/// # Errors
/// Returns an error if `kind` is unknown or `target` is invalid for it.
pub fn add_block(db: &Db, kind: &str, target: &str, note: Option<&str>) -> Result<i64> {
    let kind = BlockKind::parse(kind)?;
    Ok(db.add_block_rule(kind, target, note)?)
}

/// Every block rule (`block list`).
///
/// # Errors
/// Returns an error if a query fails.
pub fn list_blocks(db: &Db) -> Result<Vec<BlockRule>> {
    Ok(db.list_block_rules()?)
}

/// Remove a block rule by id (`block remove`). Returns `false` if no rule had
/// that id (so the caller can surface a 404), `true` if one was removed.
///
/// # Errors
/// Returns an error if the delete statement fails.
pub fn remove_block(db: &Db, id: i64) -> Result<bool> {
    match db.remove_block_rule(id) {
        Ok(()) => Ok(true),
        Err(naiad_db::Error::NotFound(_)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Reject one pulled mapping. The DB write runs under a brief lock; the
/// reports capability is then checked via the **cached** caps — a dead repo
/// must not fail a purely local act (the reject row has already been committed).
///
/// Returns `true` if the repo advertises the reports capability (per cached
/// caps), `false` if the repo is unreachable or does not advertise it.
///
/// # Errors
/// Returns [`SubmitError::BadRequest`] if the service is unknown (including
/// the local service — local tags are deleted, not rejected), the file is not
/// in the library, or the tag is unparseable.
pub fn reject_mapping(
    db: &Mutex<Db>,
    caps_cache: &CapsCache,
    service: &str,
    file: &str,
    tag: &str,
    note: Option<&str>,
) -> Result<bool, SubmitError> {
    // Brief lock: resolve all inputs and write the rejection row atomically.
    let (svc_id, url) = (|| -> anyhow::Result<(i64, String)> {
        let db = db.lock_recover();
        let svc = db.shared_service_by_name(service)?.ok_or_else(|| {
            anyhow!("no such shared repo: {service} (local tags are deleted, not rejected)")
        })?;
        let file_id = resolve_file(&db, file)?;
        let tag = Tag::parse(tag).with_context(|| format!("parsing tag {tag:?}"))?;
        let tag_id = db.intern_tag(&tag)?;
        db.add_rejection(svc.id, file_id, tag_id, note)?;
        Ok((svc.id, svc.url))
    })()
    .map_err(SubmitError::BadRequest)?;

    // Off-lock: consult the cached caps (one fetch per service, ever). An
    // unreachable repo returns false — the local rejection has already succeeded.
    let reports = caps_cache
        .get_or_fetch(svc_id, &url)
        .map(|caps| caps.reports)
        .unwrap_or(false);
    Ok(reports)
}

/// Undo a rejection for one pulled mapping. Idempotent: if no rejection row
/// exists (already undone), this is a no-op.
///
/// # Errors
/// Returns [`SubmitError::BadRequest`] if the service is unknown, the file is
/// not in the library, or the tag is unparseable.
pub fn undo_rejection(db: &Db, service: &str, file: &str, tag: &str) -> Result<(), SubmitError> {
    (|| -> anyhow::Result<()> {
        let svc = db
            .shared_service_by_name(service)?
            .ok_or_else(|| anyhow!("no such shared repo: {service}"))?;
        let file_id = resolve_file(db, file)?;
        let tag = Tag::parse(tag).with_context(|| format!("parsing tag {tag:?}"))?;
        let tag_id = db.intern_tag(&tag)?;
        db.remove_rejection(svc.id, file_id, tag_id)?;
        Ok(())
    })()
    .map_err(SubmitError::BadRequest)
}

/// File an anonymous report against a pulled mapping, forwarding it to the
/// originating repository (fire-and-forget: no local record, no polling).
///
/// - Resolves the service URL and checks the **cached** caps; returns
///   [`SubmitError::Unsupported`] when the repo does not advertise `reports`.
/// - Derives the contributor account and signs the request via the
///   `x-naiad-*` auth headers.
/// - NOTHING is written to the client DB.
///
/// # Errors
/// Returns [`SubmitError::BadRequest`] if the service is unknown or the tag is
/// unparseable. Returns [`SubmitError::Unsupported`] if the repo does not
/// advertise reports. Returns [`SubmitError::Upstream`] on key/network errors.
pub fn report_mapping(
    db: &Mutex<Db>,
    caps_cache: &CapsCache,
    key_path: &Path,
    service: &str,
    file: &str,
    tag: &str,
    note: Option<&str>,
) -> Result<(), SubmitError> {
    // Brief lock: resolve the service URL, id, file hash, and tag.
    let (svc_id, url, hash) = (|| -> anyhow::Result<_> {
        let db = db.lock_recover();
        let svc = db.shared_service_by_name(service)?.ok_or_else(|| {
            anyhow!("no such shared repo: {service} (local tags cannot be reported)")
        })?;
        let file_id = resolve_file(&db, file)?;
        let hash = db
            .file_hash(file_id)?
            .ok_or_else(|| anyhow!("file {file} has no content hash"))?;
        // Tag parsed and discarded (normalization check only).
        Tag::parse(tag).with_context(|| format!("parsing tag {tag:?}"))?;
        Ok((svc.id, svc.url, hash))
    })()
    .map_err(SubmitError::BadRequest)?;

    // Off-lock: check caps (cached). Return Unsupported if the repo does not
    // advertise reports — this is a clean user-facing error, not a 500.
    let caps = caps_cache
        .get_or_fetch(svc_id, &url)
        .with_context(|| format!("checking caps for {url}"))
        .map_err(SubmitError::Upstream)?;
    if !caps.reports {
        return Err(SubmitError::Unsupported(anyhow!(
            "repo {service} does not advertise the reports capability"
        )));
    }

    // Off-lock: derive the contributor account and submit the signed report.
    let account = contributor_account_for(db, caps_cache, key_path, svc_id, &url)
        .with_context(|| format!("resolving contributor account for {url}"))
        .map_err(SubmitError::Upstream)?;

    let report = Report {
        version: naiad_netproto::PROTOCOL_VERSION,
        hash: hash.to_hex(),
        tag: tag.to_string(),
        note: note.map(str::to_string),
    };
    RepoClient::new(&url)
        .report(&account, &report)
        .with_context(|| format!("reporting to {url}"))
        .map_err(SubmitError::Upstream)?;
    Ok(())
}

/// List rejections, optionally scoped to one file (identified by a
/// path-or-hash reference). Pass `None` to list all rejections.
///
/// # Errors
/// Returns an error if the file cannot be resolved (when `file` is `Some`)
/// or a query fails.
pub fn list_rejections_op(db: &Db, file: Option<&str>) -> Result<Vec<naiad_db::Rejection>> {
    let file_id = file.map(|f| resolve_file(db, f)).transpose()?;
    Ok(db.list_rejections(file_id)?)
}

/// List all known URLs for a file, by its blake3 hex hash.
///
/// # Errors
/// Returns an error if the file cannot be resolved or the query fails.
pub fn list_file_urls_op(db: &Db, reference: &str) -> Result<Vec<(String, Option<String>)>> {
    let file_id = resolve_file(db, reference)?;
    Ok(db.list_file_urls(file_id)?)
}

/// List all notes for a file, by its blake3 hex hash.
///
/// Returns `(key, body, origin)` tuples.
///
/// # Errors
/// Returns an error if the file cannot be resolved or the query fails.
pub fn list_file_notes_op(
    db: &Db,
    reference: &str,
) -> Result<Vec<(String, String, Option<String>)>> {
    let file_id = resolve_file(db, reference)?;
    Ok(db.list_file_notes(file_id)?)
}

/// Upsert a manual (user-authored) note for a file.
///
/// Passes `origin_id = None` — manual notes are never stamped with a plugin origin.
///
/// # Errors
/// Returns an error if the file cannot be resolved, the key is invalid, or the
/// database write fails.
pub fn upsert_file_note_op(db: &Db, reference: &str, key: &str, body: &str) -> Result<()> {
    let key = key.trim();
    anyhow::ensure!(!key.is_empty(), "note key must not be empty");
    anyhow::ensure!(
        key.len() <= 128,
        "note key must be ≤128 bytes, got {}",
        key.len()
    );
    let file_id = resolve_file(db, reference)?;
    db.upsert_file_note(file_id, key, body, None)?;
    tracing::info!(target: "db", file = %reference, %key, "manual note upserted");
    Ok(())
}

/// Delete a manual note for a file by key. Returns true if a row was deleted.
///
/// # Errors
/// Returns an error if the file cannot be resolved or the database operation fails.
pub fn delete_file_note_op(db: &Db, reference: &str, key: &str) -> Result<bool> {
    let file_id = resolve_file(db, reference)?;
    let deleted = db.delete_file_note(file_id, key)?;
    if deleted {
        tracing::info!(target: "db", file = %reference, %key, "manual note deleted");
    }
    Ok(deleted)
}

/// Parse `tokens` into a query (via [`naiad_core::parse_query`]) and run it,
/// returning matching files.
///
/// # Errors
/// Returns an error if the query is invalid or a database operation fails.
pub fn search(
    db: &Db,
    tokens: &[String],
    scope: ReadScope,
    expansion: Expansion,
) -> Result<Vec<FileListing>> {
    let query = naiad_core::parse_query(tokens)?;
    Ok(db.search(&query, scope, expansion)?)
}

/// Set a subscribed repository's (shared service's) priority.
///
/// # Errors
/// Returns an error if the repo is unknown or the update fails.
pub fn set_repo_priority(db: &Db, name: &str, priority: i64) -> Result<()> {
    let svc = db
        .shared_service_by_name(name)?
        .with_context(|| format!("no repository named {name:?}"))?;
    db.set_service_priority(svc.id, priority)?;
    Ok(())
}

/// List subscribed repositories.
///
/// # Errors
/// Returns an error on a database failure.
pub fn list_repos(db: &Db) -> Result<Vec<SharedService>> {
    Ok(db.list_shared_services()?)
}

/// Unsubscribe from a repository. By default this **detaches**: the service
/// row and every pulled tag are kept (still displayed, marked by source),
/// only the subscription/URL is dropped. `purge` deletes the service and all
/// of its tags — the explicit, irreversible path. Returns whether a
/// subscribed repo was found.
///
/// # Errors
/// Returns an error on a database failure.
pub fn remove_repo(db: &Db, name: &str, purge: bool) -> Result<bool> {
    match db.shared_service_by_name(name)? {
        Some(svc) => {
            tracing::info!(target: "sync", repo = %name, purge, "repo remove requested");
            let started = std::time::Instant::now();
            if purge {
                db.drop_service(svc.id)?;
            } else {
                db.detach_service(svc.id)?;
            }
            tracing::info!(
                target: "sync",
                repo = %name,
                purge,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "repo remove finished"
            );
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Translate repo entries keyed by SHA-256 hex into `(blake3 Hash, tags)` using
/// the local `sha256-hex → blake3` map. Entries whose sha256 is not locally
/// present are dropped (the file isn't in the library) — mirroring the blake3
/// path's own "not in library" skip in `merge_pulled_mappings`.
fn translate_sha256_entries(
    entries: TaggedEntries,
    sha_to_blake3: &HashMap<String, Hash>,
) -> TaggedEntries {
    entries
        .into_iter()
        .filter_map(|(sha_as_hash, tags)| {
            let sha_hex = sha_as_hash.to_hex();
            sha_to_blake3.get(&sha_hex).map(|blake| (*blake, tags))
        })
        .collect()
}

/// Translate delta rows keyed by SHA-256 into blake3-identity rows, preserving
/// each row's status and seq. Rows whose sha256 is not locally owned are dropped
/// (the file isn't in the library), exactly as [`translate_sha256_entries`] does
/// for snapshot rows. Tombstones (`status = Deleted`) translate identically —
/// the map keys on the sha256 hex regardless of status.
fn translate_sha256_delta_inputs(
    inputs: Vec<naiad_db::MappingDeltaInput>,
    sha_to_blake3: &HashMap<String, Hash>,
) -> Vec<naiad_db::MappingDeltaInput> {
    inputs
        .into_iter()
        .filter_map(|mut inp| {
            let sha_hex = inp.hash.to_hex();
            sha_to_blake3.get(&sha_hex).map(|blake| {
                inp.hash = *blake;
                inp
            })
        })
        .collect()
}

/// #194: Detect a store-generation change in `caps` and, when found, reset all
/// cursors for `service_id` so the next pull restarts from seq 0.
///
/// Called from BOTH `pull_repo` and `pull_repo_for_hashes` — both paths fetch
/// caps and both advance `service_domain_pull_state`, so both must check.
///
/// # Behaviour
/// - `caps` has no `store_generation` (pre-feature server): no-op; fall back to
///   the backwards-cursor guard.
/// - First time we see a generation: record it, no reset.
/// - Same generation as last time: no-op.
/// - Different generation: reset all cursors, record the new id, log INFO.
fn reconcile_store_generation(
    db: &Mutex<Db>,
    service_id: i64,
    caps: &Caps,
    name: &str,
) -> Result<()> {
    let Some(ref new_gen) = caps.store_generation else {
        return Ok(());
    };
    let stored_gen = {
        let db = db.lock_recover();
        db.service_store_generation(service_id)?
    };
    match stored_gen.as_deref() {
        Some(old_gen) if old_gen != new_gen.as_str() => {
            {
                let db = db.lock_recover();
                db.reset_service_cursors(service_id)?;
                db.set_service_store_generation(service_id, new_gen)?;
            }
            tracing::info!(
                target: "sync",
                repo = %name,
                old = %old_gen,
                new = %new_gen,
                "store re-seeded; re-pulling from zero"
            );
        }
        None => {
            let db = db.lock_recover();
            db.set_service_store_generation(service_id, new_gen)?;
        }
        Some(_) => {}
    }
    Ok(())
}

/// Pull `name` using the repo's advertised mode — bucketed (k-anonymity) or a
/// whole-repo fallback — filter to owned hashes, and merge the matches.
///
/// `max_query_bits` is the privacy ceiling: the repo-advertised `prefix_bits`
/// is clamped to this value before any query is issued, so a hostile repo
/// advertising 256 bits can never receive exact-hash-precision queries.
///
/// `key_path` is reserved for future use and is currently unused; tests and
/// callers that do not exercise any key-dependent path pass `None`.
///
/// The HTTP fetch runs **off** the DB lock: the lock is taken only briefly to
/// resolve the repo URL, again to read owned hashes (bucketed mode), and again
/// to merge or reconcile, so a slow pull never freezes other requests behind the
/// single `Mutex<Db>` (same discipline as [`scan_streaming`]).
///
/// # Errors
/// Returns an error if the repo is unknown, the handshake or fetch fails, or a
/// database operation fails. A response entry with an unparseable hash or no
/// parseable tags is skipped, not fatal.
pub fn pull_repo(
    db: &Mutex<Db>,
    caps_cache: &CapsCache,
    name: &str,
    max_query_bits: u32,
    _key_path: Option<&Path>,
) -> Result<MergeStats> {
    // Brief lock: resolve the subscribed repo.
    let svc = {
        let db = db.lock_recover();
        db.shared_service_by_name(name)?
            .ok_or_else(|| anyhow!("no such repo: {name}"))?
    };

    let started = Instant::now();
    tracing::info!(target: "sync", repo = %name, "pull started");
    let client = caps_cache.client(&svc.url);

    // Off-lock: handshake the repo's pull mode via the caps cache (one network
    // call per service per daemon session). `caps` drives the pull strategy
    // (whole-repo vs bucketed, incremental vs full) and carries `repo_key` for
    // anchor derivation.
    let caps = caps_cache
        .get_or_fetch(svc.id, &svc.url)
        .with_context(|| format!("handshaking {}", svc.url))?;

    // #194: detect a re-seeded store via store_generation. Factored into a
    // shared helper so pull_repo_for_hashes can call the same logic without
    // duplicating it.
    reconcile_store_generation(db, svc.id, &caps, name)?;
    // If caps has no store_generation (pre-feature server), leave cursors
    // untouched and rely on the backwards-cursor guard (~L2804).

    // #141: a SHA-256 domain derives its bucket keys from `files.sha256`. A
    // library imported before eager dual-hashing (ADR 0018) has NULL there,
    // derives ZERO bucket keys, and the pull "succeeds" having pulled nothing.
    // Fill the interop column before the first fetch. On an old library this is
    // a long pass, so it is announced on the curated INFO activity feed at both
    // ends — it must never look like a hang. The pass re-runs on every pull
    // while files remain missing because unreadability is usually transient on
    // this platform (files held under exclusive handles, disconnected shares); a
    // persistent give-up marker would strand files that become readable later.
    //
    // #157: there are two distinct sub-populations of NULL-sha256 files:
    //
    //   backfillable — file has at least one present location; naiad can open
    //     and hash it now.
    //   offline     — file has NO present location; it cannot be hashed until
    //     its volume comes back and a rescan fills in the sha256. These files
    //     still derive no bucket key and are silently excluded from the pull,
    //     but they were already excluded from count_files_missing_sha256 (the
    //     old present-only form), so callers never saw them in the count and
    //     assumed the pull was complete. The count is now authoritative (all
    //     files), while the backfill work list remains present-only.
    if caps.serves(HashDomain::Sha256) {
        let (total_missing, backfillable) = {
            let db = db.lock_recover();
            let total = db.count_files_missing_sha256()?;
            let present = db.count_files_missing_sha256_present()?;
            (total, present)
        };
        // offline = files with no present location that cannot be hashed yet.
        let offline = total_missing.saturating_sub(backfillable);
        if total_missing > 0 {
            tracing::info!(
                target: "sync",
                repo = %name,
                total = total_missing,
                backfillable,
                offline,
                "sha256 domain: files without interop hash before pull; \
                 starting backfill for present files"
            );
        }
        if backfillable > 0 {
            // Take the skip set out and put it back rather than holding the
            // guard across the backfill: the pass can run for minutes of file
            // I/O on a slow volume, and holding this lock would stall every
            // concurrent pull. `lock_recover` (not `lock().expect()`) so a
            // panic anywhere in the backfill cannot poison the mutex and make
            // every later pull panic here for the life of the process.
            let mut skip = {
                let mut guard = caps_cache.sha256_backfill_skip.lock_recover();
                std::mem::take(&mut *guard)
            };
            let filled = crate::plugins::backfill_sha256(db, &mut skip);
            *caps_cache.sha256_backfill_skip.lock_recover() = skip;
            let filled = filled.context("backfilling sha256 for a sha256-domain repo")?;
            let (remaining_total, remaining_present) = {
                let db = db.lock_recover();
                let total = db.count_files_missing_sha256()?;
                let present = db.count_files_missing_sha256_present()?;
                (total, present)
            };
            let remaining_offline = remaining_total.saturating_sub(remaining_present);
            if filled > 0 {
                tracing::info!(
                    target: "sync",
                    repo = %name,
                    filled,
                    remaining_total,
                    remaining_present,
                    remaining_offline,
                    "sha256 backfill finished"
                );
            } else {
                tracing::debug!(
                    target: "sync",
                    repo = %name,
                    filled,
                    remaining_total,
                    remaining_present,
                    remaining_offline,
                    "sha256 backfill finished (nothing new filled)"
                );
            }
            // #144: files the backfill could not read keep no interop hash; log
            // the two classes so an operator can distinguish "needs a rescan"
            // (present but failed to open) from "volume offline" (no present
            // location). Both are transient on normal deployments.
            if remaining_present > 0 {
                tracing::warn!(
                    target: "sync",
                    repo = %name,
                    files = remaining_present,
                    "sha256 backfill: present files still missing interop hash \
                     (open/read failed); their tags cannot pull from the sha256 \
                     domain — try a rescan once the files are accessible"
                );
            }
            if remaining_offline > 0 {
                tracing::warn!(
                    target: "sync",
                    repo = %name,
                    files = remaining_offline,
                    "sha256 backfill: offline files have no interop hash (no \
                     present location); their tags cannot pull from the sha256 \
                     domain until the volume comes back and a rescan runs"
                );
            }
        } else if offline > 0 {
            // No present-backfillable files, but offline files exist. The
            // backfill does not run, but the operator should know why the
            // count is non-zero.
            tracing::warn!(
                target: "sync",
                repo = %name,
                files = offline,
                "sha256 domain: all files missing an interop hash are offline (no \
                 present location); their tags cannot pull until volumes come back \
                 and a rescan runs"
            );
        }
    }

    // Off-lock: fetch a snapshot (whole-repo), bucket snapshot, or bucket
    // delta. Capture the stats before returning them to the caller.
    //
    // Branch on the repo's advertised DOMAIN LIST, not on the single
    // `hash_domain` field: a dual-domain repo reports `blake3` there for the
    // benefit of old clients, and inferring from it would silently skip the
    // added SHA-256 domain.
    let domains = caps.domains();
    // Sort and dedup the domain list before matching so a repo that
    // accidentally advertises `["blake3","blake3"]` (or any other repeated
    // set) still hits the correct single-domain arm rather than falling
    // through to the `_` multi-domain arm and losing the incremental delta
    // path. `as_str()` gives a stable `&'static str` ordering that agrees
    // with the enum's textual representation.
    let domains = {
        let mut d = domains;
        d.sort_by_key(|dom| dom.as_str());
        d.dedup();
        d
    };
    // §5.3 / §5.4: detect a floor the ceiling cannot reach before starting the
    // pull, so the notice is generated exactly once. The leg below refuses on
    // its own; this is what the user actually reads (#300).
    if let (
        PullMode::Bucketed {
            prefix_bits: advertised,
        },
        Some(floor),
    ) = (&caps.mode, caps.min_query_bits)
    {
        let base = (*advertised).min(max_query_bits);
        for &domain in &domains {
            // #195: the floor applies to sha256 regardless of whether it is
            // native (mirror) or added (snapshot), so notify on sha256.
            if domain == HashDomain::Sha256 && base < floor {
                note_floor_above_ceiling(caps_cache, svc.id, name, domain, max_query_bits, floor);
            }
        }
    }
    let stats = match domains.as_slice() {
        [HashDomain::Blake3] => match caps.mode {
            PullMode::WholeRepo => {
                tracing::debug!(target: "sync", repo = %name, "pull mode: whole-repo snapshot");
                let pull =
                    fetch_blake3_entries(db, &client, &caps, name, &svc.url, max_query_bits)?;
                let db_guard = db.lock_recover();
                merge_domain_entries(&db_guard, svc.id, HashDomain::Blake3, pull)?
            }
            PullMode::Bucketed {
                prefix_bits: advertised,
            } if caps.serves_deltas(HashDomain::Blake3) => {
                tracing::debug!(target: "sync", repo = %name, advertised, "bucketed pull is incremental (delta)");
                pull_domain_delta(
                    db,
                    &client,
                    &caps,
                    &svc,
                    name,
                    advertised,
                    max_query_bits,
                    HashDomain::Blake3,
                )?
            }
            PullMode::Bucketed {
                prefix_bits: advertised,
            } => {
                tracing::debug!(target: "sync", repo = %name, advertised, "pull mode: bucketed (full)");
                let pull =
                    fetch_blake3_entries(db, &client, &caps, name, &svc.url, max_query_bits)?;
                let db_guard = db.lock_recover();
                merge_domain_entries(&db_guard, svc.id, HashDomain::Blake3, pull)?
            }
        },

        // A repo whose only domain is SHA-256: the mirror-mode bridge.
        // Incremental delta path when the server advertises it; full pull
        // otherwise (snapshot-mode and old servers).
        [HashDomain::Sha256] => match caps.mode {
            PullMode::Bucketed {
                prefix_bits: advertised,
            } if caps.serves_deltas(HashDomain::Sha256) => {
                tracing::debug!(target: "sync", repo = %name, advertised, "sha256-domain pull is incremental (delta)");
                pull_domain_delta(
                    db,
                    &client,
                    &caps,
                    &svc,
                    name,
                    advertised,
                    max_query_bits,
                    HashDomain::Sha256,
                )?
            }
            _ => {
                tracing::debug!(target: "sync", repo = %name, mode = ?caps.mode, "sha256-domain pull (full)");
                let pull =
                    fetch_sha256_entries(db, &client, &caps, name, &svc.url, max_query_bits)?;
                let db_guard = db.lock_recover();
                merge_domain_entries(&db_guard, svc.id, HashDomain::Sha256, pull)?
            }
        },

        // Dual-domain: pull each advertised domain INDEPENDENTLY (#151).
        //
        // Every merge below is scoped to its own domain's provenance bit
        // (migration 0034), so neither leg can delete rows the other supplies.
        // That is what retires the old one-merge rule, and with it the full
        // snapshot merge this arm used to pay on every pull, forever — the
        // BLAKE3 leg now takes exactly the same incremental delta path a
        // single-domain repo gets.
        //
        // The legs are also independent on failure: each merge commits with its
        // own cursor, so a SHA-256 fetch that fails after the BLAKE3 leg
        // committed leaves BLAKE3's progress intact and retries only SHA-256
        // next pull. The previous all-or-nothing behaviour threw away a
        // successful domain's work whenever the other one failed.
        _ => {
            tracing::debug!(
                target: "sync",
                repo = %name,
                domains = ?domains,
                "dual-domain pull: one independent, domain-scoped merge per domain"
            );

            // ── BLAKE3 leg: incremental where the repo supports it ──────────
            if domains.contains(&HashDomain::Blake3) {
                match caps.mode {
                    PullMode::Bucketed {
                        prefix_bits: advertised,
                    } if caps.serves_deltas(HashDomain::Blake3) => {
                        tracing::debug!(target: "sync", repo = %name, advertised, "dual-domain blake3 leg: incremental (delta)");
                        pull_domain_delta(
                            db,
                            &client,
                            &caps,
                            &svc,
                            name,
                            advertised,
                            max_query_bits,
                            HashDomain::Blake3,
                        )?
                    }
                    _ => {
                        tracing::debug!(target: "sync", repo = %name, mode = ?caps.mode, "dual-domain blake3 leg: full");
                        let pull = fetch_blake3_entries(
                            db,
                            &client,
                            &caps,
                            name,
                            &svc.url,
                            max_query_bits,
                        )?;
                        let db_guard = db.lock_recover();
                        merge_domain_entries(&db_guard, svc.id, HashDomain::Blake3, pull)?
                    }
                };
            }

            // ── SHA-256 leg: incremental when served, else full ─────────────
            if domains.contains(&HashDomain::Sha256) {
                if let PullMode::Bucketed {
                    prefix_bits: advertised,
                } = caps.mode
                {
                    if caps.serves_deltas(HashDomain::Sha256) {
                        tracing::debug!(target: "sync", repo = %name, advertised, "dual-domain sha256 leg: incremental (delta)");
                        pull_domain_delta(
                            db,
                            &client,
                            &caps,
                            &svc,
                            name,
                            advertised,
                            max_query_bits,
                            HashDomain::Sha256,
                        )?;
                    } else {
                        let pull = fetch_sha256_entries(
                            db,
                            &client,
                            &caps,
                            name,
                            &svc.url,
                            max_query_bits,
                        )?;
                        let db_guard = db.lock_recover();
                        merge_domain_entries(&db_guard, svc.id, HashDomain::Sha256, pull)?;
                    }
                } else {
                    let pull =
                        fetch_sha256_entries(db, &client, &caps, name, &svc.url, max_query_bits)?;
                    let db_guard = db.lock_recover();
                    merge_domain_entries(&db_guard, svc.id, HashDomain::Sha256, pull)?;
                }
            }

            // Report the service's post-merge totals rather than summing the two
            // legs. Summing would double-count a file both domains matched — the
            // reason this arm used to coalesce entries by hash before merging —
            // and the BLAKE3 leg's delta stats describe only the rows that
            // changed, which is not comparable with the SHA-256 leg's full-pull
            // stats. One read of the merged result is both cheaper and honest.
            let db_guard = db.lock_recover();
            db_guard.service_mapping_stats(svc.id)?
        }
    };

    // Petition status polling removed in v6 (petitions endpoint deleted).

    tracing::info!(
        target: "sync",
        repo = %name,
        domains = ?domains,
        mode = ?caps.mode,
        matched = stats.matched_files,
        mappings = stats.mappings,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "pull finished",
    );
    Ok(stats)
}

/// The result of a per-file pull ([`pull_repo_for_hashes`]).
///
/// Carries the ordinary merge stats plus the requested hashes that could not
/// be queried at all. The list is the observable symptom behind #141/#143:
/// without it the caller cannot tell "upstream has no tags for this file" from
/// "this file has no SHA-256 interop hash, so we never asked" (spec §6).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FilePullOutcome {
    /// Merge statistics for the scoped merge.
    pub stats: MergeStats,
    /// Requested BLAKE3 hashes that could not be resolved to a SHA-256 interop
    /// hash — either the `files.sha256` column is NULL, the stored value is
    /// unparseable, or the hash is not in the local library at all (the API
    /// accepts arbitrary hex, so callers can request unowned files). Only the
    /// NULL case is repairable by a library backfill; the others are not.
    /// Always empty for a repo that serves no SHA-256 domain.
    pub missing_sha256: Vec<Hash>,
    /// Present when the pull failed after applying a partial result (#270 §5.7).
    /// `None` on full success. The daemon returns `Ok(FilePullOutcome)` even on a
    /// partial failure — `Err` is reserved for genuine cannot-proceed conditions
    /// (unknown repo, handshake failure).
    pub failure: Option<PullFailure>,
}

/// Partial-failure payload for [`FilePullOutcome`] (#270 §5.7). Present when a
/// per-file pull gave up mid-fetch but still applied some data and produced a
/// resume token. The handler records it as a non-fatal `PullRepoOutcome` with
/// `error: Some(message)` so the UI can surface the partial outcome and offer
/// resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullFailure {
    /// Human-readable error (the daemon `{e:#}` string).
    pub message: String,
    /// Bucket windows successfully fetched before give-up (summed across legs).
    pub windows_done: usize,
    /// Total bucket windows attempted (summed across legs; 0 if unknown).
    pub windows_total: usize,
    /// Resume token for the next attempt (#270 §5.6). The handler forwards this
    /// to `PullRepoOutcome.resume` so the UI can re-post it on retry.
    pub resume: PullResumeToken,
}

/// Stable FNV-1a 64-bit fingerprint of a sorted, deduped bucket-key list (#270 §5.6).
///
/// Used to validate resume tokens: if the owned-hash set changes between a
/// failure and a retry, `buckets_done` would map to different bucket keys and
/// the covered-subset apply would touch the wrong files. The fingerprint makes
/// that stale-token case detectable and rejectable.
///
/// The digest is masked to **53 bits** before being stored in
/// [`PullKeyFingerprint`]. IEEE-754 double precision (used by JSON numbers in
/// JavaScript) can represent integers exactly only up to 2^53. Without the
/// mask, digests above 2^53 would be rounded when the UI round-trips the token
/// as a JSON number, making every such token look stale on retry.
fn fnv1a64_keys(keys: &[String]) -> PullKeyFingerprint {
    const FNV_OFFSET: u64 = 0xcbf29ce495468b47;
    const FNV_PRIME: u64 = 0x100000001b3;
    // Concatenate all key strings in order; the sort+dedup is the caller's responsibility.
    let mut h = FNV_OFFSET;
    for key in keys {
        for &b in key.as_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(FNV_PRIME);
        }
    }
    // Mask to 53 bits so the digest round-trips through JSON (IEEE-754 double) exactly.
    let digest = h & ((1u64 << 53) - 1);
    PullKeyFingerprint {
        count: keys.len(),
        digest,
    }
}

/// Per-leg result of a resumable fetch (#270 §5.4). Returned by
/// [`fetch_scoped_resumable`] for each hash-domain leg in a per-file pull.
struct LegFetch {
    /// Translated entries from the completed buckets (already coalesced by hash).
    entries: TaggedEntries,
    /// Number of sorted bucket-keys fully fetched after this attempt.
    /// Equal to `total` on full success. `resume_from` when nothing was fetched
    /// this attempt (fatal at the first window).
    buckets_done: usize,
    /// Total bucket-key count for this leg. `0` for WholeRepo (no keys list).
    total: usize,
    /// Sorted+deduped bucket keys used for this leg (empty for WholeRepo mode).
    /// Entries cover `keys[resume_from..buckets_done]`; used to derive the
    /// covered-hash subset for a partial apply (§5.3).
    keys: Vec<String>,
    /// Effective prefix_bits used to derive `keys` (0 for WholeRepo).
    /// Stored so that covered-subset helpers can call `bucket_key(h, prefix_bits)`
    /// correctly — they cannot infer it from key length because `bucket_key` always
    /// returns a 64-char hex string regardless of prefix width.
    prefix_bits: u32,
    /// First bucket index in `keys` that was fetched this leg (the resume
    /// cursor from the previous attempt). Entries cover only
    /// `[resume_from, buckets_done)` — buckets `[0, resume_from)` were already
    /// applied by a prior pull attempt and must NOT be re-merged (§5.3).
    resume_from: usize,
    /// Give-up error, `None` on full success.
    error: Option<anyhow::Error>,
    /// This leg pulled the whole repo rather than a bucket list, so a success
    /// covers every requested hash. Stated explicitly rather than inferred from
    /// `keys.is_empty()`: a refused negotiation (#300) also has no keys, and
    /// reading that as "covered everything" would let a merge delete mappings
    /// for files this leg never fetched.
    whole_repo: bool,
}

/// Resumable variant of [`fetch_scoped_snapshot`] (#270 §5.4).
///
/// Like `fetch_scoped_snapshot` but uses `fetch_buckets_resumable` so that a
/// terminal failure still returns the buckets it managed to complete, plus a
/// cursor (`buckets_done`) so the caller can apply the partial and build a
/// resume token. Does NOT propagate errors — callers inspect `LegFetch.error`.
///
/// `resume_from`: index into the sorted key list to start at (0 = fresh pull).
/// `keys_from`: the hashes to derive bucket keys from (blake3 hashes for the
/// blake3 leg; sha256 hashes cast to [`Hash`] for the sha256 leg).
#[allow(clippy::too_many_arguments)]
fn fetch_scoped_resumable(
    client: &RepoClient,
    caps: &Caps,
    url: &str,
    domain: HashDomain,
    keys_from: &[Hash],
    max_query_bits: u32,
    observer: &dyn naiad_netproto::PullObserver,
    resume_from: usize,
) -> LegFetch {
    let wire = caps.wire_domain(domain);
    match caps.mode {
        PullMode::WholeRepo => {
            match client
                .fetch_snapshot_in(wire, observer)
                .with_context(|| format!("pulling from {url}"))
            {
                Ok(snapshot) => LegFetch {
                    entries: mapping_snapshot_entries(snapshot),
                    buckets_done: 1,
                    total: 1,
                    keys: vec![],
                    prefix_bits: 0,
                    resume_from: 0,
                    error: None,
                    whole_repo: true,
                },
                Err(e) => LegFetch {
                    entries: vec![],
                    buckets_done: 0,
                    total: 1,
                    keys: vec![],
                    prefix_bits: 0,
                    resume_from: 0,
                    error: Some(e),
                    whole_repo: true,
                },
            }
        }
        PullMode::Bucketed {
            prefix_bits: advertised,
        } => {
            let floor = caps.min_query_bits.filter(|_| domain == HashDomain::Sha256);
            // A floor finer than the ceiling permits refuses this leg outright
            // (#300): there is no width we may send, so the leg gives up here
            // with the explanation rather than emitting an over-ceiling key.
            let prefix_bits = match effective_prefix_bits_floored(advertised, max_query_bits, floor)
            {
                Ok(bits) => bits,
                Err(refused) => {
                    tracing::warn!(
                        target: "sync",
                        domain = domain.as_str(),
                        advertised,
                        ceiling = max_query_bits,
                        floor = refused.floor,
                        "scoped pull: repo floor above the privacy ceiling; leg refused"
                    );
                    return LegFetch {
                        entries: TaggedEntries::default(),
                        buckets_done: resume_from,
                        total: 0,
                        keys: vec![],
                        prefix_bits: 0,
                        resume_from,
                        error: Some(anyhow::Error::new(refused)),
                        whole_repo: false,
                    };
                }
            };
            if prefix_bits != advertised {
                tracing::debug!(
                    target: "sync",
                    domain = domain.as_str(),
                    advertised,
                    negotiated = prefix_bits,
                    "scoped pull: clamped to negotiated width"
                );
            }
            let mut keys: Vec<String> = keys_from
                .iter()
                .map(|h| bucket_key(h, prefix_bits))
                .collect();
            keys.sort();
            keys.dedup();

            // If resume_from >= keys.len(), every bucket in this leg was already
            // applied by a prior attempt — skip the network fetch entirely.
            // (fetch_buckets_resumable_inner's outer `loop` always runs at least
            // once even when start == total, which would panic on the slice access.)
            if resume_from >= keys.len() {
                tracing::debug!(
                    target: "sync",
                    domain = domain.as_str(),
                    buckets = keys.len(),
                    "scoped pull: leg fully done (resume_from >= total), skipping fetch"
                );
                let n = keys.len();
                return LegFetch {
                    entries: vec![],
                    buckets_done: n,
                    total: n,
                    keys,
                    prefix_bits,
                    resume_from: n,
                    error: None,
                    whole_repo: false,
                };
            }

            let hint = seed_ms_per_bucket(caps, domain, advertised, prefix_bits);
            tracing::debug!(
                target: "sync",
                domain = domain.as_str(),
                advertised,
                requested_bits = prefix_bits,
                hint_bits = ?caps.serve_hint.get(domain.as_str()).and_then(|h| h.hint_bits),
                seed_ms = ?hint,
                "first-window seed"
            );
            let r = client.fetch_buckets_resumable(
                prefix_bits,
                &keys,
                wire,
                hint,
                observer,
                caps.streaming,
                resume_from,
            );
            let error = r.error.map(|e| {
                // Mirror fetch_scoped_snapshot's with_clamp_hint context for snapshot repos.
                if prefix_bits < advertised && caps.snapshot_inferred() {
                    e.context(format!(
                        "pull was clamped to {prefix_bits}-bit buckets (repo supports \
                         {advertised}); snapshot repos scan slowly at coarse widths — \
                         consider `max_query_bits = {advertised}` for this repo in [[repos]]"
                    ))
                } else {
                    e
                }
            });
            LegFetch {
                entries: mapping_snapshot_entries(r.snapshot),
                buckets_done: r.buckets_done,
                total: r.total_buckets,
                keys,
                prefix_bits,
                resume_from,
                error,
                whole_repo: false,
            }
        }
    }
}

/// Fetch one scoped (non-incremental) snapshot for `domain` from `client`.
///
/// Bucketed mode masks `keys_from` to the privacy ceiling (`max_query_bits`)
/// and issues a bucket fetch; `WholeRepo` falls back to a full snapshot.
/// Used by [`pull_repo_for_hashes`] for both the BLAKE3 and SHA-256 legs so
/// the `match caps.mode { … }` pattern lives in exactly one place.
///
/// # Errors
/// Propagates any network or decode error from the underlying client call.
fn fetch_scoped_snapshot(
    client: &RepoClient,
    caps: &Caps,
    url: &str,
    domain: HashDomain,
    keys_from: &[Hash],
    max_query_bits: u32,
    observer: &dyn naiad_netproto::PullObserver,
) -> Result<naiad_netproto::Snapshot> {
    let wire = caps.wire_domain(domain);
    match caps.mode {
        PullMode::WholeRepo => client
            .fetch_snapshot_in(wire, observer)
            .with_context(|| format!("pulling from {url}")),
        PullMode::Bucketed {
            prefix_bits: advertised,
        } => {
            // #195: apply the floor to the sha256 domain whether it is native
            // (mirror mode) or added (snapshot mode). Blake3 domain: never floored.
            let floor = caps.min_query_bits.filter(|_| domain == HashDomain::Sha256);
            // Refused when the repo's floor is finer than the ceiling permits
            // (#300): the pull fails here with the explanation, before any
            // over-ceiling bucket key exists.
            let prefix_bits = effective_prefix_bits_floored(advertised, max_query_bits, floor)
                .with_context(|| format!("pulling from {url}"))?;
            // Full pulls warn via clamped_prefix_bits when the ceiling fires;
            // scoped pulls log at debug to avoid spam (per-file pulls are
            // high-frequency, so a warn here would flood the log).
            if prefix_bits != advertised {
                tracing::debug!(
                    target: "sync",
                    domain = domain.as_str(),
                    advertised,
                    negotiated = prefix_bits,
                    "scoped pull: clamped to negotiated width"
                );
            }
            let mut keys: Vec<String> = keys_from
                .iter()
                .map(|h| bucket_key(h, prefix_bits))
                .collect();
            keys.sort();
            keys.dedup();
            let hint = seed_ms_per_bucket(caps, domain, advertised, prefix_bits);
            tracing::debug!(
                target: "sync",
                domain = domain.as_str(),
                advertised,
                requested_bits = prefix_bits,
                hint_bits = ?caps.serve_hint.get(domain.as_str()).and_then(|h| h.hint_bits),
                seed_ms = ?hint,
                "first-window seed"
            );
            with_clamp_hint(
                client
                    .fetch_buckets_in(prefix_bits, &keys, wire, hint, observer, caps.streaming)
                    .with_context(|| format!("pulling buckets from {url}")),
                caps,
                advertised,
                prefix_bits,
            )
        }
    }
}

/// Fetch each advertised domain's scoped entries for `hashes` from an
/// already-handshaken repo — the read half of [`pull_repo_for_hashes`],
/// shared with the preview-only repo tagger ([`repo_session_tags_for`]).
///
/// Scoped fetches always use the plain (non-incremental) path even against an
/// incremental repo — deltas are keyed to the full-pull cursor, which a scoped
/// fetch must not consume or advance. sha256-domain rows come back translated
/// to BLAKE3 identities; each domain's entries are coalesced by hash (bucket
/// responses are not deduplicated — the #143 regression). The only DB access
/// is a brief read lock resolving interop sha256s; nothing is written.
///
/// Returns `(blake3_entries, sha256_entries, missing_sha256)`.
///
/// # Errors
/// Propagates any network, decode, or DB error.
#[allow(clippy::too_many_arguments)] // internal seam of one logical operation
fn fetch_repo_entries_for_hashes(
    db: &Mutex<Db>,
    client: &RepoClient,
    caps: &Caps,
    name: &str,
    url: &str,
    max_query_bits: u32,
    hashes: &[Hash],
    observer: &dyn naiad_netproto::PullObserver,
) -> Result<(TaggedEntries, TaggedEntries, Vec<Hash>)> {
    let mut blake3_entries: TaggedEntries = Vec::new();
    let mut sha256_entries: TaggedEntries = Vec::new();
    let mut missing_sha256: Vec<Hash> = Vec::new();

    // ── Native BLAKE3 domain ────────────────────────────────────────────────
    if caps.serves(HashDomain::Blake3) {
        observer.set_domain(Some("blake3"));
        let snapshot = fetch_scoped_snapshot(
            client,
            caps,
            url,
            HashDomain::Blake3,
            hashes,
            max_query_bits,
            observer,
        )?;
        blake3_entries.extend(mapping_snapshot_entries(snapshot));
    }

    // ── SHA-256 domain (#143) ───────────────────────────────────────────────
    if caps.serves(HashDomain::Sha256) {
        // Look up each requested file's interop hash. A file that cannot be
        // resolved to a SHA-256 — NULL in the DB, an unparseable stored value,
        // or simply not in the library — is reported in `missing_sha256` and
        // skipped. Only the NULL case is repairable by a library backfill;
        // unowned and corrupt entries stay missing regardless.
        let mut sha_to_blake3: HashMap<String, Hash> = HashMap::new();
        let mut sha_keys: Vec<Hash> = Vec::new();
        let mut unparseable_n: u64 = 0;
        let mut unparseable_samples: Vec<String> = Vec::new();
        {
            let db_guard = db.lock_recover();
            for h in hashes {
                match db_guard.sha256_of(h)? {
                    Some(sha_hex) => {
                        let sha_hex = sha_hex.to_lowercase();
                        match sha_hex.parse::<Hash>() {
                            Ok(sha_as_hash) => {
                                sha_keys.push(sha_as_hash);
                                sha_to_blake3.insert(sha_hex, *h);
                            }
                            Err(_) => {
                                unparseable_n += 1;
                                if unparseable_samples.len() < 3 {
                                    unparseable_samples.push(truncate_for_log(&sha_hex));
                                }
                                missing_sha256.push(*h);
                            }
                        }
                    }
                    None => missing_sha256.push(*h),
                }
            }
        }
        if unparseable_n > 0 {
            tracing::warn!(
                target: "sync",
                repo = %name,
                files = unparseable_n,
                sample = %unparseable_samples.join(", "),
                "per-file pull: files have an unparseable sha256 stored in the DB \
                 (data integrity issue); skipping their sha256-domain query"
            );
        }
        if !missing_sha256.is_empty() {
            tracing::warn!(
                target: "sync",
                repo = %name,
                files = missing_sha256.len(),
                "per-file pull: some files could not be resolved to a SHA-256 (NULL, \
                 unparseable stored value, or not in the library); no sha256-domain query \
                 was issued for them — the NULL case is repairable by a library backfill, \
                 others are not"
            );
        }
        if !sha_keys.is_empty() {
            observer.set_domain(Some("sha256"));
            let snapshot = fetch_scoped_snapshot(
                client,
                caps,
                url,
                HashDomain::Sha256,
                &sha_keys,
                max_query_bits,
                observer,
            )?;
            // Translate sha256-keyed rows back to BLAKE3 identities.
            let sha_entries = mapping_snapshot_entries(snapshot);
            sha256_entries.extend(translate_sha256_entries(sha_entries, &sha_to_blake3));
        }
    }

    // Coalesce each domain's entries by hash. A single domain can still emit a
    // hash more than once (bucket responses are not deduplicated), and the
    // file-scoped merge keys its per-file tag set by file_id, so a duplicate
    // hash would otherwise have the later group overwrite the earlier one —
    // the #143 regression. Coalescing is per domain rather than across
    // domains, since the two are merged separately.
    let coalesce = |entries: TaggedEntries| -> TaggedEntries {
        let mut by_hash: HashMap<Hash, Vec<(Tag, Option<String>)>> =
            HashMap::with_capacity(entries.len());
        for (hash, tags) in entries {
            by_hash.entry(hash).or_default().extend(tags);
        }
        by_hash.into_iter().collect()
    };
    Ok((
        coalesce(blake3_entries),
        coalesce(sha256_entries),
        missing_sha256,
    ))
}

/// Preview-only per-file tag lookup across subscribed repos — the tag-session
/// backend for the `"repo"` tagger plugin. Queries each repo in `repos`
/// (resolved `(name, max_query_bits)` pairs, priority order) with the same
/// privacy clamping as a per-file pull, but merges NOTHING: no service rows,
/// no cursors, no store-generation reconciliation — preview safety is the
/// same contract `Tagger::tags_for` documents.
///
/// Per-repo failures are non-fatal while at least one repo answers (a flaky
/// second repo must not blank the first's tags); if EVERY repo fails, the
/// combined error is returned so the session surfaces it on the file's row.
///
/// # Errors
/// Returns an error for a malformed hash, or when no queried repo answered.
pub fn repo_session_tags_for(
    db: &Mutex<Db>,
    caps_cache: &CapsCache,
    repos: &[(String, u32)],
    blake3_hex: &str,
) -> Result<Vec<Tag>> {
    let hash: Hash = blake3_hex.parse().map_err(|_| anyhow!("bad blake3 hex"))?;
    let hashes = [hash];
    let mut seen: HashSet<String> = HashSet::new();
    let mut tags: Vec<Tag> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut answered = false;
    for (name, max_query_bits) in repos {
        let outcome = (|| -> Result<(TaggedEntries, TaggedEntries, Vec<Hash>)> {
            // Brief lock: resolve the subscribed repo.
            let svc = {
                let db = db.lock_recover();
                db.shared_service_by_name(name)?
                    .ok_or_else(|| anyhow!("no such repo: {name}"))?
            };
            let client = caps_cache.client(&svc.url);
            let caps = caps_cache
                .get_or_fetch(svc.id, &svc.url)
                .with_context(|| format!("handshaking {}", svc.url))?;
            fetch_repo_entries_for_hashes(
                db,
                &client,
                &caps,
                name,
                &svc.url,
                *max_query_bits,
                &hashes,
                &naiad_netproto::NoopObserver,
            )
        })();
        match outcome {
            Ok((blake3_entries, sha256_entries, _missing)) => {
                answered = true;
                for (h, entry_tags) in blake3_entries.into_iter().chain(sha256_entries) {
                    if h != hash {
                        continue; // bucket neighbours — never surface them
                    }
                    for (tag, _author) in entry_tags {
                        if seen.insert(tag.to_string()) {
                            tags.push(tag);
                        }
                    }
                }
            }
            Err(e) => errors.push(format!("{name}: {e:#}")),
        }
    }
    if !answered && !errors.is_empty() {
        anyhow::bail!("{}", errors.join("; "));
    }
    tags.sort_unstable_by(|a, b| {
        a.namespace
            .cmp(&b.namespace)
            .then_with(|| a.subtag.cmp(&b.subtag))
    });
    Ok(tags)
}

/// Pull tags for specific owned `hashes` from one subscribed repo — the
/// per-file counterpart of [`pull_repo`]. Bucketed mode masks the requested
/// hashes to the same privacy-clamped prefix a full pull would use, so a
/// per-file pull never reveals finer precision than `max_query_bits`.
/// WholeRepo mode fetches the snapshot and filters. The merge is scoped
/// (authoritative only for `hashes`) and deliberately does NOT touch the
/// incremental cursor / pull-state: a one-file pull must never masquerade as
/// a full sync.
///
/// Every domain the repo advertises is queried, and all domains' entries feed
/// **one** scoped merge — `merge_pulled_mappings_for_files` is authoritative
/// for the requested files, so two sequential merges would have the second
/// wipe the first (#143, and the same rule as the dual-domain full pull).
///
/// # Errors
/// Returns an error if the repo is unknown/detached, the handshake or fetch
/// fails, or a database operation fails.
/// Pull tags for specific owned `hashes` from one subscribed repo — the
/// per-file counterpart of [`pull_repo`]. Bucketed mode masks the requested
/// hashes to the same privacy-clamped prefix a full pull would use, so a
/// per-file pull never reveals finer precision than `max_query_bits`.
/// WholeRepo mode fetches the snapshot and filters. The merge is scoped
/// (authoritative only for `hashes`) and deliberately does NOT touch the
/// incremental cursor / pull-state: a one-file pull must never masquerade as
/// a full sync.
///
/// Every domain the repo advertises is queried, and all domains' entries feed
/// **one** scoped merge — `merge_pulled_mappings_for_files` is authoritative
/// for the requested files, so two sequential merges would have the second
/// wipe the first (#143, and the same rule as the dual-domain full pull).
///
/// On a partial failure (`resume` token provided), this validates the
/// fingerprint of the current key set at `token.prefix_bits`. A mismatch
/// (stale token: the owned-hash set changed) falls back silently to a full
/// pull from bucket 0.
///
/// # Errors
/// Returns an error if the repo is unknown/detached, the handshake or fetch
/// fails, or a database operation fails. Partial per-leg failures are returned
/// inside `FilePullOutcome.failure` — they do not propagate as `Err`.
pub fn pull_repo_for_hashes(
    db: &Mutex<Db>,
    caps_cache: &CapsCache,
    name: &str,
    max_query_bits: u32,
    hashes: &[Hash],
    observer: &dyn naiad_netproto::PullObserver,
    resume: Option<&PullResumeToken>,
) -> Result<FilePullOutcome> {
    // Brief lock: resolve the subscribed repo.
    let svc = {
        let db = db.lock_recover();
        db.shared_service_by_name(name)?
            .ok_or_else(|| anyhow!("no such repo: {name}"))?
    };
    let started = Instant::now();
    tracing::info!(target: "sync", repo = %name, hashes = hashes.len(), "per-file pull starting");
    let client = caps_cache.client(&svc.url);
    let caps = caps_cache
        .get_or_fetch(svc.id, &svc.url)
        .with_context(|| format!("handshaking {}", svc.url))?;

    // #194: same generation-reconciliation that pull_repo performs — this path
    // also advances service_domain_pull_state cursors, so it must check too.
    reconcile_store_generation(db, svc.id, &caps, name)?;

    // §5.3: detect a floor the ceiling cannot reach before the per-file pull (#300).
    if let (
        PullMode::Bucketed {
            prefix_bits: advertised,
        },
        Some(floor),
    ) = (&caps.mode, caps.min_query_bits)
    {
        let base = (*advertised).min(max_query_bits);
        for domain in caps.domains() {
            // #195: notify on sha256 regardless of native/added (mirror or snapshot).
            if domain == HashDomain::Sha256 && base < floor {
                note_floor_above_ceiling(caps_cache, svc.id, name, domain, max_query_bits, floor);
            }
        }
    }

    // ── Resume token validation (§5.6) ─────────────────────────────────────
    // Determine per-leg resume-from values using per-leg fingerprints (#270):
    //   • Blake3 leg fingerprint: validated here against the recomputed blake3
    //     key list. Any mismatch → whole token stale → (0, 0).
    //   • SHA-256 leg fingerprint: validated lazily below, after sha_keys is
    //     built (requires a DB lookup). A mismatch resets sha256_resume_from to 0.
    //   • A leg with buckets_done == total is fully done; resume_from is set to
    //     total so fetch_buckets_resumable_inner exits immediately (§5.6 G4).
    // For WholeRepo mode or a missing token, resume_from is always 0.
    let mut sha256_resume_from: usize = 0;
    let blake3_resume_from = if let (Some(token), PullMode::Bucketed { .. }) = (resume, &caps.mode)
    {
        // Recompute blake3 keys at the token's prefix_bits.
        // No floor on the blake3 leg (#195), so this is the plain ceiling clamp.
        let b3_bits = effective_prefix_bits(token.prefix_bits, max_query_bits);
        let mut b3_keys: Vec<String> = hashes.iter().map(|h| bucket_key(h, b3_bits)).collect();
        b3_keys.sort();
        b3_keys.dedup();
        // Validate per-leg: find the blake3 leg and compare its fingerprint.
        if let Some(b3_leg) = token.legs.iter().find(|l| l.domain == "blake3") {
            let got = fnv1a64_keys(&b3_keys);
            if got == b3_leg.fingerprint {
                // Blake3 fingerprint valid; tentatively accept sha256 cursor too
                // (sha256 fingerprint is re-validated below after sha_keys builds).
                let s2_leg = token.legs.iter().find(|l| l.domain == "sha256");
                sha256_resume_from = s2_leg.map(|l| l.buckets_done).unwrap_or(0);
                let b3_from = if b3_leg.total > 0 && b3_leg.buckets_done >= b3_leg.total {
                    // Blake3 fully done — skip the fetch entirely this attempt.
                    b3_leg.total
                } else {
                    b3_leg.buckets_done
                };
                tracing::info!(
                    target: "sync",
                    repo = %name,
                    blake3_from = b3_from,
                    sha256_from = sha256_resume_from,
                    total = b3_keys.len(),
                    "resuming per-file pull from checkpoint"
                );
                b3_from
            } else {
                tracing::debug!(
                    target: "sync",
                    repo = %name,
                    expected = ?b3_leg.fingerprint,
                    got = ?got,
                    "resume token stale (blake3 fingerprint mismatch); pulling from zero"
                );
                0
            }
        } else {
            // No blake3 leg in token: either the blake3 leg was not present in the
            // original pull (SHA-256-only repo) or an old token format.
            // Accept the sha256 cursor tentatively; sha256 fingerprint checked below.
            let s2_leg = token.legs.iter().find(|l| l.domain == "sha256");
            sha256_resume_from = s2_leg.map(|l| l.buckets_done).unwrap_or(0);
            0
        }
    } else {
        0
    };

    // ── BLAKE3 leg fetch ────────────────────────────────────────────────────
    let blake3_leg: Option<LegFetch> = if caps.serves(HashDomain::Blake3) {
        observer.set_domain(Some("blake3"));
        let leg = fetch_scoped_resumable(
            &client,
            &caps,
            &svc.url,
            HashDomain::Blake3,
            hashes,
            max_query_bits,
            observer,
            blake3_resume_from,
        );
        Some(leg)
    } else {
        None
    };

    // Stop if blake3 failed — sha256 would use the same buckets and fail for
    // the same reason. (§5.3 leg matrix: blake3 partial → sha256 not started.)
    let blake3_failed = blake3_leg
        .as_ref()
        .map(|l| l.error.is_some())
        .unwrap_or(false);

    // ── SHA-256 leg: interop lookup + fetch ─────────────────────────────────
    // Build sha_to_blake3 and sha_keys regardless of blake3 failure so we can
    // still return meaningful missing_sha256 data, but skip the actual fetch.
    let mut sha_to_blake3: HashMap<String, Hash> = HashMap::new();
    let mut sha_keys: Vec<Hash> = Vec::new();
    let mut missing_sha256: Vec<Hash> = Vec::new();
    let sha256_leg: Option<LegFetch>;

    if caps.serves(HashDomain::Sha256) {
        let mut unparseable_n: u64 = 0;
        let mut unparseable_samples: Vec<String> = Vec::new();
        {
            let db_guard = db.lock_recover();
            for h in hashes {
                match db_guard.sha256_of(h)? {
                    Some(sha_hex) => {
                        let sha_hex = sha_hex.to_lowercase();
                        match sha_hex.parse::<Hash>() {
                            Ok(sha_as_hash) => {
                                sha_keys.push(sha_as_hash);
                                sha_to_blake3.insert(sha_hex, *h);
                            }
                            Err(_) => {
                                unparseable_n += 1;
                                if unparseable_samples.len() < 3 {
                                    unparseable_samples.push(truncate_for_log(&sha_hex));
                                }
                                missing_sha256.push(*h);
                            }
                        }
                    }
                    None => missing_sha256.push(*h),
                }
            }
        }
        if unparseable_n > 0 {
            tracing::warn!(
                target: "sync",
                repo = %name,
                files = unparseable_n,
                sample = %unparseable_samples.join(", "),
                "per-file pull: files have an unparseable sha256 stored in the DB \
                 (data integrity issue); skipping their sha256-domain query"
            );
        }
        if !missing_sha256.is_empty() {
            tracing::warn!(
                target: "sync",
                repo = %name,
                files = missing_sha256.len(),
                "per-file pull: some files could not be resolved to a SHA-256 (NULL, \
                 unparseable stored value, or not in the library); no sha256-domain query \
                 was issued for them — the NULL case is repairable by a library backfill, \
                 others are not"
            );
        }

        // Validate sha256 leg fingerprint now that sha_keys is available.
        // A sha256 backfill between failure and retry could reorder the sha256
        // key list while the blake3 fingerprint still matched — validate the
        // sha256 key list independently (#270 §5.6). A mismatch resets only
        // sha256_resume_from to 0 (per-leg stale, not whole-token stale).
        if sha256_resume_from > 0 {
            if let Some(token) = resume {
                if let Some(s2_leg) = token.legs.iter().find(|l| l.domain == "sha256") {
                    // A refused negotiation (#300) means the sha256 leg sends
                    // nothing this attempt, so there is no cursor to resume from
                    // and no key list to fingerprint — drop the cursor and let
                    // the leg itself report the refusal.
                    match effective_prefix_bits_floored(
                        token.prefix_bits,
                        max_query_bits,
                        caps.min_query_bits,
                    ) {
                        Err(_) => sha256_resume_from = 0,
                        Ok(s2_bits) => {
                            let mut s2_key_strs: Vec<String> =
                                sha_keys.iter().map(|h| bucket_key(h, s2_bits)).collect();
                            s2_key_strs.sort();
                            s2_key_strs.dedup();
                            let got_s2 = fnv1a64_keys(&s2_key_strs);
                            if got_s2 != s2_leg.fingerprint {
                                tracing::debug!(
                                    target: "sync",
                                    repo = %name,
                                    expected = ?s2_leg.fingerprint,
                                    got = ?got_s2,
                                    "sha256 leg fingerprint mismatch; resuming sha256 from zero"
                                );
                                sha256_resume_from = 0;
                            } else if s2_leg.total > 0 && s2_leg.buckets_done >= s2_leg.total {
                                // SHA-256 leg fully done — skip the fetch entirely.
                                sha256_resume_from = s2_leg.total;
                            }
                        }
                    }
                }
            }
        }

        if blake3_failed || sha_keys.is_empty() {
            // Blake3 failed → skip sha256 per §5.3 leg matrix.
            // Or nothing to query.
            sha256_leg = None;
        } else {
            observer.set_domain(Some("sha256"));
            let raw_leg = fetch_scoped_resumable(
                &client,
                &caps,
                &svc.url,
                HashDomain::Sha256,
                &sha_keys,
                max_query_bits,
                observer,
                sha256_resume_from,
            );
            // Translate sha256-keyed rows back to BLAKE3 identities.
            let translated_entries = translate_sha256_entries(raw_leg.entries, &sha_to_blake3);
            // Coalesce entries by hash (bucket responses are not deduplicated — #143).
            let mut by_hash: HashMap<Hash, Vec<(Tag, Option<String>)>> =
                HashMap::with_capacity(translated_entries.len());
            for (hash, tags) in translated_entries {
                by_hash.entry(hash).or_default().extend(tags);
            }
            sha256_leg = Some(LegFetch {
                entries: by_hash.into_iter().collect(),
                buckets_done: raw_leg.buckets_done,
                total: raw_leg.total,
                keys: raw_leg.keys,
                prefix_bits: raw_leg.prefix_bits,
                resume_from: raw_leg.resume_from,
                error: raw_leg.error,
                whole_repo: raw_leg.whole_repo,
            });
        }
    } else {
        sha256_leg = None;
    }

    // Coalesce blake3 entries by hash (same dedup as sha256 above).
    let blake3_entries: TaggedEntries = if let Some(ref leg) = blake3_leg {
        let mut by_hash: HashMap<Hash, Vec<(Tag, Option<String>)>> =
            HashMap::with_capacity(leg.entries.len());
        for (hash, tags) in leg.entries.iter() {
            by_hash.entry(*hash).or_default().extend(tags.clone());
        }
        by_hash.into_iter().collect()
    } else {
        vec![]
    };
    let sha256_entries: TaggedEntries = if let Some(ref leg) = sha256_leg {
        leg.entries.clone()
    } else {
        vec![]
    };

    // ── Build covered-hash subsets for partial apply (§5.3) ─────────────────
    // For each leg: entries cover [resume_from, buckets_done) only — prior-
    // attempt buckets [0, resume_from) must not be re-merged (§5.3).
    let blake3_covered: Vec<Hash> = covered_hashes_for_leg(hashes, blake3_leg.as_ref());
    // sha256 covered subset: which blake3 hashes had their sha256 fully fetched?
    let sha256_covered: Vec<Hash> =
        covered_blake3_for_sha256_leg(&sha_to_blake3, &sha_keys, sha256_leg.as_ref());

    // Union of both covered sets — computed before the DB lock (pure key math).
    // HashSet dedup keeps this O(n) instead of O(n²) (#270 fix).
    let all_covered: Vec<Hash> = {
        let cap = blake3_covered.len() + sha256_covered.len();
        let mut seen = std::collections::HashSet::with_capacity(cap);
        let mut v = Vec::with_capacity(cap);
        for &h in blake3_covered.iter().chain(sha256_covered.iter()) {
            if seen.insert(h) {
                v.push(h);
            }
        }
        v
    };

    // ── Apply phase (per-leg scoped merges) ─────────────────────────────────
    observer.set_domain(None);
    observer.on_phase(naiad_netproto::PullPhase::Merging);
    let db_guard = db.lock_recover();

    // Cross-leg monotonic counter: blake3_n is the offset for the sha256
    // closure. The progress total is the *distinct*-file union, not the
    // per-leg sum — on a dual-identity library the legs cover mostly the same
    // files, and summing them doubled the toast's denominator (#279).
    let blake3_n = blake3_covered.len();
    let sha256_n = sha256_covered.len();
    let union_total = all_covered.len();
    let apply_started = std::time::Instant::now();

    let mut added = 0u64;
    if !blake3_covered.is_empty() {
        let service_id = svc.id;
        let domain = HashDomain::Blake3.as_str();
        tracing::debug!(target: "db", service_id, domain, files = blake3_n, sub = "interning", "applying pulled mappings");
        let mut blake3_cb = {
            let obs = observer;
            move |p: MergeProgress| {
                // blake3_covered is duplicate-free, so blake3_n ≤ union_total;
                // the clamp is a cheap invariant guard, matching the sha256
                // side's saturating math (#279).
                let done = (p.files_done as usize).min(union_total);
                let total = union_total;
                let mappings = p.mappings;
                let (work_done, work_total) =
                    apply_work(ApplyLeg::Blake3, p.files_done, blake3_n, sha256_n);
                let sub = match p.sub {
                    MergeSub::Interning => "interning",
                    MergeSub::Writing => "writing",
                };
                tracing::debug!(
                    target: "db",
                    service_id,
                    domain,
                    done,
                    total,
                    work_done,
                    work_total,
                    mappings,
                    sub,
                    elapsed_ms = apply_started.elapsed().as_millis() as u64,
                    "applying pulled mappings"
                );
                let apply_sub = match p.sub {
                    MergeSub::Interning => ApplySub::Interning,
                    MergeSub::Writing => ApplySub::Writing,
                };
                obs.on_phase(naiad_netproto::PullPhase::Applying {
                    done,
                    total,
                    work_done,
                    work_total,
                    mappings,
                    sub: apply_sub,
                });
            }
        };
        added += db_guard
            .merge_pulled_mappings_for_files_in_domain_with_progress(
                svc.id,
                &blake3_covered,
                HashDomain::Blake3.as_str(),
                &blake3_entries,
                Some(&mut blake3_cb),
            )?
            .mappings;
    }
    if !sha256_covered.is_empty() {
        let service_id = svc.id;
        let domain = HashDomain::Sha256.as_str();
        tracing::debug!(target: "db", service_id, domain, files = sha256_n, sub = "interning", "applying pulled mappings");
        let mut sha256_cb = {
            let obs = observer;
            move |p: MergeProgress| {
                // Cross-leg offset: sha256 done starts from blake3_n so the
                // bar never rewinds between the two domain legs (#270), and
                // is scaled onto the distinct-file union (#279).
                let done =
                    sha256_apply_done(p.files_done as usize, sha256_n, blake3_n, union_total);
                let total = union_total;
                let mappings = p.mappings;
                let (work_done, work_total) =
                    apply_work(ApplyLeg::Sha256, p.files_done, blake3_n, sha256_n);
                let sub = match p.sub {
                    MergeSub::Interning => "interning",
                    MergeSub::Writing => "writing",
                };
                tracing::debug!(
                    target: "db",
                    service_id,
                    domain,
                    done,
                    total,
                    work_done,
                    work_total,
                    mappings,
                    sub,
                    elapsed_ms = apply_started.elapsed().as_millis() as u64,
                    "applying pulled mappings"
                );
                let apply_sub = match p.sub {
                    MergeSub::Interning => ApplySub::Interning,
                    MergeSub::Writing => ApplySub::Writing,
                };
                obs.on_phase(naiad_netproto::PullPhase::Applying {
                    done,
                    total,
                    work_done,
                    work_total,
                    mappings,
                    sub: apply_sub,
                });
            }
        };
        added += db_guard
            .merge_pulled_mappings_for_files_in_domain_with_progress(
                svc.id,
                &sha256_covered,
                HashDomain::Sha256.as_str(),
                &sha256_entries,
                Some(&mut sha256_cb),
            )?
            .mappings;
    }

    // `mappings` feeds the wire's `mappings_added`, which is additive by
    // contract — so it stays the sum of what the legs actually wrote, and a
    // repeat pull still reports zero. `matched_files` is read back instead of
    // summed, because a file both domains matched would otherwise be counted
    // once per domain (the double-count the pre-#151 coalesce prevented).
    // For a partial apply, we read against the covered subset (the only files
    // that were actually touched by this pull). When all_covered is empty (a
    // total failure — nothing was fetched or applied), skip the stats query:
    // reporting pre-existing mappings as applied_files would be wrong (#270).
    let stats = MergeStats {
        matched_files: if all_covered.is_empty() {
            0
        } else {
            db_guard
                .file_mapping_stats(svc.id, &all_covered)?
                .matched_files
        },
        mappings: added,
    };

    // ── Build failure + resume token if any leg had an error ────────────────
    let failure = build_failure(
        name,
        hashes,
        max_query_bits,
        blake3_leg.as_ref(),
        sha256_leg.as_ref(),
        &sha_keys,
        &stats,
        started.elapsed().as_millis() as u64,
    );

    if let Some(ref f) = failure {
        tracing::warn!(
            target: "sync",
            repo = %name,
            windows_done = f.windows_done,
            windows_total = f.windows_total,
            applied_files = stats.matched_files,
            applied_mappings = stats.mappings,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "per-file pull failed after partial apply"
        );
    } else {
        tracing::info!(
            target: "sync",
            repo = %name,
            matched = stats.matched_files,
            mappings = stats.mappings,
            missing_sha256 = missing_sha256.len(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "per-file pull finished"
        );
    }
    observer.on_phase(naiad_netproto::PullPhase::Done);
    Ok(FilePullOutcome {
        stats,
        missing_sha256,
        failure,
    })
}

/// Derive the covered blake3-hash subset for a leg (§5.3).
///
/// Only hashes whose bucket was fetched THIS attempt are covered — buckets
/// `[0, resume_from)` were applied by a prior attempt and must NOT be re-merged
/// (the merge is authoritative for the covered set and would clear them).
///
/// - `None` leg → nothing applied → empty vec.
/// - WholeRepo success (`keys.is_empty()`, no error) → all `hashes`.
/// - WholeRepo failure → empty vec.
/// - Bucketed: covered = hashes in `keys[resume_from..buckets_done]`.
///   When `resume_from == buckets_done` (fatal at the resume point) → empty.
fn covered_hashes_for_leg(hashes: &[Hash], leg: Option<&LegFetch>) -> Vec<Hash> {
    let leg = match leg {
        Some(l) => l,
        None => return vec![],
    };
    if leg.whole_repo {
        // WholeRepo: resume_from is always 0, fetch covers everything or nothing.
        return if leg.error.is_none() {
            hashes.to_vec()
        } else {
            vec![]
        };
    }
    // Bucketed: entries cover keys[resume_from..buckets_done] only.
    if leg.buckets_done <= leg.resume_from {
        // Nothing was fetched this attempt (fatal at the resume point).
        return vec![];
    }
    // compute bucket_key(h, leg.prefix_bits) for each hash and check it against
    // the fetched-bucket set keys[resume_from..buckets_done].
    // We use leg.prefix_bits directly (stored in LegFetch) so that we call
    // bucket_key with the exact same width that produced leg.keys — note that
    // bucket_key always returns a 64-char hex string (hash with low bits zeroed),
    // NOT a short prefix, so we cannot infer the width from key length.
    let fetched: std::collections::HashSet<String> = leg.keys[leg.resume_from..leg.buckets_done]
        .iter()
        .cloned()
        .collect();
    hashes
        .iter()
        .filter(|h| fetched.contains(&bucket_key(h, leg.prefix_bits)))
        .copied()
        .collect()
}

/// Derive the covered blake3-hash subset for a sha256 leg (§5.3).
///
/// sha256 keys are derived from sha256 hashes, not blake3 hashes. We need to
/// map fetched sha256 bucket keys back to blake3 identities via `sha_to_blake3`.
/// Like [`covered_hashes_for_leg`], only buckets `[resume_from, buckets_done)`
/// are covered — prior-attempt buckets `[0, resume_from)` must NOT be re-merged.
fn covered_blake3_for_sha256_leg(
    sha_to_blake3: &HashMap<String, Hash>,
    sha_keys: &[Hash],
    leg: Option<&LegFetch>,
) -> Vec<Hash> {
    let leg = match leg {
        Some(l) => l,
        None => return vec![],
    };
    if leg.whole_repo {
        // WholeRepo: resume_from is always 0; covers all sha_keys on success.
        return if leg.error.is_none() {
            sha_to_blake3.values().copied().collect()
        } else {
            vec![]
        };
    }
    if leg.buckets_done <= leg.resume_from {
        // Nothing was fetched this attempt.
        return vec![];
    }
    // Bucketed: entries cover keys[resume_from..buckets_done] only.
    let fetched: std::collections::HashSet<String> = leg.keys[leg.resume_from..leg.buckets_done]
        .iter()
        .cloned()
        .collect();
    let mut result = Vec::new();
    for sha_hash in sha_keys {
        // bucket_key returns a 64-char hex string (hash with low bits zeroed);
        // use leg.prefix_bits directly, matching how leg.keys was built.
        let k = bucket_key(sha_hash, leg.prefix_bits);
        if fetched.contains(&k) {
            if let Some(&blake3) = sha_to_blake3.get(&sha_hash.to_hex()) {
                result.push(blake3);
            }
        }
    }
    result
}

/// Build a [`PullFailure`] if any leg had an error, or `None` on full success.
///
/// `sha_keys`: the sha256 hash keys (needed to compute the sha256 leg fingerprint
/// when `sha256_leg` is `None` — e.g. blake3 failed before sha256 started).
#[allow(clippy::too_many_arguments)]
fn build_failure(
    name: &str,
    hashes: &[Hash],
    max_query_bits: u32,
    blake3_leg: Option<&LegFetch>,
    sha256_leg: Option<&LegFetch>,
    sha_keys: &[Hash],
    _stats: &MergeStats,
    _elapsed_ms: u64,
) -> Option<PullFailure> {
    // Determine whether any leg had an error.
    let blake3_err = blake3_leg.and_then(|l| l.error.as_ref());
    let sha256_err = sha256_leg.and_then(|l| l.error.as_ref());
    let first_error = blake3_err.or(sha256_err);
    let first_error = first_error?;

    // Sum windows across legs (buckets_done / total).
    let blake3_done = blake3_leg.map(|l| l.buckets_done).unwrap_or(0);
    let blake3_total = blake3_leg.map(|l| l.total).unwrap_or(0);
    let sha256_done = sha256_leg.map(|l| l.buckets_done).unwrap_or(0);
    let sha256_total = sha256_leg.map(|l| l.total).unwrap_or(0);
    let windows_done = blake3_done + sha256_done;
    let windows_total = blake3_total + sha256_total;

    // Build resume token (§5.6): record ALL legs that participated, including
    // fully-done ones (buckets_done == total). Done legs are recorded so that
    // on retry the validator can skip them rather than refetching from zero
    // (#270 §5.6 G4). Each leg carries its own fingerprint (#270 §5.6) —
    // the sha256 key list is fingerprinted independently of blake3.
    let token_prefix_bits = blake3_leg
        .map(|l| {
            if l.prefix_bits > 0 {
                l.prefix_bits
            } else {
                max_query_bits
            }
        })
        .unwrap_or(max_query_bits);

    let mut legs: Vec<PullResumeLeg> = Vec::new();

    if let Some(leg) = blake3_leg {
        let leg_fp = fnv1a64_keys(&leg.keys); // keys is empty for WholeRepo
        legs.push(PullResumeLeg {
            domain: "blake3".into(),
            buckets_done: leg.buckets_done,
            total: leg.total,
            fingerprint: leg_fp,
        });
    }

    if let Some(leg) = sha256_leg {
        let leg_fp = fnv1a64_keys(&leg.keys);
        legs.push(PullResumeLeg {
            domain: "sha256".into(),
            buckets_done: leg.buckets_done,
            total: leg.total,
            fingerprint: leg_fp,
        });
    } else if !sha_keys.is_empty() {
        // blake3 failed so sha256 was not started, but there would have been
        // a sha256 leg — record it at 0 with an empty fingerprint so retry
        // re-derives it. The fingerprint will not match → sha256 resumes from 0.
        // Use token_prefix_bits to derive sha256 bucket keys for fingerprint.
        let mut s2_key_strs: Vec<String> = sha_keys
            .iter()
            .map(|h| bucket_key(h, token_prefix_bits))
            .collect();
        s2_key_strs.sort();
        s2_key_strs.dedup();
        legs.push(PullResumeLeg {
            domain: "sha256".into(),
            buckets_done: 0,
            total: 0,
            fingerprint: fnv1a64_keys(&s2_key_strs),
        });
    }

    // For WholeRepo (no keys), recompute fingerprint from hashes for blake3.
    // For Bucketed, blake3_leg.keys already holds the sorted key list.
    let _ = hashes; // unused now — fingerprints are per-leg

    Some(PullFailure {
        message: format!("{first_error:#}"),
        windows_done,
        windows_total,
        resume: PullResumeToken {
            repo: name.to_string(),
            prefix_bits: token_prefix_bits,
            legs,
        },
    })
}

/// One domain's worth of a pull: entries already translated to BLAKE3 file
/// identities, the cursor the repo returned, and a file-id watermark.
struct DomainPull {
    entries: TaggedEntries,
    cursor: u64,
    /// File-id watermark read atomically with the owned-hash / sha256-map query so
    /// the stored pull-state marker never overshoots what was actually requested.
    /// `None` is only correct for the BLAKE3 WholeRepo arm: a whole-repo blake3
    /// fetch resolves file ids at merge time and genuinely covers every file in
    /// existence, so [`record_domain_cursor`] may safely re-read `max_file_id`.
    /// SHA-256 arms must always carry `Some(file_marker)` because the translation
    /// map (`sha_to_blake3`) is snapshotted at T1 — files imported after T1 are
    /// absent from the map and silently dropped from the entries regardless of mode.
    marker: Option<i64>,
}

/// Record one `(service, domain)` pair's pull state after a merge.
///
/// `cursor == 0` means the repo is pre-incremental, stopped advertising, or —
/// in snapshot mode — has no sequence at all. A stale stored cursor could
/// outlive a repo rebuild and dodge the reset guard, so drop the state and
/// start over next time.
///
/// `marker` is the domain's watermark read atomically with the owned-key set
/// (`files.id` for BLAKE3, `sha256_seq` for SHA-256); when `None` (BLAKE3
/// WholeRepo only) the watermark is re-read as `max_file_id` under this lock
/// because a whole-repo blake3 fetch covers every file that could exist at the
/// query time. SHA-256 callers must always pass `Some` — the `None` fallback is
/// in file-id units and would store the wrong unit for a sha256_seq marker.
fn record_domain_cursor(
    db_guard: &Db,
    service_id: i64,
    domain: HashDomain,
    cursor: u64,
    marker: Option<i64>,
) -> Result<()> {
    if cursor > 0 {
        let m = match marker {
            Some(m) => m,
            None => db_guard.max_file_id()?,
        };
        db_guard.set_mapping_pull_state(service_id, domain.as_str(), cursor, m)?;
    } else {
        db_guard.clear_mapping_pull_state(service_id, domain.as_str())?;
    }
    Ok(())
}

/// Authoritatively merge one domain's entries into a service and record that
/// domain's cursor.
///
/// The merge is scoped to `domain`'s provenance bit, so it is authoritative for
/// that domain across the whole service and inert with respect to every other
/// domain's rows. Calling it once per domain in a single pull is therefore safe
/// — the one-merge contract this function carried before #151 is retired.
fn merge_domain_entries(
    db_guard: &Db,
    service_id: i64,
    domain: HashDomain,
    pull: DomainPull,
) -> Result<MergeStats> {
    let domain_str = domain.as_str();
    tracing::debug!(target: "db", service_id, domain = domain_str, files = pull.entries.len(), sub = "writing", "applying pulled mappings");
    let apply_started = std::time::Instant::now();
    // Log-only closure (#270): full-repo merges don't have an SSE observer, but
    // they still emit per-stride progress so `naiad.log` shows the merge alive.
    let mut log_cb = |p: MergeProgress| {
        let sub = match p.sub {
            MergeSub::Writing => "writing",
            MergeSub::Interning => "interning",
        };
        tracing::debug!(
            target: "db",
            service_id,
            domain = domain_str,
            done = p.files_done,
            total = p.files_total,
            mappings = p.mappings,
            sub,
            elapsed_ms = apply_started.elapsed().as_millis() as u64,
            "applying pulled mappings"
        );
    };
    let stats = db_guard.merge_pulled_mappings_in_domain_with_progress(
        service_id,
        domain_str,
        &pull.entries,
        Some(&mut log_cb),
    )?;
    record_domain_cursor(db_guard, service_id, domain, pull.cursor, pull.marker)?;
    Ok(stats)
}

/// Pull one hash domain incrementally (bucket deltas) and merge it, scoped to
/// that domain's provenance bit so it composes with an independent leg for the
/// other domain in the same pull.
///
/// Parameterised — not forked — from the old `pull_blake3_delta`: exactly four
/// concerns vary by domain (key source, new-keys query, marker read, entry
/// translation), and every subtle part (the same-lock marker read, the
/// first-pull `since` fill, the cursor-reset guard, the min-cursor chunk merge
/// in `fetch_bucket_delta_in`) is shared, so a fix to any of them lands once.
/// `pull_domain_delta` never asks WHICH domains a repo serves — only how to key
/// the one it was handed — which is what lets "sha256 is the only domain" and
/// "sha256 is an added domain" share this path (spec decision 2).
#[allow(clippy::too_many_arguments)] // 8 params: domain-generic parameterisation; grouping would obscure the strategy
fn pull_domain_delta(
    db: &Mutex<Db>,
    client: &RepoClient,
    caps: &Caps,
    svc: &SharedService,
    name: &str,
    advertised: u32,
    max_query_bits: u32,
    domain: HashDomain,
) -> Result<MergeStats> {
    let started = Instant::now();
    // #195: apply the floor to the sha256 domain whether it is native (mirror
    // mode) or added (snapshot mode). Blake3 domain: never floored.
    let floor = caps.min_query_bits.filter(|_| domain == HashDomain::Sha256);
    let prefix_bits = clamped_prefix_bits(caps, domain, name, advertised, max_query_bits, floor)?;

    // One brief lock reads everything that must be mutually consistent: owned
    // keys, the stored cursor+marker, the CURRENT marker, and the new-keys set —
    // so a file that gains a key mid-read can't land inside `current_marker`
    // while missing from the requested buckets. The sha256 arm also snapshots
    // its sha256→blake3 translation map here, against the same marker
    // (max_sha256_seq), so the map and the marker agree.
    let (owned, sha_to_blake3, stored_cursor, stored_marker, current_marker, new_keys) = {
        let db = db.lock_recover();
        let cursor = db.mapping_cursor(svc.id, domain.as_str())?;
        let marker = db.last_pull_file_marker(svc.id, domain.as_str())?;
        match domain {
            HashDomain::Sha256 => {
                let (keys, map, _malformed) = db.sha256_domain_pull_inputs()?;
                let current = db.max_sha256_seq()?;
                let new_keys =
                    db.owned_sha256_bucket_keys_after_seq(prefix_bits, marker.unwrap_or(0))?;
                (keys, Some(map), cursor, marker, current, new_keys)
            }
            _ => {
                let owned = db.owned_hashes()?;
                let current = db.max_file_id()?;
                let new_keys =
                    db.owned_bucket_keys_after_file_id(prefix_bits, marker.unwrap_or(0))?;
                (owned, None, cursor, marker, current, new_keys)
            }
        }
    };
    let mut keys: Vec<String> = owned.iter().map(|h| bucket_key(h, prefix_bits)).collect();
    keys.sort();
    keys.dedup();

    let wire = caps.wire_domain(domain);
    let cursor = stored_cursor.unwrap_or(0).max(0) as u64;
    let mut since: Vec<u64> = keys
        .iter()
        .map(|k| {
            if new_keys.binary_search(k).is_ok() {
                0
            } else {
                cursor
            }
        })
        .collect();
    if stored_marker.is_none() {
        since.fill(0);
    }

    let mut delta = client
        .fetch_bucket_delta_in(prefix_bits, &keys, &since, wire)
        .with_context(|| format!("pulling bucket deltas from {}", svc.url))?;

    if stored_cursor.is_some_and(|c| delta.cursor < c as u64) {
        since.fill(0);
        delta = client
            .fetch_bucket_delta_in(prefix_bits, &keys, &since, wire)
            .with_context(|| format!("re-syncing bucket deltas from {}", svc.url))?;
    }

    let full_buckets: Vec<(String, String)> = keys
        .iter()
        .zip(since.iter())
        .filter_map(|(k, s)| {
            if *s == 0 {
                let lo = k.parse::<Hash>().ok()?;
                Some((bucket_key(&lo, prefix_bits), bucket_upper(&lo, prefix_bits)))
            } else {
                None
            }
        })
        .collect();
    let inputs = mapping_delta_inputs(delta.changes);
    // Translate to blake3 identities before the merge. Blake3 is identity;
    // sha256 maps each row through the snapshotted map (dropping unowned rows),
    // so `merge_mapping_delta`'s per-row path stays blake3-keyed and unchanged.
    let changes = match &sha_to_blake3 {
        Some(map) => translate_sha256_delta_inputs(inputs, map),
        None => inputs,
    };
    let db_guard = db.lock_recover();
    let stats = db_guard.merge_mapping_delta(
        svc.id,
        domain.as_str(),
        &changes,
        &full_buckets,
        delta.cursor,
        current_marker,
    )?;
    tracing::debug!(
        target: "sync",
        repo = %name,
        domain = domain.as_str(),
        prefix_bits,
        keys = keys.len(),
        since_zero = since.iter().filter(|s| **s == 0).count(),
        changes = changes.len(),
        mappings = stats.mappings,
        cursor = delta.cursor,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "domain delta pull finished"
    );
    Ok(stats)
}

/// Record, once per `(svc_id, domain)` per session, that this repo's advertised
/// floor is finer than the user's privacy ceiling permits, so that domain's leg
/// sends nothing. Emits one `warn!(target: "sync", …)` line and pushes a
/// UI-toast notice into `caps_cache.pending_notices` (#179 §5.3, #300).
/// Subsequent calls for the same `(svc_id, domain)` are silent (warn-once).
///
/// The notice names the width the repo demands and the knob that permits it,
/// because raising the per-repo ceiling is the user's decision to make — the
/// client will not make it for them by widening the query (ADR 0001 §8).
fn note_floor_above_ceiling(
    caps_cache: &CapsCache,
    svc_id: i64,
    name: &str,
    domain: HashDomain,
    ceiling: u32,
    floor: u32,
) {
    let first = caps_cache
        .floor_clamp_warned
        .lock_recover()
        .insert((svc_id, domain));
    if !first {
        return; // already reported this session
    }
    let msg = format!(
        "repo {name}: this repo answers no {domain} query coarser than {floor} bits, \
         and your privacy ceiling for it is {ceiling} bits — so no {domain} query was \
         sent. Querying at {floor} bits would reveal that much of each file's hash to \
         this repo; if you trust it, set max_query_bits = {floor} for it in [[repos]] \
         (or pick that width in Settings).",
        domain = domain.as_str()
    );
    tracing::warn!(
        target: "sync",
        repo = %name,
        domain = domain.as_str(),
        ceiling,
        floor,
        "repo floor above the privacy ceiling; leg refused, no query sent"
    );
    caps_cache
        .pending_notices
        .lock_recover()
        .entry(svc_id)
        .or_default()
        .push(msg);
}

/// Clamp `advertised` to `max_query_bits` (the caller's privacy ceiling) and
/// emit a structured log event when the clamp fires. Shared by
/// [`fetch_blake3_entries`] and [`fetch_sha256_entries`] so the message stays
/// consistent and `domain` is always present as a field.
///
/// The clamp fires on two qualitatively different repo kinds:
///
/// * **Non-snapshot repos** advertise a finite prefix width (e.g. 24 bits) that
///   the server can scan efficiently; a clamp here is purely a local privacy
///   choice and proceeds safely → logged at `debug!`.
/// * **Snapshot-inferred repos** advertise 256 bits (the full hash width) because
///   they cannot do bounded bucket scans — the snapshot backend enumerates the
///   whole store. The client default ceiling of 24 bits will therefore clamp
///   every pull, forcing wide range scans that predictably blow the HTTP
///   timeout (#169). This condition is logged at `warn!` so operators notice
///   and can add `max_query_bits = 256` to the `[[repos]]` entry.
fn clamped_prefix_bits(
    caps: &naiad_netproto::Caps,
    domain: HashDomain,
    name: &str,
    advertised: u32,
    max_query_bits: u32,
    floor: Option<u32>,
) -> Result<u32> {
    // A floor finer than the ceiling permits has no width to clamp to at all —
    // the caller must abandon the leg (#300). The refusal carries its own
    // explanation, so nothing is logged here beyond what the caller reports.
    let prefix_bits = effective_prefix_bits_floored(advertised, max_query_bits, floor)?;
    // §5.4: fire the #169 clamp-down warn only when the clamp was the ceiling's
    // doing and the result still clears the floor. When the width sits exactly
    // at the floor (ceiling == floor), `prefix_bits > f` is false → no warn,
    // which is correct: the width is serveable, not a doomed coarse scan.
    if prefix_bits < advertised && floor.is_none_or(|f| prefix_bits > f) {
        if caps.snapshot_inferred() {
            tracing::warn!(
                target: "sync",
                repo = %name,
                domain = domain.as_str(),
                advertised,
                ceiling = max_query_bits,
                effective = prefix_bits,
                "privacy ceiling clamps this snapshot-backed repo's queries; \
                 coarse buckets force slow range scans and can time out — \
                 consider raising max_query_bits for this repo in [[repos]]"
            );
        } else {
            tracing::debug!(
                target: "sync",
                repo = %name,
                domain = domain.as_str(),
                advertised,
                ceiling = max_query_bits,
                effective = prefix_bits,
                "repo advertised a finer query prefix than the privacy ceiling; \
                 clamping (pull proceeds with wider buckets, more download)"
            );
        }
    }
    Ok(prefix_bits)
}

/// Pessimistic first-window seed (ms/bucket) for a coarse pull with no measured
/// hint (#178 §5.3). Large enough that `round(WINDOW_TARGET_MS / this)` is far
/// below `MIN_WINDOW`, so netproto's `.max(MIN_WINDOW)` clamp seeds the first
/// window at exactly the 32-bucket floor instead of the body-budget maximum.
/// Models "unmeasured coarse bucket ⇒ assume expensive," which #170 proved
/// correct at ≤ 24 bits on the PTR snapshot.
const COARSE_BOOTSTRAP_MS: f64 = 1.0e6;

/// The first-window `ms_per_bucket` seed to pass to `fetch_buckets_in` for a
/// bucketed pull of `domain` at `requested_bits`, given the repo `caps` and
/// the width it advertised (`advertised`, i.e. the `caps.mode` prefix bits)
/// (#178, spec §6.2 — that table is normative).
///
/// * A usable hint (`caps.serve_hint[domain].ms_per_bucket > 0`) is re-scaled
///   from the width it was measured at onto `requested_bits` along the cost
///   curve `cost(b) ∝ 2^(-b)`:
///   `scaled = ms × 2^(hint_bits − requested_bits)`.
///   `hint_bits` defaults to `advertised` when the server did not stamp it
///   (pre-#178 or non-normalising server — §5.2 fallback).
/// * No usable hint and the pull is clamped COARSER than advertised
///   (`requested_bits < advertised`) → the §5.3 bootstrap: a pessimistic seed
///   that collapses netproto's first window to `MIN_WINDOW`.
/// * No usable hint and not clamped coarse → `None` (netproto's body-budget-max
///   first window, today's behaviour — fine-width first windows are cheap).
/// * Malformed hint (`ms_per_bucket ≤ 0` or non-finite) is treated as absent.
fn seed_ms_per_bucket(
    caps: &naiad_netproto::Caps,
    domain: HashDomain,
    advertised: u32,
    requested_bits: u32,
) -> Option<f64> {
    match caps.serve_hint.get(domain.as_str()) {
        Some(h) if h.ms_per_bucket > 0.0 && h.ms_per_bucket.is_finite() => {
            let hint_bits = h.hint_bits.unwrap_or(advertised);
            let e = (hint_bits as i32 - requested_bits as i32).clamp(
                -naiad_netproto::HINT_SHIFT_CLAMP,
                naiad_netproto::HINT_SHIFT_CLAMP,
            );
            Some(h.ms_per_bucket * 2f64.powi(e))
        }
        _ if requested_bits < advertised => Some(COARSE_BOOTSTRAP_MS),
        _ => None,
    }
}

/// Append the #169 remediation hint to a failed bucket fetch, but only when
/// this pull was actually clamped (`effective < advertised`) against a repo
/// that looks snapshot-backed. A coarse-width scan on a snapshot backend can
/// exceed the per-request HTTP timeout; the hint names the exact config key
/// that fixes it. On any other failure the chain is passed through untouched.
fn with_clamp_hint<T>(
    res: Result<T>,
    caps: &naiad_netproto::Caps,
    advertised: u32,
    effective: u32,
) -> Result<T> {
    if effective < advertised && caps.snapshot_inferred() {
        res.with_context(|| {
            format!(
                "pull was clamped to {effective}-bit buckets (repo supports {advertised}); \
                 snapshot repos scan slowly at coarse widths — consider \
                 `max_query_bits = {advertised}` for this repo in [[repos]]"
            )
        })
    } else {
        res
    }
}

/// Fetch the BLAKE3 domain non-incrementally (whole-repo or bucketed) and
/// return its entries. The incremental delta path deliberately lives inline in
/// [`pull_repo`]'s single-domain arm: deltas cannot be concatenated with
/// another domain's snapshot into one authoritative merge.
fn fetch_blake3_entries(
    db: &Mutex<Db>,
    client: &RepoClient,
    caps: &naiad_netproto::Caps,
    name: &str,
    url: &str,
    max_query_bits: u32,
) -> Result<DomainPull> {
    let wire = caps.wire_domain(HashDomain::Blake3);
    let (snapshot, marker) = match caps.mode {
        PullMode::WholeRepo => {
            let snap = client
                .fetch_snapshot_in(wire, &naiad_netproto::NoopObserver)
                .with_context(|| format!("pulling from {url}"))?;
            (snap, None)
        }
        PullMode::Bucketed {
            prefix_bits: advertised,
        } => {
            // Blake3 is always the native domain; the floor never applies here.
            let prefix_bits = clamped_prefix_bits(
                caps,
                HashDomain::Blake3,
                name,
                advertised,
                max_query_bits,
                None,
            )?;
            // Read max_file_id in the SAME lock as owned_hashes so no file
            // imported between the two reads can fall inside the marker while
            // missing from the queried buckets.
            let (owned, file_marker) = {
                let db = db.lock_recover();
                (db.owned_hashes()?, db.max_file_id()?)
            };
            let mut keys: Vec<String> = owned.iter().map(|h| bucket_key(h, prefix_bits)).collect();
            keys.sort();
            keys.dedup();
            let hint = seed_ms_per_bucket(caps, HashDomain::Blake3, advertised, prefix_bits);
            tracing::debug!(
                target: "sync",
                domain = HashDomain::Blake3.as_str(),
                advertised,
                requested_bits = prefix_bits,
                hint_bits = ?caps.serve_hint.get(HashDomain::Blake3.as_str()).and_then(|h| h.hint_bits),
                seed_ms = ?hint,
                "first-window seed"
            );
            let snap = with_clamp_hint(
                client
                    .fetch_buckets_in(
                        prefix_bits,
                        &keys,
                        wire,
                        hint,
                        &naiad_netproto::NoopObserver,
                        caps.streaming,
                    )
                    .with_context(|| format!("pulling buckets from {url}")),
                caps,
                advertised,
                prefix_bits,
            )?;
            (snap, Some(file_marker))
        }
    };
    let cursor = snapshot.cursor;
    let entries = mapping_snapshot_entries(snapshot);
    tracing::debug!(
        target: "sync",
        repo = %name,
        domain = HashDomain::Blake3.as_str(),
        entries = entries.len(),
        cursor,
        "domain fetch complete"
    );
    Ok(DomainPull {
        entries,
        cursor,
        marker,
    })
}

/// Fetch the SHA-256 domain (full pull), derive bucket keys from `files.sha256`,
/// and translate the returned sha256-keyed entries back to BLAKE3 identities.
/// The full-pull marker is `max_sha256_seq`; the incremental path lives in
/// `pull_domain_delta`.
fn fetch_sha256_entries(
    db: &Mutex<Db>,
    client: &RepoClient,
    caps: &naiad_netproto::Caps,
    name: &str,
    url: &str,
    max_query_bits: u32,
) -> Result<DomainPull> {
    let wire = caps.wire_domain(HashDomain::Sha256);
    // Read sha256_domain_pull_inputs and max_sha256_seq in one brief lock so
    // the map and the marker are consistent. The call now returns a
    // malformed-row count (#158); the WARN is already emitted by the DB layer.
    // The full-pull marker MUST be max_sha256_seq (the meta counter), read
    // in this same lock so it never overshoots the key set actually offered.
    // A files.id marker was unsound: a file backfilled after import keeps its
    // id but gains a NEW sha256 key, which a files.id marker would classify
    // "already covered" and never pull (spec §Watermark).
    let (sha_owned, sha_to_blake3, _malformed, sha_marker) = {
        let db = db.lock_recover();
        let (sha_owned, sha_to_blake3, malformed) = db.sha256_domain_pull_inputs()?;
        let sha_marker = db.max_sha256_seq()?;
        (sha_owned, sha_to_blake3, malformed, sha_marker)
    };
    let (snapshot, marker) = match caps.mode {
        PullMode::WholeRepo => {
            let snap = client
                .fetch_snapshot_in(wire, &naiad_netproto::NoopObserver)
                .with_context(|| format!("pulling from {url}"))?;
            // sha_to_blake3 was snapshotted at T1; files imported after T1 are absent
            // from the map and dropped from entries, so the marker must be T1.
            (snap, Some(sha_marker))
        }
        PullMode::Bucketed {
            prefix_bits: advertised,
        } => {
            // #195: sha256 domain always carries the floor — mirror (native) or
            // snapshot (added). The domain here is hardcoded to Sha256.
            let floor = caps.min_query_bits;
            let prefix_bits = clamped_prefix_bits(
                caps,
                HashDomain::Sha256,
                name,
                advertised,
                max_query_bits,
                floor,
            )?;
            let mut keys: Vec<String> = sha_owned
                .iter()
                .map(|h| bucket_key(h, prefix_bits))
                .collect();
            keys.sort();
            keys.dedup();
            let hint = seed_ms_per_bucket(caps, HashDomain::Sha256, advertised, prefix_bits);
            tracing::debug!(
                target: "sync",
                domain = HashDomain::Sha256.as_str(),
                advertised,
                requested_bits = prefix_bits,
                hint_bits = ?caps.serve_hint.get(HashDomain::Sha256.as_str()).and_then(|h| h.hint_bits),
                seed_ms = ?hint,
                "first-window seed"
            );
            let snap = with_clamp_hint(
                client
                    .fetch_buckets_in(
                        prefix_bits,
                        &keys,
                        wire,
                        hint,
                        &naiad_netproto::NoopObserver,
                        caps.streaming,
                    )
                    .with_context(|| format!("pulling buckets from {url}")),
                caps,
                advertised,
                prefix_bits,
            )?;
            (snap, Some(sha_marker))
        }
    };
    let cursor = snapshot.cursor;
    let sha_entries = mapping_snapshot_entries(snapshot);
    let entries = translate_sha256_entries(sha_entries, &sha_to_blake3);
    tracing::debug!(
        target: "sync",
        repo = %name,
        domain = HashDomain::Sha256.as_str(),
        entries = entries.len(),
        cursor,
        "domain fetch complete"
    );
    Ok(DomainPull {
        entries,
        cursor,
        marker,
    })
}

/// Truncate a peer-supplied string to 64 characters for log sampling.
/// Prevents a hostile peer from flooding the log with arbitrarily long values.
fn truncate_for_log(s: &str) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(64).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

fn mapping_snapshot_entries(snapshot: naiad_netproto::Snapshot) -> TaggedEntries {
    let mut entries: TaggedEntries = Vec::with_capacity(snapshot.tags.len());
    let mut discards: u64 = 0;
    let mut samples: Vec<String> = Vec::new();
    for (hex, origin_tags) in snapshot.tags {
        let hash = match hex.parse::<Hash>() {
            Ok(h) => h,
            Err(_) => {
                discards += 1;
                if samples.len() < 3 {
                    samples.push(truncate_for_log(&hex));
                }
                continue;
            }
        };
        let mut parsed: Vec<(Tag, Option<String>)> = Vec::new();
        for ot in origin_tags {
            match Tag::parse(&ot.tag) {
                Ok(t) => parsed.push((t, ot.origin)),
                Err(_) => {
                    discards += 1;
                    if samples.len() < 3 {
                        samples.push(truncate_for_log(&ot.tag));
                    }
                }
            }
        }
        if !parsed.is_empty() {
            entries.push((hash, parsed));
        }
    }
    if discards > 0 {
        tracing::warn!(
            target: "sync",
            discards,
            sample = %samples.join(", "),
            "discarded {} unparsable rows during pull",
            discards
        );
    }
    entries
}

fn mapping_delta_inputs(changes: Vec<DeltaMapping>) -> Vec<naiad_db::MappingDeltaInput> {
    let mut out: Vec<naiad_db::MappingDeltaInput> = Vec::new();
    let mut discards: u64 = 0;
    let mut samples: Vec<String> = Vec::new();
    for m in changes {
        let hash = match m.hash.parse::<Hash>() {
            Ok(h) => h,
            Err(_) => {
                discards += 1;
                if samples.len() < 3 {
                    samples.push(truncate_for_log(&m.hash));
                }
                continue;
            }
        };
        let tag = match Tag::parse(&m.tag) {
            Ok(t) => t,
            Err(_) => {
                discards += 1;
                if samples.len() < 3 {
                    samples.push(truncate_for_log(&m.tag));
                }
                continue;
            }
        };
        out.push(naiad_db::MappingDeltaInput {
            hash,
            tag,
            status: match m.status {
                MappingStatus::Current => naiad_db::MappingDeltaStatus::Current,
                MappingStatus::Deleted => naiad_db::MappingDeltaStatus::Deleted,
            },
            seq: m.seq,
            origin: m.origin,
        });
    }
    if discards > 0 {
        tracing::warn!(
            target: "sync",
            discards,
            sample = %samples.join(", "),
            "discarded {} unparsable rows during pull",
            discards
        );
    }
    out
}

/// Why a [`submit_to_repo`] call failed, so the HTTP layer can pick 4xx vs 5xx.
#[derive(Debug)]
pub enum SubmitError {
    /// The caller's request was bad: unknown repo, file not in the library, or
    /// an unparseable tag. Maps to 400.
    BadRequest(anyhow::Error),
    /// A server-side or upstream failure: local key IO, or the remote repo being
    /// unreachable or rejecting the submission. Maps to 500.
    Upstream(anyhow::Error),
    /// The remote repo does not support the requested capability (e.g. no
    /// reports capability). Maps to a clean 4xx, not a 500.
    Unsupported(anyhow::Error),
}

/// Resolve the signing account for one shared service: the key is derived from
/// the master seed (`naiad.master`) and the FROZEN `repo_anchor` for this service.
///
/// Anchor resolution (lazy, write-once via `freeze_repo_anchor`):
/// 0. If `repo_anchor` is already frozen in the DB, return immediately — no
///    network call, no caps fetch. The frozen value is permanent.
/// 1. Otherwise fetch caps (via the cache, one network call per service per
///    session); use `caps.repo_key` when the server advertises one.
/// 2. Fall back to `normalize_repo_url(url)` when the repo advertises no key.
///
/// Once frozen, the anchor never changes — same service always yields the
/// same pseudonym; different anchors yield different pseudonyms.
///
/// Lock discipline: the DB mutex is NOT held across the `fetch_caps` network
/// call. After freezing, we re-read the stored anchor so that two racing callers
/// always derive the same pseudonym — the SQL write-once guard means whichever
/// caller froze first wins, and the other's local variable is discarded.
fn contributor_account_for(
    db: &Mutex<Db>,
    caps_cache: &CapsCache,
    key_path: &Path,
    service_id: i64,
    url: &str,
) -> anyhow::Result<Account> {
    let ident = {
        let db = db.lock_recover();
        db.contributor_identity(service_id)?
    };

    let anchor = match ident.repo_anchor {
        Some(a) => a,
        None => {
            // First resolve (off-lock): v6 uses the repo_key directly as the
            // anchor (no rotation chain / genesis_key walk). Use the cached caps
            // (one fetch per service per session) to get repo_key; fall back to
            // the normalized URL when the repo advertises no repo_key.
            let resolved_anchor = match caps_cache
                .get_or_fetch(service_id, url)
                .ok()
                .and_then(|c| c.repo_key)
            {
                Some(key) => key,
                None => crate::account::normalize_repo_url(url),
            };
            // Write-once: SQL WHERE repo_anchor IS NULL ensures the first writer wins.
            {
                let db = db.lock_recover();
                db.freeze_repo_anchor(service_id, &resolved_anchor)?;
            }
            // Re-read to get the winner — a concurrent caller may have frozen a
            // different value first (shouldn't happen with the same URL, but the
            // database is the authority).
            let db = db.lock_recover();
            db.contributor_identity(service_id)?
                .repo_anchor
                .ok_or_else(|| anyhow!("anchor disappeared immediately after freeze"))?
        }
    };

    let master_path = crate::account::master_path_for(key_path);
    let master = crate::account::load_or_create_master(&master_path)
        .with_context(|| format!("loading master seed from {}", master_path.display()))?;
    Ok(crate::account::derive_contributor(&master, &anchor))
}

/// Unix seconds, the same clock `mappings.created_at` is written from. The
/// push ledger's `pushed_at` never has to correlate with a repo-side
/// timestamp; it only has to be consistent between the two client write paths
/// (`submit_to_repo` and `push_to_repo`), so both call this.
fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Sign one tag operation for an owned file and submit it to a subscribed repo.
///
/// The HTTP submit runs **off** the DB lock (same discipline as [`pull_repo`]):
/// a brief lock resolves the repo URL and the file's content hash, then the
/// account signs and POSTs without holding the lock. The submitted tag is not
/// stored locally — it returns to the library on the next pull.
///
/// # Errors
/// Returns [`SubmitError::BadRequest`] if the repo is unknown, the file is not
/// in the library, or the tag is unparseable. Returns [`SubmitError::Upstream`]
/// if the key cannot be loaded or the repo rejects the submission.
pub fn submit_to_repo(
    db: &Mutex<Db>,
    caps_cache: &CapsCache,
    key_path: &Path,
    name: &str,
    file: &str,
    tag: &str,
    op: Op,
) -> Result<(), SubmitError> {
    // Brief lock: resolve the repo URL, service id, the owned file's hash, the
    // tag, and the wire origin. Provenance-by-location (ADR 0026): the origin is
    // the SOURCE local service's `services.origin`. Promoting a tag into manual
    // "my tags" (origin NULL) publishes it as manual — deliberately, even if it
    // was autotagged elsewhere. Origin is asserted, not proven.
    let (svc_id, url, file_id, hash, tag_id, tag, origin) = (|| -> anyhow::Result<_> {
        let db = db.lock_recover();
        let svc = db
            .shared_service_by_name(name)?
            .ok_or_else(|| anyhow!("no such repo: {name}"))?;
        let file_id = resolve_file(&db, file)?;
        let hash = db
            .file_hash(file_id)?
            .ok_or_else(|| anyhow!("file {file} has no content hash"))?;
        let tag = Tag::parse(tag).with_context(|| format!("parsing tag {tag:?}"))?;
        let tag_id = db.intern_tag(&tag)?;
        let origin = db.origin_of_local_mapping(file_id, tag_id)?;
        Ok((svc.id, svc.url, file_id, hash, tag_id, tag, origin))
    })()
    .map_err(SubmitError::BadRequest)?;

    // Off-lock: resolve the contributor account (may touch the network on first
    // derive), sign, and submit with auth headers. Failures here are server/upstream.
    let account = contributor_account_for(db, caps_cache, key_path, svc_id, &url)
        .with_context(|| format!("resolving contributor account for {url}"))
        .map_err(SubmitError::Upstream)?;
    let submission = account.sign_with_origin(op, &hash, &tag, origin.as_deref());
    RepoClient::new(&url)
        .submit(&account, &submission)
        .with_context(|| format!("submitting to {url}"))
        .map_err(SubmitError::Upstream)?;
    // #292: record the push so a later bulk push skips this row and the tag
    // list can show it as already upstream. A ledger write failing must not
    // turn an accepted submission into a client error — the tag IS upstream.
    if matches!(op, Op::Add) {
        let db = db.lock_recover();
        if let Err(e) = db.record_push(svc_id, file_id, tag_id, "add", unix_now()) {
            tracing::warn!(target: "sync", repo = %name, error = %e,
                           "submitted, but could not record the push");
        }
    }
    tracing::info!(target: "sync", repo = %name, file = %file, tag = %tag, op = ?op, "submitted tag op to repo");
    Ok(())
}

// ── Push to repo (#292) ──────────────────────────────────────────────────

/// In-flight signed submissions. Not a setting: pull has no concurrency
/// setting either, and PRODUCT.md principle 5 is "one calm way to do a thing".
/// Latches to 1 for the rest of the job on the first HTTP 429.
const PUSH_CONCURRENCY: usize = 4;
/// Minimum rows between `obs.progress` ticks / `sync` log lines. The real
/// stride scales with the job (see [`push_progress_stride`]).
const PUSH_PROGRESS_STRIDE_MIN: u64 = 64;

/// Rows between progress ticks for a job of `total` rows (#295).
///
/// A fixed 64 was right for a selection push of a few thousand rows. A
/// whole-library push is ~2.8 M rows, where it would emit ~44 000 SSE frames
/// and log lines — noise that costs more than the progress is worth. Scaling to
/// a thousandth of the job keeps the tick count near 1000 whatever the size,
/// and the floor keeps small pushes exactly as responsive as before.
fn push_progress_stride(total: u64) -> u64 {
    PUSH_PROGRESS_STRIDE_MIN.max(total / 1000)
}
/// Successes buffered before one `record_pushes` transaction.
const PUSH_LEDGER_BATCH: usize = 128;
/// File ids per `push_rows_for_files` call (the `IN (…)` list is inlined).
/// `pub` because the preview handler shares this job's chunk size, so both
/// read the ledger the same way.
pub const PUSH_FILE_CHUNK: usize = 1000;
/// Per-row failures sampled into the summary and into the log.
const PUSH_ERROR_SAMPLE: usize = 20;
/// Consecutive non-429 failures that abandon the job.
const PUSH_CONSECUTIVE_FAILURE_LIMIT: u32 = 10;
/// Consecutive 429s on ONE row before giving up on it.
const PUSH_RATE_RETRY_LIMIT: u32 = 20;
const PUSH_RATE_BACKOFF_BASE: Duration = Duration::from_secs(2);
/// Cap for the FALLBACK exponential backoff only. The server's own
/// `Retry-After` is never clamped by this — see `PUSH_RATE_RETRY_AFTER_CEILING`.
const PUSH_RATE_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Sanity ceiling on the server's own `Retry-After` (spec §6.5 amendment,
/// 2026-09-03). A value at or below it is slept VERBATIM — capping an
/// explicit instruction would mean sending faster than the operator asked,
/// which INTENT.md:20 forbids. A value above it is not slept on at all: the
/// row fails immediately and, unlike an ordinary rate limit, counts toward
/// the consecutive-failure breaker, because a repo asking for more than five
/// minutes is effectively down.
const PUSH_RATE_RETRY_AFTER_CEILING: Duration = Duration::from_secs(300);

/// Progress sink for a push job. Mirrors `PullObserver`'s role: the ops layer
/// knows nothing about SSE, the handler knows nothing about the DB.
pub trait PushObserver: Sync {
    fn connecting(&self, files: u64, services: u64, rows_total: u64, skipped: u64);
    fn progress(&self, done: u64, total: u64, pushed: u64, failed: u64);
}

/// What a finished push did. Everything here is non-fatal to the client: no
/// local state changed except the ledger, which only ever gained rows for
/// submissions the repo accepted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PushOutcome {
    pub pushed: u64,
    pub failed: u64,
    pub skipped: u64,
    pub errors: Vec<PushRowError>,
    pub errors_truncated: u64,
    pub aborted: bool,
}

/// One resolved unit of push work. Built under a brief read lock in phase 3
/// and then owned entirely by the workers — nothing here needs the DB.
struct PushWork {
    file_id: i64,
    tag_id: i64,
    hash: Hash,
    tag: Tag,
    origin: Option<String>,
}

/// The rate-limit wait for `attempt` (1-based), capped.
fn push_rate_backoff(attempt: u32) -> Duration {
    PUSH_RATE_BACKOFF_BASE
        .saturating_mul(1u32 << attempt.min(5))
        .min(PUSH_RATE_BACKOFF_MAX)
}

/// Which files a push covers.
#[derive(Debug, Clone, Copy)]
pub enum PushScope<'a> {
    /// The files the user selected (the grid, detail and inspector routes).
    Files(&'a [Hash]),
    /// Every file in the library (#295). The file set is resolved daemon-side
    /// so the UI never has to send ~95 k hashes over HTTP.
    WholeLibrary,
}

/// Sign and submit every not-yet-pushed (file, tag) pair in `scope` that is
/// supplied by one of `services`, to the subscribed repo `repo`.
///
/// Lock discipline mirrors [`submit_to_repo`]: brief read locks build the work
/// list and brief write locks flush ledger batches; **no lock is held across
/// any HTTP call**.
///
/// Memory (#295): the work list is built and pushed one batch of
/// [`PUSH_WORK_BATCH_FILES`] files at a time, so its size is bounded by that
/// batch rather than by the library. A `PushWork` is ~120 bytes plus its tag
/// text; materialising a whole-library list at ~2.8 M rows would cost roughly
/// 450 MB, which is why the loop exists even though a selection push would
/// never need it.
///
/// # Errors
/// [`SubmitError::BadRequest`] — unknown repo, no hashes, no services, no file
/// in the library. **Zero pushable rows is not an error**: the desired state
/// already holds, so the job reports `connecting` with `rows_total: 0` and a
/// zero outcome.
/// [`SubmitError::Upstream`] — key IO, or the repo unreachable at handshake.
pub fn push_to_repo(
    db: &Mutex<Db>,
    caps_cache: &CapsCache,
    key_path: &Path,
    repo: &str,
    scope: PushScope<'_>,
    services: &[i64],
    obs: &dyn PushObserver,
) -> Result<PushOutcome, SubmitError> {
    let started = Instant::now();
    if let PushScope::Files(hashes) = scope
        && hashes.is_empty()
    {
        return Err(SubmitError::BadRequest(anyhow!("nothing selected to push")));
    }
    if services.is_empty() {
        return Err(SubmitError::BadRequest(anyhow!(
            "no tag sources selected to push from"
        )));
    }

    // ── 1. Resolve (brief lock, fail-fast) ───────────────────────────────
    let (svc_id, url, file_ids) = (|| -> anyhow::Result<_> {
        let db = db.lock_recover();
        let svc = db
            .shared_service_by_name(repo)?
            .ok_or_else(|| anyhow!("no such repo: {repo}"))?;
        let file_ids = match scope {
            PushScope::Files(hashes) => {
                let mut ids = Vec::with_capacity(hashes.len());
                for h in hashes {
                    // Hashes that resolve to nothing (deleted, never imported)
                    // are dropped: PushConnecting has no field for them, and
                    // the dialog already warned about them from the preview's
                    // skipped_files.
                    if let Some(id) = db.file_id_by_hash(h)? {
                        ids.push(id);
                    }
                }
                ids
            }
            PushScope::WholeLibrary => db.every_file_id()?,
        };
        Ok((svc.id, svc.url, file_ids))
    })()
    .map_err(SubmitError::BadRequest)?;
    if file_ids.is_empty() {
        return Err(SubmitError::BadRequest(anyhow!(match scope {
            PushScope::Files(_) => "none of the selected files are in the library any more",
            PushScope::WholeLibrary => "there are no files in the library to push",
        })));
    }

    // ── 2. Handshake (off-lock, fail-fast) ────────────────────────────────
    let account = contributor_account_for(db, caps_cache, key_path, svc_id, &url)
        .with_context(|| format!("resolving contributor account for {url}"))
        .map_err(SubmitError::Upstream)?;
    // `contributor_account_for` makes NO network call once the anchor is
    // frozen, so probe the repo explicitly: a dead repo must fail here, not
    // on row 1 of 4000.
    //
    // Deliberately NOT `caps_cache.get_or_fetch(..)` (spec §6.4 amendment,
    // 2026-09-03): the cache is fetch-once with no TTL, so a service whose
    // caps were cached earlier this session would pass the probe while down.
    // A direct fetch on a fresh client is one round-trip against a job about
    // to make thousands, and it leaves the cache untouched.
    RepoClient::new(&url)
        .fetch_caps()
        .with_context(|| format!("reaching repo {repo} at {url}"))
        .map_err(SubmitError::Upstream)?;

    // ── 3. Count, then push in bounded batches ────────────────────────────
    //
    // The work list is built one batch of files at a time and pushed before the
    // next is built, so peak memory is set by PUSH_WORK_BATCH_FILES and not by
    // the library size (#295). `connecting` still wants a row total up front,
    // so the rows are counted first — a cheap COUNT per file chunk, versus
    // holding ~450 MB of PushWork for a whole-library job.
    let want: HashSet<i64> = services.iter().copied().collect();
    let origins: HashMap<i64, Option<String>> = {
        let db = db.lock_recover();
        db.local_services()
            .map_err(|e| SubmitError::BadRequest(e.into()))?
            .into_iter()
            .map(|s: LocalService| (s.id, s.origin))
            .collect()
    };

    let (rows_total, skipped) =
        count_push_rows(db, svc_id, &file_ids, &want).map_err(SubmitError::BadRequest)?;

    // ── 4. connecting — from here on nothing is fatal ─────────────────────
    obs.connecting(
        file_ids.len() as u64,
        want.len() as u64,
        rows_total,
        skipped,
    );
    tracing::info!(
        target: "sync", repo = %repo, files = file_ids.len(),
        services = want.len(), rows = rows_total, skipped,
        "push started"
    );
    if rows_total == 0 {
        obs.progress(0, 0, 0, 0);
        tracing::info!(
            target: "sync", repo = %repo, pushed = 0u64, failed = 0u64, skipped,
            aborted = false, elapsed_ms = started.elapsed().as_millis() as u64,
            "push finished"
        );
        return Ok(PushOutcome {
            skipped,
            ..PushOutcome::default()
        });
    }

    // ── 5. Push, batch by batch ───────────────────────────────────────────
    // State that must survive across batches: the 429 latch (a repo that
    // rate-limited once will again — re-parallelising each batch would be the
    // worst of both), the breaker's consecutive-failure count, and the running
    // totals the progress ticks are computed from.
    let shared = PushShared {
        serialised: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        stride: push_progress_stride(rows_total),
    };
    let mut out = PushOutcome {
        skipped,
        ..PushOutcome::default()
    };
    let mut progress = PushProgressState {
        done: 0,
        total: rows_total,
        consecutive_failures: 0,
    };
    let client = RepoClient::new(&url);

    for batch in file_ids.chunks(PUSH_WORK_BATCH_FILES) {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        let work = match build_push_work(db, svc_id, batch, &want, &origins) {
            Ok(w) => w,
            Err(e) => {
                // A read failure mid-job is not fatal to what already shipped;
                // record it and stop, like the breaker does.
                tracing::warn!(target: "sync", repo = %repo, error = %format!("{e:#}"),
                               "push could not read the next batch");
                out.aborted = true;
                break;
            }
        };
        if work.is_empty() {
            continue;
        }
        push_rows(
            db,
            repo,
            svc_id,
            &client,
            &account,
            &work,
            obs,
            &shared,
            &mut out,
            &mut progress,
        );
    }

    // ── 6. Done ───────────────────────────────────────────────────────────
    // One final tick so the UI lands on the true total rather than the last
    // stride boundary (a strided job rarely ends on one).
    obs.progress(progress.done, progress.total, out.pushed, out.failed);
    tracing::info!(
        target: "sync", repo = %repo, pushed = out.pushed, failed = out.failed,
        skipped = out.skipped, aborted = out.aborted,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "push finished"
    );
    Ok(out)
}

/// Files per work-list batch (#295). The batch is built, pushed and dropped
/// before the next is built, so peak memory is this many files' worth of rows
/// rather than the whole library's. A multiple of [`PUSH_FILE_CHUNK`] so each
/// batch is a whole number of `push_rows_for_files` reads.
const PUSH_WORK_BATCH_FILES: usize = PUSH_FILE_CHUNK * 4;

/// Job-wide flags shared by every batch's worker pool.
struct PushShared {
    /// Latched on the first 429; never resets. A repo that rate-limited once
    /// will again, and flapping between 1 and 4 workers is the worst of both.
    serialised: AtomicBool,
    /// Set when the breaker trips; workers stop taking rows and the batch loop
    /// stops building more.
    stop: AtomicBool,
    /// Rows between progress ticks, computed once from the job's row total.
    stride: u64,
}

/// Progress carried across batches so ticks and the breaker see one job, not a
/// series of unrelated ones.
struct PushProgressState {
    done: u64,
    total: u64,
    consecutive_failures: u32,
}

/// Rows this job will push, and rows already in the ledger, without building
/// the work list. Counted per file chunk so the memory stays flat (#295).
fn count_push_rows(
    db: &Mutex<Db>,
    svc_id: i64,
    file_ids: &[i64],
    want: &HashSet<i64>,
) -> anyhow::Result<(u64, u64)> {
    let mut rows = 0u64;
    let mut skipped = 0u64;
    for chunk in file_ids.chunks(PUSH_FILE_CHUNK) {
        let db = db.lock_recover();
        for r in db.push_rows_for_files(svc_id, chunk)? {
            if !want.contains(&r.service_id) {
                continue;
            }
            if r.pushed {
                skipped += 1;
            } else {
                rows += 1;
            }
        }
    }
    Ok((rows, skipped))
}

/// Build the work list for one batch of files: the not-yet-pushed rows from the
/// wanted services, with their hashes and tag text resolved.
fn build_push_work(
    db: &Mutex<Db>,
    svc_id: i64,
    file_ids: &[i64],
    want: &HashSet<i64>,
    origins: &HashMap<i64, Option<String>>,
) -> anyhow::Result<Vec<PushWork>> {
    let mut work: Vec<PushWork> = Vec::new();
    for chunk in file_ids.chunks(PUSH_FILE_CHUNK) {
        let db = db.lock_recover();
        let rows = db.push_rows_for_files(svc_id, chunk)?;
        let keep: Vec<PushRow> = rows
            .into_iter()
            .filter(|r| want.contains(&r.service_id))
            .filter(|r| !r.pushed)
            .collect();
        // Resolve hashes and tag text for this chunk in two batched reads
        // rather than two queries per row.
        let tag_ids: Vec<i64> = keep.iter().map(|r| r.tag_id).collect();
        let tags = db.tags_by_ids(&tag_ids)?;
        let mut hash_of: HashMap<i64, Hash> = HashMap::new();
        for r in &keep {
            if let std::collections::hash_map::Entry::Vacant(e) = hash_of.entry(r.file_id)
                && let Some(h) = db.file_hash(r.file_id)?
            {
                e.insert(h);
            }
        }
        for r in keep {
            let (Some(hash), Some(tag)) = (
                hash_of.get(&r.file_id).copied(),
                tags.get(&r.tag_id).cloned(),
            ) else {
                // A file with no content hash or a tag id with no row is not
                // pushable; it is also not a user error.
                continue;
            };
            work.push(PushWork {
                file_id: r.file_id,
                tag_id: r.tag_id,
                hash,
                tag,
                // Origin is read once PER SERVICE, not once per row.
                origin: origins.get(&r.service_id).cloned().flatten(),
            });
        }
    }
    Ok(work)
}

/// What a worker reports to the driver. Two variants because a row can
/// produce log-worthy news (a rate-limit wait) *before* it produces a result.
enum PushWorkerMsg {
    /// The worker is about to sleep out a 429 on this row. Sent so the DRIVER
    /// can emit spec §10's `429 rate-limited; waiting before retry` with the
    /// real delay and attempt — workers never touch `tracing`.
    RateLimitWait { retry_after_ms: u64, attempt: u32 },
    /// Terminal for the row at `index`.
    Done {
        index: usize,
        result: Result<(), SubmitFailure>,
    },
}

/// N workers, one driver. Workers take rows off a shared cursor, submit, and
/// send `PushWorkerMsg` down an `mpsc`; the driver — and only the driver —
/// writes the ledger, counts, ticks `obs.progress`, and emits log lines. One
/// writer means no lock ordering to reason about and no `tracing` call inside
/// a worker's per-item loop.
#[allow(clippy::too_many_arguments)]
fn push_rows(
    db: &Mutex<Db>,
    repo: &str,
    svc_id: i64,
    client: &RepoClient,
    account: &Account,
    work: &[PushWork],
    obs: &dyn PushObserver,
    shared: &PushShared,
    out: &mut PushOutcome,
    progress: &mut PushProgressState,
) {
    let cursor = AtomicUsize::new(0);
    // The 429 latch and the breaker's stop flag live on `shared` so they hold
    // for the whole job, not just this batch (#295).
    let serialised = &shared.serialised;
    let stop = &shared.stop;
    let stride = shared.stride;
    let (tx, rx) = mpsc::channel::<PushWorkerMsg>();

    let mut pending: Vec<(i64, i64)> = Vec::with_capacity(PUSH_LEDGER_BATCH);
    let started = Instant::now();

    std::thread::scope(|scope| {
        for worker in 0..PUSH_CONCURRENCY {
            let tx = tx.clone();
            let cursor = &cursor;
            let client = &client;
            scope.spawn(move || {
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    // The 429 latch: every worker but the first parks after
                    // finishing the row it is on.
                    if worker > 0 && serialised.load(Ordering::Relaxed) {
                        return;
                    }
                    let i = cursor.fetch_add(1, Ordering::Relaxed);
                    let Some(row) = work.get(i) else { return };

                    // Signed ONCE per row: the input never changes across
                    // retries, and re-signing up to PUSH_RATE_RETRY_LIMIT
                    // times per row is pure waste.
                    let submission = account.sign_with_origin(
                        Op::Add,
                        &row.hash,
                        &row.tag,
                        row.origin.as_deref(),
                    );

                    let mut attempt: u32 = 0;
                    let result = loop {
                        match client.submit_typed(account, &submission) {
                            Ok(()) => break Ok(()),
                            Err(SubmitFailure::RateLimited {
                                retry_after,
                                reason,
                            }) => {
                                serialised.store(true, Ordering::Relaxed);
                                // A Retry-After past the ceiling means the
                                // repo is effectively down. Fail the row now,
                                // as a Rejected so it counts toward the
                                // breaker, rather than parking a worker.
                                if let Some(d) = retry_after
                                    && d > PUSH_RATE_RETRY_AFTER_CEILING
                                {
                                    break Err(SubmitFailure::Rejected {
                                        code: 429,
                                        reason: format!("repo asked us to wait {}s", d.as_secs()),
                                    });
                                }
                                attempt += 1;
                                if attempt >= PUSH_RATE_RETRY_LIMIT {
                                    break Err(SubmitFailure::RateLimited {
                                        retry_after,
                                        reason,
                                    });
                                }
                                // The server's value VERBATIM; only the
                                // fallback backoff is capped (§6.5).
                                let wait =
                                    retry_after.unwrap_or_else(|| push_rate_backoff(attempt));
                                let _ = tx.send(PushWorkerMsg::RateLimitWait {
                                    retry_after_ms: wait.as_millis() as u64,
                                    attempt,
                                });
                                std::thread::sleep(wait);
                            }
                            Err(other) => break Err(other),
                        }
                    };
                    if tx.send(PushWorkerMsg::Done { index: i, result }).is_err() {
                        return; // driver gone
                    }
                }
            });
        }
        // Drop the driver's own sender so `rx` ends when the last worker exits.
        drop(tx);

        for msg in rx {
            let (i, result) = match msg {
                PushWorkerMsg::RateLimitWait {
                    retry_after_ms,
                    attempt,
                } => {
                    // Spec §10, one line per wait, reusing the pull's exact
                    // message text so one grep finds both paths.
                    tracing::debug!(
                        target: "sync", repo = %repo, retry_after_ms, attempt,
                        "429 rate-limited; waiting before retry"
                    );
                    continue;
                }
                PushWorkerMsg::Done { index, result } => (index, result),
            };
            progress.done += 1;
            match result {
                Ok(()) => {
                    out.pushed += 1;
                    progress.consecutive_failures = 0;
                    pending.push((work[i].file_id, work[i].tag_id));
                    if pending.len() >= PUSH_LEDGER_BATCH {
                        flush_push_ledger(db, repo, svc_id, &mut pending);
                    }
                }
                Err(failure) => {
                    out.failed += 1;
                    // A rate limit is not a failure; only an exhausted retry
                    // budget is, and even then it must not trip the breaker
                    // (the repo is alive, just slow). A Retry-After past the
                    // ceiling arrives here as `Rejected`, so it DOES count.
                    if !matches!(failure, SubmitFailure::RateLimited { .. }) {
                        progress.consecutive_failures += 1;
                    }
                    // One counter, not two: `out.errors` is both the summary
                    // sample and the log budget.
                    if out.errors.len() < PUSH_ERROR_SAMPLE {
                        tracing::warn!(
                            target: "sync", repo = %repo, file = %work[i].hash.to_hex(),
                            tag = %work[i].tag, reason = %failure,
                            "repo refused a submission"
                        );
                        out.errors.push(PushRowError {
                            file: work[i].hash.to_hex(),
                            tag: work[i].tag.to_string(),
                            message: failure.to_string(),
                        });
                        if out.errors.len() == PUSH_ERROR_SAMPLE {
                            tracing::warn!(
                                target: "sync", repo = %repo,
                                "further refusals not logged"
                            );
                        }
                    } else {
                        out.errors_truncated += 1;
                    }
                    // `!out.aborted` guards the log AND the flag: without it
                    // the counter stays above the limit for every remaining
                    // drained failure and emits an unbounded run of identical
                    // lines, which docs/logging.md forbids.
                    if !out.aborted
                        && progress.consecutive_failures >= PUSH_CONSECUTIVE_FAILURE_LIMIT
                    {
                        out.aborted = true;
                        stop.store(true, Ordering::Relaxed);
                        tracing::warn!(
                            target: "sync", repo = %repo,
                            done = progress.done, total = progress.total,
                            failures = progress.consecutive_failures,
                            "push abandoned after consecutive failures"
                        );
                    }
                }
            }
            if progress.done % stride == 0 {
                obs.progress(progress.done, progress.total, out.pushed, out.failed);
                tracing::debug!(
                    target: "sync", repo = %repo,
                    done = progress.done, total = progress.total,
                    pushed = out.pushed, failed = out.failed,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "push progress"
                );
            }
        }
    });

    flush_push_ledger(db, repo, svc_id, &mut pending);
}

/// Write one batch of accepted rows and clear it. A ledger failure is logged
/// and swallowed: the submissions really were accepted, and the only cost of
/// a lost row is a redundant re-send that #180 makes a no-op.
///
/// The message is deliberately NOT `submit_to_repo`'s
/// `submitted, but could not record the push` (§10): one grep should tell a
/// one-row miss from a 128-row one, so this path carries `rows` and its own
/// text.
fn flush_push_ledger(db: &Mutex<Db>, repo: &str, svc_id: i64, pending: &mut Vec<(i64, i64)>) {
    if pending.is_empty() {
        return;
    }
    let at = unix_now();
    let rows = pending.len();
    let db = db.lock_recover();
    if let Err(e) = db.record_pushes(svc_id, pending, "add", at) {
        tracing::warn!(target: "sync", repo = %repo, rows, error = %e,
                       "could not record pushed rows");
    }
    pending.clear();
}

/// A local service's kind, derived from its `origin` and the live plugin
/// registry's generated-origin set (§5.2). Pure so it is unit-testable
/// without a registry.
///
/// - `None` origin ⇒ `"manual"` (the "my tags" case).
/// - An origin no plugin declares ⇒ `"scraped"`: that covers the Hydrus
///   bridge's `'hydrus'`, a hand-set origin, and a plugin the user removed.
///   ADR 0026 rule 3 — unknown is unattested, never a data defect.
#[must_use]
pub fn push_service_kind(origin: Option<&str>, generated: &HashSet<String>) -> &'static str {
    match origin {
        None => "manual",
        Some(o) if generated.contains(o) => "generated",
        Some(_) => "scraped",
    }
}

/// `app_settings` key for one repo's remembered tick set (§9). Keyed on the
/// service id, not the display name, so renaming a repo does not orphan the
/// choice.
#[must_use]
pub fn push_services_setting_key(repo_service_id: i64) -> String {
    format!("push.services.{repo_service_id}")
}

/// Convert pulled authored edges to `(from, to, author)` tag triples, skipping
/// any edge whose tags do not parse.
fn parse_edges(edges: Vec<AuthoredEdge>) -> Vec<(Tag, Tag, String)> {
    edges
        .into_iter()
        .filter_map(|e| {
            let from = Tag::parse(&e.from).ok()?;
            let to = Tag::parse(&e.to).ok()?;
            Some((from, to, e.author))
        })
        .collect()
}

/// Convert wire delta edges to db staging inputs, skipping any edge whose tags do
/// not parse (mirrors [`parse_edges`]'s tolerance). Note: the cursor still
/// advances past a skipped edge, so a permanently-malformed edge is never
/// reflected locally — acceptable because the repo validates tags on signed
/// submission, so a wire tag failing to parse implies corruption, not a normal case.
fn delta_inputs(edges: Vec<DeltaEdge>) -> Vec<DeltaEdgeInput> {
    edges
        .into_iter()
        .filter_map(|e| {
            let from = Tag::parse(&e.from).ok()?;
            let to = Tag::parse(&e.to).ok()?;
            let kind = match e.kind {
                RelKind::Sibling => EdgeKind::Sibling,
                RelKind::Parent => EdgeKind::Parent,
            };
            Some(DeltaEdgeInput {
                kind,
                from,
                to,
                author: e.author,
                deleted: matches!(e.status, EdgeStatus::Deleted),
                seq: e.seq,
            })
        })
        .collect()
}

/// Sign one relation operation and submit it to a subscribed repo.
///
/// Off-lock discipline mirrors [`submit_to_repo`]: a brief lock resolves the repo
/// URL and parses both tags (relations are library-independent — no file or
/// owned-hash check), then the account signs and POSTs without holding the lock.
/// The relation is not stored locally — it returns on the next relation pull.
///
/// # Errors
/// Returns [`SubmitError::BadRequest`] if the repo is unknown or a tag is
/// unparseable. Returns [`SubmitError::Upstream`] if the key cannot be loaded or
/// the repo rejects the submission.
#[allow(clippy::too_many_arguments)]
pub fn submit_relation(
    db: &Mutex<Db>,
    caps_cache: &CapsCache,
    key_path: &Path,
    name: &str,
    kind: RelKind,
    from: &str,
    to: &str,
    op: Op,
) -> Result<(), SubmitError> {
    // Brief lock: resolve the repo URL, service id, and parse both tags
    // (relations are library-independent — no file or owned-hash check).
    let (svc_id, url, from_tag, to_tag) = (|| -> anyhow::Result<_> {
        let db = db.lock_recover();
        let svc = db
            .shared_service_by_name(name)?
            .ok_or_else(|| anyhow!("no such repo: {name}"))?;
        let from_tag = Tag::parse(from).with_context(|| format!("parsing tag {from:?}"))?;
        let to_tag = Tag::parse(to).with_context(|| format!("parsing tag {to:?}"))?;
        Ok((svc.id, svc.url, from_tag, to_tag))
    })()
    .map_err(SubmitError::BadRequest)?;

    // Off-lock: resolve the contributor account (same pseudonym as tag
    // submissions — a derived-mode service must never mix the global key with
    // the per-repo pseudonym, or the repo can link them), sign, and submit.
    let account = contributor_account_for(db, caps_cache, key_path, svc_id, &url)
        .with_context(|| format!("resolving contributor account for {url}"))
        .map_err(SubmitError::Upstream)?;
    let submission = account.sign_relation(op, kind, &from_tag, &to_tag);
    RepoClient::new(&url)
        .submit_relation(&submission)
        .with_context(|| format!("submitting relation to {url}"))
        .map_err(SubmitError::Upstream)?;
    tracing::info!(target: "sync", repo = %name, kind = ?kind, from = %from, to = %to, op = ?op, "submitted relation to repo");
    Ok(())
}

/// Pull a subscribed repo's relation graph, negotiating incremental deltas when
/// the repo advertises `caps.relation_incremental`.
///
/// **Incremental path** (repo supports it): reads the stored cursor, fetches
/// only edges since that seq, converts wire edges to db inputs, and calls
/// [`Db::merge_relation_delta`]. Includes a reset guard: if the returned
/// `delta.cursor` is smaller than the stored cursor (the repo rebuilt its DB and
/// seq restarted), re-fetches from 0 with `full_reset = true`.
///
/// **Fallback path** (old repo or one not advertising deltas): full-graph
/// replace via [`Db::merge_pulled_relations`], unchanged behavior. Leaves
/// `relation_cursor` NULL.
///
/// Off-lock discipline mirrors [`pull_repo`]: the lock is taken briefly to
/// resolve the repo URL, to read the stored cursor, and to merge — HTTP fetches
/// run entirely off the lock.
///
/// # Errors
/// Returns an error if the repo is unknown, the fetch fails, or a database
/// operation fails. Edges with unparseable tags are skipped, not fatal.
pub fn pull_relations(
    db: &Mutex<Db>,
    caps_cache: &CapsCache,
    name: &str,
) -> Result<RelationMergeStats> {
    // Brief lock: resolve the subscribed repo.
    let svc = {
        let db = db.lock_recover();
        db.shared_service_by_name(name)?
            .ok_or_else(|| anyhow!("no such repo: {name}"))?
    };
    let started = Instant::now();
    let client = caps_cache.client(&svc.url);

    // Negotiate: does the repo serve incremental relation deltas? Use the
    // cached caps (one fetch per service per session).
    let caps = caps_cache
        .get_or_fetch(svc.id, &svc.url)
        .with_context(|| format!("fetching caps from {}", svc.url))?;

    if caps.relation_incremental {
        tracing::debug!(target: "sync", repo = %name, "relation pull is incremental (delta)");
        // Brief lock: read the stored cursor.
        let stored = {
            let db = db.lock_recover();
            db.relation_cursor(svc.id)?
        };
        let since = stored.unwrap_or(0).max(0) as u64;
        let mut delta = client
            .fetch_relations_since(since)
            .with_context(|| format!("pulling relation delta from {}", svc.url))?;
        let mut full_reset = since == 0;
        // Reset guard: a cursor that went backwards means the repo's seq restarted
        // (DB rebuilt) → clear staging and re-pull the full set.
        if let Some(c) = stored {
            if delta.cursor < c as u64 {
                tracing::warn!(target: "sync", repo = %name, stored = c, returned = delta.cursor, "repo seq restarted, re-syncing relations from 0");
                delta = client
                    .fetch_relations_since(0)
                    .with_context(|| format!("re-syncing relations from {}", svc.url))?;
                full_reset = true;
            }
        }
        let edges = delta_inputs(delta.edges);
        let stats = {
            let db = db.lock_recover();
            db.merge_relation_delta(svc.id, full_reset, delta.cursor, &edges)?
        };
        tracing::info!(target: "sync", repo = %name, mode = "incremental", siblings = stats.siblings, parents = stats.parents, elapsed_ms = started.elapsed().as_millis() as u64, "relation pull finished");
        Ok(stats)
    } else {
        // Fallback: old repo (or one not advertising deltas) → full-graph replace,
        // unchanged. Leaves relation_cursor NULL.
        let graph = client
            .fetch_relations()
            .with_context(|| format!("pulling relations from {}", svc.url))?;
        let siblings = parse_edges(graph.siblings);
        let parents = parse_edges(graph.parents);
        let db = db.lock_recover();
        let stats = db.merge_pulled_relations(svc.id, &siblings, &parents)?;
        tracing::info!(target: "sync", repo = %name, mode = "full", siblings = stats.siblings, parents = stats.parents, elapsed_ms = started.elapsed().as_millis() as u64, "relation pull finished");
        Ok(stats)
    }
}

/// Format a UTC timestamp as `naiad-YYYYMMDD-HHMMSS.db` for a default backup
/// filename. Uses UTC (not local time) because the daemon runs without a
/// timezone dependency; callers supplying an explicit `dest` bypass this.
fn backup_filename_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (hour, min, sec) = (
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    );
    let (y, m, d) = civil_from_days_utc(days);
    format!("naiad-{y:04}{m:02}{d:02}-{hour:02}{min:02}{sec:02}.db")
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's `civil_from_days`.
fn civil_from_days_utc(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Exclusive ownership of a backup destination, held for the length of one
/// [`do_backup`] attempt (#302).
///
/// The claim is the zero-byte file created by `create_new`, which is atomic:
/// of two concurrent attempts on one path exactly one wins, and the loser
/// never touches the winner's output. An `exists()` check cannot give that —
/// both callers can observe "absent", and the loser's cleanup then deletes the
/// winner's finished backup.
///
/// Dropping an uncommitted claim removes the file, so every failure path
/// cleans up exactly what this attempt created and nothing else. A
/// pre-existing destination is never claimed in the first place, so it is
/// never removed.
struct DestClaim {
    path: PathBuf,
    committed: bool,
}

impl DestClaim {
    /// Atomically claim `path`, or fail if anything is already there.
    ///
    /// # Errors
    /// [`BackupError::BadRequest`] if the destination already exists (the
    /// caller's problem, and the same 400 the pre-claim check returned);
    /// [`BackupError::Internal`] for any other I/O failure.
    fn acquire(path: PathBuf) -> std::result::Result<Self, BackupError> {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            // The handle is dropped immediately: the file itself is the claim,
            // and Windows will not let us rename over a path we hold open.
            Ok(_) => Ok(Self {
                path,
                committed: false,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(BackupError::BadRequest(anyhow::anyhow!(
                    "backup destination already exists: {}",
                    path.display()
                )))
            }
            Err(e) => Err(BackupError::Internal(
                anyhow::Error::from(e)
                    .context(format!("claiming backup destination {}", path.display())),
            )),
        }
    }

    /// The backup is published at this path; stop cleaning it up on drop.
    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for DestClaim {
    fn drop(&mut self) {
        if !self.committed {
            // Best-effort: this file is ours by construction (we created it
            // with create_new and nothing else may claim it while we hold it).
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// A unique sibling of `dest` to write the snapshot into before publishing it.
///
/// `VACUUM INTO` refuses to write to a path that exists, so the temporary
/// cannot be reserved the way the destination is; uniqueness comes from the
/// name instead. The process id is unique among live processes and the counter
/// is unique within this one, which together cannot collide with a concurrent
/// attempt. A sibling keeps the publish rename on one filesystem.
fn backup_temp_path(dest: &Path) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let stem = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "naiad-backup".to_string());
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(".{stem}.{}.{n}.part", std::process::id()))
}

/// Why a [`do_backup`] call failed, so the HTTP layer can pick 4xx vs 5xx.
#[derive(Debug)]
pub enum BackupError {
    /// The caller's request was bad: destination exists, its parent is missing,
    /// or the path is not valid UTF-8. Maps to 400.
    BadRequest(anyhow::Error),
    /// A server-side failure: SQLite error, I/O error creating the `backups/`
    /// directory, or stat-ing the output file. Maps to 500.
    Internal(anyhow::Error),
}

/// Outcome of a successful [`do_backup`] call.
#[derive(Debug)]
pub struct BackupResult {
    /// Absolute path of the backup file that was written.
    pub dest: PathBuf,
    /// Size of the backup file in bytes.
    pub bytes: u64,
    /// Wall-clock duration of the `VACUUM INTO` in milliseconds.
    pub duration_ms: u64,
}

/// Back up the database to `dest` (explicit) or a timestamped file under
/// `<db_dir>/backups/` (default). Opens a fresh read-only connection to
/// `src_db_path` for the `VACUUM INTO` so the writer mutex is never held
/// during the (potentially long-running) snapshot.
///
/// **Destination validation (explicit `dest`):**
/// - Its parent directory must already exist.
/// - It must not already exist.
///
/// **Default destination:** `<db_dir>/backups/naiad-YYYYMMDD-HHMMSS.db`
/// (UTC). The `backups/` directory is created on demand. Returns
/// [`BackupError::BadRequest`] if the computed path already exists (e.g. two
/// backups within the same UTC second).
///
/// **Concurrency (#302):** the destination is claimed with an atomic
/// `create_new`, the snapshot is written to a uniquely-named sibling, and the
/// claim is then replaced by that file. Of two attempts racing for one path
/// exactly one wins; the loser gets a 400 and never removes, replaces or
/// truncates the winner's output. A pre-existing destination is never claimed,
/// so it is never touched on any failure path.
///
/// # Errors
/// Returns [`BackupError::BadRequest`] for validation failures (map to 400)
/// and [`BackupError::Internal`] for SQLite or I/O failures (map to 500).
pub fn do_backup(
    src_db_path: &Path,
    db_dir: &Path,
    dest: Option<&str>,
) -> std::result::Result<BackupResult, BackupError> {
    let dest_path: PathBuf = match dest {
        Some(d) if !d.trim().is_empty() => {
            let p = PathBuf::from(d);
            let parent = p
                .parent()
                .filter(|pp| !pp.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            if !parent.is_dir() {
                return Err(BackupError::BadRequest(anyhow::anyhow!(
                    "backup destination parent directory does not exist: {}",
                    parent.display()
                )));
            }
            // Existence is re-checked atomically by the claim below; this
            // early check only turns the common case into a 400 before the
            // read-only connection is opened.
            if p.exists() {
                return Err(BackupError::BadRequest(anyhow::anyhow!(
                    "backup destination already exists: {}",
                    p.display()
                )));
            }
            p
        }
        _ => {
            let backups_dir = db_dir.join("backups");
            std::fs::create_dir_all(&backups_dir)
                .with_context(|| format!("creating backups directory {}", backups_dir.display()))
                .map_err(BackupError::Internal)?;
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let p = backups_dir.join(backup_filename_utc(secs));
            // Guard against two backups in the same UTC second: the computed
            // filename would collide with the earlier run's output file.
            if p.exists() {
                return Err(BackupError::BadRequest(anyhow::anyhow!(
                    "backup destination already exists: {}",
                    p.display()
                )));
            }
            p
        }
    };

    // Take exclusive ownership of the destination BEFORE doing any work. This
    // is the ordering that fixes #302: after this returns Ok, no other attempt
    // can claim this path, and every cleanup below removes only files this
    // attempt created.
    let mut claim = DestClaim::acquire(dest_path.clone())?;

    // Open a fresh read-only connection for VACUUM INTO. SQLite's WAL mode
    // lets a read-only connection take a consistent snapshot while the writer
    // continues, so the Db mutex never needs to be held here.
    let src_db = Db::open_readonly(src_db_path)
        .with_context(|| {
            format!(
                "opening source database for backup: {}",
                src_db_path.display()
            )
        })
        .map_err(BackupError::Internal)?;

    // VACUUM INTO refuses an existing path, and the claim occupies `dest_path`,
    // so the snapshot is written to a uniquely-named sibling and published over
    // the claim afterwards.
    let temp_path = backup_temp_path(&dest_path);

    let started = std::time::Instant::now();
    if let Err(e) = src_db.vacuum_into(&temp_path) {
        // Drop of `claim` removes our zero-byte reservation; the partial
        // snapshot is ours too.
        let _ = std::fs::remove_file(&temp_path);
        // Error::Invalid means the temp path already existed or was not UTF-8;
        // everything else is a server-side I/O or SQLite failure.
        return Err(match e {
            naiad_db::Error::Invalid(_) => BackupError::BadRequest(anyhow::Error::from(e)),
            _ => BackupError::Internal(anyhow::Error::from(e)),
        });
    }
    let duration_ms = started.elapsed().as_millis() as u64;

    // Publish. The rename overwrites our own reservation, never anyone else's
    // output — the claim is what guarantees nothing else owns this path.
    if let Err(e) = std::fs::rename(&temp_path, &dest_path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(BackupError::Internal(
            anyhow::Error::from(e).context(format!("publishing backup to {}", dest_path.display())),
        ));
    }
    claim.commit();

    let bytes = std::fs::metadata(&dest_path)
        .with_context(|| format!("stat-ing backup file {}", dest_path.display()))
        .map_err(BackupError::Internal)?
        .len();

    tracing::info!(
        target: "db",
        dest = %dest_path.display(),
        bytes,
        duration_ms,
        "backup completed"
    );

    Ok(BackupResult {
        dest: dest_path,
        bytes,
        duration_ms,
    })
}

/// Map the sha256 leg's per-leg apply progress onto the distinct-file scale
/// (#279). The two domain legs largely cover the same files, so summing them
/// (the pre-#279 `combined_total`) doubled the toast's "N/M files"
/// denominator; instead the total is the deduplicated union and the sha256
/// leg's ticks are scaled into the union slice the blake3 leg did not already
/// cover. Monotonic in `files_done`, capped at `union_total`, and lands
/// exactly on it at `files_done == sha256_total`.
fn sha256_apply_done(
    files_done: usize,
    sha256_total: usize,
    blake3_n: usize,
    union_total: usize,
) -> usize {
    if sha256_total == 0 {
        return union_total;
    }
    let new_files = union_total.saturating_sub(blake3_n);
    // u64 multiply: the product can reach ~10^12 at library scale, which would
    // overflow a 32-bit usize (all shipped targets are 64-bit; belt-and-braces).
    blake3_n + (files_done as u64 * new_files as u64 / sha256_total as u64) as usize
}

/// Which apply leg a progress tick belongs to (#284).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApplyLeg {
    Blake3,
    Sha256,
}

/// Bar-only apply-work fraction (#284), independent of the label's
/// distinct-file union (`sha256_apply_done`, above). `work_total` is the
/// *summed* per-leg size — `blake3_n + sha256_n` — constant across both legs,
/// so the bar has 2x the work to walk on a dual-domain pull even when every
/// file overlaps. The blake3 leg's `work_done` counts only its own progress;
/// the sha256 leg's `work_done` starts from the fixed blake3 leg total so the
/// bar never rewinds at the leg boundary. Pure: no I/O, no observer access —
/// just arithmetic the closures call and forward.
fn apply_work(leg: ApplyLeg, files_done: u64, blake3_n: usize, sha256_n: usize) -> (u64, u64) {
    let work_total = blake3_n as u64 + sha256_n as u64;
    let work_done = match leg {
        ApplyLeg::Blake3 => files_done.min(blake3_n as u64),
        ApplyLeg::Sha256 => blake3_n as u64 + files_done.min(sha256_n as u64),
    };
    (work_done, work_total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use naiad_core::{FileRecord, hash_bytes};
    use naiad_netproto::{Op, RepoClient};

    #[test]
    fn push_service_kind_covers_all_three_arms() {
        let generated: HashSet<String> = ["wd14-tagger".to_string()].into_iter().collect();
        // A NULL origin is manual — the "my tags" case.
        assert_eq!(push_service_kind(None, &generated), "manual");
        // A declared generated origin.
        assert_eq!(
            push_service_kind(Some("wd14-tagger"), &generated),
            "generated"
        );
        // An origin no plugin declares is scraped, not unknown: ADR 0026 rule 3
        // covers the Hydrus bridge's 'hydrus', a hand-set origin, and a plugin
        // the user has since removed.
        assert_eq!(push_service_kind(Some("danbooru"), &generated), "scraped");
        assert_eq!(push_service_kind(Some("hydrus"), &generated), "scraped");
        // Empty set: everything with an origin is scraped.
        assert_eq!(
            push_service_kind(Some("wd14-tagger"), &HashSet::new()),
            "scraped"
        );
    }

    /// §5.2: two plugins claiming one origin with different flags — generated
    /// wins, because generated is the unticked default and an ambiguous origin
    /// must err toward not leaving the machine. `generated_origins` is a union,
    /// so this is a property of the set, asserted here at the seam that uses it.
    #[test]
    fn push_service_kind_lets_generated_win_an_ambiguous_origin() {
        let generated: HashSet<String> = ["shared-origin".to_string()].into_iter().collect();
        assert_eq!(
            push_service_kind(Some("shared-origin"), &generated),
            "generated"
        );
    }

    /// #279: full overlap — the sha256 leg re-covers the same files the blake3
    /// leg already counted, so its progress pins at the union total.
    #[test]
    fn sha256_apply_done_full_overlap_pins_at_union() {
        assert_eq!(sha256_apply_done(0, 100, 100, 100), 100);
        assert_eq!(sha256_apply_done(50, 100, 100, 100), 100);
        assert_eq!(sha256_apply_done(100, 100, 100, 100), 100);
    }

    /// #279: disjoint legs — every sha256 file is new, so progress is linear
    /// from the blake3 offset up to the union.
    #[test]
    fn sha256_apply_done_no_overlap_counts_linearly() {
        assert_eq!(sha256_apply_done(0, 60, 40, 100), 40);
        assert_eq!(sha256_apply_done(30, 60, 40, 100), 70);
        assert_eq!(sha256_apply_done(60, 60, 40, 100), 100);
    }

    /// #279: partial overlap — monotonic, capped at the union, and the final
    /// tick lands exactly on it.
    #[test]
    fn sha256_apply_done_partial_overlap_monotonic_and_exact() {
        let mut prev = 0;
        for fd in 0..=100 {
            let d = sha256_apply_done(fd, 100, 100, 150);
            assert!(d >= prev, "not monotonic at files_done={fd}: {prev} → {d}");
            assert!(d <= 150, "exceeds union at files_done={fd}: {d}");
            prev = d;
        }
        assert_eq!(sha256_apply_done(100, 100, 100, 150), 150);
    }

    /// #279: empty sha256 leg — guard against division by zero; the union is
    /// already fully covered by the blake3 leg.
    #[test]
    fn sha256_apply_done_empty_leg_returns_union() {
        assert_eq!(sha256_apply_done(0, 0, 40, 40), 40);
    }

    /// #284 regression: the whole point of this change. Full overlap,
    /// `blake3_n = sha256_n = union = N` — the exact shape that pinned
    /// `sha256_apply_done` at `N` for the entire sha256 leg (see
    /// `sha256_apply_done_full_overlap_pins_at_union` above). Over that same
    /// leg's ticks, `apply_work`'s fraction must strictly increase from 0.5
    /// and reach 1.0 only on the final tick, while the label (`done`, via
    /// `sha256_apply_done`) stays pinned at `N` throughout. This is the label
    /// vs. bar divergence the fix introduces: label honest, bar ramping.
    #[test]
    fn apply_work_284_full_overlap_bar_ramps_while_label_pins() {
        let n: usize = 100;
        let blake3_n = n;
        let sha256_n = n;
        let union_total = n;

        // Sanity: label pins at N for every sha256 tick (unchanged by #284).
        for files_done in 0..=n {
            assert_eq!(
                sha256_apply_done(files_done, sha256_n, blake3_n, union_total),
                n,
                "label must stay pinned at the union for files_done={files_done}"
            );
        }

        // Bar: strictly increasing fraction across the sha256 leg's ticks,
        // starting at 0.5 (blake3 leg fully done) and reaching 1.0 only on
        // the last tick.
        let mut prev_frac = -1.0f64;
        for files_done in 0..=n {
            let (work_done, work_total) =
                apply_work(ApplyLeg::Sha256, files_done as u64, blake3_n, sha256_n);
            assert_eq!(work_total, (blake3_n + sha256_n) as u64);
            let frac = work_done as f64 / work_total as f64;
            if files_done == 0 {
                assert_eq!(frac, 0.5, "sha256 leg must start at 50% (blake3 done)");
            }
            assert!(
                frac > prev_frac,
                "bar fraction not strictly increasing at files_done={files_done}: {prev_frac} → {frac}"
            );
            if files_done == n {
                assert_eq!(frac, 1.0, "bar must reach 100% only on the final tick");
            } else {
                assert!(
                    frac < 1.0,
                    "bar must not reach 100% before the final tick (files_done={files_done})"
                );
            }
            prev_frac = frac;
        }
    }

    /// #284: monotonicity across the leg boundary — the blake3 leg's last
    /// `work_done` must be ≤ the sha256 leg's first `work_done`, so the bar
    /// never rewinds when the apply phase switches legs.
    #[test]
    fn apply_work_monotonic_across_leg_boundary() {
        let blake3_n = 40;
        let sha256_n = 60;
        let (blake3_last, _) = apply_work(ApplyLeg::Blake3, blake3_n as u64, blake3_n, sha256_n);
        let (sha256_first, _) = apply_work(ApplyLeg::Sha256, 0, blake3_n, sha256_n);
        assert!(
            blake3_last <= sha256_first,
            "leg boundary rewound: blake3 last {blake3_last} > sha256 first {sha256_first}"
        );
    }

    /// #284: `work_done <= work_total` for every input, including
    /// `files_done` overshooting the leg's own size (`apply_work` clamps via
    /// `.min`, mirroring `sha256_apply_done`'s saturating math).
    #[test]
    fn apply_work_done_never_exceeds_total() {
        for blake3_n in [0usize, 1, 40, 100] {
            for sha256_n in [0usize, 1, 60, 100] {
                let work_total = (blake3_n + sha256_n) as u64;
                for files_done in [0u64, 1, 50, 100, 1000] {
                    let (wd_b, wt_b) = apply_work(ApplyLeg::Blake3, files_done, blake3_n, sha256_n);
                    assert_eq!(wt_b, work_total);
                    assert!(
                        wd_b <= wt_b,
                        "blake3 leg overshot: {wd_b} > {wt_b} (blake3_n={blake3_n}, sha256_n={sha256_n}, files_done={files_done})"
                    );
                    let (wd_s, wt_s) = apply_work(ApplyLeg::Sha256, files_done, blake3_n, sha256_n);
                    assert_eq!(wt_s, work_total);
                    assert!(
                        wd_s <= wt_s,
                        "sha256 leg overshot: {wd_s} > {wt_s} (blake3_n={blake3_n}, sha256_n={sha256_n}, files_done={files_done})"
                    );
                }
            }
        }
    }

    /// #284: empty-leg cases. An empty blake3 leg means the sha256 leg starts
    /// its work_done at 0 (no offset to carry); an empty sha256 leg means the
    /// blake3 leg's work_total equals its own size, so it alone reaches 1.0.
    #[test]
    fn apply_work_empty_leg_cases() {
        // blake3_n == 0: sha256 leg has no offset to carry.
        let (wd, wt) = apply_work(ApplyLeg::Sha256, 0, 0, 100);
        assert_eq!((wd, wt), (0, 100));
        let (wd, wt) = apply_work(ApplyLeg::Sha256, 100, 0, 100);
        assert_eq!((wd, wt), (100, 100));

        // sha256_n == 0: blake3 leg alone owns the whole work_total.
        let (wd, wt) = apply_work(ApplyLeg::Blake3, 0, 100, 0);
        assert_eq!((wd, wt), (0, 100));
        let (wd, wt) = apply_work(ApplyLeg::Blake3, 100, 100, 0);
        assert_eq!((wd, wt), (100, 100));
    }

    /// #284: `work_total == 0` must never be produced while a closure is
    /// running — a closure only runs when its own leg is non-empty (guarded
    /// by `if !blake3_covered.is_empty()` / `if !sha256_covered.is_empty()`
    /// in `pull_repo_for_hashes`), so at least one of `blake3_n`/`sha256_n`
    /// is >= 1 whenever `apply_work` is actually called from a live leg.
    #[test]
    fn apply_work_total_nonzero_when_leg_active() {
        // Blake3 leg active (non-empty) — work_total >= 1 regardless of the
        // other leg's size.
        for sha256_n in [0usize, 5] {
            let (_, wt) = apply_work(ApplyLeg::Blake3, 0, 1, sha256_n);
            assert!(wt >= 1);
        }
        // Sha256 leg active (non-empty) — work_total >= 1 regardless of the
        // other leg's size.
        for blake3_n in [0usize, 5] {
            let (_, wt) = apply_work(ApplyLeg::Sha256, 0, blake3_n, 1);
            assert!(wt >= 1);
        }
    }

    // ── #295: whole-library push ──

    /// The progress stride scales with the job so a whole-library push does not
    /// emit tens of thousands of SSE frames, and small pushes keep the old
    /// 64-row responsiveness.
    #[test]
    fn progress_stride_scales_with_the_job() {
        // Small jobs: unchanged.
        assert_eq!(push_progress_stride(0), 64);
        assert_eq!(push_progress_stride(1), 64);
        assert_eq!(push_progress_stride(64_000), 64);
        // Past the floor it tracks a thousandth of the job.
        assert_eq!(push_progress_stride(100_000), 100);
        assert_eq!(push_progress_stride(2_800_000), 2_800);
        // Whatever the size, the tick count stays near a thousand.
        for total in [70_000u64, 500_000, 2_800_000, 10_000_000] {
            let ticks = total / push_progress_stride(total);
            assert!(
                (900..=1100).contains(&ticks),
                "total {total} gives {ticks} ticks"
            );
        }
    }

    /// The reason the batch loop exists (#295). A whole-library work list is
    /// ~2.8 M rows; this pins the per-row cost so a field added to `PushWork`
    /// cannot quietly turn a bounded job back into a 450 MB one.
    #[test]
    fn push_work_row_footprint_is_bounded() {
        let per_row = std::mem::size_of::<PushWork>();
        assert!(
            per_row <= 128,
            "PushWork grew to {per_row} bytes; at 2.8M rows that is \
             {} MB of work list per batch-free push",
            per_row * 2_800_000 / 1_048_576
        );
        // A batch is bounded by files, not by the library.
        let batch_rows_bound = PUSH_WORK_BATCH_FILES * 64; // ~64 tags/file is generous
        let batch_bytes = per_row * batch_rows_bound;
        assert!(
            batch_bytes < 64 * 1_048_576,
            "one batch could reach {} MB",
            batch_bytes / 1_048_576
        );
    }

    /// A batch is a whole number of `push_rows_for_files` reads, so no chunk is
    /// split across two database round-trips.
    #[test]
    fn work_batch_is_a_multiple_of_the_file_chunk() {
        assert_eq!(PUSH_WORK_BATCH_FILES % PUSH_FILE_CHUNK, 0);
    }

    /// `every_file_id` is the whole-library file set: every file, ascending,
    /// and empty on an empty library (which the push reports as a bad request
    /// rather than a zero-row success).
    #[test]
    fn every_file_id_lists_the_library() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.every_file_id().unwrap().is_empty(), "empty library");

        for (i, bytes) in [b"one".as_slice(), b"two", b"three"].iter().enumerate() {
            db.insert_file(
                &naiad_core::FileRecord::new(
                    naiad_core::hash_bytes(bytes),
                    std::path::PathBuf::from(format!("/lib/{i}.png")),
                    1,
                    Some(1),
                ),
                10,
            )
            .unwrap();
        }
        let ids = db.every_file_id().unwrap();
        assert_eq!(ids.len(), 3);
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted, "ids come back ascending");
    }

    /// An empty selection is still a bad request, but an empty *library* is
    /// reported in its own words rather than "none of the selected files".
    #[test]
    fn whole_library_push_on_an_empty_library_says_so() {
        let db = Mutex::new(Db::open_in_memory().unwrap());
        {
            let g = db.lock_recover();
            g.add_shared_service("ptr", "http://ptr.invalid", None)
                .unwrap();
        }
        let caps = CapsCache::default();
        let tmp = tempfile::tempdir().unwrap();
        let key = tmp.path().join("key");

        struct Silent;
        impl PushObserver for Silent {
            fn connecting(&self, _: u64, _: u64, _: u64, _: u64) {}
            fn progress(&self, _: u64, _: u64, _: u64, _: u64) {}
        }

        let err = push_to_repo(
            &db,
            &caps,
            &key,
            "ptr",
            PushScope::WholeLibrary,
            &[1],
            &Silent,
        )
        .expect_err("an empty library has nothing to push");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("no files in the library"),
            "expected the whole-library wording, got: {msg}"
        );
    }

    #[test]
    fn backup_filename_utc_epoch() {
        // 2023-11-14 22:13:20 UTC = 1_700_000_000 secs
        assert_eq!(
            backup_filename_utc(1_700_000_000),
            "naiad-20231114-221320.db"
        );
        // Epoch itself
        assert_eq!(backup_filename_utc(0), "naiad-19700101-000000.db");
    }

    // ── #302: concurrent backups must not touch each other's output ──

    /// A source database on disk, ready to be backed up.
    fn backup_source() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("naiad.db");
        let db = Db::open(&src).unwrap();
        db.add_root(Path::new("/x")).unwrap();
        drop(db);
        (tmp, src)
    }

    /// Does `path` open as a SQLite database that passes `integrity_check`?
    fn integrity_ok(path: &Path) -> bool {
        let Ok(conn) = rusqlite::Connection::open(path) else {
            return false;
        };
        conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .map(|s| s == "ok")
            .unwrap_or(false)
    }

    /// The claim is atomic: the second attempt on one path loses, and loses
    /// with a 400 rather than by taking the file away from the first.
    #[test]
    fn dest_claim_is_exclusive() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out.db");

        let first = DestClaim::acquire(dest.clone()).expect("first claim wins");
        let second = DestClaim::acquire(dest.clone());
        assert!(
            matches!(second, Err(BackupError::BadRequest(_))),
            "a second claim on a held path must be refused, not granted"
        );

        // The refused attempt must not have removed the winner's claim...
        drop(second);
        assert!(
            dest.exists(),
            "the loser must leave the winner's file alone"
        );
        // ...and the winner still owns it.
        drop(first);
        assert!(!dest.exists(), "an uncommitted claim cleans itself up");
    }

    /// A committed claim survives the guard's drop — that is what "published"
    /// means.
    #[test]
    fn committed_claim_is_not_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("out.db");
        {
            let mut claim = DestClaim::acquire(dest.clone()).unwrap();
            std::fs::write(&dest, b"published bytes").unwrap();
            claim.commit();
        }
        assert_eq!(std::fs::read(&dest).unwrap(), b"published bytes");
    }

    /// Temp paths are siblings of the destination (same filesystem, so the
    /// publish rename is atomic) and never collide within a process.
    #[test]
    fn backup_temp_paths_are_unique_siblings() {
        let dest = Path::new("/backups/out.db");
        let a = backup_temp_path(dest);
        let b = backup_temp_path(dest);
        assert_ne!(a, b, "two attempts must not share a temp path");
        assert_eq!(a.parent(), dest.parent(), "temp must sit beside the dest");
        assert_ne!(a, dest);
    }

    /// The failing interleaving from #302, made deterministic: the destination
    /// is already occupied by another attempt's finished output when this one
    /// runs. It must fail without removing, replacing or truncating that file.
    #[test]
    fn backup_never_disturbs_an_existing_destination() {
        let (_tmp, src) = backup_source();
        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("taken.db");
        std::fs::write(&dest, b"another attempt's finished backup").unwrap();

        let err = do_backup(&src, out.path(), Some(dest.to_str().unwrap()))
            .expect_err("a taken destination must be refused");
        assert!(matches!(err, BackupError::BadRequest(_)));
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"another attempt's finished backup",
            "the existing file must be byte-identical afterwards"
        );
    }

    /// A failed snapshot leaves nothing behind: not the claim, not a partial
    /// temp file. Forced deterministically with an unreadable source path.
    #[test]
    fn failed_backup_leaves_no_claim_or_temp_behind() {
        let out = tempfile::tempdir().unwrap();
        let dest = out.path().join("out.db");
        let missing_src = out.path().join("does-not-exist.db");

        let err = do_backup(&missing_src, out.path(), Some(dest.to_str().unwrap()))
            .expect_err("an unopenable source must fail");
        assert!(matches!(err, BackupError::Internal(_)));

        assert!(!dest.exists(), "the claim must be cleaned up on failure");
        let leftovers: Vec<_> = std::fs::read_dir(out.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".part"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    /// Two attempts racing for one explicit destination: exactly one succeeds,
    /// and the survivor is a complete database. Synchronised with a `Barrier`
    /// so both threads enter `do_backup` together — no timing sleeps.
    #[test]
    fn concurrent_backups_to_one_destination_leave_one_intact_output() {
        let (_tmp, src) = backup_source();
        let out = tempfile::tempdir().unwrap();

        // Repeat so the threads interleave at different points; the assertion
        // holds for every interleaving, which is the property under test.
        for round in 0..8 {
            let dest = out.path().join(format!("round{round}.db"));
            let barrier = std::sync::Barrier::new(2);
            let (a, b) = std::thread::scope(|scope| {
                let ta = scope.spawn(|| {
                    barrier.wait();
                    do_backup(&src, out.path(), Some(dest.to_str().unwrap()))
                });
                let tb = scope.spawn(|| {
                    barrier.wait();
                    do_backup(&src, out.path(), Some(dest.to_str().unwrap()))
                });
                (ta.join().unwrap(), tb.join().unwrap())
            });

            assert_eq!(
                a.is_ok() as u8 + b.is_ok() as u8,
                1,
                "exactly one attempt may own the destination (round {round})"
            );
            assert!(dest.exists(), "the winner's backup must survive");
            assert!(
                integrity_ok(&dest),
                "the surviving backup must be a complete database"
            );
        }
    }

    /// Same-second default filenames collide by design (one-second
    /// resolution). The collision must resolve to one intact backup, not a
    /// deleted one.
    #[test]
    fn concurrent_default_name_backups_leave_one_intact_output() {
        let (tmp, src) = backup_source();
        let barrier = std::sync::Barrier::new(2);
        let (a, b) = std::thread::scope(|scope| {
            let ta = scope.spawn(|| {
                barrier.wait();
                do_backup(&src, tmp.path(), None)
            });
            let tb = scope.spawn(|| {
                barrier.wait();
                do_backup(&src, tmp.path(), None)
            });
            (ta.join().unwrap(), tb.join().unwrap())
        });

        // Different UTC seconds give two distinct names and both succeed; the
        // same second gives one winner. Either way every reported backup must
        // still be on disk and complete.
        for r in [&a, &b].into_iter().flatten() {
            assert!(
                r.dest.exists(),
                "a reported backup must exist: {:?}",
                r.dest
            );
            assert!(integrity_ok(&r.dest), "reported backup must be complete");
            assert!(r.bytes > 0);
        }
        assert!(a.is_ok() || b.is_ok(), "at least one attempt must succeed");
    }

    #[test]
    fn do_backup_default_creates_backups_dir_and_file() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("naiad.db");
        let db = Db::open(&db_path).unwrap();
        // Add a root so the DB has rows to verify in the backup.
        db.add_root(tmp.path()).unwrap();
        drop(db); // release the writer before opening read-only inside do_backup

        let result = do_backup(&db_path, tmp.path(), None).unwrap();

        // backups/ subdir must have been created.
        assert!(
            tmp.path().join("backups").is_dir(),
            "backups/ directory must be created"
        );
        // The dest file must exist inside backups/.
        assert!(
            result.dest.exists(),
            "backup file must exist at {}",
            result.dest.display()
        );
        assert!(
            result.dest.starts_with(tmp.path().join("backups")),
            "default dest must be inside backups/"
        );
        assert!(result.bytes > 0, "backup file must not be empty");
        // Filename must match the naiad-YYYYMMDD-HHMMSS.db pattern.
        let name = result.dest.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with("naiad-") && name.ends_with(".db"),
            "filename must match naiad-YYYYMMDD-HHMMSS.db, got {name}"
        );
    }

    #[test]
    fn do_backup_existing_file_returns_bad_request() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("naiad.db");
        let db = Db::open(&db_path).unwrap();
        drop(db);
        let dest = tmp.path().join("existing.db");
        std::fs::write(&dest, b"nonempty").unwrap();

        let err = do_backup(&db_path, tmp.path(), Some(dest.to_str().unwrap())).unwrap_err();
        assert!(
            matches!(err, BackupError::BadRequest(_)),
            "existing dest must produce BackupError::BadRequest"
        );
    }

    #[test]
    fn do_backup_missing_parent_returns_bad_request() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("naiad.db");
        let db = Db::open(&db_path).unwrap();
        drop(db);
        let dest = tmp.path().join("nonexistent_dir").join("backup.db");

        let err = do_backup(&db_path, tmp.path(), Some(dest.to_str().unwrap())).unwrap_err();
        assert!(
            matches!(err, BackupError::BadRequest(_)),
            "missing parent must produce BackupError::BadRequest"
        );
    }

    /// A pre-existing file at the default (timestamped) destination must be
    /// preserved and the call must return `BackupError::BadRequest`, not
    /// `BackupError::Internal`. This guards against the regression where the
    /// error cleanup path unconditionally removed the file.
    #[test]
    fn do_backup_default_dest_collision_preserves_existing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("naiad.db");
        let db = Db::open(&db_path).unwrap();
        drop(db);

        // Manually plant a "previous backup" at the path do_backup would choose
        // for the current second, so the timestamped name collides.
        let backups_dir = tmp.path().join("backups");
        std::fs::create_dir_all(&backups_dir).unwrap();
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let existing = backups_dir.join(backup_filename_utc(secs));
        let sentinel = b"previous good backup";
        std::fs::write(&existing, sentinel).unwrap();

        // do_backup must fail with BadRequest (not Internal/500) …
        let err = do_backup(&db_path, tmp.path(), None).unwrap_err();
        assert!(
            matches!(err, BackupError::BadRequest(_)),
            "timestamped-name collision must produce BackupError::BadRequest, got {err:?}"
        );

        // … and must leave the pre-existing file untouched.
        assert!(
            existing.exists(),
            "pre-existing backup file must not be deleted on collision"
        );
        let contents = std::fs::read(&existing).unwrap();
        assert_eq!(
            contents, sentinel,
            "pre-existing backup file contents must be unchanged"
        );
    }

    /// Backup via a fresh read-only connection (the new non-mutex path) must
    /// produce a valid, non-empty SQLite file even while the writer connection
    /// is open alongside it (WAL-mode concurrency).
    #[test]
    fn do_backup_fresh_connection_concurrent_with_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("naiad.db");
        let db = Db::open(&db_path).unwrap();
        db.add_root(tmp.path()).unwrap();
        // Keep `db` (the writer) open while do_backup opens its own connection.
        // This verifies WAL-mode allows concurrent read + VACUUM INTO.
        let result = do_backup(&db_path, tmp.path(), None).unwrap();
        drop(db);

        assert!(result.dest.exists(), "backup file must exist");
        assert!(result.bytes > 0, "backup file must not be empty");
        // The output must be a valid SQLite database (first 16 bytes = magic).
        let header = std::fs::read(&result.dest).unwrap();
        assert_eq!(
            &header[..16],
            b"SQLite format 3\0",
            "backup file must have the SQLite magic header"
        );
    }

    #[test]
    fn background_scan_threads_stays_within_bounds() {
        let n = background_scan_threads();
        assert!((2..=4).contains(&n), "got {n}");
    }

    #[test]
    fn background_profile_imports_all_files_and_emits_zero_totals() {
        // Background profile must: import every file in the directory, report
        // no errors, and always pass total=0 (unknown — no pre-count traversal)
        // in every progress callback.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // Distinct-content files so dedup doesn't collapse them.
        for i in 0u8..5 {
            std::fs::write(root.join(format!("f{i}.png")), vec![i; 16]).unwrap();
        }

        let db = Mutex::new(Db::open_in_memory().unwrap());
        let mut progress_totals: Vec<u64> = Vec::new();
        let summary = scan_streaming(
            &db,
            root,
            ScanProfile::Background,
            |e| panic!("unexpected scan error: {e}"),
            |_imported, _errors, total| progress_totals.push(total),
        )
        .unwrap();

        assert_eq!(summary.imported, 5);
        assert_eq!(summary.errors, 0);
        assert_eq!(summary.marked_missing, 0);
        assert!(
            progress_totals.iter().all(|&t| t == 0),
            "Background passes total=0 in every progress callback; got {progress_totals:?}"
        );
        assert_eq!(db.lock().unwrap().file_count().unwrap(), 5);
    }

    #[test]
    fn background_profile_marks_missing_after_deletion() {
        // Background profile must flip a deleted file's location to missing on
        // the next scan, and leave the content row intact.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("keep.png"), b"keep").unwrap();
        std::fs::write(root.join("gone.png"), b"gone").unwrap();

        let db = Mutex::new(Db::open_in_memory().unwrap());
        let first = scan_streaming(
            &db,
            root,
            ScanProfile::Background,
            |e| panic!("first scan error: {e}"),
            |_, _, _| (),
        )
        .unwrap();
        assert_eq!(first.imported, 2);
        assert_eq!(first.marked_missing, 0);

        // Delete one file; the next Background scan must reconcile it missing.
        std::fs::remove_file(root.join("gone.png")).unwrap();
        let second = scan_streaming(
            &db,
            root,
            ScanProfile::Background,
            |e| panic!("second scan error: {e}"),
            |_, _, _| (),
        )
        .unwrap();
        assert_eq!(second.imported, 1, "only keep.png seen");
        assert_eq!(
            second.marked_missing, 1,
            "gone.png location flipped missing"
        );

        let db = db.lock().unwrap();
        let gone = db.locations_of(&hash_bytes(b"gone")).unwrap();
        assert!(
            !gone.is_empty(),
            "content row for gone.png must still exist"
        );
        assert!(!gone[0].present, "gone.png location must be marked missing");
        let keep = db.locations_of(&hash_bytes(b"keep")).unwrap();
        assert!(keep[0].present, "keep.png must still be present");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn submit_signs_and_the_repo_accepts_then_serves_it() {
        // A repo to receive the submission.
        let repo_store = naiad_server::RepoStore::open_in_memory().unwrap();
        let repo = naiad_test_support::spawn_test_repo(repo_store);
        let repo_url = format!("http://{}", repo.addr);

        // A library owning one file, subscribed to the repo.
        let owned = hash_bytes(b"owned");
        let db = Db::open_in_memory().unwrap();
        db.insert_file(&FileRecord::new(owned, "/lib/a.txt".into(), 5, Some(1)), 1)
            .unwrap();
        db.add_shared_service("ptr", &repo_url, None).unwrap();
        let db = Mutex::new(db);

        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("naiad.key");

        // Submit an add, off the main thread (blocking HTTP).
        let owned_hex = owned.to_hex();
        let key_clone = key.clone();
        let cache = CapsCache::new();
        tokio::task::spawn_blocking(move || {
            submit_to_repo(
                &db,
                &cache,
                &key_clone,
                "ptr",
                &owned_hex,
                "character:samus",
                Op::Add,
            )
        })
        .await
        .unwrap()
        .unwrap();

        // The repo now serves it.
        let snap = tokio::task::spawn_blocking(move || RepoClient::new(&repo_url).fetch_snapshot())
            .await
            .unwrap()
            .unwrap();
        // v8 snapshot: BTreeMap<hash, Vec<OriginTag>>.
        let tags = snap.tags.get(&owned.to_hex()).unwrap();
        assert_eq!(tags[0].tag, "character:samus");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn incremental_pull_sets_cursor_then_advances_on_a_later_submission() {
        // A repo seeded with one sibling edge.
        let repo_store = naiad_server::RepoStore::open_in_memory().unwrap();
        let acct = Account::generate();
        let bad = Tag::parse("a:bad").unwrap();
        let ideal = Tag::parse("a:aaa").unwrap();
        repo_store
            .apply_relation(&acct.sign_relation(Op::Add, RelKind::Sibling, &bad, &ideal))
            .unwrap();
        let repo = naiad_test_support::spawn_test_repo(repo_store);
        let repo_url = format!("http://{}", repo.addr);

        // A client subscribed to it.
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("ptr", &repo_url, None).unwrap();
        let db = Mutex::new(db);

        // First pull → incremental path: cursor set, sibling materialized.
        let cache = CapsCache::new();
        let s1 = pull_relations(&db, &cache, "ptr").unwrap();
        assert_eq!(s1.siblings, 1, "sibling materialized via delta");
        let c1 = db.lock().unwrap().relation_cursor(svc).unwrap();
        assert!(
            c1.is_some(),
            "incremental path set a cursor (not the NULL fallback)"
        );

        // Submit a NEW parent edge to the live repo, then pull again.
        let child = Tag::parse("a:child").unwrap();
        let parent = Tag::parse("a:parent").unwrap();
        let sub = acct.sign_relation(Op::Add, RelKind::Parent, &child, &parent);
        RepoClient::new(&repo_url).submit_relation(&sub).unwrap();

        let s2 = pull_relations(&db, &cache, "ptr").unwrap();
        assert_eq!(s2.siblings, 1);
        assert_eq!(s2.parents, 1, "the new parent arrived via the delta");
        let c2 = db.lock().unwrap().relation_cursor(svc).unwrap();
        assert!(c2 > c1, "cursor advanced: {c1:?} -> {c2:?}");
    }

    /// contributor_account_for: derived mode without a repo_key falls back to the
    /// normalized URL as anchor. Tests via two separate DBs that get the same master
    /// → same key; a different URL → different key.
    #[tokio::test(flavor = "multi_thread")]
    async fn derived_contributor_account_for_url_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("naiad.key");

        // Repo with no identity key configured (no repo_key in caps).
        let repo_store = naiad_server::RepoStore::open_in_memory().unwrap();
        let repo = naiad_test_support::spawn_test_repo(repo_store);
        let repo_url = format!("http://{}", repo.addr);

        // DB 1: derived service, let contributor_account_for resolve and freeze anchor.
        let db1 = {
            let db = Db::open_in_memory().unwrap();
            let svc_id = db.add_shared_service("ptr", &repo_url, None).unwrap();
            // repo_anchor is NULL until contributor_account_for resolves it.
            assert!(
                db.contributor_identity(svc_id)
                    .unwrap()
                    .repo_anchor
                    .is_none()
            );
            Mutex::new(db)
        };

        let key1 = key_path.clone();
        let url1 = repo_url.clone();
        let (acct1, svc_id) = tokio::task::spawn_blocking(move || {
            let svc_id = db1
                .lock_recover()
                .shared_service_by_name("ptr")
                .unwrap()
                .unwrap()
                .id;
            let cache = CapsCache::new();
            let acct = contributor_account_for(&db1, &cache, &key1, svc_id, &url1).unwrap();
            (acct, svc_id)
        })
        .await
        .unwrap();

        // DB 2: pre-frozen with the same URL anchor → same master → same key.
        let normalized_url = crate::account::normalize_repo_url(&repo_url);
        let db2 = {
            let db = Db::open_in_memory().unwrap();
            let id = db.add_shared_service("ptr", &repo_url, None).unwrap();
            db.freeze_repo_anchor(id, &normalized_url).unwrap();
            Mutex::new(db)
        };
        let key2 = key_path.clone();
        let url2 = repo_url.clone();
        let acct2 = tokio::task::spawn_blocking(move || {
            let id = db2
                .lock_recover()
                .shared_service_by_name("ptr")
                .unwrap()
                .unwrap()
                .id;
            contributor_account_for(&db2, &CapsCache::new(), &key2, id, &url2).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(
            acct1.public_hex(),
            acct2.public_hex(),
            "URL-fallback anchor must be deterministic"
        );

        // DB 3: a different URL → different anchor → different pseudonym.
        let db3 = {
            let db = Db::open_in_memory().unwrap();
            let id = db
                .add_shared_service("other", "http://other.repo:9090", None)
                .unwrap();
            db.freeze_repo_anchor(id, "http://other.repo:9090").unwrap();
            Mutex::new(db)
        };
        let key3 = key_path.clone();
        let acct3 = tokio::task::spawn_blocking(move || {
            let id = db3
                .lock_recover()
                .shared_service_by_name("other")
                .unwrap()
                .unwrap()
                .id;
            contributor_account_for(&db3, &CapsCache::new(), &key3, id, "http://other.repo:9090")
                .unwrap()
        })
        .await
        .unwrap();
        assert_ne!(
            acct1.public_hex(),
            acct3.public_hex(),
            "different URLs must yield different pseudonyms"
        );

        // The derived key must differ from the global naiad.key.
        let global = Account::load_or_create(&key_path).unwrap();
        assert_ne!(
            acct1.public_hex(),
            global.public_hex(),
            "derived key must not equal the global naiad.key"
        );
        let _ = svc_id;
    }

    /// contributor_account_for: derived mode uses the repo_key directly as the
    /// anchor (no rotation chain in v6). Same repo_key → same pseudonym.
    #[tokio::test(flavor = "multi_thread")]
    async fn derived_contributor_anchor_is_stable_across_calls() {
        // Two calls with the same service (same URL / repo_key) must return the
        // same pseudonym. The rotation chain walk was removed in v6; the anchor
        // is the repo_key itself (or the normalized URL when absent).
        let master = [42u8; 32];
        let anchor = "some-repo-key-or-url";
        let key1 = crate::account::derive_contributor(&master, anchor);
        let key2 = crate::account::derive_contributor(&master, anchor);
        assert_eq!(
            key1.public_hex(),
            key2.public_hex(),
            "same anchor must produce the same pseudonym"
        );

        // Different anchor → different pseudonym.
        let key3 = crate::account::derive_contributor(&master, "other-anchor");
        assert_ne!(
            key1.public_hex(),
            key3.public_hex(),
            "different anchor must produce a different pseudonym"
        );
    }

    /// Spawn a real naiad-server on an ephemeral port, advertising the given
    /// `repo_key` in caps. Returns the bound addr; keep the JoinHandle alive for
    /// the server's lifetime. May be called from `spawn_blocking`.
    fn spawn_repo_with_caps_key(repo_key: Option<String>) -> std::net::SocketAddr {
        use std::net::SocketAddr;
        use std::sync::{Arc, Mutex};
        let store = Arc::new(Mutex::new(
            naiad_server::RepoStore::open_in_memory().unwrap(),
        ));
        let (tx, rx) = std::sync::mpsc::channel::<std::net::SocketAddr>();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                tx.send(addr).unwrap();
                let router = naiad_server::app_split(
                    store,
                    None,
                    1000,
                    repo_key,
                    None,
                    naiad_netproto::HashDomain::Blake3,
                );
                axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .unwrap();
            });
        });
        rx.recv().unwrap()
    }

    /// contributor_account_for: when the server advertises a `repo_key` in caps,
    /// the frozen anchor must equal that key — NOT the normalized URL — and the
    /// derived pseudonym must differ from what URL-anchoring would produce.
    #[tokio::test(flavor = "multi_thread")]
    async fn repo_key_in_caps_used_as_anchor() {
        // A 64-hex-char string the server advertises as its repo_key.
        let advertised_key = "ab".repeat(32);

        let addr = tokio::task::spawn_blocking({
            let k = advertised_key.clone();
            move || spawn_repo_with_caps_key(Some(k))
        })
        .await
        .unwrap();
        let repo_url = format!("http://{addr}");

        let db = Db::open_in_memory().unwrap();
        let svc_id = db.add_shared_service("ptr", &repo_url, None).unwrap();
        assert!(
            db.contributor_identity(svc_id)
                .unwrap()
                .repo_anchor
                .is_none(),
            "anchor must be NULL before first contact"
        );
        let db = Mutex::new(db);

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("naiad.key");
        let url = repo_url.clone();

        // Call contributor_account_for: caps fetch returns repo_key, freezes it.
        let (acct_pubkey, frozen_anchor) = tokio::task::spawn_blocking(move || {
            let cache = CapsCache::new();
            let acct = contributor_account_for(&db, &cache, &key_path, svc_id, &url).unwrap();
            let anchor = db
                .lock_recover()
                .contributor_identity(svc_id)
                .unwrap()
                .repo_anchor
                .expect("anchor must be frozen after first call");
            (acct.public_hex(), anchor)
        })
        .await
        .unwrap();

        assert_eq!(
            frozen_anchor, advertised_key,
            "frozen anchor must be the advertised repo_key, not the normalized URL"
        );

        // Verify the derived key equals derive(master, repo_key), not derive(master, url).
        let master_path = dir.path().join("naiad.master");
        let master = crate::account::load_or_create_master(&master_path).unwrap();
        let from_key = crate::account::derive_contributor(&master, &advertised_key).public_hex();
        let from_url = crate::account::derive_contributor(
            &master,
            &crate::account::normalize_repo_url(&repo_url),
        )
        .public_hex();

        assert_eq!(
            acct_pubkey, from_key,
            "account must be derived from the repo_key anchor"
        );
        assert_ne!(
            acct_pubkey, from_url,
            "account must NOT match the URL-anchored derivation"
        );
    }

    /// contributor_account_for: once the anchor is frozen to the normalized URL
    /// (from first contact with a no-key server), subsequent calls with a fresh
    /// CapsCache against a key-advertising server must leave the anchor and
    /// derived pubkey UNCHANGED — the write-once freeze is permanent.
    #[tokio::test(flavor = "multi_thread")]
    async fn frozen_url_anchor_persists_when_caps_later_advertise_repo_key() {
        use std::sync::Arc;

        // Step 1: Contact a server with NO repo_key → anchor freezes to normalized URL.
        let addr_no_key = tokio::task::spawn_blocking(|| spawn_repo_with_caps_key(None))
            .await
            .unwrap();
        let repo_url = format!("http://{addr_no_key}");
        let expected_anchor = crate::account::normalize_repo_url(&repo_url);

        // Use Arc so the db survives across two spawn_blocking calls.
        let db = Arc::new(Mutex::new(Db::open_in_memory().unwrap()));
        let svc_id = db
            .lock_recover()
            .add_shared_service("ptr", &repo_url, None)
            .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("naiad.key");

        // First call: anchor should freeze to normalize_repo_url(repo_url).
        let (pubkey_first, anchor_first) = {
            let db = Arc::clone(&db);
            let kp = key_path.clone();
            let url = repo_url.clone();
            tokio::task::spawn_blocking(move || {
                let cache = CapsCache::new();
                let acct = contributor_account_for(&db, &cache, &kp, svc_id, &url).unwrap();
                let anchor = db
                    .lock_recover()
                    .contributor_identity(svc_id)
                    .unwrap()
                    .repo_anchor
                    .expect("anchor must be set after first call");
                (acct.public_hex(), anchor)
            })
            .await
            .unwrap()
        };

        assert_eq!(
            anchor_first, expected_anchor,
            "first contact with no-key server anchors to normalized URL"
        );

        // Step 2: spin up a NEW server that DOES advertise a repo_key. Use a fresh
        // CapsCache (no cached entry for this service_id) so a live caps fetch
        // WOULD see a repo_key — but the frozen anchor must win.
        let advertised_key = "cd".repeat(32);
        let addr_with_key = tokio::task::spawn_blocking({
            let k = advertised_key.clone();
            move || spawn_repo_with_caps_key(Some(k))
        })
        .await
        .unwrap();
        let url_with_key = format!("http://{addr_with_key}");

        let pubkey_second = {
            let db = Arc::clone(&db);
            let kp = key_path.clone();
            tokio::task::spawn_blocking(move || {
                // Fresh CapsCache: no cached entry, so a live fetch would return repo_key.
                // The frozen anchor for svc_id must short-circuit before any fetch.
                let fresh_cache = CapsCache::new();
                contributor_account_for(&db, &fresh_cache, &kp, svc_id, &url_with_key)
                    .unwrap()
                    .public_hex()
            })
            .await
            .unwrap()
        };

        // Anchor must remain the URL anchor frozen in step 1.
        let anchor_after = db
            .lock_recover()
            .contributor_identity(svc_id)
            .unwrap()
            .repo_anchor
            .unwrap();
        assert_eq!(
            anchor_after, expected_anchor,
            "anchor must remain the frozen URL anchor even when caps later advertise a repo_key"
        );
        assert_eq!(
            pubkey_second, pubkey_first,
            "derived pubkey must be unchanged — write-once freeze is permanent"
        );
    }

    /// contributor_account_for + submit: derived-key submissions verify at the
    /// repo exactly as before (no wire change).
    #[tokio::test(flavor = "multi_thread")]
    async fn derived_submit_verifies_at_repo() {
        use naiad_core::{FileRecord, hash_bytes};

        let repo_store = naiad_server::RepoStore::open_in_memory().unwrap();
        let repo = naiad_test_support::spawn_test_repo(repo_store);
        let repo_url = format!("http://{}", repo.addr);

        let owned = hash_bytes(b"owned-derived");
        let db = Db::open_in_memory().unwrap();
        db.insert_file(&FileRecord::new(owned, "/lib/d.txt".into(), 5, Some(1)), 1)
            .unwrap();
        db.add_shared_service("ptr", &repo_url, None).unwrap();
        // New services default to 'derived' — no mode change needed.
        let db = Mutex::new(db);

        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("naiad.key");
        let owned_hex = owned.to_hex();
        let key_clone = key.clone();
        let url_clone = repo_url.clone();

        // submit_to_repo should succeed (derived-key sig verifies at the repo).
        let cache = CapsCache::new();
        tokio::task::spawn_blocking(move || {
            submit_to_repo(
                &db,
                &cache,
                &key_clone,
                "ptr",
                &owned_hex,
                "character:samus",
                Op::Add,
            )
        })
        .await
        .unwrap()
        .unwrap();

        // The repo serves it. v8 snapshot: BTreeMap<hash, Vec<OriginTag>>.
        let snap =
            tokio::task::spawn_blocking(move || RepoClient::new(&url_clone).fetch_snapshot())
                .await
                .unwrap()
                .unwrap();
        let tags = snap.tags.get(&owned.to_hex()).unwrap();
        assert_eq!(tags[0].tag, "character:samus");
        // The repo accepted the submission (tag present) which means the derived
        // key's signature verified. The master seed key (naiad.master) must exist
        // on disk; naiad.key is never created in derived mode.
        let master_path = dir.path().join("naiad.master");
        assert!(
            master_path.exists(),
            "master seed created alongside account resolution"
        );
    }

    /// Relations submitted via `submit_relation` use the SAME per-repo pseudonym
    /// as tag submissions from `submit_to_repo`. If they used the global naiad.key
    /// instead, the repo could trivially link the pseudonym to the global identity,
    /// defeating the unlinkability guarantee of ADR 0020 §6.
    #[tokio::test(flavor = "multi_thread")]
    async fn relation_and_tag_use_the_same_derived_pseudonym() {
        use std::sync::Arc;

        use naiad_core::{FileRecord, hash_bytes};
        use naiad_netproto::RelKind;

        let repo_store = naiad_server::RepoStore::open_in_memory().unwrap();
        let repo = naiad_test_support::spawn_test_repo(repo_store);
        let repo_url = format!("http://{}", repo.addr);

        let owned = hash_bytes(b"owned-rel-linkage");
        let db = Db::open_in_memory().unwrap();
        db.insert_file(
            &FileRecord::new(owned, "/lib/rel.txt".into(), 5, Some(1)),
            1,
        )
        .unwrap();
        db.add_shared_service("ptr", &repo_url, None).unwrap();
        // New services default to 'derived'.
        let db = Arc::new(Mutex::new(db));

        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("naiad.key");

        // Submit a tag.
        let owned_hex = owned.to_hex();
        {
            let db = Arc::clone(&db);
            let key = key.clone();
            let cache = CapsCache::new();
            tokio::task::spawn_blocking(move || {
                submit_to_repo(
                    &db,
                    &cache,
                    &key,
                    "ptr",
                    &owned_hex,
                    "character:samus",
                    Op::Add,
                )
            })
            .await
            .unwrap()
            .unwrap();
        }

        // Submit a relation using the same derived pseudonym.
        {
            let db = Arc::clone(&db);
            let key = key.clone();
            let cache = CapsCache::new();
            tokio::task::spawn_blocking(move || {
                submit_relation(
                    &db,
                    &cache,
                    &key,
                    "ptr",
                    RelKind::Sibling,
                    "character:samus_aran",
                    "character:samus",
                    Op::Add,
                )
            })
            .await
            .unwrap()
            .unwrap();
        }

        // v6 snapshot has no author info; verify via relations + master key file.
        // Pull snapshot: assert the tag arrived.
        let url = repo_url.clone();
        let snap = tokio::task::spawn_blocking(move || RepoClient::new(&url).fetch_snapshot())
            .await
            .unwrap()
            .unwrap();
        assert!(
            snap.tags
                .get(&owned.to_hex())
                .map(|ts| ts.iter().any(|ot| ot.tag == "character:samus"))
                .unwrap_or(false),
            "character:samus must appear in the snapshot after submit"
        );

        // Pull relations: the relation author is a valid pubkey hex.
        let url2 = repo_url.clone();
        let graph = tokio::task::spawn_blocking(move || RepoClient::new(&url2).fetch_relations())
            .await
            .unwrap()
            .unwrap();
        let rel_author = graph.siblings[0].author.clone();
        assert_eq!(
            rel_author.len(),
            64,
            "relation author is a valid pubkey hex"
        );

        // naiad.key must not be created in derived mode.
        assert!(
            !key.exists(),
            "naiad.key must not be created in derived mode"
        );
    }

    #[test]
    fn remove_repo_detaches_by_default_and_purges_on_request() {
        use naiad_core::{Hash, Tag, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("r", "http://x", None).unwrap();
        let h: Hash = hash_bytes(b"f");
        db.insert_file(
            &naiad_core::FileRecord::new(h, "/lib/f".into(), 1, Some(1)),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        db.merge_pulled_mappings(svc, &[(h, vec![Tag::parse("a:b").unwrap()])])
            .unwrap();
        let fid = db.file_id_by_hash(&h).unwrap().unwrap();

        // Default: detach — subscription gone, tags kept.
        assert!(remove_repo(&db, "r", false).unwrap());
        assert!(db.shared_service_by_name("r").unwrap().is_none());
        assert_eq!(
            db.tags_of(fid).unwrap().len(),
            1,
            "tags survive a plain remove"
        );

        // Removing a detached name is a no-op "not found" (it is not subscribed).
        assert!(!remove_repo(&db, "r", false).unwrap());

        // Re-attach, then purge: everything goes.
        db.subscribe_shared_service("r", "http://x", None).unwrap();
        assert!(remove_repo(&db, "r", true).unwrap());
        assert!(
            db.tags_of(fid).unwrap().is_empty(),
            "purge removes the tags"
        );
    }

    /// Spawn a real dual-domain naiad-server: a native BLAKE3 store plus a
    /// snapshot-mode SHA-256 backend over a fixture Hydrus snapshot. Returns
    /// the bound address; the returned `TempDir` owns the snapshot and must
    /// stay alive for the server's lifetime.
    fn spawn_dual_domain_repo(
        blake3_seed: Vec<(String, String)>,
        sha256_hex: &str,
    ) -> (std::net::SocketAddr, tempfile::TempDir) {
        use std::net::SocketAddr;
        use std::sync::{Arc, Mutex as StdMutex};

        let dir = tempfile::tempdir().unwrap();
        naiad_plugin_hydrus::fixture::write_snapshot(
            dir.path(),
            9,
            &[(sha256_hex, "character:samus")],
        )
        .unwrap();
        let backend =
            naiad_server::SnapshotBackend::open(dir.path(), Some(9)).expect("open snapshot");
        let domains = naiad_server::DomainConfig {
            native: naiad_netproto::HashDomain::Blake3,
            added_sha256: Some(Arc::new(backend) as Arc<dyn naiad_server::Sha256Backend>),
            max_query_bits: 256,
            min_query_bits: 8, // SNAPSHOT_MIN_QUERY_BITS
        };

        let store = naiad_server::RepoStore::open_in_memory().unwrap();
        for (hash, tag) in blake3_seed {
            store.apply_mappings_bulk(vec![(hash, tag, false)]).unwrap();
        }
        let store = Arc::new(StdMutex::new(store));

        let (tx, rx) = std::sync::mpsc::channel::<std::net::SocketAddr>();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(listener.local_addr().unwrap()).unwrap();
                let router = naiad_server::app_domains(store, None, 1, None, None, domains);
                axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                .unwrap();
            });
        });
        (rx.recv().unwrap(), dir)
    }

    /// A repo that serves BOTH domains lands both sets of tags on the same
    /// file, in one authoritative merge, and records two independent cursors.
    #[test]
    fn dual_domain_pull_merges_both_domains_and_keeps_two_cursors() {
        use naiad_core::{FileRecord, hash_reader_dual};

        // A file whose sha256 is the fixture's tagged hash. We construct the
        // library row directly so the two digests are exactly what we want.
        let content = b"dual-domain-file";
        let (blake3_hash, sha256_hex) = hash_reader_dual(&content[..]).unwrap();

        // Native (blake3) side of the repo: one tag on the same file, plus a
        // filler hash so the repo has >= 2 distinct hashes.
        let (filler_blake3, _) = hash_reader_dual(&b"dual-filler"[..]).unwrap();
        let (addr, _snapshot_dir) = spawn_dual_domain_repo(
            vec![
                (blake3_hash.to_hex(), "series:metroid".to_string()),
                (filler_blake3.to_hex(), "filler:tag".to_string()),
            ],
            &sha256_hex,
        );
        let url = format!("http://{addr}");

        let db = Db::open_in_memory().unwrap();
        db.insert_file(
            &FileRecord::new(
                blake3_hash,
                "/lib/dual.png".into(),
                content.len() as u64,
                Some(1),
            )
            .with_sha256(sha256_hex.clone()),
            1,
        )
        .unwrap();
        let svc = db.add_shared_service("dual", &url, None).unwrap();
        let db = Mutex::new(db);

        // The socket is bound before spawn_dual_domain_repo returns (tx.send
        // fires before axum::serve), so pull_repo can connect immediately.
        // max_query_bits = 256 so the client honours the snapshot repo's
        // exact-hash advertisement.
        let cache = CapsCache::new();
        let stats = pull_repo(&db, &cache, "dual", 256, None).unwrap();
        assert_eq!(stats.matched_files, 1, "the file must match: {stats:?}");

        let guard = db.lock_recover();
        let fid = guard.file_id_by_hash(&blake3_hash).unwrap().unwrap();
        let tags: Vec<String> = guard
            .tags_of(fid)
            .unwrap()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert!(
            tags.contains(&"series:metroid".to_string()),
            "the native blake3 tag must survive the sha256 merge: {tags:?}"
        );
        assert!(
            tags.contains(&"character:samus".to_string()),
            "the snapshot-backed sha256 tag must land on the blake3 identity: {tags:?}"
        );

        // Two independent cursor rows, neither clobbering the other. The
        // snapshot backend reports cursor 0 (a static snapshot has no
        // sequence), so its state is cleared rather than stored — that is the
        // documented shape, not a bug.
        assert_eq!(
            guard.mapping_cursor(svc, "sha256").unwrap(),
            None,
            "snapshot mode reports no cursor"
        );
        assert!(
            guard.mapping_cursor(svc, "blake3").unwrap().is_some(),
            "the native domain still records its cursor"
        );
    }

    /// #141: a library whose rows predate eager dual-hashing has
    /// `files.sha256 IS NULL`, derives ZERO bucket keys, and would pull nothing
    /// at all. Subscribing to a repo that serves the sha256 domain must
    /// backfill first and then pull real mappings.
    #[test]
    fn sha256_backfill_runs_before_a_sha256_domain_pull() {
        use naiad_core::{FileRecord, hash_reader_dual};
        use std::io::Write as _;

        // A REAL file on disk — backfill_sha256 re-hashes from the filesystem.
        let lib = tempfile::tempdir().unwrap();
        let path = lib.path().join("needs-backfill.bin");
        let content = b"backfill-me";
        std::fs::File::create(&path)
            .unwrap()
            .write_all(content)
            .unwrap();
        let (blake3_hash, sha256_hex) = hash_reader_dual(&content[..]).unwrap();

        let (filler_blake3, _) = hash_reader_dual(&b"backfill-filler"[..]).unwrap();
        let (addr, _snapshot_dir) = spawn_dual_domain_repo(
            vec![(filler_blake3.to_hex(), "filler:tag".to_string())],
            &sha256_hex,
        );
        let url = format!("http://{addr}");

        let db = Db::open_in_memory().unwrap();
        // NOTE: no `.with_sha256(..)` — this is the #141 shape.
        db.insert_file(
            &FileRecord::new(blake3_hash, path.clone(), content.len() as u64, Some(1)),
            1,
        )
        .unwrap();
        assert_eq!(
            db.count_files_missing_sha256().unwrap(),
            1,
            "precondition: the interop hash is missing"
        );
        db.add_shared_service("needs-backfill", &url, None).unwrap();
        let db = Mutex::new(db);

        // spawn_dual_domain_repo returns only after the listener is bound (tx.send
        // fires before axum::serve), so pull_repo can connect immediately — same
        // guarantee as the sibling dual_domain_pull_merges_both_domains_and_keeps_two_cursors.
        let cache = CapsCache::new();
        let stats = pull_repo(&db, &cache, "needs-backfill", 256, None).unwrap();
        assert_eq!(
            stats.matched_files, 1,
            "exactly one library file must match the sha256-domain snapshot: {stats:?}"
        );
        assert!(
            stats.mappings > 0,
            "the pull must land real mappings, not silently pull nothing: {stats:?}"
        );

        let guard = db.lock_recover();
        assert_eq!(
            guard.count_files_missing_sha256().unwrap(),
            0,
            "the backfill filled the interop column"
        );
        let fid = guard.file_id_by_hash(&blake3_hash).unwrap().unwrap();
        let tags: Vec<String> = guard
            .tags_of(fid)
            .unwrap()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert!(
            tags.contains(&"character:samus".to_string()),
            "the sha256-domain tag landed on the blake3 identity: {tags:?}"
        );
    }

    /// #143: a per-file pull against a repo that serves the sha256 domain must
    /// return real stats, and must hand back the requested hashes it could not
    /// query because the file has no interop hash yet — the caller needs that
    /// list to prompt a backfill, and "no tags" must be distinguishable from
    /// "not implemented".
    #[test]
    fn per_file_pull_in_sha256_domain_returns_real_stats_and_reports_null_sha() {
        use naiad_core::{FileRecord, hash_reader_dual};

        let content = b"per-file-sha-domain";
        let (blake3_hash, sha256_hex) = hash_reader_dual(&content[..]).unwrap();
        let (filler_blake3, _) = hash_reader_dual(&b"per-file-filler"[..]).unwrap();
        let (addr, _snapshot_dir) = spawn_dual_domain_repo(
            vec![(filler_blake3.to_hex(), "filler:tag".to_string())],
            &sha256_hex,
        );
        let url = format!("http://{addr}");

        let db = Db::open_in_memory().unwrap();
        // File A: has its interop hash (a normal, eagerly dual-hashed import).
        db.insert_file(
            &FileRecord::new(
                blake3_hash,
                "/lib/a.png".into(),
                content.len() as u64,
                Some(1),
            )
            .with_sha256(sha256_hex.clone()),
            1,
        )
        .unwrap();
        // File B: no interop hash and no readable file on disk, so no backfill
        // can rescue it — exactly the case that must be REPORTED.
        let (null_blake3, _) = hash_reader_dual(&b"no-interop-hash"[..]).unwrap();
        db.insert_file(
            &FileRecord::new(null_blake3, "/lib/gone.png".into(), 16, Some(1)),
            1,
        )
        .unwrap();
        let svc = db.add_shared_service("perfile", &url, None).unwrap();
        let db = Mutex::new(db);

        // spawn_dual_domain_repo returns only after the listener is bound, so
        // no retry loop is needed (same guarantee as the sibling tests).
        let cache = CapsCache::new();
        let outcome = pull_repo_for_hashes(
            &db,
            &cache,
            "perfile",
            256,
            &[blake3_hash, null_blake3],
            &naiad_netproto::NoopObserver,
            None,
        )
        .unwrap();

        assert!(
            outcome.stats.mappings > 0,
            "a per-file sha256-domain pull must return real stats, not the v1 no-op: {:?}",
            outcome.stats
        );
        assert_eq!(
            outcome.missing_sha256,
            vec![null_blake3],
            "the NULL-sha256 hash must be reported to the caller, not dropped"
        );

        let guard = db.lock_recover();
        let fid = guard.file_id_by_hash(&blake3_hash).unwrap().unwrap();
        let tags: Vec<String> = guard
            .tags_of(fid)
            .unwrap()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert!(
            tags.contains(&"character:samus".to_string()),
            "the sha256-domain tag landed on the blake3 identity: {tags:?}"
        );

        // A scoped pull must never masquerade as a full sync.
        assert_eq!(guard.mapping_cursor(svc, "blake3").unwrap(), None);
        assert_eq!(guard.mapping_cursor(svc, "sha256").unwrap(), None);
        assert_eq!(guard.last_pull_file_marker(svc, "sha256").unwrap(), None);
    }

    /// Helper for unit tests: create a distinct [`Hash`] from a small integer.
    /// Uses BLAKE3 of the single byte `n`, giving a stable deterministic value.
    fn h(n: u8) -> Hash {
        hash_bytes(&[n])
    }

    #[test]
    fn translate_sha256_delta_inputs_maps_and_preserves_status() {
        use naiad_db::{MappingDeltaInput, MappingDeltaStatus};
        let blake = h(1);
        let sha: Hash = "aa00000000000000000000000000000000000000000000000000000000000000"
            .parse()
            .unwrap();
        let mut map = std::collections::HashMap::new();
        map.insert(sha.to_hex(), blake);
        let inputs = vec![
            MappingDeltaInput {
                hash: sha,
                tag: "foo".parse().unwrap(),
                status: MappingDeltaStatus::Deleted,
                seq: 7,
                origin: None,
            },
            // Unowned sha → dropped.
            MappingDeltaInput {
                hash: h(9),
                tag: "bar".parse().unwrap(),
                status: MappingDeltaStatus::Current,
                seq: 8,
                origin: None,
            },
        ];
        let out = translate_sha256_delta_inputs(inputs, &map);
        assert_eq!(out.len(), 1, "unowned sha row dropped");
        assert_eq!(out[0].hash, blake, "sha translated to blake3 identity");
        assert!(
            matches!(out[0].status, MappingDeltaStatus::Deleted),
            "status preserved (tombstone)"
        );
        assert_eq!(out[0].seq, 7, "seq preserved");
    }

    /// A file tagged in BOTH domains via the per-file path must land BOTH tags
    /// on the blake3 identity and count as exactly ONE matched_file, not two.
    /// Without entry coalescing the second domain's entry would overwrite the
    /// first (HashMap::insert keyed by file_id in merge_pulled_mappings_for_files),
    /// deleting the blake3-native tag and double-counting the file.
    #[test]
    fn per_file_pull_dual_domain_coalesces_both_tag_sets_into_one_file() {
        use naiad_core::{FileRecord, hash_reader_dual};

        let content = b"per-file-dual-coalesce";
        let (blake3_hash, sha256_hex) = hash_reader_dual(&content[..]).unwrap();

        // Seed the blake3 store with the SAME file carrying a native tag, and
        // the sha256 snapshot with its sha256 carrying "character:samus".
        let (addr, _snapshot_dir) = spawn_dual_domain_repo(
            vec![(blake3_hash.to_hex(), "native:blake3-tag".to_string())],
            &sha256_hex,
        );
        let url = format!("http://{addr}");

        let db = Db::open_in_memory().unwrap();
        db.insert_file(
            &FileRecord::new(
                blake3_hash,
                "/lib/dual.png".into(),
                content.len() as u64,
                Some(1),
            )
            .with_sha256(sha256_hex.clone()),
            1,
        )
        .unwrap();
        let _svc = db.add_shared_service("dual-perfile", &url, None).unwrap();
        let db = Mutex::new(db);

        let cache = CapsCache::new();
        let outcome = pull_repo_for_hashes(
            &db,
            &cache,
            "dual-perfile",
            256,
            &[blake3_hash],
            &naiad_netproto::NoopObserver,
            None,
        )
        .unwrap();

        let guard = db.lock_recover();
        let fid = guard.file_id_by_hash(&blake3_hash).unwrap().unwrap();
        let tags: Vec<String> = guard
            .tags_of(fid)
            .unwrap()
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        assert!(
            tags.contains(&"native:blake3-tag".to_string()),
            "blake3-domain native tag must survive alongside the sha256 tag: {tags:?}"
        );
        assert!(
            tags.contains(&"character:samus".to_string()),
            "sha256-domain tag must land on the blake3 identity: {tags:?}"
        );
        assert_eq!(
            outcome.stats.matched_files, 1,
            "one file tagged in two domains must count as exactly one matched_file, not two: {:?}",
            outcome.stats
        );
        assert_eq!(
            outcome.stats.mappings, 2,
            "both domain tags must be counted in mappings: {:?}",
            outcome.stats
        );
    }

    /// The repo tagger's session backend: surfaces both domains' tags for the
    /// file and — preview safety — writes NOTHING (no mappings, no pull-state).
    #[test]
    fn repo_session_tags_for_previews_both_domains_without_writing() {
        use naiad_core::{FileRecord, hash_reader_dual};

        let content = b"repo-session-preview";
        let (blake3_hash, sha256_hex) = hash_reader_dual(&content[..]).unwrap();
        let (addr, _snapshot_dir) = spawn_dual_domain_repo(
            vec![(blake3_hash.to_hex(), "native:blake3-tag".to_string())],
            &sha256_hex,
        );
        let url = format!("http://{addr}");

        let db = Db::open_in_memory().unwrap();
        db.insert_file(
            &FileRecord::new(
                blake3_hash,
                "/lib/preview.png".into(),
                content.len() as u64,
                Some(1),
            )
            .with_sha256(sha256_hex.clone()),
            1,
        )
        .unwrap();
        let _svc = db.add_shared_service("session-repo", &url, None).unwrap();
        let db = Mutex::new(db);
        let cache = CapsCache::new();

        let tags = repo_session_tags_for(
            &db,
            &cache,
            &[("session-repo".to_string(), 256)],
            &blake3_hash.to_hex(),
        )
        .unwrap();
        let tag_strs: Vec<String> = tags.iter().map(std::string::ToString::to_string).collect();
        assert!(
            tag_strs.contains(&"native:blake3-tag".to_string()),
            "blake3-domain tag must be proposed: {tag_strs:?}"
        );
        assert!(
            tag_strs.contains(&"character:samus".to_string()),
            "sha256-domain tag must be proposed under the blake3 identity: {tag_strs:?}"
        );

        let guard = db.lock_recover();
        let fid = guard.file_id_by_hash(&blake3_hash).unwrap().unwrap();
        assert!(
            guard.tags_of(fid).unwrap().is_empty(),
            "preview must write no mappings"
        );
    }

    /// When every queried repo fails, the combined per-repo error surfaces so
    /// the session can show it on the file's row.
    #[test]
    fn repo_session_tags_for_errors_when_no_repo_answers() {
        use naiad_core::hash_reader_dual;

        let db = Db::open_in_memory().unwrap();
        // Reserved port 1 — connection refused immediately.
        let _svc = db
            .add_shared_service("dead-repo", "http://127.0.0.1:1", None)
            .unwrap();
        let db = Mutex::new(db);
        let cache = CapsCache::new();
        let (blake3_hash, _) = hash_reader_dual(&b"unreachable"[..]).unwrap();

        let err = repo_session_tags_for(
            &db,
            &cache,
            &[("dead-repo".to_string(), 256)],
            &blake3_hash.to_hex(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("dead-repo:"),
            "error must name the failing repo: {err:#}"
        );
    }

    /// Build a snapshot-inferred Caps: serves sha256 but NOT incrementally.
    fn snapshot_caps() -> naiad_netproto::Caps {
        naiad_netproto::Caps {
            version: 8,
            mode: naiad_netproto::PullMode::Bucketed { prefix_bits: 256 },
            relation_incremental: false,
            mapping_incremental: false,
            reports: false,
            repo_key: None,
            hash_domain: naiad_netproto::HashDomain::Blake3,
            hash_domains: vec![
                naiad_netproto::HashDomain::Blake3,
                naiad_netproto::HashDomain::Sha256,
            ],
            // sha256 is NOT in incremental_domains → snapshot_inferred() == true
            incremental_domains: Some(vec!["blake3".to_string()]),
            server_version: None,
            serve_hint: Default::default(),
            streaming: false,
            min_query_bits: None,
            store_generation: None,
            count: None,
            name: None,
        }
    }

    /// Build a plain (non-snapshot-inferred) Caps: sha256 IS incremental.
    fn plain_caps() -> naiad_netproto::Caps {
        naiad_netproto::Caps {
            version: 8,
            mode: naiad_netproto::PullMode::Bucketed { prefix_bits: 256 },
            relation_incremental: false,
            mapping_incremental: false,
            reports: false,
            repo_key: None,
            hash_domain: naiad_netproto::HashDomain::Blake3,
            hash_domains: vec![
                naiad_netproto::HashDomain::Blake3,
                naiad_netproto::HashDomain::Sha256,
            ],
            // sha256 IS in incremental_domains → snapshot_inferred() == false
            incremental_domains: Some(vec!["blake3".to_string(), "sha256".to_string()]),
            server_version: None,
            serve_hint: Default::default(),
            streaming: false,
            min_query_bits: None,
            store_generation: None,
            count: None,
            name: None,
        }
    }

    /// Records (active_domain, phase) so a test can assert the daemon drives
    /// set_domain around each leg and emits the Merging/Done bookends.
    #[derive(Default)]
    struct LegRecorder {
        domain: std::cell::Cell<Option<&'static str>>,
        seen: std::cell::RefCell<Vec<(Option<&'static str>, &'static str)>>,
    }
    impl naiad_netproto::PullObserver for LegRecorder {
        fn set_domain(&self, d: Option<&'static str>) {
            self.domain.set(d);
        }
        fn on_phase(&self, p: naiad_netproto::PullPhase) {
            use naiad_netproto::PullPhase::*;
            let tag = match p {
                RequestSent { .. } => "request",
                ChunkReceived { .. } => "chunk",
                Merging => "merging",
                Done => "done",
                // Within-window streaming row tick (#176): not a distinct
                // stage from the recorder's perspective; skip it.
                RowReceived { .. } => return,
                // Window shrink-retry (#177): not a distinct stage from the
                // recorder's perspective; skip it.
                WindowRetry { .. } => return,
                // Apply-phase progress (#270): not a distinct named stage from
                // the recorder's perspective; skip it.
                Applying { .. } => return,
            };
            self.seen.borrow_mut().push((self.domain.get(), tag));
        }
    }

    #[test]
    fn per_file_pull_reports_stages_and_bookends() {
        use naiad_core::{FileRecord, hash_reader_dual};

        let content = b"per-file-sha-domain";
        let (blake3_hash, sha256_hex) = hash_reader_dual(&content[..]).unwrap();
        let (filler_blake3, _) = hash_reader_dual(&b"per-file-filler"[..]).unwrap();
        let (addr, _snapshot_dir) = spawn_dual_domain_repo(
            vec![(filler_blake3.to_hex(), "filler:tag".to_string())],
            &sha256_hex,
        );
        let url = format!("http://{addr}");

        let db = Db::open_in_memory().unwrap();
        db.insert_file(
            &FileRecord::new(
                blake3_hash,
                "/lib/a.png".into(),
                content.len() as u64,
                Some(1),
            )
            .with_sha256(sha256_hex.clone()),
            1,
        )
        .unwrap();
        let _svc = db.add_shared_service("perfile-stages", &url, None).unwrap();
        let db = Mutex::new(db);

        let cache = CapsCache::new();
        let rec = LegRecorder::default();
        pull_repo_for_hashes(
            &db,
            &cache,
            "perfile-stages",
            256,
            &[blake3_hash],
            &rec,
            None,
        )
        .unwrap();
        let seen = rec.seen.borrow();
        assert!(
            seen.iter()
                .any(|(d, t)| *d == Some("blake3") && *t == "chunk"),
            "should have at least one blake3 chunk event: {seen:?}"
        );
        // Merging then Done, in order, at the end, with domain cleared.
        let tail: Vec<&str> = seen.iter().rev().take(2).map(|(_, t)| *t).collect();
        assert_eq!(
            tail,
            vec!["done", "merging"],
            "tail must be [merging, done] (rev): {seen:?}"
        );
        assert!(
            seen.iter()
                .all(|(d, t)| !(*t == "merging" || *t == "done") || d.is_none()),
            "merging/done phases must have domain cleared: {seen:?}"
        );
    }

    #[test]
    fn per_file_pull_dual_domain_legs_in_order() {
        use naiad_core::{FileRecord, hash_reader_dual};

        let content = b"per-file-dual-coalesce";
        let (blake3_hash, sha256_hex) = hash_reader_dual(&content[..]).unwrap();

        let (addr, _snapshot_dir) = spawn_dual_domain_repo(
            vec![(blake3_hash.to_hex(), "native:blake3-tag".to_string())],
            &sha256_hex,
        );
        let url = format!("http://{addr}");

        let db = Db::open_in_memory().unwrap();
        db.insert_file(
            &FileRecord::new(
                blake3_hash,
                "/lib/dual.png".into(),
                content.len() as u64,
                Some(1),
            )
            .with_sha256(sha256_hex.clone()),
            1,
        )
        .unwrap();
        let _svc = db
            .add_shared_service("dual-perfile-legs", &url, None)
            .unwrap();
        let db = Mutex::new(db);

        let cache = CapsCache::new();
        let rec = LegRecorder::default();
        pull_repo_for_hashes(
            &db,
            &cache,
            "dual-perfile-legs",
            256,
            &[blake3_hash],
            &rec,
            None,
        )
        .unwrap();
        let seen = rec.seen.borrow();
        let domains: Vec<&'static str> = seen
            .iter()
            .filter(|(_, t)| *t == "chunk" || *t == "request")
            .filter_map(|(d, _)| *d)
            .collect();
        let first_b3 = domains.iter().position(|d| *d == "blake3");
        let first_sha = domains.iter().position(|d| *d == "sha256");
        assert!(
            first_b3.is_some() && first_sha.is_some(),
            "both domains must appear in request/chunk events: {seen:?}"
        );
        assert!(
            first_b3 < first_sha,
            "blake3 leg must precede sha256 leg: {seen:?}"
        );
    }

    #[test]
    fn clamp_hint_wraps_only_when_clamped_and_inferred() {
        use anyhow::anyhow;
        let snapshot_caps = snapshot_caps();
        let plain_caps = plain_caps();

        // clamped + inferred -> hint present
        let e =
            with_clamp_hint(Err::<(), _>(anyhow!("boom")), &snapshot_caps, 256, 24).unwrap_err();
        let chain = format!("{e:#}");
        assert!(chain.contains("clamped to 24-bit buckets"), "{chain}");
        assert!(chain.contains("max_query_bits = 256"), "{chain}");

        // not clamped -> no hint
        let e =
            with_clamp_hint(Err::<(), _>(anyhow!("boom")), &snapshot_caps, 256, 256).unwrap_err();
        assert!(!format!("{e:#}").contains("clamped"));

        // clamped but not snapshot-inferred -> no hint
        let e = with_clamp_hint(Err::<(), _>(anyhow!("boom")), &plain_caps, 256, 24).unwrap_err();
        assert!(!format!("{e:#}").contains("clamped"));

        // Ok passes through untouched
        assert!(with_clamp_hint(Ok::<_, anyhow::Error>(7), &snapshot_caps, 256, 24).is_ok());
    }

    // ── #178 §6.2 decision table for the first-window seed ────────────────────

    /// Build a Caps with `serve_hint[sha256] = ServeHint { ms_per_bucket, hint_bits }`.
    fn caps_with_serve_hint(ms: f64, hint_bits: Option<u32>) -> naiad_netproto::Caps {
        let mut caps = plain_caps();
        caps.mode = naiad_netproto::PullMode::Bucketed { prefix_bits: 32 };
        caps.serve_hint.insert(
            "sha256".to_string(),
            naiad_netproto::ServeHint {
                ms_per_bucket: ms,
                hint_bits,
            },
        );
        caps
    }

    /// Build a Caps with empty serve_hint, advertised at `prefix_bits = 32`.
    fn caps_with_empty_serve_hint() -> naiad_netproto::Caps {
        let mut caps = plain_caps();
        caps.mode = naiad_netproto::PullMode::Bucketed { prefix_bits: 32 };
        caps
    }

    /// #178 §6.2 decision table for the first-window seed.
    #[test]
    fn seed_ms_per_bucket_decision_table() {
        let d = naiad_netproto::HashDomain::Sha256;

        // Row 1: hint with hint_bits=Some(32), coarse request bits=24 → scale up
        // by 2^(32-24) = 256: 0.2 × 256 = 51.2.
        let c = caps_with_serve_hint(0.2, Some(32));
        let result = seed_ms_per_bucket(&c, d, 32, 24);
        assert!(
            (result.unwrap() - 51.2).abs() < 1e-9,
            "Row 1 coarse: expected 51.2, got {result:?}"
        );

        // Row 1: at-width request → unscaled (2^0 = 1).
        let result = seed_ms_per_bucket(&c, d, 32, 32);
        assert!(
            (result.unwrap() - 0.2).abs() < 1e-12,
            "Row 1 at-width: expected 0.2, got {result:?}"
        );

        // Row 2: hint present, hint_bits=None → fall back to advertised (32) as
        // the measured width; same math as Row 1.
        let c = caps_with_serve_hint(0.2, None);
        let result = seed_ms_per_bucket(&c, d, 32, 24);
        assert!(
            (result.unwrap() - 51.2).abs() < 1e-9,
            "Row 2 (no hint_bits fallback): expected 51.2, got {result:?}"
        );

        // Row 3: no hint at all, requested_bits < advertised → COARSE_BOOTSTRAP_MS.
        let c = caps_with_empty_serve_hint();
        assert_eq!(
            seed_ms_per_bucket(&c, d, 32, 24),
            Some(COARSE_BOOTSTRAP_MS),
            "Row 3: no hint + coarse must return COARSE_BOOTSTRAP_MS"
        );

        // Row 4: no hint, requested_bits >= advertised → None (today's behaviour).
        assert_eq!(
            seed_ms_per_bucket(&c, d, 32, 32),
            None,
            "Row 4: no hint + at-width must return None"
        );

        // Row 5: malformed hint (ms_per_bucket = 0.0) → treated as absent →
        // bootstrap on the coarse path.
        let c = caps_with_serve_hint(0.0, Some(32));
        assert_eq!(
            seed_ms_per_bucket(&c, d, 32, 24),
            Some(COARSE_BOOTSTRAP_MS),
            "Row 5 (zero ms): malformed hint must fall through to bootstrap"
        );

        // Row 5: NaN hint → bootstrap.
        let c = caps_with_serve_hint(f64::NAN, Some(32));
        assert_eq!(
            seed_ms_per_bucket(&c, d, 32, 24),
            Some(COARSE_BOOTSTRAP_MS),
            "Row 5 (NaN ms): malformed hint must fall through to bootstrap"
        );

        // Row 5: negative hint → bootstrap.
        let c = caps_with_serve_hint(-1.0, Some(32));
        assert_eq!(
            seed_ms_per_bucket(&c, d, 32, 24),
            Some(COARSE_BOOTSTRAP_MS),
            "Row 5 (negative ms): malformed hint must fall through to bootstrap"
        );
    }

    /// #178 §5.3: the bootstrap seed collapses netproto's first window to
    /// `MIN_WINDOW`. Mirrors netproto's formula:
    /// `W0 = round(WINDOW_TARGET_MS / ms).max(MIN_WINDOW)`.
    #[test]
    fn coarse_bootstrap_lands_on_min_window() {
        let w0 = (naiad_netproto::WINDOW_TARGET_MS as f64 / COARSE_BOOTSTRAP_MS).round() as usize;
        assert_eq!(
            w0.max(naiad_netproto::MIN_WINDOW),
            naiad_netproto::MIN_WINDOW,
            "bootstrap seed must collapse W0 to MIN_WINDOW={}, got raw w0={w0}",
            naiad_netproto::MIN_WINDOW
        );
    }

    // ── #195 floor-domain tests ───────────────────────────────────────────────

    /// Build a mirror-mode Caps: hash_domain = Sha256 (native), min_query_bits
    /// = Some(floor). This is what a full-PTR mirror advertises after #195.
    fn mirror_caps(floor: u32) -> naiad_netproto::Caps {
        naiad_netproto::Caps {
            version: 8,
            mode: naiad_netproto::PullMode::Bucketed { prefix_bits: 256 },
            relation_incremental: true,
            mapping_incremental: true,
            reports: false,
            repo_key: None,
            hash_domain: naiad_netproto::HashDomain::Sha256,
            hash_domains: vec![naiad_netproto::HashDomain::Sha256],
            incremental_domains: Some(vec!["sha256".to_string()]),
            server_version: None,
            serve_hint: Default::default(),
            streaming: false,
            min_query_bits: Some(floor),
            store_generation: None,
            count: None,
            name: None,
        }
    }

    /// #195: for a mirror-mode repo (native sha256, min_query_bits = Some(floor)),
    /// the floor must be applied when pulling the sha256 domain.
    ///
    /// `effective_prefix_bits_floored(advertised, max_query_bits, floor)` refuses
    /// when the floor is finer than the ceiling permits: mirror mode is exactly
    /// where a hostile repo would set `min_query_bits` high, and the sha256 gate
    /// means the floor reaches this leg. Nothing may be emitted (#300).
    ///
    /// The gate itself is #195's: `filter(|_| domain == HashDomain::Sha256)`
    /// applies the floor to sha256 whether it is native (mirror) or added
    /// (snapshot); the old `domain != caps.hash_domain` gate skipped native
    /// sha256 entirely.
    #[test]
    fn mirror_sha256_floor_above_ceiling_refuses_the_leg() {
        let floor = 16u32;
        let caps = mirror_caps(floor);
        let domain = naiad_netproto::HashDomain::Sha256;
        // Server advertises prefix_bits = 256; client ceiling is below the floor.
        let advertised = 256u32;
        let client_ceiling = 8u32; // client max_query_bits below the floor of 16

        // #195's gate produces Some(floor) for the sha256 domain in mirror mode.
        let floor_here: Option<u32> = caps.min_query_bits.filter(|_| domain == HashDomain::Sha256);
        assert_eq!(
            floor_here,
            Some(floor),
            "the sha256 gate must yield Some(floor) for native sha256 (mirror mode)"
        );

        // base = advertised.min(client_ceiling) = 8, which is under the floor of
        // 16. #179 raised that to 16 — above the user's ceiling, and with a
        // hostile floor of 256 it would have been the whole hash. Now refused.
        let refused = effective_prefix_bits_floored(advertised, client_ceiling, floor_here)
            .expect_err("floor above the ceiling must refuse, not raise");
        assert_eq!(refused.ceiling, client_ceiling);
        assert_eq!(refused.floor, floor);

        // A ceiling at or above the floor is unaffected: the negotiated width
        // already clears it, and the pull proceeds exactly as before (#179).
        assert_eq!(
            effective_prefix_bits_floored(advertised, 24, floor_here),
            Ok(24),
            "a floor under the ceiling must still negotiate normally"
        );
    }

    /// `CapsCache::client` returns the same `Arc<RepoClient>` for the same URL
    /// and a different one for a different URL.
    #[test]
    fn caps_cache_client_reuse() {
        let cache = CapsCache::new();
        let url_a = "http://127.0.0.1:19999/";
        let url_b = "http://127.0.0.1:29999/";

        let c1 = cache.client(url_a);
        let c2 = cache.client(url_a);
        assert!(
            Arc::ptr_eq(&c1, &c2),
            "same URL must yield the same Arc<RepoClient> (connection pool reused)"
        );

        let c3 = cache.client(url_b);
        assert!(
            !Arc::ptr_eq(&c1, &c3),
            "different URL must yield a different Arc<RepoClient>"
        );
    }

    /// #195: for a blake3-native repo, the floor must NEVER be applied even when
    /// caps.min_query_bits is Some (which a snapshot-backed blake3 repo advertises).
    /// The sha256 gate (`filter(|_| domain == HashDomain::Sha256)`) on the blake3
    /// domain returns None, so blake3 queries are unaffected.
    #[test]
    fn blake3_native_pull_never_floored() {
        let floor = 16u32;
        // Build a snapshot-backed blake3-native caps (has min_query_bits, but native is blake3).
        let mut caps = snapshot_caps();
        caps.min_query_bits = Some(floor);
        let domain = naiad_netproto::HashDomain::Blake3;
        let advertised = 256u32;
        let client_ceiling = 4u32; // way below any floor

        // The gate on sha256 domain: blake3 → filter returns None → no floor.
        let new_floor: Option<u32> = caps.min_query_bits.filter(|_| domain == HashDomain::Sha256);
        assert_eq!(
            new_floor, None,
            "floor must not apply to blake3 domain (#195)"
        );
        let prefix_bits = effective_prefix_bits_floored(advertised, client_ceiling, new_floor);
        assert_eq!(
            prefix_bits,
            Ok(client_ceiling),
            "blake3 query uses raw client_ceiling={client_ceiling} — untouched by the sha256 floor"
        );
    }
}
