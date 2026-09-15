//! `plugin.toml` manifest parsing and validation.
//!
//! Parses the full manifest schema from the spec including identity, entry,
//! capabilities, origin, and settings schema (types, defaults, ranges, `secret`,
//! `runtime`, enum).

use std::path::PathBuf;

use naiad_plugin::Capabilities;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

// ── Raw (TOML-deserialized) shape ─────────────────────────────────────────────

/// Intermediate representation of `[plugin]` in `plugin.toml`.
#[derive(Debug, Deserialize)]
struct RawPlugin {
    id: String,
    name: String,
    version: String,
    #[serde(default)]
    description: String,
    protocol: u16,
    /// Optional single-origin shorthand.
    origin: Option<String>,
    /// Optional multi-origin list (`origins = ["danbooru", "gelbooru"]`).
    origins: Option<Vec<String>>,
    /// Optional list of extra data the daemon must supply (e.g. `["md5"]`).
    #[serde(default)]
    needs: Vec<String>,
    /// True when this plugin's tags are model/inference output rather than a
    /// lookup (#292). Absent = false = scraped, so no bundled or third-party
    /// manifest changes.
    #[serde(default)]
    generated: bool,
}

/// Intermediate representation of `[entry]` in `plugin.toml`.
#[derive(Debug, Deserialize)]
struct RawEntry {
    /// Raw argv — mutually exclusive with `runtime`/`script`/`args`.
    exec: Option<Vec<String>>,
    /// Declared runtime (currently only `"python"`); the host resolves a
    /// working interpreter at spawn time.
    runtime: Option<String>,
    /// Script passed to the resolved interpreter; required with `runtime`.
    script: Option<String>,
    /// Extra arguments after the script; only valid with `runtime`.
    args: Option<Vec<String>>,
    #[serde(default)]
    env: std::collections::HashMap<String, String>,
}

/// Intermediate representation of `[capabilities]` in `plugin.toml`.
#[derive(Debug, Deserialize)]
struct RawCapabilities {
    #[serde(default)]
    tagger: bool,
    #[serde(default)]
    processor: bool,
    #[serde(default)]
    source: bool,
}

/// Intermediate representation of one `[[settings]]` entry.
#[derive(Debug, Deserialize)]
struct RawSetting {
    key: String,
    #[serde(rename = "type")]
    ty: String,
    #[serde(default)]
    secret: bool,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    runtime: bool,
    #[serde(default)]
    description: String,
    default: Option<toml::Value>,
    min: Option<i64>,
    max: Option<i64>,
    values: Option<Vec<String>>,
}

/// Full raw file.
#[derive(Debug, Deserialize)]
struct RawManifest {
    plugin: RawPlugin,
    entry: RawEntry,
    capabilities: RawCapabilities,
    #[serde(default)]
    settings: Vec<RawSetting>,
}

// ── Validated public types ────────────────────────────────────────────────────

/// The type and constraints for one setting declared in `[[settings]]`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum SettingType {
    /// Free-form UTF-8 text.
    String,
    /// 64-bit signed integer with optional inclusive bounds.
    Int { min: Option<i64>, max: Option<i64> },
    /// Boolean.
    Bool,
    /// One of a fixed set of string values.
    Enum {
        /// Allowed values; non-empty.
        values: Vec<std::string::String>,
    },
}

/// One setting declared in a plugin's `[[settings]]` block.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SettingSpec {
    /// Machine key — `[a-z0-9_]`, 1–64 chars.
    pub key: std::string::String,
    pub ty: SettingType,
    /// Masked in UI, stored in keyring, never synced or logged.
    pub secret: bool,
    /// Plugin refuses to start if a required key has no configured value.
    pub required: bool,
    /// May be overridden per-invocation from the point of use.
    pub runtime: bool,
    pub description: std::string::String,
    /// Default value encoded as a JSON-compatible string (for display /
    /// storage). `None` means no default.
    pub default: Option<SettingDefault>,
}

/// A validated default value for a setting.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum SettingDefault {
    Str(std::string::String),
    Int(i64),
    Bool(bool),
}

/// A parsed, validated `plugin.toml` manifest.
///
/// Construct with [`Manifest::parse`].
#[derive(Debug, Clone)]
pub struct Manifest {
    /// Unique plugin id — `^[a-z0-9][a-z0-9._-]{0,63}$`.
    pub id: std::string::String,
    /// Human-readable name for UI / `plugin list`.
    pub name: std::string::String,
    /// Plugin's own version string (semver, informational).
    pub version: std::string::String,
    /// Optional description.
    pub description: std::string::String,
    /// The protocol MAJOR this plugin claims to speak.
    pub protocol_major: u16,
    /// Declared runtime from `[entry].runtime`. When set, the host resolves a
    /// working interpreter at spawn time and `exec` holds the script + args to
    /// pass to it (never an interpreter command).
    pub runtime: Option<crate::runtime::Runtime>,
    /// Argv. With `runtime = None`: `argv[0]` is the executable, rest are
    /// literal arguments. With `runtime = Some(..)`: the script followed by
    /// its arguments, appended after the resolved interpreter.
    pub exec: Vec<std::string::String>,
    /// Extra environment variables for the child process (non-secret only).
    pub env: Vec<(std::string::String, std::string::String)>,
    /// Declared capabilities.
    pub capabilities: Capabilities,
    /// Primary origin (ADR 0026). Always non-empty; validated at parse.
    pub origin: std::string::String,
    /// Full set of origins this plugin may stamp (includes `origin` itself).
    pub origins: Vec<std::string::String>,
    /// Settings schema.
    pub settings_schema: Vec<SettingSpec>,
    /// Extra data this plugin declares it needs the daemon to supply.
    ///
    /// Recognized values:
    /// - `"md5"`: the daemon computes the file's MD5 hash before each
    ///   `tags_for` call and populates `FileRef.md5`.
    /// - `"filename"`: the daemon resolves on-disk basenames before each
    ///   `tags_for` call and populates `FileRef.filenames`.
    ///
    /// Unknown values are rejected at parse time.
    pub needs: Vec<std::string::String>,
    /// True when this plugin's tags are model/inference output rather than a
    /// lookup (ADR 0030 / #292). Applies to **every** origin the plugin
    /// declares. The daemon uses it to derive a service's `kind`, which in turn
    /// decides whether the push dialog ticks that service by default.
    /// Absent in the manifest = `false` = scraped.
    pub generated: bool,
    /// Directory the manifest was loaded from (set by the caller via
    /// [`Manifest::with_dir`]; empty on a raw parse).
    pub dir: PathBuf,
}

impl Manifest {
    /// Parse and validate a `plugin.toml` from its TOML text.
    ///
    /// Does **not** execute the plugin; safe to call during discovery.
    ///
    /// # Errors
    /// Returns [`Error::Manifest`] if any field is invalid.
    pub fn parse(toml_text: &str) -> Result<Self> {
        let raw: RawManifest =
            toml::from_str(toml_text).map_err(|e| Error::Manifest(e.to_string()))?;

        let id = validate_id(&raw.plugin.id)?;
        let protocol_major = raw.plugin.protocol;

        // ── entry: exec XOR runtime ───────────────────────────────────────────
        let (runtime, exec) = match (raw.entry.exec, raw.entry.runtime) {
            (Some(_), Some(_)) => {
                return Err(Error::Manifest(
                    "`[entry].exec` and `[entry].runtime` are mutually exclusive".into(),
                ));
            }
            (Some(exec), None) => {
                if raw.entry.script.is_some() || raw.entry.args.is_some() {
                    return Err(Error::Manifest(
                        "`[entry].script`/`[entry].args` are only valid with `[entry].runtime`"
                            .into(),
                    ));
                }
                if exec.is_empty() {
                    return Err(Error::Manifest("`[entry].exec` must not be empty".into()));
                }
                (None, exec)
            }
            (None, Some(rt)) => {
                let runtime = crate::runtime::Runtime::parse(&rt).ok_or_else(|| {
                    Error::Manifest(format!(
                        "`[entry].runtime` {rt:?} is not recognized (allowed: python)"
                    ))
                })?;
                let script = match raw.entry.script {
                    Some(s) if !s.trim().is_empty() => s,
                    _ => {
                        return Err(Error::Manifest(
                            "`[entry].script` is required (non-empty) with `[entry].runtime`"
                                .into(),
                        ));
                    }
                };
                let mut exec = vec![script];
                exec.extend(raw.entry.args.unwrap_or_default());
                (Some(runtime), exec)
            }
            (None, None) => {
                return Err(Error::Manifest(
                    "`[entry]` requires either `exec` or `runtime` + `script`".into(),
                ));
            }
        };

        // ── capabilities ──────────────────────────────────────────────────────
        let capabilities = Capabilities {
            tagger: raw.capabilities.tagger,
            processor: raw.capabilities.processor,
            source: raw.capabilities.source,
        };

        // ── origin ────────────────────────────────────────────────────────────
        // Resolve origin from either `origin` (single) or `origins` (multi).
        let origins: Vec<std::string::String> = if let Some(list) = raw.plugin.origins {
            if list.is_empty() {
                return Err(Error::Manifest(
                    "`[plugin].origins` must not be empty when set".into(),
                ));
            }
            list
        } else if let Some(o) = raw.plugin.origin {
            vec![o]
        } else {
            return Err(Error::Manifest(
                "`[plugin].origin` (or `origins`) is required".into(),
            ));
        };

        // Validate every origin. Trim before storing: the stored value is what
        // later gates per-record origin hints, so stray whitespace here would
        // make a correct hint mismatch forever.
        let origins: Vec<std::string::String> = origins
            .into_iter()
            .map(|o| {
                let o = o.trim().to_owned();
                validate_origin(&o).map(|()| o)
            })
            .collect::<Result<_>>()?;
        for i in 0..origins.len() {
            for j in (i + 1)..origins.len() {
                if origins[i] == origins[j] {
                    return Err(Error::Manifest(format!(
                        "duplicate origin {:?}",
                        origins[i]
                    )));
                }
            }
        }
        let origin = origins[0].clone();

        // ── env ───────────────────────────────────────────────────────────────
        let env: Vec<_> = raw.entry.env.into_iter().collect();

        // ── settings ──────────────────────────────────────────────────────────
        let settings_schema = raw
            .settings
            .into_iter()
            .map(validate_setting)
            .collect::<Result<Vec<_>>>()?;

        // Reject duplicate setting keys: storage keys on (plugin_id, key) and a
        // duplicate would make the resolved value order-dependent.
        for i in 0..settings_schema.len() {
            for j in (i + 1)..settings_schema.len() {
                if settings_schema[i].key == settings_schema[j].key {
                    return Err(Error::Manifest(format!(
                        "duplicate setting key {:?}",
                        settings_schema[i].key
                    )));
                }
            }
        }

        // ── needs ─────────────────────────────────────────────────────────────
        // Validate each entry against the closed set of known token names.
        // Unknown entries are rejected so future protocol extensions can
        // add new tokens without silently ignoring typos in existing manifests.
        let needs = validate_needs(raw.plugin.needs)?;

        Ok(Self {
            id,
            name: require_nonempty("name", raw.plugin.name)?,
            version: require_nonempty("version", raw.plugin.version)?,
            description: raw.plugin.description,
            protocol_major,
            runtime,
            exec,
            env,
            capabilities,
            origin,
            origins,
            settings_schema,
            needs,
            generated: raw.plugin.generated,
            dir: PathBuf::new(),
        })
    }

    /// Attach the directory this manifest was loaded from.
    #[must_use]
    pub fn with_dir(mut self, dir: PathBuf) -> Self {
        self.dir = dir;
        self
    }

    /// Returns `true` if this plugin declares it needs the daemon to supply
    /// MD5 hashes in `FileRef.md5` before each `tags_for` call.
    #[must_use]
    pub fn needs_md5(&self) -> bool {
        self.needs.iter().any(|n| n == "md5")
    }

    /// Returns `true` if this plugin declares it needs the daemon to supply
    /// on-disk filenames in `FileRef.filenames` before each `tags_for` call.
    #[must_use]
    pub fn needs_filename(&self) -> bool {
        self.needs.iter().any(|n| n == "filename")
    }
}

// ── Validation helpers ────────────────────────────────────────────────────────

/// Validates `^[a-z0-9][a-z0-9._-]{0,63}$`.
fn validate_id(id: &str) -> Result<std::string::String> {
    if id.is_empty() {
        return Err(Error::Manifest("`[plugin].id` must not be empty".into()));
    }
    // First char: [a-z0-9]
    let mut chars = id.chars();
    let first = chars.next().expect("non-empty checked above");
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return Err(Error::Manifest(format!(
            "`[plugin].id` first char must be [a-z0-9], got {:?}",
            first
        )));
    }
    // Rest: [a-z0-9._-], total length 1..=64
    if id.len() > 64 {
        return Err(Error::Manifest(format!(
            "`[plugin].id` must be ≤64 chars, got {}",
            id.len()
        )));
    }
    for c in chars {
        if !matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-') {
            return Err(Error::Manifest(format!(
                "`[plugin].id` contains invalid char {:?} (allowed: [a-z0-9._-])",
                c
            )));
        }
    }
    Ok(id.to_owned())
}

/// Validates an origin string per ADR 0026: ≤128 UTF-8 bytes, non-blank, no
/// control characters.
fn validate_origin(origin: &str) -> Result<()> {
    if origin.trim().is_empty() {
        return Err(Error::Manifest("plugin origin must not be blank".into()));
    }
    if origin.len() > 128 {
        return Err(Error::Manifest(format!(
            "plugin origin must be ≤128 UTF-8 bytes, got {}",
            origin.len()
        )));
    }
    if origin.chars().any(|c| c.is_control()) {
        return Err(Error::Manifest(
            "plugin origin must not contain control characters".into(),
        ));
    }
    Ok(())
}

fn require_nonempty(field: &str, value: std::string::String) -> Result<std::string::String> {
    if value.trim().is_empty() {
        Err(Error::Manifest(format!(
            "`[plugin].{field}` must not be empty"
        )))
    } else {
        Ok(value)
    }
}

/// Closed set of values accepted in the `[plugin].needs` list.
///
/// Unknown values are rejected so future extensions can add tokens without
/// silently ignoring typos in existing manifests.
/// Recognized tokens: `"md5"` (hash) and `"filename"` (on-disk basenames).
const KNOWN_NEEDS: &[&str] = &["md5", "filename"];

/// Validate the `needs` list from the manifest.  Each entry must be one of
/// [`KNOWN_NEEDS`].  Duplicates are rejected.
fn validate_needs(raw: Vec<std::string::String>) -> Result<Vec<std::string::String>> {
    for n in &raw {
        if !KNOWN_NEEDS.contains(&n.as_str()) {
            return Err(Error::Manifest(format!(
                "`[plugin].needs` entry {:?} is not recognized (allowed: {})",
                n,
                KNOWN_NEEDS.join(", ")
            )));
        }
    }
    for i in 0..raw.len() {
        for j in (i + 1)..raw.len() {
            if raw[i] == raw[j] {
                return Err(Error::Manifest(format!(
                    "`[plugin].needs` contains duplicate entry {:?}",
                    raw[i]
                )));
            }
        }
    }
    Ok(raw)
}

/// Validates one `[[settings]]` entry into a [`SettingSpec`].
fn validate_setting(raw: RawSetting) -> Result<SettingSpec> {
    // Key: [a-z0-9_], 1–64 chars.
    if raw.key.is_empty() || raw.key.len() > 64 {
        return Err(Error::Manifest(format!(
            "setting key {:?} must be 1–64 chars",
            raw.key
        )));
    }
    for c in raw.key.chars() {
        if !matches!(c, 'a'..='z' | '0'..='9' | '_') {
            return Err(Error::Manifest(format!(
                "setting key {:?} contains invalid char {:?} (allowed: [a-z0-9_])",
                raw.key, c
            )));
        }
    }

    let ty = match raw.ty.as_str() {
        "string" => {
            if raw.min.is_some() || raw.max.is_some() {
                return Err(Error::Manifest(format!(
                    "setting {:?}: `min`/`max` are only valid for `type = \"int\"`",
                    raw.key
                )));
            }
            if raw.values.is_some() {
                return Err(Error::Manifest(format!(
                    "setting {:?}: `values` is only valid for `type = \"enum\"`",
                    raw.key
                )));
            }
            SettingType::String
        }
        "int" => {
            if raw.values.is_some() {
                return Err(Error::Manifest(format!(
                    "setting {:?}: `values` is only valid for `type = \"enum\"`",
                    raw.key
                )));
            }
            let min = raw.min;
            let max = raw.max;
            if let (Some(lo), Some(hi)) = (min, max) {
                if lo > hi {
                    return Err(Error::Manifest(format!(
                        "setting {:?}: `min` ({}) must be ≤ `max` ({})",
                        raw.key, lo, hi
                    )));
                }
            }
            SettingType::Int { min, max }
        }
        "bool" => {
            if raw.min.is_some() || raw.max.is_some() {
                return Err(Error::Manifest(format!(
                    "setting {:?}: `min`/`max` are only valid for `type = \"int\"`",
                    raw.key
                )));
            }
            if raw.values.is_some() {
                return Err(Error::Manifest(format!(
                    "setting {:?}: `values` is only valid for `type = \"enum\"`",
                    raw.key
                )));
            }
            SettingType::Bool
        }
        "enum" => {
            if raw.min.is_some() || raw.max.is_some() {
                return Err(Error::Manifest(format!(
                    "setting {:?}: `min`/`max` are only valid for `type = \"int\"`",
                    raw.key
                )));
            }
            let values = match raw.values {
                Some(v) if !v.is_empty() => v,
                Some(_) => {
                    return Err(Error::Manifest(format!(
                        "setting {:?}: `values` must be a non-empty list for `type = \"enum\"`",
                        raw.key
                    )));
                }
                None => {
                    return Err(Error::Manifest(format!(
                        "setting {:?}: `values` is required for `type = \"enum\"`",
                        raw.key
                    )));
                }
            };
            SettingType::Enum { values }
        }
        other => {
            return Err(Error::Manifest(format!(
                "setting {:?}: unknown type {:?} (expected string|int|bool|enum)",
                raw.key, other
            )));
        }
    };

    // Validate and convert the default value.
    let default = raw
        .default
        .map(|v| parse_default(&raw.key, &ty, v))
        .transpose()?;

    // Secrets must not be `runtime` (they are not per-invocation ephemeral knobs).
    if raw.secret && raw.runtime {
        return Err(Error::Manifest(format!(
            "setting {:?}: `secret = true` and `runtime = true` are mutually exclusive",
            raw.key
        )));
    }

    Ok(SettingSpec {
        key: raw.key,
        ty,
        secret: raw.secret,
        required: raw.required,
        runtime: raw.runtime,
        description: raw.description,
        default,
    })
}

/// Converts a raw TOML value to a [`SettingDefault`] consistent with `ty`.
fn parse_default(key: &str, ty: &SettingType, value: toml::Value) -> Result<SettingDefault> {
    match ty {
        SettingType::String => match value {
            toml::Value::String(s) => Ok(SettingDefault::Str(s)),
            other => Err(Error::Manifest(format!(
                "setting {key:?}: default must be a string, got {other:?}"
            ))),
        },
        SettingType::Int { min, max } => {
            let n = match value {
                toml::Value::Integer(n) => n,
                other => {
                    return Err(Error::Manifest(format!(
                        "setting {key:?}: default must be an integer, got {other:?}"
                    )));
                }
            };
            if let Some(lo) = min {
                if n < *lo {
                    return Err(Error::Manifest(format!(
                        "setting {key:?}: default {n} is below min {lo}"
                    )));
                }
            }
            if let Some(hi) = max {
                if n > *hi {
                    return Err(Error::Manifest(format!(
                        "setting {key:?}: default {n} is above max {hi}"
                    )));
                }
            }
            Ok(SettingDefault::Int(n))
        }
        SettingType::Bool => match value {
            toml::Value::Boolean(b) => Ok(SettingDefault::Bool(b)),
            other => Err(Error::Manifest(format!(
                "setting {key:?}: default must be a boolean, got {other:?}"
            ))),
        },
        SettingType::Enum { values } => match value {
            toml::Value::String(s) => {
                if !values.contains(&s) {
                    Err(Error::Manifest(format!(
                        "setting {key:?}: default {s:?} is not one of {:?}",
                        values
                    )))
                } else {
                    Ok(SettingDefault::Str(s))
                }
            }
            other => Err(Error::Manifest(format!(
                "setting {key:?}: default must be a string for enum type, got {other:?}"
            ))),
        },
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── Happy path ────────────────────────────────────────────────────────────

    const BOORU_TOML: &str = r#"
[plugin]
id          = "booru"
name        = "Booru hash lookup"
version     = "1.0.0"
description = "Look up tags by SHA-256 on danbooru/gelbooru."
protocol    = 1
origin      = "danbooru"

[entry]
exec = ["python3", "entry.py"]

[capabilities]
tagger    = true
processor = false
source    = false

[[settings]]
key         = "api_key"
type        = "string"
secret      = true
required    = false
description = "danbooru API key."

[[settings]]
key         = "site"
type        = "enum"
values      = ["danbooru", "gelbooru"]
default     = "danbooru"
description = "Which booru to query."

[[settings]]
key         = "rate_limit_per_min"
type        = "int"
default     = 60
min         = 1
max         = 600
description = "Max requests per minute."

[[settings]]
key         = "min_score"
type        = "int"
default     = 0
runtime     = true
description = "Drop tags from posts below this score."
"#;

    #[test]
    fn parse_booru_manifest_happy() {
        let m = Manifest::parse(BOORU_TOML).expect("parse failed");
        assert_eq!(m.id, "booru");
        assert_eq!(m.name, "Booru hash lookup");
        assert_eq!(m.version, "1.0.0");
        assert_eq!(m.protocol_major, 1);
        assert_eq!(m.exec, vec!["python3", "entry.py"]);
        assert!(m.capabilities.tagger);
        assert!(!m.capabilities.processor);
        assert!(!m.capabilities.source);
        assert_eq!(m.origin, "danbooru");
        assert_eq!(m.origins, vec!["danbooru"]);
        assert_eq!(m.settings_schema.len(), 4);
    }

    // ── #292: [plugin].generated ──────────────────────────────────────────

    #[test]
    fn generated_defaults_to_false() {
        let m = Manifest::parse(BOORU_TOML).expect("parse failed");
        assert!(
            !m.generated,
            "absent `generated` means scraped — no bundled manifest changes"
        );
    }

    #[test]
    fn generated_parses() {
        let toml = BOORU_TOML.replace(
            "origin      = \"danbooru\"",
            "origin      = \"danbooru\"\ngenerated   = true",
        );
        let m = Manifest::parse(&toml).expect("parse failed");
        assert!(m.generated, "`generated = true` must round-trip");
    }

    /// D5's claim, made checkable: every bundled plugin is a lookup scraper, so
    /// none of them needs the new field and none of them may quietly gain it.
    #[test]
    fn bundled_manifests_still_parse() {
        // CARGO_MANIFEST_DIR = crates/plugin-host → parent = crates/ → parent = root
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("workspace root")
            .join("plugins");
        let mut seen = 0usize;
        for entry in std::fs::read_dir(&root).expect("read plugins dir") {
            let dir = entry.expect("dir entry").path();
            let toml_path = dir.join("plugin.toml");
            if !toml_path.is_file() {
                continue;
            }
            let text = std::fs::read_to_string(&toml_path)
                .unwrap_or_else(|e| panic!("read {toml_path:?}: {e}"));
            let m = Manifest::parse(&text)
                .unwrap_or_else(|e| panic!("bundled manifest {toml_path:?} must parse: {e}"));
            assert!(
                !m.generated,
                "bundled plugin {} is a lookup scraper; it must not declare generated",
                m.id
            );
            seen += 1;
        }
        assert_eq!(seen, 5, "expected the five bundled plugins");
    }

    #[test]
    fn parse_multi_origins() {
        let toml = r#"
[plugin]
id       = "multi"
name     = "Multi"
version  = "0.1.0"
protocol = 1
origins  = ["danbooru", "gelbooru"]

[entry]
exec = ["python3", "e.py"]

[capabilities]
"#;
        let m = Manifest::parse(toml).expect("parse failed");
        assert_eq!(m.origin, "danbooru");
        assert_eq!(m.origins, vec!["danbooru", "gelbooru"]);
    }

    #[test]
    fn parse_all_setting_types() {
        let toml = r#"
[plugin]
id       = "typedemo"
name     = "Type demo"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]
tagger = true

[[settings]]
key     = "s"
type    = "string"
default = "hello"

[[settings]]
key     = "n"
type    = "int"
default = 42
min     = 0
max     = 100

[[settings]]
key     = "b"
type    = "bool"
default = true

[[settings]]
key     = "e"
type    = "enum"
values  = ["a", "b"]
default = "a"
"#;
        let m = Manifest::parse(toml).expect("parse failed");
        assert_eq!(m.settings_schema.len(), 4);
        assert_eq!(m.settings_schema[0].ty, SettingType::String);
        assert_eq!(
            m.settings_schema[0].default,
            Some(SettingDefault::Str("hello".into()))
        );
        assert_eq!(
            m.settings_schema[1].ty,
            SettingType::Int {
                min: Some(0),
                max: Some(100)
            }
        );
        assert_eq!(m.settings_schema[1].default, Some(SettingDefault::Int(42)));
        assert_eq!(m.settings_schema[2].ty, SettingType::Bool);
        assert_eq!(
            m.settings_schema[2].default,
            Some(SettingDefault::Bool(true))
        );
        assert_eq!(
            m.settings_schema[3].ty,
            SettingType::Enum {
                values: vec!["a".into(), "b".into()]
            }
        );
        assert_eq!(
            m.settings_schema[3].default,
            Some(SettingDefault::Str("a".into()))
        );
    }

    #[test]
    fn setting_flags_secret_and_runtime() {
        let toml = r#"
[plugin]
id       = "flags"
name     = "Flags"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key     = "key"
type    = "string"
secret  = true

[[settings]]
key     = "knob"
type    = "int"
runtime = true
"#;
        let m = Manifest::parse(toml).expect("parse failed");
        assert!(m.settings_schema[0].secret);
        assert!(!m.settings_schema[0].runtime);
        assert!(!m.settings_schema[1].secret);
        assert!(m.settings_schema[1].runtime);
    }

    #[test]
    fn env_parsed() {
        let toml = r#"
[plugin]
id       = "envtest"
name     = "EnvTest"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]
env  = { PYTHONUNBUFFERED = "1", FOO = "bar" }

[capabilities]
"#;
        let m = Manifest::parse(toml).expect("parse failed");
        let env: std::collections::HashMap<_, _> = m.env.into_iter().collect();
        assert_eq!(env.get("PYTHONUNBUFFERED"), Some(&"1".to_string()));
        assert_eq!(env.get("FOO"), Some(&"bar".to_string()));
    }

    // ── ID validation ─────────────────────────────────────────────────────────

    fn make_minimal(id: &str) -> std::string::String {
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
"#
        )
    }

    #[test]
    fn id_valid_variants() {
        for id in ["a", "z0", "foo-bar", "my.plugin", "foo_bar", "a1b2c3"] {
            Manifest::parse(&make_minimal(id)).unwrap_or_else(|e| {
                panic!("id {id:?} should be valid: {e}");
            });
        }
    }

    #[test]
    fn id_invalid_start() {
        let err = Manifest::parse(&make_minimal("-bad")).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn id_too_long() {
        let long = "a".repeat(65);
        let err = Manifest::parse(&make_minimal(&long)).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn id_invalid_char() {
        let err = Manifest::parse(&make_minimal("bad!char")).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn id_uppercase_rejected() {
        let err = Manifest::parse(&make_minimal("MyPlugin")).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    // ── Origin validation ─────────────────────────────────────────────────────

    #[test]
    fn origin_blank_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "   "

[entry]
exec = ["demo"]

[capabilities]
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn origin_too_long_rejected() {
        let long = "a".repeat(129);
        let toml = format!(
            r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = {long:?}

[entry]
exec = ["demo"]

[capabilities]
"#
        );
        let err = Manifest::parse(&toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn origin_control_char_rejected() {
        let toml = "[plugin]\nid=\"x\"\nname=\"X\"\nversion=\"1.0.0\"\nprotocol=1\norigin=\"bad\\u0000origin\"\n[entry]\nexec=[\"demo\"]\n[capabilities]\n";
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn origin_missing_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1

[entry]
exec = ["demo"]

[capabilities]
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    // ── Capabilities ──────────────────────────────────────────────────────────

    #[test]
    fn capabilities_all_false_allowed() {
        // A plugin can declare no capabilities (unusual but not invalid at parse time).
        let m = Manifest::parse(&make_minimal("nocap")).expect("parse failed");
        assert!(!m.capabilities.tagger);
        assert!(!m.capabilities.processor);
        assert!(!m.capabilities.source);
    }

    // ── Exec ──────────────────────────────────────────────────────────────────

    #[test]
    fn empty_exec_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = []

[capabilities]
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    // ── Runtime entry ─────────────────────────────────────────────────────────

    fn entry_manifest(entry: &str) -> std::string::String {
        format!(
            r#"
[plugin]
id       = "rt"
name     = "RT"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
{entry}

[capabilities]
"#
        )
    }

    #[test]
    fn runtime_entry_happy() {
        let m = Manifest::parse(&entry_manifest(
            "runtime = \"python\"\nscript = \"entry.py\"\nargs = [\"--fast\"]",
        ))
        .expect("parse failed");
        assert_eq!(m.runtime, Some(crate::runtime::Runtime::Python));
        assert_eq!(m.exec, vec!["entry.py", "--fast"]);
    }

    #[test]
    fn runtime_entry_without_args() {
        let m = Manifest::parse(&entry_manifest(
            "runtime = \"python\"\nscript = \"entry.py\"",
        ))
        .expect("parse failed");
        assert_eq!(m.runtime, Some(crate::runtime::Runtime::Python));
        assert_eq!(m.exec, vec!["entry.py"]);
    }

    #[test]
    fn exec_entry_has_no_runtime() {
        let m =
            Manifest::parse(&entry_manifest("exec = [\"demo\", \"-x\"]")).expect("parse failed");
        assert_eq!(m.runtime, None);
        assert_eq!(m.exec, vec!["demo", "-x"]);
    }

    #[test]
    fn runtime_and_exec_mutually_exclusive() {
        let err = Manifest::parse(&entry_manifest(
            "exec = [\"python3\", \"e.py\"]\nruntime = \"python\"\nscript = \"e.py\"",
        ))
        .unwrap_err();
        assert!(err.to_string().contains("mutually exclusive"), "{err}");
    }

    #[test]
    fn unknown_runtime_rejected() {
        let err =
            Manifest::parse(&entry_manifest("runtime = \"node\"\nscript = \"e.js\"")).unwrap_err();
        assert!(err.to_string().contains("not recognized"), "{err}");
    }

    #[test]
    fn runtime_without_script_rejected() {
        let err = Manifest::parse(&entry_manifest("runtime = \"python\"")).unwrap_err();
        assert!(err.to_string().contains("script"), "{err}");
    }

    #[test]
    fn runtime_with_blank_script_rejected() {
        let err =
            Manifest::parse(&entry_manifest("runtime = \"python\"\nscript = \"  \"")).unwrap_err();
        assert!(err.to_string().contains("script"), "{err}");
    }

    #[test]
    fn script_without_runtime_rejected() {
        let err =
            Manifest::parse(&entry_manifest("exec = [\"demo\"]\nscript = \"e.py\"")).unwrap_err();
        assert!(err.to_string().contains("only valid with"), "{err}");
    }

    #[test]
    fn entry_with_neither_exec_nor_runtime_rejected() {
        let err = Manifest::parse(&entry_manifest("env = { A = \"1\" }")).unwrap_err();
        assert!(
            err.to_string().contains("either `exec` or `runtime`"),
            "{err}"
        );
    }

    // ── Settings schema validation ────────────────────────────────────────────

    #[test]
    fn enum_without_values_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key  = "site"
type = "enum"
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn enum_with_empty_values_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key    = "site"
type   = "enum"
values = []
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn int_min_above_max_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key  = "n"
type = "int"
min  = 100
max  = 10
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn int_default_below_min_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key     = "n"
type    = "int"
default = 0
min     = 1
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn int_default_above_max_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key     = "n"
type    = "int"
default = 1000
max     = 100
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn enum_default_not_in_values_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key     = "site"
type    = "enum"
values  = ["danbooru", "gelbooru"]
default = "unknown"
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn secret_and_runtime_mutually_exclusive() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key     = "api_key"
type    = "string"
secret  = true
runtime = true
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn unknown_setting_type_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key  = "foo"
type = "float"
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn string_with_min_max_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key  = "s"
type = "string"
min  = 1
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn duplicate_setting_key_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"

[entry]
exec = ["demo"]

[capabilities]

[[settings]]
key  = "api_key"
type = "string"

[[settings]]
key  = "api_key"
type = "int"
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    #[test]
    fn origins_empty_list_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origins  = []

[entry]
exec = ["demo"]

[capabilities]
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }

    // ── needs field ───────────────────────────────────────────────────────────

    #[test]
    fn needs_md5_parsed_and_exposed() {
        let toml = r#"
[plugin]
id       = "r34"
name     = "rule34"
version  = "1.0.0"
protocol = 1
origin   = "rule34"
needs    = ["md5"]

[entry]
exec = ["python3", "entry.py"]

[capabilities]
tagger = true
"#;
        let m = Manifest::parse(toml).expect("parse failed");
        assert_eq!(m.needs, vec!["md5"]);
        assert!(m.needs_md5(), "needs_md5() must be true");
    }

    #[test]
    fn needs_filename_parsed_and_exposed() {
        let toml = r#"
[plugin]
id       = "r34"
name     = "rule34"
version  = "1.0.0"
protocol = 1
origin   = "rule34"
needs    = ["filename"]

[entry]
exec = ["python3", "entry.py"]

[capabilities]
tagger = true
"#;
        let m = Manifest::parse(toml).expect("parse failed");
        assert_eq!(m.needs, vec!["filename"]);
        assert!(m.needs_filename(), "needs_filename() must be true");
        assert!(!m.needs_md5(), "needs_md5() must be false");
    }

    #[test]
    fn needs_md5_and_filename_together() {
        let toml = r#"
[plugin]
id       = "r34"
name     = "rule34"
version  = "1.0.0"
protocol = 1
origin   = "rule34"
needs    = ["md5", "filename"]

[entry]
exec = ["python3", "entry.py"]

[capabilities]
tagger = true
"#;
        let m = Manifest::parse(toml).expect("parse failed");
        assert!(m.needs_md5(), "needs_md5() must be true");
        assert!(m.needs_filename(), "needs_filename() must be true");
    }

    #[test]
    fn needs_empty_is_default() {
        // A manifest without `needs` must default to an empty list (backward compat).
        let m = Manifest::parse(
            r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"
[entry]
exec = ["demo"]
[capabilities]
"#,
        )
        .expect("parse failed");
        assert!(m.needs.is_empty());
        assert!(!m.needs_md5());
    }

    #[test]
    fn needs_unknown_token_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"
needs    = ["sha512"]
[entry]
exec = ["demo"]
[capabilities]
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
        let msg = err.to_string();
        assert!(
            msg.contains("sha512") || msg.contains("not recognized"),
            "{msg}"
        );
    }

    #[test]
    fn needs_duplicate_rejected() {
        let toml = r#"
[plugin]
id       = "x"
name     = "X"
version  = "1.0.0"
protocol = 1
origin   = "test"
needs    = ["md5", "md5"]
[entry]
exec = ["demo"]
[capabilities]
"#;
        let err = Manifest::parse(toml).unwrap_err();
        assert!(matches!(err, Error::Manifest(_)), "{err:?}");
    }
}
