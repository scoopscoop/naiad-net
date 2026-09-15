//! `DaemonSettingsResolver` — bridge between the plugin-host trait and daemon
//! storage (DB non-secrets + `SecretStore` for secrets).
//!
//! Resolution precedence per spec (configured > manifest default):
//!   1. Non-secret keys: `plugin_settings` DB table.
//!   2. Secret keys: `SecretStore` (keyring or file fallback).
//!   3. Manifest default when neither source has a value.
//!   4. `Required` error when a required key has no value anywhere.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use naiad_db::Db;
use naiad_plugin_host::manifest::Manifest;
use naiad_plugin_host::secrets::SecretStore;
use naiad_plugin_host::settings::{
    SettingsError, SettingsResolver, resolve_from_defaults, validate_value,
};
use serde_json::Value;

/// Implements [`SettingsResolver`] using the daemon's DB and secret store.
///
/// Called at spawn time (not construction time) so that settings written
/// via `naiad plugin config` take effect on the next respawn without a
/// daemon restart.
pub struct DaemonSettingsResolver {
    plugin_id: String,
    db: Arc<Mutex<Db>>,
    secret_store: Arc<dyn SecretStore>,
}

impl DaemonSettingsResolver {
    /// Create a new resolver for `plugin_id`, reading non-secret values
    /// from `db` and secret values from `secret_store`.
    pub fn new(
        plugin_id: impl Into<String>,
        db: Arc<Mutex<Db>>,
        secret_store: Arc<dyn SecretStore>,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            db,
            secret_store,
        }
    }
}

impl DaemonSettingsResolver {
    /// Resolve every schema key to its configured value (DB for non-secrets,
    /// secret store for secrets) layered over manifest defaults, WITHOUT
    /// enforcing `required`. Keys with no configured value and no default are
    /// left as [`Value::Null`].
    ///
    /// This is the display path used by `GET /api/plugins/config/<id>`: the
    /// settings form must render even when a required key is still empty —
    /// otherwise the user could never reach the field to fill it in.
    ///
    /// # Errors
    /// Returns [`SettingsError`] only if a store read itself fails (secret
    /// store or DB), never for a merely-missing required value.
    pub fn resolve_for_display(
        &self,
        manifest: &Manifest,
    ) -> Result<HashMap<String, Value>, SettingsError> {
        // Start with manifest defaults for all keys.
        let mut resolved = resolve_from_defaults(manifest);

        // Layer in configured values (DB for non-secrets, secret store for secrets).
        for spec in &manifest.settings_schema {
            if spec.secret {
                // Secret path: try the secret store.
                let val = self
                    .secret_store
                    .get(&self.plugin_id, &spec.key)
                    .map_err(|e| SettingsError::SecretStore {
                        key: spec.key.clone(),
                        source: e,
                    })?;
                if let Some(raw) = val {
                    resolved.insert(spec.key.clone(), Value::String(raw));
                }
            } else {
                // Non-secret path: try the DB.
                let db_guard = self.db.lock().unwrap_or_else(|e| e.into_inner());
                let val = db_guard
                    .get_plugin_setting(&self.plugin_id, &spec.key)
                    .map_err(|e| SettingsError::Other(format!("db read: {e}")))?;
                drop(db_guard);
                if let Some(raw) = val {
                    // Parse the stored string back through type validation to get the
                    // correct JSON type (e.g. int stored as "9090" → Number(9090)).
                    let parsed = validate_value(spec, &raw).unwrap_or(Value::String(raw));
                    resolved.insert(spec.key.clone(), parsed);
                }
            }
        }

        Ok(resolved)
    }
}

impl SettingsResolver for DaemonSettingsResolver {
    fn resolve(&self, manifest: &Manifest) -> Result<HashMap<String, Value>, SettingsError> {
        // Resolve configured values over defaults (no required enforcement yet).
        let resolved = self.resolve_for_display(manifest)?;

        // Enforce required: any key still null/missing is an error if required.
        // This is the spawn-time contract — a plugin refuses to start when a
        // required setting has no value. The display path above deliberately
        // skips this so the settings form can render on an unconfigured plugin.
        for spec in &manifest.settings_schema {
            if spec.required {
                match resolved.get(&spec.key) {
                    None | Some(Value::Null) => {
                        return Err(SettingsError::Required {
                            key: spec.key.clone(),
                        });
                    }
                    _ => {}
                }
            }
        }

        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use naiad_db::Db;
    use naiad_plugin::Capabilities;
    use naiad_plugin_host::manifest::{Manifest, SettingDefault, SettingSpec, SettingType};
    use naiad_plugin_host::secrets::InMemorySecretStore;
    use std::path::PathBuf;

    fn make_manifest(specs: Vec<SettingSpec>) -> Manifest {
        Manifest {
            id: "test-plugin".into(),
            name: "Test Plugin".into(),
            version: "1.0.0".into(),
            description: String::new(),
            protocol_major: 1,
            runtime: None,
            exec: vec!["plugin".into()],
            env: vec![],
            capabilities: Capabilities {
                tagger: false,
                processor: false,
                source: false,
            },
            origin: "test".into(),
            origins: vec!["test".into()],
            settings_schema: specs,
            needs: vec![],
            generated: false,
            dir: PathBuf::new(),
        }
    }

    fn make_spec(
        key: &str,
        ty: SettingType,
        secret: bool,
        required: bool,
        default: Option<SettingDefault>,
    ) -> SettingSpec {
        SettingSpec {
            key: key.into(),
            ty,
            secret,
            required,
            runtime: false,
            description: String::new(),
            default,
        }
    }

    #[test]
    fn db_value_overrides_manifest_default() {
        let db = Arc::new(Mutex::new(Db::open_in_memory().unwrap()));
        {
            let guard = db.lock().unwrap();
            guard
                .set_plugin_setting("test-plugin", "port", "9090")
                .unwrap();
        }
        let secret_store: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        let resolver = DaemonSettingsResolver::new("test-plugin", db, secret_store);

        let manifest = make_manifest(vec![make_spec(
            "port",
            SettingType::Int {
                min: None,
                max: None,
            },
            false,
            false,
            Some(SettingDefault::Int(8080)),
        )]);
        let settings = resolver.resolve(&manifest).unwrap();
        assert_eq!(settings.get("port"), Some(&Value::Number(9090.into())));
    }

    #[test]
    fn secret_store_value_overrides_manifest_default() {
        let db = Arc::new(Mutex::new(Db::open_in_memory().unwrap()));
        let secret_store = Arc::new(InMemorySecretStore::new());
        secret_store
            .set("test-plugin", "api_key", "supersecret")
            .unwrap();
        let secret_store: Arc<dyn SecretStore> = secret_store;

        let resolver = DaemonSettingsResolver::new("test-plugin", db, secret_store);
        let manifest = make_manifest(vec![make_spec(
            "api_key",
            SettingType::String,
            true, // secret
            false,
            None,
        )]);
        let settings = resolver.resolve(&manifest).unwrap();
        assert_eq!(
            settings.get("api_key"),
            Some(&Value::String("supersecret".into()))
        );
    }

    #[test]
    fn required_key_missing_returns_error() {
        let db = Arc::new(Mutex::new(Db::open_in_memory().unwrap()));
        let secret_store: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        let resolver = DaemonSettingsResolver::new("test-plugin", db, secret_store);

        let manifest = make_manifest(vec![make_spec(
            "required_key",
            SettingType::String,
            false,
            true, // required
            None,
        )]);
        let err = resolver.resolve(&manifest).unwrap_err();
        assert!(
            matches!(err, SettingsError::Required { ref key } if key == "required_key"),
            "unexpected error: {err}"
        );
    }

    /// Regression: the DISPLAY path must NOT enforce `required`. A required
    /// secret (e.g. rule34's `api_key`) that is still unset should resolve to
    /// `Value::Null`, not error — otherwise the settings form 500s on exactly
    /// the plugin the user opened the panel to configure, locking them out of
    /// the field they need to fill in.
    #[test]
    fn display_path_does_not_enforce_required() {
        let db = Arc::new(Mutex::new(Db::open_in_memory().unwrap()));
        let secret_store: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        let resolver = DaemonSettingsResolver::new("test-plugin", db, secret_store);

        let manifest = make_manifest(vec![make_spec(
            "api_key",
            SettingType::String,
            true, // secret
            true, // required
            None,
        )]);

        // resolve() (spawn path) rejects the unset required key...
        assert!(resolver.resolve(&manifest).is_err());

        // ...but resolve_for_display() (settings form) surfaces it as null so
        // the form can render and let the user set it.
        let display = resolver
            .resolve_for_display(&manifest)
            .expect("display path must not enforce required");
        assert_eq!(display.get("api_key"), Some(&Value::Null));
    }

    #[test]
    fn manifest_default_used_when_no_configured_value() {
        let db = Arc::new(Mutex::new(Db::open_in_memory().unwrap()));
        let secret_store: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        let resolver = DaemonSettingsResolver::new("test-plugin", db, secret_store);

        let manifest = make_manifest(vec![make_spec(
            "timeout",
            SettingType::String,
            false,
            false,
            Some(SettingDefault::Str("30".into())),
        )]);
        let settings = resolver.resolve(&manifest).unwrap();
        assert_eq!(settings.get("timeout"), Some(&Value::String("30".into())));
    }
}
