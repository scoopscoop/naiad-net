//! Axum router for the server moderation UI: `GET /mod` (the embedded
//! `mod_page.html` Feed/Reports/Accounts page), four read-only JSON
//! endpoints under `/api/mod/*` (Task 4), and four write endpoints under
//! `/api/mod/*` (Task 5: batch delete, ban, dismiss, account-note).
//!
//! Deliberately **no request auth** — the moderation surface is meant to be
//! reached over a trusted/loopback path, same posture as the stats
//! dashboard. Moderation failure must never affect the main serving path:
//! every store error here logs one `warn target: "mod"` and returns either a
//! plain-text 400 (malformed input, or a store "not found" bail — a client
//! error, not a server fault) or a plain-text 500 (anything else), never a
//! panic or a poisoned lock (`lock_recover`). Writes never touch the
//! append-only `submissions` table.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{Query, Request, State, rejection::JsonRejection},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use naiad_core::LockRecover;
use serde::Deserialize;

use crate::store::RepoStore;

// ── State ──────────────────────────────────────────────────────────────────────

/// Shared state for the moderation router.
///
/// `reader` is a dedicated `RepoStore::open_readonly` connection (never the
/// writer) — every GET handler in this file reads through it. `writer` is
/// the same `Arc<Mutex<RepoStore>>` the main router serves writes through;
/// unused by the read routes in this task, held here for the write routes
/// added in Task 5 (same file).
pub struct ModHttpState {
    pub(crate) reader: Arc<Mutex<RepoStore>>,
    pub(crate) writer: Arc<Mutex<RepoStore>>,
}

impl ModHttpState {
    /// Build the moderation state from a dedicated reader connection and the
    /// shared writer `Arc`.
    pub fn new(reader: Arc<Mutex<RepoStore>>, writer: Arc<Mutex<RepoStore>>) -> Self {
        Self { reader, writer }
    }
}

// ── Mount gate ─────────────────────────────────────────────────────────────────

/// Why the moderation surface may not mount. `Ok(())` = mount.
///
/// Checks (in order):
/// 1. `cfg.enabled` — `false` → `Err("mod_enabled = false")`.
/// 2. `read_only` — `true` → existing read-only message.
/// 3. Belt-and-braces loopback check: non-loopback `listen` without
///    `allow_non_loopback` → `Err` with a named message.
///
/// Called directly by `naiad-repo serve` (main.rs) to decide whether to build
/// a `ModHttpState` and to get the exact reason string for the one `warn
/// target: "mod"` line when it can't mount. The loopback guard in
/// [`crate::settings::resolve_mod`] normally catches the non-loopback case at
/// startup; this check is belt-and-braces for any future direct construction.
pub fn mod_gate(cfg: &crate::settings::ModConfig, read_only: bool) -> Result<(), &'static str> {
    if !cfg.enabled {
        return Err("mod_enabled = false");
    }
    if read_only {
        return Err("repo is serving read-only; moderation needs a writable native domain");
    }
    // Belt and braces: catch a non-loopback bind directly too, in case some
    // future caller ever constructs a `ModConfig` with a non-loopback `listen`
    // and `allow_non_loopback = false` outside `resolve_mod`'s guard (which
    // normally makes that combination fatal at startup).
    if !cfg.listen.ip().is_loopback() && !cfg.allow_non_loopback {
        return Err(
            "mod listener is not bound to loopback; the moderation surface never mounts on a non-loopback bind",
        );
    }
    Ok(())
}

/// Spawn the moderation UI on its own listener.
///
/// Binds `cfg.listen`, serves `mod_router(Arc::new(state))` on a spawned task.
/// Logs `info!(target: "mod", ...)` on success and `warn!(target: "mod", ...)`
/// on bind failure (tolerant — the main server is never affected).
///
/// Returns the bound [`std::net::SocketAddr`] on success, or `None` on bind
/// failure. Tests that bind port 0 use the returned address to recover the
/// OS-assigned port.
pub async fn spawn_mod(
    cfg: &crate::settings::ModConfig,
    state: ModHttpState,
) -> Option<std::net::SocketAddr> {
    match tokio::net::TcpListener::bind(cfg.listen).await {
        Ok(listener) => {
            let addr = match listener.local_addr() {
                Ok(a) => a,
                Err(e) => {
                    tracing::warn!(target: "mod", error = %e, "mod listener: local_addr failed");
                    return None;
                }
            };
            let router = mod_router(Arc::new(state));
            tokio::spawn(async move {
                if let Err(e) = axum::serve(listener, router).await {
                    tracing::warn!(target: "mod", error = %e, "mod listener exited with error");
                }
            });
            tracing::info!(target: "mod", listen = %addr, "moderation UI mounted at /mod");
            Some(addr)
        }
        Err(e) => {
            tracing::warn!(
                target: "mod",
                listen = %cfg.listen,
                error = %e,
                "mod listener bind failed; moderation UI unavailable (main server unaffected)"
            );
            None
        }
    }
}

// ── Router ─────────────────────────────────────────────────────────────────────

/// Build the moderation axum `Router`.
///
/// Routes:
/// - `GET /mod`                    → embedded `mod_page.html`, `text/html; charset=utf-8`
/// - `GET /api/mod/submissions`    → paged, filtered submissions feed
/// - `GET /api/mod/file`           → per-file current tags + submissions history
/// - `GET /api/mod/accounts`       → accounts joined with activity/report stats
/// - `GET /api/mod/reports`        → open report queue
/// - `POST /api/mod/delete`        → batch-delete `(hash, tag)` mappings, per-pair outcomes
/// - `POST /api/mod/ban`           → set an account's banned flag
/// - `POST /api/mod/dismiss`       → close an open report
/// - `POST /api/mod/account-note`  → set/clear an account's operator note
pub fn mod_router(state: Arc<ModHttpState>) -> Router {
    Router::new()
        .route("/mod", get(mod_page))
        .route("/api/mod/submissions", get(api_submissions))
        .route("/api/mod/file", get(api_file))
        .route("/api/mod/accounts", get(api_accounts))
        .route("/api/mod/reports", get(api_reports))
        .route("/api/mod/delete", post(api_delete))
        .route("/api/mod/ban", post(api_ban))
        .route("/api/mod/dismiss", post(api_dismiss))
        .route("/api/mod/account-note", post(api_account_note))
        .with_state(state)
        .layer(middleware::from_fn(require_local_host))
}

// ── DNS-rebinding hardening ────────────────────────────────────────────────────

/// Reject any request to the moderation router whose `Host` header is
/// missing, or isn't one of `127.0.0.1`, `localhost`, or `[::1]` (each with
/// or without a `:port` suffix, `localhost` compared case-insensitively).
///
/// The moderation surface's only auth is loopback binding — but loopback
/// binding alone doesn't stop DNS rebinding: a hostile page can point a
/// hostname at 127.0.0.1 and have the victim's browser issue same-origin
/// requests (including the destructive `/api/mod/*` writes) against it.
/// HTTP/1.1 clients always send `Host`, so real browsers and `ureq`/`curl`
/// aren't affected; rejecting a missing header is the correct production
/// posture, not just a defensive default.
async fn require_local_host(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok());
    match host {
        Some(h) if is_local_host_header(h) => next.run(req).await,
        _ => {
            tracing::warn!(target: "mod", host = host.unwrap_or("<missing>"), "moderation request rejected: non-local Host header (possible DNS rebinding)");
            (
                StatusCode::FORBIDDEN,
                "moderation endpoints require a local Host header",
            )
                .into_response()
        }
    }
}

/// `true` for a loopback IP literal — any of `127.0.0.0/8`, or a bracketed
/// IPv6 loopback (`[::1]`), matching the `is_loopback()` rule `mod_gate`
/// applies to the bind address — or `localhost` (case-insensitive), each with
/// or without a trailing `:port` (bracketed form required for IPv6, since a
/// bare `::1:port` would be ambiguous with the address itself).
fn is_local_host_header(h: &str) -> bool {
    if let Some(rest) = h.strip_prefix('[') {
        // Bracketed IPv6 form: "[addr]" or "[addr]:port".
        return match rest.split_once(']') {
            Some((addr, port)) => {
                (port.is_empty()
                    || (port.starts_with(':')
                        && !port[1..].is_empty()
                        && port[1..].bytes().all(|b| b.is_ascii_digit())))
                    && addr
                        .parse::<std::net::Ipv6Addr>()
                        .is_ok_and(|ip| ip.is_loopback())
            }
            None => false,
        };
    }
    // Non-bracketed: strip at most one trailing ":digits" (a port suffix).
    let host_part = match h.rfind(':') {
        Some(idx)
            if h[idx + 1..].bytes().all(|b| b.is_ascii_digit()) && !h[idx + 1..].is_empty() =>
        {
            &h[..idx]
        }
        _ => h,
    };
    host_part
        .parse::<std::net::Ipv4Addr>()
        .is_ok_and(|ip| ip.is_loopback())
        || host_part.eq_ignore_ascii_case("localhost")
}

// ── Handlers ───────────────────────────────────────────────────────────────────

/// Serve the embedded moderation page. Static — no store access.
async fn mod_page() -> impl IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        include_str!("mod_page.html"),
    )
}

#[derive(Deserialize)]
struct SubmissionsQ {
    before_seq: Option<i64>,
    limit: Option<usize>,
    author: Option<String>,
    q: Option<String>,
}

/// `GET /api/mod/submissions?before_seq=&limit=&author=&q=`
///
/// `limit` defaults to 200, clamped to `1..=1000`. Response:
/// `{"rows": [SubmissionRow…], "total_submissions": N}`.
async fn api_submissions(
    State(st): State<Arc<ModHttpState>>,
    Query(q): Query<SubmissionsQ>,
) -> Response {
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let st2 = Arc::clone(&st);
    let out = tokio::task::spawn_blocking(move || {
        let store = st2.reader.lock_recover();
        store.list_submissions(q.before_seq, limit, q.author.as_deref(), q.q.as_deref())
    })
    .await;
    match out {
        Ok(Ok((rows, total))) => {
            Json(serde_json::json!({"rows": rows, "total_submissions": total})).into_response()
        }
        Ok(Err(e)) => mod_500("submissions query failed", e),
        Err(e) => mod_500("submissions task join failed", anyhow::anyhow!(e)),
    }
}

#[derive(Deserialize)]
struct FileQ {
    hash: Option<String>,
}

/// `GET /api/mod/file?hash=…`
///
/// 400 plain text when `hash` is missing or not 64 lowercase hex; else
/// `{"current_tags": […], "submissions": […]}`.
async fn api_file(State(st): State<Arc<ModHttpState>>, Query(q): Query<FileQ>) -> Response {
    let hash = match &q.hash {
        Some(h) if h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()) => {
            h.to_ascii_lowercase()
        }
        _ => {
            tracing::warn!(target: "mod", "file lookup rejected: hash missing or not 64 lowercase hex");
            return (
                StatusCode::BAD_REQUEST,
                "hash must be present and exactly 64 hex characters",
            )
                .into_response();
        }
    };
    let st2 = Arc::clone(&st);
    let out = tokio::task::spawn_blocking(move || {
        let store = st2.reader.lock_recover();
        store.file_context(&hash)
    })
    .await;
    match out {
        Ok(Ok(ctx)) => Json(ctx).into_response(),
        Ok(Err(e)) => mod_500("file context query failed", e),
        Err(e) => mod_500("file context task join failed", anyhow::anyhow!(e)),
    }
}

/// `GET /api/mod/accounts` → `{"rows": [AccountStatsRow…]}`.
async fn api_accounts(State(st): State<Arc<ModHttpState>>) -> Response {
    let st2 = Arc::clone(&st);
    let out = tokio::task::spawn_blocking(move || {
        let store = st2.reader.lock_recover();
        store.list_accounts_with_stats()
    })
    .await;
    match out {
        Ok(Ok(rows)) => Json(serde_json::json!({"rows": rows})).into_response(),
        Ok(Err(e)) => mod_500("accounts query failed", e),
        Err(e) => mod_500("accounts task join failed", anyhow::anyhow!(e)),
    }
}

/// `GET /api/mod/reports` → `{"rows": [ReportRow…]}` — `open_reports()`
/// verbatim, no protocol `version` field (unlike `/repo/reports`'s
/// `ReportList` envelope).
async fn api_reports(State(st): State<Arc<ModHttpState>>) -> Response {
    let st2 = Arc::clone(&st);
    let out = tokio::task::spawn_blocking(move || {
        let store = st2.reader.lock_recover();
        store.open_reports()
    })
    .await;
    match out {
        Ok(Ok(rows)) => Json(serde_json::json!({"rows": rows})).into_response(),
        Ok(Err(e)) => mod_500("reports query failed", e),
        Err(e) => mod_500("reports task join failed", anyhow::anyhow!(e)),
    }
}

// ── Write handlers (Task 5) ────────────────────────────────────────────────────

/// Unwrap a `Json<T>` extraction, collapsing every rejection variant
/// (syntactically invalid JSON, wrong-shaped-but-valid JSON, or a missing
/// `Content-Type: application/json` header — 400/422/415 respectively by
/// axum's own defaults) onto a single plain-text 400, with one
/// `warn target: "mod"`. All four POST handlers in this file take
/// `Result<Json<T>, JsonRejection>` instead of `Json<T>` directly and route
/// through this so "malformed input" always means 400, never 422 or 415.
#[allow(clippy::result_large_err)] // same posture as http.rs's resolve_request_domain/served_json
fn json_body<T>(body: Result<Json<T>, JsonRejection>, what: &str) -> Result<T, Response> {
    match body {
        Ok(Json(v)) => Ok(v),
        Err(rej) => {
            tracing::warn!(target: "mod", error = %rej, "{what}: malformed request body");
            Err((StatusCode::BAD_REQUEST, rej.body_text()).into_response())
        }
    }
}

#[derive(Deserialize)]
struct DeletePair {
    hash: String,
    tag: String,
}

#[derive(Deserialize)]
struct DeleteBody {
    pairs: Vec<DeletePair>,
}

/// `POST /api/mod/delete` body `{"pairs": [{"hash", "tag"}, …]}`.
///
/// 400 (plain text) if `pairs` is empty, has more than 1000 entries, or the
/// JSON body itself is malformed (wrong shape, invalid syntax, or missing
/// `Content-Type` — see `json_body`). Otherwise takes a single writer-lock
/// acquisition for the whole batch (one `spawn_blocking`) and calls
/// `moderator_delete_mapping` per pair, collecting a per-pair outcome even
/// when some pairs fail — the response is 200 as long as the batch itself
/// was valid. `"not_found"` is detected by matching the store's bail text;
/// any other per-pair error is logged and reported as `"error"` rather than
/// failing the whole batch.
///
/// The hash is lowercased before it reaches the store: `moderator_delete_mapping`
/// itself is case-insensitive (it hex-decodes to bytes), but the auto-close of
/// matching open reports compares the hex *text* column against the lowercase
/// hex `insert_report`/`file_context` always write. An uppercase-hex pair
/// would otherwise delete the mapping while silently leaving its report open.
async fn api_delete(
    State(st): State<Arc<ModHttpState>>,
    body: Result<Json<DeleteBody>, JsonRejection>,
) -> Response {
    let body = match json_body(body, "delete") {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if body.pairs.is_empty() || body.pairs.len() > 1000 {
        tracing::warn!(target: "mod", count = body.pairs.len(), "delete batch rejected: pairs must number 1..=1000");
        return (
            StatusCode::BAD_REQUEST,
            "pairs must contain between 1 and 1000 entries",
        )
            .into_response();
    }
    tracing::info!(target: "mod", count = body.pairs.len(), "moderator batch delete starting");
    let st2 = Arc::clone(&st);
    let out = tokio::task::spawn_blocking(move || {
        let store = st2.writer.lock_recover();
        body.pairs
            .iter()
            .map(|p| {
                let hash = p.hash.to_ascii_lowercase();
                let outcome = match store.moderator_delete_mapping(&hash, &p.tag) {
                    Ok(()) => "deleted",
                    Err(e) if e.to_string().contains("not found") => "not_found",
                    Err(e) => {
                        tracing::warn!(target: "mod", error = %e, hash = %p.hash, tag = %p.tag, "moderator delete failed");
                        "error"
                    }
                };
                serde_json::json!({"hash": p.hash, "tag": p.tag, "outcome": outcome})
            })
            .collect::<Vec<_>>()
    })
    .await;
    match out {
        Ok(results) => {
            let deleted = results.iter().filter(|r| r["outcome"] == "deleted").count();
            let not_found = results
                .iter()
                .filter(|r| r["outcome"] == "not_found")
                .count();
            let errors = results.iter().filter(|r| r["outcome"] == "error").count();
            tracing::info!(
                target: "mod",
                total = results.len(), deleted, not_found, errors,
                "moderator batch delete complete"
            );
            Json(serde_json::json!({"results": results})).into_response()
        }
        Err(e) => mod_500("delete task join failed", anyhow::anyhow!(e)),
    }
}

/// Map a single moderation write's `spawn_blocking` outcome to a `Response`:
/// `Ok(())` → 204; a store "not found" bail → 400 with the store's message
/// (client error — the moderator named something that doesn't exist, not a
/// server fault); any other error → the terminal 500 handler. Shared by
/// `api_ban`, `api_dismiss`, and `api_account_note`.
fn mod_write_result(
    out: Result<anyhow::Result<()>, tokio::task::JoinError>,
    what: &str,
) -> Response {
    match out {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) if e.to_string().contains("not found") => {
            tracing::warn!(target: "mod", error = %e, "{what}: rejected");
            (StatusCode::BAD_REQUEST, e.to_string()).into_response()
        }
        Ok(Err(e)) => mod_500(what, e),
        Err(e) => mod_500(what, anyhow::anyhow!(e)),
    }
}

#[derive(Deserialize)]
struct BanBody {
    pubkey: String,
    banned: bool,
}

/// `POST /api/mod/ban` body `{"pubkey", "banned"}` → `set_banned`. Unknown
/// pubkey → 400 with the store's message; success → 204; malformed body →
/// 400 (see `json_body`).
async fn api_ban(
    State(st): State<Arc<ModHttpState>>,
    body: Result<Json<BanBody>, JsonRejection>,
) -> Response {
    let body = match json_body(body, "ban") {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let st2 = Arc::clone(&st);
    let out = tokio::task::spawn_blocking(move || {
        let store = st2.writer.lock_recover();
        store.set_banned(&body.pubkey, body.banned)
    })
    .await;
    mod_write_result(out, "ban failed")
}

#[derive(Deserialize)]
struct DismissBody {
    report_id: i64,
}

/// `POST /api/mod/dismiss` body `{"report_id"}` → `close_report`. Unknown id
/// → 400; success → 204; malformed body → 400 (see `json_body`).
async fn api_dismiss(
    State(st): State<Arc<ModHttpState>>,
    body: Result<Json<DismissBody>, JsonRejection>,
) -> Response {
    let body = match json_body(body, "dismiss") {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let st2 = Arc::clone(&st);
    let out = tokio::task::spawn_blocking(move || {
        let store = st2.writer.lock_recover();
        store.close_report(body.report_id)
    })
    .await;
    mod_write_result(out, "dismiss failed")
}

#[derive(Deserialize)]
struct AccountNoteBody {
    pubkey: String,
    note: Option<String>,
}

/// `POST /api/mod/account-note` body `{"pubkey", "note": string|null}` →
/// `set_account_note`. Unknown pubkey → 400; success → 204; malformed body
/// → 400 (see `json_body`).
async fn api_account_note(
    State(st): State<Arc<ModHttpState>>,
    body: Result<Json<AccountNoteBody>, JsonRejection>,
) -> Response {
    let body = match json_body(body, "account-note") {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let st2 = Arc::clone(&st);
    let out = tokio::task::spawn_blocking(move || {
        let store = st2.writer.lock_recover();
        store.set_account_note(&body.pubkey, body.note.as_deref())
    })
    .await;
    mod_write_result(out, "account-note failed")
}

/// Log one `warn target: "mod"` and return a plain-text 500. Moderation
/// failure must never affect the main serving path — this is the terminal
/// error handler for every store/task-join error in this file.
fn mod_500(what: &str, e: anyhow::Error) -> Response {
    tracing::warn!(target: "mod", error = %e, "{what}");
    (StatusCode::INTERNAL_SERVER_ERROR, what.to_string()).into_response()
}

// ── mod_gate tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod gate_tests {
    use super::*;
    use crate::settings::ModConfig;

    fn cfg(enabled: bool, listen: &str, allow_non_loopback: bool) -> ModConfig {
        ModConfig {
            enabled,
            listen: listen.parse().expect("valid test SocketAddr"),
            allow_non_loopback,
        }
    }

    #[test]
    fn ok_when_enabled_writable_loopback_and_allow_non_loopback_unset() {
        let c = cfg(true, "127.0.0.1:9093", false);
        assert_eq!(mod_gate(&c, false), Ok(()));
    }

    #[test]
    fn mod_enabled_false_blocks_mount() {
        let c = cfg(false, "127.0.0.1:9093", false);
        assert_eq!(mod_gate(&c, false), Err("mod_enabled = false"));
    }

    #[test]
    fn read_only_blocks_mount() {
        let c = cfg(true, "127.0.0.1:9093", false);
        assert_eq!(
            mod_gate(&c, true),
            Err("repo is serving read-only; moderation needs a writable native domain")
        );
    }

    #[test]
    fn non_loopback_listen_blocks_mount() {
        let c = cfg(true, "0.0.0.0:9093", false);
        assert_eq!(
            mod_gate(&c, false),
            Err(
                "mod listener is not bound to loopback; the moderation surface never mounts on a non-loopback bind"
            )
        );
    }

    /// `allow_non_loopback = true` permits a non-loopback bind (the loopback
    /// guard in `resolve_mod` already verified the operator consented).
    #[test]
    fn allow_non_loopback_permits_non_loopback_listen() {
        let c = cfg(true, "0.0.0.0:9093", true);
        assert_eq!(mod_gate(&c, false), Ok(()));
    }

    /// spawn_mod binds port 0 and returns the OS-assigned address.
    #[tokio::test]
    async fn spawn_mod_binds_and_returns_addr() {
        let store = crate::store::RepoStore::open_in_memory().unwrap();
        let shared = std::sync::Arc::new(std::sync::Mutex::new(store));
        let state = ModHttpState::new(std::sync::Arc::clone(&shared), shared);
        let cfg = ModConfig {
            enabled: true,
            listen: "127.0.0.1:0".parse().unwrap(),
            allow_non_loopback: false,
        };
        let addr = spawn_mod(&cfg, state).await;
        assert!(
            addr.is_some(),
            "spawn_mod must return Some on a valid loopback bind"
        );
    }
}
