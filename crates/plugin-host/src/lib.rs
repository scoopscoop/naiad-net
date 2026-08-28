//! `naiad-plugin-host` — external plugin hosting for Naiad.
//!
//! M1 provides:
//! - Manifest (`plugin.toml`) parsing and validation.
//! - Newline-delimited JSON codec (framing).
//! - `PLUGIN_PROTOCOL` version constant and handshake request/response types.
//!
//! M2 adds:
//! - `PluginHost`: process spawning, handshake, request/response, timeouts,
//!   stderr→tracing capture, idle-shutdown (lazy), graceful shutdown + kill
//!   ladder, quarantine, one-request-at-a-time concurrency.
//!
//! M3 adds:
//! - `ExternalPlugin`: trait adapter over `PluginHost` implementing the
//!   `naiad_plugin` capability traits.
//! - `discover`: scan a plugins directory for valid manifests and build
//!   `ExternalPlugin` instances.
//!
//! M4 adds:
//! - `secrets`: `SecretStore` trait + `KeyringStore` + `FileSecretStore` +
//!   `FallbackSecretStore` + `InMemorySecretStore` (for tests).
//! - `settings`: `SettingsResolver` trait + `validate_value` + `redact_settings`
//!   + `ManifestDefaultsResolver` + `StaticSettingsResolver`.
//! - Settings resolution at spawn time (configured > default; required-missing
//!   error prevents spawn).
//! - Runtime-override merge at the adapter level (only `runtime = true` keys).

pub mod adapter;
pub mod codec;
pub mod discover;
pub mod error;
pub mod host;
pub mod manifest;
pub mod protocol;
pub mod runtime;
pub mod secrets;
pub mod settings;

// Re-export the most-used public surface so callers need not traverse modules.
pub use adapter::ExternalPlugin;
pub use discover::{discover, discover_with};
pub use host::{HostConfig, PluginHost, PluginState};
pub use secrets::{FallbackSecretStore, FileSecretStore, InMemorySecretStore, SecretStore};
pub use settings::{
    ManifestDefaultsResolver, SettingsError, SettingsResolver, StaticSettingsResolver,
    find_spec_for_write, redact_settings, resolve_from_defaults, validate_value,
};
