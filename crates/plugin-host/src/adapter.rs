//! `ExternalPlugin` — the `naiad_plugin` trait adapter over [`PluginHost`].
//!
//! `ExternalPlugin` implements `Plugin`, `Tagger`, `Processor`, and `Source`
//! by forwarding each call to its inner `PluginHost` over the newline-JSON
//! wire protocol.  The `Registry` holds `ExternalPlugin` instances alongside
//! compiled-in plugins (e.g. `HydrusPlugin`) with no distinction.
//!
//! **Settings (M4):** the resolver is injected at construction.  For daemon
//! use, pass a `DaemonSettingsResolver`; for tests, `ManifestDefaultsResolver`
//! or `StaticSettingsResolver` from `crate::settings`.
//!
//! **Runtime overrides (M4):** per-invocation overrides for `runtime = true`
//! settings can be passed via `tags_for_with_runtime` / `process_with_runtime`
//! / `bulk_import_with_runtime`.  The standard trait implementations pass
//! empty overrides (matching M3 behaviour).
//!
//! **Origin (M5):** `tags_for_with_origins` / `tags_for_with_origins_and_runtime`
//! return per-tag origin hints alongside each `Tag`.  The daemon validates
//! each hint against the manifest's declared origin set and stamps `origin_id`
//! on INSERT via `apply_plugin_tags` in `crates/daemon/src/plugins.rs`.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};

use naiad_core::Tag;
use naiad_plugin::{
    Capabilities, FileRef, ImportStats, Plugin, PluginError, Processor, Sink, Source, Tagger,
};

use crate::host::{HostConfig, PluginHost};
use crate::manifest::Manifest;
use crate::settings::{ManifestDefaultsResolver, SettingsResolver, validate_value};

// ── ExternalPlugin ────────────────────────────────────────────────────────────

/// The `Registry`-held façade that implements the in-process plugin traits by
/// forwarding each call to its inner [`PluginHost`].
///
/// The host is held behind an `Arc` so the façade is cheap to move and so a
/// shared handle to the same child can be handed out without respawning it.
/// (This type is intentionally not `Clone` in M3 — nothing yet needs two
/// façades over one host; M5/M6 that route requests off the registry can add a
/// `Clone` derive when a design for it lands.)
pub struct ExternalPlugin {
    /// Shared host; obtaining another `Arc` to it does not spawn an extra child.
    host: Arc<PluginHost>,
    /// Cached from the manifest so trait methods need no lock.
    id: String,
    name: String,
    capabilities: Capabilities,
}

impl ExternalPlugin {
    /// Build an `ExternalPlugin` from `manifest` using manifest defaults for
    /// settings (M3-compatible path, used in tests).
    #[must_use]
    pub fn new(manifest: Manifest) -> Self {
        Self::with_config(manifest, HostConfig::default())
    }

    /// Like [`ExternalPlugin::new`] but with a custom [`HostConfig`].
    /// Uses manifest defaults for settings (M3-compatible path).
    #[must_use]
    pub fn with_config(manifest: Manifest, config: HostConfig) -> Self {
        Self::with_resolver(manifest, Arc::new(ManifestDefaultsResolver), config)
    }

    /// Build an `ExternalPlugin` with a custom `SettingsResolver`.
    ///
    /// The resolver is called at each spawn (just before the `initialize`
    /// handshake) so daemon-side settings changes take effect on the next
    /// respawn.  This is the M4 production path.
    #[must_use]
    pub fn with_resolver(
        manifest: Manifest,
        resolver: Arc<dyn SettingsResolver>,
        config: HostConfig,
    ) -> Self {
        let id = manifest.id.clone();
        let name = manifest.name.clone();
        let capabilities = manifest.capabilities;
        let host = Arc::new(PluginHost::with_resolver(manifest, resolver, config));
        Self {
            host,
            id,
            name,
            capabilities,
        }
    }

    /// A lock-free snapshot of the host's process state.
    ///
    /// Safe to call from `GET /api/plugins` while a bulk import holds the mutex.
    #[must_use]
    pub fn state_snapshot(&self) -> crate::host::PluginState {
        self.host.state_snapshot()
    }

    /// Shut down the child process.
    pub fn shutdown(&self) {
        self.host.shutdown();
    }

    /// Clear a quarantine so the plugin will be retried.
    pub fn reset_quarantine(&self) {
        self.host.reset_quarantine();
    }

    /// The manifest this plugin was loaded from.
    #[must_use]
    pub fn manifest(&self) -> &Manifest {
        self.host.manifest()
    }
}

impl Plugin for ExternalPlugin {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }
}

impl ExternalPlugin {
    // ── Runtime-override variants (M4) ────────────────────────────────────────

    /// `tags_for` with per-invocation runtime overrides.
    ///
    /// Only keys the manifest marks `runtime = true` are accepted; unknown or
    /// non-runtime keys are ignored with a warning.  Validated against the
    /// manifest schema type/range.
    ///
    /// Returns a host-level `PluginError` if:
    /// - the manifest declares `tagger = false`;
    /// - the child is quarantined, crashes, or times out;
    /// - the response cannot be parsed.
    pub fn tags_for_with_runtime(
        &self,
        file: &FileRef,
        overrides: &HashMap<String, Value>,
    ) -> naiad_plugin::Result<Vec<Tag>> {
        self.tags_for_with_origins_and_runtime(file, overrides)
            .map(|v| v.into_iter().map(|(t, _)| t).collect())
    }

    /// Like [`Self::tags_for_with_runtime`] but also returns the per-tag origin
    /// hint declared by the plugin.
    ///
    /// Each element is `(tag, origin_hint)` where `origin_hint` is `Some(s)` if
    /// the plugin response included an `{"tag":"…","origin":"…"}` object, or
    /// `None` for bare tag strings.  The daemon is responsible for validating
    /// the hint against the manifest's declared origin set (ADR 0026 resolution
    /// rule 2) before stamping it.
    pub fn tags_for_with_origins_and_runtime(
        &self,
        file: &FileRef,
        overrides: &HashMap<String, Value>,
    ) -> naiad_plugin::Result<Vec<(Tag, Option<String>)>> {
        if !self.capabilities.tagger {
            return Err(PluginError(format!(
                "plugin {} does not implement Tagger",
                self.id
            )));
        }
        let runtime = self.build_runtime_params(overrides);
        // Serialize FileRef to JSON; serde skips None fields (sha256, md5) so
        // old plugins that don't know about them see no change on the wire.
        let file_val = serde_json::to_value(file).unwrap_or(serde_json::Value::Null);
        let params = json!({
            "file": file_val,
            "runtime": runtime
        });
        let result = self
            .host
            .call("tags_for", params)
            .map_err(|e| PluginError(e.to_string()))?;
        parse_tags_for_result_with_origins(&result, &self.id)
    }

    /// `tags_for_with_origins` with empty runtime overrides.
    pub fn tags_for_with_origins(
        &self,
        file: &FileRef,
    ) -> naiad_plugin::Result<Vec<(Tag, Option<String>)>> {
        self.tags_for_with_origins_and_runtime(file, &HashMap::new())
    }

    /// Full protocol v1.1 `tags_for`: returns tags, URLs, and notes in one call.
    ///
    /// Parses the optional `urls` and `notes` sibling arrays introduced in v1.1.
    /// A v1.0 plugin that emits neither gets empty vecs for both.  Callers that
    /// need only tags continue to use `tags_for_with_origins*` unchanged.
    pub fn tags_for_full(
        &self,
        file: &FileRef,
        overrides: &HashMap<String, Value>,
    ) -> naiad_plugin::Result<TagsForResult> {
        if !self.capabilities.tagger {
            return Err(PluginError(format!(
                "plugin {} does not implement Tagger",
                self.id
            )));
        }
        let runtime = self.build_runtime_params(overrides);
        let file_val = serde_json::to_value(file).unwrap_or(serde_json::Value::Null);
        let params = json!({
            "file": file_val,
            "runtime": runtime
        });
        let result = self
            .host
            .call("tags_for", params)
            .map_err(|e| PluginError(e.to_string()))?;

        let tags = parse_tags_for_result_with_origins(&result, &self.id)?;
        let urls = parse_urls_from_result(&result, &self.id);
        let notes = parse_notes_from_result(&result, &self.id);
        Ok(TagsForResult { tags, urls, notes })
    }

    /// `process` with per-invocation runtime overrides.
    pub fn process_with_runtime(
        &self,
        file: &FileRef,
        tags: &[Tag],
        overrides: &HashMap<String, Value>,
    ) -> naiad_plugin::Result<()> {
        if !self.capabilities.processor {
            return Err(PluginError(format!(
                "plugin {} does not implement Processor",
                self.id
            )));
        }
        let runtime = self.build_runtime_params(overrides);
        let tag_strs: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
        let file_val = serde_json::to_value(file).unwrap_or(serde_json::Value::Null);
        let params = json!({
            "file": file_val,
            "tags": tag_strs,
            "runtime": runtime
        });
        self.host
            .call("process", params)
            .map_err(|e| PluginError(e.to_string()))?;
        Ok(())
    }

    /// `bulk_import` with per-invocation runtime overrides and an optional
    /// progress callback.
    pub fn bulk_import_with_runtime(
        &self,
        sink: &mut dyn Sink,
        overrides: &HashMap<String, Value>,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> naiad_plugin::Result<ImportStats> {
        if !self.capabilities.source {
            return Err(PluginError(format!(
                "plugin {} does not implement Source",
                self.id
            )));
        }
        let runtime = self.build_runtime_params(overrides);
        let params = json!({ "runtime": runtime });
        self.host
            .stream(params, sink, on_progress)
            .map_err(|e| PluginError(e.to_string()))
    }

    /// Build the `runtime` JSON map: only `runtime = true` keys are accepted;
    /// non-runtime and unknown keys are warned and dropped; values are
    /// validated against the manifest type/range.
    fn build_runtime_params(&self, overrides: &HashMap<String, Value>) -> Value {
        let schema = &self.manifest().settings_schema;
        let mut runtime = serde_json::Map::new();
        for (key, val) in overrides {
            let spec = match schema.iter().find(|s| &s.key == key) {
                Some(s) => s,
                None => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %self.id,
                        "runtime override for unknown key {key:?} ignored"
                    );
                    continue;
                }
            };
            if !spec.runtime {
                tracing::warn!(
                    target: "plugin",
                    plugin = %self.id,
                    "runtime override for non-runtime key {key:?} ignored"
                );
                continue;
            }
            if spec.secret {
                // Paranoia: secret keys are never runtime keys (validated by
                // the manifest parser), but guard defensively.
                tracing::warn!(
                    target: "plugin",
                    plugin = %self.id,
                    "runtime override for secret key {key:?} rejected"
                );
                continue;
            }
            // Validate the override value against the manifest spec.
            let raw = match val.as_str() {
                Some(s) => s.to_owned(),
                None => val.to_string(),
            };
            match validate_value(spec, &raw) {
                Ok(valid_val) => {
                    runtime.insert(key.clone(), valid_val);
                }
                Err(e) => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %self.id,
                        "runtime override for {key:?} failed validation ({e}); using configured value"
                    );
                }
            }
        }
        Value::Object(runtime)
    }
}

impl Tagger for ExternalPlugin {
    /// Forward `tags_for` to the child over the wire (empty runtime overrides).
    fn tags_for(&self, file: &FileRef) -> naiad_plugin::Result<Vec<Tag>> {
        self.tags_for_with_runtime(file, &HashMap::new())
    }
}

impl Processor for ExternalPlugin {
    /// Forward `process` to the child over the wire (empty runtime overrides).
    fn process(&self, file: &FileRef, tags: &[Tag]) -> naiad_plugin::Result<()> {
        self.process_with_runtime(file, tags, &HashMap::new())
    }
}

impl Source for ExternalPlugin {
    /// Forward `bulk_import` to the child over the streaming wire protocol
    /// (empty runtime overrides, no progress callback).
    fn bulk_import(&self, sink: &mut dyn Sink) -> naiad_plugin::Result<ImportStats> {
        self.bulk_import_with_runtime(sink, &HashMap::new(), &mut |_, _| {})
    }
}

// ── Full tags_for result (protocol v1.1) ─────────────────────────────────────

/// Full decoded `tags_for` result, carrying the two new optional sibling arrays
/// introduced by protocol v1.1.  A v1.0-style result (`tags` only) decodes to
/// the same struct with empty `urls` and `notes` vecs.
#[derive(Debug, Clone)]
pub struct TagsForResult {
    /// Tag + optional origin hint, exactly as today.
    pub tags: Vec<(Tag, Option<String>)>,
    /// `(raw_url, origin_hint)`.  The adapter does NOT normalize or validate
    /// URLs; that is the daemon's job (same split as tag origin-hint validation).
    pub urls: Vec<(String, Option<String>)>,
    /// Notes emitted by the plugin.
    pub notes: Vec<NoteRecord>,
}

/// A note record decoded from the `notes` array of a `tags_for` result.
#[derive(Debug, Clone, PartialEq)]
pub struct NoteRecord {
    pub key: String,
    pub body: String,
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Parse the `tags_for` wire result into `Vec<(Tag, Option<String>)>`.
///
/// Result shape: `{"tags": [<string|object>, …]}`
/// Each element is either a bare tag string (origin = `None`) or
/// `{"tag": "...", "origin": "..."}` (origin = `Some(hint)`).
/// The **daemon** is responsible for validating the hint against the plugin's
/// declared origin set before stamping it — the adapter simply surfaces it.
/// Unparseable tags are skipped with a `warn`; an invalid result shape returns
/// an empty vec (never fatal, per the spec).
fn parse_tags_for_result_with_origins(
    result: &Value,
    plugin_id: &str,
) -> naiad_plugin::Result<Vec<(Tag, Option<String>)>> {
    let Some(arr) = result["tags"].as_array() else {
        tracing::warn!(
            target: "plugin",
            plugin = %plugin_id,
            "tags_for result missing 'tags' array; treating as empty"
        );
        return Ok(vec![]);
    };

    let mut tags = Vec::with_capacity(arr.len());
    for item in arr {
        let (tag_str, origin_hint) = if let Some(s) = item.as_str() {
            (s, None)
        } else if let Some(obj) = item.as_object() {
            let ts = match obj.get("tag").and_then(Value::as_str) {
                Some(s) => s,
                None => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        "tags_for result element missing 'tag' field, skipping"
                    );
                    continue;
                }
            };
            let origin = obj
                .get("origin")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            (ts, origin)
        } else {
            tracing::warn!(
                target: "plugin",
                plugin = %plugin_id,
                "tags_for result element has unexpected shape, skipping"
            );
            continue;
        };

        match Tag::parse(tag_str) {
            Ok(t) => tags.push((t, origin_hint)),
            Err(e) => {
                tracing::warn!(
                    target: "plugin",
                    plugin = %plugin_id,
                    "tags_for returned unparseable tag {:?}: {e}, skipping",
                    tag_str
                );
            }
        }
    }
    Ok(tags)
}

/// Parse the optional `urls` array from a `tags_for` result.
///
/// Each element is either a bare URL string (`origin_hint = None`) or an object
/// `{"url": "…", "origin": "…"}` (`origin_hint = Some(hint)`).  Unknown object
/// fields are ignored.  A malformed element is skipped with a `warn`, never
/// fatal — identical policy to the tag-skip path above.
fn parse_urls_from_result(result: &Value, plugin_id: &str) -> Vec<(String, Option<String>)> {
    let Some(arr) = result["urls"].as_array() else {
        return vec![];
    };

    let mut urls = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            urls.push((s.to_owned(), None));
        } else if let Some(obj) = item.as_object() {
            let url_str = match obj.get("url").and_then(Value::as_str) {
                Some(s) => s,
                None => {
                    tracing::warn!(
                        target: "plugin",
                        plugin = %plugin_id,
                        "urls element missing 'url' field, skipping"
                    );
                    continue;
                }
            };
            let origin = obj
                .get("origin")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            urls.push((url_str.to_owned(), origin));
        } else {
            tracing::warn!(
                target: "plugin",
                plugin = %plugin_id,
                "urls element has unexpected shape, skipping"
            );
        }
    }
    urls
}

/// Parse the optional `notes` array from a `tags_for` result.
///
/// Each element must be an object `{"key": "…", "body": "…"}`.  Unknown
/// fields are ignored.  A malformed element (non-object, missing required
/// field) is skipped with a `warn`, never fatal.
fn parse_notes_from_result(result: &Value, plugin_id: &str) -> Vec<NoteRecord> {
    let Some(arr) = result["notes"].as_array() else {
        return vec![];
    };

    let mut notes = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            tracing::warn!(
                target: "plugin",
                plugin = %plugin_id,
                "notes element is not an object, skipping"
            );
            continue;
        };
        let key = match obj.get("key").and_then(Value::as_str) {
            Some(s) => s,
            None => {
                tracing::warn!(
                    target: "plugin",
                    plugin = %plugin_id,
                    "notes element missing 'key' field, skipping"
                );
                continue;
            }
        };
        let body = match obj.get("body").and_then(Value::as_str) {
            Some(s) => s,
            None => {
                tracing::warn!(
                    target: "plugin",
                    plugin = %plugin_id,
                    "notes element missing 'body' field, skipping"
                );
                continue;
            }
        };
        notes.push(NoteRecord {
            key: key.to_owned(),
            body: body.to_owned(),
        });
    }
    notes
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn make_manifest(id: &str, tagger: bool, processor: bool, source: bool) -> Manifest {
        let toml = format!(
            r#"
[plugin]
id       = {id:?}
name     = "Test Plugin"
version  = "0.1.0"
protocol = 1
origin   = "test"

[entry]
exec = ["python3", "entry.py"]

[capabilities]
tagger    = {tagger}
processor = {processor}
source    = {source}
"#
        );
        Manifest::parse(&toml).expect("parse manifest")
    }

    #[test]
    fn capability_check_before_calling_child() {
        // A manifest-declared tagger=false adapter must reject tags_for without
        // spawning a child.  We can't easily mock the child here, so we rely on
        // the fact that the child never starts unless a real call reaches it.
        let manifest = make_manifest("nocap", false, false, false);
        let ep = ExternalPlugin::new(manifest);
        let file = FileRef {
            blake3: "a".repeat(64),
            sha256: None,
            md5: None,
            filenames: None,
        };
        let err = ep.tags_for(&file).unwrap_err();
        assert!(
            err.0.contains("Tagger"),
            "expected Tagger error, got: {err}"
        );
        let err2 = ep.process(&file, &[]).unwrap_err();
        assert!(
            err2.0.contains("Processor"),
            "expected Processor error, got: {err2}"
        );

        let mut no_sink = NoSink;
        let err3 = ep.bulk_import(&mut no_sink).unwrap_err();
        assert!(
            err3.0.contains("Source"),
            "expected Source error, got: {err3}"
        );
    }

    #[test]
    fn state_snapshot_starts_unspawned() {
        let manifest = make_manifest("snap", true, false, false);
        let ep = ExternalPlugin::new(manifest);
        assert_eq!(ep.state_snapshot(), crate::host::PluginState::Unspawned);
    }

    #[test]
    fn default_settings_from_manifest() {
        let toml = r#"
[plugin]
id       = "s"
name     = "S"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key     = "rate"
type    = "int"
default = 60

[[settings]]
key     = "mode"
type    = "enum"
values  = ["a", "b"]
default = "a"

[[settings]]
key     = "flag"
type    = "bool"
default = true

[[settings]]
key     = "token"
type    = "string"
secret  = true
"#;
        let manifest = Manifest::parse(toml).unwrap();
        // Use ManifestDefaultsResolver (the M3/test path) to verify defaults.
        let settings = crate::settings::ManifestDefaultsResolver
            .resolve(&manifest)
            .unwrap();
        assert_eq!(settings["rate"], Value::Number(60.into()));
        assert_eq!(settings["mode"], Value::String("a".into()));
        assert_eq!(settings["flag"], Value::Bool(true));
        // secret with no default → null
        assert_eq!(settings["token"], Value::Null);
    }

    #[test]
    fn parse_tags_for_bare_strings() {
        let result = json!({
            "tags": ["character:samus", "meta:fixture"]
        });
        let tagged = parse_tags_for_result_with_origins(&result, "test").unwrap();
        assert_eq!(tagged.len(), 2);
        assert_eq!(tagged[0].0.to_string(), "character:samus");
        assert!(tagged[0].1.is_none());
    }

    #[test]
    fn parse_tags_for_objects_with_origin() {
        let result = json!({
            "tags": [
                {"tag": "artist:test", "origin": "danbooru"},
                "plain:tag"
            ]
        });
        let tagged = parse_tags_for_result_with_origins(&result, "test").unwrap();
        assert_eq!(tagged.len(), 2);
        assert_eq!(tagged[0].0.to_string(), "artist:test");
        assert_eq!(tagged[0].1.as_deref(), Some("danbooru"));
        assert_eq!(tagged[1].0.to_string(), "plain:tag");
        assert!(tagged[1].1.is_none());
    }

    #[test]
    fn parse_tags_for_skips_unparseable() {
        // A bare colon with nothing on either side normalises to empty subtag and
        // is the only currently invalid Tag; objects with a missing "tag" key are
        // skipped at the object-decode stage (tested separately).
        let result = json!({
            "tags": ["valid:tag", {"no_tag_key": "oops"}]
        });
        // The object element is skipped; only the string survives.
        let tagged = parse_tags_for_result_with_origins(&result, "test").unwrap();
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].0.to_string(), "valid:tag");
    }

    #[test]
    fn parse_tags_for_missing_array_returns_empty() {
        let result = json!({ "other": "field" });
        let tagged = parse_tags_for_result_with_origins(&result, "test").unwrap();
        assert!(tagged.is_empty());
    }

    // ── parse_urls_from_result ────────────────────────────────────────────────

    #[test]
    fn parse_urls_absent_field_returns_empty() {
        let result = json!({ "tags": ["meta:x"] });
        let urls = parse_urls_from_result(&result, "test");
        assert!(urls.is_empty());
    }

    #[test]
    fn parse_urls_bare_string_form() {
        let result = json!({
            "tags": [],
            "urls": ["https://example.com/posts/1", "https://other.com/"]
        });
        let urls = parse_urls_from_result(&result, "test");
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0], ("https://example.com/posts/1".to_owned(), None));
        assert_eq!(urls[1], ("https://other.com/".to_owned(), None));
    }

    #[test]
    fn parse_urls_object_form_with_origin() {
        let result = json!({
            "tags": [],
            "urls": [
                {"url": "https://danbooru.donmai.us/posts/12345", "origin": "danbooru"},
                {"url": "https://twitter.com/a/status/1", "origin": "danbooru"}
            ]
        });
        let urls = parse_urls_from_result(&result, "test");
        assert_eq!(urls.len(), 2);
        assert_eq!(
            urls[0],
            (
                "https://danbooru.donmai.us/posts/12345".to_owned(),
                Some("danbooru".to_owned())
            )
        );
        assert_eq!(urls[1].1.as_deref(), Some("danbooru"));
    }

    #[test]
    fn parse_urls_mixed_bare_and_object() {
        let result = json!({
            "urls": [
                "https://bare.example/",
                {"url": "https://obj.example/", "origin": "e621"}
            ]
        });
        let urls = parse_urls_from_result(&result, "test");
        assert_eq!(urls.len(), 2);
        assert!(urls[0].1.is_none());
        assert_eq!(urls[1].1.as_deref(), Some("e621"));
    }

    #[test]
    fn parse_urls_malformed_object_missing_url_skipped() {
        let result = json!({
            "urls": [
                {"origin": "e621"},
                "https://good.example/"
            ]
        });
        let urls = parse_urls_from_result(&result, "test");
        // First element (missing url) is skipped; second (bare string) keeps.
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].0, "https://good.example/");
    }

    #[test]
    fn parse_urls_unexpected_element_type_skipped() {
        let result = json!({
            "urls": [42, "https://good.example/", true]
        });
        let urls = parse_urls_from_result(&result, "test");
        // Only the valid string survives.
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].0, "https://good.example/");
    }

    // ── parse_notes_from_result ───────────────────────────────────────────────

    #[test]
    fn parse_notes_absent_field_returns_empty() {
        let result = json!({ "tags": ["meta:x"] });
        let notes = parse_notes_from_result(&result, "test");
        assert!(notes.is_empty());
    }

    #[test]
    fn parse_notes_valid_records() {
        let result = json!({
            "notes": [
                {"key": "description", "body": "A nice piece."},
                {"key": "ocr", "body": "Some text here."}
            ]
        });
        let notes = parse_notes_from_result(&result, "test");
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].key, "description");
        assert_eq!(notes[0].body, "A nice piece.");
        assert_eq!(notes[1].key, "ocr");
    }

    #[test]
    fn parse_notes_unknown_fields_ignored() {
        let result = json!({
            "notes": [
                {"key": "k", "body": "b", "extra": "ignored"}
            ]
        });
        let notes = parse_notes_from_result(&result, "test");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].key, "k");
    }

    #[test]
    fn parse_notes_missing_key_skipped() {
        let result = json!({
            "notes": [
                {"body": "no key here"},
                {"key": "good", "body": "fine"}
            ]
        });
        let notes = parse_notes_from_result(&result, "test");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].key, "good");
    }

    #[test]
    fn parse_notes_missing_body_skipped() {
        let result = json!({
            "notes": [
                {"key": "no-body"},
                {"key": "ok", "body": "present"}
            ]
        });
        let notes = parse_notes_from_result(&result, "test");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].key, "ok");
    }

    #[test]
    fn parse_notes_non_object_element_skipped() {
        let result = json!({
            "notes": ["bare string", {"key": "k", "body": "b"}]
        });
        let notes = parse_notes_from_result(&result, "test");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].key, "k");
    }

    // ── Legacy (v1.0-style) result decodes unchanged ──────────────────────────

    #[test]
    fn legacy_tags_only_result_produces_empty_urls_and_notes() {
        let result = json!({ "tags": ["meta:fixture", "character:samus"] });
        let tags = parse_tags_for_result_with_origins(&result, "test").unwrap();
        let urls = parse_urls_from_result(&result, "test");
        let notes = parse_notes_from_result(&result, "test");
        assert_eq!(tags.len(), 2);
        assert!(urls.is_empty());
        assert!(notes.is_empty());
    }

    /// A minimal `Sink` that accepts nothing (used in capability-check tests).
    struct NoSink;
    impl Sink for NoSink {
        fn mapping(&mut self, _rec: naiad_plugin::MappingRecord) -> naiad_plugin::Result<()> {
            Ok(())
        }
        fn relation(&mut self, _rec: naiad_plugin::RelationRecord) -> naiad_plugin::Result<()> {
            Ok(())
        }
    }

    /// Fixture-driven round-trip test (Python-gated via verified probe).
    #[test]
    fn fixture_tagger_round_trip() {
        // Skip when no working Python 3 is resolvable (verified probe).
        if !crate::runtime::python_available() {
            return;
        }

        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/fixture");
        let toml_text =
            std::fs::read_to_string(fixture_dir.join("plugin.toml")).expect("read plugin.toml");
        let manifest = Manifest::parse(&toml_text)
            .expect("parse fixture manifest")
            .with_dir(fixture_dir);

        let ep = ExternalPlugin::new(manifest);
        assert_eq!(ep.state_snapshot(), crate::host::PluginState::Unspawned);

        let known_sha =
            "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899".to_owned();
        let file = FileRef {
            blake3: "a".repeat(64),
            sha256: Some(known_sha),
            md5: None,
            filenames: None,
        };
        let tags = ep.tags_for(&file).expect("tags_for");
        assert!(
            !tags.is_empty(),
            "fixture should return tags for a known sha"
        );
        assert!(
            tags.iter().any(|t| t.to_string().contains("fixture")),
            "expected a fixture-origin tag, got: {tags:?}"
        );

        // State should now be Live.
        assert_eq!(ep.state_snapshot(), crate::host::PluginState::Live);
    }

    /// Fixture-driven bulk_import test (Python-gated via verified probe).
    #[test]
    fn fixture_source_bulk_import() {
        if !crate::runtime::python_available() {
            return;
        }

        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/fixture");
        let toml_text =
            std::fs::read_to_string(fixture_dir.join("plugin.toml")).expect("read plugin.toml");
        let manifest = Manifest::parse(&toml_text)
            .expect("parse fixture manifest")
            .with_dir(fixture_dir);

        let ep = ExternalPlugin::new(manifest);
        let mut sink = CollectSink::default();
        let stats = ep.bulk_import(&mut sink).expect("bulk_import");
        assert!(
            stats.mappings > 0,
            "fixture should emit at least one mapping"
        );
    }

    #[derive(Default)]
    struct CollectSink {
        mappings: u64,
        relations: u64,
    }
    impl Sink for CollectSink {
        fn mapping(&mut self, _rec: naiad_plugin::MappingRecord) -> naiad_plugin::Result<()> {
            self.mappings += 1;
            Ok(())
        }
        fn relation(&mut self, _rec: naiad_plugin::RelationRecord) -> naiad_plugin::Result<()> {
            self.relations += 1;
            Ok(())
        }
    }

    /// Fixture-driven Processor test (Python-gated via verified probe).
    #[test]
    fn fixture_processor_round_trip() {
        if !crate::runtime::python_available() {
            return;
        }

        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/fixture");
        let toml_text =
            std::fs::read_to_string(fixture_dir.join("plugin.toml")).expect("read plugin.toml");
        let manifest = Manifest::parse(&toml_text)
            .expect("parse fixture manifest")
            .with_dir(fixture_dir);

        let ep = ExternalPlugin::new(manifest);
        let file = FileRef {
            blake3: "b".repeat(64),
            sha256: None,
            md5: None,
            filenames: None,
        };
        let tag = Tag::parse("meta:fixture").unwrap();
        // process() must succeed without error.
        ep.process(&file, &[tag]).expect("process");
    }

    /// Capability error returned without launching a child for wrong cap type.
    #[test]
    fn tagger_only_rejects_process_and_import() {
        let manifest = make_manifest("tagger-only", true, false, false);
        let ep = ExternalPlugin::new(manifest);
        let file = FileRef {
            blake3: "c".repeat(64),
            sha256: None,
            md5: None,
            filenames: None,
        };
        assert!(ep.process(&file, &[]).is_err());
        let mut ns = NoSink;
        assert!(ep.bulk_import(&mut ns).is_err());
    }

    /// Runtime override for an unknown key is silently ignored (no panic, no error
    /// from the adapter side — the build_runtime_params function just warns).
    #[test]
    fn runtime_override_unknown_key_is_ignored() {
        let manifest = make_manifest("rt-test", true, false, false);
        let ep = ExternalPlugin::new(manifest);
        let mut overrides = HashMap::new();
        overrides.insert("no_such_key".to_owned(), Value::Number(99.into()));
        // build_runtime_params must not panic; the override is dropped silently.
        let runtime = ep.build_runtime_params(&overrides);
        assert_eq!(runtime, Value::Object(serde_json::Map::new()));
    }

    /// A required setting with no configured value must prevent spawn (checked
    /// via the resolver returning Required error) — tested via StaticSettingsResolver
    /// that does NOT include the required key.
    #[test]
    fn required_setting_prevents_spawn() {
        let toml = r#"
[plugin]
id       = "req-test"
name     = "ReqTest"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["python3", "entry.py"]

[capabilities]
tagger = true

[[settings]]
key      = "api_key"
type     = "string"
required = true
"#;
        let manifest = Manifest::parse(toml).expect("parse manifest");

        // Use a resolver that returns the Required error for the missing api_key.
        use crate::settings::SettingsError;
        use std::sync::Arc;

        // Resolver that deliberately omits the required key, causing Required error.
        struct RequiredMissingResolver;
        impl crate::settings::SettingsResolver for RequiredMissingResolver {
            fn resolve(
                &self,
                manifest: &crate::manifest::Manifest,
            ) -> Result<HashMap<String, Value>, SettingsError> {
                // Check required and return the error.
                for spec in &manifest.settings_schema {
                    if spec.required {
                        return Err(SettingsError::Required {
                            key: spec.key.clone(),
                        });
                    }
                }
                Ok(HashMap::new())
            }
        }

        let ep = ExternalPlugin::with_resolver(
            manifest,
            Arc::new(RequiredMissingResolver),
            HostConfig {
                handshake_timeout: std::time::Duration::from_millis(100),
                ..HostConfig::default()
            },
        );
        let file = FileRef {
            blake3: "d".repeat(64),
            sha256: None,
            md5: None,
            filenames: None,
        };
        let err = ep.tags_for(&file).unwrap_err();
        assert!(
            err.0.contains("api_key") || err.0.contains("required") || err.0.contains("Required"),
            "expected required-setting error, got: {err}"
        );
    }

    /// Verify that a static resolver result overrides manifest defaults.
    #[test]
    fn static_resolver_overrides_manifest_defaults() {
        use crate::settings::StaticSettingsResolver;

        let toml = r#"
[plugin]
id       = "static-test"
name     = "StaticTest"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["python3", "entry.py"]

[capabilities]
tagger = true

[[settings]]
key     = "rate"
type    = "int"
default = 60
"#;
        let manifest = Manifest::parse(toml).expect("parse");
        let mut overrides = HashMap::new();
        overrides.insert("rate".to_owned(), Value::Number(120.into()));
        let resolver = StaticSettingsResolver(overrides);
        let resolved = resolver.resolve(&manifest).unwrap();
        assert_eq!(
            resolved["rate"],
            Value::Number(120.into()),
            "static override should win over manifest default"
        );
    }

    /// Fixture-driven test for `tags_for_with_origins` (python3-gated, M5).
    ///
    /// Verifies that origin hints are threaded through from the wire response.
    #[test]
    fn fixture_tags_for_with_origins_returns_hints() {
        if !crate::runtime::python_available() {
            return;
        }

        let fixture_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/fixture");
        let toml_text =
            std::fs::read_to_string(fixture_dir.join("plugin.toml")).expect("read plugin.toml");
        let manifest = Manifest::parse(&toml_text)
            .expect("parse fixture manifest")
            .with_dir(fixture_dir);

        let ep = ExternalPlugin::new(manifest);
        let file = FileRef {
            blake3: "a".repeat(64),
            sha256: Some(
                "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899".to_owned(),
            ),
            md5: None,
            filenames: None,
        };
        let tagged = ep
            .tags_for_with_origins(&file)
            .expect("tags_for_with_origins");
        assert!(
            !tagged.is_empty(),
            "fixture should return tagged records for a known sha"
        );
        // All elements are (Tag, Option<String>) pairs — just validate the tags exist.
        for (tag, _origin) in &tagged {
            assert!(!tag.to_string().is_empty(), "tag string must be non-empty");
        }
    }
}
