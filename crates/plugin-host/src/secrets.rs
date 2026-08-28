//! Secret storage for plugin credentials (M4).
//!
//! `secret = true` settings (API keys etc.) are stored separately from
//! non-secret settings to prevent them from appearing in synced files, logs,
//! or environment variables.
//!
//! **Storage hierarchy:**
//!
//! 1. OS keyring (Secret Service / macOS Keychain / Windows Credential Manager)
//!    via the `keyring` crate. Service name `"naiad-plugin"`, account
//!    `"<plugin_id>/<key>"`.
//! 2. Fallback file: `plugins.secrets` beside the DB, JSON, perms 0600. Used
//!    on headless servers where no keyring daemon runs.
//!
//! The daemon warns once at startup when the fallback is active so operators
//! know they are in reduced-security mode.
//!
//! Secrets are **never** in argv, env vars, `naiad.toml`, or the plugin
//! directory. They reach the child process only through the `initialize`
//! handshake over the pipe.
//!
//! `SecretStore` is a trait so tests can substitute an in-memory
//! implementation without needing a real keyring daemon.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json;

// ── Error type ────────────────────────────────────────────────────────────────

/// Error from a secret store operation.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("keyring error: {0}")]
    Keyring(String),
    #[error("file secret store I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("file secret store JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

// ── Trait ─────────────────────────────────────────────────────────────────────

/// Abstract secret store — testable without a real keyring daemon.
///
/// All methods take `&self` (interior mutability for impls that need it).
pub trait SecretStore: Send + Sync + 'static {
    /// Retrieve a secret value, or `None` if not set.
    ///
    /// # Errors
    /// Returns an error if the underlying store is unavailable or corrupted.
    fn get(&self, plugin_id: &str, key: &str) -> Result<Option<String>, SecretError>;

    /// Write a secret value.
    ///
    /// # Errors
    /// Returns an error if the write fails.
    fn set(&self, plugin_id: &str, key: &str, value: &str) -> Result<(), SecretError>;

    /// Delete a secret value. No-op if the key is not set.
    ///
    /// # Errors
    /// Returns an error if the delete fails.
    fn delete(&self, plugin_id: &str, key: &str) -> Result<(), SecretError>;
}

// ── Keyring implementation ─────────────────────────────────────────────────────

/// Keyring-backed secret store using the OS credential manager.
///
/// Service: `"naiad-plugin"`, account: `"<plugin_id>/<key>"`.
pub struct KeyringStore;

impl KeyringStore {
    fn account(plugin_id: &str, key: &str) -> String {
        format!("{plugin_id}/{key}")
    }
}

impl SecretStore for KeyringStore {
    fn get(&self, plugin_id: &str, key: &str) -> Result<Option<String>, SecretError> {
        let account = Self::account(plugin_id, key);
        let entry = keyring::Entry::new("naiad-plugin", &account)
            .map_err(|e| SecretError::Keyring(e.to_string()))?;
        match entry.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(SecretError::Keyring(e.to_string())),
        }
    }

    fn set(&self, plugin_id: &str, key: &str, value: &str) -> Result<(), SecretError> {
        let account = Self::account(plugin_id, key);
        let entry = keyring::Entry::new("naiad-plugin", &account)
            .map_err(|e| SecretError::Keyring(e.to_string()))?;
        entry
            .set_password(value)
            .map_err(|e| SecretError::Keyring(e.to_string()))
    }

    fn delete(&self, plugin_id: &str, key: &str) -> Result<(), SecretError> {
        let account = Self::account(plugin_id, key);
        let entry = keyring::Entry::new("naiad-plugin", &account)
            .map_err(|e| SecretError::Keyring(e.to_string()))?;
        match entry.delete_credential() {
            Ok(()) => Ok(()),
            Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(SecretError::Keyring(e.to_string())),
        }
    }
}

// ── File fallback ─────────────────────────────────────────────────────────────

/// File-backed secret store for headless servers without a keyring daemon.
///
/// Stores secrets in a JSON file (`plugins.secrets`) beside the database with
/// 0600 permissions on Unix. The daemon warns once at startup when this store
/// is active.
///
/// `Debug` shows only the file path, never any stored secrets.
pub struct FileSecretStore {
    path: PathBuf,
    inner: Mutex<()>,
}

impl std::fmt::Debug for FileSecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSecretStore")
            .field("path", &self.path)
            .finish()
    }
}

impl FileSecretStore {
    /// Construct pointing at `path` (typically `<db_dir>/plugins.secrets`).
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            inner: Mutex::new(()),
        }
    }

    /// Read the JSON map from disk, returning an empty map on missing/empty file.
    fn read(&self) -> Result<HashMap<String, String>, SecretError> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => {
                if text.trim().is_empty() {
                    return Ok(HashMap::new());
                }
                let map: HashMap<String, String> = serde_json::from_str(&text)?;
                Ok(map)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// Write the JSON map to disk atomically with 0600 perms.
    fn write(&self, map: &HashMap<String, String>) -> Result<(), SecretError> {
        let text = serde_json::to_string(map)?;
        // Write to a temp file beside the target, then rename (atomic on same fs).
        let tmp = self.path.with_extension("secrets.tmp");
        write_0600(&tmp, text.as_bytes())?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    fn account_key(plugin_id: &str, key: &str) -> String {
        format!("{plugin_id}/{key}")
    }
}

/// Write `bytes` to `path` with 0600 permissions (owner-read-write only).
///
/// On non-Unix platforms the write succeeds but permissions are best-effort.
fn write_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true).mode(0o600);
        let mut file = opts.open(path)?;
        // `mode(0o600)` only applies when the file is newly created. A leftover
        // temp file from a previous crash could pre-exist with looser perms and
        // would then be reused and renamed over the real secrets file, leaking
        // it world-readable. Force 0600 explicitly so the mode holds regardless
        // of whether the file was created or reused.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        std::io::Write::write_all(&mut file, bytes)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)?;
    }
    Ok(())
}

impl SecretStore for FileSecretStore {
    fn get(&self, plugin_id: &str, key: &str) -> Result<Option<String>, SecretError> {
        let _guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let map = self.read()?;
        Ok(map.get(&Self::account_key(plugin_id, key)).cloned())
    }

    fn set(&self, plugin_id: &str, key: &str, value: &str) -> Result<(), SecretError> {
        let _guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = self.read()?;
        map.insert(Self::account_key(plugin_id, key), value.to_owned());
        self.write(&map)
    }

    fn delete(&self, plugin_id: &str, key: &str) -> Result<(), SecretError> {
        let _guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut map = self.read()?;
        map.remove(&Self::account_key(plugin_id, key));
        self.write(&map)
    }
}

// ── Fallback store (keyring → file) ──────────────────────────────────────────

/// Secret store that tries the OS keyring first and falls back to
/// [`FileSecretStore`] on keyring failure.
///
/// A warning is logged at the first fallback use so operators know the file
/// store is active.
pub struct FallbackSecretStore {
    primary: KeyringStore,
    fallback: FileSecretStore,
    warned: OnceLock<()>,
    /// Lazily probed: `true` only when the OS keyring demonstrably persists a
    /// value across entries. See [`Self::keyring_usable`].
    keyring_ok: OnceLock<bool>,
    /// Test-only override: `Some(false)` forces the file fallback without
    /// touching any real keyring.
    keyring_override: Option<bool>,
}

impl FallbackSecretStore {
    /// Create a fallback store.  `secrets_path` is the path to
    /// `plugins.secrets` beside the DB.
    pub fn new(secrets_path: PathBuf) -> Self {
        Self {
            primary: KeyringStore,
            fallback: FileSecretStore::new(secrets_path),
            warned: OnceLock::new(),
            keyring_ok: OnceLock::new(),
            keyring_override: None,
        }
    }

    /// Create a fallback store that never consults the OS keyring — every
    /// operation goes to the file store. For tests.
    #[must_use]
    pub fn new_without_keyring(secrets_path: PathBuf) -> Self {
        Self {
            keyring_override: Some(false),
            ..Self::new(secrets_path)
        }
    }

    /// True when the OS keyring actually works, verified once by a write →
    /// read-back → delete round-trip through **fresh entries**.
    ///
    /// A plain "did `set` return Ok?" check is not enough: keyring built
    /// without its platform feature substitutes an in-memory mock store whose
    /// writes succeed but are scoped to the single `Entry` value — a later
    /// `get` through a new entry returns `NoEntry` (`Ok(None)`, not an error),
    /// so secrets would be silently black-holed and the file fallback never
    /// engaged. The probe detects any keystore that cannot return what it
    /// accepted and routes all secret traffic to the file store instead.
    fn keyring_usable(&self) -> bool {
        if let Some(forced) = self.keyring_override {
            return forced;
        }
        *self.keyring_ok.get_or_init(|| {
            const PROBE_PLUGIN: &str = "__naiad-keyring-probe__";
            const PROBE_KEY: &str = "probe";
            const CANARY: &str = "naiad-probe-canary";
            if self.primary.set(PROBE_PLUGIN, PROBE_KEY, CANARY).is_err() {
                return false;
            }
            let ok = matches!(
                self.primary.get(PROBE_PLUGIN, PROBE_KEY),
                Ok(Some(v)) if v == CANARY
            );
            let _ = self.primary.delete(PROBE_PLUGIN, PROBE_KEY);
            ok
        })
    }

    fn warn_once(&self) {
        self.warned.get_or_init(|| {
            tracing::warn!(
                target: "plugin",
                "OS keyring unavailable; plugin secrets are stored in plugins.secrets \
                 beside the database. Add plugins.secrets to .gitignore if the db dir \
                 is tracked by version control."
            );
        });
    }
}

impl SecretStore for FallbackSecretStore {
    fn get(&self, plugin_id: &str, key: &str) -> Result<Option<String>, SecretError> {
        if !self.keyring_usable() {
            self.warn_once();
            return self.fallback.get(plugin_id, key);
        }
        match self.primary.get(plugin_id, key) {
            Ok(v) => Ok(v),
            Err(_) => {
                self.warn_once();
                self.fallback.get(plugin_id, key)
            }
        }
    }

    fn set(&self, plugin_id: &str, key: &str, value: &str) -> Result<(), SecretError> {
        if !self.keyring_usable() {
            self.warn_once();
            return self.fallback.set(plugin_id, key, value);
        }
        match self.primary.set(plugin_id, key, value) {
            Ok(()) => Ok(()),
            Err(_) => {
                self.warn_once();
                self.fallback.set(plugin_id, key, value)
            }
        }
    }

    fn delete(&self, plugin_id: &str, key: &str) -> Result<(), SecretError> {
        // Delete from both stores to avoid stale entries if the user switches
        // between stores (e.g. a keyring was available when writing but not now).
        let _ = self.primary.delete(plugin_id, key);
        self.fallback.delete(plugin_id, key)
    }
}

// ── In-memory (for tests) ─────────────────────────────────────────────────────

/// In-memory secret store for tests. Never writes to disk or the OS keyring.
#[derive(Default)]
pub struct InMemorySecretStore {
    inner: Mutex<HashMap<String, String>>,
}

impl InMemorySecretStore {
    /// Create an empty in-memory store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for InMemorySecretStore {
    fn get(&self, plugin_id: &str, key: &str) -> Result<Option<String>, SecretError> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.get(&format!("{plugin_id}/{key}")).cloned())
    }

    fn set(&self, plugin_id: &str, key: &str, value: &str) -> Result<(), SecretError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(format!("{plugin_id}/{key}"), value.to_owned());
        Ok(())
    }

    fn delete(&self, plugin_id: &str, key: &str) -> Result<(), SecretError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&format!("{plugin_id}/{key}"));
        Ok(())
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn in_memory_store_round_trip() {
        let store = InMemorySecretStore::new();
        assert_eq!(store.get("booru", "api_key").unwrap(), None);

        store.set("booru", "api_key", "sk-secret").unwrap();
        assert_eq!(
            store.get("booru", "api_key").unwrap(),
            Some("sk-secret".into())
        );

        store.delete("booru", "api_key").unwrap();
        assert_eq!(store.get("booru", "api_key").unwrap(), None);
    }

    #[test]
    fn in_memory_store_isolates_plugins() {
        let store = InMemorySecretStore::new();
        store.set("plugin-a", "key", "val-a").unwrap();
        store.set("plugin-b", "key", "val-b").unwrap();
        assert_eq!(store.get("plugin-a", "key").unwrap(), Some("val-a".into()));
        assert_eq!(store.get("plugin-b", "key").unwrap(), Some("val-b".into()));
    }

    #[test]
    fn in_memory_store_delete_missing_is_ok() {
        let store = InMemorySecretStore::new();
        store.delete("booru", "nonexistent").unwrap();
    }

    #[test]
    fn file_store_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugins.secrets");
        let store = FileSecretStore::new(path.clone());

        assert_eq!(store.get("plugin", "key").unwrap(), None);
        store.set("plugin", "key", "mysecret").unwrap();
        assert_eq!(store.get("plugin", "key").unwrap(), Some("mysecret".into()));

        // Verify the file exists and has correct content.
        assert!(path.exists(), "secrets file must be written");
        let text = std::fs::read_to_string(&path).unwrap();
        let map: HashMap<String, String> = serde_json::from_str(&text).unwrap();
        assert_eq!(map.get("plugin/key"), Some(&"mysecret".to_owned()));

        store.delete("plugin", "key").unwrap();
        assert_eq!(store.get("plugin", "key").unwrap(), None);
    }

    #[test]
    fn file_store_perms_0600() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let store = FileSecretStore::new(dir.path().join("plugins.secrets"));
            store.set("p", "k", "v").unwrap();
            let meta = std::fs::metadata(dir.path().join("plugins.secrets")).unwrap();
            let mode = meta.permissions().mode();
            // Mask off file-type bits, check only permission bits.
            assert_eq!(mode & 0o777, 0o600, "secret file must be 0600");
        }
        #[cfg(not(unix))]
        {
            // Permissions test only meaningful on Unix.
        }
    }

    /// A leftover temp file from a previous crash, pre-existing with loose
    /// perms, must not cause the rewritten secrets file to inherit those perms.
    #[test]
    fn file_store_forces_0600_over_leftover_tmp() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("plugins.secrets");
            // Simulate a leftover world-readable temp file at the exact path
            // `write()` reuses (`with_extension("secrets.tmp")`).
            let tmp = path.with_extension("secrets.tmp");
            std::fs::write(&tmp, b"stale").unwrap();
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();

            let store = FileSecretStore::new(path.clone());
            store.set("p", "k", "v").unwrap();

            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "secrets file must be 0600 even when a loose-perm temp file pre-existed"
            );
        }
    }

    #[test]
    fn file_store_is_usable_as_trait_object() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SecretStore> =
            Arc::new(FileSecretStore::new(dir.path().join("plugins.secrets")));
        store.set("p", "k", "v").unwrap();
        assert_eq!(store.get("p", "k").unwrap(), Some("v".into()));
    }

    /// Verify that a secret value never appears in a Debug format of the store
    /// itself (the store holds a path, not the values).
    #[test]
    fn file_store_debug_does_not_leak_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSecretStore::new(dir.path().join("plugins.secrets"));
        store.set("plugin", "api_key", "super-secret").unwrap();
        // FileSecretStore derives nothing that would include the value.
        // The store path is in debug but not the secrets.
        let debug = format!("{store:?}");
        assert!(
            !debug.contains("super-secret"),
            "secret value must not appear in Debug output: {debug}"
        );
    }

    /// Regression: with an unusable keyring the fallback store must route
    /// set/get to the file store. Before the round-trip probe, a mock/no-op
    /// keystore (keyring built without its platform feature) accepted every
    /// write and returned `Ok(None)` on read — never an `Err` — so secrets
    /// were silently black-holed and the file fallback never engaged.
    #[test]
    fn fallback_store_without_keyring_round_trips_via_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugins.secrets");
        let store = FallbackSecretStore::new_without_keyring(path.clone());
        store.set("rule34", "api_key", "s3cret").unwrap();
        assert_eq!(
            store.get("rule34", "api_key").unwrap(),
            Some("s3cret".into()),
            "a set secret must be readable back through the fallback store"
        );
        assert!(
            path.exists(),
            "secret must have landed in the plugins.secrets file store"
        );
        store.delete("rule34", "api_key").unwrap();
        assert_eq!(store.get("rule34", "api_key").unwrap(), None);
    }
}
