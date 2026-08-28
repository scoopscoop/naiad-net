//! `PluginHost` — process lifecycle, state machine, wire protocol I/O.
//!
//! Owns the child process, the newline-JSON codec, handshake, per-request
//! timeouts, stderr→tracing capture, idle-shutdown timer (lazy), graceful
//! shutdown, and quarantine.
//!
//! One request at a time per plugin (v1 concurrency model).  The `Mutex` on
//! [`Inner`] IS the single-request gate.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{path::PathBuf, thread};

use serde_json::Value;

use crate::codec::{self, InboundMessage, Request};
use crate::error::{Error, Result};
use crate::manifest::Manifest;
use crate::protocol::{HostInfo, InitializeParams, InitializedResult, PLUGIN_PROTOCOL};
use crate::settings::{SettingsError, SettingsResolver, StaticSettingsResolver, redact_settings};

// ── Public state snapshot ─────────────────────────────────────────────────────

/// A snapshot of the [`PluginHost`] state, for diagnostics and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginState {
    /// No process has been spawned yet (or idle shutdown was completed and the
    /// next request will respawn).
    Unspawned,
    /// A child process is alive and ready (or busy with a request).
    Live,
    /// Last spawn/handshake/request failed.  The next request will retry.
    Failed { reason: String },
    /// Too many consecutive failures within the quarantine window.  Requests
    /// return [`Error::Quarantined`] immediately until the cooldown expires or
    /// `reset_quarantine` is called.
    Quarantined { reason: String },
}

// ── Atomic state discriminants (lock-free snapshot) ──────────────────────────

/// Encoded in [`PluginHost::state_atomic`] to allow lock-free reads of the
/// current coarse state for diagnostics (e.g. `GET /api/plugins`) that must
/// never block behind an in-flight bulk import.
const ATOMIC_UNSPAWNED: u8 = 0;
const ATOMIC_LIVE: u8 = 1;
const ATOMIC_FAILED: u8 = 2;
const ATOMIC_QUARANTINED: u8 = 3;

// ── Configuration ─────────────────────────────────────────────────────────────

/// Configurable timeouts and thresholds for a [`PluginHost`].
///
/// All durations have sane defaults matching the spec.
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// Maximum time to wait for the `initialized` response.  Default: 10 s.
    pub handshake_timeout: Duration,
    /// Per-request timeout for `tags_for` / `process` / `shutdown`.  Default: 30 s.
    pub request_timeout: Duration,
    /// Maximum idle time between `bulk_import` messages before killing the
    /// child.  Default: 120 s.
    pub bulk_import_idle_timeout: Duration,
    /// After this much time with no in-flight request, a lazy idle shutdown is
    /// initiated on the next call.  Default: 300 s.
    pub idle_shutdown_timeout: Duration,
    /// Time after closing stdin before escalating to SIGKILL.  Default: 5 s.
    pub shutdown_grace: Duration,
    /// How many consecutive failures trigger quarantine.  Default: 3.
    pub quarantine_threshold: u32,
    /// The window in which consecutive failures accumulate toward quarantine.
    /// A gap longer than this resets the streak.  Default: 60 s.
    pub quarantine_window: Duration,
    /// How long to keep the plugin quarantined before auto-clearing.
    /// Default: 300 s.
    pub quarantine_cooldown: Duration,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            handshake_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(30),
            bulk_import_idle_timeout: Duration::from_secs(120),
            idle_shutdown_timeout: Duration::from_secs(300),
            shutdown_grace: Duration::from_secs(5),
            quarantine_threshold: 3,
            quarantine_window: Duration::from_secs(60),
            quarantine_cooldown: Duration::from_secs(300),
        }
    }
}

// ── Internal state ────────────────────────────────────────────────────────────

/// Message produced by the stdout reader thread.
#[derive(Debug)]
enum ReaderMsg {
    /// A successfully decoded inbound message.
    Message(InboundMessage),
    /// A line that exceeded the maximum permitted length.
    OversizedLine(usize),
    /// A line that could not be decoded (bad UTF-8 / bad JSON / bad shape).
    /// Carries the codec error text for a truthful diagnostic.
    DecodeError(String),
    /// The child's stdout reached EOF (process exited or pipe closed).
    Eof,
}

/// Data for a live (running) child process.
struct LiveChild {
    child: Child,
    stdin: ChildStdin,
    /// Inbound messages from the stdout reader thread.
    rx: mpsc::Receiver<ReaderMsg>,
    /// When the most recent completed request finished.
    last_use: Instant,
}

struct FailedState {
    reason: String,
}

struct QuarantineState {
    reason: String,
    since: Instant,
}

enum ChildState {
    Unspawned,
    Live(LiveChild),
    Failed(FailedState),
    Quarantined(QuarantineState),
}

/// Tracks consecutive failures to decide when to quarantine.
struct FailureTracker {
    consecutive: u32,
    first_at: Option<Instant>,
}

impl FailureTracker {
    fn new() -> Self {
        Self {
            consecutive: 0,
            first_at: None,
        }
    }

    /// Record one failure.  Resets the streak if the quarantine window has
    /// expired since the first failure in the current streak.
    fn record_failure(&mut self, window: Duration) {
        if let Some(first) = self.first_at {
            if first.elapsed() >= window {
                self.consecutive = 0;
                self.first_at = None;
            }
        }
        self.consecutive += 1;
        if self.consecutive == 1 {
            self.first_at = Some(Instant::now());
        }
    }

    /// Whether `consecutive` has reached the quarantine threshold.
    /// Must be called immediately after `record_failure`.
    fn should_quarantine(&self, threshold: u32) -> bool {
        self.consecutive >= threshold
    }

    fn reset(&mut self) {
        self.consecutive = 0;
        self.first_at = None;
    }
}

struct Inner {
    state: ChildState,
    failure_tracker: FailureTracker,
    next_id: u64,
}

// ── PluginHost ────────────────────────────────────────────────────────────────

/// Owns a single external plugin child process and exposes blocking
/// request/response calls.
///
/// Cheap to construct; spawning happens lazily on the first call.
pub struct PluginHost {
    manifest: Manifest,
    /// Called at each spawn to obtain the current resolved settings map
    /// (non-secret from DB + secrets from keyring/file).  Using a resolver
    /// rather than a static map ensures that a value changed via
    /// `naiad plugin config` takes effect on the next respawn without
    /// restarting the daemon.
    settings_resolver: Arc<dyn SettingsResolver>,
    config: HostConfig,
    inner: Mutex<Inner>,
    /// Lock-free coarse state for diagnostics.  One of the `ATOMIC_*` consts.
    /// Updated atomically on every state transition so `GET /api/plugins` never
    /// blocks behind an in-flight bulk import.
    state_atomic: AtomicU8,
    /// The reason string for the current `Failed`/`Quarantined` state (empty
    /// otherwise), kept in a **dedicated** small mutex — separate from `inner`,
    /// which may be held for the whole duration of a bulk import.  Updated in
    /// lockstep with `state_atomic` on every transition (see `sync_atomic`), so
    /// `state_snapshot()` can surface the failure reason to `GET /api/plugins`
    /// without ever blocking on the request mutex.  Held only for the length of
    /// an `Arc` clone/store, so it never contends with a long-running request.
    last_reason: Mutex<Arc<str>>,
}

impl PluginHost {
    /// Create a new `PluginHost` with a static pre-resolved settings map.
    ///
    /// The child is **not** spawned yet; spawning is lazy on the first call.
    ///
    /// This is the M3-compatible constructor.  M4 callers that want settings
    /// to be re-resolved on each respawn (picking up DB/keyring changes) should
    /// use [`PluginHost::with_resolver`].
    #[must_use]
    pub fn new(manifest: Manifest, settings: HashMap<String, Value>, config: HostConfig) -> Self {
        Self::with_resolver(manifest, Arc::new(StaticSettingsResolver(settings)), config)
    }

    /// Create a new `PluginHost` backed by a `SettingsResolver`.
    ///
    /// The resolver is called at each spawn (just before the `initialize`
    /// handshake) to obtain the current settings map, so changes written via
    /// `naiad plugin config` take effect on the next respawn without restarting
    /// the daemon.
    #[must_use]
    pub fn with_resolver(
        manifest: Manifest,
        settings_resolver: Arc<dyn SettingsResolver>,
        config: HostConfig,
    ) -> Self {
        Self {
            manifest,
            settings_resolver,
            config,
            inner: Mutex::new(Inner {
                state: ChildState::Unspawned,
                failure_tracker: FailureTracker::new(),
                next_id: 1, // id=0 is reserved for initialize
            }),
            state_atomic: AtomicU8::new(ATOMIC_UNSPAWNED),
            last_reason: Mutex::new(Arc::from("")),
        }
    }

    // ── Public accessors ──────────────────────────────────────────────────────

    /// The manifest this host was constructed from.
    #[must_use]
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    // ── Public state query ────────────────────────────────────────────────────

    /// Lock-free coarse state snapshot for diagnostics (e.g. `GET /api/plugins`).
    ///
    /// Returns one of `Unspawned`, `Live`, `Failed { reason }`, or
    /// `Quarantined { reason }`.  The `reason` is read from the dedicated
    /// `last_reason` mutex (never the request mutex), so this stays non-blocking
    /// even while a bulk import holds `inner`.  `reason` is empty for
    /// `Unspawned`/`Live`.
    #[must_use]
    pub fn state_snapshot(&self) -> PluginState {
        match self.state_atomic.load(Ordering::Acquire) {
            ATOMIC_LIVE => PluginState::Live,
            ATOMIC_FAILED => PluginState::Failed {
                reason: self.reason_snapshot(),
            },
            ATOMIC_QUARANTINED => PluginState::Quarantined {
                reason: self.reason_snapshot(),
            },
            _ => PluginState::Unspawned,
        }
    }

    /// Read the current failure reason from the dedicated lock-free store.
    fn reason_snapshot(&self) -> String {
        self.last_reason.lock().unwrap().to_string()
    }

    /// Snapshot of the current state (for tests and diagnostics).
    ///
    /// Blocks on the `PluginHost` mutex — do not call from hot paths that may
    /// be held by an in-flight bulk import.  Use [`PluginHost::state_snapshot`]
    /// for lock-free diagnostics.
    #[must_use]
    pub fn state(&self) -> PluginState {
        let inner = self.inner.lock().unwrap();
        match &inner.state {
            ChildState::Unspawned => PluginState::Unspawned,
            ChildState::Live(_) => PluginState::Live,
            ChildState::Failed(fs) => PluginState::Failed {
                reason: fs.reason.clone(),
            },
            ChildState::Quarantined(qs) => PluginState::Quarantined {
                reason: qs.reason.clone(),
            },
        }
    }

    /// Update the lock-free atomic to match `state`.  Call whenever `inner.state`
    /// transitions so the two representations stay in sync.
    fn sync_atomic(&self, state: &ChildState) {
        let (discriminant, reason): (u8, Arc<str>) = match state {
            ChildState::Unspawned => (ATOMIC_UNSPAWNED, Arc::from("")),
            ChildState::Live(_) => (ATOMIC_LIVE, Arc::from("")),
            ChildState::Failed(fs) => (ATOMIC_FAILED, Arc::from(fs.reason.as_str())),
            ChildState::Quarantined(qs) => (ATOMIC_QUARANTINED, Arc::from(qs.reason.as_str())),
        };
        // Publish the reason before the discriminant so a reader that observes
        // FAILED/QUARANTINED always sees the matching (or newer) reason.
        *self.last_reason.lock().unwrap() = reason;
        self.state_atomic.store(discriminant, Ordering::Release);
    }

    /// Clear a quarantine so the plugin will be retried on the next call.
    pub fn reset_quarantine(&self) {
        let mut inner = self.inner.lock().unwrap();
        if matches!(inner.state, ChildState::Quarantined(_)) {
            tracing::info!(
                target: "plugin",
                plugin = %self.manifest.id,
                "quarantine cleared"
            );
            inner.state = ChildState::Unspawned;
            self.sync_atomic(&inner.state);
            inner.failure_tracker.reset();
        }
    }

    // ── Request/response ──────────────────────────────────────────────────────

    /// Send a request and await a single response, with the configured
    /// `request_timeout`.
    ///
    /// `log` notifications received while waiting are forwarded to tracing and
    /// the timeout resets (per the spec: "per-request timeout resets on any
    /// line received").
    ///
    /// On timeout or protocol violation the child is killed and state
    /// transitions to `Failed` (or `Quarantined`).
    ///
    /// # Errors
    /// See [`Error`].
    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        let mut inner = self.inner.lock().unwrap();
        self.ensure_ready_locked(&mut inner)?;

        let id = inner.next_id;
        inner.next_id += 1;

        let req = Request {
            id,
            method: method.to_owned(),
            params,
        };
        let bytes = codec::encode_request(&req)?;

        // Write to stdin.  Borrow live child first.  A write failure almost
        // always means the child already exited (EPIPE); we MUST kill+reap and
        // transition out of `Live` here, otherwise the state machine believes a
        // dead child is `Live`, its zombie is never reaped, and every future
        // call fails the same write with no path to respawn.
        let write_res = {
            let live = live_child_mut(&mut inner);
            live.stdin
                .write_all(&bytes)
                .and_then(|()| live.stdin.flush())
        };
        if let Err(e) = write_res {
            let reason = format!("write to plugin stdin failed: {e}");
            self.kill_and_mark_failed(&mut inner, reason.clone());
            return Err(Error::Io(reason));
        }

        // Wait for a response, skipping log notifications and resetting the
        // deadline on every received message.
        let timeout = self.config.request_timeout;
        let deadline = Instant::now() + timeout;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let reason = format!("request timeout after {timeout:?}");
                self.kill_and_mark_failed(&mut inner, reason);
                return Err(Error::RequestTimeout);
            }

            let live = live_child_mut(&mut inner);
            let msg = live.rx.recv_timeout(remaining);

            match msg {
                Ok(ReaderMsg::Message(InboundMessage::Notification(n))) => {
                    // A plain request (tags_for / process / shutdown) has no
                    // productive intermediate messages — only out-of-band `log`
                    // notifications may arrive.  The deadline is therefore
                    // ABSOLUTE and is NOT reset here: resetting on log lines would
                    // let a malicious/broken child defeat the request timeout
                    // entirely by emitting a log line just under the deadline
                    // forever, hanging this call (and, via the held mutex, every
                    // other operation on the plugin) indefinitely.  The spec's
                    // "reset on any line for that request" rule applies to
                    // bulk_import batch/progress (see `stream`), not here.
                    handle_notification(&n, &self.manifest.id);
                }

                Ok(ReaderMsg::Message(InboundMessage::Response(r))) => {
                    if r.id != id {
                        let reason = format!("response id mismatch: expected {id}, got {}", r.id);
                        self.kill_and_mark_failed(&mut inner, reason.clone());
                        return Err(Error::Protocol(reason));
                    }
                    live_child_mut(&mut inner).last_use = Instant::now();
                    return Ok(r.result);
                }

                Ok(ReaderMsg::Message(InboundMessage::Error(e))) => {
                    if e.id != id {
                        let reason =
                            format!("error response id mismatch: expected {id}, got {}", e.id);
                        self.kill_and_mark_failed(&mut inner, reason.clone());
                        return Err(Error::Protocol(reason));
                    }
                    // Application-level error — child is still alive.
                    live_child_mut(&mut inner).last_use = Instant::now();
                    return Err(Error::PluginError {
                        code: e.error.code,
                        message: e.error.message,
                        retryable: e.error.retryable,
                    });
                }

                Ok(ReaderMsg::OversizedLine(n)) => {
                    let reason = format!("protocol violation: oversized line ({n} bytes)");
                    self.kill_and_mark_failed(&mut inner, reason.clone());
                    return Err(Error::Protocol(reason));
                }

                Ok(ReaderMsg::DecodeError(e)) => {
                    let reason = format!("protocol violation: {e}");
                    self.kill_and_mark_failed(&mut inner, reason.clone());
                    return Err(Error::Protocol(reason));
                }

                Ok(ReaderMsg::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let reason = "child process exited unexpectedly".to_owned();
                    self.kill_and_mark_failed(&mut inner, reason);
                    return Err(Error::ChildDied);
                }

                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let reason = format!("request timeout after {timeout:?}");
                    self.kill_and_mark_failed(&mut inner, reason);
                    return Err(Error::RequestTimeout);
                }
            }
        }
    }

    /// Stream a `bulk_import` request.
    ///
    /// Reads `batch` and `progress` notifications until a terminal response
    /// (or error) arrives.  Each received line resets the inter-message idle
    /// timeout.
    ///
    /// # Errors
    /// See [`Error`].
    pub fn stream(
        &self,
        params: Value,
        sink: &mut dyn naiad_plugin::Sink,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<naiad_plugin::ImportStats> {
        let mut inner = self.inner.lock().unwrap();
        self.ensure_ready_locked(&mut inner)?;

        let id = inner.next_id;
        inner.next_id += 1;

        let req = Request {
            id,
            method: "bulk_import".to_owned(),
            params,
        };
        let bytes = codec::encode_request(&req)?;

        // See `call`: a write failure means the child is gone; kill+reap and
        // leave `Live` so we do not accumulate a zombie or wedge in `Live`.
        let write_res = {
            let live = live_child_mut(&mut inner);
            live.stdin
                .write_all(&bytes)
                .and_then(|()| live.stdin.flush())
        };
        if let Err(e) = write_res {
            let reason = format!("write to plugin stdin failed: {e}");
            self.kill_and_mark_failed(&mut inner, reason.clone());
            return Err(Error::Io(reason));
        }

        let idle_timeout = self.config.bulk_import_idle_timeout;
        let plugin_id = self.manifest.id.clone();

        loop {
            let live = live_child_mut(&mut inner);
            match live.rx.recv_timeout(idle_timeout) {
                Ok(ReaderMsg::Message(InboundMessage::Notification(n))) => {
                    match n.method.as_str() {
                        "batch" => {
                            match process_batch(&n.params, sink, &plugin_id) {
                                Ok(()) => {}
                                // Sink error: kill child WITHOUT quarantine credit
                                // (the fault is the DB, not the plugin).
                                Err(e @ Error::SinkError(_)) => {
                                    self.kill_for_sink_error(&mut inner);
                                    return Err(e);
                                }
                                // Any non-sink error out of `process_batch` is a
                                // protocol/plugin fault (bad batch data). Kill and
                                // count it toward quarantine so the child cannot be
                                // left `Live` with unconsumed stream lines still in
                                // the reader channel (which would desync the next
                                // request). Mirrors the DecodeError/Oversized arms.
                                Err(other) => {
                                    self.kill_and_mark_failed(
                                        &mut inner,
                                        format!("bulk_import batch processing failed: {other}"),
                                    );
                                    return Err(other);
                                }
                            }
                        }
                        "progress" => {
                            let done = n.params["done"].as_u64().unwrap_or(0);
                            let total = n.params["total"].as_u64();
                            on_progress(done, total);
                        }
                        "log" => {
                            handle_notification(&n, &plugin_id);
                        }
                        other => {
                            tracing::warn!(
                                target: "plugin",
                                plugin = %plugin_id,
                                "unexpected notification {:?} during bulk_import",
                                other
                            );
                        }
                    }
                }

                Ok(ReaderMsg::Message(InboundMessage::Response(r))) => {
                    if r.id != id {
                        let reason = format!(
                            "bulk_import terminal response id mismatch: expected {id}, got {}",
                            r.id
                        );
                        self.kill_and_mark_failed(&mut inner, reason.clone());
                        return Err(Error::Protocol(reason));
                    }
                    live_child_mut(&mut inner).last_use = Instant::now();
                    return parse_import_stats(&r.result);
                }

                Ok(ReaderMsg::Message(InboundMessage::Error(e))) => {
                    if e.id != id {
                        let reason = "bulk_import error id mismatch".to_owned();
                        self.kill_and_mark_failed(&mut inner, reason.clone());
                        return Err(Error::Protocol(reason));
                    }
                    // Child is still alive; partial commit semantics apply.
                    live_child_mut(&mut inner).last_use = Instant::now();
                    return Err(Error::PluginError {
                        code: e.error.code,
                        message: e.error.message,
                        retryable: e.error.retryable,
                    });
                }

                Ok(ReaderMsg::OversizedLine(n)) => {
                    let reason = format!(
                        "protocol violation: oversized line ({n} bytes) during bulk_import"
                    );
                    self.kill_and_mark_failed(&mut inner, reason.clone());
                    return Err(Error::Protocol(reason));
                }

                Ok(ReaderMsg::DecodeError(e)) => {
                    let reason = format!("protocol violation during bulk_import: {e}");
                    self.kill_and_mark_failed(&mut inner, reason.clone());
                    return Err(Error::Protocol(reason));
                }

                Ok(ReaderMsg::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let reason = "child process exited during bulk_import".to_owned();
                    self.kill_and_mark_failed(&mut inner, reason);
                    return Err(Error::ChildDied);
                }

                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let reason = format!("bulk_import idle timeout after {idle_timeout:?}");
                    self.kill_and_mark_failed(&mut inner, reason);
                    return Err(Error::BulkImportIdleTimeout);
                }
            }
        }
    }

    // ── Shutdown ──────────────────────────────────────────────────────────────

    /// Request a graceful shutdown, then escalate to SIGKILL if needed.
    ///
    /// Does nothing if no child is running.
    pub fn shutdown(&self) {
        let mut inner = self.inner.lock().unwrap();
        let prev = std::mem::replace(&mut inner.state, ChildState::Unspawned);
        self.sync_atomic(&inner.state);
        if let ChildState::Live(live) = prev {
            tracing::info!(
                target: "plugin",
                plugin = %self.manifest.id,
                "initiating graceful shutdown"
            );
            self.do_graceful_shutdown(live);
        }
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    /// Ensure the child is alive and ready for a request.
    ///
    /// Handles:
    /// - Lazy idle-timeout check: if the last request was `> idle_shutdown_timeout`
    ///   ago, do a graceful shutdown first, then fall through to respawn.
    /// - Quarantine cooldown expiry.
    /// - Spawning + handshaking if `Unspawned` or `Failed`.
    fn ensure_ready_locked(&self, inner: &mut Inner) -> Result<()> {
        // Lazy idle check.
        let needs_idle_shutdown = if let ChildState::Live(lc) = &inner.state {
            lc.last_use.elapsed() >= self.config.idle_shutdown_timeout
        } else {
            false
        };
        if needs_idle_shutdown {
            tracing::info!(
                target: "plugin",
                plugin = %self.manifest.id,
                "idle timeout elapsed; doing graceful shutdown before respawn"
            );
            let prev = std::mem::replace(&mut inner.state, ChildState::Unspawned);
            self.sync_atomic(&inner.state);
            if let ChildState::Live(lc) = prev {
                self.do_graceful_shutdown(lc);
            }
        }

        // Quarantine cooldown check.
        let quarantine_expired = if let ChildState::Quarantined(qs) = &inner.state {
            if qs.since.elapsed() >= self.config.quarantine_cooldown {
                true
            } else {
                return Err(Error::Quarantined(qs.reason.clone()));
            }
        } else {
            false
        };
        if quarantine_expired {
            tracing::info!(
                target: "plugin",
                plugin = %self.manifest.id,
                "quarantine cooldown expired; clearing for retry"
            );
            inner.state = ChildState::Unspawned;
            self.sync_atomic(&inner.state);
            inner.failure_tracker.reset();
        }

        match &inner.state {
            ChildState::Live(_) => Ok(()),
            ChildState::Unspawned | ChildState::Failed(_) => self.try_spawn(inner),
            ChildState::Quarantined(qs) => Err(Error::Quarantined(qs.reason.clone())),
        }
    }

    /// Spawn the child, perform the handshake, and set state to `Live`.
    ///
    /// On any failure sets state to `Failed` or `Quarantined` and returns
    /// an error.
    fn try_spawn(&self, inner: &mut Inner) -> Result<()> {
        let exec = &self.manifest.exec;
        let argv0 = &exec[0];

        // Bare = no path separator → OS PATH lookup; path-y → relative to the
        // plugin dir.
        let is_bare =
            !(argv0.contains(std::path::MAIN_SEPARATOR) || (cfg!(windows) && argv0.contains('/')));

        // Determine the runtime: declared via `[entry].runtime`, or inferred
        // from a legacy bare interpreter argv0 (`exec = ["python3", ...]`) so
        // existing manifests get verified resolution without edits. A bare
        // spawn check is not enough: on Windows `python3` is typically the
        // Store alias stub, which spawns fine and then dies — the resolver in
        // `crate::runtime` verifies candidates by executing a canary.
        let runtime_tail: Option<(crate::runtime::Runtime, &[String])> = match self.manifest.runtime
        {
            Some(rt) => Some((rt, &exec[..])),
            None if is_bare => {
                crate::runtime::Runtime::from_legacy_argv0(argv0).map(|rt| (rt, &exec[1..]))
            }
            None => None,
        };

        let (program, args): (PathBuf, Vec<String>) = match runtime_tail {
            Some((rt, tail)) => {
                let (interp, _version) = match crate::runtime::resolve(rt) {
                    Ok(hit) => hit,
                    Err(reason) => {
                        self.record_failure_set_state(inner, reason.clone());
                        return Err(Error::Spawn(reason));
                    }
                };
                let mut args: Vec<String> = interp[1..].to_vec();
                args.extend(tail.iter().cloned());
                (PathBuf::from(&interp[0]), args)
            }
            None => {
                let program = if is_bare {
                    PathBuf::from(argv0)
                } else {
                    self.manifest.dir.join(argv0)
                };
                (program, exec[1..].to_vec())
            }
        };

        tracing::info!(
            target: "plugin",
            plugin = %self.manifest.id,
            "spawning {:?} {:?}",
            program,
            args
        );

        let mut cmd = Command::new(&program);
        cmd.args(&args);
        for (k, v) in &self.manifest.env {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Set working directory to the plugin dir so relative paths in the
        // plugin script work correctly.
        if !self.manifest.dir.as_os_str().is_empty() {
            cmd.current_dir(&self.manifest.dir);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let reason = format!("spawn failed: {e}");
                self.record_failure_set_state(inner, reason.clone());
                return Err(Error::Spawn(reason));
            }
        };

        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");

        // Start reader threads.
        let (tx, rx) = mpsc::sync_channel::<ReaderMsg>(64);
        spawn_stdout_reader(stdout, tx, self.manifest.id.clone());
        spawn_stderr_reader(stderr, self.manifest.id.clone());

        let mut live = LiveChild {
            child,
            stdin,
            rx,
            last_use: Instant::now(),
        };

        match self.do_handshake(&mut live) {
            Ok(()) => {
                tracing::info!(
                    target: "plugin",
                    plugin = %self.manifest.id,
                    "handshake complete"
                );
                inner.failure_tracker.reset();
                inner.state = ChildState::Live(live);
                self.sync_atomic(&inner.state);
                Ok(())
            }
            Err(e) => {
                tracing::error!(
                    target: "plugin",
                    plugin = %self.manifest.id,
                    "handshake failed: {e}"
                );
                let _ = live.child.kill();
                let _ = live.child.wait();
                let reason = e.to_string();
                self.record_failure_set_state(inner, reason);
                Err(e)
            }
        }
    }

    /// Send `initialize`, wait for `initialized`, validate per the spec.
    fn do_handshake(&self, live: &mut LiveChild) -> Result<()> {
        // Resolve settings at spawn time so changes written via
        // `naiad plugin config` take effect on the next respawn.
        let settings = self
            .settings_resolver
            .resolve(&self.manifest)
            .map_err(|e| match e {
                SettingsError::Required { key } => Error::RequiredSettingMissing(key),
                other => Error::SettingsResolution(other.to_string()),
            })?;

        // Redact secret values before logging (they must never appear in logs).
        let redacted = redact_settings(&settings, &self.manifest.settings_schema);
        tracing::debug!(
            target: "plugin",
            plugin = %self.manifest.id,
            settings = ?redacted,
            "sending initialize handshake"
        );

        let params = InitializeParams {
            protocol_major: PLUGIN_PROTOCOL.0,
            protocol_minor: PLUGIN_PROTOCOL.1,
            plugin_id: self.manifest.id.clone(),
            host: HostInfo {
                name: "naiad".into(),
                version: env!("CARGO_PKG_VERSION").into(),
            },
            settings,
        };

        let params_val = serde_json::to_value(&params)
            .map_err(|e| Error::Codec(format!("serialize InitializeParams: {e}")))?;

        let req = Request {
            id: 0,
            method: "initialize".to_owned(),
            params: params_val,
        };
        let bytes = codec::encode_request(&req)?;

        live.stdin
            .write_all(&bytes)
            .and_then(|()| live.stdin.flush())
            .map_err(|e| Error::Io(format!("write initialize request: {e}")))?;

        // Wait for initialized response within handshake_timeout.
        let timeout = self.config.handshake_timeout;
        let deadline = Instant::now() + timeout;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::HandshakeTimeout);
            }

            match live.rx.recv_timeout(remaining) {
                Ok(ReaderMsg::Message(InboundMessage::Response(r))) => {
                    if r.id != 0 {
                        return Err(Error::Protocol(format!(
                            "initialize response had id={}, expected 0",
                            r.id
                        )));
                    }
                    let result: InitializedResult =
                        serde_json::from_value(r.result).map_err(|e| {
                            Error::Protocol(format!("malformed initialized result: {e}"))
                        })?;
                    crate::protocol::validate_handshake(
                        &result,
                        &self.manifest.id,
                        self.manifest.capabilities,
                    )?;
                    return Ok(());
                }

                Ok(ReaderMsg::Message(InboundMessage::Error(e))) => {
                    return Err(Error::HandshakeRejected {
                        code: e.error.code,
                        message: e.error.message,
                    });
                }

                Ok(ReaderMsg::Message(InboundMessage::Notification(n))) => {
                    // Log notifications may arrive before the `initialized`
                    // response.  The handshake deadline is ABSOLUTE and is NOT
                    // reset here — otherwise a child that never completes the
                    // handshake could hold the spawn open forever by emitting a
                    // log line just under the deadline on a loop.
                    handle_notification(&n, &self.manifest.id);
                }

                Ok(ReaderMsg::OversizedLine(n)) => {
                    return Err(Error::Protocol(format!(
                        "oversized line ({n} bytes) during handshake"
                    )));
                }

                Ok(ReaderMsg::DecodeError(e)) => {
                    return Err(Error::Protocol(format!(
                        "protocol violation during handshake: {e}"
                    )));
                }

                Ok(ReaderMsg::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(Error::Protocol(
                        "child exited before completing handshake".into(),
                    ));
                }

                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(Error::HandshakeTimeout);
                }
            }
        }
    }

    /// Kill the child (if alive) **without** counting it as a plugin failure.
    ///
    /// Used when a `Sink` error (DB failure) causes the bulk_import stream to
    /// be aborted.  The fault is the sink's, not the plugin's, so the failure
    /// tracker must not be incremented and quarantine must not be triggered.
    ///
    /// After killing, state transitions to `Unspawned` so the next request
    /// respawns the child cleanly.
    fn kill_for_sink_error(&self, inner: &mut Inner) {
        let prev = std::mem::replace(&mut inner.state, ChildState::Unspawned);
        if let ChildState::Live(mut lc) = prev {
            drop(lc.stdin);
            drop(lc.rx);
            let _ = lc.child.kill();
            let _ = lc.child.wait();
        }
        inner.state = ChildState::Unspawned;
        self.sync_atomic(&inner.state);
        tracing::info!(
            target: "plugin",
            plugin = %self.manifest.id,
            "child killed due to sink error (not counted toward quarantine)"
        );
    }

    /// Kill (if still alive) and mark as Failed/Quarantined.
    fn kill_and_mark_failed(&self, inner: &mut Inner, reason: String) {
        let prev = std::mem::replace(&mut inner.state, ChildState::Unspawned);
        // Atomic is updated by record_failure_set_state below; the intermediate
        // Unspawned here is transient and never observed by state_snapshot().
        if let ChildState::Live(mut lc) = prev {
            // Drop stdin and rx first so the reader thread unblocks.
            drop(lc.stdin);
            drop(lc.rx);
            let _ = lc.child.kill();
            let _ = lc.child.wait();
        }
        self.record_failure_set_state(inner, reason);
    }

    /// Record one failure in the tracker and set state to Failed or Quarantined.
    fn record_failure_set_state(&self, inner: &mut Inner, reason: String) {
        inner
            .failure_tracker
            .record_failure(self.config.quarantine_window);
        if inner
            .failure_tracker
            .should_quarantine(self.config.quarantine_threshold)
        {
            tracing::error!(
                target: "plugin",
                plugin = %self.manifest.id,
                consecutive = inner.failure_tracker.consecutive,
                "plugin quarantined: {reason}"
            );
            inner.state = ChildState::Quarantined(QuarantineState {
                reason,
                since: Instant::now(),
            });
        } else {
            tracing::warn!(
                target: "plugin",
                plugin = %self.manifest.id,
                consecutive = inner.failure_tracker.consecutive,
                "plugin failed: {reason}"
            );
            inner.state = ChildState::Failed(FailedState { reason });
        }
        self.sync_atomic(&inner.state);
    }

    /// Perform the graceful-shutdown protocol, then escalate to force-kill if
    /// the child does not exit within the grace period.
    ///
    /// Sequence (per spec):
    /// 1. Send `{"id": N, "method": "shutdown"}`.
    /// 2. Drain responses up to `shutdown_grace`.
    /// 3. Drop stdin (EOF signal to the child).
    /// 4. Poll `child.try_wait` for up to `shutdown_grace`.
    /// 5. SIGKILL (via `Child::kill`) + reap.
    fn do_graceful_shutdown(&self, mut live: LiveChild) {
        let id = u64::MAX; // sentinel for shutdown
        let req = Request {
            id,
            method: "shutdown".to_owned(),
            params: Value::Null,
        };

        if let Ok(bytes) = codec::encode_request(&req) {
            let _ = live.stdin.write_all(&bytes);
            let _ = live.stdin.flush();
        }

        // Wait for the shutdown response.
        let grace = self.config.shutdown_grace;
        let drain_deadline = Instant::now() + grace;
        loop {
            let remaining = drain_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match live.rx.recv_timeout(remaining) {
                Ok(ReaderMsg::Message(InboundMessage::Response(r))) if r.id == id => break,
                Ok(_) => continue, // skip other messages
                Err(_) => break,
            }
        }

        // Close stdin → child should exit on EOF.
        drop(live.stdin);
        drop(live.rx);

        // Poll for exit.
        let poll_deadline = Instant::now() + grace;
        while Instant::now() < poll_deadline {
            match live.child.try_wait() {
                Ok(Some(_)) => return, // exited cleanly
                Ok(None) => thread::sleep(Duration::from_millis(50)),
                Err(_) => break,
            }
        }

        // Grace period expired — send SIGTERM (Unix) or skip to SIGKILL (Windows).
        tracing::warn!(
            target: "plugin",
            plugin = %self.manifest.id,
            "child did not exit within grace period; escalating to kill"
        );
        send_sigterm(live.child.id());

        // Wait 2 s after SIGTERM before SIGKILL.
        let sigkill_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < sigkill_deadline {
            match live.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => thread::sleep(Duration::from_millis(50)),
                Err(_) => break,
            }
        }

        let _ = live.child.kill();
        let _ = live.child.wait();
    }
}

impl Drop for PluginHost {
    /// Defense-in-depth: force-kill and reap any live child when the host is
    /// dropped.  Normal paths call [`PluginHost::shutdown`] explicitly; this
    /// guarantees no zombie processes if a `PluginHost` is dropped without a
    /// prior explicit shutdown (e.g. during a daemon panic or an early-exit path
    /// in a test).
    fn drop(&mut self) {
        // `get_mut` succeeds only when no other thread holds the mutex — which is
        // guaranteed here because we have `&mut self` (exclusive ownership).
        let inner = match self.inner.get_mut() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        if let ChildState::Live(ref mut lc) = inner.state {
            let _ = lc.child.kill();
            let _ = lc.child.wait();
        }
    }
}

// ── Platform kill helpers ─────────────────────────────────────────────────────

/// Send SIGTERM on Unix via `kill -15 <pid>`.  No-op on non-Unix (where
/// `Child::kill` already does `TerminateProcess`).
#[cfg(unix)]
fn send_sigterm(pid: u32) {
    let _ = Command::new("kill")
        .args(["-15", &pid.to_string()])
        .status();
}

#[cfg(not(unix))]
fn send_sigterm(_pid: u32) {}

// ── Reader threads ────────────────────────────────────────────────────────────

/// Spawn a thread that reads lines from `stdout`, decodes each as an
/// [`InboundMessage`], and sends it through `tx`.
///
/// Exits when the pipe closes (EOF) or the receiver is dropped.
fn spawn_stdout_reader(
    stdout: std::process::ChildStdout,
    tx: mpsc::SyncSender<ReaderMsg>,
    plugin_id: String,
) {
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::with_capacity(4096);
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) => {
                    let _ = tx.send(ReaderMsg::Eof);
                    return;
                }
                Ok(_) => {
                    // Strip trailing \n / \r\n.
                    while buf.last() == Some(&b'\n') || buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                    if buf.len() > codec::MAX_LINE_BYTES {
                        let n = buf.len();
                        tracing::error!(
                            target: "plugin",
                            plugin = %plugin_id,
                            "oversized stdout line: {n} bytes"
                        );
                        let _ = tx.send(ReaderMsg::OversizedLine(n));
                        return; // protocol violation — stop reading
                    }
                    match codec::decode_line(&buf) {
                        Ok(msg) => {
                            if tx.send(ReaderMsg::Message(msg)).is_err() {
                                return; // host dropped the receiver
                            }
                        }
                        Err(e) => {
                            tracing::error!(
                                target: "plugin",
                                plugin = %plugin_id,
                                "protocol violation on stdout: {e}"
                            );
                            let _ = tx.send(ReaderMsg::DecodeError(e.to_string()));
                            return;
                        }
                    }
                }
                Err(e) => {
                    tracing::debug!(
                        target: "plugin",
                        plugin = %plugin_id,
                        "stdout read error: {e}"
                    );
                    let _ = tx.send(ReaderMsg::Eof);
                    return;
                }
            }
        }
    });
}

/// Spawn a thread that reads lines from `stderr` and re-emits them as
/// `debug`-level tracing events under `target: "plugin"`.
fn spawn_stderr_reader(stderr: std::process::ChildStderr, plugin_id: String) {
    thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    tracing::debug!(target: "plugin", plugin = %plugin_id, "{l}");
                }
                Err(_) => return,
            }
        }
    });
}

// ── Utility helpers ───────────────────────────────────────────────────────────

/// Borrow the live child mutably.  Panics if state is not `Live` (callers
/// must only call this after `ensure_ready_locked` succeeds).
fn live_child_mut(inner: &mut Inner) -> &mut LiveChild {
    match &mut inner.state {
        ChildState::Live(lc) => lc,
        _ => panic!("live_child_mut called on non-Live state (this is a bug)"),
    }
}

/// Handle a notification, dispatching `log` to tracing and ignoring unknown
/// methods with a `warn`.
fn handle_notification(n: &codec::Notification, plugin_id: &str) {
    if n.method == "log" {
        let level = n.params["level"].as_str().unwrap_or("debug");
        let msg = n.params["message"].as_str().unwrap_or("");
        match level {
            "error" => {
                tracing::error!(target: "plugin", plugin = %plugin_id, "{msg}");
            }
            "warn" => {
                tracing::warn!(target: "plugin", plugin = %plugin_id, "{msg}");
            }
            "info" => {
                tracing::info!(target: "plugin", plugin = %plugin_id, "{msg}");
            }
            _ => {
                tracing::debug!(target: "plugin", plugin = %plugin_id, "{msg}");
            }
        }
    } else {
        tracing::warn!(
            target: "plugin",
            plugin = %plugin_id,
            "unexpected notification method {:?}",
            n.method
        );
    }
}

/// Parse a `batch` notification's params and feed records to `sink`.
fn process_batch(params: &Value, sink: &mut dyn naiad_plugin::Sink, plugin_id: &str) -> Result<()> {
    // Mappings.
    if let Some(mappings) = params["mappings"].as_array() {
        for m in mappings {
            let sha256 = match m["sha256"].as_str() {
                Some(s) => s.to_owned(),
                None => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        "batch mapping missing sha256, skipping"
                    );
                    continue;
                }
            };
            let tag_str = match m["tag"].as_str() {
                Some(s) => s,
                None => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        "batch mapping missing tag, skipping"
                    );
                    continue;
                }
            };
            let tag = match naiad_core::Tag::parse(tag_str) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        "unparseable tag {tag_str:?}: {e}, skipping"
                    );
                    continue;
                }
            };
            let status = parse_record_status(m["status"].as_str().unwrap_or("current"));
            sink.mapping(naiad_plugin::MappingRecord {
                sha256,
                tag,
                status,
            })
            .map_err(|e| Error::SinkError(e.to_string()))?;
        }
    }

    // Relations.
    if let Some(relations) = params["relations"].as_array() {
        for r in relations {
            let kind_str = r["kind"].as_str().unwrap_or("");
            let kind = match kind_str {
                "sibling" => naiad_plugin::RelationKind::Sibling,
                "parent" => naiad_plugin::RelationKind::Parent,
                other => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        "unknown relation kind {other:?}, skipping"
                    );
                    continue;
                }
            };
            let from_str = r["from"].as_str().unwrap_or("");
            let from = match naiad_core::Tag::parse(from_str) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        "unparseable relation.from {from_str:?}: {e}, skipping"
                    );
                    continue;
                }
            };
            let to_str = r["to"].as_str().unwrap_or("");
            let to = match naiad_core::Tag::parse(to_str) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        "unparseable relation.to {to_str:?}: {e}, skipping"
                    );
                    continue;
                }
            };
            let status = parse_record_status(r["status"].as_str().unwrap_or("current"));
            sink.relation(naiad_plugin::RelationRecord {
                kind,
                from,
                to,
                status,
            })
            .map_err(|e| Error::SinkError(e.to_string()))?;
        }
    }

    Ok(())
}

fn parse_record_status(s: &str) -> naiad_plugin::RecordStatus {
    match s {
        "deleted" => naiad_plugin::RecordStatus::Deleted,
        _ => naiad_plugin::RecordStatus::Current,
    }
}

fn parse_import_stats(val: &Value) -> Result<naiad_plugin::ImportStats> {
    Ok(naiad_plugin::ImportStats {
        mappings: val["mappings"].as_u64().unwrap_or(0),
        siblings: val["siblings"].as_u64().unwrap_or(0),
        parents: val["parents"].as_u64().unwrap_or(0),
    })
}
