//! `naiad-plugin` — the in-process plugin contract.
//!
//! Capability traits (`Tagger`/`Processor`/`Source`) describe what a plugin can
//! do; a `Registry` indexes plugins by id. A `Sink` is the tier-agnostic output
//! of a bulk `Source` import — the same `Source` feeds a small client library or
//! a large server store depending on which `Sink` the host supplies.

use naiad_core::Tag;
use serde::{Deserialize, Serialize};

/// Error type for plugin operations.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct PluginError(pub String);

/// Convenience alias.
pub type Result<T> = std::result::Result<T, PluginError>;

/// Status of an imported record, mirroring Naiad's `status` column and Hydrus's
/// current/deleted split.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordStatus {
    /// A live mapping/relation.
    Current,
    /// A tombstone (explicit removal); wins over `Current` for the same key.
    Deleted,
}

/// Which relation a `RelationRecord` describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationKind {
    /// `from` (bad/alias) collapses to `to` (ideal).
    Sibling,
    /// `from` (child) implies `to` (parent).
    Parent,
}

/// A file as a plugin sees it for an on-demand lookup.
///
/// Wire format (JSON): `{"blake3": "...", "sha256": "..."}`.
/// `sha256` is omitted when `None` (backward-compatible — old plugins ignore
/// unknown fields and are unaffected by new optional fields).
/// `md5` is omitted when `None`; plugins that declare `needs = ["md5"]` in
/// their manifest will receive it when naiad can compute it from the file.
/// `filenames` is omitted when `None`; plugins that declare
/// `needs = ["filename"]` in their manifest will receive it when naiad can
/// resolve on-disk basenames for the file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRef {
    /// BLAKE3 hex (Naiad identity).
    pub blake3: String,
    /// SHA-256 hex interop key, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// MD5 hex, resolved on demand for plugins that declare `needs = ["md5"]`.
    /// `None` when not requested or when the file is missing/unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    /// Basenames of the file's present on-disk locations, resolved on demand
    /// for plugins that declare `needs = ["filename"]`. Deduplicated
    /// (order-preserving), capped at 8. `None` when not requested or when no
    /// present location exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filenames: Option<Vec<String>>,
}

/// One normalized file→tag record emitted by a bulk `Source`.
#[derive(Debug, Clone)]
pub struct MappingRecord {
    /// SHA-256 hex of the file the tag belongs to.
    pub sha256: String,
    /// The normalized tag.
    pub tag: Tag,
    pub status: RecordStatus,
}

/// One normalized tag→tag relation emitted by a bulk `Source`.
#[derive(Debug, Clone)]
pub struct RelationRecord {
    pub kind: RelationKind,
    /// Sibling: the alias (bad). Parent: the child.
    pub from: Tag,
    /// Sibling: the ideal. Parent: the parent.
    pub to: Tag,
    pub status: RecordStatus,
}

/// Counters returned by a bulk import.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportStats {
    pub mappings: u64,
    pub siblings: u64,
    pub parents: u64,
}

/// The tier-agnostic destination for a bulk `Source` import.
pub trait Sink {
    /// Accept one file→tag record.
    ///
    /// # Errors
    /// Returns an error if the record cannot be stored.
    fn mapping(&mut self, rec: MappingRecord) -> Result<()>;
    /// Accept one tag→tag relation record.
    ///
    /// # Errors
    /// Returns an error if the record cannot be stored.
    fn relation(&mut self, rec: RelationRecord) -> Result<()>;
}

/// Declared capabilities of a plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub tagger: bool,
    pub processor: bool,
    pub source: bool,
}

/// Every plugin is identified and declares its capabilities.
pub trait Plugin: Send {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn capabilities(&self) -> Capabilities;
}

/// On-demand, per-file tag lookup.
pub trait Tagger: Plugin {
    /// Return candidate tags for `file` (no side effects — preview-safe).
    ///
    /// # Errors
    /// Returns an error if the lookup fails.
    fn tags_for(&self, file: &FileRef) -> Result<Vec<Tag>>;
}

/// Side-effecting action over a file and its tags.
pub trait Processor: Plugin {
    /// Perform the processor's action.
    ///
    /// # Errors
    /// Returns an error if the action fails.
    fn process(&self, file: &FileRef, tags: &[Tag]) -> Result<()>;
}

/// Bulk ingest from an external store into a `Sink`.
pub trait Source: Plugin {
    /// Stream all records into `sink`.
    ///
    /// # Errors
    /// Returns an error if extraction fails.
    fn bulk_import(&self, sink: &mut dyn Sink) -> Result<ImportStats>;
}

/// Summary of one registered plugin, for `plugins.list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    pub capabilities: Capabilities,
}

/// An in-process registry of plugins, keyed by id.
#[derive(Default)]
pub struct Registry {
    plugins: Vec<Box<dyn Plugin>>,
}

impl Registry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            plugins: Vec::new(),
        }
    }

    /// Register a plugin.
    pub fn register(&mut self, plugin: Box<dyn Plugin>) {
        self.plugins.push(plugin);
    }

    /// Number of registered plugins.
    #[must_use]
    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    /// Whether the registry is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// The plugin with `id`, if registered.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&dyn Plugin> {
        self.plugins
            .iter()
            .find(|p| p.id() == id)
            .map(AsRef::as_ref)
    }

    /// Summaries of all registered plugins.
    #[must_use]
    pub fn list(&self) -> Vec<PluginInfo> {
        self.plugins
            .iter()
            .map(|p| PluginInfo {
                id: p.id().to_string(),
                name: p.name().to_string(),
                capabilities: p.capabilities(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── FileRef serde compat ──────────────────────────────────────────────────

    #[test]
    fn file_ref_serializes_without_optional_fields() {
        // When sha256 and md5 are None they must be omitted from the JSON wire
        // form — old plugins must see no change.
        let f = FileRef {
            blake3: "abc".to_owned(),
            sha256: None,
            md5: None,
            filenames: None,
        };
        let json = serde_json::to_string(&f).unwrap();
        // Must contain blake3 key.
        assert!(json.contains("\"blake3\""), "blake3 expected: {json}");
        // Must NOT contain sha256 or md5 when None.
        assert!(
            !json.contains("\"sha256\""),
            "sha256 must be absent when None: {json}"
        );
        assert!(
            !json.contains("\"md5\""),
            "md5 must be absent when None: {json}"
        );
    }

    #[test]
    fn file_ref_serializes_with_optional_fields() {
        let f = FileRef {
            blake3: "abc".to_owned(),
            sha256: Some("sha256hex".to_owned()),
            md5: Some("md5hex".to_owned()),
            filenames: None,
        };
        let json = serde_json::to_string(&f).unwrap();
        assert!(json.contains("\"sha256\""), "sha256 expected: {json}");
        assert!(json.contains("\"md5\""), "md5 expected: {json}");
    }

    #[test]
    fn file_ref_old_wire_json_parses_without_md5() {
        // Simulate an old wire message that has no md5 field — must parse OK.
        let old_json = r#"{"blake3":"abc","sha256":"sha256hex"}"#;
        let f: FileRef = serde_json::from_str(old_json).unwrap();
        assert_eq!(f.blake3, "abc");
        assert_eq!(f.sha256.as_deref(), Some("sha256hex"));
        assert!(
            f.md5.is_none(),
            "md5 must default to None for old wire JSON"
        );
    }

    #[test]
    fn file_ref_round_trips_all_fields() {
        let orig = FileRef {
            blake3: "blake3hex".to_owned(),
            sha256: Some("sha256hex".to_owned()),
            md5: Some("md5hex".to_owned()),
            filenames: None,
        };
        let json = serde_json::to_string(&orig).unwrap();
        let back: FileRef = serde_json::from_str(&json).unwrap();
        assert_eq!(back.blake3, orig.blake3);
        assert_eq!(back.sha256, orig.sha256);
        assert_eq!(back.md5, orig.md5);
    }

    #[test]
    fn fileref_filenames_roundtrip_and_omission() {
        // None → field absent on the wire (old-plugin compat).
        let r = FileRef {
            blake3: "aa".into(),
            sha256: None,
            md5: None,
            filenames: None,
        };
        let j = serde_json::to_value(&r).unwrap();
        assert!(j.get("filenames").is_none());
        // Old wire JSON (no field) → deserializes to None.
        let r2: FileRef = serde_json::from_str(r#"{"blake3": "bb"}"#).unwrap();
        assert!(r2.filenames.is_none());
        // Some → round-trips.
        let r3 = FileRef {
            blake3: "cc".into(),
            sha256: None,
            md5: None,
            filenames: Some(vec!["a.jpg".into(), "b.png".into()]),
        };
        let j3 = serde_json::to_value(&r3).unwrap();
        assert_eq!(j3["filenames"], serde_json::json!(["a.jpg", "b.png"]));
    }

    struct Dummy;
    impl Plugin for Dummy {
        fn id(&self) -> &str {
            "dummy"
        }
        fn name(&self) -> &str {
            "Dummy"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                tagger: true,
                processor: false,
                source: true,
            }
        }
    }

    #[test]
    fn registry_registers_and_lists() {
        let mut reg = Registry::new();
        reg.register(Box::new(Dummy));
        assert_eq!(reg.len(), 1);
        let info = reg.list();
        assert_eq!(info[0].id, "dummy");
        assert!(info[0].capabilities.tagger);
        assert!(info[0].capabilities.source);
        assert!(!info[0].capabilities.processor);
        assert!(reg.get("dummy").is_some());
        assert!(reg.get("missing").is_none());
    }
}
