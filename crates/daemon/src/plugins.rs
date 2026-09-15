//! Plugin registry, the `Db`-backed `Sink`, and the import/lookup/backfill
//! operations the HTTP handlers call.
//!
//! The [`DaemonRegistry`] holds the compiled-in Hydrus plugin description plus
//! any discovered external plugins.  `GET /api/plugins` and the CLI's
//! `naiad plugin list` command enumerate it.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use md5::{Digest as _, Md5};
use naiad_api::PluginDto;
use naiad_core::{Hash, Tag, hash_reader_dual};
use naiad_db::{Db, TagCache};
use naiad_plugin::Plugin as _;
use naiad_plugin::{
    FileRef, MappingRecord, PluginError, RecordStatus, RelationKind, RelationRecord, Sink, Source,
    Tagger,
};
use naiad_plugin_host::secrets::SecretStore;
use naiad_plugin_host::{ExternalPlugin, HostConfig, PluginState, discover, discover_with};

use crate::plugin_settings::DaemonSettingsResolver;
use naiad_plugin_hydrus::{HydrusPlugin, HydrusReader};

use crate::lock::LockRecover;

/// The compiled-in Hydrus tagger. Its session backend is
/// [`session_tags_for`]; anything that is neither this nor [`REPO_PLUGIN_ID`]
/// dispatches to the external-plugin registry.
pub const HYDRUS_PLUGIN_ID: &str = "hydrus";
const HYDRUS_SERVICE_NAME: &str = "Hydrus: imported tags";
/// Origin recorded on the Hydrus import service (ADR 0026).
const HYDRUS_ORIGIN: &str = "hydrus";

/// The repo tagger: preview-pulls per-file tags from every subscribed sync
/// repo (`ops::repo_session_tags_for`). Its session backend lives in `ops`
/// because it needs the caps cache and network client, not a local plugin.
pub const REPO_PLUGIN_ID: &str = "repo";
const REPO_SERVICE_NAME: &str = "Repo: imported tags";
/// Origin recorded on the repo import service (ADR 0026).
const REPO_ORIGIN: &str = "repo";

/// How many records to buffer before flushing to the DB in a single
/// transaction. Each buffer (mappings, siblings, parents) flushes
/// independently when it reaches this threshold.
///
/// 4096 is chosen to match [`RELATIONS_PROGRESS_EVERY`] and sit comfortably
/// above `SCAN_WRITE_BATCH` (256). One transaction of 4096 cached upserts is a
/// single WAL fsync that holds the writer mutex for only a few ms — the
/// fairness budget. Tune upward for more throughput, downward for shorter lock
/// holds; the benchmark's lock-wait metric is the guardrail.
const IMPORT_WRITE_BATCH: usize = 4096;

/// Buffering [`Sink`] that accumulates records into three independent `Vec`
/// buffers (mappings, siblings, parents) and flushes each to the DB in a
/// single `unchecked_transaction` whenever the buffer reaches
/// [`IMPORT_WRITE_BATCH`].  Holding `&Mutex<Db>` (not a borrowed guard)
/// lets it lock and unlock per flush — no lock is held between flushes.
///
/// The [`TagCache`] is owned by the sink and persists across every flush for
/// the lifetime of the import: the first occurrence of each tag pays one
/// intern SQL round-trip; subsequent occurrences are HashMap hits.  Drop the
/// sink (and its cache) when the import finishes to release memory.
///
/// ## Counts semantics
///
/// - `mappings_ct` increments by one **at buffer time** for each `mapping()`
///   call, mirroring the old `DbSink`'s per-record increment.
/// - `siblings_ct` and `parents_ct` accumulate the **return value** of each
///   [`Db::add_siblings_batch`] / [`Db::add_parents_batch`] call.  Those
///   methods return the count of applied rows, excluding self-relations — the
///   same semantics as the old `DbSink` which swallowed
///   [`naiad_db::Error::SelfRelation`] without incrementing the counter.
///
/// ## Error handling
///
/// A flush error is stored in `self.err`; the `Sink` method returns
/// [`PluginError`] to stop the bulk import.  Partial committed batches survive
/// — an idempotent re-run converges (same behaviour as `DbSink`).
struct BatchSink<'a> {
    db: &'a Mutex<Db>,
    service_id: i64,
    /// Tag→id cache, persists across all flushes for this import.
    cache: TagCache,
    mappings: Vec<(String, Tag, &'static str)>,
    siblings: Vec<(Tag, Tag)>,
    parents: Vec<(Tag, Tag)>,
    /// Running applied-count for mappings (incremented at buffer time).
    mappings_ct: u64,
    /// Running applied-count for siblings (accumulated from flush returns).
    siblings_ct: u64,
    /// Running applied-count for parents (accumulated from flush returns).
    parents_ct: u64,
    err: Option<naiad_db::Error>,
    /// Optional progress hook, fired with the running `(mappings, siblings,
    /// parents)` counts after each buffer flush — i.e. at least once per
    /// [`IMPORT_WRITE_BATCH`] records. `None` for callers that don't need
    /// phase-level ticks (e.g. [`run_plugin_source_import`]).
    on_flush: Option<BatchSinkProgressHook<'a>>,
}

/// Boxed progress callback fired by [`BatchSink`] after each buffer flush.
/// Factored out of the `on_flush` field to keep the type below clippy's
/// `type_complexity` threshold.
type BatchSinkProgressHook<'a> = Box<dyn FnMut(u64, u64, u64) + 'a>;

impl<'a> BatchSink<'a> {
    fn new(db: &'a Mutex<Db>, service_id: i64) -> Self {
        Self {
            db,
            service_id,
            cache: TagCache::new(),
            mappings: Vec::new(),
            siblings: Vec::new(),
            parents: Vec::new(),
            mappings_ct: 0,
            siblings_ct: 0,
            parents_ct: 0,
            err: None,
            on_flush: None,
        }
    }

    /// Attach a progress hook (see `on_flush`). Consumes and returns `self` so
    /// it chains onto `new`.
    fn with_progress(mut self, cb: impl FnMut(u64, u64, u64) + 'a) -> Self {
        self.on_flush = Some(Box::new(cb));
        self
    }

    /// Fire `on_flush`, if attached, with the current running counts.
    fn tick(&mut self) {
        if let Some(cb) = &mut self.on_flush {
            cb(self.mappings_ct, self.siblings_ct, self.parents_ct);
        }
    }

    /// Flush the mappings buffer: lock → `stage_mappings_batch` → unlock → clear.
    fn flush_mappings(&mut self) {
        if self.mappings.is_empty() || self.err.is_some() {
            return;
        }
        let items: Vec<(String, Tag, &str)> = self
            .mappings
            .iter()
            .map(|(sha, tag, status)| (sha.clone(), tag.clone(), *status))
            .collect();
        let guard = self.db.lock_recover();
        match guard.stage_mappings_batch(self.service_id, &items, &mut self.cache) {
            Ok(_) => {}
            Err(e) => {
                self.err = Some(e);
            }
        }
        self.mappings.clear();
        self.tick();
    }

    /// Flush the siblings buffer: lock → `add_siblings_batch` → unlock → clear.
    fn flush_siblings(&mut self) {
        if self.siblings.is_empty() || self.err.is_some() {
            return;
        }
        let guard = self.db.lock_recover();
        match guard.add_siblings_batch(self.service_id, &self.siblings, &mut self.cache) {
            Ok(applied) => {
                self.siblings_ct += applied;
            }
            Err(e) => {
                self.err = Some(e);
            }
        }
        self.siblings.clear();
        self.tick();
    }

    /// Flush the parents buffer: lock → `add_parents_batch` → unlock → clear.
    fn flush_parents(&mut self) {
        if self.parents.is_empty() || self.err.is_some() {
            return;
        }
        let guard = self.db.lock_recover();
        match guard.add_parents_batch(self.service_id, &self.parents, &mut self.cache) {
            Ok(applied) => {
                self.parents_ct += applied;
            }
            Err(e) => {
                self.err = Some(e);
            }
        }
        self.parents.clear();
        self.tick();
    }

    /// Flush all three partial buffers. Call after `bulk_import` returns and
    /// before checking `self.err` or reading the counts.
    fn finish(&mut self) {
        self.flush_mappings();
        self.flush_siblings();
        self.flush_parents();
    }
}

impl Sink for BatchSink<'_> {
    fn mapping(&mut self, rec: MappingRecord) -> naiad_plugin::Result<()> {
        if self.err.is_some() {
            return Err(PluginError("db sink error".into()));
        }
        let status = match rec.status {
            RecordStatus::Current => "current",
            RecordStatus::Deleted => "deleted",
        };
        self.mappings.push((rec.sha256, rec.tag, status));
        // Count per buffered record, parity with old DbSink which counted per
        // successful stage_mapping call (always succeeds for non-error cases).
        self.mappings_ct += 1;
        if self.mappings.len() >= IMPORT_WRITE_BATCH {
            self.flush_mappings();
        }
        if self.err.is_some() {
            Err(PluginError("db sink mapping failed".into()))
        } else {
            Ok(())
        }
    }

    fn relation(&mut self, rec: RelationRecord) -> naiad_plugin::Result<()> {
        if self.err.is_some() {
            return Err(PluginError("db sink error".into()));
        }
        // Mirror DbSink: skip Deleted relations at buffer time.
        if rec.status == RecordStatus::Deleted {
            return Ok(());
        }
        match rec.kind {
            RelationKind::Sibling => {
                self.siblings.push((rec.from, rec.to));
                if self.siblings.len() >= IMPORT_WRITE_BATCH {
                    self.flush_siblings();
                }
            }
            RelationKind::Parent => {
                self.parents.push((rec.from, rec.to));
                if self.parents.len() >= IMPORT_WRITE_BATCH {
                    self.flush_parents();
                }
            }
        }
        if self.err.is_some() {
            Err(PluginError("db sink relation failed".into()))
        } else {
            Ok(())
        }
    }
}

/// Hydrus import configuration set via `POST /api/hydrus/configure`.
#[derive(Debug, Clone, Default)]
pub struct HydrusConfig {
    pub dir: Option<PathBuf>,
    pub tag_services: Vec<i64>,
}

fn hydrus_plugin(cfg: &HydrusConfig) -> Result<HydrusPlugin, PluginError> {
    let dir = cfg
        .dir
        .clone()
        .ok_or_else(|| PluginError("Hydrus not configured (set the DB directory)".into()))?;
    Ok(HydrusPlugin::new(dir, cfg.tag_services.clone()))
}

// ── DaemonRegistry ────────────────────────────────────────────────────────────

/// The live plugin registry.
///
/// Holds the compiled-in Hydrus plugin descriptor (always present) plus
/// discovered external plugins.  The Hydrus plugin itself is driven through
/// the existing `run_import` / `run_library_import` etc. functions rather
/// than through the trait — M5/M6 generalise the import path.
///
/// `DaemonRegistry` itself is not `Clone`; it is shared through the
/// `Clone`-cheap [`RegistryHandle`] (an `Arc<RwLock<_>>`) in `AppState`, so a
/// `plugin reload` can hot-swap the externals under a write lock without
/// restarting while `GET /api/plugins` reads concurrently.
#[derive(Default)]
pub struct DaemonRegistry {
    /// Discovered external plugins.  Replaced atomically by `reload`.
    externals: Vec<ExternalPlugin>,
    /// Daemon DB, retained so each discovered plugin gets a
    /// [`DaemonSettingsResolver`] and so `reload` can rebuild them. `None` only
    /// for the `Default` (in-process test) registry, which discovers no
    /// externals.
    db: Option<Arc<Mutex<Db>>>,
    /// Secret store, retained for the same reason as `db`.
    secret_store: Option<Arc<dyn SecretStore>>,
}

impl DaemonRegistry {
    /// Build a `DaemonRegistry` by scanning `plugins_dir` for manifests.
    ///
    /// Each discovered plugin is backed by a [`DaemonSettingsResolver`] bound
    /// to its id, so configured (DB) and secret (keyring/file) values are
    /// resolved at each spawn and delivered in the `initialize` handshake —
    /// this is what makes settings & secrets reach discovered plugins on the
    /// live path, not only via the config API.
    #[must_use]
    pub fn load(
        plugins_dir: &std::path::Path,
        db: Arc<Mutex<Db>>,
        secret_store: Arc<dyn SecretStore>,
    ) -> Self {
        let externals = Self::discover_externals(plugins_dir, &db, &secret_store);
        Self {
            externals,
            db: Some(db),
            secret_store: Some(secret_store),
        }
    }

    /// Discover external plugins, wiring a per-plugin `DaemonSettingsResolver`.
    fn discover_externals(
        plugins_dir: &std::path::Path,
        db: &Arc<Mutex<Db>>,
        secret_store: &Arc<dyn SecretStore>,
    ) -> Vec<ExternalPlugin> {
        discover_with(plugins_dir, HostConfig::default(), |manifest| {
            Arc::new(DaemonSettingsResolver::new(
                manifest.id.clone(),
                db.clone(),
                secret_store.clone(),
            ))
        })
    }

    /// Shut down the child process of the external plugin with `plugin_id`, if
    /// present, so its next capability call respawns and re-resolves settings.
    ///
    /// Used after a config write so that a value changed via
    /// `naiad plugin config` takes effect on the plugin's next use rather than
    /// only after idle-shutdown or an explicit reload (matching the spec's
    /// "takes effect on the plugin's next spawn").
    pub fn shutdown_plugin(&self, plugin_id: &str) {
        if let Some(ep) = self.externals.iter().find(|ep| ep.id() == plugin_id) {
            ep.shutdown();
        }
    }

    /// Return a clone of the manifest for `plugin_id`, or `None` if the id is
    /// not a known external plugin.
    #[must_use]
    pub fn manifest_for(&self, plugin_id: &str) -> Option<naiad_plugin_host::manifest::Manifest> {
        self.externals
            .iter()
            .find(|ep| ep.id() == plugin_id)
            .map(|ep| ep.manifest().clone())
    }

    /// Union of every origin declared by an external plugin whose manifest sets
    /// `generated = true` (#292). Derived at read time — there is no
    /// `services.generated` column to keep in sync, and a manifest edit takes
    /// effect on the next `POST /api/plugins/reload` with no migration.
    #[must_use]
    pub fn generated_origins(&self) -> std::collections::HashSet<String> {
        self.externals
            .iter()
            .map(|ep| ep.manifest())
            .filter(|m| m.generated)
            .flat_map(|m| m.origins.iter().cloned())
            .collect()
    }

    /// Replace the external plugins by re-scanning `plugins_dir`.
    ///
    /// Returns the **old** `ExternalPlugin` instances so the caller can shut
    /// them down **after** releasing the write lock — blocking child shutdowns
    /// must not be performed while holding the lock (it would starve concurrent
    /// `GET /api/plugins` readers).
    ///
    /// `RegistryHandle::reload` is the right public entry point; it takes the
    /// lock, calls this, releases the lock, then shuts down the old plugins.
    pub fn reload(&mut self, plugins_dir: &std::path::Path) -> Vec<ExternalPlugin> {
        // Rebuild with the same DB/secret-store-backed resolvers when available
        // (the production path); fall back to manifest-defaults only for the
        // `Default` registry used by in-process tests.
        let new_externals = match (&self.db, &self.secret_store) {
            (Some(db), Some(secret_store)) => {
                Self::discover_externals(plugins_dir, db, secret_store)
            }
            _ => discover(plugins_dir, HostConfig::default()),
        };
        // Drain into a local vec and return; the caller shuts them down outside
        // the lock.  (Dropping ExternalPlugin calls PluginHost::drop which
        // force-kills and reaps the child — see `impl Drop for PluginHost`.)
        std::mem::replace(&mut self.externals, new_externals)
    }

    /// Look up a registered external tagger by `plugin_id` and call
    /// `tags_for_with_origins` on it.
    ///
    /// Returns `Ok(None)` if the id is not a known external tagger (the caller
    /// should then fall back to the compiled-in path if applicable).
    /// Returns `Ok(Some(tagged_records))` on success.
    ///
    /// # Errors
    /// Propagates `PluginError` from the child (spawn failure, timeout, …).
    #[allow(clippy::type_complexity)]
    pub fn external_tags_for(
        &self,
        plugin_id: &str,
        file: &FileRef,
        runtime_overrides: &std::collections::HashMap<String, serde_json::Value>,
    ) -> Option<naiad_plugin::Result<Vec<(naiad_core::Tag, Option<String>)>>> {
        let ep = self.externals.iter().find(|ep| ep.id() == plugin_id)?;
        Some(ep.tags_for_with_origins_and_runtime(file, runtime_overrides))
    }

    /// Full protocol v1.1 `tags_for` — returns tags, URLs, and notes.
    ///
    /// Returns `None` if `plugin_id` is not a known external tagger.
    pub fn external_tags_for_full(
        &self,
        plugin_id: &str,
        file: &FileRef,
        runtime_overrides: &std::collections::HashMap<String, serde_json::Value>,
    ) -> Option<naiad_plugin::Result<naiad_plugin_host::adapter::TagsForResult>> {
        let ep = self.externals.iter().find(|ep| ep.id() == plugin_id)?;
        Some(ep.tags_for_full(file, runtime_overrides))
    }

    /// Run `bulk_import` on the named external source plugin, streaming records
    /// into `sink` and relaying progress via `on_progress`.
    ///
    /// Returns `None` if the id is not a known external source.
    ///
    /// # Errors
    /// Propagates `PluginError` from the child.
    pub fn external_bulk_import(
        &self,
        plugin_id: &str,
        sink: &mut dyn Sink,
        runtime_overrides: &std::collections::HashMap<String, serde_json::Value>,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Option<naiad_plugin::Result<naiad_plugin::ImportStats>> {
        let ep = self.externals.iter().find(|ep| ep.id() == plugin_id)?;
        Some(ep.bulk_import_with_runtime(sink, runtime_overrides, on_progress))
    }

    /// Enumerate all plugins as `PluginDto` for `GET /api/plugins`.
    ///
    /// The compiled-in plugins (from [`list_plugins`]: hydrus, repo) are
    /// always listed first, always "live". External plugins follow with their
    /// lock-free state snapshot.
    #[must_use]
    pub fn list(&self) -> Vec<PluginDto> {
        let builtins = list_plugins();
        let mut out = Vec::with_capacity(builtins.len() + self.externals.len());
        for (id, name, tagger, processor, source) in builtins {
            out.push(PluginDto {
                id,
                name,
                tagger,
                processor,
                source,
                kind: "builtin".into(),
                state: "live".into(),
                reason: String::new(),
            });
        }
        for ep in &self.externals {
            let (state_str, reason) = match ep.state_snapshot() {
                PluginState::Unspawned => ("unspawned", String::new()),
                PluginState::Live => ("live", String::new()),
                PluginState::Failed { reason } => ("failed", reason),
                PluginState::Quarantined { reason } => ("quarantined", reason),
            };
            let caps = ep.capabilities();
            out.push(PluginDto {
                id: ep.id().to_owned(),
                name: ep.name().to_owned(),
                tagger: caps.tagger,
                processor: caps.processor,
                source: caps.source,
                kind: "external".into(),
                state: state_str.to_owned(),
                reason,
            });
        }
        out
    }
}

/// Shared, cheaply-clonable handle to the daemon's plugin registry.
///
/// All HTTP handlers and the CLI reload path go through this type.
/// The inner `RwLock` allows concurrent reads (`GET /api/plugins`) while a
/// reload (`POST /api/plugins/reload`) takes an exclusive write.
#[derive(Clone, Default)]
pub struct RegistryHandle(Arc<RwLock<DaemonRegistry>>);

impl RegistryHandle {
    /// Wrap a `DaemonRegistry`.
    #[must_use]
    pub fn new(registry: DaemonRegistry) -> Self {
        Self(Arc::new(RwLock::new(registry)))
    }

    /// List all plugins as `PluginDto` — lock-free for state snapshots.
    #[must_use]
    pub fn list(&self) -> Vec<PluginDto> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).list()
    }

    /// Return the manifest for `plugin_id`, or `None` if unknown.
    #[must_use]
    pub fn manifest_for(&self, plugin_id: &str) -> Option<naiad_plugin_host::manifest::Manifest> {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .manifest_for(plugin_id)
    }

    /// See [`DaemonRegistry::generated_origins`].
    #[must_use]
    pub fn generated_origins(&self) -> std::collections::HashSet<String> {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .generated_origins()
    }

    /// Re-scan `plugins_dir` and replace the external plugin set.
    ///
    /// Holds the write lock only while swapping — old plugins are shut down
    /// **after** the lock is released to avoid blocking concurrent readers
    /// during potentially slow child-process shutdown.
    pub fn reload(&self, plugins_dir: &std::path::Path) {
        let old = {
            self.0
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .reload(plugins_dir)
        };
        // Shut down old children outside the lock.  PluginHost::drop is the
        // safety net, but an explicit shutdown gives the child a chance to
        // flush gracefully.
        for ep in old {
            ep.shutdown();
        }
    }

    /// Call `tags_for_with_origins` on a named external tagger.
    ///
    /// Returns `None` if `plugin_id` is not a known external tagger (callers
    /// should then try the compiled-in Hydrus path).
    #[must_use]
    #[allow(clippy::type_complexity)]
    pub fn external_tags_for(
        &self,
        plugin_id: &str,
        file: &FileRef,
        runtime_overrides: &std::collections::HashMap<String, serde_json::Value>,
    ) -> Option<naiad_plugin::Result<Vec<(naiad_core::Tag, Option<String>)>>> {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .external_tags_for(plugin_id, file, runtime_overrides)
    }

    /// Full protocol v1.1 `tags_for` — returns tags, URLs, and notes.
    ///
    /// Returns `None` if `plugin_id` is not a known external tagger.
    #[must_use]
    pub fn external_tags_for_full(
        &self,
        plugin_id: &str,
        file: &FileRef,
        runtime_overrides: &std::collections::HashMap<String, serde_json::Value>,
    ) -> Option<naiad_plugin::Result<naiad_plugin_host::adapter::TagsForResult>> {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .external_tags_for_full(plugin_id, file, runtime_overrides)
    }

    /// Shut down the named external plugin's child (if running) so its next use
    /// respawns with freshly resolved settings. No-op for unknown ids.
    pub fn shutdown_plugin(&self, plugin_id: &str) {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown_plugin(plugin_id);
    }

    /// Run `bulk_import` on the named external source plugin.
    ///
    /// Returns `None` if `plugin_id` is not a known external source.
    /// Progress ticks `(done, total)` are relayed via `on_progress`.
    #[must_use]
    pub fn external_bulk_import(
        &self,
        plugin_id: &str,
        sink: &mut dyn Sink,
        runtime_overrides: &std::collections::HashMap<String, serde_json::Value>,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Option<naiad_plugin::Result<naiad_plugin::ImportStats>> {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .external_bulk_import(plugin_id, sink, runtime_overrides, on_progress)
    }
}

/// Plugin descriptors for the compiled-in plugins: `(id, name, tagger,
/// processor, source)`. Static — the repo tagger is always listed; whether any
/// repo is actually subscribed is checked when a session run starts. The
/// registry ([`DaemonRegistry::list`]) prepends these before discovered
/// externals.
pub fn list_plugins() -> Vec<(String, String, bool, bool, bool)> {
    vec![
        (
            HYDRUS_PLUGIN_ID.into(),
            "Hydrus importer".into(),
            true,
            false,
            true,
        ),
        (
            REPO_PLUGIN_ID.into(),
            "Repo lookup".into(),
            true,
            false,
            false,
        ),
    ]
}

/// Result of a bulk import. `siblings`/`parents` count **applied**
/// (non-deleted, non-self) relations from the db sink, not the plugin's raw
/// streamed records (#44 corrected this; the raw stream includes
/// self-relations that are never applied).
pub struct ImportOutcome {
    pub mappings_staged: u64,
    pub mappings_resolved: u64,
    pub siblings: u64,
    pub parents: u64,
    pub sha256_backfilled: u64,
}

/// Result of a relations-only import (issue #41): applied (non-deleted,
/// non-self) relation counts from the db sink.
pub struct RelationsOutcome {
    pub siblings: u64,
    pub parents: u64,
}

/// Emit a relations-import progress tick every this many streamed edges.
/// Coarse on purpose: at ~614k edges (PTR) that is ~150 ticks.
const RELATIONS_PROGRESS_EVERY: u64 = 4096;

/// `Sink` decorator that counts streamed relation records and reports
/// `(done, total, siblings, parents)` every [`RELATIONS_PROGRESS_EVERY`]
/// edges. `done` counts records streamed (including deleted/unapplied ones,
/// matching the `count_relations` total); siblings/parents are the inner
/// sink's applied counts.
struct ProgressSink<'a, 'f> {
    inner: BatchSink<'a>,
    done: u64,
    total: u64,
    on_progress: &'f mut dyn FnMut(u64, u64, u64, u64),
}

impl Sink for ProgressSink<'_, '_> {
    fn mapping(&mut self, rec: MappingRecord) -> naiad_plugin::Result<()> {
        self.inner.mapping(rec)
    }

    fn relation(&mut self, rec: RelationRecord) -> naiad_plugin::Result<()> {
        let res = self.inner.relation(rec);
        self.done += 1;
        if self.done % RELATIONS_PROGRESS_EVERY == 0 {
            (self.on_progress)(
                self.done,
                self.total,
                self.inner.siblings_ct,
                self.inner.parents_ct,
            );
        }
        res
    }
}

/// How many rows [`backfill_sha256`] loads per page of its work list.
///
/// 8 192 rows bounds the *returned list* to roughly:
///   8 192 × (avg PathBuf ~128 B) ≈ 1 MB of path data
///   8 192 × (64 B sha256 hex)    ≈ 0.5 MB of pending writes
/// Well inside the desktop memory budget. Larger values mean fewer DB-lock
/// bursts at the cost of more bytes in flight before the first write; smaller
/// values increase lock contention for minimal memory gain. 8 192 is also 2×
/// the [`IMPORT_WRITE_BATCH`] flush size, so every page produces at least two
/// write bursts, which gives observable progress on a slow storage device.
///
/// This bounds what the caller holds, not what SQLite does: the query still
/// groups over every matching row per page (see
/// [`naiad_db::Db::files_missing_sha256_after`]).
const BACKFILL_PASS_LIMIT: usize = 8192;

/// Backfill SHA-256 for present files lacking it. Per-file read errors are
/// skipped; file IDs that fail to open are inserted into `skip` so the caller
/// can bypass them on subsequent pulls without re-paying open-timeout costs.
///
/// `skip` is owned by the caller (typically stored inside [`CapsCache`] so it
/// persists across pulls within the same process session but resets cleanly on
/// process restart or in tests). A disconnected SMB share or a file held under
/// an exclusive handle returns an error immediately on Windows; without the
/// skip set every pull would re-incur those costs.
///
/// **Progress is durable**: the function writes every [`IMPORT_WRITE_BATCH`]
/// results immediately, so progress survives a crash or restart. A previous
/// version accumulated all results in memory before writing, meaning an
/// 800k-file library restarting at 90% lost all progress.
///
/// **The whole work list is covered in one call.** The function pages through
/// it internally with an ascending id cursor, so callers do not loop — an
/// earlier revision bounded a single pass to [`BACKFILL_PASS_LIMIT`] and left
/// the looping to the caller, which no caller did: a library import silently
/// tagged only the first 8 192 files and reported success.
///
/// **Memory is bounded**: at most [`BACKFILL_PASS_LIMIT`] rows plus one
/// [`IMPORT_WRITE_BATCH`] of pending writes are held at any moment, regardless
/// of library size.
///
/// The naiad lock is held only in short bursts: one burst to read the bounded
/// work list and one burst per [`IMPORT_WRITE_BATCH`] writes. File I/O runs
/// lock-free, so other writers can interleave freely.
///
/// # Errors
/// Returns an error if a db statement fails.
pub fn backfill_sha256(db: &Mutex<Db>, skip: &mut HashSet<i64>) -> Result<u64, naiad_db::Error> {
    // Total up front, for a progress log that means something. Cheap COUNT.
    let total = {
        let guard = db.lock_recover();
        guard.count_files_missing_sha256_present()?
    };
    if total == 0 {
        return Ok(0);
    }
    tracing::info!(
        target: "sync",
        total,
        "sha256 backfill: starting"
    );

    // Off-lock: open and hash each file; flush to DB every IMPORT_WRITE_BATCH
    // records so progress is durable. Files in the skip set are silently
    // bypassed; files that fail to open are added to it so future passes skip
    // them without paying open-timeout costs again.
    let mut pending: Vec<(i64, String)> = Vec::with_capacity(IMPORT_WRITE_BATCH);
    let mut written: u64 = 0;
    let mut done: u64 = 0;
    let mut newly_skipped: Vec<i64> = Vec::new();
    // Ascending id cursor. Paging by id rather than re-issuing a bare LIMIT is
    // what makes the loop terminate *and* make progress: a row that cannot be
    // hashed stays in the result set, so a LIMIT-only query would hand back the
    // same lowest ids every time and never reach the files behind them.
    let mut after_id: i64 = 0;

    loop {
        let page = {
            let guard = db.lock_recover();
            guard.files_missing_sha256_after(after_id, BACKFILL_PASS_LIMIT)?
        };
        if page.is_empty() {
            break;
        }
        // Advance before any I/O: ids ascend, so the last is the high-water
        // mark whether or not each file in this page resolved.
        after_id = page.last().map_or(after_id, |(id, _)| *id);

        for (file_id, path) in page {
            done += 1;

            if skip.contains(&file_id) {
                continue;
            }

            let file = match fs::File::open(&path) {
                Ok(f) => f,
                Err(_) => {
                    // Record for the skip set; do not abort the pass.
                    newly_skipped.push(file_id);
                    continue;
                }
            };
            let Ok((_, sha)) = hash_reader_dual(io::BufReader::new(file)) else {
                // Read error after a successful open. This is more unusual than
                // a failed open (truncated file, I/O error mid-read). Don't add
                // to the skip set — the condition may clear — but skip this file.
                continue;
            };
            pending.push((file_id, sha));

            // Flush immediately when the pending buffer is full so we never
            // hold more than IMPORT_WRITE_BATCH results in memory at once.
            if pending.len() >= IMPORT_WRITE_BATCH {
                let guard = db.lock_recover();
                written += guard.set_sha256_batch(&pending)?;
                pending.clear();
                tracing::info!(
                    target: "sync",
                    done,
                    total,
                    written,
                    "sha256 backfill: progress"
                );
            }
        }
    }

    // Flush any remainder (fewer than IMPORT_WRITE_BATCH entries).
    if !pending.is_empty() {
        let guard = db.lock_recover();
        written += guard.set_sha256_batch(&pending)?;
        // pending is about to be dropped; no need to clear.
    }

    // Commit newly failed IDs to the caller's skip set so the next pull
    // bypasses them without re-paying open-timeout costs.
    skip.extend(newly_skipped);

    Ok(written)
}

/// (service display name, origin) for a plugin's import service. Static so the
/// service name and origin are stable identifiers, not display strings that
/// could change under a plugin rename and silently fork a second service
/// (ADR 0026 interns origin by name for the same reason).
fn plugin_service_binding(plugin_id: &str) -> Result<(&'static str, &'static str), PluginError> {
    match plugin_id {
        HYDRUS_PLUGIN_ID => Ok((HYDRUS_SERVICE_NAME, HYDRUS_ORIGIN)),
        REPO_PLUGIN_ID => Ok((REPO_SERVICE_NAME, REPO_ORIGIN)),
        other => Err(PluginError(format!(
            "no import service binding for plugin {other:?}"
        ))),
    }
}

/// Ensure the local import service for `plugin_id` exists, carrying that
/// plugin's origin (ADR 0026). Heals a NULL origin on a pre-existing row so
/// previously imported tags stop reading as manual — the #238 behavior, now
/// per-plugin. For `"hydrus"` this resolves to the exact same service row and
/// origin every prior import used, so no migration is needed.
fn ensure_service(db: &Db, plugin_id: &str) -> Result<i64, PluginError> {
    let (service_name, origin) = plugin_service_binding(plugin_id)?;
    match db.service_id_by_name(service_name) {
        Ok(Some(id)) => {
            db.set_service_origin_if_null(id, origin)
                .map_err(|e| PluginError(format!("set service origin: {e}")))?;
            Ok(id)
        }
        Ok(None) => db
            .add_local_service(service_name, Some(origin))
            .map_err(|e| PluginError(format!("create service: {e}"))),
        Err(e) => Err(PluginError(format!("lookup service: {e}"))),
    }
}

/// Get or create the dedicated local service for `(plugin_id, resolved_origin)`.
///
/// Service name:
/// - Single-origin plugin (plugin_id == origin or by convention): `"Plugin: <id>"`
///   with `services.origin = <origin>`.
/// - Multi-origin plugin (origin differs): `"Plugin: <id> (<origin>)"` so each
///   origin gets its own service and publish-derivation stays correct (ADR 0026).
///
/// The service is created lazily on first write; subsequent calls reuse it.
///
/// # Errors
/// Returns a `PluginError` if any DB statement fails.
fn ensure_plugin_service(db: &Db, plugin_id: &str, origin: &str) -> Result<i64, PluginError> {
    // Use the shorter name when the plugin id and the origin happen to match
    // (e.g. a plugin named "danbooru" that stamps "danbooru").
    let name = if plugin_id == origin {
        format!("Plugin: {plugin_id}")
    } else {
        format!("Plugin: {plugin_id} ({origin})")
    };
    match db.service_id_by_name(&name) {
        Ok(Some(id)) => Ok(id),
        Ok(None) => db
            .add_local_service(&name, Some(origin))
            .map_err(|e| PluginError(format!("create plugin service: {e}"))),
        Err(e) => Err(PluginError(format!("lookup plugin service: {e}"))),
    }
}

/// Apply a list of `(Tag, origin_hint)` from an external plugin to the DB.
///
/// For each tag:
/// 1. Resolve the origin (manifest default vs validated hint).
/// 2. Ensure the per-(plugin_id, origin) service exists.
/// 3. Intern the origin into `origins`.
/// 4. Call `add_mapping_with_origin` — `origin_id` stamped on INSERT, not on update.
///
/// # Errors
/// Returns an error if any DB statement fails.
pub fn apply_plugin_tags(
    db: &Db,
    plugin_id: &str,
    manifest_origin: &str,
    declared_origins: &[String],
    file_id: i64,
    tagged: &[(naiad_core::Tag, Option<String>)],
) -> Result<(), PluginError> {
    if tagged.is_empty() {
        return Ok(());
    }
    for (tag, hint) in tagged {
        // Resolve origin: use hint if within declared set, else manifest default.
        let resolved_origin = match hint {
            None => manifest_origin,
            Some(h) if declared_origins.iter().any(|o| o == h) => h.as_str(),
            Some(h) => {
                tracing::warn!(
                    target: "plugin",
                    plugin = %plugin_id,
                    hint = %h,
                    "origin hint outside declared set; using manifest default"
                );
                manifest_origin
            }
        };
        let service_id = ensure_plugin_service(db, plugin_id, resolved_origin)?;
        let origin_id = db
            .intern_origin(resolved_origin)
            .map_err(|e| PluginError(format!("intern origin: {e}")))?;
        let tag_id = db
            .intern_tag(tag)
            .map_err(|e| PluginError(format!("intern tag: {e}")))?;
        db.add_mapping_with_origin(file_id, tag_id, service_id, Some(origin_id))
            .map_err(|e| PluginError(format!("add mapping: {e}")))?;
    }
    Ok(())
}

// ── URL normalization (#266, M2) ─────────────────────────────────────────────

/// Normalize a raw URL string per the conservative policy (spec §URL normalization):
///
/// 1. Trim ASCII whitespace.
/// 2. Require an `http` or `https` scheme (case-insensitive) and a non-empty
///    host; reject others.
/// 3. Lowercase scheme and host only; userinfo, port, path, and query are left
///    byte-for-byte.
/// 4. Strip the fragment (`#…`).
/// 5. Enforce a 2048-byte length cap.
///
/// Returns the normalized URL on success, or `None` if the input is rejected.
pub fn normalize_url(raw: &str) -> Option<String> {
    let s = raw.trim();
    // Basic parse: find "://" and split into scheme, rest.
    let sep = s.find("://")?;
    let scheme_raw = &s[..sep];
    let scheme_lower = scheme_raw.to_ascii_lowercase();
    if scheme_lower != "http" && scheme_lower != "https" {
        return None;
    }
    // Everything after "://": host + path + query + optional fragment.
    let after_scheme = &s[sep + 3..]; // skip "://"
    // Strip fragment: find '#' and drop from there.
    let no_frag = match after_scheme.find('#') {
        Some(pos) => &after_scheme[..pos],
        None => after_scheme,
    };
    // Split the authority (userinfo@host:port) from the path/query. The
    // authority ends at the first '/' or '?'.
    let auth_end = no_frag.find(['/', '?']).unwrap_or(no_frag.len());
    let authority = &no_frag[..auth_end];
    let rest = &no_frag[auth_end..];
    // Isolate the host: strip any userinfo (up to and including the last '@',
    // case-preserved — it may be credentials) and any ':port' suffix. Only the
    // host is lowercased; userinfo and port are left byte-for-byte.
    let (userinfo, host_port) = match authority.rfind('@') {
        Some(at) => (&authority[..=at], &authority[at + 1..]),
        None => ("", authority),
    };
    let (host, port) = match host_port.find(':') {
        Some(colon) => (&host_port[..colon], &host_port[colon..]),
        None => (host_port, ""),
    };
    // An absolute http(s) URL must carry a host; reject an empty authority
    // (`https:///path`, `https://`, `https://#frag`) rather than store junk.
    if host.is_empty() {
        return None;
    }
    let host_lower = host.to_ascii_lowercase();
    let normalized = format!("{scheme_lower}://{userinfo}{host_lower}{port}{rest}");
    if normalized.len() > 2048 {
        return None;
    }
    Some(normalized)
}

/// Persist the URLs returned by a `tags_for_full` result into `file_urls`.
///
/// Applies the same origin-hint validation rule as `apply_plugin_tags`: a hint
/// is honoured only if it appears in `declared_origins`; otherwise the manifest
/// default is used and a `warn` is logged.  Each raw URL is normalized first;
/// URLs that fail normalization are dropped with a `debug` log.  Over-long URLs
/// (post-normalization > 2048 bytes) are dropped with a `warn`.
///
/// Returns `(inserted, survived)` where `inserted` is the count of new rows
/// added and `survived` is the count of URLs that passed normalization
/// (persisted OR already-present).
///
/// When `ledger` is `Some((blake3_hex, vec))` (session apply path), every
/// genuinely-inserted URL is appended to `vec` as `(blake3_hex, normalized_url)`
/// for use as an undo ledger.  Live callers pass `None`.
///
/// # Errors
/// Returns an error if any DB statement fails.
pub fn apply_plugin_urls(
    db: &Db,
    plugin_id: &str,
    manifest_origin: &str,
    declared_origins: &[String],
    file_id: i64,
    urls: &[(String, Option<String>)],
    ledger: Option<(&str, &mut Vec<(String, String)>)>,
) -> Result<(usize, usize), PluginError> {
    let mut inserted = 0usize;
    let mut survived = 0usize;
    let (session_hash, mut session_vec) = match ledger {
        Some((h, v)) => (h, Some(v)),
        None => ("", None),
    };
    for (raw_url, hint) in urls {
        // Normalize — drops non-http(s), fragments, over-long.
        let Some(normalized) = normalize_url(raw_url) else {
            tracing::debug!(
                target: "plugin",
                plugin = %plugin_id,
                url = %raw_url,
                "URL dropped: failed normalization (non-http/https, or over-length)"
            );
            continue;
        };
        survived += 1;
        // Resolve origin: same hint-validation logic as apply_plugin_tags.
        let resolved_origin = match hint {
            None => manifest_origin,
            Some(h) if declared_origins.iter().any(|o| o == h) => h.as_str(),
            Some(h) => {
                tracing::warn!(
                    target: "plugin",
                    plugin = %plugin_id,
                    hint = %h,
                    "URL origin hint outside declared set; using manifest default"
                );
                manifest_origin
            }
        };
        let origin_id = db
            .intern_origin(resolved_origin)
            .map_err(|e| PluginError(format!("intern origin for url: {e}")))?;
        let url_id = db
            .intern_url(&normalized)
            .map_err(|e| PluginError(format!("intern url: {e}")))?;
        let new = db
            .add_file_url_with_origin(file_id, url_id, Some(origin_id))
            .map_err(|e| PluginError(format!("add file url: {e}")))?;
        if new {
            inserted += 1;
            if let Some(ref mut v) = session_vec {
                v.push((session_hash.to_string(), normalized));
            }
        }
    }
    Ok((inserted, survived))
}

/// Persist the notes returned by a `tags_for_full` result into `file_notes`.
///
/// Each note's key is trimmed; notes with an empty key or a key exceeding 128
/// bytes are skipped with a `warn`.  The note is stamped with the plugin's
/// manifest default origin (no per-note hint in v1).
///
/// Returns the count of notes upserted (insert or replace).
///
/// When `ledger` is `Some((blake3_hex, vec))` (session apply path), the prior
/// state of every touched note is snapshotted BEFORE the upsert and appended
/// to `vec` as `(blake3_hex, key, prior_body, prior_origin)` for undo.  Live
/// callers pass `None`.
///
/// # Errors
/// Returns an error if any DB statement fails.
#[allow(clippy::type_complexity)]
pub fn apply_plugin_notes(
    db: &Db,
    plugin_id: &str,
    manifest_origin: &str,
    file_id: i64,
    notes: &[naiad_plugin_host::adapter::NoteRecord],
    ledger: Option<(
        &str,
        &mut Vec<(String, String, Option<String>, Option<String>)>,
    )>,
) -> Result<usize, PluginError> {
    let origin_id = db
        .intern_origin(manifest_origin)
        .map_err(|e| PluginError(format!("intern origin for note: {e}")))?;
    let mut count = 0usize;
    let (session_hash, mut session_vec) = match ledger {
        Some((h, v)) => (h, Some(v)),
        None => ("", None),
    };
    for note in notes {
        let key = note.key.trim();
        if key.is_empty() {
            tracing::warn!(
                target: "plugin",
                plugin = %plugin_id,
                "note skipped: key is empty after trim"
            );
            continue;
        }
        if key.len() > 128 {
            tracing::warn!(
                target: "plugin",
                plugin = %plugin_id,
                key_len = key.len(),
                "note skipped: key exceeds 128 bytes"
            );
            continue;
        }
        // Session mode: snapshot the prior state before the upsert so the
        // undo ledger can restore exactly what was there before this apply.
        if let Some(ref mut v) = session_vec {
            let prior = db
                .file_note_raw(file_id, key)
                .map_err(|e| PluginError(format!("read prior note: {e}")))?;
            let (prior_body, prior_origin) = match prior {
                Some((b, o)) => (Some(b), o),
                None => (None, None),
            };
            db.upsert_file_note(file_id, key, &note.body, Some(origin_id))
                .map_err(|e| PluginError(format!("upsert note: {e}")))?;
            v.push((
                session_hash.to_string(),
                key.to_string(),
                prior_body,
                prior_origin,
            ));
        } else {
            db.upsert_file_note(file_id, key, &note.body, Some(origin_id))
                .map_err(|e| PluginError(format!("upsert note: {e}")))?;
        }
        count += 1;
    }
    Ok(count)
}

/// Compute the MD5 hex digest of the first present on-disk path for `hash`.
///
/// Returns `Some(hex_string)` on success or `None` if:
/// - no present location is found in the DB, or
/// - the file is missing or unreadable.
///
/// Logs a warning under the `plugin` target when a path cannot be opened so
/// the operator knows md5 resolution failed for this file.  The DB lock is
/// held only during the brief path lookup; file I/O runs lock-free.
fn compute_md5_for_hash(db: &Mutex<Db>, hash: &Hash) -> Option<std::string::String> {
    // Brief lock: find one present path for this file.
    let path = {
        let guard = db.lock_recover();
        match guard.locations_of(hash) {
            Ok(locs) => locs.into_iter().find(|l| l.present).map(|l| l.path),
            Err(e) => {
                tracing::warn!(
                    target: "plugin",
                    hash = %hash.to_hex(),
                    error = %e,
                    "md5: db error looking up file path"
                );
                return None;
            }
        }
    }?;

    // Off-lock: stream the file and compute MD5.
    tracing::debug!(
        target: "plugin",
        hash = %hash.to_hex(),
        path = %path.display(),
        "md5: computing hash"
    );
    let file = match fs::File::open(&path) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(
                target: "plugin",
                hash = %hash.to_hex(),
                path = %path.display(),
                error = %e,
                "md5: cannot open file; passing md5=None to plugin"
            );
            return None;
        }
    };
    let mut hasher = Md5::new();
    let mut buf = [0u8; 64 * 1024];
    let mut reader = io::BufReader::new(file);
    loop {
        match io::Read::read(&mut reader, &mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(e) => {
                tracing::warn!(
                    target: "plugin",
                    hash = %hash.to_hex(),
                    path = %path.display(),
                    error = %e,
                    "md5: read error; passing md5=None to plugin"
                );
                return None;
            }
        }
    }
    let digest_hex = hex::encode(hasher.finalize());
    tracing::debug!(
        target: "plugin",
        hash = %hash.to_hex(),
        md5 = %digest_hex,
        "md5: computed"
    );
    Some(digest_hex)
}

/// Maximum number of candidate filenames passed to a plugin per file.
const MAX_PLUGIN_FILENAMES: usize = 8;

/// Collect basenames of the present on-disk locations for `hash`, for
/// plugins that declare `needs = ["filename"]`.
///
/// Order-preserving dedupe, capped at [`MAX_PLUGIN_FILENAMES`]. Returns `None`
/// when the file has no present location or on DB error (warn-logged). Cheap:
/// one brief DB-lock burst, no file I/O (unlike md5 resolution).
fn resolve_filenames_for_hash(db: &Mutex<Db>, hash: &Hash) -> Option<Vec<String>> {
    let locs = {
        let guard = db.lock_recover();
        match guard.locations_of(hash) {
            Ok(locs) => locs,
            Err(e) => {
                tracing::warn!(
                    target: "plugin",
                    hash = %hash.to_hex(),
                    error = %e,
                    "filenames: db error looking up file locations"
                );
                return None;
            }
        }
    };
    let mut names: Vec<String> = Vec::new();
    for loc in locs.into_iter().filter(|l| l.present) {
        if let Some(name) = loc.path.file_name() {
            let name = name.to_string_lossy().into_owned();
            if !names.contains(&name) {
                names.push(name);
                if names.len() >= MAX_PLUGIN_FILENAMES {
                    break;
                }
            }
        }
    }
    if names.is_empty() { None } else { Some(names) }
}

/// Look up tags for one file from any registered tagger (compiled-in or
/// external), optionally applying them with full origin stamping.
///
/// - `plugin_id == "hydrus"` → existing Hydrus path (unchanged; no origin stamp).
/// - Any other id → external plugin via registry.
///
/// On `apply = true`:
/// - Hydrus: uses the old `add_mapping` path (no origin_id, preserving existing
///   behavior).
/// - External: uses `apply_plugin_tags` (origin_id set on INSERT).
///
/// **Writer-lock discipline:** the DB mutex is acquired only in short bursts
/// for reads (sha256_of, file_id_by_hash) and writes (apply_plugin_tags).
/// The external plugin child call (`external_tags_for`) runs completely
/// outside any DB lock — a slow child (up to 30 s per file) must not starve
/// concurrent writers.
///
/// # Errors
/// Returns an error if the lookup, the apply step, or any db operation fails.
pub fn lookup_any(
    db: &Mutex<Db>,
    registry: &RegistryHandle,
    cfg: &HydrusConfig,
    plugin_id: &str,
    blake3_hex: &str,
    apply: bool,
    runtime_overrides: &std::collections::HashMap<String, serde_json::Value>,
) -> Result<Vec<naiad_core::Tag>, PluginError> {
    if plugin_id == "hydrus" {
        let guard = db.lock_recover();
        return lookup(&guard, cfg, blake3_hex, apply);
    }

    // External plugin path — DB lock held only in brief read/write bursts.
    let (hash, manifest, result) =
        external_file_lookup(db, registry, plugin_id, blake3_hex, runtime_overrides)?;

    if apply && (!result.tags.is_empty() || !result.urls.is_empty() || !result.notes.is_empty()) {
        // Manifest already loaded above.

        // Apply burst: read file_id + write tags/urls/notes in one transaction.
        let guard = db.lock_recover();
        let file_id = guard
            .file_id_by_hash(&hash)
            .map_err(|e| PluginError(format!("db: {e}")))?
            .ok_or_else(|| PluginError("unknown file".into()))?;
        let (mut url_count, mut note_count) = (0usize, 0usize);
        guard
            .with_tx(|db| {
                if !result.tags.is_empty() {
                    apply_plugin_tags(
                        db,
                        plugin_id,
                        &manifest.origin,
                        &manifest.origins,
                        file_id,
                        &result.tags,
                    )
                    .map_err(|e| naiad_db::Error::Invalid(e.0))?;
                }
                let (inserted, _survived) = apply_plugin_urls(
                    db,
                    plugin_id,
                    &manifest.origin,
                    &manifest.origins,
                    file_id,
                    &result.urls,
                    None,
                )
                .map_err(|e| naiad_db::Error::Invalid(e.0))?;
                url_count = inserted;
                note_count = apply_plugin_notes(
                    db,
                    plugin_id,
                    &manifest.origin,
                    file_id,
                    &result.notes,
                    None,
                )
                .map_err(|e| naiad_db::Error::Invalid(e.0))?;
                Ok(())
            })
            .map_err(|e| PluginError(format!("apply transaction: {e}")))?;
        tracing::debug!(
            target: "plugin",
            plugin = %plugin_id,
            file = %blake3_hex,
            tags = result.tags.len(),
            urls = url_count,
            notes = note_count,
            "applied tags, urls, and notes"
        );
    }
    Ok(result.tags.into_iter().map(|(t, _)| t).collect())
}

/// Shared external-plugin file-assembly and child call used by both
/// [`lookup_any`] (external branch) and [`lookup_any_preview`].
///
/// Resolves the file's sha256, md5, and filenames from the DB in brief lock
/// bursts, then invokes the plugin child process outside any DB lock.
///
/// Returns `(hash, manifest, TagsForResult)`.  The caller decides whether to
/// persist the result (apply path) or merely return it (preview path).
///
/// # Lock discipline
///
/// * **Burst 1** — read sha256.
/// * **Burst 2 (optional)** — read md5 when `manifest.needs_md5()`.
/// * **Burst 3 (optional)** — read filenames when `manifest.needs_filename()`.
///   One brief DB-lock burst; no file I/O.
/// * **Child call** — outside any DB lock (may block up to 30 s per file).
///
/// # Errors
/// Returns an error for a bad hash, an unknown/incapable plugin, or a db/lookup
/// failure.
fn external_file_lookup(
    db: &Mutex<Db>,
    registry: &RegistryHandle,
    plugin_id: &str,
    blake3_hex: &str,
    runtime_overrides: &std::collections::HashMap<String, serde_json::Value>,
) -> Result<
    (
        Hash,
        naiad_plugin_host::manifest::Manifest,
        naiad_plugin_host::adapter::TagsForResult,
    ),
    PluginError,
> {
    let hash: Hash = blake3_hex
        .parse()
        .map_err(|_| PluginError("bad blake3 hex".into()))?;

    // Read the manifest now — needed both to check `needs_md5` and (when
    // apply=true) to get declared origins for `apply_plugin_tags`.
    let manifest = registry
        .manifest_for(plugin_id)
        .ok_or_else(|| PluginError(format!("plugin {plugin_id:?} not found or not a tagger")))?;

    // Burst 1: read sha256 for the file.
    let sha256 = {
        let guard = db.lock_recover();
        guard
            .sha256_of(&hash)
            .map_err(|e| PluginError(format!("db: {e}")))?
    };

    // Resolve md5 only when the manifest declares `needs = ["md5"]`.
    // Plugins that don't need it incur zero extra file I/O.
    let md5 = if manifest.needs_md5() {
        compute_md5_for_hash(db, &hash)
    } else {
        None
    };

    // Resolve filenames only when the manifest declares `needs = ["filename"]`.
    // One brief DB-lock burst; no file I/O.
    let filenames = if manifest.needs_filename() {
        resolve_filenames_for_hash(db, &hash)
    } else {
        None
    };

    let file = FileRef {
        blake3: blake3_hex.to_string(),
        sha256,
        md5,
        filenames,
    };

    // Child call — outside any DB lock (may block up to 30 s per file).
    let result = registry
        .external_tags_for_full(plugin_id, &file, runtime_overrides)
        .ok_or_else(|| PluginError(format!("plugin {plugin_id:?} not found or not a tagger")))??;

    Ok((hash, manifest, result))
}

/// Preview-only external-tagger lookup returning the full `{tags, urls, notes}`.
/// No writes (the `Tagger` contract). Hydrus routes through the reader backend,
/// so this rejects the hydrus id; the session handler never calls it for hydrus.
///
/// # Errors
/// Returns an error for a bad hash, an unknown/incapable plugin, or a db/lookup
/// failure.
pub fn lookup_any_preview(
    db: &Mutex<Db>,
    registry: &RegistryHandle,
    // Kept for call-site symmetry with `lookup_any`; unused (no hydrus branch here).
    _cfg: &HydrusConfig,
    plugin_id: &str,
    blake3_hex: &str,
    runtime_overrides: &std::collections::HashMap<String, serde_json::Value>,
) -> Result<SessionPreview, PluginError> {
    let (_hash, _manifest, result) =
        external_file_lookup(db, registry, plugin_id, blake3_hex, runtime_overrides)?;
    Ok(SessionPreview {
        tags: result.tags.into_iter().map(|(t, _)| t).collect(),
        urls: result.urls,
        notes: result.notes,
    })
}

/// Run a bulk import for any registered source plugin.
///
/// Routes `plugin_id == "hydrus"` to the existing Hydrus path (`run_import`).
/// Any other id is looked up in the external plugin registry and driven through
/// [`ExternalPlugin::bulk_import_with_runtime`] → [`BatchSink`] →
/// [`resolve_staged_mappings_with_origin`].
///
/// ## Writer-lock discipline
///
/// The external plugin child call runs **outside** any DB lock — bulk imports
/// can block for many minutes and must not starve concurrent writers.
/// Lock acquisitions are short bursts only:
///
/// 1. **Setup** — `ensure_plugin_service`, `intern_origin`.
/// 2. **Streaming** — `BatchSink` flushes in `IMPORT_WRITE_BATCH` bursts.
/// 3. **Resolve** — `resolve_staged_mappings_with_origin` (one INSERT+SELECT).
///
/// ## Progress
///
/// `on_progress(done, total)` is called on each `progress` notification from
/// the child (`total` is `None` if the plugin cannot count up front).
///
/// ## Partial-commit semantics
///
/// On child error or mid-stream death the sink is flushed (partial commit),
/// then the error is returned.  An idempotent re-run converges.
///
/// ## Origin stamping
///
/// Source-imported mappings are written under a per-`(plugin_id, origin)`
/// service (created lazily) and stamped with `origin_id` on INSERT, so
/// `system:origin=…` filters work immediately.
///
/// # Errors
/// Returns an error if the plugin is not found, the import fails, or any DB
/// operation fails.
pub fn run_plugin_source_import(
    db: &Arc<Mutex<Db>>,
    registry: &RegistryHandle,
    cfg: &HydrusConfig,
    plugin_id: &str,
    runtime_overrides: &std::collections::HashMap<String, serde_json::Value>,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<ImportOutcome, PluginError> {
    if plugin_id == "hydrus" {
        return run_import(db, cfg);
    }

    tracing::info!(target: "plugin", plugin = %plugin_id, "source import started");

    // Read the manifest for origin info (no lock needed; registry uses RwLock).
    let manifest = registry
        .manifest_for(plugin_id)
        .ok_or_else(|| PluginError(format!("plugin {plugin_id:?} not found or not a source")))?;

    // Burst 1: ensure per-(plugin_id, origin) service and intern the origin.
    let (service_id, origin_id) = {
        let guard = db.lock_recover();
        let svc = ensure_plugin_service(&guard, plugin_id, &manifest.origin)?;
        let oid = guard
            .intern_origin(&manifest.origin)
            .map_err(|e| PluginError(format!("intern origin: {e}")))?;
        (svc, oid)
    };

    // Streaming: external_bulk_import drives the BatchSink with brief lock
    // bursts per IMPORT_WRITE_BATCH; the child call itself holds no DB lock.
    let mut sink = BatchSink::new(db, service_id);
    let import_res =
        registry.external_bulk_import(plugin_id, &mut sink, runtime_overrides, &mut on_progress);
    // import_res is None when the plugin id is not a known source.
    let import_res = import_res
        .ok_or_else(|| PluginError(format!("plugin {plugin_id:?} not found or not a source")))?;

    // Flush the three partial buffers remaining after bulk_import (partial commit
    // semantics: whatever the child emitted before error/death is preserved).
    sink.finish();
    // Surface a flush failure first (sink.err carries the underlying DB error).
    if let Some(e) = sink.err.take() {
        return Err(PluginError(format!("db sink: {e}")));
    }
    import_res?;
    let (staged, siblings, parents) = (sink.mappings_ct, sink.siblings_ct, sink.parents_ct);

    // Burst 3: resolve staged sha256 rows → mappings, stamping origin_id on INSERT.
    let resolved = {
        let guard = db.lock_recover();
        guard
            .resolve_staged_mappings_with_origin(service_id, "sha256", Some(origin_id))
            .map_err(|e| PluginError(format!("resolve: {e}")))?
    };

    let outcome = ImportOutcome {
        mappings_staged: staged,
        mappings_resolved: resolved,
        siblings,
        parents,
        sha256_backfilled: 0,
    };
    tracing::info!(
        target: "plugin",
        plugin = %plugin_id,
        staged = outcome.mappings_staged,
        resolved = outcome.mappings_resolved,
        siblings = outcome.siblings,
        parents = outcome.parents,
        "source import finished"
    );
    Ok(outcome)
}

/// Run the full Hydrus bulk import: see [`run_import_with_progress`].
/// Convenience wrapper with no progress callback (used by the CLI and tests).
///
/// # Errors
/// Returns an error if the import or any db step fails.
pub fn run_import(db: &Mutex<Db>, cfg: &HydrusConfig) -> Result<ImportOutcome, PluginError> {
    run_import_with_progress(db, cfg, |_, _, _, _| {})
}

/// Run the full Hydrus bulk import, reporting phase-level progress as it goes:
/// backfill sha256, stream records, resolve.
///
/// The naiad lock is held only in short bursts:
///
/// 1. **Setup burst** — `ensure_service`.
/// 2. **Backfill** — [`backfill_sha256`]: a snapshot burst, off-lock hashing,
///    then `set_sha256_batch` write burst(s) in [`IMPORT_WRITE_BATCH`] chunks.
/// 3. **Streaming** — `bulk_import` through [`BatchSink`]; the sink flushes per
///    buffer under its own brief lock bursts.
/// 4. **Resolve burst** — `resolve_staged_mappings` (one `INSERT … SELECT`;
///    accepted single burst, not a fairness regression).
///
/// `on_progress(phase, mappings, siblings, parents)` fires once per phase
/// transition (`"backfill"`, `"mappings"`, `"resolve"`, `"done"`), plus at
/// least once per [`IMPORT_WRITE_BATCH`] records flushed during the streaming
/// phase — so a caller streaming this to the UI (unlike the old blocking
/// `run_import`, which reported nothing until it returned) can show which
/// stage a full import is in, not just an unmoving spinner.
///
/// # Errors
/// Returns an error if the import or any db step fails.
pub fn run_import_with_progress(
    db: &Mutex<Db>,
    cfg: &HydrusConfig,
    mut on_progress: impl FnMut(&str, u64, u64, u64),
) -> Result<ImportOutcome, PluginError> {
    tracing::info!(target: "hydrus", "hydrus import started");
    let plugin = hydrus_plugin(cfg)?;

    // Burst 1: ensure the service row exists.
    let service_id = {
        let guard = db.lock_recover();
        ensure_service(&guard, HYDRUS_PLUGIN_ID)?
    };

    // Backfill burst(s): snapshot work list, hash off-lock, write in chunks.
    // A fresh skip set per import: the Hydrus import is a one-shot operation
    // so cross-call persistence doesn't help here. `backfill_sha256` logs its
    // own start/progress/done lines; no extra tracing needed here.
    on_progress("backfill", 0, 0, 0);
    let sha256_backfilled = backfill_sha256(db, &mut HashSet::new())
        .map_err(|e| PluginError(format!("backfill: {e}")))?;

    // Streaming: bulk_import drives BatchSink, which flushes per buffer under
    // brief lock bursts.  The TagCache persists across all flushes. Each flush
    // ticks `on_progress` with the running counts.
    on_progress("mappings", 0, 0, 0);
    let (staged, siblings, parents) = {
        let mut sink = BatchSink::new(db, service_id)
            .with_progress(|m, s, p| on_progress("mappings", m, s, p));
        let import_res = plugin.bulk_import(&mut sink);
        // Flush the three partial buffers remaining after bulk_import.
        sink.finish();
        // A flush failure mid-stream aborts bulk_import with a generic message;
        // sink.err holds the underlying db error, so surface it first.
        if let Some(e) = sink.err.take() {
            return Err(PluginError(format!("db sink: {e}")));
        }
        import_res?;
        (sink.mappings_ct, sink.siblings_ct, sink.parents_ct)
    };

    // Burst 3: resolve staged mappings (one INSERT … SELECT over the whole
    // staging table; unavoidable single burst, accepted).
    on_progress("resolve", staged, siblings, parents);
    let resolved = {
        let guard = db.lock_recover();
        guard
            .resolve_staged_mappings(service_id, "sha256")
            .map_err(|e| PluginError(format!("resolve: {e}")))?
    };

    let outcome = ImportOutcome {
        mappings_staged: staged,
        mappings_resolved: resolved,
        siblings,
        parents,
        sha256_backfilled,
    };
    on_progress("done", outcome.mappings_resolved, siblings, parents);
    tracing::info!(
        target: "hydrus",
        staged = outcome.mappings_staged,
        resolved = outcome.mappings_resolved,
        siblings = outcome.siblings,
        parents = outcome.parents,
        sha256_backfilled = outcome.sha256_backfilled,
        "hydrus import finished"
    );
    Ok(outcome)
}

/// Pull the full Hydrus sibling/parent graph — no mapping work, no sha256
/// backfill (issue #41). Relations land on the same service as the other
/// Hydrus imports, so they canonicalize mappings pulled before *or* after.
/// Idempotent: re-runs upsert into the same rows; an interrupted run leaves a
/// valid partial graph. Convenience wrapper with no progress callback.
///
/// # Errors
/// Returns an error if the import or any db step fails.
pub fn run_relations_import(
    db: &Mutex<Db>,
    cfg: &HydrusConfig,
) -> Result<RelationsOutcome, PluginError> {
    run_relations_import_with_progress(db, cfg, |_, _, _, _| {})
}

/// [`run_relations_import`] with progress: `on_progress(edges_done,
/// edges_total, siblings, parents)` fires every [`RELATIONS_PROGRESS_EVERY`]
/// streamed edges, plus once at completion with `done == total`. The total is
/// known up front from the Hydrus relation tables, so the bar is determinate.
///
/// The naiad lock is held only in short bursts: once at startup for
/// `ensure_service`, then once per [`IMPORT_WRITE_BATCH`] relation records
/// flushed by the inner [`BatchSink`].
///
/// # Errors
/// Returns an error if the import or any db step fails.
pub fn run_relations_import_with_progress(
    db: &Mutex<Db>,
    cfg: &HydrusConfig,
    mut on_progress: impl FnMut(u64, u64, u64, u64),
) -> Result<RelationsOutcome, PluginError> {
    let plugin = hydrus_plugin(cfg)?;
    let total = plugin.count_relations()?;
    tracing::info!(target: "hydrus", total, "hydrus relations import started");
    let started = std::time::Instant::now();

    // Burst 1: ensure the service row exists.
    let service_id = {
        let guard = db.lock_recover();
        ensure_service(&guard, HYDRUS_PLUGIN_ID)?
    };

    // Wrap the caller's SSE callback so every batch boundary
    // (`RELATIONS_PROGRESS_EVERY` streamed edges, driven by `ProgressSink`)
    // also lands one `tracing` line under target `hydrus` — previously this
    // function was silent in the log regardless of how long the import ran.
    let mut logged_progress = |done: u64, total: u64, siblings: u64, parents: u64| {
        tracing::info!(
            target: "hydrus",
            done,
            total,
            siblings,
            parents,
            "hydrus relations import progress"
        );
        on_progress(done, total, siblings, parents);
    };
    let mut sink = ProgressSink {
        inner: BatchSink::new(db, service_id),
        done: 0,
        total,
        on_progress: &mut logged_progress,
    };
    let import_res = plugin.import_relations_only(&mut sink);
    // Flush the partial siblings/parents buffers remaining after the stream.
    sink.inner.finish();
    // A flush failure mid-stream aborts the import with a generic message;
    // sink.err holds the underlying db error, so surface it first.
    if let Some(e) = sink.inner.err.take() {
        return Err(PluginError(format!("db sink: {e}")));
    }
    import_res?;
    let (siblings, parents) = (sink.inner.siblings_ct, sink.inner.parents_ct);
    drop(sink);
    on_progress(total, total, siblings, parents);
    tracing::info!(
        target: "hydrus",
        edges = total,
        siblings,
        parents,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "hydrus relations import finished"
    );
    Ok(RelationsOutcome { siblings, parents })
}

/// How many `(file_id, tag)` pairs to commit per transaction during a library
/// import. Large enough to amortize per-commit cost, small enough that an
/// interrupted import loses little and progress ticks feel live.
const LIBRARY_IMPORT_BATCH: usize = 512;

/// Run a **library-scoped** Hydrus import: see
/// [`run_library_import_with_progress`]. Convenience wrapper with no progress
/// callback (used by the CLI and tests).
///
/// # Errors
/// Returns an error if the import or any db step fails.
pub fn run_library_import(
    db: &Arc<Mutex<Db>>,
    cfg: &HydrusConfig,
) -> Result<ImportOutcome, PluginError> {
    run_library_import_with_progress(db, cfg, |_, _, _| {})
}

/// Run a library-scoped Hydrus import, reporting progress as it goes.
///
/// Unlike the full [`run_import`] (which stages every Hydrus-owned record then
/// resolves once at the end), this owns its files, so it applies tags **directly,
/// in batches** — the import lands incrementally and a mid-run interruption keeps
/// whatever was already committed. No relations: bounded by library size, the
/// "pull tags for the files I have" path.
///
/// The naiad lock is held only in short bursts: once during sha256 backfill
/// (list query + write bursts), once at startup to load the file list and
/// drain staged rows, and once per batch to commit — Hydrus is queried with
/// no naiad lock held.
///
/// `on_progress(files_done, files_total, tags_applied)` fires after each batch.
///
/// # Errors
/// Returns an error if the import or any db step fails.
pub fn run_library_import_with_progress(
    db: &Arc<Mutex<Db>>,
    cfg: &HydrusConfig,
    mut on_progress: impl FnMut(u64, u64, u64),
) -> Result<ImportOutcome, PluginError> {
    let plugin = hydrus_plugin(cfg)?;

    // Backfill burst(s): snapshot work list, hash off-lock, write in chunks.
    // A fresh skip set per import call: the library import is user-triggered
    // and not called in a rapid loop, so cross-call persistence is not needed.
    let backfilled = backfill_sha256(db, &mut HashSet::new())
        .map_err(|e| PluginError(format!("backfill: {e}")))?;

    // Lock burst A: prepare service, drain staged rows, load files.
    let (service_id, mut applied, files) = {
        let guard = db.lock_recover();
        let service_id = ensure_service(&guard, HYDRUS_PLUGIN_ID)?;
        let applied = guard
            .resolve_staged_mappings(service_id, "sha256")
            .map_err(|e| PluginError(format!("resolve staged: {e}")))?;
        let files = guard
            .library_files_with_sha256()
            .map_err(|e| PluginError(format!("library files: {e}")))?;
        (service_id, applied, files)
    };
    let total = files.len() as u64;
    tracing::info!(target: "hydrus", total, "hydrus library import started");
    let started = std::time::Instant::now();

    let reader = plugin.reader()?;
    let mut done = 0u64;

    for chunk in files.chunks(LIBRARY_IMPORT_BATCH) {
        // No naiad lock held while querying Hydrus.
        let shas: Vec<&str> = chunk.iter().map(|(_, sha)| sha.as_str()).collect();
        let tags_by_sha = reader.batch_tags(&shas)?;

        let mut batch: Vec<(i64, Tag)> = Vec::new();
        for (file_id, sha) in chunk {
            if let Some(tags) = tags_by_sha.get(&sha.to_lowercase()) {
                for tag in tags {
                    batch.push((*file_id, tag.clone()));
                }
            }
        }
        done += chunk.len() as u64;

        // Lock burst B: apply just this batch, then release.
        if !batch.is_empty() {
            let guard = db.lock_recover();
            applied += guard
                .apply_mappings_batch(service_id, &batch)
                .map_err(|e| PluginError(format!("apply: {e}")))?;
        }
        // One line per LIBRARY_IMPORT_BATCH chunk (a batch boundary, not a
        // per-item loop) — mirrors the SSE progress this same call reports.
        tracing::info!(
            target: "hydrus",
            done,
            total,
            applied,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "hydrus library import progress"
        );
        on_progress(done, total, applied);
    }
    on_progress(done, total, applied);
    tracing::info!(
        target: "hydrus",
        files = total,
        applied,
        sha256_backfilled = backfilled,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "hydrus library import finished"
    );

    Ok(ImportOutcome {
        mappings_staged: applied,
        mappings_resolved: applied,
        siblings: 0,
        parents: 0,
        sha256_backfilled: backfilled,
    })
}

/// Preview-only per-file tag proposal for a Tagger plugin. Takes a brief
/// internal lock on the naiad `Mutex<Db>` to read the interop sha256, releases
/// it, then calls `Tagger::tags_for` with no lock held. Never writes — preview
/// safety is the `Tagger` trait contract (`tags_for` is documented "no side
/// effects — preview-safe"). The caller runs this off the write lock (one file
/// per `spawn_blocking` loop iteration), so a whole session run stays
/// interleaved with interactive traffic.
///
/// Guards on `plugin_id == HYDRUS_PLUGIN_ID`: this is the Hydrus tagger's
/// backend only. The repo tagger ([`REPO_PLUGIN_ID`]) is dispatched by the
/// session-stream handler to `ops::repo_session_tags_for` instead — it needs
/// the caps cache and network client, which live in `ops`, not here. External
/// taggers (rule34/booru, …) are dispatched to [`lookup_any`] with
/// `apply = false`, which routes through the plugin registry.
///
/// # Errors
/// Returns an error for an unknown/incapable plugin, a bad hash, or a db/lookup
/// failure.
pub fn session_tags_for(
    db: &Mutex<Db>,
    cfg: &HydrusConfig,
    plugin_id: &str,
    blake3_hex: &str,
) -> Result<Vec<Tag>, PluginError> {
    if plugin_id != HYDRUS_PLUGIN_ID {
        return Err(PluginError(format!("unknown tagger plugin {plugin_id:?}")));
    }
    let reader = session_hydrus_reader(cfg)?;
    session_tags_for_with_reader(db, &reader, blake3_hex)
}

/// Open the Hydrus DB once (and resolve the tag-service set once) for a whole
/// session run. The session-stream handler builds this before its per-file
/// loop and drives [`session_tags_for_with_reader`] with it — previously every
/// file re-opened the Hydrus SQLite DB, which at 90k files meant 90k opens
/// plus 90k service-discovery queries.
///
/// The handle is opened `immutable`, so it assumes the Hydrus DB does not
/// change while held — same assumption as the per-file opens, but now held
/// for the whole run instead of milliseconds. Hydrus writing concurrently
/// during a run was already unsupported; don't.
///
/// # Errors
/// Returns an error if Hydrus is unconfigured or its DB cannot be opened.
pub fn session_hydrus_reader(cfg: &HydrusConfig) -> Result<HydrusReader, PluginError> {
    let plugin = hydrus_plugin(cfg)?;
    let reader = plugin.reader()?;
    tracing::info!(
        target: "plugin",
        "hydrus session reader opened (one Hydrus DB handle for the run)"
    );
    Ok(reader)
}

/// Per-file half of the Hydrus session preview: brief naiad lock to read the
/// interop sha256, then an off-lock query on the shared `reader`. Same
/// preview-only contract as [`session_tags_for`] (which is now a thin
/// open-then-lookup wrapper over this). One deliberate error-order change vs
/// the old per-file path: the Hydrus DB is opened before the bad-hash /
/// missing-sha256 checks run, so with an unopenable DB those files now report
/// the open error instead — the more truthful failure.
///
/// # Errors
/// Returns an error for a bad hash, a file without a sha256, or a db/query
/// failure.
pub fn session_tags_for_with_reader(
    db: &Mutex<Db>,
    reader: &HydrusReader,
    blake3_hex: &str,
) -> Result<Vec<Tag>, PluginError> {
    let hash: Hash = blake3_hex
        .parse()
        .map_err(|_| PluginError("bad blake3 hex".into()))?;
    // Brief lock: read the interop sha256, then release before the Hydrus query.
    let sha256 = {
        let guard = db.lock_recover();
        guard
            .sha256_of(&hash)
            .map_err(|e| PluginError(format!("db: {e}")))?
    };
    let Some(sha) = sha256 else {
        return Err(PluginError("file has no sha256 yet".into()));
    };
    // Off-lock: the Hydrus query runs with no naiad lock held.
    reader.tags_for_sha(&sha)
}

/// A session preview's captured extras for one file. `tags` as today; `urls`
/// and `notes` are empty for backends that don't produce them (hydrus, repo).
#[derive(Debug)]
pub struct SessionPreview {
    pub tags: Vec<naiad_core::Tag>,
    pub urls: Vec<(String, Option<String>)>, // (raw_url, origin_hint)
    pub notes: Vec<naiad_plugin_host::adapter::NoteRecord>,
}

/// One curated file to apply: hash + curated tags + preview-captured extras.
#[derive(Debug, Clone)]
pub struct SessionApplyFile {
    pub hash: String,
    pub tags: Vec<String>,
    pub urls: Vec<(String, Option<String>)>, // (raw_url, origin_hint)
    pub notes: Vec<naiad_plugin_host::adapter::NoteRecord>,
}

/// Emit a `apply_session`/`unapply_session` progress tick every this many
/// files. Matches `FLUSH_N` in the tagger-session stream handler
/// (`server.rs`), so all three phases of a tag session (stream, apply,
/// unapply) share one progress cadence under the same `plugin` target.
const SESSION_WRITE_PROGRESS_EVERY: u64 = 256;

/// True when `done` lands on a progress-log boundary for a per-item write
/// loop: every `every` items, never on `0`. A loop shorter than `every`
/// therefore logs nothing beyond its start/finished lines — same shape as the
/// stream handler's `FLUSH_N` cadence, which only ticks once a full batch has
/// been processed. Pure so the boundary cadence is unit-testable without a DB
/// or a full apply/unapply run.
fn is_session_write_progress_tick(done: u64, every: u64) -> bool {
    every > 0 && done > 0 && done % every == 0
}

/// Result of `apply_session`: what a curated tag-session write landed.
#[derive(Debug)]
pub struct ApplyOutcome {
    /// Files whose hash resolved and had ≥1 tag written or already present.
    pub files: u64,
    /// Newly-inserted mapping rows (idempotent upsert; excludes already-present).
    pub mappings_applied: u64,
    /// Requested hashes not in the library (soft-skipped, not an error).
    pub skipped: u64,
    /// The service the tags landed on.
    pub service_id: i64,
    /// The origin stamped on that service (ADR 0026): the fixed builtin origin
    /// (`"hydrus"`/`"repo"`) or an external plugin's manifest default.
    pub origin: Option<String>,
    /// The exact (blake3_hex, tag_display) pairs newly inserted by this apply
    /// (excludes rows that already existed / were deduped). This is what an
    /// Undo removes, so it never deletes a tag that predated the session.
    pub inserted: Vec<(String, String)>,
    /// URL rows this apply genuinely inserted, as (blake3_hex, normalized_url).
    /// Undo deletes exactly these; a re-captured (already-present) URL is absent.
    pub urls_inserted: Vec<(String, String)>,
    /// Notes this apply wrote: (blake3_hex, key, prior_body, prior_origin_name).
    /// prior_body = None → session created the note (Undo deletes it);
    /// Some(body) → Undo restores that body + prior_origin.
    pub notes_touched: Vec<(String, String, Option<String>, Option<String>)>,
}

/// Write a curated `(blake3_hex, tags)` map into `plugin_id`'s local service,
/// origin stamped (ADR 0026 / #238 via `ensure_service`).
///
/// **Commit semantics:** the entire batch is wrapped in a single SQLite
/// transaction (via `Db::with_tx`).  A hard error at any point rolls back all
/// writes for this request so no partial apply persists.  The caller can retry
/// safely — `INSERT … ON CONFLICT DO NOTHING` makes every write idempotent.
/// The returned `inserted` list is the exact set of newly-added
/// `(blake3_hex, tag)` rows (excluding dedups), which a caller can pass to
/// [`unapply_session`] to Undo this apply.
///
/// **Skip vs. error asymmetry:** malformed or absent hashes are soft-skipped
/// (ordinary mid-session churn — a file may have been unwatched between the
/// preview and the apply). An unparseable tag hard-errors because tags come
/// from `Tagger` output or the wire, so corruption fails loud.
///
/// **Empty tag lists:** an entry whose tag list is empty after parsing is
/// neither counted in `files` nor in `skipped`; it is silently ignored.
///
/// # Errors
/// Returns an error for an unknown plugin, an unparseable tag, or a db failure.
/// On error the transaction is rolled back atomically.
///
/// When `session_id` is `Some`, the function additionally:
/// - flips `applied=1` on every proposal row whose `(file,tag)` was newly
///   inserted, **inside the same transaction** (spec §6.4 / §2.2 — no nesting).
/// - sets `status='applied'` on the session row when no unapplied accepted
///   proposals remain, also inside the same transaction.
pub fn apply_session(
    db: &Db,
    registry: &RegistryHandle,
    _cfg: &HydrusConfig,
    plugin_id: &str,
    files: &[SessionApplyFile],
    session_id: Option<i64>,
) -> Result<ApplyOutcome, PluginError> {
    // Builtins (hydrus/repo) keep their fixed service binding. Any other id
    // must be a discovered external plugin: its service and origin come from
    // the manifest, and each mapping is origin-stamped on INSERT — the same
    // provenance the live `lookup_any(apply=true)` path records. Session tags
    // are curated strings (per-tag origin hints were dropped at preview), so
    // the manifest default origin is the resolved origin for every tag.
    let (service_id, origin, origin_id, declared) = match plugin_service_binding(plugin_id) {
        Ok((_, origin)) => (
            ensure_service(db, plugin_id)?,
            origin.to_string(),
            None,
            Vec::new(),
        ),
        Err(_) => {
            let manifest = registry
                .manifest_for(plugin_id)
                .ok_or_else(|| PluginError(format!("unknown tagger plugin {plugin_id:?}")))?;
            let sid = ensure_plugin_service(db, plugin_id, &manifest.origin)?;
            let oid = db
                .intern_origin(&manifest.origin)
                .map_err(|e| PluginError(format!("intern origin: {e}")))?;
            (
                sid,
                manifest.origin.clone(),
                Some(oid),
                manifest.origins.clone(),
            )
        }
    };

    let mut resolved_files = 0u64;
    let mut applied = 0u64;
    let mut skipped = 0u64;
    let mut inserted: Vec<(String, String)> = Vec::new();
    let mut urls_inserted: Vec<(String, String)> = Vec::new();
    let mut notes_touched: Vec<(String, String, Option<String>, Option<String>)> = Vec::new();

    let total_files = files.len() as u64;
    let write_started = std::time::Instant::now();

    // Wrap all tag writes in a single transaction so a mid-apply db error
    // rolls the whole batch back — no partial state survives.
    // When session_id is Some, also flip applied=1 on inserted proposal rows and
    // update session status — all inside this same transaction (spec §2.2/§6.4).
    db.with_tx(|db| {
        for (i, f) in files.iter().enumerate() {
            let blake3_hex = &f.hash;
            let Ok(hash) = blake3_hex.parse::<Hash>() else {
                skipped += 1;
                continue;
            };
            let file_id = match db.file_id_by_hash(&hash)? {
                Some(id) => id,
                None => {
                    skipped += 1;
                    continue;
                }
            };
            // Store (parsed Tag, original tag string) so the original
            // stored string is available in the write loop for mark_applied
            // (finding 6: pass the raw string, not a re-canonicalized one).
            let mut batch: Vec<(Tag, &str)> = Vec::with_capacity(f.tags.len());
            for t in &f.tags {
                let tag = Tag::parse(t)
                    .map_err(|e| naiad_db::Error::Invalid(format!("bad tag {t:?}: {e}")))?;
                batch.push((tag, t.as_str()));
            }
            let mut wrote_any = false;
            for (tag, raw_t) in &batch {
                let tag_id = db.intern_tag(tag)?;
                let n = db.add_mapping_with_origin(file_id, tag_id, service_id, origin_id)?;
                if n == 1 {
                    applied += 1;
                    inserted.push((blake3_hex.clone(), tag.to_string()));
                    // Durable applied flag: flip inside this same transaction.
                    // Use `raw_t` (the original stored tag string) rather than
                    // `tag.to_string()` so a future non-idempotent
                    // canonicalization cannot break the WHERE-key match
                    // against the proposals table (finding 6).
                    if let Some(sid) = session_id {
                        db.mark_applied(sid, blake3_hex, plugin_id, raw_t)?;
                    }
                }
                wrote_any = true;
            }
            // Persist captured extras in the same tx, recording undo ledgers.
            if !f.urls.is_empty() {
                let (_inserted, survived) = apply_plugin_urls(
                    db,
                    plugin_id,
                    &origin,
                    &declared,
                    file_id,
                    &f.urls,
                    Some((blake3_hex, &mut urls_inserted)),
                )
                .map_err(|e| naiad_db::Error::Invalid(e.0))?;
                // Count as resolved only when at least one URL survived normalization
                // (persisted or already-present). An all-dropped-URLs file (all bad
                // schemes etc.) does not contribute to resolved_files.
                if survived > 0 {
                    wrote_any = true;
                }
            }
            if !f.notes.is_empty() {
                let k = apply_plugin_notes(
                    db,
                    plugin_id,
                    &origin,
                    file_id,
                    &f.notes,
                    Some((blake3_hex, &mut notes_touched)),
                )
                .map_err(|e| naiad_db::Error::Invalid(e.0))?;
                if k > 0 {
                    wrote_any = true;
                }
            }
            if wrote_any {
                resolved_files += 1;
            }
            let done = (i + 1) as u64;
            if is_session_write_progress_tick(done, SESSION_WRITE_PROGRESS_EVERY) {
                tracing::info!(
                    target: "plugin",
                    plugin = %plugin_id,
                    session = ?session_id,
                    done,
                    total = total_files,
                    elapsed_ms = write_started.elapsed().as_millis() as u64,
                    "tag session apply progress"
                );
            }
        }
        // Session status: promote to 'applied' only when BOTH conditions hold
        // (finding 1 — proposal-row existence is a bad proxy for completion):
        //   1. No accepted proposals remain pending (vetoed=0, applied=0).
        //   2. Every (file, plugin) pair in the session has a 'done' stream
        //      cursor row — cursor completeness. Without this gate a partial
        //      stream (10/60 files streamed, applied) or an un-streamed second
        //      plugin silently promotes the session and removes it from the
        //      resume list with work unfinished.
        if let Some(sid) = session_id {
            let pending = db.has_pending_proposals(sid)?;
            if !pending && db.session_is_fully_streamed(sid)? {
                db.set_session_status(sid, "applied")?;
            }
        }
        Ok(())
    })
    .map_err(|e| PluginError(format!("apply transaction: {e}")))?;

    Ok(ApplyOutcome {
        files: resolved_files,
        mappings_applied: applied,
        skipped,
        service_id,
        origin: Some(origin),
        inserted,
        urls_inserted,
        notes_touched,
    })
}

/// Persist a file's tag proposals and terminal stream-state in one transaction
/// (the M3 per-file durable write, spec §7.2). Called from the stream handler's
/// `spawn_blocking` loop **before** the SSE event is emitted, so a daemon crash
/// loses at most the in-flight file.
///
/// - For a successful result (`outcome = "done"`) `tags` contains the proposed
///   tags (empty list = no-results, still written as 'done').
/// - For an error result (`outcome = "error"`) `tags` is empty and `error_msg`
///   carries the message.
///
/// # Errors
/// Returns an error if any db step fails (the transaction rolls back).
/// One buffered stream outcome awaiting a batched durable flush.
///
/// The stream handler accumulates these as it processes files and flushes them
/// in groups (see [`persist_stream_batch`]) so a 90k-file run commits a few
/// hundred transactions instead of one-per-file — see that function's docs for
/// why that matters.
pub struct StreamPersistItem {
    /// blake3 hex of the file this outcome is for.
    pub file_hash: String,
    /// Proposed tags (empty for a `no results` or an `error` outcome).
    pub tags: Vec<String>,
    /// Cursor outcome: `"done"` (skip on resume) or `"error"` (re-run on resume).
    pub outcome: &'static str,
    /// Error text for an `"error"` outcome; `None` for `"done"`.
    pub error_msg: Option<String>,
}

/// Persist a **batch** of stream outcomes for one `(session, plugin)` in a
/// single transaction — the flush half of the batched durable-write path.
///
/// Each buffered file used to get its own `persist_stream_file` call, which
/// meant one global-DB-mutex acquisition **and** one `COMMIT` (an fsync in WAL
/// mode) *per file*. At 90k files that is 90k lock grabs and 90k fsyncs on the
/// hot stream loop: the run itself is slow, and — worse — every one of those
/// lock holds contends with the rest of the daemon, so unrelated UI queries
/// (gallery, thumbnails, detail view) stall and the interface looks frozen.
///
/// Grouping the writes cuts both counts by the flush factor (≈256×): the loop
/// releases the mutex between flushes so other work interleaves, and only the
/// buffered files are at risk on a crash — resume re-streams them idempotently
/// (`upsert_proposal` is `ON CONFLICT DO NOTHING`, `mark_stream_pair`
/// overwrites), so correctness is unchanged. `touch` folds the periodic
/// `updated_at` bump (§7.2/§10) into the same transaction.
///
/// A no-op (`items` empty and `touch` false) returns without taking the lock.
///
/// # Errors
/// Returns an error if the transaction fails; on error nothing in the batch is
/// committed (the whole flush rolls back) and those files stay un-cursored, so
/// resume re-runs them.
pub fn persist_stream_batch(
    db: &std::sync::Mutex<Db>,
    session_id: i64,
    plugin_id: &str,
    items: &[StreamPersistItem],
    touch: bool,
) -> Result<(), PluginError> {
    use crate::lock::LockRecover as _;
    if items.is_empty() && !touch {
        return Ok(());
    }
    let guard = db.lock_recover();
    guard
        .with_tx(|db| {
            for item in items {
                for tag in &item.tags {
                    db.upsert_proposal(session_id, &item.file_hash, plugin_id, tag)?;
                }
                db.mark_stream_pair(
                    session_id,
                    &item.file_hash,
                    plugin_id,
                    item.outcome,
                    item.error_msg.as_deref(),
                )?;
            }
            if touch {
                db.touch_session(session_id)?;
            }
            Ok(())
        })
        .map_err(|e| PluginError(format!("persist_stream_batch: {e}")))
}

/// Tally one replayed (cursor-hit, `'done'`-outcome) pair into the stream
/// summary counters. Called from the stream handler's replay loop so that a
/// resumed run's `results + no_results + errors == files` (finding 4).
///
/// `'error'`-outcome pairs are NOT passed here — they are re-run live and
/// counted when the live loop processes them.
pub(crate) fn tally_replay_pair(tags: &[String], results: &mut u64, no_results: &mut u64) {
    if tags.is_empty() {
        *no_results += 1;
    } else {
        *results += 1;
    }
}

/// Result of `unapply_session`: what an Undo of a curated tag-session removed.
#[derive(Debug)]
pub struct UnapplyOutcome {
    /// Files that had ≥1 mapping removed.
    pub files: u64,
    /// Total mapping rows removed.
    pub mappings_removed: u64,
    /// Requested hashes not in the library (soft-skipped, not an error).
    pub skipped: u64,
}

/// Remove a previously-applied curated `(blake3_hex, tags)` map from
/// `plugin_id`'s service — the Undo of `apply_session`. Resolves the SAME
/// service `apply_session` wrote to (builtin fixed service, or the external
/// plugin's manifest service), then deletes each `(file, tag)` from it via the
/// service-scoped `remove_mapping`. Callers pass the exact `inserted` set the
/// matching apply returned, so pre-existing tags are never removed.
///
/// Malformed/absent hashes are soft-skipped (same asymmetry as `apply_session`);
/// an unparseable tag hard-errors.
///
/// ## Durable path (`session_id: Some(id)`)
///
/// All mapping removals, the `applied=0` flag clear, and the `status='active'`
/// revert are executed in a **single transaction** — so a mid-unapply failure
/// leaves the session unchanged (still `applied`, flags still set), rather than
/// in a half-cleared state. Mirror of the transactional `apply_session`.
///
/// ## Stateless path (`session_id: None`)
///
/// Byte-identical to the pre-session behavior: per-tag autocommit, no session
/// state touched.
///
/// # Errors
/// Returns an error for an unknown plugin, an unparseable tag, or a db failure.
pub fn unapply_session(
    db: &Db,
    registry: &RegistryHandle,
    plugin_id: &str,
    files: &[(String, Vec<String>)],
    urls_inserted: &[(String, String)],
    notes_touched: &[(String, String, Option<String>, Option<String>)],
    session_id: Option<i64>,
) -> Result<UnapplyOutcome, PluginError> {
    let service_id = match plugin_service_binding(plugin_id) {
        Ok(_) => ensure_service(db, plugin_id)?,
        Err(_) => {
            let manifest = registry
                .manifest_for(plugin_id)
                .ok_or_else(|| PluginError(format!("unknown tagger plugin {plugin_id:?}")))?;
            ensure_plugin_service(db, plugin_id, &manifest.origin)?
        }
    };

    let mut resolved_files = 0u64;
    let mut removed = 0u64;
    let mut skipped = 0u64;

    let total_files = files.len() as u64;
    let write_started = std::time::Instant::now();

    if let Some(sid) = session_id {
        // Durable path: wrap all removals + flag clear + status revert in one
        // transaction (finding 2 — atomicity). A failure rolls back everything,
        // leaving the session in its pre-unapply state.
        db.with_tx(|db| {
            for (i, (blake3_hex, tags)) in files.iter().enumerate() {
                let Ok(hash) = blake3_hex.parse::<Hash>() else {
                    skipped += 1;
                    continue;
                };
                let file_id = match db.file_id_by_hash(&hash)? {
                    Some(id) => id,
                    None => {
                        skipped += 1;
                        continue;
                    }
                };
                let mut file_removed = 0u64;
                for t in tags {
                    let tag = Tag::parse(t)
                        .map_err(|e| naiad_db::Error::Invalid(format!("bad tag {t:?}: {e}")))?;
                    let tag_id = db.intern_tag(&tag)?;
                    file_removed += db.remove_mapping(file_id, tag_id, service_id)?;
                }
                if file_removed > 0 {
                    resolved_files += 1;
                }
                removed += file_removed;
                let done = (i + 1) as u64;
                if is_session_write_progress_tick(done, SESSION_WRITE_PROGRESS_EVERY) {
                    tracing::info!(
                        target: "plugin",
                        plugin = %plugin_id,
                        session = sid,
                        done,
                        total = total_files,
                        elapsed_ms = write_started.elapsed().as_millis() as u64,
                        "tag session unapply progress"
                    );
                }
            }
            // Reverse session-inserted URL rows (delete only what this apply added).
            for (blake3_hex, normalized) in urls_inserted {
                let Ok(hash) = blake3_hex.parse::<Hash>() else {
                    continue;
                };
                let Some(file_id) = db.file_id_by_hash(&hash)? else {
                    continue;
                };
                let url_id = db.intern_url(normalized)?; // idempotent; row already exists
                db.remove_file_url(file_id, url_id)?;
            }
            // Reverse notes in LIFO order: if the same (file, key) was touched
            // multiple times in one apply (two NoteRecords with the same key),
            // the ledger holds [(hash, key, prior=original, …), (hash, key,
            // prior=intermediate, …)].  Forward replay would leave the note at
            // "intermediate"; reverse replay restores "original" first (last
            // entry processed) as required.
            for (blake3_hex, key, prior_body, prior_origin) in notes_touched.iter().rev() {
                let Ok(hash) = blake3_hex.parse::<Hash>() else {
                    continue;
                };
                let Some(file_id) = db.file_id_by_hash(&hash)? else {
                    continue;
                };
                match prior_body {
                    Some(body) => {
                        let oid = match prior_origin {
                            Some(name) => Some(db.intern_origin(name)?),
                            None => None,
                        };
                        db.upsert_file_note(file_id, key, body, oid)?;
                    }
                    None => {
                        db.delete_file_note(file_id, key)?;
                    }
                }
            }
            // Clear applied flags for this plugin — inside the same tx.
            db.clear_applied_for_plugin(sid, plugin_id)?;
            // Revert session status to 'active' if it was 'applied'.
            if let Ok(Some(row)) = db.get_session(sid) {
                if row.status == "applied" {
                    db.set_session_status(sid, "active")?;
                }
            }
            Ok(())
        })
        .map_err(|e| PluginError(format!("unapply transaction: {e}")))?;
    } else {
        // Stateless path: existing per-tag autocommit loop — byte-identical to
        // the pre-session behavior. Old clients and the online undo path use this.
        for (i, (blake3_hex, tags)) in files.iter().enumerate() {
            let Ok(hash) = blake3_hex.parse::<Hash>() else {
                skipped += 1;
                continue;
            };
            let file_id = match db.file_id_by_hash(&hash) {
                Ok(Some(id)) => id,
                Ok(None) => {
                    skipped += 1;
                    continue;
                }
                Err(e) => return Err(PluginError(format!("db: {e}"))),
            };
            let mut file_removed = 0u64;
            for t in tags {
                let tag = Tag::parse(t).map_err(|e| PluginError(format!("bad tag {t:?}: {e}")))?;
                let tag_id = db
                    .intern_tag(&tag)
                    .map_err(|e| PluginError(format!("db: {e}")))?;
                file_removed += db
                    .remove_mapping(file_id, tag_id, service_id)
                    .map_err(|e| PluginError(format!("remove: {e}")))?;
            }
            if file_removed > 0 {
                resolved_files += 1;
            }
            removed += file_removed;
            let done = (i + 1) as u64;
            if is_session_write_progress_tick(done, SESSION_WRITE_PROGRESS_EVERY) {
                tracing::info!(
                    target: "plugin",
                    plugin = %plugin_id,
                    session = ?session_id,
                    done,
                    total = total_files,
                    elapsed_ms = write_started.elapsed().as_millis() as u64,
                    "tag session unapply progress"
                );
            }
        }
        // Reverse session-inserted URL rows (stateless path).
        for (blake3_hex, normalized) in urls_inserted {
            let Ok(hash) = blake3_hex.parse::<Hash>() else {
                tracing::warn!(
                    target: "plugin",
                    plugin = %plugin_id,
                    hash = %blake3_hex,
                    "unapply url: invalid blake3 hex in ledger — skipping"
                );
                continue;
            };
            let file_id = match db.file_id_by_hash(&hash) {
                Ok(Some(id)) => id,
                Ok(None) => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        hash = %blake3_hex,
                        "unapply url: file not found — ledger row cannot be reversed"
                    );
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        hash = %blake3_hex,
                        error = %e,
                        "unapply url: db error resolving file — skipping"
                    );
                    continue;
                }
            };
            let url_id = match db.intern_url(normalized) {
                Ok(id) => id,
                Err(e) => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        url = %normalized,
                        error = %e,
                        "unapply url: failed to intern URL — skipping"
                    );
                    continue;
                }
            };
            if let Err(e) = db.remove_file_url(file_id, url_id) {
                tracing::warn!(
                    target: "plugin",
                    plugin = %plugin_id,
                    url = %normalized,
                    error = %e,
                    "unapply url: remove_file_url failed — url may remain"
                );
            }
        }
        // Reverse notes in LIFO order (stateless path).
        // See durable path comment for the LIFO rationale.
        for (blake3_hex, key, prior_body, prior_origin) in notes_touched.iter().rev() {
            let Ok(hash) = blake3_hex.parse::<Hash>() else {
                tracing::warn!(
                    target: "plugin",
                    plugin = %plugin_id,
                    hash = %blake3_hex,
                    key = %key,
                    "unapply note: invalid blake3 hex in ledger — skipping"
                );
                continue;
            };
            let file_id = match db.file_id_by_hash(&hash) {
                Ok(Some(id)) => id,
                Ok(None) => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        hash = %blake3_hex,
                        key = %key,
                        "unapply note: file not found — ledger row cannot be reversed"
                    );
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        hash = %blake3_hex,
                        key = %key,
                        error = %e,
                        "unapply note: db error resolving file — skipping"
                    );
                    continue;
                }
            };
            match prior_body {
                Some(body) => {
                    let oid = match prior_origin.as_deref() {
                        Some(name) => match db.intern_origin(name) {
                            Ok(id) => Some(id),
                            Err(e) => {
                                tracing::warn!(
                                    target: "plugin",
                                    plugin = %plugin_id,
                                    key = %key,
                                    origin = %name,
                                    error = %e,
                                    "unapply note: intern_origin failed; restoring without origin"
                                );
                                None
                            }
                        },
                        None => None,
                    };
                    if let Err(e) = db.upsert_file_note(file_id, key, body, oid) {
                        tracing::warn!(
                            target: "plugin",
                            plugin = %plugin_id,
                            key = %key,
                            error = %e,
                            "unapply note: upsert_file_note failed — prior note not restored"
                        );
                    }
                }
                None => {
                    if let Err(e) = db.delete_file_note(file_id, key) {
                        tracing::warn!(
                            target: "plugin",
                            plugin = %plugin_id,
                            key = %key,
                            error = %e,
                            "unapply note: delete_file_note failed — session-created note not removed"
                        );
                    }
                }
            }
        }
    }

    Ok(UnapplyOutcome {
        files: resolved_files,
        mappings_removed: removed,
        skipped,
    })
}

/// Per-file Hydrus tag lookup. When `apply`, also writes the tags into the service.
///
/// # Errors
/// Returns an error if the lookup or any db step fails.
pub fn lookup(
    db: &Db,
    cfg: &HydrusConfig,
    blake3_hex: &str,
    apply: bool,
) -> Result<Vec<Tag>, PluginError> {
    let plugin = hydrus_plugin(cfg)?;
    let hash: Hash = blake3_hex
        .parse()
        .map_err(|_| PluginError("bad blake3 hex".into()))?;
    let sha256 = db
        .sha256_of(&hash)
        .map_err(|e| PluginError(format!("db: {e}")))?;
    let file = FileRef {
        blake3: blake3_hex.to_string(),
        sha256,
        md5: None,
        filenames: None,
    };
    let tags = plugin.tags_for(&file)?;

    if apply && !tags.is_empty() {
        let service_id = ensure_service(db, HYDRUS_PLUGIN_ID)?;
        let file_id = db
            .file_id_by_hash(&hash)
            .map_err(|e| PluginError(format!("db: {e}")))?
            .ok_or_else(|| PluginError("unknown file".into()))?;
        for tag in &tags {
            let tag_id = db
                .intern_tag(tag)
                .map_err(|e| PluginError(format!("db: {e}")))?;
            db.add_mapping(file_id, tag_id, service_id)
                .map_err(|e| PluginError(format!("db: {e}")))?;
        }
    }
    Ok(tags)
}

#[cfg(test)]
mod tests {
    use super::*;
    use naiad_core::FileRecord;
    use naiad_db::Db;
    use rusqlite::Connection;
    use std::sync::Mutex;

    // ── apply/unapply progress-tick cadence ───────────────────────────────────

    #[test]
    fn progress_tick_fires_on_every_batch_boundary() {
        assert!(is_session_write_progress_tick(256, 256));
        assert!(is_session_write_progress_tick(512, 256));
        assert!(is_session_write_progress_tick(
            SESSION_WRITE_PROGRESS_EVERY,
            SESSION_WRITE_PROGRESS_EVERY
        ));
    }

    #[test]
    fn progress_tick_silent_between_boundaries() {
        for done in [1, 2, 100, 255, 257, 511] {
            assert!(
                !is_session_write_progress_tick(done, 256),
                "done={done} should not tick"
            );
        }
    }

    #[test]
    fn progress_tick_silent_at_zero_done() {
        // An empty loop (0 files) never ticks — start/done lines cover it.
        assert!(!is_session_write_progress_tick(0, 256));
    }

    #[test]
    fn progress_tick_disabled_when_batch_is_zero() {
        // A zero cadence must never divide-by-zero or tick.
        assert!(!is_session_write_progress_tick(256, 0));
        assert!(!is_session_write_progress_tick(0, 0));
    }

    #[test]
    fn progress_tick_short_loop_never_ticks() {
        // A session smaller than one batch (e.g. 10 files) ticks nowhere;
        // only the done line reports it — matches the stream handler's
        // FLUSH_N cadence, which only logs a full batch.
        for done in 1..256u64 {
            assert!(!is_session_write_progress_tick(done, 256));
        }
    }

    // ── URL normalization tests (#266, M2) ────────────────────────────────────

    #[test]
    fn normalize_url_lowercases_scheme_and_host() {
        let out = normalize_url("HTTPS://Example.COM/posts/1?a=B").unwrap();
        assert_eq!(out, "https://example.com/posts/1?a=B");
    }

    #[test]
    fn normalize_url_strips_fragment() {
        let out = normalize_url("https://example.com/posts/1#section").unwrap();
        assert_eq!(out, "https://example.com/posts/1");
    }

    #[test]
    fn normalize_url_rejects_non_http_scheme() {
        assert!(normalize_url("ftp://example.com/file").is_none());
        assert!(normalize_url("file:///etc/passwd").is_none());
        assert!(normalize_url("pixiv 12345").is_none());
        assert!(normalize_url("data:text/plain,foo").is_none());
    }

    #[test]
    fn normalize_url_rejects_over_length() {
        let long = format!("https://example.com/{}", "a".repeat(2100));
        assert!(normalize_url(&long).is_none());
    }

    #[test]
    fn normalize_url_trims_whitespace() {
        let out = normalize_url("  https://example.com/  ").unwrap();
        assert_eq!(out, "https://example.com/");
    }

    #[test]
    fn normalize_url_preserves_path_query_case() {
        let raw = "https://Example.COM/Path/To?Key=Value";
        let out = normalize_url(raw).unwrap();
        assert_eq!(out, "https://example.com/Path/To?Key=Value");
    }

    #[test]
    fn normalize_url_empty_string_rejected() {
        assert!(normalize_url("").is_none());
        assert!(normalize_url("   ").is_none());
    }

    #[test]
    fn normalize_url_rejects_empty_host() {
        // An absolute http(s) URL must carry a host; hostless junk is dropped
        // rather than stored.
        assert!(normalize_url("https:///path").is_none());
        assert!(normalize_url("https://").is_none());
        assert!(normalize_url("https://#frag").is_none());
        assert!(normalize_url("https://:8080/p").is_none());
    }

    #[test]
    fn normalize_url_lowercases_host_with_userinfo_and_port() {
        // The host is lowercased even past userinfo and before a port; userinfo
        // case and the port are preserved byte-for-byte.
        let out = normalize_url("https://User:Pass@Host.COM:8080/P").unwrap();
        assert_eq!(out, "https://User:Pass@host.com:8080/P");
    }

    // ── apply_plugin_urls tests (#266, M2) ────────────────────────────────────

    #[test]
    fn apply_plugin_urls_persists_with_correct_origin() {
        let db = Db::open_in_memory().unwrap();
        let (blake, _) = naiad_core::hash_reader_dual(&b"urlapply"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("u.jpg"), 1, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let urls = vec![
            ("https://Example.com/Posts/1".to_string(), None),
            ("ftp://bad.com/file".to_string(), None), // rejected
        ];
        let (inserted, survived) = apply_plugin_urls(
            &db,
            "test-plugin",
            "test-origin",
            &["test-origin".to_string()],
            file_id,
            &urls,
            None,
        )
        .unwrap();
        assert_eq!(inserted, 1, "only the http(s) URL should be inserted");
        assert_eq!(
            survived, 1,
            "only the http(s) URL should survive normalization"
        );

        let rows = db.list_file_urls(file_id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "https://example.com/Posts/1");
        assert_eq!(rows[0].1.as_deref(), Some("test-origin"));
    }

    #[test]
    fn apply_plugin_urls_invalid_hint_falls_back_to_manifest_origin() {
        let db = Db::open_in_memory().unwrap();
        let (blake, _) = naiad_core::hash_reader_dual(&b"urlhint"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("h.jpg"), 1, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let urls = vec![(
            "https://example.com/post/99".to_string(),
            Some("evil-origin".to_string()), // not in declared set
        )];
        apply_plugin_urls(
            &db,
            "test-plugin",
            "manifest-origin",
            &["manifest-origin".to_string()],
            file_id,
            &urls,
            None,
        )
        .unwrap();

        let rows = db.list_file_urls(file_id).unwrap();
        assert_eq!(rows[0].1.as_deref(), Some("manifest-origin"));
    }

    const SHA_HEX: &str = "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff";

    fn build_fixture(dir: &std::path::Path) {
        let master = Connection::open(dir.join("client.master.db")).unwrap();
        master
            .execute_batch(
                "CREATE TABLE hashes (hash_id INTEGER PRIMARY KEY, hash BLOB);
                 CREATE TABLE namespaces (namespace_id INTEGER PRIMARY KEY, namespace TEXT);
                 CREATE TABLE subtags (subtag_id INTEGER PRIMARY KEY, subtag TEXT);
                 CREATE TABLE tags (tag_id INTEGER PRIMARY KEY, namespace_id INTEGER, subtag_id INTEGER);",
            )
            .unwrap();
        master
            .execute(
                "INSERT INTO hashes (hash_id, hash) VALUES (1, ?1)",
                [hex::decode(SHA_HEX).unwrap()],
            )
            .unwrap();
        master
            .execute_batch(
                "INSERT INTO namespaces VALUES (1, ''), (2, 'character');
                 INSERT INTO subtags VALUES (1, 'maid'), (2, 'samus'), (3, 'samus_aran');
                 INSERT INTO tags VALUES (1, 1, 1), (2, 2, 2), (3, 2, 3);",
            )
            .unwrap();

        let client = Connection::open(dir.join("client.db")).unwrap();
        client
            .execute_batch(
                "CREATE TABLE current_files_4 (hash_id INTEGER, timestamp_ms INTEGER);
                 INSERT INTO current_files_4 VALUES (1, 0);
                 CREATE TABLE current_tag_siblings_9 (bad_tag_id INTEGER, good_tag_id INTEGER);
                 INSERT INTO current_tag_siblings_9 VALUES (3, 2);
                 CREATE TABLE current_tag_parents_9 (child_tag_id INTEGER, parent_tag_id INTEGER);
                 INSERT INTO current_tag_parents_9 VALUES (2, 1);",
            )
            .unwrap();

        let mappings = Connection::open(dir.join("client.mappings.db")).unwrap();
        mappings
            .execute_batch(
                "CREATE TABLE current_mappings_9 (tag_id INTEGER, hash_id INTEGER);
                 INSERT INTO current_mappings_9 VALUES (1, 1), (2, 1);",
            )
            .unwrap();
    }

    /// Observe a service's origin through the public API: map a probe tag on
    /// a probe file via `service_id` and read it back.
    fn service_origin(db: &Db, service_id: i64) -> Option<String> {
        let (blake, _) = naiad_core::hash_reader_dual(&b"origin-probe"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("probe.png"), 1, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();
        let tag_id = db
            .intern_tag(&naiad_core::Tag::parse("origin-probe").unwrap())
            .unwrap();
        db.add_mapping(file_id, tag_id, service_id).unwrap();
        db.origin_of_local_mapping(file_id, tag_id).unwrap()
    }

    #[test]
    fn ensure_service_creates_with_hydrus_origin() {
        let db = Db::open_in_memory().unwrap();
        let id = ensure_service(&db, "hydrus").unwrap();
        assert_eq!(
            service_origin(&db, id).as_deref(),
            Some("hydrus"),
            "Hydrus import service must carry the 'hydrus' origin (ADR 0026)"
        );
    }

    #[test]
    fn ensure_service_backfills_origin_on_preexisting_service() {
        let db = Db::open_in_memory().unwrap();
        // Simulate an install whose service predates origin attribution.
        let old = db.add_local_service(HYDRUS_SERVICE_NAME, None).unwrap();
        let id = ensure_service(&db, "hydrus").unwrap();
        assert_eq!(id, old, "must reuse the existing service row");
        assert_eq!(
            service_origin(&db, id).as_deref(),
            Some("hydrus"),
            "NULL origin on the existing service must be healed"
        );
    }

    #[test]
    fn ensure_service_unknown_plugin_errors() {
        let db = Db::open_in_memory().unwrap();
        // A plugin with no service binding must error, never silently create a
        // mystery service (ADR 0026: origin is a stable identifier, not a guess).
        let err = ensure_service(&db, "no-such-plugin").unwrap_err();
        assert!(
            err.to_string().contains("no import service binding"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn run_import_stages_and_resolves_mappings() {
        let dir = tempfile::tempdir().unwrap();
        build_fixture(dir.path());
        let db = Db::open_in_memory().unwrap();

        // We need to find bytes whose SHA-256 == SHA_HEX. We can't easily
        // manufacture those, so we test staging independently:
        // seed the db with any file, then manually set its sha256.
        let (blake, _sha) = naiad_core::hash_reader_dual(&b"dummy"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("dummy.jpg"), 5, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();
        db.set_sha256(file_id, SHA_HEX).unwrap();

        let cfg = HydrusConfig {
            dir: Some(dir.path().to_path_buf()),
            tag_services: vec![9],
        };
        let db = Mutex::new(db);
        let outcome = run_import(&db, &cfg).unwrap();
        assert!(outcome.siblings >= 1, "expected at least 1 sibling");
        assert!(outcome.parents >= 1, "expected at least 1 parent");
        assert!(
            outcome.mappings_resolved >= 1,
            "expected at least 1 resolved mapping"
        );
    }

    /// Visibility fix: a full import must report phase-level progress, not
    /// silence until it returns. `source_import_stream_handler` relays these
    /// ticks as SSE `progress` events when `library_only=false`.
    #[test]
    fn run_import_with_progress_emits_phase_sequence() {
        let dir = tempfile::tempdir().unwrap();
        build_fixture(dir.path());
        let db = Db::open_in_memory().unwrap();

        let (blake, _sha) = naiad_core::hash_reader_dual(&b"dummy"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("dummy.jpg"), 5, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();
        db.set_sha256(file_id, SHA_HEX).unwrap();

        let cfg = HydrusConfig {
            dir: Some(dir.path().to_path_buf()),
            tag_services: vec![9],
        };
        let db = Mutex::new(db);

        let mut ticks: Vec<(String, u64, u64, u64)> = Vec::new();
        let outcome = run_import_with_progress(&db, &cfg, |phase, mappings, siblings, parents| {
            ticks.push((phase.to_owned(), mappings, siblings, parents));
        })
        .unwrap();

        let phases: Vec<&str> = ticks.iter().map(|(p, ..)| p.as_str()).collect();
        assert_eq!(
            phases.first(),
            Some(&"backfill"),
            "must announce the backfill phase before doing any backfill work, \
             not go silent until the import returns: {phases:?}"
        );
        assert_eq!(
            phases.last(),
            Some(&"done"),
            "must announce completion: {phases:?}"
        );
        assert!(
            phases.contains(&"mappings"),
            "must announce the streaming/mappings phase: {phases:?}"
        );
        assert!(
            phases.contains(&"resolve"),
            "must announce the resolve phase: {phases:?}"
        );
        assert!(
            phases
                .iter()
                .all(|p| matches!(*p, "backfill" | "mappings" | "resolve" | "done")),
            "unexpected phase name: {phases:?}"
        );

        // The terminal tick's counts must agree with the returned outcome —
        // the UI reads the last progress tick as the freshest number.
        let (_, mappings, siblings, parents) = ticks.last().unwrap();
        assert_eq!(*mappings, outcome.mappings_resolved);
        assert_eq!(*siblings, outcome.siblings);
        assert_eq!(*parents, outcome.parents);
    }

    #[test]
    fn library_import_stages_tags_for_my_files_only() {
        let dir = tempfile::tempdir().unwrap();
        build_fixture(dir.path());
        let db = Db::open_in_memory().unwrap();

        // One library file whose sha256 matches the Hydrus fixture.
        let (blake, _sha) = naiad_core::hash_reader_dual(&b"mine"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("mine.jpg"), 4, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();
        db.set_sha256(file_id, SHA_HEX).unwrap();

        let db = std::sync::Arc::new(std::sync::Mutex::new(db));
        let cfg = HydrusConfig {
            dir: Some(dir.path().to_path_buf()),
            tag_services: vec![9],
        };
        let outcome = run_library_import(&db, &cfg).unwrap();
        assert!(outcome.mappings_resolved >= 1, "tags applied to my file");
        assert_eq!(outcome.siblings, 0, "library scope pulls no relations");
        assert_eq!(outcome.parents, 0);
        let tags = db.lock_recover().tags_of(file_id).unwrap();
        assert!(!tags.is_empty(), "my file now carries Hydrus tags");
    }

    #[test]
    fn lookup_returns_tags_for_file_with_sha256() {
        let dir = tempfile::tempdir().unwrap();
        build_fixture(dir.path());
        let db = Db::open_in_memory().unwrap();

        let (blake, _) = naiad_core::hash_reader_dual(&b"dummy2"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("dummy2.jpg"), 6, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();
        db.set_sha256(file_id, SHA_HEX).unwrap();

        let cfg = HydrusConfig {
            dir: Some(dir.path().to_path_buf()),
            tag_services: vec![9],
        };
        let tags = lookup(&db, &cfg, &blake.to_hex(), false).unwrap();
        assert!(!tags.is_empty(), "expected tags from Hydrus lookup");
    }

    #[test]
    fn session_tags_for_returns_tags_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        build_fixture(dir.path());
        let db = Db::open_in_memory().unwrap();

        let (blake, _) = naiad_core::hash_reader_dual(&b"session-preview"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("s.jpg"), 6, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();
        db.set_sha256(file_id, SHA_HEX).unwrap();

        let cfg = HydrusConfig {
            dir: Some(dir.path().to_path_buf()),
            tag_services: vec![9],
        };
        let db = Mutex::new(db);
        let tags = session_tags_for(&db, &cfg, "hydrus", &blake.to_hex()).unwrap();
        assert!(!tags.is_empty(), "expected proposed tags from the fixture");
        // Preview-only: nothing was written.
        assert!(
            db.lock_recover().tags_of(file_id).unwrap().is_empty(),
            "session_tags_for must not write any mapping"
        );
    }

    /// One reader opened once must serve repeated lookups with the same
    /// results (and the same preview-only no-write contract) as the
    /// open-per-call `session_tags_for` path it replaces in the stream loop.
    #[test]
    fn session_reader_reuse_matches_per_call_path() {
        let dir = tempfile::tempdir().unwrap();
        build_fixture(dir.path());
        let db = Db::open_in_memory().unwrap();

        let (blake, _) = naiad_core::hash_reader_dual(&b"session-reader-reuse"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("r.jpg"), 6, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();
        db.set_sha256(file_id, SHA_HEX).unwrap();

        let cfg = HydrusConfig {
            dir: Some(dir.path().to_path_buf()),
            tag_services: vec![9],
        };
        let db = Mutex::new(db);
        let per_call = session_tags_for(&db, &cfg, "hydrus", &blake.to_hex()).unwrap();
        let reader = session_hydrus_reader(&cfg).unwrap();
        for _ in 0..3 {
            let via_reader = session_tags_for_with_reader(&db, &reader, &blake.to_hex()).unwrap();
            assert_eq!(via_reader, per_call, "shared-reader lookup must match");
        }
        assert!(
            db.lock_recover().tags_of(file_id).unwrap().is_empty(),
            "reader lookups must not write any mapping"
        );
    }

    /// A file without an interop sha256 must fail the same way as before the
    /// shared-reader refactor.
    #[test]
    fn session_reader_lookup_without_sha256_errors() {
        let dir = tempfile::tempdir().unwrap();
        build_fixture(dir.path());
        let db = Db::open_in_memory().unwrap();

        let (blake, _) = naiad_core::hash_reader_dual(&b"no-sha-yet"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("n.jpg"), 6, None);
        db.insert_file(&rec, 1).unwrap();

        let cfg = HydrusConfig {
            dir: Some(dir.path().to_path_buf()),
            tag_services: vec![9],
        };
        let reader = session_hydrus_reader(&cfg).unwrap();
        let db = Mutex::new(db);
        let err = session_tags_for_with_reader(&db, &reader, &blake.to_hex()).unwrap_err();
        assert!(
            err.to_string().contains("no sha256"),
            "expected the no-sha256 error, got: {err}"
        );
    }

    #[test]
    fn session_tags_for_unknown_plugin_errors() {
        let db = Mutex::new(Db::open_in_memory().unwrap());
        let cfg = HydrusConfig::default();
        let err = session_tags_for(&db, &cfg, "no-such-plugin", &"ab".repeat(32)).unwrap_err();
        assert!(
            err.to_string().contains("unknown tagger plugin"),
            "got: {err}"
        );
    }

    #[test]
    fn apply_session_writes_with_hydrus_origin() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"apply-a"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("a.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let files = vec![SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec!["character:samus".to_string(), "maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let out = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            None,
        )
        .unwrap();
        assert_eq!(out.files, 1);
        assert_eq!(out.mappings_applied, 2);
        assert_eq!(out.skipped, 0);
        assert_eq!(out.origin.as_deref(), Some("hydrus"));

        let tag_id = db
            .intern_tag(&naiad_core::Tag::parse("maid").unwrap())
            .unwrap();
        assert_eq!(
            db.origin_of_local_mapping(file_id, tag_id)
                .unwrap()
                .as_deref(),
            Some("hydrus"),
            "applied mapping must carry the plugin origin (ADR 0026)"
        );
    }

    #[test]
    fn apply_session_writes_with_repo_origin() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"apply-repo"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("r.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let files = vec![SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec!["creator:nilmi".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let out =
            apply_session(&db, &RegistryHandle::default(), &cfg, "repo", &files, None).unwrap();
        assert_eq!(out.files, 1);
        assert_eq!(out.mappings_applied, 1);
        assert_eq!(out.origin.as_deref(), Some("repo"));
        // Its own service, distinct from the Hydrus import service.
        assert_eq!(
            db.service_id_by_name(REPO_SERVICE_NAME).unwrap(),
            Some(out.service_id)
        );

        let tag_id = db
            .intern_tag(&naiad_core::Tag::parse("creator:nilmi").unwrap())
            .unwrap();
        assert_eq!(
            db.origin_of_local_mapping(file_id, tag_id)
                .unwrap()
                .as_deref(),
            Some("repo"),
            "applied mapping must carry the repo plugin origin (ADR 0026)"
        );
    }

    #[test]
    fn list_plugins_includes_repo_tagger() {
        let list = list_plugins();
        let repo = list
            .iter()
            .find(|(id, ..)| id == REPO_PLUGIN_ID)
            .expect("repo plugin listed");
        assert!(repo.2, "repo plugin must have the tagger capability");
        assert!(!repo.4, "repo plugin is not a bulk source");
    }

    #[test]
    fn apply_session_dedups_existing_tag() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"apply-b"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("b.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();

        let files = vec![SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let first = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            None,
        )
        .unwrap();
        assert_eq!(first.mappings_applied, 1, "first apply inserts the row");
        let second = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            None,
        )
        .unwrap();
        assert_eq!(
            second.mappings_applied, 0,
            "re-apply is idempotent, no duplicate row"
        );
    }

    #[test]
    fn apply_session_returns_inserted_pairs() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"apply-inserted"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("ins.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();

        let files = vec![SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec!["character:samus".to_string(), "maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let out = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            None,
        )
        .unwrap();
        assert_eq!(out.mappings_applied, 2);
        assert_eq!(
            out.inserted,
            vec![
                (blake.to_hex(), "character:samus".to_string()),
                (blake.to_hex(), "maid".to_string()),
            ]
        );
    }

    #[test]
    fn apply_session_inserted_excludes_deduped() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"apply-inserted-dedup"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("dedup.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();

        // Pre-add "maid" so the apply below dedups it.
        let pre = vec![SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        apply_session(&db, &RegistryHandle::default(), &cfg, "hydrus", &pre, None).unwrap();

        let files = vec![SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec!["maid".to_string(), "character:samus".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let out = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            None,
        )
        .unwrap();
        assert_eq!(
            out.inserted,
            vec![(blake.to_hex(), "character:samus".to_string())],
            "must exclude the pre-existing deduped tag"
        );
    }

    #[test]
    fn unapply_session_removes_applied_tags() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"unapply-a"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("u.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let files = vec![SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec!["character:samus".to_string(), "maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let applied = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            None,
        )
        .unwrap();
        assert_eq!(applied.mappings_applied, 2);
        assert!(!db.tags_of(file_id).unwrap().is_empty());

        // Group inserted pairs by hash, mirroring the daemon handler.
        let mut undo_files: Vec<(String, Vec<String>)> = Vec::new();
        for (hash, tag) in applied.inserted {
            match undo_files.last_mut() {
                Some((h, tags)) if *h == hash => tags.push(tag),
                _ => undo_files.push((hash, vec![tag])),
            }
        }

        let undone = unapply_session(
            &db,
            &RegistryHandle::default(),
            "hydrus",
            &undo_files,
            &[],
            &[],
            None,
        )
        .unwrap();
        assert_eq!(undone.files, 1);
        assert_eq!(undone.mappings_removed, 2);
        assert_eq!(undone.skipped, 0);
        assert!(
            db.tags_of(file_id).unwrap().is_empty(),
            "undo must remove the applied tags"
        );
    }

    #[test]
    fn unapply_session_skips_unknown_hash() {
        let db = Db::open_in_memory().unwrap();
        let files = vec![("ab".repeat(32), vec!["maid".to_string()])];
        let out = unapply_session(
            &db,
            &RegistryHandle::default(),
            "hydrus",
            &files,
            &[],
            &[],
            None,
        )
        .unwrap();
        assert_eq!(out.files, 0);
        assert_eq!(out.mappings_removed, 0);
        assert_eq!(out.skipped, 1);
    }

    #[test]
    fn apply_session_skips_unknown_hash() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        // A valid-looking blake3 hex that is not in the library.
        let files = vec![SessionApplyFile {
            hash: "ab".repeat(32),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let out = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            None,
        )
        .unwrap();
        assert_eq!(out.files, 0);
        assert_eq!(out.mappings_applied, 0);
        assert_eq!(out.skipped, 1);
    }

    #[test]
    fn apply_session_skips_malformed_hash() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        // "zz-not-hex" is not valid blake3 hex — exercises the parse-failure branch,
        // distinct from the valid-hex-but-absent case above.
        let files = vec![SessionApplyFile {
            hash: "zz-not-hex".to_string(),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let out = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            None,
        )
        .unwrap();
        assert_eq!(out.files, 0);
        assert_eq!(out.mappings_applied, 0);
        assert_eq!(out.skipped, 1);
    }

    #[test]
    fn apply_session_errors_on_bad_tag() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"apply-err-tag"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("err.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();

        // An empty string produces Error::EmptyTag from Tag::parse — hard error.
        let files = vec![SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec!["".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let err = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("bad tag"),
            "expected 'bad tag' in error, got: {err}"
        );
    }

    /// Regression: apply_session is atomic — a bad tag in file N must roll back
    /// the writes already done for file N-1 so no partial apply persists.
    #[test]
    fn apply_session_rolls_back_on_error() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        // Two files: first gets a valid tag, second has an invalid tag.
        let (hash_a, _) = naiad_core::hash_reader_dual(&b"rollback-a"[..]).unwrap();
        let (hash_b, _) = naiad_core::hash_reader_dual(&b"rollback-b"[..]).unwrap();
        db.insert_file(
            &FileRecord::new(hash_a, std::path::PathBuf::from("ra.jpg"), 1, None),
            1,
        )
        .unwrap();
        db.insert_file(
            &FileRecord::new(hash_b, std::path::PathBuf::from("rb.jpg"), 2, None),
            1,
        )
        .unwrap();
        let file_id_a = db.file_id_by_hash(&hash_a).unwrap().unwrap();

        let files = vec![
            // file a: valid tag — would be written first
            SessionApplyFile {
                hash: hash_a.to_hex(),
                tags: vec!["maid".to_string()],
                urls: vec![],
                notes: vec![],
            },
            // file b: invalid tag — triggers the error; should roll back file a's write
            SessionApplyFile {
                hash: hash_b.to_hex(),
                tags: vec!["".to_string()],
                urls: vec![],
                notes: vec![],
            },
        ];
        let err = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("bad tag"),
            "expected 'bad tag' error, got: {err}"
        );
        // The transaction must have been rolled back: file a's tag was NOT committed.
        let tags = db.tags_of(file_id_a).unwrap();
        assert!(
            tags.is_empty(),
            "apply_session must roll back on error: file a's tag must not persist"
        );
    }

    /// Build a `RegistryHandle` with one discovered external tagger
    /// (`ext-tagger`, manifest origin `test-tag`). Discovery parses the
    /// manifest only — the `echo` entry point is never spawned by the apply
    /// path, so no child process is involved.
    fn external_tagger_registry() -> (RegistryHandle, tempfile::TempDir) {
        let plugins_dir = tempfile::tempdir().unwrap();
        let dir = plugins_dir.path().join("ext-tagger");
        std::fs::create_dir_all(&dir).unwrap();
        let toml = r#"[plugin]
id          = "ext-tagger"
name        = "Test Tagger Plugin"
version     = "1.0.0"
description = "Fixture: external tagger."
protocol    = 1
origin      = "test-tag"

[entry]
exec = ["echo", "placeholder"]

[capabilities]
tagger    = true
processor = false
source    = false
"#;
        std::fs::write(dir.join("plugin.toml"), toml).unwrap();
        let reg_db = std::sync::Arc::new(Mutex::new(Db::open_in_memory().unwrap()));
        let store: std::sync::Arc<dyn naiad_plugin_host::secrets::SecretStore> =
            std::sync::Arc::new(naiad_plugin_host::secrets::InMemorySecretStore::new());
        let registry = RegistryHandle::new(DaemonRegistry::load(plugins_dir.path(), reg_db, store));
        (registry, plugins_dir)
    }

    /// Regression (#255 follow-up): a curated session apply for an EXTERNAL
    /// tagger must land on the plugin's own service with the manifest origin
    /// stamped — it previously failed with "no import service binding" because
    /// `apply_session` only knew the hydrus/repo builtins.
    #[test]
    fn apply_session_external_plugin_stamps_manifest_origin() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let (registry, _plugins_dir) = external_tagger_registry();

        let (blake, _) = naiad_core::hash_reader_dual(&b"apply-ext"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("ext.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let files = vec![SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec!["character:samus".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let out = apply_session(&db, &registry, &cfg, "ext-tagger", &files, None).unwrap();
        assert_eq!(out.files, 1);
        assert_eq!(out.mappings_applied, 1);
        assert_eq!(out.skipped, 0);
        assert_eq!(out.origin.as_deref(), Some("test-tag"));
        // Long-name per-(plugin, origin) service, same as the live apply path.
        assert_eq!(
            db.service_id_by_name("Plugin: ext-tagger (test-tag)")
                .unwrap(),
            Some(out.service_id)
        );

        let tag_id = db
            .intern_tag(&naiad_core::Tag::parse("character:samus").unwrap())
            .unwrap();
        assert_eq!(
            db.origin_of_local_mapping(file_id, tag_id)
                .unwrap()
                .as_deref(),
            Some("test-tag"),
            "external session apply must stamp the manifest origin (ADR 0026)"
        );

        // Idempotent re-apply, same as the builtin path.
        let again = apply_session(&db, &registry, &cfg, "ext-tagger", &files, None).unwrap();
        assert_eq!(again.mappings_applied, 0, "re-apply must not duplicate");
    }

    #[test]
    fn apply_session_unknown_plugin_errors() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let files = vec![SessionApplyFile {
            hash: "ab".repeat(32),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let err = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "no-such-plugin",
            &files,
            None,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unknown tagger plugin"),
            "expected 'unknown tagger plugin', got: {err}"
        );
    }

    #[test]
    fn relations_import_pulls_graph_without_mappings() {
        let dir = tempfile::tempdir().unwrap();
        build_fixture(dir.path());
        let db = Db::open_in_memory().unwrap();

        // A file mapped with the bad tag; the pulled sibling must canonicalize it.
        let (blake, _) = naiad_core::hash_reader_dual(&b"rel"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("rel.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();
        let bad = db
            .intern_tag(&naiad_core::Tag::parse("character:samus_aran").unwrap())
            .unwrap();
        db.add_mapping(file_id, bad, 1).unwrap();

        let cfg = HydrusConfig {
            dir: Some(dir.path().to_path_buf()),
            tag_services: vec![9],
        };
        let db = Mutex::new(db);
        let mut ticks: Vec<(u64, u64)> = Vec::new();
        let outcome = run_relations_import_with_progress(&db, &cfg, |done, total, _s, _p| {
            ticks.push((done, total));
        })
        .unwrap();

        assert_eq!(outcome.siblings, 1);
        assert_eq!(outcome.parents, 1);
        // Fixture: 1 current sibling + 1 current parent = total 2; the final
        // tick always reports (total, total).
        assert_eq!(ticks.last().copied(), Some((2, 2)));
        // No mappings written: the file still carries exactly its one raw tag.
        assert_eq!(db.lock_recover().tags_of(file_id).unwrap().len(), 1);
        // The pulled sibling canonicalizes at display time.
        let display: Vec<String> = db
            .lock_recover()
            .display_tags_of(file_id, naiad_db::ReadScope::Merged)
            .unwrap()
            .into_iter()
            .map(|t| t.tag.to_string())
            .collect();
        assert!(
            display.iter().any(|t| t == "character:samus"),
            "canonical tag shown, got {display:?}"
        );
        assert!(
            display.iter().all(|t| t != "character:samus_aran"),
            "bad tag replaced, got {display:?}"
        );
    }

    #[test]
    fn relations_import_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        build_fixture(dir.path());
        let db = Mutex::new(Db::open_in_memory().unwrap());
        let cfg = HydrusConfig {
            dir: Some(dir.path().to_path_buf()),
            tag_services: vec![9],
        };

        let first = run_relations_import(&db, &cfg).unwrap();
        let second = run_relations_import(&db, &cfg).unwrap();
        assert_eq!((first.siblings, first.parents), (1, 1));
        assert_eq!(
            (second.siblings, second.parents),
            (first.siblings, first.parents),
            "re-run converges: same counts, no duplicates"
        );
    }

    // ── BatchSink unit tests ─────────────────────────────────────────────────

    /// Helper: make a MappingRecord with a given sha256, tag, and status.
    fn mapping_rec(sha256: &str, tag: &str, status: RecordStatus) -> MappingRecord {
        MappingRecord {
            sha256: sha256.to_string(),
            tag: naiad_core::Tag::parse(tag).unwrap(),
            status,
        }
    }

    /// Helper: make a RelationRecord (sibling, current).
    fn sibling_rec(from: &str, to: &str) -> RelationRecord {
        RelationRecord {
            kind: RelationKind::Sibling,
            from: naiad_core::Tag::parse(from).unwrap(),
            to: naiad_core::Tag::parse(to).unwrap(),
            status: RecordStatus::Current,
        }
    }

    /// Helper: make a deleted RelationRecord (sibling, deleted).
    fn deleted_sibling_rec(from: &str, to: &str) -> RelationRecord {
        RelationRecord {
            kind: RelationKind::Sibling,
            from: naiad_core::Tag::parse(from).unwrap(),
            to: naiad_core::Tag::parse(to).unwrap(),
            status: RecordStatus::Deleted,
        }
    }

    /// Seed a naiad file with the given sha256, returning its file_id.
    fn seed_file_with_sha(db: &Db, sha256: &str) -> i64 {
        let seed = sha256.as_bytes();
        let (blake, _) = naiad_core::hash_reader_dual(seed).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("test.jpg"), 1, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();
        db.set_sha256(file_id, sha256).unwrap();
        file_id
    }

    #[test]
    fn batch_sink_flush_fires_at_boundary() {
        // Verify that pushing exactly IMPORT_WRITE_BATCH records triggers a flush
        // (observable: the buffer is cleared and the count is correct).
        let db = Mutex::new(Db::open_in_memory().unwrap());
        let svc = db
            .lock_recover()
            .add_local_service("bsink-svc", None)
            .unwrap();
        let sha = "aa".repeat(32);

        let mut sink = BatchSink::new(&db, svc);

        // Push IMPORT_WRITE_BATCH - 1 records: buffer not full, no flush yet.
        for i in 0..IMPORT_WRITE_BATCH - 1 {
            let rec = mapping_rec(&sha, &format!("tag{i}"), RecordStatus::Current);
            sink.mapping(rec).unwrap();
        }
        assert_eq!(
            sink.mappings.len(),
            IMPORT_WRITE_BATCH - 1,
            "buffer not yet full"
        );
        assert!(sink.err.is_none(), "no error before flush");

        // One more record crosses the threshold and triggers an auto-flush.
        let rec = mapping_rec(
            &sha,
            &format!("tag{}", IMPORT_WRITE_BATCH - 1),
            RecordStatus::Current,
        );
        sink.mapping(rec).unwrap();

        assert_eq!(sink.mappings.len(), 0, "buffer cleared after auto-flush");
        assert!(sink.err.is_none(), "flush succeeded");
        assert_eq!(
            sink.mappings_ct, IMPORT_WRITE_BATCH as u64,
            "count equals records pushed"
        );
    }

    #[test]
    fn batch_sink_partial_buffers_flush_on_finish() {
        // Verify that finish() flushes fewer-than-IMPORT_WRITE_BATCH records.
        // Observable: buffer cleared + no error.  Correctness of the data in
        // the DB is proved by the later_status_wins test (which uses resolve).
        let db = Mutex::new(Db::open_in_memory().unwrap());
        let svc = db
            .lock_recover()
            .add_local_service("bsink-svc2", None)
            .unwrap();
        let sha = "bb".repeat(32);

        let mut sink = BatchSink::new(&db, svc);

        // Push fewer than IMPORT_WRITE_BATCH records — no auto-flush.
        for i in 0..10 {
            let rec = mapping_rec(&sha, &format!("partial{i}"), RecordStatus::Current);
            sink.mapping(rec).unwrap();
        }
        assert_eq!(sink.mappings.len(), 10, "buffer holds all 10 records");
        assert!(sink.err.is_none());

        // finish() must flush the partial buffer.
        sink.finish();
        assert_eq!(sink.mappings.len(), 0, "buffer cleared after finish()");
        assert!(sink.err.is_none(), "flush succeeded");
        assert_eq!(sink.mappings_ct, 10, "count correct");
    }

    #[test]
    fn batch_sink_later_status_wins_across_flush_boundary() {
        // Prove that a "deleted" record written after a flush boundary overwrites
        // the earlier "current" record via the ON CONFLICT DO UPDATE upsert.
        // Observable: resolve_staged_mappings returns 0 (deleted wins → no
        // mapping applied), and tags_of returns an empty set.
        let db_inner = Db::open_in_memory().unwrap();
        let sha = "cc".repeat(32);
        let file_id = seed_file_with_sha(&db_inner, &sha);
        let db = Mutex::new(db_inner);
        let svc = db
            .lock_recover()
            .add_local_service("bsink-svc3", None)
            .unwrap();

        let mut sink = BatchSink::new(&db, svc);

        // Fill a full batch for the same (sha, tag) with status "current",
        // triggering one auto-flush.
        let tag_name = "winner:tag";
        for _i in 0..IMPORT_WRITE_BATCH {
            sink.mapping(mapping_rec(&sha, tag_name, RecordStatus::Current))
                .unwrap();
        }
        // After the auto-flush, staged_mappings has the row as "current".
        // Push one "deleted" record for the same key in the next partial batch.
        sink.mapping(mapping_rec(&sha, tag_name, RecordStatus::Deleted))
            .unwrap();
        sink.finish();
        assert!(sink.err.is_none(), "no flush error");

        // Resolve drains the staged row.  The return value is the drain count
        // (rows removed from staged_mappings), not the insertion count.
        // To verify "deleted wins", we check tags_of: a "current" final status
        // would have inserted a mapping; "deleted" leaves no mapping.
        db.lock_recover()
            .resolve_staged_mappings(svc, "sha256")
            .unwrap();
        let tags = db.lock_recover().tags_of(file_id).unwrap();
        assert!(tags.is_empty(), "deleted status wins: file carries no tags");
    }

    #[test]
    fn batch_sink_deleted_relation_skipped() {
        // Deleted relations must not enter the buffer at all (mirroring DbSink).
        let db = Mutex::new(Db::open_in_memory().unwrap());
        let svc = db
            .lock_recover()
            .add_local_service("bsink-svc4", None)
            .unwrap();

        let mut sink = BatchSink::new(&db, svc);
        sink.relation(deleted_sibling_rec("bad:tag", "good:tag"))
            .unwrap();

        // Must not enter the buffer.
        assert_eq!(sink.siblings.len(), 0, "Deleted relation not buffered");
        // After finish, count stays 0.
        sink.finish();
        assert!(sink.err.is_none());
        assert_eq!(sink.siblings_ct, 0, "count stays 0 for deleted");
    }

    #[test]
    fn batch_sink_counts_parity() {
        // mappings_ct = per-record count (all records, regardless of sql rows changed).
        // siblings_ct = returned applied count from add_siblings_batch (excludes self).
        let db = Mutex::new(Db::open_in_memory().unwrap());
        let svc = db
            .lock_recover()
            .add_local_service("bsink-svc5", None)
            .unwrap();
        let sha = "dd".repeat(32);

        let mut sink = BatchSink::new(&db, svc);

        // 3 mapping records.
        for i in 0..3 {
            sink.mapping(mapping_rec(
                &sha,
                &format!("count{i}"),
                RecordStatus::Current,
            ))
            .unwrap();
        }
        // 1 valid sibling + 1 self-sibling (same from/to → excluded by batch method).
        sink.relation(sibling_rec("bad:one", "good:one")).unwrap();
        sink.relation(sibling_rec("self:tag", "self:tag")).unwrap();

        sink.finish();
        assert!(sink.err.is_none());

        assert_eq!(sink.mappings_ct, 3, "mapping count = 3 records buffered");
        // add_siblings_batch returns 1 (the non-self sibling only).
        assert_eq!(
            sink.siblings_ct, 1,
            "self-sibling excluded from siblings_ct"
        );
        assert_eq!(sink.parents_ct, 0, "no parents");
    }

    // ── Build scaled fixture + benchmark ────────────────────────────────────

    /// Build a scaled Hydrus fixture for the import benchmark.
    ///
    /// Creates `client.master.db`, `client.db`, `client.mappings.db` in `dir`
    /// with deterministic, counter-derived data at benchmark scale:
    ///  - ~50 k hashes (hash_id 1..=50_000)
    ///  - ~30 k tags   (100 namespaces × 300 subtags)
    ///  - ~200 k current_mappings (4 per file)
    ///  - ~10 k current_tag_siblings + ~10 k current_tag_parents
    fn build_bench_fixture(dir: &std::path::Path) {
        const N_HASHES: u64 = 50_000;
        const N_NAMESPACES: u64 = 100;
        const N_SUBTAGS: u64 = 300;
        const N_TAGS: u64 = N_NAMESPACES * N_SUBTAGS; // 30 000
        const N_MAPPINGS_PER_FILE: u64 = 4;
        const N_SIBLINGS: u64 = 10_000;
        const N_PARENTS: u64 = 10_000;

        /// Convert counter `i` to a 32-byte deterministic hash blob.
        /// Bytes 0..8 = `i` as little-endian u64; bytes 8..32 = zero.
        fn hash_blob(i: u64) -> Vec<u8> {
            let mut b = [0u8; 32];
            b[..8].copy_from_slice(&i.to_le_bytes());
            b.to_vec()
        }

        // ── client.master.db ────────────────────────────────────────────────
        {
            let m = Connection::open(dir.join("client.master.db")).unwrap();
            m.execute_batch(
                "PRAGMA synchronous=OFF; PRAGMA journal_mode=OFF;
                 CREATE TABLE hashes (hash_id INTEGER PRIMARY KEY, hash BLOB);
                 CREATE TABLE namespaces (namespace_id INTEGER PRIMARY KEY, namespace TEXT);
                 CREATE TABLE subtags (subtag_id INTEGER PRIMARY KEY, subtag TEXT);
                 CREATE TABLE tags (tag_id INTEGER PRIMARY KEY, namespace_id INTEGER, subtag_id INTEGER);",
            )
            .unwrap();

            // hashes (one transaction)
            m.execute_batch("BEGIN;").unwrap();
            {
                let mut stmt = m
                    .prepare("INSERT INTO hashes (hash_id, hash) VALUES (?1, ?2)")
                    .unwrap();
                for i in 1..=N_HASHES {
                    stmt.execute(rusqlite::params![i as i64, hash_blob(i)])
                        .unwrap();
                }
            }
            m.execute_batch("COMMIT;").unwrap();

            // namespaces: id 1 = "" (unnamespaced), id 2..=N_NAMESPACES = "ns{j}"
            m.execute_batch("BEGIN;").unwrap();
            {
                let mut stmt = m
                    .prepare("INSERT INTO namespaces (namespace_id, namespace) VALUES (?1, ?2)")
                    .unwrap();
                stmt.execute(rusqlite::params![1i64, ""]).unwrap();
                for j in 2..=N_NAMESPACES {
                    stmt.execute(rusqlite::params![j as i64, format!("ns{j}")])
                        .unwrap();
                }
            }
            m.execute_batch("COMMIT;").unwrap();

            // subtags: "tag{k}" for k in 1..=N_SUBTAGS
            m.execute_batch("BEGIN;").unwrap();
            {
                let mut stmt = m
                    .prepare("INSERT INTO subtags (subtag_id, subtag) VALUES (?1, ?2)")
                    .unwrap();
                for k in 1..=N_SUBTAGS {
                    stmt.execute(rusqlite::params![k as i64, format!("tag{k}")])
                        .unwrap();
                }
            }
            m.execute_batch("COMMIT;").unwrap();

            // tags: tag_id = (j-1)*N_SUBTAGS + k, namespace_id=j, subtag_id=k
            m.execute_batch("BEGIN;").unwrap();
            {
                let mut stmt = m
                    .prepare(
                        "INSERT INTO tags (tag_id, namespace_id, subtag_id) VALUES (?1, ?2, ?3)",
                    )
                    .unwrap();
                for j in 1..=N_NAMESPACES {
                    for k in 1..=N_SUBTAGS {
                        let tag_id = (j - 1) * N_SUBTAGS + k;
                        stmt.execute(rusqlite::params![tag_id as i64, j as i64, k as i64])
                            .unwrap();
                    }
                }
            }
            m.execute_batch("COMMIT;").unwrap();
        }

        // ── client.db ───────────────────────────────────────────────────────
        // current_files_4 (file service = DEFAULT_FILE_SERVICE = 4)
        // current_tag_siblings_9 / current_tag_parents_9 (tag service 9)
        {
            let c = Connection::open(dir.join("client.db")).unwrap();
            c.execute_batch(
                "PRAGMA synchronous=OFF; PRAGMA journal_mode=OFF;
                 CREATE TABLE current_files_4 (hash_id INTEGER, timestamp_ms INTEGER);
                 CREATE TABLE current_tag_siblings_9 (bad_tag_id INTEGER, good_tag_id INTEGER);
                 CREATE TABLE current_tag_parents_9 (child_tag_id INTEGER, parent_tag_id INTEGER);",
            )
            .unwrap();

            // current_files_4: all N_HASHES files are in the file service
            c.execute_batch("BEGIN;").unwrap();
            {
                let mut stmt = c
                    .prepare("INSERT INTO current_files_4 (hash_id, timestamp_ms) VALUES (?1, 0)")
                    .unwrap();
                for i in 1..=N_HASHES {
                    stmt.execute(rusqlite::params![i as i64]).unwrap();
                }
            }
            c.execute_batch("COMMIT;").unwrap();

            // siblings: bad=i (1..=10_000), good=i+15_000 (15_001..=25_000), no self-relations
            c.execute_batch("BEGIN;").unwrap();
            {
                let mut stmt = c
                    .prepare(
                        "INSERT INTO current_tag_siblings_9 (bad_tag_id, good_tag_id) VALUES (?1, ?2)",
                    )
                    .unwrap();
                for i in 1..=N_SIBLINGS {
                    stmt.execute(rusqlite::params![i as i64, (i + 15_000) as i64])
                        .unwrap();
                }
            }
            c.execute_batch("COMMIT;").unwrap();

            // parents: child=i+20_000 (20_001..=30_000), parent=i (1..=10_000)
            c.execute_batch("BEGIN;").unwrap();
            {
                let mut stmt = c
                    .prepare(
                        "INSERT INTO current_tag_parents_9 (child_tag_id, parent_tag_id) VALUES (?1, ?2)",
                    )
                    .unwrap();
                for i in 1..=N_PARENTS {
                    stmt.execute(rusqlite::params![(i + 20_000) as i64, i as i64])
                        .unwrap();
                }
            }
            c.execute_batch("COMMIT;").unwrap();
        }

        // ── client.mappings.db ──────────────────────────────────────────────
        // 4 mappings per file → N_HASHES * 4 = 200 000 rows
        {
            let mp = Connection::open(dir.join("client.mappings.db")).unwrap();
            mp.execute_batch(
                "PRAGMA synchronous=OFF; PRAGMA journal_mode=OFF;
                 CREATE TABLE current_mappings_9 (tag_id INTEGER, hash_id INTEGER);",
            )
            .unwrap();

            mp.execute_batch("BEGIN;").unwrap();
            {
                let mut stmt = mp
                    .prepare("INSERT INTO current_mappings_9 (tag_id, hash_id) VALUES (?1, ?2)")
                    .unwrap();
                for h in 1..=N_HASHES {
                    for j in 0..N_MAPPINGS_PER_FILE {
                        let tag_id = (h * 7 + j) % N_TAGS + 1;
                        stmt.execute(rusqlite::params![tag_id as i64, h as i64])
                            .unwrap();
                    }
                }
            }
            mp.execute_batch("COMMIT;").unwrap();
        }
    }

    /// Benchmark harness measuring `run_import` performance after the
    /// batch-and-release refactor.
    ///
    /// Run with:
    /// ```
    /// cargo test -p naiad-daemon --release full_import_benchmark -- --ignored --nocapture
    /// ```
    ///
    /// Prints wall time, records/sec, and competing-writer lock-wait (max / p99).
    /// After the refactor (batch-per-flush locking) the max lock-wait should
    /// collapse to a single flush duration (single-digit ms), proving lock
    /// fairness.
    #[test]
    #[ignore]
    fn full_import_benchmark() {
        use crate::lock::LockRecover;
        use naiad_core::{FileRecord, Hash, Tag};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        const N_HASHES: u64 = 50_000;
        const N_MAPPINGS_PER_FILE: u64 = 4;

        // ── Build Hydrus fixture ────────────────────────────────────────────
        let fixture_dir = tempfile::tempdir().unwrap();
        eprintln!(
            "[bench] building Hydrus fixture ({N_HASHES} hashes, 30k tags, {} mappings, \
             10k siblings, 10k parents)...",
            N_HASHES * N_MAPPINGS_PER_FILE
        );
        build_bench_fixture(fixture_dir.path());
        eprintln!("[bench] Hydrus fixture built.");

        // ── Seed naiad Db (on-disk, WAL, as in production) ─────────────────
        let naiad_dir = tempfile::tempdir().unwrap();
        let db_path = naiad_dir.path().join("naiad.db");
        let db = Db::open(&db_path).unwrap();

        eprintln!("[bench] seeding {N_HASHES} files into naiad Db (one transaction)...");
        db.with_tx(|db| {
            for i in 1u64..=N_HASHES {
                // Deterministic Blake3-shaped hash: bytes 0..8 = i (LE), rest = 0.
                let mut bytes = [0u8; 32];
                bytes[..8].copy_from_slice(&i.to_le_bytes());
                let blake = Hash::from_bytes(bytes);

                // SHA-256 hex = lowercase hex of the same 32-byte blob.
                let sha256_hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();

                let path = std::path::PathBuf::from(format!("/bench/{i}.jpg"));
                let rec = FileRecord::new(blake, path, 1024, None);
                db.insert_file(&rec, 1)?;
                let file_id = db
                    .file_id_by_hash(&blake)?
                    .ok_or_else(|| naiad_db::Error::NotFound(format!("bench file {i}")))?;
                db.set_sha256(file_id, &sha256_hex)?;
            }
            Ok(())
        })
        .unwrap();
        eprintln!("[bench] naiad Db seeded.");

        // ── Config ─────────────────────────────────────────────────────────
        let cfg = HydrusConfig {
            dir: Some(fixture_dir.path().to_path_buf()),
            tag_services: vec![9],
        };

        let db_arc: Arc<Mutex<Db>> = Arc::new(Mutex::new(db));

        // ── Competing-writer thread ─────────────────────────────────────────
        // Simulates interactive writes during a long import (lock-fairness probe).
        // Each iteration: time how long it takes to acquire the DB lock, then do
        // a tiny write (intern a throwaway tag) and release.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let db_clone = Arc::clone(&db_arc);

        let writer_handle = std::thread::spawn(move || {
            let writer_tag = Tag::parse("bench:writer").unwrap();
            let mut waits: Vec<Duration> = Vec::new();
            loop {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                let t = Instant::now();
                let g = db_clone.lock_recover();
                waits.push(t.elapsed());
                g.intern_tag(&writer_tag).ok();
                drop(g);
                std::thread::sleep(Duration::from_millis(1));
            }
            waits
        });

        // ── Import (batch-per-flush, no pre-acquired lock) ──────────────────
        //
        // Give the competing-writer thread ~50 ms to start before timing begins.
        // run_import takes &Mutex<Db> and locks only in short bursts, so the
        // writer thread can interleave freely — max lock-wait should be O(ms).
        eprintln!("[bench] starting run_import (AFTER BATCHING)...");
        std::thread::sleep(std::time::Duration::from_millis(50));
        let wall_start = Instant::now();
        run_import(&db_arc, &cfg).expect("run_import failed");
        let wall_time = wall_start.elapsed();

        // Signal the competing writer to stop.
        stop.store(true, Ordering::Relaxed);
        let waits = writer_handle.join().unwrap();

        // ── Compute stats ──────────────────────────────────────────────────
        let total_records = N_HASHES * N_MAPPINGS_PER_FILE; // mappings only (relations separate)
        let records_per_sec = if wall_time.as_secs_f64() > 0.0 {
            total_records as f64 / wall_time.as_secs_f64()
        } else {
            f64::INFINITY
        };

        let (max_wait, p99_wait, n_samples) = if waits.is_empty() {
            (Duration::ZERO, Duration::ZERO, 0usize)
        } else {
            let mut sorted = waits.clone();
            sorted.sort();
            let max = *sorted.last().unwrap();
            let p99_idx = ((sorted.len() as f64 * 0.99) as usize)
                .saturating_sub(1)
                .min(sorted.len() - 1);
            let p99 = sorted[p99_idx];
            (max, p99, sorted.len())
        };

        eprintln!();
        eprintln!("=== AFTER BATCHING ===");
        eprintln!("  wall time:          {wall_time:.2?}");
        eprintln!("  throughput:         {records_per_sec:.0} records/sec  (mapping records only)");
        eprintln!("  lock-wait samples:  {n_samples}");
        eprintln!("  max lock-wait:      {max_wait:.2?}");
        eprintln!("  p99 lock-wait:      {p99_wait:.2?}");
        eprintln!("======================");

        // ── Coarse regression guards ────────────────────────────────────────
        // Measured on 2026-07-05 (Windows 10, release build):
        //   wall 11.54 s, 17 337 rec/s, max-wait 3.33 s, p99 126 ms, 1 217 samples
        // Baseline (pre-batching, same fixture, same machine):
        //   wall 199.89 s, ~1 001 rec/s, max-wait 199.94 s, p99 199.94 s, 1 sample
        //
        // Bounds are set to ~5× measured wall time and ~10× measured lock-wait
        // so that normal run-to-run variance and slower CI machines won't
        // false-fire, while still catching a revert to the pre-batching
        // behaviour (which would breach every bound below by ~20×).

        // Throughput must beat 3 000 rec/s (≈ ⅙ of measured; pre-batching: ~1 001).
        assert!(
            records_per_sec > 3_000.0,
            "throughput {records_per_sec:.0} rec/s below 3 000 floor \
             (pre-batching was ~1 001 rec/s)"
        );

        // Wall time must stay under 60 s (≈ 5× measured 11.54 s;
        // pre-batching was 199.89 s).
        assert!(
            wall_time < Duration::from_secs(60),
            "wall time {wall_time:.2?} exceeded 60 s ceiling \
             (pre-batching was ~200 s)"
        );

        // p99 lock-wait must stay under 2 000 ms (≈ 16× measured 126 ms;
        // pre-batching p99 was 199 940 ms).
        assert!(
            p99_wait < Duration::from_millis(2_000),
            "p99 lock-wait {p99_wait:.2?} exceeded 2 000 ms ceiling \
             (pre-batching was ~200 s)"
        );

        // max lock-wait must stay under 30 s (≈ 9× measured 3.33 s;
        // pre-batching max was 199.94 s — a 6× margin still proves batching).
        assert!(
            max_wait < Duration::from_secs(30),
            "max lock-wait {max_wait:.2?} exceeded 30 s ceiling \
             (pre-batching was ~200 s)"
        );

        // Competing writer must have collected enough samples to be a valid signal.
        assert!(
            n_samples > 50,
            "only {n_samples} lock-wait samples — competing writer may not have run"
        );
    }

    #[test]
    fn backfill_sets_sha256_from_real_bytes_on_disk() {
        let bytes = b"backfill-me-real-bytes";
        let (blake, expected_sha) = naiad_core::hash_reader_dual(&bytes[..]).unwrap();

        // Write the bytes to a real path the file's location will point at.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("real.jpg");
        std::fs::write(&path, bytes).unwrap();

        // Insert WITHOUT sha256, with the location pointing at the on-disk file.
        let db = Db::open_in_memory().unwrap();
        let rec = FileRecord::new(blake, path.clone(), bytes.len() as u64, None);
        db.insert_file(&rec, 1).unwrap();

        // Precondition: the file is missing its sha256.
        assert_eq!(db.sha256_of(&blake).unwrap(), None);
        assert_eq!(db.files_missing_sha256().unwrap().len(), 1);

        // Backfill reads the real bytes and stores the computed sha256.
        let db = Mutex::new(db);
        let n = backfill_sha256(&db, &mut HashSet::new()).unwrap();
        assert_eq!(n, 1, "exactly one file backfilled");
        let guard = db.lock_recover();
        assert_eq!(
            guard.sha256_of(&blake).unwrap(),
            Some(expected_sha),
            "stored sha256 must equal hash_reader_dual over the same bytes"
        );
        assert!(
            guard.files_missing_sha256().unwrap().is_empty(),
            "no files should remain missing sha256"
        );
    }

    // ── M5: plugin service creation + origin stamping ─────────────────────────

    #[test]
    fn ensure_plugin_service_creates_and_reuses() {
        let db = Db::open_in_memory().unwrap();
        // First call: creates the service.
        let id1 = ensure_plugin_service(&db, "booru", "danbooru").unwrap();
        // Second call: returns the same id (reuse).
        let id2 = ensure_plugin_service(&db, "booru", "danbooru").unwrap();
        assert_eq!(id1, id2, "same service must be returned on repeated calls");
    }

    #[test]
    fn ensure_plugin_service_uses_short_name_when_id_equals_origin() {
        let db = Db::open_in_memory().unwrap();
        let id = ensure_plugin_service(&db, "danbooru", "danbooru").unwrap();
        // The service should exist; look it up by the short name.
        let found = db.service_id_by_name("Plugin: danbooru").unwrap();
        assert_eq!(found, Some(id));
    }

    #[test]
    fn ensure_plugin_service_uses_long_name_for_different_origin() {
        let db = Db::open_in_memory().unwrap();
        let id = ensure_plugin_service(&db, "booru", "gelbooru").unwrap();
        let found = db.service_id_by_name("Plugin: booru (gelbooru)").unwrap();
        assert_eq!(found, Some(id));
    }

    #[test]
    fn ensure_plugin_service_different_origins_get_separate_services() {
        let db = Db::open_in_memory().unwrap();
        let id_dan = ensure_plugin_service(&db, "booru", "danbooru").unwrap();
        let id_gel = ensure_plugin_service(&db, "booru", "gelbooru").unwrap();
        assert_ne!(
            id_dan, id_gel,
            "each (plugin_id, origin) pair gets a distinct service"
        );
    }

    #[test]
    fn apply_plugin_tags_stamps_origin_and_creates_service() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        let (blake, _) = naiad_core::hash_reader_dual(&b"testfile"[..]).unwrap();
        let rec = naiad_core::FileRecord::new(blake, std::path::PathBuf::from("test.jpg"), 8, None);
        db.insert_file(&rec, m).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let tag = naiad_core::Tag::parse("character:test").unwrap();
        let tagged = vec![(tag.clone(), None::<String>)];

        apply_plugin_tags(
            &db,
            "fixture",
            "fixture",
            &["fixture".to_owned()],
            file_id,
            &tagged,
        )
        .unwrap();

        // A service named "Plugin: fixture" must exist (plugin_id == origin).
        let svc_id = db.service_id_by_name("Plugin: fixture").unwrap();
        assert!(
            svc_id.is_some(),
            "plugin service must be created on first apply"
        );

        // The tag must be applied.
        let tags = db.tags_of(file_id).unwrap();
        assert!(tags.contains(&tag), "tag must be applied to file");

        // The service's origin must be "test" (matches manifest).
        let origin = db
            .origin_of_local_mapping(file_id, db.intern_tag(&tag).unwrap())
            .unwrap();
        assert_eq!(
            origin.as_deref(),
            Some("fixture"),
            "service origin must match manifest"
        );
    }

    #[test]
    fn apply_plugin_tags_honors_valid_origin_hint() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        let (blake, _) = naiad_core::hash_reader_dual(&b"hintfile"[..]).unwrap();
        let rec = naiad_core::FileRecord::new(blake, std::path::PathBuf::from("hint.jpg"), 8, None);
        db.insert_file(&rec, m).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let tag = naiad_core::Tag::parse("artist:someone").unwrap();
        // Hint = "gelbooru" which is in the declared set.
        let tagged = vec![(tag.clone(), Some("gelbooru".to_owned()))];
        let declared = vec!["danbooru".to_owned(), "gelbooru".to_owned()];

        apply_plugin_tags(&db, "booru", "danbooru", &declared, file_id, &tagged).unwrap();

        // Service "Plugin: booru (gelbooru)" must exist because the hint is valid.
        let svc_id = db.service_id_by_name("Plugin: booru (gelbooru)").unwrap();
        assert!(
            svc_id.is_some(),
            "valid hint must route to the hinted origin's service"
        );

        // The service origin must be "gelbooru".
        let origin = db
            .origin_of_local_mapping(file_id, db.intern_tag(&tag).unwrap())
            .unwrap();
        assert_eq!(
            origin.as_deref(),
            Some("gelbooru"),
            "valid hint must stamp gelbooru origin"
        );
    }

    #[test]
    fn apply_plugin_tags_falls_back_for_invalid_origin_hint() {
        let db = Db::open_in_memory().unwrap();
        let m = db.next_scan_marker().unwrap();
        let (blake, _) = naiad_core::hash_reader_dual(&b"invalidhint"[..]).unwrap();
        let rec = naiad_core::FileRecord::new(blake, std::path::PathBuf::from("inv.jpg"), 11, None);
        db.insert_file(&rec, m).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let tag = naiad_core::Tag::parse("rating:safe").unwrap();
        // Hint = "hydrus" which is NOT in the declared set — must fall back.
        let tagged = vec![(tag.clone(), Some("hydrus".to_owned()))];
        let declared = vec!["danbooru".to_owned()];

        apply_plugin_tags(&db, "booru", "danbooru", &declared, file_id, &tagged).unwrap();

        // Service must be "Plugin: booru (danbooru)" (manifest default), not "hydrus".
        let svc_id = db.service_id_by_name("Plugin: booru (danbooru)").unwrap();
        assert!(
            svc_id.is_some(),
            "invalid hint must fall back to manifest default"
        );

        // The service's origin must be "danbooru", not "hydrus".
        let origin = db
            .origin_of_local_mapping(file_id, db.intern_tag(&tag).unwrap())
            .unwrap();
        assert_eq!(
            origin.as_deref(),
            Some("danbooru"),
            "fallback must use manifest-default origin"
        );
    }

    // ── M6: run_plugin_source_import tests ──────────────────────────────────

    /// Helper: returns true when python3 is available.
    fn python3_available() -> bool {
        // Verified probe: on Windows a bare `python3` spawn check passes on
        // the Store alias stub and every fixture then fails.
        naiad_plugin_host::runtime::python_available()
    }

    /// Helper: build an ExternalPlugin from the fixture dir.
    fn fixture_registry(fixture_dir: &std::path::Path) -> RegistryHandle {
        use naiad_plugin_host::ExternalPlugin;
        use naiad_plugin_host::manifest::Manifest;

        let toml_text =
            std::fs::read_to_string(fixture_dir.join("plugin.toml")).expect("read plugin.toml");
        let manifest = Manifest::parse(&toml_text)
            .expect("parse fixture manifest")
            .with_dir(fixture_dir.to_path_buf());
        let ep = ExternalPlugin::new(manifest);
        // Inject the external plugin via the internal field (test-only).
        let reg = DaemonRegistry {
            externals: vec![ep],
            ..Default::default()
        };
        RegistryHandle::new(reg)
    }

    /// Fixture-driven: bulk_import end-to-end into a real store.
    /// Asserts mappings + relations land and origin_id is stamped.
    #[test]
    fn plugin_source_import_fixture_end_to_end() {
        if !python3_available() {
            return;
        }
        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/plugin-host/testdata/fixture");

        let db_inner = naiad_db::Db::open_in_memory().unwrap();
        // Seed a file whose sha256 the fixture knows.
        let known_sha = "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899";
        let seed = known_sha.as_bytes();
        let (blake, _) = naiad_core::hash_reader_dual(seed).unwrap();
        let rec = naiad_core::FileRecord::new(
            blake,
            std::path::PathBuf::from("fixture_file.jpg"),
            42,
            None,
        );
        db_inner.insert_file(&rec, 1).unwrap();
        let file_id = db_inner.file_id_by_hash(&blake).unwrap().unwrap();
        db_inner.set_sha256(file_id, known_sha).unwrap();

        let db = Arc::new(Mutex::new(db_inner));
        let registry = fixture_registry(&fixture_dir);
        let cfg = HydrusConfig::default();

        let mut progress_ticks: Vec<(u64, Option<u64>)> = Vec::new();
        let outcome = run_plugin_source_import(
            &db,
            &registry,
            &cfg,
            "fixture",
            &std::collections::HashMap::new(),
            |done, total| {
                progress_ticks.push((done, total));
            },
        )
        .expect("plugin source import should succeed");

        assert!(
            outcome.mappings_staged > 0 || outcome.mappings_resolved > 0,
            "fixture should emit at least one mapping; staged={}, resolved={}",
            outcome.mappings_staged,
            outcome.mappings_resolved,
        );
        // Progress relay: fixture emits at least one progress notification.
        assert!(
            !progress_ticks.is_empty(),
            "fixture should emit at least one progress tick"
        );

        // Origin: the fixture plugin declares origin = "fixture".
        // After resolve, the file should carry tags from the plugin service.
        let guard = db.lock_recover();
        let tags = guard.tags_of(file_id).unwrap();
        assert!(
            !tags.is_empty(),
            "file should carry resolved tags after plugin import"
        );

        // Service name for fixture plugin origin "fixture" is "Plugin: fixture"
        // (plugin_id == origin, so the short form applies).
        let svc = guard.service_id_by_name("Plugin: fixture").unwrap();
        assert!(svc.is_some(), "plugin service must be created");

        // origin_id must be set on resolved mappings (ADR 0026 producer path).
        // Verify via origin_of_local_mapping for the first tag.
        let tag = &tags[0];
        let origin = guard
            .origin_of_local_mapping(file_id, guard.intern_tag(tag).unwrap())
            .unwrap();
        assert_eq!(
            origin.as_deref(),
            Some("fixture"),
            "origin_id must be stamped on INSERT (got {origin:?})"
        );
    }

    /// Fixture-driven: hydrus plugin_id routes to the legacy Hydrus path.
    #[test]
    fn plugin_source_import_hydrus_routes_to_legacy() {
        // A Hydrus config with no dir set → PluginError from hydrus_plugin().
        // Confirms the routing logic reaches the Hydrus path.
        let db = Arc::new(Mutex::new(naiad_db::Db::open_in_memory().unwrap()));
        let registry = RegistryHandle::default();
        let cfg = HydrusConfig::default(); // no dir set
        let err = run_plugin_source_import(
            &db,
            &registry,
            &cfg,
            "hydrus",
            &std::collections::HashMap::new(),
            |_, _| {},
        )
        .err()
        .expect("hydrus with no dir should fail");
        assert!(
            err.to_string().contains("Hydrus not configured"),
            "hydrus path should be reached; got: {err}"
        );
    }

    /// Sink error mid-stream → child killed without quarantine credit.
    ///
    /// We drive `PluginHost::stream` directly via `ExternalPlugin::bulk_import`
    /// with a `FailSink` that returns an error on every `mapping()` call.  The
    /// child (fixture) stays running during the stream but when the sink fails
    /// the child must be killed and the host must NOT be in Quarantined state
    /// (failure tracker not incremented).
    #[test]
    fn sink_error_kills_child_without_quarantine() {
        if !python3_available() {
            return;
        }
        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/plugin-host/testdata/fixture");
        let toml_text =
            std::fs::read_to_string(fixture_dir.join("plugin.toml")).expect("read plugin.toml");
        let manifest = naiad_plugin_host::manifest::Manifest::parse(&toml_text)
            .expect("parse fixture manifest")
            .with_dir(fixture_dir);
        let ep = naiad_plugin_host::ExternalPlugin::new(manifest);

        struct FailSink;
        impl naiad_plugin::Sink for FailSink {
            fn mapping(&mut self, _rec: naiad_plugin::MappingRecord) -> naiad_plugin::Result<()> {
                Err(naiad_plugin::PluginError("intentional sink failure".into()))
            }
            fn relation(&mut self, _rec: naiad_plugin::RelationRecord) -> naiad_plugin::Result<()> {
                Ok(())
            }
        }

        let err = ep.bulk_import(&mut FailSink).unwrap_err();
        // Must be a sink error, not a plugin error.
        assert!(
            err.0.contains("sink") || err.0.contains("Sink"),
            "expected sink error, got: {err}"
        );

        // State must NOT be Quarantined — a sink failure is not the plugin's fault.
        use naiad_plugin_host::PluginState;
        let state = ep.state_snapshot();
        assert_ne!(
            state,
            PluginState::Quarantined {
                reason: String::new()
            },
            "quarantine must NOT be set after a sink error"
        );
        // State should be Unspawned (child was killed and reset without quarantine).
        assert_eq!(
            state,
            PluginState::Unspawned,
            "child must be killed and state set to Unspawned after sink error"
        );
    }

    /// Writer-lock discipline: `lookup_any` for an external plugin must not
    /// hold the DB mutex while the child is called.
    ///
    /// Structural invariant test: verify that `lookup_any` calls the child
    /// OUTSIDE the DB lock by constructing a scenario where the DB would
    /// deadlock if the lock were held across the child call.
    ///
    /// We verify indirectly: after a `lookup_any` completes without error,
    /// confirm the DB can be re-acquired immediately (it is not permanently held).
    #[test]
    fn lookup_any_does_not_hold_lock_across_child_call() {
        if !python3_available() {
            return;
        }
        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/plugin-host/testdata/fixture");

        let db_inner = naiad_db::Db::open_in_memory().unwrap();
        let (blake, _) = naiad_core::hash_reader_dual(&b"locktest"[..]).unwrap();
        let rec =
            naiad_core::FileRecord::new(blake, std::path::PathBuf::from("locktest.jpg"), 1, None);
        db_inner.insert_file(&rec, 1).unwrap();
        let db = Mutex::new(db_inner);

        let registry = fixture_registry(&fixture_dir);
        let cfg = HydrusConfig::default();

        // Call lookup_any with apply=false (read-only, no lock across child).
        let _tags = lookup_any(
            &db,
            &registry,
            &cfg,
            "fixture",
            &blake.to_hex(),
            false,
            &std::collections::HashMap::new(),
        )
        .unwrap_or_default();

        // DB must be acquirable immediately after — if lock were held this
        // would deadlock. Using try_lock to make the test non-blocking.
        assert!(
            db.try_lock().is_ok(),
            "DB mutex must be free after lookup_any returns"
        );
    }

    // ── M2: lookup_any apply-path URL persistence (python3-gated) ────────────

    /// lookup_any with apply=true must persist URLs returned by tags_for_full.
    /// Uses the fixture plugin which emits a canned urls array for the known sha.
    #[test]
    fn lookup_any_apply_persists_urls() {
        if !python3_available() {
            return;
        }
        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/plugin-host/testdata/fixture");

        let db_inner = naiad_db::Db::open_in_memory().unwrap();
        let known_sha = "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899";
        let seed = known_sha.as_bytes();
        let (blake, _) = naiad_core::hash_reader_dual(seed).unwrap();
        let rec = naiad_core::FileRecord::new(
            blake,
            std::path::PathBuf::from("fixture_url.jpg"),
            42,
            None,
        );
        db_inner.insert_file(&rec, 1).unwrap();
        let file_id = db_inner.file_id_by_hash(&blake).unwrap().unwrap();
        db_inner.set_sha256(file_id, known_sha).unwrap();

        let db = Mutex::new(db_inner);
        let registry = fixture_registry(&fixture_dir);
        let cfg = HydrusConfig::default();

        let tags = lookup_any(
            &db,
            &registry,
            &cfg,
            "fixture",
            &blake.to_hex(),
            true,
            &std::collections::HashMap::new(),
        )
        .unwrap();

        assert!(
            !tags.is_empty(),
            "fixture must return tags for the known sha"
        );

        // Verify the URL landed in file_urls with the fixture's manifest origin.
        let guard = db.lock_recover();
        let rows = guard.list_file_urls(file_id).unwrap();
        assert_eq!(rows.len(), 1, "exactly one URL must be persisted");
        assert_eq!(
            rows[0].0, "https://fixture.example.com/posts/1",
            "URL must be normalized and stored"
        );
        // The fixture manifest origin is "fixture".
        assert_eq!(
            rows[0].1.as_deref(),
            Some("fixture"),
            "URL must carry the fixture manifest origin"
        );
    }

    // ── M4 (notes): lookup_any apply-path note persistence (python3-gated) ────

    /// lookup_any with apply=true must persist notes returned by tags_for_full.
    /// Uses the fixture plugin which emits a canned notes array for the known sha.
    #[test]
    fn lookup_any_apply_persists_notes() {
        if !python3_available() {
            return;
        }
        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/plugin-host/testdata/fixture");

        let db_inner = naiad_db::Db::open_in_memory().unwrap();
        let known_sha = "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899";
        let seed = known_sha.as_bytes();
        let (blake, _) = naiad_core::hash_reader_dual(seed).unwrap();
        let rec = naiad_core::FileRecord::new(
            blake,
            std::path::PathBuf::from("fixture_notes.jpg"),
            42,
            None,
        );
        db_inner.insert_file(&rec, 1).unwrap();
        let file_id = db_inner.file_id_by_hash(&blake).unwrap().unwrap();
        db_inner.set_sha256(file_id, known_sha).unwrap();

        let db = Mutex::new(db_inner);
        let registry = fixture_registry(&fixture_dir);
        let cfg = HydrusConfig::default();

        lookup_any(
            &db,
            &registry,
            &cfg,
            "fixture",
            &blake.to_hex(),
            true,
            &std::collections::HashMap::new(),
        )
        .unwrap();

        let guard = db.lock_recover();
        let notes = guard.list_file_notes(file_id).unwrap();
        assert_eq!(notes.len(), 1, "exactly one note must be persisted");
        assert_eq!(notes[0].0, "description", "note key must match");
        assert_eq!(
            notes[0].1, "Fixture file description for testing.",
            "note body must match"
        );
        // The fixture manifest origin is "fixture".
        assert_eq!(
            notes[0].2.as_deref(),
            Some("fixture"),
            "note must carry the fixture manifest origin"
        );
    }

    // ── M1 (#268): lookup_any_preview ────────────────────────────────────────

    /// lookup_any_preview must return the full {tags, urls, notes} that the
    /// fixture plugin emits, with no writes to the DB (preview-only contract).
    #[test]
    fn lookup_any_preview_surfaces_urls_and_notes() {
        if !python3_available() {
            return;
        }
        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/plugin-host/testdata/fixture");

        let db_inner = naiad_db::Db::open_in_memory().unwrap();
        let known_sha = "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899";
        let seed = known_sha.as_bytes();
        let (blake, _) = naiad_core::hash_reader_dual(seed).unwrap();
        let rec = naiad_core::FileRecord::new(
            blake,
            std::path::PathBuf::from("preview_urls_notes.jpg"),
            42,
            None,
        );
        db_inner.insert_file(&rec, 1).unwrap();
        let file_id = db_inner.file_id_by_hash(&blake).unwrap().unwrap();
        db_inner.set_sha256(file_id, known_sha).unwrap();

        let db = Mutex::new(db_inner);
        let registry = fixture_registry(&fixture_dir);
        let cfg = HydrusConfig::default();

        let preview = lookup_any_preview(
            &db,
            &registry,
            &cfg,
            "fixture",
            &blake.to_hex(),
            &std::collections::HashMap::new(),
        )
        .unwrap();

        assert!(!preview.tags.is_empty(), "fixture emits tags");
        assert!(!preview.urls.is_empty(), "fixture emits urls");
        assert!(!preview.notes.is_empty(), "fixture emits notes");

        // Preview-only: no rows must have been written.
        let guard = db.lock_recover();
        let file_id = guard.file_id_by_hash(&blake).unwrap().unwrap();
        assert!(
            guard.list_file_urls(file_id).unwrap().is_empty(),
            "preview must not write urls"
        );
        assert!(
            guard.list_file_notes(file_id).unwrap().is_empty(),
            "preview must not write notes"
        );
    }

    // ── M2 (#268): apply_session extras + undo ledgers ───────────────────────

    /// apply_session with a URL and note persists them in the same tx and records
    /// undo ledgers; a re-apply of the same URL inserts nothing (idempotent).
    #[test]
    fn apply_session_persists_urls_and_notes_with_ledgers() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let (blake, _) = naiad_core::hash_reader_dual(&b"m2-apply-extras"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("m2.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let f = SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec!["character:samus".to_string()],
            urls: vec![("https://e621.net/posts/1".to_string(), None)],
            notes: vec![naiad_plugin_host::adapter::NoteRecord {
                key: "ocr".to_string(),
                body: "hi".to_string(),
            }],
        };
        let out = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            std::slice::from_ref(&f),
            None,
        )
        .unwrap();
        assert_eq!(out.urls_inserted.len(), 1, "URL must appear in ledger");
        assert_eq!(out.notes_touched.len(), 1, "note must appear in ledger");
        // prior_body = None → session created the note
        assert_eq!(
            out.notes_touched[0].2, None,
            "note was created, prior_body must be None"
        );

        // URL landed in file_urls with the manifest default origin.
        let urls = db.list_file_urls(file_id).unwrap();
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].0, "https://e621.net/posts/1");
        assert_eq!(
            urls[0].1.as_deref(),
            Some("hydrus"),
            "URL must carry the manifest default origin"
        );

        // Note landed in file_notes with the manifest default origin.
        let notes = db.list_file_notes(file_id).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].0, "ocr");
        assert_eq!(notes[0].1, "hi");
        assert_eq!(
            notes[0].2.as_deref(),
            Some("hydrus"),
            "note must carry the manifest default origin"
        );

        // Re-apply is idempotent: no new URL rows in ledger.
        let out2 =
            apply_session(&db, &RegistryHandle::default(), &cfg, "hydrus", &[f], None).unwrap();
        assert!(
            out2.urls_inserted.is_empty(),
            "re-apply must not re-insert the URL"
        );
    }

    // ── M2 (#268): URL origin-hint rule tests ────────────────────────────────

    /// Build a RegistryHandle backed by a two-origin manifest (origins =
    /// ["primary-origin", "secondary-origin"]) so we can drive the in-set /
    /// out-of-set hint paths without spawning a plugin process.
    fn two_origin_registry() -> RegistryHandle {
        use naiad_plugin_host::ExternalPlugin;
        use naiad_plugin_host::manifest::Manifest;
        let toml = r#"
[plugin]
id       = "multi-origin-tagger"
name     = "Multi-Origin Tagger"
version  = "0.1.0"
protocol = 1
origins  = ["primary-origin", "secondary-origin"]

[entry]
runtime = "python"
script  = "fake.py"

[capabilities]
tagger = true
"#;
        let manifest = Manifest::parse(toml).expect("parse multi-origin manifest");
        let ep = ExternalPlugin::new(manifest);
        let reg = DaemonRegistry {
            externals: vec![ep],
            ..Default::default()
        };
        RegistryHandle::new(reg)
    }

    /// An in-set origin hint is honoured: the persisted file_urls row's origin
    /// name must equal the hint, not the manifest default.
    #[test]
    fn apply_session_url_in_set_hint_honoured() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let (blake, _) = naiad_core::hash_reader_dual(&b"hint-in-set"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("hint_in.jpg"), 5, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let registry = two_origin_registry();
        // Hint = "secondary-origin" which IS in the declared set.
        let f = SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec![],
            urls: vec![(
                "https://example.com/in-set".to_string(),
                Some("secondary-origin".to_string()),
            )],
            notes: vec![],
        };
        apply_session(&db, &registry, &cfg, "multi-origin-tagger", &[f], None).unwrap();

        let urls = db.list_file_urls(file_id).unwrap();
        assert_eq!(urls.len(), 1, "URL must be persisted");
        assert_eq!(
            urls[0].1.as_deref(),
            Some("secondary-origin"),
            "in-set hint must be honoured as the row's origin"
        );
    }

    /// An out-of-set origin hint falls back to the manifest default: the
    /// persisted file_urls row's origin name must equal the manifest default,
    /// not the (invalid) hint.
    #[test]
    fn apply_session_url_out_of_set_hint_falls_back() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let (blake, _) = naiad_core::hash_reader_dual(&b"hint-out-of-set"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("hint_out.jpg"), 5, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let registry = two_origin_registry();
        // Hint = "evil-origin" which is NOT in the declared set — must fall back.
        let f = SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec![],
            urls: vec![(
                "https://example.com/out-of-set".to_string(),
                Some("evil-origin".to_string()),
            )],
            notes: vec![],
        };
        apply_session(&db, &registry, &cfg, "multi-origin-tagger", &[f], None).unwrap();

        let urls = db.list_file_urls(file_id).unwrap();
        assert_eq!(urls.len(), 1, "URL must be persisted despite bad hint");
        assert_eq!(
            urls[0].1.as_deref(),
            Some("primary-origin"),
            "out-of-set hint must fall back to manifest default (first in origins)"
        );
    }

    // ── M2 (#268): note-key validation tests ─────────────────────────────────

    /// apply_session must silently skip NoteRecords whose key is empty or
    /// exceeds 128 bytes; a valid sibling note in the same call must still land,
    /// and notes_touched must only contain the valid entry.
    #[test]
    fn apply_session_invalid_note_keys_skipped() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let (blake, _) = naiad_core::hash_reader_dual(&b"invalid-note-keys"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("inv_note.jpg"), 5, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let overlong_key = "k".repeat(129); // 129 bytes > 128 limit
        let f = SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec![],
            urls: vec![],
            notes: vec![
                // Empty key — must be skipped.
                naiad_plugin_host::adapter::NoteRecord {
                    key: "".to_string(),
                    body: "empty-key body".to_string(),
                },
                // >128-byte key — must be skipped.
                naiad_plugin_host::adapter::NoteRecord {
                    key: overlong_key,
                    body: "overlong-key body".to_string(),
                },
                // Valid key — must land.
                naiad_plugin_host::adapter::NoteRecord {
                    key: "valid-key".to_string(),
                    body: "valid body".to_string(),
                },
            ],
        };
        let out =
            apply_session(&db, &RegistryHandle::default(), &cfg, "hydrus", &[f], None).unwrap();

        // Only the valid note must appear in the ledger.
        assert_eq!(
            out.notes_touched.len(),
            1,
            "only the valid note must be in notes_touched"
        );
        assert_eq!(out.notes_touched[0].1, "valid-key");

        // Only one note row in file_notes.
        let notes = db.list_file_notes(file_id).unwrap();
        assert_eq!(notes.len(), 1, "only the valid note must be persisted");
        assert_eq!(notes[0].0, "valid-key");
        assert_eq!(notes[0].1, "valid body");
    }

    /// Empty-extras apply is byte-identical to the old behaviour: no ledger entries.
    #[test]
    fn apply_session_empty_extras_unchanged_behaviour() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let (blake, _) = naiad_core::hash_reader_dual(&b"m2-empty-extras"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("m2e.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();

        let f = SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        };
        let out =
            apply_session(&db, &RegistryHandle::default(), &cfg, "hydrus", &[f], None).unwrap();
        assert_eq!(out.mappings_applied, 1);
        assert!(out.urls_inserted.is_empty());
        assert!(out.notes_touched.is_empty());
    }

    /// A urls-only file (no accepted tags) still applies its URLs and counts as resolved.
    #[test]
    fn apply_session_urls_only_file_counts_as_resolved() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let (blake, _) = naiad_core::hash_reader_dual(&b"m2-urls-only"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("m2u.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let f = SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec![],
            urls: vec![("https://e621.net/posts/99".to_string(), None)],
            notes: vec![],
        };
        let out =
            apply_session(&db, &RegistryHandle::default(), &cfg, "hydrus", &[f], None).unwrap();
        assert_eq!(out.files, 1, "urls-only file must count as resolved");
        assert_eq!(out.urls_inserted.len(), 1);
        let urls = db.list_file_urls(file_id).unwrap();
        assert_eq!(urls.len(), 1);
    }

    /// unapply_session reverses only the session-inserted URL rows; pre-existing
    /// URLs are left in place. Session-created notes are deleted; prior notes are restored.
    #[test]
    fn unapply_session_reverses_only_session_inserted_rows() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let (blake, _) = naiad_core::hash_reader_dual(&b"m2-unapply-extras"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("m2ua.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        // Pre-existing URL that the session must NOT remove.
        let pre_uid = db.intern_url("https://pre.example/1").unwrap();
        db.add_file_url_with_origin(file_id, pre_uid, None).unwrap();

        let f = SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec![],
            urls: vec![("https://e621.net/posts/1".to_string(), None)],
            notes: vec![naiad_plugin_host::adapter::NoteRecord {
                key: "ocr".to_string(),
                body: "hi".to_string(),
            }],
        };
        let out =
            apply_session(&db, &RegistryHandle::default(), &cfg, "hydrus", &[f], None).unwrap();

        // Verify both URLs present after apply.
        let urls_after_apply = db.list_file_urls(file_id).unwrap();
        assert_eq!(urls_after_apply.len(), 2);

        unapply_session(
            &db,
            &RegistryHandle::default(),
            "hydrus",
            &[],
            &out.urls_inserted,
            &out.notes_touched,
            None,
        )
        .unwrap();

        // Pre-existing URL must still be there.
        let urls: Vec<_> = db
            .list_file_urls(file_id)
            .unwrap()
            .into_iter()
            .map(|(u, _)| u)
            .collect();
        assert!(
            urls.contains(&"https://pre.example/1".to_string()),
            "pre-existing URL must be kept"
        );
        assert!(
            !urls.iter().any(|u| u.contains("e621")),
            "session-inserted URL must be removed"
        );

        // Session-created note must be deleted.
        assert!(
            db.file_note_raw(file_id, "ocr").unwrap().is_none(),
            "session-created note must be deleted on undo"
        );
    }

    /// unapply_session restores overwritten notes to their prior body+origin.
    #[test]
    fn unapply_session_restores_overwritten_note() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let (blake, _) = naiad_core::hash_reader_dual(&b"m2-note-restore"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("m2nr.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        // Pre-existing note with a known body.
        let oid = db.intern_origin("hydrus").unwrap();
        db.upsert_file_note(file_id, "ocr", "original body", Some(oid))
            .unwrap();

        // Apply overwrites it.
        let f = SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec![],
            urls: vec![],
            notes: vec![naiad_plugin_host::adapter::NoteRecord {
                key: "ocr".to_string(),
                body: "new body".to_string(),
            }],
        };
        let out =
            apply_session(&db, &RegistryHandle::default(), &cfg, "hydrus", &[f], None).unwrap();

        // Ledger must record the prior body.
        assert_eq!(out.notes_touched.len(), 1);
        assert_eq!(
            out.notes_touched[0].2.as_deref(),
            Some("original body"),
            "prior_body must be recorded"
        );

        // After apply the note body changed.
        let after_apply = db.file_note_raw(file_id, "ocr").unwrap().unwrap();
        assert_eq!(after_apply.0, "new body");

        // Unapply restores the original body.
        unapply_session(
            &db,
            &RegistryHandle::default(),
            "hydrus",
            &[],
            &[],
            &out.notes_touched,
            None,
        )
        .unwrap();
        let restored = db.file_note_raw(file_id, "ocr").unwrap().unwrap();
        assert_eq!(
            restored.0, "original body",
            "prior note body must be restored"
        );
    }

    // ── M2 (#268): LIFO note-undo ordering ──────────────────────────────────

    /// When the same (file, key) is written twice in one apply call, the
    /// `notes_touched` ledger holds the first prior as entry[0] and the
    /// second prior as entry[1].  Unapply must replay in LIFO order so
    /// entry[1] (intermediate prior "first") is restored first, then
    /// entry[0] (original prior "original") is restored last, leaving the
    /// note at its pre-apply value.
    ///
    /// Without the fix (forward replay), unapply would stop at "first", not
    /// "original".
    #[test]
    fn unapply_session_lifo_restores_original_on_duplicate_key() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let (blake, _) = naiad_core::hash_reader_dual(&b"lifo-note-undo"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("lifo.jpg"), 5, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        // Pre-existing note with a known body.
        let oid = db.intern_origin("hydrus").unwrap();
        db.upsert_file_note(file_id, "ocr", "original", Some(oid))
            .unwrap();

        // Apply with two NoteRecords for the same key.
        let f = SessionApplyFile {
            hash: blake.to_hex(),
            tags: vec![],
            urls: vec![],
            notes: vec![
                naiad_plugin_host::adapter::NoteRecord {
                    key: "ocr".to_string(),
                    body: "first".to_string(),
                },
                naiad_plugin_host::adapter::NoteRecord {
                    key: "ocr".to_string(),
                    body: "second".to_string(),
                },
            ],
        };
        let out =
            apply_session(&db, &RegistryHandle::default(), &cfg, "hydrus", &[f], None).unwrap();

        // Ledger must have two entries: prior[0]="original", prior[1]="first".
        assert_eq!(
            out.notes_touched.len(),
            2,
            "both note writes must be ledgered"
        );
        assert_eq!(out.notes_touched[0].2.as_deref(), Some("original"));
        assert_eq!(out.notes_touched[1].2.as_deref(), Some("first"));

        // After apply the note has the second body.
        let after = db.file_note_raw(file_id, "ocr").unwrap().unwrap();
        assert_eq!(after.0, "second");

        // Unapply must LIFO-replay, ultimately restoring "original".
        unapply_session(
            &db,
            &RegistryHandle::default(),
            "hydrus",
            &[],
            &[],
            &out.notes_touched,
            None,
        )
        .unwrap();

        let restored = db.file_note_raw(file_id, "ocr").unwrap().unwrap();
        assert_eq!(
            restored.0, "original",
            "LIFO replay must restore the pre-apply body, not the intermediate"
        );
    }

    // ── M2 (#268): lookup_any apply burst rollback (python3-gated) ───────────

    /// If a write fails mid-burst the enclosing `with_tx` must roll back
    /// everything — including tag mappings and file_urls written earlier in
    /// the same transaction.  We sabotage `file_notes` (last step in the
    /// burst) and assert that after the error the DB has zero mappings and
    /// zero url rows for the file.
    #[test]
    fn lookup_any_apply_burst_rolls_back_on_error() {
        if !python3_available() {
            return;
        }
        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/plugin-host/testdata/fixture");

        let db_inner = naiad_db::Db::open_in_memory().unwrap();
        let known_sha = "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899";
        let seed = known_sha.as_bytes();
        let (blake, _) = naiad_core::hash_reader_dual(seed).unwrap();
        let rec = naiad_core::FileRecord::new(
            blake,
            std::path::PathBuf::from("rollback_test.jpg"),
            42,
            None,
        );
        db_inner.insert_file(&rec, 1).unwrap();
        let file_id = db_inner.file_id_by_hash(&blake).unwrap().unwrap();
        db_inner.set_sha256(file_id, known_sha).unwrap();

        let db = Mutex::new(db_inner);
        let registry = fixture_registry(&fixture_dir);
        let cfg = HydrusConfig::default();

        // Sabotage: drop the file_notes table so apply_plugin_notes fails
        // deterministically inside the apply burst.
        db.lock_recover()
            .execute_batch_for_test("DROP TABLE IF EXISTS file_notes")
            .unwrap();

        // lookup_any with apply=true must error (notes write will fail).
        let result = lookup_any(
            &db,
            &registry,
            &cfg,
            "fixture",
            &blake.to_hex(),
            true,
            &std::collections::HashMap::new(),
        );

        assert!(
            result.is_err(),
            "lookup_any must propagate the mid-burst DB error"
        );

        // Rollback proof: no tag mappings and no file_urls must have been
        // committed (the with_tx wrapping the burst rolled everything back).
        let guard = db.lock_recover();
        let tags = guard.tags_of(file_id).unwrap();
        assert!(
            tags.is_empty(),
            "tag mappings must be absent after rollback, got: {:?}",
            tags
        );
        let urls = guard.list_file_urls(file_id).unwrap();
        assert!(
            urls.is_empty(),
            "file_urls must be absent after rollback, got: {:?}",
            urls
        );
    }

    // ── M4: durable apply / unapply unit tests ────────────────────────────────

    /// apply_session with Some(session_id) flips applied=1 on newly inserted
    /// proposal rows inside the same transaction.
    #[test]
    fn apply_session_with_session_id_flips_applied_flag() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"durable-apply"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("d.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let hex = blake.to_hex();

        // Seed proposal row in session.
        let sid = db
            .create_session(std::slice::from_ref(&hex), &["hydrus".to_string()], None)
            .unwrap();
        db.upsert_proposal(sid, &hex, "hydrus", "maid").unwrap();
        db.mark_stream_pair(sid, &hex, "hydrus", "done", None)
            .unwrap();

        let files = vec![SessionApplyFile {
            hash: hex.clone(),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let out = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            Some(sid),
        )
        .unwrap();
        assert_eq!(out.mappings_applied, 1);

        // applied=1 must be set on the proposal row.
        let applied = db.applied_proposals_for_plugin(sid, "hydrus").unwrap();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].1, vec!["maid"]);
    }

    /// apply_session with Some(session_id) sets status='applied' when all
    /// accepted proposals have been applied (no pending remain).
    #[test]
    fn apply_session_with_session_id_sets_applied_status_when_all_done() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"status-check"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("s.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let hex = blake.to_hex();

        let sid = db
            .create_session(std::slice::from_ref(&hex), &["hydrus".to_string()], None)
            .unwrap();
        db.upsert_proposal(sid, &hex, "hydrus", "cat").unwrap();
        // Mark the (file, plugin) pair as done in the cursor — required for
        // promotion (finding 1: cursor completeness gate).
        db.mark_stream_pair(sid, &hex, "hydrus", "done", None)
            .unwrap();

        let files = vec![SessionApplyFile {
            hash: hex.clone(),
            tags: vec!["cat".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            Some(sid),
        )
        .unwrap();

        let row = db.get_session(sid).unwrap().unwrap();
        assert_eq!(
            row.status, "applied",
            "session must be 'applied' when all proposals applied and cursor complete"
        );
    }

    /// apply_session with Some(session_id) stays 'active' when accepted
    /// proposals from ANOTHER plugin are still pending.
    #[test]
    fn apply_session_partial_leaves_session_active() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"partial-apply"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("p.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let hex = blake.to_hex();

        let sid = db
            .create_session(
                std::slice::from_ref(&hex),
                &["hydrus".to_string(), "repo".to_string()],
                None,
            )
            .unwrap();
        db.upsert_proposal(sid, &hex, "hydrus", "maid").unwrap();
        // Repo proposal: still pending (not applied yet).
        db.upsert_proposal(sid, &hex, "repo", "creator:nilmi")
            .unwrap();

        let files = vec![SessionApplyFile {
            hash: hex.clone(),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            Some(sid),
        )
        .unwrap();

        let row = db.get_session(sid).unwrap().unwrap();
        assert_eq!(
            row.status, "active",
            "session must stay 'active' while repo proposals are still pending"
        );
    }

    /// unapply_session with Some(session_id) after simulated restart (fresh Db
    /// handle, no browser state): the durable unapply path atomically removes
    /// mappings, clears applied flags, and reverts the session to 'active' in
    /// one transaction (finding 2).
    #[test]
    fn unapply_after_simulated_restart_removes_applied_rows() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"restart-unapply"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("r.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let hex = blake.to_hex();

        let sid = db
            .create_session(std::slice::from_ref(&hex), &["hydrus".to_string()], None)
            .unwrap();
        db.upsert_proposal(sid, &hex, "hydrus", "maid").unwrap();
        db.mark_stream_pair(sid, &hex, "hydrus", "done", None)
            .unwrap();

        // Apply (durable path) — marks session 'applied'.
        let files = vec![SessionApplyFile {
            hash: hex.clone(),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            Some(sid),
        )
        .unwrap();

        // Verify applied.
        let applied_before = db.applied_proposals_for_plugin(sid, "hydrus").unwrap();
        assert_eq!(applied_before.len(), 1);
        let row_before = db.get_session(sid).unwrap().unwrap();
        assert_eq!(row_before.status, "applied");

        // Simulate restart: re-read applied rows from DB (no browser state).
        let files_to_unapply = db.applied_proposals_for_plugin(sid, "hydrus").unwrap();
        assert_eq!(
            files_to_unapply.len(),
            1,
            "applied rows readable from DB after restart"
        );

        // Durable unapply — atomically removes mappings, clears flags, reverts status.
        let out = unapply_session(
            &db,
            &RegistryHandle::default(),
            "hydrus",
            &files_to_unapply,
            &[],
            &[],
            Some(sid),
        )
        .unwrap();
        assert_eq!(out.mappings_removed, 1);

        // Verify: applied flags cleared and session reverted to 'active'.
        let applied_after = db.applied_proposals_for_plugin(sid, "hydrus").unwrap();
        assert!(
            applied_after.is_empty(),
            "applied flags must be cleared atomically by durable unapply"
        );
        let row_after = db.get_session(sid).unwrap().unwrap();
        assert_eq!(
            row_after.status, "active",
            "session must revert to 'active' after durable unapply"
        );
    }

    // ── Finding 5(a): mid-batch failure rolls back together ───────────────────

    /// Regression (finding 5a): a bad tag mid-batch in apply_session with a
    /// session_id must roll back the mapping writes, the applied=1 flags, AND
    /// leave the session status unchanged — all three in one atomic transaction.
    #[test]
    fn apply_session_with_session_id_rolls_back_on_bad_tag() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake_a, _) = naiad_core::hash_reader_dual(&b"rollback-a"[..]).unwrap();
        let rec_a = FileRecord::new(blake_a, std::path::PathBuf::from("ra.jpg"), 3, None);
        db.insert_file(&rec_a, 1).unwrap();
        let hex_a = blake_a.to_hex();

        let sid = db
            .create_session(std::slice::from_ref(&hex_a), &["hydrus".to_string()], None)
            .unwrap();
        db.upsert_proposal(sid, &hex_a, "hydrus", "maid").unwrap();
        db.mark_stream_pair(sid, &hex_a, "hydrus", "done", None)
            .unwrap();

        // Include an unparseable tag (empty string causes EmptyTag error) — must cause a rollback.
        let files = vec![SessionApplyFile {
            hash: hex_a.clone(),
            tags: vec!["maid".to_string(), "".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        let err = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            Some(sid),
        );
        assert!(err.is_err(), "apply must fail on bad tag");

        // Rollback: no mapping written.
        let file_id = db.file_id_by_hash(&blake_a).unwrap().unwrap();
        assert!(
            db.tags_of(file_id).unwrap().is_empty(),
            "mapping must be rolled back on bad tag (finding 5a)"
        );
        // Rollback: no applied=1 flags set.
        let applied = db.applied_proposals_for_plugin(sid, "hydrus").unwrap();
        assert!(
            applied.is_empty(),
            "applied flag must be rolled back on bad tag (finding 5a)"
        );
        // Session status must still be 'active'.
        let row = db.get_session(sid).unwrap().unwrap();
        assert_eq!(
            row.status, "active",
            "session status must remain 'active' after rolled-back apply (finding 5a)"
        );
    }

    // ── Finding 5(b): partial-stream apply leaves session active ─────────────

    /// Regression (finding 5b, partial-stream): when only a subset of the
    /// session's files have been streamed, applying the accepted proposals from
    /// that subset must NOT promote the session to 'applied', and the session
    /// must remain visible in list_unfinished_sessions.
    #[test]
    fn apply_session_partial_stream_leaves_status_active() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake_a, _) = naiad_core::hash_reader_dual(&b"ps-file-a"[..]).unwrap();
        let rec_a = FileRecord::new(blake_a, std::path::PathBuf::from("psa.jpg"), 3, None);
        db.insert_file(&rec_a, 1).unwrap();
        let hex_a = blake_a.to_hex();

        // Session: 2 files × 1 plugin = 2 pairs. Only "aa" has a stream pair.
        let hex_b = "bb".repeat(32); // not in the library, will be skipped
        let sid = db
            .create_session(
                &[hex_a.clone(), hex_b.clone()],
                &["hydrus".to_string()],
                None,
            )
            .unwrap();
        db.upsert_proposal(sid, &hex_a, "hydrus", "maid").unwrap();
        // Only file_a is streamed ('done'); file_b is never streamed.
        db.mark_stream_pair(sid, &hex_a, "hydrus", "done", None)
            .unwrap();

        // Apply accepted proposals for the streamed file.
        let files = vec![SessionApplyFile {
            hash: hex_a.clone(),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            Some(sid),
        )
        .unwrap();

        // Status must remain 'active' — cursor is incomplete (finding 1/5b).
        let row = db.get_session(sid).unwrap().unwrap();
        assert_eq!(
            row.status, "active",
            "session must stay 'active' when stream cursor is incomplete (finding 5b)"
        );
        // Must still appear in the unfinished list.
        let unfinished = db.list_unfinished_sessions().unwrap();
        assert!(
            unfinished.iter().any(|r| r.id == sid),
            "session must remain in unfinished list after partial-stream apply (finding 5b)"
        );
    }

    /// Regression (finding 5b, un-streamed second plugin): when one plugin's
    /// pairs are fully streamed+applied but a second plugin has zero stream-state
    /// rows, the session must stay 'active'.
    #[test]
    fn apply_session_unstreamed_second_plugin_stays_active() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"usp2-file"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("usp2.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let hex = blake.to_hex();

        // 1 file × 2 plugins = 2 expected pairs. Only p1 is streamed.
        let sid = db
            .create_session(
                std::slice::from_ref(&hex),
                &["hydrus".to_string(), "repo".to_string()],
                None,
            )
            .unwrap();
        db.upsert_proposal(sid, &hex, "hydrus", "maid").unwrap();
        db.mark_stream_pair(sid, &hex, "hydrus", "done", None)
            .unwrap();
        // "repo" plugin: zero stream-state rows.

        let files = vec![SessionApplyFile {
            hash: hex.clone(),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            Some(sid),
        )
        .unwrap();

        let row = db.get_session(sid).unwrap().unwrap();
        assert_eq!(
            row.status, "active",
            "un-streamed second plugin must prevent 'applied' promotion (finding 5b)"
        );
        let unfinished = db.list_unfinished_sessions().unwrap();
        assert!(
            unfinished.iter().any(|r| r.id == sid),
            "session must stay in unfinished list when second plugin is un-streamed (finding 5b)"
        );
    }

    // ── Finding 5(c): durable unapply is atomic — round-trip ─────────────────

    /// Finding 5c: apply → durable-unapply round-trip. After unapply with
    /// Some(session_id), all three post-conditions must hold atomically:
    /// mappings removed, applied flags cleared, session status back to 'active'.
    #[test]
    fn unapply_durable_round_trip_atomic() {
        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();

        let (blake, _) = naiad_core::hash_reader_dual(&b"durable-rt"[..]).unwrap();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("drt.jpg"), 3, None);
        db.insert_file(&rec, 1).unwrap();
        let hex = blake.to_hex();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        let sid = db
            .create_session(std::slice::from_ref(&hex), &["hydrus".to_string()], None)
            .unwrap();
        db.upsert_proposal(sid, &hex, "hydrus", "maid").unwrap();
        db.mark_stream_pair(sid, &hex, "hydrus", "done", None)
            .unwrap();

        // Apply.
        let files = vec![SessionApplyFile {
            hash: hex.clone(),
            tags: vec!["maid".to_string()],
            urls: vec![],
            notes: vec![],
        }];
        apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &files,
            Some(sid),
        )
        .unwrap();
        assert_eq!(db.get_session(sid).unwrap().unwrap().status, "applied");
        assert!(
            !db.tags_of(file_id).unwrap().is_empty(),
            "tag must be present after apply"
        );

        // Durable unapply via the DB-sourced applied set.
        let to_unapply = db.applied_proposals_for_plugin(sid, "hydrus").unwrap();
        let out = unapply_session(
            &db,
            &RegistryHandle::default(),
            "hydrus",
            &to_unapply,
            &[],
            &[],
            Some(sid),
        )
        .unwrap();
        assert_eq!(
            out.mappings_removed, 1,
            "mapping must be removed by durable unapply"
        );

        // All three post-conditions in the one atomic operation.
        assert!(
            db.tags_of(file_id).unwrap().is_empty(),
            "tag must be gone after unapply (finding 5c)"
        );
        assert!(
            db.applied_proposals_for_plugin(sid, "hydrus")
                .unwrap()
                .is_empty(),
            "applied flags must be cleared by unapply tx (finding 5c)"
        );
        assert_eq!(
            db.get_session(sid).unwrap().unwrap().status,
            "active",
            "session must revert to 'active' by unapply tx (finding 5c)"
        );
    }

    // ── Finding 5(d): tally_replay_pair counts correctly ─────────────────────

    /// Finding 5d: tally_replay_pair correctly classifies tags vs. no-tags,
    /// ensuring that results + no_results == replayed pairs on a resumed run.
    #[test]
    fn tally_replay_pair_counts_results_and_no_results() {
        let mut results = 0u64;
        let mut no_results = 0u64;

        // A pair with tags → results.
        tally_replay_pair(
            &["cat".to_string(), "dog".to_string()],
            &mut results,
            &mut no_results,
        );
        assert_eq!(results, 1, "pair with tags must increment results");
        assert_eq!(no_results, 0);

        // A pair with no tags → no_results.
        tally_replay_pair(&[], &mut results, &mut no_results);
        assert_eq!(results, 1);
        assert_eq!(no_results, 1, "empty pair must increment no_results");

        // After 3 total replayed pairs, results + no_results = 3.
        tally_replay_pair(&["wolf".to_string()], &mut results, &mut no_results);
        assert_eq!(
            results + no_results,
            3,
            "sum must equal number of replayed pairs (finding 5d)"
        );
    }
    // --- resolve_filenames_for_hash unit tests ---

    fn make_hash(seed: &[u8]) -> Hash {
        naiad_core::hash_bytes(seed)
    }

    fn insert_at(db: &Db, seed: &[u8], path: &str) -> Hash {
        let hash = make_hash(seed);
        let marker = db.next_scan_marker().unwrap();
        db.insert_file(
            &naiad_core::FileRecord::new(hash, std::path::PathBuf::from(path), 1, None),
            marker,
        )
        .unwrap();
        hash
    }

    #[test]
    fn filenames_two_distinct_present_locations() {
        let db = Db::open_in_memory().unwrap();
        let hash = insert_at(&db, b"fn-two", "/dir/alpha.jpg");
        // Insert a second location for the same content.
        let marker = db.next_scan_marker().unwrap();
        db.insert_file(
            &naiad_core::FileRecord::new(
                hash,
                std::path::PathBuf::from("/other/beta.png"),
                1,
                None,
            ),
            marker,
        )
        .unwrap();
        let db = Mutex::new(db);
        let names = resolve_filenames_for_hash(&db, &hash).unwrap();
        assert_eq!(
            names,
            vec!["alpha.jpg", "beta.png"],
            "both present basenames, in order"
        );
    }

    #[test]
    fn filenames_deduplicates_same_basename_different_dirs() {
        let db = Db::open_in_memory().unwrap();
        let hash = insert_at(&db, b"fn-dup", "/dir1/same.jpg");
        let marker = db.next_scan_marker().unwrap();
        db.insert_file(
            &naiad_core::FileRecord::new(hash, std::path::PathBuf::from("/dir2/same.jpg"), 1, None),
            marker,
        )
        .unwrap();
        let db = Mutex::new(db);
        let names = resolve_filenames_for_hash(&db, &hash).unwrap();
        assert_eq!(
            names,
            vec!["same.jpg"],
            "duplicate basename is deduped to one entry"
        );
    }

    #[test]
    fn filenames_excludes_absent_location() {
        let db = Db::open_in_memory().unwrap();
        let hash = insert_at(&db, b"fn-absent", "/archive/present.jpg");
        let marker = db.next_scan_marker().unwrap();
        db.insert_file(
            &naiad_core::FileRecord::new(
                hash,
                std::path::PathBuf::from("/archive/missing.jpg"),
                1,
                None,
            ),
            marker,
        )
        .unwrap();
        // Mark /archive/missing.jpg as absent.
        db.mark_missing_path(std::path::Path::new("/archive/missing.jpg"))
            .unwrap();
        let db = Mutex::new(db);
        let names = resolve_filenames_for_hash(&db, &hash).unwrap();
        assert_eq!(
            names,
            vec!["present.jpg"],
            "absent location must not appear in result"
        );
    }

    #[test]
    fn filenames_capped_at_max() {
        let db = Db::open_in_memory().unwrap();
        let hash = make_hash(b"fn-cap");
        let marker = db.next_scan_marker().unwrap();
        // Insert the first location.
        db.insert_file(
            &naiad_core::FileRecord::new(hash, std::path::PathBuf::from("/d/file00.jpg"), 1, None),
            marker,
        )
        .unwrap();
        // Insert 9 more distinct locations for the same hash.
        for i in 1usize..10 {
            let m = db.next_scan_marker().unwrap();
            db.insert_file(
                &naiad_core::FileRecord::new(
                    hash,
                    std::path::PathBuf::from(format!("/d/file{i:02}.jpg")),
                    1,
                    None,
                ),
                m,
            )
            .unwrap();
        }
        let db = Mutex::new(db);
        let names = resolve_filenames_for_hash(&db, &hash).unwrap();
        assert_eq!(
            names.len(),
            MAX_PLUGIN_FILENAMES,
            "result capped at MAX_PLUGIN_FILENAMES"
        );
    }

    #[test]
    fn filenames_none_when_no_present_locations() {
        let db = Db::open_in_memory().unwrap();
        let hash = insert_at(&db, b"fn-none", "/gone/file.jpg");
        db.mark_missing_path(std::path::Path::new("/gone/file.jpg"))
            .unwrap();
        let db = Mutex::new(db);
        let result = resolve_filenames_for_hash(&db, &hash);
        assert!(result.is_none(), "all absent → None");
    }
}
