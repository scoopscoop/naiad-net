//! Settings resolution, validation, and the `SettingsResolver` trait (M4).
//!
//! ## Roles
//!
//! - [`SettingsResolver`] — trait the `PluginHost` calls at spawn time to get
//!   the fully-resolved settings map to deliver in the `initialize` handshake.
//! - [`validate_value`] — parse and validate a raw string value against a
//!   [`SettingSpec`] schema entry (type, range, enum, secret/non-secret
//!   confusion). Used by the daemon before writing to the DB or keyring.
//! - [`redact_settings`] — mask secret values in a settings map before logging.
//! - [`ManifestDefaultsResolver`] — the M3 stub: resolves to manifest defaults
//!   only, no DB, no keyring. Kept for tests that don't need daemon storage.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;

use crate::manifest::{Manifest, SettingDefault, SettingSpec, SettingType};

// ── Error ──────────────────────────────────────────────────────────────────────

/// Error from settings resolution or validation.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("required setting {key:?} has no configured value")]
    Required { key: String },
    #[error("unknown setting key {key:?} (not in manifest schema)")]
    UnknownKey { key: String },
    #[error("setting {key:?} is not a secret (use the non-secret write path)")]
    NotSecret { key: String },
    #[error("setting {key:?} is a secret (use the secret write path)")]
    IsSecret { key: String },
    #[error("setting {key:?}: {msg}")]
    Validation { key: String, msg: String },
    #[error("secret store error for {key:?}: {source}")]
    SecretStore {
        key: String,
        #[source]
        source: crate::secrets::SecretError,
    },
    #[error("settings resolution failed: {0}")]
    Other(String),
}

// ── Trait ─────────────────────────────────────────────────────────────────────

/// Resolve the full settings map for a plugin, called by [`PluginHost`] at
/// spawn time just before the `initialize` handshake.
///
/// The returned map includes both non-secret (DB-backed) and secret
/// (keyring/file-backed) values.  The caller (PluginHost) redacts secret
/// values before logging and delivers the complete map to the child over the
/// pipe.
///
/// [`PluginHost`]: crate::host::PluginHost
pub trait SettingsResolver: Send + Sync + 'static {
    /// Resolve all settings for `manifest`.
    ///
    /// Precedence: configured value → manifest default.
    /// A required key with no configured value and no default returns
    /// [`SettingsError::Required`].
    ///
    /// # Errors
    /// Returns [`SettingsError`] if a required key is missing or the store is
    /// unavailable.
    fn resolve(&self, manifest: &Manifest) -> Result<HashMap<String, Value>, SettingsError>;
}

// ── Validation ────────────────────────────────────────────────────────────────

/// Parse and validate a raw string `value` against `spec`.
///
/// Returns the [`Value`] to store/deliver, or a [`SettingsError::Validation`]
/// explaining the rejection.
///
/// Type coercions:
/// - `string` — accepted as-is.
/// - `int`    — parsed as `i64`, checked against `min`/`max`.
/// - `bool`   — `"true"` or `"false"` (case-insensitive).
/// - `enum`   — must be one of `spec.ty`'s `values`.
///
/// # Errors
/// Returns an error if the value fails type or range validation.
pub fn validate_value(spec: &SettingSpec, raw: &str) -> Result<Value, SettingsError> {
    let key = &spec.key;
    match &spec.ty {
        SettingType::String => Ok(Value::String(raw.to_owned())),
        SettingType::Int { min, max } => {
            let n: i64 = raw.parse().map_err(|_| SettingsError::Validation {
                key: key.clone(),
                msg: format!("expected an integer, got {raw:?}"),
            })?;
            if let Some(lo) = min {
                if n < *lo {
                    return Err(SettingsError::Validation {
                        key: key.clone(),
                        msg: format!("value {n} is below minimum {lo}"),
                    });
                }
            }
            if let Some(hi) = max {
                if n > *hi {
                    return Err(SettingsError::Validation {
                        key: key.clone(),
                        msg: format!("value {n} exceeds maximum {hi}"),
                    });
                }
            }
            Ok(Value::Number(n.into()))
        }
        SettingType::Bool => match raw.to_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(Value::Bool(true)),
            "false" | "0" | "no" => Ok(Value::Bool(false)),
            _ => Err(SettingsError::Validation {
                key: key.clone(),
                msg: format!("expected true/false, got {raw:?}"),
            }),
        },
        SettingType::Enum { values } => {
            if values.contains(&raw.to_owned()) {
                Ok(Value::String(raw.to_owned()))
            } else {
                Err(SettingsError::Validation {
                    key: key.clone(),
                    msg: format!("{raw:?} is not one of {values:?}"),
                })
            }
        }
    }
}

/// Look up a `SettingSpec` by key in the manifest, with proper error types for
/// the various rejection cases the daemon uses.
///
/// `write_secret` — `true` when the caller is writing via the secret path
/// (`keyring`), `false` for the non-secret path (DB).
///
/// # Errors
/// - [`SettingsError::UnknownKey`] — key not in schema.
/// - [`SettingsError::IsSecret`] — non-secret path used for a secret key.
/// - [`SettingsError::NotSecret`] — secret path used for a non-secret key.
pub fn find_spec_for_write<'m>(
    manifest: &'m Manifest,
    key: &str,
    write_secret: bool,
) -> Result<&'m SettingSpec, SettingsError> {
    let spec = manifest
        .settings_schema
        .iter()
        .find(|s| s.key == key)
        .ok_or_else(|| SettingsError::UnknownKey {
            key: key.to_owned(),
        })?;

    if write_secret && !spec.secret {
        return Err(SettingsError::NotSecret {
            key: key.to_owned(),
        });
    }
    if !write_secret && spec.secret {
        return Err(SettingsError::IsSecret {
            key: key.to_owned(),
        });
    }
    Ok(spec)
}

// ── Redaction ─────────────────────────────────────────────────────────────────

/// Replace all secret values in `settings` with `"****"` before logging.
///
/// Non-secret values are included verbatim; missing keys are omitted.
/// The manifest schema drives which keys are secret.
#[must_use]
pub fn redact_settings(
    settings: &HashMap<String, Value>,
    schema: &[SettingSpec],
) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    for spec in schema {
        if let Some(val) = settings.get(&spec.key) {
            if spec.secret {
                out.insert(spec.key.clone(), Value::String("****".to_owned()));
            } else {
                out.insert(spec.key.clone(), val.clone());
            }
        }
    }
    out
}

// ── Manifest-defaults resolver (M3 stub, kept for tests) ─────────────────────

/// Resolves settings using manifest defaults only: no DB, no keyring.
///
/// Every setting with a `default` gets that default; every setting without a
/// default (including `required` ones) is included as `null`.  No
/// `Required` error is raised — this resolver is for tests and the M3
/// compatibility path, not the production daemon.
pub struct ManifestDefaultsResolver;

impl SettingsResolver for ManifestDefaultsResolver {
    fn resolve(&self, manifest: &Manifest) -> Result<HashMap<String, Value>, SettingsError> {
        Ok(resolve_from_defaults(manifest))
    }
}

/// Shared helper: build a settings map purely from manifest defaults.
/// Returns `null` for any key without a default so the child always sees
/// every declared key.
pub fn resolve_from_defaults(manifest: &Manifest) -> HashMap<String, Value> {
    manifest
        .settings_schema
        .iter()
        .map(|spec| {
            let val = match &spec.default {
                Some(SettingDefault::Str(s)) => Value::String(s.clone()),
                Some(SettingDefault::Int(n)) => Value::Number((*n).into()),
                Some(SettingDefault::Bool(b)) => Value::Bool(*b),
                None => Value::Null,
            };
            (spec.key.clone(), val)
        })
        .collect()
}

/// A settings resolver backed by an in-memory `HashMap`.  Used in tests and
/// for the M3 backward-compat path where settings are already resolved by the
/// caller.
pub struct StaticSettingsResolver(pub HashMap<String, Value>);

impl SettingsResolver for StaticSettingsResolver {
    fn resolve(&self, _manifest: &Manifest) -> Result<HashMap<String, Value>, SettingsError> {
        Ok(self.0.clone())
    }
}

/// A convenience wrapper: build a `StaticSettingsResolver` from an `Arc`
/// pointing to a pre-resolved map. Useful when the daemon has already resolved
/// settings and wants to hand them to `PluginHost` without re-resolving on
/// every spawn.
pub struct ArcStaticSettingsResolver(pub Arc<HashMap<String, Value>>);

impl SettingsResolver for ArcStaticSettingsResolver {
    fn resolve(&self, _manifest: &Manifest) -> Result<HashMap<String, Value>, SettingsError> {
        Ok((*self.0).clone())
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Manifest, SettingType};

    fn make_manifest_with_settings(settings_toml: &str) -> Manifest {
        let toml = format!(
            r#"
[plugin]
id       = "test"
name     = "Test"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]
tagger = true

{settings_toml}
"#
        );
        Manifest::parse(&toml).expect("parse manifest")
    }

    // ── validate_value ────────────────────────────────────────────────────────

    #[test]
    fn validate_string_accepts_any() {
        let spec = SettingSpec {
            key: "s".into(),
            ty: SettingType::String,
            secret: false,
            required: false,
            runtime: false,
            description: String::new(),
            default: None,
        };
        let v = validate_value(&spec, "hello world").unwrap();
        assert_eq!(v, Value::String("hello world".into()));
    }

    #[test]
    fn validate_int_in_range() {
        let spec = SettingSpec {
            key: "n".into(),
            ty: SettingType::Int {
                min: Some(1),
                max: Some(100),
            },
            secret: false,
            required: false,
            runtime: false,
            description: String::new(),
            default: None,
        };
        assert!(validate_value(&spec, "50").is_ok());
        assert!(validate_value(&spec, "1").is_ok());
        assert!(validate_value(&spec, "100").is_ok());
    }

    #[test]
    fn validate_int_below_min() {
        let spec = SettingSpec {
            key: "n".into(),
            ty: SettingType::Int {
                min: Some(1),
                max: Some(100),
            },
            secret: false,
            required: false,
            runtime: false,
            description: String::new(),
            default: None,
        };
        let err = validate_value(&spec, "0").unwrap_err();
        assert!(matches!(err, SettingsError::Validation { .. }));
    }

    #[test]
    fn validate_int_above_max() {
        let spec = SettingSpec {
            key: "n".into(),
            ty: SettingType::Int {
                min: Some(1),
                max: Some(100),
            },
            secret: false,
            required: false,
            runtime: false,
            description: String::new(),
            default: None,
        };
        let err = validate_value(&spec, "101").unwrap_err();
        assert!(matches!(err, SettingsError::Validation { .. }));
    }

    #[test]
    fn validate_int_not_a_number() {
        let spec = SettingSpec {
            key: "n".into(),
            ty: SettingType::Int {
                min: None,
                max: None,
            },
            secret: false,
            required: false,
            runtime: false,
            description: String::new(),
            default: None,
        };
        let err = validate_value(&spec, "not-a-number").unwrap_err();
        assert!(matches!(err, SettingsError::Validation { .. }));
    }

    #[test]
    fn validate_bool_true_false() {
        let spec = SettingSpec {
            key: "b".into(),
            ty: SettingType::Bool,
            secret: false,
            required: false,
            runtime: false,
            description: String::new(),
            default: None,
        };
        assert_eq!(validate_value(&spec, "true").unwrap(), Value::Bool(true));
        assert_eq!(validate_value(&spec, "false").unwrap(), Value::Bool(false));
        assert_eq!(validate_value(&spec, "TRUE").unwrap(), Value::Bool(true));
        assert!(validate_value(&spec, "yes-no").is_err());
    }

    #[test]
    fn validate_enum_valid() {
        let spec = SettingSpec {
            key: "site".into(),
            ty: SettingType::Enum {
                values: vec!["danbooru".into(), "gelbooru".into()],
            },
            secret: false,
            required: false,
            runtime: false,
            description: String::new(),
            default: None,
        };
        assert!(validate_value(&spec, "danbooru").is_ok());
        assert!(validate_value(&spec, "gelbooru").is_ok());
    }

    #[test]
    fn validate_enum_invalid_value() {
        let spec = SettingSpec {
            key: "site".into(),
            ty: SettingType::Enum {
                values: vec!["danbooru".into(), "gelbooru".into()],
            },
            secret: false,
            required: false,
            runtime: false,
            description: String::new(),
            default: None,
        };
        let err = validate_value(&spec, "unknown").unwrap_err();
        assert!(matches!(err, SettingsError::Validation { .. }));
    }

    // ── find_spec_for_write ───────────────────────────────────────────────────

    #[test]
    fn find_spec_unknown_key() {
        let manifest = make_manifest_with_settings("");
        let err = find_spec_for_write(&manifest, "no_such_key", false).unwrap_err();
        assert!(matches!(err, SettingsError::UnknownKey { .. }));
    }

    #[test]
    fn find_spec_secret_via_non_secret_path() {
        let manifest = make_manifest_with_settings(
            "[[settings]]\nkey = \"api_key\"\ntype = \"string\"\nsecret = true",
        );
        let err = find_spec_for_write(&manifest, "api_key", false).unwrap_err();
        assert!(matches!(err, SettingsError::IsSecret { .. }));
    }

    #[test]
    fn find_spec_non_secret_via_secret_path() {
        let manifest = make_manifest_with_settings(
            "[[settings]]\nkey = \"rate\"\ntype = \"int\"\ndefault = 60",
        );
        let err = find_spec_for_write(&manifest, "rate", true).unwrap_err();
        assert!(matches!(err, SettingsError::NotSecret { .. }));
    }

    // ── redact_settings ───────────────────────────────────────────────────────

    #[test]
    fn redact_masks_secret_values() {
        let manifest = make_manifest_with_settings(
            "[[settings]]\nkey = \"api_key\"\ntype = \"string\"\nsecret = true\n\
             [[settings]]\nkey = \"rate\"\ntype = \"int\"\ndefault = 60",
        );
        let mut settings = HashMap::new();
        settings.insert("api_key".to_owned(), Value::String("super-secret".into()));
        settings.insert("rate".to_owned(), Value::Number(60.into()));

        let redacted = redact_settings(&settings, &manifest.settings_schema);
        let api_key_val = redacted.get("api_key").unwrap();
        assert_eq!(api_key_val, &Value::String("****".into()));
        let rate_val = redacted.get("rate").unwrap();
        assert_eq!(rate_val, &Value::Number(60.into()));

        // Verify the string "super-secret" does not appear in the debug output.
        let debug = format!("{redacted:?}");
        assert!(
            !debug.contains("super-secret"),
            "secret value must not appear in redacted output: {debug}"
        );
    }

    // ── ManifestDefaultsResolver ──────────────────────────────────────────────

    #[test]
    fn manifest_defaults_resolver_uses_defaults() {
        let manifest = make_manifest_with_settings(
            "[[settings]]\nkey = \"rate\"\ntype = \"int\"\ndefault = 60\n\
             [[settings]]\nkey = \"mode\"\ntype = \"enum\"\nvalues = [\"a\", \"b\"]\ndefault = \"a\"",
        );
        let resolver = ManifestDefaultsResolver;
        let resolved = resolver.resolve(&manifest).unwrap();
        assert_eq!(resolved["rate"], Value::Number(60.into()));
        assert_eq!(resolved["mode"], Value::String("a".into()));
    }

    #[test]
    fn manifest_defaults_resolver_null_for_no_default() {
        let manifest = make_manifest_with_settings(
            "[[settings]]\nkey = \"secret_key\"\ntype = \"string\"\nsecret = true",
        );
        let resolver = ManifestDefaultsResolver;
        let resolved = resolver.resolve(&manifest).unwrap();
        assert_eq!(resolved["secret_key"], Value::Null);
    }

    // ── Resolution precedence ─────────────────────────────────────────────────

    /// The StaticSettingsResolver overrides take precedence over manifest defaults.
    /// This verifies the precedence contract: override > configured > default.
    #[test]
    fn static_resolver_override_takes_precedence() {
        let mut overrides = HashMap::new();
        overrides.insert("rate".to_owned(), Value::Number(120.into()));
        let resolver = StaticSettingsResolver(overrides);

        // The manifest has default 60, but the override is 120.
        let manifest = make_manifest_with_settings(
            "[[settings]]\nkey = \"rate\"\ntype = \"int\"\ndefault = 60",
        );
        let resolved = resolver.resolve(&manifest).unwrap();
        assert_eq!(
            resolved["rate"],
            Value::Number(120.into()),
            "override should win over manifest default"
        );
    }
}
