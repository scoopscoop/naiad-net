//! Error types for `naiad-plugin-host`.

/// All errors that can arise in the plugin host.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    // ── M1 errors ─────────────────────────────────────────────────────────────
    /// A `plugin.toml` field was invalid or missing.
    #[error("manifest error: {0}")]
    Manifest(String),

    /// A framing or codec error (oversized line, bad UTF-8, non-JSON, etc.).
    #[error("codec error: {0}")]
    Codec(String),

    /// A protocol error: unexpected message shape, bad field value, etc.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// Version negotiation failed: protocol major mismatch.
    #[error("version mismatch: plugin speaks protocol major {plugin}, daemon speaks {daemon}")]
    VersionMismatch { plugin: u16, daemon: u16 },

    /// The handshake was structurally valid but the plugin returned an error.
    #[error("handshake rejected by plugin: {code}: {message}")]
    HandshakeRejected { code: String, message: String },

    /// `plugin_id` in the handshake response does not match the manifest.
    #[error("id mismatch: manifest has {manifest:?}, handshake returned {handshake:?}")]
    IdMismatch { manifest: String, handshake: String },

    /// `capabilities` in the handshake response do not match the manifest.
    #[error("capability mismatch: manifest declares {manifest}, handshake returned {handshake}")]
    CapabilityMismatch { manifest: String, handshake: String },

    // ── M2 errors ─────────────────────────────────────────────────────────────
    /// OS failed to spawn the child process.
    #[error("spawn error: {0}")]
    Spawn(String),

    /// I/O error communicating with the child process (stdin/stdout).
    #[error("io error: {0}")]
    Io(String),

    /// The handshake did not complete within the handshake timeout.
    #[error("handshake timed out")]
    HandshakeTimeout,

    /// A request did not receive a response within the request timeout.
    #[error("request timed out")]
    RequestTimeout,

    /// The `bulk_import` stream went idle (no message within the inter-message
    /// idle timeout).
    #[error("bulk_import idle timeout")]
    BulkImportIdleTimeout,

    /// The child process exited unexpectedly (EOF on stdout, or pipe disconnected).
    #[error("child process exited unexpectedly")]
    ChildDied,

    /// The plugin returned an application-level error response.
    #[error("plugin error [{code}]: {message}")]
    PluginError {
        code: String,
        message: String,
        retryable: bool,
    },

    /// The plugin is quarantined due to too many consecutive failures.
    #[error("plugin quarantined: {0}")]
    Quarantined(String),

    // ── M6 errors ─────────────────────────────────────────────────────────────
    /// The `Sink` returned an error while processing a `bulk_import` batch.
    ///
    /// This is a DB/sink failure, not a plugin protocol failure.  The child
    /// is killed to abort the stream but the kill does **not** count toward
    /// quarantine (distinguishing a bad plugin from a bad database).
    #[error("sink error during bulk_import: {0}")]
    SinkError(String),

    // ── M4 errors ─────────────────────────────────────────────────────────────
    /// A required setting has no configured value and no manifest default.
    #[error("required plugin setting missing: {0}")]
    RequiredSettingMissing(String),

    /// Settings resolution failed (store I/O, etc.).
    #[error("settings resolution failed: {0}")]
    SettingsResolution(String),
}

/// Convenience alias.
pub type Result<T> = std::result::Result<T, Error>;
