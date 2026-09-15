//! Live-watching glue: start the indexer's filesystem watcher and apply its
//! events to the shared database on a background thread.
//!
//! The watcher is constructed with **zero roots** so startup never blocks on
//! `notify-debouncer-full`'s per-root fingerprint walk (that walk dominates
//! startup on a large library). The persisted roots are then fed in over the
//! roots channel and registered one at a time on a background thread, with
//! per-root progress recorded in [`WatchStatus`] for the health payload.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use naiad_db::Db;
use naiad_indexer::WatchEvent;

use crate::lock::LockRecover;
use crate::ops;

/// Log a `watch: events applied` boundary summary every this many applied
/// file-watch events, instead of one `debug` line per event (which broke the
/// "nothing above trace per item" logging rule during a burst).
const WATCH_EVENT_SUMMARY_EVERY: u64 = 256;

/// One root that could not be registered with the watcher (path gone,
/// permission denied). Previously these were logged on the roots thread and
/// otherwise lost; now they surface in the health payload.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct WatchFailure {
    pub path: String,
    pub error: String,
}

/// Background registration status for the persisted roots, updated by the
/// roots thread as it drains the channel. Serialized into `/api/health`.
///
/// # Post-startup invariant
/// `complete` latches to `true` once every startup root is accounted for and
/// never resets. Post-startup calls to [`WatchHandle::register`] flow through
/// the same channel and thread, but `finish_ok`/`finish_err` are no-ops once
/// `complete` is latched, so `done` never overflows past `total`. This keeps
/// the health payload meaningful as "startup registration progress" rather than
/// a running tally of all roots ever watched.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct WatchStatus {
    /// Persisted roots to register at startup.
    pub total: usize,
    /// Successfully registered so far.
    pub done: usize,
    /// Root currently being registered, or `None`.
    pub current: Option<String>,
    /// Roots that failed to register.
    pub failed: Vec<WatchFailure>,
    /// `done + failed.len() >= total`. Latches true and never resets.
    pub complete: bool,
}

impl Default for WatchStatus {
    fn default() -> Self {
        Self::new(0)
    }
}

impl WatchStatus {
    /// A status with `total` roots pending. Zero roots is already complete.
    pub(crate) fn new(total: usize) -> Self {
        Self {
            total,
            done: 0,
            current: None,
            failed: Vec::new(),
            complete: total == 0,
        }
    }

    /// Mark that registration of `path` has begun.
    fn begin_root(&mut self, path: &Path) {
        self.current = Some(path.display().to_string());
    }

    /// Record a successful registration.
    /// No-op (except clearing `current`) if startup is already complete; see
    /// the struct-level doc for the post-startup invariant.
    fn finish_ok(&mut self) {
        self.current = None;
        if self.complete {
            return;
        }
        self.done += 1;
        self.refresh_complete();
    }

    /// Record a failed registration (does not abort the loop).
    /// No-op (except clearing `current`) if startup is already complete; see
    /// the struct-level doc for the post-startup invariant.
    fn finish_err(&mut self, path: &Path, error: String) {
        self.current = None;
        if self.complete {
            return;
        }
        self.failed.push(WatchFailure {
            path: path.display().to_string(),
            error,
        });
        self.refresh_complete();
    }

    /// `complete` latches true once every startup root is accounted for.
    fn refresh_complete(&mut self) {
        if self.done + self.failed.len() >= self.total {
            self.complete = true;
        }
    }
}

/// A request to the roots thread, which owns the watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RootCmd {
    /// Begin watching this root recursively.
    Watch(PathBuf),
    /// Release this root's OS watch. Only the exact registered path is
    /// released, so an overlapping root still covering those files keeps its
    /// own watch (#303).
    Unwatch(PathBuf),
}

/// A cheap, clonable handle for registering and releasing roots on a running
/// watcher, and for reading background-registration status.
#[derive(Clone)]
pub(crate) struct WatchHandle {
    roots_tx: Sender<RootCmd>,
    status: Arc<Mutex<WatchStatus>>,
}

impl WatchHandle {
    /// Ask the watcher to begin watching `path` (best-effort; errors are
    /// recorded in [`WatchStatus::failed`] by the roots thread).
    pub(crate) fn register(&self, path: PathBuf) {
        let _ = self.roots_tx.send(RootCmd::Watch(path));
    }

    /// Ask the watcher to stop watching `path` (best-effort). Pairs with
    /// removing the root from the database: without it the OS watch stayed
    /// open and kept importing until the daemon restarted (#303).
    ///
    /// This is one half of the fix. Events already queued behind the debouncer
    /// are the other half, and are dropped by the apply loop's coverage check.
    pub(crate) fn unregister(&self, path: PathBuf) {
        let _ = self.roots_tx.send(RootCmd::Unwatch(path));
    }

    /// A snapshot of the current background-registration status.
    pub(crate) fn status(&self) -> WatchStatus {
        self.status.lock_recover().clone()
    }
}

/// Is `path` inside — or exactly — one of `roots`?
///
/// Component-wise via [`Path::starts_with`], so `D:/imgX/a.png` is not treated
/// as living under `D:/img`. Roots are absolutized before they are stored
/// (`ops::import_path`), and watch-event paths are absolutized by the indexer,
/// so both sides are comparable.
///
/// On Windows the comparison is case-insensitive. The filesystem is, and the
/// bias matters: a guard that wrongly answers "not covered" would silently drop
/// a legitimate event, which is worse than the unguarded behaviour it replaces.
fn is_covered(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| under_root(path, root))
}

fn under_root(path: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        // Compare lowercased copies, so a root stored as `D:/img` still covers
        // an event reported as `D:/IMG/a.png`. Still component-wise:
        // `starts_with` never matches a partial component.
        let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        lower(path).starts_with(lower(root))
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
}

/// The path a watch event is about.
fn event_path(ev: &WatchEvent) -> &Path {
    match ev {
        WatchEvent::Upsert(p) | WatchEvent::Remove(p) => p,
    }
}

/// Apply one debounced watch event, unless its path is no longer covered by any
/// registered root.
///
/// The check is what makes root removal take effect immediately (#303).
/// Unwatching stops *new* events, but the debouncer holds events for 500ms and
/// the channel can hold more, so without this an event queued before the
/// removal could still re-import a file — or flip a location the `hide` option
/// had just marked missing back to present.
///
/// Returns `None` when the event was skipped.
fn apply_event(db: &Db, ev: &WatchEvent) -> Option<anyhow::Result<()>> {
    let roots = match db.list_roots() {
        Ok(roots) => roots,
        // Fail closed: if the root list cannot be read we cannot prove the path
        // is still watched, and wrongly importing into a removed root is the
        // bug being fixed.
        Err(e) => {
            tracing::warn!(target: "watch", "watch: cannot read roots, skipping {ev:?}: {e:#}");
            return None;
        }
    };
    if !is_covered(event_path(ev), &roots) {
        tracing::trace!(target: "watch", "watch: skipped {ev:?} (no registered root covers it)");
        return None;
    }
    Some(match ev {
        WatchEvent::Upsert(p) => ops::reindex_upsert(db, p),
        WatchEvent::Remove(p) => ops::reindex_remove(db, p),
    })
}

/// Start watching the database's registered roots without blocking on the
/// per-root fingerprint walk. Spawns three detached threads: one applies
/// events to `db`, one owns the watcher and registers roots off the channel,
/// one feeds the persisted roots into that channel. All wind down when the
/// returned [`WatchHandle`] (held in `AppState`) is dropped.
///
/// # Errors
/// Returns an error if the roots cannot be read or the watcher backend cannot
/// be initialized.
pub(crate) fn start(db: Arc<Mutex<Db>>) -> anyhow::Result<WatchHandle> {
    let roots = db.lock_recover().list_roots()?;
    // Empty-roots construction: instant, no tree walk (see indexer::watch).
    let (mut watcher, events_rx) = naiad_indexer::watch(&[])?;
    let status = Arc::new(Mutex::new(WatchStatus::new(roots.len())));
    let total_roots = roots.len();
    tracing::info!(target: "watch", total = total_roots, "watch: root registration started");
    let register_started = std::time::Instant::now();

    // Thread A: apply debounced events to the shared DB. A live watch has no
    // start/done boundary — it runs for the life of the process — so instead
    // of a per-event `debug` line (which broke the "nothing above trace per
    // item" rule during a burst, e.g. a large directory copy) this tallies
    // applied/failed counts and logs one boundary summary every
    // WATCH_EVENT_SUMMARY_EVERY events.
    let db_apply = db.clone();
    std::thread::Builder::new()
        .name("naiad-watch-apply".into())
        .spawn(move || {
            let mut applied = 0u64;
            let mut failed = 0u64;
            let mut skipped = 0u64;
            let mut since_summary = 0u64;
            let summary_started = std::time::Instant::now();
            for ev in events_rx {
                let db = db_apply.lock_recover();
                match apply_event(&db, &ev) {
                    Some(Ok(())) => {
                        applied += 1;
                        tracing::trace!(target: "watch", "watch: applied {ev:?}");
                    }
                    Some(Err(e)) => {
                        failed += 1;
                        tracing::warn!(target: "watch", "watch: applying {ev:?} failed: {e:#}");
                    }
                    // Queued from a root that has since been removed (#303).
                    None => skipped += 1,
                }
                since_summary += 1;
                if since_summary >= WATCH_EVENT_SUMMARY_EVERY {
                    tracing::debug!(
                        target: "watch",
                        applied,
                        failed,
                        skipped,
                        elapsed_ms = summary_started.elapsed().as_millis() as u64,
                        "watch: events applied"
                    );
                    since_summary = 0;
                }
            }
        })?;

    // Thread B: own the watcher (keeping the event stream alive) and register
    // roots as they arrive, recording per-root progress into `status`. Logs
    // one done line the moment startup registration completes (status
    // latches `complete`); further post-startup `WatchHandle::register`
    // calls flow through the same loop but are no-ops for that line.
    let (roots_tx, roots_rx) = std::sync::mpsc::channel::<RootCmd>();
    let status_b = status.clone();
    std::thread::Builder::new()
        .name("naiad-watch-roots".into())
        .spawn(move || {
            let mut startup_done_logged = total_roots == 0;
            if startup_done_logged {
                tracing::info!(
                    target: "watch",
                    total = total_roots,
                    done = 0,
                    failed = 0,
                    elapsed_ms = register_started.elapsed().as_millis() as u64,
                    "watch: root registration finished"
                );
            }
            for cmd in roots_rx {
                // Unwatch never touches WatchStatus: that block reports startup
                // *registration* progress, and a later removal is not part of it.
                let path = match cmd {
                    RootCmd::Unwatch(path) => {
                        if let Err(e) = watcher.unwatch_root(&path) {
                            // Already gone (never watched, or the OS dropped the
                            // handle when the directory disappeared). The apply
                            // loop's coverage check is the real guarantee, so
                            // this is a note, not a failure.
                            tracing::warn!(target: "watch", "watch: cannot unwatch {}: {e:#}", path.display());
                        }
                        continue;
                    }
                    RootCmd::Watch(path) => path,
                };
                status_b.lock_recover().begin_root(&path);
                match watcher.watch_root(&path) {
                    Ok(()) => status_b.lock_recover().finish_ok(),
                    Err(e) => {
                        tracing::warn!(target: "watch", "watch: cannot watch {}: {e:#}", path.display());
                        status_b.lock_recover().finish_err(&path, format!("{e:#}"));
                    }
                }
                if !startup_done_logged {
                    let snap = status_b.lock_recover().clone();
                    if snap.complete {
                        startup_done_logged = true;
                        tracing::info!(
                            target: "watch",
                            total = snap.total,
                            done = snap.done,
                            failed = snap.failed.len(),
                            elapsed_ms = register_started.elapsed().as_millis() as u64,
                            "watch: root registration finished"
                        );
                    }
                }
            }
        })?;

    // Thread C: feed the persisted roots into the channel in the background so
    // `start` returns immediately and the server can bind. Runtime additions
    // still arrive via `WatchHandle::register`.
    let feed_tx = roots_tx.clone();
    std::thread::Builder::new()
        .name("naiad-watch-feed".into())
        .spawn(move || {
            for root in roots {
                if feed_tx.send(RootCmd::Watch(root)).is_err() {
                    break; // watcher dropped; stop feeding.
                }
            }
        })?;

    Ok(WatchHandle { roots_tx, status })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn status_empty_is_complete() {
        let s = WatchStatus::new(0);
        assert_eq!(s.total, 0);
        assert!(s.complete, "zero roots is immediately complete");
        assert!(s.failed.is_empty());
    }

    #[test]
    fn status_counts_success_and_failure() {
        let mut s = WatchStatus::new(2);
        assert!(!s.complete);

        let ok = PathBuf::from("D:/img/newstuff");
        s.begin_root(&ok);
        assert_eq!(s.current.as_deref(), Some("D:/img/newstuff"));
        s.finish_ok();
        assert_eq!(s.done, 1);
        assert!(s.current.is_none());
        assert!(!s.complete, "one of two roots done");

        let bad = PathBuf::from("E:/gone");
        s.begin_root(&bad);
        s.finish_err(&bad, "path not found".into());
        assert_eq!(s.failed.len(), 1);
        assert_eq!(s.failed[0].path, "E:/gone");
        assert_eq!(s.failed[0].error, "path not found");
        assert!(
            s.complete,
            "1 done + 1 failed == 2 total, should be complete"
        );
    }

    #[test]
    fn status_completes_when_all_roots_accounted() {
        let mut s = WatchStatus::new(2);
        let a = PathBuf::from("A");
        let b = PathBuf::from("B");
        s.begin_root(&a);
        s.finish_ok();
        s.begin_root(&b);
        s.finish_err(&b, "boom".into());
        assert!(s.complete, "1 done + 1 failed == 2 total");
        assert_eq!(s.done, 1);
        assert_eq!(s.failed.len(), 1);
    }

    /// Post-startup `register` calls must not overflow `done` past `total`:
    /// once `complete` latches, `finish_ok` / `finish_err` update `current`
    /// but leave the counters frozen so the health payload stays meaningful.
    #[test]
    fn post_startup_register_does_not_overflow_done() {
        let mut s = WatchStatus::new(1);
        let root = PathBuf::from("A");
        s.begin_root(&root);
        s.finish_ok();
        assert!(s.complete);
        assert_eq!(s.done, 1);

        // Simulate a runtime WatchHandle::register call arriving after startup.
        let extra = PathBuf::from("B");
        s.begin_root(&extra);
        s.finish_ok();
        assert_eq!(
            s.done, 1,
            "done must not exceed total after complete latches"
        );
        assert!(s.complete);
        assert!(s.current.is_none(), "current cleared even when clamped");

        // Same for a runtime registration that fails.
        s.begin_root(&extra);
        s.finish_err(&extra, "gone".into());
        assert_eq!(s.failed.len(), 0, "post-startup failures not recorded");
        assert!(s.current.is_none());
    }

    // ── #303: a removed root must stop affecting the library immediately ──

    /// A temp dir plus an in-memory database with that dir registered as a
    /// watched root — the state right after a scan.
    fn watched_root() -> (tempfile::TempDir, PathBuf, Db) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = std::path::absolute(dir.path()).expect("absolute");
        let db = Db::open_in_memory().expect("db");
        db.add_root(&root).expect("add_root");
        (dir, root, db)
    }

    /// Write `name` under `root` and return its path and content hash. The hash
    /// is taken while the file exists so a test can still look the row up after
    /// deleting it from disk.
    fn write_file(root: &Path, name: &str, bytes: &[u8]) -> (PathBuf, naiad_core::Hash) {
        let path = root.join(name);
        std::fs::write(&path, bytes).expect("write");
        let hash = naiad_indexer::hash_file(&path).expect("hash_file").hash;
        (path, hash)
    }

    /// Is there a location row for `path` at all, present or not?
    fn located(db: &Db, hash: &naiad_core::Hash, path: &Path) -> bool {
        db.locations_of(hash)
            .expect("locations_of")
            .iter()
            .any(|l| l.path == path)
    }

    /// Is `path` currently visible in the library (`present = 1`)?
    fn present(db: &Db, path: &Path) -> bool {
        db.present_fingerprints()
            .expect("present_fingerprints")
            .contains_key(path)
    }

    /// Path coverage is component-wise, so a sibling directory sharing a name
    /// prefix is not mistaken for a descendant.
    #[test]
    fn coverage_matches_root_and_descendants_only() {
        let root = PathBuf::from(if cfg!(windows) {
            r"D:\img\newstuff"
        } else {
            "/img/newstuff"
        });
        let under = root.join("a").join("b.png");
        let sibling_prefix = PathBuf::from(if cfg!(windows) {
            r"D:\img\newstuffX\c.png"
        } else {
            "/img/newstuffX/c.png"
        });
        let elsewhere = PathBuf::from(if cfg!(windows) {
            r"D:\other\d.png"
        } else {
            "/other/d.png"
        });
        let roots = vec![root.clone()];

        assert!(is_covered(&root, &roots), "the root itself is covered");
        assert!(is_covered(&under, &roots), "a descendant is covered");
        assert!(
            !is_covered(&sibling_prefix, &roots),
            "newstuffX is a sibling, not a descendant of newstuff"
        );
        assert!(!is_covered(&elsewhere, &roots));
    }

    /// With no roots left, nothing is covered — the state right after the last
    /// folder is unwatched.
    #[test]
    fn coverage_is_empty_with_no_roots() {
        let p = PathBuf::from(if cfg!(windows) {
            r"D:\img\a.png"
        } else {
            "/img/a.png"
        });
        assert!(!is_covered(&p, &[]));
    }

    /// Overlapping roots: removing one must not drop coverage the other still
    /// provides.
    #[test]
    fn coverage_survives_removal_of_an_overlapping_root() {
        let parent = PathBuf::from(if cfg!(windows) { r"D:\img" } else { "/img" });
        let child = parent.join("sub");
        let file = child.join("a.png");

        assert!(is_covered(&file, &[parent.clone(), child.clone()]));
        // Child removed, parent still registered.
        assert!(is_covered(&file, std::slice::from_ref(&parent)));
        // Parent removed, child still registered.
        assert!(is_covered(&file, std::slice::from_ref(&child)));
        // Both gone.
        assert!(!is_covered(&file, &[]));
    }

    /// Windows paths are case-insensitive, and the guard must bias towards
    /// applying: answering "not covered" for a live root would silently drop
    /// legitimate events.
    #[cfg(windows)]
    #[test]
    fn coverage_ignores_case_on_windows() {
        let roots = vec![PathBuf::from(r"D:\img\newstuff")];
        assert!(is_covered(Path::new(r"D:\IMG\NewStuff\a.png"), &roots));
    }

    /// The acceptance case: a file created under a folder after it was removed
    /// must not be indexed, even though the event still arrives — queued behind
    /// the 500ms debouncer, or from an overlapping OS watch.
    #[test]
    fn upsert_after_root_removal_does_not_import() {
        let (_dir, root, db) = watched_root();

        // Positive control: while the root is registered the event applies.
        let (early, early_hash) = write_file(&root, "before.png", b"before");
        assert!(
            apply_event(&db, &WatchEvent::Upsert(early.clone())).is_some(),
            "a watched root must still import"
        );
        assert!(located(&db, &early_hash, &early), "control: indexed");

        // Now stop watching the folder and let a queued event land.
        db.remove_root(&root).expect("remove_root");
        let (later, later_hash) = write_file(&root, "after.png", b"after");
        assert!(
            apply_event(&db, &WatchEvent::Upsert(later.clone())).is_none(),
            "an event under a removed root must be skipped"
        );
        assert!(
            !located(&db, &later_hash, &later),
            "a file created after removal must not enter the library"
        );
    }

    /// The other acceptance case: modifying a file that `hide=true` marked
    /// missing must not flip it back to present after the root is removed.
    #[test]
    fn upsert_after_removal_does_not_unhide() {
        let (_dir, root, db) = watched_root();
        let (file, hash) = write_file(&root, "hidden.png", b"hidden");
        apply_event(&db, &WatchEvent::Upsert(file.clone()))
            .expect("control import ran")
            .expect("control import succeeded");
        assert!(present(&db, &file), "control: indexed and present");

        // "Stop watching, hide files" — exactly what the DELETE handler does.
        db.remove_root(&root).expect("remove_root");
        db.mark_missing_path(&root).expect("mark_missing_path");
        assert!(!present(&db, &file), "hide marked the location missing");

        // A modification event queued behind the debouncer arrives late.
        std::fs::write(&file, b"hidden").expect("rewrite");
        assert!(
            apply_event(&db, &WatchEvent::Upsert(file.clone())).is_none(),
            "the event must be skipped"
        );
        assert!(
            !present(&db, &file),
            "a hidden location must not be unhidden by a post-removal event"
        );
        assert!(
            located(&db, &hash, &file),
            "hide stays reversible: the row survives, it is just not present"
        );
    }

    /// Removal events are gated too: a folder the user stopped watching must
    /// have no effect on the library in either direction.
    #[test]
    fn remove_event_after_root_removal_is_skipped() {
        let (_dir, root, db) = watched_root();
        let (file, _hash) = write_file(&root, "keep.png", b"keep");
        apply_event(&db, &WatchEvent::Upsert(file.clone()))
            .expect("control import ran")
            .expect("control import succeeded");
        assert!(present(&db, &file));

        // Root removed WITHOUT hide: the user chose to keep the files visible.
        db.remove_root(&root).expect("remove_root");
        std::fs::remove_file(&file).expect("delete on disk");
        assert!(apply_event(&db, &WatchEvent::Remove(file.clone())).is_none());
        assert!(
            present(&db, &file),
            "an unwatched folder must not mark the kept files missing"
        );
    }

    /// Re-adding a folder resumes importing with no daemon restart: coverage is
    /// recomputed from the live root list on every event.
    #[test]
    fn re_adding_a_root_resumes_importing() {
        let (_dir, root, db) = watched_root();
        db.remove_root(&root).expect("remove_root");

        let (file, hash) = write_file(&root, "again.png", b"again");
        assert!(apply_event(&db, &WatchEvent::Upsert(file.clone())).is_none());

        db.add_root(&root).expect("re-add root");
        assert!(
            apply_event(&db, &WatchEvent::Upsert(file.clone())).is_some(),
            "a re-added root imports again without a restart"
        );
        assert!(located(&db, &hash, &file));
    }

    /// A still-registered root keeps working when a *different* root is
    /// removed — the overlapping-roots criterion, end to end.
    #[test]
    fn removing_one_root_leaves_another_importing() {
        let (_dir_a, root_a, db) = watched_root();
        let dir_b = tempfile::tempdir().expect("tempdir");
        let root_b = std::path::absolute(dir_b.path()).expect("absolute");
        db.add_root(&root_b).expect("add second root");

        db.remove_root(&root_a).expect("remove first root");

        let (in_a, hash_a) = write_file(&root_a, "a.png", b"a");
        let (in_b, hash_b) = write_file(&root_b, "b.png", b"b");
        assert!(apply_event(&db, &WatchEvent::Upsert(in_a.clone())).is_none());
        assert!(apply_event(&db, &WatchEvent::Upsert(in_b.clone())).is_some());

        assert!(!located(&db, &hash_a, &in_a), "removed root stays out");
        assert!(located(&db, &hash_b, &in_b), "the other root still imports");
    }

    /// `unregister` reaches the roots thread as an `Unwatch`, and `register`
    /// still sends a `Watch` — the two halves of "stop, then start again".
    #[test]
    fn handle_sends_watch_and_unwatch_commands() {
        let (tx, rx) = std::sync::mpsc::channel::<RootCmd>();
        let handle = WatchHandle {
            roots_tx: tx,
            status: Arc::new(Mutex::new(WatchStatus::new(0))),
        };
        let root = PathBuf::from(if cfg!(windows) { r"D:\img" } else { "/img" });

        handle.register(root.clone());
        handle.unregister(root.clone());
        handle.register(root.clone());

        assert_eq!(rx.recv().unwrap(), RootCmd::Watch(root.clone()));
        assert_eq!(rx.recv().unwrap(), RootCmd::Unwatch(root.clone()));
        assert_eq!(rx.recv().unwrap(), RootCmd::Watch(root));
    }
}
