//! SQLite-backed storage for the Naiad library.
//!
//! The client store is deliberately SQLite (bundled, so there is no system
//! dependency) — proven for exactly this workload. Migrations run automatically
//! on [`Db::open`], so callers never touch schema setup directly.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use naiad_core::{
    CmpOp, DateField, DateValue, FileCategory, FileContent, FileMetadata, FileRecord, FileState,
    Hash, Location, MatchMode, ParentEdges, Predicate, Query, RelationGraph, SiblingEdges,
    SysField, SystemPredicate, Tag, TagPattern, bucket_key, canonicalize, effective_tags,
    path_from_bytes, path_to_bytes, tag_normalize,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use rusqlite_migration::{HookResult, M, Migrations};

mod error;
pub use error::Error;

/// Convenience result type for this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// A slice of `(Hash, tags)` pairs as returned by a tag-pull response.
///
/// Each tag entry is `(Tag, Option<subtag-value>)` — the subtag value is
/// `Some` for value-tags (e.g. `"rating:5"`) and `None` for plain tags.
pub type TaggedEntries<'a> = &'a [(Hash, Vec<(Tag, Option<String>)>)];

/// One tagger-session proposal: `(tag, vetoed, applied)`.
pub type SessionProposal = (String, bool, bool);

/// One tagger-session cursor row: `(file_hash, plugin_id, outcome, error_msg)`.
pub type SessionCursorRow = (String, String, String, Option<String>);

/// One rehydrated tagger-session pair row:
/// `(file_hash, plugin_id, outcome, error_msg, proposals)`.
pub type SessionPairRow = (String, String, String, Option<String>, Vec<SessionProposal>);

/// Embedded, ordered schema migrations. Append new `M::up(...)` entries; never
/// edit a released one.
static MIGRATIONS: LazyLock<Migrations<'static>> = LazyLock::new(|| {
    Migrations::new(vec![
        M::up(include_str!("../migrations/0001_files.sql")),
        M::up(include_str!("../migrations/0002_tags.sql")),
        M::up(include_str!("../migrations/0003_roots.sql")),
        M::up(include_str!("../migrations/0004_service_url.sql")),
        M::up(include_str!("../migrations/0005_service_priority.sql")),
        M::up(include_str!("../migrations/0006_service_relation_pull.sql")),
        M::up(include_str!("../migrations/0007_block_rules.sql")),
        M::up(include_str!("../migrations/0008_relation_staging.sql")),
        M::up(include_str!("../migrations/0009_author_trust.sql")),
        M::up(include_str!("../migrations/0010_mappings_author_index.sql")),
        M::up(include_str!("../migrations/0011_hydrus_staging.sql")),
        M::up(include_str!("../migrations/0012_tags_subtag_index.sql")),
        M::up(include_str!("../migrations/0013_location_created_at.sql")),
        M::up(include_str!("../migrations/0014_tag_completion_counts.sql")),
        M::up(include_str!("../migrations/0015_mapping_pull_cursor.sql")),
        M::up(include_str!(
            "../migrations/0016_relation_graph_version.sql"
        )),
        M::up(include_str!("../migrations/0017_locations_path_index.sql")),
        M::up(include_str!("../migrations/0018_tag_namespace_counts.sql")),
        M::up(include_str!(
            "../migrations/0019_tags_subtag_nocase_index.sql"
        )),
        M::up(include_str!("../migrations/0020_tool_provenance.sql")),
        M::up(include_str!("../migrations/0021_trust_score_version.sql")),
        M::up(include_str!(
            "../migrations/0022_relation_graph_version_local_mappings.sql"
        )),
        M::up(include_str!(
            "../migrations/0023_mappings_authored_covering_index.sql"
        )),
        M::up(include_str!(
            "../migrations/0024_relation_graph_version_reguard_local_mappings.sql"
        )),
        M::up(include_str!(
            "../migrations/0025_mappings_authored_covering_index_status.sql"
        )),
        M::up(include_str!("../migrations/0026_mapping_supporters.sql")),
        M::up(include_str!(
            "../migrations/0027_supporter_trust_triggers.sql"
        )),
        M::up(include_str!("../migrations/0028_mapping_rejections.sql")),
        M::up(include_str!("../migrations/0029_contributor_identity.sql")),
        M::up(include_str!("../migrations/0030_pivot_simple.sql")),
        M::up_with_hook(
            include_str!("../migrations/0031_recanonicalize_tags.sql"),
            |tx: &rusqlite::Transaction| -> HookResult { recanonicalize_tags(tx) },
        ),
        M::up(include_str!(
            "../migrations/0032_mappings_covering_index.sql"
        )),
        M::up(include_str!("../migrations/0033_domain_pull_state.sql")),
        M::up(include_str!(
            "../migrations/0034_mapping_domain_provenance.sql"
        )),
        M::up(include_str!("../migrations/0035_sha256_incremental.sql")),
        M::up(include_str!("../migrations/0036_tag_origin.sql")),
        M::up(include_str!(
            "../migrations/0037_service_store_generation.sql"
        )),
        M::up(include_str!("../migrations/0038_plugin_settings.sql")),
        M::up(include_str!("../migrations/0039_tag_sessions.sql")),
        M::up(include_str!("../migrations/0040_known_urls.sql")),
        M::up(include_str!("../migrations/0041_file_notes.sql")),
        M::up(include_str!("../migrations/0042_saved_searches.sql")),
        M::up(include_str!("../migrations/0043_push_ledger.sql")),
        M::up(include_str!(
            "../migrations/0044_one_present_content_per_path.sql"
        )),
    ])
});

/// Emit a `recanonicalize_tags` progress tick every this many scanned rows.
/// Migration 0031 rewrites every `tags` row on an old database, which can run
/// for a while on a large tag table; a boundary tick keeps it visible in the
/// log instead of looking hung between the start and done lines.
const RECANONICALIZE_PROGRESS_EVERY: u64 = 50_000;

/// True when `done` lands on a progress-log boundary: every `every` rows,
/// never on `0`. Pure so the boundary cadence is unit-testable. Mirrors
/// `is_session_write_progress_tick` in `crates/daemon/src/plugins.rs`.
fn is_migration_progress_tick(done: u64, every: u64) -> bool {
    every > 0 && done > 0 && done % every == 0
}

/// Re-canonicalize every `tags` row by round-tripping through [`Tag`]'s
/// parse → Display cycle. Rows already in canonical form (the overwhelming
/// majority on any database written by a correct build) are skipped without
/// touching the database. Non-canonical rows are either updated in place (no
/// collision with an existing canonical row) or merged into the canonical row
/// (collision case: mappings, staged_mappings, siblings, and parents are
/// re-pointed and the duplicate tag row is deleted).
///
/// After any row is changed, both count tables are rebuilt deterministically
/// so triggers that fired during the merge do not leave stale counts.
///
/// Called as the hook for migration 0031.
fn recanonicalize_tags(tx: &rusqlite::Transaction) -> HookResult {
    let started = Instant::now();
    // Collect all tag rows first so we can mutate freely without holding an
    // open statement borrow.
    let rows: Vec<(i64, String, String)> = {
        let mut stmt = tx.prepare("SELECT id, namespace, subtag FROM tags")?;
        let iter = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        iter.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let scanned = rows.len();
    tracing::info!(
        target: "db",
        rows = scanned as u64,
        "migration 0031: tag recanonicalization started"
    );

    let mut any_changed = false;

    for (i, (old_id, namespace, subtag)) in rows.into_iter().enumerate() {
        let done = (i + 1) as u64;
        if is_migration_progress_tick(done, RECANONICALIZE_PROGRESS_EVERY) {
            tracing::info!(
                target: "db",
                done,
                total = scanned as u64,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "migration 0031: tag recanonicalization progress"
            );
        }
        // Compute canonical (namespace, subtag) via parse∘Display.
        let stored = Tag {
            namespace: namespace.clone(),
            subtag: subtag.clone(),
        };
        let canon = match Tag::parse(&stored.to_string()) {
            Ok(t) => t,
            // Unparseable stored pair: leave it alone, nothing we can do.
            Err(_) => continue,
        };
        if canon.namespace == namespace && canon.subtag == subtag {
            // Already canonical — the common case for real data.
            continue;
        }

        any_changed = true;

        // Check whether the canonical row already exists.
        let existing_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM tags WHERE namespace = ?1 AND subtag = ?2",
                params![canon.namespace, canon.subtag],
                |r| r.get(0),
            )
            .optional()?;

        match existing_id {
            None => {
                // No collision: rename the row in place.
                tx.execute(
                    "UPDATE tags SET namespace = ?1, subtag = ?2 WHERE id = ?3",
                    params![canon.namespace, canon.subtag, old_id],
                )?;
            }
            Some(new_id) => {
                // Collision: merge old_id into new_id, then delete old_id.

                // mappings: UNIQUE(file_id, tag_id, service_id)
                tx.execute(
                    "UPDATE OR IGNORE mappings SET tag_id = ?1 WHERE tag_id = ?2",
                    params![new_id, old_id],
                )?;
                tx.execute("DELETE FROM mappings WHERE tag_id = ?1", params![old_id])?;

                // staged_mappings: UNIQUE(sha256, tag_id, service_id)
                tx.execute(
                    "UPDATE OR IGNORE staged_mappings SET tag_id = ?1 WHERE tag_id = ?2",
                    params![new_id, old_id],
                )?;
                tx.execute(
                    "DELETE FROM staged_mappings WHERE tag_id = ?1",
                    params![old_id],
                )?;

                // tag_siblings: UNIQUE(bad_tag_id, service_id)
                tx.execute(
                    "UPDATE OR IGNORE tag_siblings SET bad_tag_id = ?1 WHERE bad_tag_id = ?2",
                    params![new_id, old_id],
                )?;
                tx.execute(
                    "UPDATE OR IGNORE tag_siblings SET ideal_tag_id = ?1 \
                     WHERE ideal_tag_id = ?2",
                    params![new_id, old_id],
                )?;
                // Remove any remaining rows still referencing old_id (those
                // that could not be moved due to UNIQUE conflicts).
                tx.execute(
                    "DELETE FROM tag_siblings \
                     WHERE bad_tag_id = ?1 OR ideal_tag_id = ?1",
                    params![old_id],
                )?;

                // tag_parents: UNIQUE(child_tag_id, parent_tag_id, service_id)
                tx.execute(
                    "UPDATE OR IGNORE tag_parents \
                     SET child_tag_id = ?1 WHERE child_tag_id = ?2",
                    params![new_id, old_id],
                )?;
                tx.execute(
                    "UPDATE OR IGNORE tag_parents \
                     SET parent_tag_id = ?1 WHERE parent_tag_id = ?2",
                    params![new_id, old_id],
                )?;
                tx.execute(
                    "DELETE FROM tag_parents \
                     WHERE child_tag_id = ?1 OR parent_tag_id = ?1",
                    params![old_id],
                )?;

                // Finally remove the non-canonical tag row itself.
                tx.execute("DELETE FROM tags WHERE id = ?1", params![old_id])?;
            }
        }
    }

    // Rebuild count tables deterministically when anything changed.
    // (Triggers fired during the merge may have left counts in an
    // intermediate state; a full rebuild is the safe reset.)
    if any_changed {
        tx.execute_batch(
            "DELETE FROM tag_completion_counts;
             INSERT INTO tag_completion_counts (tag_id, current_count)
             SELECT tag_id, COUNT(*)
             FROM mappings
             WHERE status = 'current'
             GROUP BY tag_id;
             DELETE FROM tag_namespace_counts;
             INSERT INTO tag_namespace_counts (namespace, tag_count)
             SELECT t.namespace, COUNT(*)
             FROM tags t
             JOIN tag_completion_counts c ON c.tag_id = t.id
             WHERE t.namespace <> ''
             GROUP BY t.namespace;",
        )?;
    }

    tracing::info!(
        target: "db",
        rows = scanned as u64,
        any_changed,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "migration 0031: tag recanonicalization complete",
    );
    Ok(())
}

/// A shared, invalidatable cache of the merged relation graph. Wrapping it in an
/// `Arc` lets several read-only connections point at the **same** cache so the
/// ~600MB graph is built once, not once per connection — the dominant cold-start
/// cost when the library holds >1M tags (#70). Connections opened without a
/// shared cache each get a fresh, private one.
pub type SharedRelationCache = Arc<RelationCacheShared>;

/// The shared relation cache: the store of built graphs, plus a small
/// rebuild-status cell kept **outside** the store mutex. A rebuild holds the
/// store lock for its whole duration (tens of seconds cold), so anything that
/// wants to report "a rebuild is in flight" — the daemon's `/api/health` — must
/// be able to read the status without contending for that lock.
#[derive(Default)]
pub struct RelationCacheShared {
    store: std::sync::Mutex<RelationCacheStore>,
    rebuild: std::sync::Mutex<RelationRebuildState>,
}

impl RelationCacheShared {
    /// Snapshot of the in-flight rebuild, if any. Cheap: a brief lock on the
    /// status cell, never on the store.
    #[must_use]
    pub fn rebuild_status(&self) -> RelationRebuildStatus {
        let st = self.rebuild.lock().unwrap_or_else(|e| e.into_inner());
        RelationRebuildStatus {
            phase: st.phase,
            elapsed: st.started.map(|t| t.elapsed()),
        }
    }
}

/// Which step of a relation-graph rebuild is in flight. Mirrors the daemon's
/// startup warmup phases: the same two steps run whenever a search finds the
/// cached graph stale (every mapping write bumps `relation_graph_version`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RelationRebuildPhase {
    /// No rebuild running.
    #[default]
    Idle,
    /// Merging sibling/parent edges into the graph.
    Graph,
    /// Graph built; building the completion overlay.
    Completion,
}

/// Snapshot returned by [`RelationCacheShared::rebuild_status`]. `Default` is
/// the idle snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelationRebuildStatus {
    /// Step in flight; `Idle` when no rebuild is running.
    pub phase: RelationRebuildPhase,
    /// Time since the rebuild began; `None` while idle.
    pub elapsed: Option<std::time::Duration>,
}

#[derive(Default)]
struct RelationRebuildState {
    phase: RelationRebuildPhase,
    started: Option<Instant>,
}

/// Drives [`RelationRebuildState`] for the duration of one rebuild. Resets to
/// idle on drop, so an error mid-build never leaves a phantom "rebuilding"
/// reported forever.
struct RelationRebuildGuard<'a> {
    cache: &'a RelationCacheShared,
}

impl<'a> RelationRebuildGuard<'a> {
    fn begin(cache: &'a RelationCacheShared) -> Self {
        let mut st = cache.rebuild.lock().unwrap_or_else(|e| e.into_inner());
        // One rebuild at a time: the caller holds the store lock from `begin`
        // to drop, so a second guard can only mean that invariant broke and
        // this reset-on-drop would clobber the outer status.
        debug_assert_eq!(st.phase, RelationRebuildPhase::Idle, "nested rebuild");
        st.phase = RelationRebuildPhase::Graph;
        st.started = Some(Instant::now());
        drop(st);
        Self { cache }
    }

    fn completion(&self) {
        let mut st = self.cache.rebuild.lock().unwrap_or_else(|e| e.into_inner());
        st.phase = RelationRebuildPhase::Completion;
    }
}

impl Drop for RelationRebuildGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.cache.rebuild.lock().unwrap_or_else(|e| e.into_inner());
        *st = RelationRebuildState::default();
    }
}

/// Maximum number of distinct service-set graphs kept in one
/// [`RelationCacheStore`] before the oldest is evicted. Keeps a `Merged` and a
/// `LocalOnly` graph (plus a couple of ad-hoc scopes) resident at once without
/// growing unbounded.
const RELATION_CACHE_CAP: usize = 4;

/// Thread-safe handle for interrupting the SQL statement currently running on
/// a [`Db`] connection. The handle does not borrow the connection, so an async
/// caller can keep it outside the mutex that guards `Db` and signal a blocking
/// query when the request that owns it is dropped.
///
/// The handle is connection-scoped, not request-scoped: callers sharing a
/// connection must coordinate ownership so a late interrupt cannot land on a
/// later request. The daemon's tag lane provides that coordination.
pub struct DbInterruptHandle {
    inner: rusqlite::InterruptHandle,
}

impl DbInterruptHandle {
    /// Interrupt the statement currently executing on the associated
    /// connection. Calling this while no statement is running is a no-op.
    ///
    /// SQLite reports the interrupted statement as `SQLITE_INTERRUPT`; this
    /// method does not wait for that statement to observe the interrupt.
    pub fn interrupt(&self) {
        self.inner.interrupt();
    }
}

struct ProgressHandlerGuard<'a>(&'a Connection);

impl Drop for ProgressHandlerGuard<'_> {
    fn drop(&mut self) {
        self.0.progress_handler(0, None::<fn() -> bool>);
    }
}

/// `PRAGMA journal_size_limit` for the writer connection: 64 MB (#232).
///
/// A completed checkpoint truncates `naiad.db-wal` back under this limit, so
/// the file stops sitting at its historical high-water mark. The daemon's WAL
/// backstop uses the same value as its "worth checkpointing" threshold.
pub const WAL_SIZE_LIMIT: i64 = 64 * 1024 * 1024;

/// Result of one `PRAGMA wal_checkpoint(TRUNCATE)` on the writer (#232;
/// mirrors the sidecar's `WalCheckpoint` from #231).
#[derive(Debug, Clone, Copy)]
pub struct WalCheckpoint {
    /// True when a reader's snapshot blocked the checkpoint from completing —
    /// the WAL was not (fully) truncated. Persistent `busy` across passes is
    /// the visible symptom of checkpoint starvation.
    pub busy: bool,
    /// Total frames in the WAL at checkpoint time.
    pub log_frames: i64,
    /// Frames successfully copied back into the main database file.
    pub checkpointed_frames: i64,
}

/// A handle to the Naiad library database.
pub struct Db {
    conn: Connection,
    /// Cached relation graphs keyed by (relation_graph_version, services).
    /// Interior mutability keeps read methods `&self`; `Db` stays `Send` for
    /// the daemon's `Arc<Mutex<Db>>`. Shared across the read pool + tag lane via
    /// [`Db::open_readonly_with_cache`] so each scope's graph is built once (#70).
    relation_cache: SharedRelationCache,
}

/// Holds several built relation graphs so distinct service scopes (e.g.
/// `Merged` and `LocalOnly`) coexist instead of evicting each other from a
/// single slot.
///
/// Each [`RelationCache`] entry stamps the `relation_graph_version` it was
/// built against; [`Db::relation_graph`] checks a looked-up entry's stamp
/// rather than clearing the whole store.
#[derive(Default)]
pub struct RelationCacheStore {
    entries: Vec<RelationCache>,
}

/// One built relation graph plus the service-set it was built for and the
/// relation version stamp it is valid against.
struct RelationCache {
    services: Vec<i64>,
    relation_version: i64,
    graph: Arc<RelationGraph>,
    completion: Arc<RelationCompletion>,
}

/// An in-process cache mapping [`Tag`] values to their interned row id in the
/// `tags` table.
///
/// Allocate one per import and pass `&mut cache` into each batch write method.
/// Tags are stable once written — the same `(namespace, subtag)` pair always
/// maps to the same `id` row — so a cache that outlives individual transaction
/// batches is correct for the lifetime of one import. Batch methods merge
/// newly interned ids into the cache only after their transaction commits, so
/// a cache that survives a failed (rolled-back) batch never holds ids of rows
/// that no longer exist. Drop it when the import finishes to release memory.
///
/// The inner map key is `(namespace, subtag)` rather than [`Tag`] directly
/// because [`Tag`] does not implement [`std::hash::Hash`].
#[derive(Default)]
pub struct TagCache(HashMap<(String, String), i64>);

impl TagCache {
    /// Create an empty cache.
    pub fn new() -> Self {
        Self::default()
    }
}

/// A network-backed tag service the client subscribes to: a `scope = 'shared'`
/// row bound to the repository `url` it pulls from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedService {
    pub id: i64,
    pub name: String,
    pub url: String,
}

/// A detached shared service: unsubscribed (URL cleared) but keeping every tag
/// it contributed — the non-purge removal path. `kept_mappings` is the number
/// of mapping rows it still contributes to reads (#240).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedService {
    pub id: i64,
    pub name: String,
    pub kept_mappings: u64,
}

/// Which relation table an edge came from. The read-side counterpart to
/// netproto's `RelKind` (db does not depend on netproto).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    /// A sibling/alias edge: `from` (bad) aliases to `to` (ideal).
    Sibling,
    /// A parent/implication edge: `from` (child) implies `to` (parent).
    Parent,
}

impl EdgeKind {
    /// The lowercase wire/display name (`"sibling"` / `"parent"`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeKind::Sibling => "sibling",
            EdgeKind::Parent => "parent",
        }
    }
}

/// One stored relation edge with provenance, for the `relation list` read path.
/// `author` is the submitter's public-key hex for pulled edges, `None` for
/// locally-created ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationEdgeRow {
    pub kind: EdgeKind,
    pub from: Tag,
    pub to: Tag,
    pub service: String,
    pub author: Option<String>,
}

/// Per-service relation summary for the `relation status` read path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceRelationStatus {
    pub service: String,
    pub siblings: u64,
    pub parents: u64,
    /// Unix-seconds of the last relation pull, or `None` if never pulled.
    pub last_pull: Option<i64>,
}

/// Outcome of merging a pulled snapshot into a shared service.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MergeStats {
    /// Owned files that appeared in the snapshot (tags were applied to them).
    pub matched_files: u64,
    /// Mapping rows present in the service after the (authoritative) merge.
    pub mappings: u64,
}

/// Sub-phase within a file-scoped merge: pass-1 interning vs pass-2 writing.
/// Passed to the optional [`MergeProgress`] callback so the label can say which
/// phase is running (interning is typically short; writing is the dominant cost).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeSub {
    /// Pass 1 — resolving file ids and interning tag ids.
    Interning,
    /// Pass 2 — diffing current vs new and applying inserts/deletes.
    Writing,
}

/// Progress snapshot delivered to the optional callback on
/// [`Db::merge_pulled_mappings_for_files_in_domain_with_progress`] and related
/// calls. Emitted every [`APPLY_PROGRESS_STRIDE`] files and once unconditionally
/// at the end of each pass. Cheap to construct; all fields are `Copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeProgress {
    /// Files processed so far in the current pass.
    pub files_done: u64,
    /// Total files in this leg (`hashes.len()`).
    pub files_total: u64,
    /// Running mapping count (`stats.mappings`) as of this tick.
    pub mappings: u64,
    /// Which pass is reporting.
    pub sub: MergeSub,
}

/// Progress callback stride — emit one progress tick every this many files plus
/// one unconditional final tick. Tuned at 4.5 M tags / 71 k files ≈ 118 files/s
/// → a tick roughly every 4 s; 139 ticks total for the incident workload.
/// Not load-bearing: change freely, test with a smaller override via the
/// `_stride` seam.
pub const APPLY_PROGRESS_STRIDE: usize = 512;

/// Wall-clock floor for apply-progress ticks (#280 §5.4). A tick fires on the
/// `APPLY_PROGRESS_STRIDE` boundary OR when this long has elapsed since the last
/// tick, so a leg crawling on a slow disk still reports at least this often.
/// Not load-bearing: change freely; tests override it via the `_stride` seam.
pub const APPLY_TICK_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Pass-2 commit cadence for the file-scoped pull merge (#280 §5.1). Commit +
/// reopen the write transaction every this many files so the WAL is reclaimed
/// between chunks and a crash leaves a durable committed prefix. A power of two
/// and a clean multiple of `APPLY_PROGRESS_STRIDE`. Not load-bearing.
pub const APPLY_COMMIT_CHUNK: usize = 4096;

/// Page cache raised for the duration of a bulk file-scoped merge (#280 §5.2):
/// 256 MiB (negative = KiB, per SQLite). Keeps the mappings/index working set
/// resident so inserts stop random-reading off a spinning disk. Temporary —
/// restored on merge return by `CacheSizeGuard`.
const APPLY_MERGE_CACHE_SIZE: i64 = -262144;

/// RAII guard that raises SQLite's page cache for the duration of a bulk merge
/// and restores the previous value on drop — including on error/unwind (#280
/// §5.2). The writer is a single long-lived connection, so the restore is
/// mandatory or the larger cache would leak into every later operation.
struct CacheSizeGuard<'c> {
    conn: &'c rusqlite::Connection,
    prev: i64,
}

impl<'c> CacheSizeGuard<'c> {
    /// Record the current `cache_size`, then set it to `kib_negative`.
    fn raise(conn: &'c rusqlite::Connection, kib_negative: i64) -> rusqlite::Result<Self> {
        let prev: i64 = conn.query_row("PRAGMA cache_size", [], |r| r.get(0))?;
        conn.pragma_update(None, "cache_size", kib_negative)?;
        Ok(Self { conn, prev })
    }
}

impl Drop for CacheSizeGuard<'_> {
    fn drop(&mut self) {
        // A failed restore must not mask the merge's own result (#280 §11.5);
        // warn rather than panic — the next merge's guard re-reads and restores.
        if let Err(e) = self.conn.pragma_update(None, "cache_size", self.prev) {
            tracing::warn!(
                target: "db",
                error = %e,
                prev = self.prev,
                "failed to restore cache_size after merge"
            );
        }
    }
}

/// Outcome of merging a pulled relation graph into a shared service.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RelationMergeStats {
    /// Sibling edges present in the service after the (authoritative) merge.
    pub siblings: u64,
    /// Parent edges present in the service after the merge.
    pub parents: u64,
}

/// One incremental relation edge to merge into a service's staging mirror. The
/// db-native counterpart to netproto's `DeltaEdge` (db does not depend on
/// netproto); the daemon converts wire edges into these, skipping unparseable
/// tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaEdgeInput {
    pub kind: EdgeKind,
    pub from: Tag,
    pub to: Tag,
    pub author: String,
    /// True for a tombstone (`status = 'deleted'` on the wire).
    pub deleted: bool,
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MappingDeltaStatus {
    Current,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappingDeltaInput {
    pub hash: Hash,
    pub tag: Tag,
    pub status: MappingDeltaStatus,
    pub seq: u64,
    /// Asserted generation origin (ADR 0026); `None` = manual. Set on INSERT of a
    /// `Current` row only — never in a conflict update (perf rule).
    pub origin: Option<String>,
}

/// `mappings.domains` bit for the native BLAKE3 domain (migration 0034).
///
/// Also the value carried by local, non-pulled rows: they have no hash domain,
/// and the mask only ever needs to be non-zero for them so that the
/// mask-reaches-zero delete in the pull path can never reach a local row.
pub const DOMAIN_BIT_BLAKE3: i64 = 1;
/// `mappings.domains` bit for the SHA-256 interop domain (migration 0034).
pub const DOMAIN_BIT_SHA256: i64 = 2;

/// The `mappings.domains` bit for a wire domain spelling.
///
/// Unknown spellings map to [`DOMAIN_BIT_BLAKE3`]. A repo can only reach this
/// with a domain the client does not implement, in which case treating its rows
/// as native is the conservative choice: they merge into the domain whose merge
/// path is authoritative for everything the client owns, so they are still
/// reaped by a later pull rather than stranded under a bit nothing clears.
#[must_use]
pub const fn domain_bit(domain: &str) -> i64 {
    // `match` on &str is not const; compare bytes instead.
    if matches!(domain.as_bytes(), b"sha256") {
        DOMAIN_BIT_SHA256
    } else {
        DOMAIN_BIT_BLAKE3
    }
}

/// Which services a display/search read draws from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadScope {
    /// All services, highest priority first (the default).
    Merged,
    /// The local service only (the `--local-only` toggle).
    LocalOnly,
}

/// Whether a search applies tag-relation inference (siblings/parents) or matches
/// literally. `Raw` is the power-user `--raw` mode: it skips relation expansion
/// entirely (and the edge reads that feed it), matching only stored tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expansion {
    /// Apply sibling (alias) and parent (implication) relations (the default).
    Expanded,
    /// Match stored tags literally — no relation inference.
    Raw,
}

/// Token match strategy for tag completion. v1 always uses `Prefix`; `Substring`
/// is wired for the #32 settings toggle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionMode {
    Prefix,
    Substring,
}

/// A tag completion candidate: the tag and how many current mappings use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagSuggestion {
    pub namespace: String,
    pub subtag: String,
    pub count: i64,
    /// Pre-formatted full tag form of the alias that surfaced this canonical
    /// (e.g. `"character:badtag"`, bare `"badtag"` if unnamespaced);
    /// display-only; set ONLY on step-4 injected rows, never on direct
    /// (step 1) or ideal-name (step 3) matches.
    pub alias_source: Option<String>,
}

/// Bounded relation-completion overlay, cached alongside the relation graph
/// (keyed by `relation_graph_version` + `services`). Sized by the sibling-edge
/// count, not the full `tags` table: only relation-involved ids appear. Rebuilt
/// only when the relation version bumps (every write bumps it in this schema),
/// so its merged counts stay fresh without a per-keystroke recount.
#[derive(Debug, Default)]
pub struct RelationCompletion {
    /// Every bad (aliased) tag id -> its canonical terminal id.
    alias_to_canonical: HashMap<i64, i64>,
    /// Canonical id -> merged effective count (raw(canon) + Σ raw(aliases)).
    /// Present only for canonical ids with >= 1 alias and a positive merged sum.
    merged: HashMap<i64, i64>,
    /// (canonical id, alias tag) for every bad alias — for in-memory fragment
    /// matching of alias spellings.
    alias_names: Vec<(i64, Tag)>,
    /// (canonical id, ideal tag) for every positive-merged canonical ideal —
    /// for in-memory fragment matching / injection of ideal spellings.
    ideal_names: Vec<(i64, Tag)>,
}

impl RelationCompletion {
    /// True when there are no sibling relations at all (the plain indexed scan
    /// is then already exactly right — no merge work needed).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.alias_to_canonical.is_empty()
    }

    /// The canonical id a bad alias id collapses to, if `tag_id` is an alias.
    #[must_use]
    pub fn canonical_of(&self, tag_id: i64) -> Option<i64> {
        self.alias_to_canonical.get(&tag_id).copied()
    }

    /// The merged effective count for a canonical id, if it has aliases and a
    /// positive merged sum.
    #[must_use]
    pub fn merged_count(&self, canonical_id: i64) -> Option<i64> {
        self.merged.get(&canonical_id).copied()
    }

    /// (canonical id, alias tag) pairs for fragment-matching alias spellings.
    pub fn alias_names_iter(&self) -> impl Iterator<Item = (i64, &Tag)> {
        self.alias_names.iter().map(|(c, t)| (*c, t))
    }

    /// (canonical id, ideal tag) pairs for fragment-matching ideal spellings.
    pub fn ideal_names_iter(&self) -> impl Iterator<Item = (i64, &Tag)> {
        self.ideal_names.iter().map(|(c, t)| (*c, t))
    }

    /// The ideal tag name for a positive-merged canonical id, if known.
    #[must_use]
    pub fn ideal_name(&self, canonical_id: i64) -> Option<&Tag> {
        self.ideal_names
            .iter()
            .find(|(c, _)| *c == canonical_id)
            .map(|(_, t)| t)
    }
}

/// A namespace completion candidate: the namespace and how many distinct tags it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceSuggestion {
    pub namespace: String,
    pub tag_count: i64,
}

/// What a [`BlockRule`] targets. `Tag` and `TagPattern` match the tag text;
/// `Author` matches the submitter's public-key hex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    /// An exact `namespace:subtag`.
    Tag,
    /// A glob over tag text (the query parser's `TagPattern` grammar).
    TagPattern,
    /// A 64-char Ed25519 public-key hex.
    Author,
}

impl BlockKind {
    /// The lowercase wire/storage name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            BlockKind::Tag => "tag",
            BlockKind::TagPattern => "tag_pattern",
            BlockKind::Author => "author",
        }
    }

    /// Parse a stored/wire kind string.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for an unrecognized kind.
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "tag" => Ok(BlockKind::Tag),
            "tag_pattern" => Ok(BlockKind::TagPattern),
            "author" => Ok(BlockKind::Author),
            other => Err(Error::Invalid(format!("unknown block kind {other:?}"))),
        }
    }
}

/// One saved search from the nav-rail (migration 0042).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSearch {
    pub id: i64,
    pub name: String,
    pub query: String,
}

/// One stored block rule. `id` is shown by `block list` and used by
/// `block remove`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockRule {
    pub id: i64,
    pub kind: BlockKind,
    pub target: String,
    pub note: Option<String>,
    pub created_at: i64,
}

/// One stored mapping rejection (ADR 0006 fourth suppression kind).
/// Returned by [`Db::list_rejections`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub service_id: i64,
    /// Display name of the shared service.
    pub service: String,
    pub file_id: i64,
    pub tag_id: i64,
    /// Canonical text of the rejected tag.
    pub tag: String,
    pub note: Option<String>,
    pub created_at: i64,
    /// Blake3 hex hash of the rejected file (`files.blake3`).
    pub hash: String,
}

/// Contributor identity for one shared service.
/// `repo_anchor` is `None` until first resolved.
/// Returned by [`Db::contributor_identity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributorIdentity {
    pub repo_anchor: Option<String>,
}

/// Select the relation graph a single predicate evaluates against: the merged
/// graph for `Expanded`, or an empty graph for `Exact` (the per-term `=`
/// operator), which makes `match_set`/wildcard matching degenerate to a literal
/// match.
fn pick<'a>(
    mode: MatchMode,
    merged: &'a RelationGraph,
    empty: &'a RelationGraph,
) -> &'a RelationGraph {
    match mode {
        MatchMode::Expanded => merged,
        MatchMode::Exact => empty,
    }
}

/// A per-read view of the block list: precomputed suppressed tag ids (exact +
/// pattern, resolved against the current tag dictionary), plus the set of all
/// local service ids. Rebuilt on each read so rule edits take effect
/// immediately. The `!local_service_ids.contains(service_id)` check is the
/// local-exempt rule (ADR 0006): a user's own tags are never suppressed,
/// regardless of which local service they were mapped on.
struct BlockMatcher {
    suppressed_tag_ids: HashSet<i64>,
    local_service_ids: HashSet<i64>,
}

impl BlockMatcher {
    /// Whether a mapping row `(tag_id, service_id)` should be hidden.
    fn is_suppressed(&self, tag_id: i64, service_id: i64) -> bool {
        !self.local_service_ids.contains(&service_id) && self.suppressed_tag_ids.contains(&tag_id)
    }
}

/// Per-read set of rejected mappings. Rebuilt each read so a reject/undo takes
/// effect immediately (same discipline as [`BlockMatcher`]). Local mappings are
/// never rejected — a user's own tag is deleted directly, not rejected (ADR 0006
/// local-exempt rule); rejections are keyed by a *shared* service anyway, so a
/// local-service row can never appear here.
///
/// Wired into [`Db::display_tags_of`], [`Db::display_tags_detailed`], and
/// effective-expansion [`Db::search`] (ADR 0020 §6). Raw paths never build this.
pub(crate) struct RejectMatcher {
    rejected: HashSet<(i64, i64, i64)>, // (service_id, file_id, tag_id)
}

impl RejectMatcher {
    /// True when the `(service_id, file_id, tag_id)` triple was explicitly
    /// rejected by the user (ADR 0020 §6).
    pub(crate) fn is_rejected(&self, service_id: i64, file_id: i64, tag_id: i64) -> bool {
        self.rejected.contains(&(service_id, file_id, tag_id))
    }
}

/// Single shared display predicate (spec §5).
///
/// Returns `true` when the mapping `(service_id, file_id, tag_id)` should be
/// shown on any display surface:
///
/// - Rejected mappings (present in `mapping_rejections`) are hidden.
/// - Suppressed tags (matched by a block rule for a non-local service) are hidden.
/// - All other mappings — including local-service mappings, which are exempt from
///   both block rules and rejections — are visible.
///
/// `reject` is `None` on raw-search paths (spec §7): rejection filtering is
/// intentionally bypassed so the caller sees the raw database contents.
#[inline]
fn tag_visible(
    blocks: &BlockMatcher,
    reject: Option<&RejectMatcher>,
    service_id: i64,
    file_id: i64,
    tag_id: i64,
) -> bool {
    reject.is_none_or(|rj| !rj.is_rejected(service_id, file_id, tag_id))
        && !blocks.is_suppressed(tag_id, service_id)
}

/// Which of *this client's* services supply an effective display tag. A
/// read-time attribution ("presence"), never stored on a mapping: a tag that
/// exists only via a relation is attributed to the service(s) of the raw tag(s)
/// that produced it. This is unrelated to a tag's generation `origin` (the tool
/// that made it — see ADR 0026); it records *whose* services carry it now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagPresence {
    /// Mapped only on the local service.
    Local,
    /// Mapped only on one or more pulled (shared) services.
    Pulled,
    /// Mapped on the local service and at least one pulled service.
    Both,
}

/// An effective tag with its presence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagWithPresence {
    pub tag: Tag,
    pub presence: TagPresence,
}

/// An effective (display) tag with presence and the shared (pulled) services
/// that supply it for this file. `services` lists the display names of every
/// shared service whose current mapping contributes the tag; it is empty when
/// `presence == Local`. Used by the ghost-reject flow to call `rejectTag` once
/// per service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagDetail {
    pub tag: Tag,
    pub presence: TagPresence,
    /// Shared service display names carrying this tag (deduplicated, sorted).
    pub services: Vec<String>,
    /// True iff this tag (after canonicalization) has any alias, parent, or
    /// child. Drives the detail-chip relations glyph; set from the
    /// already-loaded graph with no extra query.
    pub relations: bool,
    /// Generation source (ADR 0026): the tool that produced this tag, from the
    /// pulled mapping's `origin_id → origins.name`. `None` = manual/local. Purely
    /// display metadata — asserted, not proven; never read by trust logic.
    pub origin: Option<String>,
    /// Shared-service display names this file's tag has already been pushed to
    /// (#292), sorted by name. Empty = not pushed. Sourced from
    /// [`Db::pushed_repos_for_file`] and folded raw→canonical exactly as
    /// `origin` is, because `mappings` (and therefore the ledger) key on raw
    /// interned tag ids.
    pub pushed: Vec<String>,
}

/// One pushable mapping row: a (file, tag) pair, the local service that wins
/// the provenance race for it, and whether it is already in the ledger for the
/// repo the caller asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushRow {
    pub file_id: i64,
    pub tag_id: i64,
    /// The local service supplying this pair, resolved `priority DESC, id ASC`
    /// — the SAME order `origin_of_local_mapping` resolves, so this service's
    /// `origin` is exactly what the submission will carry.
    pub service_id: i64,
    /// True when `pushed_mappings` already has an `op='add'` row for
    /// (repo_service_id, file_id, tag_id).
    pub pushed: bool,
}

/// A local (`scope = 'local'`) tag service: where this client's own tags live.
/// `origin` is the generation source stamped on everything it supplies
/// (ADR 0026); `None` = manual, the "my tags" case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalService {
    pub id: i64,
    pub name: String,
    pub origin: Option<String>,
}

/// One literal stored mapping row for a file: the tag, the display name of the
/// service storing it, and the row status. The raw provenance view reads these;
/// unlike [`TagDetail`] there is no relation resolution and no status/service
/// filtering — a tag stored by N services yields N rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawMappingRow {
    pub tag: Tag,
    /// Display name of the service holding this mapping (local or shared).
    pub service: String,
    /// Literal mapping status, e.g. `current` or `deleted`.
    pub status: String,
}

/// One related tag with its count. Count semantics depend on the section (see
/// [`TagRelations`]): alias rows carry their own raw mapping count, parent/child
/// rows carry the merged display count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationTag {
    pub tag: Tag,
    /// In the **aliases** section: this spelling's own raw `tag_completion_counts`
    /// value (0 when the spelling is never used directly — the common case; the
    /// UI hides a 0). In the **parents/children** sections: the merged display
    /// count (raw of the canonical plus the sum of raw counts for all its
    /// aliases), falling back to the canonical's raw value, or 0 if unmapped.
    pub count: i64,
}

/// One capped section of the relations popover (aliases / parents / children).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RelationSection {
    /// At most `cap` rows, ranked count desc then name.
    pub items: Vec<RelationTag>,
    /// Uncapped (pre-cap) count; the client's "… N more" is `total - items.len()`.
    pub total: usize,
}

/// The relations of one tag for the detail popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagRelations {
    /// The canonical tag the query resolves to.
    pub canonical: Tag,
    /// Merged display count for the canonical tag: raw(canonical) plus the sum
    /// of raw counts for all its aliases. Consistent with what tag completions
    /// show; 0 if unmapped.
    pub count: i64,
    /// True iff the queried file carries the tag via an alias raw mapping.
    pub via_alias: bool,
    /// Alias tags (sibling preimage of the canonical): other names for the same
    /// concept. Each row carries its own raw mapping count (usually 0, hidden in
    /// the UI); `total` tells how many alternate spellings exist. Ranked count
    /// desc then name.
    pub aliases: RelationSection,
    /// Parent tags (implications fired by this tag), canonicalized and ranked by
    /// library-wide merged display count.
    pub parents: RelationSection,
    /// Child tags (tags that imply this one), canonicalized and ranked by
    /// library-wide merged display count.
    pub children: RelationSection,
}

impl Db {
    /// Return a thread-safe handle that can interrupt this connection's active
    /// SQLite statement without first acquiring the [`Db`] mutex.
    ///
    /// See [`DbInterruptHandle`] for the connection-ownership requirement.
    #[must_use]
    pub fn interrupt_handle(&self) -> DbInterruptHandle {
        DbInterruptHandle {
            inner: self.conn.get_interrupt_handle(),
        }
    }

    /// Run an operation with a connection-scoped cancellation predicate.
    ///
    /// SQLite polls `cancelled` every 1,000 virtual-machine instructions for
    /// every statement executed by `f`. Returning `true` aborts the statement
    /// with `SQLITE_INTERRUPT`. The progress handler is removed when `f`
    /// returns or unwinds, so later operations do not inherit the predicate.
    /// Call this only while the caller exclusively owns the connection.
    pub fn with_query_cancellation<T, C, F>(&self, cancelled: C, f: F) -> T
    where
        C: FnMut() -> bool + Send + 'static,
        F: FnOnce(&Self) -> T,
    {
        self.conn.progress_handler(1_000, Some(cancelled));
        let _guard = ProgressHandlerGuard(&self.conn);
        f(self)
    }

    /// Open (creating if absent) the database at `path` and apply migrations.
    ///
    /// # Errors
    /// Returns an error if the connection cannot be opened or migrations fail.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let newly_created = !path.exists();
        let conn = Connection::open(path)?;
        let db = Self::init(conn)?;
        tracing::info!(
            target: "db",
            path = %path.display(),
            newly_created,
            "database opened",
        );
        Ok(db)
    }

    /// Open an in-memory database (for tests) and apply migrations.
    ///
    /// # Errors
    /// Returns an error if migrations fail.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    /// Expose the raw `rusqlite::Connection` for test assertions (schema
    /// introspection via `pragma_table_info`, `sqlite_master` queries, etc.).
    /// Not available in production builds.
    #[cfg(test)]
    pub(crate) fn raw_conn_for_test(&self) -> &Connection {
        &self.conn
    }

    /// Execute arbitrary SQL in tests — schema sabotage for rollback proofs.
    /// Not available in production builds.
    ///
    /// # Errors
    /// Returns a database error if the SQL fails to execute.
    #[cfg(any(test, feature = "test-support"))]
    pub fn execute_batch_for_test(&self, sql: &str) -> crate::Result<()> {
        self.conn.execute_batch(sql).map_err(Into::into)
    }

    /// Open an existing database file **read-only**, for the daemon's read path.
    ///
    /// Because the library DB runs in WAL mode, a separate read-only connection
    /// can serve queries (`/file`, `/search`, `/tags`, …) concurrently while the
    /// writer connection holds a long write — e.g. a bulk Hydrus import — so the
    /// UI never freezes behind it. This never migrates or writes: the writer
    /// [`Db::open`] is the single source of schema truth and must run first.
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened read-only.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_readonly_with_cache(path, Db::new_relation_cache())
    }

    /// Like [`Db::open_readonly`], but the connection shares `cache` (the merged
    /// relation graph) with every other connection given the same `Arc`. The
    /// first cold reader builds the ~600MB graph while holding the cache lock;
    /// the rest block briefly then reuse the built `Arc` — so the daemon's read
    /// pool + tag lane pay the cold build once, not once per connection (#70).
    ///
    /// Create the shared cache with [`Db::new_relation_cache`].
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened read-only.
    pub fn open_readonly_with_cache(
        path: impl AsRef<Path>,
        cache: SharedRelationCache,
    ) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
        let path_ref = path.as_ref();
        let conn = Connection::open_with_flags(path_ref, flags)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // synchronous is a no-op on read-only connections but set it
        // consistently so if the connection is ever promoted it inherits the
        // same policy; cache_size and mmap_size apply equally to readers.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "cache_size", -32768i64)?;
        conn.pragma_update(None, "mmap_size", 268_435_456i64)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        tracing::debug!(target: "db", path = %path_ref.display(), "read-only pool connection opened");
        Ok(Self {
            conn,
            relation_cache: cache,
        })
    }

    /// Allocate a fresh, empty [`SharedRelationCache`] to hand to a group of
    /// [`Db::open_readonly_with_cache`] connections that should share one graph.
    #[must_use]
    pub fn new_relation_cache() -> SharedRelationCache {
        Arc::new(RelationCacheShared::default())
    }

    /// A handle on this connection's relation cache, for observing a rebuild
    /// in flight (see [`RelationCacheShared::rebuild_status`]) without going
    /// through the connection — the daemon reads the writer's this way, since
    /// locking the writer for a health probe would block behind the build.
    #[must_use]
    pub fn relation_cache_handle(&self) -> SharedRelationCache {
        Arc::clone(&self.relation_cache)
    }

    /// Run `PRAGMA wal_checkpoint(TRUNCATE)` on this connection (#232).
    ///
    /// Copies all WAL frames into the main database and truncates the WAL file
    /// (to `journal_size_limit`) when no reader holds a snapshot past them.
    /// Waits for in-flight readers up to the connection's `busy_timeout`; a
    /// reader that outlasts it yields `busy = true` (frames copied so far
    /// remain copied). The daemon's periodic backstop calls this on the writer
    /// when `naiad.db-wal` outgrows [`WAL_SIZE_LIMIT`].
    ///
    /// # Errors
    /// Returns an error if the PRAGMA itself fails (e.g. called on a read-only
    /// connection).
    pub fn checkpoint_wal(&self) -> Result<WalCheckpoint> {
        // Returns one row: (busy, log, checkpointed).
        let (busy, log_frames, checkpointed_frames): (i64, i64, i64) =
            self.conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
        Ok(WalCheckpoint {
            busy: busy != 0,
            log_frames,
            checkpointed_frames,
        })
    }

    fn init(mut conn: Connection) -> Result<Self> {
        // Sensible pragmas for a local single-writer app.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // synchronous=NORMAL: WAL crash recovery makes FULL redundant. A
        // power-loss can lose the last committed transaction if the WAL has
        // not yet been checkpointed, but WAL-mode recovery replays the WAL on
        // next open so the database is never left in an inconsistent state.
        // For a local library DB this is the right trade-off: the removed
        // per-commit fsync dominates import and tag-edit latency (same
        // reasoning applied in thumb_store.rs for the regenerable thumb cache).
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // cache_size: negative values are KiB. 32 MiB keeps the tag
        // dictionary, hot mapping pages, and recent search result sets in
        // memory across many queries without over-committing RAM on modest
        // hardware. A 100k-file library with a full tag set fits comfortably.
        conn.pragma_update(None, "cache_size", -32768i64)?;
        // mmap_size: map 256 MiB of the file into the process address space.
        // On reads SQLite normally copies pages from the OS page cache;
        // with mmap it references them directly, removing one memcpy per read
        // on 64-bit hosts (which all targets for this crate are).
        conn.pragma_update(None, "mmap_size", 268_435_456i64)?;
        // journal_size_limit: without it a checkpoint reuses the WAL file but
        // never shrinks it, so `naiad.db-wal` permanently sits at the largest
        // write burst it ever saw (#232). With the limit, a completed
        // checkpoint truncates the file back under 64 MB.
        conn.pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT)?;
        // Wait rather than fail if a reader holds the file during a WAL
        // checkpoint (or vice versa) — both connections share the same file.
        conn.busy_timeout(Duration::from_secs(10))?;
        let from = MIGRATIONS.current_version(&conn)?;
        let started = Instant::now();
        if let Err(e) = MIGRATIONS.to_latest(&mut conn) {
            tracing::error!(target: "db", error = %e, "schema migration failed");
            return Err(e.into());
        }
        let to = MIGRATIONS.current_version(&conn)?;
        tracing::info!(
            target: "db",
            from = %from,
            to = %to,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "schema migrated",
        );
        Ok(Self {
            conn,
            relation_cache: Db::new_relation_cache(),
        })
    }

    /// Upsert a scanned file: ensure its `files` row (by blake3) and its
    /// `file_locations` row (by path) exist, marking the location present and
    /// stamping its `last_seen` with `scan_marker`.
    ///
    /// `scan_marker` is a per-scan value from [`Db::next_scan_marker`]; every
    /// location touched in one scan shares the exact same `last_seen ==
    /// scan_marker`, so the post-scan reconcile can cleanly separate "touched
    /// this scan" from "stale" — even for many scans within one wall-clock
    /// second.
    ///
    /// Idempotent: re-importing the same bytes does not duplicate content;
    /// re-importing at a new path ADDS a location rather than overwriting.
    /// Existing content metadata and state are left untouched.
    ///
    /// # Errors
    /// Returns an error if any statement fails.
    pub fn insert_file(&self, rec: &FileRecord, scan_marker: i64) -> Result<()> {
        tracing::trace!(target: "db", hash = %rec.hash.to_hex(), size = rec.size, "insert_file");
        // 1. Ensure the content row exists; fetch its id either way.
        //    `imported_at` is wall-clock first-import time, only set on initial
        //    insert (DO NOTHING leaves it untouched on conflict).
        // Lowercase the interop hash on the way in (see migration 0035 §1). A
        // pre-lowered value is idempotent under lower().
        let sha_lc = rec.sha256.as_deref().map(str::to_lowercase);
        self.conn.execute(
            "INSERT INTO files (blake3, size, sha256, state, imported_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(blake3) DO UPDATE SET
                 sha256 = COALESCE(excluded.sha256, files.sha256)",
            params![
                rec.hash.to_hex(),
                rec.size,
                sha_lc,
                FileState::Active.as_str(),
                unix_now()
            ],
        )?;
        let file_id: i64 = self.conn.query_row(
            "SELECT id FROM files WHERE blake3 = ?1",
            params![rec.hash.to_hex()],
            |row| row.get(0),
        )?;
        // Stamp sha256_seq on the NULL→present transition only. The guard
        // (sha256 present AND sha256_seq still NULL) makes this idempotent: a
        // re-import that merely re-confirms an existing sha256 leaves the row's
        // seq — and the counter — untouched, so rescans never re-offer synced
        // buckets. import-with-hash mints its key here and must be stamped, or
        // it would carry NULL seq forever and be skipped by every delta.
        //
        // Watch-path note: `reindex_upsert` calls this outside an explicit
        // transaction. That is safe — the guard `sha256_seq IS NULL` means a
        // crash between the INSERT and this stamp self-heals on the next write
        // (the row re-enters with sha256 present but seq still NULL and gets
        // stamped then). The daemon's single writable connection serializes all
        // writers, so the read-modify-write on `sha256_seq_counter` is
        // race-free.
        let needs_stamp: bool = self.conn.query_row(
            "SELECT sha256 IS NOT NULL AND sha256_seq IS NULL FROM files WHERE id = ?1",
            params![file_id],
            |r| r.get(0),
        )?;
        if needs_stamp {
            let seq = Self::reserve_sha256_seq(&self.conn, 1)?;
            self.conn.execute(
                "UPDATE files SET sha256_seq = ?1 WHERE id = ?2",
                params![seq, file_id],
            )?;
        }
        // 2. Upsert the location by (file_id, path); stamp last_seen = marker.
        self.conn.execute(
            "INSERT INTO file_locations (file_id, path, mtime, created_at, present, last_seen)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)
             ON CONFLICT(file_id, path) DO UPDATE SET
                 mtime = excluded.mtime,
                 created_at = excluded.created_at,
                 present = 1,
                 last_seen = excluded.last_seen",
            params![
                file_id,
                path_to_bytes(&rec.path),
                rec.mtime,
                rec.created_at,
                scan_marker
            ],
        )?;
        // 3. Retire any OTHER content that still claims this path (#301).
        //
        // Location uniqueness is `(file_id, path)`, so overwriting an indexed
        // file inserts the replacement's row and leaves the previous hash's row
        // present at the same path. `GET /file/<old hash>` then resolves that
        // path and serves the replacement's bytes under the old record's tags —
        // a content-identity violation (maxim #14).
        //
        // The rows are marked missing, never deleted: the old content and every
        // tag on it stay in the library, exactly as a re-scan of a vanished file
        // leaves them (maxim #7). One path, one present content.
        self.conn.execute(
            "UPDATE file_locations SET present = 0
             WHERE path = ?1 AND file_id <> ?2 AND present = 1",
            params![path_to_bytes(&rec.path), file_id],
        )?;
        Ok(())
    }

    /// Back up the database to `dest` using `VACUUM INTO`.
    ///
    /// `VACUUM INTO` reads under a single transaction snapshot and writes a
    /// consistent, self-contained, compacted copy at `dest` — safe to run while
    /// readers continue on the WAL-mode file. Runs **outside** any transaction:
    /// SQLite forbids `VACUUM` inside one, so this must **not** be called via
    /// [`with_tx`].
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] if `dest` already exists or its path is not
    /// valid UTF-8. Returns [`Error::Sqlite`] on any SQLite-level failure.
    pub fn vacuum_into(&self, dest: &Path) -> Result<()> {
        if dest.exists() {
            tracing::error!(target: "db", dest = %dest.display(), "vacuum refused: destination exists");
            return Err(Error::Invalid(format!(
                "backup destination already exists: {}",
                dest.display()
            )));
        }
        let dest_str = dest.to_str().ok_or_else(|| {
            tracing::error!(target: "db", dest = %dest.display(), "vacuum refused: destination path not UTF-8");
            Error::Invalid(format!(
                "backup path is not valid UTF-8: {}",
                dest.display()
            ))
        })?;
        let started = Instant::now();
        tracing::info!(target: "db", dest = %dest.display(), "vacuum starting");
        self.conn.execute("VACUUM INTO ?1", [dest_str])?;
        tracing::info!(
            target: "db",
            dest = %dest.display(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "vacuum complete",
        );
        Ok(())
    }

    /// Run `f` inside a single transaction: begin, call, commit on `Ok`, roll
    /// back on `Err`.
    ///
    /// Autocommit mode pays one WAL commit (an fsync) per statement, which
    /// dominates bulk writes like scan batches; wrapping the batch makes it a
    /// single commit. Nested calls are not supported (SQLite has one
    /// transaction per connection).
    ///
    /// # Errors
    /// Propagates any error from `f` (after rolling back) or from the
    /// begin/commit statements themselves.
    pub fn with_tx<T>(&self, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let tx = self.conn.unchecked_transaction()?;
        let out = f(self)?;
        tx.commit()?;
        Ok(out)
    }

    /// A scan marker strictly greater than every existing location's
    /// `last_seen`, but never below the current wall clock (so it still sorts
    /// ~chronologically for display). Used to stamp locations touched during a
    /// scan and to reconcile afterward.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn next_scan_marker(&self) -> Result<i64> {
        let max_seen: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(last_seen), 0) FROM file_locations",
            [],
            |row| row.get(0),
        )?;
        Ok(unix_now().max(max_seen + 1))
    }

    /// All files joined to one representative location, ordered by path.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_files(&self) -> Result<Vec<FileListing>> {
        // Only files with at least one present location are listed; a file whose
        // every location is missing (deleted from disk, or hidden when its root
        // was unwatched) drops out, and the representative path is a present one.
        let mut stmt = self.conn.prepare(
            "SELECT f.blake3, f.size, l.path, f.imported_at, l.created_at, l.mtime, f.mime
             FROM files f
             JOIN file_locations l ON l.file_id = f.id AND l.present = 1
             GROUP BY f.id
             ORDER BY l.path",
        )?;
        let rows = stmt
            .query_map([], row_to_listing)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Look up a file's content row by hash, if present.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn get_by_hash(&self, hash: &Hash) -> Result<Option<FileContent>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, blake3, size, mime, width, height, duration_ms, state, imported_at
                 FROM files WHERE blake3 = ?1",
                params![hash.to_hex()],
                row_to_content,
            )
            .optional()?;
        Ok(row)
    }

    /// All known locations for the content with `hash`, in insertion order.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn locations_of(&self, hash: &Hash) -> Result<Vec<Location>> {
        let mut stmt = self.conn.prepare(
            "SELECT l.path, l.mtime, l.created_at, l.present, l.last_seen
             FROM file_locations l
             JOIN files f ON f.id = l.file_id
             WHERE f.blake3 = ?1
             ORDER BY l.id",
        )?;
        let rows = stmt
            .query_map(params![hash.to_hex()], row_to_location)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Set the extracted metadata (`mime`/`width`/`height`) on the content row
    /// with `hash`. Called by the post-hash extraction pass; a no-op if no row
    /// matches. State and other columns are left untouched.
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn update_metadata(&self, hash: &Hash, meta: &FileMetadata) -> Result<()> {
        self.conn.execute(
            "UPDATE files SET mime = ?1, width = ?2, height = ?3 WHERE blake3 = ?4",
            params![meta.mime, meta.width, meta.height, hash.to_hex()],
        )?;
        Ok(())
    }

    /// Reconcile after scanning `root`: mark every location *under `root`* not
    /// touched since `scan_marker` (a value from [`Db::next_scan_marker`]) as
    /// missing (`present = 0`). Never deletes. Returns the number of locations
    /// newly marked missing.
    ///
    /// The reconcile is scoped to `root`'s subtree so scanning one watched
    /// folder never disturbs another: a file under a *different* root keeps its
    /// own (older) `last_seen` and stays present.
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn mark_missing_under_before(&self, root: &Path, scan_marker: i64) -> Result<u64> {
        let started = Instant::now();
        tracing::debug!(target: "db", root = %root.display(), scan_marker, "mark-missing reconcile started");
        // `?1` is the marker; the subtree predicate binds from `?2`.
        let (subtree, blobs) = subtree_predicate(root, 2);
        let sql = format!(
            "UPDATE file_locations SET present = 0
             WHERE present = 1 AND last_seen < ?1 AND ({subtree})"
        );
        let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(blobs.len() + 1);
        params.push(&scan_marker);
        for blob in &blobs {
            params.push(blob);
        }
        let changed = self.conn.execute(&sql, params.as_slice())?;
        tracing::debug!(
            target: "db",
            root = %root.display(),
            marked_missing = changed,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "mark-missing reconcile finished"
        );
        Ok(changed as u64)
    }

    /// Mark the location at `path` — and every location beneath it — missing
    /// (`present = 0`). Returns the number of locations newly flipped. Used by the
    /// live watcher for a removed file (exact match) or a removed directory
    /// (descendant match). Never deletes rows.
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn mark_missing_path(&self, path: &Path) -> Result<u64> {
        let (subtree, blobs) = subtree_predicate(path, 1);
        let sql =
            format!("UPDATE file_locations SET present = 0 WHERE present = 1 AND ({subtree})");
        let changed = self
            .conn
            .execute(&sql, rusqlite::params_from_iter(blobs.iter()))?;
        Ok(changed as u64)
    }

    /// A snapshot of every *present* location's `(size, mtime)`, keyed by path.
    ///
    /// A scan reads this once up front, then for each file on disk compares its
    /// stat'd `(size, mtime)` against this map: a match means the file is
    /// unchanged and the expensive content re-hash can be skipped (see
    /// [`Db::touch_location`]). `size` comes from the content row, `mtime` from
    /// the location row.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn present_fingerprints(&self) -> Result<HashMap<PathBuf, (u64, Option<i64>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT l.path, f.size, l.mtime
             FROM file_locations l
             JOIN files f ON f.id = l.file_id
             WHERE l.present = 1",
        )?;
        let rows = stmt.query_map([], |row| {
            let path: Vec<u8> = row.get(0)?;
            let size: i64 = row.get(1)?;
            let mtime: Option<i64> = row.get(2)?;
            Ok((path_from_bytes(&path), (size as u64, mtime)))
        })?;
        rows.collect::<rusqlite::Result<HashMap<_, _>>>()
            .map_err(Into::into)
    }

    /// SQL shared with the `touch_location_uses_the_path_index` test so the
    /// EXPLAIN QUERY PLAN always reflects the real statement.
    ///
    /// `present = 1` in the predicate is load-bearing (#301): without it an
    /// unchanged rescan re-stamps *every* historical row at the path, flipping
    /// content that was retired (by a replacement, or by a reconcile) back to
    /// present. Touch is only ever called for a path whose fingerprint came
    /// from `present_fingerprints`, so the row it should update is present by
    /// construction — the guard costs nothing and closes the resurrection.
    const TOUCH_LOCATION_SQL: &str = "UPDATE file_locations
         SET present = 1, last_seen = ?2, created_at = COALESCE(created_at, ?3)
         WHERE path = ?1 AND last_seen < ?2 AND present = 1";

    /// Re-stamp an unchanged location as seen this scan: set `present = 1` and
    /// `last_seen = marker` for the **currently present** row at `path`, without
    /// rewriting the content row (the file's bytes haven't changed).
    /// `created_at` is only used to backfill old rows where the value is still
    /// unknown. The `last_seen < marker` guard keeps it idempotent within a
    /// scan; the `present = 1` guard keeps it from resurrecting content that was
    /// retired at this path (#301). Returns whether a row was updated.
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn touch_location(
        &self,
        path: &Path,
        marker: i64,
        created_at: Option<i64>,
    ) -> Result<bool> {
        let changed = self.conn.execute(
            Self::TOUCH_LOCATION_SQL,
            params![path_to_bytes(path), marker, created_at],
        )?;
        Ok(changed > 0)
    }

    /// Every file id in the library, ascending, as a `Vec` (the private
    /// `all_file_ids` returns a set, for search). The whole-library push (#295)
    /// resolves its file set here rather than having the UI send ~95 k hashes
    /// over HTTP. Ids only: at 8 bytes each this stays small even for a large
    /// library, and the caller reads tags a chunk at a time.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn every_file_id(&self) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare("SELECT id FROM files ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Register `path` as a watched root. Idempotent (`UNIQUE(path)`).
    ///
    /// # Errors
    /// Returns an error if the insert fails.
    pub fn add_root(&self, path: &Path) -> Result<()> {
        self.conn.execute(
            "INSERT INTO roots (path, added_at) VALUES (?1, ?2)
             ON CONFLICT(path) DO NOTHING",
            params![path_to_bytes(path), unix_now()],
        )?;
        Ok(())
    }

    /// All watched roots, ordered by path.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_roots(&self) -> Result<Vec<std::path::PathBuf>> {
        let mut stmt = self.conn.prepare("SELECT path FROM roots ORDER BY path")?;
        let rows = stmt
            .query_map([], |row| {
                let bytes: Vec<u8> = row.get(0)?;
                Ok(path_from_bytes(&bytes))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Stop watching `path`. Returns whether a root row was removed.
    ///
    /// # Errors
    /// Returns an error if the delete fails.
    pub fn remove_root(&self, path: &Path) -> Result<bool> {
        let n = self.conn.execute(
            "DELETE FROM roots WHERE path = ?1",
            params![path_to_bytes(path)],
        )?;
        Ok(n > 0)
    }

    /// Number of indexed files.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn file_count(&self) -> Result<u64> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))?;
        Ok(n as u64)
    }

    /// The `files.id` for `hash`, if that content is known.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn file_id_by_hash(&self, hash: &Hash) -> Result<Option<i64>> {
        let id = self
            .conn
            .query_row(
                "SELECT id FROM files WHERE blake3 = ?1",
                params![hash.to_hex()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(id)
    }

    /// The content hash of `file_id`, or `None` if no such file.
    ///
    /// # Errors
    /// Returns an error if the query fails or a stored hash is unparseable.
    pub fn file_hash(&self, file_id: i64) -> Result<Option<Hash>> {
        let hex: Option<String> = self
            .conn
            .query_row(
                "SELECT blake3 FROM files WHERE id = ?1",
                params![file_id],
                |r| r.get(0),
            )
            .optional()?;
        match hex {
            Some(h) => Ok(Some(h.parse().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?)),
            None => Ok(None),
        }
    }

    /// Inputs for a SHA-256-domain repo pull (bridge repos): the owned SHA-256
    /// values (parsed into `Hash` so `bucket_key` masks them like any 32-byte
    /// hash) and a lowercase-sha256-hex → BLAKE3 `Hash` map for translating the
    /// repo's sha256-keyed mappings back to local file identities. Only `files`
    /// rows with a non-null `sha256` are included; NULL-sha files are skipped
    /// (covered after `backfill_sha256`).
    ///
    /// Malformed rows (sha256 or blake3 values that do not parse as a valid hex
    /// hash) are **skipped** with a structured WARN rather than propagating an
    /// error that would abort the whole pull. This matches the per-file pull
    /// path introduced in #143. Both keys are lowercased before parsing so the
    /// map lookup and the parse agree regardless of stored case.
    ///
    /// Returns the count of skipped malformed rows alongside the usable pairs.
    ///
    /// # Errors
    /// Returns an error if the query itself fails (not for individual row
    /// parse failures, which are counted and warned about).
    pub fn sha256_domain_pull_inputs(&self) -> Result<(Vec<Hash>, HashMap<String, Hash>, u64)> {
        let mut stmt = self
            .conn
            .prepare("SELECT blake3, sha256 FROM files WHERE sha256 IS NOT NULL")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut keys = Vec::new();
        let mut map = HashMap::new();
        let mut malformed: u64 = 0;
        let mut malformed_samples: Vec<String> = Vec::new();
        for row in rows {
            let (blake_hex, sha_hex) = row?;
            // Lowercase before parsing: the per-file pull path (ops.rs) does the
            // same, so both paths agree regardless of how values were stored.
            let blake_lc = blake_hex.to_lowercase();
            let sha_lc = sha_hex.to_lowercase();
            let blake: Hash = match blake_lc.parse() {
                Ok(h) => h,
                Err(_) => {
                    malformed += 1;
                    if malformed_samples.len() < 3 {
                        let truncated: String = blake_lc.chars().take(64).collect();
                        malformed_samples.push(truncated);
                    }
                    continue;
                }
            };
            let sha_key: Hash = match sha_lc.parse() {
                Ok(h) => h,
                Err(_) => {
                    malformed += 1;
                    if malformed_samples.len() < 3 {
                        let truncated: String = sha_lc.chars().take(64).collect();
                        malformed_samples.push(truncated);
                    }
                    continue;
                }
            };
            keys.push(sha_key);
            // Key the map on the already-lowercased sha hex so the lookup
            // in ops.rs (which also lowercases) always finds the entry.
            map.insert(sha_lc, blake);
        }
        if malformed > 0 {
            tracing::warn!(
                target: "db",
                malformed,
                sample = %malformed_samples.join(", "),
                "sha256_domain_pull_inputs: skipped rows with unparseable blake3 or \
                 sha256 (data integrity issue); those files will not participate in \
                 the sha256-domain pull"
            );
        }
        Ok((keys, map, malformed))
    }

    /// Every owned content hash (one per `files` row) — the set whose buckets a
    /// pull requests. Order is unspecified; callers dedupe by bucket key.
    ///
    /// # Errors
    /// Returns an error if the query fails or a stored hash is unparseable.
    pub fn owned_hashes(&self) -> Result<Vec<Hash>> {
        let mut stmt = self.conn.prepare("SELECT blake3 FROM files")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for hex in rows {
            let hash = hex?.parse().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            out.push(hash);
        }
        Ok(out)
    }

    /// Highest content-row id in `files`, or 0 for an empty library.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn max_file_id(&self) -> Result<i64> {
        self.conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM files", [], |r| r.get(0))
            .map_err(Into::into)
    }

    /// Highest `sha256_seq` ever reserved — the monotonic meta counter, NOT
    /// `MAX(files.sha256_seq)`. Reading the counter (rather than the max over
    /// `files`) keeps the watermark monotonic across row deletion: a deleted
    /// max-seq row must never let the next SHA-256 gain reissue that value.
    /// This is the SHA-256 sibling of [`Db::max_file_id`].
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn max_sha256_seq(&self) -> Result<i64> {
        self.conn
            .query_row(
                "SELECT value FROM sha256_seq_counter WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }

    /// Reserve `n` fresh `sha256_seq` values on `conn`, returning the highest
    /// reserved; the reserved contiguous range is `(hi - n + 1 ..= hi)`. Must be
    /// called inside the caller's write transaction so reservation and stamping
    /// commit atomically. SQLite is single-writer, so the read-modify-write is
    /// race-free without extra locking.
    fn reserve_sha256_seq(conn: &rusqlite::Connection, n: i64) -> Result<i64> {
        conn.query_row(
            "UPDATE sha256_seq_counter SET value = value + ?1 WHERE id = 1 RETURNING value",
            params![n],
            |r| r.get(0),
        )
        .map_err(Into::into)
    }

    /// Bucket keys for files imported after `after_file_id`, keyed by `files.id`.
    ///
    /// # Errors
    /// Returns an error if the query fails or a stored hash is unparseable.
    pub fn owned_bucket_keys_after_file_id(
        &self,
        prefix_bits: u32,
        after_file_id: i64,
    ) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT blake3 FROM files WHERE id > ?1")?;
        let rows = stmt.query_map(params![after_file_id], |r| r.get::<_, String>(0))?;
        let mut keys = Vec::new();
        for hex in rows {
            let hash: Hash = hex?.parse().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            keys.push(bucket_key(&hash, prefix_bits));
        }
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    /// Bucket keys for files that GAINED their sha256 after `after_seq`, keyed by
    /// `files.sha256_seq`. The SHA-256 analogue of
    /// [`Db::owned_bucket_keys_after_file_id`]: a file's `sha256_seq` is stamped
    /// when its sha256 becomes known (not at import), so a backfilled file
    /// correctly appears here even though its `files.id` never moved. Keys are
    /// lowercased implicitly — stored sha256 is normalised on write (migration
    /// 0035) — parsed, bucketed, sorted and deduped.
    ///
    /// Malformed sha256 rows are skipped with a WARN (#205 / #158 parity with
    /// [`Db::sha256_domain_pull_inputs`]) — a data-integrity issue must not abort
    /// the incremental delta path.
    ///
    /// # Errors
    /// Returns an error if the query itself fails (not for individual row parse
    /// failures, which are counted and warned about).
    pub fn owned_sha256_bucket_keys_after_seq(
        &self,
        prefix_bits: u32,
        after_seq: i64,
    ) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT sha256 FROM files WHERE sha256_seq > ?1")?;
        let rows = stmt.query_map(params![after_seq], |r| r.get::<_, String>(0))?;
        let mut keys = Vec::new();
        let mut malformed: u64 = 0;
        let mut malformed_samples: Vec<String> = Vec::new();
        for hex in rows {
            let sha_lc = hex?.to_lowercase();
            let hash: Hash = match sha_lc.parse() {
                Ok(h) => h,
                Err(_) => {
                    malformed += 1;
                    if malformed_samples.len() < 3 {
                        malformed_samples.push(sha_lc.chars().take(64).collect());
                    }
                    continue;
                }
            };
            keys.push(bucket_key(&hash, prefix_bits));
        }
        if malformed > 0 {
            tracing::warn!(
                target: "db",
                malformed,
                sample = %malformed_samples.join(", "),
                "owned_sha256_bucket_keys_after_seq: skipped rows with unparseable sha256 \
                 (data integrity issue); those files will not contribute new bucket keys \
                 to this incremental pull"
            );
        }
        keys.sort();
        keys.dedup();
        Ok(keys)
    }

    /// The `files.id` owning a location at `path`, if any.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn file_id_by_path(&self, path: &Path) -> Result<Option<i64>> {
        let id = self
            .conn
            .query_row(
                "SELECT file_id FROM file_locations WHERE path = ?1",
                params![path_to_bytes(path)],
                |row| row.get(0),
            )
            .optional()?;
        Ok(id)
    }

    /// Intern a tag into the dictionary, returning its id. Idempotent: the same
    /// `(namespace, subtag)` always maps to one row.
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn intern_tag(&self, tag: &Tag) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO tags (namespace, subtag) VALUES (?1, ?2)
             ON CONFLICT(namespace, subtag) DO NOTHING",
            params![tag.namespace, tag.subtag],
        )?;
        let id: i64 = self.conn.query_row(
            "SELECT id FROM tags WHERE namespace = ?1 AND subtag = ?2",
            params![tag.namespace, tag.subtag],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// Intern a tag through `cache` and `pending`, using
    /// [`Connection::prepare_cached`] so each SQL statement is parsed once per
    /// connection rather than once per call.
    ///
    /// On a hit in either map the SQL layer is never touched. On a miss an
    /// `INSERT … ON CONFLICT DO NOTHING` is issued (idempotent, identical to
    /// [`Db::intern_tag`]) followed by a `SELECT id`; the result is stored in
    /// `pending`, not `cache`. Callers running inside a transaction merge
    /// `pending` into `cache` only after committing, so a rollback never
    /// leaves `cache` holding ids of rows that no longer exist.
    ///
    /// # Errors
    /// Returns an error if either SQL statement fails.
    fn intern_tag_cached(
        &self,
        tag: &Tag,
        cache: &TagCache,
        pending: &mut TagCache,
    ) -> Result<i64> {
        let key = (tag.namespace.clone(), tag.subtag.clone());
        if let Some(&id) = cache.0.get(&key).or_else(|| pending.0.get(&key)) {
            return Ok(id);
        }
        let mut insert = self.conn.prepare_cached(
            "INSERT INTO tags (namespace, subtag) VALUES (?1, ?2)
             ON CONFLICT(namespace, subtag) DO NOTHING",
        )?;
        insert.execute(params![tag.namespace, tag.subtag])?;
        let mut select = self
            .conn
            .prepare_cached("SELECT id FROM tags WHERE namespace = ?1 AND subtag = ?2")?;
        let id: i64 = select.query_row(params![tag.namespace, tag.subtag], |r| r.get(0))?;
        pending.0.insert(key, id);
        Ok(id)
    }

    /// Intern an origin name into the `origins` dictionary, returning its id.
    /// Idempotent: the same `name` always maps to one row. Origin is asserted,
    /// not proven (ADR 0026) — this stores a claimed generation source, not a
    /// verified fact.
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn intern_origin(&self, name: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO origins (name) VALUES (?1) ON CONFLICT(name) DO NOTHING",
            params![name],
        )?;
        let id: i64 = self.conn.query_row(
            "SELECT id FROM origins WHERE name = ?1",
            params![name],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    /// Intern an origin through a per-call `cache`, using `prepare_cached` so the
    /// SQL is parsed once per connection. On a cache hit the SQL layer is never
    /// touched. Simplified mirror of [`Db::intern_tag_cached`] for the `origins`
    /// table — unlike the tag version this does NOT split a committed `cache` from
    /// a `pending` map for rollback safety. The caller must therefore use a fresh
    /// `HashMap` scoped to a single transaction and discard it on rollback; a cache
    /// that outlives a rolled-back transaction may hold ids of rows that no longer
    /// exist.
    ///
    /// # Errors
    /// Returns an error if either SQL statement fails.
    fn intern_origin_cached(
        &self,
        name: &str,
        cache: &mut std::collections::HashMap<String, i64>,
    ) -> Result<i64> {
        if let Some(&id) = cache.get(name) {
            return Ok(id);
        }
        let mut insert = self.conn.prepare_cached(
            "INSERT INTO origins (name) VALUES (?1) ON CONFLICT(name) DO NOTHING",
        )?;
        insert.execute(params![name])?;
        let mut select = self
            .conn
            .prepare_cached("SELECT id FROM origins WHERE name = ?1")?;
        let id: i64 = select.query_row(params![name], |r| r.get(0))?;
        cache.insert(name.to_string(), id);
        Ok(id)
    }

    // ── Known-URLs store (#266, M2) ───────────────────────────────────────────

    /// Intern a normalized URL string into the `urls` table, returning its id.
    /// Idempotent: the same normalized URL always maps to one row.
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn intern_url(&self, normalized: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO urls (url) VALUES (?1) ON CONFLICT(url) DO NOTHING",
            params![normalized],
        )?;
        let id: i64 = self.conn.query_row(
            "SELECT id FROM urls WHERE url = ?1",
            params![normalized],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    /// Associate a file with a URL (INSERT-only; a re-capture of the same URL
    /// on the same file is a no-op that preserves the first origin).
    ///
    /// Returns `true` if a new row was inserted, `false` if it already existed.
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn add_file_url_with_origin(
        &self,
        file_id: i64,
        url_id: i64,
        origin_id: Option<i64>,
    ) -> Result<bool> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let rows = self.conn.execute(
            "INSERT INTO file_urls (file_id, url_id, origin_id, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(file_id, url_id) DO NOTHING",
            params![file_id, url_id, origin_id, now],
        )?;
        Ok(rows > 0)
    }

    /// List the URLs associated with a file, returning `(url_text, origin_name)`.
    /// `origin_name` is `None` when `origin_id` is NULL.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_file_urls(&self, file_id: i64) -> Result<Vec<(String, Option<String>)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT u.url, o.name
               FROM file_urls fu
               JOIN urls u ON u.id = fu.url_id
               LEFT JOIN origins o ON o.id = fu.origin_id
              WHERE fu.file_id = ?1
              ORDER BY fu.created_at, u.url",
        )?;
        let rows = stmt.query_map(params![file_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Delete one file↔URL association. Returns rows removed (0 or 1). The interned
    /// `urls` row is left in place (shared across files).
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn remove_file_url(&self, file_id: i64, url_id: i64) -> Result<u64> {
        let rows = self.conn.execute(
            "DELETE FROM file_urls WHERE file_id = ?1 AND url_id = ?2",
            params![file_id, url_id],
        )?;
        Ok(rows as u64)
    }

    // ── File-notes store (#267, M4) ───────────────────────────────────────────

    /// Insert or replace a note for `(file_id, key)`.
    ///
    /// On conflict the body, origin_id, and updated_at are replaced with the new
    /// values (replace-on-rewrite).  The `AFTER UPDATE OF body` trigger on
    /// `file_notes` keeps the FTS5 external-content index in sync when the body
    /// changes; an origin-only change does not churn the FTS index.
    ///
    /// # Errors
    /// Returns an error if a DB statement fails.
    pub fn upsert_file_note(
        &self,
        file_id: i64,
        key: &str,
        body: &str,
        origin_id: Option<i64>,
    ) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        self.conn.execute(
            "INSERT INTO file_notes (file_id, key, body, origin_id, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(file_id, key) DO UPDATE SET
               body       = excluded.body,
               origin_id  = excluded.origin_id,
               updated_at = excluded.updated_at",
            params![file_id, key, body, origin_id, now],
        )?;
        Ok(())
    }

    /// Delete the note for `(file_id, key)`.
    ///
    /// Returns `true` when a row was deleted, `false` when none existed.
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn delete_file_note(&self, file_id: i64, key: &str) -> Result<bool> {
        let rows = self.conn.execute(
            "DELETE FROM file_notes WHERE file_id = ?1 AND key = ?2",
            params![file_id, key],
        )?;
        Ok(rows > 0)
    }

    /// List all notes for a file, returning `(key, body, origin_name)`.
    /// `origin_name` is `None` when `origin_id` is NULL (manual note).
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_file_notes(&self, file_id: i64) -> Result<Vec<(String, String, Option<String>)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT fn.key, fn.body, o.name
               FROM file_notes fn
               LEFT JOIN origins o ON o.id = fn.origin_id
              WHERE fn.file_id = ?1
              ORDER BY fn.key",
        )?;
        let rows = stmt.query_map(params![file_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Read one note's raw body and origin *name* for `(file_id, key)`, or `None`.
    /// Used by the session apply/undo bookkeeping to snapshot prior state before a
    /// replace-on-rewrite (unlike `list_file_notes`, this is a targeted lookup).
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn file_note_raw(
        &self,
        file_id: i64,
        key: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT fn.body, o.name
               FROM file_notes fn
               LEFT JOIN origins o ON o.id = fn.origin_id
              WHERE fn.file_id = ?1 AND fn.key = ?2",
        )?;
        let row = stmt.query_row(params![file_id, key], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        });
        match row {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Full-text search over note bodies via the FTS5 index.
    ///
    /// User input is sanitized into a safe FTS5 query before execution: each
    /// whitespace-separated token is double-quoted so that FTS5 operators and
    /// punctuation in user text cannot inject syntax or cause a parse error.  A
    /// trailing `*` on a raw token is honored as a prefix query; all other
    /// characters are treated literally inside the double-quoted form.
    ///
    /// Returns the set of `file_id`s whose notes match.
    ///
    /// # Errors
    /// Returns an error if the FTS5 query itself fails (should not happen after
    /// sanitization, but DB errors are still propagated).
    pub fn search_notes(&self, user_query: &str) -> Result<HashSet<i64>> {
        let fts_query = sanitize_fts_query(user_query);
        if fts_query.is_empty() {
            return Ok(HashSet::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT fn.file_id
               FROM file_notes_fts fts
               JOIN file_notes fn ON fn.id = fts.rowid
              WHERE file_notes_fts MATCH ?1",
        )?;
        let ids = stmt.query_map(params![fts_query], |r| r.get::<_, i64>(0))?;
        Ok(ids.collect::<rusqlite::Result<HashSet<_>>>()?)
    }

    /// The asserted generation origin name (ADR 0026) stored in
    /// `mappings.origin_id` for a specific `(service_id, file_id, tag_id)` row.
    /// Returns `None` when the row's `origin_id` is NULL (manual) or the row
    /// does not exist.
    ///
    /// Used by integration tests to verify that a pulled mapping carried its
    /// asserted origin through the merge pipeline (#162 Task 14).
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn pulled_mapping_origin(
        &self,
        service_id: i64,
        file_id: i64,
        tag_id: i64,
    ) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT o.name
               FROM mappings m
               LEFT JOIN origins o ON o.id = m.origin_id
              WHERE m.service_id = ?1 AND m.file_id = ?2 AND m.tag_id = ?3",
        )?;
        match stmt.query_row(params![service_id, file_id, tag_id], |r| r.get(0)) {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// The id of the *seeded* local service (lowest-id `scope = 'local'`) — the
    /// default write target. Use [`local_service_ids`] for read scoping.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    ///
    /// [`local_service_ids`]: Db::local_service_ids
    pub fn local_service_id(&self) -> Result<i64> {
        let id: i64 = self.conn.query_row(
            "SELECT id FROM services WHERE scope = 'local' ORDER BY id LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    /// Monotonic version of relation-affecting state (siblings, parents,
    /// services, author trust, block rules, authored mappings). Bumped by
    /// triggers, so writes on the writer connection are visible to read-only
    /// connections — the invalidation signal for the relation-graph cache.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn relation_graph_version(&self) -> Result<i64> {
        let v = self.conn.query_row(
            "SELECT version FROM relation_graph_version WHERE id = 1",
            [],
            |r| r.get(0),
        )?;
        Ok(v)
    }

    /// Ids of **all** local (`scope = 'local'`) services, ordered
    /// `priority DESC, id ASC` — the seeded service plus any created later
    /// (e.g. the Hydrus import service). Local-only reads and the
    /// local-exemption filters draw from this set.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn local_service_ids(&self) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM services WHERE scope = 'local' ORDER BY priority DESC, id ASC",
        )?;
        let ids = stmt
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ids)
    }

    /// The generation `origin` (ADR 0026) of the local mapping supplying
    /// `(file_id, tag_id)`, resolved by the local-service ordering
    /// `priority DESC, id ASC` (the same tiebreak as [`Db::local_service_ids`]).
    /// Returns `None` when the winning local service is manual (origin NULL —
    /// the "my tags" case) or when no local service supplies the pair. This is
    /// the publish-side provenance-by-location read: the tag is published under
    /// the source service's origin, or manual when promoted into "my tags".
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn origin_of_local_mapping(&self, file_id: i64, tag_id: i64) -> Result<Option<String>> {
        let origin: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT s.origin
                   FROM mappings m
                   JOIN services s ON s.id = m.service_id
                  WHERE m.file_id = ?1 AND m.tag_id = ?2
                    AND m.status = 'current' AND s.scope = 'local'
                  ORDER BY s.priority DESC, s.id ASC
                  LIMIT 1",
                params![file_id, tag_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(origin.flatten())
    }

    /// Subscribe a shared service named `name` to `url`. A detached shared
    /// service with this name is re-attached (same row — its kept tags go live
    /// again); otherwise a new row is created. Errors if the name belongs to a
    /// still-subscribed service.
    ///
    /// # Errors
    /// Returns an error if the name is already subscribed or a statement fails.
    pub fn subscribe_shared_service(
        &self,
        name: &str,
        url: &str,
        origin: Option<&str>,
    ) -> Result<i64> {
        let existing: Option<(i64, Option<String>)> = self
            .conn
            .query_row(
                "SELECT id, url FROM services WHERE scope = 'shared' AND name = ?1",
                params![name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match existing {
            Some((id, None)) => {
                self.conn.execute(
                    "UPDATE services SET url = ?2 WHERE id = ?1",
                    params![id, url],
                )?;
                Ok(id)
            }
            Some((_, Some(_))) => Err(Error::Invalid(format!(
                "repo name already subscribed: {name}"
            ))),
            None => {
                self.conn.execute(
                    "INSERT INTO services (name, scope, url, origin) VALUES (?1, 'shared', ?2, ?3)",
                    params![name, url, origin],
                )?;
                Ok(self.conn.last_insert_rowid())
            }
        }
    }

    /// Create a shared (network) service named `name`, bound to `url`. Returns the
    /// new service id. Delegates to [`Db::subscribe_shared_service`].
    ///
    /// # Errors
    /// Returns an error if the name is already subscribed or the statement fails.
    pub fn add_shared_service(&self, name: &str, url: &str, origin: Option<&str>) -> Result<i64> {
        self.subscribe_shared_service(name, url, origin)
    }

    /// Detach a shared service: clear its URL so it is no longer subscribed
    /// (listed or pullable) while keeping the row and every tag it contributed.
    /// The inverse of a same-name [`Db::subscribe_shared_service`].
    ///
    /// Pull cursors are deliberately **kept**. A detach preserves the tags the
    /// service contributed, and re-attaching the same repo should not force a
    /// full re-pull. Invalidation belongs to the operation that actually
    /// changes which repo the name points at — see [`Db::set_service_url`],
    /// which clears the state when it replaces one URL with a different one.
    /// (`repos_remove_handler` also re-attaches via `set_service_url` when its
    /// toml write fails; clearing here would make that "rolled back" path
    /// silently destroy the cursors it claims to have restored.)
    ///
    /// # Errors
    /// Returns an error if any statement fails.
    pub fn detach_service(&self, service_id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE services SET url = NULL WHERE id = ?1 AND scope = 'shared'",
            params![service_id],
        )?;
        Ok(())
    }

    /// Point a subscribed shared service at a new URL (boot reconcile: the toml
    /// is the source of truth for where a named repo lives).
    ///
    /// Clears `service_domain_pull_state` **only when this replaces a different
    /// existing URL**: the new URL may point at a completely different repo
    /// whose cursor sequence is unrelated, and a re-pointed repo would
    /// otherwise send `since=<old cursor>` to the new server and silently skip
    /// its early history.
    ///
    /// Re-attaching where there was no URL (the row was detached, or this is
    /// the same URL) keeps the cursors: nothing has changed about which repo
    /// the name refers to, so forcing a full re-pull would be pure cost. This
    /// is also what makes `repos_remove_handler`'s failed-toml-write rollback
    /// actually restore the state it detached.
    ///
    /// # Errors
    /// Returns an error if any statement fails.
    pub fn set_service_url(&self, service_id: i64, url: &str) -> Result<()> {
        // Read the current URL first: only a genuine re-point invalidates.
        let previous: Option<String> = self
            .conn
            .query_row(
                "SELECT url FROM services WHERE id = ?1 AND scope = 'shared'",
                params![service_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        self.conn.execute(
            "UPDATE services SET url = ?2 WHERE id = ?1 AND scope = 'shared'",
            params![service_id, url],
        )?;
        if previous.is_some_and(|prev| prev != url) {
            self.conn.execute(
                "DELETE FROM service_domain_pull_state WHERE service_id = ?1",
                params![service_id],
            )?;
        }
        Ok(())
    }

    /// The subscribed (url IS NOT NULL) shared service named `name`, if one exists.
    /// Detached services (url = NULL) are excluded.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    /// Detached shared services (unsubscribed, tags kept — see
    /// [`Db::detach_service`]), with the number of mapping rows each still
    /// contributes. These are invisible to [`Db::list_shared_services`] by
    /// design; this listing is what lets the UI surface them for purge or
    /// re-attach (#240) instead of leaving orphaned tags unaddressable.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_detached_shared_services(&self) -> Result<Vec<DetachedService>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.name,
                    (SELECT COUNT(*) FROM mappings m WHERE m.service_id = s.id)
             FROM services s
             WHERE s.scope = 'shared' AND s.url IS NULL
             ORDER BY s.id",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(DetachedService {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    kept_mappings: r.get::<_, i64>(2)? as u64,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The id of the detached shared service named `name`, if one exists.
    /// Counterpart to [`Db::shared_service_by_name`], which sees only
    /// subscribed (attached) services.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn detached_service_by_name(&self, name: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM services WHERE scope = 'shared' AND url IS NULL AND name = ?1",
                params![name],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn shared_service_by_name(&self, name: &str) -> Result<Option<SharedService>> {
        let svc = self
            .conn
            .query_row(
                "SELECT id, name, url FROM services WHERE scope = 'shared' AND url IS NOT NULL AND name = ?1",
                params![name],
                |r| {
                    Ok(SharedService {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        url: r.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(svc)
    }

    /// Whether ANY shared-scope service row (attached or detached) holds this
    /// name.  The subscribe-time uniqueness probe must use this — not
    /// `shared_service_by_name`, which hides detached rows — because
    /// `subscribe_shared_service` re-attaches a detached row of the same name,
    /// which must never happen implicitly under a server-advertised name.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn shared_service_name_taken(&self, name: &str) -> Result<bool> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM services WHERE scope = 'shared' AND name = ?1 LIMIT 1",
                params![name],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Every subscribed (url IS NOT NULL) shared service, ordered by id.
    /// Detached services (url = NULL) are excluded.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_shared_services(&self) -> Result<Vec<SharedService>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, url FROM services WHERE scope = 'shared' AND url IS NOT NULL ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SharedService {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    url: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The priority of a service (higher wins on conflict).
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn service_priority(&self, service_id: i64) -> Result<i64> {
        let p = self.conn.query_row(
            "SELECT priority FROM services WHERE id = ?1",
            params![service_id],
            |r| r.get(0),
        )?;
        Ok(p)
    }

    /// The unix-seconds timestamp of the last relation pull into `service_id`,
    /// or `None` if it has never been relation-pulled.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn last_relation_pull_at(&self, service_id: i64) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT last_relation_pull_at FROM services WHERE id = ?1",
            params![service_id],
            |r| r.get::<_, Option<i64>>(0),
        )?)
    }

    /// The last incremental relation-pull cursor for `service_id`, or `None` if it
    /// has never been incrementally pulled (fresh, or an old repo using fallback).
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn relation_cursor(&self, service_id: i64) -> Result<Option<i64>> {
        let v: Option<Option<i64>> = self
            .conn
            .query_row(
                "SELECT relation_cursor FROM services WHERE id = ?1",
                params![service_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?;
        Ok(v.flatten())
    }

    // ── Store-generation tracking (#194) ─────────────────────────────────────

    /// The store-generation id last recorded for `service_id`, or `None` if
    /// this service has never advertised one (pre-feature repo or never seeded).
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn service_store_generation(&self, service_id: i64) -> Result<Option<String>> {
        let v: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT store_generation FROM services WHERE id = ?1",
                params![service_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?;
        Ok(v.flatten())
    }

    /// Persist the store-generation id for `service_id`.
    ///
    /// # Errors
    /// Returns an error if the statement fails or no such service exists.
    pub fn set_service_store_generation(&self, service_id: i64, generation: &str) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE services SET store_generation = ?1 WHERE id = ?2",
            params![generation, service_id],
        )?;
        if n == 0 {
            return Err(Error::NotFound(format!("no service with id {service_id}")));
        }
        Ok(())
    }

    /// Reset all incremental-pull cursors for `service_id` in one transaction.
    ///
    /// Sets `relation_cursor` to NULL and deletes all rows in
    /// `service_domain_pull_state` for this service. On the next sync tick the
    /// daemon re-pulls relations and every mapping domain from zero, exactly as
    /// it would on a freshly added service.
    ///
    /// Called when a repo's `store_generation` changes (the server was
    /// re-seeded and seq numbers may have reshuffled).
    ///
    /// # Errors
    /// Returns an error if any statement fails.
    pub fn reset_service_cursors(&self, service_id: i64) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE services SET relation_cursor = NULL WHERE id = ?1",
            params![service_id],
        )?;
        tx.execute(
            "DELETE FROM service_domain_pull_state WHERE service_id = ?1",
            params![service_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The last incremental mapping-pull cursor for `service_id` in `domain`
    /// (`"blake3"` / `"sha256"` — `naiad_netproto::HashDomain`'s wire
    /// spelling), or `None`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn mapping_cursor(&self, service_id: i64, domain: &str) -> Result<Option<i64>> {
        let v: Option<Option<i64>> = self
            .conn
            .query_row(
                "SELECT mapping_cursor FROM service_domain_pull_state
                 WHERE service_id = ?1 AND domain = ?2",
                params![service_id, domain],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?;
        Ok(v.flatten())
    }

    /// The max `files.id` covered by at least one full mapping pull of
    /// `service_id` in `domain`, or `None`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn last_pull_file_marker(&self, service_id: i64, domain: &str) -> Result<Option<i64>> {
        let v: Option<Option<i64>> = self
            .conn
            .query_row(
                "SELECT last_pull_file_marker FROM service_domain_pull_state
                 WHERE service_id = ?1 AND domain = ?2",
                params![service_id, domain],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?;
        Ok(v.flatten())
    }

    /// Store the incremental mapping pull cursor and covered file marker for
    /// one `(service, domain)` pair. Upserts.
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn set_mapping_pull_state(
        &self,
        service_id: i64,
        domain: &str,
        cursor: u64,
        marker: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO service_domain_pull_state
                 (service_id, domain, mapping_cursor, last_pull_file_marker)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(service_id, domain) DO UPDATE SET
                 mapping_cursor = excluded.mapping_cursor,
                 last_pull_file_marker = excluded.last_pull_file_marker",
            params![
                service_id,
                domain,
                i64::try_from(cursor).unwrap_or(i64::MAX),
                marker
            ],
        )?;
        Ok(())
    }

    /// Clear one `(service, domain)` pair's incremental pull state. Other
    /// domains on the same service are untouched.
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn clear_mapping_pull_state(&self, service_id: i64, domain: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM service_domain_pull_state WHERE service_id = ?1 AND domain = ?2",
            params![service_id, domain],
        )?;
        Ok(())
    }

    /// Set a service's priority. Higher number = higher priority on conflict.
    ///
    /// # Errors
    /// Returns [`Error::NotFound`] if no service with `service_id` exists, or an
    /// error if the statement fails.
    pub fn set_service_priority(&self, service_id: i64, priority: i64) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE services SET priority = ?1 WHERE id = ?2",
            params![priority, service_id],
        )?;
        if n == 0 {
            return Err(Error::NotFound(format!("no service with id {service_id}")));
        }
        Ok(())
    }

    /// Read an internal scalar from `app_settings`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn app_setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Upsert an internal scalar into `app_settings`.
    ///
    /// # Errors
    /// Returns an error if the write fails.
    pub fn set_app_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO app_settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ── Push ledger (migration 0043, #292) ───────────────────────────────────

    /// Enumerate the pushable rows for `file_ids` against `repo_service_id`.
    ///
    /// Each `(file_id, tag_id)` appears **at most once**, attributed to the
    /// winning local service. Rows are ordered by `(file_id, tag_id)` so the
    /// preview's counts and the job's work list are the same list.
    ///
    /// `file_ids` is inlined via `int_list` (this crate's existing idiom for
    /// `IN (…)` reads) and must therefore be chunked by the caller at
    /// `PUSH_FILE_CHUNK`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn push_rows_for_files(
        &self,
        repo_service_id: i64,
        file_ids: &[i64],
    ) -> Result<Vec<PushRow>> {
        if file_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = int_list(file_ids.iter().copied());
        let sql = format!(
            "SELECT m.file_id,
                    m.tag_id,
                    m.service_id,
                    (p.tag_id IS NOT NULL) AS pushed
               FROM mappings m
               JOIN services s
                 ON s.id = m.service_id AND s.scope = 'local'
               LEFT JOIN pushed_mappings p
                 ON  p.service_id = ?1
                 AND p.file_id    = m.file_id
                 AND p.tag_id     = m.tag_id
                 AND p.op         = 'add'
              WHERE m.status = 'current'
                AND m.file_id IN ({ids})
              ORDER BY m.file_id, m.tag_id, s.priority DESC, s.id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![repo_service_id], |r| {
                Ok(PushRow {
                    file_id: r.get(0)?,
                    tag_id: r.get(1)?,
                    service_id: r.get(2)?,
                    pushed: r.get::<_, i64>(3)? != 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // §4.3: keep the FIRST row per (file_id, tag_id) — the priority winner —
        // and discard the rest. The ORDER BY groups duplicates adjacently, so a
        // single backwards look is enough. This one line is what makes every
        // count in #292 additive.
        let mut out: Vec<PushRow> = Vec::with_capacity(rows.len());
        for row in rows {
            if out
                .last()
                .is_some_and(|p| p.file_id == row.file_id && p.tag_id == row.tag_id)
            {
                continue;
            }
            out.push(row);
        }
        Ok(out)
    }

    /// Record one pushed row. Idempotent: re-recording refreshes `op` and
    /// `pushed_at`.
    ///
    /// # Errors
    /// Returns an error if the write fails.
    pub fn record_push(
        &self,
        repo_service_id: i64,
        file_id: i64,
        tag_id: i64,
        op: &str,
        at: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO pushed_mappings (service_id, file_id, tag_id, op, pushed_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(service_id, file_id, tag_id)
               DO UPDATE SET op = excluded.op, pushed_at = excluded.pushed_at",
            params![repo_service_id, file_id, tag_id, op, at],
        )?;
        Ok(())
    }

    /// Record a batch in one transaction. Returns the number of entries
    /// submitted — duplicates within the batch collapse onto one row, so this is
    /// statements run, not distinct rows stored.
    /// The job calls this every `PUSH_LEDGER_BATCH` successes.
    ///
    /// # Errors
    /// Returns an error if any write fails; the transaction is then rolled back.
    pub fn record_pushes(
        &self,
        repo_service_id: i64,
        rows: &[(i64, i64)],
        op: &str,
        at: i64,
    ) -> Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO pushed_mappings (service_id, file_id, tag_id, op, pushed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(service_id, file_id, tag_id)
                   DO UPDATE SET op = excluded.op, pushed_at = excluded.pushed_at",
            )?;
            for (file_id, tag_id) in rows {
                stmt.execute(params![repo_service_id, file_id, tag_id, op, at])?;
            }
        }
        tx.commit()?;
        Ok(rows.len())
    }

    /// For one file: the shared-service display names this file's tags have
    /// been pushed to, keyed by RAW `tag_id`, each list sorted by name.
    /// Drives the tag-list chip. Raw ids, not canonical — the caller folds them
    /// through the same raw→canon map `display_tags_detailed` already builds
    /// for `origin`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn pushed_repos_for_file(&self, file_id: i64) -> Result<HashMap<i64, Vec<String>>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.tag_id, s.name
               FROM pushed_mappings p
               JOIN services s ON s.id = p.service_id
              WHERE p.file_id = ?1 AND p.op = 'add'
              ORDER BY s.name",
        )?;
        let rows = stmt.query_map(params![file_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out: HashMap<i64, Vec<String>> = HashMap::new();
        for row in rows {
            let (tag_id, name) = row?;
            out.entry(tag_id).or_default().push(name);
        }
        Ok(out)
    }

    /// Every local tag service with its display name and origin, ordered
    /// `priority DESC, id ASC` — the same attribution order
    /// [`Db::push_rows_for_files`] resolves in, so a caller can render the list
    /// top-down as "who wins what".
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn local_services(&self) -> Result<Vec<LocalService>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, origin
               FROM services
              WHERE scope = 'local'
              ORDER BY priority DESC, id ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(LocalService {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    origin: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Resolve a batch of interned tag ids back to their [`Tag`]s. One query for
    /// the whole batch — the push job resolves a work list's tag text under a
    /// single brief lock rather than a query per row.
    ///
    /// Ids with no `tags` row are simply absent from the map.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn tags_by_ids(&self, tag_ids: &[i64]) -> Result<HashMap<i64, Tag>> {
        if tag_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids = int_list(tag_ids.iter().copied());
        // `namespace`/`subtag` first: `row_to_tag` reads columns 0 and 1.
        let sql = format!("SELECT namespace, subtag, id FROM tags WHERE id IN ({ids})");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(2)?, row_to_tag(r)?)))?;
        let mut out = HashMap::with_capacity(tag_ids.len());
        for row in rows {
            let (id, tag) = row?;
            out.insert(id, tag);
        }
        Ok(out)
    }

    // ── Saved-searches CRUD (migration 0042) ─────────────────────────────────

    /// List all saved searches ordered by `sort_pos, id`.
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn list_saved_searches(&self) -> Result<Vec<SavedSearch>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, query FROM saved_searches ORDER BY sort_pos, id")?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SavedSearch {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    query: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Insert a new saved search. `sort_pos` is assigned as `max(sort_pos)+1`
    /// (or 0 when the table is empty). `name` falls back to `query` when blank;
    /// both are trimmed. Returns the created row.
    ///
    /// # Errors
    /// Returns an error if any statement fails.
    pub fn insert_saved_search(&self, name: &str, query: &str) -> Result<SavedSearch> {
        let query_trimmed = query.trim().to_string();
        let name_trimmed = {
            let n = name.trim();
            if n.is_empty() {
                query_trimmed.clone()
            } else {
                n.to_string()
            }
        };
        let next_pos: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(sort_pos) + 1, 0) FROM saved_searches",
            [],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO saved_searches (name, query, sort_pos) VALUES (?1, ?2, ?3)",
            params![name_trimmed, query_trimmed, next_pos],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(SavedSearch {
            id,
            name: name_trimmed,
            query: query_trimmed,
        })
    }

    /// Delete a saved search by id. Returns `false` when no such id exists.
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn delete_saved_search(&self, id: i64) -> Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM saved_searches WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    /// Reorder saved searches. `ids` must contain exactly the current set of ids
    /// (no unknowns, no duplicates). Each id is assigned `sort_pos = index`.
    /// Ids present in the table but absent from `ids` are appended after the listed
    /// ones in their existing relative order.
    ///
    /// Returns [`Error::Invalid`] if any id in `ids` is unknown or duplicated.
    ///
    /// # Errors
    /// Returns an error if any statement or transaction fails.
    pub fn reorder_saved_searches(&self, ids: &[i64]) -> Result<()> {
        // Validate: no duplicates in the input.
        let mut seen = std::collections::HashSet::new();
        for &id in ids {
            if !seen.insert(id) {
                return Err(Error::Invalid(format!("duplicate id {id} in reorder list")));
            }
        }

        // Fetch all current ids to detect unknowns and missing ids.
        let current: Vec<i64> = {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM saved_searches ORDER BY sort_pos, id")?;
            stmt.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let current_set: std::collections::HashSet<i64> = current.iter().copied().collect();

        // Validate: no unknown ids.
        for &id in ids {
            if !current_set.contains(&id) {
                return Err(Error::Invalid(format!("unknown id {id} in reorder list")));
            }
        }

        // Build final ordering: listed ids first, then unlisted in existing order.
        let mut final_order: Vec<i64> = ids.to_vec();
        for &existing_id in &current {
            if !seen.contains(&existing_id) {
                final_order.push(existing_id);
            }
        }

        // Apply in one transaction.
        let tx = self.conn.unchecked_transaction()?;
        for (pos, &id) in final_order.iter().enumerate() {
            tx.execute(
                "UPDATE saved_searches SET sort_pos = ?1 WHERE id = ?2",
                params![pos as i64, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Add a block rule, validating and normalizing `target` by `kind`:
    /// a `Tag` is parsed and stored as `ns:subtag`; a `TagPattern` is validated
    /// and stored in canonical form (lowercased, whitespace-collapsed); an
    /// `Author` must be 64 hex chars (lowercased). Idempotent under
    /// `UNIQUE(kind, target)` — re-adding an existing rule returns its id
    /// without changing it; when the rule already exists, the `note` argument
    /// is ignored (the existing row, including its note, is left unchanged).
    /// Returns the rule id.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] if `target` is malformed for `kind`, or an
    /// error if a statement fails.
    pub fn add_block_rule(&self, kind: BlockKind, target: &str, note: Option<&str>) -> Result<i64> {
        let normalized = match kind {
            BlockKind::Tag => Tag::parse(target)
                .map_err(|e| Error::Invalid(e.to_string()))?
                .to_string(),
            BlockKind::TagPattern => TagPattern::parse(target)
                .map_err(|e| Error::Invalid(e.to_string()))?
                .to_string(),
            BlockKind::Author => {
                let t = target.trim().to_lowercase();
                if t.len() != 64 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(Error::Invalid(format!(
                        "author must be 64 hex chars, got {target:?}"
                    )));
                }
                t
            }
        };
        self.conn.execute(
            "INSERT INTO block_rules (kind, target, note, created_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(kind, target) DO NOTHING",
            params![kind.as_str(), normalized, note, unix_now()],
        )?;
        let id = self.conn.query_row(
            "SELECT id FROM block_rules WHERE kind = ?1 AND target = ?2",
            params![kind.as_str(), normalized],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    /// Every block rule, ordered by id.
    ///
    /// # Errors
    /// Returns an error if a query fails, or [`Error::Invalid`] if a stored kind
    /// is unrecognized (should not happen for rows this code wrote).
    pub fn list_block_rules(&self) -> Result<Vec<BlockRule>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, kind, target, note, created_at FROM block_rules ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, kind, target, note, created_at) in rows {
            out.push(BlockRule {
                id,
                kind: BlockKind::parse(&kind)?,
                target,
                note,
                created_at,
            });
        }
        Ok(out)
    }

    /// Remove a block rule by id.
    ///
    /// # Errors
    /// Returns [`Error::NotFound`] if no rule has that id, or an error if the
    /// statement fails.
    pub fn remove_block_rule(&self, id: i64) -> Result<()> {
        let n = self
            .conn
            .execute("DELETE FROM block_rules WHERE id = ?1", params![id])?;
        if n == 0 {
            return Err(Error::NotFound(format!("no block rule with id {id}")));
        }
        Ok(())
    }

    /// Add a mapping rejection (local hide). Idempotent.
    ///
    /// # Errors
    /// Returns an error if any statement fails.
    pub fn add_rejection(
        &self,
        service_id: i64,
        file_id: i64,
        tag_id: i64,
        note: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO mapping_rejections
               (service_id, file_id, tag_id, note, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![service_id, file_id, tag_id, note, unix_now()],
        )?;
        Ok(())
    }

    /// Undo a rejection. Idempotent.
    ///
    /// # Errors
    /// Returns an error if the delete fails.
    pub fn remove_rejection(&self, service_id: i64, file_id: i64, tag_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM mapping_rejections
             WHERE service_id = ?1 AND file_id = ?2 AND tag_id = ?3",
            params![service_id, file_id, tag_id],
        )?;
        Ok(())
    }

    /// All rejections, optionally scoped to one file (the per-file "Rejected"
    /// disclosure). Joins `tags`/`services` for display names.
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn list_rejections(&self, file_id: Option<i64>) -> Result<Vec<Rejection>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.service_id, sv.name, r.file_id, r.tag_id, t.namespace || ':' || t.subtag,
                    r.note, r.created_at, f.blake3
               FROM mapping_rejections r
               JOIN services sv ON sv.id = r.service_id
               JOIN tags t ON t.id = r.tag_id
               JOIN files f ON f.id = r.file_id
              WHERE (?1 IS NULL OR r.file_id = ?1)
              ORDER BY r.created_at DESC",
        )?;
        let rows = stmt
            .query_map(params![file_id], |r| {
                Ok(Rejection {
                    service_id: r.get(0)?,
                    service: r.get(1)?,
                    file_id: r.get(2)?,
                    tag_id: r.get(3)?,
                    tag: r.get(4)?,
                    note: r.get(5)?,
                    created_at: r.get(6)?,
                    hash: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ── contributor identity (ADR 0020 §6, migration 0029) ───────────────────

    /// Return the contributor identity row for `service_id`.
    ///
    /// # Errors
    /// Returns an error if the service does not exist or a query fails.
    pub fn contributor_identity(&self, service_id: i64) -> Result<ContributorIdentity> {
        let repo_anchor = self.conn.query_row(
            "SELECT repo_anchor FROM services WHERE id = ?1",
            params![service_id],
            |r| r.get::<_, Option<String>>(0),
        )?;
        Ok(ContributorIdentity { repo_anchor })
    }

    /// Freeze the derivation anchor for `service_id` to `anchor`. A second call
    /// with a different value is a **no-op** — the anchor is written once and
    /// never updated (ADR 0020 §6: a #83 rotation moves the verification pin,
    /// never this anchor).
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn freeze_repo_anchor(&self, service_id: i64, anchor: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE services SET repo_anchor = ?2
             WHERE id = ?1 AND repo_anchor IS NULL",
            params![service_id, anchor],
        )?;
        Ok(())
    }

    /// The service ids a read should draw from, ordered highest-priority first
    /// (ties broken by ascending id). `LocalOnly` yields every local service
    /// (all `scope = 'local'` rows) so that mappings on any local service are
    /// included.
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn included_services(&self, scope: ReadScope) -> Result<Vec<i64>> {
        match scope {
            ReadScope::LocalOnly => self.local_service_ids(),
            ReadScope::Merged => {
                let mut stmt = self
                    .conn
                    .prepare("SELECT id FROM services ORDER BY priority DESC, id ASC")?;
                let ids = stmt
                    .query_map([], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(ids)
            }
        }
    }

    /// Replace this shared service's mappings with the owned entries from a pulled
    /// snapshot, authoritatively for **every** domain. A shared service is sourced
    /// entirely from its one repo, so each pull is authoritative: all of the
    /// service's mappings are cleared, then every owned `(hash, tag)` is
    /// reinserted. This makes upstream *removes* propagate (a retracted tag is
    /// simply absent from the next snapshot). Only this `service_id` is touched —
    /// the local service is untouched.
    ///
    /// Rows are written with the native-domain provenance bit. Use
    /// [`Db::merge_pulled_mappings_in_domain`] for a repo that serves more than
    /// one hash domain: this function's whole-service `DELETE` would wipe the
    /// other domain's rows (#151).
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn merge_pulled_mappings(
        &self,
        service_id: i64,
        entries: &[(Hash, Vec<Tag>)],
    ) -> Result<MergeStats> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM mappings WHERE service_id = ?1",
            params![service_id],
        )?;
        let mut stats = MergeStats::default();
        // Per-call caches. Both are built here and dropped when the call
        // returns, so a rolled-back transaction can never leave ids for
        // uncommitted tag rows visible to a later call. `intern_tag_cached`
        // consults `pending` as well as `cache`, so tags repeated within this
        // call still resolve from memory rather than re-querying.
        let local_cache = TagCache::new();
        let mut pending = TagCache::new();
        for (hash, tags) in entries {
            let Some(file_id) = self.file_id_by_hash(hash)? else {
                continue; // not in the library; download discarded, never stored
            };
            stats.matched_files += 1;
            for tag in tags {
                let tag_id = self.intern_tag_cached(tag, &local_cache, &mut pending)?;
                let changed = tx.execute(
                    "INSERT INTO mappings
                         (file_id, tag_id, service_id, status, created_at)
                     VALUES (?1, ?2, ?3, 'current', ?4)
                     ON CONFLICT(file_id, tag_id, service_id) DO NOTHING",
                    params![file_id, tag_id, service_id, unix_now()],
                )?;
                stats.mappings += changed as u64;
            }
        }
        tx.commit()?;
        tracing::debug!(target: "db", service_id, matched = stats.matched_files, mappings = stats.mappings, "merged pulled mappings (snapshot)");
        Ok(stats)
    }

    /// The mappings a service currently carries, shaped as [`MergeStats`].
    ///
    /// Used to report a dual-domain pull's result (#151): the two domain legs
    /// merge independently, so their individual stats cannot simply be summed —
    /// a file both domains matched would be counted twice, and an incremental
    /// leg's numbers describe only what changed. Reading the merged totals once
    /// avoids both problems.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn service_mapping_stats(&self, service_id: i64) -> Result<MergeStats> {
        let (matched_files, mappings) = self.conn.query_row(
            "SELECT COUNT(DISTINCT file_id), COUNT(*) FROM mappings WHERE service_id = ?1",
            params![service_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?;
        Ok(MergeStats {
            matched_files: matched_files.max(0) as u64,
            mappings: mappings.max(0) as u64,
        })
    }

    /// The mappings a service carries for `hashes`, shaped as [`MergeStats`].
    ///
    /// The file-scoped counterpart of [`Db::service_mapping_stats`], used to
    /// report a per-file pull that merged each domain separately (#151).
    /// `matched_files` counts requested files that ended up with at least one
    /// mapping on this service, which is the same population the single-merge
    /// form used to report: a requested file upstream sent nothing for has all
    /// of its rows authoritatively removed, so it contributes zero either way.
    /// Hashes not in the library are skipped, as everywhere else.
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn file_mapping_stats(&self, service_id: i64, hashes: &[Hash]) -> Result<MergeStats> {
        let mut stats = MergeStats::default();
        let mut stmt = self.conn.prepare_cached(
            "SELECT COUNT(*) FROM mappings WHERE service_id = ?1 AND file_id = ?2",
        )?;
        for hash in hashes {
            let Some(file_id) = self.file_id_by_hash(hash)? else {
                continue;
            };
            let n: i64 = stmt.query_row(params![service_id, file_id], |r| r.get(0))?;
            if n > 0 {
                stats.matched_files += 1;
                stats.mappings += n.max(0) as u64;
            }
        }
        Ok(stats)
    }

    /// Domain-scoped variant of [`Db::merge_pulled_mappings`]: authoritative for
    /// `domain` across the whole service, and for that domain only.
    ///
    /// This is the primitive that lets a dual-domain repo pull each domain
    /// independently (#151). Instead of deleting the service's rows outright, it
    /// retracts only this domain's provenance bit, re-asserts it for the pulled
    /// entries, and finally reaps rows no domain supplies any more. A row that
    /// the other domain still supplies keeps a non-zero mask and survives, so
    /// the two legs of a dual-domain pull cannot destroy each other's work.
    ///
    /// `mappings` in the returned stats counts the rows this domain supplies
    /// after the merge, not the rows newly inserted by it — a re-asserted row is
    /// indistinguishable from a fresh one once the mask is set, and the previous
    /// whole-service behaviour (delete everything, re-insert everything) made the
    /// two identical anyway.
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn merge_pulled_mappings_in_domain(
        &self,
        service_id: i64,
        domain: &str,
        entries: TaggedEntries<'_>,
    ) -> Result<MergeStats> {
        let bit = domain_bit(domain);
        let tx = self.conn.unchecked_transaction()?;

        // Retract this domain's claim service-wide, in two steps that look
        // redundant but are the difference between this merge costing the same
        // as the whole-service one and costing 2.5x more (measured at 4.28M
        // rows; see docs/perf/2026-07-28-issue-151-*).
        //
        // Rows THIS domain alone supplies — the overwhelming majority — are
        // deleted outright, exactly as `merge_pulled_mappings` would, so their
        // re-insert below takes the cheap empty-slot path. Only rows shared with
        // another domain need the read-modify-write bit clear, and there are
        // normally few of them.
        //
        // Doing the bit clear for everything instead would rewrite all 4.28M
        // rows here and then rewrite them AGAIN via `ON CONFLICT DO UPDATE`,
        // paying the row triggers twice over.
        tx.execute(
            "DELETE FROM mappings WHERE service_id = ?1 AND domains = ?2",
            params![service_id, bit],
        )?;
        tx.execute(
            "UPDATE mappings SET domains = domains & ~?2
              WHERE service_id = ?1 AND domains & ?2 <> 0",
            params![service_id, bit],
        )?;

        let mut stats = MergeStats::default();
        // Per-call caches. Both are built here and dropped when the call
        // returns, so a rolled-back transaction can never leave ids for
        // uncommitted tag rows visible to a later call. `intern_tag_cached`
        // consults `pending` as well as `cache`, so tags repeated within this
        // call still resolve from memory rather than re-querying.
        let local_cache = TagCache::new();
        let mut pending = TagCache::new();
        let mut origin_cache: std::collections::HashMap<String, i64> =
            std::collections::HashMap::new();
        for (hash, tags) in entries {
            let Some(file_id) = self.file_id_by_hash(hash)? else {
                continue; // not in the library; download discarded, never stored
            };
            stats.matched_files += 1;
            for (tag, origin) in tags {
                let tag_id = self.intern_tag_cached(tag, &local_cache, &mut pending)?;
                let origin_id: Option<i64> = match origin {
                    Some(name) => Some(self.intern_origin_cached(name, &mut origin_cache)?),
                    None => None,
                };
                // Re-assert this domain's bit. `DO UPDATE` rather than
                // `DO NOTHING`: the row may survive because the other domain
                // also supplies it, in which case the bit must go back on.
                //
                // The conflict clause sets `domains` and nothing else. Adding
                // `status = 'current'` here would be a no-op in value — every
                // pulled row is already 'current' — but it would put `status` in
                // the UPDATE's column list and so fire
                // `mappings_completion_counts_after_update`, a three-statement
                // trigger, once per row. That alone accounted for most of a 2.5x
                // regression against the whole-service merge.
                //
                // origin_id rides the INSERT only. It is DELIBERATELY absent from
                // the DO UPDATE SET below: the conflict clause must touch only
                // `domains` so the AFTER UPDATE OF completion-count trigger does
                // not fire per row (#151/0034 perf rule — the trigger fires on the
                // column LIST, not on value change). Consequence: a row supplied by
                // two domains keeps the FIRST domain's origin, which is acceptable
                // for coarse asserted metadata (this merge DELETEs-then-reinserts
                // rows a domain solely supplies, so those get a fresh origin_id).
                tx.execute(
                    "INSERT INTO mappings
                         (file_id, tag_id, service_id, status, created_at, domains, origin_id)
                     VALUES (?1, ?2, ?3, 'current', ?4, ?5, ?6)
                     ON CONFLICT(file_id, tag_id, service_id) DO UPDATE SET
                         domains = domains | ?5",
                    params![file_id, tag_id, service_id, unix_now(), bit, origin_id],
                )?;
                stats.mappings += 1;
            }
        }

        // No reap pass is needed, and adding one would cost a full scan of the
        // service for nothing. The two retraction statements above leave no row
        // at mask 0: rows this domain alone supplied were DELETEd outright, and
        // a shared row only ever loses one of its >= 2 bits. Every write path
        // keeps `domains` non-zero, and the column is NOT NULL DEFAULT 1.
        tx.commit()?;
        tracing::debug!(target: "db", service_id, domain, matched = stats.matched_files, mappings = stats.mappings, "merged pulled mappings (domain-scoped snapshot)");
        Ok(stats)
    }

    /// Like [`Db::merge_pulled_mappings_in_domain`] but with an optional
    /// progress callback (#270). `progress` fires every [`APPLY_PROGRESS_STRIDE`]
    /// entries and once unconditionally at the end; `None` is byte-identical to
    /// the non-progress variant. Used by the full-repo pull path for a log-only
    /// closure (no SSE).
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn merge_pulled_mappings_in_domain_with_progress(
        &self,
        service_id: i64,
        domain: &str,
        entries: TaggedEntries<'_>,
        progress: Option<&mut dyn FnMut(MergeProgress)>,
    ) -> Result<MergeStats> {
        self.merge_pulled_mappings_in_domain_stride(
            service_id,
            domain,
            entries,
            progress,
            APPLY_PROGRESS_STRIDE,
        )
    }

    /// Stride-parameterised core for full-repo domain merge with progress (#270).
    fn merge_pulled_mappings_in_domain_stride(
        &self,
        service_id: i64,
        domain: &str,
        entries: TaggedEntries<'_>,
        mut progress: Option<&mut dyn FnMut(MergeProgress)>,
        stride: usize,
    ) -> Result<MergeStats> {
        let bit = domain_bit(domain);
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM mappings WHERE service_id = ?1 AND domains = ?2",
            params![service_id, bit],
        )?;
        tx.execute(
            "UPDATE mappings SET domains = domains & ~?2
              WHERE service_id = ?1 AND domains & ?2 <> 0",
            params![service_id, bit],
        )?;
        let mut stats = MergeStats::default();
        let local_cache = TagCache::new();
        let mut pending = TagCache::new();
        let mut origin_cache: std::collections::HashMap<String, i64> =
            std::collections::HashMap::new();
        let total = entries.len() as u64;
        let stride = stride.max(1);
        let mut done: u64 = 0;
        for (hash, tags) in entries {
            let Some(file_id) = self.file_id_by_hash(hash)? else {
                done += 1;
                if done % stride as u64 == 0 {
                    if let Some(ref mut p) = progress {
                        p(MergeProgress {
                            files_done: done,
                            files_total: total,
                            mappings: stats.mappings,
                            sub: MergeSub::Writing,
                        });
                    }
                }
                continue;
            };
            stats.matched_files += 1;
            for (tag, origin) in tags {
                let tag_id = self.intern_tag_cached(tag, &local_cache, &mut pending)?;
                let origin_id: Option<i64> = match origin {
                    Some(name) => Some(self.intern_origin_cached(name, &mut origin_cache)?),
                    None => None,
                };
                tx.execute(
                    "INSERT INTO mappings
                         (file_id, tag_id, service_id, status, created_at, domains, origin_id)
                     VALUES (?1, ?2, ?3, 'current', ?4, ?5, ?6)
                     ON CONFLICT(file_id, tag_id, service_id) DO UPDATE SET
                         domains = domains | ?5",
                    params![file_id, tag_id, service_id, unix_now(), bit, origin_id],
                )?;
                stats.mappings += 1;
            }
            done += 1;
            if done % stride as u64 == 0 {
                if let Some(ref mut p) = progress {
                    p(MergeProgress {
                        files_done: done,
                        files_total: total,
                        mappings: stats.mappings,
                        sub: MergeSub::Writing,
                    });
                }
            }
        }
        // Unconditional final tick (#270).
        if let Some(ref mut p) = progress {
            p(MergeProgress {
                files_done: done,
                files_total: total,
                mappings: stats.mappings,
                sub: MergeSub::Writing,
            });
        }
        tx.commit()?;
        tracing::debug!(target: "db", service_id, domain, matched = stats.matched_files, mappings = stats.mappings, "merged pulled mappings (domain-scoped snapshot)");
        Ok(stats)
    }

    /// File-scoped variant of [`Db::merge_pulled_mappings`]: authoritative only
    /// for `hashes`. Rows for other files on this service are untouched, so a
    /// per-file pull can never wipe the rest of a repo service. Entries whose
    /// hash is not requested or not in the library are discarded, never stored.
    ///
    /// `matched_files` counts only requested files for which upstream sent at
    /// least one entry (i.e. files that appear in `entries`). A requested file
    /// absent from `entries` is still authoritatively cleared — all its mappings
    /// on this service are deleted — but it is not counted in `matched_files`.
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn merge_pulled_mappings_for_files(
        &self,
        service_id: i64,
        hashes: &[Hash],
        entries: TaggedEntries<'_>,
    ) -> Result<MergeStats> {
        self.merge_for_files_masked(service_id, hashes, entries, None, None)
    }

    /// Domain-scoped variant of [`Db::merge_pulled_mappings_for_files`]:
    /// authoritative for `hashes` **within `domain` only**.
    ///
    /// Rows for the requested files that another domain still supplies keep a
    /// non-zero provenance mask and survive, so a per-file pull against a
    /// dual-domain repo can run one merge per domain instead of coalescing every
    /// domain's entries into a single call (#151, and it retires the one-merge
    /// constraint #143 was written under).
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn merge_pulled_mappings_for_files_in_domain(
        &self,
        service_id: i64,
        hashes: &[Hash],
        domain: &str,
        entries: TaggedEntries<'_>,
    ) -> Result<MergeStats> {
        self.merge_for_files_masked(service_id, hashes, entries, Some(domain_bit(domain)), None)
    }

    /// Like [`Db::merge_pulled_mappings_for_files_in_domain`] but with an
    /// optional progress callback (#270). `progress` is invoked every
    /// [`APPLY_PROGRESS_STRIDE`] files and once unconditionally at the end of
    /// each pass; `None` is byte-identical to the non-progress variant.
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn merge_pulled_mappings_for_files_in_domain_with_progress(
        &self,
        service_id: i64,
        hashes: &[Hash],
        domain: &str,
        entries: TaggedEntries<'_>,
        progress: Option<&mut dyn FnMut(MergeProgress)>,
    ) -> Result<MergeStats> {
        self.merge_for_files_masked(
            service_id,
            hashes,
            entries,
            Some(domain_bit(domain)),
            progress,
        )
    }

    /// Shared implementation of the two file-scoped merges.
    ///
    /// `bit` selects the provenance scope: `None` is authoritative for every
    /// domain (the whole-service semantics older callers rely on), `Some(bit)`
    /// only for that domain's rows. In the `Some` case a removal clears the bit
    /// rather than deleting the row outright, and rows are reaped only once no
    /// domain supplies them.
    ///
    /// `progress` is an optional per-stride callback; `None` is byte-identical
    /// to the pre-#270 behaviour (#270).
    fn merge_for_files_masked(
        &self,
        service_id: i64,
        hashes: &[Hash],
        entries: TaggedEntries<'_>,
        bit: Option<i64>,
        progress: Option<&mut dyn FnMut(MergeProgress)>,
    ) -> Result<MergeStats> {
        self.merge_for_files_masked_stride(
            service_id,
            hashes,
            entries,
            bit,
            progress,
            APPLY_PROGRESS_STRIDE,
            APPLY_TICK_MIN_INTERVAL,
            APPLY_COMMIT_CHUNK,
            None,
        )
    }

    /// Stride-parameterised core of [`merge_for_files_masked`]. The `stride`
    /// parameter overrides [`APPLY_PROGRESS_STRIDE`]; used in tests to drive a
    /// small number of files through more callback ticks without a huge fixture.
    /// `fail_at` is a test-only seam: when `Some(k)`, the merge returns an
    /// error the moment `writing_done` reaches `k`, to exercise the
    /// committed-prefix path (#280 §8.1).
    #[allow(clippy::too_many_arguments)] // stride/interval/chunk/fail_at test seams on one logical op
    fn merge_for_files_masked_stride(
        &self,
        service_id: i64,
        hashes: &[Hash],
        entries: TaggedEntries<'_>,
        bit: Option<i64>,
        mut progress: Option<&mut dyn FnMut(MergeProgress)>,
        stride: usize,
        tick_min_interval: Duration,
        commit_chunk: usize,
        fail_at: Option<u64>,
    ) -> Result<MergeStats> {
        // `None` writes the native bit and treats every row as in scope, which
        // reproduces the pre-#151 behaviour exactly.
        let write_bit = bit.unwrap_or(DOMAIN_BIT_BLAKE3);
        let requested: HashSet<&Hash> = hashes.iter().collect();
        // Raise the page cache for the merge; restored on drop (after `tx`).
        let _cache_guard = CacheSizeGuard::raise(&self.conn, APPLY_MERGE_CACHE_SIZE)?;
        let mut tx = self.conn.unchecked_transaction()?;
        let mut stats = MergeStats::default();
        // Per-call caches. Both are built here and dropped when the call
        // returns, so a rolled-back transaction can never leave ids for
        // uncommitted tag rows visible to a later call. `intern_tag_cached`
        // consults `pending` as well as `cache`, so tags repeated within this
        // call still resolve from memory rather than re-querying.
        let local_cache = TagCache::new();
        let mut pending = TagCache::new();
        let mut origin_cache: std::collections::HashMap<String, i64> =
            std::collections::HashMap::new();

        let total = hashes.len() as u64;
        // stride > 0 is guaranteed by APPLY_PROGRESS_STRIDE; tests may pass a
        // small override via merge_for_files_masked_stride.
        let stride = stride.max(1);
        // Same guard for the commit cadence: a zero override would panic on
        // `% 0` at the chunk boundary; 1 means "commit after every file".
        let commit_chunk = commit_chunk.max(1);
        // Wall-clock floor so a slow leg still ticks (#280 §5.4). Reset on
        // every emission; a time tick re-emits the current counters, so
        // files_done never decreases (monotonic — #270/#279 preserved).
        let mut last_tick = Instant::now();
        let merge_started = Instant::now();

        // Pass 1: resolve file ids and intern tag ids for every entry in
        // `requested`. Doing this once avoids a second `file_id_by_hash` lookup
        // in the diff loop below. Origin is recorded per (file_id, tag_id) so it
        // can be carried into the net-new INSERT without a second pass over entries.
        let mut resolved: HashMap<&Hash, i64> = HashMap::new();
        let mut new_tags_by_file: HashMap<i64, HashSet<i64>> = HashMap::new();
        let mut new_origin_by_file_tag: HashMap<(i64, i64), Option<i64>> = HashMap::new();
        let mut interning_done: u64 = 0;
        for (hash, tags) in entries {
            if !requested.contains(hash) {
                continue;
            }
            let Some(file_id) = self.file_id_by_hash(hash)? else {
                // Count even entries absent from the library so stride ticks stay
                // proportional to entries processed (not files found).
                interning_done += 1;
                if interning_done % stride as u64 == 0 || last_tick.elapsed() >= tick_min_interval {
                    if let Some(ref mut p) = progress {
                        p(MergeProgress {
                            files_done: interning_done,
                            files_total: total,
                            mappings: stats.mappings,
                            sub: MergeSub::Interning,
                        });
                    }
                    last_tick = Instant::now();
                }
                continue;
            };
            resolved.insert(hash, file_id);
            stats.matched_files += 1;
            let mut tag_ids: HashSet<i64> = HashSet::new();
            for (tag, origin) in tags {
                let tag_id = self.intern_tag_cached(tag, &local_cache, &mut pending)?;
                let origin_id: Option<i64> = match origin {
                    Some(name) => Some(self.intern_origin_cached(name, &mut origin_cache)?),
                    None => None,
                };
                new_origin_by_file_tag.insert((file_id, tag_id), origin_id);
                tag_ids.insert(tag_id);
            }
            new_tags_by_file.insert(file_id, tag_ids);
            interning_done += 1;
            if interning_done % stride as u64 == 0 || last_tick.elapsed() >= tick_min_interval {
                if let Some(ref mut p) = progress {
                    p(MergeProgress {
                        files_done: interning_done,
                        files_total: total,
                        mappings: stats.mappings,
                        sub: MergeSub::Interning,
                    });
                }
                last_tick = Instant::now();
            }
        }
        // Unconditional final tick for pass 1 — always fires, even if interning_done
        // is an exact stride multiple (then the last mid-loop tick already fired
        // and this final call is a duplicate; callers must be idempotent at the
        // boundary, but the spec requires the final call be unconditional).
        if let Some(ref mut p) = progress {
            p(MergeProgress {
                files_done: interning_done,
                files_total: total,
                mappings: stats.mappings,
                sub: MergeSub::Interning,
            });
        }

        // Pass 2: for each requested hash, diff current vs new and apply.
        // Re-use the resolved file id from the first pass; fall back to a DB
        // lookup only for hashes that appeared in `hashes` but not in `entries`.
        let mut writing_done: u64 = 0;
        // Iterate resolved files in ascending file_id order for B-tree write
        // locality on the UNIQUE(file_id,…) and idx_mappings_file_id indexes
        // (#280 §5.3). Unresolved/absent hashes (present in `hashes` but not in
        // `entries` or not in the library) follow in their original order and
        // keep the file_id_by_hash fallback in the loop body; every hash is
        // still visited exactly once, so writing_done still reaches `total`.
        let ordered: Vec<&Hash> = {
            let mut resolved_pairs: Vec<(i64, &Hash)> = Vec::with_capacity(resolved.len());
            let mut unresolved: Vec<&Hash> = Vec::new();
            for h in hashes {
                match resolved.get(h) {
                    Some(&fid) => resolved_pairs.push((fid, h)),
                    None => unresolved.push(h),
                }
            }
            resolved_pairs.sort_unstable_by_key(|&(fid, _)| fid);
            let mut ordered = Vec::with_capacity(hashes.len());
            ordered.extend(resolved_pairs.into_iter().map(|(_, h)| h));
            ordered.extend(unresolved);
            ordered
        };
        for hash in ordered {
            let file_id = match resolved.get(hash) {
                Some(&fid) => fid,
                None => match self.file_id_by_hash(hash)? {
                    Some(fid) => fid,
                    None => {
                        writing_done += 1;
                        if writing_done % stride as u64 == 0
                            || last_tick.elapsed() >= tick_min_interval
                        {
                            if let Some(ref mut p) = progress {
                                p(MergeProgress {
                                    files_done: writing_done,
                                    files_total: total,
                                    mappings: stats.mappings,
                                    sub: MergeSub::Writing,
                                });
                            }
                            last_tick = Instant::now();
                        }
                        // Chunked commit (#280 §5.1): end the transaction periodically so the
                        // WAL is reclaimed by autocheckpoint + journal_size_limit (#232) and
                        // a crash leaves a durable committed prefix (#280 §6). The boundary
                        // falls between files, never mid-file — the committed prefix is a set
                        // of fully-correct files.
                        if writing_done % commit_chunk as u64 == 0 {
                            tx.commit()?;
                            tx = self.conn.unchecked_transaction()?;
                            tracing::debug!(
                                target: "db",
                                service_id,
                                writing_done,
                                mappings = stats.mappings,
                                elapsed_ms = merge_started.elapsed().as_millis() as u64,
                                "applying pulled mappings (chunk committed)"
                            );
                        }
                        // Test-only failure injection (#280 §8.1).
                        if let Some(k) = fail_at {
                            if writing_done == k {
                                return Err(Error::Invalid(format!(
                                    "injected apply failure at {k}"
                                )));
                            }
                        }
                        continue;
                    }
                },
            };
            let new_tag_ids = new_tags_by_file.get(&file_id).cloned().unwrap_or_default();

            // Read the current tag_ids for this file on this service. When a
            // domain is selected, only rows that domain supplies are in scope —
            // the other domain's rows are none of this merge's business.
            let current_tag_ids: HashSet<i64> = match bit {
                None => {
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT tag_id FROM mappings WHERE file_id = ?1 AND service_id = ?2",
                    )?;
                    stmt.query_map(params![file_id, service_id], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?
                }
                Some(bit) => {
                    let mut stmt = self.conn.prepare_cached(
                        "SELECT tag_id FROM mappings
                          WHERE file_id = ?1 AND service_id = ?2 AND domains & ?3 <> 0",
                    )?;
                    stmt.query_map(params![file_id, service_id, bit], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?
                }
            };

            // Apply upstream's removals. Whole-service scope deletes the row;
            // domain scope only retracts this domain's claim, leaving a row the
            // other domain still supplies in place.
            for &tag_id in current_tag_ids.difference(&new_tag_ids) {
                match bit {
                    None => {
                        tx.execute(
                            "DELETE FROM mappings
                              WHERE service_id = ?1 AND file_id = ?2 AND tag_id = ?3",
                            params![service_id, file_id, tag_id],
                        )?;
                    }
                    Some(bit) => {
                        tx.execute(
                            "UPDATE mappings SET domains = domains & ~?4
                              WHERE service_id = ?1 AND file_id = ?2 AND tag_id = ?3",
                            params![service_id, file_id, tag_id, bit],
                        )?;
                    }
                }
            }

            // Insert net-new tags. The diff guarantees these are absent *for
            // this scope*, but under domain scope the row may still exist
            // carrying only the other domain's bit, so the conflict clause ORs
            // this domain in rather than assuming a fresh insert.
            //
            // origin_id rides the INSERT only. It is DELIBERATELY absent from
            // the DO UPDATE SET below: the conflict clause must touch only
            // `domains` and `status` so the AFTER UPDATE OF completion-count
            // trigger does not fire per row on origin changes (#151/0034 perf
            // rule — the trigger fires on the column LIST, not on value change).
            // Consequence: a row supplied by two domains keeps the FIRST domain's
            // origin, which is acceptable for coarse asserted metadata.
            for &tag_id in new_tag_ids.difference(&current_tag_ids) {
                let origin_id: Option<i64> = new_origin_by_file_tag
                    .get(&(file_id, tag_id))
                    .copied()
                    .flatten();
                tx.execute(
                    "INSERT INTO mappings
                         (file_id, tag_id, service_id, status, created_at, domains, origin_id)
                     VALUES (?1, ?2, ?3, 'current', ?4, ?5, ?6)
                     ON CONFLICT(file_id, tag_id, service_id) DO UPDATE SET
                         domains = domains | ?5,
                         status = 'current'",
                    params![
                        file_id,
                        tag_id,
                        service_id,
                        unix_now(),
                        write_bit,
                        origin_id
                    ],
                )?;
                stats.mappings += 1;
            }

            // Reap rows for this file that no domain supplies any more. Scoped
            // to the file so the sweep stays as cheap as the merge itself.
            if bit.is_some() {
                tx.execute(
                    "DELETE FROM mappings
                      WHERE service_id = ?1 AND file_id = ?2 AND domains = 0",
                    params![service_id, file_id],
                )?;
            }

            writing_done += 1;
            if writing_done % stride as u64 == 0 || last_tick.elapsed() >= tick_min_interval {
                if let Some(ref mut p) = progress {
                    p(MergeProgress {
                        files_done: writing_done,
                        files_total: total,
                        mappings: stats.mappings,
                        sub: MergeSub::Writing,
                    });
                }
                last_tick = Instant::now();
            }
            // Chunked commit (#280 §5.1): end the transaction periodically so the
            // WAL is reclaimed by autocheckpoint + journal_size_limit (#232) and
            // a crash leaves a durable committed prefix (#280 §6). The boundary
            // falls between files, never mid-file — the committed prefix is a set
            // of fully-correct files.
            if writing_done % commit_chunk as u64 == 0 {
                tx.commit()?;
                tx = self.conn.unchecked_transaction()?;
                tracing::debug!(
                    target: "db",
                    service_id,
                    writing_done,
                    mappings = stats.mappings,
                    elapsed_ms = merge_started.elapsed().as_millis() as u64,
                    "applying pulled mappings (chunk committed)"
                );
            }
            // Test-only failure injection (#280 §8.1).
            if let Some(k) = fail_at {
                if writing_done == k {
                    return Err(Error::Invalid(format!("injected apply failure at {k}")));
                }
            }
        }
        // Unconditional final tick for pass 2 (#270).
        if let Some(ref mut p) = progress {
            p(MergeProgress {
                files_done: writing_done,
                files_total: total,
                mappings: stats.mappings,
                sub: MergeSub::Writing,
            });
        }

        tx.commit()?;
        tracing::debug!(target: "db", service_id, matched = stats.matched_files, mappings = stats.mappings, "merged pulled mappings (file-scoped)");
        Ok(stats)
    }

    /// Merge an incremental mapping delta into one shared service.
    ///
    /// Full buckets are authoritative for their hash ranges and are cleared
    /// before individual current/deleted changes are applied.
    ///
    /// `domain` is the wire spelling of the hash domain this delta belongs to;
    /// the cursor is recorded per `(service, domain)`.
    ///
    /// Every write is scoped to `domain`'s provenance bit (#151): a full
    /// bucket's clear and an upstream retraction both retract only this domain's
    /// claim, and a row is reaped only once no domain supplies it. That is what
    /// makes it safe to run this delta on the BLAKE3 leg of a dual-domain pull
    /// while the SHA-256 leg merges independently.
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn merge_mapping_delta(
        &self,
        service_id: i64,
        domain: &str,
        changes: &[MappingDeltaInput],
        full_buckets: &[(String, String)],
        cursor: u64,
        file_marker: i64,
    ) -> Result<MergeStats> {
        let bit = domain_bit(domain);
        let tx = self.conn.unchecked_transaction()?;

        // The per-row work below stays BLAKE3-keyed (the daemon translates
        // sha256 wire rows to blake3 identities before this call), but the
        // full-bucket clear range-scans a HASH COLUMN whose values must match
        // the bucket bounds. For a sha256-domain delta those bounds are sha256
        // prefixes, so the clear must scan files.sha256, not files.blake3.
        let key_col = match domain {
            "sha256" => "sha256",
            // blake3, local, and any unknown domain fall back to blake3 — the
            // same column domain_bit() treats as the default bit.
            _ => "blake3",
        };
        let retract_sql = format!(
            "UPDATE mappings SET domains = domains & ~?4
             WHERE service_id = ?1
               AND domains & ?4 <> 0
               AND file_id IN (SELECT id FROM files WHERE {key_col} >= ?2 AND {key_col} < ?3)"
        );
        let reap_sql = format!(
            "DELETE FROM mappings
             WHERE service_id = ?1
               AND domains = 0
               AND file_id IN (SELECT id FROM files WHERE {key_col} >= ?2 AND {key_col} < ?3)"
        );
        for (lo, hi) in full_buckets {
            // Retract this domain's claim across the bucket, then reap within
            // the same range. Both stay scoped to the bucket: a service-wide
            // `domains = 0` sweep would scan every row on the service — the
            // full-table cost a delta exists to avoid (#151).
            tx.execute(&retract_sql, params![service_id, lo, hi, bit])?;
            tx.execute(&reap_sql, params![service_id, lo, hi])?;
        }

        let mut matched = HashSet::new();
        // Per-call caches. Both are built here and dropped when the call
        // returns, so a rolled-back transaction can never leave ids for
        // uncommitted tag rows visible to a later call. `intern_tag_cached`
        // consults `pending` as well as `cache`, so tags repeated within this
        // call still resolve from memory rather than re-querying.
        let local_cache = TagCache::new();
        let mut pending = TagCache::new();
        let mut origin_cache: std::collections::HashMap<String, i64> =
            std::collections::HashMap::new();
        for c in changes {
            tracing::trace!(target: "db", hash = %c.hash, tag = %c.tag, "merge mapping delta row");
            let Some(file_id) = self.file_id_by_hash(&c.hash)? else {
                continue;
            };
            matched.insert(file_id);
            let tag_id = self.intern_tag_cached(&c.tag, &local_cache, &mut pending)?;
            match c.status {
                MappingDeltaStatus::Current => {
                    let origin_id: Option<i64> = match &c.origin {
                        Some(name) => Some(self.intern_origin_cached(name, &mut origin_cache)?),
                        None => None,
                    };
                    // origin_id rides the INSERT only. It is DELIBERATELY absent from
                    // the DO UPDATE SET below: the conflict clause must touch only
                    // `status`, `created_at`, and `domains` so the AFTER UPDATE OF
                    // completion-count trigger does not fire per row on origin changes
                    // (#151/0034 perf rule — the trigger fires on the column LIST,
                    // not on value change). Consequence: a row supplied by two
                    // domains keeps the FIRST domain's origin, which is acceptable
                    // for coarse asserted metadata.
                    tx.execute(
                        "INSERT INTO mappings
                             (file_id, tag_id, service_id, status, created_at, domains, origin_id)
                         VALUES (?1, ?2, ?3, 'current', ?4, ?5, ?6)
                         ON CONFLICT(file_id, tag_id, service_id) DO UPDATE SET
                             status = 'current',
                             created_at = excluded.created_at,
                             domains = domains | ?5",
                        params![file_id, tag_id, service_id, unix_now(), bit, origin_id],
                    )?;
                }
                MappingDeltaStatus::Deleted => {
                    // Retract only this domain's claim, then reap this exact row
                    // if that was the last domain supplying it. Both statements
                    // hit the UNIQUE(file_id, tag_id, service_id) index, so a
                    // retraction costs the same as the old outright DELETE.
                    tx.execute(
                        "UPDATE mappings SET domains = domains & ~?4
                         WHERE file_id = ?1 AND tag_id = ?2 AND service_id = ?3",
                        params![file_id, tag_id, service_id, bit],
                    )?;
                    tx.execute(
                        "DELETE FROM mappings
                         WHERE file_id = ?1 AND tag_id = ?2 AND service_id = ?3
                           AND domains = 0",
                        params![file_id, tag_id, service_id],
                    )?;
                }
            }
        }

        tx.execute(
            "INSERT INTO service_domain_pull_state
                 (service_id, domain, mapping_cursor, last_pull_file_marker)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(service_id, domain) DO UPDATE SET
                 mapping_cursor = excluded.mapping_cursor,
                 last_pull_file_marker = excluded.last_pull_file_marker",
            params![
                service_id,
                domain,
                i64::try_from(cursor).unwrap_or(i64::MAX),
                file_marker
            ],
        )?;
        // NOTE (#142): this is a full count of the service's mappings on EVERY
        // delta merge — cheap on a small library, not free at PTR scale where
        // the service may hold millions of rows, and now on the SHA-256 delta
        // hot path. Pre-existing, not a regression here. The cheap fix (compute
        // MergeStats.mappings only where a caller needs it, or reuse
        // service_mapping_stats which the daemon already reads for the
        // dual-domain summary) is deferred to #108 phase-2 rather than taken
        // here. Recorded so it is not silently paid at scale without a why.
        let stats = MergeStats {
            matched_files: matched.len() as u64,
            mappings: tx.query_row(
                "SELECT COUNT(*) FROM mappings WHERE service_id = ?1",
                params![service_id],
                |r| r.get::<_, i64>(0),
            )? as u64,
        };
        tx.commit()?;
        tracing::debug!(target: "db", service_id, cursor, matched = matched.len() as u64, mappings = stats.mappings, "merged mapping delta");
        Ok(stats)
    }

    /// Replace this shared service's relations with a pulled relation graph.
    /// Like [`Db::merge_pulled_mappings`], each pull is authoritative: both
    /// relation tables are cleared for this `service_id`, then the pulled edges
    /// are interned and re-inserted (author set, signature NULL). Only this
    /// service is touched; the local service is untouched.
    ///
    /// Two client-side guards the dumb repo never enforces: conflicting sibling
    /// ideals for the same `from` collapse to the lexicographically-smallest `to`
    /// (the local schema is `UNIQUE(bad_tag_id, service_id)` — one ideal per
    /// alias), and self-edges (`from == to`) are skipped.
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub fn merge_pulled_relations(
        &self,
        service_id: i64,
        siblings: &[(Tag, Tag, String)],
        parents: &[(Tag, Tag, String)],
    ) -> Result<RelationMergeStats> {
        let started = Instant::now();
        tracing::debug!(
            target: "db",
            service_id,
            siblings = siblings.len(),
            parents = parents.len(),
            "merging pulled relations"
        );
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM tag_siblings WHERE service_id = ?1",
            params![service_id],
        )?;
        tx.execute(
            "DELETE FROM tag_parents WHERE service_id = ?1",
            params![service_id],
        )?;
        let mut stats = RelationMergeStats::default();
        // Per-call caches. Both are built here and dropped when the call
        // returns, so a rolled-back transaction can never leave ids for
        // uncommitted tag rows visible to a later call. `intern_tag_cached`
        // consults `pending` as well as `cache`, so tags repeated within this
        // call still resolve from memory rather than re-querying.
        let local_cache = TagCache::new();
        let mut pending = TagCache::new();

        // Collapse conflicting sibling ideals: per `from`, keep the smallest `to`.
        let mut chosen: HashMap<String, (Tag, Tag, String)> = HashMap::new();
        for (from, to, author) in siblings {
            if from == to {
                continue; // self-edge guard
            }
            let key = from.to_string();
            match chosen.get(&key) {
                Some((_, prev_to, _)) if prev_to.to_string() <= to.to_string() => {}
                _ => {
                    chosen.insert(key, (from.clone(), to.clone(), author.clone()));
                }
            }
        }
        for (from, to, author) in chosen.values() {
            let bad_id = self.intern_tag_cached(from, &local_cache, &mut pending)?;
            let ideal_id = self.intern_tag_cached(to, &local_cache, &mut pending)?;
            tx.execute(
                "INSERT INTO tag_siblings
                     (bad_tag_id, ideal_tag_id, service_id, status, author, signature, created_at)
                 VALUES (?1, ?2, ?3, 'current', ?4, NULL, ?5)
                 ON CONFLICT(bad_tag_id, service_id) DO NOTHING",
                params![bad_id, ideal_id, service_id, author, unix_now()],
            )?;
            stats.siblings += 1;
        }

        for (child, parent, author) in parents {
            if child == parent {
                continue; // self-edge guard (add_parent rejects these too)
            }
            let child_id = self.intern_tag_cached(child, &local_cache, &mut pending)?;
            let parent_id = self.intern_tag_cached(parent, &local_cache, &mut pending)?;
            let changed = tx.execute(
                "INSERT INTO tag_parents
                     (child_tag_id, parent_tag_id, service_id, status, author, signature, created_at)
                 VALUES (?1, ?2, ?3, 'current', ?4, NULL, ?5)
                 ON CONFLICT(child_tag_id, parent_tag_id, service_id) DO NOTHING",
                params![child_id, parent_id, service_id, author, unix_now()],
            )?;
            stats.parents += changed as u64;
        }
        tx.execute(
            "UPDATE services SET last_relation_pull_at = ?1 WHERE id = ?2",
            params![unix_now(), service_id],
        )?;
        tx.commit()?;
        tracing::debug!(
            target: "db",
            service_id,
            siblings = stats.siblings,
            parents = stats.parents,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "merged pulled relations"
        );
        Ok(stats)
    }

    /// Apply an incremental relation delta to this service's raw staging mirror
    /// (`service_relation_edges`), then recompute the collapsed `tag_siblings` /
    /// `tag_parents` rows **only for the `(kind, from)` keys the batch touched**.
    /// The end state per key is identical to what [`Db::merge_pulled_relations`]
    /// would produce over the whole graph (ADR 0005 §4).
    ///
    /// `full_reset` clears this service's staging first — set it when pulling
    /// `since = 0` (first pull, or a repo-reset re-sync). `cursor` is the repo's
    /// new high-watermark; it is stored on the service and `last_relation_pull_at`
    /// is stamped. Edges must arrive in `seq` order (the repo guarantees this).
    ///
    /// Two client-side guards mirror the full-replace path: per `from`, the
    /// surviving sibling winner is the lexicographically-smallest current `to`
    /// (smallest `author` as tiebreak); self-edges (`from == to`) are skipped.
    ///
    /// # Errors
    /// Returns an error if a statement fails or a staged tag is unparseable.
    pub fn merge_relation_delta(
        &self,
        service_id: i64,
        full_reset: bool,
        cursor: u64,
        edges: &[DeltaEdgeInput],
    ) -> Result<RelationMergeStats> {
        let started = Instant::now();
        tracing::debug!(
            target: "db",
            service_id,
            full_reset,
            cursor,
            edges = edges.len(),
            "merging relation delta"
        );
        let tx = self.conn.unchecked_transaction()?;
        if full_reset {
            tx.execute(
                "DELETE FROM service_relation_edges WHERE service_id = ?1",
                params![service_id],
            )?;
            tx.execute(
                "DELETE FROM tag_siblings WHERE service_id = ?1",
                params![service_id],
            )?;
            tx.execute(
                "DELETE FROM tag_parents WHERE service_id = ?1",
                params![service_id],
            )?;
        }

        // 1. Apply each edge to staging; collect the keys it touched.
        let mut touched_sibling_from: HashSet<String> = HashSet::new();
        let mut touched_parent: HashSet<(String, String)> = HashSet::new();
        for e in edges {
            let from_s = e.from.to_string();
            let to_s = e.to.to_string();
            let status = if e.deleted { "deleted" } else { "current" };
            tx.execute(
                "INSERT INTO service_relation_edges
                     (service_id, kind, from_tag, to_tag, author, status, seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(service_id, kind, from_tag, to_tag, author) DO UPDATE SET
                     status = excluded.status, seq = excluded.seq",
                params![
                    service_id,
                    e.kind.as_str(),
                    from_s,
                    to_s,
                    e.author,
                    status,
                    i64::try_from(e.seq).unwrap_or(i64::MAX)
                ],
            )?;
            match e.kind {
                EdgeKind::Sibling => {
                    touched_sibling_from.insert(from_s);
                }
                EdgeKind::Parent => {
                    touched_parent.insert((from_s, to_s));
                }
            }
        }

        // 2. Recompute the sibling winner for each touched `from`.
        for from_s in &touched_sibling_from {
            let from_tag = Tag::parse(from_s).map_err(|e| Error::Invalid(e.to_string()))?;
            let winner: Option<(String, String)> = tx
                .query_row(
                    "SELECT to_tag, author FROM service_relation_edges
                     WHERE service_id = ?1 AND kind = 'sibling' AND from_tag = ?2
                       AND status = 'current' AND to_tag <> from_tag
                     ORDER BY to_tag, author LIMIT 1",
                    params![service_id, from_s],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match winner {
                Some((to_s, author)) => {
                    let bad_id = self.intern_tag(&from_tag)?;
                    let ideal_id = self.intern_tag(
                        &Tag::parse(&to_s).map_err(|e| Error::Invalid(e.to_string()))?,
                    )?;
                    tx.execute(
                        "INSERT INTO tag_siblings
                             (bad_tag_id, ideal_tag_id, service_id, status, author, signature, created_at)
                         VALUES (?1, ?2, ?3, 'current', ?4, NULL, ?5)
                         ON CONFLICT(bad_tag_id, service_id) DO UPDATE SET
                             ideal_tag_id = excluded.ideal_tag_id,
                             author = excluded.author",
                        params![bad_id, ideal_id, service_id, author, unix_now()],
                    )?;
                }
                None => {
                    if let Some(bad_id) = self.tag_id(&from_tag)? {
                        tx.execute(
                            "DELETE FROM tag_siblings WHERE bad_tag_id = ?1 AND service_id = ?2",
                            params![bad_id, service_id],
                        )?;
                    }
                }
            }
        }

        // 3. Recompute each touched parent edge (parents do not collapse).
        for (child_s, parent_s) in &touched_parent {
            if child_s == parent_s {
                continue; // self-edge guard
            }
            let child = Tag::parse(child_s).map_err(|e| Error::Invalid(e.to_string()))?;
            let parent = Tag::parse(parent_s).map_err(|e| Error::Invalid(e.to_string()))?;
            let author: Option<String> = tx.query_row(
                "SELECT MIN(author) FROM service_relation_edges
                 WHERE service_id = ?1 AND kind = 'parent'
                   AND from_tag = ?2 AND to_tag = ?3 AND status = 'current'",
                params![service_id, child_s, parent_s],
                |r| r.get::<_, Option<String>>(0),
            )?;
            match author {
                Some(author) => {
                    let child_id = self.intern_tag(&child)?;
                    let parent_id = self.intern_tag(&parent)?;
                    tx.execute(
                        "INSERT INTO tag_parents
                             (child_tag_id, parent_tag_id, service_id, status, author, signature, created_at)
                         VALUES (?1, ?2, ?3, 'current', ?4, NULL, ?5)
                         ON CONFLICT(child_tag_id, parent_tag_id, service_id) DO UPDATE SET
                             author = excluded.author",
                        params![child_id, parent_id, service_id, author, unix_now()],
                    )?;
                }
                None => {
                    if let (Some(c), Some(p)) = (self.tag_id(&child)?, self.tag_id(&parent)?) {
                        tx.execute(
                            "DELETE FROM tag_parents
                             WHERE child_tag_id = ?1 AND parent_tag_id = ?2 AND service_id = ?3",
                            params![c, p, service_id],
                        )?;
                    }
                }
            }
        }

        // 4. Advance the cursor and stamp the pull time; report post-merge counts.
        tx.execute(
            "UPDATE services SET relation_cursor = ?1, last_relation_pull_at = ?2 WHERE id = ?3",
            params![
                i64::try_from(cursor).unwrap_or(i64::MAX),
                unix_now(),
                service_id
            ],
        )?;
        let stats = RelationMergeStats {
            siblings: tx.query_row(
                "SELECT COUNT(*) FROM tag_siblings WHERE service_id = ?1",
                params![service_id],
                |r| r.get::<_, i64>(0),
            )? as u64,
            parents: tx.query_row(
                "SELECT COUNT(*) FROM tag_parents WHERE service_id = ?1",
                params![service_id],
                |r| r.get::<_, i64>(0),
            )? as u64,
        };
        tx.commit()?;
        tracing::debug!(target: "db", service_id, full_reset, cursor, siblings = stats.siblings, parents = stats.parents, elapsed_ms = started.elapsed().as_millis() as u64, "merged relation delta");
        Ok(stats)
    }

    /// Delete a service and every row scoped to it (mappings, siblings, parents),
    /// honoring the "drop a service purges its tags" safety promise (README §7).
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    /// Drop a service and every row it owns (mappings, siblings, parents, pull
    /// state, the service row). Returns the number of mappings deleted.
    ///
    /// A purge on a large repo deletes hundreds of thousands of rows in one
    /// statement, which can take seconds; it logs start/done (target `sync`)
    /// so the operation is never silent — see CLAUDE.md "Progress & logging".
    pub fn drop_service(&self, service_id: i64) -> Result<u64> {
        let started = Instant::now();
        tracing::info!(target: "sync", service_id, "purge: dropping service and its rows");
        let mappings = self.conn.execute(
            "DELETE FROM mappings WHERE service_id = ?1",
            params![service_id],
        )?;
        let siblings = self.conn.execute(
            "DELETE FROM tag_siblings WHERE service_id = ?1",
            params![service_id],
        )?;
        let parents = self.conn.execute(
            "DELETE FROM tag_parents WHERE service_id = ?1",
            params![service_id],
        )?;
        self.conn.execute(
            "DELETE FROM service_domain_pull_state WHERE service_id = ?1",
            params![service_id],
        )?;
        self.conn
            .execute("DELETE FROM services WHERE id = ?1", params![service_id])?;
        tracing::info!(
            target: "sync",
            service_id,
            mappings,
            siblings,
            parents,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "purge: service dropped"
        );
        Ok(mappings as u64)
    }

    /// Attach `tag_id` to `file_id` within `service_id`. Idempotent: re-adding an
    /// existing mapping is a no-op. Phase 1 writes `status = 'current'`.
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn add_mapping(&self, file_id: i64, tag_id: i64, service_id: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at)
             VALUES (?1, ?2, ?3, 'current', ?4)
             ON CONFLICT(file_id, tag_id, service_id) DO NOTHING",
            params![file_id, tag_id, service_id, unix_now()],
        )?;
        Ok(())
    }

    /// Like [`Db::add_mapping`] but stamps `origin_id` on the INSERT path only.
    ///
    /// `origin_id` is set in the INSERT columns and is therefore recorded when
    /// the mapping is first written.  The `ON CONFLICT DO NOTHING` clause means
    /// an existing row is left unchanged — `origin_id` is **never** updated.
    /// This is the no-index guard from ADR 0034/#151: `origin_id` must not
    /// appear in any index, trigger column list, or `ON CONFLICT DO UPDATE SET`.
    ///
    /// Returns the number of rows inserted (`1`, or `0` when the mapping
    /// already existed and the conflict clause skipped it).
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn add_mapping_with_origin(
        &self,
        file_id: i64,
        tag_id: i64,
        service_id: i64,
        origin_id: Option<i64>,
    ) -> Result<u64> {
        let n = self.conn.execute(
            "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at, origin_id)
             VALUES (?1, ?2, ?3, 'current', ?4, ?5)
             ON CONFLICT(file_id, tag_id, service_id) DO NOTHING",
            params![file_id, tag_id, service_id, unix_now(), origin_id],
        )?;
        Ok(n as u64)
    }

    /// Remove the mapping of `tag_id` to `file_id` within `service_id`, returning
    /// the number of rows deleted (`0` if it did not exist). (Local removal
    /// deletes the row; networked services will track deletions via `status` in
    /// a later spec.)
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn remove_mapping(&self, file_id: i64, tag_id: i64, service_id: i64) -> Result<u64> {
        let n = self.conn.execute(
            "DELETE FROM mappings WHERE file_id = ?1 AND tag_id = ?2 AND service_id = ?3",
            params![file_id, tag_id, service_id],
        )?;
        Ok(n as u64)
    }

    /// All tags mapped to `file_id` (across services, any status), ordered by
    /// namespace then subtag. This is the literal `--raw` view: stored rows, no
    /// relation application and no status/service filtering by design. Use
    /// [`Db::display_tags_of`] for the computed effective set.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn tags_of(&self, file_id: i64) -> Result<Vec<Tag>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.namespace, t.subtag
             FROM mappings m
             JOIN tags t ON t.id = m.tag_id
             WHERE m.file_id = ?1
             ORDER BY t.namespace, t.subtag",
        )?;
        let rows = stmt
            .query_map(params![file_id], row_to_tag)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// [`Db::tags_of`] with provenance: one row per literal stored mapping,
    /// carrying the display name of the service that stores it and the row
    /// status. Same raw contract — no relation resolution, no status or service
    /// filtering — ordered by namespace, subtag, then service name so rows for
    /// the same tag are adjacent.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn tags_of_with_provenance(&self, file_id: i64) -> Result<Vec<RawMappingRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.namespace, t.subtag, s.name, m.status
             FROM mappings m
             JOIN tags t ON t.id = m.tag_id
             JOIN services s ON s.id = m.service_id
             WHERE m.file_id = ?1
             ORDER BY t.namespace, t.subtag, s.name",
        )?;
        let rows = stmt
            .query_map(params![file_id], |row| {
                Ok(RawMappingRow {
                    tag: row_to_tag(row)?,
                    service: row.get(2)?,
                    status: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Alias `bad_tag_id` to `ideal_tag_id` within `service_id`. There is one
    /// ideal per bad tag, so re-aliasing replaces the prior ideal.
    ///
    /// # Errors
    /// Returns [`Error::SelfRelation`] if `bad_tag_id == ideal_tag_id`, or an
    /// error if the statement fails.
    pub fn add_sibling(&self, bad_tag_id: i64, ideal_tag_id: i64, service_id: i64) -> Result<()> {
        if bad_tag_id == ideal_tag_id {
            return Err(Error::SelfRelation);
        }
        self.conn.execute(
            "INSERT INTO tag_siblings (bad_tag_id, ideal_tag_id, service_id, status, created_at)
             VALUES (?1, ?2, ?3, 'current', ?4)
             ON CONFLICT(bad_tag_id, service_id)
             DO UPDATE SET ideal_tag_id = excluded.ideal_tag_id,
                           status = 'current',
                           created_at = excluded.created_at",
            params![bad_tag_id, ideal_tag_id, service_id, unix_now()],
        )?;
        Ok(())
    }

    /// Remove the sibling alias for `bad_tag_id` within `service_id`. No-op if
    /// absent.
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn remove_sibling(&self, bad_tag_id: i64, service_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM tag_siblings WHERE bad_tag_id = ?1 AND service_id = ?2",
            params![bad_tag_id, service_id],
        )?;
        Ok(())
    }

    /// Imply `parent_tag_id` from `child_tag_id` within `service_id`. Idempotent.
    ///
    /// # Errors
    /// Returns [`Error::SelfRelation`] if `child_tag_id == parent_tag_id`, or an
    /// error if the statement fails.
    pub fn add_parent(&self, child_tag_id: i64, parent_tag_id: i64, service_id: i64) -> Result<()> {
        if child_tag_id == parent_tag_id {
            return Err(Error::SelfRelation);
        }
        self.conn.execute(
            "INSERT INTO tag_parents (child_tag_id, parent_tag_id, service_id, status, created_at)
             VALUES (?1, ?2, ?3, 'current', ?4)
             ON CONFLICT(child_tag_id, parent_tag_id, service_id) DO NOTHING",
            params![child_tag_id, parent_tag_id, service_id, unix_now()],
        )?;
        Ok(())
    }

    /// Remove the implication `child_tag_id -> parent_tag_id` within
    /// `service_id`. No-op if absent.
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn remove_parent(
        &self,
        child_tag_id: i64,
        parent_tag_id: i64,
        service_id: i64,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM tag_parents
             WHERE child_tag_id = ?1 AND parent_tag_id = ?2 AND service_id = ?3",
            params![child_tag_id, parent_tag_id, service_id],
        )?;
        Ok(())
    }

    /// Load the current sibling edges for `service_id` as `bad -> ideal`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn load_sibling_edges(&self, service_id: i64) -> Result<SiblingEdges> {
        let mut stmt = self.conn.prepare(
            "SELECT bad_tag_id, ideal_tag_id FROM tag_siblings
             WHERE service_id = ?1 AND status = 'current'",
        )?;
        let mut edges = SiblingEdges::new();
        let rows = stmt.query_map(params![service_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (bad, ideal) = row?;
            edges.insert(bad, ideal);
        }
        Ok(edges)
    }

    /// Current collapsed sibling edges for `service_id` with their author:
    /// `(bad_tag_id, ideal_tag_id, author)`. Like `load_sibling_edges` but carries
    /// the author so cross-service merging can weight by trust.
    fn load_sibling_candidates(&self, service_id: i64) -> Result<Vec<(i64, i64, Option<String>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT bad_tag_id, ideal_tag_id, author FROM tag_siblings
             WHERE service_id = ?1 AND status = 'current'",
        )?;
        let rows = stmt.query_map(params![service_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Merge sibling edges across `services`. For each `bad` tag the winning
    /// `ideal` is the candidate with the highest service priority. Ties keep the
    /// first-iterated candidate; since `services` arrives ordered
    /// `priority DESC, id ASC`, this is priority-first, first-wins.
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn merged_sibling_edges(&self, services: &[i64]) -> Result<SiblingEdges> {
        let started = Instant::now();
        let mut merged = SiblingEdges::new();
        // Per `bad` tag: the best priority seen so far.
        let mut best: HashMap<i64, i64> = HashMap::new();
        for &service_id in services {
            let priority = self.service_priority(service_id)?;
            for (bad, ideal, _author) in self.load_sibling_candidates(service_id)? {
                match best.get(&bad) {
                    Some(&cur) if priority <= cur => {}
                    _ => {
                        best.insert(bad, priority);
                        merged.insert(bad, ideal);
                    }
                }
            }
        }
        tracing::debug!(target: "db", edges = merged.len() as u64, services = services.len(), elapsed_ms = started.elapsed().as_millis() as u64, "merged sibling edges");
        Ok(merged)
    }

    /// Load the current parent edges for `service_id` as `child -> [parents]`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn load_parent_edges(&self, service_id: i64) -> Result<ParentEdges> {
        let mut stmt = self.conn.prepare(
            "SELECT child_tag_id, parent_tag_id FROM tag_parents
             WHERE service_id = ?1 AND status = 'current'",
        )?;
        let mut edges = ParentEdges::new();
        let rows = stmt.query_map(params![service_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (child, parent) = row?;
            edges.entry(child).or_default().push(parent);
        }
        Ok(edges)
    }

    /// Merge parent edges across `services` by union (parents are additive).
    /// Duplicate `(child, parent)` pairs are collapsed.
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn merged_parent_edges(&self, services: &[i64]) -> Result<ParentEdges> {
        let started = Instant::now();
        let mut merged = ParentEdges::new();
        for &service_id in services {
            for (child, parents) in self.load_parent_edges(service_id)? {
                let slot = merged.entry(child).or_default();
                for p in parents {
                    if !slot.contains(&p) {
                        slot.push(p);
                    }
                }
            }
        }
        tracing::debug!(target: "db", edges = merged.len() as u64, services = services.len(), elapsed_ms = started.elapsed().as_millis() as u64, "merged parent edges");
        Ok(merged)
    }

    /// The merged relation graph for `services`, served from an in-process
    /// cache. Version + triggers live in SQLite, so a committed write on the
    /// writer connection invalidates caches held by read-only connections.
    ///
    /// A cached entry is valid — and returned as-is — only while
    /// [`Db::relation_graph_version`] still matches its build-time stamp.
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn relation_graph(&self, services: &[i64]) -> Result<Arc<RelationGraph>> {
        Ok(self.ensure_relation_cache(services)?.0)
    }

    /// The completion overlay for `services`, built and cached alongside the
    /// relation graph (same version stamp, same eviction). See
    /// [`RelationCompletion`].
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn relation_completion(&self, services: &[i64]) -> Result<Arc<RelationCompletion>> {
        Ok(self.ensure_relation_cache(services)?.1)
    }

    /// Build or serve from cache the relation graph and completion overlay for
    /// `services`. Both are stored together in [`RelationCache`] and keyed by
    /// `(services, relation_graph_version)`. A stale version stamp evicts the
    /// old entry and triggers a rebuild of both.
    fn ensure_relation_cache(
        &self,
        services: &[i64],
    ) -> Result<(Arc<RelationGraph>, Arc<RelationCompletion>)> {
        let started = Instant::now();
        // IMPORTANT: read the version AFTER acquiring the lock so the stamp
        // captured here is consistent with the subsequent build. Reading before
        // the lock creates a TOCTOU window where a writer can bump the version
        // between the read and the lock acquisition: another thread then builds
        // and stores the correct entry, and this thread (holding an old stamp)
        // evicts it and stores a stale-stamped rebuild, causing spurious cache
        // misses on every subsequent request until the next write.
        let mut guard = self
            .relation_cache
            .store
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let relation_version = self.relation_graph_version()?;
        if let Some(idx) = guard.entries.iter().position(|c| c.services == services) {
            let cache = &guard.entries[idx];
            if cache.relation_version == relation_version {
                let graph = cache.graph.clone();
                let completion = cache.completion.clone();
                drop(guard);
                // debug, not info: cache hits happen on every expanded search
                // once warm, and a per-query line at the default level would
                // out-shout the search summary itself.
                tracing::debug!(
                    target: "db",
                    cache_hit = true,
                    services = services.len(),
                    relation_version,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "relation graph served from cache",
                );
                return Ok((graph, completion));
            }
            // Stale — drop it now so a fresh entry can be pushed below without
            // growing the store past its intended contents.
            guard.entries.remove(idx);
        }
        // Publish the rebuild so `/api/health` can surface it: a stale graph is
        // rebuilt inline by whichever search found it stale, and cold that is
        // tens of seconds the UI would otherwise show as a hung search. The
        // status clock starts here, after the store lock; the done line's
        // `elapsed_ms` (from `started`) also includes any wait for that lock.
        let rebuild = RelationRebuildGuard::begin(&self.relation_cache);
        tracing::info!(
            target: "db",
            services = services.len(),
            relation_version,
            "relation graph rebuild started",
        );
        let graph = Arc::new(RelationGraph::new(
            self.merged_sibling_edges(services)?,
            self.merged_parent_edges(services)?,
        ));
        rebuild.completion();
        // Progress line between start and done: a cold rebuild runs for
        // minutes, and the log must show it is alive and where it is.
        tracing::info!(
            target: "db",
            services = services.len(),
            relation_version,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "relation graph merged; building completion overlay",
        );
        let completion = Arc::new(self.build_relation_completion(&graph)?);
        drop(rebuild);
        if guard.entries.len() >= RELATION_CACHE_CAP {
            tracing::debug!(target: "db", cap = RELATION_CACHE_CAP, "relation cache full; evicting oldest entry");
            guard.entries.remove(0);
        }
        guard.entries.push(RelationCache {
            services: services.to_vec(),
            relation_version,
            graph: graph.clone(),
            completion: completion.clone(),
        });
        drop(guard);
        tracing::info!(
            target: "db",
            cache_hit = false,
            services = services.len(),
            relation_version,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "relation graph built",
        );
        Ok((graph, completion))
    }

    /// Build the completion overlay from an already-merged graph: one bounded
    /// count query + one bounded name query over the relation-involved ids.
    fn build_relation_completion(&self, graph: &RelationGraph) -> Result<RelationCompletion> {
        let preimage = graph.sibling_preimage_map();
        if preimage.is_empty() {
            return Ok(RelationCompletion::default());
        }
        // Every relation-involved id: canonical ideals + their aliases.
        let mut ids: Vec<i64> = Vec::new();
        for (canon, bads) in preimage {
            ids.push(*canon);
            ids.extend(bads.iter().copied());
        }
        let in_list = int_list(ids.iter().copied());

        // Raw current-mapping counts for all involved ids, in one IN query.
        let mut raw: HashMap<i64, i64> = HashMap::new();
        {
            let sql = format!(
                "SELECT tag_id, current_count FROM tag_completion_counts WHERE tag_id IN ({in_list})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (id, c) = row?;
                raw.insert(id, c);
            }
        }
        // Names for all involved ids, in one IN query.
        let mut names: HashMap<i64, Tag> = HashMap::new();
        {
            let sql = format!("SELECT id, namespace, subtag FROM tags WHERE id IN ({in_list})");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    Tag {
                        namespace: r.get(1)?,
                        subtag: r.get(2)?,
                    },
                ))
            })?;
            for row in rows {
                let (id, tag) = row?;
                names.insert(id, tag);
            }
        }

        let mut alias_to_canonical: HashMap<i64, i64> = HashMap::new();
        let mut merged: HashMap<i64, i64> = HashMap::new();
        let mut alias_names: Vec<(i64, Tag)> = Vec::new();
        let mut ideal_names: Vec<(i64, Tag)> = Vec::new();
        for (canon, bads) in preimage {
            let mut sum = raw.get(canon).copied().unwrap_or(0);
            for bad in bads {
                alias_to_canonical.insert(*bad, *canon);
                if let Some(name) = names.get(bad) {
                    alias_names.push((*canon, name.clone()));
                }
                sum += raw.get(bad).copied().unwrap_or(0);
            }
            if sum > 0 {
                merged.insert(*canon, sum);
                if let Some(name) = names.get(canon) {
                    ideal_names.push((*canon, name.clone()));
                }
            }
        }
        Ok(RelationCompletion {
            alias_to_canonical,
            merged,
            alias_names,
            ideal_names,
        })
    }

    /// Build and cache the merged relation graph, then warm tag-completion pages,
    /// for the default merged scope before the UI's first query burst. Called once
    /// at daemon startup on a background connection.
    ///
    /// The graph is built **first** (before the much longer completion walk) so
    /// the shared relation cache is populated as early as possible: the
    /// interactive tag lane's detail/completion handlers must never be the
    /// connection that triggers the ~34s graph build, which would hold the single
    /// tag-lane mutex and stall every other tag read for tens of seconds (#126).
    /// The ~600MB graph read runs once off the request path (#70); the three
    /// completion scans then fault in the index/table/count pages (#76).
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn warm_caches(&self, scope: ReadScope) -> Result<()> {
        let started = Instant::now();
        self.warm_relation_graph(scope)?;
        self.warm_tag_completion()?;
        tracing::info!(
            target: "db",
            elapsed_ms = started.elapsed().as_millis() as u64,
            "caches warmed",
        );
        Ok(())
    }

    /// Build and cache the merged relation graph (and its completion overlay) for
    /// `scope` on this connection. Idempotent: a warm cache returns in
    /// microseconds. Exposed so the daemon can force the build onto a read-pool
    /// connection, keeping the ~34s cold build off the interactive tag lane (#126).
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn warm_relation_graph(&self, scope: ReadScope) -> Result<()> {
        let services = self.included_services(scope)?;
        // ensure_relation_cache builds graph + completion together; calling
        // relation_graph here warms both in one pass.
        self.relation_graph(&services)?;
        Ok(())
    }

    /// Touch the primary pages used by bare-prefix tag completion and namespace
    /// listing so the first new prefix after daemon startup does not pay their
    /// cold-page IO on the request path. This is intentionally a sequential
    /// index/table walk: it is best-effort startup work, not an interactive query.
    ///
    /// # Errors
    /// Returns an error if a warmup query fails.
    pub fn warm_tag_completion(&self) -> Result<()> {
        // Completion is the first interactive read most users issue. Warm its
        // index/table/count pages before the much larger relation graph so a
        // newly typed prefix does not spend seconds faulting a fresh range in
        // from disk (#76). Keep these as three sequential b-tree walks: joining
        // every index entry back to two tables caused effectively random IO and
        // took >5 minutes on the 95k-file acceptance library.
        let t0 = Instant::now();
        let _: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(length(subtag)), 0)
             FROM tags INDEXED BY idx_tags_subtag_nocase",
            [],
            |row| row.get(0),
        )?;
        tracing::debug!(target: "db", elapsed_ms = t0.elapsed().as_millis() as u64, "warmed subtag index pages");

        let t1 = Instant::now();
        let _: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(length(namespace)), 0)
             FROM tags NOT INDEXED",
            [],
            |row| row.get(0),
        )?;
        tracing::debug!(target: "db", elapsed_ms = t1.elapsed().as_millis() as u64, "warmed tag namespace pages");

        let t2 = Instant::now();
        let _: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(current_count), 0)
             FROM tag_completion_counts NOT INDEXED",
            [],
            |row| row.get(0),
        )?;
        tracing::debug!(target: "db", elapsed_ms = t2.elapsed().as_millis() as u64, "warmed completion counts pages");

        // Namespace completion has its own compact trigger-maintained table.
        let t3 = Instant::now();
        self.complete_namespaces("", 200)?;
        tracing::debug!(target: "db", elapsed_ms = t3.elapsed().as_millis() as u64, "warmed namespace completion pages");
        Ok(())
    }

    /// The effective (display) tag set for `file_id` under `scope`, each tag
    /// carrying presence. Raw mappings across the included services are
    /// canonicalized through merged siblings and expanded through merged parents.
    ///
    /// Use [`Db::tags_of`] for the raw mappings.
    ///
    /// # Provenance
    /// A tag's presence reflects the raw mapping(s) it traces to: a tag mapped on
    /// the local service is `Local`, on a pulled service `Pulled`, on both
    /// `Both`. Tags that exist only via parent expansion inherit the union of all
    /// raw presences on the file.
    ///
    /// # Errors
    /// Returns an error if any query fails.
    pub fn display_tags_of(&self, file_id: i64, scope: ReadScope) -> Result<Vec<TagWithPresence>> {
        let services = self.included_services(scope)?;
        let local_ids: HashSet<i64> = self.local_service_ids()?.into_iter().collect();
        let svc_in = int_list(services.iter().copied());

        let blocks = self.block_matcher()?;
        let reject = self.reject_matcher()?;
        let sql = format!(
            "SELECT m.tag_id, m.service_id
               FROM mappings m
              WHERE m.file_id = ?1 AND m.status = 'current'
                AND m.service_id IN ({svc_in})"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let raw_rows: Vec<(i64, i64)> = stmt
            .query_map(params![file_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(tag_id, service_id)| {
                tag_visible(&blocks, Some(&reject), *service_id, file_id, *tag_id)
            })
            .collect();

        // Per raw tag id: did a local and/or pulled service assert it?
        let mut raw_presence: HashMap<i64, (bool, bool)> = HashMap::new();
        for (tag_id, service_id) in &raw_rows {
            let e = raw_presence.entry(*tag_id).or_insert((false, false));
            if local_ids.contains(service_id) {
                e.0 = true;
            } else {
                e.1 = true;
            }
        }
        let raw: Vec<i64> = raw_presence.keys().copied().collect();

        let graph = self.relation_graph(&services)?;
        let effective = effective_tags(&raw, graph.siblings(), graph.parents());

        // Seed effective-tag presence from raw tags by canonical form.
        let mut eff_presence: HashMap<i64, (bool, bool)> = HashMap::new();
        for (&tag_id, &(l, p)) in &raw_presence {
            let canon = canonicalize(tag_id, graph.siblings());
            let e = eff_presence.entry(canon).or_insert((false, false));
            e.0 |= l;
            e.1 |= p;
        }
        // Derived tags (parents not directly seeded) inherit the union of all
        // raw presences on this file — they exist because of those mappings.
        let any_local = raw_presence.values().any(|&(l, _)| l);
        let any_pulled = raw_presence.values().any(|&(_, p)| p);

        let mut by_id = self
            .conn
            .prepare("SELECT namespace, subtag FROM tags WHERE id = ?1")?;
        let mut out = Vec::with_capacity(effective.len());
        for id in effective {
            let (l, p) = eff_presence
                .get(&id)
                .copied()
                .unwrap_or((any_local, any_pulled));
            let presence = match (l, p) {
                (true, true) => TagPresence::Both,
                (true, false) => TagPresence::Local,
                (false, true) => TagPresence::Pulled,
                // An effective tag always traces to >=1 raw mapping, so at least
                // one presence bit is set. (false, false) is impossible here.
                (false, false) => {
                    unreachable!("effective tag {id} has no raw presence (file {file_id})")
                }
            };
            let tag = by_id.query_row(params![id], row_to_tag)?;
            out.push(TagWithPresence { tag, presence });
        }
        out.sort_unstable_by(|a, b| {
            a.tag
                .namespace
                .cmp(&b.tag.namespace)
                .then_with(|| a.tag.subtag.cmp(&b.tag.subtag))
        });
        Ok(out)
    }

    /// Returns [`TagDetail`] for each effective tag visible to `file_id` under
    /// `scope`. Each entry carries the tag's presence and `services` — the sorted,
    /// deduplicated display names of every shared service that contributes the
    /// tag for this file. `services` is empty when `presence == Local`.
    ///
    /// # Errors
    /// Returns an error if any query fails.
    pub fn display_tags_detailed(&self, file_id: i64, scope: ReadScope) -> Result<Vec<TagDetail>> {
        let services = self.included_services(scope)?;
        let local_ids: HashSet<i64> = self.local_service_ids()?.into_iter().collect();
        let svc_in = int_list(services.iter().copied());

        let blocks = self.block_matcher()?;
        let reject = self.reject_matcher()?;

        // Include origins in the main batched SELECT so the lookup is already
        // status- and scope-filtered (matching the `status = 'current'` and
        // `service_id IN (…)` predicates). This also fixes canonicalization:
        // mappings store raw interned tag ids, not canonical ids; resolving
        // origin here lets us fold raw→canon below alongside the existing
        // presence aggregation. NOT a hot-path predicate — merges/buckets
        // never call display_tags_detailed.
        let sql = format!(
            "SELECT m.tag_id, m.service_id, o.name
               FROM mappings m
               LEFT JOIN origins o ON o.id = m.origin_id
              WHERE m.file_id = ?1 AND m.status = 'current'
                AND m.service_id IN ({svc_in})"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let raw_rows: Vec<(i64, i64, Option<String>)> = stmt
            .query_map(params![file_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(tag_id, service_id, _)| {
                tag_visible(&blocks, Some(&reject), *service_id, file_id, *tag_id)
            })
            .collect();

        let mut raw_presence: HashMap<i64, (bool, bool)> = HashMap::new();
        // raw tag_id -> set of pulled service_ids supplying it
        let mut pull_svc_by_tag: HashMap<i64, BTreeSet<i64>> = HashMap::new();
        // raw tag_id -> first non-None origin name from the scoped/status-filtered rows
        // (first wins; iteration order is stable within the SELECT's output order)
        let mut origin_by_raw: HashMap<i64, String> = HashMap::new();
        for (tag_id, service_id, origin_name) in &raw_rows {
            let e = raw_presence.entry(*tag_id).or_insert((false, false));
            if local_ids.contains(service_id) {
                e.0 = true;
            } else {
                e.1 = true;
                pull_svc_by_tag
                    .entry(*tag_id)
                    .or_default()
                    .insert(*service_id);
            }
            if let Some(name) = origin_name {
                origin_by_raw.entry(*tag_id).or_insert_with(|| name.clone());
            }
        }

        // #292: which repos already carry each RAW tag of this file. One extra
        // query, served by idx_pushed_mappings_file. Folded raw→canon below,
        // beside origin — the ledger keys on raw interned ids just as
        // `mappings` does.
        let pushed_by_raw = self.pushed_repos_for_file(file_id)?;

        let raw: Vec<i64> = raw_presence.keys().copied().collect();

        let graph = self.relation_graph(&services)?;
        let effective = effective_tags(&raw, graph.siblings(), graph.parents());

        let mut eff_presence: HashMap<i64, (bool, bool)> = HashMap::new();
        // canonical effective tag_id -> set of pulled service_ids (union over siblings)
        let mut pull_svc_by_canon: HashMap<i64, BTreeSet<i64>> = HashMap::new();
        // canonical effective tag_id -> first non-None origin (raw→canon fold;
        // first raw spelling wins, mirroring services' union-over-siblings logic)
        let mut origin_by_canon: HashMap<i64, String> = HashMap::new();
        // canonical effective tag_id -> union of pushed repo names (sorted,
        // deduplicated), mirroring the services union-over-siblings logic.
        let mut pushed_by_canon: HashMap<i64, BTreeSet<String>> = HashMap::new();
        for (&tag_id, &(l, p)) in &raw_presence {
            let canon = canonicalize(tag_id, graph.siblings());
            let e = eff_presence.entry(canon).or_insert((false, false));
            e.0 |= l;
            e.1 |= p;
            if let Some(name) = origin_by_raw.get(&tag_id) {
                origin_by_canon.entry(canon).or_insert_with(|| name.clone());
            }
            if let Some(names) = pushed_by_raw.get(&tag_id) {
                pushed_by_canon
                    .entry(canon)
                    .or_default()
                    .extend(names.iter().cloned());
            }
        }
        for (tag_id, svc_ids) in &pull_svc_by_tag {
            let canon = canonicalize(*tag_id, graph.siblings());
            pull_svc_by_canon.entry(canon).or_default().extend(svc_ids);
        }
        let any_local = raw_presence.values().any(|&(l, _)| l);
        let any_pulled = raw_presence.values().any(|&(_, p)| p);

        // service_id -> display name (shared services only)
        let svc_names = self.service_name_map()?;

        let mut by_id = self
            .conn
            .prepare("SELECT namespace, subtag FROM tags WHERE id = ?1")?;
        let mut out = Vec::with_capacity(effective.len());
        for id in effective {
            let (l, p) = eff_presence
                .get(&id)
                .copied()
                .unwrap_or((any_local, any_pulled));
            let presence = match (l, p) {
                (true, true) => TagPresence::Both,
                (true, false) => TagPresence::Local,
                (false, true) => TagPresence::Pulled,
                (false, false) => {
                    unreachable!("effective tag {id} has no raw presence (file {file_id})")
                }
            };
            let tag = by_id.query_row(params![id], row_to_tag)?;
            // Collect pulled service names in sorted order (BTreeSet → vec).
            let services = pull_svc_by_canon
                .get(&id)
                .map(|ids| {
                    ids.iter()
                        .filter_map(|sid| svc_names.get(sid))
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let origin = origin_by_canon.get(&id).cloned();
            out.push(TagDetail {
                tag,
                presence,
                services,
                relations: graph.has_relations(id),
                origin,
                pushed: pushed_by_canon
                    .get(&id)
                    .map(|s| s.iter().cloned().collect::<Vec<_>>())
                    .unwrap_or_default(),
            });
        }
        out.sort_unstable_by(|a, b| {
            a.tag
                .namespace
                .cmp(&b.tag.namespace)
                .then_with(|| a.tag.subtag.cmp(&b.tag.subtag))
        });
        Ok(out)
    }

    /// Relations of `tag` for the detail popover: the canonical form, whether the
    /// file carries it via an alias raw mapping, and capped alias/parent/child
    /// sections.
    ///
    /// **Counts** differ by section. **Alias** rows show their *own* raw
    /// `tag_completion_counts` value — usually 0, since files are stored with the
    /// canonical form, and the UI hides a 0. The informative signal for aliases
    /// is *how many* alternate spellings exist (`aliases.total`), not the
    /// per-alias number. **Parent/child** rows show the merged display count (raw
    /// of the canonical plus the sum of raw counts for all its aliases),
    /// consistent with what tag completions show; the canonical's own top-level
    /// `count` is likewise the merged value.
    ///
    /// `cap` is applied server-side by [`RelationGraph::relations_of`]; each
    /// section's `total` is the true pre-cap count so the client can render "… N
    /// more". Items within each section are ranked count desc then namespace asc
    /// then subtag asc.
    ///
    /// Unknown tags (no interned id) return the query tag as `canonical` with
    /// empty sections and `via_alias = false` — this is not an error.
    ///
    /// `via_alias` is `true` iff `file_id` is `Some` **and** the file carries a
    /// current raw mapping whose tag id is in the sibling preimage of the
    /// canonical tag (i.e. the file was tagged with an alias, not the ideal form).
    ///
    /// # Errors
    /// Returns an error if any database query fails.
    pub fn tag_relations(
        &self,
        tag: &Tag,
        file_id: Option<i64>,
        scope: ReadScope,
        cap: usize,
    ) -> Result<TagRelations> {
        let services = self.included_services(scope)?;
        // Obtain graph and completion overlay in one cache round-trip.
        let (graph, completion) = self.ensure_relation_cache(&services)?;

        // Resolve the query tag to an interned id; return early if unknown.
        let Some(raw_id) = self.tag_id(tag)? else {
            return Ok(TagRelations {
                canonical: tag.clone(),
                count: 0,
                via_alias: false,
                aliases: RelationSection::default(),
                parents: RelationSection::default(),
                children: RelationSection::default(),
            });
        };

        // Canonicalize through siblings to get the ideal id. We need it both for
        // the canonical-name DB lookup below and for relations_of (which
        // re-canonicalizes internally, but we need the id separately here).
        let canonical_id = canonicalize(raw_id, graph.siblings());
        let canonical: Tag = self.conn.query_row(
            "SELECT namespace, subtag FROM tags WHERE id = ?1",
            params![canonical_id],
            row_to_tag,
        )?;

        // Merged display count for the canonical itself.
        let count: i64 = if let Some(mc) = completion.merged_count(canonical_id) {
            mc
        } else {
            self.conn
                .query_row(
                    "SELECT current_count FROM tag_completion_counts WHERE tag_id = ?1",
                    params![canonical_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0)
        };

        // Compute the three sections using merged display counts.
        let sections = graph.relations_of(canonical_id, cap);
        // Aliases show their own raw count (hidden when 0); parents/children show
        // merged display counts. See `resolve_relation_section`.
        let aliases =
            self.resolve_relation_section(&sections.aliases, &graph, &completion, true)?;
        let parents =
            self.resolve_relation_section(&sections.parents, &graph, &completion, false)?;
        let children =
            self.resolve_relation_section(&sections.children, &graph, &completion, false)?;

        // `via_alias`: only meaningful when a file_id is supplied. Use a targeted
        // EXISTS probe rather than fetching all mappings for the file.
        let via_alias = if let Some(fid) = file_id {
            let preimage = graph.sibling_preimage_map();
            if let Some(bad_ids) = preimage.get(&canonical_id) {
                if bad_ids.is_empty() {
                    false
                } else {
                    let in_list = int_list(bad_ids.iter().copied());
                    let sql = format!(
                        "SELECT EXISTS(SELECT 1 FROM mappings \
                         WHERE file_id = ?1 AND status = 'current' AND tag_id IN ({in_list}))"
                    );
                    self.conn
                        .query_row(&sql, params![fid], |r| r.get::<_, bool>(0))?
                }
            } else {
                false
            }
        } else {
            false
        };

        Ok(TagRelations {
            canonical,
            count,
            via_alias,
            aliases,
            parents,
            children,
        })
    }

    /// Resolve a capped id list to a [`RelationSection`]: look up each id's tag
    /// name and count, sort count desc / namespace asc / subtag asc, and carry
    /// `capped.total` through.
    ///
    /// `alias_raw` selects the count semantics:
    /// - **`true` (aliases section):** each row shows its *own* raw
    ///   `tag_completion_counts` value — how many files carry that exact
    ///   spelling. This is almost always 0 (files are stored with the canonical
    ///   form), and the UI hides a 0 count. Using the merged count here instead
    ///   would make every alias row show the identical canonical total, which is
    ///   what the "same amount on every alias" bug looked like.
    /// - **`false` (parents / children):** each id is already canonical; the
    ///   displayed count is its merged display count (raw of the canonical plus
    ///   the sum of raw counts for all its aliases), falling back to the
    ///   canonical's own raw value when no alias merging applies, and to 0 if the
    ///   tag has not been mapped yet.
    fn resolve_relation_section(
        &self,
        capped: &naiad_core::RelationCapped,
        graph: &RelationGraph,
        completion: &RelationCompletion,
        alias_raw: bool,
    ) -> Result<RelationSection> {
        let mut tag_stmt = self
            .conn
            .prepare("SELECT namespace, subtag FROM tags WHERE id = ?1")?;
        let mut count_stmt = self
            .conn
            .prepare("SELECT current_count FROM tag_completion_counts WHERE tag_id = ?1")?;
        let mut items: Vec<RelationTag> = Vec::with_capacity(capped.ids.len());
        for &id in &capped.ids {
            let tag: Tag = tag_stmt.query_row(params![id], row_to_tag)?;
            let count: i64 = if alias_raw {
                // Alias row: its own raw mapping count (usually 0, hidden in UI).
                count_stmt
                    .query_row(params![id], |r| r.get(0))
                    .optional()?
                    .unwrap_or(0)
            } else {
                // Parent/child row: merged display count of the canonical id.
                let canon = canonicalize(id, graph.siblings());
                match completion.merged_count(canon) {
                    Some(mc) => mc,
                    None => count_stmt
                        .query_row(params![canon], |r| r.get(0))
                        .optional()?
                        .unwrap_or(0),
                }
            };
            items.push(RelationTag { tag, count });
        }
        items.sort_unstable_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.tag.namespace.cmp(&b.tag.namespace))
                .then_with(|| a.tag.subtag.cmp(&b.tag.subtag))
        });
        Ok(RelationSection {
            items,
            total: capped.total,
        })
    }

    /// Shared-service `id -> display name` map.
    fn service_name_map(&self) -> Result<HashMap<i64, String>> {
        Ok(self
            .list_shared_services()?
            .into_iter()
            .map(|s| (s.id, s.name))
            .collect())
    }

    /// The interned id for `tag`, if it already exists. Read-only — unlike
    /// [`Db::intern_tag`] this never creates a row, so searching for an unknown
    /// tag does not pollute the dictionary.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn tag_id(&self, tag: &Tag) -> Result<Option<i64>> {
        let id = self
            .conn
            .query_row(
                "SELECT id FROM tags WHERE namespace = ?1 AND subtag = ?2",
                params![tag.namespace, tag.subtag],
                |row| row.get(0),
            )
            .optional()?;
        Ok(id)
    }

    /// Files matching `query` under `scope`, merging tag memberships and
    /// relation edges across the included services, as [`FileListing`]s ordered
    /// by hash.
    ///
    /// - [`ReadScope::LocalOnly`] — only the local service's mappings and
    ///   relations are visible.
    /// - [`ReadScope::Merged`] — all services contribute to membership and
    ///   relation expansion (first-wins for siblings, union for parents).
    ///
    /// `expansion` selects relation inference ([`Expansion::Expanded`]) or a
    /// literal match ([`Expansion::Raw`], which evaluates against empty edges).
    ///
    /// # Errors
    /// Returns an error if any query fails.
    pub fn search(
        &self,
        query: &Query,
        scope: ReadScope,
        expansion: Expansion,
    ) -> Result<Vec<FileListing>> {
        self.search_at(query, scope, expansion, unix_now())
    }

    /// Count-only variant of [`Self::search`] that always equals `search(…).len()`.
    ///
    /// For queries without `system:name=` / `name:` predicates this is faster
    /// than `search()` because it skips path decoding. Queries that contain
    /// name-glob predicates fall back to `search_at(…).len()` automatically so
    /// the contract holds unconditionally.
    ///
    /// # Errors
    /// Returns an error if any query fails.
    pub fn search_count(
        &self,
        query: &Query,
        scope: ReadScope,
        expansion: Expansion,
    ) -> Result<u64> {
        self.search_count_at(query, scope, expansion, unix_now())
    }

    /// [`Self::search`], with "now" supplied explicitly rather than read from
    /// the wall clock (#283 decision 9). The parser stays pure — it only ever
    /// produces a duration — so relative-date predicates are resolved
    /// against `now` here, at the one place that knows it. Tests call this
    /// directly to pin `now` for deterministic assertions.
    ///
    /// `name:`/`system:name=` predicates (#283 slice 4, decision 15) are never
    /// evaluated in SQL — `file_locations.path` is a raw-bytes BLOB (ADR 0003)
    /// — so they are excluded from the id-set intersection/subtraction below
    /// and instead applied as a Rust-side post-filter over the representative
    /// location of each already-resolved [`FileListing`] (decision 14).
    fn search_at(
        &self,
        query: &Query,
        scope: ReadScope,
        expansion: Expansion,
        now: i64,
    ) -> Result<Vec<FileListing>> {
        let started = Instant::now();

        // Name globs are collected up front and applied in Rust after
        // `listings_for` (decisions 14/15) — they never contribute to the
        // id-set intersection/subtraction below.
        let name_globs: Vec<(&str, bool)> = query
            .predicates
            .iter()
            .filter_map(|p| match p {
                Predicate::System(SystemPredicate::Name { glob }) => Some((glob.as_str(), false)),
                Predicate::NotSystem(SystemPredicate::Name { glob }) => Some((glob.as_str(), true)),
                _ => None,
            })
            .collect();

        let result = self.build_id_set_at(query, scope, expansion, now)?;
        let mut results = self.listings_for(&result)?;
        if !name_globs.is_empty() {
            // No SQL: file_locations.path is a raw-bytes BLOB (ADR 0003). Match the
            // same lossy basename the DTO layer shows (server.rs::to_dto), on the
            // representative location only (decision 14) — dates use any present
            // location, name does not.
            results.retain(|f| {
                let base = f
                    .path
                    .file_name()
                    .map(|s| s.to_string_lossy().to_lowercase());
                name_globs.iter().all(|(glob, negated)| {
                    let matches = base
                        .as_deref()
                        .is_some_and(|b| naiad_core::glob_matches(glob, b));
                    matches != *negated
                })
            });
        }
        tracing::debug!(
            target: "search",
            matched = results.len() as u64,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "search executed",
        );
        Ok(results)
    }

    /// Shared id-set builder used by both [`Self::search_at`] and
    /// [`Self::search_count_at`]. Produces the raw `HashSet<i64>` before
    /// path-decoding and name-glob post-filtering. Name-glob predicates are
    /// silently skipped (they match no id on their own; the caller applies them
    /// as a post-filter over decoded paths).
    fn build_id_set_at(
        &self,
        query: &Query,
        scope: ReadScope,
        expansion: Expansion,
        now: i64,
    ) -> Result<HashSet<i64>> {
        let services = self.included_services(scope)?;
        // Raw mode evaluates with empty edges: `match_set` then degenerates to the
        // singleton {id} and wildcard matching keeps non-canonical tags — i.e. a
        // purely literal match — while skipping the two merged-edge reads.
        // `Expanded` reads the merged relation graph; `Raw` evaluates the whole
        // query against empty edges. A per-term `=` predicate (MatchMode::Exact)
        // is then routed to `empty` regardless, via `pick` below — so a single
        // term can be literal while the rest of the query still expands.
        let graph: Arc<RelationGraph> = match expansion {
            Expansion::Expanded => self.relation_graph(&services)?,
            Expansion::Raw => Arc::new(RelationGraph::empty()),
        };
        let empty = RelationGraph::empty();
        let blocks = self.block_matcher()?;
        // RejectMatcher is built only for effective (Expanded) searches. Raw
        // search preserves the raw-path maxim (#7): no reject filter on raw paths.
        let reject: Option<RejectMatcher> = match expansion {
            Expansion::Expanded => Some(self.reject_matcher()?),
            Expansion::Raw => None,
        };
        let reject_ref = reject.as_ref();

        // Intersect positive predicates (Tag, Or-group). `None` means "universe".
        let mut matched: Option<HashSet<i64>> = None;
        for pred in &query.predicates {
            let set = match pred {
                Predicate::Tag(t, m) => {
                    let g = pick(*m, &graph, &empty);
                    self.files_matching(t, &services, g, &blocks, reject_ref)?
                }
                Predicate::Or(members) => {
                    let mut union = HashSet::new();
                    for (t, m) in members {
                        let g = pick(*m, &graph, &empty);
                        union.extend(self.files_matching(t, &services, g, &blocks, reject_ref)?);
                    }
                    union
                }
                Predicate::Wild(p, m) => {
                    let g = pick(*m, &graph, &empty);
                    self.wild_files_matching(p, &services, g, &blocks, reject_ref)?
                }
                // Name globs are applied as a post-filter in the caller, not as an
                // id-set — skip rather than intersect with the defensive
                // empty set `system_files_matching` would otherwise return.
                Predicate::System(SystemPredicate::Name { .. }) => continue,
                Predicate::System(p) => match p {
                    SystemPredicate::Origin { name } => {
                        self.origin_files_matching(name.as_deref(), &services, &blocks, reject_ref)?
                    }
                    SystemPredicate::Untagged => {
                        self.untagged_file_ids(&services, &blocks, reject_ref)?
                    }
                    _ => self.system_files_matching(p, now)?,
                },
                Predicate::Text(q) => self.search_notes(q)?,
                Predicate::Not(..)
                | Predicate::NotWild(..)
                | Predicate::NotSystem(_)
                | Predicate::NotText(_) => continue,
            };
            matched = Some(match matched {
                Some(acc) => &acc & &set,
                None => set,
            });
        }

        // Seed with all files if the query was only negations (or empty).
        let mut result = match matched {
            Some(set) => set,
            None => self.all_file_ids()?,
        };

        // Subtract negations.
        for pred in &query.predicates {
            match pred {
                Predicate::Not(t, m) => {
                    let g = pick(*m, &graph, &empty);
                    for id in self.files_matching(t, &services, g, &blocks, reject_ref)? {
                        result.remove(&id);
                    }
                }
                Predicate::NotWild(p, m) => {
                    let g = pick(*m, &graph, &empty);
                    for id in self.wild_files_matching(p, &services, g, &blocks, reject_ref)? {
                        result.remove(&id);
                    }
                }
                // Handled by the post-filter in the caller, not by removal here.
                Predicate::NotSystem(SystemPredicate::Name { .. }) => {}
                Predicate::NotSystem(p) => {
                    let ids = match p {
                        SystemPredicate::Origin { name } => self.origin_files_matching(
                            name.as_deref(),
                            &services,
                            &blocks,
                            reject_ref,
                        )?,
                        SystemPredicate::Untagged => {
                            self.untagged_file_ids(&services, &blocks, reject_ref)?
                        }
                        _ => self.system_files_matching(p, now)?,
                    };
                    for id in ids {
                        result.remove(&id);
                    }
                }
                Predicate::NotText(q) => {
                    for id in self.search_notes(q)? {
                        result.remove(&id);
                    }
                }
                _ => {}
            }
        }

        Ok(result)
    }

    /// Count-only companion to [`Self::search_at`]. Builds the same id set via
    /// [`Self::build_id_set_at`] but skips path decoding, returning only the
    /// cardinality.  Falls back to `search_at(…).len()` when the query
    /// contains name-glob predicates so the result always equals `search().len()`.
    fn search_count_at(
        &self,
        query: &Query,
        scope: ReadScope,
        expansion: Expansion,
        now: i64,
    ) -> Result<u64> {
        let has_name_glob = query.predicates.iter().any(|p| {
            matches!(
                p,
                Predicate::System(SystemPredicate::Name { .. })
                    | Predicate::NotSystem(SystemPredicate::Name { .. })
            )
        });
        if has_name_glob {
            return Ok(self.search_at(query, scope, expansion, now)?.len() as u64);
        }
        Ok(self.build_id_set_at(query, scope, expansion, now)?.len() as u64)
    }

    /// File ids whose current mappings on any of `services` include any tag in
    /// `tag`'s match set.
    fn files_matching(
        &self,
        tag: &Tag,
        services: &[i64],
        graph: &RelationGraph,
        blocks: &BlockMatcher,
        reject: Option<&RejectMatcher>,
    ) -> Result<HashSet<i64>> {
        let Some(id) = self.tag_id(tag)? else {
            return Ok(HashSet::new());
        };
        let ids = graph.match_set(id);
        self.file_ids_with_any_tag(&ids, services, blocks, reject)
    }

    /// File ids whose current mappings on any of `services` include any tag in
    /// `tag_ids`, with suppressed rows filtered out via `blocks`. Empty `tag_ids`
    /// (or empty `services`) yields an empty set (and avoids `tag_id IN ()` /
    /// `service_id IN ()`).
    ///
    /// `reject` is `Some` for effective (expanded) searches and `None` for raw
    /// searches, preserving the raw-path maxim (#7): no `RejectMatcher` is built
    /// or applied on raw paths.
    fn file_ids_with_any_tag(
        &self,
        tag_ids: &BTreeSet<i64>,
        services: &[i64],
        blocks: &BlockMatcher,
        reject: Option<&RejectMatcher>,
    ) -> Result<HashSet<i64>> {
        if tag_ids.is_empty() || services.is_empty() {
            return Ok(HashSet::new());
        }
        let tag_in = int_list(tag_ids.iter().copied());
        let svc_in = int_list(services.iter().copied());
        let sql = format!(
            "SELECT m.file_id, m.tag_id, m.service_id
               FROM mappings m
              WHERE m.service_id IN ({svc_in}) AND m.status = 'current'
                AND m.tag_id IN ({tag_in})"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut out = HashSet::new();
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let file_id: i64 = r.get(0)?;
            let tag_id: i64 = r.get(1)?;
            let service_id: i64 = r.get(2)?;
            if tag_visible(blocks, reject, service_id, file_id, tag_id) {
                out.insert(file_id);
            }
        }
        Ok(out)
    }

    /// File ids whose current mappings on any of `services` carry generation origin
    /// `name` (case-insensitive), or — when `name` is `None` (the reserved `manual`
    /// value) — carry no origin (`origin_id IS NULL`). Visibility (`blocks`/`reject`)
    /// and status/scope filtering mirror `file_ids_with_any_tag`. `origin_id` stays
    /// unindexed (ADR 0026 / #151): this is one linear scan of `mappings`, paid only
    /// when the predicate is used.
    fn origin_files_matching(
        &self,
        name: Option<&str>,
        services: &[i64],
        blocks: &BlockMatcher,
        reject: Option<&RejectMatcher>,
    ) -> Result<HashSet<i64>> {
        // Empty scope: avoid `service_id IN ()`.
        if services.is_empty() {
            return Ok(HashSet::new());
        }
        let svc_in = int_list(services.iter().copied());
        let mut out = HashSet::new();
        match name {
            Some(origin_name) => {
                // Resolve name → id against the tiny `origins` table.
                // COLLATE NOCASE is ASCII case-fold, matching the parser's lowercasing.
                let origin_id: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT id FROM origins WHERE name = ?1 COLLATE NOCASE",
                        params![origin_name],
                        |r| r.get(0),
                    )
                    .optional()?;
                // Unknown name → empty set immediately (no mappings scan, no error).
                let Some(oid) = origin_id else {
                    return Ok(HashSet::new());
                };
                let sql = format!(
                    "SELECT m.file_id, m.tag_id, m.service_id
                       FROM mappings m
                      WHERE m.origin_id = {oid} AND m.service_id IN ({svc_in}) AND m.status = 'current'"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let mut rows = stmt.query([])?;
                while let Some(r) = rows.next()? {
                    let file_id: i64 = r.get(0)?;
                    let tag_id: i64 = r.get(1)?;
                    let service_id: i64 = r.get(2)?;
                    if tag_visible(blocks, reject, service_id, file_id, tag_id) {
                        out.insert(file_id);
                    }
                }
            }
            None => {
                // Manual: origin_id IS NULL.
                let sql = format!(
                    "SELECT m.file_id, m.tag_id, m.service_id
                       FROM mappings m
                      WHERE m.origin_id IS NULL AND m.service_id IN ({svc_in}) AND m.status = 'current'"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let mut rows = stmt.query([])?;
                while let Some(r) = rows.next()? {
                    let file_id: i64 = r.get(0)?;
                    let tag_id: i64 = r.get(1)?;
                    let service_id: i64 = r.get(2)?;
                    if tag_visible(blocks, reject, service_id, file_id, tag_id) {
                        out.insert(file_id);
                    }
                }
            }
        }
        Ok(out)
    }

    /// File ids with no visible `current` tag mapping on `services` (#283 slice
    /// 1, `system:untagged`). Modelled on [`Self::origin_files_matching`]: one
    /// linear scan of `mappings` filtered by [`tag_visible`] gives the *tagged*
    /// set; untagged is everything else. Relation expansion is deliberately
    /// ignored — an implied parent is not a stored tag (see decision 3 of the
    /// #283 plan).
    fn untagged_file_ids(
        &self,
        services: &[i64],
        blocks: &BlockMatcher,
        reject: Option<&RejectMatcher>,
    ) -> Result<HashSet<i64>> {
        // Empty scope: avoid `service_id IN ()` (a syntax error), and with no
        // services in scope every file is untagged.
        if services.is_empty() {
            return self.all_file_ids();
        }
        let svc_in = int_list(services.iter().copied());
        let sql = format!(
            "SELECT m.file_id, m.tag_id, m.service_id
               FROM mappings m
              WHERE m.service_id IN ({svc_in}) AND m.status = 'current'"
        );
        let mut tagged = HashSet::new();
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let file_id: i64 = r.get(0)?;
            let tag_id: i64 = r.get(1)?;
            let service_id: i64 = r.get(2)?;
            if tag_visible(blocks, reject, service_id, file_id, tag_id) {
                tagged.insert(file_id);
            }
        }
        let mut untagged = self.all_file_ids()?;
        untagged.retain(|id| !tagged.contains(id));
        Ok(untagged)
    }

    /// Build a [`BlockMatcher`] from the current block rules. Exact-tag and
    /// pattern rules are resolved to tag ids against the live dictionary.
    /// Unknown exact tags (not yet interned) simply contribute nothing.
    fn block_matcher(&self) -> Result<BlockMatcher> {
        let local_service_ids: HashSet<i64> = self.local_service_ids()?.into_iter().collect();
        let mut suppressed_tag_ids = HashSet::new();
        for rule in self.list_block_rules()? {
            match rule.kind {
                BlockKind::Tag => {
                    if let Ok(tag) = Tag::parse(&rule.target) {
                        if let Some(id) = self.tag_id(&tag)? {
                            suppressed_tag_ids.insert(id);
                        }
                    }
                }
                BlockKind::TagPattern => {
                    if let Ok(pat) = TagPattern::parse(&rule.target) {
                        for id in self.tag_ids_matching_pattern(&pat)? {
                            suppressed_tag_ids.insert(id);
                        }
                    }
                }
                BlockKind::Author => {} // author blocks no longer applied
            }
        }
        Ok(BlockMatcher {
            suppressed_tag_ids,
            local_service_ids,
        })
    }

    /// Build a [`RejectMatcher`] from all current mapping rejections. Rebuilt on
    /// each read so a reject/undo takes effect immediately (same discipline as
    /// [`Db::block_matcher`]).
    ///
    /// # Errors
    /// Returns an error if a statement fails.
    pub(crate) fn reject_matcher(&self) -> Result<RejectMatcher> {
        let mut stmt = self
            .conn
            .prepare("SELECT service_id, file_id, tag_id FROM mapping_rejections")?;
        let rejected = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(RejectMatcher { rejected })
    }

    /// Every tag id whose text matches `pattern`. Unlike
    /// [`Db::pattern_canonical_tag_ids`], this does **not** filter to canonical
    /// tags — a block must suppress the literal tag a mapping points at, alias or
    /// not.
    fn tag_ids_matching_pattern(&self, pattern: &TagPattern) -> Result<Vec<i64>> {
        let ids: Vec<i64> = match pattern {
            TagPattern::NamespaceAny { namespace } => {
                let mut stmt = self
                    .conn
                    .prepare("SELECT id FROM tags WHERE namespace = ?1")?;
                stmt.query_map(params![namespace], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            TagPattern::NamespaceGlob { namespace, glob } => {
                let like = like_glob(glob);
                let mut stmt = self.conn.prepare(
                    "SELECT id FROM tags WHERE namespace = ?1 AND subtag LIKE ?2 ESCAPE '\\'",
                )?;
                stmt.query_map(params![namespace, like], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            TagPattern::AnyNamespaceGlob { glob } => {
                let like = like_glob(glob);
                let mut stmt = self
                    .conn
                    .prepare("SELECT id FROM tags WHERE subtag LIKE ?1 ESCAPE '\\'")?;
                stmt.query_map(params![like], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
        };
        Ok(ids)
    }

    /// Canonical tag ids whose text matches `pattern`. Bad aliases are filtered
    /// out (an alias whose ideal lies elsewhere must not match a namespace/prefix
    /// it only spells), so this matches the same canonical tags that appear in
    /// effective tag sets.
    fn pattern_canonical_tag_ids(
        &self,
        pattern: &TagPattern,
        siblings: &SiblingEdges,
    ) -> Result<Vec<i64>> {
        let ids: Vec<i64> = match pattern {
            TagPattern::NamespaceAny { namespace } => {
                let mut stmt = self
                    .conn
                    .prepare("SELECT id FROM tags WHERE namespace = ?1")?;
                stmt.query_map(params![namespace], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            TagPattern::NamespaceGlob { namespace, glob } => {
                let like = like_glob(glob);
                let mut stmt = self.conn.prepare(
                    "SELECT id FROM tags WHERE namespace = ?1 AND subtag LIKE ?2 ESCAPE '\\'",
                )?;
                stmt.query_map(params![namespace, like], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            TagPattern::AnyNamespaceGlob { glob } => {
                let like = like_glob(glob);
                let mut stmt = self
                    .conn
                    .prepare("SELECT id FROM tags WHERE subtag LIKE ?1 ESCAPE '\\'")?;
                stmt.query_map(params![like], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
        };
        Ok(ids
            .into_iter()
            .filter(|&id| canonicalize(id, siblings) == id)
            .collect())
    }

    /// File ids matching a wildcard `pattern`: the union of `match_set` over every
    /// canonical tag the pattern matches, resolved through mappings on any of
    /// `services`.
    fn wild_files_matching(
        &self,
        pattern: &TagPattern,
        services: &[i64],
        graph: &RelationGraph,
        blocks: &BlockMatcher,
        reject: Option<&RejectMatcher>,
    ) -> Result<HashSet<i64>> {
        let mut tag_ids = BTreeSet::new();
        for canonical in self.pattern_canonical_tag_ids(pattern, graph.siblings())? {
            tag_ids.extend(graph.match_set(canonical));
        }
        self.file_ids_with_any_tag(&tag_ids, services, blocks, reject)
    }

    /// File ids matching a single system (metadata) predicate, read from the
    /// `files` table, or from `file_locations` for the location-backed date
    /// fields (`created_at`/`modified_at`). Independent of `service_id` —
    /// neither table varies by tag service. NULL columns never satisfy a
    /// comparison (so a dimensionless file is excluded by `width>0`); negation
    /// in `search` re-includes them by subtraction. `now` is consulted only by
    /// a relative-date value (decision 9).
    fn system_files_matching(&self, pred: &SystemPredicate, now: i64) -> Result<HashSet<i64>> {
        let rows = match pred {
            SystemPredicate::Compare { field, op, value } => {
                // `column` and `sql_op` come from enums — fixed string literals,
                // never user text — so there is no injection surface; only `value`
                // is bound.
                let column = match field {
                    SysField::Size => "size",
                    SysField::Width => "width",
                    SysField::Height => "height",
                    SysField::Duration => "duration_ms",
                };
                let sql_op = match op {
                    CmpOp::Gt => ">",
                    CmpOp::Lt => "<",
                    CmpOp::Ge => ">=",
                    CmpOp::Le => "<=",
                    CmpOp::Eq => "=",
                };
                let sql = format!("SELECT id FROM files WHERE {column} {sql_op} ?1");
                let mut stmt = self.conn.prepare(&sql)?;
                stmt.query_map(params![value], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<HashSet<i64>>>()?
            }
            SystemPredicate::FileType { mime } => {
                let mut stmt = self.conn.prepare("SELECT id FROM files WHERE mime = ?1")?;
                stmt.query_map(params![mime], |r| r.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<HashSet<i64>>>()?
            }
            SystemPredicate::FileTypeCategory { category } => {
                // Category → SQL mapping (#288).
                // Scanner ingests only bmp/gif/jpeg/png/tiff/webp; `video/*`
                // matches nothing until video metadata is supported.
                // Animated WebP / APNG are not distinguished from their static
                // counterparts by the scanner, so Animation proxy is gif-only.
                let ids: HashSet<i64> = match category {
                    FileCategory::Image => {
                        // All image/* except image/gif (gif is the Animation proxy).
                        let mut stmt = self.conn.prepare(
                            "SELECT id FROM files \
                             WHERE mime LIKE 'image/%' AND mime <> 'image/gif'",
                        )?;
                        stmt.query_map([], |r| r.get::<_, i64>(0))?
                            .collect::<rusqlite::Result<HashSet<i64>>>()?
                    }
                    FileCategory::Animation => {
                        // Proxy: image/gif only. Animated WebP/APNG not captured.
                        let mut stmt = self
                            .conn
                            .prepare("SELECT id FROM files WHERE mime = 'image/gif'")?;
                        stmt.query_map([], |r| r.get::<_, i64>(0))?
                            .collect::<rusqlite::Result<HashSet<i64>>>()?
                    }
                    FileCategory::Video => {
                        // All video/* MIME types. Matches nothing until the scanner
                        // ingests video files and populates duration_ms.
                        let mut stmt = self
                            .conn
                            .prepare("SELECT id FROM files WHERE mime LIKE 'video/%'")?;
                        stmt.query_map([], |r| r.get::<_, i64>(0))?
                            .collect::<rusqlite::Result<HashSet<i64>>>()?
                    }
                };
                ids
            }
            SystemPredicate::Date { field, op, value } => {
                let (lo, hi) = date_window(*op, *value, now);
                // `col`/the table come from the enum — a fixed string literal,
                // never user text — so there is no injection surface; only
                // `lo`/`hi` are bound. Each arm binds its own column, so there
                // is no fallthrough case to guard defensively.
                match field {
                    DateField::ImportedAt => {
                        let mut stmt = self.conn.prepare(
                            "SELECT id FROM files WHERE imported_at >= ?1 AND imported_at < ?2",
                        )?;
                        stmt.query_map(params![lo, hi], |r| r.get::<_, i64>(0))?
                            .collect::<rusqlite::Result<HashSet<i64>>>()?
                    }
                    DateField::CreatedAt => {
                        let mut stmt = self.conn.prepare(
                            "SELECT DISTINCT l.file_id FROM file_locations l
                              WHERE l.present = 1 AND l.created_at >= ?1 AND l.created_at < ?2",
                        )?;
                        stmt.query_map(params![lo, hi], |r| r.get::<_, i64>(0))?
                            .collect::<rusqlite::Result<HashSet<i64>>>()?
                    }
                    DateField::ModifiedAt => {
                        let mut stmt = self.conn.prepare(
                            "SELECT DISTINCT l.file_id FROM file_locations l
                              WHERE l.present = 1 AND l.mtime >= ?1 AND l.mtime < ?2",
                        )?;
                        stmt.query_map(params![lo, hi], |r| r.get::<_, i64>(0))?
                            .collect::<rusqlite::Result<HashSet<i64>>>()?
                    }
                }
            }
            // `Origin` and `Untagged` are dispatched in `search` before reaching
            // this method; they should never arrive here. Return an empty set
            // defensively.
            SystemPredicate::Origin { .. } => HashSet::new(),
            SystemPredicate::Untagged => HashSet::new(),
            // `Name` is never resolved via an id-set: it is filtered in Rust,
            // after `listings_for`, over the representative location (#283
            // slice 4, decisions 14/15). Skipped in `search_at`'s two id-set
            // loops, so this arm should never arrive here either; empty set
            // defensively.
            SystemPredicate::Name { .. } => HashSet::new(),
        };
        Ok(rows)
    }

    /// All file content ids.
    fn all_file_ids(&self) -> Result<HashSet<i64>> {
        let mut stmt = self.conn.prepare("SELECT id FROM files")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<HashSet<i64>>>()?;
        Ok(rows)
    }

    /// Resolve content ids to [`FileListing`]s (one representative location each),
    /// ordered by hash for deterministic output.
    fn listings_for(&self, ids: &HashSet<i64>) -> Result<Vec<FileListing>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let in_list = int_list(ids.iter().copied());
        // Require a present location so search never surfaces files whose every
        // location is missing (deleted from disk, or hidden on unwatch).
        let sql = format!(
            "SELECT f.blake3, f.size, l.path, f.imported_at, l.created_at, l.mtime, f.mime
             FROM files f
             JOIN file_locations l ON l.file_id = f.id AND l.present = 1
             WHERE f.id IN ({in_list})
             GROUP BY f.id
             ORDER BY f.blake3"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map([], row_to_listing)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// All current sibling edges for `service_id` as `(bad, ideal)` tag pairs,
    /// ordered by the bad tag.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_siblings(&self, service_id: i64) -> Result<Vec<(Tag, Tag)>> {
        let mut stmt = self.conn.prepare(
            "SELECT b.namespace, b.subtag, i.namespace, i.subtag
             FROM tag_siblings s
             JOIN tags b ON b.id = s.bad_tag_id
             JOIN tags i ON i.id = s.ideal_tag_id
             WHERE s.service_id = ?1 AND s.status = 'current'
             ORDER BY b.namespace, b.subtag",
        )?;
        let rows = stmt
            .query_map(params![service_id], |r| {
                Ok((
                    Tag {
                        namespace: r.get(0)?,
                        subtag: r.get(1)?,
                    },
                    Tag {
                        namespace: r.get(2)?,
                        subtag: r.get(3)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// All current parent edges for `service_id` as `(child, parent)` tag pairs,
    /// ordered by the child tag.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_parents(&self, service_id: i64) -> Result<Vec<(Tag, Tag)>> {
        let mut stmt = self.conn.prepare(
            "SELECT c.namespace, c.subtag, p.namespace, p.subtag
             FROM tag_parents r
             JOIN tags c ON c.id = r.child_tag_id
             JOIN tags p ON p.id = r.parent_tag_id
             WHERE r.service_id = ?1 AND r.status = 'current'
             ORDER BY c.namespace, c.subtag",
        )?;
        let rows = stmt
            .query_map(params![service_id], |r| {
                Ok((
                    Tag {
                        namespace: r.get(0)?,
                        subtag: r.get(1)?,
                    },
                    Tag {
                        namespace: r.get(2)?,
                        subtag: r.get(3)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every current relation edge across all services, with provenance, for the
    /// `relation list` read path. Ordered by kind, then service name, then the
    /// `from` tag. Distinct from [`Db::list_siblings`]/[`Db::list_parents`], which
    /// are single-service and presence-less.
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn list_relation_edges(&self) -> Result<Vec<RelationEdgeRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT kind, fns, fsub, tns, tsub, service, author FROM (
                 SELECT 'sibling' AS kind, b.namespace AS fns, b.subtag AS fsub,
                        i.namespace AS tns, i.subtag AS tsub,
                        sv.name AS service, s.author AS author
                 FROM tag_siblings s
                 JOIN tags b ON b.id = s.bad_tag_id
                 JOIN tags i ON i.id = s.ideal_tag_id
                 JOIN services sv ON sv.id = s.service_id
                 WHERE s.status = 'current'
                 UNION ALL
                 SELECT 'parent' AS kind, c.namespace AS fns, c.subtag AS fsub,
                        p.namespace AS tns, p.subtag AS tsub,
                        sv.name AS service, r.author AS author
                 FROM tag_parents r
                 JOIN tags c ON c.id = r.child_tag_id
                 JOIN tags p ON p.id = r.parent_tag_id
                 JOIN services sv ON sv.id = r.service_id
                 WHERE r.status = 'current'
             )
             ORDER BY kind, service, fns, fsub",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let kind = match r.get::<_, String>(0)?.as_str() {
                    "parent" => EdgeKind::Parent,
                    _ => EdgeKind::Sibling,
                };
                Ok(RelationEdgeRow {
                    kind,
                    from: Tag {
                        namespace: r.get(1)?,
                        subtag: r.get(2)?,
                    },
                    to: Tag {
                        namespace: r.get(3)?,
                        subtag: r.get(4)?,
                    },
                    service: r.get(5)?,
                    author: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Per-service relation counts and last-relation-pull time, for the
    /// `relation status` read path. Reports every service, ordered by id (the
    /// seeded local service first).
    ///
    /// # Errors
    /// Returns an error if a query fails.
    pub fn relation_status(&self) -> Result<Vec<ServiceRelationStatus>> {
        let mut stmt = self.conn.prepare(
            "SELECT sv.name,
                    (SELECT COUNT(*) FROM tag_siblings s
                       WHERE s.service_id = sv.id AND s.status = 'current'),
                    (SELECT COUNT(*) FROM tag_parents r
                       WHERE r.service_id = sv.id AND r.status = 'current'),
                    sv.last_relation_pull_at
             FROM services sv
             ORDER BY sv.id",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(ServiceRelationStatus {
                    service: r.get(0)?,
                    siblings: r.get::<_, i64>(1)? as u64,
                    parents: r.get::<_, i64>(2)? as u64,
                    last_pull: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The id of any service named `name`, if it exists.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn service_id_by_name(&self, name: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM services WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// The SHA-256 hex stored for the file with `hash`, if known.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn sha256_of(&self, hash: &Hash) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT sha256 FROM files WHERE blake3 = ?1")?;
        Ok(stmt
            .query_row(params![hash.to_hex()], |r| r.get(0))
            .optional()?
            .flatten())
    }

    /// Create a dedicated local service named `name`, returning its id.
    ///
    /// # Errors
    /// Returns an error if the name is already taken or the statement fails.
    pub fn add_local_service(&self, name: &str, origin: Option<&str>) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO services (name, scope, origin) VALUES (?1, 'local', ?2)",
            params![name, origin],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Set a service's origin, only if it is currently NULL.
    ///
    /// Lets callers heal service rows created before origin attribution
    /// existed without clobbering an origin that was set deliberately.
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn set_service_origin_if_null(&self, service_id: i64, origin: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE services SET origin = ?2 WHERE id = ?1 AND origin IS NULL",
            params![service_id, origin],
        )?;
        Ok(())
    }

    /// How many files in the library have no SHA-256 interop hash, regardless
    /// of whether they are currently present on disk.
    ///
    /// This is the **true** count of files that cannot yet participate in a
    /// sha256-domain pull: if a file has no sha256 it derives no bucket key
    /// and its tags are silently absent from the pull result, present or not.
    /// The two sub-populations are:
    ///
    /// * **Backfillable** — file is present (`present = 1`), so naiad can open
    ///   and hash it. Counted by [`Db::count_files_missing_sha256_present`].
    /// * **Offline** — file has no present location; it cannot be hashed until
    ///   the volume comes back online and a rescan fills in the sha256. The
    ///   difference between this count and the present count tells an operator
    ///   how many files are in this state.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn count_files_missing_sha256(&self) -> Result<u64> {
        // No location join needed: a files row with sha256 IS NULL is missing
        // regardless of how many (or zero) locations it has.
        let n: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM files WHERE sha256 IS NULL", [], |r| {
                    r.get(0)
                })?;
        Ok(n as u64)
    }

    /// How many **present** files still lack a SHA-256 interop hash.
    ///
    /// The cheap counterpart of [`Db::files_missing_sha256_after`], for the
    /// decision "is a backfill needed at all?" — a full SHA-256-domain pull
    /// asks this on every run and must not materialise a path list to answer
    /// it. Uses the `present = 1` join: a file the client cannot open cannot
    /// be re-hashed, so it is not backfillable work.
    ///
    /// For the full missing count (present + offline) see
    /// [`Db::count_files_missing_sha256`].
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn count_files_missing_sha256_present(&self) -> Result<u64> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM (
                 SELECT f.id
                 FROM files f
                 JOIN file_locations l ON l.file_id = f.id AND l.present = 1
                 WHERE f.sha256 IS NULL
                 GROUP BY f.id
             )",
            [],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    /// One page of present files lacking a SHA-256, as `(file_id, path)`:
    /// at most `limit` rows with `id > after_id`, ascending.
    ///
    /// **Paging is by id, not by a bare `LIMIT`, and that is load-bearing.** A
    /// file that stays in the result set because it could not be hashed (an
    /// offline volume, a file held under an exclusive handle) would re-fill
    /// every page of a `LIMIT`-only query and starve the readable files behind
    /// it forever — the caller would loop making no progress. An ascending id
    /// cursor guarantees each page strictly advances regardless of how many
    /// rows the previous page failed to resolve.
    ///
    /// Only present files are returned: an offline file genuinely cannot be
    /// re-hashed until its volume comes back online. For the total (present +
    /// offline) missing count see [`Db::count_files_missing_sha256`].
    ///
    /// Note the `LIMIT` bounds the rows *returned*, not the work SQLite does:
    /// the plan scans `file_locations` and groups into a temp b-tree, so the
    /// engine still touches every matching row per call.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn files_missing_sha256_after(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<(i64, PathBuf)>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, l.path
             FROM files f
             JOIN file_locations l ON l.file_id = f.id AND l.present = 1
             WHERE f.sha256 IS NULL AND f.id > ?1
             GROUP BY f.id
             ORDER BY f.id
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![after_id, limit as i64], |r| {
                let id: i64 = r.get(0)?;
                let bytes: Vec<u8> = r.get(1)?;
                Ok((id, path_from_bytes(&bytes)))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Present files lacking a SHA-256, as `(file_id, path)`.
    ///
    /// Prefer [`Db::files_missing_sha256_after`] for production paths to
    /// avoid loading an unbounded list into memory. This unbounded form exists
    /// for tests that assert exact set membership.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn files_missing_sha256(&self) -> Result<Vec<(i64, PathBuf)>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, l.path
             FROM files f
             JOIN file_locations l ON l.file_id = f.id AND l.present = 1
             WHERE f.sha256 IS NULL
             GROUP BY f.id",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let id: i64 = r.get(0)?;
                let bytes: Vec<u8> = r.get(1)?;
                Ok((id, path_from_bytes(&bytes)))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Distinct SHA-256 hexes of present library files. The key set a
    /// library-scoped import intersects against the source DB — "pull tags for
    /// the files I actually have". Files without a SHA-256 (un-backfilled) are
    /// skipped; run [`Db::files_missing_sha256`] backfill first to include them.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn library_sha256s(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT f.sha256
             FROM files f
             JOIN file_locations l ON l.file_id = f.id AND l.present = 1
             WHERE f.sha256 IS NOT NULL",
        )?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Present library files as `(file_id, sha256-hex)`. Unlike
    /// [`Db::library_sha256s`] this keeps the file id, so a library-scoped import
    /// can apply pulled tags directly to the file (no SHA-256 → file resolve
    /// round-trip). Files without a SHA-256 are skipped.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn library_files_with_sha256(&self) -> Result<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT f.id, f.sha256
             FROM files f
             JOIN file_locations l ON l.file_id = f.id AND l.present = 1
             WHERE f.sha256 IS NOT NULL",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Apply imported `(file_id, tag)` mappings to `service_id` in one
    /// transaction, interning tags as needed. Existing rows are left untouched
    /// (`ON CONFLICT DO NOTHING`). Returns the number of *new* rows written.
    ///
    /// Used by the library-scoped import to commit tags in bounded batches so a
    /// long import lands file-by-file and survives interruption — distinct from
    /// the staging/resolve path the full import uses for not-yet-present files.
    ///
    /// # Errors
    /// Returns an error if any statement fails (the transaction is rolled back).
    pub fn apply_mappings_batch(&self, service_id: i64, items: &[(i64, Tag)]) -> Result<u64> {
        let started = Instant::now();
        let tx = self.conn.unchecked_transaction()?;
        let now = unix_now();
        let mut applied = 0u64;
        for (file_id, tag) in items {
            let tag_id = self.intern_tag(tag)?;
            let n = self.conn.execute(
                "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at)
                 VALUES (?1, ?2, ?3, 'current', ?4)
                 ON CONFLICT(file_id, tag_id, service_id) DO NOTHING",
                params![file_id, tag_id, service_id, now],
            )?;
            applied += n as u64;
            tracing::trace!(target: "db", file_id, %tag, "apply mapping row");
        }
        tx.commit()?;
        tracing::debug!(target: "db", target_service = service_id, applied, submitted = items.len() as u64, elapsed_ms = started.elapsed().as_millis() as u64, "applied mapping batch");
        Ok(applied)
    }

    /// Set the SHA-256 hex for a file row.
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn set_sha256(&self, file_id: i64, sha256: &str) -> Result<()> {
        let sha_lc = sha256.to_lowercase();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE files SET sha256 = ?1 WHERE id = ?2",
            params![sha_lc, file_id],
        )?;
        let needs_stamp: bool = tx.query_row(
            "SELECT sha256 IS NOT NULL AND sha256_seq IS NULL FROM files WHERE id = ?1",
            params![file_id],
            |r| r.get(0),
        )?;
        if needs_stamp {
            let seq = Self::reserve_sha256_seq(&tx, 1)?;
            tx.execute(
                "UPDATE files SET sha256_seq = ?1 WHERE id = ?2",
                params![seq, file_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Stage one imported file→tag record by SHA-256. Idempotent on
    /// `(sha256, tag_id, service_id)`; a later row updates the status.
    ///
    /// # Errors
    /// Returns an error if the statement fails.
    pub fn stage_mapping(
        &self,
        sha256: &str,
        tag_id: i64,
        service_id: i64,
        status: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO staged_mappings (sha256, tag_id, service_id, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(sha256, tag_id, service_id)
             DO UPDATE SET status = excluded.status, created_at = excluded.created_at",
            params![sha256, tag_id, service_id, status, unix_now()],
        )?;
        Ok(())
    }

    /// Stage a batch of imported file→tag mappings for `service_id` in a
    /// single transaction, interning each tag through `cache` so repeated tags
    /// cost only a [`HashMap`] lookup after the first occurrence.
    ///
    /// SQL is identical to [`Db::stage_mapping`]: `ON CONFLICT … DO UPDATE SET
    /// status` ensures a later entry for the same `(sha256, tag_id, service_id)`
    /// key wins, so within-batch ordering is preserved. Prepared statements are
    /// cached per connection via [`Connection::prepare_cached`].
    ///
    /// The tuple is `(sha256, tag, status)`.
    ///
    /// Returns the number of items processed (equal to `items.len()`). This
    /// matches how the daemon's old `DbSink` counted `mappings_staged` — one
    /// per record submitted, not one per row changed.
    ///
    /// # Errors
    /// Returns an error if any statement fails; the transaction is rolled back.
    pub fn stage_mappings_batch(
        &self,
        service_id: i64,
        items: &[(String, Tag, &str)],
        cache: &mut TagCache,
    ) -> Result<u64> {
        let started = Instant::now();
        let tx = self.conn.unchecked_transaction()?;
        let now = unix_now();
        let mut pending = TagCache::new();
        {
            let mut stmt = self.conn.prepare_cached(
                "INSERT INTO staged_mappings (sha256, tag_id, service_id, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(sha256, tag_id, service_id)
                 DO UPDATE SET status = excluded.status, created_at = excluded.created_at",
            )?;
            for (sha256, tag, status) in items {
                let tag_id = self.intern_tag_cached(tag, cache, &mut pending)?;
                stmt.execute(params![sha256, tag_id, service_id, status, now])?;
                tracing::trace!(target: "db", %sha256, %tag, %status, "stage mapping row");
            }
        }
        tx.commit()?;
        cache.0.extend(pending.0);
        tracing::debug!(target: "db", target_service = service_id, staged = items.len() as u64, elapsed_ms = started.elapsed().as_millis() as u64, "staged mapping batch");
        Ok(items.len() as u64)
    }

    /// Batch-apply sibling relations for `service_id` in a single transaction,
    /// interning both tags through `cache`.
    ///
    /// SQL is identical to [`Db::add_sibling`]: `ON CONFLICT … DO UPDATE SET
    /// ideal_tag_id` so re-aliasing replaces the prior ideal for a bad tag.
    /// Items whose bad and ideal tags resolve to the same id (self-relations)
    /// are silently skipped and excluded from the returned count — mirroring
    /// how the daemon's old `DbSink` swallowed [`Error::SelfRelation`].
    ///
    /// Returns the number of items applied (self-relations excluded).
    ///
    /// # Errors
    /// Returns an error if any statement fails; the transaction is rolled back.
    pub fn add_siblings_batch(
        &self,
        service_id: i64,
        items: &[(Tag, Tag)],
        cache: &mut TagCache,
    ) -> Result<u64> {
        let started = Instant::now();
        let tx = self.conn.unchecked_transaction()?;
        let now = unix_now();
        let mut applied = 0u64;
        let mut pending = TagCache::new();
        {
            let mut stmt = self.conn.prepare_cached(
                "INSERT INTO tag_siblings
                     (bad_tag_id, ideal_tag_id, service_id, status, created_at)
                 VALUES (?1, ?2, ?3, 'current', ?4)
                 ON CONFLICT(bad_tag_id, service_id)
                 DO UPDATE SET ideal_tag_id = excluded.ideal_tag_id,
                               status = 'current',
                               created_at = excluded.created_at",
            )?;
            for (bad, ideal) in items {
                let bad_id = self.intern_tag_cached(bad, cache, &mut pending)?;
                let ideal_id = self.intern_tag_cached(ideal, cache, &mut pending)?;
                tracing::trace!(target: "db", from = %bad, to = %ideal, "add sibling row");
                if bad_id == ideal_id {
                    continue; // SelfRelation — skip, do not count
                }
                stmt.execute(params![bad_id, ideal_id, service_id, now])?;
                applied += 1;
            }
        }
        tx.commit()?;
        cache.0.extend(pending.0);
        tracing::debug!(target: "db", target_service = service_id, applied, elapsed_ms = started.elapsed().as_millis() as u64, "applied sibling batch");
        Ok(applied)
    }

    /// Batch-apply parent relations for `service_id` in a single transaction,
    /// interning both tags through `cache`.
    ///
    /// SQL is identical to [`Db::add_parent`]: `ON CONFLICT … DO NOTHING`
    /// makes this idempotent — adding an existing `(child, parent)` edge is a
    /// no-op. Items whose child and parent tags resolve to the same id
    /// (self-relations) are silently skipped and excluded from the returned
    /// count, mirroring how the daemon's old `DbSink` swallowed
    /// [`Error::SelfRelation`].
    ///
    /// Returns the number of items applied (self-relations excluded).
    ///
    /// # Errors
    /// Returns an error if any statement fails; the transaction is rolled back.
    pub fn add_parents_batch(
        &self,
        service_id: i64,
        items: &[(Tag, Tag)],
        cache: &mut TagCache,
    ) -> Result<u64> {
        let started = Instant::now();
        let tx = self.conn.unchecked_transaction()?;
        let now = unix_now();
        let mut applied = 0u64;
        let mut pending = TagCache::new();
        {
            let mut stmt = self.conn.prepare_cached(
                "INSERT INTO tag_parents
                     (child_tag_id, parent_tag_id, service_id, status, created_at)
                 VALUES (?1, ?2, ?3, 'current', ?4)
                 ON CONFLICT(child_tag_id, parent_tag_id, service_id) DO NOTHING",
            )?;
            for (child, parent) in items {
                let child_id = self.intern_tag_cached(child, cache, &mut pending)?;
                let parent_id = self.intern_tag_cached(parent, cache, &mut pending)?;
                tracing::trace!(target: "db", from = %child, to = %parent, "add parent row");
                if child_id == parent_id {
                    continue; // SelfRelation — skip, do not count
                }
                stmt.execute(params![child_id, parent_id, service_id, now])?;
                applied += 1;
            }
        }
        tx.commit()?;
        cache.0.extend(pending.0);
        tracing::debug!(target: "db", target_service = service_id, applied, elapsed_ms = started.elapsed().as_millis() as u64, "applied parent batch");
        Ok(applied)
    }

    /// Set the SHA-256 hex for a batch of file rows in a single transaction.
    ///
    /// SQL is identical to [`Db::set_sha256`]. Prepared statements are cached
    /// via [`Connection::prepare_cached`].
    ///
    /// Returns the number of items processed (equal to `items.len()`).
    ///
    /// # Errors
    /// Returns an error if any statement fails; the transaction is rolled back.
    pub fn set_sha256_batch(&self, items: &[(i64, String)]) -> Result<u64> {
        let started = Instant::now();
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = self
                .conn
                .prepare_cached("UPDATE files SET sha256 = lower(?1) WHERE id = ?2")?;
            for (file_id, sha256) in items {
                stmt.execute(params![sha256, file_id])?;
                tracing::trace!(target: "db", file_id, %sha256, "set sha256 row");
            }
        }
        // Which of this batch's rows just gained a sha256 (seq still NULL)?
        // Collect their ids in a stable order so the reserved range is assigned
        // deterministically low-id → low-seq.
        let mut to_stamp: Vec<i64> = Vec::new();
        {
            let mut q = self.conn.prepare_cached(
                "SELECT id FROM files WHERE id = ?1 AND sha256 IS NOT NULL AND sha256_seq IS NULL",
            )?;
            for (file_id, _) in items {
                if let Some(id) = q
                    .query_row(params![file_id], |r| r.get::<_, i64>(0))
                    .optional()?
                {
                    to_stamp.push(id);
                }
            }
        }
        to_stamp.sort_unstable();
        to_stamp.dedup();
        if !to_stamp.is_empty() {
            // One reservation for the whole batch (see spec §"The counter
            // itself"): a single UPDATE … + n … RETURNING, not n probes.
            let n = to_stamp.len() as i64;
            let hi = Self::reserve_sha256_seq(&tx, n)?;
            let base = hi - n + 1;
            let mut up = self
                .conn
                .prepare_cached("UPDATE files SET sha256_seq = ?1 WHERE id = ?2")?;
            for (i, id) in to_stamp.iter().enumerate() {
                up.execute(params![base + i as i64, id])?;
            }
        }
        tx.commit()?;
        tracing::debug!(target: "db", rows = items.len() as u64, elapsed_ms = started.elapsed().as_millis() as u64, "set sha256 batch");
        Ok(items.len() as u64)
    }

    /// Resolve staged rows for `service_id` whose SHA-256 matches a known file:
    /// `current` rows become `mappings`, `deleted` rows retract them. Resolved
    /// rows are deleted from staging. Returns the number of staged rows applied.
    ///
    /// `domain` names the provenance the resolved rows carry (migration 0034).
    /// Staged rows are SHA-256-keyed (`stage_mapping` keys on `sha256`), so in
    /// practice this is `"sha256"`, but the bit is threaded rather than
    /// hard-coded so the function stays honest about what it stamps — and so the
    /// SHA-256 leg's merge can actually reap these rows (it only ever clears the
    /// sha256 bit; a row mislabelled with the blake3 DEFAULT would leak).
    ///
    /// # Errors
    /// Returns an error if any statement fails.
    pub fn resolve_staged_mappings(&self, service_id: i64, domain: &str) -> Result<u64> {
        self.resolve_staged_mappings_with_origin(service_id, domain, None)
    }

    /// Like [`Db::resolve_staged_mappings`] but stamps `origin_id` on the
    /// INSERT path only (never on the `ON CONFLICT DO UPDATE` path).
    ///
    /// Used by the external-plugin bulk-import path so that `mappings.origin_id`
    /// is set immediately for consume-side origin filters (`system:origin=…`)
    /// without violating the no-index guard (ADR 0034/#151): `origin_id` is
    /// absent from the conflict-update expression.
    ///
    /// When `origin_id` is `None` this degenerates to the standard
    /// [`Db::resolve_staged_mappings`] behaviour.
    ///
    /// # Errors
    /// Returns an error if any statement fails.
    pub fn resolve_staged_mappings_with_origin(
        &self,
        service_id: i64,
        domain: &str,
        origin_id: Option<i64>,
    ) -> Result<u64> {
        let started = Instant::now();
        let bit = domain_bit(domain);
        // When origin_id is Some, add it to the INSERT column list but keep it
        // absent from the DO UPDATE expression — origin_id rides the INSERT only.
        match origin_id {
            None => {
                self.conn.execute(
                    "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at, domains)
                     SELECT f.id, s.tag_id, s.service_id, 'current', s.created_at, ?2
                     FROM staged_mappings s
                     JOIN files f ON f.sha256 = s.sha256
                     WHERE s.service_id = ?1 AND s.status = 'current'
                     ON CONFLICT(file_id, tag_id, service_id) DO UPDATE SET
                         status = 'current',
                         domains = domains | ?2",
                    params![service_id, bit],
                )?;
            }
            Some(oid) => {
                self.conn.execute(
                    "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at, domains, origin_id)
                     SELECT f.id, s.tag_id, s.service_id, 'current', s.created_at, ?2, ?3
                     FROM staged_mappings s
                     JOIN files f ON f.sha256 = s.sha256
                     WHERE s.service_id = ?1 AND s.status = 'current'
                     ON CONFLICT(file_id, tag_id, service_id) DO UPDATE SET
                         status = 'current',
                         domains = domains | ?2",
                    params![service_id, bit, oid],
                )?;
            }
        };
        // Retract this domain's claim on staged deletes, then reap rows whose
        // mask reached 0 — mirroring merge_mapping_delta's delete path so a row
        // both domains supply survives a sha256 retraction with its blake3 bit.
        self.conn.execute(
            "UPDATE mappings SET domains = domains & ~?2
             WHERE service_id = ?1
               AND (file_id, tag_id) IN (
                   SELECT f.id, s.tag_id
                   FROM staged_mappings s
                   JOIN files f ON f.sha256 = s.sha256
                   WHERE s.service_id = ?1 AND s.status = 'deleted'
               )",
            params![service_id, bit],
        )?;
        self.conn.execute(
            "DELETE FROM mappings WHERE service_id = ?1 AND domains = 0",
            params![service_id],
        )?;
        let drained = self.conn.execute(
            "DELETE FROM staged_mappings
             WHERE service_id = ?1
               AND sha256 IN (SELECT sha256 FROM files WHERE sha256 IS NOT NULL)",
            params![service_id],
        )?;
        let applied = drained as u64;
        tracing::debug!(target: "db", service_id, domain, applied, elapsed_ms = started.elapsed().as_millis() as u64, "resolved staged mappings");
        Ok(applied)
    }

    /// Ranked tag completions for the current search `token`. A `namespace:subtag`
    /// token filters to that namespace; a bare token matches the subtag across all
    /// namespaces. Ranked by current-mapping count, descending, capped at `limit`.
    /// Unfiltered by trust/block/local-only — a typeahead, not a search.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn complete_tags(
        &self,
        token: &str,
        limit: usize,
        mode: CompletionMode,
    ) -> Result<Vec<TagSuggestion>> {
        // Double quotes are phrase-grouping delimiters, not literal characters
        // (mirrors `core::tokenize`). A quoted completion fragment such as
        // `"some` or `creator:"some` must match the bare tag, so strip quotes
        // before splitting/matching — otherwise typeahead for spaced tags is
        // dead on the opening quote. (#49)
        let unquoted = strip_completion_quotes(token);
        let token = unquoted.as_str();
        if token.is_empty() {
            return Ok(Vec::new());
        }
        let (ns, sub) = split_completion_token(token);
        let pat = match mode {
            CompletionMode::Prefix => format!("{}%", escape_like(&sub)),
            CompletionMode::Substring => format!("%{}%", escape_like(&sub)),
        };

        let services = self.included_services(ReadScope::Merged)?;
        let overlay = self.relation_completion(&services)?;

        // Fast path: no sibling relations → plain indexed scan, no merge overhead.
        if overlay.is_empty() {
            let scan_limit = limit as i64;
            let mut out = Vec::new();
            match ns {
                Some(ns) => {
                    let mut stmt = self.conn.prepare(
                        "SELECT t.namespace, t.subtag, c.current_count
                         FROM tags t
                         JOIN tag_completion_counts c ON c.tag_id = t.id
                         WHERE t.namespace = ?1 AND t.subtag LIKE ?2 ESCAPE '\\'
                         ORDER BY c.current_count DESC, t.namespace ASC, t.subtag ASC
                         LIMIT ?3",
                    )?;
                    let rows = stmt.query_map(params![ns, pat, scan_limit], |r| {
                        Ok(TagSuggestion {
                            namespace: r.get(0)?,
                            subtag: r.get(1)?,
                            count: r.get(2)?,
                            alias_source: None,
                        })
                    })?;
                    for row in rows {
                        out.push(row?);
                    }
                }
                None => {
                    let mut stmt = self.conn.prepare(
                        "SELECT t.namespace, t.subtag, c.current_count
                         FROM tags t
                         JOIN tag_completion_counts c ON c.tag_id = t.id
                         WHERE t.subtag LIKE ?1 ESCAPE '\\'
                         ORDER BY c.current_count DESC, t.namespace ASC, t.subtag ASC
                         LIMIT ?2",
                    )?;
                    let rows = stmt.query_map(params![pat, scan_limit], |r| {
                        Ok(TagSuggestion {
                            namespace: r.get(0)?,
                            subtag: r.get(1)?,
                            count: r.get(2)?,
                            alias_source: None,
                        })
                    })?;
                    for row in rows {
                        out.push(row?);
                    }
                }
            }
            return Ok(out);
        }

        // Merge path: sibling relations exist → widen the base scan to fill
        // `limit` after alias rows are dropped, then merge counts.
        let scan_limit = (limit.max(20).saturating_mul(3)).min(200) as i64;
        let sub_str: &str = &sub;

        // Base scan: same SQL but also selects t.id for overlay lookup.
        let mut base: Vec<(i64, TagSuggestion)> = Vec::new();
        match ns {
            Some(ns) => {
                let mut stmt = self.conn.prepare(
                    "SELECT t.id, t.namespace, t.subtag, c.current_count
                     FROM tags t
                     JOIN tag_completion_counts c ON c.tag_id = t.id
                     WHERE t.namespace = ?1 AND t.subtag LIKE ?2 ESCAPE '\\'
                     ORDER BY c.current_count DESC, t.namespace ASC, t.subtag ASC
                     LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![ns, pat, scan_limit], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        TagSuggestion {
                            namespace: r.get(1)?,
                            subtag: r.get(2)?,
                            count: r.get(3)?,
                            alias_source: None,
                        },
                    ))
                })?;
                for row in rows {
                    base.push(row?);
                }
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT t.id, t.namespace, t.subtag, c.current_count
                     FROM tags t
                     JOIN tag_completion_counts c ON c.tag_id = t.id
                     WHERE t.subtag LIKE ?1 ESCAPE '\\'
                     ORDER BY c.current_count DESC, t.namespace ASC, t.subtag ASC
                     LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![pat, scan_limit], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        TagSuggestion {
                            namespace: r.get(1)?,
                            subtag: r.get(2)?,
                            count: r.get(3)?,
                            alias_source: None,
                        },
                    ))
                })?;
                for row in rows {
                    base.push(row?);
                }
            }
        }

        // Keyed by canonical id; alias rows are suppressed, canonicals get
        // their merged count (raw(canonical) + Σ raw(aliases)).
        let mut emitted: HashMap<i64, TagSuggestion> = HashMap::new();
        // Canonical ids surfaced by alias matches — need injection if not yet emitted.
        let mut surfaced: HashSet<i64> = HashSet::new();
        // Best alias candidate seen for a surfaced canonical: (raw_count, formatted).
        // Higher raw_count wins; ties break on the formatted name ascending.
        let mut best_alias: HashMap<i64, (i64, String)> = HashMap::new();
        fn consider(best: &mut HashMap<i64, (i64, String)>, canon: i64, raw: i64, name: String) {
            let replace = match best.get(&canon) {
                None => true,
                Some((cr, cn)) => raw > *cr || (raw == *cr && name < *cn),
            };
            if replace {
                best.insert(canon, (raw, name));
            }
        }

        // Step 1: classify every base-scan row.
        for (tag_id, suggestion) in base {
            if let Some(canon) = overlay.canonical_of(tag_id) {
                // Bad alias — suppress its row, surface the canonical instead.
                let raw = suggestion.count;
                let alias_fmt = Tag {
                    namespace: suggestion.namespace,
                    subtag: suggestion.subtag,
                }
                .to_string();
                consider(&mut best_alias, canon, raw, alias_fmt);
                surfaced.insert(canon);
            } else {
                // Canonical (or unrelated tag with no alias): emit once.
                let count = overlay.merged_count(tag_id).unwrap_or(suggestion.count);
                emitted.entry(tag_id).or_insert(TagSuggestion {
                    namespace: suggestion.namespace,
                    subtag: suggestion.subtag,
                    count,
                    alias_source: None,
                });
            }
        }

        // Step 2: alias spellings — any alias whose name matches the fragment
        // surfaces its canonical, even if the alias wasn't in the base scan.
        for (canon, alias_name) in overlay.alias_names_iter() {
            if fragment_matches(alias_name, ns, sub_str, mode) {
                consider(&mut best_alias, canon, 0, alias_name.to_string());
                surfaced.insert(canon);
            }
        }

        // Step 3: ideal spellings — a canonical whose ideal name matches the
        // fragment is injected directly (covers zero-raw ideals).
        for (canon, ideal_name) in overlay.ideal_names_iter() {
            if fragment_matches(ideal_name, ns, sub_str, mode) && !emitted.contains_key(&canon) {
                if let Some(count) = overlay.merged_count(canon) {
                    emitted.insert(
                        canon,
                        TagSuggestion {
                            namespace: ideal_name.namespace.clone(),
                            subtag: ideal_name.subtag.clone(),
                            count,
                            alias_source: None,
                        },
                    );
                }
            }
        }

        // Step 4: surfaced canonicals not yet emitted — inject via ideal_name.
        for &canon in &surfaced {
            if let std::collections::hash_map::Entry::Vacant(e) = emitted.entry(canon) {
                if let (Some(name), Some(count)) =
                    (overlay.ideal_name(canon), overlay.merged_count(canon))
                {
                    e.insert(TagSuggestion {
                        namespace: name.namespace.clone(),
                        subtag: name.subtag.clone(),
                        count,
                        alias_source: best_alias.get(&canon).map(|(_, n)| n.clone()),
                    });
                }
            }
        }

        // Sort: count desc, namespace asc, subtag asc; truncate to limit.
        let mut out: Vec<TagSuggestion> = emitted.into_values().collect();
        out.sort_unstable_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.namespace.cmp(&b.namespace))
                .then_with(|| a.subtag.cmp(&b.subtag))
        });
        out.truncate(limit);
        Ok(out)
    }

    /// Namespaces whose name prefix-matches `prefix`, ranked by how many distinct
    /// **mapped** tags they hold (tags with at least one current mapping;
    /// relation-only dictionary entries are excluded), descending, capped at
    /// `limit`. Excludes the unnamespaced `''` namespace and any namespace
    /// whose tags are all relation-only (zero current mappings). An empty
    /// `prefix` matches all namespaces (unlike [`Db::complete_tags`], which
    /// returns empty for an empty token); callers gate on non-empty input.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn complete_namespaces(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<NamespaceSuggestion>> {
        // Strip quote delimiters (see `complete_tags`) so a namespaced quoted
        // fragment like `creator:"some` still resolves its namespace. (#49)
        let pat = format!("{}%", escape_like(&strip_completion_quotes(prefix)));
        // Reads the trigger-maintained `tag_namespace_counts` (one row per
        // namespace) rather than scanning the full `tags` table — the 1.07M-row
        // scan cost ~125s on a cold cache (#70).
        let mut stmt = self.conn.prepare(
            "SELECT namespace, tag_count
             FROM tag_namespace_counts
             WHERE namespace LIKE ?1 ESCAPE '\\'
             ORDER BY tag_count DESC, namespace ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![pat, limit as i64], |r| {
            Ok(NamespaceSuggestion {
                namespace: r.get(0)?,
                tag_count: r.get(1)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Stream current local-service mappings of active files, calling `f` once
    /// per (blake3_hex, tag_string). Read-only; constant memory.
    ///
    /// Only rows where `mappings.status = 'current'`, `files.state = 'active'`,
    /// and `services.scope = 'local'` are emitted. The tag string is built via
    /// [`naiad_core::Tag`]`::to_string` (not SQL concat) so canonical form
    /// handles unnamespaced and leading-colon edge cases correctly.
    ///
    /// # Errors
    /// Returns an error if the query fails or if `f` returns an error.
    pub fn for_each_active_local_mapping(
        &self,
        mut f: impl FnMut(&str, &str) -> Result<()>,
    ) -> Result<()> {
        let mut stmt = self.conn.prepare(
            "SELECT f.blake3, t.namespace, t.subtag
             FROM mappings m
             JOIN files f ON f.id = m.file_id
             JOIN tags t ON t.id = m.tag_id
             JOIN services s ON s.id = m.service_id
             WHERE m.status = 'current' AND f.state = 'active' AND s.scope = 'local'
             ORDER BY f.blake3, t.namespace, t.subtag",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let blake3: String = row.get(0)?;
            let namespace: String = row.get(1)?;
            let subtag: String = row.get(2)?;
            let tag_str = Tag { namespace, subtag }.to_string();
            f(&blake3, &tag_str)?;
        }
        Ok(())
    }

    /// Assert that `path` refers to the client library database, not a repo
    /// database. Call this after [`Db::open_readonly`] as a preflight guard.
    ///
    /// A naiad repo database has a `repo_mappings` table but no `files` table.
    /// If such a file is detected, a self-explanatory error is returned before
    /// any further work is done — matching the style of the server's guard in
    /// `crates/server/src/store.rs`.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] if the database is identified as a repo store,
    /// or a [`Error::Sqlite`] if a schema query fails.
    pub fn assert_client_library(&self, path: &Path) -> Result<()> {
        let table_exists = |name: &str| -> rusqlite::Result<bool> {
            self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [name],
                |r| r.get(0),
            )
        };
        let has_repo_mappings = table_exists("repo_mappings")?;
        let has_files = table_exists("files")?;
        if has_repo_mappings && !has_files {
            return Err(Error::Invalid(format!(
                "{} is a naiad repo database, not a client library; \
                 point --db at the client's naiad.db",
                path.display()
            )));
        }
        Ok(())
    }

    // ── plugin_settings (M4) ─────────────────────────────────────────────────

    /// Retrieve one non-secret plugin setting value.
    ///
    /// Returns `Ok(None)` when the key has no configured value (caller should
    /// fall back to the manifest default).
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn get_plugin_setting(&self, plugin_id: &str, key: &str) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT value FROM plugin_settings WHERE plugin_id = ?1 AND key = ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![plugin_id, key])?;
        match rows.next()? {
            Some(row) => Ok(Some(row.get(0)?)),
            None => Ok(None),
        }
    }

    /// Store or update one non-secret plugin setting value.
    ///
    /// This is a raw upsert: type/range/enum validation against the manifest
    /// schema is the caller's responsibility (the daemon runs `validate_value`
    /// before calling this).
    ///
    /// # Errors
    /// Returns an error if the insert fails.
    pub fn set_plugin_setting(&self, plugin_id: &str, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO plugin_settings (plugin_id, key, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(plugin_id, key) DO UPDATE SET value = excluded.value",
            rusqlite::params![plugin_id, key, value],
        )?;
        Ok(())
    }

    /// Delete a stored plugin setting value, reverting the key to its manifest
    /// default. A no-op if the key was not set.
    ///
    /// # Errors
    /// Returns an error if the delete fails.
    pub fn delete_plugin_setting(&self, plugin_id: &str, key: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM plugin_settings WHERE plugin_id = ?1 AND key = ?2",
            rusqlite::params![plugin_id, key],
        )?;
        Ok(())
    }

    /// List all stored non-secret settings for a plugin as `(key, value)` pairs.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_plugin_settings(&self, plugin_id: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT key, value FROM plugin_settings WHERE plugin_id = ?1 ORDER BY key",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![plugin_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Delete ALL stored settings for a plugin (e.g. on manifest reload).
    ///
    /// # Errors
    /// Returns an error if the delete fails.
    pub fn delete_all_plugin_settings(&self, plugin_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM plugin_settings WHERE plugin_id = ?1",
            rusqlite::params![plugin_id],
        )?;
        Ok(())
    }

    // ── tag_sessions (spec 2026-08-25-tag-session-resilience, M1) ────────────

    /// Insert a new durable tag-curation session.
    ///
    /// `file_hashes` and `plugin_ids` are stored as JSON arrays. `label`
    /// defaults to `"tag: N files"` when `None`. Returns the new session id.
    ///
    /// # Errors
    /// Returns an error if the insert fails.
    pub fn create_session(
        &self,
        file_hashes: &[String],
        plugin_ids: &[String],
        label: Option<&str>,
    ) -> Result<i64> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let hashes_json =
            serde_json::to_string(file_hashes).map_err(|e| Error::Invalid(e.to_string()))?;
        let plugins_json =
            serde_json::to_string(plugin_ids).map_err(|e| Error::Invalid(e.to_string()))?;
        let default_label;
        let label = match label {
            Some(l) => l,
            None => {
                default_label = format!("tag: {} files", file_hashes.len());
                &default_label
            }
        };
        self.conn.execute(
            "INSERT INTO tag_sessions (file_hashes, plugin_ids, status, label, created_at, updated_at)
             VALUES (?1, ?2, 'active', ?3, ?4, ?4)",
            rusqlite::params![hashes_json, plugins_json, label, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// List unfinished sessions (`status IN ('active','stalled')`), newest first.
    ///
    /// Returns lightweight summary rows; proposals are not loaded.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn list_unfinished_sessions(&self) -> Result<Vec<TagSessionRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, file_hashes, plugin_ids, status, label, created_at, updated_at, held_by
             FROM tag_sessions
             WHERE status IN ('active', 'stalled')
             ORDER BY updated_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(TagSessionRow {
                    id: r.get(0)?,
                    file_hashes_json: r.get(1)?,
                    plugin_ids_json: r.get(2)?,
                    status: r.get(3)?,
                    label: r.get(4)?,
                    created_at: r.get(5)?,
                    updated_at: r.get(6)?,
                    held_by: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Load a single session row by id.
    ///
    /// Returns `Ok(None)` when not found.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn get_session(&self, session_id: i64) -> Result<Option<TagSessionRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, file_hashes, plugin_ids, status, label, created_at, updated_at, held_by
             FROM tag_sessions WHERE id = ?1",
        )?;
        let mut rows = stmt.query(rusqlite::params![session_id])?;
        match rows.next()? {
            Some(r) => Ok(Some(TagSessionRow {
                id: r.get(0)?,
                file_hashes_json: r.get(1)?,
                plugin_ids_json: r.get(2)?,
                status: r.get(3)?,
                label: r.get(4)?,
                created_at: r.get(5)?,
                updated_at: r.get(6)?,
                held_by: r.get(7)?,
            })),
            None => Ok(None),
        }
    }

    /// Load just the persisted file-hash list for a session, parsed from the
    /// stored JSON. Returns `Ok(None)` when the session does not exist.
    ///
    /// Durable sessions persist their full file list at create time, so the
    /// stream/reconnect request can omit the (up to ~6MB at 90k files) hash
    /// array and have the daemon load it here instead of re-uploading it on
    /// every run start and backoff reconnect (spec §9.8).
    ///
    /// # Errors
    /// Returns an error if the query fails or the stored JSON is malformed.
    pub fn session_file_hashes(&self, session_id: i64) -> Result<Option<Vec<String>>> {
        match self.get_session(session_id)? {
            Some(row) => {
                let hashes: Vec<String> = serde_json::from_str(&row.file_hashes_json)
                    .map_err(|e| Error::Invalid(e.to_string()))?;
                Ok(Some(hashes))
            }
            None => Ok(None),
        }
    }

    /// Delete a session and its proposals + cursor (ON DELETE CASCADE handles
    /// child rows). Applied mappings are **not** removed.
    ///
    /// # Errors
    /// Returns an error if the delete fails.
    pub fn delete_session(&self, session_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM tag_sessions WHERE id = ?1",
            rusqlite::params![session_id],
        )?;
        Ok(())
    }

    /// Set the `status` column of a session and bump `updated_at`.
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn set_session_status(&self, session_id: i64, status: &str) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        self.conn.execute(
            "UPDATE tag_sessions SET status = ?1, updated_at = ?2 WHERE id = ?3",
            rusqlite::params![status, now, session_id],
        )?;
        Ok(())
    }

    /// Add `plugin_id` to the session's `plugin_ids` JSON array, deduplicating.
    /// If the plugin is already present this is a no-op. Bumps `updated_at`.
    ///
    /// Used by the stream handler's durable-setup block so that a session
    /// created with `plugin_ids=[]` (UI creates before the plugin is known)
    /// is updated when the first stream request arrives.
    ///
    /// # Errors
    /// Returns an error if the read or update fails.
    pub fn add_session_plugin(&self, session_id: i64, plugin_id: &str) -> Result<()> {
        let row = self.get_session(session_id)?;
        let Some(sess) = row else { return Ok(()) };
        let mut ids: Vec<String> = serde_json::from_str(&sess.plugin_ids_json).unwrap_or_default();
        if !ids.iter().any(|p| p == plugin_id) {
            ids.push(plugin_id.to_string());
            let new_json =
                serde_json::to_string(&ids).map_err(|e| Error::Invalid(e.to_string()))?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            self.conn.execute(
                "UPDATE tag_sessions SET plugin_ids = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![new_json, now, session_id],
            )?;
        }
        Ok(())
    }

    /// Bump `updated_at` on a session without changing its status. Used by the
    /// curation sync handler to keep the resume-list timestamp fresh.
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn touch_session(&self, session_id: i64) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        self.conn.execute(
            "UPDATE tag_sessions SET updated_at = ?1 WHERE id = ?2",
            rusqlite::params![now, session_id],
        )?;
        Ok(())
    }

    /// Insert a proposal row, or do nothing on conflict (preserves existing
    /// `vetoed`/`applied` on re-stream — spec §6.2 pitfall).
    ///
    /// # Errors
    /// Returns an error if the insert fails.
    pub fn upsert_proposal(
        &self,
        session_id: i64,
        file_hash: &str,
        plugin_id: &str,
        tag: &str,
    ) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        self.conn.execute(
            "INSERT INTO tag_session_proposals
                 (session_id, file_hash, plugin_id, tag, vetoed, applied, created_at)
             VALUES (?1, ?2, ?3, ?4, 0, 0, ?5)
             ON CONFLICT(session_id, file_hash, plugin_id, tag) DO NOTHING",
            rusqlite::params![session_id, file_hash, plugin_id, tag, now],
        )?;
        Ok(())
    }

    /// Write or update the terminal outcome for a `(file, plugin)` pair (the
    /// stream cursor). Overwrites any prior outcome for the same triple.
    ///
    /// # Errors
    /// Returns an error if the upsert fails.
    pub fn mark_stream_pair(
        &self,
        session_id: i64,
        file_hash: &str,
        plugin_id: &str,
        outcome: &str,
        error_msg: Option<&str>,
    ) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        self.conn.execute(
            "INSERT INTO tag_session_stream_state
                 (session_id, file_hash, plugin_id, outcome, error_msg, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(session_id, file_hash, plugin_id)
             DO UPDATE SET outcome = excluded.outcome,
                           error_msg = excluded.error_msg,
                           updated_at = excluded.updated_at",
            rusqlite::params![session_id, file_hash, plugin_id, outcome, error_msg, now],
        )?;
        Ok(())
    }

    /// Return all `(file_hash, plugin_id, outcome, error_msg)` cursor rows for a
    /// session and plugin — the "done pairs" the resume-skip logic reads.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn stream_pairs_done(
        &self,
        session_id: i64,
        plugin_id: &str,
    ) -> Result<Vec<SessionCursorRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT file_hash, plugin_id, outcome, error_msg
             FROM tag_session_stream_state
             WHERE session_id = ?1 AND plugin_id = ?2",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![session_id, plugin_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Load the resume-skip map for `(session, plugin)`: `file_hash → tags` for
    /// every cursor pair whose outcome is `'done'` (a no-result 'done' pair maps
    /// to an empty vec, so it is still skipped on resume). 'error' pairs are
    /// intentionally excluded — they are re-streamed live.
    ///
    /// Runs exactly two set-based queries regardless of session size, replacing
    /// the resume path's former N+1 loop (`stream_pairs_done` then one
    /// `file_proposals` per done file — up to ~90k round-trips under a single
    /// DB-lock hold on a large-session reconnect, which froze unrelated UI
    /// queries every time the stream reconnected).
    ///
    /// # Errors
    /// Returns an error if the queries fail.
    pub fn stream_done_proposals(
        &self,
        session_id: i64,
        plugin_id: &str,
    ) -> Result<std::collections::HashMap<String, Vec<String>>> {
        // 1) Seed the map with every 'done' file_hash (incl. no-result pairs
        //    that have no proposal rows) so those are skipped on resume too.
        let mut done_stmt = self.conn.prepare_cached(
            "SELECT file_hash FROM tag_session_stream_state
             WHERE session_id = ?1 AND plugin_id = ?2 AND outcome = 'done'",
        )?;
        let mut map: std::collections::HashMap<String, Vec<String>> = done_stmt
            .query_map(rusqlite::params![session_id, plugin_id], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|h| (h, Vec::new()))
            .collect();

        // 2) Append tags for those files in ONE set-based query, grouped in
        //    memory. ORDER BY tag matches `file_proposals`' lexicographic order.
        //    Proposals whose file_hash is not a 'done' pair (e.g. an 'error'
        //    pair) are ignored — the map already omits their key.
        let mut prop_stmt = self.conn.prepare_cached(
            "SELECT file_hash, tag FROM tag_session_proposals
             WHERE session_id = ?1 AND plugin_id = ?2
             ORDER BY tag",
        )?;
        let prop_rows = prop_stmt.query_map(rusqlite::params![session_id, plugin_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in prop_rows {
            let (file_hash, tag) = row?;
            if let Some(tags) = map.get_mut(&file_hash) {
                tags.push(tag);
            }
        }
        Ok(map)
    }

    /// Update the `vetoed` flag on **all** proposal rows matching
    /// `(session_id, file_hash, tag)`, regardless of which plugin proposed the
    /// tag. This is intentional: the UI deduplicates tags to one chip per
    /// (file, tag), so a veto or un-veto must propagate to every plugin that
    /// also proposed the same tag — otherwise a vetoed tag can still apply
    /// through a second plugin's accepted row (spec §7.3).
    ///
    /// Returns `Ok(())` even if no rows match (idempotent).
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn set_veto(
        &self,
        session_id: i64,
        file_hash: &str,
        _plugin_id: &str,
        tag: &str,
        vetoed: bool,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE tag_session_proposals SET vetoed = ?1
             WHERE session_id = ?2 AND file_hash = ?3 AND tag = ?4",
            rusqlite::params![vetoed as i64, session_id, file_hash, tag],
        )?;
        Ok(())
    }

    /// Flip `applied = 1` on a proposal row (called after a successful apply).
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn mark_applied(
        &self,
        session_id: i64,
        file_hash: &str,
        plugin_id: &str,
        tag: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE tag_session_proposals SET applied = 1
             WHERE session_id = ?1 AND file_hash = ?2 AND plugin_id = ?3 AND tag = ?4",
            rusqlite::params![session_id, file_hash, plugin_id, tag],
        )?;
        Ok(())
    }

    /// Clear `applied = 0` on a proposal row (called after unapply).
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn clear_applied(
        &self,
        session_id: i64,
        file_hash: &str,
        plugin_id: &str,
        tag: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE tag_session_proposals SET applied = 0
             WHERE session_id = ?1 AND file_hash = ?2 AND plugin_id = ?3 AND tag = ?4",
            rusqlite::params![session_id, file_hash, plugin_id, tag],
        )?;
        Ok(())
    }

    /// Load all stream-state cursor rows plus their proposals for a session,
    /// for the GET /api/tagger/session/{id} rehydrate response.
    ///
    /// Returns `(file_hash, plugin_id, outcome, error_msg, proposals)` where
    /// proposals is `(tag, vetoed, applied)`.
    ///
    /// Runs exactly two queries regardless of session size (cursor rows, then
    /// all proposals grouped in memory) — never one query per pair.
    ///
    /// # Errors
    /// Returns an error if the queries fail.
    pub fn get_session_pairs(&self, session_id: i64) -> Result<Vec<SessionPairRow>> {
        // Load cursor rows.
        let mut state_stmt = self.conn.prepare_cached(
            "SELECT file_hash, plugin_id, outcome, error_msg
             FROM tag_session_stream_state
             WHERE session_id = ?1
             ORDER BY plugin_id, file_hash",
        )?;
        let pairs: Vec<(String, String, String, Option<String>)> = state_stmt
            .query_map(rusqlite::params![session_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        // All proposals for the session in ONE set-based query, grouped in
        // memory. A per-pair query loop here would issue one round-trip per
        // cursor row (90k+ for a large session) inside a single DB-lock hold.
        // The ORDER BY keeps each pair's tags lexicographic in scan order.
        let mut prop_stmt = self.conn.prepare_cached(
            "SELECT file_hash, plugin_id, tag, vetoed, applied
             FROM tag_session_proposals
             WHERE session_id = ?1
             ORDER BY plugin_id, file_hash, tag",
        )?;
        let mut by_pair: std::collections::HashMap<(String, String), Vec<SessionProposal>> =
            std::collections::HashMap::new();
        let prop_rows = prop_stmt.query_map(rusqlite::params![session_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? != 0,
                r.get::<_, i64>(4)? != 0,
            ))
        })?;
        for row in prop_rows {
            let (file_hash, plugin_id, tag, vetoed, applied) = row?;
            by_pair
                .entry((file_hash, plugin_id))
                .or_default()
                .push((tag, vetoed, applied));
        }

        // Proposals without a matching cursor row are dropped, same as the
        // previous per-pair loop (which only queried cursor pairs).
        let mut result = Vec::with_capacity(pairs.len());
        for (file_hash, plugin_id, outcome, error_msg) in pairs {
            let proposals = by_pair
                .remove(&(file_hash.clone(), plugin_id.clone()))
                .unwrap_or_default();
            result.push((file_hash, plugin_id, outcome, error_msg, proposals));
        }
        Ok(result)
    }

    /// Count streamed pairs and total pairs for the list summary.
    ///
    /// Returns `(streamed_pairs, proposals_total)`.
    ///
    /// # Errors
    /// Returns an error if the queries fail.
    pub fn session_counts(&self, session_id: i64) -> Result<(i64, i64)> {
        let streamed: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM tag_session_stream_state WHERE session_id = ?1",
            rusqlite::params![session_id],
            |r| r.get(0),
        )?;
        let proposals: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM tag_session_proposals WHERE session_id = ?1",
            rusqlite::params![session_id],
            |r| r.get(0),
        )?;
        Ok((streamed, proposals))
    }

    /// Delete stale `active`/`stalled` sessions older than `older_than_secs`
    /// unix-seconds. Returns the number of sessions reaped.
    ///
    /// Applied sessions are never reaped by this method.
    ///
    /// # Errors
    /// Returns an error if the delete fails.
    pub fn gc_stale_sessions(&self, older_than_secs: i64) -> Result<u64> {
        let started = Instant::now();
        tracing::debug!(target: "db", older_than_secs, "gc stale sessions started");
        let n = self.conn.execute(
            "DELETE FROM tag_sessions
             WHERE status IN ('active', 'stalled') AND updated_at < ?1",
            rusqlite::params![older_than_secs],
        )?;
        tracing::debug!(
            target: "db",
            reaped = n,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "gc stale sessions finished"
        );
        Ok(n as u64)
    }

    // ── tag_session M3/M4 helpers ─────────────────────────────────────────────

    /// Return all tags proposed for a `(session, plugin, file)` triple, in
    /// lexicographic order. Used by the stream handler to build replay events.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn file_proposals(
        &self,
        session_id: i64,
        plugin_id: &str,
        file_hash: &str,
    ) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT tag FROM tag_session_proposals
             WHERE session_id = ?1 AND plugin_id = ?2 AND file_hash = ?3
             ORDER BY tag",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![session_id, plugin_id, file_hash], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Return accepted (vetoed=0) proposals for `(session, plugin_id)`, grouped
    /// by file. Used by the durable apply path to load what the user kept.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn accepted_proposals_for_plugin(
        &self,
        session_id: i64,
        plugin_id: &str,
    ) -> Result<Vec<(String, Vec<String>)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT file_hash, tag FROM tag_session_proposals
             WHERE session_id = ?1 AND plugin_id = ?2 AND vetoed = 0
             ORDER BY file_hash, tag",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![session_id, plugin_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // Group by file_hash.
        let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
        for (file_hash, tag) in rows {
            match grouped.last_mut() {
                Some((h, tags)) if *h == file_hash => tags.push(tag),
                _ => grouped.push((file_hash, vec![tag])),
            }
        }
        Ok(grouped)
    }

    /// Return applied (applied=1) proposals for `(session, plugin_id)`, grouped
    /// by file. Used by the durable unapply path to read what was written.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn applied_proposals_for_plugin(
        &self,
        session_id: i64,
        plugin_id: &str,
    ) -> Result<Vec<(String, Vec<String>)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT file_hash, tag FROM tag_session_proposals
             WHERE session_id = ?1 AND plugin_id = ?2 AND applied = 1
             ORDER BY file_hash, tag",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![session_id, plugin_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // Group by file_hash.
        let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
        for (file_hash, tag) in rows {
            match grouped.last_mut() {
                Some((h, tags)) if *h == file_hash => tags.push(tag),
                _ => grouped.push((file_hash, vec![tag])),
            }
        }
        Ok(grouped)
    }

    /// Clear `applied = 0` on ALL `applied=1` rows for `(session, plugin_id)`.
    /// Called after a successful durable unapply to reset the per-row undo state.
    /// Returns the number of rows cleared.
    ///
    /// # Errors
    /// Returns an error if the update fails.
    pub fn clear_applied_for_plugin(&self, session_id: i64, plugin_id: &str) -> Result<u64> {
        let n = self.conn.execute(
            "UPDATE tag_session_proposals SET applied = 0
             WHERE session_id = ?1 AND plugin_id = ?2 AND applied = 1",
            rusqlite::params![session_id, plugin_id],
        )?;
        Ok(n as u64)
    }

    /// Returns `true` when the session has at least one accepted (`vetoed=0`,
    /// `applied=0`) proposal row — i.e. some proposals still need to be applied.
    /// Used after a durable apply to decide whether to set `status='applied'`.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub fn has_pending_proposals(&self, session_id: i64) -> Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM tag_session_proposals
             WHERE session_id = ?1 AND vetoed = 0 AND applied = 0",
            rusqlite::params![session_id],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    /// Returns `true` when every `(file, plugin)` pair in the session has a
    /// `'done'` stream-state row — i.e. the full `file × plugin` matrix has
    /// been streamed to completion. Used by `apply_session` to gate the
    /// `status='applied'` promotion: a partial stream must not be treated as
    /// complete even if no accepted proposals remain (spec §6.4, finding 1).
    ///
    /// Returns `false` when the session row does not exist or the JSON arrays
    /// are malformed.
    ///
    /// # Errors
    /// Returns an error if any query fails.
    pub fn session_is_fully_streamed(&self, session_id: i64) -> Result<bool> {
        let row = self.get_session(session_id)?;
        let Some(sess) = row else { return Ok(false) };
        let file_hashes: Vec<String> =
            serde_json::from_str(&sess.file_hashes_json).unwrap_or_default();
        let plugin_ids: Vec<String> =
            serde_json::from_str(&sess.plugin_ids_json).unwrap_or_default();
        let expected = (file_hashes.len() * plugin_ids.len()) as i64;
        if expected == 0 {
            // A session whose plugin_ids list is empty was created before any
            // plugin ran (UI sends [] on create; the stream handler back-fills
            // via add_session_plugin). Treating this as trivially complete
            // caused premature status='applied' promotion — always incomplete.
            return Ok(false);
        }
        let done: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM tag_session_stream_state
             WHERE session_id = ?1 AND outcome = 'done'",
            rusqlite::params![session_id],
            |r| r.get(0),
        )?;
        Ok(done >= expected)
    }

    /// Delete stale `applied` sessions older than `older_than_secs` unix-seconds.
    /// Called at daemon startup (spec §8, default 30-day horizon).
    /// Returns the number of sessions reaped.
    ///
    /// Unlike [`gc_stale_sessions`][Self::gc_stale_sessions], this targets only
    /// `status='applied'` rows — the durable undo history that outlives the
    /// active-session window.
    ///
    /// # Errors
    /// Returns an error if the delete fails.
    pub fn gc_applied_sessions(&self, older_than_secs: i64) -> Result<u64> {
        let n = self.conn.execute(
            "DELETE FROM tag_sessions WHERE status = 'applied' AND updated_at < ?1",
            rusqlite::params![older_than_secs],
        )?;
        Ok(n as u64)
    }
}

/// One row from `tag_sessions`, as returned by [`Db::get_session`] and
/// [`Db::list_unfinished_sessions`]. JSON-encoded arrays are kept as raw
/// strings so the daemon can forward them into wire DTOs without re-parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagSessionRow {
    pub id: i64,
    /// Raw JSON array of BLAKE3-hex strings.
    pub file_hashes_json: String,
    /// Raw JSON array of plugin id strings.
    pub plugin_ids_json: String,
    pub status: String,
    pub label: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub held_by: Option<String>,
}

/// A listing row for the CLI `List` command: content identity plus one of its
/// on-disk paths. (Distinct from [`naiad_core::FileContent`], which omits the
/// path, and from [`naiad_core::Location`], which omits the hash.)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileListing {
    /// Content hash.
    pub hash: Hash,
    /// Size in bytes.
    pub size: u64,
    /// A representative on-disk path for this content.
    pub path: std::path::PathBuf,
    /// Unix-seconds when this content was first imported.
    pub imported_at: i64,
    /// Best-effort filesystem creation time for the representative location.
    pub created_at: Option<i64>,
    /// Filesystem modification time for the representative location.
    pub modified_at: Option<i64>,
    /// Extracted MIME type, if metadata has been populated.
    pub mime: Option<String>,
}

/// Map a listing row to a [`FileListing`].
fn row_to_listing(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileListing> {
    let hex: String = row.get(0)?;
    let hash = hex.parse::<Hash>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let size: i64 = row.get(1)?;
    let path_bytes: Vec<u8> = row.get(2)?;
    let imported_at: i64 = row.get(3)?;
    let created_at: Option<i64> = row.get(4)?;
    let modified_at: Option<i64> = row.get(5)?;
    let mime: Option<String> = row.get(6)?;
    Ok(FileListing {
        hash,
        size: size as u64,
        path: path_from_bytes(&path_bytes),
        imported_at,
        created_at,
        modified_at,
        mime,
    })
}

/// Map a full `files` row to a [`FileContent`].
fn row_to_content(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileContent> {
    let id: i64 = row.get(0)?;
    let hex: String = row.get(1)?;
    let hash = hex.parse::<Hash>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let size: i64 = row.get(2)?;
    let mime: Option<String> = row.get(3)?;
    let width: Option<i64> = row.get(4)?;
    let height: Option<i64> = row.get(5)?;
    let duration_ms: Option<i64> = row.get(6)?;
    let state_str: String = row.get(7)?;
    let state = state_str.parse::<FileState>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let imported_at: i64 = row.get(8)?;
    Ok(FileContent {
        id,
        hash,
        size: size as u64,
        mime,
        width: width.map(|w| w as u32),
        height: height.map(|h| h as u32),
        duration_ms,
        state,
        imported_at,
    })
}

/// Map a `(path-blob, mtime, created_at, present, last_seen)` row to a [`Location`].
fn row_to_location(row: &rusqlite::Row<'_>) -> rusqlite::Result<Location> {
    let path_bytes: Vec<u8> = row.get(0)?;
    let mtime: Option<i64> = row.get(1)?;
    let created_at: Option<i64> = row.get(2)?;
    let present: i64 = row.get(3)?;
    let last_seen: i64 = row.get(4)?;
    Ok(Location {
        path: path_from_bytes(&path_bytes),
        mtime,
        created_at,
        present: present != 0,
        last_seen,
    })
}

/// Map a `(namespace, subtag)` row to a [`Tag`]. The stored values are already
/// normalized (interned via `Tag::parse`), so this constructs directly.
fn row_to_tag(row: &rusqlite::Row<'_>) -> rusqlite::Result<Tag> {
    Ok(Tag {
        namespace: row.get(0)?,
        subtag: row.get(1)?,
    })
}

/// Format an iterator of ids as a comma-separated SQL integer list, e.g. `1,2,3`.
/// Safe to interpolate: the values are `i64` from our own database, not user text,
/// so this sidesteps SQLite's bound-variable limit without an injection risk.
fn int_list(ids: impl Iterator<Item = i64>) -> String {
    ids.map(|id| id.to_string()).collect::<Vec<_>>().join(",")
}

/// Build a `WHERE` predicate matching a `path` column against `root` and every
/// location beneath it, plus the matching parameter blobs. Bind placeholders
/// start at `start_idx` (so callers can reserve lower indices for other params).
///
/// A descendant is any path beginning with `root + separator`. Both platform
/// separators are matched: on Windows `\` and `/` both divide components, on
/// Unix only `/`. Separators are encoded the same way paths are (UTF-16LE on
/// Windows, raw bytes on Unix), so the comparison is on the stored blob bytes.
fn subtree_predicate(root: &Path, start_idx: usize) -> (String, Vec<Vec<u8>>) {
    let exact = path_to_bytes(root);

    #[cfg(windows)]
    let seps: &[&str] = &["\\", "/"];
    #[cfg(not(windows))]
    let seps: &[&str] = &["/"];

    let mut sql = format!("path = ?{start_idx}");
    let mut blobs: Vec<Vec<u8>> = vec![exact.clone()];
    for sep in seps {
        let mut prefix = exact.clone();
        prefix.extend_from_slice(&path_to_bytes(Path::new(sep)));
        // `prefix.len()` is computed here, never user input — safe to inline.
        let len = prefix.len();
        let idx = start_idx + blobs.len();
        blobs.push(prefix);
        sql.push_str(&format!(" OR substr(path, 1, {len}) = ?{idx}"));
    }
    (sql, blobs)
}

/// Translate a tag glob (where `*` is the wildcard, anywhere in the string) into a
/// SQLite `LIKE` pattern: each `*` becomes `%`, and the literal `LIKE`
/// metacharacters `\`, `%`, and `_` (underscores are common in tags) are escaped,
/// for use with `... LIKE ?x ESCAPE '\'`.
fn like_glob(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len() + 1);
    for ch in glob.chars() {
        match ch {
            '*' => out.push('%'),
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Escape the `LIKE` metacharacters `\`, `%`, `_` so user text is matched
/// literally (for use with `... LIKE ?x ESCAPE '\'`). Unlike `like_glob`, `*` is
/// left literal — completion is a prefix/substring match, not a glob.
fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 1);
    for ch in s.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Strip double-quote phrase delimiters from a completion fragment and trim,
/// mirroring `core::tokenize` which treats `"` as grouping-only rather than a
/// literal character. So `"some` and `creator:"some` become `some` and
/// `creator:some`, making quoted multi-word tags discoverable via typeahead. A
/// bare or unterminated quote collapses to its inner text. (#49)
fn strip_completion_quotes(s: &str) -> String {
    s.replace('"', "").trim().to_string()
}

/// Split a (possibly partial) completion token the same way [`Tag::parse`]
/// decides namespace vs subtag, without failing on empties.
///
/// `None` namespace means "match the subtag across all namespaces". This
/// mirrors [`Tag::parse`]'s leading-colon rule (#77): a token that starts
/// with `:` is always unnamespaced, regardless of further colons. The
/// returned subtag is normalized (whitespace collapsed, lowercased) so the
/// LIKE pattern is consistent with what Tag::parse would produce.
fn split_completion_token(token: &str) -> (Option<&str>, std::borrow::Cow<'_, str>) {
    if let Some(rest) = token.strip_prefix(':') {
        if rest.contains(':') {
            // e.g. "::)" typed → match subtag ":)" (the double-colon form)
            (None, tag_normalize(rest).into())
        } else {
            // e.g. ":)" typed → match subtag ":)"
            (None, tag_normalize(token).into())
        }
    } else {
        match token.split_once(':') {
            Some((n, s)) => (Some(n), tag_normalize(s).into()),
            None => (None, tag_normalize(token).into()),
        }
    }
}

/// In-memory equivalent of the completion `LIKE` scan for a single tag name:
/// namespace-exact when the fragment is namespaced, subtag prefix/substring per
/// `mode`. `sub` is already normalized and stored subtags are normalized, so a
/// byte-level `starts_with`/`contains` matches the SQL semantics.
fn fragment_matches(name: &Tag, ns: Option<&str>, sub: &str, mode: CompletionMode) -> bool {
    if let Some(ns) = ns {
        if name.namespace != ns {
            return false;
        }
    }
    match mode {
        CompletionMode::Prefix => name.subtag.starts_with(sub),
        CompletionMode::Substring => name.subtag.contains(sub),
    }
}

/// Sanitize user-supplied text into a safe FTS5 MATCH query string.
///
/// Each whitespace-separated token is wrapped in double-quotes so that FTS5
/// operators (`AND`, `OR`, `NEAR`, `*`, `"`) and unbalanced parentheses cannot
/// inject syntax or cause a parse error.  A trailing `*` on the raw token is
/// honored as a prefix query (placed *outside* the quotes per FTS5 syntax);
/// everything else is treated literally inside the quoted form.
///
/// An empty or all-whitespace input returns an empty string; callers must skip
/// a query if the result is empty.
fn sanitize_fts_query(user_query: &str) -> String {
    let tokens: Vec<&str> = user_query.split_whitespace().collect();
    if tokens.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = tokens
        .into_iter()
        .map(|tok| {
            let (prefix_query, literal) = if let Some(stripped) = tok.strip_suffix('*') {
                (true, stripped)
            } else {
                (false, tok)
            };
            // Escape any double-quotes inside the literal by doubling them
            // (FTS5 quoted-string rule).
            let escaped = literal.replace('"', "\"\"");
            if prefix_query {
                format!("\"{}\"*", escaped)
            } else {
                format!("\"{}\"", escaped)
            }
        })
        .collect();
    parts.join(" ")
}

/// Convert a date comparison into a half-open `[lo, hi)` window of Unix
/// seconds, per #283 plan decision 5 (absolute, day granularity) and
/// decision 6 (relative, age-based, `now`-relative). `i64::MIN`/`i64::MAX`
/// stand in for an open end.
fn date_window(op: CmpOp, value: DateValue, now: i64) -> (i64, i64) {
    match value {
        DateValue::Absolute(s) => {
            let e = s + 86_400;
            match op {
                CmpOp::Ge => (s, i64::MAX),
                CmpOp::Lt => (i64::MIN, s),
                CmpOp::Gt => (e, i64::MAX),
                CmpOp::Le => (i64::MIN, e),
                CmpOp::Eq => (s, e),
            }
        }
        DateValue::Relative(delta) => match op {
            CmpOp::Lt => (now - delta + 1, i64::MAX),
            CmpOp::Le => (now - delta, i64::MAX),
            CmpOp::Gt => (i64::MIN, now - delta),
            CmpOp::Ge => (i64::MIN, now - delta + 1),
            // `=Δ` is rejected at parse time (decision 6), so this arm is
            // unreachable through `SystemPredicate::parse`. A direct
            // constructor (e.g. a future non-parser caller) still needs a
            // well-defined answer; an empty window is the harmless fallback.
            CmpOp::Eq => (0, 0),
        },
    }
}

/// Current time as Unix seconds.
fn unix_now() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use naiad_core::{bucket_upper, hash_bytes};
    use std::path::PathBuf;

    // ── recanonicalize_tags progress-tick cadence ──────────────────────────

    #[test]
    fn recanonicalize_progress_tick_fires_on_every_batch_boundary() {
        assert!(is_migration_progress_tick(50_000, 50_000));
        assert!(is_migration_progress_tick(100_000, 50_000));
        assert!(is_migration_progress_tick(
            RECANONICALIZE_PROGRESS_EVERY,
            RECANONICALIZE_PROGRESS_EVERY
        ));
    }

    #[test]
    fn recanonicalize_progress_tick_silent_between_boundaries() {
        for done in [1, 2, 100, 49_999, 50_001, 99_999] {
            assert!(
                !is_migration_progress_tick(done, 50_000),
                "done={done} should not tick"
            );
        }
    }

    #[test]
    fn recanonicalize_progress_tick_silent_at_zero_done() {
        assert!(!is_migration_progress_tick(0, 50_000));
    }

    #[test]
    fn recanonicalize_progress_tick_disabled_when_batch_is_zero() {
        assert!(!is_migration_progress_tick(50_000, 0));
        assert!(!is_migration_progress_tick(0, 0));
    }

    fn rec(content: &[u8], path: &str) -> FileRecord {
        FileRecord::new(
            hash_bytes(content),
            PathBuf::from(path),
            content.len() as u64,
            Some(42),
        )
        .with_created_at(Some(41))
    }

    fn rec_with_hash(hash: Hash, name: &str) -> FileRecord {
        FileRecord::new(hash, PathBuf::from(format!("/lib/{name}.jpg")), 1, Some(1))
    }

    /// Produce a distinct [`Hash`] for each small integer, useful for seeding
    /// test files without constructing real content.
    fn h(n: u8) -> Hash {
        let mut bytes = [0u8; 32];
        bytes[0] = n;
        Hash::from_bytes(bytes)
    }

    // ── sha256_seq test constants ─────────────────────────────────────────────
    const SHA_A: &str = "aa00000000000000000000000000000000000000000000000000000000000000";
    const SHA_B: &str = "bb00000000000000000000000000000000000000000000000000000000000000";
    const SHA_C: &str = "cc00000000000000000000000000000000000000000000000000000000000000";

    /// Convenience helper: add a shared service and return its id. Mirrors the
    /// setup used in sibling delta-merge tests.
    fn make_service(db: &Db) -> i64 {
        db.add_shared_service("ptr", "http://repo", None).unwrap()
    }

    #[test]
    fn migrations_are_valid() {
        assert!(MIGRATIONS.validate().is_ok());
    }

    #[test]
    fn vacuum_into_copies_rows_and_rejects_existing_dest() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("source.db");
        let dest_path = tmp.path().join("backup.db");

        let db = Db::open(&db_path).unwrap();
        // Insert a root and a shared service so there are meaningful rows to verify.
        db.add_root(Path::new("/lib/photos")).unwrap();
        db.add_shared_service("ptr", "http://repo", None).unwrap();

        // Backup succeeds on a fresh destination.
        db.vacuum_into(&dest_path).unwrap();
        assert!(dest_path.exists(), "backup file must be created");

        // Reopen the backup read-only and verify the data made it across.
        let backup = Db::open_readonly(&dest_path).unwrap();
        let roots = backup.list_roots().unwrap();
        assert!(
            roots.iter().any(|r| r == Path::new("/lib/photos")),
            "backup must contain the root that was added before the vacuum"
        );

        // A second call must fail because the destination already exists.
        let err = db.vacuum_into(&dest_path).unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "expected 'already exists' error, got: {err}"
        );
    }

    #[test]
    fn relation_cursor_is_null_until_set() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://x", None).unwrap();
        assert_eq!(db.relation_cursor(svc).unwrap(), None);
    }

    #[test]
    fn mapping_cursor_and_marker_start_null_and_can_be_stored() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("ptr", "http://repo", None).unwrap();
        assert_eq!(db.mapping_cursor(svc, "blake3").unwrap(), None);
        assert_eq!(db.last_pull_file_marker(svc, "blake3").unwrap(), None);
        db.set_mapping_pull_state(svc, "blake3", 12, 99).unwrap();
        assert_eq!(db.mapping_cursor(svc, "blake3").unwrap(), Some(12));
        assert_eq!(db.last_pull_file_marker(svc, "blake3").unwrap(), Some(99));
        db.clear_mapping_pull_state(svc, "blake3").unwrap();
        assert_eq!(db.mapping_cursor(svc, "blake3").unwrap(), None);
        assert_eq!(db.last_pull_file_marker(svc, "blake3").unwrap(), None);
    }

    #[test]
    fn roots_add_list_remove() {
        let db = Db::open_in_memory().unwrap();

        // add is idempotent
        db.add_root(Path::new("/lib/a")).unwrap();
        db.add_root(Path::new("/lib/a")).unwrap();
        db.add_root(Path::new("/lib/b")).unwrap();

        let roots = db.list_roots().unwrap();
        assert_eq!(
            roots,
            vec![PathBuf::from("/lib/a"), PathBuf::from("/lib/b")]
        );

        // remove returns whether a row went away
        assert!(db.remove_root(Path::new("/lib/a")).unwrap());
        assert!(!db.remove_root(Path::new("/lib/a")).unwrap());
        assert_eq!(db.list_roots().unwrap(), vec![PathBuf::from("/lib/b")]);
    }

    // ── #301: one path may have only one present content ──

    /// Every (hash, present) pair recorded at `path`.
    fn rows_at(db: &Db, path: &Path) -> Vec<(String, bool)> {
        let mut stmt = db
            .conn
            .prepare(
                "SELECT f.blake3, l.present FROM file_locations l
                 JOIN files f ON f.id = l.file_id
                 WHERE l.path = ?1 ORDER BY l.id",
            )
            .unwrap();
        stmt.query_map(params![path_to_bytes(path)], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    }

    /// The hashes currently *present* at `path`.
    fn present_hashes_at(db: &Db, path: &Path) -> Vec<String> {
        rows_at(db, path)
            .into_iter()
            .filter(|(_, present)| *present)
            .map(|(h, _)| h)
            .collect()
    }

    /// Overwriting an indexed file retires the old content at that path, so a
    /// request for the old hash can never resolve to the replacement's bytes.
    #[test]
    fn replacing_content_retires_the_previous_hash_at_that_path() {
        let db = Db::open_in_memory().unwrap();
        const P: &str = "/lib/a.png";
        let path = Path::new(P);
        let old = rec(b"old bytes", P);
        let new = rec(b"new bytes", P);

        db.insert_file(&old, 10).unwrap();
        assert_eq!(present_hashes_at(&db, path), vec![old.hash.to_hex()]);

        db.insert_file(&new, 11).unwrap();
        assert_eq!(
            present_hashes_at(&db, path),
            vec![new.hash.to_hex()],
            "only the replacement may be present at the path"
        );

        // The old content is preserved, just not present — its tags survive.
        let all = rows_at(&db, path);
        assert_eq!(all.len(), 2, "the historical row is kept, not deleted");
        assert!(
            all.iter().any(|(h, p)| *h == old.hash.to_hex() && !*p),
            "the old hash is retired, not removed: {all:?}"
        );
    }

    /// The replaced content keeps its tags — the row is retired, so nothing the
    /// user recorded is destroyed (maxim #7).
    #[test]
    fn retiring_a_location_keeps_the_old_content_and_its_tags() {
        let db = Db::open_in_memory().unwrap();
        const P: &str = "/lib/a.png";
        let path = Path::new(P);
        let old = rec(b"old bytes", P);
        db.insert_file(&old, 10).unwrap();

        let file_id: i64 = db
            .conn
            .query_row(
                "SELECT id FROM files WHERE blake3 = ?1",
                params![old.hash.to_hex()],
                |r| r.get(0),
            )
            .unwrap();
        let tag_id = db
            .intern_tag(&Tag::parse("character:ada").unwrap())
            .unwrap();
        db.add_mapping(file_id, tag_id, 1).unwrap();

        db.insert_file(&rec(b"new bytes", P), 11).unwrap();

        assert_eq!(
            present_hashes_at(&db, path),
            vec![rec(b"new bytes", P).hash.to_hex()],
            "only the replacement is present"
        );
        let tags = db.tags_of(file_id).unwrap();
        assert!(
            tags.iter().any(|t| t.to_string() == "character:ada"),
            "the replaced content keeps its tags: {tags:?}"
        );
    }

    /// An unchanged rescan re-stamps only the current content; it cannot flip a
    /// retired historical row back to present.
    #[test]
    fn unchanged_rescan_does_not_resurrect_a_retired_location() {
        let db = Db::open_in_memory().unwrap();
        const P: &str = "/lib/a.png";
        let path = Path::new(P);
        let old = rec(b"old bytes", P);
        let new = rec(b"new bytes", P);
        db.insert_file(&old, 10).unwrap();
        db.insert_file(&new, 11).unwrap();

        // The next scan finds (size, mtime) unchanged and only touches.
        assert!(db.touch_location(path, 12, Some(1)).unwrap());

        assert_eq!(
            present_hashes_at(&db, path),
            vec![new.hash.to_hex()],
            "touch must not resurrect the retired hash"
        );
    }

    /// A location that a reconcile marked missing stays missing across an
    /// unchanged touch — the same resurrection, reached the other way.
    #[test]
    fn touch_cannot_unhide_a_location_marked_missing() {
        let db = Db::open_in_memory().unwrap();
        const P: &str = "/lib/a.png";
        let path = Path::new(P);
        let record = rec(b"bytes", P);
        db.insert_file(&record, 10).unwrap();
        db.mark_missing_path(path).unwrap();
        assert!(present_hashes_at(&db, path).is_empty());

        db.touch_location(path, 11, Some(1)).unwrap();
        assert!(
            present_hashes_at(&db, path).is_empty(),
            "a missing location is restored by a real re-index, never by a touch"
        );
    }

    /// Repeated replacements leave exactly one present row each time, and every
    /// generation is preserved.
    #[test]
    fn repeated_replacements_keep_one_present_content() {
        let db = Db::open_in_memory().unwrap();
        const P: &str = "/lib/a.png";
        let path = Path::new(P);
        for (marker, round) in (10..).zip(0..4) {
            let rec = rec(format!("generation {round}").as_bytes(), P);
            db.insert_file(&rec, marker).unwrap();
            assert_eq!(
                present_hashes_at(&db, path),
                vec![rec.hash.to_hex()],
                "generation {round} must be the only present content"
            );
        }
        assert_eq!(rows_at(&db, path).len(), 4, "every generation is preserved");
    }

    /// One content item may still live at several paths — the invariant is per
    /// path, not per file.
    #[test]
    fn one_content_may_be_present_at_several_paths() {
        let db = Db::open_in_memory().unwrap();
        const A: &str = "/lib/a.png";
        const B: &str = "/lib/copy/a.png";
        let (a, b) = (Path::new(A), Path::new(B));
        db.insert_file(&rec(b"same bytes", A), 10).unwrap();
        db.insert_file(&rec(b"same bytes", B), 10).unwrap();

        assert_eq!(present_hashes_at(&db, a).len(), 1);
        assert_eq!(present_hashes_at(&db, b).len(), 1);
        assert_eq!(
            present_hashes_at(&db, a),
            present_hashes_at(&db, b),
            "the same content is present at both paths"
        );
    }

    /// Retiring is scoped to the path being written: an unrelated path keeps
    /// its present row.
    #[test]
    fn retiring_does_not_touch_other_paths() {
        let db = Db::open_in_memory().unwrap();
        const A: &str = "/lib/a.png";
        const B: &str = "/lib/b.png";
        let b = Path::new(B);
        db.insert_file(&rec(b"a bytes", A), 10).unwrap();
        db.insert_file(&rec(b"b bytes", B), 10).unwrap();

        db.insert_file(&rec(b"a replaced", A), 11).unwrap();

        assert_eq!(present_hashes_at(&db, b).len(), 1, "b is unaffected");
    }

    /// The 0044 migration repairs libraries written before the fix: it keeps
    /// the most recently seen content at each path present and retires the
    /// rest, without deleting a single row.
    #[test]
    fn migration_retires_pre_existing_duplicate_present_locations() {
        let db = Db::open_in_memory().unwrap();
        const P: &str = "/lib/a.png";
        let path = Path::new(P);
        let old = rec(b"old bytes", P);
        let new = rec(b"new bytes", P);
        db.insert_file(&old, 10).unwrap();
        db.insert_file(&new, 11).unwrap();

        // Recreate the pre-fix state the migration exists to repair.
        db.conn
            .execute(
                "UPDATE file_locations SET present = 1 WHERE path = ?1",
                params![path_to_bytes(path)],
            )
            .unwrap();
        assert_eq!(present_hashes_at(&db, path).len(), 2, "pre-fix state");

        db.conn
            .execute_batch(include_str!(
                "../migrations/0044_one_present_content_per_path.sql"
            ))
            .unwrap();

        assert_eq!(
            present_hashes_at(&db, path),
            vec![new.hash.to_hex()],
            "the most recently seen content stays present"
        );
        assert_eq!(rows_at(&db, path).len(), 2, "no row was deleted");
    }

    #[test]
    fn mark_missing_path_hits_exact_and_descendants_only() {
        let db = Db::open_in_memory().unwrap();

        let seed = |p: &str, bytes: &[u8]| {
            db.insert_file(&rec(bytes, p), db.next_scan_marker().unwrap())
                .unwrap();
        };
        seed("/a/b", b"one"); // exact target (a file literally named b)
        seed("/a/b/c.txt", b"two"); // descendant of /a/b
        seed("/a/bc", b"three"); // sibling sharing a prefix but NOT a path boundary

        let n = db.mark_missing_path(Path::new("/a/b")).unwrap();
        assert_eq!(
            n, 2,
            "exact /a/b and its descendant /a/b/c.txt, but not /a/bc"
        );

        let present = |bytes: &[u8]| db.locations_of(&hash_bytes(bytes)).unwrap()[0].present;
        assert!(!present(b"one")); // /a/b       -> missing
        assert!(!present(b"two")); // /a/b/c.txt -> missing
        assert!(present(b"three")); // /a/bc     -> still present
    }

    #[test]
    fn tag_schema_applies_with_seeded_local_service() {
        let db = Db::open_in_memory().unwrap();
        // Seeded local service exists with the expected identity.
        let (id, name, scope): (i64, String, String) = db
            .conn
            .query_row("SELECT id, name, scope FROM services", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!((id, name.as_str(), scope.as_str()), (1, "my tags", "local"));
        // Every tag table exists and starts empty.
        for table in ["tags", "mappings", "tag_siblings", "tag_parents"] {
            let n: i64 = db
                .conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table} should start empty");
        }
        // The interop column exists on files (NULL by default).
        let sha: Option<String> = db
            .conn
            .query_row("SELECT sha256 FROM files LIMIT 1", [], |r| r.get(0))
            .optional()
            .unwrap()
            .flatten();
        assert_eq!(sha, None);
    }

    #[test]
    fn shared_service_is_created_and_looked_up_by_name() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .add_shared_service("ptr", "http://127.0.0.1:9090", None)
            .unwrap();
        assert!(
            id > 1,
            "shared service id is distinct from the seeded local one"
        );

        let found = db.shared_service_by_name("ptr").unwrap().unwrap();
        assert_eq!(found.id, id);
        assert_eq!(found.name, "ptr");
        assert_eq!(found.url, "http://127.0.0.1:9090");

        assert!(db.shared_service_by_name("absent").unwrap().is_none());

        let all = db.list_shared_services().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].name, "ptr");
    }

    #[test]
    fn owned_hashes_lists_every_files_row() {
        use naiad_core::{FileRecord, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let a = hash_bytes(b"a");
        let b = hash_bytes(b"b");
        db.insert_file(&FileRecord::new(a, "/lib/a".into(), 1, Some(1)), 1)
            .unwrap();
        db.insert_file(&FileRecord::new(b, "/lib/b".into(), 1, Some(1)), 1)
            .unwrap();
        let mut got = db.owned_hashes().unwrap();
        got.sort_by_key(|h| h.to_hex());
        let mut want = vec![a, b];
        want.sort_by_key(|h| h.to_hex());
        assert_eq!(got, want);
    }

    #[test]
    fn merge_pulled_mappings_tags_owned_files_skips_unowned_and_is_idempotent() {
        use naiad_core::{Hash, Tag, hash_bytes};

        let db = Db::open_in_memory().unwrap();
        let service_id = db.add_shared_service("ptr", "http://x", None).unwrap();

        // The library owns exactly one file, at hash H.
        let owned: Hash = hash_bytes(b"owned-bytes");
        db.insert_file(
            &naiad_core::FileRecord::new(owned, "/lib/a.txt".into(), 11, Some(1)),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        let owned_file_id = db.file_id_by_hash(&owned).unwrap().unwrap();

        // Snapshot carries tags for the owned hash AND an unowned hash.
        let unowned: Hash = hash_bytes(b"not-in-library");
        let entries = vec![
            (
                owned,
                vec![
                    Tag::parse("character:samus").unwrap(),
                    Tag::parse("series:metroid").unwrap(),
                ],
            ),
            (unowned, vec![Tag::parse("creator:nintendo").unwrap()]),
        ];

        let stats = db.merge_pulled_mappings(service_id, &entries).unwrap();
        assert_eq!(stats.matched_files, 1, "only the owned hash matches");
        assert_eq!(stats.mappings, 2, "two tags stored for the owned file");

        // The owned file now carries the two pulled tags (raw stored mappings).
        let tags = db.tags_of(owned_file_id).unwrap();
        let texts: Vec<String> = tags.iter().map(ToString::to_string).collect();
        assert!(texts.contains(&"character:samus".to_string()));
        assert!(texts.contains(&"series:metroid".to_string()));
        assert!(
            !texts.contains(&"creator:nintendo".to_string()),
            "tags for an unowned hash are never stored"
        );

        // Re-pulling the same snapshot: authoritative replace keeps 2 mappings.
        let again = db.merge_pulled_mappings(service_id, &entries).unwrap();
        assert_eq!(again.matched_files, 1);
        assert_eq!(again.mappings, 2, "re-pull holds the same two mappings");
    }

    #[test]
    fn pull_merge_replaces_authoritatively_and_records_author() {
        use naiad_core::{FileRecord, Tag, hash_bytes};

        let db = Db::open_in_memory().unwrap();
        let hash = hash_bytes(b"owned");
        db.insert_file(
            &FileRecord::new(hash, "/lib/a.txt".into(), 5, Some(1)),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        let file_id = db.file_id_by_hash(&hash).unwrap().unwrap();
        let svc = db.add_shared_service("ptr", "http://x", None).unwrap();

        let entries = vec![(
            hash,
            vec![
                Tag::parse("character:samus").unwrap(),
                Tag::parse("series:metroid").unwrap(),
            ],
        )];
        let stats = db.merge_pulled_mappings(svc, &entries).unwrap();
        assert_eq!(stats.matched_files, 1);
        assert_eq!(stats.mappings, 2);

        let entries = vec![(hash, vec![Tag::parse("character:samus").unwrap()])];
        db.merge_pulled_mappings(svc, &entries).unwrap();
        let tags: Vec<String> = db
            .tags_of(file_id)
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            tags,
            vec!["character:samus".to_string()],
            "replace pruned the removed tag"
        );
    }

    #[test]
    fn merge_mapping_delta_upserts_and_deletes() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("ptr", "http://repo", None).unwrap();
        let h = hash_bytes(b"owned");
        db.insert_file(&rec_with_hash(h, "a"), db.next_scan_marker().unwrap())
            .unwrap();
        let tag = Tag::parse("series:metroid").unwrap();
        let input = MappingDeltaInput {
            hash: h,
            tag: tag.clone(),
            status: MappingDeltaStatus::Current,
            seq: 1,
            origin: None,
        };
        db.merge_mapping_delta(svc, "blake3", &[input], &[], 1, db.max_file_id().unwrap())
            .unwrap();
        let file = db.file_id_by_hash(&h).unwrap().unwrap();
        assert_eq!(db.tags_of(file).unwrap(), vec![tag.clone()]);

        // A second delta for the same key is idempotent (upsert).
        let update = MappingDeltaInput {
            hash: h,
            tag: tag.clone(),
            status: MappingDeltaStatus::Current,
            seq: 2,
            origin: None,
        };
        db.merge_mapping_delta(svc, "blake3", &[update], &[], 2, db.max_file_id().unwrap())
            .unwrap();
        assert_eq!(db.tags_of(file).unwrap(), vec![tag.clone()]);

        // A Deleted delta removes the mapping.
        let delete = MappingDeltaInput {
            hash: h,
            tag,
            status: MappingDeltaStatus::Deleted,
            seq: 3,
            origin: None,
        };
        db.merge_mapping_delta(svc, "blake3", &[delete], &[], 3, db.max_file_id().unwrap())
            .unwrap();
        assert!(db.tags_of(file).unwrap().is_empty());
    }

    #[test]
    fn merge_mapping_delta_bucket_scoped_replace_only_deletes_matching_bucket() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("ptr", "http://repo", None).unwrap();
        let lower = Hash::from_bytes([0x10; 32]);
        let upper = Hash::from_bytes([0x90; 32]);
        db.insert_file(
            &rec_with_hash(lower, "lower"),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        db.insert_file(
            &rec_with_hash(upper, "upper"),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        db.merge_pulled_mappings(
            svc,
            &[
                (lower, vec![Tag::parse("old:lower").unwrap()]),
                (upper, vec![Tag::parse("old:upper").unwrap()]),
            ],
        )
        .unwrap();

        let lo = "10".to_string() + &"00".repeat(31);
        let hi = "20".to_string() + &"00".repeat(31);
        db.merge_mapping_delta(
            svc,
            "blake3",
            &[],
            &[(lo, hi)],
            4,
            db.max_file_id().unwrap(),
        )
        .unwrap();

        let lower_file = db.file_id_by_hash(&lower).unwrap().unwrap();
        let upper_file = db.file_id_by_hash(&upper).unwrap().unwrap();
        assert!(db.tags_of(lower_file).unwrap().is_empty());
        assert_eq!(db.tags_of(upper_file).unwrap()[0].to_string(), "old:upper");
    }

    #[test]
    fn merge_mapping_delta_sha256_clear_preserves_blake3_bit() {
        let db = test_db();
        // A file with both a blake3 identity and a sha256 in the same bucket range.
        db.insert_file(
            &rec_with_hash(h(1), "a").with_sha256(SHA_A.to_string()),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        let svc = make_service(&db);
        let tag_id = db.intern_tag(&"foo".parse().unwrap()).unwrap();
        // Row currently supplied by BOTH domains (mask = 3).
        db.raw_conn_for_test()
            .execute(
                "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at, domains)
             SELECT id, ?2, ?3, 'current', 0, 3 FROM files WHERE blake3 = ?1",
                rusqlite::params![h(1).to_hex(), tag_id, svc],
            )
            .unwrap();
        // SHA-256 full-bucket clear over SHA_A's bucket, supplying NO changes for it.
        let lo = bucket_key(&SHA_A.parse::<Hash>().unwrap(), 8);
        let hi = bucket_upper(&SHA_A.parse::<Hash>().unwrap(), 8);
        db.merge_mapping_delta(svc, "sha256", &[], &[(lo, hi)], 5, 0)
            .unwrap();
        let mask: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT domains FROM mappings WHERE service_id = ?1",
                [svc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            mask,
            domain_bit("blake3"),
            "sha256 clear must retract only the sha256 bit, leaving blake3"
        );
    }

    #[test]
    fn new_owned_bucket_keys_after_marker_uses_files_id() {
        let db = Db::open_in_memory().unwrap();
        let h1 = Hash::from_bytes([0x10; 32]);
        db.insert_file(&rec_with_hash(h1, "one"), db.next_scan_marker().unwrap())
            .unwrap();
        let marker = db.max_file_id().unwrap();
        let h2 = Hash::from_bytes([0x90; 32]);
        db.insert_file(&rec_with_hash(h2, "two"), db.next_scan_marker().unwrap())
            .unwrap();
        let keys = db.owned_bucket_keys_after_file_id(1, marker).unwrap();
        assert_eq!(keys, vec![bucket_key(&h2, 1)]);
    }

    #[test]
    fn drop_service_purges_its_mappings_and_the_row() {
        use naiad_core::{Hash, Tag, hash_bytes};

        let db = Db::open_in_memory().unwrap();
        let service_id = db.add_shared_service("ptr", "http://x", None).unwrap();
        let owned: Hash = hash_bytes(b"owned-bytes");
        db.insert_file(
            &naiad_core::FileRecord::new(owned, "/lib/a.txt".into(), 11, Some(1)),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        db.merge_pulled_mappings(service_id, &[(owned, vec![Tag::parse("x:y").unwrap()])])
            .unwrap();
        let file_id = db.file_id_by_hash(&owned).unwrap().unwrap();
        assert_eq!(db.tags_of(file_id).unwrap().len(), 1);

        let purged = db.drop_service(service_id).unwrap();
        assert_eq!(purged, 1, "returns the count of mappings deleted");

        assert!(db.shared_service_by_name("ptr").unwrap().is_none());
        assert!(
            db.tags_of(file_id).unwrap().is_empty(),
            "the service's mappings are purged with it"
        );
    }

    #[test]
    fn merge_pulled_relations_stores_and_authoritatively_replaces() {
        use naiad_core::Tag;
        let db = Db::open_in_memory().unwrap();
        db.add_shared_service("ptr", "http://x", None).unwrap();
        let svc = db.shared_service_by_name("ptr").unwrap().unwrap().id;

        let sib = |a: &str, b: &str| {
            (
                Tag::parse(a).unwrap(),
                Tag::parse(b).unwrap(),
                "ab".repeat(32),
            )
        };

        // First pull: one sibling, one parent.
        let stats = db
            .merge_pulled_relations(
                svc,
                &[sib("character:samus_aran", "character:samus")],
                &[sib("character:samus", "series:metroid")],
            )
            .unwrap();
        assert_eq!(stats.siblings, 1);
        assert_eq!(stats.parents, 1);
        assert_eq!(db.list_siblings(svc).unwrap().len(), 1);
        assert_eq!(db.list_parents(svc).unwrap().len(), 1);

        // Second pull with the sibling removed: authoritative replace drops it.
        let stats = db
            .merge_pulled_relations(svc, &[], &[sib("character:samus", "series:metroid")])
            .unwrap();
        assert_eq!(stats.siblings, 0);
        assert!(
            db.list_siblings(svc).unwrap().is_empty(),
            "removed edge gone"
        );
        assert_eq!(db.list_parents(svc).unwrap().len(), 1, "parent survives");
    }

    #[test]
    fn merge_pulled_relations_stamps_last_pull_and_leaves_others_null() {
        use naiad_core::Tag;
        let db = Db::open_in_memory().unwrap();
        let pulled = db.add_shared_service("ptr", "http://x", None).unwrap();
        let other = db.add_shared_service("other", "http://y", None).unwrap();

        let author = "aa".repeat(32);
        db.merge_pulled_relations(
            pulled,
            &[(
                Tag::parse("samus").unwrap(),
                Tag::parse("character:samus").unwrap(),
                author.clone(),
            )],
            &[],
        )
        .unwrap();

        // The pulled service got a timestamp; an untouched service stays NULL.
        assert!(db.last_relation_pull_at(pulled).unwrap().is_some());
        assert!(db.last_relation_pull_at(other).unwrap().is_none());
    }

    #[test]
    fn list_relation_edges_returns_all_edges_with_provenance() {
        use naiad_core::Tag;
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ptr = db.add_shared_service("ptr", "http://x", None).unwrap();

        // A local sibling (author NULL) ...
        let bad = db.intern_tag(&Tag::parse("sammus").unwrap()).unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        db.add_sibling(bad, ideal, local).unwrap();

        // ... and a pulled sibling + parent (author set) on ptr.
        let author = "aa".repeat(32);
        db.merge_pulled_relations(
            ptr,
            &[(
                Tag::parse("samus").unwrap(),
                Tag::parse("character:samus").unwrap(),
                author.clone(),
            )],
            &[(
                Tag::parse("character:samus").unwrap(),
                Tag::parse("series:metroid").unwrap(),
                author.clone(),
            )],
        )
        .unwrap();

        let edges = db.list_relation_edges().unwrap();
        assert_eq!(edges.len(), 3, "two siblings + one parent; got {edges:?}");

        // Ordered kind, then service, then from-tag: parents before siblings.
        assert_eq!(edges[0].kind, EdgeKind::Parent);
        assert_eq!(edges[0].service, "ptr");
        assert_eq!(edges[0].author.as_deref(), Some(author.as_str()));

        // The local sibling carries no author; the pulled one carries the hex.
        // (The seeded local service is named "my tags" — see 0002_tags.sql.)
        let local_sib = edges
            .iter()
            .find(|e| e.kind == EdgeKind::Sibling && e.service == "my tags")
            .unwrap();
        assert_eq!(local_sib.from.to_string(), "sammus");
        assert_eq!(local_sib.author, None);

        let pulled_sib = edges
            .iter()
            .find(|e| e.kind == EdgeKind::Sibling && e.service == "ptr")
            .unwrap();
        assert_eq!(pulled_sib.author.as_deref(), Some(author.as_str()));
    }

    #[test]
    fn relation_status_counts_edges_per_service() {
        use naiad_core::Tag;
        let db = Db::open_in_memory().unwrap();
        let ptr = db.add_shared_service("ptr", "http://x", None).unwrap();

        let author = "aa".repeat(32);
        db.merge_pulled_relations(
            ptr,
            &[(
                Tag::parse("samus").unwrap(),
                Tag::parse("character:samus").unwrap(),
                author.clone(),
            )],
            &[(
                Tag::parse("character:samus").unwrap(),
                Tag::parse("series:metroid").unwrap(),
                author,
            )],
        )
        .unwrap();

        let status = db.relation_status().unwrap();
        // Every service is reported, local first (lowest id). The seeded local
        // service is named "my tags" (0002_tags.sql).
        assert_eq!(status[0].service, "my tags");
        assert_eq!(status[0].siblings, 0);
        assert_eq!(status[0].parents, 0);
        assert_eq!(status[0].last_pull, None);

        let ptr_row = status.iter().find(|s| s.service == "ptr").unwrap();
        assert_eq!(ptr_row.siblings, 1);
        assert_eq!(ptr_row.parents, 1);
        assert!(ptr_row.last_pull.is_some());
    }

    #[test]
    fn merge_pulled_relations_collapses_conflicting_siblings_and_skips_self_edges() {
        use naiad_core::Tag;
        let db = Db::open_in_memory().unwrap();
        db.add_shared_service("ptr", "http://x", None).unwrap();
        let svc = db.shared_service_by_name("ptr").unwrap().unwrap().id;

        let edge = |a: &str, b: &str| {
            (
                Tag::parse(a).unwrap(),
                Tag::parse(b).unwrap(),
                "ab".repeat(32),
            )
        };

        // Same `from`, two ideals → keep the lexicographically-smallest `to`.
        // Plus a self-edge that must be skipped.
        let stats = db
            .merge_pulled_relations(
                svc,
                &[
                    edge("samus", "character:samus_aran"),
                    edge("samus", "character:samus"),
                    edge("self:tag", "self:tag"),
                ],
                &[],
            )
            .unwrap();
        assert_eq!(
            stats.siblings, 1,
            "one collapsed sibling, self-edge skipped"
        );

        let sibs = db.list_siblings(svc).unwrap();
        assert_eq!(sibs.len(), 1);
        // "character:samus" < "character:samus_aran" lexicographically.
        assert_eq!(sibs[0].1, Tag::parse("character:samus").unwrap());
    }

    #[test]
    fn merged_sibling_applies_through_effective_tags() {
        use naiad_core::Tag;
        // Proves the stored shared-service edges are shaped so a future display
        // merge lights up: load the edges and resolve through them directly.
        let db = Db::open_in_memory().unwrap();
        db.add_shared_service("ptr", "http://x", None).unwrap();
        let svc = db.shared_service_by_name("ptr").unwrap().unwrap().id;

        let alias = db.intern_tag(&Tag::parse("samus").unwrap()).unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();

        db.merge_pulled_relations(
            svc,
            &[(
                Tag::parse("samus").unwrap(),
                Tag::parse("character:samus").unwrap(),
                "ab".repeat(32),
            )],
            &[],
        )
        .unwrap();

        let sib_edges = db.load_sibling_edges(svc).unwrap();
        let par_edges = db.load_parent_edges(svc).unwrap();
        let canon = naiad_core::canonicalize(alias, &sib_edges);
        assert_eq!(canon, ideal, "alias canonicalizes to the ideal");
        // effective_tags over the canonicalized input expands parents (none here).
        let eff = naiad_core::effective_tags(&[alias], &sib_edges, &par_edges);
        assert!(eff.contains(&ideal), "ideal is in the effective set");
    }

    #[test]
    fn insert_list_get_round_trip() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"alpha", "/lib/a.png"), m).unwrap();
        db.insert_file(&rec(b"beta", "/lib/b.png"), m).unwrap();

        assert_eq!(db.file_count().unwrap(), 2);

        let listed = db.list_files().unwrap();
        assert_eq!(listed.len(), 2);
        // Ordered by path: a.png before b.png.
        assert_eq!(listed[0].path, PathBuf::from("/lib/a.png"));
        assert_eq!(listed[0].hash, hash_bytes(b"alpha"));
        assert_eq!(listed[0].size, 5);
        assert_eq!(listed[0].modified_at, Some(42));
        assert_eq!(listed[0].created_at, Some(41));
        assert!(listed[0].imported_at > 0);
        assert_eq!(listed[0].mime, None);

        let got = db.get_by_hash(&hash_bytes(b"alpha")).unwrap().unwrap();
        assert_eq!(got.hash, hash_bytes(b"alpha"));
        assert_eq!(got.size, 5);
        assert!(db.get_by_hash(&hash_bytes(b"missing")).unwrap().is_none());
    }

    #[test]
    fn new_content_defaults_to_active_state() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"x", "/lib/x.png"), m).unwrap();
        let got = db.get_by_hash(&hash_bytes(b"x")).unwrap().unwrap();
        assert_eq!(got.state, FileState::Active);
        assert_eq!(got.mime, None);
        assert_eq!(got.width, None);
    }

    #[test]
    fn reimport_same_path_does_not_duplicate() {
        let db = Db::open_in_memory().unwrap();
        let r = rec(b"same", "/lib/p.png");
        let updated =
            FileRecord::new(r.hash, r.path.clone(), r.size, r.mtime).with_created_at(Some(99));
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&r, m).unwrap();
        db.insert_file(&updated, m).unwrap();

        assert_eq!(db.file_count().unwrap(), 1);
        let locations = db.locations_of(&r.hash).unwrap();
        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].created_at, Some(99));
    }

    #[test]
    fn locations_of_exposes_created_at() {
        let db = Db::open_in_memory().unwrap();
        let r = rec(b"created", "/lib/created.png");
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&r, m).unwrap();

        let locations = db.locations_of(&r.hash).unwrap();
        assert_eq!(locations[0].created_at, Some(41));
    }

    #[test]
    fn same_content_two_paths_is_one_file_two_locations() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"dup", "/lib/one.png"), m).unwrap();
        db.insert_file(&rec(b"dup", "/lib/two.png"), m).unwrap();

        // One content row...
        assert_eq!(db.file_count().unwrap(), 1);
        // ...with two locations.
        let mut locs = db.locations_of(&hash_bytes(b"dup")).unwrap();
        locs.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(locs.len(), 2);
        assert_eq!(locs[0].path, PathBuf::from("/lib/one.png"));
        assert_eq!(locs[1].path, PathBuf::from("/lib/two.png"));
        assert!(locs.iter().all(|l| l.present));
    }

    #[test]
    fn update_metadata_sets_columns() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"img", "/lib/p.gif"), m).unwrap();

        let meta = FileMetadata {
            mime: Some("image/gif".to_string()),
            width: Some(4),
            height: Some(7),
        };
        db.update_metadata(&hash_bytes(b"img"), &meta).unwrap();

        let got = db.get_by_hash(&hash_bytes(b"img")).unwrap().unwrap();
        assert_eq!(got.mime.as_deref(), Some("image/gif"));
        assert_eq!(got.width, Some(4));
        assert_eq!(got.height, Some(7));
    }

    #[test]
    fn list_files_exposes_mime_after_metadata_update() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"img", "/lib/p.gif"), m).unwrap();
        let meta = FileMetadata {
            mime: Some("image/gif".to_string()),
            width: Some(4),
            height: Some(7),
        };
        db.update_metadata(&hash_bytes(b"img"), &meta).unwrap();

        let listed = db.list_files().unwrap();
        assert_eq!(listed[0].mime.as_deref(), Some("image/gif"));
    }

    #[test]
    fn mark_missing_flips_unseen_locations_but_keeps_content() {
        let db = Db::open_in_memory().unwrap();
        // First scan: both files seen, stamped with marker1.
        let marker1 = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"keep", "/lib/keep.png"), marker1)
            .unwrap();
        db.insert_file(&rec(b"gone", "/lib/gone.png"), marker1)
            .unwrap();

        // Second scan: only "keep" is seen again, stamped with marker2 > marker1.
        let marker2 = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"keep", "/lib/keep.png"), marker2)
            .unwrap();

        let marked = db
            .mark_missing_under_before(Path::new("/lib"), marker2)
            .unwrap();
        assert_eq!(marked, 1); // only gone.png was stale

        // Content rows survive; count unchanged.
        assert_eq!(db.file_count().unwrap(), 2);

        let gone = db.locations_of(&hash_bytes(b"gone")).unwrap();
        assert_eq!(gone.len(), 1);
        assert!(!gone[0].present); // marked missing, not deleted

        let keep = db.locations_of(&hash_bytes(b"keep")).unwrap();
        assert!(keep[0].present); // still present
    }

    #[test]
    fn mark_missing_under_before_ignores_other_roots() {
        let db = Db::open_in_memory().unwrap();
        // A file under /other was last seen long ago (marker1) and never
        // rescanned — but it lives outside the root being reconciled.
        let marker1 = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"other", "/other/keep.png"), marker1)
            .unwrap();
        // A stale file under /lib (also marker1, never re-seen).
        db.insert_file(&rec(b"stale", "/lib/gone.png"), marker1)
            .unwrap();

        // Reconcile only /lib at a newer marker.
        let marker2 = db.next_scan_marker().unwrap();
        let marked = db
            .mark_missing_under_before(Path::new("/lib"), marker2)
            .unwrap();
        assert_eq!(marked, 1, "only the stale /lib location should flip");

        // /lib's stale file flips; /other's older file is untouched.
        assert!(!db.locations_of(&hash_bytes(b"stale")).unwrap()[0].present);
        assert!(
            db.locations_of(&hash_bytes(b"other")).unwrap()[0].present,
            "a location outside the scanned root must not be reconciled"
        );
    }

    #[test]
    fn present_fingerprints_snapshots_size_and_mtime_of_present_only() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        // Two present files (different content/size) and one that goes missing.
        db.insert_file(&rec(b"alpha", "/lib/a.png"), m).unwrap();
        db.insert_file(&rec(b"betabeta", "/lib/b.png"), m).unwrap();
        db.insert_file(&rec(b"gone", "/lib/gone.png"), m).unwrap();
        db.mark_missing_path(Path::new("/lib/gone.png")).unwrap();

        let fps = db.present_fingerprints().unwrap();
        assert_eq!(fps.len(), 2, "missing locations are excluded");
        // `rec(bytes, path)` stores size = bytes.len(); mtime is the rec's mtime.
        assert_eq!(fps.get(Path::new("/lib/a.png")).unwrap().0, 5);
        assert_eq!(fps.get(Path::new("/lib/b.png")).unwrap().0, 8);
        assert!(!fps.contains_key(Path::new("/lib/gone.png")));
    }

    #[test]
    fn touch_location_restamps_only_when_stale() {
        let db = Db::open_in_memory().unwrap();
        let m1 = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"x", "/lib/x.png"), m1).unwrap();

        let m2 = db.next_scan_marker().unwrap();
        assert!(
            db.touch_location(Path::new("/lib/x.png"), m2, Some(41))
                .unwrap()
        );
        // Already at m2: a second touch at m2 is a no-op (last_seen < marker fails).
        assert!(
            !db.touch_location(Path::new("/lib/x.png"), m2, Some(41))
                .unwrap()
        );
        // A path we don't have never matches.
        assert!(
            !db.touch_location(Path::new("/lib/nope.png"), m2, Some(41))
                .unwrap()
        );

        // A previously-missing location is NOT resurrected by a touch (#301).
        // Touch is only reached for paths whose fingerprint came from
        // `present_fingerprints`, which lists present rows only; a missing file
        // that reappears is re-hashed and restored by `insert_file` instead.
        // Restoring it here is what let a rescan flip retired content — and
        // content replaced at that path — back to present.
        db.mark_missing_path(Path::new("/lib/x.png")).unwrap();
        let m3 = db.next_scan_marker().unwrap();
        assert!(
            !db.touch_location(Path::new("/lib/x.png"), m3, Some(41))
                .unwrap(),
            "touch must not restore a missing location"
        );
        assert!(!db.locations_of(&hash_bytes(b"x")).unwrap()[0].present);

        // A real re-index does restore it, which is the supported route back.
        db.insert_file(&rec(b"x", "/lib/x.png"), m3).unwrap();
        assert!(db.locations_of(&hash_bytes(b"x")).unwrap()[0].present);
    }

    #[test]
    fn touch_location_backfills_missing_created_at() {
        let db = Db::open_in_memory().unwrap();
        let m1 = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"x", "/lib/x.png"), m1).unwrap();
        db.conn
            .execute("UPDATE file_locations SET created_at = NULL", [])
            .unwrap();

        let m2 = db.next_scan_marker().unwrap();
        assert!(
            db.touch_location(Path::new("/lib/x.png"), m2, Some(77))
                .unwrap()
        );
        assert_eq!(
            db.locations_of(&hash_bytes(b"x")).unwrap()[0].created_at,
            Some(77)
        );

        let m3 = db.next_scan_marker().unwrap();
        assert!(
            db.touch_location(Path::new("/lib/x.png"), m3, Some(88))
                .unwrap()
        );
        assert_eq!(
            db.locations_of(&hash_bytes(b"x")).unwrap()[0].created_at,
            Some(77),
            "existing creation time is preserved"
        );
    }

    #[test]
    fn touch_location_uses_the_path_index() {
        // The startup rescan touches every file by path; without a path-only
        // index this UPDATE full-scans file_locations and a 100k-file library
        // takes ~30 minutes per launch (#65).
        let db = Db::open_in_memory().unwrap();
        let sql = format!("EXPLAIN QUERY PLAN {}", Db::TOUCH_LOCATION_SQL);
        let mut stmt = db.conn.prepare(&sql).unwrap();
        let plan: Vec<String> = stmt
            .query_map(
                // dummy binds — EXPLAIN QUERY PLAN never evaluates them
                params![vec![0u8; 2], 1i64, 2i64],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let plan = plan.join("\n");
        assert!(
            plan.contains("idx_locations_path"),
            "touch_location must use the path index, got plan:\n{plan}"
        );
    }

    #[test]
    fn intern_tag_dedupes() {
        let db = Db::open_in_memory().unwrap();
        let t = Tag::parse("character:samus").unwrap();
        let id1 = db.intern_tag(&t).unwrap();
        let id2 = db.intern_tag(&t).unwrap();
        assert_eq!(id1, id2);
        let n: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn resolves_file_by_hash_and_path() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"alpha", "/lib/a.png"), m).unwrap();

        let by_hash = db.file_id_by_hash(&hash_bytes(b"alpha")).unwrap();
        assert!(by_hash.is_some());
        let by_path = db
            .file_id_by_path(std::path::Path::new("/lib/a.png"))
            .unwrap();
        assert_eq!(by_path, by_hash);

        assert!(db.file_id_by_hash(&hash_bytes(b"nope")).unwrap().is_none());
        assert!(
            db.file_id_by_path(std::path::Path::new("/lib/nope.png"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn add_list_remove_mapping() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"alpha", "/lib/a.png"), m).unwrap();
        let file_id = db.file_id_by_hash(&hash_bytes(b"alpha")).unwrap().unwrap();
        let svc = db.local_service_id().unwrap();
        assert_eq!(svc, 1);

        let samus = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let creator = db
            .intern_tag(&Tag::parse("creator:nintendo").unwrap())
            .unwrap();
        db.add_mapping(file_id, samus, svc).unwrap();
        db.add_mapping(file_id, creator, svc).unwrap();
        db.add_mapping(file_id, samus, svc).unwrap(); // idempotent

        let shown: Vec<String> = db
            .tags_of(file_id)
            .unwrap()
            .iter()
            .map(|t| t.to_string())
            .collect();
        // Ordered by namespace, subtag: 'character' < 'creator'.
        assert_eq!(shown, vec!["character:samus", "creator:nintendo"]);

        db.remove_mapping(file_id, creator, svc).unwrap();
        let after: Vec<String> = db
            .tags_of(file_id)
            .unwrap()
            .iter()
            .map(|t| t.to_string())
            .collect();
        assert_eq!(after, vec!["character:samus"]);
        // Removing an absent mapping is a no-op.
        db.remove_mapping(file_id, creator, svc).unwrap();
    }

    #[test]
    fn one_tag_on_two_files_is_one_tag_row_two_mappings() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec(b"alpha", "/lib/a.png"), m).unwrap();
        db.insert_file(&rec(b"beta", "/lib/b.png"), m).unwrap();
        let fa = db.file_id_by_hash(&hash_bytes(b"alpha")).unwrap().unwrap();
        let fb = db.file_id_by_hash(&hash_bytes(b"beta")).unwrap().unwrap();
        let svc = db.local_service_id().unwrap();

        let shared = db.intern_tag(&Tag::parse("rating:safe").unwrap()).unwrap();
        db.add_mapping(fa, shared, svc).unwrap();
        db.add_mapping(fb, shared, svc).unwrap();

        let ntags: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
            .unwrap();
        let nmaps: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM mappings", [], |r| r.get(0))
            .unwrap();
        assert_eq!((ntags, nmaps), (1, 2));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_path_persists_round_trip() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let db = Db::open_in_memory().unwrap();
        let weird = PathBuf::from(OsString::from_vec(vec![b'/', b't', 0x80, b'x']));
        let r = FileRecord::new(hash_bytes(b"nb"), weird.clone(), 2, None);
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&r, m).unwrap();

        let locs = db.locations_of(&hash_bytes(b"nb")).unwrap();
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].path, weird);
    }

    #[test]
    fn sibling_add_load_remove_round_trip() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let bad = db.intern_tag(&Tag::parse("samus").unwrap()).unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus aran").unwrap())
            .unwrap();

        db.add_sibling(bad, ideal, svc).unwrap();
        let edges = db.load_sibling_edges(svc).unwrap();
        assert_eq!(edges.get(&bad), Some(&ideal));

        db.remove_sibling(bad, svc).unwrap();
        assert!(db.load_sibling_edges(svc).unwrap().is_empty());
    }

    #[test]
    fn add_sibling_replaces_prior_ideal() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let bad = db.intern_tag(&Tag::parse("samus").unwrap()).unwrap();
        let ideal1 = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let ideal2 = db
            .intern_tag(&Tag::parse("character:samus aran").unwrap())
            .unwrap();

        db.add_sibling(bad, ideal1, svc).unwrap();
        db.add_sibling(bad, ideal2, svc).unwrap();

        let edges = db.load_sibling_edges(svc).unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges.get(&bad), Some(&ideal2));
    }

    #[test]
    fn parent_add_load_remove_round_trip() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let child = db
            .intern_tag(&Tag::parse("character:samus aran").unwrap())
            .unwrap();
        let parent = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();

        db.add_parent(child, parent, svc).unwrap();
        let edges = db.load_parent_edges(svc).unwrap();
        assert_eq!(edges.get(&child), Some(&vec![parent]));

        db.remove_parent(child, parent, svc).unwrap();
        assert!(db.load_parent_edges(svc).unwrap().is_empty());
    }

    #[test]
    fn add_parent_is_idempotent() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let child = db.intern_tag(&Tag::parse("a").unwrap()).unwrap();
        let parent = db.intern_tag(&Tag::parse("b").unwrap()).unwrap();
        db.add_parent(child, parent, svc).unwrap();
        db.add_parent(child, parent, svc).unwrap();
        assert_eq!(
            db.load_parent_edges(svc).unwrap().get(&child),
            Some(&vec![parent])
        );
    }

    #[test]
    fn parent_accumulates_multiple_parents_for_one_child() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let child = db
            .intern_tag(&Tag::parse("character:samus aran").unwrap())
            .unwrap();
        let parent1 = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        let parent2 = db
            .intern_tag(&Tag::parse("creator:nintendo").unwrap())
            .unwrap();

        db.add_parent(child, parent1, svc).unwrap();
        db.add_parent(child, parent2, svc).unwrap();

        let edges = db.load_parent_edges(svc).unwrap();
        let mut parents = edges.get(&child).unwrap().clone();
        parents.sort_unstable();
        let mut expected = vec![parent1, parent2];
        expected.sort_unstable();
        assert_eq!(parents, expected);
    }

    #[test]
    fn self_edges_are_rejected() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let t = db.intern_tag(&Tag::parse("a").unwrap()).unwrap();
        assert!(matches!(
            db.add_sibling(t, t, svc),
            Err(Error::SelfRelation)
        ));
        assert!(matches!(db.add_parent(t, t, svc), Err(Error::SelfRelation)));
    }

    #[test]
    fn remove_absent_edge_is_noop() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let t = db.intern_tag(&Tag::parse("a").unwrap()).unwrap();
        db.remove_sibling(t, svc).unwrap();
        db.remove_parent(t, t + 1, svc).unwrap();
    }

    #[test]
    fn display_tags_of_canonicalizes_and_expands() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();

        // A file in the library.
        db.insert_file(&rec(b"img", "a.png"), 1).unwrap();
        let file_id = db
            .file_id_by_path(std::path::Path::new("a.png"))
            .unwrap()
            .unwrap();

        // Relations: samus -> character:samus aran -> series:metroid.
        let bad = db.intern_tag(&Tag::parse("samus").unwrap()).unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus aran").unwrap())
            .unwrap();
        let parent = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        db.add_sibling(bad, ideal, svc).unwrap();
        db.add_parent(ideal, parent, svc).unwrap();

        // Raw-tag the file with only the bad tag.
        db.add_mapping(file_id, bad, svc).unwrap();

        // Computed view: the ideal + its implied parent, sorted.
        let display: Vec<Tag> = db
            .display_tags_of(file_id, ReadScope::Merged)
            .unwrap()
            .into_iter()
            .map(|t| t.tag)
            .collect();
        let display: Vec<String> = display.iter().map(ToString::to_string).collect();
        assert_eq!(display, vec!["character:samus aran", "series:metroid"]);

        // Raw view: just the literal mapping.
        let raw: Vec<String> = db
            .tags_of(file_id)
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(raw, vec!["samus"]);
    }

    #[test]
    fn tags_of_with_provenance_names_each_storing_service() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let svc = db.add_shared_service("vps", "http://v/", None).unwrap();

        let hash = hash_bytes(b"prov");
        db.insert_file(&rec(b"prov", "prov.png"), 1).unwrap();
        let file_id = db
            .file_id_by_path(std::path::Path::new("prov.png"))
            .unwrap()
            .unwrap();

        // `anthro` stored locally AND pulled from the shared repo; one
        // local-only tag alongside.
        let anthro = db.intern_tag(&Tag::parse("anthro").unwrap()).unwrap();
        db.add_mapping(file_id, anthro, local).unwrap();
        let mine = db.intern_tag(&Tag::parse("creator:me").unwrap()).unwrap();
        db.add_mapping(file_id, mine, local).unwrap();
        db.merge_pulled_mappings(svc, &[(hash, vec![Tag::parse("anthro").unwrap()])])
            .unwrap();

        let rows = db.tags_of_with_provenance(file_id).unwrap();
        let flat: Vec<(String, String, String)> = rows
            .into_iter()
            .map(|r| (r.tag.to_string(), r.service, r.status))
            .collect();
        // Ordered by tag then service name; rows for the same tag adjacent.
        assert_eq!(
            flat,
            vec![
                ("anthro".into(), "my tags".into(), "current".into()),
                ("anthro".into(), "vps".into(), "current".into()),
                ("creator:me".into(), "my tags".into(), "current".into()),
            ]
        );
        // Same rows as the plain raw view, one per mapping.
        assert_eq!(db.tags_of(file_id).unwrap().len(), 3);
    }

    #[test]
    fn display_tags_of_merges_services_with_provenance() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let pulled = db.add_shared_service("p", "http://p/", None).unwrap();

        let r = rec(b"bb", "bb.png");
        db.insert_file(&r, 1).unwrap();
        let file_id = db
            .file_id_by_path(std::path::Path::new("bb.png"))
            .unwrap()
            .unwrap();

        let shared = db.intern_tag(&Tag::parse("shared:tag").unwrap()).unwrap();
        let only_local = db.intern_tag(&Tag::parse("local:tag").unwrap()).unwrap();
        let only_pulled = db.intern_tag(&Tag::parse("pulled:tag").unwrap()).unwrap();
        db.add_mapping(file_id, shared, local).unwrap();
        db.add_mapping(file_id, shared, pulled).unwrap();
        db.add_mapping(file_id, only_local, local).unwrap();
        db.add_mapping(file_id, only_pulled, pulled).unwrap();

        let merged = db.display_tags_of(file_id, ReadScope::Merged).unwrap();
        let by_text = |s: &str| {
            merged
                .iter()
                .find(|t| t.tag.to_string() == s)
                .map(|t| t.presence)
        };
        assert_eq!(by_text("shared:tag"), Some(TagPresence::Both));
        assert_eq!(by_text("local:tag"), Some(TagPresence::Local));
        assert_eq!(by_text("pulled:tag"), Some(TagPresence::Pulled));

        // LocalOnly hides the pulled-only tag and downgrades shared to Local.
        let local_only = db.display_tags_of(file_id, ReadScope::LocalOnly).unwrap();
        assert!(local_only.iter().all(|t| t.tag.to_string() != "pulled:tag"));
        assert_eq!(
            local_only
                .iter()
                .find(|t| t.tag.to_string() == "shared:tag")
                .map(|t| t.presence),
            Some(TagPresence::Local)
        );
    }

    /// Insert a file, return its id. (Local helper for search tests.)
    fn insert_named(db: &Db, content: &[u8], name: &str) -> i64 {
        db.insert_file(&rec(content, name), 1).unwrap();
        db.file_id_by_path(std::path::Path::new(name))
            .unwrap()
            .unwrap()
    }

    fn tag_file(db: &Db, file_id: i64, svc: i64, tag: &str) {
        let id = db.intern_tag(&Tag::parse(tag).unwrap()).unwrap();
        db.add_mapping(file_id, id, svc).unwrap();
    }

    /// The set of result hashes (hex) for a query, for order-independent asserts.
    fn result_hashes(db: &Db, q: &Query) -> std::collections::BTreeSet<String> {
        db.search(q, ReadScope::Merged, Expansion::Expanded)
            .unwrap()
            .iter()
            .map(|f| f.hash.to_string())
            .collect()
    }

    #[test]
    fn tag_id_is_read_only_lookup() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.tag_id(&Tag::parse("nope").unwrap()).unwrap(), None);
        let id = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        assert_eq!(
            db.tag_id(&Tag::parse("character:samus").unwrap()).unwrap(),
            Some(id)
        );
        // Looking up an absent tag did not create a row.
        let n: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn search_applies_siblings_and_parents() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        let b = insert_named(&db, b"b", "b.png");

        // a is raw-tagged with the alias `samus`; b with `creator:nintendo`.
        tag_file(&db, a, svc, "samus");
        tag_file(&db, b, svc, "creator:nintendo");

        // samus -> character:samus aran -> series:metroid
        let bad = db.tag_id(&Tag::parse("samus").unwrap()).unwrap().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus aran").unwrap())
            .unwrap();
        let parent = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        db.add_sibling(bad, ideal, svc).unwrap();
        db.add_parent(ideal, parent, svc).unwrap();

        let a_hash = db
            .search(
                &Query {
                    predicates: vec![Predicate::Tag(
                        Tag::parse("series:metroid").unwrap(),
                        MatchMode::Expanded,
                    )],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(a_hash.len(), 1);
        assert_eq!(
            a_hash[0].path.file_name().unwrap().to_str().unwrap(),
            "a.png"
        );

        // Searching the alias finds the same file as the canonical.
        assert_eq!(
            result_hashes(
                &db,
                &Query {
                    predicates: vec![Predicate::Tag(
                        Tag::parse("samus").unwrap(),
                        MatchMode::Expanded
                    )]
                }
            ),
            result_hashes(
                &db,
                &Query {
                    predicates: vec![Predicate::Tag(
                        Tag::parse("character:samus aran").unwrap(),
                        MatchMode::Expanded
                    )]
                }
            ),
        );
    }

    #[test]
    fn search_raw_bypasses_sibling_and_parent_expansion() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"raw", "raw.png");

        // f is literally tagged with the alias `samus` only.
        tag_file(&db, f, svc, "samus");

        // samus -> character:samus aran (sibling), character:samus aran -> series:metroid (parent)
        let bad = db.tag_id(&Tag::parse("samus").unwrap()).unwrap().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus aran").unwrap())
            .unwrap();
        let parent = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        db.add_sibling(bad, ideal, svc).unwrap();
        db.add_parent(ideal, parent, svc).unwrap();

        let q = |t: &str| Query {
            predicates: vec![Predicate::Tag(Tag::parse(t).unwrap(), MatchMode::Expanded)],
        };

        // Expanded: the canonical tag and the implied parent both find f.
        assert_eq!(
            db.search(
                &q("character:samus aran"),
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap()
            .len(),
            1,
            "expanded search resolves the alias to its canonical"
        );
        assert_eq!(
            db.search(&q("series:metroid"), ReadScope::Merged, Expansion::Expanded,)
                .unwrap()
                .len(),
            1,
            "expanded search applies the parent implication"
        );

        // Raw: only the literal alias matches; canonical and parent do not.
        assert!(
            db.search(
                &q("character:samus aran"),
                ReadScope::Merged,
                Expansion::Raw,
            )
            .unwrap()
            .is_empty(),
            "raw search does not follow the sibling chain"
        );
        assert!(
            db.search(&q("series:metroid"), ReadScope::Merged, Expansion::Raw,)
                .unwrap()
                .is_empty(),
            "raw search does not apply parent implication"
        );
        assert_eq!(
            db.search(&q("samus"), ReadScope::Merged, Expansion::Raw)
                .unwrap()
                .len(),
            1,
            "raw search matches the literal tag"
        );
    }

    #[test]
    fn per_term_exact_matches_literally_while_rest_expands() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let lit = insert_named(&db, b"lit", "lit.png");
        let alias = insert_named(&db, b"alias", "alias.png");
        tag_file(&db, lit, svc, "character:samus"); // literal canonical
        tag_file(&db, alias, svc, "samus"); // literal alias

        // sibling: samus -> character:samus
        let bad = db.tag_id(&Tag::parse("samus").unwrap()).unwrap().unwrap();
        let ideal = db
            .tag_id(&Tag::parse("character:samus").unwrap())
            .unwrap()
            .unwrap();
        db.add_sibling(bad, ideal, svc).unwrap();

        let expanded = naiad_core::parse_query(&["character:samus".to_string()]).unwrap();
        let exact = naiad_core::parse_query(&["=character:samus".to_string()]).unwrap();

        // Expanded finds both the literal canonical and the alias-tagged file.
        assert_eq!(
            db.search(&expanded, ReadScope::Merged, Expansion::Expanded,)
                .unwrap()
                .len(),
            2,
            "expanded matches the canonical and, via the sibling, the alias file"
        );
        // Exact finds only the literally character:samus-tagged file.
        assert_eq!(
            db.search(&exact, ReadScope::Merged, Expansion::Expanded)
                .unwrap()
                .len(),
            1,
            "exact matches only the literally-tagged canonical file"
        );
    }

    #[test]
    fn mixed_query_exact_term_is_literal_other_term_expands() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"f", "f.png");
        tag_file(&db, f, svc, "character:samus"); // child only

        // parent: character:samus -> series:metroid
        let child = db
            .tag_id(&Tag::parse("character:samus").unwrap())
            .unwrap()
            .unwrap();
        let parent = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        db.add_parent(child, parent, svc).unwrap();

        // `=character:samus series:metroid`: 1st literal (f has it), 2nd expanded
        // (f matches series:metroid via the parent edge). Both AND-true -> f.
        let q = naiad_core::parse_query(&[
            "=character:samus".to_string(),
            "series:metroid".to_string(),
        ])
        .unwrap();
        assert_eq!(
            db.search(&q, ReadScope::Merged, Expansion::Expanded)
                .unwrap()
                .len(),
            1,
            "exact child term and expanded parent term both match f"
        );

        // Sanity: `=series:metroid` alone is literal, and f is not literally
        // tagged it (only via the parent), so exact matches nothing.
        let q2 = naiad_core::parse_query(&["=series:metroid".to_string()]).unwrap();
        assert!(
            db.search(&q2, ReadScope::Merged, Expansion::Expanded)
                .unwrap()
                .is_empty(),
            "exact series:metroid finds no literally-tagged file"
        );
    }

    #[test]
    fn search_and_or_not() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        let b = insert_named(&db, b"b", "b.png");
        tag_file(&db, a, svc, "x");
        tag_file(&db, a, svc, "y");
        tag_file(&db, b, svc, "y");

        let tag = |t: &str| Predicate::Tag(Tag::parse(t).unwrap(), MatchMode::Expanded);

        // AND: only files with both x and y -> a.
        let r = db
            .search(
                &Query {
                    predicates: vec![tag("x"), tag("y")],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "a.png");

        // OR: x or z -> a (z matches nothing).
        let r = db
            .search(
                &Query {
                    predicates: vec![Predicate::Or(vec![
                        (Tag::parse("x").unwrap(), MatchMode::Expanded),
                        (Tag::parse("z").unwrap(), MatchMode::Expanded),
                    ])],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "a.png");

        // NOT: y AND NOT x -> b.
        let r = db
            .search(
                &Query {
                    predicates: vec![
                        tag("y"),
                        Predicate::Not(Tag::parse("x").unwrap(), MatchMode::Expanded),
                    ],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "b.png");

        // Only-negative: NOT x -> b (all files minus those with x).
        let r = db
            .search(
                &Query {
                    predicates: vec![Predicate::Not(
                        Tag::parse("x").unwrap(),
                        MatchMode::Expanded,
                    )],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "b.png");

        // Absent tag in a positive AND -> no results.
        let r = db
            .search(
                &Query {
                    predicates: vec![tag("x"), tag("absent")],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert!(r.is_empty());
    }

    #[test]
    fn search_empty_query_returns_all_files() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        let _b = insert_named(&db, b"b", "b.png");
        tag_file(&db, a, svc, "x");
        // No predicates -> the universe seed, with no negations to subtract.
        let r = db
            .search(&Query::default(), ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn read_path_excludes_fully_missing_files() {
        let db = Db::open_in_memory().unwrap();
        let _a = insert_named(&db, b"keep", "keep.png");
        let _b = insert_named(&db, b"gone", "gone.png");

        // Hide gone.png's only location.
        assert_eq!(db.mark_missing_path(Path::new("gone.png")).unwrap(), 1);

        // list_files (the empty-gallery path) drops the all-missing file.
        let listed = db.list_files().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].hash, hash_bytes(b"keep"));

        // The empty-query search path (listings_for) drops it too.
        let r = db
            .search(&Query::default(), ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].hash, hash_bytes(b"keep"));
    }

    #[test]
    fn search_combines_relations_with_negation() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        let b = insert_named(&db, b"b", "b.png");
        // Both files tagged with the alias `samus`; b additionally `meta:wip`.
        tag_file(&db, a, svc, "samus");
        tag_file(&db, b, svc, "samus");
        tag_file(&db, b, svc, "meta:wip");

        // samus -> character:samus aran -> series:metroid
        let bad = db.tag_id(&Tag::parse("samus").unwrap()).unwrap().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus aran").unwrap())
            .unwrap();
        let parent = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        db.add_sibling(bad, ideal, svc).unwrap();
        db.add_parent(ideal, parent, svc).unwrap();

        // series:metroid matches both (via sibling+parent expansion); NOT meta:wip
        // removes b -> only a remains.
        let r = db
            .search(
                &Query {
                    predicates: vec![
                        Predicate::Tag(Tag::parse("series:metroid").unwrap(), MatchMode::Expanded),
                        Predicate::Not(Tag::parse("meta:wip").unwrap(), MatchMode::Expanded),
                    ],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "a.png");
    }

    #[test]
    fn wildcard_namespace_is_relation_aware() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        let b = insert_named(&db, b"b", "b.png");
        tag_file(&db, a, svc, "samus"); // alias
        tag_file(&db, b, svc, "creator:nintendo");
        // samus -> character:samus aran
        let bad = db.tag_id(&Tag::parse("samus").unwrap()).unwrap().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus aran").unwrap())
            .unwrap();
        db.add_sibling(bad, ideal, svc).unwrap();

        // character:* matches a (effective character tag via the alias), not b.
        let r = db
            .search(
                &Query {
                    predicates: vec![Predicate::Wild(
                        TagPattern::NamespaceAny {
                            namespace: "character".into(),
                        },
                        MatchMode::Expanded,
                    )],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "a.png");
    }

    #[test]
    fn wildcard_namespace_follows_parents() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        tag_file(&db, a, svc, "costume:zero suit"); // raw child tag
        // costume:zero suit -> character:samus aran (parent/implication)
        let child = db
            .tag_id(&Tag::parse("costume:zero suit").unwrap())
            .unwrap()
            .unwrap();
        let parent = db
            .intern_tag(&Tag::parse("character:samus aran").unwrap())
            .unwrap();
        db.add_parent(child, parent, svc).unwrap();

        let r = db
            .search(
                &Query {
                    predicates: vec![Predicate::Wild(
                        TagPattern::NamespaceAny {
                            namespace: "character".into(),
                        },
                        MatchMode::Expanded,
                    )],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn wildcard_excludes_cross_namespace_alias() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let e = insert_named(&db, b"e", "e.png");
        tag_file(&db, e, svc, "character:link"); // raw, but a bad alias
        // character:link -> creator:nintendo : its ideal is NOT a character tag.
        let bad = db
            .tag_id(&Tag::parse("character:link").unwrap())
            .unwrap()
            .unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("creator:nintendo").unwrap())
            .unwrap();
        db.add_sibling(bad, ideal, svc).unwrap();

        // character:* must NOT match e (its effective tag is creator:nintendo).
        let r = db
            .search(
                &Query {
                    predicates: vec![Predicate::Wild(
                        TagPattern::NamespaceAny {
                            namespace: "character".into(),
                        },
                        MatchMode::Expanded,
                    )],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert!(r.is_empty());
    }

    #[test]
    fn wildcard_prefix_escapes_underscore() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        let b = insert_named(&db, b"b", "b.png");
        tag_file(&db, a, svc, "blue_sky"); // matches prefix "blue_"
        tag_file(&db, b, svc, "bluex"); // must NOT match (underscore is literal)

        let r = db
            .search(
                &Query {
                    predicates: vec![Predicate::Wild(
                        TagPattern::AnyNamespaceGlob {
                            glob: "blue_*".into(),
                        },
                        MatchMode::Expanded,
                    )],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "a.png");
    }

    #[test]
    fn wildcard_matches_leading_and_interior() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        let b = insert_named(&db, b"b", "b.png");
        let c = insert_named(&db, b"c", "c.png");
        tag_file(&db, a, svc, "samus aran"); // matches *aran and sam*ran
        tag_file(&db, b, svc, "dark samus"); // matches *samus
        tag_file(&db, c, svc, "metroid"); // matches neither

        let names = |pat: TagPattern| -> Vec<String> {
            let mut v = db
                .search(
                    &Query {
                        predicates: vec![Predicate::Wild(pat, MatchMode::Expanded)],
                    },
                    ReadScope::Merged,
                    Expansion::Expanded,
                )
                .unwrap()
                .into_iter()
                .map(|f| f.path.file_name().unwrap().to_str().unwrap().to_string())
                .collect::<Vec<_>>();
            v.sort();
            v
        };

        // Leading wildcard: every subtag ending in "samus".
        assert_eq!(
            names(TagPattern::AnyNamespaceGlob {
                glob: "*samus".into()
            }),
            vec!["b.png"]
        );
        // Interior wildcard.
        assert_eq!(
            names(TagPattern::AnyNamespaceGlob {
                glob: "sam*ran".into()
            }),
            vec!["a.png"]
        );
        // Surrounding wildcards: any subtag containing "samus".
        assert_eq!(
            names(TagPattern::AnyNamespaceGlob {
                glob: "*samus*".into()
            }),
            vec!["a.png", "b.png"]
        );
    }

    #[test]
    fn wildcard_combines_with_negation() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        let b = insert_named(&db, b"b", "b.png");
        tag_file(&db, a, svc, "character:samus");
        tag_file(&db, b, svc, "character:link");
        tag_file(&db, b, svc, "meta:wip");

        // character:* AND NOT meta:wip -> a only.
        let r = db
            .search(
                &Query {
                    predicates: vec![
                        Predicate::Wild(
                            TagPattern::NamespaceAny {
                                namespace: "character".into(),
                            },
                            MatchMode::Expanded,
                        ),
                        Predicate::Not(Tag::parse("meta:wip").unwrap(), MatchMode::Expanded),
                    ],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "a.png");

        // NotWild: NOT character:* -> both files have character tags -> empty.
        let none = db
            .search(
                &Query {
                    predicates: vec![Predicate::NotWild(
                        TagPattern::NamespaceAny {
                            namespace: "character".into(),
                        },
                        MatchMode::Expanded,
                    )],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert!(none.is_empty());
    }

    #[test]
    fn wildcard_matching_no_tags_is_empty() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        tag_file(&db, a, svc, "character:samus");
        let r = db
            .search(
                &Query {
                    predicates: vec![Predicate::Wild(
                        TagPattern::NamespaceAny {
                            namespace: "nonexistent".into(),
                        },
                        MatchMode::Expanded,
                    )],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert!(r.is_empty());
    }

    /// Set intrinsic metadata columns on a file row directly (tests only).
    fn set_meta(
        db: &Db,
        file_id: i64,
        mime: Option<&str>,
        width: Option<i64>,
        height: Option<i64>,
        duration_ms: Option<i64>,
    ) {
        db.conn
            .execute(
                "UPDATE files SET mime = ?1, width = ?2, height = ?3, duration_ms = ?4
                 WHERE id = ?5",
                params![mime, width, height, duration_ms, file_id],
            )
            .unwrap();
    }

    /// Set `files.imported_at` and the file's location `created_at`/`mtime`
    /// columns directly (tests only, #283 slice 2). Assumes `file_id` has a
    /// single location, as `insert_named` produces.
    fn set_dates(
        db: &Db,
        file_id: i64,
        imported_at: i64,
        created_at: Option<i64>,
        mtime: Option<i64>,
    ) {
        db.conn
            .execute(
                "UPDATE files SET imported_at = ?1 WHERE id = ?2",
                params![imported_at, file_id],
            )
            .unwrap();
        db.conn
            .execute(
                "UPDATE file_locations SET created_at = ?1, mtime = ?2 WHERE file_id = ?3",
                params![created_at, mtime, file_id],
            )
            .unwrap();
    }

    #[test]
    fn system_numeric_comparisons() {
        let db = Db::open_in_memory().unwrap();
        // rec(content,name).size == content.len(): a = 5 bytes, b = 11 bytes.
        let a = insert_named(&db, b"alpha", "a.png");
        let b = insert_named(&db, b"beta-bytes!", "b.png");
        set_meta(&db, a, Some("image/png"), Some(100), Some(50), Some(0));
        set_meta(&db, b, Some("image/gif"), Some(4000), Some(2000), Some(0));

        let names = |body: &str| {
            let q = Query {
                predicates: vec![Predicate::System(SystemPredicate::parse(body).unwrap())],
            };
            let mut v: Vec<String> = db
                .search(&q, ReadScope::Merged, Expansion::Expanded)
                .unwrap()
                .iter()
                .map(|f| f.path.file_name().unwrap().to_str().unwrap().to_string())
                .collect();
            v.sort();
            v
        };

        assert_eq!(names("size>5"), vec!["b.png"]); // 11 > 5, 5 !> 5
        assert_eq!(names("size>=5"), vec!["a.png", "b.png"]);
        assert_eq!(names("size<11"), vec!["a.png"]);
        assert_eq!(names("size=5"), vec!["a.png"]);
        assert_eq!(names("width>1000"), vec!["b.png"]);
        assert_eq!(names("height<=50"), vec!["a.png"]);
    }

    #[test]
    fn system_filetype_matches_exact_mime() {
        let db = Db::open_in_memory().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        let b = insert_named(&db, b"b", "b.gif");
        set_meta(&db, a, Some("image/png"), None, None, None);
        set_meta(&db, b, Some("image/gif"), None, None, None);

        let q = Query {
            predicates: vec![Predicate::System(
                SystemPredicate::parse("type=image/png").unwrap(),
            )],
        };
        let r = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "a.png");
    }

    /// Helper: set of basenames from search results (order-independent).
    fn basenames(results: &[FileListing]) -> std::collections::BTreeSet<String> {
        results
            .iter()
            .map(|f| f.path.file_name().unwrap().to_str().unwrap().to_owned())
            .collect()
    }

    // --- category form of system:type= (#288) --------------------------------

    #[test]
    fn filetype_category_image_excludes_gif() {
        let db = Db::open_in_memory().unwrap();
        let png = insert_named(&db, b"png", "a.png");
        let gif = insert_named(&db, b"gif", "b.gif");
        let webp = insert_named(&db, b"webp", "c.webp");
        let jpeg = insert_named(&db, b"jpeg", "d.jpg");
        set_meta(&db, png, Some("image/png"), None, None, None);
        set_meta(&db, gif, Some("image/gif"), None, None, None);
        set_meta(&db, webp, Some("image/webp"), None, None, None);
        set_meta(&db, jpeg, Some("image/jpeg"), None, None, None);

        let q = Query {
            predicates: vec![Predicate::System(
                SystemPredicate::parse("type=image").unwrap(),
            )],
        };
        let r = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        let names = basenames(&r);
        assert!(names.contains("a.png"), "png must be in image");
        assert!(names.contains("c.webp"), "webp must be in image");
        assert!(names.contains("d.jpg"), "jpeg must be in image");
        assert!(
            !names.contains("b.gif"),
            "gif must NOT be in image category"
        );
    }

    #[test]
    fn filetype_category_animation_is_gif_only() {
        let db = Db::open_in_memory().unwrap();
        let png = insert_named(&db, b"png", "a.png");
        let gif = insert_named(&db, b"gif", "b.gif");
        let webp = insert_named(&db, b"webp", "c.webp");
        set_meta(&db, png, Some("image/png"), None, None, None);
        set_meta(&db, gif, Some("image/gif"), None, None, None);
        set_meta(&db, webp, Some("image/webp"), None, None, None);

        let q = Query {
            predicates: vec![Predicate::System(
                SystemPredicate::parse("type=animation").unwrap(),
            )],
        };
        let r = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        let names = basenames(&r);
        assert_eq!(names.len(), 1, "animation should match only gif");
        assert!(names.contains("b.gif"), "gif must be in animation");
    }

    #[test]
    fn filetype_category_video_is_empty_without_video_files() {
        let db = Db::open_in_memory().unwrap();
        let png = insert_named(&db, b"png", "a.png");
        let gif = insert_named(&db, b"gif", "b.gif");
        set_meta(&db, png, Some("image/png"), None, None, None);
        set_meta(&db, gif, Some("image/gif"), None, None, None);

        let q = Query {
            predicates: vec![Predicate::System(
                SystemPredicate::parse("type=video").unwrap(),
            )],
        };
        let r = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert!(
            r.is_empty(),
            "video category should be empty with no video files"
        );
    }

    // --- search_count == search().len() contract (#288 fix 1) ----------------

    /// `search_count` must equal `search().len()` even for `system:name=` glob
    /// queries (which use a Rust post-filter not captured by build_id_set_at).
    #[test]
    fn search_count_equals_search_len_for_name_glob_query() {
        let db = Db::open_in_memory().unwrap();
        let png = insert_named(&db, b"a_content", "a.png");
        let gif = insert_named(&db, b"b_content", "b.gif");
        set_meta(&db, png, Some("image/png"), None, None, None);
        set_meta(&db, gif, Some("image/gif"), None, None, None);

        let q = naiad_core::parse_query(&naiad_core::tokenize("system:name=*.png")).unwrap();
        let count = db
            .search_count(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        let len = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap()
            .len() as u64;
        assert_eq!(
            count, len,
            "search_count must equal search().len() for name-glob query"
        );
        assert_eq!(count, 1, "only a.png matches *.png");
    }

    #[test]
    fn system_null_column_excluded_by_compare_included_by_negation() {
        let db = Db::open_in_memory().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        let b = insert_named(&db, b"b", "b.png");
        // a has a width; b's width is NULL.
        set_meta(&db, a, Some("image/png"), Some(800), Some(600), None);
        set_meta(&db, b, Some("image/png"), None, None, None);

        // Comparison excludes the NULL-width file.
        let pos = Query {
            predicates: vec![Predicate::System(
                SystemPredicate::parse("width>0").unwrap(),
            )],
        };
        let r = db
            .search(&pos, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "a.png");

        // Negation re-includes it (all files minus those matching width>0) -> b.
        let neg = Query {
            predicates: vec![Predicate::NotSystem(
                SystemPredicate::parse("width>0").unwrap(),
            )],
        };
        let r = db
            .search(&neg, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "b.png");
    }

    #[test]
    fn system_intersects_with_tag_predicate() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = insert_named(&db, b"alpha", "a.png"); // 5 bytes
        let b = insert_named(&db, b"beta-bytes!", "b.png"); // 11 bytes
        set_meta(&db, a, Some("image/png"), None, None, None);
        set_meta(&db, b, Some("image/png"), None, None, None);
        tag_file(&db, a, svc, "character:samus");
        tag_file(&db, b, svc, "character:samus");

        // character:samus AND size > 5 -> only b.
        let q = Query {
            predicates: vec![
                Predicate::Tag(Tag::parse("character:samus").unwrap(), MatchMode::Expanded),
                Predicate::System(SystemPredicate::parse("size>5").unwrap()),
            ],
        };
        let r = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path.file_name().unwrap().to_str().unwrap(), "b.png");
    }

    #[test]
    fn system_matching_nothing_is_empty() {
        let db = Db::open_in_memory().unwrap();
        let a = insert_named(&db, b"a", "a.png");
        set_meta(&db, a, Some("image/png"), Some(10), Some(10), None);
        let q = Query {
            predicates: vec![Predicate::System(
                SystemPredicate::parse("width>99999").unwrap(),
            )],
        };
        assert!(
            db.search(&q, ReadScope::Merged, Expansion::Expanded)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn list_siblings_and_parents_return_tag_pairs() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let bad = db.intern_tag(&Tag::parse("samus").unwrap()).unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus aran").unwrap())
            .unwrap();
        let parent = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        db.add_sibling(bad, ideal, svc).unwrap();
        db.add_parent(ideal, parent, svc).unwrap();

        let sibs = db.list_siblings(svc).unwrap();
        assert_eq!(sibs.len(), 1);
        assert_eq!(sibs[0].0.to_string(), "samus");
        assert_eq!(sibs[0].1.to_string(), "character:samus aran");

        let pars = db.list_parents(svc).unwrap();
        assert_eq!(pars.len(), 1);
        assert_eq!(pars[0].0.to_string(), "character:samus aran");
        assert_eq!(pars[0].1.to_string(), "series:metroid");
    }

    #[test]
    fn included_services_orders_by_priority_then_id() {
        let db = Db::open_in_memory().unwrap();
        let a = db.add_shared_service("a", "http://a/", None).unwrap(); // prio 0
        let b = db.add_shared_service("b", "http://b/", None).unwrap(); // prio 0
        db.set_service_priority(b, 500).unwrap();
        let local = db.local_service_id().unwrap(); // prio 1000

        // Merged: priority DESC, id ASC -> [local(1000), b(500), a(0)]
        assert_eq!(
            db.included_services(ReadScope::Merged).unwrap(),
            vec![local, b, a]
        );
        // LocalOnly: just the seeded local service (no second local service added yet).
        assert_eq!(
            db.included_services(ReadScope::LocalOnly).unwrap(),
            vec![local]
        );

        // Add a second local service (prio 0); LocalOnly must include both.
        let second = db.add_local_service("Hydrus: imported tags", None).unwrap();
        // seeded (prio 1000) first, second (prio 0) after, ordered prio DESC, id ASC.
        assert_eq!(
            db.included_services(ReadScope::LocalOnly).unwrap(),
            vec![local, second]
        );
    }

    /// Helper: parse a single-term query, panicking on parse error.
    fn q(tag: &str) -> naiad_core::Query {
        naiad_core::parse_query(&[tag.to_string()]).unwrap()
    }

    #[test]
    fn local_only_includes_all_local_services() {
        let db = Db::open_in_memory().unwrap();
        let first = db.local_service_id().unwrap(); // seeded, prio 1000
        let second = db.add_local_service("Hydrus: imported tags", None).unwrap(); // prio 0
        let shared = db.add_shared_service("s", "http://s/", None).unwrap();
        assert_eq!(
            db.included_services(ReadScope::LocalOnly).unwrap(),
            vec![first, second]
        );
        assert!(
            db.included_services(ReadScope::Merged)
                .unwrap()
                .contains(&shared)
        );
    }

    #[test]
    fn local_only_search_finds_tags_on_second_local_service() {
        let db = Db::open_in_memory().unwrap();
        let hydrus = db.add_local_service("Hydrus: imported tags", None).unwrap();
        let f = insert_named(&db, b"h1", "h1.png");
        tag_file(&db, f, hydrus, "series:kantai collection");
        let got = db
            .search(
                &q("series:kantai collection"),
                ReadScope::LocalOnly,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn local_service_is_included_in_merged_scope() {
        let db = Db::open_in_memory().unwrap();
        let hydrus = db.add_local_service("Hydrus: imported tags", None).unwrap();
        let f = insert_named(&db, b"h2", "h2.png");
        tag_file(&db, f, hydrus, "male");
        let got = db
            .search(&q("male"), ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn merged_sibling_edges_higher_priority_wins_lower_fills_gaps() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let pulled = db.add_shared_service("p", "http://p/", None).unwrap();
        db.set_service_priority(pulled, 10).unwrap(); // local (1000) still higher

        let a = db.intern_tag(&Tag::parse("a").unwrap()).unwrap();
        let b = db.intern_tag(&Tag::parse("b").unwrap()).unwrap();
        let c = db.intern_tag(&Tag::parse("c").unwrap()).unwrap();
        let d = db.intern_tag(&Tag::parse("d").unwrap()).unwrap();
        let e = db.intern_tag(&Tag::parse("e").unwrap()).unwrap();

        // Conflict on `a`: local a->b, pulled a->c. Local wins.
        db.add_sibling(a, b, local).unwrap();
        db.add_sibling(a, c, pulled).unwrap();
        // Gap: only pulled defines d->e. Pulled fills it.
        db.add_sibling(d, e, pulled).unwrap();

        let services = db.included_services(ReadScope::Merged).unwrap();
        let merged = db.merged_sibling_edges(&services).unwrap();
        assert_eq!(merged.get(&a), Some(&b)); // local won
        assert_eq!(merged.get(&d), Some(&e)); // pulled filled the gap
    }

    #[test]
    fn merged_parent_edges_unions_across_services() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let pulled = db.add_shared_service("p", "http://p/", None).unwrap();

        let child = db.intern_tag(&Tag::parse("child").unwrap()).unwrap();
        let p1 = db.intern_tag(&Tag::parse("p1").unwrap()).unwrap();
        let p2 = db.intern_tag(&Tag::parse("p2").unwrap()).unwrap();

        db.add_parent(child, p1, local).unwrap();
        db.add_parent(child, p2, pulled).unwrap();

        let services = db.included_services(ReadScope::Merged).unwrap();
        let merged = db.merged_parent_edges(&services).unwrap();
        let mut got = merged.get(&child).cloned().unwrap_or_default();
        got.sort_unstable();
        assert_eq!(got, vec![p1, p2]); // union of both services' parents
    }

    #[test]
    fn file_ids_with_any_tag_spans_multiple_services() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let pulled = db.add_shared_service("p", "http://p/", None).unwrap();

        // One file, tagged only on the pulled service.
        let r = rec(b"aa", "aa.png");
        db.insert_file(&r, 1).unwrap();
        let file_id = db.file_id_by_hash(&r.hash).unwrap().unwrap();
        let t = db.intern_tag(&Tag::parse("only:pulled").unwrap()).unwrap();
        db.add_mapping(file_id, t, pulled).unwrap();

        let mut tags = BTreeSet::new();
        tags.insert(t);
        let blocks = db.block_matcher().unwrap();
        // Local-only slice: not found.
        assert!(
            db.file_ids_with_any_tag(&tags, &[local], &blocks, None)
                .unwrap()
                .is_empty()
        );
        // Merged slice: found.
        assert!(
            db.file_ids_with_any_tag(&tags, &[local, pulled], &blocks, None)
                .unwrap()
                .contains(&file_id)
        );
    }

    #[test]
    fn new_shared_service_defaults_to_zero_priority_and_is_settable() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .add_shared_service("repo-a", "http://example/", None)
            .unwrap();
        assert_eq!(db.service_priority(id).unwrap(), 0);
        db.set_service_priority(id, 50).unwrap();
        assert_eq!(db.service_priority(id).unwrap(), 50);
        // Local seeded high.
        let local = db.local_service_id().unwrap();
        assert_eq!(db.service_priority(local).unwrap(), 1000);
        // Unknown service id must return an error, not silently succeed.
        assert!(
            db.set_service_priority(999_999, 5).is_err(),
            "setting priority on a nonexistent service id must fail"
        );
    }

    #[test]
    fn block_rules_suppress_pulled_tags_but_exempt_local() {
        use naiad_core::Tag;

        let db = Db::open_in_memory().unwrap();
        let local_svc = db.local_service_id().unwrap();
        let file_id = insert_named(&db, b"a", "a.png");
        let hash = db.file_hash(file_id).unwrap().unwrap();

        // A pulled shared service asserts `meme:bad` (author AAA..) and `keep:ok`.
        let pulled = db.add_shared_service("ptr", "http://x", None).unwrap();
        db.merge_pulled_mappings(
            pulled,
            &[(
                hash,
                vec![
                    Tag::parse("meme:bad").unwrap(),
                    Tag::parse("keep:ok").unwrap(),
                ],
            )],
        )
        .unwrap();

        let q = |t: &str| Query {
            predicates: vec![Predicate::Tag(Tag::parse(t).unwrap(), MatchMode::Expanded)],
        };

        // Baseline: both pulled tags show and both match search.
        let shown = db.display_tags_of(file_id, ReadScope::Merged).unwrap();
        assert_eq!(shown.len(), 2);
        assert_eq!(
            db.search(&q("meme:bad"), ReadScope::Merged, Expansion::Expanded,)
                .unwrap()
                .len(),
            1
        );

        // Block the exact tag: it vanishes from display AND search.
        let rule = db.add_block_rule(BlockKind::Tag, "meme:bad", None).unwrap();
        let shown = db.display_tags_of(file_id, ReadScope::Merged).unwrap();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].tag, Tag::parse("keep:ok").unwrap());
        assert!(
            db.search(&q("meme:bad"), ReadScope::Merged, Expansion::Expanded,)
                .unwrap()
                .is_empty()
        );

        // Removing the rule restores visibility.
        db.remove_block_rule(rule).unwrap();
        assert_eq!(
            db.display_tags_of(file_id, ReadScope::Merged)
                .unwrap()
                .len(),
            2
        );

        // Pattern block hides by namespace glob.
        db.add_block_rule(BlockKind::TagPattern, "meme:*", None)
            .unwrap();
        assert!(
            db.search(&q("meme:bad"), ReadScope::Merged, Expansion::Expanded,)
                .unwrap()
                .is_empty()
        );

        // Local-exempt: the same tag applied locally is NOT suppressed by the pattern block.
        tag_file(&db, file_id, local_svc, "meme:bad");
        let shown = db.display_tags_of(file_id, ReadScope::Merged).unwrap();
        assert!(
            shown
                .iter()
                .any(|t| t.tag == Tag::parse("meme:bad").unwrap())
        );
        assert_eq!(
            db.search(&q("meme:bad"), ReadScope::Merged, Expansion::Expanded,)
                .unwrap()
                .len(),
            1,
            "local mapping still matches despite the tag/pattern block"
        );
    }

    #[test]
    fn block_rules_add_list_remove_and_are_idempotent() {
        let db = Db::open_in_memory().unwrap();

        let tag_id = db.add_block_rule(BlockKind::Tag, "Meme:Bad", None).unwrap();
        // Adding the same rule (after normalization) is idempotent: same id.
        let again = db
            .add_block_rule(BlockKind::Tag, "meme:bad", Some("dupe"))
            .unwrap();
        assert_eq!(tag_id, again);

        // Non-canonical input for TagPattern: 'Spam:*' should canonicalize to 'spam:*'.
        let pat_id = db
            .add_block_rule(BlockKind::TagPattern, "Spam:*", None)
            .unwrap();
        // Adding the canonical form afterwards returns the SAME id (idempotent).
        let pat_id_again = db
            .add_block_rule(BlockKind::TagPattern, "spam:*", None)
            .unwrap();
        assert_eq!(pat_id, pat_id_again);

        let author_id = db
            .add_block_rule(BlockKind::Author, &"ab".repeat(32), Some("troll"))
            .unwrap();

        let rules = db.list_block_rules().unwrap();
        assert_eq!(rules.len(), 3);
        // Exact tag target is normalized to 'ns:subtag'.
        assert_eq!(rules[0].kind, BlockKind::Tag);
        assert_eq!(rules[0].target, "meme:bad");
        // TagPattern target is canonicalized (lowercased).
        assert_eq!(rules[1].kind, BlockKind::TagPattern);
        assert_eq!(rules[1].target, "spam:*");
        // Author target is lowercased hex.
        assert_eq!(rules[2].kind, BlockKind::Author);
        assert_eq!(rules[2].id, author_id);
        assert_eq!(rules[2].target, "ab".repeat(32));

        db.remove_block_rule(tag_id).unwrap();
        assert_eq!(db.list_block_rules().unwrap().len(), 2);

        // Removing a missing id errors.
        assert!(db.remove_block_rule(9999).is_err());

        // Invalid targets are rejected.
        assert!(
            db.add_block_rule(BlockKind::Author, "nothex", None)
                .is_err()
        );
        assert!(db.add_block_rule(BlockKind::Tag, "   ", None).is_err());
    }

    #[test]
    fn search_finds_pulled_tags_and_applies_pulled_siblings() {
        let db = Db::open_in_memory().unwrap();
        let _local = db.local_service_id().unwrap();
        let pulled = db.add_shared_service("p", "http://p/", None).unwrap();

        let r = rec(b"cc", "cc.png");
        db.insert_file(&r, 1).unwrap();
        let file_id = db.file_id_by_hash(&r.hash).unwrap().unwrap();

        // File is tagged char:samus only on the pulled service.
        let ideal = db.intern_tag(&Tag::parse("char:samus").unwrap()).unwrap();
        db.add_mapping(file_id, ideal, pulled).unwrap();
        // Pulled service aliases char:samus_aran -> char:samus.
        let bad = db
            .intern_tag(&Tag::parse("char:samus_aran").unwrap())
            .unwrap();
        db.add_sibling(bad, ideal, pulled).unwrap();

        // Merged: the pulled mapping + pulled sibling make it match.
        let merged = db
            .search(
                &Query {
                    predicates: vec![Predicate::Tag(
                        Tag::parse("char:samus_aran").unwrap(),
                        MatchMode::Expanded,
                    )],
                },
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(merged.len(), 1);

        // LocalOnly: pulled data invisible -> no match.
        let local_only = db
            .search(
                &Query {
                    predicates: vec![Predicate::Tag(
                        Tag::parse("char:samus_aran").unwrap(),
                        MatchMode::Expanded,
                    )],
                },
                ReadScope::LocalOnly,
                Expansion::Expanded,
            )
            .unwrap();
        assert!(local_only.is_empty());
    }

    // Helper: build a sibling DeltaEdgeInput.
    fn sib(from: &str, to: &str, author: &str, seq: u64, deleted: bool) -> DeltaEdgeInput {
        DeltaEdgeInput {
            kind: EdgeKind::Sibling,
            from: Tag::parse(from).unwrap(),
            to: Tag::parse(to).unwrap(),
            author: author.to_string(),
            deleted,
            seq,
        }
    }

    #[test]
    fn first_delta_pull_materializes_siblings_and_advances_cursor() {
        use naiad_core::Tag;
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://x", None).unwrap();
        let edges = vec![sib(
            "character:samus_aran",
            "character:samus",
            "aa",
            1,
            false,
        )];
        let stats = db.merge_relation_delta(svc, true, 1, &edges).unwrap();
        assert_eq!(stats.siblings, 1);
        assert_eq!(db.relation_cursor(svc).unwrap(), Some(1));
        assert!(db.last_relation_pull_at(svc).unwrap().is_some());
        let sibs = db.list_siblings(svc).unwrap();
        assert_eq!(sibs.len(), 1);
        assert_eq!(sibs[0].1, Tag::parse("character:samus").unwrap());
    }

    #[test]
    fn a_tombstone_removes_the_sibling_winner() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://x", None).unwrap();
        db.merge_relation_delta(svc, true, 1, &[sib("a:x", "a:y", "aa", 1, false)])
            .unwrap();
        let stats = db
            .merge_relation_delta(svc, false, 2, &[sib("a:x", "a:y", "aa", 2, true)])
            .unwrap();
        assert_eq!(stats.siblings, 0, "winner removed");
        assert_eq!(db.relation_cursor(svc).unwrap(), Some(2));
    }

    #[test]
    fn retracting_the_current_winner_promotes_the_next_smallest() {
        use naiad_core::Tag;
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://x", None).unwrap();
        db.merge_relation_delta(
            svc,
            true,
            2,
            &[
                sib("a:bad", "a:aaa", "aa", 1, false),
                sib("a:bad", "a:zzz", "bb", 2, false),
            ],
        )
        .unwrap();
        // current winner is a:aaa (smallest to). Retract it -> a:zzz promoted.
        db.merge_relation_delta(svc, false, 3, &[sib("a:bad", "a:aaa", "aa", 3, true)])
            .unwrap();
        let sibs = db.list_siblings(svc).unwrap();
        assert_eq!(sibs.len(), 1);
        assert_eq!(sibs[0].1, Tag::parse("a:zzz").unwrap());
    }

    #[test]
    fn full_reset_clears_stale_staging() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://x", None).unwrap();
        db.merge_relation_delta(svc, true, 5, &[sib("a:x", "a:y", "aa", 5, false)])
            .unwrap();
        let stats = db
            .merge_relation_delta(svc, true, 1, &[sib("a:p", "a:q", "aa", 1, false)])
            .unwrap();
        assert_eq!(stats.siblings, 1, "only the new edge survives");
        assert_eq!(db.relation_cursor(svc).unwrap(), Some(1));
    }

    #[test]
    fn parent_edges_add_then_tombstone_and_author_updates_to_min() {
        use naiad_core::Tag;
        let par = |from: &str, to: &str, author: &str, seq: u64, deleted: bool| DeltaEdgeInput {
            kind: EdgeKind::Parent,
            from: Tag::parse(from).unwrap(),
            to: Tag::parse(to).unwrap(),
            author: author.to_string(),
            deleted,
            seq,
        };
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://x", None).unwrap();

        // Add a parent edge → tag_parents has it.
        let stats = db
            .merge_relation_delta(svc, true, 1, &[par("a:child", "a:parent", "bb", 1, false)])
            .unwrap();
        assert_eq!(stats.parents, 1);
        let parents = db.list_parents(svc).unwrap();
        assert_eq!(parents.len(), 1);
        assert_eq!(
            parents[0],
            (
                Tag::parse("a:child").unwrap(),
                Tag::parse("a:parent").unwrap()
            )
        );

        // A second author for the same edge with a smaller author → MIN(author)
        // wins ("aa" < "bb"); the collapsed row's author updates in place.
        db.merge_relation_delta(svc, false, 2, &[par("a:child", "a:parent", "aa", 2, false)])
            .unwrap();
        assert_eq!(db.list_parents(svc).unwrap().len(), 1, "still one edge");

        // Tombstone both authors → the parent row disappears.
        let stats = db
            .merge_relation_delta(
                svc,
                false,
                4,
                &[
                    par("a:child", "a:parent", "aa", 3, true),
                    par("a:child", "a:parent", "bb", 4, true),
                ],
            )
            .unwrap();
        assert_eq!(stats.parents, 0, "no current author left → row removed");
        assert!(db.list_parents(svc).unwrap().is_empty());
    }

    #[test]
    fn app_setting_round_trips_internal_scalar() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.app_setting("ui.gallery_sort").unwrap(), None);

        db.set_app_setting("ui.gallery_sort", "name:asc").unwrap();
        assert_eq!(
            db.app_setting("ui.gallery_sort").unwrap().as_deref(),
            Some("name:asc")
        );

        db.set_app_setting("ui.gallery_sort", "size:desc").unwrap();
        assert_eq!(
            db.app_setting("ui.gallery_sort").unwrap().as_deref(),
            Some("size:desc")
        );
    }

    // ── (trust-floor tests deleted) ──────────────────────────────────────────

    #[test]
    fn local_service_can_be_created_and_is_distinct() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .add_local_service("Hydrus: public tag repository", None)
            .unwrap();
        assert!(id > 1, "distinct from the seeded local service id 1");
        assert!(
            db.add_local_service("Hydrus: public tag repository", None)
                .is_err()
        );
    }

    #[test]
    fn insert_file_persists_and_backfills_sha256() {
        use naiad_core::{FileRecord, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let marker = db.next_scan_marker().unwrap();
        let rec = FileRecord::new(hash_bytes(b"x"), "/a/x.png".into(), 1, None);
        db.insert_file(&rec, marker).unwrap(); // no sha256 yet
        let rec2 = rec.clone().with_sha256("ab".repeat(32));
        db.insert_file(&rec2, db.next_scan_marker().unwrap())
            .unwrap();
        let missing = db.files_missing_sha256().unwrap();
        assert!(missing.is_empty(), "sha256 was backfilled on rescan");
    }

    #[test]
    fn with_tx_commits_on_ok_and_rolls_back_on_err() {
        use naiad_core::{FileRecord, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let marker = db.next_scan_marker().unwrap();

        // Ok closure: writes inside the transaction are committed.
        db.with_tx(|db| {
            let rec = FileRecord::new(hash_bytes(b"kept"), "/kept.png".into(), 4, None);
            db.insert_file(&rec, marker)
        })
        .unwrap();
        assert_eq!(db.file_count().unwrap(), 1);

        // Err closure: writes made before the failure are rolled back.
        let res: Result<()> = db.with_tx(|db| {
            let rec = FileRecord::new(hash_bytes(b"gone"), "/gone.png".into(), 4, None);
            db.insert_file(&rec, marker)?;
            Err(Error::Sqlite(rusqlite::Error::QueryReturnedNoRows))
        });
        assert!(res.is_err());
        assert_eq!(db.file_count().unwrap(), 1, "failed tx must roll back");
    }

    #[test]
    fn stage_then_resolve_creates_mappings_for_known_files() {
        use naiad_core::{FileRecord, Tag, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_local_service("Hydrus: PTR", None).unwrap();
        let sha = "cd".repeat(32);
        let tag_id = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        db.stage_mapping(&sha, tag_id, svc, "current").unwrap();
        assert_eq!(
            db.resolve_staged_mappings(svc, "sha256").unwrap(),
            0,
            "no file yet"
        );
        let rec =
            FileRecord::new(hash_bytes(b"f"), "/f.png".into(), 1, None).with_sha256(sha.clone());
        db.insert_file(&rec, db.next_scan_marker().unwrap())
            .unwrap();
        assert_eq!(db.resolve_staged_mappings(svc, "sha256").unwrap(), 1);
        let file_id = db.file_id_by_hash(&hash_bytes(b"f")).unwrap().unwrap();
        assert_eq!(db.tags_of(file_id).unwrap().len(), 1);
        assert_eq!(db.resolve_staged_mappings(svc, "sha256").unwrap(), 0);
    }

    #[test]
    fn deleted_staged_tombstone_removes_mapping() {
        use naiad_core::{FileRecord, Tag, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_local_service("Hydrus: PTR", None).unwrap();
        let sha = "ef".repeat(32);
        let tag_id = db.intern_tag(&Tag::parse("messy").unwrap()).unwrap();
        let rec =
            FileRecord::new(hash_bytes(b"g"), "/g.png".into(), 1, None).with_sha256(sha.clone());
        db.insert_file(&rec, db.next_scan_marker().unwrap())
            .unwrap();
        db.stage_mapping(&sha, tag_id, svc, "current").unwrap();
        db.resolve_staged_mappings(svc, "sha256").unwrap();
        let file_id = db.file_id_by_hash(&hash_bytes(b"g")).unwrap().unwrap();
        assert_eq!(db.tags_of(file_id).unwrap().len(), 1);
        db.stage_mapping(&sha, tag_id, svc, "deleted").unwrap();
        db.resolve_staged_mappings(svc, "sha256").unwrap();
        assert_eq!(db.tags_of(file_id).unwrap().len(), 0);
    }

    #[test]
    fn library_sha256s_lists_present_files_with_sha() {
        use naiad_core::{FileRecord, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        // One file with a sha256, one without.
        let with = FileRecord::new(hash_bytes(b"a"), "/a.png".into(), 1, None)
            .with_sha256("11".repeat(32));
        let without = FileRecord::new(hash_bytes(b"b"), "/b.png".into(), 1, None);
        db.insert_file(&with, db.next_scan_marker().unwrap())
            .unwrap();
        db.insert_file(&without, db.next_scan_marker().unwrap())
            .unwrap();
        let shas = db.library_sha256s().unwrap();
        assert_eq!(shas, vec!["11".repeat(32)], "only the file with a sha256");
    }

    #[test]
    fn library_files_with_sha256_keeps_file_id() {
        use naiad_core::{FileRecord, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let with = FileRecord::new(hash_bytes(b"a"), "/a.png".into(), 1, None)
            .with_sha256("22".repeat(32));
        let without = FileRecord::new(hash_bytes(b"b"), "/b.png".into(), 1, None);
        db.insert_file(&with, db.next_scan_marker().unwrap())
            .unwrap();
        db.insert_file(&without, db.next_scan_marker().unwrap())
            .unwrap();
        let id = db.file_id_by_hash(&hash_bytes(b"a")).unwrap().unwrap();
        let rows = db.library_files_with_sha256().unwrap();
        assert_eq!(
            rows,
            vec![(id, "22".repeat(32))],
            "only the file with a sha"
        );
    }

    #[test]
    fn apply_mappings_batch_interns_and_dedups() {
        use naiad_core::{FileRecord, Tag, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let rec = FileRecord::new(hash_bytes(b"f"), "/f.png".into(), 1, None);
        db.insert_file(&rec, db.next_scan_marker().unwrap())
            .unwrap();
        let file_id = db.file_id_by_hash(&hash_bytes(b"f")).unwrap().unwrap();
        let svc = db.add_local_service("Hydrus: imported tags", None).unwrap();

        let items = vec![
            (file_id, Tag::parse("maid").unwrap()),
            (file_id, Tag::parse("character:samus").unwrap()),
        ];
        let applied = db.apply_mappings_batch(svc, &items).unwrap();
        assert_eq!(applied, 2, "two new mappings");

        // Re-applying the same batch is idempotent (no duplicates).
        let again = db.apply_mappings_batch(svc, &items).unwrap();
        assert_eq!(again, 0, "no new rows on re-apply");

        let tags = db.tags_of(file_id).unwrap();
        assert_eq!(tags.len(), 2, "file carries both tags");
    }

    #[test]
    fn open_readonly_sees_writer_commits_and_rejects_writes() {
        use naiad_core::{FileRecord, hash_bytes};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("naiad.db");

        let writer = Db::open(&path).unwrap();
        let rec = FileRecord::new(hash_bytes(b"r"), "/r.png".into(), 1, None);
        writer
            .insert_file(&rec, writer.next_scan_marker().unwrap())
            .unwrap();

        // A separate read-only connection sees the committed row...
        let reader = Db::open_readonly(&path).unwrap();
        assert_eq!(reader.list_files().unwrap().len(), 1);
        // ...and cannot mutate the DB.
        assert!(
            reader
                .insert_file(&rec, reader.next_scan_marker().unwrap_or(1))
                .is_err(),
            "read-only connection must reject writes"
        );
    }

    /// The writer must carry the #232 WAL-hygiene pragmas; `synchronous`
    /// reports 1 for NORMAL.
    #[test]
    fn writer_gets_wal_hygiene_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path().join("naiad.db")).unwrap();
        let jsl: i64 = db
            .conn
            .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
            .unwrap();
        assert_eq!(jsl, WAL_SIZE_LIMIT);
        let sync: i64 = db
            .conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 1, "synchronous must be NORMAL");
    }

    /// `checkpoint_wal` with no readers must fully checkpoint and truncate the
    /// WAL file to zero bytes (#232).
    #[test]
    fn checkpoint_wal_truncates_when_unpinned() {
        use naiad_core::{FileRecord, hash_bytes};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("naiad.db");
        let db = Db::open(&path).unwrap();
        let rec = FileRecord::new(hash_bytes(b"cp"), "/cp.png".into(), 1, None);
        db.insert_file(&rec, db.next_scan_marker().unwrap())
            .unwrap();

        let cp = db.checkpoint_wal().unwrap();
        assert!(!cp.busy, "no readers → checkpoint must complete");
        assert_eq!(
            cp.log_frames, cp.checkpointed_frames,
            "all frames must be copied back"
        );
        let wal_len = std::fs::metadata(dir.path().join("naiad.db-wal"))
            .map(|m| m.len())
            .unwrap_or(0);
        assert_eq!(wal_len, 0, "WAL must be truncated (got {wal_len} bytes)");
    }

    #[test]
    fn complete_tags_ranks_by_count_desc() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f1 = insert_named(&db, b"1", "1.png");
        let f2 = insert_named(&db, b"2", "2.png");
        let f3 = insert_named(&db, b"3", "3.png");
        for f in [f1, f2, f3] {
            tag_file(&db, f, svc, "character:samus_aran");
        }
        tag_file(&db, f1, svc, "character:samurai");
        let out = db
            .complete_tags("character:samu", 10, CompletionMode::Prefix)
            .unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].subtag, "samus_aran");
        assert_eq!(out[0].count, 3);
        assert_eq!(out[1].subtag, "samurai");
    }

    #[test]
    fn completion_count_cache_tracks_mapping_writes() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f1 = insert_named(&db, b"completion-count-1", "count1.png");
        let f2 = insert_named(&db, b"completion-count-2", "count2.png");
        let tag = Tag::parse("character:samus").unwrap();
        let tag_id = db.intern_tag(&tag).unwrap();

        db.add_mapping(f1, tag_id, svc).unwrap();
        db.add_mapping(f2, tag_id, svc).unwrap();
        db.add_mapping(f2, tag_id, svc).unwrap();
        let count: i64 = db
            .conn
            .query_row(
                "SELECT current_count FROM tag_completion_counts WHERE tag_id = ?1",
                params![tag_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2, "idempotent inserts count current mappings once");

        db.remove_mapping(f1, tag_id, svc).unwrap();
        let count: i64 = db
            .conn
            .query_row(
                "SELECT current_count FROM tag_completion_counts WHERE tag_id = ?1",
                params![tag_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "removing a current mapping decrements the cache");

        db.remove_mapping(f2, tag_id, svc).unwrap();
        let remaining: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM tag_completion_counts WHERE tag_id = ?1",
                params![tag_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "zero-count tags are removed from the cache");
    }

    #[test]
    fn completion_count_cache_tracks_authoritative_repo_replaces() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://repo", None).unwrap();
        let owned = hash_bytes(b"completion-repo-owned");
        db.insert_file(
            &FileRecord::new(owned, "/repo-owned.png".into(), 1, None),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        let tag = Tag::parse("character:samus").unwrap();

        db.merge_pulled_mappings(svc, &[(owned, vec![tag.clone()])])
            .unwrap();
        let tag_id = db.tag_id(&tag).unwrap().unwrap();
        let count: i64 = db
            .conn
            .query_row(
                "SELECT current_count FROM tag_completion_counts WHERE tag_id = ?1",
                params![tag_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        db.merge_pulled_mappings(svc, &[] as &[(_, Vec<Tag>)])
            .unwrap();
        let remaining: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM tag_completion_counts WHERE tag_id = ?1",
                params![tag_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            remaining, 0,
            "authoritative replacement removes stale completion counts"
        );
    }

    #[test]
    fn complete_tags_bare_token_matches_subtag_across_namespaces() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"1", "1.png");
        tag_file(&db, f, svc, "character:samus_aran");
        tag_file(&db, f, svc, "samus_amiibo"); // unnamespaced
        let out = db
            .complete_tags("samu", 10, CompletionMode::Prefix)
            .unwrap();
        let subs: Vec<&str> = out.iter().map(|t| t.subtag.as_str()).collect();
        assert!(subs.contains(&"samus_aran"));
        assert!(subs.contains(&"samus_amiibo"));
    }

    /// Regression for #71: the unnamespaced completion branch must resolve via an
    /// index, never a full scan of the ~1M-row `tags` table. The 0012 BINARY index
    /// couldn't serve `subtag LIKE ?` (LIKE is case-insensitive → needs NOCASE);
    /// the resulting `SCAN` cost ~86s cold and froze the tag lane. Assert the query
    /// plan uses the NOCASE index and does not scan `tags`.
    #[test]
    fn complete_tags_unnamespaced_uses_index_not_scan() {
        let db = Db::open_in_memory().unwrap();
        let plan: Vec<String> = db
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT t.namespace, t.subtag, c.current_count
                 FROM tags t
                 JOIN tag_completion_counts c ON c.tag_id = t.id
                 WHERE t.subtag LIKE ?1 ESCAPE '\\'
                 ORDER BY c.current_count DESC, t.namespace ASC, t.subtag ASC
                 LIMIT ?2",
            )
            .unwrap()
            .query_map(params!["samu%", 10i64], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap();
        let joined = plan.join(" | ");
        assert!(
            joined.contains("idx_tags_subtag_nocase"),
            "expected NOCASE index range scan, got plan: {joined}"
        );
        assert!(
            !plan.iter().any(|s| s.contains("SCAN t")),
            "unnamespaced completion still full-scans tags: {joined}"
        );
    }

    /// Regression for #76: startup warmup must sequentially walk the same
    /// NOCASE index used by bare-prefix completion plus the two tables it probes.
    /// Otherwise a new prefix still faults untouched pages on first use.
    #[test]
    fn completion_warmup_walks_index_and_count_rows() {
        let db = Db::open_in_memory().unwrap();
        let explain = |sql: &str| -> String {
            db.conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<String>>>()
                .unwrap()
                .join(" | ")
        };
        let index_plan = explain(
            "SELECT COALESCE(SUM(length(subtag)), 0)
             FROM tags INDEXED BY idx_tags_subtag_nocase",
        );
        assert!(
            index_plan.contains("SCAN tags USING COVERING INDEX idx_tags_subtag_nocase"),
            "warmup must walk the completion index: {index_plan}"
        );
        let tags_plan = explain(
            "SELECT COALESCE(SUM(length(namespace)), 0)
             FROM tags NOT INDEXED",
        );
        assert!(
            tags_plan.contains("SCAN tags"),
            "warmup must walk tags table pages: {tags_plan}"
        );
        let counts_plan = explain(
            "SELECT COALESCE(SUM(current_count), 0)
             FROM tag_completion_counts NOT INDEXED",
        );
        assert!(
            counts_plan.contains("SCAN tag_completion_counts"),
            "warmup must walk completion-count pages: {counts_plan}"
        );
    }

    #[test]
    fn interrupt_handle_stops_a_running_statement() {
        let db = Db::open_in_memory().unwrap();
        let interrupt = db.interrupt_handle();
        let worker = std::thread::spawn(move || {
            db.conn.query_row(
                "WITH RECURSIVE count(x) AS (
                     VALUES(0)
                     UNION ALL
                     SELECT x + 1 FROM count WHERE x < 1000000000
                 )
                 SELECT sum(x) FROM count",
                [],
                |row| row.get::<_, i64>(0),
            )
        });

        // Interrupt repeatedly so the test is race-free even if the worker has
        // not entered sqlite3_step by the first call.
        while !worker.is_finished() {
            interrupt.interrupt();
            std::thread::sleep(Duration::from_millis(1));
        }
        let err = worker
            .join()
            .expect("query worker panicked")
            .expect_err("long-running statement was not interrupted");
        assert_eq!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
    }

    #[test]
    fn query_cancellation_is_effective_before_statement_start() {
        let db = Db::open_in_memory().unwrap();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let progress_cancelled = Arc::clone(&cancelled);
        let result = db.with_query_cancellation(
            move || progress_cancelled.load(std::sync::atomic::Ordering::Acquire),
            |db| {
                db.conn.query_row(
                    "WITH RECURSIVE count(x) AS (
                         VALUES(0)
                         UNION ALL
                         SELECT x + 1 FROM count WHERE x < 1000000000
                     )
                     SELECT sum(x) FROM count",
                    [],
                    |row| row.get::<_, i64>(0),
                )
            },
        );
        let err = result.expect_err("pre-statement cancellation was ignored");
        assert_eq!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        assert_eq!(
            db.conn
                .query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn query_cancellation_remains_effective_between_statements() {
        let db = Db::open_in_memory().unwrap();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let progress_cancelled = Arc::clone(&cancelled);
        let result = db.with_query_cancellation(
            move || progress_cancelled.load(std::sync::atomic::Ordering::Acquire),
            |db| {
                db.conn
                    .query_row("SELECT 1", [], |row| row.get::<_, i64>(0))?;
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                db.conn.query_row(
                    "WITH RECURSIVE count(x) AS (
                         VALUES(0)
                         UNION ALL
                         SELECT x + 1 FROM count WHERE x < 1000000000
                     )
                     SELECT sum(x) FROM count",
                    [],
                    |row| row.get::<_, i64>(0),
                )
            },
        );
        let err = result.expect_err("between-statement cancellation was ignored");
        assert_eq!(
            err.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
    }

    #[test]
    fn complete_tags_substring_matches_interior_prefix_does_not() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"1", "1.png");
        tag_file(&db, f, svc, "samus");
        assert!(
            db.complete_tags("amu", 10, CompletionMode::Prefix)
                .unwrap()
                .is_empty()
        );
        let sub = db
            .complete_tags("amu", 10, CompletionMode::Substring)
            .unwrap();
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].subtag, "samus");
    }

    #[test]
    fn complete_tags_escapes_like_metachars_in_token() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"1", "1.png");
        tag_file(&db, f, svc, "samus_aran");
        tag_file(&db, f, svc, "samusxaran"); // would match if `_` were a wildcard
        let out = db
            .complete_tags("samus_a", 10, CompletionMode::Prefix)
            .unwrap();
        let subs: Vec<&str> = out.iter().map(|t| t.subtag.as_str()).collect();
        assert!(subs.contains(&"samus_aran"));
        assert!(!subs.contains(&"samusxaran"));
    }

    #[test]
    fn complete_tags_empty_token_is_empty() {
        let db = Db::open_in_memory().unwrap();
        assert!(
            db.complete_tags("", 10, CompletionMode::Prefix)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn complete_tags_quoted_fragment_matches_spaced_subtag() {
        // #49: typing an opening quote must not kill autocomplete. `"some`
        // should surface the spaced tag `some tag` (quote is a delimiter, not a
        // literal), mirroring how search's tokenize() strips quotes.
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"1", "1.png");
        tag_file(&db, f, svc, "some tag");
        tag_file(&db, f, svc, "some other tag");
        let out = db
            .complete_tags("\"some", 10, CompletionMode::Prefix)
            .unwrap();
        let subs: Vec<&str> = out.iter().map(|t| t.subtag.as_str()).collect();
        assert!(subs.contains(&"some tag"), "got {subs:?}");
        assert!(subs.contains(&"some other tag"), "got {subs:?}");
    }

    #[test]
    fn complete_tags_quoted_namespaced_fragment_resolves_namespace() {
        // #49: `creator:"some` keeps the namespace and matches the spaced subtag.
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"1", "1.png");
        tag_file(&db, f, svc, "creator:some body");
        tag_file(&db, f, svc, "character:some body"); // different namespace — excluded
        let out = db
            .complete_tags("creator:\"some", 10, CompletionMode::Prefix)
            .unwrap();
        assert_eq!(out.len(), 1, "got {out:?}");
        assert_eq!(out[0].namespace, "creator");
        assert_eq!(out[0].subtag, "some body");
    }

    #[test]
    fn complete_tags_bare_quote_is_empty() {
        // A lone quote has no inner text → no suggestions (not an error).
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"1", "1.png");
        tag_file(&db, f, svc, "some tag");
        assert!(
            db.complete_tags("\"", 10, CompletionMode::Prefix)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn complete_namespaces_quoted_prefix_resolves() {
        // #49: `"creat` should still rank the `creator` namespace.
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"1", "1.png");
        tag_file(&db, f, svc, "creator:foo");
        let out = db.complete_namespaces("\"creat", 10).unwrap();
        let names: Vec<&str> = out.iter().map(|n| n.namespace.as_str()).collect();
        assert!(names.contains(&"creator"), "got {names:?}");
    }

    #[test]
    fn complete_namespaces_ranks_and_excludes_unnamespaced() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"1", "1.png");
        tag_file(&db, f, svc, "artist:foo");
        tag_file(&db, f, svc, "artist:bar");
        tag_file(&db, f, svc, "art:thing");
        tag_file(&db, f, svc, "general_tag"); // unnamespaced — must not appear
        let out = db.complete_namespaces("art", 10).unwrap();
        let names: Vec<&str> = out.iter().map(|n| n.namespace.as_str()).collect();
        assert_eq!(names, vec!["artist", "art"]); // artist: 2 tags, art: 1
        assert!(!names.contains(&""));
    }

    #[test]
    fn complete_namespaces_ignores_relation_only_tags() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"1", "1.png");
        tag_file(&db, f, svc, "artist:foo");
        // Interned but never mapped — a relation-import dictionary entry.
        db.intern_tag(&Tag::parse("artist:ghost").unwrap()).unwrap();
        db.intern_tag(&Tag::parse("photoset:only-in-dictionary").unwrap())
            .unwrap();

        let out = db.complete_namespaces("", 10).unwrap();
        let artist = out.iter().find(|n| n.namespace == "artist").unwrap();
        assert_eq!(artist.tag_count, 1, "unmapped artist:ghost must not count");
        assert!(
            !out.iter().any(|n| n.namespace == "photoset"),
            "namespace with zero mapped tags must not appear"
        );
    }

    // ── TagCache + batch methods ─────────────────────────────────────────────

    #[test]
    fn intern_tag_cached_returns_same_id_and_inserts_once() {
        let db = Db::open_in_memory().unwrap();
        let tag = Tag::parse("character:samus").unwrap();
        let cache = TagCache::new();
        let mut pending = TagCache::new();

        let id1 = db.intern_tag_cached(&tag, &cache, &mut pending).unwrap();

        // COUNT before second call — should stay at 1.
        let count_before: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
            .unwrap();

        let id2 = db.intern_tag_cached(&tag, &cache, &mut pending).unwrap();

        let count_after: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
            .unwrap();

        assert_eq!(id1, id2, "cache hit must return the same id");
        assert_eq!(count_before, 1, "one tags row after first intern");
        assert_eq!(count_after, count_before, "no second INSERT on cache hit");
    }

    #[test]
    fn failed_batch_rolls_back_without_polluting_tag_cache() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_local_service("rollback-svc", None).unwrap();
        let mut cache = TagCache::new();

        // Make the staged_mappings insert fail after the tag has been interned.
        db.conn
            .execute_batch(
                "CREATE TRIGGER boom BEFORE INSERT ON staged_mappings
                 BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .unwrap();

        let items: Vec<(String, Tag, &str)> = vec![(
            "aa".repeat(32),
            Tag::parse("character:samus").unwrap(),
            "current",
        )];
        db.stage_mappings_batch(svc, &items, &mut cache)
            .unwrap_err();

        let tags_count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tags_count, 0, "interned tag row rolled back");
        assert!(
            cache.0.is_empty(),
            "cache must not hold ids from a rolled-back transaction"
        );

        // The same cache stays usable once the failure is cleared.
        db.conn.execute_batch("DROP TRIGGER boom").unwrap();
        let n = db.stage_mappings_batch(svc, &items, &mut cache).unwrap();
        assert_eq!(n, 1);
        assert_eq!(cache.0.len(), 1, "committed intern lands in the cache");
    }

    #[test]
    fn stage_mappings_batch_upserts_and_last_status_wins() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_local_service("batch-svc", None).unwrap();
        let sha = "aa".repeat(32);
        let tag = Tag::parse("character:samus").unwrap();
        let mut cache = TagCache::new();

        // Two entries for the same key; the second (deleted) must win.
        let items: Vec<(String, Tag, &str)> = vec![
            (sha.clone(), tag.clone(), "current"),
            (sha.clone(), tag.clone(), "deleted"),
        ];
        let n = db.stage_mappings_batch(svc, &items, &mut cache).unwrap();
        assert_eq!(n, 2, "returns items.len(), not rows changed");

        let status: String = db
            .conn
            .query_row(
                "SELECT status FROM staged_mappings WHERE sha256 = ?1",
                params![sha],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "deleted", "later status wins within the batch");
    }

    #[test]
    fn stage_mappings_batch_count_matches_items() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_local_service("batch-svc2", None).unwrap();
        let mut cache = TagCache::new();

        let items: Vec<(String, Tag, &str)> = (0u8..5)
            .map(|i| {
                (
                    format!("{:0>64}", i),
                    Tag::parse(&format!("tag:item{i}")).unwrap(),
                    "current",
                )
            })
            .collect();
        let n = db.stage_mappings_batch(svc, &items, &mut cache).unwrap();
        assert_eq!(n, 5, "count equals number of items submitted");
    }

    #[test]
    fn add_siblings_batch_replaces_prior_ideal() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let bad = Tag::parse("samus").unwrap();
        let ideal1 = Tag::parse("character:samus").unwrap();
        let ideal2 = Tag::parse("character:samus aran").unwrap();
        let mut cache = TagCache::new();

        let n1 = db
            .add_siblings_batch(svc, &[(bad.clone(), ideal1)], &mut cache)
            .unwrap();
        assert_eq!(n1, 1, "first alias applied");

        let n2 = db
            .add_siblings_batch(svc, &[(bad.clone(), ideal2.clone())], &mut cache)
            .unwrap();
        assert_eq!(n2, 1, "re-alias applied");

        let bad_id = db.intern_tag(&bad).unwrap();
        let ideal2_id = db.intern_tag(&ideal2).unwrap();
        let edges = db.load_sibling_edges(svc).unwrap();
        assert_eq!(edges.len(), 1, "still only one edge");
        assert_eq!(
            edges.get(&bad_id),
            Some(&ideal2_id),
            "re-alias replaced the prior ideal"
        );
    }

    #[test]
    fn add_parents_batch_is_idempotent() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let child = Tag::parse("character:samus aran").unwrap();
        let parent = Tag::parse("series:metroid").unwrap();
        let mut cache = TagCache::new();

        let n1 = db
            .add_parents_batch(svc, &[(child.clone(), parent.clone())], &mut cache)
            .unwrap();
        assert_eq!(n1, 1, "first application counted");

        let n2 = db
            .add_parents_batch(svc, &[(child.clone(), parent.clone())], &mut cache)
            .unwrap();
        assert_eq!(n2, 1, "idempotent re-application still counted");

        let child_id = db.intern_tag(&child).unwrap();
        let edges = db.load_parent_edges(svc).unwrap();
        assert_eq!(
            edges.get(&child_id).unwrap().len(),
            1,
            "no duplicate edge stored"
        );
    }

    #[test]
    fn batch_self_relations_skipped_and_not_counted() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let t = Tag::parse("self:same").unwrap();
        let other = Tag::parse("other:tag").unwrap();
        let mut cache = TagCache::new();

        // First item is a self-sibling (skipped); second is valid (counted).
        let sibs = db
            .add_siblings_batch(
                svc,
                &[(t.clone(), t.clone()), (t.clone(), other.clone())],
                &mut cache,
            )
            .unwrap();
        assert_eq!(sibs, 1, "self-sibling skipped, valid sibling counted");

        // First item is a self-parent (skipped); second is valid (counted).
        let pars = db
            .add_parents_batch(
                svc,
                &[(t.clone(), t.clone()), (other.clone(), t.clone())],
                &mut cache,
            )
            .unwrap();
        assert_eq!(pars, 1, "self-parent skipped, valid parent counted");
    }

    #[test]
    fn set_sha256_batch_updates_all_rows_and_returns_count() {
        use naiad_core::FileRecord;
        let db = Db::open_in_memory().unwrap();
        let recs = [
            FileRecord::new(hash_bytes(b"a"), "/a.png".into(), 1, None),
            FileRecord::new(hash_bytes(b"b"), "/b.png".into(), 1, None),
        ];
        for r in &recs {
            db.insert_file(r, db.next_scan_marker().unwrap()).unwrap();
        }
        let id_a = db.file_id_by_hash(&hash_bytes(b"a")).unwrap().unwrap();
        let id_b = db.file_id_by_hash(&hash_bytes(b"b")).unwrap().unwrap();

        let sha_a = "aa".repeat(32);
        let sha_b = "bb".repeat(32);
        let n = db
            .set_sha256_batch(&[(id_a, sha_a.clone()), (id_b, sha_b.clone())])
            .unwrap();
        assert_eq!(n, 2, "returns items.len()");

        let got_a: String = db
            .conn
            .query_row(
                "SELECT sha256 FROM files WHERE id = ?1",
                params![id_a],
                |r| r.get(0),
            )
            .unwrap();
        let got_b: String = db
            .conn
            .query_row(
                "SELECT sha256 FROM files WHERE id = ?1",
                params![id_b],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(got_a, sha_a, "sha256 written for file a");
        assert_eq!(got_b, sha_b, "sha256 written for file b");
    }

    #[test]
    fn relation_graph_version_bumps_on_relation_writes_only() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let a = db.intern_tag(&Tag::parse("a").unwrap()).unwrap();
        let b = db.intern_tag(&Tag::parse("b").unwrap()).unwrap();

        let v0 = db.relation_graph_version().unwrap();
        db.add_sibling(a, b, local).unwrap();
        let v1 = db.relation_graph_version().unwrap();
        assert!(v1 > v0, "sibling write must bump");

        db.add_parent(a, b, local).unwrap();
        let v2 = db.relation_graph_version().unwrap();
        assert!(v2 > v1, "parent write must bump");

        let shared = db.add_shared_service("s", "http://s/", None).unwrap();
        let v3 = db.relation_graph_version().unwrap();
        assert!(v3 > v2, "service write must bump");

        db.set_service_priority(shared, 42).unwrap();
        let v4 = db.relation_graph_version().unwrap();
        assert!(v4 > v3, "priority change must bump");

        // Local mapping must bump (any write bumps now that author column is gone).
        let f = insert_named(&db, b"x", "x.png");
        tag_file(&db, f, local, "c");
        let v5 = db.relation_graph_version().unwrap();
        assert!(
            v5 > v4,
            "local mapping write must bump relation_graph_version"
        );

        // block_rules write must bump.
        db.add_block_rule(
            BlockKind::Author,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            None,
        )
        .unwrap();
        let v6 = db.relation_graph_version().unwrap();
        assert!(v6 > v5, "block_rule write must bump");
    }

    /// A syntactically valid 64-hex-char author, for tests that exercise
    /// `BlockKind::Author` rules (which validate the hex format) alongside
    /// matching authored mappings.
    #[allow(dead_code)]
    const AUTH1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn relation_graph_is_reused_until_invalidated() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        // Add a shared service so that `included_services` returns at least 2
        // entries — otherwise `services[..1]` would equal `services` and the
        // service-set-change assertion below would be vacuous.
        db.add_shared_service("peer", "http://peer/", None).unwrap();
        let a = db.intern_tag(&Tag::parse("a").unwrap()).unwrap();
        let b = db.intern_tag(&Tag::parse("b").unwrap()).unwrap();
        db.add_sibling(a, b, local).unwrap();

        let services = db.included_services(ReadScope::Merged).unwrap();
        assert!(services.len() >= 2, "need >=2 services for the subset test");
        let g1 = db.relation_graph(&services).unwrap();
        let g2 = db.relation_graph(&services).unwrap();
        assert!(Arc::ptr_eq(&g1, &g2), "no writes -> cached Arc reused");

        let c = db.intern_tag(&Tag::parse("c").unwrap()).unwrap();
        db.add_sibling(c, b, local).unwrap();
        let g3 = db.relation_graph(&services).unwrap();
        assert!(!Arc::ptr_eq(&g2, &g3), "sibling write -> rebuilt");
        assert_eq!(g3.siblings().get(&c), Some(&b));

        let g4 = db.relation_graph(&services[..1]).unwrap();
        assert!(!Arc::ptr_eq(&g3, &g4), "different service set -> rebuilt");
    }

    #[test]
    fn shared_cache_builds_relation_graph_once_across_connections() {
        // Two read-only connections sharing one cache must return the SAME
        // `Arc<RelationGraph>` — the ~600MB cold build happens once, not per
        // connection (#70).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("naiad.db");
        let writer = Db::open(&path).unwrap();
        let a = writer.intern_tag(&Tag::parse("a").unwrap()).unwrap();
        let b = writer.intern_tag(&Tag::parse("b").unwrap()).unwrap();
        writer
            .add_sibling(a, b, writer.local_service_id().unwrap())
            .unwrap();
        drop(writer);

        let cache = Db::new_relation_cache();
        let conn1 = Db::open_readonly_with_cache(&path, cache.clone()).unwrap();
        let conn2 = Db::open_readonly_with_cache(&path, cache).unwrap();
        let services = conn1.included_services(ReadScope::Merged).unwrap();

        let g1 = conn1.relation_graph(&services).unwrap();
        let g2 = conn2.relation_graph(&services).unwrap();
        assert!(
            Arc::ptr_eq(&g1, &g2),
            "shared cache -> graph built once, both connections reuse it"
        );
        assert_eq!(g1.siblings().get(&a), Some(&b));

        // A connection with its OWN cache rebuilds independently.
        let lonely = Db::open_readonly(&path).unwrap();
        let g3 = lonely.relation_graph(&services).unwrap();
        assert!(
            !Arc::ptr_eq(&g1, &g3),
            "separate cache -> independent build"
        );
    }

    #[test]
    fn shared_cache_keeps_distinct_service_scopes_resident() {
        // A `LocalOnly` detail read must not evict the warmed `Merged` graph
        // from the shared cache: toggling scopes should reuse both built graphs,
        // not re-trigger the ~600MB cold rebuild the change eliminates (#70).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("naiad.db");
        let writer = Db::open(&path).unwrap();
        let local = writer.local_service_id().unwrap();
        writer
            .add_shared_service("peer", "http://peer/", None)
            .unwrap();
        let a = writer.intern_tag(&Tag::parse("a").unwrap()).unwrap();
        let b = writer.intern_tag(&Tag::parse("b").unwrap()).unwrap();
        writer.add_sibling(a, b, local).unwrap();
        drop(writer);

        let cache = Db::new_relation_cache();
        let pool = Db::open_readonly_with_cache(&path, cache.clone()).unwrap();
        let lane = Db::open_readonly_with_cache(&path, cache).unwrap();

        let merged = pool.included_services(ReadScope::Merged).unwrap();
        let local_only = pool.included_services(ReadScope::LocalOnly).unwrap();
        assert_ne!(
            merged, local_only,
            "need distinct service scopes for the coexistence test"
        );

        let m1 = pool.relation_graph(&merged).unwrap();
        // A local-only read on the tag lane builds a second graph...
        let _l = lane.relation_graph(&local_only).unwrap();
        // ...which must NOT have evicted the merged graph.
        let m2 = pool.relation_graph(&merged).unwrap();
        assert!(
            Arc::ptr_eq(&m1, &m2),
            "merged graph survives a local-only build -> no cross-scope thrash"
        );
    }

    // ── relation rebuild status (mid-session rebuild visibility) ─────────────

    #[test]
    fn relation_rebuild_status_is_idle_before_and_after_a_build() {
        let db = Db::open_in_memory().unwrap();
        let services = db.included_services(ReadScope::Merged).unwrap();
        let handle = db.relation_cache_handle();
        let before = handle.rebuild_status();
        assert_eq!(before.phase, RelationRebuildPhase::Idle);
        assert!(before.elapsed.is_none());

        let _g = db.relation_graph(&services).unwrap();
        let after = handle.rebuild_status();
        assert_eq!(after.phase, RelationRebuildPhase::Idle);
        assert!(
            after.elapsed.is_none(),
            "a finished build leaves no elapsed"
        );
    }

    #[test]
    fn relation_rebuild_guard_reports_phases_and_resets_on_drop() {
        let cache = Db::new_relation_cache();
        assert_eq!(cache.rebuild_status().phase, RelationRebuildPhase::Idle);
        {
            let guard = RelationRebuildGuard::begin(&cache);
            let s = cache.rebuild_status();
            assert_eq!(s.phase, RelationRebuildPhase::Graph);
            assert!(s.elapsed.is_some(), "an in-flight rebuild reports elapsed");
            guard.completion();
            assert_eq!(
                cache.rebuild_status().phase,
                RelationRebuildPhase::Completion
            );
            // Dropped mid-build — the error path — must still reset.
        }
        let s = cache.rebuild_status();
        assert_eq!(s.phase, RelationRebuildPhase::Idle);
        assert!(s.elapsed.is_none());
    }

    #[test]
    fn tag_namespace_counts_track_completion_membership() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let f = insert_named(&db, b"n", "n.png");
        let reimu = db
            .intern_tag(&Tag::parse("character:reimu").unwrap())
            .unwrap();
        let marisa = db
            .intern_tag(&Tag::parse("character:marisa").unwrap())
            .unwrap();

        // No mappings yet -> namespace absent.
        assert!(db.complete_namespaces("char", 10).unwrap().is_empty());

        // Two current mappings in the same namespace -> count 2.
        db.add_mapping(f, reimu, local).unwrap();
        db.add_mapping(f, marisa, local).unwrap();
        let out = db.complete_namespaces("char", 10).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].namespace, "character");
        assert_eq!(out[0].tag_count, 2);

        // Remove one tag -> its completion row leaves -> count drops to 1.
        db.remove_mapping(f, marisa, local).unwrap();
        assert_eq!(db.complete_namespaces("char", 10).unwrap()[0].tag_count, 1);

        // Remove the last -> namespace row is deleted entirely.
        db.remove_mapping(f, reimu, local).unwrap();
        assert!(db.complete_namespaces("char", 10).unwrap().is_empty());
    }

    // ── mapping_tool ────────────────────────────────────────────────────────

    // ── rejection store helpers ───────────────────────────────────────────────

    /// Open a fresh in-memory database. Convenience alias used by rejection tests.
    fn test_db() -> Db {
        Db::open_in_memory().unwrap()
    }

    /// Seed one shared service + one file + one pulled mapping.
    /// Returns `(service_id, file_id, tag_id)`.
    fn seed_shared_mapping(db: &Db, repo_name: &str, tag_str: &str) -> (i64, i64, i64) {
        let svc = db
            .add_shared_service(repo_name, &format!("http://{repo_name}"), None)
            .unwrap();
        let hash = naiad_core::hash_bytes(repo_name.as_bytes());
        db.insert_file(
            &naiad_core::FileRecord::new(hash, format!("/lib/{repo_name}.png").into(), 1, None),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        let file = db.file_id_by_hash(&hash).unwrap().unwrap();
        let tag = Tag::parse(tag_str).unwrap();
        let tag_id = db.intern_tag(&tag).unwrap();
        db.merge_pulled_mappings(svc, &[(hash, vec![tag])]).unwrap();
        (svc, file, tag_id)
    }

    // ── rejection store tests ─────────────────────────────────────────────────

    #[test]
    fn rejection_round_trips_idempotently_and_undoes() {
        let db = test_db();
        let (svc, file, tag) = seed_shared_mapping(&db, "repo", "series:metroid");

        assert!(db.list_rejections(None).unwrap().is_empty());
        db.add_rejection(svc, file, tag, None).unwrap();
        db.add_rejection(svc, file, tag, None).unwrap(); // re-reject is a no-op
        let rs = db.list_rejections(None).unwrap();
        assert_eq!(rs.len(), 1);
        assert_eq!(
            (rs[0].service_id, rs[0].file_id, rs[0].tag_id),
            (svc, file, tag)
        );

        let m = db.reject_matcher().unwrap();
        assert!(m.is_rejected(svc, file, tag));
        assert!(!m.is_rejected(svc, file, tag + 1));

        db.remove_rejection(svc, file, tag).unwrap();
        db.remove_rejection(svc, file, tag).unwrap(); // undo is idempotent
        assert!(db.list_rejections(None).unwrap().is_empty());
        assert!(!db.reject_matcher().unwrap().is_rejected(svc, file, tag));
    }

    // ── rejection filter tests (Task 2) ──────────────────────────────────────

    /// Get the blake3 hash of an already-inserted file.
    fn file_hash_of(db: &Db, file_id: i64) -> Hash {
        db.file_hash(file_id).unwrap().unwrap()
    }

    /// Resolve `tag_id` to its `"namespace:subtag"` string.
    #[allow(dead_code)]
    fn tag_of(db: &Db, tag_id: i64) -> String {
        db.conn
            .query_row(
                "SELECT namespace || ':' || subtag FROM tags WHERE id = ?1",
                params![tag_id],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
    }

    /// True iff `display_tags_detailed` (the primary detailed-tags fn) includes `tag_str`.
    fn detailed_has(db: &Db, file_id: i64, tag_str: &str) -> bool {
        db.display_tags_detailed(file_id, ReadScope::Merged)
            .unwrap()
            .iter()
            .any(|td| td.tag.to_string() == tag_str)
    }

    /// True iff `display_tags_of` (the second detail fn) includes `tag_str`.
    fn detailed2_has(db: &Db, file_id: i64, tag_str: &str) -> bool {
        db.display_tags_of(file_id, ReadScope::Merged)
            .unwrap()
            .iter()
            .any(|t| t.tag.to_string() == tag_str)
    }

    /// True iff effective (expanded) search finds the file with `hash` via `tag_str`.
    fn search_matches(db: &Db, tag_str: &str, hash: &Hash) -> bool {
        let q = Query {
            predicates: vec![Predicate::Tag(
                Tag::parse(tag_str).unwrap(),
                MatchMode::Expanded,
            )],
        };
        db.search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap()
            .iter()
            .any(|fl| &fl.hash == hash)
    }

    /// True iff `tags_of` (raw listing, no matchers) includes `tag_str`.
    fn raw_has(db: &Db, file_id: i64, tag_str: &str) -> bool {
        db.tags_of(file_id)
            .unwrap()
            .iter()
            .any(|t| t.to_string() == tag_str)
    }

    /// True iff raw (non-expanded) search finds the file with `hash` via `tag_str`.
    fn raw_search_matches(db: &Db, tag_str: &str, hash: &Hash) -> bool {
        let q = Query {
            predicates: vec![Predicate::Tag(
                Tag::parse(tag_str).unwrap(),
                MatchMode::Expanded,
            )],
        };
        db.search(&q, ReadScope::Merged, Expansion::Raw)
            .unwrap()
            .iter()
            .any(|fl| &fl.hash == hash)
    }

    /// `display_tags_detailed` surfaces the shared service name(s) for pulled tags
    /// and an empty services list for purely local tags. Regression test for the
    /// post-pivot ghost-reject flow that depends on this field.
    #[test]
    fn display_tags_detailed_services_field_regression() {
        let db = test_db();

        // Pulled tag: service "ptr" carries "char:samus" for the file.
        let (_svc, file_id, _tag_id) = seed_shared_mapping(&db, "ptr", "char:samus");
        let detailed = db
            .display_tags_detailed(file_id, ReadScope::Merged)
            .unwrap();
        let entry = detailed
            .iter()
            .find(|td| td.tag.to_string() == "char:samus")
            .expect("char:samus must be in detailed list");
        assert_eq!(entry.presence, TagPresence::Pulled);
        assert_eq!(
            entry.services,
            vec!["ptr".to_string()],
            "pulled tag must carry its shared service name"
        );

        // Local tag: add via local service — services must be empty.
        let local_svc = db.local_service_ids().unwrap().into_iter().next().unwrap();
        let local_tag = Tag::parse("char:ridley").unwrap();
        let local_tag_id = db.intern_tag(&local_tag).unwrap();
        db.add_mapping(file_id, local_tag_id, local_svc).unwrap();
        let detailed2 = db
            .display_tags_detailed(file_id, ReadScope::Merged)
            .unwrap();
        let local_entry = detailed2
            .iter()
            .find(|td| td.tag.to_string() == "char:ridley")
            .expect("char:ridley must be in detailed list");
        assert_eq!(local_entry.presence, TagPresence::Local);
        assert!(
            local_entry.services.is_empty(),
            "local tag must have empty services list"
        );
    }

    /// A rejected mapping vanishes from all effective surfaces (display + search)
    /// but remains accessible via raw listing and raw search.
    /// `remove_rejection` restores it to effective surfaces.
    #[test]
    fn rejected_mapping_leaves_display_and_search_but_not_raw() {
        let db = test_db();
        let (svc, file, tag_id) = seed_shared_mapping(&db, "rej_repo", "series:metroid");
        let hash = file_hash_of(&db, file);

        // Visible everywhere before rejection.
        assert!(
            detailed_has(&db, file, "series:metroid"),
            "display_tags_detailed must show the mapping before rejection"
        );
        assert!(
            detailed2_has(&db, file, "series:metroid"),
            "display_tags_of must show the mapping before rejection"
        );
        assert!(
            search_matches(&db, "series:metroid", &hash),
            "effective search must find the file before rejection"
        );
        assert!(
            raw_has(&db, file, "series:metroid"),
            "raw listing must show the mapping before rejection"
        );

        db.add_rejection(svc, file, tag_id, None).unwrap();

        // Gone from every effective surface...
        assert!(
            !detailed_has(&db, file, "series:metroid"),
            "display_tags_detailed must hide a rejected mapping"
        );
        assert!(
            !detailed2_has(&db, file, "series:metroid"),
            "display_tags_of must hide a rejected mapping"
        );
        assert!(
            !search_matches(&db, "series:metroid", &hash),
            "display and search must agree: rejected mapping hidden from search"
        );
        // ...but RAW IS UNTOUCHED (maxim #7 — load-bearing).
        assert!(
            raw_has(&db, file, "series:metroid"),
            "tags_of (raw listing) must NOT be affected by rejection — raw stays raw"
        );
        assert!(
            raw_search_matches(&db, "series:metroid", &hash),
            "raw search must NOT be affected by rejection — raw stays raw"
        );

        // Undo restores to effective surfaces.
        db.remove_rejection(svc, file, tag_id).unwrap();
        assert!(
            detailed_has(&db, file, "series:metroid"),
            "display_tags_detailed must show the mapping after remove_rejection"
        );
        assert!(
            search_matches(&db, "series:metroid", &hash),
            "search must find the file again after remove_rejection"
        );
    }

    // ── contributor identity tests (migration 0029) ───────────────────────────

    // ── filed petitions tests (migration 0029) ────────────────────────────────

    // ── migration 0030 scenario test ──────────────────────────────────────────

    /// Pre-pivot scenario test for migration 0030.
    ///
    /// Builds an in-memory DB through migrations 0001-0029, seeds a
    /// representative slice of pre-pivot state (pulled supporters, petitions,
    /// author trust, mixed block rules, local + shared mappings, a rejection,
    /// a non-NULL mapping_cursor), then applies migration 0030 and asserts the
    /// full pivot invariant set.
    #[test]
    fn migration_0030_cleans_trust_tables_and_wipes_shared_mappings() {
        let mut conn = Connection::open_in_memory().unwrap();
        MIGRATIONS.to_version(&mut conn, 29).unwrap();

        // Service id=1 ('my tags', scope='local') is seeded by migration 0002.
        // Add a shared service with a non-NULL mapping_cursor.
        conn.execute(
            "INSERT INTO services (name, scope, url, mapping_cursor)
             VALUES ('repo', 'shared', 'http://x', 42)",
            [],
        )
        .unwrap();
        let shared_svc: i64 = conn
            .query_row("SELECT id FROM services WHERE scope='shared'", [], |r| {
                r.get(0)
            })
            .unwrap();

        // One file.
        conn.execute(
            "INSERT INTO files (blake3, size, state, imported_at)
             VALUES ('aabbccdd', 1, 'active', 0)",
            [],
        )
        .unwrap();
        let file_id: i64 = conn
            .query_row("SELECT id FROM files WHERE blake3='aabbccdd'", [], |r| {
                r.get(0)
            })
            .unwrap();

        // Two tags: one gets a local mapping, the other a shared mapping.
        conn.execute(
            "INSERT INTO tags (namespace, subtag) VALUES ('series', 'zelda')",
            [],
        )
        .unwrap();
        let tag_local: i64 = conn
            .query_row("SELECT id FROM tags WHERE subtag='zelda'", [], |r| r.get(0))
            .unwrap();

        conn.execute(
            "INSERT INTO tags (namespace, subtag) VALUES ('series', 'metroid')",
            [],
        )
        .unwrap();
        let tag_shared: i64 = conn
            .query_row("SELECT id FROM tags WHERE subtag='metroid'", [], |r| {
                r.get(0)
            })
            .unwrap();

        // Local mapping (service_id=1) — must survive migration 0030.
        conn.execute(
            "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at)
             VALUES (?1, ?2, 1, 'current', 0)",
            params![file_id, tag_local],
        )
        .unwrap();

        // Shared mapping (service_id=shared_svc) — must be wiped by migration 0030.
        conn.execute(
            "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at)
             VALUES (?1, ?2, ?3, 'current', 0)",
            params![file_id, tag_shared, shared_svc],
        )
        .unwrap();

        // Rejection for the shared mapping — must survive migration 0030.
        conn.execute(
            "INSERT INTO mapping_rejections (service_id, file_id, tag_id, kind, created_at)
             VALUES (?1, ?2, ?3, 'mapping', 0)",
            params![shared_svc, file_id, tag_shared],
        )
        .unwrap();

        // Block rules: one 'tag' kind (must survive), one 'author' kind (must be deleted).
        conn.execute(
            "INSERT INTO block_rules (kind, target, created_at)
             VALUES ('tag', 'series:metroid', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO block_rules (kind, target, created_at)
             VALUES ('author', 'deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef', 0)",
            [],
        )
        .unwrap();

        // Trust floor app_setting — must be deleted by migration 0030.
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES ('trust_floor', '5')",
            [],
        )
        .unwrap();

        // Filed petition (0029 table) — table must be dropped.
        conn.execute(
            "INSERT INTO filed_petitions (service_id, hash, tag, petitioner, status, filed_at)
             VALUES (?1, 'aabbccdd', 'series:metroid', 'abc', 'open', 0)",
            params![shared_svc],
        )
        .unwrap();

        // Mapping supporter (0026 table) — table must be dropped.
        conn.execute(
            "INSERT INTO mapping_supporters (file_id, tag_id, service_id, author, created_at)
             VALUES (?1, ?2, ?3, 'abc123', 0)",
            params![file_id, tag_shared, shared_svc],
        )
        .unwrap();

        // ── Apply migration 0030 ──────────────────────────────────────────────
        MIGRATIONS.to_version(&mut conn, 30).unwrap();

        // (a) Rejection survives.
        let rej_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM mapping_rejections", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rej_count, 1,
            "mapping_rejections row must survive migration 0030"
        );

        // (b) Tag block survives; author block is gone.
        let tag_block: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM block_rules WHERE kind='tag'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tag_block, 1, "tag block_rule must survive migration 0030");
        let author_block: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM block_rules WHERE kind='author'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            author_block, 0,
            "author block_rule must be deleted by migration 0030"
        );

        // (c) Local-service mapping survives.
        let local_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mappings WHERE service_id=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            local_count, 1,
            "local-service mapping must survive migration 0030"
        );

        // (d) Shared-service mappings wiped; mapping_cursor reset to NULL.
        let shared_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mappings WHERE service_id=?1",
                params![shared_svc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            shared_count, 0,
            "shared-service mappings must be wiped by migration 0030"
        );
        let cursor: Option<i64> = conn
            .query_row(
                "SELECT mapping_cursor FROM services WHERE id=?1",
                params![shared_svc],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            cursor.is_none(),
            "mapping_cursor must be reset to NULL for shared services"
        );

        // (e) Dropped tables no longer exist.
        for table in &[
            "mapping_supporters",
            "rejection_tools",
            "filed_petitions",
            "author_trust",
            "trust_score_version",
            "tools",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    params![table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                exists, 0,
                "table `{table}` must not exist after migration 0030"
            );
        }

        // contributor_mode column gone from services.
        let mode_col: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('services') WHERE name='contributor_mode'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            mode_col, 0,
            "services.contributor_mode must be dropped by migration 0030"
        );

        // tool_id column gone from staged_mappings.
        let tool_col: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('staged_mappings') WHERE name='tool_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            tool_col, 0,
            "staged_mappings.tool_id must be dropped by migration 0030"
        );

        // author column gone from mappings.
        let author_col: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('mappings') WHERE name='author'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            author_col, 0,
            "mappings.author must be dropped by migration 0030"
        );
    }

    // ── migration 0031 scenario tests (issue #77) ─────────────────────────────

    /// Canonical rows must survive migration 0031 completely unchanged — the
    /// migration is a no-op on any database written by a correct build.
    #[test]
    fn migration_0031_is_noop_on_canonical_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        MIGRATIONS.to_version(&mut conn, 30).unwrap();

        // One file + one canonical tag + one mapping.
        conn.execute(
            "INSERT INTO files (blake3, size, state, imported_at)
             VALUES ('aabb1', 1, 'active', 0)",
            [],
        )
        .unwrap();
        let file_id: i64 = conn
            .query_row("SELECT id FROM files WHERE blake3='aabb1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO tags (namespace, subtag) VALUES ('character', 'samus')",
            [],
        )
        .unwrap();
        let tag_id: i64 = conn
            .query_row(
                "SELECT id FROM tags WHERE namespace='character' AND subtag='samus'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at)
             VALUES (?1, ?2, 1, 'current', 0)",
            params![file_id, tag_id],
        )
        .unwrap();

        let tags_before: i64 = conn
            .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
            .unwrap();

        // Apply migration 0031.
        MIGRATIONS.to_version(&mut conn, 31).unwrap();

        // Tag count unchanged.
        let tags_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM tags", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            tags_before, tags_after,
            "canonical row count must not change"
        );

        // Row still has the original (namespace, subtag).
        let (ns, sub): (String, String) = conn
            .query_row(
                "SELECT namespace, subtag FROM tags WHERE id = ?1",
                params![tag_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(ns, "character");
        assert_eq!(sub, "samus");

        // Mapping survives.
        let map_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM mappings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(map_count, 1, "mapping must survive unchanged");

        // Completion count is correct.
        let compl: i64 = conn
            .query_row(
                "SELECT current_count FROM tag_completion_counts WHERE tag_id = ?1",
                params![tag_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(compl, 1, "completion count must be 1");
    }

    /// A non-canonical row that canonicalizes onto an existing canonical row
    /// must be merged: its mappings are de-duped onto the canonical id, the
    /// non-canonical row is deleted, and completion counts are rebuilt correctly.
    #[test]
    fn migration_0031_merges_non_canonical_collision() {
        let mut conn = Connection::open_in_memory().unwrap();
        MIGRATIONS.to_version(&mut conn, 30).unwrap();

        // Two files.
        conn.execute(
            "INSERT INTO files (blake3, size, state, imported_at) VALUES ('file1', 1, 'active', 0)",
            [],
        )
        .unwrap();
        let file1: i64 = conn
            .query_row("SELECT id FROM files WHERE blake3='file1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        conn.execute(
            "INSERT INTO files (blake3, size, state, imported_at) VALUES ('file2', 1, 'active', 0)",
            [],
        )
        .unwrap();
        let file2: i64 = conn
            .query_row("SELECT id FROM files WHERE blake3='file2'", [], |r| {
                r.get(0)
            })
            .unwrap();

        // Canonical tag ('', 'hello') mapped to file1.
        conn.execute(
            "INSERT INTO tags (namespace, subtag) VALUES ('', 'hello')",
            [],
        )
        .unwrap();
        let tag_hello: i64 = conn
            .query_row(
                "SELECT id FROM tags WHERE namespace='' AND subtag='hello'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at)
             VALUES (?1, ?2, 1, 'current', 0)",
            params![file1, tag_hello],
        )
        .unwrap();

        // Non-canonical tag ('', 'HELLO') — uppercase, not producible by Tag::parse.
        // It canonicalizes to ('', 'hello') = tag_hello.
        // Mapped to both file1 (will conflict) and file2 (will be moved).
        conn.execute(
            "INSERT INTO tags (namespace, subtag) VALUES ('', 'HELLO')",
            [],
        )
        .unwrap();
        let tag_hello_upper: i64 = conn
            .query_row(
                "SELECT id FROM tags WHERE namespace='' AND subtag='HELLO'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at)
             VALUES (?1, ?2, 1, 'current', 0)",
            params![file1, tag_hello_upper],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at)
             VALUES (?1, ?2, 1, 'current', 0)",
            params![file2, tag_hello_upper],
        )
        .unwrap();

        // Apply migration 0031.
        MIGRATIONS.to_version(&mut conn, 31).unwrap();

        // Non-canonical tag must be gone.
        let noncanon: i64 = conn
            .query_row("SELECT COUNT(*) FROM tags WHERE subtag='HELLO'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(noncanon, 0, "non-canonical 'HELLO' tag must be deleted");

        // Canonical tag still exists.
        let canon: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tags WHERE namespace='' AND subtag='hello'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(canon, 1, "canonical 'hello' tag must survive");

        // Both file1 and file2 are mapped to tag_hello (file2's mapping moved,
        // file1's conflicting mapping was dropped as a dedup).
        let map_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mappings WHERE tag_id = ?1",
                params![tag_hello],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            map_count, 2,
            "both file mappings must survive under canonical tag_id; got {map_count}"
        );

        // Total mapping count: no phantom rows.
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM mappings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            total, 2,
            "exactly 2 distinct mappings survive (no duplicates); got {total}"
        );

        // Completion count rebuilt to 2.
        let compl: i64 = conn
            .query_row(
                "SELECT current_count FROM tag_completion_counts WHERE tag_id = ?1",
                params![tag_hello],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            compl, 2,
            "completion count must be 2 after merge; got {compl}"
        );
    }

    /// A non-canonical tag referenced by sibling and parent edges must have
    /// those edges re-pointed to the canonical id after migration 0031.
    #[test]
    fn migration_0031_repoints_sibling_and_parent_edges() {
        let mut conn = Connection::open_in_memory().unwrap();
        MIGRATIONS.to_version(&mut conn, 30).unwrap();

        // Canonical: ('', 'bad') and ('', 'ideal').
        conn.execute(
            "INSERT INTO tags (namespace, subtag) VALUES ('', 'bad')",
            [],
        )
        .unwrap();
        let tag_bad: i64 = conn
            .query_row("SELECT id FROM tags WHERE subtag='bad'", [], |r| r.get(0))
            .unwrap();

        conn.execute(
            "INSERT INTO tags (namespace, subtag) VALUES ('', 'ideal')",
            [],
        )
        .unwrap();
        let tag_ideal: i64 = conn
            .query_row("SELECT id FROM tags WHERE subtag='ideal'", [], |r| r.get(0))
            .unwrap();

        // Non-canonical: ('', 'BAD') — canonicalizes to ('', 'bad').
        conn.execute(
            "INSERT INTO tags (namespace, subtag) VALUES ('', 'BAD')",
            [],
        )
        .unwrap();
        let tag_bad_upper: i64 = conn
            .query_row("SELECT id FROM tags WHERE subtag='BAD'", [], |r| r.get(0))
            .unwrap();

        // Sibling: non-canonical BAD → ideal.
        conn.execute(
            "INSERT INTO tag_siblings (bad_tag_id, ideal_tag_id, service_id, status, created_at)
             VALUES (?1, ?2, 1, 'current', 0)",
            params![tag_bad_upper, tag_ideal],
        )
        .unwrap();

        // Parent: non-canonical BAD → ideal.
        conn.execute(
            "INSERT INTO tag_parents (child_tag_id, parent_tag_id, service_id, status, created_at)
             VALUES (?1, ?2, 1, 'current', 0)",
            params![tag_bad_upper, tag_ideal],
        )
        .unwrap();

        MIGRATIONS.to_version(&mut conn, 31).unwrap();

        // Non-canonical tag gone.
        let gone: i64 = conn
            .query_row("SELECT COUNT(*) FROM tags WHERE subtag='BAD'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(gone, 0, "'BAD' tag must be removed");

        // Sibling row repointed to canonical 'bad'.
        let sib_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM tag_siblings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sib_count, 1, "sibling edge must survive");
        let (sib_bad, sib_ideal): (i64, i64) = conn
            .query_row(
                "SELECT bad_tag_id, ideal_tag_id FROM tag_siblings LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            sib_bad, tag_bad,
            "sibling bad_tag_id must point to canonical 'bad' (id={}); got {}",
            tag_bad, sib_bad
        );
        assert_eq!(sib_ideal, tag_ideal);

        // Parent row repointed to canonical 'bad'.
        let par_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM tag_parents", [], |r| r.get(0))
            .unwrap();
        assert_eq!(par_count, 1, "parent edge must survive");
        let (par_child, par_parent): (i64, i64) = conn
            .query_row(
                "SELECT child_tag_id, parent_tag_id FROM tag_parents LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            par_child, tag_bad,
            "parent child_tag_id must point to canonical 'bad' (id={}); got {}",
            tag_bad, par_child
        );
        assert_eq!(par_parent, tag_ideal);

        // No self-edges.
        let self_sibs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tag_siblings WHERE bad_tag_id = ideal_tag_id",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(self_sibs, 0, "no self-sibling edges must survive");
    }

    // ── complete_tags leading-colon fix tests (issue #77, spec §6c) ──────────

    /// Typing `:)` must surface the `":)"` subtag (parse-consistent), not the
    /// bare `)` subtag. Before the fix, `split_once(':')` yielded ("", ")") and
    /// matched the bare `)` row while missing the leading-colon one.
    #[test]
    fn complete_tags_leading_colon_emoticon_is_parse_consistent() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f1 = insert_named(&db, b"f1-paren", "f1.png");
        let f2 = insert_named(&db, b"f2-colon-paren", "f2.png");
        tag_file(&db, f1, svc, ")"); // stores namespace="" subtag=")"
        tag_file(&db, f2, svc, ":)"); // stores namespace="" subtag=":)"

        // ":)" typed → (None, ":)") → subtag LIKE ':)%' → finds ":)", NOT ")"
        let out = db.complete_tags(":)", 10, CompletionMode::Prefix).unwrap();
        let subs: Vec<&str> = out.iter().map(|t| t.subtag.as_str()).collect();
        assert!(
            subs.contains(&":)"),
            "':)' token must surface ':)' subtag; got {subs:?}"
        );
        assert!(
            !subs.contains(&")"),
            "':)' token must NOT surface bare ')' subtag; got {subs:?}"
        );
    }

    /// `::)` typed must complete to the same set as `:)` typed — both spell the
    /// same leading-colon emoticon in canonical vs double-colon form.
    #[test]
    fn complete_tags_double_colon_form_completes_same_as_single() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"f-colon-paren", "f.png");
        tag_file(&db, f, svc, ":)"); // stores ("", ":)")

        // "::)" → split_completion_token → rest=":)", rest has ':' → (None, ":)")
        let out = db.complete_tags("::)", 10, CompletionMode::Prefix).unwrap();
        let subs: Vec<&str> = out.iter().map(|t| t.subtag.as_str()).collect();
        assert!(
            subs.contains(&":)"),
            "'::)' token must surface ':)' subtag; got {subs:?}"
        );
    }

    /// Bare "sam" token still matches subtags across all namespaces (regression
    /// guard: the split_completion_token change must not break non-colon tokens).
    #[test]
    fn complete_tags_bare_token_still_matches_across_namespaces_after_fix() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"sam-fix", "sam.png");
        tag_file(&db, f, svc, "character:samus");
        tag_file(&db, f, svc, "samus_amiibo");
        let out = db.complete_tags("sam", 10, CompletionMode::Prefix).unwrap();
        let subs: Vec<&str> = out.iter().map(|t| t.subtag.as_str()).collect();
        assert!(
            subs.contains(&"samus"),
            "bare 'sam' should still match across namespaces; got {subs:?}"
        );
        assert!(subs.contains(&"samus_amiibo"));
    }

    /// "a:" token still namespace-filters (regression guard).
    #[test]
    fn complete_tags_namespace_colon_still_filters_namespace_after_fix() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let f = insert_named(&db, b"ns-fix", "ns.png");
        tag_file(&db, f, svc, "a:thing");
        tag_file(&db, f, svc, "b:other");
        let out = db.complete_tags("a:", 10, CompletionMode::Prefix).unwrap();
        let namespaces: Vec<&str> = out.iter().map(|t| t.namespace.as_str()).collect();
        assert!(
            namespaces.iter().all(|&ns| ns == "a"),
            "all results must be in namespace 'a'; got {:?}",
            out
        );
    }

    #[test]
    fn detach_keeps_tags_but_hides_the_service_from_subscribed_lists() {
        use naiad_core::{Hash, Tag, hash_bytes};

        let db = Db::open_in_memory().unwrap();
        let service_id = db.add_shared_service("ptr", "http://x", None).unwrap();
        let owned: Hash = hash_bytes(b"owned-bytes");
        db.insert_file(
            &naiad_core::FileRecord::new(owned, "/lib/a.txt".into(), 11, Some(1)),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        db.merge_pulled_mappings(service_id, &[(owned, vec![Tag::parse("x:y").unwrap()])])
            .unwrap();
        let file_id = db.file_id_by_hash(&owned).unwrap().unwrap();

        db.detach_service(service_id).unwrap();

        assert!(
            db.shared_service_by_name("ptr").unwrap().is_none(),
            "detached service is not subscribed"
        );
        assert!(
            db.list_shared_services().unwrap().is_empty(),
            "detached service is absent from the subscribed list"
        );
        assert_eq!(
            db.tags_of(file_id).unwrap().len(),
            1,
            "its tags survive the detach"
        );
    }

    #[test]
    fn subscribe_reattaches_a_detached_service_under_the_same_id() {
        let db = Db::open_in_memory().unwrap();
        let id = db.add_shared_service("ptr", "http://old", None).unwrap();
        db.detach_service(id).unwrap();

        let re = db
            .subscribe_shared_service("ptr", "http://new", None)
            .unwrap();
        assert_eq!(re, id, "re-attach reuses the detached row");
        let svc = db.shared_service_by_name("ptr").unwrap().unwrap();
        assert_eq!(svc.url, "http://new");

        // A second subscribe on a live name is an error, not a silent overwrite.
        assert!(
            db.subscribe_shared_service("ptr", "http://other", None)
                .is_err()
        );
    }

    #[test]
    fn shared_service_name_taken_sees_detached_rows() {
        let db = Db::open_in_memory().unwrap();
        assert!(
            !db.shared_service_name_taken("ptr").unwrap(),
            "absent name = not taken"
        );
        let id = db.add_shared_service("ptr", "http://x", None).unwrap();
        assert!(
            db.shared_service_name_taken("ptr").unwrap(),
            "attached row = taken"
        );
        db.detach_service(id).unwrap();
        assert!(
            db.shared_service_name_taken("ptr").unwrap(),
            "detached row must still be seen as taken"
        );
    }

    #[test]
    fn scoped_merge_touches_only_the_requested_files() {
        use naiad_core::{Hash, Tag, hash_bytes};

        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("ptr", "http://x", None).unwrap();
        let a: Hash = hash_bytes(b"file-a");
        let b: Hash = hash_bytes(b"file-b");
        let marker = db.next_scan_marker().unwrap();
        db.insert_file(
            &naiad_core::FileRecord::new(a, "/lib/a".into(), 1, Some(1)),
            marker,
        )
        .unwrap();
        db.insert_file(
            &naiad_core::FileRecord::new(b, "/lib/b".into(), 1, Some(1)),
            marker,
        )
        .unwrap();
        // Both files tagged by a full pull.
        db.merge_pulled_mappings(
            svc,
            &[
                (a, vec![Tag::parse("t:a").unwrap()]),
                (b, vec![Tag::parse("t:b").unwrap()]),
            ],
        )
        .unwrap();

        // Scoped merge for `a` only: upstream now has a new tag for a; b unmentioned.
        let stats = db
            .merge_pulled_mappings_for_files(
                svc,
                &[a],
                &[(a, vec![(Tag::parse("t:a2").unwrap(), None)])],
            )
            .unwrap();
        assert_eq!(stats.matched_files, 1);

        let fa = db.file_id_by_hash(&a).unwrap().unwrap();
        let fb = db.file_id_by_hash(&b).unwrap().unwrap();
        let a_tags: Vec<String> = db
            .tags_of(fa)
            .unwrap()
            .iter()
            .map(|t| t.to_string())
            .collect();
        assert_eq!(
            a_tags,
            vec!["t:a2".to_string()],
            "a is authoritative-replaced"
        );
        assert_eq!(
            db.tags_of(fb).unwrap().len(),
            1,
            "b's tags on this service are untouched by a scoped pull of a"
        );

        // Idempotence: repeating the same scoped merge adds zero rows.
        let again = db
            .merge_pulled_mappings_for_files(
                svc,
                &[a],
                &[(a, vec![(Tag::parse("t:a2").unwrap(), None)])],
            )
            .unwrap();
        assert_eq!(again.mappings, 0, "repeat scoped merge is a no-op");
    }

    // ── dual-domain provenance (#151, migration 0034) ────────────────────────

    /// A repo service with two files, ready for domain-scoped merges.
    fn dual_domain_fixture() -> (Db, i64, Hash, Hash) {
        use naiad_core::{FileRecord, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("ptr", "http://x", None).unwrap();
        let a: Hash = hash_bytes(b"dd-file-a");
        let b: Hash = hash_bytes(b"dd-file-b");
        let marker = db.next_scan_marker().unwrap();
        db.insert_file(&FileRecord::new(a, "/lib/a".into(), 1, Some(1)), marker)
            .unwrap();
        db.insert_file(&FileRecord::new(b, "/lib/b".into(), 1, Some(1)), marker)
            .unwrap();
        (db, svc, a, b)
    }

    fn tag_names(db: &Db, hash: &Hash) -> Vec<String> {
        let fid = db.file_id_by_hash(hash).unwrap().unwrap();
        let mut v: Vec<String> = db
            .tags_of(fid)
            .unwrap()
            .iter()
            .map(|t| t.to_string())
            .collect();
        v.sort();
        v
    }

    fn domains_mask(db: &Db, hash: &Hash, tag: &str) -> Option<i64> {
        let fid = db.file_id_by_hash(hash).unwrap().unwrap();
        db.conn
            .query_row(
                "SELECT m.domains FROM mappings m
                   JOIN tags t ON t.id = m.tag_id
                  WHERE m.file_id = ?1 AND t.namespace || ':' || t.subtag = ?2",
                params![fid, tag],
                |r| r.get::<_, i64>(0),
            )
            .ok()
    }

    /// Matrix row 1 + 2: both domains merge in one pull, neither deletes the
    /// other's rows, and a tag both supply carries both provenance bits.
    #[test]
    fn dual_domain_merges_are_independent_and_union_their_tags() {
        let (db, svc, a, _b) = dual_domain_fixture();

        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(
                a,
                vec![
                    (Tag::parse("t:native").unwrap(), None),
                    (Tag::parse("t:both").unwrap(), None),
                ],
            )],
        )
        .unwrap();
        db.merge_pulled_mappings_in_domain(
            svc,
            "sha256",
            &[(
                a,
                vec![
                    (Tag::parse("t:interop").unwrap(), None),
                    (Tag::parse("t:both").unwrap(), None),
                ],
            )],
        )
        .unwrap();

        assert_eq!(
            tag_names(&db, &a),
            vec!["t:both", "t:interop", "t:native"],
            "the sha256 leg must not delete the blake3 leg's rows"
        );
        assert_eq!(
            domains_mask(&db, &a, "t:native"),
            Some(DOMAIN_BIT_BLAKE3),
            "a blake3-only tag carries only the blake3 bit"
        );
        assert_eq!(
            domains_mask(&db, &a, "t:interop"),
            Some(DOMAIN_BIT_SHA256),
            "a sha256-only tag carries only the sha256 bit"
        );
        assert_eq!(
            domains_mask(&db, &a, "t:both"),
            Some(DOMAIN_BIT_BLAKE3 | DOMAIN_BIT_SHA256),
            "a tag both domains supply carries both bits in ONE row"
        );

        // No flapping: repeating the same pull is stable.
        for _ in 0..3 {
            db.merge_pulled_mappings_in_domain(
                svc,
                "blake3",
                &[(
                    a,
                    vec![
                        (Tag::parse("t:native").unwrap(), None),
                        (Tag::parse("t:both").unwrap(), None),
                    ],
                )],
            )
            .unwrap();
            db.merge_pulled_mappings_in_domain(
                svc,
                "sha256",
                &[(
                    a,
                    vec![
                        (Tag::parse("t:interop").unwrap(), None),
                        (Tag::parse("t:both").unwrap(), None),
                    ],
                )],
            )
            .unwrap();
        }
        assert_eq!(
            tag_names(&db, &a),
            vec!["t:both", "t:interop", "t:native"],
            "repeated dual-domain pulls must not flap"
        );
    }

    /// Matrix rows 3 + 4: a retraction in one domain leaves the other's rows
    /// alone, and a row both domains supplied survives one of them dropping it.
    #[test]
    fn retracting_in_one_domain_spares_the_other() {
        let (db, svc, a, _b) = dual_domain_fixture();
        let both = vec![(Tag::parse("t:both").unwrap(), None::<String>)];

        db.merge_pulled_mappings_in_domain(svc, "blake3", &[(a, both.clone())])
            .unwrap();
        db.merge_pulled_mappings_in_domain(
            svc,
            "sha256",
            &[(
                a,
                vec![
                    (Tag::parse("t:both").unwrap(), None),
                    (Tag::parse("t:interop").unwrap(), None),
                ],
            )],
        )
        .unwrap();

        // blake3 retracts t:both — sha256 still supplies it, so it survives.
        db.merge_pulled_mappings_in_domain(svc, "blake3", &[(a, vec![])])
            .unwrap();
        assert_eq!(
            tag_names(&db, &a),
            vec!["t:both", "t:interop"],
            "sha256 still supplies t:both, so it must survive blake3's retraction"
        );
        assert_eq!(
            domains_mask(&db, &a, "t:both"),
            Some(DOMAIN_BIT_SHA256),
            "only the sha256 bit remains"
        );

        // Now sha256 retracts it too — the last claim is gone, so is the row.
        db.merge_pulled_mappings_in_domain(
            svc,
            "sha256",
            &[(a, vec![(Tag::parse("t:interop").unwrap(), None)])],
        )
        .unwrap();
        assert_eq!(
            tag_names(&db, &a),
            vec!["t:interop"],
            "once no domain supplies it, the row is reaped"
        );
    }

    /// Matrix row 6: a repo that stops advertising sha256 has its sha256-only
    /// rows reaped by the next pull rather than left orphaned.
    #[test]
    fn dropping_a_domain_reaps_only_its_own_rows() {
        let (db, svc, a, _b) = dual_domain_fixture();
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(a, vec![(Tag::parse("t:native").unwrap(), None)])],
        )
        .unwrap();
        db.merge_pulled_mappings_in_domain(
            svc,
            "sha256",
            &[(a, vec![(Tag::parse("t:interop").unwrap(), None)])],
        )
        .unwrap();

        // Repo stops serving sha256: an empty authoritative sha256 merge.
        db.merge_pulled_mappings_in_domain(svc, "sha256", &[])
            .unwrap();

        assert_eq!(
            tag_names(&db, &a),
            vec!["t:native"],
            "sha256's rows are reaped; the blake3 domain is untouched"
        );
    }

    /// The BLAKE3 delta path must be domain-scoped too: a full-bucket clear
    /// covers the whole hash range, and would otherwise drop sha256 rows in it.
    #[test]
    fn blake3_delta_full_bucket_clear_spares_sha256_rows() {
        let (db, svc, a, _b) = dual_domain_fixture();
        db.merge_pulled_mappings_in_domain(
            svc,
            "sha256",
            &[(a, vec![(Tag::parse("t:interop").unwrap(), None)])],
        )
        .unwrap();
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(a, vec![(Tag::parse("t:native").unwrap(), None)])],
        )
        .unwrap();

        // A delta whose full bucket spans the entire hash space.
        let marker = db.max_file_id().unwrap();
        db.merge_mapping_delta(
            svc,
            "blake3",
            &[MappingDeltaInput {
                hash: a,
                tag: Tag::parse("t:fresh").unwrap(),
                status: MappingDeltaStatus::Current,
                seq: 1,
                origin: None,
            }],
            &[("0".repeat(64), "f".repeat(64))],
            1,
            marker,
        )
        .unwrap();

        assert_eq!(
            tag_names(&db, &a),
            vec!["t:fresh", "t:interop"],
            "the bucket clear drops the stale blake3 tag but must spare the sha256 one"
        );
        assert_eq!(
            domains_mask(&db, &a, "t:interop"),
            Some(DOMAIN_BIT_SHA256),
            "the sha256 row keeps its bit through a blake3 bucket clear"
        );
    }

    /// A delta tombstone retracts only the sending domain's claim.
    #[test]
    fn blake3_delta_tombstone_spares_a_sha256_supplied_row() {
        let (db, svc, a, _b) = dual_domain_fixture();
        let both = vec![(Tag::parse("t:both").unwrap(), None::<String>)];
        db.merge_pulled_mappings_in_domain(svc, "blake3", &[(a, both.clone())])
            .unwrap();
        db.merge_pulled_mappings_in_domain(svc, "sha256", &[(a, both.clone())])
            .unwrap();

        let marker = db.max_file_id().unwrap();
        db.merge_mapping_delta(
            svc,
            "blake3",
            &[MappingDeltaInput {
                hash: a,
                tag: Tag::parse("t:both").unwrap(),
                status: MappingDeltaStatus::Deleted,
                seq: 2,
                origin: None,
            }],
            &[],
            2,
            marker,
        )
        .unwrap();

        assert_eq!(
            tag_names(&db, &a),
            vec!["t:both"],
            "sha256 still supplies the tag, so a blake3 tombstone must not remove it"
        );
        assert_eq!(domains_mask(&db, &a, "t:both"), Some(DOMAIN_BIT_SHA256));
    }

    /// Matrix row 9: the file-scoped merges stay domain-independent, and the
    /// all-domain form keeps its pre-#151 whole-service semantics.
    #[test]
    fn file_scoped_merges_are_domain_independent() {
        let (db, svc, a, b) = dual_domain_fixture();

        db.merge_pulled_mappings_for_files_in_domain(
            svc,
            &[a],
            "blake3",
            &[(a, vec![(Tag::parse("t:native").unwrap(), None)])],
        )
        .unwrap();
        db.merge_pulled_mappings_for_files_in_domain(
            svc,
            &[a],
            "sha256",
            &[(a, vec![(Tag::parse("t:interop").unwrap(), None)])],
        )
        .unwrap();
        assert_eq!(
            tag_names(&db, &a),
            vec!["t:interop", "t:native"],
            "the second domain's scoped merge must not wipe the first's"
        );

        // The all-domain form is still authoritative across every domain.
        db.merge_pulled_mappings_for_files(
            svc,
            &[a],
            &[(a, vec![(Tag::parse("t:only").unwrap(), None)])],
        )
        .unwrap();
        assert_eq!(
            tag_names(&db, &a),
            vec!["t:only"],
            "the un-scoped file merge keeps whole-service semantics"
        );
        assert!(
            tag_names(&db, &b).is_empty(),
            "file b was never requested and stays untouched"
        );
    }

    /// Matrix row 9 (continued): `merge_pulled_mappings` — still used by
    /// non-sync callers — must keep wiping the whole service regardless of
    /// provenance.
    #[test]
    fn whole_service_merge_still_ignores_domain_provenance() {
        let (db, svc, a, _b) = dual_domain_fixture();
        db.merge_pulled_mappings_in_domain(
            svc,
            "sha256",
            &[(a, vec![(Tag::parse("t:interop").unwrap(), None)])],
        )
        .unwrap();

        db.merge_pulled_mappings(svc, &[(a, vec![Tag::parse("t:fresh").unwrap()])])
            .unwrap();
        assert_eq!(
            tag_names(&db, &a),
            vec!["t:fresh"],
            "the all-domain merge wipes sha256 rows too"
        );
    }

    /// Matrix row 8: migration 0034 discards PULLED rows (whose provenance is
    /// not inferable) and rewinds pull state so the next pull re-derives it,
    /// while leaving LOCAL rows — user data — alone with a valid mask.
    #[test]
    fn migration_0034_discards_pulled_rows_keeps_local_and_forces_a_full_repull() {
        let mut conn = Connection::open_in_memory().unwrap();
        MIGRATIONS.to_version(&mut conn, 33).unwrap();

        conn.execute(
            "INSERT INTO services (id, name, scope, url, priority)
             VALUES (9, 'ptr', 'shared', 'http://x', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO files (id, blake3, size, state, imported_at)
             VALUES (7, ?1, 1, 'active', 0)",
            params![format!("{:0<64}", "ab")],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tags (id, namespace, subtag) VALUES (5, 't', 'x')",
            [],
        )
        .unwrap();
        // One pulled row (service 9, subscribed) and one local row (service 1).
        conn.execute(
            "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at)
             VALUES (7, 5, 9, 'current', 0), (7, 5, 1, 'current', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO service_domain_pull_state
                 (service_id, domain, mapping_cursor, last_pull_file_marker)
             VALUES (9, 'blake3', 42, 100)",
            [],
        )
        .unwrap();

        MIGRATIONS.to_version(&mut conn, 34).unwrap();

        let pulled: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mappings WHERE service_id = 9",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            pulled, 0,
            "pulled rows carry no inferable provenance, so they are re-derived, not guessed"
        );

        let local_mask: i64 = conn
            .query_row(
                "SELECT domains FROM mappings WHERE service_id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            local_mask, DOMAIN_BIT_BLAKE3,
            "local rows survive with a valid non-zero mask"
        );

        let (cursor, marker): (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT mapping_cursor, last_pull_file_marker
                   FROM service_domain_pull_state WHERE service_id = 9",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(cursor, Some(0), "cursor is rewound");
        assert_eq!(
            marker, None,
            "a NULL marker is what makes the next pull request every bucket in full"
        );
    }

    // ── export-mappings ──────────────────────────────────────────────────────

    /// Two files (one active, one trashed), each with a current local mapping.
    /// The active file also gets a deleted-status local mapping and a current
    /// mapping on a shared-scope service. Assert that only the active file's
    /// current local tag(s) are yielded, and check tag round-trip for both a
    /// namespaced and an unnamespaced form.
    #[test]
    fn for_each_active_local_mapping_filters_correctly() {
        use naiad_core::{FileRecord, Tag, hash_bytes};

        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let marker = db.next_scan_marker().unwrap();

        // Active file: will have current local mappings (should appear).
        let active_hash = hash_bytes(b"active-file-export");
        db.insert_file(
            &FileRecord::new(active_hash, "/active.png".into(), 11, None),
            marker,
        )
        .unwrap();
        let active_id = db.file_id_by_hash(&active_hash).unwrap().unwrap();

        // Trashed file: inserted directly because insert_file always sets 'active'.
        let trashed_hex = format!("{:0<64}", "deadbeef");
        db.conn
            .execute(
                "INSERT INTO files (blake3, size, state, imported_at) \
                 VALUES (?1, 1, 'trashed', 0)",
                params![trashed_hex],
            )
            .unwrap();
        let trashed_id: i64 = db
            .conn
            .query_row(
                "SELECT id FROM files WHERE blake3 = ?1",
                params![trashed_hex],
                |r| r.get(0),
            )
            .unwrap();

        // Active file — namespaced current local tag (should appear).
        let t_ns = Tag::parse("character:samus").unwrap();
        let t_ns_id = db.intern_tag(&t_ns).unwrap();
        db.add_mapping(active_id, t_ns_id, svc).unwrap();

        // Active file — unnamespaced current local tag (should appear).
        let t_unns = Tag::parse("shield").unwrap();
        let t_unns_id = db.intern_tag(&t_unns).unwrap();
        db.add_mapping(active_id, t_unns_id, svc).unwrap();

        // Active file — deleted-status local mapping (should NOT appear).
        let t_del = Tag::parse("rating:explicit").unwrap();
        let t_del_id = db.intern_tag(&t_del).unwrap();
        db.conn
            .execute(
                "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at) \
                 VALUES (?1, ?2, ?3, 'deleted', 0)",
                params![active_id, t_del_id, svc],
            )
            .unwrap();

        // Active file — current mapping on a shared-scope service (should NOT appear).
        db.conn
            .execute(
                "INSERT INTO services (name, scope) VALUES ('testrepo', 'shared')",
                [],
            )
            .unwrap();
        let shared_svc: i64 = db
            .conn
            .query_row(
                "SELECT id FROM services WHERE scope = 'shared' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let t_shared = Tag::parse("series:metroid").unwrap();
        let t_shared_id = db.intern_tag(&t_shared).unwrap();
        db.add_mapping(active_id, t_shared_id, shared_svc).unwrap();

        // Trashed file — current local mapping (should NOT appear).
        let t_trashed = Tag::parse("character:link").unwrap();
        let t_trashed_id = db.intern_tag(&t_trashed).unwrap();
        db.conn
            .execute(
                "INSERT INTO mappings (file_id, tag_id, service_id, status, created_at) \
                 VALUES (?1, ?2, ?3, 'current', 0)",
                params![trashed_id, t_trashed_id, svc],
            )
            .unwrap();

        let mut results: Vec<(String, String)> = Vec::new();
        db.for_each_active_local_mapping(|hash, tag| {
            results.push((hash.to_owned(), tag.to_owned()));
            Ok(())
        })
        .unwrap();

        // Only the active file's current local tags (2) should appear.
        assert_eq!(
            results.len(),
            2,
            "only active-file current-local tags; got {results:?}"
        );
        let expected_hash = active_hash.to_hex();
        for (h, _) in &results {
            assert_eq!(h, &expected_hash, "all rows must be for the active file");
        }
        let tags: Vec<&str> = results.iter().map(|(_, t)| t.as_str()).collect();
        // Namespaced tag round-trip.
        assert!(
            tags.contains(&"character:samus"),
            "namespaced tag must round-trip; got {tags:?}"
        );
        // Unnamespaced tag round-trip.
        assert!(
            tags.contains(&"shield"),
            "unnamespaced tag must round-trip; got {tags:?}"
        );
    }

    /// A fake repo database (has `repo_mappings`, lacks `files`) must be
    /// rejected by `assert_client_library` with a message identifying it as a
    /// repo database — matching the style of the server-side guard.
    #[test]
    fn assert_client_library_rejects_repo_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("repo.db");
        // Create a fake repo database: only has repo_mappings, no files table.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE repo_mappings \
                 (hash TEXT, tag TEXT, status TEXT, seq INTEGER);",
            )
            .unwrap();
        }
        let db = Db::open_readonly(&path).unwrap();
        let err = format!("{:#}", db.assert_client_library(&path).unwrap_err());
        assert!(
            err.contains("repo database"),
            "error must identify the file as a repo database; got: {err}"
        );
    }

    #[test]
    fn scoped_merge_authoritative_removal_clears_tags_when_no_entry_sent() {
        use naiad_core::{Hash, Tag, hash_bytes};

        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("ptr", "http://x", None).unwrap();
        let a: Hash = hash_bytes(b"file-a-removal");
        let b: Hash = hash_bytes(b"file-b-removal");
        let marker = db.next_scan_marker().unwrap();
        db.insert_file(
            &naiad_core::FileRecord::new(a, "/lib/ar".into(), 1, Some(1)),
            marker,
        )
        .unwrap();
        db.insert_file(
            &naiad_core::FileRecord::new(b, "/lib/br".into(), 1, Some(1)),
            marker,
        )
        .unwrap();
        // Full pull: both files have a tag.
        db.merge_pulled_mappings(
            svc,
            &[
                (a, vec![Tag::parse("t:a").unwrap()]),
                (b, vec![Tag::parse("t:b").unwrap()]),
            ],
        )
        .unwrap();

        // Scoped merge for `b` only with an empty entries list: upstream now
        // has no tags for b. This is an authoritative removal — b's mapping
        // must be cleared. a is not in `hashes`, so it is untouched.
        let stats = db.merge_pulled_mappings_for_files(svc, &[b], &[]).unwrap();

        let fa = db.file_id_by_hash(&a).unwrap().unwrap();
        let fb = db.file_id_by_hash(&b).unwrap().unwrap();
        assert_eq!(
            db.tags_of(fb).unwrap().len(),
            0,
            "b's tags are cleared by authoritative removal"
        );
        assert_eq!(db.tags_of(fa).unwrap().len(), 1, "a's tags are untouched");
        // matched_files counts only files for which upstream sent an entry;
        // b was cleared but had no entry, so matched_files is 0.
        assert_eq!(
            stats.matched_files, 0,
            "no entries sent — matched_files is 0"
        );
    }

    // ── apply-progress callback (#270) ──────────────────────────────────────

    /// Shorthand for the `(hash, tag-list)` entry type used in merge helpers
    /// throughout the progress/subset tests below.
    type HashTagEntries = Vec<(Hash, Vec<(naiad_core::Tag, Option<String>)>)>;

    /// Helper: an in-memory db with `n` files inserted into service `svc`.
    fn progress_fixture(n: usize) -> (Db, i64, Vec<Hash>) {
        use naiad_core::{FileRecord, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("ptr", "http://x", None).unwrap();
        let marker = db.next_scan_marker().unwrap();
        let hashes: Vec<Hash> = (0..n)
            .map(|i| hash_bytes(format!("progress-file-{i}").as_bytes()))
            .collect();
        for (i, h) in hashes.iter().enumerate() {
            db.insert_file(
                &FileRecord::new(*h, format!("/lib/{i}").into(), 1, Some(1)),
                marker,
            )
            .unwrap();
        }
        (db, svc, hashes)
    }

    /// Test 1 (#270): progress callback fires at the right cadence.
    /// With `stride = 4` and `4*4 + 3 = 19` files:
    /// - Pass 1 (Interning): ticks at 4, 8, 12, 16 + final at 19 → 5 calls.
    /// - Pass 2 (Writing):   ticks at 4, 8, 12, 16 + final at 19 → 5 calls.
    ///
    /// Total = 10 calls. `done` is monotonic and the final `done == total`.
    #[test]
    fn progress_callback_fires_at_stride_cadence() {
        use naiad_core::Tag;
        const STRIDE: usize = 4;
        let n = 4 * STRIDE + 3; // 19 files
        let (db, svc, hashes) = progress_fixture(n);
        // All files have one tag each.
        let entries: HashTagEntries = hashes
            .iter()
            .map(|h| (*h, vec![(Tag::parse("t:x").unwrap(), None)]))
            .collect();

        let mut calls: Vec<MergeProgress> = Vec::new();
        let stats = db
            .merge_for_files_masked_stride(
                svc,
                &hashes,
                &entries,
                Some(domain_bit("blake3")),
                Some(&mut |p: MergeProgress| calls.push(p)),
                STRIDE,
                std::time::Duration::from_secs(3600),
                APPLY_COMMIT_CHUNK,
                None,
            )
            .unwrap();

        let interning: Vec<_> = calls
            .iter()
            .filter(|p| p.sub == MergeSub::Interning)
            .collect();
        let writing: Vec<_> = calls
            .iter()
            .filter(|p| p.sub == MergeSub::Writing)
            .collect();

        // 4 mid-loop + 1 final per pass.
        assert_eq!(interning.len(), 5, "interning: 4 mid + 1 final");
        assert_eq!(writing.len(), 5, "writing: 4 mid + 1 final");

        // done is monotonic.
        for w in interning.windows(2) {
            assert!(w[0].files_done <= w[1].files_done, "interning monotonic");
        }
        for w in writing.windows(2) {
            assert!(w[0].files_done <= w[1].files_done, "writing monotonic");
        }

        // Final tick carries the true total.
        let last_i = interning.last().unwrap();
        let last_w = writing.last().unwrap();
        assert_eq!(last_i.files_total, n as u64);
        assert_eq!(last_w.files_total, n as u64);
        assert_eq!(last_w.files_done, n as u64, "writing final done == total");

        // Final writing tick carries the correct mapping count.
        assert_eq!(
            last_w.mappings, stats.mappings,
            "final mappings match stats"
        );
    }

    /// #280 §8.3: the time floor fires a tick per item independently of the
    /// stride. A huge stride means no stride boundary is ever hit for this
    /// fixture; a zero interval makes every per-item site "due", so we get one
    /// tick per item per pass, and `files_done` stays monotonic.
    #[test]
    fn time_tick_fires_independently_of_stride() {
        use naiad_core::Tag;
        let n = 6;
        let (db, svc, hashes) = progress_fixture(n);
        let entries: HashTagEntries = hashes
            .iter()
            .map(|h| (*h, vec![(Tag::parse("t:x").unwrap(), None)]))
            .collect();

        let mut calls: Vec<MergeProgress> = Vec::new();
        db.merge_for_files_masked_stride(
            svc,
            &hashes,
            &entries,
            Some(domain_bit("blake3")),
            Some(&mut |p: MergeProgress| calls.push(p)),
            1_000_000,                         // huge stride: no stride tick fires
            std::time::Duration::from_secs(0), // zero floor: every item is due
            APPLY_COMMIT_CHUNK,
            None,
        )
        .unwrap();

        let interning: Vec<_> = calls
            .iter()
            .filter(|p| p.sub == MergeSub::Interning)
            .collect();
        let writing: Vec<_> = calls
            .iter()
            .filter(|p| p.sub == MergeSub::Writing)
            .collect();

        // One per item + one unconditional final tick per pass.
        assert_eq!(
            interning.len(),
            n + 1,
            "interning: one time tick per item + final"
        );
        assert_eq!(
            writing.len(),
            n + 1,
            "writing: one time tick per item + final"
        );

        for w in interning.windows(2) {
            assert!(
                w[0].files_done <= w[1].files_done,
                "interning monotonic under time ticks"
            );
        }
        for w in writing.windows(2) {
            assert!(
                w[0].files_done <= w[1].files_done,
                "writing monotonic under time ticks"
            );
        }
        assert_eq!(
            writing.last().unwrap().files_done,
            n as u64,
            "final done == total"
        );
    }

    /// #280 §8.4: a huge interval + small stride reproduces today's stride-only
    /// cadence exactly (the time floor never fires) — back-compat guard.
    #[test]
    fn huge_interval_is_stride_only() {
        use naiad_core::Tag;
        const STRIDE: usize = 4;
        let n = 4 * STRIDE + 3; // 19 files
        let (db, svc, hashes) = progress_fixture(n);
        let entries: HashTagEntries = hashes
            .iter()
            .map(|h| (*h, vec![(Tag::parse("t:x").unwrap(), None)]))
            .collect();

        let mut calls: Vec<MergeProgress> = Vec::new();
        db.merge_for_files_masked_stride(
            svc,
            &hashes,
            &entries,
            Some(domain_bit("blake3")),
            Some(&mut |p: MergeProgress| calls.push(p)),
            STRIDE,
            std::time::Duration::from_secs(3600), // never elapses in-test
            APPLY_COMMIT_CHUNK,
            None,
        )
        .unwrap();

        let interning = calls
            .iter()
            .filter(|p| p.sub == MergeSub::Interning)
            .count();
        let writing = calls.iter().filter(|p| p.sub == MergeSub::Writing).count();
        assert_eq!(interning, 5, "4 stride + 1 final, no time ticks");
        assert_eq!(writing, 5, "4 stride + 1 final, no time ticks");
    }

    /// #280 §8.1 (headline): a mid-merge failure after at least one chunk
    /// boundary leaves that chunk's files durable and the rest untouched, and a
    /// clean re-pull converges (idempotent completion). Watch this FAIL against
    /// the single-transaction code (empty committed prefix), then PASS once
    /// chunked commits land.
    #[test]
    fn committed_prefix_survives_mid_merge_failure() {
        use naiad_core::Tag;
        let n = 10;
        let (db, svc, hashes) = progress_fixture(n);
        let entries: HashTagEntries = hashes
            .iter()
            .enumerate()
            .map(|(i, h)| (*h, vec![(Tag::parse(&format!("t:f{i}")).unwrap(), None)]))
            .collect();

        // Commit every 4 files; fail at writing_done == 6 (mid second chunk,
        // after [0,4) committed). progress_fixture inserts files in hash order,
        // so file ids ascend with the hash index — the committed prefix is
        // hashes[0..4] both before and after the Task-4 file_id sort.
        let res = db.merge_for_files_masked_stride(
            svc,
            &hashes,
            &entries,
            Some(domain_bit("blake3")),
            None,
            APPLY_PROGRESS_STRIDE,
            std::time::Duration::from_secs(3600),
            4,
            Some(6),
        );
        assert!(res.is_err(), "injected failure must surface as Err");

        for (i, hash) in hashes.iter().enumerate() {
            let fid = db.file_id_by_hash(hash).unwrap().unwrap();
            let tags: Vec<String> = db
                .tags_of(fid)
                .unwrap()
                .iter()
                .map(|t| t.to_string())
                .collect();
            if i < 4 {
                assert_eq!(
                    tags,
                    vec![format!("t:f{i}")],
                    "file {i} committed before failure"
                );
            } else {
                assert_eq!(tags.len(), 0, "file {i} rolled back");
            }
        }

        // Clean re-pull converges to every file tagged.
        db.merge_pulled_mappings_for_files_in_domain(svc, &hashes, "blake3", &entries)
            .unwrap();
        for (i, hash) in hashes.iter().enumerate() {
            let fid = db.file_id_by_hash(hash).unwrap().unwrap();
            let tags: Vec<String> = db
                .tags_of(fid)
                .unwrap()
                .iter()
                .map(|t| t.to_string())
                .collect();
            assert_eq!(
                tags,
                vec![format!("t:f{i}")],
                "file {i} present after re-pull"
            );
        }
    }

    /// #280 §8.2: chunking must not change the result. Small chunk (many
    /// commits) vs one transaction (chunk > n) produce identical MergeStats and
    /// identical per-file tags.
    #[test]
    fn chunked_commits_do_not_change_result() {
        use naiad_core::Tag;
        let n = 10;
        fn entries_for(hashes: &[Hash]) -> HashTagEntries {
            hashes
                .iter()
                .enumerate()
                .map(|(i, h)| (*h, vec![(Tag::parse(&format!("t:f{i}")).unwrap(), None)]))
                .collect()
        }

        let (db1, svc1, h1) = progress_fixture(n);
        let e1 = entries_for(&h1);
        let s1 = db1
            .merge_for_files_masked_stride(
                svc1,
                &h1,
                &e1,
                Some(domain_bit("blake3")),
                None,
                APPLY_PROGRESS_STRIDE,
                std::time::Duration::from_secs(3600),
                3,
                None,
            )
            .unwrap();

        let (db2, svc2, h2) = progress_fixture(n);
        let e2 = entries_for(&h2);
        let s2 = db2
            .merge_for_files_masked_stride(
                svc2,
                &h2,
                &e2,
                Some(domain_bit("blake3")),
                None,
                APPLY_PROGRESS_STRIDE,
                std::time::Duration::from_secs(3600),
                usize::MAX,
                None,
            )
            .unwrap();

        assert_eq!(s1, s2, "MergeStats identical regardless of chunking");
        for i in 0..n {
            let f1 = db1.file_id_by_hash(&h1[i]).unwrap().unwrap();
            let f2 = db2.file_id_by_hash(&h2[i]).unwrap().unwrap();
            let t1: Vec<String> = db1
                .tags_of(f1)
                .unwrap()
                .iter()
                .map(|t| t.to_string())
                .collect();
            let t2: Vec<String> = db2
                .tags_of(f2)
                .unwrap()
                .iter()
                .map(|t| t.to_string())
                .collect();
            assert_eq!(t1, t2, "file {i} tags identical");
        }
    }

    /// #280 §8.7: the cache guard restores the prior cache_size after a
    /// successful merge.
    #[test]
    fn cache_size_restored_on_success() {
        use naiad_core::Tag;
        let (db, svc, hashes) = progress_fixture(3);
        let entries: HashTagEntries = hashes
            .iter()
            .map(|h| (*h, vec![(Tag::parse("t:x").unwrap(), None)]))
            .collect();
        db.merge_pulled_mappings_for_files_in_domain(svc, &hashes, "blake3", &entries)
            .unwrap();
        let cache_size: i64 = db
            .conn
            .query_row("PRAGMA cache_size", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            cache_size, -32768,
            "cache_size restored to open-time default"
        );
    }

    /// #280 §8.7: the guard's Drop restores cache_size even when the merge
    /// returns Err (unwind path). Uses the Task-2 `fail_at` seam.
    #[test]
    fn cache_size_restored_on_error() {
        use naiad_core::Tag;
        let (db, svc, hashes) = progress_fixture(5);
        let entries: HashTagEntries = hashes
            .iter()
            .map(|h| (*h, vec![(Tag::parse("t:x").unwrap(), None)]))
            .collect();
        let res = db.merge_for_files_masked_stride(
            svc,
            &hashes,
            &entries,
            Some(domain_bit("blake3")),
            None,
            APPLY_PROGRESS_STRIDE,
            std::time::Duration::from_secs(3600),
            APPLY_COMMIT_CHUNK,
            Some(2), // fail after 2 files
        );
        assert!(res.is_err(), "injected failure surfaces as Err");
        let cache_size: i64 = db
            .conn
            .query_row("PRAGMA cache_size", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cache_size, -32768, "cache_size restored on the unwind path");
    }

    /// #280 §8.6: the file_id sort does not change the merge result. Every file
    /// still gets exactly its tag; MergeStats is one mapping per file.
    #[test]
    fn sorted_pass2_preserves_result() {
        use naiad_core::Tag;
        let n = 8;
        let (db, svc, hashes) = progress_fixture(n);
        let entries: HashTagEntries = hashes
            .iter()
            .enumerate()
            .map(|(i, h)| (*h, vec![(Tag::parse(&format!("t:f{i}")).unwrap(), None)]))
            .collect();
        let stats = db
            .merge_pulled_mappings_for_files_in_domain(svc, &hashes, "blake3", &entries)
            .unwrap();
        assert_eq!(stats.mappings, n as u64, "one mapping per file");
        for (i, hash) in hashes.iter().enumerate() {
            let fid = db.file_id_by_hash(hash).unwrap().unwrap();
            let tags: Vec<String> = db
                .tags_of(fid)
                .unwrap()
                .iter()
                .map(|t| t.to_string())
                .collect();
            assert_eq!(
                tags,
                vec![format!("t:f{i}")],
                "file {i} correct after sorted Pass 2"
            );
        }
    }

    /// #280 §8.6: hashes requested but absent from entries/the library go through
    /// the trailing unresolved pass — still visited (no crash), add no mappings,
    /// and are not counted as matched.
    #[test]
    fn sorted_pass2_handles_unresolved_hashes() {
        use naiad_core::{Tag, hash_bytes};
        let n = 4;
        let (db, svc, hashes) = progress_fixture(n);
        let mut with_ghost = hashes.clone();
        with_ghost.push(hash_bytes(b"absent-from-library")); // in `hashes`, not in lib
        let entries: HashTagEntries = hashes
            .iter()
            .enumerate()
            .map(|(i, h)| (*h, vec![(Tag::parse(&format!("t:f{i}")).unwrap(), None)]))
            .collect();
        let stats = db
            .merge_pulled_mappings_for_files_in_domain(svc, &with_ghost, "blake3", &entries)
            .unwrap();
        assert_eq!(stats.mappings, n as u64, "ghost hash adds no mappings");
        assert_eq!(
            stats.matched_files, n as u64,
            "only resolvable files matched"
        );
        for (i, hash) in hashes.iter().enumerate() {
            let fid = db.file_id_by_hash(hash).unwrap().unwrap();
            let tags: Vec<String> = db
                .tags_of(fid)
                .unwrap()
                .iter()
                .map(|t| t.to_string())
                .collect();
            assert_eq!(
                tags,
                vec![format!("t:f{i}")],
                "file {i} correct despite ghost hash"
            );
        }
    }

    /// Test 2 (#270): `progress = None` is byte-identical to the pre-#270
    /// behaviour. Run the same merge with and without a callback; the returned
    /// `MergeStats` must be equal, and the load-bearing SQL is unchanged.
    #[test]
    fn progress_none_behavior_unchanged() {
        use naiad_core::Tag;
        let n = 10;
        let (db1, svc1, hashes) = progress_fixture(n);
        let (db2, svc2, _) = {
            // Insert the same files into a second db for the baseline.
            use naiad_core::FileRecord;
            let db = Db::open_in_memory().unwrap();
            let svc = db.add_shared_service("ptr", "http://x", None).unwrap();
            let marker = db.next_scan_marker().unwrap();
            for (i, h) in hashes.iter().enumerate() {
                db.insert_file(
                    &FileRecord::new(*h, format!("/lib/{i}").into(), 1, Some(1)),
                    marker,
                )
                .unwrap();
            }
            (db, svc, ())
        };
        let entries: HashTagEntries = hashes
            .iter()
            .map(|h| (*h, vec![(Tag::parse("t:y").unwrap(), None)]))
            .collect();

        // With callback (progress = Some).
        let mut recorded = Vec::new();
        let with_progress = db1
            .merge_pulled_mappings_for_files_in_domain_with_progress(
                svc1,
                &hashes,
                "blake3",
                &entries,
                Some(&mut |p: MergeProgress| recorded.push(p)),
            )
            .unwrap();

        // Without callback (progress = None), same merge.
        let without = db2
            .merge_pulled_mappings_for_files_in_domain(svc2, &hashes, "blake3", &entries)
            .unwrap();

        assert_eq!(
            with_progress, without,
            "stats identical with and without callback"
        );
        assert!(!recorded.is_empty(), "callback was called at least once");
    }

    /// Test 3 (#270): covered-subset apply is correct and idempotent (#270 §5.3).
    /// Merging a subset of hashes, then the complement, yields the same result
    /// as a single full merge. Files in the un-fetched subset are NOT retracted
    /// when only a partial subset is applied. Re-applying an overlap is a no-op.
    #[test]
    fn covered_subset_apply_correct_and_idempotent() {
        use naiad_core::Tag;

        // Two files: a and b. We'll apply a subset containing only `a`, then `b`.
        let (db, svc, hashes) = progress_fixture(2);
        let a = hashes[0];
        let b = hashes[1];

        let tag_a = Tag::parse("t:only-a").unwrap();
        let tag_b = Tag::parse("t:only-b").unwrap();
        let entries_a: HashTagEntries = vec![(a, vec![(tag_a.clone(), None)])];
        let entries_b: HashTagEntries = vec![(b, vec![(tag_b.clone(), None)])];
        let entries_all: HashTagEntries = vec![
            (a, vec![(tag_a.clone(), None)]),
            (b, vec![(tag_b.clone(), None)]),
        ];

        // Step 1: merge only file `a`'s subset. File `b` is not in `hashes`, so
        // it must be untouched — authoritative only for the requested subset.
        db.merge_pulled_mappings_for_files_in_domain(svc, &[a], "blake3", &entries_a)
            .unwrap();
        let fid_b = db.file_id_by_hash(&b).unwrap().unwrap();
        assert_eq!(
            db.tags_of(fid_b).unwrap().len(),
            0,
            "b is untouched after a-only merge"
        );

        // Step 2: merge only file `b`'s subset.
        db.merge_pulled_mappings_for_files_in_domain(svc, &[b], "blake3", &entries_b)
            .unwrap();

        // Both files should now have their respective tags.
        let fid_a = db.file_id_by_hash(&a).unwrap().unwrap();
        let a_tags: Vec<String> = db
            .tags_of(fid_a)
            .unwrap()
            .iter()
            .map(|t| t.to_string())
            .collect();
        let b_tags: Vec<String> = db
            .tags_of(fid_b)
            .unwrap()
            .iter()
            .map(|t| t.to_string())
            .collect();
        assert_eq!(
            a_tags,
            vec!["t:only-a"],
            "a has its tag after subset merges"
        );
        assert_eq!(
            b_tags,
            vec!["t:only-b"],
            "b has its tag after subset merges"
        );

        // Step 3: compare with a reference db that did a single full merge.
        let (db2, svc2, hashes2) = progress_fixture(2);
        db2.merge_pulled_mappings_for_files_in_domain(svc2, &hashes2, "blake3", &entries_all)
            .unwrap();
        let fid_a2 = db2.file_id_by_hash(&hashes2[0]).unwrap().unwrap();
        let fid_b2 = db2.file_id_by_hash(&hashes2[1]).unwrap().unwrap();
        let a_tags2: Vec<String> = db2
            .tags_of(fid_a2)
            .unwrap()
            .iter()
            .map(|t| t.to_string())
            .collect();
        let b_tags2: Vec<String> = db2
            .tags_of(fid_b2)
            .unwrap()
            .iter()
            .map(|t| t.to_string())
            .collect();
        assert_eq!(a_tags, a_tags2, "subset union == full merge for a");
        assert_eq!(b_tags, b_tags2, "subset union == full merge for b");

        // Step 4: re-apply overlap is idempotent (zero net change).
        let again = db
            .merge_pulled_mappings_for_files_in_domain(svc, &[a], "blake3", &entries_a)
            .unwrap();
        assert_eq!(again.mappings, 0, "re-apply of same subset is a no-op");
    }

    #[test]
    fn relation_completion_merges_alias_counts() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        // canonical `character:samus`; aliases `samus_aran`, `samus`.
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let a1 = db.intern_tag(&Tag::parse("samus_aran").unwrap()).unwrap();
        let a2 = db.intern_tag(&Tag::parse("samus").unwrap()).unwrap();
        db.add_sibling(a1, ideal, local).unwrap();
        db.add_sibling(a2, ideal, local).unwrap();
        // raw counts: ideal 1, a1 2, a2 3  -> merged 6.
        let f1 = insert_named(&db, b"c1", "c1.png");
        tag_file(&db, f1, local, "character:samus");
        let f2 = insert_named(&db, b"c2", "c2.png");
        tag_file(&db, f2, local, "samus_aran");
        let f3 = insert_named(&db, b"c3", "c3.png");
        tag_file(&db, f3, local, "samus_aran");
        let f4 = insert_named(&db, b"c4", "c4.png");
        tag_file(&db, f4, local, "samus");
        let f5 = insert_named(&db, b"c5", "c5.png");
        tag_file(&db, f5, local, "samus");
        let f6 = insert_named(&db, b"c6", "c6.png");
        tag_file(&db, f6, local, "samus");

        let services = db.included_services(ReadScope::Merged).unwrap();
        let overlay = db.relation_completion(&services).unwrap();
        assert!(!overlay.is_empty());
        assert_eq!(overlay.canonical_of(a1), Some(ideal));
        assert_eq!(overlay.canonical_of(a2), Some(ideal));
        assert_eq!(
            overlay.canonical_of(ideal),
            None,
            "the canonical is not an alias"
        );
        assert_eq!(overlay.merged_count(ideal), Some(6));
    }

    #[test]
    fn relation_completion_is_empty_without_siblings() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let f = insert_named(&db, b"n1", "n1.png");
        tag_file(&db, f, local, "character:samus");
        let services = db.included_services(ReadScope::Merged).unwrap();
        let overlay = db.relation_completion(&services).unwrap();
        assert!(overlay.is_empty());
    }

    // ── A3: relation-aware complete_tags merge tests ──────────────────────────

    fn suggestion_names(rows: &[TagSuggestion]) -> Vec<String> {
        rows.iter()
            .map(|s| {
                Tag {
                    namespace: s.namespace.clone(),
                    subtag: s.subtag.clone(),
                }
                .to_string()
            })
            .collect()
    }

    #[test]
    fn complete_tags_merges_alias_into_canonical_row() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let alias = db
            .intern_tag(&Tag::parse("character:samus_aran").unwrap())
            .unwrap();
        db.add_sibling(alias, ideal, local).unwrap();
        // ideal raw 1, alias raw 2 -> merged 3.
        let f1 = insert_named(&db, b"m1", "m1.png");
        tag_file(&db, f1, local, "character:samus");
        let f2 = insert_named(&db, b"m2", "m2.png");
        tag_file(&db, f2, local, "character:samus_aran");
        let f3 = insert_named(&db, b"m3", "m3.png");
        tag_file(&db, f3, local, "character:samus_aran");
        let rows = db
            .complete_tags("character:samus", 20, CompletionMode::Prefix)
            .unwrap();
        // Only the canonical appears, and its count is the merged 3.
        assert_eq!(suggestion_names(&rows), vec!["character:samus".to_string()]);
        assert_eq!(rows[0].count, 3);
    }

    #[test]
    fn complete_tags_alias_spelling_surfaces_canonical() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let alias = db.intern_tag(&Tag::parse("samus_aran").unwrap()).unwrap();
        db.add_sibling(alias, ideal, local).unwrap();
        let f = insert_named(&db, b"s1", "s1.png");
        tag_file(&db, f, local, "samus_aran");
        // Typing the alias spelling surfaces the canonical, never the alias row.
        let rows = db
            .complete_tags("samus_a", 20, CompletionMode::Prefix)
            .unwrap();
        assert_eq!(suggestion_names(&rows), vec!["character:samus".to_string()]);
        assert_eq!(rows[0].count, 1);
    }

    #[test]
    fn complete_tags_zero_raw_ideal_completes_but_zero_raw_parent_does_not() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        // Ideal `character:samus` has ZERO raw mappings; all usage is the alias.
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let alias = db.intern_tag(&Tag::parse("samus_aran").unwrap()).unwrap();
        db.add_sibling(alias, ideal, local).unwrap();
        // Parent `series:metroid` has zero raw mappings (umbrella).
        let parent = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        db.add_parent(ideal, parent, local).unwrap();
        let f = insert_named(&db, b"z1", "z1.png");
        tag_file(&db, f, local, "samus_aran");
        // Ideal completes (merged 1 via its alias).
        let samus = db
            .complete_tags("character:sam", 20, CompletionMode::Prefix)
            .unwrap();
        assert_eq!(
            suggestion_names(&samus),
            vec!["character:samus".to_string()]
        );
        // Bare parent does NOT complete (absent from base scan, never injected).
        let metroid = db
            .complete_tags("series:met", 20, CompletionMode::Prefix)
            .unwrap();
        assert!(metroid.is_empty(), "zero-raw parent must not complete");
    }

    // ── #116: alias_source on alias-surfaced completion rows ─────────────────

    #[test]
    fn complete_tags_alias_surfaced_row_carries_alias_source() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let alias = db.intern_tag(&Tag::parse("samus_aran").unwrap()).unwrap();
        db.add_sibling(alias, ideal, local).unwrap();
        let f = insert_named(&db, b"as1", "as1.png");
        tag_file(&db, f, local, "samus_aran");
        // Fragment matches only the alias -> canonical injected via step 4.
        let rows = db
            .complete_tags("samus_a", 20, CompletionMode::Prefix)
            .unwrap();
        assert_eq!(suggestion_names(&rows), vec!["character:samus".to_string()]);
        assert_eq!(rows[0].alias_source.as_deref(), Some("samus_aran"));
    }

    #[test]
    fn complete_tags_alias_source_prefers_highest_raw_count() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let a1 = db.intern_tag(&Tag::parse("samus_aran").unwrap()).unwrap();
        let a2 = db.intern_tag(&Tag::parse("samus_a").unwrap()).unwrap();
        db.add_sibling(a1, ideal, local).unwrap();
        db.add_sibling(a2, ideal, local).unwrap();
        // a1 raw 1, a2 raw 2 -> a2 wins.
        let f1 = insert_named(&db, b"hp1", "hp1.png");
        tag_file(&db, f1, local, "samus_aran");
        let f2 = insert_named(&db, b"hp2", "hp2.png");
        tag_file(&db, f2, local, "samus_a");
        let f3 = insert_named(&db, b"hp3", "hp3.png");
        tag_file(&db, f3, local, "samus_a");
        let rows = db
            .complete_tags("samus_", 20, CompletionMode::Prefix)
            .unwrap();
        assert_eq!(suggestion_names(&rows), vec!["character:samus".to_string()]);
        assert_eq!(rows[0].alias_source.as_deref(), Some("samus_a"));
    }

    #[test]
    fn complete_tags_alias_source_tie_breaks_lexicographically() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let a1 = db.intern_tag(&Tag::parse("samus_zeta").unwrap()).unwrap();
        let a2 = db.intern_tag(&Tag::parse("samus_alpha").unwrap()).unwrap();
        db.add_sibling(a1, ideal, local).unwrap();
        db.add_sibling(a2, ideal, local).unwrap();
        // Equal raw counts (1 each) -> lexicographically smallest wins.
        let f1 = insert_named(&db, b"tb1", "tb1.png");
        tag_file(&db, f1, local, "samus_zeta");
        let f2 = insert_named(&db, b"tb2", "tb2.png");
        tag_file(&db, f2, local, "samus_alpha");
        let rows = db
            .complete_tags("samus_", 20, CompletionMode::Prefix)
            .unwrap();
        assert_eq!(rows[0].alias_source.as_deref(), Some("samus_alpha"));
    }

    #[test]
    fn complete_tags_direct_match_has_no_alias_source() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let alias = db
            .intern_tag(&Tag::parse("character:samus_aran").unwrap())
            .unwrap();
        db.add_sibling(alias, ideal, local).unwrap();
        let f1 = insert_named(&db, b"dm1", "dm1.png");
        tag_file(&db, f1, local, "character:samus");
        let f2 = insert_named(&db, b"dm2", "dm2.png");
        tag_file(&db, f2, local, "character:samus_aran");
        // Fragment matches the canonical directly (and the alias too) -> the
        // canonical row is a step-1 direct emit and must NOT be dressed up.
        let rows = db
            .complete_tags("character:samus", 20, CompletionMode::Prefix)
            .unwrap();
        assert_eq!(suggestion_names(&rows), vec!["character:samus".to_string()]);
        assert_eq!(rows[0].alias_source, None);
    }

    #[test]
    fn complete_tags_ideal_name_match_has_no_alias_source() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        // Zero-raw ideal: all usage is the alias; fragment matches the IDEAL name
        // (step-3 injection), so no alias_source even though an alias exists.
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let alias = db.intern_tag(&Tag::parse("samus_aran").unwrap()).unwrap();
        db.add_sibling(alias, ideal, local).unwrap();
        let f = insert_named(&db, b"in1", "in1.png");
        tag_file(&db, f, local, "samus_aran");
        let rows = db
            .complete_tags("character:sam", 20, CompletionMode::Prefix)
            .unwrap();
        assert_eq!(suggestion_names(&rows), vec!["character:samus".to_string()]);
        assert_eq!(rows[0].alias_source, None);
    }

    #[test]
    fn complete_tags_namespaced_alias_source_round_trip() {
        // Namespaced alias → alias_source must carry the full "namespace:subtag" form.
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let alias = db
            .intern_tag(&Tag::parse("character:samus_aran").unwrap())
            .unwrap();
        db.add_sibling(alias, ideal, local).unwrap();
        let f = insert_named(&db, b"ns1", "ns1.png");
        tag_file(&db, f, local, "character:samus_aran");
        // Fragment matches only the alias, not the canonical.
        let rows = db
            .complete_tags("character:samus_a", 20, CompletionMode::Prefix)
            .unwrap();
        assert_eq!(suggestion_names(&rows), vec!["character:samus".to_string()]);
        assert_eq!(
            rows[0].alias_source.as_deref(),
            Some("character:samus_aran")
        );
    }

    #[test]
    fn complete_tags_overlay_only_alias_sets_alias_source() {
        // Alias with raw 0 (never file-tagged) still supplies alias_source when it
        // surfaces the canonical via the step-2 overlay name scan.
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let alias = db.intern_tag(&Tag::parse("metroid_lady").unwrap()).unwrap();
        db.add_sibling(alias, ideal, local).unwrap();
        // Tag the canonical directly so merged_count(canon) = 1 and step-4
        // injection fires; do NOT tag the alias — it stays at raw 0.
        let f = insert_named(&db, b"oo1", "oo1.png");
        tag_file(&db, f, local, "character:samus");
        // Fragment matches only the alias name — canonical is not in the base scan.
        let rows = db
            .complete_tags("metroid_l", 20, CompletionMode::Prefix)
            .unwrap();
        assert_eq!(suggestion_names(&rows), vec!["character:samus".to_string()]);
        assert_eq!(rows[0].alias_source.as_deref(), Some("metroid_lady"));
    }

    #[test]
    fn complete_tags_double_counts_file_with_canonical_and_alias() {
        // Intended approximation: one file carrying BOTH raws counts twice.
        // Exact per-file dedup would need COUNT(DISTINCT) per candidate per
        // keystroke; the sum reads as "mapping examples backing this concept".
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let alias = db.intern_tag(&Tag::parse("samus_aran").unwrap()).unwrap();
        db.add_sibling(alias, ideal, local).unwrap();
        let f = insert_named(&db, b"d1", "d1.png");
        tag_file(&db, f, local, "character:samus");
        tag_file(&db, f, local, "samus_aran");
        let rows = db
            .complete_tags("character:samus", 20, CompletionMode::Prefix)
            .unwrap();
        // raw(ideal)=1 + raw(alias)=1 = 2, though only one file is involved.
        assert_eq!(rows[0].count, 2);
    }

    #[test]
    fn complete_tags_no_relations_uses_plain_scan() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let f1 = insert_named(&db, b"p1", "p1.png");
        tag_file(&db, f1, local, "character:samus");
        let f2 = insert_named(&db, b"p2", "p2.png");
        tag_file(&db, f2, local, "character:sam");
        let rows = db
            .complete_tags("character:sam", 20, CompletionMode::Prefix)
            .unwrap();
        let mut names = suggestion_names(&rows);
        names.sort();
        assert_eq!(
            names,
            vec!["character:sam".to_string(), "character:samus".to_string()]
        );
    }

    #[test]
    fn tag_relations_sections_totals_and_via_alias() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let a1 = db.intern_tag(&Tag::parse("samus_aran").unwrap()).unwrap();
        let a2 = db.intern_tag(&Tag::parse("samus").unwrap()).unwrap();
        db.add_sibling(a1, ideal, local).unwrap();
        db.add_sibling(a2, ideal, local).unwrap();
        let parent = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        db.add_parent(ideal, parent, local).unwrap();
        // Give a1 raw counts so ranking is observable.
        let g = insert_named(&db, b"g1", "g1.png");
        tag_file(&db, g, local, "samus_aran");
        // A file carrying the alias raw -> via_alias true.
        let f = insert_named(&db, b"tf", "tf.png");
        tag_file(&db, f, local, "samus_aran");

        let rel = db
            .tag_relations(
                &Tag::parse("character:samus").unwrap(),
                Some(f),
                ReadScope::Merged,
                10,
            )
            .unwrap();
        assert_eq!(rel.canonical.to_string(), "character:samus");
        assert!(rel.via_alias, "file carries an alias raw");
        assert_eq!(rel.aliases.total, 2);
        let alias_tags: Vec<String> = rel
            .aliases
            .items
            .iter()
            .map(|i| i.tag.to_string())
            .collect();
        assert!(alias_tags.contains(&"samus_aran".to_string()));
        assert!(alias_tags.contains(&"samus".to_string()));
        // Alias rows show their OWN raw mapping count, not the canonical's merged
        // total: raw(samus_aran)=2 (two files carry that exact spelling),
        // raw(samus)=0 (never used as a raw spelling; hidden in the UI). Ranked
        // count desc, so samus_aran precedes samus.
        assert_eq!(rel.aliases.items[0].tag.to_string(), "samus_aran");
        assert_eq!(rel.aliases.items[0].count, 2);
        assert_eq!(rel.aliases.items[1].tag.to_string(), "samus");
        assert_eq!(rel.aliases.items[1].count, 0);
        // Top-level count = merged count of character:samus.
        assert_eq!(rel.count, 2);
        assert_eq!(rel.parents.total, 1);
        assert_eq!(rel.parents.items[0].tag.to_string(), "series:metroid");
        assert!(rel.children.items.is_empty());

        // No file -> via_alias false, sections still resolve.
        let no_file = db
            .tag_relations(
                &Tag::parse("character:samus").unwrap(),
                None,
                ReadScope::Merged,
                10,
            )
            .unwrap();
        assert!(!no_file.via_alias);
        assert_eq!(no_file.aliases.total, 2);
        assert_eq!(no_file.count, 2);
    }

    /// Alias rows show their *own* raw mapping count, which is 0 when the
    /// spelling is never used directly (the common case, since files are stored
    /// canonical). The UI hides a 0 count; the informative signal is how many
    /// aliases exist (`aliases.total`), not the per-alias number. The canonical's
    /// own top-level count stays the merged value. This replaced the earlier
    /// behavior where every alias showed the identical canonical merged total.
    #[test]
    fn tag_relations_alias_shows_own_raw_count() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let canonical = db
            .intern_tag(&Tag::parse("creator:tamyra").unwrap())
            .unwrap();
        let alias = db
            .intern_tag(&Tag::parse("artist:tamyra").unwrap())
            .unwrap();
        db.add_sibling(alias, canonical, local).unwrap();
        // Only the canonical is mapped; the alias has 0 raw mappings.
        let f = insert_named(&db, b"af", "af.png");
        tag_file(&db, f, local, "creator:tamyra");

        let rel = db
            .tag_relations(
                &Tag::parse("creator:tamyra").unwrap(),
                None,
                ReadScope::Merged,
                10,
            )
            .unwrap();
        // Top-level count = merged(creator:tamyra) = raw(creator:tamyra=1) = 1.
        assert_eq!(rel.count, 1, "canonical count");
        assert_eq!(rel.aliases.total, 1, "one alternate spelling");
        assert_eq!(rel.aliases.items.len(), 1);
        assert_eq!(rel.aliases.items[0].tag.to_string(), "artist:tamyra");
        // Alias shows its own raw count (0), which the UI hides.
        assert_eq!(
            rel.aliases.items[0].count, 0,
            "alias shows its own raw count, not the merged total"
        );
    }

    /// Regression: a parent tag that itself has an alias must show its own
    /// merged count in the parent row.
    #[test]
    fn tag_relations_parent_with_alias_shows_merged_count() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let child = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let parent = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        let parent_alias = db.intern_tag(&Tag::parse("metroid").unwrap()).unwrap();
        db.add_sibling(parent_alias, parent, local).unwrap();
        db.add_parent(child, parent, local).unwrap();
        // Map files via the parent alias only (parent itself has 0 raw).
        for i in 0u8..3 {
            let pf = insert_named(&db, &[i, 0xaa], &format!("pf{i}.png"));
            tag_file(&db, pf, local, "metroid");
        }

        let rel = db
            .tag_relations(
                &Tag::parse("character:samus").unwrap(),
                None,
                ReadScope::Merged,
                10,
            )
            .unwrap();
        assert_eq!(rel.parents.items.len(), 1);
        assert_eq!(rel.parents.items[0].tag.to_string(), "series:metroid");
        // Parent row shows merged(series:metroid) = raw(0) + raw(metroid alias=3) = 3.
        assert_eq!(
            rel.parents.items[0].count, 3,
            "parent row shows merged count including its alias"
        );
    }

    #[test]
    fn tag_relations_respects_server_cap() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        for i in 0..12 {
            let a = db
                .intern_tag(&Tag::parse(&format!("alias{i}")).unwrap())
                .unwrap();
            db.add_sibling(a, ideal, local).unwrap();
        }
        let rel = db
            .tag_relations(
                &Tag::parse("character:samus").unwrap(),
                None,
                ReadScope::Merged,
                10,
            )
            .unwrap();
        assert_eq!(rel.aliases.total, 12);
        assert_eq!(rel.aliases.items.len(), 10, "capped server-side");
    }

    #[test]
    fn tag_relations_unknown_tag_is_empty_not_error() {
        let db = Db::open_in_memory().unwrap();
        let rel = db
            .tag_relations(
                &Tag::parse("character:nobody").unwrap(),
                None,
                ReadScope::Merged,
                10,
            )
            .unwrap();
        assert_eq!(rel.canonical.to_string(), "character:nobody");
        assert!(!rel.via_alias);
        assert_eq!(rel.aliases.total, 0);
        assert_eq!(rel.parents.total, 0);
        assert_eq!(rel.children.total, 0);
    }

    #[test]
    fn display_tags_detailed_relations_flag() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let ideal = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let alias = db.intern_tag(&Tag::parse("samus_aran").unwrap()).unwrap();
        db.add_sibling(alias, ideal, local).unwrap();
        let f = insert_named(&db, b"df", "df.png");
        tag_file(&db, f, local, "samus_aran"); // effective character:samus (has alias)
        tag_file(&db, f, local, "meta:solo"); // unrelated
        let rows = db.display_tags_detailed(f, ReadScope::Merged).unwrap();
        let samus = rows
            .iter()
            .find(|r| r.tag.to_string() == "character:samus")
            .unwrap();
        assert!(samus.relations, "canonical with an alias shows the glyph");
        let solo = rows
            .iter()
            .find(|r| r.tag.to_string() == "meta:solo")
            .unwrap();
        assert!(!solo.relations, "unrelated tag has no glyph");
    }

    #[test]
    fn sha256_domain_pull_inputs_covers_only_non_null_sha() {
        use naiad_core::{FileRecord, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let a = hash_bytes(b"file-a");
        let b = hash_bytes(b"file-b");
        db.insert_file(
            &FileRecord::new(a, "/lib/a.png".into(), 6, Some(1)).with_sha256("11".repeat(32)),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        db.insert_file(
            &FileRecord::new(b, "/lib/b.png".into(), 6, Some(1)),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();

        let (keys, map, malformed) = db.sha256_domain_pull_inputs().unwrap();
        assert_eq!(
            keys.len(),
            1,
            "only the file with a sha256 contributes a key"
        );
        assert_eq!(malformed, 0, "no malformed rows");
        assert_eq!(map.get(&"11".repeat(32)).copied(), Some(a));
        assert!(!map.values().any(|h| *h == b), "NULL-sha file excluded");
    }

    // ── Pragma verification ──────────────────────────────────────────────────

    /// Verify that the pragmas added in #135 are actually applied to every
    /// opened Db. Tests the new settings: synchronous=NORMAL (1) and
    /// cache_size=-32768. mmap_size is omitted because SQLite may round it
    /// to a page boundary; journal_mode=WAL requires a real file (covered by
    /// the vacuum_into test which opens with Db::open).
    #[test]
    fn db_init_sets_synchronous_normal_and_cache_size() {
        let db = Db::open_in_memory().unwrap();
        let synchronous: i64 = db
            .conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        // FULL=2, NORMAL=1, OFF=0; we expect NORMAL.
        assert_eq!(
            synchronous, 1,
            "synchronous must be NORMAL (1), got {synchronous}"
        );

        let cache_size: i64 = db
            .conn
            .query_row("PRAGMA cache_size", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            cache_size, -32768,
            "cache_size must be -32768 KiB (32 MiB), got {cache_size}"
        );
    }

    // ── Covering index plan check ────────────────────────────────────────────

    /// Verify that migration 0032 causes the file_ids_with_any_tag query to use
    /// the covering index rather than doing two index lookups plus table reads.
    /// A covering index scan is orders of magnitude faster for large mapping
    /// tables, which is the entire point of this migration.
    #[test]
    fn file_ids_with_any_tag_uses_covering_index() {
        let db = Db::open_in_memory().unwrap();
        // Matches the SQL template in file_ids_with_any_tag; concrete IN values
        // are fine because EXPLAIN QUERY PLAN uses schema only, not data.
        let sql = "EXPLAIN QUERY PLAN
                   SELECT m.file_id, m.tag_id, m.service_id
                     FROM mappings m
                    WHERE m.service_id IN (1) AND m.status = 'current'
                      AND m.tag_id IN (1)";
        let plan: Vec<String> = db
            .conn
            .prepare(sql)
            .unwrap()
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let plan = plan.join(" | ");
        assert!(
            plan.contains("idx_mappings_tag_svc_status_file"),
            "file_ids_with_any_tag must use the covering index, got plan:\n{plan}"
        );
    }

    #[test]
    fn domain_pull_state_is_independent_per_domain() {
        let db = Db::open_in_memory().unwrap();
        let svc = db
            .add_shared_service("dual", "http://repo.test:9090", None)
            .unwrap();

        assert_eq!(db.mapping_cursor(svc, "blake3").unwrap(), None);
        assert_eq!(db.mapping_cursor(svc, "sha256").unwrap(), None);

        db.set_mapping_pull_state(svc, "blake3", 12, 99).unwrap();
        db.set_mapping_pull_state(svc, "sha256", 7, 42).unwrap();

        assert_eq!(db.mapping_cursor(svc, "blake3").unwrap(), Some(12));
        assert_eq!(db.last_pull_file_marker(svc, "blake3").unwrap(), Some(99));
        assert_eq!(db.mapping_cursor(svc, "sha256").unwrap(), Some(7));
        assert_eq!(db.last_pull_file_marker(svc, "sha256").unwrap(), Some(42));

        // Re-setting one domain is an upsert, not a duplicate row.
        db.set_mapping_pull_state(svc, "blake3", 13, 100).unwrap();
        assert_eq!(db.mapping_cursor(svc, "blake3").unwrap(), Some(13));

        // Clearing one domain must not touch the other.
        db.clear_mapping_pull_state(svc, "blake3").unwrap();
        assert_eq!(db.mapping_cursor(svc, "blake3").unwrap(), None);
        assert_eq!(
            db.mapping_cursor(svc, "sha256").unwrap(),
            Some(7),
            "the sha256 cursor must survive a blake3 reset"
        );
    }

    #[test]
    fn migration_33_carries_legacy_cursor_into_blake3_row() {
        // Stop one migration short, write the legacy columns the way a
        // pre-dual-domain client did, then migrate the rest of the way.
        let mut conn = Connection::open_in_memory().unwrap();
        MIGRATIONS.to_version(&mut conn, 32).unwrap();
        conn.execute(
            "INSERT INTO services (name, scope, url) VALUES ('legacy', 'shared', 'http://r:1')",
            [],
        )
        .unwrap();
        let svc: i64 = conn
            .query_row("SELECT id FROM services", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "UPDATE services SET mapping_cursor = 55, last_pull_file_marker = 7 WHERE id = ?1",
            params![svc],
        )
        .unwrap();

        // Stop AT 33: this test is about 0033's carry-forward. Migration 0034
        // deliberately rewinds the state it carries forward, to force one full
        // re-pull that re-establishes per-domain provenance — asserted
        // separately by `migration_0034_backfills_native_and_forces_a_full_repull`.
        MIGRATIONS.to_version(&mut conn, 33).unwrap();

        let (cursor, marker): (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT mapping_cursor, last_pull_file_marker
                 FROM service_domain_pull_state WHERE service_id = ?1 AND domain = 'blake3'",
                params![svc],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(cursor, Some(55), "legacy cursor carried forward");
        assert_eq!(marker, Some(7), "legacy marker carried forward");

        let sha_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM service_domain_pull_state WHERE domain = 'sha256'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sha_rows, 0, "no sha256 state is invented by the migration");

        // A second service whose legacy columns are both NULL must not produce
        // any row — the WHERE filter must hold.
        conn.execute(
            "INSERT INTO services (name, scope, url) VALUES ('null-state', 'shared', 'http://r:2')",
            [],
        )
        .unwrap();
        let total_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM service_domain_pull_state", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            total_rows, 1,
            "only the service with non-null legacy columns should have a row"
        );
    }

    #[test]
    fn drop_service_removes_domain_pull_state() {
        let db = Db::open_in_memory().unwrap();
        let svc = db
            .add_shared_service("gone", "http://repo.test:9090", None)
            .unwrap();
        db.set_mapping_pull_state(svc, "blake3", 3, 4).unwrap();
        db.set_mapping_pull_state(svc, "sha256", 5, 6).unwrap();

        db.drop_service(svc).unwrap();

        assert_eq!(db.mapping_cursor(svc, "blake3").unwrap(), None);
        assert_eq!(db.mapping_cursor(svc, "sha256").unwrap(), None);
    }

    /// `count_files_missing_sha256` counts ALL files with sha256 IS NULL,
    /// regardless of whether they have a present location (#157).
    /// `count_files_missing_sha256_present` is the present-only form for the
    /// backfill-needed decision.
    #[test]
    fn count_files_missing_sha256_includes_offline_files() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.count_files_missing_sha256().unwrap(), 0, "empty library");
        assert_eq!(
            db.count_files_missing_sha256_present().unwrap(),
            0,
            "empty library (present form)"
        );

        let a = naiad_core::hash_bytes(b"a");
        let b = naiad_core::hash_bytes(b"b");
        let c = naiad_core::hash_bytes(b"c");

        // `a` has no sha256 (the #141 shape), `b` has one.
        db.insert_file(
            &naiad_core::FileRecord::new(a, "/lib/a.png".into(), 1, Some(1)),
            1,
        )
        .unwrap();
        db.insert_file(
            &naiad_core::FileRecord::new(b, "/lib/b.png".into(), 1, Some(1))
                .with_sha256("ab".repeat(32)),
            1,
        )
        .unwrap();

        assert_eq!(
            db.count_files_missing_sha256().unwrap(),
            1,
            "only the NULL-sha256 row counts"
        );
        assert_eq!(
            db.count_files_missing_sha256_present().unwrap(),
            1,
            "present form agrees when all missing files are present on disk"
        );

        // (a) GROUP BY dedup: a second location for hash `a` must NOT inflate
        // the count — one file, two paths, still counts as one missing file.
        db.insert_file(
            &naiad_core::FileRecord::new(a, "/lib/a2.png".into(), 1, Some(1)),
            2,
        )
        .unwrap();
        assert_eq!(
            db.count_files_missing_sha256().unwrap(),
            1,
            "two locations for the same file count once (total)"
        );
        assert_eq!(
            db.count_files_missing_sha256_present().unwrap(),
            1,
            "two locations for the same file count once (present)"
        );

        // (b) #157: add a third NULL-sha256 file, then mark it missing. The
        // TOTAL count must STAY AT 2 (offline file is still genuinely missing
        // its sha256), while the PRESENT count drops to 1 (it's no longer
        // backfillable).
        db.insert_file(
            &naiad_core::FileRecord::new(c, "/lib/c.png".into(), 1, Some(1)),
            2,
        )
        .unwrap();
        assert_eq!(
            db.count_files_missing_sha256().unwrap(),
            2,
            "two NULL-sha256 files before mark_missing"
        );
        assert_eq!(
            db.count_files_missing_sha256_present().unwrap(),
            2,
            "two present NULL-sha256 files before mark_missing"
        );
        db.mark_missing_path(std::path::Path::new("/lib/c.png"))
            .unwrap();
        // total stays at 2: offline file is still missing sha256
        assert_eq!(
            db.count_files_missing_sha256().unwrap(),
            2,
            "#157: offline NULL-sha256 file still counted by the total function"
        );
        // present drops to 1: the offline file can't be backfilled
        assert_eq!(
            db.count_files_missing_sha256_present().unwrap(),
            1,
            "present=1 filter: offline file drops out of the backfillable count"
        );

        // The present form must still agree with the list it stands in for.
        assert_eq!(
            db.count_files_missing_sha256_present().unwrap() as usize,
            db.files_missing_sha256().unwrap().len(),
            "count_files_missing_sha256_present must agree with files_missing_sha256"
        );
    }

    /// `files_missing_sha256_after` returns at most `limit` rows, only present
    /// files, and strictly advances past `after_id` so a page of unhashable
    /// rows cannot starve the files behind it (#152).
    #[test]
    fn files_missing_sha256_after_pages_forward_and_excludes_offline() {
        let db = Db::open_in_memory().unwrap();
        let hashes: Vec<naiad_core::Hash> =
            (0..5u8).map(|i| naiad_core::hash_bytes(&[i])).collect();
        // Insert 5 present NULL-sha256 files + 1 offline NULL-sha256 file.
        for (i, h) in hashes.iter().enumerate() {
            db.insert_file(
                &naiad_core::FileRecord::new(*h, format!("/lib/{i}.png").into(), 1, Some(1)),
                1,
            )
            .unwrap();
        }
        let offline_h = naiad_core::hash_bytes(b"offline");
        db.insert_file(
            &naiad_core::FileRecord::new(offline_h, "/lib/offline.png".into(), 1, Some(1)),
            1,
        )
        .unwrap();
        db.mark_missing_path(std::path::Path::new("/lib/offline.png"))
            .unwrap();

        // A page from the start with limit 3 returns exactly 3 rows (not 5 or 6).
        let rows = db.files_missing_sha256_after(0, 3).unwrap();
        assert_eq!(rows.len(), 3, "LIMIT 3 returns exactly 3 rows");
        assert!(
            rows.windows(2).all(|w| w[0].0 < w[1].0),
            "rows must ascend by id so the caller's cursor advances"
        );

        // Paging past the first page's high-water mark yields the rest — and
        // never re-serves the earlier rows, which is what stops an unhashable
        // page from being handed back forever.
        let next = db.files_missing_sha256_after(rows[2].0, 10).unwrap();
        assert_eq!(
            next.len(),
            2,
            "two present rows remain after the first page"
        );
        assert!(
            next.iter().all(|(id, _)| *id > rows[2].0),
            "a page must strictly advance past after_id"
        );

        // A page wide enough for everything returns all 5 present rows, not 6.
        let all = db.files_missing_sha256_after(0, 10).unwrap();
        assert_eq!(
            all.len(),
            5,
            "limit > present count returns all 5 present rows, not the offline one"
        );
        let ids: Vec<i64> = all.iter().map(|(id, _)| *id).collect();
        let offline_id = db.file_id_by_hash(&offline_h).unwrap().unwrap();
        assert!(
            !ids.contains(&offline_id),
            "offline file must not appear in the work list"
        );
    }

    /// A DB with one malformed sha256 row must still return the well-formed
    /// rows and report the malformed count rather than hard-failing (#158).
    #[test]
    fn sha256_domain_pull_inputs_skips_malformed_sha256() {
        let db = Db::open_in_memory().unwrap();
        let good_blake = naiad_core::hash_bytes(b"good");
        let bad_blake = naiad_core::hash_bytes(b"bad");

        // Insert a good file (valid sha256) and a bad file (malformed sha256).
        db.insert_file(
            &naiad_core::FileRecord::new(good_blake, "/lib/good.png".into(), 1, Some(1))
                .with_sha256("aa".repeat(32)),
            1,
        )
        .unwrap();
        db.insert_file(
            &naiad_core::FileRecord::new(bad_blake, "/lib/bad.png".into(), 1, Some(1))
                .with_sha256("not-a-valid-hex-hash".into()),
            1,
        )
        .unwrap();

        let (keys, map, malformed) = db.sha256_domain_pull_inputs().unwrap();
        assert_eq!(malformed, 1, "one malformed row counted");
        assert_eq!(keys.len(), 1, "only the well-formed row contributes a key");
        assert!(
            map.contains_key(&"aa".repeat(32)),
            "well-formed sha256 must be in the map"
        );
    }

    /// `detach_service` must clear `service_domain_pull_state` (#160 item 8b).
    #[test]
    fn detached_services_are_listed_with_kept_mapping_counts() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("vps", "http://v/", None).unwrap();
        let other = db.add_shared_service("ptr", "http://p/", None).unwrap();

        let hash = hash_bytes(b"detlist");
        db.insert_file(&rec(b"detlist", "d.png"), 1).unwrap();
        let file_id = db
            .file_id_by_path(std::path::Path::new("d.png"))
            .unwrap()
            .unwrap();
        let t1 = db.intern_tag(&Tag::parse("anthro").unwrap()).unwrap();
        let t2 = db.intern_tag(&Tag::parse("solo").unwrap()).unwrap();
        db.add_mapping(file_id, t1, svc).unwrap();
        db.add_mapping(file_id, t2, svc).unwrap();
        let _ = hash;

        // Nothing detached yet.
        assert!(db.list_detached_shared_services().unwrap().is_empty());
        assert_eq!(db.detached_service_by_name("vps").unwrap(), None);

        db.detach_service(svc).unwrap();

        // The detached row surfaces with its kept mapping count; the attached
        // one does not. Name lookups split by attachment the same way.
        let detached = db.list_detached_shared_services().unwrap();
        assert_eq!(detached.len(), 1);
        assert_eq!(detached[0].id, svc);
        assert_eq!(detached[0].name, "vps");
        assert_eq!(detached[0].kept_mappings, 2);
        assert_eq!(db.detached_service_by_name("vps").unwrap(), Some(svc));
        assert_eq!(db.detached_service_by_name("ptr").unwrap(), None);
        assert!(db.shared_service_by_name("vps").unwrap().is_none());
        assert!(db.shared_service_by_name("ptr").unwrap().is_some());
        let _ = other;

        // Purge: the row and its kept tags go together.
        db.drop_service(svc).unwrap();
        assert!(db.list_detached_shared_services().unwrap().is_empty());
        assert!(db.tags_of(file_id).unwrap().is_empty());
    }

    #[test]
    fn detach_service_keeps_domain_pull_state_for_reattach() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://r:1", None).unwrap();
        db.set_mapping_pull_state(svc, "blake3", 42, 10).unwrap();
        db.set_mapping_pull_state(svc, "sha256", 7, 5).unwrap();

        db.detach_service(svc).unwrap();

        // A detach keeps the tags, so it must keep the cursors too: re-attaching
        // the same repo should not force a full re-pull, and the unsubscribe
        // handler's failed-write rollback re-attaches through `set_service_url`.
        assert_eq!(db.mapping_cursor(svc, "blake3").unwrap(), Some(42));
        assert_eq!(db.mapping_cursor(svc, "sha256").unwrap(), Some(7));

        // Re-attaching at the same URL is not a re-point, so state survives.
        db.set_service_url(svc, "http://r:1").unwrap();
        assert_eq!(
            db.mapping_cursor(svc, "blake3").unwrap(),
            Some(42),
            "detach + re-attach at the same URL must not lose the cursor"
        );
    }

    /// `set_service_url` clears `service_domain_pull_state` only when it
    /// replaces a *different* existing URL (#160 item 8b).
    #[test]
    fn set_service_url_clears_domain_pull_state_only_on_a_real_repoint() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://old:1", None).unwrap();
        db.set_mapping_pull_state(svc, "blake3", 99, 20).unwrap();

        // Same URL: nothing about which repo this name refers to has changed.
        db.set_service_url(svc, "http://old:1").unwrap();
        assert_eq!(
            db.mapping_cursor(svc, "blake3").unwrap(),
            Some(99),
            "re-setting the same URL must not discard the cursor"
        );

        // Different URL: the new server's seq sequence is unrelated, so a
        // carried-over cursor would silently skip its early history.
        db.set_service_url(svc, "http://new:2").unwrap();
        assert_eq!(
            db.mapping_cursor(svc, "blake3").unwrap(),
            None,
            "re-pointing to a new URL must clear the old cursor"
        );
    }

    // ── migration 0035 ────────────────────────────────────────────────────────

    #[test]
    fn migration_0035_schema_and_pull_state() {
        // ── schema assertions (fully-migrated DB) ───────────────────────────
        let db = test_db(); // same helper sibling tests use to open a migrated Db
        let conn = db.raw_conn_for_test();
        let has_col: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('files') WHERE name = 'sha256_seq'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_col, 1, "files.sha256_seq column must exist");
        let counter_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sha256_seq_counter WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            counter_rows, 1,
            "sha256_seq_counter must have its single row"
        );
        // On an empty DB the counter starts at 0 (locks the COALESCE empty-table branch).
        let counter_zero: i64 = conn
            .query_row(
                "SELECT value FROM sha256_seq_counter WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            counter_zero, 0,
            "sha256_seq_counter.value must be 0 on a fresh empty DB"
        );
        // idx_files_sha256 was created by migration 0011 (full index, no WHERE
        // clause); migration 0035 keeps it and does not replace it with a
        // partial variant — the full index also serves NULL-count queries.
        let has_index: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_files_sha256'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            has_index, 1,
            "idx_files_sha256 must exist (created by 0011, kept by 0035)"
        );

        // ── data assertions (to_version pattern: seed at 34, migrate to 35) ─
        // This mirrors the house pattern established by migration_0034 tests.
        let mut raw = Connection::open_in_memory().unwrap();
        MIGRATIONS.to_version(&mut raw, 34).unwrap();

        // Seed one shared service (id=9, matching the 0034 test's convention;
        // service id=1 is the built-in local service inserted by migration 0001).
        raw.execute(
            "INSERT INTO services (id, name, scope, url, priority)
             VALUES (9, 'ptr', 'shared', 'http://x', 0)",
            [],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO service_domain_pull_state
                 (service_id, domain, mapping_cursor, last_pull_file_marker)
             VALUES (9, 'sha256', 77, 99), (9, 'blake3', 55, 88)",
            [],
        )
        .unwrap();

        // Three files: id=10 has uppercase sha256 (should be lowercased),
        // id=11 has lowercase sha256 (should gain seq=2), id=12 has NULL sha256.
        raw.execute(
            "INSERT INTO files (id, blake3, size, sha256, state, imported_at)
             VALUES
               (10, '1100000000000000000000000000000000000000000000000000000000000000',
                    1, 'AA00000000000000000000000000000000000000000000000000000000000000',
                    'active', 0),
               (11, '2200000000000000000000000000000000000000000000000000000000000000',
                    1, 'bb00000000000000000000000000000000000000000000000000000000000000',
                    'active', 0),
               (12, '3300000000000000000000000000000000000000000000000000000000000000',
                    1, NULL,
                    'active', 0)",
            [],
        )
        .unwrap();

        MIGRATIONS.to_version(&mut raw, 35).unwrap();

        // (a) sha256 lowercase normalisation.
        let sha: String = raw
            .query_row("SELECT sha256 FROM files WHERE id = 10", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            sha, "aa00000000000000000000000000000000000000000000000000000000000000",
            "uppercase sha256 must be lowercased by migration 0035"
        );

        // (b) sha256 pull state zeroed; blake3 rows untouched.
        let (sha_cursor, sha_marker): (i64, Option<i64>) = raw
            .query_row(
                "SELECT mapping_cursor, last_pull_file_marker
                 FROM service_domain_pull_state
                 WHERE service_id = 9 AND domain = 'sha256'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(sha_cursor, 0, "sha256 mapping_cursor must be zeroed");
        assert_eq!(
            sha_marker, None,
            "sha256 last_pull_file_marker must be cleared"
        );

        let (b3_cursor, b3_marker): (i64, Option<i64>) = raw
            .query_row(
                "SELECT mapping_cursor, last_pull_file_marker
                 FROM service_domain_pull_state
                 WHERE service_id = 9 AND domain = 'blake3'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(b3_cursor, 55, "blake3 cursor must be untouched by 0035");
        assert_eq!(
            b3_marker,
            Some(88),
            "blake3 marker must be untouched by 0035"
        );

        // (c) Retroactive sha256_seq stamping: dense, ORDER BY id. id=10 gets
        // seq=1, id=11 gets seq=2 (stable ascending order). id=12 (NULL sha256)
        // must not be stamped. Counter must equal the max assigned seq.
        let seq1: i64 = raw
            .query_row("SELECT sha256_seq FROM files WHERE id = 10", [], |r| {
                r.get(0)
            })
            .unwrap();
        let seq2: i64 = raw
            .query_row("SELECT sha256_seq FROM files WHERE id = 11", [], |r| {
                r.get(0)
            })
            .unwrap();
        let seq3: Option<i64> = raw
            .query_row("SELECT sha256_seq FROM files WHERE id = 12", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(seq1, 1, "lowest-id sha256-bearing row gets seq=1");
        assert_eq!(seq2, 2, "next sha256-bearing row by id gets seq=2");
        assert_eq!(seq3, None, "NULL-sha256 row must not receive a seq");
        let counter: i64 = raw
            .query_row(
                "SELECT value FROM sha256_seq_counter WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(counter, 2, "counter must equal the max assigned sha256_seq");
    }

    // ── sha256_seq stamping tests ─────────────────────────────────────────────

    #[test]
    fn sha256_seq_stamped_once_on_gain_no_churn() {
        let db = test_db();
        let m = db.next_scan_marker().unwrap();
        // Import a file whose sha256 is already known (insert_file path).
        let rec = rec_with_hash(h(1), "a").with_sha256(SHA_A.to_string());
        db.insert_file(&rec, m).unwrap();
        let conn = db.raw_conn_for_test();
        let seq1: i64 = conn
            .query_row(
                "SELECT sha256_seq FROM files WHERE blake3 = ?1",
                [h(1).to_hex()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(seq1, 1, "first sha256 gain stamps seq 1");
        // Re-import identical bytes+sha256 — must NOT churn the counter.
        db.insert_file(&rec, db.next_scan_marker().unwrap())
            .unwrap();
        let seq2: i64 = conn
            .query_row(
                "SELECT sha256_seq FROM files WHERE blake3 = ?1",
                [h(1).to_hex()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(seq2, 1, "idempotent re-import must not re-stamp");
        assert_eq!(
            db.max_sha256_seq().unwrap(),
            1,
            "counter must not advance on re-confirm"
        );
    }

    #[test]
    fn set_sha256_stamps_null_to_present_only() {
        let db = test_db();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec_with_hash(h(1), "a"), m).unwrap(); // no sha256
        let fid: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT id FROM files WHERE blake3 = ?1",
                [h(1).to_hex()],
                |r| r.get(0),
            )
            .unwrap();
        db.set_sha256(fid, SHA_A).unwrap();
        assert_eq!(db.max_sha256_seq().unwrap(), 1);
        db.set_sha256(fid, SHA_A).unwrap(); // same value again
        assert_eq!(
            db.max_sha256_seq().unwrap(),
            1,
            "no churn on unchanged rewrite"
        );
    }

    #[test]
    fn set_sha256_batch_reserves_contiguous_range_in_id_order() {
        let db = test_db();
        for i in 1..=3 {
            db.insert_file(&rec_with_hash(h(i), "a"), db.next_scan_marker().unwrap())
                .unwrap();
        }
        let ids: Vec<i64> = (1..=3)
            .map(|i| {
                db.raw_conn_for_test()
                    .query_row(
                        "SELECT id FROM files WHERE blake3 = ?1",
                        [h(i).to_hex()],
                        |r| r.get(0),
                    )
                    .unwrap()
            })
            .collect();
        // Batch stamps three rows; pass them out of id order to prove stable ordering.
        let items = vec![
            (ids[2], SHA_C.to_string()),
            (ids[0], SHA_A.to_string()),
            (ids[1], SHA_B.to_string()),
        ];
        db.set_sha256_batch(&items).unwrap();
        let seq = |fid: i64| -> i64 {
            db.raw_conn_for_test()
                .query_row("SELECT sha256_seq FROM files WHERE id = ?1", [fid], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        // Stable ORDER BY id: lowest id gets the lowest reserved seq.
        assert_eq!(seq(ids[0]), 1);
        assert_eq!(seq(ids[1]), 2);
        assert_eq!(seq(ids[2]), 3);
        assert_eq!(db.max_sha256_seq().unwrap(), 3);
    }

    #[test]
    fn max_sha256_seq_survives_row_deletion() {
        let db = test_db();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec_with_hash(h(1), "a").with_sha256(SHA_A.to_string()), m)
            .unwrap();
        assert_eq!(db.max_sha256_seq().unwrap(), 1);
        // Remove locations first so the FK to files(id) does not block deletion.
        db.raw_conn_for_test()
            .execute(
                "DELETE FROM file_locations WHERE file_id = (SELECT id FROM files WHERE blake3 = ?1)",
                [h(1).to_hex()],
            )
            .unwrap();
        db.raw_conn_for_test()
            .execute("DELETE FROM files WHERE blake3 = ?1", [h(1).to_hex()])
            .unwrap();
        // Counter never looks back: a new gain must not reissue seq 1.
        db.insert_file(
            &rec_with_hash(h(2), "b").with_sha256(SHA_B.to_string()),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        let seq2: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT sha256_seq FROM files WHERE blake3 = ?1",
                [h(2).to_hex()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(seq2, 2, "counter must not reissue a deleted row's seq");
        assert_eq!(db.max_sha256_seq().unwrap(), 2);
    }

    // ── owned_sha256_bucket_keys_after_seq ───────────────────────────────────

    #[test]
    fn owned_sha256_bucket_keys_after_seq_respects_marker() {
        let db = test_db();
        // Two files gain sha256 → seq 1 and 2.
        db.insert_file(
            &rec_with_hash(h(1), "a").with_sha256(SHA_A.to_string()),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        db.insert_file(
            &rec_with_hash(h(2), "b").with_sha256(SHA_B.to_string()),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        // marker = 1 ⇒ only the seq-2 file's bucket is "new".
        let keys = db.owned_sha256_bucket_keys_after_seq(16, 1).unwrap();
        let expect = bucket_key(&SHA_B.parse::<Hash>().unwrap(), 16);
        assert_eq!(keys, vec![expect], "only sha256_seq > marker is new");
        // marker = 0 ⇒ both.
        assert_eq!(
            db.owned_sha256_bucket_keys_after_seq(16, 0).unwrap().len(),
            2
        );
    }

    // ── resolve_staged_mappings domain bit ───────────────────────────────────

    #[test]
    fn resolve_staged_mappings_stamps_sha256_bit() {
        let db = test_db();
        // A file whose sha256 is known, and a staged current mapping keyed by sha256.
        db.insert_file(
            &rec_with_hash(h(1), "a").with_sha256(SHA_A.to_string()),
            db.next_scan_marker().unwrap(),
        )
        .unwrap();
        let svc = db.add_local_service("test-svc", None).unwrap();
        let tag_id = db.intern_tag(&Tag::parse("foo").unwrap()).unwrap();
        db.stage_mapping(SHA_A, tag_id, svc, "current").unwrap();
        let applied = db.resolve_staged_mappings(svc, "sha256").unwrap();
        assert_eq!(applied, 1);
        let bit: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT domains FROM mappings WHERE service_id = ?1",
                [svc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            bit,
            domain_bit("sha256"),
            "resolved row must carry the sha256 provenance bit"
        );
    }

    #[test]
    fn migration_0036_is_additive_and_unindexed() {
        let db = Db::open_in_memory().unwrap();
        let conn = db.raw_conn_for_test();
        // origins table exists and starts empty.
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM origins", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        // services.origin column exists.
        let svc_has_origin: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('services') WHERE name = 'origin'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(svc_has_origin, 1, "services must have an origin column");
        // mappings.origin_id column exists.
        let map_has_origin_id: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('mappings') WHERE name = 'origin_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            map_has_origin_id, 1,
            "mappings must have an origin_id column"
        );
        // No index mentions origin_id — the #151 perf invariant.
        let idx: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND sql LIKE '%origin_id%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx, 0, "origin_id must not be indexed");
        // staged_mappings deliberately has NO origin_id column.
        let staged_has_origin: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('staged_mappings') WHERE name = 'origin_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            staged_has_origin, 0,
            "staged_mappings must not gain origin_id"
        );
        // urls table exists.
        let urls_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'urls'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(urls_exists, 1, "urls table must exist (migration 0040)");
        // file_urls table exists.
        let file_urls_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'file_urls'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            file_urls_exists, 1,
            "file_urls table must exist (migration 0040)"
        );
        // file_urls.origin_id column exists.
        let file_urls_has_origin: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('file_urls') WHERE name = 'origin_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            file_urls_has_origin, 1,
            "file_urls must have an origin_id column"
        );
        // file_notes table exists.
        let file_notes_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'file_notes'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            file_notes_exists, 1,
            "file_notes table must exist (migration 0041)"
        );
        // file_notes_fts virtual table exists.
        let fts_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'file_notes_fts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            fts_exists, 1,
            "file_notes_fts virtual table must exist (migration 0041)"
        );
        // file_notes.origin_id column exists.
        let file_notes_has_origin: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('file_notes') WHERE name = 'origin_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            file_notes_has_origin, 1,
            "file_notes must have an origin_id column"
        );
        // The global "no index names origin_id" assertion still holds (idx tested above).
        assert!(MIGRATIONS.validate().is_ok());
    }

    // ── Known-URLs store tests (#266, M2) ─────────────────────────────────────

    #[test]
    fn intern_url_is_idempotent() {
        let db = Db::open_in_memory().unwrap();
        let a = db.intern_url("https://example.com/posts/1").unwrap();
        let b = db.intern_url("https://example.com/posts/1").unwrap();
        assert_eq!(a, b, "same URL must intern to the same id");
        let count: i64 = db
            .raw_conn_for_test()
            .query_row("SELECT COUNT(*) FROM urls", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 1,
            "exactly one urls row after two interns of the same URL"
        );
    }

    #[test]
    fn add_file_url_insert_only_conflict_behavior() {
        let db = Db::open_in_memory().unwrap();
        // Insert a file.
        let (blake, _) = naiad_core::hash_reader_dual(&b"urltest"[..]).unwrap();
        let rec =
            naiad_core::FileRecord::new(blake, std::path::PathBuf::from("urltest.jpg"), 1, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let origin_a = db.intern_origin("origin-a").unwrap();
        let origin_b = db.intern_origin("origin-b").unwrap();
        let url_id = db.intern_url("https://example.com/posts/42").unwrap();

        // First insert: should succeed.
        let inserted = db
            .add_file_url_with_origin(file_id, url_id, Some(origin_a))
            .unwrap();
        assert!(inserted, "first insert must return true");

        // Second insert with a different origin: no-op, first origin preserved.
        let inserted2 = db
            .add_file_url_with_origin(file_id, url_id, Some(origin_b))
            .unwrap();
        assert!(!inserted2, "re-insert must return false (no-op)");

        // Confirm first origin is still there.
        let origin_id: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT origin_id FROM file_urls WHERE file_id = ?1 AND url_id = ?2",
                rusqlite::params![file_id, url_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            origin_id, origin_a,
            "first-writer-wins: origin must not change on conflict"
        );
    }

    #[test]
    fn list_file_urls_round_trip() {
        let db = Db::open_in_memory().unwrap();
        let (blake, _) = naiad_core::hash_reader_dual(&b"listurltest"[..]).unwrap();
        let rec = naiad_core::FileRecord::new(blake, std::path::PathBuf::from("list.jpg"), 1, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();
        let origin_id = db.intern_origin("e621").unwrap();

        let url1 = "https://e621.net/posts/1";
        let url2 = "https://twitter.com/artist/status/2";
        let uid1 = db.intern_url(url1).unwrap();
        let uid2 = db.intern_url(url2).unwrap();
        db.add_file_url_with_origin(file_id, uid1, Some(origin_id))
            .unwrap();
        db.add_file_url_with_origin(file_id, uid2, None).unwrap();

        let rows = db.list_file_urls(file_id).unwrap();
        assert_eq!(rows.len(), 2, "must return both URLs");
        // Find each by url text.
        let found1 = rows.iter().find(|(u, _)| u == url1).unwrap();
        let found2 = rows.iter().find(|(u, _)| u == url2).unwrap();
        assert_eq!(
            found1.1.as_deref(),
            Some("e621"),
            "url1 must carry the origin"
        );
        assert_eq!(found2.1, None, "url2 with null origin_id must give None");
    }

    // ── URL undo helpers (#268, M1) ──────────────────────────────────────────

    #[test]
    fn remove_file_url_deletes_only_the_row() {
        let db = Db::open_in_memory().unwrap();
        let fid = note_test_file(&db, b"remove-url-aa");
        let uid = db.intern_url("https://e621.net/posts/1").unwrap();
        assert!(db.add_file_url_with_origin(fid, uid, None).unwrap());
        // Absent pair → 0.
        assert_eq!(db.remove_file_url(fid, uid + 999).unwrap(), 0);
        // Present pair → 1, association gone, intern row survives.
        assert_eq!(db.remove_file_url(fid, uid).unwrap(), 1);
        assert!(db.list_file_urls(fid).unwrap().is_empty());
        assert_eq!(db.intern_url("https://e621.net/posts/1").unwrap(), uid);
    }

    // ── File-notes store tests (#267, M4) ────────────────────────────────────

    /// One note-test file per seed. The path is derived from the seed because a
    /// path may hold only one *present* content (#301): sharing one hardcoded
    /// path here used to leave each new file silently retiring the last, which
    /// is not a state a real filesystem can produce.
    fn note_test_file(db: &Db, seed: &[u8]) -> i64 {
        let (blake, _) = naiad_core::hash_reader_dual(seed).unwrap();
        let rec = naiad_core::FileRecord::new(
            blake,
            std::path::PathBuf::from(format!("note_test_{}.jpg", blake.to_hex())),
            1,
            None,
        );
        db.insert_file(&rec, 1).unwrap();
        db.file_id_by_hash(&blake).unwrap().unwrap()
    }

    #[test]
    fn upsert_file_note_replace_on_rewrite() {
        let db = Db::open_in_memory().unwrap();
        let file_id = note_test_file(&db, b"note-upsert");

        db.upsert_file_note(file_id, "description", "original body", None)
            .unwrap();
        // Rewrite with new body — must replace.
        db.upsert_file_note(file_id, "description", "updated body", None)
            .unwrap();

        let rows = db.list_file_notes(file_id).unwrap();
        assert_eq!(rows.len(), 1, "must have exactly one note after rewrite");
        assert_eq!(rows[0].0, "description");
        assert_eq!(rows[0].1, "updated body", "body must be replaced");
    }

    // ── Note raw-read undo helper (#268, M1) ─────────────────────────────────

    #[test]
    fn file_note_raw_returns_body_and_origin_name() {
        let db = Db::open_in_memory().unwrap();
        let fid = note_test_file(&db, b"file-note-raw-bb");
        let oid = db.intern_origin("e621").unwrap();
        db.upsert_file_note(fid, "ocr", "hello", Some(oid)).unwrap();
        assert_eq!(
            db.file_note_raw(fid, "ocr").unwrap(),
            Some(("hello".to_string(), Some("e621".to_string()))),
        );
        assert_eq!(db.file_note_raw(fid, "absent").unwrap(), None);
        // Manual note → NULL origin → None name.
        db.upsert_file_note(fid, "manual", "x", None).unwrap();
        assert_eq!(
            db.file_note_raw(fid, "manual").unwrap(),
            Some(("x".to_string(), None))
        );
    }

    #[test]
    fn delete_file_note_removes_row() {
        let db = Db::open_in_memory().unwrap();
        let file_id = note_test_file(&db, b"note-delete");

        db.upsert_file_note(file_id, "ocr", "some text", None)
            .unwrap();
        let deleted = db.delete_file_note(file_id, "ocr").unwrap();
        assert!(deleted, "delete must return true when a row existed");

        let rows = db.list_file_notes(file_id).unwrap();
        assert!(rows.is_empty(), "no notes must remain after delete");

        // Delete again — must return false (no row).
        let deleted2 = db.delete_file_note(file_id, "ocr").unwrap();
        assert!(!deleted2, "delete must return false when no row existed");
    }

    #[test]
    fn list_file_notes_round_trip() {
        let db = Db::open_in_memory().unwrap();
        let file_id = note_test_file(&db, b"note-list");
        let origin_id = db.intern_origin("fixture").unwrap();

        db.upsert_file_note(file_id, "description", "body one", Some(origin_id))
            .unwrap();
        db.upsert_file_note(file_id, "ocr", "body two", None)
            .unwrap();

        let rows = db.list_file_notes(file_id).unwrap();
        assert_eq!(rows.len(), 2, "both notes must be listed");
        // Ordered by key.
        assert_eq!(rows[0].0, "description");
        assert_eq!(rows[0].1, "body one");
        assert_eq!(rows[0].2.as_deref(), Some("fixture"));
        assert_eq!(rows[1].0, "ocr");
        assert_eq!(rows[1].1, "body two");
        assert_eq!(rows[1].2, None);
    }

    #[test]
    fn search_notes_fts_basic_match() {
        let db = Db::open_in_memory().unwrap();
        let file_id = note_test_file(&db, b"note-fts-basic");

        db.upsert_file_note(file_id, "description", "painting with solvents", None)
            .unwrap();

        let hits = db.search_notes("solvent").unwrap();
        assert!(hits.contains(&file_id), "file must be found by exact stem");
    }

    #[test]
    fn search_notes_fts_porter_stemmer() {
        let db = Db::open_in_memory().unwrap();
        let file_id = note_test_file(&db, b"note-fts-stem");

        // Body contains "running"; query is "run" — porter stemmer must match.
        db.upsert_file_note(file_id, "ocr", "the artist was running late", None)
            .unwrap();

        let hits = db.search_notes("running").unwrap();
        assert!(hits.contains(&file_id), "stemmed query must match");

        let hits2 = db.search_notes("run").unwrap();
        assert!(hits2.contains(&file_id), "stem root must also match");
    }

    #[test]
    fn search_notes_fts_remove_diacritics() {
        let db = Db::open_in_memory().unwrap();
        let file_id = note_test_file(&db, b"note-fts-diacritics");

        db.upsert_file_note(file_id, "description", "café au lait", None)
            .unwrap();

        let hits = db.search_notes("cafe").unwrap();
        assert!(
            hits.contains(&file_id),
            "diacritic-stripped query must match"
        );
    }

    #[test]
    fn search_notes_fts_update_reindexes() {
        let db = Db::open_in_memory().unwrap();
        let file_id = note_test_file(&db, b"note-fts-update");

        db.upsert_file_note(file_id, "description", "old term here", None)
            .unwrap();
        // After rewrite the old term must no longer match; new term must.
        db.upsert_file_note(file_id, "description", "new content entirely", None)
            .unwrap();

        let old_hits = db.search_notes("old").unwrap();
        assert!(
            !old_hits.contains(&file_id),
            "old term must not match after body update"
        );

        let new_hits = db.search_notes("content").unwrap();
        assert!(
            new_hits.contains(&file_id),
            "new term must match after body update"
        );
    }

    #[test]
    fn search_notes_fts_delete_removes_from_index() {
        let db = Db::open_in_memory().unwrap();
        let file_id = note_test_file(&db, b"note-fts-delete");

        db.upsert_file_note(file_id, "description", "unique vanishing term xyzzy", None)
            .unwrap();
        db.delete_file_note(file_id, "description").unwrap();

        let hits = db.search_notes("xyzzy").unwrap();
        assert!(
            !hits.contains(&file_id),
            "deleted note must not appear in FTS results"
        );
    }

    #[test]
    fn search_notes_sanitizes_quotes_and_operators() {
        let db = Db::open_in_memory().unwrap();
        let file_id = note_test_file(&db, b"note-fts-sanitize");

        db.upsert_file_note(file_id, "description", "hello world", None)
            .unwrap();

        // These must not panic or return an error even though they contain
        // FTS5 operators, quotes, unbalanced parens, etc.
        let cases = [
            "\"unclosed",
            "(unbalanced",
            "AND OR NOT",
            "*wildcard",
            "a\" OR \"b",
            ")",
            "word AND another",
            // Inputs that sanitize to an empty-content or empty-prefix term —
            // must not produce an invalid MATCH like an empty query or `""*`.
            "*",
            "**",
            "\"",
            "\"*",
            "\"\"",
            "foo* *",
        ];
        for case in cases {
            let result = db.search_notes(case);
            assert!(
                result.is_ok(),
                "sanitized query must not error for: {case:?}"
            );
        }

        // A query that literally matches "hello" must still find the file.
        let hits = db.search_notes("hello").unwrap();
        assert!(hits.contains(&file_id), "normal query must still work");
    }

    // --- text: predicate integration (M5) ------------------------------------

    /// Thin helper: insert a file and a note, return the file_id.
    fn file_with_note(db: &Db, seed: &[u8], name: &str, note_key: &str, note_body: &str) -> i64 {
        let file_id = note_test_file(db, seed);
        // Rename the path so result_hashes works with named files if needed.
        let _ = name; // name unused in file_id path; seed uniquifies the hash
        db.upsert_file_note(file_id, note_key, note_body, None)
            .unwrap();
        file_id
    }

    #[test]
    fn search_text_predicate_finds_matching_file() {
        let db = Db::open_in_memory().unwrap();
        let a = file_with_note(
            &db,
            b"text-search-a",
            "a.png",
            "description",
            "solvent dissolves paint",
        );
        let _b = file_with_note(
            &db,
            b"text-search-b",
            "b.png",
            "description",
            "no matching content here",
        );

        let q = Query {
            predicates: vec![Predicate::Text("solvent".into())],
        };
        let results = db
            .search(&q, ReadScope::LocalOnly, Expansion::Expanded)
            .unwrap();
        let ids: HashSet<i64> = results
            .iter()
            .map(|f| db.file_id_by_hash(&f.hash).unwrap().unwrap())
            .collect();
        assert!(
            ids.contains(&a),
            "file with matching note must appear in text: results"
        );
        assert_eq!(ids.len(), 1, "only the matching file must appear");
    }

    #[test]
    fn search_text_predicate_no_match() {
        let db = Db::open_in_memory().unwrap();
        let _a = file_with_note(
            &db,
            b"text-nomatch-a",
            "a.png",
            "description",
            "completely unrelated",
        );

        let q = Query {
            predicates: vec![Predicate::Text("xyzzy".into())],
        };
        let results = db
            .search(&q, ReadScope::LocalOnly, Expansion::Expanded)
            .unwrap();
        assert!(
            results.is_empty(),
            "text: against no match must return empty"
        );
    }

    #[test]
    fn search_text_and_tag_conjunction() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.local_service_id().unwrap();
        let a = note_test_file(&db, b"text-tag-a");
        let b = note_test_file(&db, b"text-tag-b");
        let c = note_test_file(&db, b"text-tag-c");

        // a: has the tag and note; b: tag only; c: note only.
        let tid = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        db.add_mapping(a, tid, svc).unwrap();
        db.add_mapping(b, tid, svc).unwrap();
        db.upsert_file_note(a, "description", "solvent content", None)
            .unwrap();
        db.upsert_file_note(c, "description", "solvent content", None)
            .unwrap();

        let q = Query {
            predicates: vec![
                Predicate::Tag(Tag::parse("character:samus").unwrap(), MatchMode::Expanded),
                Predicate::Text("solvent".into()),
            ],
        };
        let results = db
            .search(&q, ReadScope::LocalOnly, Expansion::Expanded)
            .unwrap();
        let ids: HashSet<i64> = results
            .iter()
            .map(|f| db.file_id_by_hash(&f.hash).unwrap().unwrap())
            .collect();
        assert!(
            ids.contains(&a),
            "file with both tag and note must be in results"
        );
        assert!(!ids.contains(&b), "file with only tag must be excluded");
        assert!(!ids.contains(&c), "file with only note must be excluded");
    }

    #[test]
    fn search_not_text_predicate_subtracts() {
        let db = Db::open_in_memory().unwrap();
        let a = file_with_note(&db, b"not-text-a", "a.png", "description", "matching body");
        let b = note_test_file(&db, b"not-text-b");

        // Without negation: both files are in the universe (no positive predicate).
        // With -text:matching: only `b` should survive.
        let q = Query {
            predicates: vec![Predicate::NotText("matching".into())],
        };
        let results = db
            .search(&q, ReadScope::LocalOnly, Expansion::Expanded)
            .unwrap();
        let ids: HashSet<i64> = results
            .iter()
            .map(|f| db.file_id_by_hash(&f.hash).unwrap().unwrap())
            .collect();
        assert!(!ids.contains(&a), "file matching -text: must be subtracted");
        assert!(ids.contains(&b), "file not matching -text: must remain");
    }

    #[test]
    fn search_text_stemmed_match() {
        // Porter stemmer: "painting" matches query "paint".
        let db = Db::open_in_memory().unwrap();
        let a = file_with_note(
            &db,
            b"text-stem-a",
            "a.png",
            "description",
            "she was painting",
        );

        let q = Query {
            predicates: vec![Predicate::Text("paint".into())],
        };
        let results = db
            .search(&q, ReadScope::LocalOnly, Expansion::Expanded)
            .unwrap();
        let ids: HashSet<i64> = results
            .iter()
            .map(|f| db.file_id_by_hash(&f.hash).unwrap().unwrap())
            .collect();
        assert!(
            ids.contains(&a),
            "porter stemmer: 'paint' must match 'painting'"
        );
    }

    #[test]
    fn search_text_hostile_input_safe() {
        // Hostile FTS5 syntax must not cause errors.
        let db = Db::open_in_memory().unwrap();
        let _a = file_with_note(&db, b"text-hostile", "a.png", "description", "hello world");

        let hostile_inputs = ["\"unclosed", "(unbalanced", "AND OR NOT", "*", "a\" OR \"b"];
        for input in hostile_inputs {
            let q = Query {
                predicates: vec![Predicate::Text(input.into())],
            };
            let result = db.search(&q, ReadScope::LocalOnly, Expansion::Expanded);
            assert!(
                result.is_ok(),
                "hostile text: query must not error: {input:?}"
            );
        }
    }

    #[test]
    fn search_text_note_never_in_tag_completion() {
        // A note body must not appear as a tag completion candidate.
        let db = Db::open_in_memory().unwrap();
        let _a = file_with_note(
            &db,
            b"text-autocomplete",
            "a.png",
            "description",
            "solvent dissolves paint commission 2021",
        );

        // Tag completion queries the tags table; note text never enters it.
        let n: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT COUNT(*) FROM tags WHERE subtag LIKE '%solvent%' OR namespace LIKE '%solvent%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "note body text must not appear in the tags table");
    }

    #[test]
    fn intern_origin_dedupes_and_caches() {
        let db = Db::open_in_memory().unwrap();
        let a = db.intern_origin("wd14-tagger").unwrap();
        let b = db.intern_origin("wd14-tagger").unwrap();
        assert_eq!(a, b, "repeated intern must return the same id");
        let mut cache = std::collections::HashMap::new();
        let c = db.intern_origin_cached("wd14-tagger", &mut cache).unwrap();
        assert_eq!(a, c, "cached intern must match direct intern");
        // Verify only one row was inserted.
        let count: i64 = db
            .raw_conn_for_test()
            .query_row("SELECT COUNT(*) FROM origins", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "exactly one origins row for the same name");
    }

    #[test]
    fn origin_of_local_mapping_reads_service_origin_and_none_for_my_tags() {
        let db = Db::open_in_memory().unwrap();
        // The seeded "my tags" service has NULL origin and priority 1000.
        let my_tags = db.local_service_id().unwrap();
        // Add a second local service with origin "hydrus" at priority 10.
        let hydrus_svc = db
            .add_local_service("Hydrus: imported tags", Some("hydrus"))
            .unwrap();
        db.raw_conn_for_test()
            .execute(
                "UPDATE services SET priority = 10 WHERE id = ?1",
                [hydrus_svc],
            )
            .unwrap();

        let tag_id = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();

        // File 1: mapping supplied by hydrus service only.
        let f1 = insert_named(&db, b"file1", "file1.png");
        tag_file(&db, f1, hydrus_svc, "character:samus");
        let origin = db.origin_of_local_mapping(f1, tag_id).unwrap();
        assert_eq!(
            origin,
            Some("hydrus".to_string()),
            "hydrus service origin must be returned"
        );

        // File 2: same tag supplied only by my-tags (NULL origin).
        let f2 = insert_named(&db, b"file2", "file2.png");
        tag_file(&db, f2, my_tags, "character:samus");
        let origin2 = db.origin_of_local_mapping(f2, tag_id).unwrap();
        assert_eq!(origin2, None, "my-tags (NULL origin) must return None");

        // File 3: no local mapping at all.
        let f3 = insert_named(&db, b"file3", "file3.png");
        let origin3 = db.origin_of_local_mapping(f3, tag_id).unwrap();
        assert_eq!(origin3, None, "absent mapping must return None");

        // File 4: contested — BOTH my-tags (priority 1000, NULL origin) and
        // hydrus (priority 10, origin "hydrus") supply the same (file, tag).
        // my-tags wins `priority DESC, id ASC` → result must be None.
        let f4 = insert_named(&db, b"file4", "file4.png");
        tag_file(&db, f4, my_tags, "character:samus");
        tag_file(&db, f4, hydrus_svc, "character:samus");
        let origin4 = db.origin_of_local_mapping(f4, tag_id).unwrap();
        assert_eq!(
            origin4, None,
            "my-tags (priority 1000) wins the tiebreak, so origin must be None"
        );

        // Flip priorities so hydrus wins (priority 2000 > 1000).
        db.raw_conn_for_test()
            .execute(
                "UPDATE services SET priority = 2000 WHERE id = ?1",
                [hydrus_svc],
            )
            .unwrap();
        let origin4_flipped = db.origin_of_local_mapping(f4, tag_id).unwrap();
        assert_eq!(
            origin4_flipped,
            Some("hydrus".to_string()),
            "hydrus (priority 2000) must win after the flip"
        );
    }

    // ── #292 push ledger ──────────────────────────────────────────────────

    #[test]
    fn push_ledger_migration_applies() {
        let db = Db::open_in_memory().unwrap();
        let table: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='pushed_mappings'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(table, 1, "pushed_mappings must exist after migration 0043");
        let index: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                  WHERE type='index' AND name='idx_pushed_mappings_file'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(index, 1, "the file index must exist");
    }

    #[test]
    fn record_push_is_idempotent() {
        let db = Db::open_in_memory().unwrap();
        let repo = db
            .add_shared_service("ptr", "http://127.0.0.1:1", None)
            .unwrap();
        let f = insert_named(&db, b"ledger-a", "ledger-a.png");
        let tag_id = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();

        db.record_push(repo, f, tag_id, "add", 100).unwrap();
        db.record_push(repo, f, tag_id, "add", 200).unwrap();

        let (n, at): (i64, i64) = db
            .raw_conn_for_test()
            .query_row(
                "SELECT COUNT(*), MAX(pushed_at) FROM pushed_mappings",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(n, 1, "the composite PK collapses the re-record");
        assert_eq!(at, 200, "pushed_at is refreshed on re-record");
    }

    #[test]
    fn record_pushes_writes_a_batch() {
        let db = Db::open_in_memory().unwrap();
        let repo = db
            .add_shared_service("ptr", "http://127.0.0.1:1", None)
            .unwrap();
        let f = insert_named(&db, b"ledger-b", "ledger-b.png");
        let t1 = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let t2 = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();

        // A duplicate inside the batch collapses onto the same PK row.
        let written = db
            .record_pushes(repo, &[(f, t1), (f, t2), (f, t1)], "add", 42)
            .unwrap();
        assert_eq!(
            written, 3,
            "record_pushes reports entries submitted, not distinct rows stored"
        );
        let n: i64 = db
            .raw_conn_for_test()
            .query_row("SELECT COUNT(*) FROM pushed_mappings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "the duplicate collapses onto one row");
    }

    #[test]
    fn push_rows_attributes_to_the_priority_winner() {
        let db = Db::open_in_memory().unwrap();
        let repo = db
            .add_shared_service("ptr", "http://127.0.0.1:1", None)
            .unwrap();
        let my_tags = db.local_service_id().unwrap(); // priority 1000
        let wd14 = db
            .add_local_service("Plugin: wd14", Some("wd14-tagger"))
            .unwrap();
        db.raw_conn_for_test()
            .execute("UPDATE services SET priority = 2000 WHERE id = ?1", [wd14])
            .unwrap();

        let f = insert_named(&db, b"ledger-c", "ledger-c.png");
        tag_file(&db, f, my_tags, "character:samus");
        tag_file(&db, f, wd14, "character:samus");

        let rows = db.push_rows_for_files(repo, &[f]).unwrap();
        assert_eq!(rows.len(), 1, "one pair yields exactly one row");
        assert_eq!(
            rows[0].service_id, wd14,
            "the priority winner is attributed"
        );
        assert!(!rows[0].pushed);
    }

    #[test]
    fn push_rows_ties_break_on_service_id() {
        let db = Db::open_in_memory().unwrap();
        let repo = db
            .add_shared_service("ptr", "http://127.0.0.1:1", None)
            .unwrap();
        let a = db.add_local_service("svc a", Some("a")).unwrap();
        let b = db.add_local_service("svc b", Some("b")).unwrap();
        db.raw_conn_for_test()
            .execute(
                "UPDATE services SET priority = 5 WHERE id IN (?1, ?2)",
                [a, b],
            )
            .unwrap();

        let f = insert_named(&db, b"ledger-d", "ledger-d.png");
        tag_file(&db, f, a, "character:samus");
        tag_file(&db, f, b, "character:samus");

        let rows = db.push_rows_for_files(repo, &[f]).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].service_id,
            a.min(b),
            "equal priorities break on the lower service id, matching local_service_ids"
        );
    }

    #[test]
    fn push_rows_marks_ledger_rows_pushed() {
        let db = Db::open_in_memory().unwrap();
        let ptr = db
            .add_shared_service("ptr", "http://127.0.0.1:1", None)
            .unwrap();
        let vps = db
            .add_shared_service("vps", "http://127.0.0.1:2", None)
            .unwrap();
        let my_tags = db.local_service_id().unwrap();
        let f = insert_named(&db, b"ledger-e", "ledger-e.png");
        tag_file(&db, f, my_tags, "character:samus");
        let tag_id = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();

        db.record_push(ptr, f, tag_id, "add", 1).unwrap();

        assert!(db.push_rows_for_files(ptr, &[f]).unwrap()[0].pushed);
        assert!(!db.push_rows_for_files(vps, &[f]).unwrap()[0].pushed);
    }

    #[test]
    fn push_rows_ignores_shared_services() {
        let db = Db::open_in_memory().unwrap();
        let repo = db
            .add_shared_service("ptr", "http://127.0.0.1:1", None)
            .unwrap();
        let f = insert_named(&db, b"ledger-f", "ledger-f.png");
        // A pulled mapping lives on the shared service row itself.
        tag_file(&db, f, repo, "character:samus");

        assert!(
            db.push_rows_for_files(repo, &[f]).unwrap().is_empty(),
            "a shared-service mapping is never pushable"
        );
    }

    #[test]
    fn push_rows_ignores_non_current_status() {
        let db = Db::open_in_memory().unwrap();
        let repo = db
            .add_shared_service("ptr", "http://127.0.0.1:1", None)
            .unwrap();
        let my_tags = db.local_service_id().unwrap();
        let f = insert_named(&db, b"ledger-g", "ledger-g.png");
        tag_file(&db, f, my_tags, "character:samus");
        db.raw_conn_for_test()
            .execute("UPDATE mappings SET status = 'deleted'", [])
            .unwrap();

        assert!(
            db.push_rows_for_files(repo, &[f]).unwrap().is_empty(),
            "a deleted mapping is never pushable"
        );
    }

    #[test]
    fn pushed_repos_for_file_groups_by_tag() {
        let db = Db::open_in_memory().unwrap();
        let ptr = db
            .add_shared_service("ptr", "http://127.0.0.1:1", None)
            .unwrap();
        let vps = db
            .add_shared_service("aaa-vps", "http://127.0.0.1:2", None)
            .unwrap();
        let f = insert_named(&db, b"ledger-h", "ledger-h.png");
        let tag_id = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();

        db.record_push(ptr, f, tag_id, "add", 1).unwrap();
        db.record_push(vps, f, tag_id, "add", 1).unwrap();
        // A 'remove' row must never surface as "upstream".
        let other = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        db.record_push(ptr, f, other, "remove", 1).unwrap();

        let map = db.pushed_repos_for_file(f).unwrap();
        assert_eq!(
            map.get(&tag_id).cloned().unwrap_or_default(),
            vec!["aaa-vps".to_string(), "ptr".to_string()],
            "names come back sorted"
        );
        assert!(
            !map.contains_key(&other),
            "op='remove' rows are filtered out"
        );
    }

    #[test]
    fn unsubscribing_with_purge_cascades_the_ledger() {
        let db = Db::open_in_memory().unwrap();
        let repo = db
            .add_shared_service("ptr", "http://127.0.0.1:1", None)
            .unwrap();
        let f = insert_named(&db, b"ledger-i", "ledger-i.png");
        let tag_id = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        db.record_push(repo, f, tag_id, "add", 1).unwrap();

        db.raw_conn_for_test()
            .execute("DELETE FROM services WHERE id = ?1", [repo])
            .unwrap();

        let n: i64 = db
            .raw_conn_for_test()
            .query_row("SELECT COUNT(*) FROM pushed_mappings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            n, 0,
            "PRAGMA foreign_keys must cascade the ledger rows away"
        );
    }

    #[test]
    fn local_services_lists_name_and_origin_in_attribution_order() {
        let db = Db::open_in_memory().unwrap();
        let my_tags = db.local_service_id().unwrap(); // priority 1000, origin NULL
        let wd14 = db
            .add_local_service("Plugin: wd14", Some("wd14-tagger"))
            .unwrap();
        db.raw_conn_for_test()
            .execute("UPDATE services SET priority = 2000 WHERE id = ?1", [wd14])
            .unwrap();
        db.add_shared_service("ptr", "http://127.0.0.1:1", None)
            .unwrap();

        let svcs = db.local_services().unwrap();
        assert_eq!(
            svcs.iter().map(|s| s.id).collect::<Vec<_>>(),
            vec![wd14, my_tags],
            "priority DESC, id ASC — the same order push_rows_for_files attributes in"
        );
        assert_eq!(svcs[0].origin.as_deref(), Some("wd14-tagger"));
        assert_eq!(svcs[1].origin, None, "my tags is manual");
        assert!(
            svcs.iter().all(|s| s.name != "ptr"),
            "a shared service is never a local service"
        );
    }

    #[test]
    fn tags_by_ids_batches_the_dictionary_read() {
        let db = Db::open_in_memory().unwrap();
        let a = db
            .intern_tag(&Tag::parse("character:samus").unwrap())
            .unwrap();
        let b = db.intern_tag(&Tag::parse("metroid").unwrap()).unwrap();

        assert!(db.tags_by_ids(&[]).unwrap().is_empty());
        let map = db.tags_by_ids(&[a, b]).unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map[&a].to_string(), "character:samus");
        assert_eq!(map[&b].to_string(), "metroid");
    }

    // ── pulled-origin threading (#162, Task 14) ──────────────────────────────

    /// A row supplied by two domains keeps the FIRST domain's origin_id.
    ///
    /// This validates the #151 perf rule: origin_id is INSERT-only, so the
    /// second domain's `DO UPDATE SET domains = domains | ?5` does NOT overwrite
    /// it. A row DELETEd and re-inserted by the next pull of the same domain
    /// gets a fresh origin (the DELETE-then-insert path), which is acceptable.
    #[test]
    fn shared_domain_row_keeps_first_writer_origin() {
        use naiad_core::{FileRecord, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("ptr", "http://repo", None).unwrap();
        let h: Hash = hash_bytes(b"origin-guard-file");
        let marker = db.next_scan_marker().unwrap();
        db.insert_file(
            &FileRecord::new(h, "/lib/g.png".into(), 1, Some(1)).with_sha256(
                // We need a fake sha256 hex; any 64-char hex will do.
                format!("{:0<64}", "ab"),
            ),
            marker,
        )
        .unwrap();

        let tag = Tag::parse("character:samus").unwrap();

        // First domain (blake3) asserts the tag with origin "wd14-tagger".
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(h, vec![(tag.clone(), Some("wd14-tagger".to_string()))])],
        )
        .unwrap();

        // Second domain (sha256) asserts the same tag with a different origin.
        db.merge_pulled_mappings_in_domain(
            svc,
            "sha256",
            &[(h, vec![(tag.clone(), Some("gelbooru".to_string()))])],
        )
        .unwrap();

        // Both domains supply the row — it has both bits set.
        let fid = db.file_id_by_hash(&h).unwrap().unwrap();
        let tag_id = db.intern_tag(&tag).unwrap();

        let (origin_name, domains): (Option<String>, i64) = db
            .raw_conn_for_test()
            .query_row(
                "SELECT o.name, m.domains
                   FROM mappings m
                   LEFT JOIN origins o ON o.id = m.origin_id
                  WHERE m.file_id = ?1 AND m.tag_id = ?2 AND m.service_id = ?3",
                params![fid, tag_id, svc],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();

        assert_eq!(
            origin_name,
            Some("wd14-tagger".to_string()),
            "first domain's origin must be preserved (INSERT-only rule)"
        );
        assert_eq!(
            domains,
            DOMAIN_BIT_BLAKE3 | DOMAIN_BIT_SHA256,
            "row must carry both domain bits"
        );

        // origins table has exactly one row per distinct name.
        let origin_count: i64 = db
            .raw_conn_for_test()
            .query_row("SELECT COUNT(*) FROM origins", [], |r| r.get(0))
            .unwrap();
        assert_eq!(origin_count, 2, "wd14-tagger + gelbooru = 2 origin rows");

        // A manual tag (origin None) leaves origin_id NULL.
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(h, vec![(Tag::parse("series:metroid").unwrap(), None)])],
        )
        .unwrap();
        let manual_tag_id = db
            .intern_tag(&Tag::parse("series:metroid").unwrap())
            .unwrap();
        let manual_origin: Option<i64> = db
            .raw_conn_for_test()
            .query_row(
                "SELECT origin_id FROM mappings
                  WHERE file_id = ?1 AND tag_id = ?2 AND service_id = ?3",
                params![fid, manual_tag_id, svc],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            manual_origin.is_none(),
            "manual tag must have NULL origin_id"
        );
    }

    /// A full-merge (snapshot path) populates origin_id for named origins;
    /// manual tags land with NULL. Repeated origins intern as a single row.
    #[test]
    fn full_merge_snapshot_populates_origin_id() {
        use naiad_core::{FileRecord, hash_bytes};
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("ptr2", "http://repo2", None).unwrap();
        let h1: Hash = hash_bytes(b"snap-origin-file-1");
        let h2: Hash = hash_bytes(b"snap-origin-file-2");
        let marker = db.next_scan_marker().unwrap();
        db.insert_file(
            &FileRecord::new(h1, "/lib/s1.png".into(), 1, Some(1)),
            marker,
        )
        .unwrap();
        db.insert_file(
            &FileRecord::new(h2, "/lib/s2.png".into(), 1, Some(1)),
            marker,
        )
        .unwrap();

        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[
                (
                    h1,
                    vec![
                        (
                            Tag::parse("t:tagged").unwrap(),
                            Some("wd14-tagger".to_string()),
                        ),
                        (
                            Tag::parse("t:tagged").unwrap(),
                            Some("wd14-tagger".to_string()),
                        ),
                    ],
                ),
                (h2, vec![(Tag::parse("t:manual").unwrap(), None)]),
            ],
        )
        .unwrap();

        // Repeated name "wd14-tagger" must intern to exactly one origins row.
        let origin_count: i64 = db
            .raw_conn_for_test()
            .query_row("SELECT COUNT(*) FROM origins", [], |r| r.get(0))
            .unwrap();
        assert_eq!(origin_count, 1, "repeated origin must intern once");

        // h2's manual tag has NULL origin_id.
        let fid2 = db.file_id_by_hash(&h2).unwrap().unwrap();
        let tag_id2 = db.intern_tag(&Tag::parse("t:manual").unwrap()).unwrap();
        let null_origin: Option<i64> = db
            .raw_conn_for_test()
            .query_row(
                "SELECT origin_id FROM mappings WHERE file_id = ?1 AND tag_id = ?2",
                params![fid2, tag_id2],
                |r| r.get(0),
            )
            .unwrap();
        assert!(null_origin.is_none(), "manual tag must have NULL origin_id");
    }

    /// `add_shared_service` with `origin = Some("hydrus")` persists the origin
    /// name to `services.origin`; absent (None) leaves the column NULL.
    /// Verifies the Task 16 acceptance criterion: service-create round-trip.
    #[test]
    fn add_shared_service_persists_origin() {
        let db = Db::open_in_memory().unwrap();

        let _id = db
            .add_shared_service("src-a", "http://repo-a/", Some("hydrus"))
            .unwrap();
        let stored: Option<String> = db
            .raw_conn_for_test()
            .query_row(
                "SELECT origin FROM services WHERE name = 'src-a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            stored.as_deref(),
            Some("hydrus"),
            "services.origin must store the supplied origin name"
        );

        let _id2 = db
            .add_shared_service("src-b", "http://repo-b/", None)
            .unwrap();
        let null_stored: Option<String> = db
            .raw_conn_for_test()
            .query_row(
                "SELECT origin FROM services WHERE name = 'src-b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            null_stored.is_none(),
            "services.origin must be NULL when no origin supplied"
        );
    }

    // ── store-generation tracking (#194) ─────────────────────────────────────

    #[test]
    fn store_generation_absent_on_fresh_service() {
        let db = test_db();
        let svc = db
            .add_shared_service("gen-repo", "http://gen-repo/", None)
            .unwrap();
        assert!(
            db.service_store_generation(svc).unwrap().is_none(),
            "store_generation must be NULL for a freshly-added service"
        );
    }

    #[test]
    fn set_and_get_store_generation() {
        let db = test_db();
        let svc = db
            .add_shared_service("gen-repo2", "http://gen-repo2/", None)
            .unwrap();
        db.set_service_store_generation(svc, "deadbeef1234567890abcdef01234567")
            .unwrap();
        let got = db.service_store_generation(svc).unwrap();
        assert_eq!(
            got.as_deref(),
            Some("deadbeef1234567890abcdef01234567"),
            "set_service_store_generation must persist and be readable back"
        );
    }

    #[test]
    fn set_store_generation_updates_existing_value() {
        let db = test_db();
        let svc = db
            .add_shared_service("gen-repo3", "http://gen-repo3/", None)
            .unwrap();
        db.set_service_store_generation(svc, "gen-v1-aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .unwrap();
        db.set_service_store_generation(svc, "gen-v2-bbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .unwrap();
        let got = db.service_store_generation(svc).unwrap();
        assert_eq!(
            got.as_deref(),
            Some("gen-v2-bbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            "second set_service_store_generation must overwrite the first"
        );
    }

    #[test]
    fn reset_service_cursors_clears_relation_cursor_and_domain_state() {
        let db = test_db();
        let svc = db
            .add_shared_service("cursor-repo", "http://cursor-repo/", None)
            .unwrap();

        // Write a relation_cursor.
        db.raw_conn_for_test()
            .execute(
                "UPDATE services SET relation_cursor = 42 WHERE id = ?1",
                rusqlite::params![svc],
            )
            .unwrap();

        // Write a service_domain_pull_state row.
        db.raw_conn_for_test()
            .execute(
                "INSERT INTO service_domain_pull_state(service_id, domain, mapping_cursor)
                 VALUES(?1, 'blake3', 9000)",
                rusqlite::params![svc],
            )
            .unwrap();

        // Verify both are set.
        assert_eq!(db.relation_cursor(svc).unwrap(), Some(42));
        let domain_count: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT COUNT(*) FROM service_domain_pull_state WHERE service_id = ?1",
                rusqlite::params![svc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(domain_count, 1);

        // Reset.
        db.reset_service_cursors(svc).unwrap();

        // Both must be cleared.
        assert_eq!(
            db.relation_cursor(svc).unwrap(),
            None,
            "reset_service_cursors must NULL the relation_cursor"
        );
        let domain_count_after: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT COUNT(*) FROM service_domain_pull_state WHERE service_id = ?1",
                rusqlite::params![svc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            domain_count_after, 0,
            "reset_service_cursors must delete all service_domain_pull_state rows for the service"
        );
    }

    #[test]
    fn reset_service_cursors_does_not_affect_other_services() {
        let db = test_db();
        let svc_a = db
            .add_shared_service("cursor-a", "http://cursor-a/", None)
            .unwrap();
        let svc_b = db
            .add_shared_service("cursor-b", "http://cursor-b/", None)
            .unwrap();

        // Set cursors on both.
        db.raw_conn_for_test()
            .execute(
                "UPDATE services SET relation_cursor = 10 WHERE id = ?1",
                rusqlite::params![svc_a],
            )
            .unwrap();
        db.raw_conn_for_test()
            .execute(
                "UPDATE services SET relation_cursor = 20 WHERE id = ?1",
                rusqlite::params![svc_b],
            )
            .unwrap();
        db.raw_conn_for_test()
            .execute(
                "INSERT INTO service_domain_pull_state(service_id, domain, mapping_cursor)
                 VALUES(?1, 'sha256', 500)",
                rusqlite::params![svc_b],
            )
            .unwrap();

        // Reset only svc_a.
        db.reset_service_cursors(svc_a).unwrap();

        // svc_a cleared.
        assert_eq!(db.relation_cursor(svc_a).unwrap(), None);
        // svc_b untouched.
        assert_eq!(db.relation_cursor(svc_b).unwrap(), Some(20));
        let b_domain_count: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT COUNT(*) FROM service_domain_pull_state WHERE service_id = ?1",
                rusqlite::params![svc_b],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            b_domain_count, 1,
            "reset_service_cursors must not touch other services' domain state"
        );
    }

    // ── origin_files_matching / search origin predicate tests (#165) ────────

    /// Build a Query with a single System(Origin{name}) predicate.
    fn origin_query(name: Option<&str>) -> Query {
        Query {
            predicates: vec![Predicate::System(SystemPredicate::Origin {
                name: name.map(|s| s.to_string()),
            })],
        }
    }

    /// Build a Query with a single NotSystem(Origin{name}) predicate.
    fn not_origin_query(name: Option<&str>) -> Query {
        Query {
            predicates: vec![Predicate::NotSystem(SystemPredicate::Origin {
                name: name.map(|s| s.to_string()),
            })],
        }
    }

    #[test]
    fn origin_search_named_matches_files_with_that_origin() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();

        insert_named(&db, b"origin-a", "oa.png");
        insert_named(&db, b"origin-b", "ob.png");
        let fc = insert_named(&db, b"origin-c", "oc.png");
        let ha = hash_bytes(b"origin-a");
        let hb = hash_bytes(b"origin-b");

        // fa tagged with origin "wd14-tagger", fb with NULL origin, fc not tagged.
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[
                (
                    ha,
                    vec![(Tag::parse("x:a").unwrap(), Some("wd14-tagger".to_string()))],
                ),
                (hb, vec![(Tag::parse("x:b").unwrap(), None)]),
            ],
        )
        .unwrap();
        // fc: add local tag (null origin via add_mapping)
        tag_file(&db, fc, db.local_service_id().unwrap(), "x:c");

        let q = origin_query(Some("wd14-tagger"));
        let res: Vec<_> = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].hash, ha);
    }

    #[test]
    fn origin_search_named_case_insensitive() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();

        let ha = hash_bytes(b"ci-file");
        insert_named(&db, b"ci-file", "ci.png");
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(
                ha,
                vec![(Tag::parse("x:ci").unwrap(), Some("WD14-Tagger".to_string()))],
            )],
        )
        .unwrap();

        // Query with different case — should still match.
        let q = origin_query(Some("wd14-tagger"));
        let res = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(
            res.len(),
            1,
            "case-insensitive: should match despite case difference"
        );
    }

    #[test]
    fn origin_search_manual_matches_null_origin_files() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();

        let fa = insert_named(&db, b"manual-a", "ma.png");
        insert_named(&db, b"manual-b", "mb.png");
        let hb = hash_bytes(b"manual-b");
        let hfa = hash_bytes(b"manual-a");

        // fa: local (null origin), fb: pulled with named origin.
        tag_file(&db, fa, local, "t:manual");
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(
                hb,
                vec![(
                    Tag::parse("t:pulled").unwrap(),
                    Some("some-tagger".to_string()),
                )],
            )],
        )
        .unwrap();

        // system:origin=manual → None → matches fa (null origin)
        let q = origin_query(None);
        let res = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        let hashes: Vec<_> = res.iter().map(|l| l.hash).collect();
        assert!(
            hashes.contains(&hfa),
            "manual should match file with null origin"
        );
        assert!(
            !hashes.contains(&hb),
            "manual should not match file with named origin only"
        );
    }

    #[test]
    fn origin_search_unknown_name_returns_empty() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();
        let ha = hash_bytes(b"some-file");
        insert_named(&db, b"some-file", "sf.png");
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(
                ha,
                vec![(Tag::parse("t:x").unwrap(), Some("real-tagger".to_string()))],
            )],
        )
        .unwrap();

        let q = origin_query(Some("nonesuch"));
        let res = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert!(
            res.is_empty(),
            "unknown origin name should return empty set"
        );
    }

    #[test]
    fn origin_search_empty_scope_returns_empty() {
        let db = Db::open_in_memory().unwrap();
        // Exercise the `services.is_empty()` short-circuit directly: no real
        // `search` path produces an empty scope, so call the resolver itself.
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();
        let ha = hash_bytes(b"escope-file");
        insert_named(&db, b"escope-file", "es.png");
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(
                ha,
                vec![(Tag::parse("t:y").unwrap(), Some("some-tagger".to_string()))],
            )],
        )
        .unwrap();

        let blocks = BlockMatcher {
            suppressed_tag_ids: HashSet::new(),
            local_service_ids: HashSet::new(),
        };
        let res = db
            .origin_files_matching(Some("some-tagger"), &[], &blocks, None)
            .unwrap();
        assert!(
            res.is_empty(),
            "empty service scope must short-circuit to empty"
        );
        // Sanity: the same origin DOES match once a scope is supplied.
        let res = db
            .origin_files_matching(Some("some-tagger"), &[svc], &blocks, None)
            .unwrap();
        assert_eq!(res.len(), 1, "non-empty scope finds the pulled mapping");
    }

    #[test]
    fn origin_search_negation_subtracts() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();
        let local = db.local_service_id().unwrap();

        let ha = hash_bytes(b"neg-a");
        let hb = hash_bytes(b"neg-b");
        insert_named(&db, b"neg-a", "neg-a.png");
        let fb = insert_named(&db, b"neg-b", "neg-b.png");

        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(
                ha,
                vec![(Tag::parse("t:na").unwrap(), Some("hydrus".to_string()))],
            )],
        )
        .unwrap();
        tag_file(&db, fb, local, "t:nb");

        // -system:origin=hydrus should exclude fa, keep fb.
        let q = not_origin_query(Some("hydrus"));
        let res = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        let hashes: Vec<_> = res.iter().map(|l| l.hash).collect();
        assert!(
            !hashes.contains(&ha),
            "-origin=hydrus must exclude file with that origin"
        );
        assert!(
            hashes.contains(&hb),
            "-origin=hydrus must keep file without that origin"
        );
    }

    #[test]
    fn origin_search_negation_only_seeds_all_files() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();
        let local = db.local_service_id().unwrap();

        let ha = hash_bytes(b"seed-a");
        let hb = hash_bytes(b"seed-b");
        insert_named(&db, b"seed-a", "seed-a.png");
        let fb = insert_named(&db, b"seed-b", "seed-b.png");

        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(
                ha,
                vec![(Tag::parse("t:hydrus").unwrap(), Some("hydrus".to_string()))],
            )],
        )
        .unwrap();
        tag_file(&db, fb, local, "t:local");

        // A lone -system:origin=hydrus should seed all files and subtract hydrus-origin ones.
        let q = not_origin_query(Some("hydrus"));
        let res = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        let hashes: Vec<_> = res.iter().map(|l| l.hash).collect();
        assert!(
            !hashes.contains(&ha),
            "file with hydrus origin must be subtracted"
        );
        assert!(
            hashes.contains(&hb),
            "file without hydrus origin must be in result"
        );
    }

    #[test]
    fn origin_search_positive_combined_with_tag_predicate() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();

        let ha = hash_bytes(b"combo-a");
        let hb = hash_bytes(b"combo-b");
        insert_named(&db, b"combo-a", "combo-a.png");
        insert_named(&db, b"combo-b", "combo-b.png");

        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[
                (
                    ha,
                    vec![(
                        Tag::parse("rating:safe").unwrap(),
                        Some("wd14-tagger".to_string()),
                    )],
                ),
                (
                    hb,
                    vec![(
                        Tag::parse("rating:safe").unwrap(),
                        Some("other-tagger".to_string()),
                    )],
                ),
            ],
        )
        .unwrap();

        // system:origin=wd14-tagger AND rating:safe → only ha.
        let q = Query {
            predicates: vec![
                Predicate::System(SystemPredicate::Origin {
                    name: Some("wd14-tagger".into()),
                }),
                Predicate::Tag(Tag::parse("rating:safe").unwrap(), MatchMode::Expanded),
            ],
        };
        let res = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].hash, ha);
    }

    #[test]
    fn origin_search_visibility_block_rule_excludes_mapping() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();

        let ha = hash_bytes(b"block-origin-file");
        insert_named(&db, b"block-origin-file", "bof.png");
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(
                ha,
                vec![(
                    Tag::parse("blocked:tag").unwrap(),
                    Some("bad-tagger".to_string()),
                )],
            )],
        )
        .unwrap();

        // Without block rule: file is found.
        let q = origin_query(Some("bad-tagger"));
        let before_block = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(before_block.len(), 1);

        // Add block rule on the tag — mapping is suppressed → not visible.
        db.add_block_rule(BlockKind::Tag, "blocked:tag", None)
            .unwrap();
        let after_block = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert!(
            after_block.is_empty(),
            "block rule must suppress visibility of origin match"
        );
    }

    #[test]
    fn origin_search_local_only_scope_excludes_pulled_named_origin() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();

        let ha = hash_bytes(b"scope-test-a");
        let fb = insert_named(&db, b"scope-test-b", "st-b.png");
        insert_named(&db, b"scope-test-a", "st-a.png");

        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(
                ha,
                vec![(
                    Tag::parse("t:pulled").unwrap(),
                    Some("tagger-x".to_string()),
                )],
            )],
        )
        .unwrap();
        // fb: local mapping (null origin)
        tag_file(&db, fb, local, "t:local");

        // LocalOnly: named-origin query must return empty (shared svc excluded).
        let q_named = origin_query(Some("tagger-x"));
        let res_named = db
            .search(&q_named, ReadScope::LocalOnly, Expansion::Expanded)
            .unwrap();
        assert!(
            res_named.is_empty(),
            "LocalOnly excludes shared service, named origin must yield empty"
        );

        // LocalOnly: manual query must return fb (local mapping has null origin).
        let q_manual = origin_query(None);
        let res_manual = db
            .search(&q_manual, ReadScope::LocalOnly, Expansion::Expanded)
            .unwrap();
        let hashes: Vec<_> = res_manual.iter().map(|l| l.hash).collect();
        assert!(
            hashes.contains(&hash_bytes(b"scope-test-b")),
            "LocalOnly manual must return local file"
        );
    }

    // ── system:untagged (#283 slice 1) ───────────────────────────────────────

    /// Build a Query with a single System(Untagged) predicate.
    fn untagged_query() -> Query {
        Query {
            predicates: vec![Predicate::System(SystemPredicate::Untagged)],
        }
    }

    /// Build a Query with a single NotSystem(Untagged) predicate.
    fn not_untagged_query() -> Query {
        Query {
            predicates: vec![Predicate::NotSystem(SystemPredicate::Untagged)],
        }
    }

    #[test]
    fn system_untagged_matches_files_with_no_tags() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let tagged = insert_named(&db, b"tagged-file", "tagged.png");
        insert_named(&db, b"bare-file", "bare.png");
        tag_file(&db, tagged, local, "x:tag");

        let res = db
            .search(&untagged_query(), ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].hash, hash_bytes(b"bare-file"));
    }

    #[test]
    fn system_untagged_negated_matches_tagged_files() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        let tagged = insert_named(&db, b"tagged-file2", "tagged2.png");
        insert_named(&db, b"bare-file2", "bare2.png");
        tag_file(&db, tagged, local, "x:tag");

        let res = db
            .search(
                &not_untagged_query(),
                ReadScope::Merged,
                Expansion::Expanded,
            )
            .unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].hash, hash_bytes(b"tagged-file2"));
    }

    #[test]
    fn system_untagged_composes_with_size() {
        let db = Db::open_in_memory().unwrap();
        // rec(content,name).size == content.len().
        insert_named(&db, b"sm", "small.png"); // 2 bytes, untagged -> excluded by size>10
        insert_named(&db, b"big-untagged-bytes", "big-untagged.png"); // 18 bytes, untagged -> matches
        let local = db.local_service_id().unwrap();
        let big_tagged = insert_named(&db, b"big-tagged-bytes!!!", "big-tagged.png"); // 19 bytes, tagged -> excluded by untagged
        tag_file(&db, big_tagged, local, "x:tag");

        let q = Query {
            predicates: vec![
                Predicate::System(SystemPredicate::Untagged),
                Predicate::System(SystemPredicate::parse("size>10").unwrap()),
            ],
        };
        let res = db
            .search(&q, ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert_eq!(res.len(), 1);
        assert_eq!(res[0].hash, hash_bytes(b"big-untagged-bytes"));
    }

    #[test]
    fn system_untagged_respects_local_only_scope() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();

        let ha = hash_bytes(b"shared-only-tagged");
        insert_named(&db, b"shared-only-tagged", "shared.png");
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(
                ha,
                vec![(
                    Tag::parse("x:shared").unwrap(),
                    Some("tagger-x".to_string()),
                )],
            )],
        )
        .unwrap();

        // LocalOnly: shared-service mapping isn't in scope -> file counts as untagged.
        let res_local = db
            .search(&untagged_query(), ReadScope::LocalOnly, Expansion::Expanded)
            .unwrap();
        assert!(
            res_local.iter().any(|l| l.hash == ha),
            "LocalOnly must treat a file tagged only on a shared service as untagged"
        );

        // Merged: shared-service mapping is in scope -> file is tagged, excluded.
        let res_merged = db
            .search(&untagged_query(), ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert!(
            !res_merged.iter().any(|l| l.hash == ha),
            "Merged must treat the shared-service mapping as a visible tag"
        );
    }

    #[test]
    fn untagged_counts_a_file_whose_only_tag_is_blocked_as_untagged() {
        let db = Db::open_in_memory().unwrap();
        let svc = db.add_shared_service("repo", "http://repo/", None).unwrap();

        let ha = hash_bytes(b"blocked-only-tag-file");
        insert_named(&db, b"blocked-only-tag-file", "blocked.png");
        db.merge_pulled_mappings_in_domain(
            svc,
            "blake3",
            &[(
                ha,
                vec![(
                    Tag::parse("blocked:tag").unwrap(),
                    Some("bad-tagger".to_string()),
                )],
            )],
        )
        .unwrap();

        // Without a block rule: the mapping is visible, so the file is tagged.
        let before_block = db
            .search(&untagged_query(), ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert!(
            !before_block.iter().any(|l| l.hash == ha),
            "file has a visible tag before the block rule is added"
        );

        // Add a block rule on the tag: the mapping is suppressed, so the file
        // reads as untagged — search and display agree (ADR 0006 §2).
        db.add_block_rule(BlockKind::Tag, "blocked:tag", None)
            .unwrap();
        let after_block = db
            .search(&untagged_query(), ReadScope::Merged, Expansion::Expanded)
            .unwrap();
        assert!(
            after_block.iter().any(|l| l.hash == ha),
            "block rule suppresses the only tag, so the file must read as untagged"
        );
    }

    // ── absolute date comparators (#283 slice 2) ─────────────────────────────
    //
    // Pinned epoch seconds (UTC midnight of the named day), matching the
    // parser's `days_from_civil`:
    //   2025-12-31 -> 1_767_139_200
    //   2026-01-01 -> 1_767_225_600
    //   2026-01-15 -> 1_768_435_200
    //   2026-02-01 -> 1_769_904_000

    /// Build a Query with a single System(Date) predicate parsed from `body`.
    fn date_query(body: &str) -> Query {
        Query {
            predicates: vec![Predicate::System(SystemPredicate::parse(body).unwrap())],
        }
    }

    #[test]
    fn date_window_relative_eq_is_empty() {
        // `=Δ` is rejected at parse time (decision 6) so this arm is
        // unreachable through `SystemPredicate::parse`; a direct constructor
        // still needs a well-defined, harmless answer (carried from slice 3
        // review).
        assert_eq!(
            date_window(CmpOp::Eq, DateValue::Relative(86_400), 0),
            (0, 0)
        );
    }

    #[test]
    fn absolute_imported_at_window() {
        let db = Db::open_in_memory().unwrap();
        let before = insert_named(&db, b"before-window", "before.png");
        let start = insert_named(&db, b"at-window-start", "start.png");
        let mid = insert_named(&db, b"inside-window", "mid.png");
        let end = insert_named(&db, b"at-window-end", "end.png");
        set_dates(&db, before, 1_767_139_200, None, None); // 2025-12-31
        set_dates(&db, start, 1_767_225_600, None, None); // 2026-01-01 00:00:00
        set_dates(&db, mid, 1_768_435_200, None, None); // 2026-01-15
        set_dates(&db, end, 1_769_904_000, None, None); // 2026-02-01 00:00:00

        let q = Query {
            predicates: vec![
                Predicate::System(SystemPredicate::parse("imported_at>=2026-01-01").unwrap()),
                Predicate::System(SystemPredicate::parse("imported_at<2026-02-01").unwrap()),
            ],
        };
        let hashes = result_hashes(&db, &q);
        assert_eq!(
            hashes,
            [hash_bytes(b"at-window-start"), hash_bytes(b"inside-window")]
                .into_iter()
                .map(|h| h.to_string())
                .collect()
        );
    }

    #[test]
    fn absolute_date_eq_covers_whole_day() {
        let db = Db::open_in_memory().unwrap();
        let late = insert_named(&db, b"end-of-day", "late.png");
        let next = insert_named(&db, b"start-of-next-day", "next.png");
        set_dates(&db, late, 1_767_311_999, None, None); // 2026-01-01 23:59:59
        set_dates(&db, next, 1_767_312_000, None, None); // 2026-01-02 00:00:00

        let hashes = result_hashes(&db, &date_query("imported_at=2026-01-01"));
        assert_eq!(hashes, [hash_bytes(b"end-of-day").to_string()].into());
    }

    #[test]
    fn absolute_created_at_and_modified_at_use_location_columns() {
        let db = Db::open_in_memory().unwrap();
        let a = insert_named(&db, b"created-jan-modified-feb", "a.png");
        let b = insert_named(&db, b"created-feb-modified-jan", "b.png");
        set_dates(&db, a, unix_now(), Some(1_767_225_600), Some(1_769_904_000));
        set_dates(&db, b, unix_now(), Some(1_769_904_000), Some(1_767_225_600));

        let created_hashes = result_hashes(&db, &date_query("created_at=2026-01-01"));
        assert_eq!(
            created_hashes,
            [hash_bytes(b"created-jan-modified-feb").to_string()].into()
        );

        let modified_hashes = result_hashes(&db, &date_query("modified_at=2026-01-01"));
        assert_eq!(
            modified_hashes,
            [hash_bytes(b"created-feb-modified-jan").to_string()].into()
        );
    }

    #[test]
    fn null_date_excluded_by_compare_included_by_negation() {
        let db = Db::open_in_memory().unwrap();
        let dated = insert_named(&db, b"has-created-at", "dated.png");
        let bare = insert_named(&db, b"no-created-at", "bare.png");
        set_dates(&db, dated, unix_now(), Some(1_767_225_600), None);
        set_dates(&db, bare, unix_now(), None, None);

        let positive = result_hashes(&db, &date_query("created_at>=2020-01-01"));
        assert_eq!(positive, [hash_bytes(b"has-created-at").to_string()].into());

        let q = Query {
            predicates: vec![Predicate::NotSystem(
                SystemPredicate::parse("created_at>=2020-01-01").unwrap(),
            )],
        };
        let negated = result_hashes(&db, &q);
        assert_eq!(negated, [hash_bytes(b"no-created-at").to_string()].into());
    }

    #[test]
    fn absolute_date_composes_with_untagged_and_size() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        // rec(content,name).size == content.len(); 19/20 bytes > 10, 2 bytes !> 10.
        let matches = insert_named(&db, b"untagged-big-recent", "matches.png"); // 19 bytes
        let too_old = insert_named(&db, b"untagged-big-old!!!!", "old.png"); // 20 bytes
        let tagged = insert_named(&db, b"tagged-big-recent!!!", "tagged.png"); // 20 bytes
        let too_small = insert_named(&db, b"sm", "small.png"); // 2 bytes
        set_dates(&db, matches, 1_768_435_200, None, None); // 2026-01-15, in window
        set_dates(&db, too_old, 1_767_139_200, None, None); // 2025-12-31, before window
        set_dates(&db, tagged, 1_768_435_200, None, None); // in window, but tagged
        set_dates(&db, too_small, 1_768_435_200, None, None); // in window, but too small
        tag_file(&db, tagged, local, "x:tag");

        let q = Query {
            predicates: vec![
                Predicate::System(SystemPredicate::Untagged),
                Predicate::System(SystemPredicate::parse("size>10").unwrap()),
                Predicate::System(SystemPredicate::parse("imported_at>=2026-01-01").unwrap()),
            ],
        };
        let hashes = result_hashes(&db, &q);
        assert_eq!(
            hashes,
            [hash_bytes(b"untagged-big-recent").to_string()].into()
        );
    }

    // ── location-backed date semantics (#283 decision 10) ────────────────────

    #[test]
    fn location_dates_ignore_absent_locations() {
        let db = Db::open_in_memory().unwrap();
        let file_id = insert_named(&db, b"absent-location-created", "primary.png");
        // The primary (representative), present location has no qualifying
        // created_at.
        set_dates(&db, file_id, unix_now(), None, None);
        // A second location does qualify, but it is absent — it must not make
        // the file match. `listings_for` already JOINs `l.present = 1`, so an
        // absent-only match would never surface regardless of the date SQL;
        // this exercises the date SQL's own guard directly, on a file that
        // also has a present (non-qualifying) location.
        db.conn
            .execute(
                "INSERT INTO file_locations (file_id, path, mtime, created_at, present, last_seen)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5)",
                params![
                    file_id,
                    path_to_bytes(std::path::Path::new("secondary.png")),
                    None::<i64>,
                    1_767_225_600i64, // 2026-01-01, qualifies — but present = 0
                    1i64,
                ],
            )
            .unwrap();

        let hashes = result_hashes(&db, &date_query("created_at>=2020-01-01"));
        assert!(hashes.is_empty());
    }

    #[test]
    fn location_dates_match_any_present_location() {
        let db = Db::open_in_memory().unwrap();
        let file_id = insert_named(&db, b"two-locations-one-fresh!", "primary.png");
        // The primary (representative) location has no qualifying mtime.
        set_dates(&db, file_id, unix_now(), None, None);
        // A second, present location does — mirrors the columns `insert_named`
        // (via `insert_file`) writes for the first location.
        db.conn
            .execute(
                "INSERT INTO file_locations (file_id, path, mtime, created_at, present, last_seen)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                params![
                    file_id,
                    path_to_bytes(std::path::Path::new("secondary.png")),
                    1_769_904_000i64, // 2026-02-01
                    None::<i64>,
                    1i64,
                ],
            )
            .unwrap();

        let hashes = result_hashes(&db, &date_query("modified_at>=2026-01-01"));
        assert_eq!(
            hashes,
            [hash_bytes(b"two-locations-one-fresh!").to_string()].into()
        );
    }

    // ── relative date comparators (#283 slice 3) ─────────────────────────────

    /// The set of result hashes (hex) for a query evaluated via `search_at`
    /// with a pinned `now`, for order-independent asserts on relative-date
    /// predicates.
    fn result_hashes_at(db: &Db, q: &Query, now: i64) -> std::collections::BTreeSet<String> {
        db.search_at(q, ReadScope::Merged, Expansion::Expanded, now)
            .unwrap()
            .iter()
            .map(|f| f.hash.to_string())
            .collect()
    }

    #[test]
    fn relative_lt_is_within_the_last_window() {
        let db = Db::open_in_memory().unwrap();
        let now = 2_000_000_000;
        let recent = insert_named(&db, b"imported-one-hour-ago", "recent.png");
        let stale = insert_named(&db, b"imported-a-while-back!", "stale.png");
        set_dates(&db, recent, now - 3_600, None, None);
        set_dates(&db, stale, now - 200_000, None, None);

        let hashes = result_hashes_at(&db, &date_query("imported_at<1d"), now);
        assert_eq!(
            hashes,
            [hash_bytes(b"imported-one-hour-ago").to_string()].into()
        );
    }

    #[test]
    fn relative_gt_is_older_than() {
        let db = Db::open_in_memory().unwrap();
        let now = 2_000_000_000;
        let recent = insert_named(&db, b"imported-one-hour-ago", "recent.png");
        let stale = insert_named(&db, b"imported-a-while-back!", "stale.png");
        set_dates(&db, recent, now - 3_600, None, None);
        set_dates(&db, stale, now - 200_000, None, None);

        let hashes = result_hashes_at(&db, &date_query("imported_at>1d"), now);
        assert_eq!(
            hashes,
            [hash_bytes(b"imported-a-while-back!").to_string()].into()
        );
    }

    #[test]
    fn relative_month_is_thirty_days() {
        let db = Db::open_in_memory().unwrap();
        let now = 2_000_000_000;
        let within = insert_named(&db, b"imported-29-days-ago!!!", "within.png");
        let outside = insert_named(&db, b"imported-31-days-ago!!!", "outside.png");
        set_dates(&db, within, now - 29 * 86_400, None, None);
        set_dates(&db, outside, now - 31 * 86_400, None, None);

        let hashes = result_hashes_at(&db, &date_query("imported_at<1m"), now);
        assert_eq!(
            hashes,
            [hash_bytes(b"imported-29-days-ago!!!").to_string()].into()
        );
    }

    #[test]
    fn relative_boundary_is_inclusive_for_le_and_ge() {
        let db = Db::open_in_memory().unwrap();
        let now = 2_000_000_000;
        let boundary = insert_named(&db, b"imported-exactly-one-day", "boundary.png");
        set_dates(&db, boundary, now - 86_400, None, None);
        let boundary_hash = hash_bytes(b"imported-exactly-one-day").to_string();

        assert_eq!(
            result_hashes_at(&db, &date_query("imported_at<=1d"), now),
            [boundary_hash.clone()].into()
        );
        assert_eq!(
            result_hashes_at(&db, &date_query("imported_at>=1d"), now),
            [boundary_hash].into()
        );
        assert!(result_hashes_at(&db, &date_query("imported_at<1d"), now).is_empty());
        assert!(result_hashes_at(&db, &date_query("imported_at>1d"), now).is_empty());
    }

    #[test]
    fn untagged_and_relative_imported_at_together() {
        let db = Db::open_in_memory().unwrap();
        let now = 2_000_000_000;
        let local = db.local_service_id().unwrap();
        let matches = insert_named(&db, b"untagged-and-recent!!!!", "matches.png");
        let tagged = insert_named(&db, b"tagged-but-recent!!!!!!", "tagged.png");
        let stale = insert_named(&db, b"untagged-but-old!!!!!!!", "stale.png");
        set_dates(&db, matches, now - 3_600, None, None);
        set_dates(&db, tagged, now - 3_600, None, None);
        set_dates(&db, stale, now - 200_000, None, None);
        tag_file(&db, tagged, local, "x:tag");

        let q = Query {
            predicates: vec![
                Predicate::System(SystemPredicate::Untagged),
                Predicate::System(SystemPredicate::parse("imported_at<1d").unwrap()),
            ],
        };
        let hashes = result_hashes_at(&db, &q, now);
        assert_eq!(
            hashes,
            [hash_bytes(b"untagged-and-recent!!!!").to_string()].into()
        );
    }

    // ── name: filename glob (#283 slice 4) ────────────────────────────────────

    /// Build a Query with a single System(Name) predicate, via the real parser
    /// so tokenizing/parsing is exercised end to end, not just the executor.
    fn name_query(body: &str) -> Query {
        naiad_core::parse_query(&naiad_core::tokenize(body)).unwrap()
    }

    #[test]
    fn name_glob_matches_basename() {
        let db = Db::open_in_memory().unwrap();
        insert_named(&db, b"file-a-contents!!!!", "a.png");
        insert_named(&db, b"file-b-contents!!!!", "b.png");

        let hashes = result_hashes(&db, &name_query("name:a*"));
        assert_eq!(
            hashes,
            [hash_bytes(b"file-a-contents!!!!").to_string()].into()
        );
    }

    #[test]
    fn name_without_star_is_exact() {
        let db = Db::open_in_memory().unwrap();
        insert_named(&db, b"exact-name-file!!!!!!", "a.png");

        let matches = result_hashes(&db, &name_query("name:a.png"));
        assert_eq!(
            matches,
            [hash_bytes(b"exact-name-file!!!!!!").to_string()].into()
        );

        let no_matches = result_hashes(&db, &name_query("name:a"));
        assert!(no_matches.is_empty());
    }

    #[test]
    fn name_is_case_insensitive() {
        let db = Db::open_in_memory().unwrap();
        insert_named(&db, b"uppercase-name-file!!", "IMG_1.PNG");

        let hashes = result_hashes(&db, &name_query("name:img_*"));
        assert_eq!(
            hashes,
            [hash_bytes(b"uppercase-name-file!!").to_string()].into()
        );
    }

    #[test]
    fn negated_name_excludes() {
        let db = Db::open_in_memory().unwrap();
        insert_named(&db, b"file-a-contents!!!!", "a.png");
        insert_named(&db, b"file-b-contents!!!!", "b.png");

        let hashes = result_hashes(&db, &name_query("-name:a*"));
        assert_eq!(
            hashes,
            [hash_bytes(b"file-b-contents!!!!").to_string()].into()
        );
    }

    #[test]
    fn name_composes_with_untagged_and_size() {
        let db = Db::open_in_memory().unwrap();
        let local = db.local_service_id().unwrap();
        // rec(content,name).size == content.len(); the first three are well
        // past 10 bytes, `tiny.png` is not — it exercises the size conjunct.
        insert_named(&db, b"matches-all-three-conditions", "keep.png");
        let tagged = insert_named(&db, b"tagged-but-otherwise-matching", "tagged.png");
        insert_named(&db, b"right-size-wrong-extension!!!", "keep.jpg");
        insert_named(&db, b"tiny", "tiny.png"); // untagged, name matches, but only 4 bytes
        tag_file(&db, tagged, local, "x:tag");

        let hashes = result_hashes(
            &db,
            &name_query("name:*.png system:untagged system:size>10"),
        );
        assert_eq!(
            hashes,
            [hash_bytes(b"matches-all-three-conditions").to_string()].into()
        );
        assert!(!hashes.contains(&hash_bytes(b"tiny").to_string()));
    }

    #[test]
    fn name_only_query_returns_matches() {
        // Guards the "positive loop continues ⇒ universe" path: a sole `Name`
        // predicate must not intersect the id-set with an (incorrect) empty
        // set from `system_files_matching`.
        let db = Db::open_in_memory().unwrap();
        insert_named(&db, b"file-a-contents!!!!", "a.png");
        insert_named(&db, b"file-b-contents!!!!", "b.png");

        let hashes = result_hashes(&db, &name_query("name:*"));
        assert_eq!(
            hashes,
            [
                hash_bytes(b"file-a-contents!!!!").to_string(),
                hash_bytes(b"file-b-contents!!!!").to_string(),
            ]
            .into()
        );
    }

    #[test]
    fn name_matches_representative_location_only() {
        // The primary location is `x.png`; a second, present location `a.png`
        // is added afterward. `listings_for`'s bare `GROUP BY f.id` (no
        // aggregate) does not *guarantee* which row of a group SQLite picks —
        // only that it is some row from the group. On the current engine and
        // query shape it is observed to return the lowest-rowid row, i.e.
        // insertion order, so the first-inserted (`x.png`, the primary)
        // location wins as the representative here. If that pick ever
        // changes (a SQLite upgrade, a query-shape edit), this test fails
        // loudly rather than silently passing for the wrong reason.
        // `name:a.png` must not match even though a present location named
        // `a.png` exists (decision 14: name matches the representative
        // location only, unlike the any-present-location rule for dates).
        let db = Db::open_in_memory().unwrap();
        let file_id = insert_named(&db, b"multi-location-file!!!!", "x.png");
        db.conn
            .execute(
                "INSERT INTO file_locations (file_id, path, mtime, created_at, present, last_seen)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                params![
                    file_id,
                    path_to_bytes(std::path::Path::new("a.png")),
                    None::<i64>,
                    None::<i64>,
                    1i64,
                ],
            )
            .unwrap();

        let hashes = result_hashes(&db, &name_query("name:a.png"));
        assert!(hashes.is_empty());
    }

    // ── M5: add_mapping_with_origin ──────────────────────────────────────────

    #[test]
    fn add_mapping_with_origin_stamps_origin_id_on_insert() {
        let db = test_db();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec_with_hash(h(1), "a"), m).unwrap();
        let file_id: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT id FROM files WHERE blake3 = ?1",
                [h(1).to_hex()],
                |r| r.get(0),
            )
            .unwrap();
        let svc = db
            .add_local_service("plugin-svc", Some("test-origin"))
            .unwrap();
        let tag = Tag::parse("test:tag").unwrap();
        let tag_id = db.intern_tag(&tag).unwrap();
        let origin_id = db.intern_origin("test-origin").unwrap();

        db.add_mapping_with_origin(file_id, tag_id, svc, Some(origin_id))
            .unwrap();

        let stored: Option<i64> = db
            .raw_conn_for_test()
            .query_row(
                "SELECT origin_id FROM mappings WHERE file_id=?1 AND tag_id=?2 AND service_id=?3",
                [file_id, tag_id, svc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            stored,
            Some(origin_id),
            "origin_id should be stamped on INSERT"
        );
    }

    #[test]
    fn add_mapping_with_origin_does_not_overwrite_on_conflict() {
        // INSERT with origin_id, then try to INSERT again — DO NOTHING means the
        // origin_id on the existing row must be preserved unchanged.
        let db = test_db();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec_with_hash(h(2), "b"), m).unwrap();
        let file_id: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT id FROM files WHERE blake3 = ?1",
                [h(2).to_hex()],
                |r| r.get(0),
            )
            .unwrap();
        let svc = db
            .add_local_service("plugin-svc2", Some("danbooru"))
            .unwrap();
        let tag = Tag::parse("artist:x").unwrap();
        let tag_id = db.intern_tag(&tag).unwrap();
        let oid1 = db.intern_origin("danbooru").unwrap();
        let oid2 = db.intern_origin("gelbooru").unwrap();

        // First insert: stamps danbooru.
        db.add_mapping_with_origin(file_id, tag_id, svc, Some(oid1))
            .unwrap();
        // Second insert with a different origin: must DO NOTHING (origin_id unchanged).
        db.add_mapping_with_origin(file_id, tag_id, svc, Some(oid2))
            .unwrap();

        let stored: Option<i64> = db
            .raw_conn_for_test()
            .query_row(
                "SELECT origin_id FROM mappings WHERE file_id=?1 AND tag_id=?2 AND service_id=?3",
                [file_id, tag_id, svc],
                |r| r.get(0),
            )
            .unwrap();
        // Must still be oid1 — the second INSERT did nothing.
        assert_eq!(
            stored,
            Some(oid1),
            "origin_id must not be overwritten on conflict"
        );
        assert_ne!(stored, Some(oid2), "second origin must not overwrite first");
    }

    #[test]
    fn add_mapping_with_origin_null_origin_is_accepted() {
        // A null origin_id is valid (manual / unattested mapping).
        let db = test_db();
        let m = db.next_scan_marker().unwrap();
        db.insert_file(&rec_with_hash(h(3), "c"), m).unwrap();
        let file_id: i64 = db
            .raw_conn_for_test()
            .query_row(
                "SELECT id FROM files WHERE blake3 = ?1",
                [h(3).to_hex()],
                |r| r.get(0),
            )
            .unwrap();
        let svc = db.add_local_service("plugin-svc3", None).unwrap();
        let tag = Tag::parse("meta:test").unwrap();
        let tag_id = db.intern_tag(&tag).unwrap();

        db.add_mapping_with_origin(file_id, tag_id, svc, None)
            .unwrap();

        let stored: Option<i64> = db
            .raw_conn_for_test()
            .query_row(
                "SELECT origin_id FROM mappings WHERE file_id=?1 AND tag_id=?2 AND service_id=?3",
                [file_id, tag_id, svc],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, None, "null origin_id must be stored as NULL");
    }

    #[test]
    fn origin_id_is_not_in_any_index_or_trigger() {
        // Verify that origin_id is not in any index definition (the no-index
        // guard from ADR 0034 / #151). We inspect sqlite_master for any index
        // that references "origin_id".
        let db = test_db();
        let conn = db.raw_conn_for_test();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                  WHERE type = 'index'
                    AND sql IS NOT NULL
                    AND sql LIKE '%origin_id%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 0,
            "origin_id must not appear in any index (no-index guard)"
        );
    }

    // ── tag_sessions M1 tests ─────────────────────────────────────────────────

    #[test]
    fn tag_session_create_and_get_round_trips() {
        let db = Db::open_in_memory().unwrap();
        let hashes = vec!["aabb".to_string(), "ccdd".to_string()];
        let plugins = vec!["e621".to_string()];
        let id = db
            .create_session(&hashes, &plugins, Some("my session"))
            .unwrap();
        let row = db.get_session(id).unwrap().expect("session must exist");
        assert_eq!(row.id, id);
        assert_eq!(row.status, "active");
        assert_eq!(row.label, "my session");
        let fh: Vec<String> = serde_json::from_str(&row.file_hashes_json).unwrap();
        assert_eq!(fh, hashes);
        let pi: Vec<String> = serde_json::from_str(&row.plugin_ids_json).unwrap();
        assert_eq!(pi, plugins);
    }

    #[test]
    fn tag_session_default_label_uses_file_count() {
        let db = Db::open_in_memory().unwrap();
        let hashes = vec!["aa".to_string(), "bb".to_string(), "cc".to_string()];
        let id = db.create_session(&hashes, &[], None).unwrap();
        let row = db.get_session(id).unwrap().unwrap();
        assert_eq!(row.label, "tag: 3 files");
    }

    #[test]
    fn tag_session_proposals_round_trip() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(&["aabb".to_string()], &["e621".to_string()], None)
            .unwrap();
        db.upsert_proposal(id, "aabb", "e621", "cat").unwrap();
        db.upsert_proposal(id, "aabb", "e621", "dog").unwrap();

        // Cursor mark.
        db.mark_stream_pair(id, "aabb", "e621", "done", None)
            .unwrap();

        let pairs = db.get_session_pairs(id).unwrap();
        assert_eq!(pairs.len(), 1, "one (file,plugin) pair");
        let (fh, pi, outcome, err, props) = &pairs[0];
        assert_eq!(fh, "aabb");
        assert_eq!(pi, "e621");
        assert_eq!(outcome, "done");
        assert!(err.is_none());
        assert_eq!(props.len(), 2);
        assert!(props.iter().all(|(_, vetoed, applied)| !vetoed && !applied));
    }

    #[test]
    fn tag_session_pairs_grouped_query_matches_per_pair_semantics() {
        // Regression for the rehydrate N+1 fix: the single grouped proposals
        // query must attach the right (ordered) tag list to each cursor pair,
        // leave proposal-less pairs empty, and drop orphan proposals that
        // have no cursor row — exactly what the old per-pair loop produced.
        let db = Db::open_in_memory().unwrap();
        let files = vec!["aa".to_string(), "bb".to_string(), "cc".to_string()];
        let plugins = vec!["p1".to_string(), "p2".to_string()];
        let id = db.create_session(&files, &plugins, None).unwrap();

        // aa/p1: two tags (inserted out of order — must come back sorted),
        // one of them applied.
        db.upsert_proposal(id, "aa", "p1", "zebra").unwrap();
        db.upsert_proposal(id, "aa", "p1", "cat").unwrap();
        db.mark_applied(id, "aa", "p1", "cat").unwrap();
        db.mark_stream_pair(id, "aa", "p1", "done", None).unwrap();
        // aa/p2: cursor row with no proposals (no-results file).
        db.mark_stream_pair(id, "aa", "p2", "done", None).unwrap();
        // bb/p1: error outcome, no proposals.
        db.mark_stream_pair(id, "bb", "p1", "error", Some("timeout"))
            .unwrap();
        // bb/p2: one tag, vetoed.
        db.upsert_proposal(id, "bb", "p2", "dog").unwrap();
        db.set_veto(id, "bb", "p2", "dog", true).unwrap();
        db.mark_stream_pair(id, "bb", "p2", "done", None).unwrap();
        // cc/p2: second tag-bearing pair under the SAME plugin as bb/p2 —
        // adjacent same-plugin groups must not bleed tags into each other.
        db.upsert_proposal(id, "cc", "p2", "eel").unwrap();
        db.upsert_proposal(id, "cc", "p2", "fish").unwrap();
        db.mark_stream_pair(id, "cc", "p2", "done", None).unwrap();
        // cc/p1: orphan proposal WITHOUT a cursor row — must not surface.
        db.upsert_proposal(id, "cc", "p1", "ghost").unwrap();

        let pairs = db.get_session_pairs(id).unwrap();
        // Ordered by plugin_id then file_hash; cc/p1 absent (no cursor row).
        let keys: Vec<(&str, &str)> = pairs
            .iter()
            .map(|(f, p, ..)| (f.as_str(), p.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("aa", "p1"),
                ("bb", "p1"),
                ("aa", "p2"),
                ("bb", "p2"),
                ("cc", "p2")
            ]
        );

        let (_, _, outcome, err, props) = &pairs[0];
        assert_eq!(outcome, "done");
        assert!(err.is_none());
        let tags: Vec<&str> = props.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(tags, vec!["cat", "zebra"], "per-pair tags must be sorted");
        assert_eq!(
            props[0],
            ("cat".to_string(), false, true),
            "applied flag round-trips"
        );

        let (_, _, outcome, err, props) = &pairs[1];
        assert_eq!(outcome, "error");
        assert_eq!(err.as_deref(), Some("timeout"));
        assert!(props.is_empty());

        assert!(pairs[2].4.is_empty(), "no-proposal pair must be empty");

        let (_, _, _, _, props) = &pairs[3];
        assert_eq!(props.len(), 1);
        assert_eq!(props[0], ("dog".to_string(), true, false));

        let (_, _, _, _, props) = &pairs[4];
        let tags: Vec<&str> = props.iter().map(|(t, ..)| t.as_str()).collect();
        assert_eq!(
            tags,
            vec!["eel", "fish"],
            "same-plugin neighbour must not bleed"
        );
    }

    #[test]
    fn tag_session_cursor_scan_returns_done_pairs() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(
                &["aa".to_string(), "bb".to_string()],
                &["p1".to_string()],
                None,
            )
            .unwrap();
        db.mark_stream_pair(id, "aa", "p1", "done", None).unwrap();
        db.mark_stream_pair(id, "bb", "p1", "error", Some("timeout"))
            .unwrap();

        let done = db.stream_pairs_done(id, "p1").unwrap();
        assert_eq!(done.len(), 2);
        let done_aa = done.iter().find(|(f, _, _, _)| f == "aa").unwrap();
        assert_eq!(done_aa.2, "done");
        assert!(done_aa.3.is_none());
        let done_bb = done.iter().find(|(f, _, _, _)| f == "bb").unwrap();
        assert_eq!(done_bb.2, "error");
        assert_eq!(done_bb.3.as_deref(), Some("timeout"));
    }

    #[test]
    fn stream_done_proposals_set_based_skip_map() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(
                &[
                    "aa".to_string(),
                    "bb".to_string(),
                    "cc".to_string(),
                    "dd".to_string(),
                ],
                &["p1".to_string(), "p2".to_string()],
                None,
            )
            .unwrap();
        // p1: aa done with two tags (inserted out of order), bb done no-results,
        //     cc error (must be excluded even though it has a stray proposal).
        db.upsert_proposal(id, "aa", "p1", "zebra").unwrap();
        db.upsert_proposal(id, "aa", "p1", "cat").unwrap();
        db.mark_stream_pair(id, "aa", "p1", "done", None).unwrap();
        db.mark_stream_pair(id, "bb", "p1", "done", None).unwrap();
        db.upsert_proposal(id, "cc", "p1", "orphan").unwrap();
        db.mark_stream_pair(id, "cc", "p1", "error", Some("boom"))
            .unwrap();
        // p2 neighbour that must not bleed into p1's map.
        db.upsert_proposal(id, "aa", "p2", "otherplugin").unwrap();
        db.mark_stream_pair(id, "aa", "p2", "done", None).unwrap();

        let map = db.stream_done_proposals(id, "p1").unwrap();
        // Only the two 'done' p1 files are keys; the 'error' file is excluded.
        assert_eq!(
            map.len(),
            2,
            "error pair must be excluded from the skip map"
        );
        assert_eq!(
            map.get("aa").map(|v| v.as_slice()),
            Some(["cat".to_string(), "zebra".to_string()].as_slice()),
            "done pair tags must be present and sorted"
        );
        assert_eq!(
            map.get("bb"),
            Some(&Vec::<String>::new()),
            "no-result 'done' pair must still be a key (mapped to empty) so it is skipped on resume"
        );
        assert!(
            !map.contains_key("cc"),
            "error pair must be re-streamed, not skipped"
        );
        assert!(
            !map.get("aa").unwrap().contains(&"otherplugin".to_string()),
            "another plugin's proposal must not bleed into p1's map"
        );
    }

    #[test]
    fn tag_session_veto_update() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(&["aa".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.upsert_proposal(id, "aa", "p1", "fox").unwrap();
        db.mark_stream_pair(id, "aa", "p1", "done", None).unwrap();

        // Veto it.
        db.set_veto(id, "aa", "p1", "fox", true).unwrap();
        let pairs = db.get_session_pairs(id).unwrap();
        let (_, _, _, _, props) = &pairs[0];
        assert!(props[0].1, "fox must be vetoed");

        // Un-veto it.
        db.set_veto(id, "aa", "p1", "fox", false).unwrap();
        let pairs = db.get_session_pairs(id).unwrap();
        let (_, _, _, _, props) = &pairs[0];
        assert!(!props[0].1, "fox must no longer be vetoed");
    }

    #[test]
    fn tag_session_applied_flag_set_and_clear() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(&["aa".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.upsert_proposal(id, "aa", "p1", "wolf").unwrap();
        db.mark_stream_pair(id, "aa", "p1", "done", None).unwrap();

        db.mark_applied(id, "aa", "p1", "wolf").unwrap();
        let pairs = db.get_session_pairs(id).unwrap();
        assert!(pairs[0].4[0].2, "wolf must be applied");

        db.clear_applied(id, "aa", "p1", "wolf").unwrap();
        let pairs = db.get_session_pairs(id).unwrap();
        assert!(!pairs[0].4[0].2, "wolf must no longer be applied");
    }

    #[test]
    fn tag_session_cascade_delete() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(&["aa".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.upsert_proposal(id, "aa", "p1", "bear").unwrap();
        db.mark_stream_pair(id, "aa", "p1", "done", None).unwrap();

        db.delete_session(id).unwrap();

        // Session row gone.
        assert!(
            db.get_session(id).unwrap().is_none(),
            "session must be deleted"
        );

        // Child rows gone (verify via raw connection).
        let conn = db.raw_conn_for_test();
        let prop_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tag_session_proposals WHERE session_id = ?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(prop_count, 0, "proposals must cascade-delete");
        let cursor_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tag_session_stream_state WHERE session_id = ?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cursor_count, 0, "stream state must cascade-delete");
    }

    #[test]
    fn tag_session_gc_deletes_only_stale_non_applied() {
        let db = Db::open_in_memory().unwrap();

        // Create an active session with old updated_at (simulate stale).
        let id_stale = db
            .create_session(&["aa".to_string()], &["p1".to_string()], None)
            .unwrap();
        // Backdate updated_at to 30 days ago.
        let thirty_days_ago = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64)
            - 30 * 86400;
        db.raw_conn_for_test()
            .execute(
                "UPDATE tag_sessions SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![thirty_days_ago, id_stale],
            )
            .unwrap();

        // Create a fresh active session (should survive GC).
        let id_fresh = db
            .create_session(&["bb".to_string()], &["p1".to_string()], None)
            .unwrap();

        // Create an applied session with old updated_at (must NOT be reaped).
        let id_applied = db
            .create_session(&["cc".to_string()], &["p2".to_string()], None)
            .unwrap();
        db.set_session_status(id_applied, "applied").unwrap();
        db.raw_conn_for_test()
            .execute(
                "UPDATE tag_sessions SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![thirty_days_ago, id_applied],
            )
            .unwrap();

        // GC threshold: 14 days ago.
        let threshold = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64)
            - 14 * 86400;
        let reaped = db.gc_stale_sessions(threshold).unwrap();
        assert_eq!(reaped, 1, "only the stale active session must be reaped");
        assert!(
            db.get_session(id_stale).unwrap().is_none(),
            "stale session must be gone"
        );
        assert!(
            db.get_session(id_fresh).unwrap().is_some(),
            "fresh session must survive"
        );
        assert!(
            db.get_session(id_applied).unwrap().is_some(),
            "applied session must survive GC"
        );
    }

    #[test]
    fn tag_session_upsert_proposal_preserves_veto_on_restream() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(&["aa".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.upsert_proposal(id, "aa", "p1", "cat").unwrap();
        db.set_veto(id, "aa", "p1", "cat", true).unwrap();

        // Re-stream the same proposal — must not reset vetoed.
        db.upsert_proposal(id, "aa", "p1", "cat").unwrap();
        let pairs = db.get_session_pairs(id).unwrap();
        // No stream-state row yet so pairs is empty — check via proposals directly.
        let conn = db.raw_conn_for_test();
        let vetoed: i64 = conn
            .query_row(
                "SELECT vetoed FROM tag_session_proposals
                 WHERE session_id = ?1 AND file_hash = 'aa' AND plugin_id = 'p1' AND tag = 'cat'",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(vetoed, 1, "veto must be preserved on re-upsert");
        drop(pairs);
    }

    #[test]
    fn tag_session_list_unfinished_excludes_applied() {
        let db = Db::open_in_memory().unwrap();
        let id_active = db
            .create_session(&["aa".to_string()], &["p1".to_string()], None)
            .unwrap();
        let id_applied = db
            .create_session(&["bb".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.set_session_status(id_applied, "applied").unwrap();

        let list = db.list_unfinished_sessions().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, id_active);
    }

    // ── M3/M4 DB method tests ──────────────────────────────────────────────────

    #[test]
    fn file_proposals_returns_all_tags_for_pair() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(&["aa".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.upsert_proposal(id, "aa", "p1", "cat").unwrap();
        db.upsert_proposal(id, "aa", "p1", "dog").unwrap();
        // Vetoed tag still included (file_proposals is not filtered by veto).
        db.upsert_proposal(id, "aa", "p1", "fox").unwrap();
        db.set_veto(id, "aa", "p1", "fox", true).unwrap();

        let tags = db.file_proposals(id, "p1", "aa").unwrap();
        assert_eq!(tags, vec!["cat", "dog", "fox"]);
    }

    #[test]
    fn accepted_proposals_for_plugin_filters_vetoed() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(
                &["aa".to_string(), "bb".to_string()],
                &["p1".to_string()],
                None,
            )
            .unwrap();
        db.upsert_proposal(id, "aa", "p1", "cat").unwrap();
        db.upsert_proposal(id, "aa", "p1", "dog").unwrap();
        db.set_veto(id, "aa", "p1", "dog", true).unwrap(); // vetoed
        db.upsert_proposal(id, "bb", "p1", "wolf").unwrap();

        let result = db.accepted_proposals_for_plugin(id, "p1").unwrap();
        // Only non-vetoed rows.
        assert_eq!(result.len(), 2, "two files with accepted proposals");
        let aa = result.iter().find(|(h, _)| h == "aa").unwrap();
        assert_eq!(aa.1, vec!["cat"]);
        let bb = result.iter().find(|(h, _)| h == "bb").unwrap();
        assert_eq!(bb.1, vec!["wolf"]);
    }

    #[test]
    fn applied_proposals_for_plugin_returns_only_applied_rows() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(&["aa".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.upsert_proposal(id, "aa", "p1", "cat").unwrap();
        db.upsert_proposal(id, "aa", "p1", "dog").unwrap();
        // Mark only cat as applied.
        db.mark_applied(id, "aa", "p1", "cat").unwrap();

        let result = db.applied_proposals_for_plugin(id, "p1").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, "aa");
        assert_eq!(result[0].1, vec!["cat"]);
    }

    #[test]
    fn clear_applied_for_plugin_resets_only_plugin_rows() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(
                &["aa".to_string()],
                &["p1".to_string(), "p2".to_string()],
                None,
            )
            .unwrap();
        db.upsert_proposal(id, "aa", "p1", "cat").unwrap();
        db.mark_applied(id, "aa", "p1", "cat").unwrap();
        db.upsert_proposal(id, "aa", "p2", "dog").unwrap();
        db.mark_applied(id, "aa", "p2", "dog").unwrap();

        let cleared = db.clear_applied_for_plugin(id, "p1").unwrap();
        assert_eq!(cleared, 1, "one row cleared for p1");

        // p1 is cleared, p2 is not.
        let p1_applied = db.applied_proposals_for_plugin(id, "p1").unwrap();
        assert!(p1_applied.is_empty(), "p1 applied rows must be cleared");
        let p2_applied = db.applied_proposals_for_plugin(id, "p2").unwrap();
        assert_eq!(p2_applied.len(), 1, "p2 applied rows must be untouched");
    }

    #[test]
    fn has_pending_proposals_true_when_unapplied_accepted_exist() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(&["aa".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.upsert_proposal(id, "aa", "p1", "cat").unwrap();
        // accepted but not applied
        assert!(db.has_pending_proposals(id).unwrap());

        db.mark_applied(id, "aa", "p1", "cat").unwrap();
        assert!(
            !db.has_pending_proposals(id).unwrap(),
            "no pending after apply"
        );
    }

    #[test]
    fn has_pending_proposals_vetoed_row_does_not_count() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(&["aa".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.upsert_proposal(id, "aa", "p1", "cat").unwrap();
        db.set_veto(id, "aa", "p1", "cat", true).unwrap();
        // Only row is vetoed, so no pending accepted proposals.
        assert!(
            !db.has_pending_proposals(id).unwrap(),
            "vetoed row must not count as pending"
        );
    }

    // ── Finding-1 regression: session_is_fully_streamed ──────────────────────

    /// A session with all pairs done must report fully streamed.
    #[test]
    fn session_is_fully_streamed_true_when_all_done() {
        let db = Db::open_in_memory().unwrap();
        // 2 files × 1 plugin = 2 expected pairs.
        let id = db
            .create_session(
                &["aa".to_string(), "bb".to_string()],
                &["p1".to_string()],
                None,
            )
            .unwrap();
        db.mark_stream_pair(id, "aa", "p1", "done", None).unwrap();
        db.mark_stream_pair(id, "bb", "p1", "done", None).unwrap();
        assert!(
            db.session_is_fully_streamed(id).unwrap(),
            "all pairs done → fully streamed"
        );
    }

    /// Regression (finding 1, partial-stream path): a session where only a
    /// subset of (file, plugin) pairs have been streamed must NOT report
    /// fully streamed, even if no accepted proposals remain.
    #[test]
    fn session_is_fully_streamed_false_when_partial() {
        let db = Db::open_in_memory().unwrap();
        // 2 files × 1 plugin = 2 expected pairs; only 1 streamed.
        let id = db
            .create_session(
                &["aa".to_string(), "bb".to_string()],
                &["p1".to_string()],
                None,
            )
            .unwrap();
        db.mark_stream_pair(id, "aa", "p1", "done", None).unwrap();
        // "bb" never streamed.
        assert!(
            !db.session_is_fully_streamed(id).unwrap(),
            "partial stream must not be treated as fully streamed"
        );
    }

    /// Regression (finding 1, un-streamed second plugin): if a session has two
    /// plugins but only one plugin's pairs have been streamed, the session must
    /// not report fully streamed.
    #[test]
    fn session_is_fully_streamed_false_when_second_plugin_not_streamed() {
        let db = Db::open_in_memory().unwrap();
        // 1 file × 2 plugins = 2 expected pairs.
        let id = db
            .create_session(
                &["aa".to_string()],
                &["p1".to_string(), "p2".to_string()],
                None,
            )
            .unwrap();
        db.mark_stream_pair(id, "aa", "p1", "done", None).unwrap();
        // p2 never streamed.
        assert!(
            !db.session_is_fully_streamed(id).unwrap(),
            "un-streamed second plugin must not count as fully streamed"
        );
    }

    // ── Finding-3: gc_applied_sessions ───────────────────────────────────────

    /// Applied sessions older than the threshold must be reaped; newer applied
    /// sessions and non-applied sessions must survive.
    #[test]
    fn gc_applied_sessions_reaps_old_applied_only() {
        let db = Db::open_in_memory().unwrap();
        let thirty_days_ago = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64)
            - 30 * 86400;

        // Stale applied session — must be reaped.
        let id_old = db
            .create_session(&["aa".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.set_session_status(id_old, "applied").unwrap();
        db.raw_conn_for_test()
            .execute(
                "UPDATE tag_sessions SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![thirty_days_ago, id_old],
            )
            .unwrap();

        // Fresh applied session — must survive.
        let id_fresh = db
            .create_session(&["bb".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.set_session_status(id_fresh, "applied").unwrap();

        // Active session with old updated_at — must NOT be reaped by this GC.
        let id_active = db
            .create_session(&["cc".to_string()], &["p1".to_string()], None)
            .unwrap();
        db.raw_conn_for_test()
            .execute(
                "UPDATE tag_sessions SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![thirty_days_ago, id_active],
            )
            .unwrap();

        let threshold = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64)
            - 29 * 86400; // 29 days ago
        let reaped = db.gc_applied_sessions(threshold).unwrap();
        assert_eq!(reaped, 1, "only the stale applied session must be reaped");
        assert!(
            db.get_session(id_old).unwrap().is_none(),
            "stale applied session must be gone"
        );
        assert!(
            db.get_session(id_fresh).unwrap().is_some(),
            "fresh applied session must survive"
        );
        assert!(
            db.get_session(id_active).unwrap().is_some(),
            "active session must not be reaped by gc_applied_sessions"
        );
    }

    // ── Finding-fix: add_session_plugin ──────────────────────────────────────

    /// add_session_plugin persists the plugin id into the session row; a second
    /// call with a different plugin unions it in.
    #[test]
    fn add_session_plugin_persists_and_unions() {
        let db = Db::open_in_memory().unwrap();
        // Session created with empty plugin list (mirrors what the UI does).
        let id = db.create_session(&["aa".to_string()], &[], None).unwrap();

        // First stream request arrives with "e621".
        db.add_session_plugin(id, "e621").unwrap();
        let row = db.get_session(id).unwrap().unwrap();
        let ids: Vec<String> = serde_json::from_str(&row.plugin_ids_json).unwrap();
        assert_eq!(ids, vec!["e621"], "first plugin must be persisted");

        // Second stream request arrives with "danbooru" (second plugin).
        db.add_session_plugin(id, "danbooru").unwrap();
        let row = db.get_session(id).unwrap().unwrap();
        let ids: Vec<String> = serde_json::from_str(&row.plugin_ids_json).unwrap();
        assert!(
            ids.contains(&"e621".to_string()),
            "e621 must still be present"
        );
        assert!(
            ids.contains(&"danbooru".to_string()),
            "danbooru must be unioned in"
        );
        assert_eq!(ids.len(), 2, "no duplicates");

        // Calling again with an existing plugin is a no-op (no duplicates).
        db.add_session_plugin(id, "e621").unwrap();
        let row = db.get_session(id).unwrap().unwrap();
        let ids: Vec<String> = serde_json::from_str(&row.plugin_ids_json).unwrap();
        assert_eq!(ids.len(), 2, "repeated add must not duplicate");
    }

    /// A session created with empty plugin_ids must never be reported as fully
    /// streamed, even before any stream has run (regression: was returning true
    /// because expected == 0 triggered trivially-complete).
    #[test]
    fn session_is_fully_streamed_false_when_plugin_ids_empty() {
        let db = Db::open_in_memory().unwrap();
        let id = db.create_session(&["aa".to_string()], &[], None).unwrap();
        assert!(
            !db.session_is_fully_streamed(id).unwrap(),
            "empty plugin_ids must never be trivially complete"
        );
    }

    // ── Finding-fix: cross-plugin veto leak ──────────────────────────────────

    /// Regression: when two plugins both propose the same tag T1, vetoing T1
    /// via one plugin's entry must veto it in all plugin rows (tag-scoped).
    /// Durable apply for the second plugin must then write only the non-vetoed tags.
    #[test]
    fn set_veto_is_tag_scoped_across_plugins() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .create_session(
                &["aa".to_string()],
                &["plug-a".to_string(), "plug-b".to_string()],
                None,
            )
            .unwrap();

        // Both plugins propose T1; plug-b alone proposes T2.
        db.upsert_proposal(id, "aa", "plug-a", "T1").unwrap();
        db.upsert_proposal(id, "aa", "plug-b", "T1").unwrap();
        db.upsert_proposal(id, "aa", "plug-b", "T2").unwrap();

        // Veto T1 through plug-a's curation entry.
        db.set_veto(id, "aa", "plug-a", "T1", true).unwrap();

        // plug-b's T1 row must also be vetoed (tag-scoped veto).
        let plug_b_accepted = db.accepted_proposals_for_plugin(id, "plug-b").unwrap();
        // Only T2 should be accepted for plug-b.
        assert_eq!(
            plug_b_accepted.len(),
            1,
            "one file with accepted proposals for plug-b"
        );
        assert_eq!(
            plug_b_accepted[0].1,
            vec!["T2".to_string()],
            "T1 must be vetoed for plug-b too; only T2 must remain accepted"
        );

        // Un-veto T1 — both plugins' rows must revert.
        db.set_veto(id, "aa", "plug-a", "T1", false).unwrap();
        let plug_b_accepted = db.accepted_proposals_for_plugin(id, "plug-b").unwrap();
        let tags: Vec<&str> = plug_b_accepted
            .iter()
            .flat_map(|(_, ts)| ts.iter().map(|s| s.as_str()))
            .collect();
        assert!(
            tags.contains(&"T1"),
            "T1 must be un-vetoed for plug-b after un-veto"
        );
    }
}

#[cfg(test)]
mod saved_searches_tests {
    use super::Db;

    #[test]
    fn list_empty_returns_empty() {
        let db = Db::open_in_memory().unwrap();
        let result = db.list_saved_searches().unwrap();
        assert!(result.is_empty(), "fresh db must have no saved searches");
    }

    #[test]
    fn insert_and_list_round_trip() {
        let db = Db::open_in_memory().unwrap();
        let s = db
            .insert_saved_search("My Search", "character:samus")
            .unwrap();
        assert_eq!(s.name, "My Search");
        assert_eq!(s.query, "character:samus");
        assert!(s.id > 0);

        let list = db.list_saved_searches().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0], s);
    }

    #[test]
    fn insert_trims_and_falls_back_name() {
        let db = Db::open_in_memory().unwrap();
        // Blank name falls back to query.
        let s = db.insert_saved_search("   ", "  character:link  ").unwrap();
        assert_eq!(
            s.name, "character:link",
            "name must fall back to trimmed query"
        );
        assert_eq!(s.query, "character:link");
    }

    #[test]
    fn insert_assigns_ascending_sort_pos() {
        let db = Db::open_in_memory().unwrap();
        let a = db.insert_saved_search("A", "q:a").unwrap();
        let b = db.insert_saved_search("B", "q:b").unwrap();
        let c = db.insert_saved_search("C", "q:c").unwrap();
        let list = db.list_saved_searches().unwrap();
        assert_eq!(list[0].id, a.id);
        assert_eq!(list[1].id, b.id);
        assert_eq!(list[2].id, c.id);
    }

    #[test]
    fn delete_existing_returns_true() {
        let db = Db::open_in_memory().unwrap();
        let s = db.insert_saved_search("X", "q:x").unwrap();
        assert!(db.delete_saved_search(s.id).unwrap());
        assert!(db.list_saved_searches().unwrap().is_empty());
    }

    #[test]
    fn delete_missing_returns_false() {
        let db = Db::open_in_memory().unwrap();
        assert!(!db.delete_saved_search(99999).unwrap());
    }

    #[test]
    fn reorder_changes_list_order() {
        let db = Db::open_in_memory().unwrap();
        let a = db.insert_saved_search("A", "q:a").unwrap();
        let b = db.insert_saved_search("B", "q:b").unwrap();
        let c = db.insert_saved_search("C", "q:c").unwrap();
        // Reorder: c, a, b
        db.reorder_saved_searches(&[c.id, a.id, b.id]).unwrap();
        let list = db.list_saved_searches().unwrap();
        assert_eq!(list[0].id, c.id);
        assert_eq!(list[1].id, a.id);
        assert_eq!(list[2].id, b.id);
    }

    #[test]
    fn reorder_appends_missing_ids() {
        let db = Db::open_in_memory().unwrap();
        let a = db.insert_saved_search("A", "q:a").unwrap();
        let b = db.insert_saved_search("B", "q:b").unwrap();
        let c = db.insert_saved_search("C", "q:c").unwrap();
        // Pass only [b, a]; c is unlisted → appended after in existing order.
        db.reorder_saved_searches(&[b.id, a.id]).unwrap();
        let list = db.list_saved_searches().unwrap();
        assert_eq!(list[0].id, b.id);
        assert_eq!(list[1].id, a.id);
        assert_eq!(list[2].id, c.id, "unlisted id must be appended at the end");
    }

    #[test]
    fn reorder_rejects_unknown_id() {
        let db = Db::open_in_memory().unwrap();
        let a = db.insert_saved_search("A", "q:a").unwrap();
        let err = db.reorder_saved_searches(&[a.id, 99999]).unwrap_err();
        assert!(
            err.to_string().contains("unknown id"),
            "must report unknown id: {err}"
        );
    }

    #[test]
    fn reorder_rejects_duplicate_id() {
        let db = Db::open_in_memory().unwrap();
        let a = db.insert_saved_search("A", "q:a").unwrap();
        let err = db.reorder_saved_searches(&[a.id, a.id]).unwrap_err();
        assert!(
            err.to_string().contains("duplicate id"),
            "must report duplicate id: {err}"
        );
    }

    #[test]
    fn reorder_empty_list_renumbers_existing_rows() {
        // Passing an empty slice is valid: existing rows are kept in their
        // current order and renumbered 0..n with dense sort_pos values.
        // To prove the test is not a no-op, we first scramble the order to
        // [b, a], then pass the empty slice and verify the b-first order is
        // both preserved and renumbered.
        let db = Db::open_in_memory().unwrap();
        let a = db.insert_saved_search("A", "q:a").unwrap();
        let b = db.insert_saved_search("B", "q:b").unwrap();
        // Scramble: explicitly put b before a.
        db.reorder_saved_searches(&[b.id, a.id]).unwrap();
        // Now pass empty — should retain [b, a] order and renumber.
        db.reorder_saved_searches(&[]).unwrap();
        let list = db.list_saved_searches().unwrap();
        assert_eq!(
            list[0].id, b.id,
            "b must still be first after empty reorder"
        );
        assert_eq!(
            list[1].id, a.id,
            "a must still be second after empty reorder"
        );
        // Verify dense sort_pos via raw connection — the public list is ordered
        // by sort_pos, so the ordering above already proves renumbering, but we
        // check the raw values explicitly to guard against subtle migrations.
        let conn = db.raw_conn_for_test();
        let pos_b: i64 = conn
            .query_row(
                "SELECT sort_pos FROM saved_searches WHERE id = ?1",
                [b.id],
                |r| r.get(0),
            )
            .unwrap();
        let pos_a: i64 = conn
            .query_row(
                "SELECT sort_pos FROM saved_searches WHERE id = ?1",
                [a.id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pos_b, 0, "b sort_pos must be 0");
        assert_eq!(pos_a, 1, "a sort_pos must be 1");
    }

    #[test]
    fn migration_creates_saved_searches_table() {
        let db = Db::open_in_memory().unwrap();
        let conn = db.raw_conn_for_test();
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'saved_searches'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            exists, 1,
            "saved_searches table must exist (migration 0042)"
        );
    }
}
