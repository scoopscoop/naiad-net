//! Plugin protocol version constant and handshake request/response types.
//!
//! The plugin protocol is versioned **MAJOR.MINOR**, independent of the sync
//! wire (`netproto::PROTOCOL_VERSION`) and of any plugin's own `version`.
//!
//! - **Major** must match exactly between daemon and plugin.
//! - **Minor** is backward-compatible: the daemon may add request fields and
//!   methods within a major; a plugin ignores unknown fields and may reject
//!   unknown methods with `error.code = "unsupported_method"`.

use naiad_plugin::Capabilities;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

// ── Version constant ──────────────────────────────────────────────────────────

/// The daemon's plugin protocol version: `(major, minor)`.
///
/// `(1, 1)` adds optional `urls`/`notes` sibling arrays to the `tags_for`
/// result. Major stays `1` so all existing plugins pass `validate_handshake`.
pub const PLUGIN_PROTOCOL: (u16, u16) = (1, 1);

// ── Handshake request (`initialize`) ─────────────────────────────────────────

/// Information about the host daemon, sent in the `initialize` request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    /// Always `"naiad"`.
    pub name: std::string::String,
    /// The daemon's own version string (from `CARGO_PKG_VERSION`).
    pub version: std::string::String,
}

/// Params of the `initialize` request (daemon → plugin).
///
/// Carried inside a [`codec::Request`] with `method = "initialize"` and
/// `id = 0`.
///
/// Secrets are delivered **only here, over the pipe** — never on argv or in
/// the child environment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitializeParams {
    pub protocol_major: u16,
    pub protocol_minor: u16,
    /// The plugin id the daemon expects (must match the manifest and
    /// `initialized` response).
    pub plugin_id: std::string::String,
    /// Host identification.
    pub host: HostInfo,
    /// Resolved settings — both non-secret (from DB) and secret (from
    /// keyring/file) values, merged.  The daemon redacts secret values from
    /// any log output before writing this object.
    pub settings: std::collections::HashMap<std::string::String, serde_json::Value>,
}

// ── Handshake response (`initialized`) ───────────────────────────────────────

/// The capability flags as serialised in the handshake response.
///
/// A flat struct mirrors the manifest `[capabilities]` block exactly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HandshakeCapabilities {
    #[serde(default)]
    pub tagger: bool,
    #[serde(default)]
    pub processor: bool,
    #[serde(default)]
    pub source: bool,
}

impl HandshakeCapabilities {
    /// Build from the canonical [`Capabilities`] type.
    #[must_use]
    pub fn from_capabilities(c: Capabilities) -> Self {
        Self {
            tagger: c.tagger,
            processor: c.processor,
            source: c.source,
        }
    }

    /// Convert to the canonical [`Capabilities`] type.
    #[must_use]
    pub fn to_capabilities(self) -> Capabilities {
        Capabilities {
            tagger: self.tagger,
            processor: self.processor,
            source: self.source,
        }
    }
}

impl std::fmt::Display for HandshakeCapabilities {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{{tagger={}, processor={}, source={}}}",
            self.tagger, self.processor, self.source
        )
    }
}

/// Result body of a successful `initialized` response (plugin → daemon).
///
/// Carried inside a [`codec::Response`] with the same `id` as the
/// `initialize` request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitializedResult {
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub plugin_id: std::string::String,
    pub capabilities: HandshakeCapabilities,
}

// ── Version negotiation ───────────────────────────────────────────────────────

/// Outcome of validating an `initialized` response.
#[derive(Debug, Clone, PartialEq)]
pub struct HandshakeOutcome {
    /// The minor version the plugin reported.
    pub plugin_minor: u16,
}

/// Validate an `initialized` response against the daemon's protocol version
/// and the manifest's expected id and capabilities.
///
/// Implements the three validation steps from the spec:
/// 1. `protocol_major` equals the daemon's, or fail.
/// 2. `plugin_id` equals `expected_id`, or fail.
/// 3. `capabilities` equals `expected_caps` exactly, or fail.
///
/// # Errors
/// Returns [`Error::VersionMismatch`], [`Error::IdMismatch`], or
/// [`Error::CapabilityMismatch`] on failure.
pub fn validate_handshake(
    result: &InitializedResult,
    expected_id: &str,
    expected_caps: Capabilities,
) -> Result<HandshakeOutcome> {
    // 1. Major version must match exactly.
    let (daemon_major, _) = PLUGIN_PROTOCOL;
    if result.protocol_major != daemon_major {
        return Err(Error::VersionMismatch {
            plugin: result.protocol_major,
            daemon: daemon_major,
        });
    }

    // 2. plugin_id must match the manifest.
    if result.plugin_id != expected_id {
        return Err(Error::IdMismatch {
            manifest: expected_id.to_owned(),
            handshake: result.plugin_id.clone(),
        });
    }

    // 3. capabilities must match the manifest exactly.
    let returned = result.capabilities.clone().to_capabilities();
    if returned != expected_caps {
        return Err(Error::CapabilityMismatch {
            manifest: format!(
                "{{tagger={}, processor={}, source={}}}",
                expected_caps.tagger, expected_caps.processor, expected_caps.source
            ),
            handshake: result.capabilities.to_string(),
        });
    }

    Ok(HandshakeOutcome {
        plugin_minor: result.protocol_minor,
    })
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn make_result(
        major: u16,
        minor: u16,
        id: &str,
        tagger: bool,
        processor: bool,
        source: bool,
    ) -> InitializedResult {
        InitializedResult {
            protocol_major: major,
            protocol_minor: minor,
            plugin_id: id.to_owned(),
            capabilities: HandshakeCapabilities {
                tagger,
                processor,
                source,
            },
        }
    }

    fn booru_caps() -> Capabilities {
        Capabilities {
            tagger: true,
            processor: false,
            source: false,
        }
    }

    // ── Version negotiation ───────────────────────────────────────────────────

    #[test]
    fn handshake_accept_same_major() {
        let result = make_result(1, 0, "booru", true, false, false);
        let outcome = validate_handshake(&result, "booru", booru_caps()).unwrap();
        assert_eq!(outcome.plugin_minor, 0);
    }

    #[test]
    fn handshake_accept_higher_minor() {
        // A plugin reporting minor=5 (newer than daemon's 0) is fine — minor is
        // backward-compatible.
        let result = make_result(1, 5, "booru", true, false, false);
        let outcome = validate_handshake(&result, "booru", booru_caps()).unwrap();
        assert_eq!(outcome.plugin_minor, 5);
    }

    #[test]
    fn handshake_reject_major_mismatch_plugin_newer() {
        let result = make_result(2, 0, "booru", true, false, false);
        let err = validate_handshake(&result, "booru", booru_caps()).unwrap_err();
        assert!(matches!(
            err,
            Error::VersionMismatch {
                plugin: 2,
                daemon: 1
            }
        ));
    }

    #[test]
    fn handshake_reject_major_mismatch_plugin_older() {
        let result = make_result(0, 9, "booru", true, false, false);
        let err = validate_handshake(&result, "booru", booru_caps()).unwrap_err();
        assert!(matches!(
            err,
            Error::VersionMismatch {
                plugin: 0,
                daemon: 1
            }
        ));
    }

    // ── id mismatch ───────────────────────────────────────────────────────────

    #[test]
    fn handshake_reject_id_mismatch() {
        let result = make_result(1, 0, "wrong-id", true, false, false);
        let err = validate_handshake(&result, "booru", booru_caps()).unwrap_err();
        assert!(
            matches!(err, Error::IdMismatch { ref manifest, ref handshake }
                if manifest == "booru" && handshake == "wrong-id"),
            "{err:?}"
        );
    }

    // ── Capability mismatch ────────────────────────────────────────────────────

    #[test]
    fn handshake_reject_capability_mismatch_extra_tagger() {
        // Manifest says tagger=false but plugin claims tagger=true.
        let caps = Capabilities {
            tagger: false,
            processor: false,
            source: false,
        };
        let result = make_result(1, 0, "x", true, false, false); // tagger=true
        let err = validate_handshake(&result, "x", caps).unwrap_err();
        assert!(matches!(err, Error::CapabilityMismatch { .. }), "{err:?}");
    }

    #[test]
    fn handshake_reject_capability_mismatch_missing_source() {
        // Manifest says source=true but plugin claims source=false.
        let caps = Capabilities {
            tagger: true,
            processor: false,
            source: true,
        };
        let result = make_result(1, 0, "x", true, false, false); // source=false
        let err = validate_handshake(&result, "x", caps).unwrap_err();
        assert!(matches!(err, Error::CapabilityMismatch { .. }), "{err:?}");
    }

    #[test]
    fn handshake_accept_all_capabilities_true() {
        let caps = Capabilities {
            tagger: true,
            processor: true,
            source: true,
        };
        let result = make_result(1, 0, "full", true, true, true);
        let outcome = validate_handshake(&result, "full", caps).unwrap();
        assert_eq!(outcome.plugin_minor, 0);
    }

    // ── Serialisation round-trips ─────────────────────────────────────────────

    #[test]
    fn initialize_params_serialize_round_trip() {
        let params = InitializeParams {
            protocol_major: 1,
            protocol_minor: 0,
            plugin_id: "booru".into(),
            host: HostInfo {
                name: "naiad".into(),
                version: "0.2.120".into(),
            },
            settings: {
                let mut m = std::collections::HashMap::new();
                m.insert("site".into(), serde_json::json!("danbooru"));
                m.insert("rate_limit_per_min".into(), serde_json::json!(60));
                m
            },
        };
        let json = serde_json::to_string(&params).unwrap();
        let back: InitializeParams = serde_json::from_str(&json).unwrap();
        assert_eq!(back.plugin_id, "booru");
        assert_eq!(back.host.name, "naiad");
        assert_eq!(back.settings["site"], serde_json::json!("danbooru"));
    }

    #[test]
    fn initialized_result_serialize_round_trip() {
        let result = InitializedResult {
            protocol_major: 1,
            protocol_minor: 0,
            plugin_id: "booru".into(),
            capabilities: HandshakeCapabilities {
                tagger: true,
                processor: false,
                source: false,
            },
        };
        let json = serde_json::to_string(&result).unwrap();
        let back: InitializedResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.plugin_id, "booru");
        assert!(back.capabilities.tagger);
        assert!(!back.capabilities.source);
    }

    #[test]
    fn plugin_protocol_constant_is_v1_1() {
        assert_eq!(PLUGIN_PROTOCOL, (1, 1));
    }

    // ── HandshakeCapabilities conversion ──────────────────────────────────────

    #[test]
    fn capabilities_round_trip_via_handshake() {
        let caps = Capabilities {
            tagger: true,
            processor: false,
            source: true,
        };
        let hc = HandshakeCapabilities::from_capabilities(caps);
        let back = hc.to_capabilities();
        assert_eq!(back, caps);
    }
}
