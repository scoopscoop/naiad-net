//! Plugin discovery: scan a plugins directory for `*/plugin.toml` manifests,
//! parse them, and build [`ExternalPlugin`] instances.
//!
//! **Discovery rules (per spec):**
//! - Scan `<plugins_dir>/*/plugin.toml` (one level deep; each subdirectory
//!   that contains `plugin.toml` is a candidate).
//! - The subdirectory name must match the manifest's `[plugin].id`.  A mismatch
//!   is treated as an invalid manifest and is skipped with a `warn`.
//! - A missing or malformed `plugin.toml` is logged at `warn` under `target:
//!   "plugin"` and skipped.  Discovery never aborts startup.
//! - Subdirectories that contain no `plugin.toml` are silently ignored.
//! - The plugins directory not existing is not an error: an empty `Vec` is
//!   returned.

use std::path::Path;
use std::sync::Arc;

use crate::adapter::ExternalPlugin;
use crate::host::HostConfig;
use crate::manifest::Manifest;
use crate::settings::{ManifestDefaultsResolver, SettingsResolver};

/// Scan `plugins_dir` for plugins and return one [`ExternalPlugin`] per valid
/// manifest found, each backed by [`ManifestDefaultsResolver`] (manifest
/// defaults only — no daemon storage).
///
/// This is the test / M3-compatible path. The daemon uses
/// [`discover_with`] to inject a per-plugin [`SettingsResolver`] backed by the
/// DB and keyring, so configured values and secrets actually reach the child
/// at spawn.
///
/// Invalid manifests are logged at `warn` and skipped; the returned vec
/// contains only plugins that passed all validation.
///
/// `config` is forwarded to each [`ExternalPlugin`]; pass
/// [`HostConfig::default()`] for production use.
///
/// **Does not spawn any child processes** — plugins are spawned lazily on
/// their first capability call.
pub fn discover(plugins_dir: &Path, config: HostConfig) -> Vec<ExternalPlugin> {
    discover_with(plugins_dir, config, |_manifest| {
        Arc::new(ManifestDefaultsResolver)
    })
}

/// Like [`discover`], but builds each [`ExternalPlugin`] with a
/// [`SettingsResolver`] produced by `make_resolver` for that plugin's manifest.
///
/// The daemon passes a factory that returns a `DaemonSettingsResolver` bound to
/// the plugin id, so that configured (DB) and secret (keyring/file) values are
/// resolved at each spawn and delivered in the `initialize` handshake. This is
/// the mechanism that makes settings & secrets actually reach discovered
/// plugins on the live path (not just via the config API).
///
/// `make_resolver` is invoked once per discovered plugin, before the manifest
/// is moved into the `ExternalPlugin`.
pub fn discover_with<F>(
    plugins_dir: &Path,
    config: HostConfig,
    make_resolver: F,
) -> Vec<ExternalPlugin>
where
    F: Fn(&Manifest) -> Arc<dyn SettingsResolver>,
{
    if !plugins_dir.exists() {
        tracing::debug!(
            target: "plugin",
            dir = %plugins_dir.display(),
            "plugins dir does not exist; no external plugins loaded"
        );
        return Vec::new();
    }

    let read_dir = match std::fs::read_dir(plugins_dir) {
        Ok(rd) => rd,
        Err(e) => {
            tracing::warn!(
                target: "plugin",
                dir = %plugins_dir.display(),
                "cannot read plugins dir: {e}"
            );
            return Vec::new();
        }
    };

    let mut plugins = Vec::new();

    for entry_res in read_dir {
        let entry = match entry_res {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(target: "plugin", "error reading plugins dir entry: {e}");
                continue;
            }
        };

        let plugin_dir = entry.path();
        // Only consider directories.
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => {}
            _ => continue,
        }

        let toml_path = plugin_dir.join("plugin.toml");
        if !toml_path.is_file() {
            // Silently skip dirs without plugin.toml.
            continue;
        }

        let toml_text = match std::fs::read_to_string(&toml_path) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(
                    target: "plugin",
                    path = %toml_path.display(),
                    "cannot read plugin.toml: {e}; skipping"
                );
                continue;
            }
        };

        let manifest = match Manifest::parse(&toml_text) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(
                    target: "plugin",
                    path = %toml_path.display(),
                    "invalid plugin.toml: {e}; skipping"
                );
                continue;
            }
        };

        // The subdirectory name must match the declared plugin id.
        let dir_name = plugin_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if dir_name != manifest.id {
            tracing::warn!(
                target: "plugin",
                path = %toml_path.display(),
                dir_name = %dir_name,
                plugin_id = %manifest.id,
                "plugin dir name does not match manifest id; skipping"
            );
            continue;
        }

        let manifest = manifest.with_dir(plugin_dir.clone());
        tracing::info!(
            target: "plugin",
            id = %manifest.id,
            dir = %plugin_dir.display(),
            "discovered external plugin"
        );
        let resolver = make_resolver(&manifest);
        plugins.push(ExternalPlugin::with_resolver(
            manifest,
            resolver,
            config.clone(),
        ));
    }

    plugins
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use naiad_plugin::Plugin as _;

    /// Minimal valid plugin.toml content.
    fn minimal_toml(id: &str) -> String {
        format!(
            r#"
[plugin]
id       = {id:?}
name     = "Test"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]
tagger = true
"#
        )
    }

    /// Build a temp plugins dir with one subdirectory containing a plugin.toml.
    fn write_plugin_dir(
        base: &tempfile::TempDir,
        dir_name: &str,
        toml_content: &str,
    ) -> std::path::PathBuf {
        let plugin_dir = base.path().join(dir_name);
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("plugin.toml"), toml_content).unwrap();
        plugin_dir
    }

    #[test]
    fn empty_plugins_dir_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = discover(dir.path(), HostConfig::default());
        assert!(plugins.is_empty());
    }

    #[test]
    fn nonexistent_plugins_dir_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let nonexistent = dir.path().join("nope");
        let plugins = discover(&nonexistent, HostConfig::default());
        assert!(plugins.is_empty());
    }

    #[test]
    fn discovers_valid_plugin() {
        let base = tempfile::tempdir().unwrap();
        write_plugin_dir(&base, "myplugin", &minimal_toml("myplugin"));

        let plugins = discover(base.path(), HostConfig::default());
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].id(), "myplugin");
    }

    #[test]
    fn skips_invalid_toml() {
        let base = tempfile::tempdir().unwrap();
        // A dir with a malformed plugin.toml.
        let plugin_dir = base.path().join("bad");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("plugin.toml"), "not valid toml ===").unwrap();

        let plugins = discover(base.path(), HostConfig::default());
        assert!(plugins.is_empty(), "malformed manifest must be skipped");
    }

    #[test]
    fn skips_dir_name_mismatch() {
        let base = tempfile::tempdir().unwrap();
        // Dir named "wrongname" but manifest says id = "myplugin".
        write_plugin_dir(&base, "wrongname", &minimal_toml("myplugin"));

        let plugins = discover(base.path(), HostConfig::default());
        assert!(plugins.is_empty(), "dir-name/id mismatch must be skipped");
    }

    #[test]
    fn skips_dir_without_toml() {
        let base = tempfile::tempdir().unwrap();
        // A directory with no plugin.toml.
        std::fs::create_dir_all(base.path().join("notaplugin")).unwrap();

        let plugins = discover(base.path(), HostConfig::default());
        assert!(plugins.is_empty());
    }

    #[test]
    fn discovers_multiple_valid_plugins() {
        let base = tempfile::tempdir().unwrap();
        write_plugin_dir(&base, "alpha", &minimal_toml("alpha"));
        write_plugin_dir(&base, "beta", &minimal_toml("beta"));

        let mut plugins = discover(base.path(), HostConfig::default());
        plugins.sort_by(|a, b| a.id().cmp(b.id()));
        assert_eq!(plugins.len(), 2);
        assert_eq!(plugins[0].id(), "alpha");
        assert_eq!(plugins[1].id(), "beta");
    }

    #[test]
    fn discover_with_invokes_resolver_factory_per_plugin() {
        use std::sync::Mutex;

        let base = tempfile::tempdir().unwrap();
        write_plugin_dir(&base, "alpha", &minimal_toml("alpha"));
        write_plugin_dir(&base, "beta", &minimal_toml("beta"));

        // Record which manifest ids the factory was invoked for, proving the
        // per-plugin resolver is actually threaded through discovery.
        let seen: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let plugins = discover_with(base.path(), HostConfig::default(), |m| {
            seen.lock().unwrap().push(m.id.clone());
            Arc::new(crate::settings::ManifestDefaultsResolver)
        });
        assert_eq!(plugins.len(), 2);
        let mut ids = seen.into_inner().unwrap();
        ids.sort();
        assert_eq!(ids, vec!["alpha".to_owned(), "beta".to_owned()]);
    }

    #[test]
    fn valid_and_invalid_mixed_only_valid_returned() {
        let base = tempfile::tempdir().unwrap();
        write_plugin_dir(&base, "good", &minimal_toml("good"));
        // Another dir where toml is invalid.
        let bad_dir = base.path().join("bad");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join("plugin.toml"), "broken ==").unwrap();

        let plugins = discover(base.path(), HostConfig::default());
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].id(), "good");
    }
}
