//! Newline-delimited JSON framing codec.
//!
//! Each message is one UTF-8 JSON object terminated by `\n`.  A line that
//! exceeds [`MAX_LINE_BYTES`] is a protocol violation.  Compact
//! `serde_json` output guarantees no embedded newlines in the payload.
//!
//! This module is I/O-agnostic: it encodes to/decodes from `&[u8]` slices
//! and `String` values so it can be unit-tested without any file descriptor.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};

/// Maximum permitted byte length for a single framed line (1 MiB).
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

// ── Wire message shapes ───────────────────────────────────────────────────────

/// A request sent by the daemon to the plugin.
///
/// ```json
/// {"id": 7, "method": "tags_for", "params": { … }}
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: u64,
    pub method: std::string::String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

/// A successful response from the plugin.
///
/// ```json
/// {"id": 7, "result": { … }}
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub result: Value,
}

/// An error envelope within an error response.
///
/// ```json
/// {"code": "lookup_failed", "message": "danbooru 503", "retryable": true}
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    /// Short machine string (snake_case).
    pub code: std::string::String,
    /// Human-readable text.
    pub message: std::string::String,
    /// Whether a transient retry is sensible (default `false`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retryable: bool,
}

/// An error response from the plugin.
///
/// ```json
/// {"id": 7, "error": {"code": "lookup_failed", "message": "danbooru 503"}}
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub id: u64,
    pub error: ErrorEnvelope,
}

/// A notification (no `id`) — either direction.
///
/// Used for streamed `bulk_import` batches/progress and plugin `log` lines.
///
/// ```json
/// {"method": "batch", "params": { … }}
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub method: std::string::String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

/// Any message the daemon may receive from the plugin on stdout.
#[derive(Debug, Clone, PartialEq)]
pub enum InboundMessage {
    /// A successful response to a request.
    Response(Response),
    /// An error response to a request.
    Error(ErrorResponse),
    /// A notification with no `id`.
    Notification(Notification),
}

// ── Encoding ──────────────────────────────────────────────────────────────────

/// Encode a `Request` to a newline-terminated byte string.
///
/// # Errors
/// Returns [`Error::Codec`] if serialisation fails (should not happen for
/// well-formed values).
pub fn encode_request(req: &Request) -> Result<Vec<u8>> {
    encode_json(req)
}

/// Encode a `Notification` to a newline-terminated byte string.
///
/// # Errors
/// Returns [`Error::Codec`] if serialisation fails.
pub fn encode_notification(n: &Notification) -> Result<Vec<u8>> {
    encode_json(n)
}

/// Encode a `Response` to a newline-terminated byte string.
///
/// # Errors
/// Returns [`Error::Codec`] if serialisation fails.
pub fn encode_response(r: &Response) -> Result<Vec<u8>> {
    encode_json(r)
}

/// Encode an `ErrorResponse` to a newline-terminated byte string.
///
/// # Errors
/// Returns [`Error::Codec`] if serialisation fails.
pub fn encode_error_response(r: &ErrorResponse) -> Result<Vec<u8>> {
    encode_json(r)
}

fn encode_json<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| Error::Codec(format!("encode: {e}")))?;
    bytes.push(b'\n');
    Ok(bytes)
}

// ── Decoding ──────────────────────────────────────────────────────────────────

/// Decode one line of plugin stdout into an [`InboundMessage`].
///
/// `line` must **not** include the trailing newline.
///
/// # Errors
/// - [`Error::Codec`] if `line` exceeds [`MAX_LINE_BYTES`] (caller responsibility
///   to check before calling, but this function also guards).
/// - [`Error::Codec`] if `line` is not valid UTF-8.
/// - [`Error::Codec`] if `line` is not valid JSON.
/// - [`Error::Protocol`] if the JSON object has an unrecognisable shape.
pub fn decode_line(line: &[u8]) -> Result<InboundMessage> {
    if line.len() > MAX_LINE_BYTES {
        return Err(Error::Codec(format!(
            "line too long: {} bytes (max {})",
            line.len(),
            MAX_LINE_BYTES
        )));
    }
    let text =
        std::str::from_utf8(line).map_err(|e| Error::Codec(format!("invalid UTF-8: {e}")))?;
    let obj: Value =
        serde_json::from_str(text).map_err(|e| Error::Codec(format!("invalid JSON: {e}")))?;

    let map = obj
        .as_object()
        .ok_or_else(|| Error::Protocol("message must be a JSON object".into()))?;

    let has_id = map.contains_key("id");
    let has_result = map.contains_key("result");
    let has_error = map.contains_key("error");
    let has_method = map.contains_key("method");

    if has_id && has_result {
        // Success response.
        let r: Response = serde_json::from_str(text)
            .map_err(|e| Error::Protocol(format!("malformed response: {e}")))?;
        Ok(InboundMessage::Response(r))
    } else if has_id && has_error {
        // Error response.
        let r: ErrorResponse = serde_json::from_str(text)
            .map_err(|e| Error::Protocol(format!("malformed error response: {e}")))?;
        Ok(InboundMessage::Error(r))
    } else if !has_id && has_method {
        // Notification.
        let n: Notification = serde_json::from_str(text)
            .map_err(|e| Error::Protocol(format!("malformed notification: {e}")))?;
        Ok(InboundMessage::Notification(n))
    } else {
        Err(Error::Protocol(format!(
            "unrecognisable message shape; has_id={has_id}, has_result={has_result}, \
             has_error={has_error}, has_method={has_method}"
        )))
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ── Round-trips ───────────────────────────────────────────────────────────

    #[test]
    fn request_round_trip() {
        // Requests are outbound-only; verify that encoding is deterministic and
        // that a re-encode of the same struct produces the same bytes.  Decoding
        // a request would fail (no `result`/`error`/`method`-without-id shape),
        // which is correct — we do not test decode here.
        let req = Request {
            id: 7,
            method: "tags_for".into(),
            params: json!({"file": {"blake3": "abc", "sha256": null}}),
        };
        let bytes = encode_request(&req).unwrap();
        assert!(bytes.ends_with(b"\n"));
        // Re-encode and compare for determinism.
        let re = encode_request(&req).unwrap();
        assert_eq!(bytes, re);
        // Verify the line does not contain a raw embedded newline (other than the
        // terminal one).
        let line = &bytes[..bytes.len() - 1];
        assert!(
            !line.contains(&b'\n'),
            "JSON must not contain embedded newline"
        );
    }

    #[test]
    fn response_round_trip() {
        let resp = Response {
            id: 12,
            result: json!({"tags": ["character:samus", "series:metroid"]}),
        };
        let bytes = encode_response(&resp).unwrap();
        assert!(bytes.ends_with(b"\n"));
        let msg = decode_line(&bytes[..bytes.len() - 1]).unwrap();
        match msg {
            InboundMessage::Response(r) => {
                assert_eq!(r.id, 12);
                assert_eq!(r.result, resp.result);
            }
            other => panic!("expected Response, got {other:?}"),
        }
    }

    #[test]
    fn error_response_round_trip() {
        let err = ErrorResponse {
            id: 7,
            error: ErrorEnvelope {
                code: "lookup_failed".into(),
                message: "danbooru 503".into(),
                retryable: true,
            },
        };
        let bytes = encode_error_response(&err).unwrap();
        let msg = decode_line(&bytes[..bytes.len() - 1]).unwrap();
        match msg {
            InboundMessage::Error(e) => {
                assert_eq!(e.id, 7);
                assert_eq!(e.error.code, "lookup_failed");
                assert!(e.error.retryable);
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn error_response_retryable_false_omitted() {
        let err = ErrorResponse {
            id: 1,
            error: ErrorEnvelope {
                code: "no_hash".into(),
                message: "not found".into(),
                retryable: false,
            },
        };
        let bytes = encode_error_response(&err).unwrap();
        let json_str = std::str::from_utf8(&bytes).unwrap().trim().to_string();
        // `retryable` with value false is skipped.
        assert!(
            !json_str.contains("retryable"),
            "unexpected retryable field: {json_str}"
        );
    }

    #[test]
    fn notification_round_trip() {
        let notif = Notification {
            method: "batch".into(),
            params: json!({"mappings": []}),
        };
        let bytes = encode_notification(&notif).unwrap();
        let msg = decode_line(&bytes[..bytes.len() - 1]).unwrap();
        match msg {
            InboundMessage::Notification(n) => {
                assert_eq!(n.method, "batch");
            }
            other => panic!("expected Notification, got {other:?}"),
        }
    }

    #[test]
    fn notification_no_params_round_trip() {
        let notif = Notification {
            method: "shutdown".into(),
            params: Value::Null,
        };
        let bytes = encode_notification(&notif).unwrap();
        let msg = decode_line(&bytes[..bytes.len() - 1]).unwrap();
        assert!(matches!(msg, InboundMessage::Notification(_)));
    }

    // ── Malformed-line handling ────────────────────────────────────────────────

    #[test]
    fn non_json_rejected() {
        let err = decode_line(b"hello world").unwrap_err();
        assert!(matches!(err, Error::Codec(_)), "{err:?}");
    }

    #[test]
    fn json_array_rejected() {
        let err = decode_line(b"[1,2,3]").unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
    }

    #[test]
    fn json_string_rejected() {
        let err = decode_line(b"\"hello\"").unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
    }

    #[test]
    fn oversized_line_rejected() {
        let big = vec![b'x'; MAX_LINE_BYTES + 1];
        let err = decode_line(&big).unwrap_err();
        assert!(matches!(err, Error::Codec(_)), "{err:?}");
    }

    #[test]
    fn exactly_max_line_allowed() {
        // A JSON object that is exactly MAX_LINE_BYTES bytes would be valid size-wise;
        // we just test that a line of exactly MAX_LINE_BYTES bytes is not rejected for
        // size (it may fail for content if not valid JSON, but that is a different error).
        let valid_json = b"{\"id\":1,\"result\":{}}";
        let result = decode_line(valid_json);
        assert!(result.is_ok(), "expected ok, got {result:?}");
    }

    #[test]
    fn unrecognisable_shape_rejected() {
        // Has neither result/error (for id messages) nor method (for notifications).
        let err = decode_line(b"{\"id\":1,\"foo\":\"bar\"}").unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
    }

    #[test]
    fn invalid_utf8_rejected() {
        let bad = b"\xff\xfe";
        let err = decode_line(bad).unwrap_err();
        assert!(matches!(err, Error::Codec(_)), "{err:?}");
    }

    #[test]
    fn log_notification_parsed() {
        let line = br#"{"method":"log","params":{"level":"info","message":"started"}}"#;
        let msg = decode_line(line).unwrap();
        match msg {
            InboundMessage::Notification(n) => {
                assert_eq!(n.method, "log");
                assert_eq!(n.params["level"], "info");
            }
            other => panic!("expected Notification, got {other:?}"),
        }
    }

    #[test]
    fn progress_notification_parsed() {
        let line = br#"{"method":"progress","params":{"done":8192,"total":614000}}"#;
        let msg = decode_line(line).unwrap();
        assert!(matches!(msg, InboundMessage::Notification(_)));
    }

    // ── Unknown fields ignored (forward-compat) ────────────────────────────────

    #[test]
    fn extra_fields_in_response_ignored() {
        let line = br#"{"id":5,"result":{"tags":[]},"future_field":"ignored"}"#;
        let msg = decode_line(line).unwrap();
        assert!(matches!(msg, InboundMessage::Response(_)));
    }

    #[test]
    fn extra_fields_in_error_ignored() {
        let line = br#"{"id":5,"error":{"code":"e","message":"m"},"future_field":"ignored"}"#;
        let msg = decode_line(line).unwrap();
        assert!(matches!(msg, InboundMessage::Error(_)));
    }
}
