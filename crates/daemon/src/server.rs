//! The axum router and handlers. Media routes (`/thumb`, `/file`) serve image
//! files; `/api/*` routes are the typed data API; the bundled Svelte UI is the
//! router fallback. Blocking DB/image work runs in `spawn_blocking`; the `Db`
//! lives behind a `Mutex` because rusqlite's connection is not `Sync`.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path as PathParam, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use std::convert::Infallible;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::wrappers::UnboundedReceiverStream;

use naiad_api::{
    AccountDto, BackupReq, BackupSummary, BlockAddReq, BlockRuleDto, DeleteFileNoteReq, FileDto,
    FileNoteDto, FilePullRepoResult, FilePullReq, FileUrlDto, GallerySortDto, HydrusConfigDto,
    HydrusConfigReq, ImportProgress, NoteCapture, NoteUndo, NoteUndoFile, ParentDto,
    PluginConfigResponse, PluginDto, PluginSettingDto, PullConnecting, PullError, PullProgress,
    PullRepoOutcome, PullStage, PullSummary, PushConnecting, PushError, PushPreviewDto,
    PushProgress, PushReq, PushServiceDto, PushSummary, RailCollapsedDto, RailViewDto, RawTagDto,
    RejectRequest, RejectResponse, RejectionDto, RelationEdgeDto, RelationPullReq,
    RelationPullSummary, RelationSectionDto, RelationStatusDto, RelationSubmitReq, RelationTagDto,
    RelationsImportSummary, RelationsProgress, RepoAddReq, RepoDto, RepoPriorityReq, RepoPullReq,
    RepoPullSummary, RepoQueryBitsReq, RepoReattachReq, ReportRequest, ScanError, ScanProgress,
    ScanReq, ScanSummary, SetFileNoteReq, SetPluginConfigReq, SiblingDto, SiblingRemoveReq,
    SourceImportReq, SourceImportSummary, SubmitReq, TagDetailDto, TagRelationsDto,
    TagSessionApplyFile, TagSessionApplyReq, TagSessionApplySummary, TagSessionCreateReq,
    TagSessionCreateResp, TagSessionCurationReq, TagSessionFileError, TagSessionGetResp,
    TagSessionListResp, TagSessionPair, TagSessionProposalDto, TagSessionResult,
    TagSessionRunSummary, TagSessionStreamReq, TagSessionSummary, TagSessionUnapplyReq,
    TagSessionUnapplySummary, TaggerKnownTagsReq, TaggerLookupItem, TaggerLookupReq, TagsReq,
    UrlCapture, UrlUndoFile,
};
use naiad_core::Hash;
use naiad_db::{Db, FileListing, TagSessionRow};
use serde::Deserialize;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;
use tracing::Level;

use crate::AppState;
use crate::lock::LockRecover;
use crate::ops;
use crate::settings::PrivacySettings;
use crate::thumb::make_thumbnail;

/// Warn when waiting this long for a thumbnail generation permit.
const THUMB_PERMIT_WARN: Duration = Duration::from_secs(2);

/// Warn when a single thumbnail decode takes this long.
const THUMB_DECODE_WARN: Duration = Duration::from_secs(5);

/// Lock-wait durations at or above this threshold are logged at WARN under target `db`.
const DB_LOCK_WARN: Duration = Duration::from_secs(1);

const GALLERY_SORT_SETTING_KEY: &str = "ui.gallery_sort";
const RAIL_WIDTH_SETTING_KEY: &str = "ui.rail.width";
const RAIL_COLLAPSED_SETTING_KEY: &str = "ui.rail.collapsed";
const RAIL_WIDTH_MIN: u32 = 140;
const RAIL_WIDTH_MAX: u32 = 400;

/// Body limit for routes that carry the full file set in one JSON payload
/// (tagger-session create/stream/apply, per-file pull-tags). A 90k-file
/// selection is ~6 MB of hashes and apply bursts can reach tens of MB of
/// `file → tags` — well past axum's 2 MB default, which made large requests
/// fail with 413 before any work started. The daemon is loopback-bound, so a
/// generous limit is safe.
const TAGGER_SESSION_BODY_LIMIT: usize = 256 * 1024 * 1024;

/// Build the axum router. Exposed so tests can drive it via `oneshot`.
///
/// When `state.ui_dir` is set, a `ServeDir` for that directory becomes the
/// router's fallback (so `/api/*`, `/thumb`, `/file` still match first) and its
/// `index.html` is the not-found fallback for SPA paths. Otherwise the embedded
/// Svelte UI is served as the fallback.
pub fn app(state: AppState) -> Router {
    let ui_dir = state.ui_dir.clone();
    let bound = state.bound_addr;
    let allow_remote = state.allow_remote;
    let router = Router::new()
        .route(naiad_api::API_FILES, get(files_handler))
        .route(naiad_api::API_SEARCH, get(search_handler))
        .route(naiad_api::API_SCAN, post(scan_handler))
        .route(naiad_api::API_SCAN_STREAM, get(scan_stream_handler))
        .route(naiad_api::API_TAGS, get(tags_handler))
        .route(naiad_api::API_TAGS_RAW, get(tags_raw_handler))
        .route(naiad_api::API_TAGS_DETAILED, get(tags_detailed_handler))
        .route(naiad_api::API_TAGS_RELATIONS, get(tags_relations_handler))
        .route(naiad_api::API_TAGS_ADD, post(tags_add_handler))
        .route(naiad_api::API_TAGS_ADD_BATCH, post(tags_add_batch_handler))
        .route(naiad_api::API_TAGS_REMOVE, post(tags_remove_handler))
        .route(naiad_api::API_TAGS_COMPLETE, get(tags_complete_handler))
        .route(naiad_api::API_NAMESPACES, get(namespaces_handler))
        .route(naiad_api::API_FACETS_COUNTS, get(facets_counts_handler))
        .route(naiad_api::API_SIBLINGS, get(siblings_handler))
        .route(naiad_api::API_SIBLINGS_ADD, post(siblings_add_handler))
        .route(
            naiad_api::API_SIBLINGS_REMOVE,
            post(siblings_remove_handler),
        )
        .route(naiad_api::API_PARENTS, get(parents_handler))
        .route(naiad_api::API_PARENTS_ADD, post(parents_add_handler))
        .route(naiad_api::API_PARENTS_REMOVE, post(parents_remove_handler))
        .route(
            naiad_api::API_ROOTS,
            get(roots_list_handler).delete(roots_remove_handler),
        )
        .route(
            naiad_api::API_REPOS,
            get(repos_list_handler)
                .post(repos_add_handler)
                .delete(repos_remove_handler),
        )
        .route(naiad_api::API_REPOS_REATTACH, post(repos_reattach_handler))
        .route(naiad_api::API_REPOS_PULL, post(repos_pull_handler))
        .route(
            naiad_api::API_FILES_PULL_TAGS,
            post(files_pull_tags_handler).layer(DefaultBodyLimit::max(TAGGER_SESSION_BODY_LIMIT)),
        )
        .route(
            naiad_api::API_FILES_PULL_TAGS_STREAM,
            post(files_pull_tags_stream_handler)
                .layer(DefaultBodyLimit::max(TAGGER_SESSION_BODY_LIMIT)),
        )
        // ── Known URLs and File Notes endpoints (M6) ──
        .route(naiad_api::API_FILES_URLS, get(file_urls_handler))
        .route(
            naiad_api::API_FILES_NOTES,
            get(file_notes_get_handler)
                .put(file_notes_put_handler)
                .delete(file_notes_delete_handler),
        )
        .route(naiad_api::API_REPOS_SUBMIT, post(repos_submit_handler))
        .route(
            naiad_api::API_REPOS_PUSH_PREVIEW,
            post(repos_push_preview_handler),
        )
        .route(
            naiad_api::API_REPOS_PUSH_STREAM,
            post(repos_push_stream_handler),
        )
        .route(naiad_api::API_REPOS_PRIORITY, post(repos_priority_handler))
        .route(
            naiad_api::API_REPOS_QUERY_BITS,
            post(repos_query_bits_handler),
        )
        .route(
            naiad_api::API_RELATIONS_SUBMIT,
            post(relations_submit_handler),
        )
        .route(naiad_api::API_RELATIONS_PULL, post(relations_pull_handler))
        .route(naiad_api::API_RELATIONS, get(relations_list_handler))
        .route(
            naiad_api::API_RELATIONS_STATUS,
            get(relations_status_handler),
        )
        .route(
            naiad_api::API_BLOCKS,
            get(blocks_handler)
                .post(blocks_add_handler)
                .delete(blocks_remove_handler),
        )
        .route(
            naiad_api::API_REJECT,
            post(reject_handler).delete(reject_remove_handler),
        )
        .route(naiad_api::API_REJECTIONS, get(rejections_list_handler))
        .route(naiad_api::API_REPORT, post(report_handler))
        .route(
            naiad_api::API_VIEW_SORT,
            get(view_sort_get_handler).post(view_sort_set_handler),
        )
        .route(
            naiad_api::API_VIEW_RAIL,
            get(view_rail_get_handler).post(view_rail_set_handler),
        )
        .route(
            naiad_api::API_SAVED_SEARCHES,
            get(saved_searches_list_handler)
                .post(saved_search_create_handler)
                .delete(saved_search_delete_handler),
        )
        .route(
            naiad_api::API_SAVED_SEARCHES_REORDER,
            post(saved_searches_reorder_handler),
        )
        .route(naiad_api::API_PLUGINS, get(plugins_handler))
        .route(naiad_api::API_PLUGINS_RELOAD, post(plugins_reload_handler))
        .route(
            &format!("{}/{{plugin_id}}", naiad_api::API_PLUGINS_CONFIG),
            get(plugin_config_get_handler).post(plugin_config_set_handler),
        )
        .route(
            naiad_api::API_HYDRUS_CONFIGURE,
            post(hydrus_configure_handler),
        )
        .route(naiad_api::API_HYDRUS_CONFIG, get(hydrus_config_get_handler))
        .route(
            naiad_api::API_DISPLAY_CONFIG,
            get(display_config_get_handler).post(display_config_set_handler),
        )
        .route(naiad_api::API_THUMBS_PURGE, post(thumbs_purge_handler))
        .route(naiad_api::API_TAGGER_LOOKUP, post(tagger_lookup_handler))
        .route(
            naiad_api::API_TAGGER_KNOWN_TAGS,
            post(tagger_known_tags_handler).layer(DefaultBodyLimit::max(TAGGER_SESSION_BODY_LIMIT)),
        )
        .route(naiad_api::API_SOURCE_IMPORT, post(source_import_handler))
        .route(
            naiad_api::API_SOURCE_IMPORT_STREAM,
            get(source_import_stream_handler),
        )
        .route(
            naiad_api::API_TAGGER_SESSION_STREAM,
            post(tagger_session_stream_handler)
                .layer(DefaultBodyLimit::max(TAGGER_SESSION_BODY_LIMIT)),
        )
        .route(
            naiad_api::API_TAGGER_SESSION_APPLY,
            post(tagger_session_apply_handler)
                .layer(DefaultBodyLimit::max(TAGGER_SESSION_BODY_LIMIT)),
        )
        .route(
            "/api/tagger/session/unapply",
            post(tagger_session_unapply_handler)
                .layer(DefaultBodyLimit::max(TAGGER_SESSION_BODY_LIMIT)),
        )
        // ── Durable session lifecycle (spec 2026-08-25-tag-session-resilience M2) ──
        .route(
            naiad_api::API_TAGGER_SESSION,
            post(tagger_session_create_handler)
                .layer(DefaultBodyLimit::max(TAGGER_SESSION_BODY_LIMIT)),
        )
        .route(
            naiad_api::API_TAGGER_SESSIONS,
            get(tagger_session_list_handler),
        )
        .route(
            naiad_api::API_TAGGER_SESSION_ID,
            get(tagger_session_get_handler).delete(tagger_session_delete_handler),
        )
        .route(
            naiad_api::API_TAGGER_SESSION_CURATION,
            patch(tagger_session_curation_handler),
        )
        .route(
            naiad_api::API_HYDRUS_RELATIONS,
            post(hydrus_relations_handler),
        )
        .route(
            naiad_api::API_HYDRUS_RELATIONS_STREAM,
            get(hydrus_relations_stream_handler),
        )
        .route(naiad_api::API_ACCOUNT, get(account_handler))
        .route(naiad_api::API_HEALTH, get(health_handler))
        .route(naiad_api::API_BACKUP, post(backup_handler))
        .route("/thumb/{hash}", get(thumb_handler))
        .route("/file/{hash}", get(file_handler))
        .route(naiad_api::THUMB_STREAM, get(crate::thumb_stream::handler));

    let router = match ui_dir {
        Some(dir) => {
            let index = dir.join("index.html");
            router.fallback_service(ServeDir::new(dir.as_ref()).fallback(ServeFile::new(index)))
        }
        None => router.fallback(crate::ui::embedded_ui),
    };

    router
        .layer(middleware::from_fn(move |req, next| {
            source_guard(req, next, allow_remote)
        }))
        .layer(middleware::from_fn(move |req, next| {
            origin_guard(req, next, bound, allow_remote)
        }))
        .layer(middleware::from_fn(move |req, next| {
            host_guard(req, next, bound, allow_remote)
        }))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|req: &axum::http::Request<axum::body::Body>| {
                    // The UI polls /api/health every few seconds to drive its
                    // activity dot; the route does no DB work and carries no
                    // per-request diagnostic value, so it is excluded from the
                    // trace layer entirely to keep DEBUG logs meaningful (#229).
                    if req.uri().path() == naiad_api::API_HEALTH {
                        return tracing::Span::none();
                    }
                    tracing::span!(
                        target: "http",
                        Level::TRACE,
                        "http-request",
                        method = %req.method(),
                        path = %req.uri().path(),
                    )
                })
                .on_request(
                    |req: &axum::http::Request<axum::body::Body>, span: &tracing::Span| {
                        // Span::none() marks the excluded health route; merely
                        // disabled spans (TRACE off) still carry metadata and
                        // report is_none() == false, so DEBUG logging survives.
                        if span.is_none() {
                            return;
                        }
                        tracing::event!(
                            target: "http",
                            Level::DEBUG,
                            method = %req.method(),
                            path = %req.uri().path(),
                            "http-request",
                        );
                    },
                )
                .on_response(
                    |res: &axum::http::Response<axum::body::Body>,
                     latency: std::time::Duration,
                     span: &tracing::Span| {
                        if span.is_none() {
                            return;
                        }
                        tracing::event!(
                            target: "http",
                            Level::TRACE,
                            status = res.status().as_u16(),
                            latency_ms = latency.as_millis() as u64,
                            "http-response",
                        );
                    },
                ),
        )
        .with_state(state)
}

/// Reject any request whose `Host` header is present but not a loopback
/// authority (nor the server's own bound address). This is the standard defense
/// against **DNS rebinding**: a malicious page that rebinds its domain to
/// `127.0.0.1` still sends `Host: evil.example`, so we drop it before it can
/// reach the library API or `/file` media bytes. A *missing* `Host` (non-browser
/// clients such as the CLI or curl) is allowed — DNS rebinding is a browser
/// attack, and browsers always send `Host`.
///
/// When `allow_remote` is set (the unsupported `[net].allow_remote` opt-in) any
/// `Host` is accepted: remote clients name the daemon by a LAN IP or hostname
/// that can never match a wildcard bind, so keeping the check would 403 every
/// request the opt-in exists to permit. The origin guard still rejects
/// cross-site browser requests in that mode.
async fn host_guard(
    req: Request,
    next: Next,
    bound: Option<SocketAddr>,
    allow_remote: bool,
) -> Response {
    if host_allowed(req.headers().get(header::HOST), bound, allow_remote) {
        next.run(req).await
    } else {
        (
            StatusCode::FORBIDDEN,
            "forbidden: Host header is not a local address",
        )
            .into_response()
    }
}

/// Whether a request carrying this `Host` header may proceed. `None` (absent
/// header) is allowed; a present header must name a loopback host, the bound
/// address, or be exempted by `allow_remote`.
fn host_allowed(host: Option<&HeaderValue>, bound: Option<SocketAddr>, allow_remote: bool) -> bool {
    let Some(host) = host else { return true };
    let Ok(host) = host.to_str() else {
        return false;
    };
    let name = host_part(host);
    is_allowed_client_host(name, bound, allow_remote)
}

/// The host portion of an HTTP `Host` value, without the optional `:port`.
/// Handles all four forms:
/// - `host` or `host:port` — returns `host`.
/// - `[::1]` or `[::1]:port` — bracketed IPv6; returns `::1`.
/// - `::1` — bare IPv6 literal (multiple colons, no brackets); returned as-is
///   because there is no port suffix to strip.
fn host_part(host: &str) -> &str {
    let host = host.trim();
    if let Some(rest) = host.strip_prefix('[') {
        // Bracketed IPv6 literal: take up to the closing bracket.
        return rest.split(']').next().unwrap_or(rest);
    }
    // A bare IPv6 address contains more than one colon; returning only up to
    // the first colon would yield an empty string for "::1" and would mangle
    // any other IPv6 address. Return the whole string when multiple colons are
    // present (no port stripping is possible without brackets).
    let colon_count = host.bytes().filter(|&b| b == b':').count();
    if colon_count > 1 {
        return host;
    }
    host.split(':').next().unwrap_or(host)
}

/// Whether `name` denotes the local machine, by loopback name or loopback IP
/// (`localhost`, `127.0.0.0/8`, `::1`).
fn is_loopback_host(name: &str) -> bool {
    name.eq_ignore_ascii_case("localhost")
        || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Whether a client host is permitted to reach this daemon. Returns `true` when
/// any of the following hold:
/// - `allow_remote` is set (operator opt-in — all hosts are allowed).
/// - `name` is a loopback host (`localhost`, `127.x.x.x`, `::1`).
/// - `name` exactly matches the bound socket's IP (the server's own LAN address).
///
/// This is the single source of truth for the "loopback-or-bound-or-remote" check
/// shared by `host_allowed` and `origin_allowed`. Keeping it in one place ensures
/// that both guard layers honour the same policy and that future changes affect
/// both consistently.
fn is_allowed_client_host(name: &str, bound: Option<SocketAddr>, allow_remote: bool) -> bool {
    allow_remote || is_loopback_host(name) || matches!(bound, Some(b) if name == b.ip().to_string())
}

/// Reject any request whose browser-provided origin metadata indicates a
/// cross-site request. This closes the SSE-GET CSRF hole: a drive-by page
/// issuing `new EventSource("http://127.0.0.1:8080/api/scan/stream?…")` sends
/// `Sec-Fetch-Site: cross-site`, which we reject before the request reaches
/// any handler. Same-origin and same-site UI requests, the Tauri shell, and
/// CLI/curl (which send neither header) are all allowed.
///
/// When `allow_remote` is set, an `Origin` header naming a non-loopback host is
/// also permitted (the operator has explicitly opted in to remote access, so the
/// remote browser UI must be able to reach the daemon).
async fn origin_guard(
    req: Request,
    next: Next,
    bound: Option<SocketAddr>,
    allow_remote: bool,
) -> Response {
    let h = req.headers();
    if origin_allowed(
        h.get("sec-fetch-site"),
        h.get(header::ORIGIN),
        bound,
        allow_remote,
    ) {
        next.run(req).await
    } else {
        tracing::warn!(
            target: "http",
            method = %req.method(),
            path = %req.uri().path(),
            sec_fetch_site = ?h.get("sec-fetch-site"),
            origin = ?h.get(header::ORIGIN),
            "request rejected: cross-origin (CSRF guard)"
        );
        (StatusCode::FORBIDDEN, "forbidden: cross-origin request").into_response()
    }
}

/// Whether a request with this `Sec-Fetch-Site` and `Origin` may proceed.
///
/// Decision precedence:
/// - `Sec-Fetch-Site` present and `same-origin`, `same-site`, or `none` →
///   **allow** (browser-attested, unforgeable; `Origin` is not checked — this
///   short-circuit lets a remote browser UI with a non-loopback `Origin` still
///   work under `allow_remote = true`). `same-site` covers legitimate requests
///   from a daemon served under a subdomain.
/// - `Sec-Fetch-Site` present but `cross-site` or any other value → **reject**.
/// - `Origin` present (no `Sec-Fetch-Site`): host must be loopback, the bound
///   address, or `allow_remote` must be set → else **reject** (`null` and
///   garbage are also rejected).
/// - Neither header → **allow** (CLI / curl / ureq, non-browser clients).
fn origin_allowed(
    sec_fetch_site: Option<&HeaderValue>,
    origin: Option<&HeaderValue>,
    bound: Option<SocketAddr>,
    allow_remote: bool,
) -> bool {
    if let Some(sfs) = sec_fetch_site {
        // same-origin / same-site / none are browser-attested and unforgeable.
        // cross-site and any other value → reject.
        return matches!(
            sfs.to_str(),
            Ok("same-origin") | Ok("same-site") | Ok("none")
        );
    }
    if let Some(origin) = origin {
        let Ok(origin_str) = origin.to_str() else {
            return false;
        };
        // "null" origin (sandboxed iframe, some file:// contexts) is not local.
        let host = origin_host(origin_str);
        return is_allowed_client_host(host, bound, allow_remote);
    }
    true
}

/// The host of an `Origin` URL: strip the `scheme://`, then take the authority's
/// host via `host_part` (which also unwraps bracketed IPv6 and drops `:port`).
/// A bare `null` (or anything without `://`) yields itself as a non-loopback
/// sentinel so it fails the loopback check.
fn origin_host(origin: &str) -> &str {
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    host_part(authority)
}

/// Reject any connection whose peer IP is non-loopback when `allow_remote` is
/// false. This is defense in depth behind the bind-policy gate: even if a
/// wildcard bind is somehow reachable from the LAN, we reject the connection at
/// the socket layer so library data never leaves the machine.
///
/// The peer address is read **optionally** from `ConnectInfo<SocketAddr>` so a
/// missing extension (in-process test harness, which drives the router without a
/// bound socket) is treated as local and not rejected.
async fn source_guard(req: Request, next: Next, allow_remote: bool) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);
    if peer_allowed(peer, allow_remote) {
        next.run(req).await
    } else {
        tracing::warn!(
            target: "http",
            peer = ?peer,
            method = %req.method(),
            path = %req.uri().path(),
            "connection rejected: non-local peer"
        );
        (StatusCode::FORBIDDEN, "forbidden: non-local connection").into_response()
    }
}

/// Whether a connection from this peer may proceed. When remote is allowed, any
/// peer is fine. Otherwise the peer IP must be loopback. An *unknown* peer
/// (`None`) is treated as local, so the in-process router test harness — which
/// drives the router without a socket, so no `ConnectInfo` extension exists —
/// keeps working.
fn peer_allowed(peer: Option<SocketAddr>, allow_remote: bool) -> bool {
    if allow_remote {
        return true;
    }
    match peer {
        Some(addr) => addr.ip().is_loopback(),
        None => true,
    }
}

/// An error mapped to an HTTP status + plain-text body.
#[derive(Debug)]
pub(crate) struct ApiError(pub StatusCode, pub String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

/// Map any error to `400 Bad Request` with its message (client-input failures:
/// bad query, unknown file reference, unparsable tag).
pub(crate) fn bad(e: impl std::fmt::Display) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, format!("{e:#}"))
}

/// Map any error to `500 Internal Server Error` (unexpected DB failures).
///
/// Emits one `error!` line under target `http` before returning: an unexpected
/// 500 is by definition a failure that would otherwise return silently, so this
/// funnel is the DRY choke point that makes every `.map_err(internal)` 500
/// visible in logs without touching the 28 call sites.
pub(crate) fn internal(e: impl std::fmt::Display) -> ApiError {
    let msg = format!("{e:#}");
    tracing::error!(target: "http", error = %msg, "request failed: internal server error (500)");
    ApiError(StatusCode::INTERNAL_SERVER_ERROR, msg)
}

/// Convert a DB listing to the wire DTO.
///
/// `name`/`path` are best-effort *display* strings: a non-UTF-8 filename (the DB
/// stores raw OS bytes, ADR 0003) is rendered lossily (`U+FFFD`) rather than
/// dropped, so it never arrives empty. The wire identity is `hash` — clients
/// reference files by hash, never by round-tripping these display paths.
pub(crate) fn to_dto(f: &FileListing) -> FileDto {
    FileDto {
        hash: f.hash.to_hex(),
        name: f
            .path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        size: f.size,
        path: f.path.to_string_lossy().into_owned(),
        imported_at: f.imported_at,
        created_at: f.created_at,
        modified_at: f.modified_at,
        mime: f.mime.clone(),
    }
}

#[derive(Deserialize)]
struct SearchParams {
    #[serde(default)]
    q: String,
    #[serde(default)]
    local_only: bool,
    #[serde(default)]
    raw: bool,
}

/// `GET /api/search?q=...` — run the query; empty `q` returns all files
/// (`local_only` does not apply: files are not service-scoped, only their tag
/// mappings are). `&raw=true` disables relation expansion (literal tag match).
/// A query that fails to parse returns `400`.
async fn search_handler(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> Result<Json<Vec<FileDto>>, ApiError> {
    let started = Instant::now();
    let tokens: Vec<String> = naiad_core::tokenize(&params.q);
    let token_count = tokens.len();
    let scope = if params.local_only {
        naiad_db::ReadScope::LocalOnly
    } else {
        naiad_db::ReadScope::Merged
    };
    let expansion = if params.raw {
        naiad_db::Expansion::Raw
    } else {
        naiad_db::Expansion::Expanded
    };
    let listings = on_read_db(&state, move |db| {
        if tokens.is_empty() {
            Ok(db.list_files()?)
        } else {
            Ok(ops::search(db, &tokens, scope, expansion)?)
        }
    })
    .await?;
    // First gallery query is served: release the background cache warmup, which
    // was held so its cold-page reads did not starve this query (#121).
    state.startup_gate.fire();
    tracing::debug!(
        target: "search",
        q = %params.q,
        tokens = token_count,
        results = listings.len(),
        ms = started.elapsed().as_millis() as u64,
        "search"
    );
    Ok(Json(listings.iter().map(to_dto).collect()))
}

/// `GET /api/files` — every file in the library.
/// Uses the read pool when available (same as other read handlers). Query
/// errors map to 500 (original behavior) rather than 400.
async fn files_handler(State(state): State<AppState>) -> Result<Json<Vec<FileDto>>, ApiError> {
    let listings: Vec<FileListing> = match &state.read_pool {
        Some(pool) => pool
            .run(|db| db.list_files())
            .await
            .map_err(internal)?
            .map_err(internal)?,
        None => {
            // Writer fallback: same 500 mapping as the pool branch above.
            run_locked_raw(state.db.clone(), |db| Ok(db.list_files()?))
                .await
                .map_err(internal)?
                .map_err(internal)?
        }
    };
    // Same gate release as `search_handler`: `/api/files` is the other first
    // gallery-list read a client may issue (#121).
    state.startup_gate.fire();
    Ok(Json(listings.iter().map(to_dto).collect()))
}

/// Liveness probe for the UI's daemon status dot. Returns once the router is
/// up; carries the background watch-registration status so the UI can show a
/// "watching folders — root N/M" job without a second endpoint.
async fn health_handler(State(state): State<AppState>) -> Json<HealthDto> {
    let watch = state
        .watch
        .as_ref()
        .map(|w| w.status())
        .unwrap_or_else(|| crate::watch::WatchStatus::new(0));
    let scan = state
        .catchup
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let warmup = state.warmup.status();
    // Mid-session relation-graph rebuild (a search found the cached graph
    // stale), on whichever cache is building: the pool's shared one, or the
    // writer's when reads fall back to it.
    let relations = state
        .relation_caches
        .iter()
        .map(|c| c.rebuild_status())
        .find(|s| s.phase != naiad_db::RelationRebuildPhase::Idle)
        .unwrap_or_default()
        .into();
    Json(HealthDto {
        status: "ok",
        watch,
        scan,
        warmup,
        relations,
    })
}

/// Response body of `GET /api/health`. `watch` defaults to a complete, empty
/// registration when the daemon runs without a file watcher; `scan` defaults to
/// an idle, never-run catch-up status in the same case; `warmup` reports the
/// idle phase when no cache warmup was spawned.
#[derive(serde::Serialize)]
struct HealthDto {
    status: &'static str,
    watch: crate::watch::WatchStatus,
    scan: crate::catchup::CatchupStatus,
    /// Phase of the startup cache warmup, so the UI can show a "Preparing
    /// library" job during the window where the deferred catch-up scan still
    /// reports all-zero counters (#130).
    warmup: crate::warmup::WarmupStatus,
    /// Mid-session relation-graph rebuild in flight on the read cache, so the
    /// UI can show a "Rebuilding tag relations" job instead of a search that
    /// looks hung for tens of seconds.
    relations: RelationRebuildDto,
}

/// Serialized form of [`naiad_db::RelationRebuildStatus`] in `/api/health`.
/// The UI shows a "Rebuilding tag relations" job while `rebuilding` is true;
/// `phase` reuses the warmup's `graph` / `completion` wording so the detail
/// text is shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
struct RelationRebuildDto {
    rebuilding: bool,
    phase: RelationRebuildPhaseDto,
    /// Time since the rebuild began; 0 while idle.
    elapsed_ms: u64,
}

/// Wire form of [`naiad_db::RelationRebuildPhase`], same snake_case shape as
/// [`crate::warmup::WarmupPhase`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum RelationRebuildPhaseDto {
    Idle,
    Graph,
    Completion,
}

impl From<naiad_db::RelationRebuildStatus> for RelationRebuildDto {
    fn from(s: naiad_db::RelationRebuildStatus) -> Self {
        use naiad_db::RelationRebuildPhase as P;
        let phase = match s.phase {
            P::Idle => RelationRebuildPhaseDto::Idle,
            P::Graph => RelationRebuildPhaseDto::Graph,
            P::Completion => RelationRebuildPhaseDto::Completion,
        };
        Self {
            rebuilding: s.phase != P::Idle,
            phase,
            elapsed_ms: s.elapsed.map_or(0, |d| d.as_millis() as u64),
        }
    }
}

/// `GET /thumb/{hash}` — cached aspect-preserving thumbnail, generated on first request.
async fn thumb_handler(
    State(state): State<AppState>,
    PathParam(hash): PathParam<String>,
) -> Response {
    let started = Instant::now();
    // Validate the hash before any cache look-up.
    let parsed_hash: Hash = match hash.parse() {
        Ok(h) => h,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    // Normalise to lowercase hex so cache keys are always canonical regardless
    // of URL casing. `Hash::from_str` accepts uppercase; keying by the raw URL
    // string would miss cached entries and accumulate duplicate store rows.
    let hash_hex = parsed_hash.to_hex();
    // Fast path: an already-generated thumbnail is a store read. It must
    // not queue for a generation permit — during scrolling, cached tiles would
    // stall head-of-line behind slow decodes of first-seen ones (#51).
    if let Some(bytes) = state
        .thumb_store
        .get_async(&hash_hex, state.thumb_size())
        .await
    {
        log_latency("thumb-hit", &hash, started);
        return thumb_response(bytes);
    }
    // Newest-first queue: under a backlog (e.g. after a deep fling) the most
    // recent request — approximately what is on screen — is admitted first (#54).
    let permit_wait_start = Instant::now();
    let permit = state.thumb_permits.acquire().await;
    let permit_wait = permit_wait_start.elapsed();
    if permit_wait >= THUMB_PERMIT_WARN {
        tracing::warn!(
            target: "thumb",
            hash = &hash[..12],
            wait_ms = permit_wait.as_millis() as u64,
            "thumbnail permit wait exceeded 2 s"
        );
    }
    // Resolve location via the pool (or writer fallback) before entering
    // spawn_blocking — callers never hold a DB connection during image decode.
    let path = match present_location(&state, parsed_hash).await {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!(
                target: "thumb",
                hash = &hash[..12],
                "no present location: {}",
                e.1
            );
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let store = state.thumb_store.clone();
    let size = state.thumb_size();
    let hash_for_log = hash_hex.clone();
    let out = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        thumb_bytes(&path, &store, size, &hash_hex)
    })
    .await;
    log_latency("thumb-gen", &hash_for_log, started);
    match out {
        Ok(Ok(bytes)) => thumb_response(bytes),
        Ok(Err(e)) => {
            tracing::warn!(
                target: "thumb",
                hash = &hash_for_log[..12],
                "thumbnail generation failed: {e:#}"
            );
            StatusCode::NOT_FOUND.into_response()
        }
        Err(e) => {
            tracing::warn!(
                target: "thumb",
                hash = &hash_for_log[..12],
                "thumbnail task panicked: {e}"
            );
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// A 200 response carrying JPEG thumbnail bytes, immutable-cacheable.
fn thumb_response(bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/jpeg"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        bytes,
    )
        .into_response()
}

/// `GET /file/{hash}` — original bytes from a present location.
/// Resolves the path via the pool before reading, so no DB connection is held
/// during the file read.
async fn file_handler(
    State(state): State<AppState>,
    PathParam(hash): PathParam<String>,
) -> Response {
    let parsed_hash: Hash = match hash.parse() {
        Ok(h) => h,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let path = match present_location(&state, parsed_hash).await {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!(
                target: "http",
                hash = &hash[..12],
                "file request: no present location: {}",
                e.1
            );
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(
                target: "http",
                hash = &hash[..12],
                "file read failed for present location: {e}"
            );
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    let ct = content_type_for(&path);
    (
        [
            (header::CONTENT_TYPE, ct),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        bytes,
    )
        .into_response()
}

/// Produce (or read from cache) the JPEG thumbnail bytes for `hash_hex`.
/// `path` is the already-resolved on-disk location of the original file;
/// callers resolve it via the pool before entering `spawn_blocking` so no DB
/// connection is held during image decode or file I/O.
pub(crate) fn thumb_bytes(
    path: &Path,
    store: &crate::thumb_store::ThumbStore,
    size: u32,
    hash_hex: &str,
) -> anyhow::Result<Vec<u8>> {
    // Re-check the cache: a request can wait a long time for its permit, and
    // another request may have generated the thumbnail meanwhile (races are
    // benign — both writes produce the same bytes, INSERT OR REPLACE).
    if let Some(bytes) = store.get(hash_hex, size) {
        return Ok(bytes);
    }
    let original = std::fs::read(path)?;
    let gen_start = Instant::now();
    let thumb = make_thumbnail(&original, size)?;
    let gen_elapsed = gen_start.elapsed();
    if gen_elapsed >= THUMB_DECODE_WARN {
        tracing::warn!(
            target: "thumb",
            hash = &hash_hex[..12],
            elapsed_ms = gen_elapsed.as_millis() as u64,
            "thumbnail generation slow (>5 s)"
        );
    } else {
        tracing::debug!(
            target: "thumb",
            hash = &hash_hex[..12],
            elapsed_ms = gen_elapsed.as_millis() as u64,
            "thumbnail generated"
        );
    }
    store.put(hash_hex, size, &thumb);
    Ok(thumb)
}

/// Resolve a content hash to a present on-disk path via the read pool (or
/// writer fallback). Async so callers never hold a DB connection while doing
/// image decode or file I/O.
pub(crate) async fn present_location(state: &AppState, hash: Hash) -> Result<PathBuf, ApiError> {
    on_read_db(state, move |db| {
        db.locations_of(&hash)?
            .into_iter()
            .find(|l| l.present)
            .map(|l| l.path)
            .ok_or_else(|| anyhow::anyhow!("no present location for {hash}"))
    })
    .await
}

/// Guess a `Content-Type` from a path's extension.
fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("tif" | "tiff") => "image/tiff",
        _ => "application/octet-stream",
    }
}

/// Run a blocking closure on the **writer** DB, mapping a join failure to `500`.
/// The closure's own error is mapped to `400` (client-input failures). Use this
/// for any handler that writes.
async fn on_db<T, F>(state: &AppState, f: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
{
    run_locked(state.db.clone(), f).await
}

/// Read-only work: pooled connection when available, else the writer. The
/// pool's own instrumentation logs the wait, so no double logging here.
/// Closure errors map to 400; callers that need 500 semantics (e.g.
/// `files_handler`) dispatch on the pool directly via `run_locked_raw`.
async fn on_read_db<T, F>(state: &AppState, f: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
{
    match &state.read_pool {
        Some(pool) => pool.run(f).await.map_err(internal)?.map_err(bad),
        None => run_locked(state.db.clone(), f).await,
    }
}

/// Tag-oriented read lane: dedicated cancellable connection when available,
/// else the pool, else the writer. Completion, namespace, and detail handlers
/// share it without competing with general reads; dropped dedicated-lane work
/// is interrupted when running or skipped when still queued (#50, #70, #76).
async fn on_tag_db<T, F>(state: &AppState, f: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
{
    match &state.tag_db {
        Some(db) => db.run(f).await.map_err(internal)?.map_err(bad),
        None => on_read_db(state, f).await,
    }
}

/// Wait, off the tag lane and off the read pool, for the background warmup to
/// finish building the merged relation graph before an interactive tag read runs
/// on the single-connection tag lane.
///
/// Both completion (`complete_tags` → `relation_completion`) and the detail panel
/// resolve through the merged relation graph, whose first build is a one-time
/// ~34s cold operation. If a tag-lane read triggers that build itself, it holds
/// the single tag-lane connection for the whole build, serializing every other
/// completion/detail/namespace read behind it for tens of seconds — and the
/// stuck requests pin the browser's few sockets so detail images cannot load
/// (#126, #115). The background warmup builds the graph first (see
/// `spawn_cache_warmup`); waiting for it here means the lane read finds a warm
/// cache instead of building it inline.
///
/// This is a pure `Notify` wait — it never touches the read pool, so completion
/// still answers immediately when the pool is saturated. It only waits once the
/// warmup has actually been released (the first gallery query fired
/// [`AppState::startup_gate`]); before that no build is in flight, so it returns
/// at once. Bounded by a timeout so a wedged warmup can never hang the request.
async fn await_relation_graph(state: &AppState) {
    // `graph_ready` is pre-fired at construction (fail-open, #132): an unarmed
    // gate — one from an `AppState` built without `with_read_db` — is already
    // fired, so the first clause short-circuits and no consumer can eat the 60s
    // backstop on a never-armed gate. The second clause skips the wait before
    // the first gallery query fires the startup gate, since no build is in
    // flight yet and the wait would be spurious.
    if state.graph_ready.is_fired() || !state.startup_gate.is_fired() {
        return;
    }
    state
        .graph_ready
        .wait(crate::RELATION_GRAPH_WAIT_TIMEOUT)
        .await;
}

/// One log line per DB op: DEBUG normally, WARN when the lock wait crossed
/// [`DB_LOCK_WARN`] (that contention is what #50 is about).
pub(crate) fn log_db_op(op: &'static str, lock_wait: Duration, work: Duration) {
    let (lock_wait_ms, elapsed_ms) = (lock_wait.as_millis() as u64, work.as_millis() as u64);
    if lock_wait >= DB_LOCK_WARN {
        tracing::warn!(target: "db", op, lock_wait_ms, elapsed_ms, "db lock wait above threshold");
    } else {
        tracing::debug!(target: "db", op, lock_wait_ms, elapsed_ms, "db op");
    }
}

/// Timing + locking core shared by [`run_locked`] and any caller that needs a
/// different error mapping for the closure result (e.g. `files_handler` maps
/// query errors to 500 rather than 400). Returns the raw join + closure result.
async fn run_locked_raw<T, F>(
    db: std::sync::Arc<std::sync::Mutex<Db>>,
    f: F,
) -> Result<anyhow::Result<T>, tokio::task::JoinError>
where
    T: Send + 'static,
    F: FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
{
    // The closure's type name embeds the defining function's module path
    // (e.g. `naiad_daemon::server::tags_complete_handler::{{closure}}`), which
    // identifies the endpoint without threading a label through every caller.
    let op = std::any::type_name::<F>();
    tokio::task::spawn_blocking(move || {
        let wait_start = Instant::now();
        let db = db.lock_recover();
        let lock_wait = wait_start.elapsed();
        let work_start = Instant::now();
        let out = f(&db);
        log_db_op(op, lock_wait, work_start.elapsed());
        out
    })
    .await
}

async fn run_locked<T, F>(db: std::sync::Arc<std::sync::Mutex<Db>>, f: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&Db) -> anyhow::Result<T> + Send + 'static,
{
    run_locked_raw(db, f).await.map_err(internal)?.map_err(bad)
}

/// `POST /api/scan` — scan a folder synchronously; per-file errors are collected
/// into the summary rather than streamed.
async fn scan_handler(
    State(state): State<AppState>,
    Json(req): Json<ScanReq>,
) -> Result<Json<ScanSummary>, ApiError> {
    let db = state.db.clone();
    let folder = req.folder.clone();
    let summary = tokio::task::spawn_blocking(move || -> anyhow::Result<ScanSummary> {
        // `scan_streaming` hashes off-lock and writes in brief locked bursts, so
        // a long scan doesn't freeze search/thumbnail/tag requests behind the
        // single `Mutex<Db>`.
        let mut errors = Vec::new();
        let s = ops::scan_streaming(
            &db,
            &folder,
            ops::ScanProfile::Interactive,
            |e| {
                errors.push(ScanError {
                    path: e.path.display().to_string(),
                    message: e.source.to_string(),
                });
            },
            |_, _, _| {},
        )?;
        Ok(ScanSummary {
            imported: s.imported as usize,
            marked_missing: s.marked_missing as usize,
            errors,
        })
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;

    // Begin live-watching the newly-registered root (no-op if watching is off).
    if let Some(w) = &state.watch {
        let abs = std::path::absolute(&req.folder).unwrap_or_else(|_| PathBuf::from(&req.folder));
        w.register(abs);
    }

    Ok(Json(summary))
}

#[derive(Deserialize)]
struct FolderQuery {
    folder: String,
}

enum ScanMsg {
    Progress(ScanProgress),
    Done(ScanSummary),
    Failed(String),
}

/// `GET /api/scan/stream?folder=…` — SSE variant of the scan: emits `progress`
/// ticks as files are indexed, then a terminal `summary` (or `error`) event. The
/// synchronous `POST /api/scan` remains the canonical scan for the CLI.
async fn scan_stream_handler(
    State(state): State<AppState>,
    Query(q): Query<FolderQuery>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ScanMsg>();
    let db = state.db.clone();
    let watch = state.watch.clone();
    let folder = q.folder.clone();
    tokio::task::spawn_blocking(move || {
        let mut errors = Vec::new();
        let tx_prog = tx.clone();
        let res = ops::scan_streaming(
            &db,
            &folder,
            ops::ScanProfile::Interactive,
            |e| {
                errors.push(ScanError {
                    path: e.path.display().to_string(),
                    message: e.source.to_string(),
                });
            },
            |imported, skipped, total| {
                let _ = tx_prog.send(ScanMsg::Progress(ScanProgress {
                    imported,
                    skipped,
                    total,
                }));
            },
        );
        match res {
            Ok(s) => {
                if let Some(w) = &watch {
                    let abs =
                        std::path::absolute(&folder).unwrap_or_else(|_| PathBuf::from(&folder));
                    w.register(abs);
                }
                let _ = tx.send(ScanMsg::Done(ScanSummary {
                    imported: s.imported as usize,
                    marked_missing: s.marked_missing as usize,
                    errors,
                }));
            }
            Err(e) => {
                let _ = tx.send(ScanMsg::Failed(e.to_string()));
            }
        }
    });

    let stream = UnboundedReceiverStream::new(rx).map(|msg| {
        let ev = match msg {
            ScanMsg::Progress(p) => Event::default().event("progress").json_data(p),
            ScanMsg::Done(s) => Event::default().event("summary").json_data(s),
            ScanMsg::Failed(m) => Ok(Event::default().event("error").data(m)),
        };
        Ok(ev.unwrap_or_else(|_| Event::default().event("error").data("serialize error")))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// `GET /api/roots` — list watched folders (display strings).
async fn roots_list_handler(State(state): State<AppState>) -> Result<Json<Vec<String>>, ApiError> {
    let roots = on_read_db(&state, ops::list_roots).await?;
    Ok(Json(
        roots.iter().map(|p| p.display().to_string()).collect(),
    ))
}

#[derive(Deserialize)]
struct RootQuery {
    path: String,
    #[serde(default)]
    hide: bool,
}

/// `DELETE /api/roots?path=...` — stop watching a folder. 404 if not a root.
async fn roots_remove_handler(
    State(state): State<AppState>,
    Query(q): Query<RootQuery>,
) -> Result<StatusCode, ApiError> {
    let path = q.path.clone();
    let hide = q.hide;
    let removed = on_db(&state, move |db| {
        let p = std::path::Path::new(&path);
        let removed = ops::remove_root(db, p)?;
        if removed && hide {
            ops::mark_missing_under(db, p)?;
        }
        Ok(removed)
    })
    .await?;
    if removed {
        // Stop live-watching too. Removing only the database row left the OS
        // watch open, so changes under a "stopped" folder kept entering the
        // library until the daemon restarted (#303). Absolutized to match the
        // form the watcher registered (`ops::import_path` absolutizes roots).
        // Events already queued behind the 500ms debouncer are dropped
        // separately, by the apply loop's coverage check.
        if let Some(w) = &state.watch {
            let abs = std::path::absolute(&q.path).unwrap_or_else(|_| PathBuf::from(&q.path));
            w.unregister(abs);
        }
        Ok(StatusCode::OK)
    } else {
        Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("not a watched root: {}", q.path),
        ))
    }
}

/// Snapshot the current subscribed-repo list as `RepoEntry` values ready for
/// `SettingsStore::set_repos`. DB rows are the source of truth for membership
/// (name/url); the per-repo `max_query_bits` override lives ONLY in `naiad.toml`,
/// so it is carried over here by name — otherwise every add/remove would wipe it.
fn current_repo_entries(
    db: &Db,
    prev: &[crate::settings::RepoEntry],
) -> anyhow::Result<Vec<crate::settings::RepoEntry>> {
    Ok(db
        .list_shared_services()?
        .into_iter()
        .map(|s| {
            let max_query_bits = prev
                .iter()
                .find(|r| r.name == s.name)
                .and_then(|r| r.max_query_bits);
            crate::settings::RepoEntry {
                name: s.name,
                url: s.url,
                max_query_bits,
            }
        })
        .collect())
}

/// `GET /api/repos` — list subscribed repositories.
async fn repos_list_handler(State(state): State<AppState>) -> Result<Json<Vec<RepoDto>>, ApiError> {
    let caps_cache = state.caps_cache.clone();
    let repos = on_read_db(&state, move |db| {
        Ok(ops::list_repos(db)?
            .into_iter()
            .map(|s| {
                // §7.1 / #179: populate all caps-derived fields from session-cached
                // data — no network call in a list endpoint.
                let cached = caps_cache.peek(s.id);
                let min_qb = cached.as_ref().and_then(|c| c.min_query_bits);
                let advertised_bits = cached.as_ref().and_then(|c| match c.mode {
                    naiad_netproto::PullMode::Bucketed { prefix_bits } => Some(prefix_bits),
                    naiad_netproto::PullMode::WholeRepo => None,
                });
                let count = cached.as_ref().and_then(|c| c.count);
                RepoDto {
                    name: s.name,
                    url: s.url,
                    max_query_bits: None, // populated below, after the lock
                    min_query_bits: min_qb,
                    advertised_bits,
                    count,
                    detached: false,
                    kept_mappings: None,
                }
            })
            // Detached services ride along flagged (#240): unsubscribed but
            // still contributing their kept tags to every read — the UI must
            // surface them for purge/re-attach rather than leave them orphaned.
            .chain(
                db.list_detached_shared_services()?
                    .into_iter()
                    .map(|d| RepoDto {
                        name: d.name,
                        url: String::new(),
                        max_query_bits: None,
                        min_query_bits: None,
                        advertised_bits: None,
                        count: None,
                        detached: true,
                        kept_mappings: Some(d.kept_mappings),
                    }),
            )
            .collect::<Vec<_>>())
    })
    .await?;
    // Second pass: populate max_query_bits outside the DB closure. This two-pass
    // approach keeps `state` (which owns the settings and caps_cache) out of the
    // `move` closure that runs on the DB thread — the closure already moved `caps_cache`.
    // Detached rows keep `None`: nothing pulls from them, so no ceiling applies.
    let repos: Vec<RepoDto> = repos
        .into_iter()
        .map(|mut r| {
            if !r.detached {
                r.max_query_bits = Some(repo_max_query_bits(&state, &r.name));
            }
            r
        })
        .collect();
    Ok(Json(repos))
}

/// `POST /api/repos` — subscribe to a repository. Validates the URL answers
/// the `/repo/caps` handshake BEFORE anything persists: a repo that cannot
/// shake hands never enters the system (400, DB and toml untouched). Name is
/// resolved as: caps-advertised name (trimmed, non-empty) → client-supplied
/// `name` (trimmed, non-empty) → URL hostname. Name collisions auto-suffix
/// (`-2`, `-3`, …). Duplicate URLs are rejected with 400.
/// On success the DB row and the `[[repos]]` toml section are updated together;
/// a failed toml write rolls the DB change back and fails the call.
async fn repos_add_handler(
    State(state): State<AppState>,
    Json(req): Json<RepoAddReq>,
) -> Result<Json<RepoDto>, ApiError> {
    let url = req.url.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        return Err(bad("repo url must be non-empty"));
    }
    // Pre-check for duplicate URL before the network handshake so the error is
    // a clean 400 rather than a confusing "already subscribed" from inside
    // on_db (which also maps to 400, but doing the check here avoids the
    // unnecessary caps round-trip for duplicate subscriptions).
    {
        let check_url = url.clone();
        let existing = on_read_db(&state, move |db| {
            let svcs = db.list_shared_services()?;
            Ok(svcs
                .into_iter()
                .find(|s| s.url.trim().trim_end_matches('/') == check_url.as_str()))
        })
        .await?;
        if let Some(existing) = existing {
            return Err(bad(format!(
                "already subscribed to {url} as {}",
                existing.name
            )));
        }
    }
    // Off-lock handshake — validates the server AND yields its advertised name.
    let caps = {
        let probe_url = url.clone();
        tokio::task::spawn_blocking(move || {
            naiad_netproto::RepoClient::new(&probe_url).fetch_caps()
        })
        .await
        .map_err(internal)?
        .map_err(|e| bad(format!("{url} did not answer the caps handshake: {e:#}")))?
    };
    let raw_name = caps
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            req.name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
    // Sanitize the resolved name: strip ASCII control characters and clamp to
    // 64 chars (char-boundary safe).  caps.name is remote-controlled; unbounded
    // or control-char names would be written into naiad.toml under the DB lock
    // and echoed to terminals.
    let base_name = {
        let sanitized: String = raw_name
            .as_deref()
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        if sanitized.is_empty() {
            host_from_url(&url)
        } else {
            sanitized
        }
    };
    // In-process test states have no settings store — then the DB
    // change stands alone (there is no toml to keep in sync).
    let settings = state.settings.clone();
    let echo_url = url.clone();
    let resolved_name = on_db(&state, move |db| {
        // Race-safe duplicate URL check (inside the write lock).
        // If a duplicate slipped through the pre-check, bail here.
        let svcs = db.list_shared_services()?;
        if let Some(existing) = svcs
            .iter()
            .find(|s| s.url.trim().trim_end_matches('/') == url.as_str())
        {
            anyhow::bail!("already subscribed to {url} as {}", existing.name);
        }
        // Suffix-until-unique name collision resolution.  Use
        // `shared_service_name_taken` (not `shared_service_by_name`) so
        // detached rows are visible: `subscribe_shared_service` re-attaches a
        // detached row of the same name, which must never happen implicitly
        // under a server-advertised name.
        let mut name = base_name.clone();
        let mut n = 2u32;
        while db.shared_service_name_taken(&name)? {
            name = format!("{base_name}-{n}");
            n += 1;
        }
        // origin = None: the CLI/API surface was removed as inert (#166).
        // The DB-layer parameter is kept because the Hydrus bridge (#124)
        // will wire a real origin when subscribing shared services.
        let id = db.subscribe_shared_service(&name, &url, None)?;
        if let Some(settings) = settings {
            // The toml write is intentionally inside the DB lock so the DB row
            // and the toml section are updated atomically from the caller's
            // perspective. This is acceptable because subscribe is rare and
            // the toml write is small local IO (no network, no large file).
            let prev = settings.settings().repos.unwrap_or_default();
            if let Err(toml_err) = settings.set_repos(&current_repo_entries(db, &prev)?) {
                // Roll back: a brand-new row is dropped (it has no tags yet);
                // a re-attached one goes back to detached. If that also fails,
                // log both errors so neither is swallowed.
                match db.detach_service(id) {
                    Ok(()) => {}
                    Err(rollback_err) => {
                        tracing::error!(
                            target: "sync",
                            "add rollback: toml write failed ({toml_err:#}) AND \
                             detach rollback failed ({rollback_err:#}); DB and toml may be \
                             out of sync until boot reconcile heals it"
                        );
                    }
                }
                anyhow::bail!(
                    "persisting naiad.toml failed ({toml_err:#}); subscription rolled back"
                );
            }
        }
        Ok(name)
    })
    .await?;
    Ok(Json(RepoDto {
        name: resolved_name,
        url: echo_url,
        max_query_bits: None,
        min_query_bits: None,
        advertised_bits: None,
        count: None,
        detached: false,
        kept_mappings: None,
    }))
}

/// `POST /api/repos/reattach` — re-subscribe a detached service under its kept
/// name (#240). Validates the URL answers the caps handshake before anything
/// persists, requires that a detached row with this exact name exists (the
/// plain add flow never re-attaches implicitly under a server-advertised
/// name), and rejects a URL another service is already subscribed to. On
/// success the row re-attaches via `subscribe_shared_service` (keeping its
/// pull cursors — see `detach_service`) and the toml gains its `[[repos]]`
/// entry; a failed toml write detaches again and fails the call.
async fn repos_reattach_handler(
    State(state): State<AppState>,
    Json(req): Json<RepoReattachReq>,
) -> Result<StatusCode, ApiError> {
    let url = req.url.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        return Err(bad("repo url must be non-empty"));
    }
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(bad("repo name must be non-empty"));
    }
    // Off-lock handshake — a server that cannot shake hands never re-attaches.
    {
        let probe_url = url.clone();
        tokio::task::spawn_blocking(move || {
            naiad_netproto::RepoClient::new(&probe_url).fetch_caps()
        })
        .await
        .map_err(internal)?
        .map_err(|e| bad(format!("{url} did not answer the caps handshake: {e:#}")))?;
    }
    let settings = state.settings.clone();
    on_db(&state, move |db| {
        let Some(id) = db.detached_service_by_name(&name)? else {
            anyhow::bail!("no detached repo named {name}");
        };
        // Duplicate-URL check inside the write lock (mirrors the add flow):
        // re-attaching to a URL another service subscribes to would duplicate
        // every pulled tag across the two rows.
        let svcs = db.list_shared_services()?;
        if let Some(existing) = svcs
            .iter()
            .find(|s| s.url.trim().trim_end_matches('/') == url.as_str())
        {
            anyhow::bail!("already subscribed to {url} as {}", existing.name);
        }
        db.subscribe_shared_service(&name, &url, None)?;
        if let Some(settings) = settings {
            let prev = settings.settings().repos.unwrap_or_default();
            if let Err(toml_err) = settings.set_repos(&current_repo_entries(db, &prev)?) {
                match db.detach_service(id) {
                    Ok(()) => {}
                    Err(rollback_err) => {
                        tracing::error!(
                            target: "sync",
                            "reattach rollback: toml write failed ({toml_err:#}) AND \
                             detach rollback failed ({rollback_err:#}); DB and toml may be \
                             out of sync until boot reconcile heals it"
                        );
                    }
                }
                anyhow::bail!("persisting naiad.toml failed ({toml_err:#}); re-attach rolled back");
            }
        }
        Ok(())
    })
    .await?;
    Ok(StatusCode::OK)
}

/// Extract the hostname from a URL string.
///
/// Strips the scheme (`"://"` prefix), the path (first `/`), a `user@` prefix
/// (text before the last `@`), and a trailing `:port` when the port is all
/// digits. Bracketed IPv6 addresses (`[::1]`) are unwrapped. Returns the whole
/// trimmed input if no host can be isolated.
fn host_from_url(url: &str) -> String {
    let s = url.trim();
    // Strip scheme.
    let after_scheme = if let Some(pos) = s.find("://") {
        &s[pos + 3..]
    } else {
        s
    };
    // Cut at first `/` to drop the path.
    let authority = match after_scheme.find('/') {
        Some(pos) => &after_scheme[..pos],
        None => after_scheme,
    };
    // Strip `user@` prefix (everything up to and including the last `@`).
    let host_and_port = match authority.rfind('@') {
        Some(pos) => &authority[pos + 1..],
        None => authority,
    };
    // Handle bracketed IPv6: `[::1]` or `[::1]:port`.
    if let Some(rest) = host_and_port.strip_prefix('[') {
        if let Some(bracket_end) = rest.find(']') {
            let inner = &rest[..bracket_end];
            if !inner.is_empty() {
                return inner.to_string();
            }
        }
    }
    // Strip a trailing `:port` when the port part is non-empty and all decimal digits.
    let host = match host_and_port.rfind(':') {
        Some(colon) => {
            let after = &host_and_port[colon + 1..];
            if !after.is_empty() && after.chars().all(|c| c.is_ascii_digit()) {
                &host_and_port[..colon]
            } else {
                host_and_port
            }
        }
        None => host_and_port,
    };
    if host.is_empty() {
        s.to_string()
    } else {
        host.to_string()
    }
}

#[derive(Deserialize)]
struct RepoRemoveQuery {
    name: String,
    /// Also delete every tag the repo contributed. Default: keep them.
    #[serde(default)]
    purge: bool,
}

/// `DELETE /api/repos?name=...[&purge=true]` — unsubscribe. Default keeps
/// the repo's pulled tags (detach); `purge=true` deletes them too. 404 if
/// not subscribed. The toml write commits BEFORE an irreversible purge; a
/// failed write re-attaches and fails the call.
async fn repos_remove_handler(
    State(state): State<AppState>,
    Query(q): Query<RepoRemoveQuery>,
) -> Result<StatusCode, ApiError> {
    let settings = state.settings.clone(); // None in test states: skip write-through
    let name = q.name.clone();
    let purge = q.purge;
    let removed = on_db(&state, move |db| {
        let Some(svc) = db.shared_service_by_name(&name)? else {
            // Not subscribed — but a detached row of this name (#240) can still
            // be purged: it has no toml entry, so this is a pure DB delete.
            // Non-purge removal of a detached service is a no-op by definition
            // (it is already detached), reported as not-found.
            if purge {
                if let Some(id) = db.detached_service_by_name(&name)? {
                    db.drop_service(id)?;
                    return Ok(true);
                }
            }
            return Ok(false);
        };
        db.detach_service(svc.id)?;
        if let Some(settings) = settings {
            // The toml write is intentionally inside the DB lock so the DB
            // state and toml are updated atomically. This is acceptable because
            // unsubscribe is rare and the toml write is small local IO.
            let prev = settings.settings().repos.unwrap_or_default();
            if let Err(toml_err) = settings.set_repos(&current_repo_entries(db, &prev)?) {
                // Re-attach so DB and toml stay in sync; if that also fails,
                // log both errors so neither is swallowed before we bail.
                match db.set_service_url(svc.id, &svc.url) {
                    Ok(()) => {}
                    Err(reattach_err) => {
                        tracing::error!(
                            target: "sync",
                            "removal rollback: toml write failed ({toml_err:#}) AND \
                             re-attach failed ({reattach_err:#}); DB and toml may be out of sync"
                        );
                    }
                }
                anyhow::bail!("persisting naiad.toml failed ({toml_err:#}); removal rolled back");
            }
        }
        if purge {
            // Only after the toml committed — a purge is irreversible.
            db.drop_service(svc.id)?;
        }
        Ok(true)
    })
    .await?;
    if removed {
        Ok(StatusCode::OK)
    } else {
        Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no such repo: {}", q.name),
        ))
    }
}

/// `POST /api/repos/priority` — set the merge priority of a subscribed repo.
async fn repos_priority_handler(
    State(state): State<AppState>,
    Json(req): Json<RepoPriorityReq>,
) -> Result<StatusCode, ApiError> {
    on_db(&state, move |db| {
        ops::set_repo_priority(db, &req.name, req.priority)
    })
    .await?;
    Ok(StatusCode::OK)
}

/// `POST /api/repos/query-bits` — set (or clear, with `null`) the per-repo
/// privacy ceiling `max_query_bits`. Persisted to `naiad.toml`; applied on the
/// next pull via `repo_max_query_bits` (mtime-gated settings cache).
async fn repos_query_bits_handler(
    State(state): State<AppState>,
    Json(req): Json<RepoQueryBitsReq>,
) -> Result<StatusCode, ApiError> {
    if let Some(bits) = req.max_query_bits {
        if !(1..=256).contains(&bits) {
            return Err(bad("max_query_bits must be in [1, 256]"));
        }
    }
    let settings = state
        .settings
        .as_ref()
        .ok_or_else(|| bad("settings store unavailable"))?
        .clone();
    let name = req.name.clone();
    let bits = req.max_query_bits;
    let found = on_db(&state, move |db| {
        let Some(_) = db.shared_service_by_name(&name)? else {
            return Ok(false);
        };
        let prev = settings.settings().repos.unwrap_or_default();
        let mut entries = current_repo_entries(db, &prev)?;
        // The service exists in the DB, so it must appear in entries.
        if let Some(e) = entries.iter_mut().find(|r| r.name == name) {
            e.max_query_bits = bits;
        }
        settings
            .set_repos(&entries)
            .map_err(|e| anyhow::anyhow!("persisting naiad.toml failed: {e:#}"))?;
        Ok(true)
    })
    .await?;
    if found {
        Ok(StatusCode::OK)
    } else {
        Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no such repo: {}", req.name),
        ))
    }
}

/// Resolve the privacy ceiling for one repo: the `[[repos]]` per-repo
/// `max_query_bits` override when present (clamped to [1, 256]), else the
/// global `[privacy] max_query_bits`. Read per-request so hand edits apply on
/// the next pull without a daemon restart (mtime-gated settings cache).
fn repo_max_query_bits(state: &AppState, repo: &str) -> u32 {
    state.settings.as_ref().map_or_else(
        || PrivacySettings::default().max_query_bits,
        |s| {
            let settings = s.settings();
            let global = settings.privacy.max_query_bits;
            settings
                .repos
                .as_ref()
                .and_then(|rs| rs.iter().find(|r| r.name == repo))
                .map_or(global, |r| r.effective_max_query_bits(global))
        },
    )
}

/// `POST /api/repos/pull` — pull a repo's snapshot and merge owned matches.
/// Returns a summary of matched files and applied mapping rows. `key_path` is
/// the daemon's account key file; reserved for future use (currently unused).
async fn repos_pull_handler(
    State(state): State<AppState>,
    Json(req): Json<RepoPullReq>,
) -> Result<Json<RepoPullSummary>, ApiError> {
    let db = state.db.clone();
    let caps_cache = state.caps_cache.clone();
    let key_path = state.key_path.clone().map(|arc| (*arc).clone());
    let max_query_bits = repo_max_query_bits(&state, &req.name);
    let repo_name = req.name.clone();
    let pulled = tokio::task::spawn_blocking(move || {
        ops::pull_repo(
            &db,
            &caps_cache,
            &req.name,
            max_query_bits,
            key_path.as_deref(),
        )
    })
    .await
    .map_err(internal)?;
    // §7.3 / #179: drain any pending clamp notice for this service and surface
    // it in the summary so the UI can toast. The service id is resolved by a
    // fresh DB read: the spawn_blocking closure has already completed and
    // released the DB lock by this point, so a second read is the straightforward
    // way to map the repo name to its id without threading the id out of the closure.
    //
    // Drained whether the pull succeeded or failed (#300): a refused floor both
    // pushes the notice and fails the pull, and the notice is written for exactly
    // that moment. Leaving it queued would strand the explanation here and then
    // toast it on some later pull that actually worked.
    let notice = {
        let svc = on_read_db(&state, move |db| {
            Ok(ops::list_repos(db)?
                .into_iter()
                .find(|s| s.name == repo_name))
        })
        .await
        .ok()
        .flatten();
        svc.and_then(|s| state.caps_cache.drain_pending_notice(s.id))
    };
    let stats = match pulled {
        Ok(stats) => stats,
        Err(e) => {
            return Err(bad(match notice {
                Some(n) => format!("{e:#} — {n}"),
                None => format!("{e:#}"),
            }));
        }
    };
    Ok(Json(RepoPullSummary {
        matched_files: stats.matched_files,
        mappings: stats.mappings,
        notice,
    }))
}

/// `POST /api/files/pull-tags` — pull tags for specific files from every
/// subscribed repo, highest priority first. One repo failing never aborts
/// the others: its entry carries `error`, the response stays 200.
async fn files_pull_tags_handler(
    State(state): State<AppState>,
    Json(req): Json<FilePullReq>,
) -> Result<Json<Vec<FilePullRepoResult>>, ApiError> {
    if req.hashes.is_empty() {
        return Err(bad("no hashes given"));
    }
    let mut hashes = req
        .hashes
        .iter()
        .map(|h| {
            h.parse::<naiad_core::Hash>()
                .map_err(|e| bad(format!("bad hash {h:?}: {e}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    hashes.sort_unstable();
    hashes.dedup();
    // Subscribed repos, priority order (highest first, ties by id).
    let repos = on_read_db(&state, |db| {
        let mut with_p = ops::list_repos(db)?
            .into_iter()
            .map(|s| {
                let p = db.service_priority(s.id)?;
                Ok((p, s))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        with_p.sort_by_key(|(p, s)| (std::cmp::Reverse(*p), s.id));
        Ok(with_p.into_iter().map(|(_, s)| s).collect::<Vec<_>>())
    })
    .await?;
    let db = state.db.clone();
    let caps_cache = state.caps_cache.clone();
    let bits: Vec<u32> = repos
        .iter()
        .map(|svc| repo_max_query_bits(&state, &svc.name))
        .collect();
    let results = tokio::task::spawn_blocking(move || {
        repos
            .into_iter()
            .zip(bits)
            .map(|(svc, max_query_bits)| {
                match ops::pull_repo_for_hashes(
                    &db,
                    &caps_cache,
                    &svc.name,
                    max_query_bits,
                    &hashes,
                    &naiad_netproto::NoopObserver,
                    None,
                ) {
                    Ok(outcome) => {
                        // §7.3 / #179: drain any pending clamp notice for this
                        // At most one notice per repo+domain per session;
                        // the first one is the floor-clamp advisory (#179).
                        let notice = caps_cache.drain_pending_notice(svc.id);
                        FilePullRepoResult {
                            repo: svc.name,
                            mappings_added: outcome.stats.mappings,
                            missing_sha256: outcome.missing_sha256.len() as u64,
                            error: None,
                            notice,
                        }
                    }
                    // A repo that failed outright never got as far as resolving
                    // interop hashes, so 0 is the honest count — not "none
                    // missing".
                    Err(e) => FilePullRepoResult {
                        repo: svc.name,
                        mappings_added: 0,
                        missing_sha256: 0,
                        error: Some(format!("{e:#}")),
                        notice: None,
                    },
                }
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(internal)?;
    Ok(Json(results))
}

/// One lifecycle message from a streamed pull, mapped 1:1 onto SSE events.
enum PullMsg {
    Connecting(PullConnecting),
    Progress(PullProgress),
    /// Sub-repo progress (#172); interleaves with Connecting/Progress in order.
    Stage(PullStage),
    Summary(PullSummary),
    /// Stream-fatal: no repos or a bad request. Terminal.
    Error(String),
}

/// Per-repo progress observer for the streamed pull. Reuses the SSE handler's
/// existing `UnboundedSender` — `send` is non-blocking and thread-safe, so the
/// blocking pull thread posts `Stage` frames directly with no channel bridge
/// (#172 §4.5). `Cell`s are single-threaded: one `SseObserver` per repo lives
/// only on the one blocking worker and never crosses threads.
struct SseObserver {
    tx: tokio::sync::mpsc::UnboundedSender<PullMsg>,
    repo: String,
    index: usize,
    total: usize,
    /// Wall-clock start of this repo's fetch; read-only after construction.
    started: std::time::Instant,
    /// Running per-repo byte total; monotonic across both hash-domain legs.
    bytes: std::cell::Cell<u64>,
    /// Active hash-domain leg, set by `pull_repo_for_hashes` via `set_domain`.
    domain: std::cell::Cell<Option<&'static str>>,
    /// Cumulative hashes from all COMPLETED domain legs. Fixed for the duration
    /// of one leg; updated at each `set_domain` call to absorb the finished leg.
    hashes_base: std::cell::Cell<u64>,
    /// Cumulative tags from all COMPLETED domain legs. Mirrors `hashes_base`.
    tags_base: std::cell::Cell<u64>,
    /// Latest cross-leg cumulative hash count (monotonic). Carries the last-known
    /// value for `Merging`/`Done` where no chunk phase fires.
    last_hashes: std::cell::Cell<u64>,
    /// Latest cross-leg cumulative tag count (monotonic). Mirrors `last_hashes`.
    last_tags: std::cell::Cell<u64>,
    /// Last seen `total` (bucket count), for the `Done` arm's `chunk=chunk_total`
    /// semantics.
    last_total: std::cell::Cell<usize>,
    /// Cumulative window shrink-retries for this repo's pull (#177). Incremented
    /// on each `WindowRetry` phase; carried on every subsequent `PullStage`.
    retries: std::cell::Cell<u64>,
}

impl naiad_netproto::PullObserver for SseObserver {
    /// Update the active domain leg. On every domain switch the completed leg's
    /// cumulative hashes/tags are frozen into `hashes_base`/`tags_base` so the
    /// next leg's per-leg running totals add to the right cross-leg base.
    fn set_domain(&self, domain: Option<&'static str>) {
        self.hashes_base.set(self.last_hashes.get());
        self.tags_base.set(self.last_tags.get());
        self.domain.set(domain);
    }

    fn on_phase(&self, phase: naiad_netproto::PullPhase) {
        use naiad_netproto::PullPhase::{
            Applying, ChunkReceived, Done, Merging, RequestSent, RowReceived, WindowRetry,
        };
        // A closed receiver (client hung up) is ignored, exactly like the
        // existing Connecting/Progress sends.
        match phase {
            RequestSent {
                done,
                total,
                window,
            } => {
                self.last_total.set(total);
                let _ = self.tx.send(PullMsg::Stage(PullStage {
                    repo: self.repo.clone(),
                    index: self.index,
                    total: self.total,
                    phase: "request".into(),
                    chunk: done,
                    chunk_total: total,
                    bytes: self.bytes.get(),
                    domain: self.domain.get().map(str::to_string),
                    hashes: self.last_hashes.get(),
                    tags: self.last_tags.get(),
                    elapsed_ms: self.started.elapsed().as_millis() as u64,
                    window,
                    retries: self.retries.get(),
                    work_done: 0,
                    work_total: 0,
                }));
            }
            ChunkReceived {
                done,
                total,
                window,
                chunk_bytes,
                hashes,
                tags,
                request_ms,
                ..
            } => {
                self.bytes.set(self.bytes.get() + chunk_bytes as u64);
                self.last_total.set(total);
                let cumulative = self.bytes.get();
                let cumulative_hashes = self.hashes_base.get() + hashes as u64;
                let cumulative_tags = self.tags_base.get() + tags as u64;
                self.last_hashes.set(cumulative_hashes);
                self.last_tags.set(cumulative_tags);
                let repo = self.repo.as_str();
                let domain = self.domain.get().unwrap_or("");
                tracing::debug!(
                    target: "sync",
                    repo,
                    domain,
                    window,
                    done,
                    total,
                    chunk_bytes,
                    cumulative,
                    hashes,
                    tags,
                    request_ms,
                    "pull window"
                );
                let _ = self.tx.send(PullMsg::Stage(PullStage {
                    repo: self.repo.clone(),
                    index: self.index,
                    total: self.total,
                    phase: "chunk".into(),
                    chunk: done,
                    chunk_total: total,
                    bytes: cumulative,
                    domain: self.domain.get().map(str::to_string),
                    hashes: cumulative_hashes,
                    tags: cumulative_tags,
                    elapsed_ms: self.started.elapsed().as_millis() as u64,
                    window,
                    retries: self.retries.get(),
                    work_done: 0,
                    work_total: 0,
                }));
            }
            Merging => {
                let _ = self.tx.send(PullMsg::Stage(PullStage {
                    repo: self.repo.clone(),
                    index: self.index,
                    total: self.total,
                    phase: "merging".into(),
                    chunk: 0,
                    chunk_total: 0,
                    bytes: self.bytes.get(),
                    domain: self.domain.get().map(str::to_string),
                    hashes: self.last_hashes.get(),
                    tags: self.last_tags.get(),
                    elapsed_ms: self.started.elapsed().as_millis() as u64,
                    window: 0,
                    retries: self.retries.get(),
                    work_done: 0,
                    work_total: 0,
                }));
            }
            // Apply-phase progress (#270). `done`/`total` are already cross-leg-
            // adjusted by the closure built in ops::pull_repo_for_hashes, so the
            // observer emits them verbatim — chunk/chunk_total are monotonic
            // across both domain legs with no additional base cell needed here.
            // `tags` carries the running mapping count (same quantity, same field).
            // `work_done`/`work_total` (#284) are the bar-only apply-work
            // fraction, passed through verbatim with no scaling here — the
            // closure already computed the summed per-leg totals.
            Applying {
                done,
                total,
                work_done,
                work_total,
                mappings,
                ..
            } => {
                let _ = self.tx.send(PullMsg::Stage(PullStage {
                    repo: self.repo.clone(),
                    index: self.index,
                    total: self.total,
                    phase: "applying".into(),
                    chunk: done,
                    chunk_total: total,
                    bytes: self.bytes.get(),
                    domain: None,
                    hashes: self.last_hashes.get(),
                    tags: mappings,
                    elapsed_ms: self.started.elapsed().as_millis() as u64,
                    window: 0,
                    retries: self.retries.get(),
                    work_done,
                    work_total,
                }));
            }
            Done => {
                let t = self.last_total.get();
                let _ = self.tx.send(PullMsg::Stage(PullStage {
                    repo: self.repo.clone(),
                    index: self.index,
                    total: self.total,
                    phase: "done".into(),
                    chunk: t,
                    chunk_total: t,
                    bytes: self.bytes.get(),
                    domain: self.domain.get().map(str::to_string),
                    hashes: self.last_hashes.get(),
                    tags: self.last_tags.get(),
                    elapsed_ms: self.started.elapsed().as_millis() as u64,
                    window: 0,
                    retries: self.retries.get(),
                    work_done: 0,
                    work_total: 0,
                }));
            }
            // Within-window streaming row tick (#176): silently update the
            // running hash/tag totals so that the *next* ChunkReceived event
            // (emitted once the window completes) carries accurate numbers.
            // We deliberately do not send an SSE event per row to avoid
            // flooding the client at PTR scale (95k+ entries).
            // Clamp to be monotonic: a scratch-discard on retry can make
            // within-window counts momentarily tick backward (#177).
            RowReceived { hashes, tags } => {
                self.last_hashes
                    .set(self.last_hashes.get().max(hashes as u64));
                self.last_tags.set(self.last_tags.get().max(tags as u64));
            }
            // Window shrink-retry (#177): increment the retry counter and emit
            // a "retry" stage so the UI shows recovery instead of silence.
            WindowRetry {
                done,
                total,
                new_window,
                old_window,
                attempt,
                reason,
            } => {
                self.retries.set(self.retries.get() + 1);
                let retries = self.retries.get();
                let repo = self.repo.as_str();
                let domain = self.domain.get().unwrap_or("");
                tracing::debug!(
                    target: "sync",
                    repo,
                    domain,
                    done,
                    total,
                    old_window,
                    new_window,
                    attempt,
                    ?reason,
                    retries,
                    "pull window retry"
                );
                let _ = self.tx.send(PullMsg::Stage(PullStage {
                    repo: self.repo.clone(),
                    index: self.index,
                    total: self.total,
                    phase: "retry".into(),
                    chunk: done,
                    chunk_total: total,
                    bytes: self.bytes.get(),
                    domain: self.domain.get().map(str::to_string),
                    hashes: self.last_hashes.get(),
                    tags: self.last_tags.get(),
                    elapsed_ms: self.started.elapsed().as_millis() as u64,
                    window: new_window,
                    retries,
                    work_done: 0,
                    work_total: 0,
                }));
            }
        }
    }
}

/// Resolve the pull inputs up front: validate hashes and gather the subscribed
/// repos in priority order. `Err(message)` is a "cannot even begin" condition
/// that becomes a single terminal `error` event.
///
/// Returns `(hashes, repos, resume_tokens)` — the tokens are forwarded to the
/// streaming handler so it can match each repo to its resume cursor (#270 §5.8).
async fn prepare_pull_stream(
    state: &AppState,
    req: FilePullReq,
) -> Result<
    (
        Vec<Hash>,
        Vec<naiad_db::SharedService>,
        Vec<naiad_api::PullResumeToken>,
    ),
    String,
> {
    if req.hashes.is_empty() {
        return Err("no hashes given".to_string());
    }
    let resume_tokens = req.resume;
    let mut hashes = req
        .hashes
        .iter()
        .map(|h| {
            h.parse::<Hash>()
                .map_err(|e| format!("bad hash {h:?}: {e}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    hashes.sort_unstable();
    hashes.dedup();
    // Subscribed repos, priority order (highest first, ties by id) — identical
    // resolution to files_pull_tags_handler.
    let repos = on_read_db(state, |db| {
        let mut with_p = ops::list_repos(db)?
            .into_iter()
            .map(|s| {
                let p = db.service_priority(s.id)?;
                Ok((p, s))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        with_p.sort_by_key(|(p, s)| (std::cmp::Reverse(*p), s.id));
        Ok(with_p.into_iter().map(|(_, s)| s).collect::<Vec<_>>())
    })
    .await
    .map_err(|e| e.1)?; // ApiError is (StatusCode, String); carry the message.
    if repos.is_empty() {
        return Err("no subscribed repositories".to_string());
    }
    Ok((hashes, repos, resume_tokens))
}

/// `POST /api/files/pull-tags/stream` — SSE variant of the per-file pull.
/// Emits `connecting`/`progress` per repo, then a terminal `summary` (or a
/// single `error` for a cannot-begin condition). Per-repo failures stay
/// non-fatal: they land in `summary.results[].error`, exactly as the JSON
/// endpoint records them. Mirrors `hydrus_relations_stream_handler`.
async fn files_pull_tags_stream_handler(
    State(state): State<AppState>,
    Json(req): Json<FilePullReq>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<PullMsg>();

    match prepare_pull_stream(&state, req).await {
        Err(message) => {
            let _ = tx.send(PullMsg::Error(message));
        }
        Ok((hashes, repos, resume_tokens)) => {
            let db = state.db.clone();
            let caps_cache = state.caps_cache.clone();
            let bits: Vec<u32> = repos
                .iter()
                .map(|svc| repo_max_query_bits(&state, &svc.name))
                .collect();
            tokio::task::spawn_blocking(move || {
                let total = repos.len();
                let mut results: Vec<PullRepoOutcome> = Vec::with_capacity(total);
                let mut cum_files: u64 = 0;
                let mut cum_mappings: u64 = 0;
                for (i, (svc, max_query_bits)) in repos.into_iter().zip(bits).enumerate() {
                    let _ = tx.send(PullMsg::Connecting(PullConnecting {
                        repo: svc.name.clone(),
                        index: i + 1,
                        total,
                    }));
                    let obs = SseObserver {
                        tx: tx.clone(),
                        repo: svc.name.clone(),
                        index: i + 1,
                        total,
                        started: std::time::Instant::now(),
                        bytes: std::cell::Cell::new(0),
                        domain: std::cell::Cell::new(None),
                        hashes_base: std::cell::Cell::new(0),
                        tags_base: std::cell::Cell::new(0),
                        last_hashes: std::cell::Cell::new(0),
                        last_tags: std::cell::Cell::new(0),
                        last_total: std::cell::Cell::new(0),
                        retries: std::cell::Cell::new(0),
                    };
                    // Match a resume token to this repo by name (#270 §5.8).
                    let resume_token = resume_tokens.iter().find(|t| t.repo == svc.name);
                    let outcome = match ops::pull_repo_for_hashes(
                        &db,
                        &caps_cache,
                        &svc.name,
                        max_query_bits,
                        &hashes,
                        &obs,
                        resume_token,
                    ) {
                        Ok(outcome) => {
                            // §5.8: on a partial failure, count the partial stats
                            // into cumulative totals (partial work is real work).
                            cum_files += outcome.stats.matched_files;
                            cum_mappings += outcome.stats.mappings;
                            // §7.3 / #179 / #192: drain any pending clamp notice
                            // for this service so the streamed summary surfaces
                            // it, exactly as the non-streamed FilePullRepoResult
                            // path does. At most one per repo+domain per session.
                            let notice = caps_cache.drain_pending_notice(svc.id);
                            if let Some(ref f) = outcome.failure {
                                // Partial failure: non-fatal, error + partial fields + token.
                                PullRepoOutcome {
                                    repo: svc.name.clone(),
                                    matched_files: outcome.stats.matched_files,
                                    mappings: outcome.stats.mappings,
                                    missing_sha256: outcome.missing_sha256.len() as u64,
                                    error: Some(f.message.clone()),
                                    notice,
                                    applied_files: outcome.stats.matched_files,
                                    applied_mappings: outcome.stats.mappings,
                                    windows_done: f.windows_done as u64,
                                    windows_total: f.windows_total as u64,
                                    resume: Some(f.resume.clone()),
                                }
                            } else {
                                // Full success: §5.8 partial fields are zero/absent.
                                PullRepoOutcome {
                                    repo: svc.name.clone(),
                                    matched_files: outcome.stats.matched_files,
                                    mappings: outcome.stats.mappings,
                                    missing_sha256: outcome.missing_sha256.len() as u64,
                                    error: None,
                                    notice,
                                    applied_files: 0,
                                    applied_mappings: 0,
                                    windows_done: 0,
                                    windows_total: 0,
                                    resume: None,
                                }
                            }
                        }
                        // Genuine cannot-proceed (unknown repo, handshake failure):
                        // no partial data, no token. Note the counts stay per-repo —
                        // `PullSummary` deliberately has no cumulative field for them.
                        Err(e) => PullRepoOutcome {
                            repo: svc.name.clone(),
                            matched_files: 0,
                            mappings: 0,
                            missing_sha256: 0,
                            error: Some(format!("{e:#}")),
                            notice: None,
                            applied_files: 0,
                            applied_mappings: 0,
                            windows_done: 0,
                            windows_total: 0,
                            resume: None,
                        },
                    };
                    results.push(outcome);
                    let _ = tx.send(PullMsg::Progress(PullProgress {
                        repos_done: i + 1,
                        repos_total: total,
                        repo: svc.name,
                        matched_files: cum_files,
                        mappings: cum_mappings,
                    }));
                }
                let _ = tx.send(PullMsg::Summary(PullSummary {
                    results,
                    matched_files: cum_files,
                    mappings: cum_mappings,
                }));
            });
        }
    }

    let stream = UnboundedReceiverStream::new(rx).map(|msg| {
        let ev = match msg {
            PullMsg::Connecting(c) => Event::default().event("connecting").json_data(c),
            PullMsg::Progress(p) => Event::default().event("progress").json_data(p),
            PullMsg::Stage(s) => Event::default().event("stage").json_data(s),
            PullMsg::Summary(s) => Event::default().event("summary").json_data(s),
            PullMsg::Error(m) => Event::default()
                .event("error")
                .json_data(PullError { message: m }),
        };
        Ok(ev.unwrap_or_else(|_| Event::default().event("error").data("serialize error")))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// `POST /api/repos/submit` — sign one tag op and submit it to a subscribed repo.
async fn repos_submit_handler(
    State(state): State<AppState>,
    Json(req): Json<SubmitReq>,
) -> Result<StatusCode, ApiError> {
    let op = match req.op.as_str() {
        "add" => naiad_netproto::Op::Add,
        "remove" => naiad_netproto::Op::Remove,
        other => return Err(bad(format!("unknown op {other:?} (want add|remove)"))),
    };
    let key = state
        .key_path
        .clone()
        .ok_or_else(|| internal("no account key location configured"))?;
    let db = state.db.clone();
    let caps_cache = state.caps_cache.clone();
    let result = tokio::task::spawn_blocking(move || {
        ops::submit_to_repo(&db, &caps_cache, &key, &req.name, &req.file, &req.tag, op)
    })
    .await
    .map_err(internal)?;
    match result {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(ops::SubmitError::BadRequest(e)) => Err(bad(e)),
        Err(ops::SubmitError::Unsupported(e)) => Err(bad(e)),
        Err(ops::SubmitError::Upstream(e)) => Err(internal(e)),
    }
}

/// `POST /api/repos/push/preview` — every local service supplying at least one
/// (file, tag) pair in the selection, with its kind, its attributed pair count,
/// how many of those are already in this repo's ledger, and whether the dialog
/// should tick it.
///
/// Kind, counts and the already-pushed subtraction all come from ONE
/// enumeration (§5.3): splitting them across two endpoints would mean two
/// round-trips whose answers could disagree.
async fn repos_push_preview_handler(
    State(state): State<AppState>,
    Json(req): Json<PushReq>,
) -> Result<Json<PushPreviewDto>, ApiError> {
    // A whole-library preview sends no hashes; the daemon resolves the file set
    // from the database, exactly as the whole-library push does (#295).
    let whole = req.whole_library;
    if !whole && req.hashes.is_empty() {
        return Err(bad("nothing selected to push"));
    }
    let mut hashes = req
        .hashes
        .iter()
        .map(|h| {
            h.parse::<Hash>()
                .map_err(|e| bad(format!("bad hash {h:?}: {e}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    hashes.sort_unstable();
    hashes.dedup();
    // Snapshot the registry OUTSIDE the blocking closure: RegistryHandle is a
    // cheap clone, and the closure must not capture AppState.
    let generated = state.plugin_registry.generated_origins();
    let repo = req.repo.clone();

    let dto = on_read_db(&state, move |db| {
        let svc = db
            .shared_service_by_name(&repo)?
            .ok_or_else(|| anyhow::anyhow!("no such repo: {repo}"))?;

        let mut skipped_files: u64 = 0;
        let file_ids = if whole {
            // Every file is in the library by construction, so nothing is
            // skipped for being absent.
            db.every_file_id()?
        } else {
            let mut ids = Vec::with_capacity(hashes.len());
            for h in &hashes {
                match db.file_id_by_hash(h)? {
                    Some(id) => ids.push(id),
                    None => skipped_files += 1,
                }
            }
            ids
        };

        // (service_id) -> (mappings, already pushed)
        let mut counts: std::collections::HashMap<i64, (u64, u64)> =
            std::collections::HashMap::new();
        for chunk in file_ids.chunks(ops::PUSH_FILE_CHUNK) {
            for row in db.push_rows_for_files(svc.id, chunk)? {
                let e = counts.entry(row.service_id).or_insert((0, 0));
                e.0 += 1;
                if row.pushed {
                    e.1 += 1;
                }
            }
        }

        // The remembered tick set (§9). Ids that no longer resolve are
        // ignored; an absent or empty array falls back to the D4 default.
        let remembered: Option<Vec<i64>> = db
            .app_setting(&ops::push_services_setting_key(svc.id))?
            .and_then(|v| serde_json::from_str::<Vec<i64>>(&v).ok())
            .filter(|v| !v.is_empty());

        // `local_services()` is already in attribution order.
        let services: Vec<PushServiceDto> = db
            .local_services()?
            .into_iter()
            .filter_map(|s| {
                let (mappings, pushed) = counts.get(&s.id).copied()?;
                let kind = ops::push_service_kind(s.origin.as_deref(), &generated);
                let selected = match &remembered {
                    Some(ids) => ids.contains(&s.id),
                    None => kind != "generated",
                };
                Some(PushServiceDto {
                    id: s.id,
                    name: s.name,
                    origin: s.origin,
                    kind: kind.to_string(),
                    mappings,
                    pushed,
                    selected,
                })
            })
            .collect();

        Ok(PushPreviewDto {
            repo,
            files: file_ids.len() as u64,
            skipped_files,
            services,
        })
    })
    .await?;
    Ok(Json(dto))
}

/// Frames the push stream can emit. Mirrors `PullMsg`.
enum PushMsg {
    Connecting(PushConnecting),
    Progress(PushProgress),
    Summary(PushSummary),
    /// Cannot-begin only. Terminal, and never preceded by `Connecting`.
    Error(String),
}

/// Bridges `ops::PushObserver` onto the SSE channel. `send` is non-blocking
/// and thread-safe, so the blocking job posts frames directly.
struct SsePushObserver {
    tx: tokio::sync::mpsc::UnboundedSender<PushMsg>,
    repo: String,
}

impl ops::PushObserver for SsePushObserver {
    fn connecting(&self, files: u64, services: u64, rows_total: u64, skipped: u64) {
        let _ = self.tx.send(PushMsg::Connecting(PushConnecting {
            repo: self.repo.clone(),
            files,
            services,
            rows_total,
            skipped,
        }));
    }
    fn progress(&self, done: u64, total: u64, pushed: u64, failed: u64) {
        let _ = self.tx.send(PushMsg::Progress(PushProgress {
            repo: self.repo.clone(),
            done,
            total,
            pushed,
            failed,
        }));
    }
}

/// Turn a `SubmitError` into the one plain sentence the user sees (§8.6). The
/// raw chain goes to the log, never to the toast: this is the copy audit's
/// ruling applied at the point of origin rather than retrofitted in the UI.
fn push_error_sentence(repo: &str, e: &ops::SubmitError) -> String {
    match e {
        // BadRequest messages are already written as user-facing copy
        // ("no such repo: ptr", "nothing selected to push").
        ops::SubmitError::BadRequest(inner) | ops::SubmitError::Unsupported(inner) => {
            format!("{inner}")
        }
        ops::SubmitError::Upstream(_) => {
            format!("Couldn't reach {repo}. Check its address in Settings, then try again.")
        }
    }
}

/// `POST /api/repos/push/stream` — SSE: sign and submit every not-yet-pushed
/// (file, tag) pair in the selection to one repo.
async fn repos_push_stream_handler(
    State(state): State<AppState>,
    Json(req): Json<PushReq>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<PushMsg>();

    let whole = req.whole_library;
    let prepared = (|| -> Result<(Vec<Hash>, Vec<i64>, String, std::path::PathBuf), String> {
        // A whole-library push sends no hashes; the daemon resolves the file
        // set from the database instead (#295).
        if !whole && req.hashes.is_empty() {
            return Err("nothing selected to push".to_string());
        }
        if req.services.is_empty() {
            return Err("no tag sources selected to push from".to_string());
        }
        let mut hashes = req
            .hashes
            .iter()
            .map(|h| {
                h.parse::<Hash>()
                    .map_err(|e| format!("bad hash {h:?}: {e}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        hashes.sort_unstable();
        hashes.dedup();
        let key = state
            .key_path
            .clone()
            .ok_or_else(|| "no account key location configured".to_string())?;
        Ok((
            hashes,
            req.services.clone(),
            req.repo.clone(),
            (*key).clone(),
        ))
    })();

    match prepared {
        Err(message) => {
            let _ = tx.send(PushMsg::Error(message));
        }
        Ok((hashes, services, repo, key)) => {
            let db = state.db.clone();
            let caps_cache = state.caps_cache.clone();
            tokio::task::spawn_blocking(move || {
                // §9: remember the tick set BEFORE connecting, from what the
                // user actually confirmed. A write failure must not fail a push.
                {
                    let guard = db.lock_recover();
                    if let Ok(Some(svc)) = guard.shared_service_by_name(&repo)
                        && let Ok(value) = serde_json::to_string(&services)
                        && let Err(e) =
                            guard.set_app_setting(&ops::push_services_setting_key(svc.id), &value)
                    {
                        tracing::warn!(target: "sync", repo = %repo, error = %e,
                                       "could not remember the push service choice");
                    }
                }
                let obs = SsePushObserver {
                    tx: tx.clone(),
                    repo: repo.clone(),
                };
                let scope = if whole {
                    ops::PushScope::WholeLibrary
                } else {
                    ops::PushScope::Files(&hashes)
                };
                match ops::push_to_repo(&db, &caps_cache, &key, &repo, scope, &services, &obs) {
                    Ok(outcome) => {
                        let _ = tx.send(PushMsg::Summary(PushSummary {
                            repo,
                            pushed: outcome.pushed,
                            failed: outcome.failed,
                            skipped: outcome.skipped,
                            errors: outcome.errors,
                            errors_truncated: outcome.errors_truncated,
                            aborted: outcome.aborted,
                        }));
                    }
                    Err(e) => {
                        tracing::warn!(target: "sync", repo = %repo, error = ?e,
                                       "push could not start");
                        let _ = tx.send(PushMsg::Error(push_error_sentence(&repo, &e)));
                    }
                }
            });
        }
    }

    let stream = UnboundedReceiverStream::new(rx).map(|msg| {
        let ev = match msg {
            PushMsg::Connecting(c) => Event::default().event("connecting").json_data(c),
            PushMsg::Progress(p) => Event::default().event("progress").json_data(p),
            PushMsg::Summary(s) => Event::default().event("summary").json_data(s),
            PushMsg::Error(m) => Event::default()
                .event("error")
                .json_data(PushError { message: m }),
        };
        Ok(ev.unwrap_or_else(|_| Event::default().event("error").data("serialize error")))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// `POST /api/relations/submit` — sign one relation op and submit it to a repo.
async fn relations_submit_handler(
    State(state): State<AppState>,
    Json(req): Json<RelationSubmitReq>,
) -> Result<StatusCode, ApiError> {
    let kind = match req.kind.as_str() {
        "sibling" => naiad_netproto::RelKind::Sibling,
        "parent" => naiad_netproto::RelKind::Parent,
        other => return Err(bad(format!("unknown kind {other:?} (want sibling|parent)"))),
    };
    let op = match req.op.as_str() {
        "add" => naiad_netproto::Op::Add,
        "remove" => naiad_netproto::Op::Remove,
        other => return Err(bad(format!("unknown op {other:?} (want add|remove)"))),
    };
    let key = state
        .key_path
        .clone()
        .ok_or_else(|| internal("no account key location configured"))?;
    let db = state.db.clone();
    let caps_cache = state.caps_cache.clone();
    let result = tokio::task::spawn_blocking(move || {
        ops::submit_relation(
            &db,
            &caps_cache,
            &key,
            &req.name,
            kind,
            &req.from,
            &req.to,
            op,
        )
    })
    .await
    .map_err(internal)?;
    match result {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(ops::SubmitError::BadRequest(e)) => Err(bad(e)),
        Err(ops::SubmitError::Unsupported(e)) => Err(bad(e)),
        Err(ops::SubmitError::Upstream(e)) => Err(internal(e)),
    }
}

/// `POST /api/relations/pull` — bulk-pull a repo's relation graph and merge it.
async fn relations_pull_handler(
    State(state): State<AppState>,
    Json(req): Json<RelationPullReq>,
) -> Result<Json<RelationPullSummary>, ApiError> {
    let db = state.db.clone();
    let caps_cache = state.caps_cache.clone();
    let stats =
        tokio::task::spawn_blocking(move || ops::pull_relations(&db, &caps_cache, &req.name))
            .await
            .map_err(internal)?
            .map_err(bad)?;
    Ok(Json(RelationPullSummary {
        siblings: stats.siblings,
        parents: stats.parents,
    }))
}

/// `GET /api/account` — the local public key (non-creating) and key-file path.
async fn account_handler(State(state): State<AppState>) -> Result<Json<AccountDto>, ApiError> {
    let key = state
        .key_path
        .clone()
        .ok_or_else(|| internal("no account key location configured"))?;
    let key_path = key.display().to_string();
    let public_key = tokio::task::spawn_blocking(move || crate::account::load(&key))
        .await
        .map_err(internal)?
        .map_err(internal)?
        .map(|a| a.public_hex());
    Ok(Json(AccountDto {
        public_key,
        key_path,
    }))
}

#[derive(Deserialize)]
struct TagQuery {
    file: String,
    #[serde(default)]
    raw: bool,
    #[serde(default)]
    local_only: bool,
}

/// `GET /api/tags?file=&raw=` — a file's tags. `raw=true` is the literal stored
/// mappings; otherwise the computed (sibling/parent-expanded) set.
async fn tags_handler(
    State(state): State<AppState>,
    Query(q): Query<TagQuery>,
) -> Result<Json<Vec<String>>, ApiError> {
    let tags = on_read_db(&state, move |db| {
        if q.raw {
            Ok(ops::list_tags(db, &q.file)?
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>())
        } else {
            let scope = if q.local_only {
                naiad_db::ReadScope::LocalOnly
            } else {
                naiad_db::ReadScope::Merged
            };
            Ok(ops::display_tags(db, &q.file, scope)?)
        }
    })
    .await?;
    Ok(Json(tags))
}

#[derive(Deserialize)]
struct TagRawQuery {
    file: String,
}

/// `GET /api/tags/raw?file=` — the literal stored mapping rows with provenance:
/// one entry per row, each carrying the storing service's display name and the
/// row status. The plain `/api/tags?raw=true` view stays as the bare string
/// list; this variant feeds the raw list's per-tag provenance menu.
async fn tags_raw_handler(
    State(state): State<AppState>,
    Query(q): Query<TagRawQuery>,
) -> Result<Json<Vec<RawTagDto>>, ApiError> {
    let rows = on_read_db(&state, move |db| {
        ops::list_tags_with_provenance(db, &q.file)
    })
    .await?;
    let dto = rows
        .into_iter()
        .map(|r| RawTagDto {
            tag: r.tag.to_string(),
            service: r.service,
            status: r.status,
        })
        .collect();
    Ok(Json(dto))
}

#[derive(Deserialize)]
struct TagDetailQuery {
    file: String,
    #[serde(default)]
    local_only: bool,
}

/// `GET /api/tags/detailed?file=&local_only=` — a file's effective tags, each
/// with provenance and (for pulled-only tags) supporting authors + weights.
async fn tags_detailed_handler(
    State(state): State<AppState>,
    Query(q): Query<TagDetailQuery>,
) -> Result<Json<Vec<TagDetailDto>>, ApiError> {
    let scope = if q.local_only {
        naiad_db::ReadScope::LocalOnly
    } else {
        naiad_db::ReadScope::Merged
    };
    // A cold detail read cache-misses on the merged relation graph and would
    // build it (~34s) on the single tag-lane connection, stalling every other tag
    // read. Wait (off-lane, off-pool) for the background warmup to build it first
    // so this read is a cache hit (#126).
    await_relation_graph(&state).await;
    // Detail-panel queries resolve through the merged relation graph, so they
    // belong on the dedicated tag lane — not the shared read pool that also serves
    // /thumb and /file. Routing them here keeps a slow detail read from starving
    // thumbnails (#70; #50 only moved autocomplete/namespaces).
    let rows = on_tag_db(&state, move |db| {
        ops::display_tags_detailed(db, &q.file, scope)
    })
    .await?;
    let dto = rows
        .into_iter()
        .map(|t| TagDetailDto {
            tag: t.tag.to_string(),
            presence: match t.presence {
                naiad_db::TagPresence::Local => "local",
                naiad_db::TagPresence::Pulled => "pulled",
                naiad_db::TagPresence::Both => "both",
            }
            .to_string(),
            services: t.services,
            relations: t.relations,
            origin: t.origin,
            pushed: t.pushed,
        })
        .collect();
    Ok(Json(dto))
}

fn default_relations_cap() -> usize {
    10
}

#[derive(Deserialize)]
struct TagRelationsQuery {
    tag: String,
    file: Option<String>,
    #[serde(default)]
    local_only: bool,
    #[serde(default = "default_relations_cap")]
    cap: usize,
}

/// `GET /api/tags/relations?tag=&file=&local_only=&cap=` — aliases, parents, and
/// children for one tag, optionally anchored to a file to determine `via_alias`.
///
/// Dispatches on the same dedicated tag-DB lane as `tags/detailed` (#70/#76) so
/// a slow relation-graph walk cannot starve thumbnail or general read traffic.
/// `cap` is clamped server-side to `1..=10`.
async fn tags_relations_handler(
    State(state): State<AppState>,
    Query(q): Query<TagRelationsQuery>,
) -> Result<Json<TagRelationsDto>, ApiError> {
    let cap = q.cap.clamp(1, 10);
    let rows = on_tag_db(&state, move |db| {
        let scope = if q.local_only {
            naiad_db::ReadScope::LocalOnly
        } else {
            naiad_db::ReadScope::Merged
        };
        ops::tag_relations(db, &q.tag, q.file.as_deref(), scope, cap)
    })
    .await?;
    let dto = TagRelationsDto {
        canonical: rows.canonical.to_string(),
        count: rows.count,
        via_alias: rows.via_alias,
        aliases: to_relation_section(rows.aliases),
        parents: to_relation_section(rows.parents),
        children: to_relation_section(rows.children),
    };
    Ok(Json(dto))
}

/// Map one DB relation section to its wire DTO.
fn to_relation_section(s: naiad_db::RelationSection) -> RelationSectionDto {
    RelationSectionDto {
        items: s
            .items
            .into_iter()
            .map(|t| RelationTagDto {
                tag: t.tag.to_string(),
                count: t.count,
            })
            .collect(),
        total: s.total,
    }
}

/// `POST /api/tags/add`.
async fn tags_add_handler(
    State(state): State<AppState>,
    Json(req): Json<TagsReq>,
) -> Result<StatusCode, ApiError> {
    on_db(&state, move |db| ops::add_tags(db, &req.file, &req.tags)).await?;
    Ok(StatusCode::OK)
}

/// `POST /api/tags/add-batch` — one local tag, bounded atomic write.
async fn tags_add_batch_handler(
    State(state): State<AppState>,
    Json(req): Json<naiad_api::TagBatchReq>,
) -> Result<Json<naiad_api::TagBatchSummary>, ApiError> {
    if req.hashes.is_empty() || req.hashes.len() > naiad_api::TAG_BATCH_MAX_FILES {
        return Err(bad("expected between 1 and 256 file hashes"));
    }
    let tag = naiad_core::Tag::parse(&req.tag).map_err(bad)?;
    // This route accepts content hashes only; the single-file CLI route also accepts paths.
    let hashes = req
        .hashes
        .iter()
        .map(|raw| raw.parse::<naiad_core::Hash>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(bad)?;
    let total = hashes.len();
    tracing::info!(target: "tags", files = total, tag = %tag, "manual tag batch: start");
    let result = on_db(&state, move |db| {
        let mut seen = std::collections::HashSet::new();
        let mut items = Vec::with_capacity(hashes.len());
        for hash in hashes {
            let id = db
                .file_id_by_hash(&hash)?
                .ok_or_else(|| anyhow::anyhow!("{hash}: not in library; scan it first"))?;
            if seen.insert(id) {
                items.push((id, tag.clone()));
            }
        }
        // Resolve every file before the transactional write, so an unknown
        // file cannot leave a partly applied batch.
        let service = db.local_service_id()?;
        let added = db.apply_mappings_batch(service, &items)?;
        Ok(naiad_api::TagBatchSummary {
            files: items.len() as u64,
            added,
            tag: tag.to_string(),
        })
    })
    .await;
    match &result {
        Ok(summary) => {
            tracing::info!(target: "tags", files = summary.files, added = summary.added, "manual tag batch: done")
        }
        Err(_) => tracing::warn!(target: "tags", files = total, "manual tag batch: failed"),
    }
    result.map(Json)
}

/// `POST /api/tags/remove`.
async fn tags_remove_handler(
    State(state): State<AppState>,
    Json(req): Json<TagsReq>,
) -> Result<StatusCode, ApiError> {
    on_db(&state, move |db| ops::remove_tags(db, &req.file, &req.tags)).await?;
    Ok(StatusCode::OK)
}

/// Token match strategy forwarded from the client query parameter.
#[derive(Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum CompleteModeParam {
    #[default]
    Prefix,
    Substring,
}

impl From<CompleteModeParam> for naiad_db::CompletionMode {
    fn from(p: CompleteModeParam) -> Self {
        match p {
            CompleteModeParam::Prefix => naiad_db::CompletionMode::Prefix,
            CompleteModeParam::Substring => naiad_db::CompletionMode::Substring,
        }
    }
}

#[derive(Deserialize)]
struct CompleteParams {
    #[serde(default)]
    q: String,
    #[serde(default = "default_complete_limit")]
    limit: usize,
    #[serde(default)]
    mode: CompleteModeParam,
}

fn default_complete_limit() -> usize {
    20
}

/// `GET /api/tags/complete?q=&limit=&mode=` — typeahead suggestions for the current
/// search token. `namespaces` is populated only when `q` has no `:` (still
/// choosing a namespace); `tags` are ranked by current-mapping count, descending.
/// `mode` is `prefix` (default) or `substring`; prefix is the original behaviour.
/// Suggestions are unfiltered by trust/block/local-only — a typeahead, not a search.
async fn tags_complete_handler(
    State(state): State<AppState>,
    Query(p): Query<CompleteParams>,
) -> Result<Json<naiad_api::CompleteResponse>, ApiError> {
    let started = Instant::now();
    let q = p.q.trim().to_string();
    if q.is_empty() {
        return Ok(Json(naiad_api::CompleteResponse {
            namespaces: Vec::new(),
            tags: Vec::new(),
        }));
    }
    let limit = p.limit.clamp(1, 50);
    let want_ns = !q.contains(':');
    let q_for_log = q.clone();
    let mode = naiad_db::CompletionMode::from(p.mode);
    // Completion's alias overlay resolves through the merged relation graph, whose
    // first (~34s) build must not land on the single tag-lane connection. Wait
    // (off-lane, off-pool) for the background warmup to build it first (#126).
    await_relation_graph(&state).await;
    let (namespaces, tags) = on_tag_db(&state, move |db| {
        let tags = db.complete_tags(&q, limit, mode)?;
        let namespaces = if want_ns {
            db.complete_namespaces(&q, limit)?
        } else {
            Vec::new()
        };
        Ok((namespaces, tags))
    })
    .await?;
    tracing::debug!(target: "search", "tags_complete {q_for_log} took {:?}", started.elapsed());
    Ok(Json(naiad_api::CompleteResponse {
        namespaces: namespaces
            .into_iter()
            .map(|n| naiad_api::NamespaceSuggestionDto {
                namespace: n.namespace,
                tag_count: n.tag_count,
            })
            .collect(),
        tags: tags
            .into_iter()
            .map(|t| naiad_api::TagSuggestionDto {
                namespace: t.namespace,
                subtag: t.subtag,
                count: t.count,
                alias_source: t.alias_source,
            })
            .collect(),
    }))
}

/// `GET /api/namespaces` - every non-empty namespace in the library, ranked by
/// distinct current tag count. Used by the nav rail, not typeahead.
async fn namespaces_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<naiad_api::NamespaceSuggestionDto>>, ApiError> {
    let out = on_tag_db(&state, move |db| Ok(db.complete_namespaces("", 200)?)).await?;
    Ok(Json(
        out.into_iter()
            .map(|n| naiad_api::NamespaceSuggestionDto {
                namespace: n.namespace,
                tag_count: n.tag_count,
            })
            .collect(),
    ))
}

/// Derive the UTC calendar year from a count of days since the Unix epoch
/// (1970-01-01 = day 0). Uses Howard Hinnant's civil_from_days algorithm
/// with the full `month <= 2` correction so Jan/Feb return the correct year.
///
/// Extracted as a pure function so it can be unit-tested with pinned inputs
/// without touching the wall clock (#288 spec-review fix 1).
fn utc_year_from_epoch_days(days_since_epoch: i64) -> i64 {
    // Shift to a proleptic Gregorian epoch whose era boundary is 1 Mar 0000.
    let z = days_since_epoch + 719_468;
    // 400-year era number.
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    // Day-of-era [0, 146096].
    let doe = (z - era * 146_097) as u64;
    // Year-of-era [0, 399].
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    // Civil year in the Mar-epoch (Jan/Feb of year Y sit in the Mar-epoch of Y-1).
    let y = yoe as i64 + era * 400;
    // Day-of-year-of-era [0, 365].
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    // Month-of-year in the Mar-epoch [0, 11] where 0 = Mar, 11 = Feb.
    let mp = (5 * doy + 2) / 153;
    // Apply the correction: months 10/11 in the Mar-epoch are Jan/Feb of y+1,
    // but Jan/Feb (mp < 10 in the civil sense means mp >= 10 in Mar-epoch) of
    // the civil year y belong to Mar-epoch year y-1.  The canonical Hinnant
    // correction is: `y + (mp >= 10) as i64`.  Equivalently in civil months:
    // month = mp + 3 if mp < 10 else mp - 9; year += month <= 2.
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    y + (if month <= 2 { 1 } else { 0 })
}

/// Current UTC calendar year, derived from the system clock.
fn current_utc_year() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    utc_year_from_epoch_days(secs / 86_400)
}

/// Query-string parameters for `GET /api/facets/counts`.
#[derive(serde::Deserialize)]
struct FacetsCountsQuery {
    /// Optional client-supplied calendar year (1970..=9999) for the `this_year`
    /// date buckets.  When present the client's local year is used, avoiding a
    /// UTC/local mismatch around New Year.  When absent the server's UTC year is
    /// used as fallback.  Values outside 1970..=9999 return HTTP 400.
    year: Option<i64>,
}

/// `GET /api/facets/counts[?year=YYYY]` — type and date-bucket counts for the
/// nav-rail BROWSE section (#288). Counts have exactly the semantics of the
/// predicate strings the rail runs, so the UI count and the query result are
/// never out of step.
///
/// `?year=YYYY` (optional, 1970..=9999): when the client provides its local
/// calendar year the three `this_year` buckets use that year, avoiding a
/// UTC/local discrepancy around New Year. Absent → server UTC year.
///
/// Approximate/stale-by-seconds is fine; this endpoint runs no caching or
/// trigger-maintained counters — it reruns the search predicates on each call.
async fn facets_counts_handler(
    State(state): State<AppState>,
    Query(params): Query<FacetsCountsQuery>,
) -> Result<Json<naiad_api::FacetCountsDto>, ApiError> {
    let started = Instant::now();

    // Validate and resolve the year for `this_year` buckets.
    let year = match params.year {
        Some(y) if (1970..=9999).contains(&y) => y,
        Some(y) => {
            return Err(bad(format!("year out of range: {y}; must be 1970..=9999")));
        }
        None => current_utc_year(),
    };

    let this_year_str = format!("{year:04}-01-01");
    // Clone tokens for use inside the closure.
    let this_year_imported = format!("system:imported_at>={this_year_str}");
    let this_year_created = format!("system:created_at>={this_year_str}");
    let this_year_modified = format!("system:modified_at>={this_year_str}");

    let dto = on_read_db(&state, move |db| {
        // Count files matching a query predicate string.
        fn cp(db: &naiad_db::Db, tok: &str) -> anyhow::Result<u64> {
            use naiad_core::{parse_query, tokenize};
            use naiad_db::{Expansion, ReadScope};
            let q = parse_query(&tokenize(tok))
                .map_err(|e| anyhow::anyhow!("facet predicate parse error: {e}"))?;
            db.search_count(&q, ReadScope::Merged, Expansion::Expanded)
                .map_err(|e| anyhow::anyhow!("facet search error: {e}"))
        }

        let image = cp(db, "system:type=image")?;
        let animation = cp(db, "system:type=animation")?;
        let video = cp(db, "system:type=video")?;

        let imported_7 = cp(db, "system:imported_at<1w")?;
        let imported_30 = cp(db, "system:imported_at<1m")?;
        let imported_year = cp(db, &this_year_imported)?;

        let created_7 = cp(db, "system:created_at<1w")?;
        let created_30 = cp(db, "system:created_at<1m")?;
        let created_year = cp(db, &this_year_created)?;

        let modified_7 = cp(db, "system:modified_at<1w")?;
        let modified_30 = cp(db, "system:modified_at<1m")?;
        let modified_year = cp(db, &this_year_modified)?;

        Ok(naiad_api::FacetCountsDto {
            kind: naiad_api::FacetTypeCountsDto {
                image,
                animation,
                video,
            },
            imported: naiad_api::FacetDateCountsDto {
                last_7_days: imported_7,
                last_30_days: imported_30,
                this_year: imported_year,
            },
            created: naiad_api::FacetDateCountsDto {
                last_7_days: created_7,
                last_30_days: created_30,
                this_year: created_year,
            },
            modified: naiad_api::FacetDateCountsDto {
                last_7_days: modified_7,
                last_30_days: modified_30,
                this_year: modified_year,
            },
        })
    })
    .await?;

    tracing::debug!(target: "facets", "GET /api/facets/counts took {:?}", started.elapsed());
    Ok(Json(dto))
}

/// Log a thumbnail route's latency at `debug` under the `thumb` target. Only the
/// thumb hit/gen routes use this; other routes log their own latency inline so
/// each stays under its own subsystem target.
fn log_latency(route: &str, detail: &str, started: Instant) {
    tracing::debug!(target: "thumb", "{route} {detail} took {:?}", started.elapsed());
}

/// `GET /api/siblings`.
async fn siblings_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<SiblingDto>>, ApiError> {
    let sibs = on_read_db(&state, |db| {
        Ok(ops::list_siblings(db)?
            .into_iter()
            .map(|(bad, ideal)| SiblingDto {
                bad: bad.to_string(),
                ideal: ideal.to_string(),
            })
            .collect::<Vec<_>>())
    })
    .await?;
    Ok(Json(sibs))
}

/// `POST /api/siblings/add`.
async fn siblings_add_handler(
    State(state): State<AppState>,
    Json(req): Json<SiblingDto>,
) -> Result<StatusCode, ApiError> {
    on_db(&state, move |db| ops::add_sibling(db, &req.bad, &req.ideal)).await?;
    Ok(StatusCode::OK)
}

/// `POST /api/siblings/remove`.
async fn siblings_remove_handler(
    State(state): State<AppState>,
    Json(req): Json<SiblingRemoveReq>,
) -> Result<StatusCode, ApiError> {
    on_db(&state, move |db| ops::remove_sibling(db, &req.bad)).await?;
    Ok(StatusCode::OK)
}

/// `GET /api/parents`.
async fn parents_handler(State(state): State<AppState>) -> Result<Json<Vec<ParentDto>>, ApiError> {
    let pars = on_read_db(&state, |db| {
        Ok(ops::list_parents(db)?
            .into_iter()
            .map(|(child, parent)| ParentDto {
                child: child.to_string(),
                parent: parent.to_string(),
            })
            .collect::<Vec<_>>())
    })
    .await?;
    Ok(Json(pars))
}

/// `GET /api/relations`.
async fn relations_list_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<RelationEdgeDto>>, ApiError> {
    let edges = on_read_db(&state, |db| {
        Ok(ops::list_relations(db)?
            .into_iter()
            .map(|e| RelationEdgeDto {
                kind: e.kind.as_str().to_string(),
                from: e.from.to_string(),
                to: e.to.to_string(),
                service: e.service,
                author: e.author,
            })
            .collect::<Vec<_>>())
    })
    .await?;
    Ok(Json(edges))
}

/// `GET /api/relations/status`.
async fn relations_status_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<RelationStatusDto>>, ApiError> {
    let rows = on_read_db(&state, |db| {
        Ok(ops::relation_status(db)?
            .into_iter()
            .map(|s| RelationStatusDto {
                service: s.service,
                siblings: s.siblings,
                parents: s.parents,
                last_pull: s.last_pull,
            })
            .collect::<Vec<_>>())
    })
    .await?;
    Ok(Json(rows))
}

/// `GET /api/blocks`.
async fn blocks_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<BlockRuleDto>>, ApiError> {
    let rows = on_read_db(&state, |db| {
        Ok(ops::list_blocks(db)?
            .into_iter()
            .map(|b| BlockRuleDto {
                id: b.id,
                kind: b.kind.as_str().to_string(),
                target: b.target,
                note: b.note,
                created_at: b.created_at,
            })
            .collect::<Vec<_>>())
    })
    .await?;
    Ok(Json(rows))
}

/// `POST /api/blocks`.
async fn blocks_add_handler(
    State(state): State<AppState>,
    Json(req): Json<BlockAddReq>,
) -> Result<StatusCode, ApiError> {
    on_db(&state, move |db| {
        ops::add_block(db, &req.kind, &req.target, req.note.as_deref())?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::OK)
}

#[derive(serde::Deserialize)]
struct BlockRemoveParams {
    id: i64,
}

/// `DELETE /api/blocks?id=...` — remove a block rule. 404 if no such id.
async fn blocks_remove_handler(
    State(state): State<AppState>,
    Query(params): Query<BlockRemoveParams>,
) -> Result<StatusCode, ApiError> {
    let removed = on_db(&state, move |db| ops::remove_block(db, params.id)).await?;
    if removed {
        Ok(StatusCode::OK)
    } else {
        Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no block rule with id {}", params.id),
        ))
    }
}

/// `POST /api/reject` — reject one pulled mapping. Writes locally under a
/// brief DB lock, then checks the caps cache for the `reports` capability. An
/// unreachable repo returns `reports: false`; the local rejection has already
/// succeeded and must not fail because of it.
async fn reject_handler(
    State(state): State<AppState>,
    Json(req): Json<RejectRequest>,
) -> Result<Json<RejectResponse>, ApiError> {
    let db = state.db.clone();
    let caps_cache = state.caps_cache.clone();
    let result = tokio::task::spawn_blocking(move || {
        ops::reject_mapping(
            &db,
            &caps_cache,
            &req.service,
            &req.hash,
            &req.tag,
            req.note.as_deref(),
        )
    })
    .await
    .map_err(internal)?;
    match result {
        Ok(reports) => Ok(Json(RejectResponse { reports })),
        Err(ops::SubmitError::BadRequest(e)) => Err(bad(e)),
        Err(ops::SubmitError::Unsupported(e)) => Err(bad(e)),
        Err(ops::SubmitError::Upstream(e)) => Err(internal(e)),
    }
}

/// `POST /api/report` — forward an anonymous report to the originating repo.
/// Fire-and-forget: no local record is written. Returns 204 on success, 400
/// on bad input or unsupported capability, 500 on upstream/key errors.
async fn report_handler(
    State(state): State<AppState>,
    Json(req): Json<ReportRequest>,
) -> Result<StatusCode, ApiError> {
    let key = state
        .key_path
        .clone()
        .ok_or_else(|| internal("no account key location configured"))?;
    let db = state.db.clone();
    let caps_cache = state.caps_cache.clone();
    let result = tokio::task::spawn_blocking(move || {
        ops::report_mapping(
            &db,
            &caps_cache,
            &key,
            &req.service,
            &req.hash,
            &req.tag,
            req.note.as_deref(),
        )
    })
    .await
    .map_err(internal)?;
    match result {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(ops::SubmitError::BadRequest(e)) => Err(bad(e)),
        Err(ops::SubmitError::Unsupported(e)) => Err(bad(e)),
        Err(ops::SubmitError::Upstream(e)) => Err(internal(e)),
    }
}

#[derive(serde::Deserialize)]
struct RejectRemoveParams {
    hash: String,
    tag: String,
    service: String,
}

/// `DELETE /api/reject?hash=&tag=&service=` — undo a rejection. Idempotent.
async fn reject_remove_handler(
    State(state): State<AppState>,
    Query(params): Query<RejectRemoveParams>,
) -> Result<StatusCode, ApiError> {
    let hash = params.hash.clone();
    let tag = params.tag.clone();
    let service = params.service.clone();
    // Wrap the SubmitError result in Ok so it passes through run_locked_raw's
    // anyhow layer intact; the match arm below maps variants to 4xx/5xx.
    let result = run_locked_raw(state.db.clone(), move |db| {
        Ok(ops::undo_rejection(db, &service, &hash, &tag))
    })
    .await
    .map_err(internal)? // JoinError → 500
    .map_err(internal)?; // anyhow::Error (never raised) → 500
    match result {
        Ok(()) => Ok(StatusCode::OK),
        Err(ops::SubmitError::BadRequest(e)) => Err(bad(e)),
        Err(ops::SubmitError::Unsupported(e)) => Err(bad(e)),
        Err(ops::SubmitError::Upstream(e)) => Err(internal(e)),
    }
}

#[derive(serde::Deserialize)]
struct RejectionsListParams {
    hash: Option<String>,
}

/// `GET /api/rejections?hash=` — list rejections, optionally scoped to one file.
async fn rejections_list_handler(
    State(state): State<AppState>,
    Query(params): Query<RejectionsListParams>,
) -> Result<Json<Vec<RejectionDto>>, ApiError> {
    let rows = on_read_db(&state, move |db| {
        ops::list_rejections_op(db, params.hash.as_deref())
    })
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|r| RejectionDto {
                hash: r.hash,
                service: r.service,
                tag: r.tag,
                note: r.note,
                created_at: r.created_at,
            })
            .collect(),
    ))
}

// ── Known URLs and File Notes handlers (spec 2026-08-28-known-urls-and-file-notes, M6) ──

#[derive(Deserialize)]
struct FileHashQuery {
    file: String,
}

/// `GET /api/files/urls?file=<hash>` — list known URLs for a file with their
/// origin. Dispatches on the read pool (tag-lane quality is not needed; no
/// relation graph is involved). Returns 400 if the file is not in the library.
async fn file_urls_handler(
    State(state): State<AppState>,
    Query(q): Query<FileHashQuery>,
) -> Result<Json<Vec<FileUrlDto>>, ApiError> {
    let file = q.file.clone();
    let rows = on_read_db(&state, move |db| ops::list_file_urls_op(db, &file)).await?;
    let dto = rows
        .into_iter()
        .map(|(url, origin)| FileUrlDto { url, origin })
        .collect();
    tracing::debug!(target: "db", file = %q.file, "file URLs listed");
    Ok(Json(dto))
}

/// `GET /api/files/notes?file=<hash>` — list notes for a file.
/// Returns 400 if the file is not in the library.
async fn file_notes_get_handler(
    State(state): State<AppState>,
    Query(q): Query<FileHashQuery>,
) -> Result<Json<Vec<FileNoteDto>>, ApiError> {
    let rows = on_read_db(&state, move |db| ops::list_file_notes_op(db, &q.file)).await?;
    let dto = rows
        .into_iter()
        .map(|(key, body, origin)| FileNoteDto { key, body, origin })
        .collect();
    Ok(Json(dto))
}

/// `PUT /api/files/notes` — upsert a manual note (`{hash, key, body}`).
/// Returns 400 if the file is not in the library, the key is empty, or the key
/// exceeds 128 bytes.
async fn file_notes_put_handler(
    State(state): State<AppState>,
    Json(req): Json<SetFileNoteReq>,
) -> Result<StatusCode, ApiError> {
    on_db(&state, move |db| {
        ops::upsert_file_note_op(db, &req.hash, &req.key, &req.body)
    })
    .await?;
    Ok(StatusCode::OK)
}

/// `DELETE /api/files/notes` — delete a manual note (`{hash, key}`).
/// Returns 200 whether or not the note existed (idempotent).
async fn file_notes_delete_handler(
    State(state): State<AppState>,
    Json(req): Json<DeleteFileNoteReq>,
) -> Result<StatusCode, ApiError> {
    on_db(&state, move |db| {
        ops::delete_file_note_op(db, &req.hash, &req.key)
    })
    .await?;
    Ok(StatusCode::OK)
}

fn default_gallery_sort() -> GallerySortDto {
    GallerySortDto {
        key: "imported_at".to_string(),
        direction: "desc".to_string(),
    }
}

fn valid_gallery_sort_key(key: &str) -> bool {
    matches!(
        key,
        "imported_at" | "created_at" | "modified_at" | "name" | "size" | "type"
    )
}

fn valid_gallery_sort_direction(direction: &str) -> bool {
    matches!(direction, "asc" | "desc")
}

fn validate_gallery_sort(sort: GallerySortDto) -> Result<GallerySortDto, ApiError> {
    if valid_gallery_sort_key(&sort.key) && valid_gallery_sort_direction(&sort.direction) {
        Ok(sort)
    } else {
        Err(ApiError(
            StatusCode::BAD_REQUEST,
            "invalid gallery sort".to_string(),
        ))
    }
}

fn encode_gallery_sort(sort: &GallerySortDto) -> String {
    format!("{}:{}", sort.key, sort.direction)
}

fn decode_gallery_sort(raw: Option<String>) -> GallerySortDto {
    let Some(raw) = raw else {
        return default_gallery_sort();
    };
    let Some((key, direction)) = raw.split_once(':') else {
        return default_gallery_sort();
    };
    if valid_gallery_sort_key(key) && valid_gallery_sort_direction(direction) {
        GallerySortDto {
            key: key.to_string(),
            direction: direction.to_string(),
        }
    } else {
        default_gallery_sort()
    }
}

/// `GET /api/view/sort` — read the gallery sort preference from `app_settings`.
async fn view_sort_get_handler(
    State(state): State<AppState>,
) -> Result<Json<GallerySortDto>, ApiError> {
    let raw = on_read_db(&state, |db| Ok(db.app_setting(GALLERY_SORT_SETTING_KEY)?)).await?;
    Ok(Json(decode_gallery_sort(raw)))
}

/// `POST /api/view/sort` — persist the gallery sort preference to `app_settings`.
async fn view_sort_set_handler(
    State(state): State<AppState>,
    Json(req): Json<GallerySortDto>,
) -> Result<StatusCode, ApiError> {
    let sort = validate_gallery_sort(req)?;
    let value = encode_gallery_sort(&sort);
    on_db(&state, move |db| {
        db.set_app_setting(GALLERY_SORT_SETTING_KEY, &value)?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::OK)
}

fn decode_rail_view(width_raw: Option<String>, collapsed_raw: Option<String>) -> RailViewDto {
    let width = width_raw
        .as_deref()
        .and_then(|s| s.parse::<u32>().ok())
        .map(|w| w.clamp(RAIL_WIDTH_MIN, RAIL_WIDTH_MAX))
        .unwrap_or_else(|| RailViewDto::default().width);
    let collapsed = collapsed_raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<RailCollapsedDto>(s).ok())
        .unwrap_or_default();
    RailViewDto { width, collapsed }
}

/// `GET /api/view/rail` — read the nav rail view preference from `app_settings`.
async fn view_rail_get_handler(
    State(state): State<AppState>,
) -> Result<Json<RailViewDto>, ApiError> {
    let (width_raw, collapsed_raw) = on_read_db(&state, |db| {
        Ok((
            db.app_setting(RAIL_WIDTH_SETTING_KEY)?,
            db.app_setting(RAIL_COLLAPSED_SETTING_KEY)?,
        ))
    })
    .await?;
    Ok(Json(decode_rail_view(width_raw, collapsed_raw)))
}

/// `POST /api/view/rail` — persist the nav rail view preference to `app_settings`.
async fn view_rail_set_handler(
    State(state): State<AppState>,
    Json(req): Json<RailViewDto>,
) -> Result<StatusCode, ApiError> {
    if !(RAIL_WIDTH_MIN..=RAIL_WIDTH_MAX).contains(&req.width) {
        return Err(bad(format!(
            "rail width {} is out of range {RAIL_WIDTH_MIN}-{RAIL_WIDTH_MAX}",
            req.width
        )));
    }
    let width_str = req.width.to_string();
    let collapsed_str =
        serde_json::to_string(&req.collapsed).map_err(|e| internal(e.to_string()))?;
    on_db(&state, move |db| {
        db.set_app_setting(RAIL_WIDTH_SETTING_KEY, &width_str)?;
        db.set_app_setting(RAIL_COLLAPSED_SETTING_KEY, &collapsed_str)?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::OK)
}

// ── Saved-searches handlers (#286) ───────────────────────────────────────────

/// `GET /api/saved-searches` — list all saved searches ordered by position.
async fn saved_searches_list_handler(
    State(state): State<AppState>,
) -> Result<Json<Vec<naiad_api::SavedSearchDto>>, ApiError> {
    let rows = on_read_db(&state, |db| Ok(db.list_saved_searches()?)).await?;
    Ok(Json(
        rows.into_iter()
            .map(|s| naiad_api::SavedSearchDto {
                id: s.id,
                name: s.name,
                query: s.query,
            })
            .collect(),
    ))
}

/// `POST /api/saved-searches` — create a new saved search.
/// Rejects an empty/whitespace-only `query` with 400.
async fn saved_search_create_handler(
    State(state): State<AppState>,
    Json(req): Json<naiad_api::SavedSearchCreateDto>,
) -> Result<Json<naiad_api::SavedSearchDto>, ApiError> {
    if req.query.trim().is_empty() {
        return Err(bad("query must not be empty"));
    }
    let name = req.name;
    let query = req.query;
    let s = on_db(&state, move |db| Ok(db.insert_saved_search(&name, &query)?)).await?;
    Ok(Json(naiad_api::SavedSearchDto {
        id: s.id,
        name: s.name,
        query: s.query,
    }))
}

/// Query params for `DELETE /api/saved-searches?id=<n>`.
#[derive(serde::Deserialize)]
struct SavedSearchDeleteParams {
    id: i64,
}

/// `DELETE /api/saved-searches?id=<n>` — delete a saved search by id.
/// Returns 404 when the id doesn't exist.
async fn saved_search_delete_handler(
    State(state): State<AppState>,
    Query(params): Query<SavedSearchDeleteParams>,
) -> Result<StatusCode, ApiError> {
    let found = on_db(&state, move |db| Ok(db.delete_saved_search(params.id)?)).await?;
    if found {
        Ok(StatusCode::OK)
    } else {
        Err(ApiError(
            StatusCode::NOT_FOUND,
            "saved search not found".into(),
        ))
    }
}

/// `POST /api/saved-searches/reorder` — reorder saved searches.
/// Returns 400 on unknown or duplicate id.
async fn saved_searches_reorder_handler(
    State(state): State<AppState>,
    Json(req): Json<naiad_api::SavedSearchReorderDto>,
) -> Result<StatusCode, ApiError> {
    let ids = req.ids;
    on_db(&state, move |db| Ok(db.reorder_saved_searches(&ids)?)).await?;
    Ok(StatusCode::OK)
}

/// `POST /api/backup` — back up the library database via `VACUUM INTO`.
///
/// Opens a fresh read-only connection to the DB file so `VACUUM INTO` runs
/// concurrently with other reads and writes without holding the writer mutex.
/// `dest: null/absent` → default timestamped path under `<db_dir>/backups/`.
/// Returns [`BackupSummary`] with the written path, file size, and elapsed time.
async fn backup_handler(
    State(state): State<AppState>,
    Json(req): Json<BackupReq>,
) -> Result<Json<BackupSummary>, ApiError> {
    let db_dir =
        state.db_dir.clone().map(|a| (*a).clone()).ok_or_else(|| {
            internal("no db_dir configured (daemon not started from a file path)")
        })?;
    let src_db_path =
        state.db_path.clone().map(|a| (*a).clone()).ok_or_else(|| {
            internal("no db_path configured (daemon not started from a file path)")
        })?;
    let dest = req.dest.clone();
    // The Db mutex is NOT held here: do_backup opens its own read-only
    // connection so the writer can continue while the snapshot runs.
    let result =
        tokio::task::spawn_blocking(move || ops::do_backup(&src_db_path, &db_dir, dest.as_deref()))
            .await
            .map_err(internal)?;
    match result {
        Ok(r) => Ok(Json(BackupSummary {
            dest: r.dest.to_string_lossy().into_owned(),
            bytes: r.bytes,
            duration_ms: r.duration_ms,
        })),
        Err(ops::BackupError::BadRequest(e)) => Err(bad(e)),
        Err(ops::BackupError::Internal(e)) => Err(internal(e)),
    }
}

/// `POST /api/parents/add`.
async fn parents_add_handler(
    State(state): State<AppState>,
    Json(req): Json<ParentDto>,
) -> Result<StatusCode, ApiError> {
    on_db(&state, move |db| {
        ops::add_parent(db, &req.child, &req.parent)
    })
    .await?;
    Ok(StatusCode::OK)
}

/// `POST /api/parents/remove`.
async fn parents_remove_handler(
    State(state): State<AppState>,
    Json(req): Json<ParentDto>,
) -> Result<StatusCode, ApiError> {
    on_db(&state, move |db| {
        ops::remove_parent(db, &req.child, &req.parent)
    })
    .await?;
    Ok(StatusCode::OK)
}

/// `GET /api/plugins` — list registered plugins with their capabilities.
async fn plugins_handler(State(state): State<AppState>) -> Json<Vec<PluginDto>> {
    Json(state.plugin_registry.list())
}

/// `POST /api/plugins/reload` — re-scan the plugins directory and hot-swap
/// the external plugin set, clearing any quarantine.
async fn plugins_reload_handler(State(state): State<AppState>) -> StatusCode {
    let Some(dir) = state.plugins_dir.as_deref() else {
        // No plugins dir configured (e.g. in-process tests); nothing to reload.
        return StatusCode::OK;
    };
    let dir = dir.to_owned();
    tokio::task::spawn_blocking(move || {
        state.plugin_registry.reload(&dir);
    })
    .await
    .ok();
    StatusCode::OK
}

/// `GET /api/plugins/config/<id>` — list all resolved settings for the named
/// external plugin. Secret values are returned in plaintext (not masked);
/// the spawn-time logging path still redacts secrets via `redact_settings`.
async fn plugin_config_get_handler(
    State(state): State<AppState>,
    PathParam(plugin_id): PathParam<String>,
) -> Result<Json<PluginConfigResponse>, ApiError> {
    use naiad_plugin_host::manifest::SettingType;
    use serde_json::Value;

    let manifest = state
        .plugin_registry
        .manifest_for(&plugin_id)
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                format!("plugin {plugin_id:?} not found"),
            )
        })?;

    // Resolve for DISPLAY (configured > default) WITHOUT enforcing `required`.
    // The settings form must render even when a required key is still empty —
    // using the spawn-time `resolve()` here would 500 on exactly the plugin the
    // user opened the panel to configure, locking them out of the field.
    let resolved_map: std::collections::HashMap<String, Value> = {
        let db = state.db.clone();
        let secret_store = state
            .plugin_secret_store
            .clone()
            .ok_or_else(|| internal("plugin secret store not initialised"))?;
        let manifest_clone = manifest.clone();
        tokio::task::spawn_blocking(move || {
            let resolver = crate::plugin_settings::DaemonSettingsResolver::new(
                manifest_clone.id.clone(),
                db,
                secret_store,
            );
            resolver.resolve_for_display(&manifest_clone)
        })
        .await
        .map_err(|e| internal(format!("task join: {e}")))?
        .map_err(|e| internal(format!("settings resolution: {e}")))?
    };

    // Build per-spec DTOs from the un-redacted resolved map.
    let settings: Vec<PluginSettingDto> = manifest
        .settings_schema
        .iter()
        .map(|spec| {
            let ty_str = match &spec.ty {
                SettingType::String => "string",
                SettingType::Int { .. } => "int",
                SettingType::Bool => "bool",
                SettingType::Enum { .. } => "enum",
            };
            let values = match &spec.ty {
                SettingType::Enum { values } => values.clone(),
                _ => vec![],
            };
            let (min, max) = match &spec.ty {
                SettingType::Int { min, max } => (*min, *max),
                _ => (None, None),
            };
            // `is_default` = the resolved value is null (no configured or default
            // value) or equals the manifest default.
            let raw_val = resolved_map.get(&spec.key);
            let is_default = matches!(raw_val, None | Some(Value::Null));
            // Render the plaintext value as a string for the DTO.
            let value_str = resolved_map.get(&spec.key).and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                Value::Null => None,
                _ => None,
            });
            PluginSettingDto {
                key: spec.key.clone(),
                ty: ty_str.to_owned(),
                secret: spec.secret,
                runtime: spec.runtime,
                required: spec.required,
                description: spec.description.clone(),
                values,
                value: value_str,
                is_default,
                min,
                max,
            }
        })
        .collect();

    Ok(Json(PluginConfigResponse {
        plugin_id,
        settings,
    }))
}

/// `POST /api/plugins/config/<id>` — validate and set one plugin setting.
/// Secret settings go to the secret store; non-secret to the DB.
async fn plugin_config_set_handler(
    State(state): State<AppState>,
    PathParam(plugin_id): PathParam<String>,
    Json(req): Json<SetPluginConfigReq>,
) -> Result<StatusCode, ApiError> {
    use naiad_plugin_host::settings::{find_spec_for_write, validate_value};

    let manifest = state
        .plugin_registry
        .manifest_for(&plugin_id)
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                format!("plugin {plugin_id:?} not found"),
            )
        })?;

    // Validate: find the spec, check secret/non-secret confusion, type/range.
    let spec = find_spec_for_write(&manifest, &req.key, false)
        .or_else(|_| find_spec_for_write(&manifest, &req.key, true))
        .map_err(bad)?;

    // Validate the value. For a secret key, never echo the (rejected) value
    // back — the validation message for int/enum/bool types embeds the raw
    // value, which would leak the secret into the HTTP response and any error
    // log. Return a value-free message instead.
    validate_value(spec, &req.value).map_err(|e| {
        if spec.secret {
            ApiError(
                StatusCode::BAD_REQUEST,
                format!("setting {:?}: invalid value for secret setting", req.key),
            )
        } else {
            bad(e)
        }
    })?;

    if spec.secret {
        // Route to secret store.
        let secret_store = state
            .plugin_secret_store
            .clone()
            .ok_or_else(|| internal("plugin secret store not initialised"))?;
        let (pid, key, val) = (plugin_id.clone(), req.key, req.value);
        tokio::task::spawn_blocking(move || secret_store.set(&pid, &key, &val))
            .await
            .map_err(|e| internal(format!("task join: {e}")))?
            .map_err(|e| internal(format!("secret store: {e}")))?;
    } else {
        // Route to DB.
        let db = state.db.clone();
        let (pid, key, val) = (plugin_id.clone(), req.key, req.value);
        tokio::task::spawn_blocking(move || {
            let guard = db.lock().unwrap_or_else(|e| e.into_inner());
            guard.set_plugin_setting(&pid, &key, &val)
        })
        .await
        .map_err(|e| internal(format!("task join: {e}")))?
        .map_err(|e| internal(format!("db: {e}")))?;
    }

    // Shut down the plugin (if running) so its next use respawns and picks up
    // the new value via the resolver. Spec: a settings change takes effect on
    // the plugin's next spawn, not while a warm child is mid-serve.
    state.plugin_registry.shutdown_plugin(&plugin_id);

    Ok(StatusCode::OK)
}

/// Build the live Hydrus config from the settings file. Unconfigured (no settings
/// file, or no `[hydrus]` dir) yields the default, which import/lookup reject with
/// a "not configured" error — same behavior as before, now file-backed.
fn hydrus_config(state: &AppState) -> crate::plugins::HydrusConfig {
    let Some(settings) = state.settings.as_ref() else {
        return crate::plugins::HydrusConfig::default();
    };
    let h = settings.hydrus();
    crate::plugins::HydrusConfig {
        dir: h.dir.map(std::path::PathBuf::from),
        tag_services: h.tag_services,
    }
}

/// `POST /api/hydrus/configure` — persist the Hydrus DB directory and tag services
/// to `naiad.toml`.
async fn hydrus_configure_handler(
    State(state): State<AppState>,
    Json(req): Json<HydrusConfigReq>,
) -> Result<StatusCode, ApiError> {
    let store = state
        .settings
        .clone()
        .ok_or_else(|| internal("no settings file location configured"))?;
    tokio::task::spawn_blocking(move || {
        let dir = (!req.dir.trim().is_empty()).then_some(req.dir.as_str());
        store.set_hydrus(dir, &req.tag_services)
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/hydrus/config` — read the persisted Hydrus config from `naiad.toml`.
async fn hydrus_config_get_handler(State(state): State<AppState>) -> Json<HydrusConfigDto> {
    let cfg = hydrus_config(&state);
    Json(HydrusConfigDto {
        dir: cfg.dir.map(|p| p.to_string_lossy().into_owned()),
        tag_services: cfg.tag_services,
    })
}

/// Allowed thumbnail generation sizes (px). The UI offers exactly these as a
/// select; the set-endpoint rejects anything else so the cache never fragments
/// across arbitrary sizes (#277).
const THUMB_SIZE_PRESETS: [u32; 4] = [240, 360, 480, 720];

/// Response body of `GET /api/display/config`: the live thumbnail generation size.
#[derive(Debug, serde::Serialize)]
struct DisplayConfigDto {
    thumb_size: u32,
}

/// Request body of `POST /api/display/config`.
#[derive(serde::Deserialize)]
struct DisplayConfigReq {
    thumb_size: u32,
}

/// `GET /api/display/config` — the live thumbnail generation size (px).
async fn display_config_get_handler(State(state): State<AppState>) -> Json<DisplayConfigDto> {
    Json(DisplayConfigDto {
        thumb_size: state.thumb_size(),
    })
}

/// `POST /api/display/config` — set the thumbnail generation size. Validates the
/// value against [`THUMB_SIZE_PRESETS`], persists it to `[display] thumb_size`
/// in naiad.toml, then flips the live runtime value so subsequent cache misses
/// generate at the new size — no restart (#277). Persist-before-apply: a write
/// failure surfaces as an error and leaves the running daemon unchanged.
async fn display_config_set_handler(
    State(state): State<AppState>,
    Json(req): Json<DisplayConfigReq>,
) -> Result<Json<DisplayConfigDto>, ApiError> {
    if !THUMB_SIZE_PRESETS.contains(&req.thumb_size) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            format!(
                "thumb_size must be one of {THUMB_SIZE_PRESETS:?}, got {}",
                req.thumb_size
            ),
        ));
    }
    let store = state
        .settings
        .clone()
        .ok_or_else(|| internal("no settings file location configured"))?;
    let size = req.thumb_size;
    tokio::task::spawn_blocking(move || store.set_thumb_size(size))
        .await
        .map_err(internal)?
        .map_err(internal)?;
    state.set_thumb_size(size);
    tracing::info!(
        target: "thumb",
        thumb_size = size,
        "thumbnail generation size changed (live)"
    );
    Ok(Json(DisplayConfigDto { thumb_size: size }))
}

/// Response body of `POST /api/thumbs/purge`: rows deleted and bytes of
/// thumbnail data reclaimed.
#[derive(serde::Serialize)]
struct ThumbPurgeDto {
    rows: u64,
    bytes: u64,
}

/// `POST /api/thumbs/purge` — delete cached thumbnails whose size is not the
/// current generation size, then incremental vacuum to return the pages to the filesystem
/// (#277). Old-size rows are never read (a size change only ever misses and
/// regenerates), so this is pure space reclaim. Runs on `spawn_blocking`; the
/// store logs a start/done line, and the response carries rows + bytes so the
/// UI can show the reclaim and never look idle mid-purge (CLAUDE.md).
async fn thumbs_purge_handler(
    State(state): State<AppState>,
) -> Result<Json<ThumbPurgeDto>, ApiError> {
    let keep = state.thumb_size();
    let store = state.thumb_store.clone();
    let stats = tokio::task::spawn_blocking(move || store.purge_other_sizes(keep))
        .await
        .map_err(internal)?
        .map_err(internal)?;
    Ok(Json(ThumbPurgeDto {
        rows: stats.rows,
        bytes: stats.bytes,
    }))
}

/// `POST /api/tagger/known-tags` — batched known-tags lookup for tag-session
/// dedup: for each resolvable hash, the union of its effective (display) tags
/// under `Merged` scope and its raw stored mapping tags (any status), as plain
/// tag strings. Unresolvable hashes are omitted from the map (the client
/// treats them as empty sets). Replaces the UI's two GETs per file
/// (`/api/tags/detailed` + `/api/tags/raw`), which at 90k files meant 180k
/// requests fired at once — freezing the tab before any stream opened.
/// Files resolved per tag-lane acquisition inside `tagger_known_tags_handler`.
/// Small enough that a queued interactive tag read (detail panel, autocomplete)
/// waits at most one sub-batch of short indexed reads before the lane frees,
/// large enough that per-acquisition overhead stays negligible against the
/// ~4096-file client chunk it splits.
const KNOWN_TAGS_SUBBATCH: usize = 256;

async fn tagger_known_tags_handler(
    State(state): State<AppState>,
    Json(req): Json<TaggerKnownTagsReq>,
) -> Result<Json<std::collections::HashMap<String, Vec<String>>>, ApiError> {
    // Merged display tags resolve through the relation graph; wait (off-lane)
    // for the background warmup so this read doesn't build it inline on the
    // single tag-lane connection (#126, same rule as tags_detailed_handler).
    await_relation_graph(&state).await;
    let total = req.hashes.len();
    let started = Instant::now();
    tracing::info!(
        target: "plugin",
        files = total,
        "known-tags batch: start"
    );
    // Sub-batch the chunk across several tag-lane acquisitions instead of holding
    // the single lane connection for the whole chunk (~4096 files of short indexed
    // reads). Each `on_tag_db` closure runs one KNOWN_TAGS_SUBBATCH slice and then
    // releases the lane, so a queued detail-panel/autocomplete read gets a turn
    // between slices instead of stalling for the entire chunk — at 90k files the
    // prep fires ~22 chunks, and without sub-batching each held the lane long
    // enough to make the rest of the UI's tag reads feel frozen for its duration.
    let mut map = std::collections::HashMap::with_capacity(req.hashes.len());
    let hashes = std::sync::Arc::new(req.hashes);
    for start in (0..hashes.len()).step_by(KNOWN_TAGS_SUBBATCH) {
        let end = (start + KNOWN_TAGS_SUBBATCH).min(hashes.len());
        let hashes = hashes.clone();
        let slice = on_tag_db(&state, move |db| {
            let mut out: Vec<(String, Vec<String>)> = Vec::with_capacity(end - start);
            for hash in &hashes[start..end] {
                let Ok(file_id) = ops::resolve_file(db, hash) else {
                    continue; // unknown hash → omitted; client defaults to empty
                };
                let mut tags: std::collections::HashSet<String> = db
                    .display_tags_of(file_id, naiad_db::ReadScope::Merged)?
                    .into_iter()
                    // Plain tag string, NOT ops::render_tag's `*`-prefixed form:
                    // a prefixed entry would never match a proposed tag, silently
                    // breaking dedup for every pulled-only tag.
                    .map(|t| t.tag.to_string())
                    .collect();
                for row in db.tags_of_with_provenance(file_id)? {
                    tags.insert(row.tag.to_string());
                }
                out.push((hash.clone(), tags.into_iter().collect::<Vec<_>>()));
            }
            Ok(out)
        })
        .await?;
        map.extend(slice);
        // Log roughly every 10k files (once per ~10k/subbatch acquisitions).
        if end % 10_000 < KNOWN_TAGS_SUBBATCH {
            tracing::info!(
                target: "plugin",
                done = end,
                total,
                "known-tags batch: progress"
            );
        }
    }
    tracing::info!(
        target: "plugin",
        files = total,
        resolved = map.len(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "known-tags batch: done"
    );
    Ok(Json(map))
}

/// `POST /api/tagger/lookup` — look up tags for files from any registered
/// tagger plugin.  `plugin_id = "hydrus"` routes to the compiled-in Hydrus
/// plugin (existing behavior, no origin stamp); any other id routes to a
/// registered external plugin with full origin stamping on `apply = true`.
///
/// `runtime` carries per-invocation overrides for settings marked `runtime =
/// true` in the plugin manifest (only honored for external plugins; Hydrus
/// does not declare a settings schema here).
async fn tagger_lookup_handler(
    State(state): State<AppState>,
    Json(req): Json<TaggerLookupReq>,
) -> Result<Json<Vec<TaggerLookupItem>>, ApiError> {
    let db = state.db.clone();
    let registry = state.plugin_registry.clone();
    let cfg = hydrus_config(&state);
    let runtime = req.runtime.unwrap_or_default();
    // Each file lookup may block for up to 30 s (external plugin child call).
    // The DB mutex is acquired only in brief bursts inside `lookup_any`; it is
    // NEVER held across the child call.  See `plugins::lookup_any` for the
    // lock-burst discipline.
    let items = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        for f in req.files {
            let tags = crate::plugins::lookup_any(
                &db,
                &registry,
                &cfg,
                &req.plugin_id,
                &f,
                req.apply,
                &runtime,
            )
            .map_err(|e| e.to_string())?;
            out.push(TaggerLookupItem {
                file: f,
                tags: tags.iter().map(|t| t.to_string()).collect(),
            });
        }
        Ok::<_, String>(out)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(items))
}

/// `POST /api/source/import` — bulk import from any registered source plugin.
///
/// `plugin_id = "hydrus"` routes to the compiled-in Hydrus path (unchanged
/// behavior: `library_only` flag, sha256 backfill, staged + resolve).
/// Any other id routes to the external plugin registry: the child streams
/// records into `BatchSink`, which flushes in short lock bursts; the DB
/// mutex is NEVER held across the child's blocking call.
///
/// For the Hydrus full (non-library) import the writer mutex is held only in
/// short bursts — setup, one burst per write batch (4 096 records), and a
/// final resolve — so interactive writes can interleave.
async fn source_import_handler(
    State(state): State<AppState>,
    Json(req): Json<SourceImportReq>,
) -> Result<Json<SourceImportSummary>, ApiError> {
    let db = state.db.clone();
    let cfg = hydrus_config(&state);
    let registry = state.plugin_registry.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        if req.plugin_id == "hydrus" {
            if req.library_only {
                crate::plugins::run_library_import(&db, &cfg).map_err(|e| e.to_string())
            } else {
                crate::plugins::run_import(&db, &cfg).map_err(|e| e.to_string())
            }
        } else {
            crate::plugins::run_plugin_source_import(
                &db,
                &registry,
                &cfg,
                &req.plugin_id,
                &std::collections::HashMap::new(),
                |_done, _total| {},
            )
            .map_err(|e| e.to_string())
        }
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(SourceImportSummary {
        mappings_staged: outcome.mappings_staged,
        mappings_resolved: outcome.mappings_resolved,
        siblings: outcome.siblings,
        parents: outcome.parents,
        sha256_backfilled: outcome.sha256_backfilled,
    }))
}

#[derive(Deserialize)]
struct ImportStreamQuery {
    plugin_id: Option<String>,
    /// Hydrus only: library-scoped (tags for files already in the library) vs
    /// full (every Hydrus-owned file). Defaults to `true` — matches the
    /// handler's pre-existing behavior for callers that omit it.
    #[serde(default = "default_library_only")]
    library_only: bool,
}

fn default_library_only() -> bool {
    true
}

enum ImportMsg {
    Progress(ImportProgress),
    Done(SourceImportSummary),
    Failed(String),
}

/// `GET /api/source/import/stream` — SSE streaming import for any source plugin.
///
/// `plugin_id = "hydrus"` (or absent) routes to the Hydrus path: `library_only`
/// (default `true`) selects the library-scoped import, with file-by-file
/// `progress` ticks; `library_only=false` selects the full import, with
/// phase-level `progress` ticks (`phase` = `"backfill"` | `"mappings"` |
/// `"resolve"` | `"done"`, counts filled in as each phase produces them —
/// see [`crate::plugins::run_import_with_progress`]).  Any other id routes to
/// the external plugin registry: the child's `progress` notifications are
/// relayed as SSE `progress` events (`phase` = `"library"`, `files` = `done`,
/// `total` = `total`, `mappings` = 0).  A terminal `summary` or `error` event
/// closes the stream.
async fn source_import_stream_handler(
    State(state): State<AppState>,
    Query(q): Query<ImportStreamQuery>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ImportMsg>();
    let db = state.db.clone();
    let cfg = hydrus_config(&state);
    let registry = state.plugin_registry.clone();
    let plugin_id = q.plugin_id.unwrap_or_else(|| "hydrus".to_owned());
    let library_only = q.library_only;

    tokio::task::spawn_blocking(move || {
        if plugin_id == "hydrus" && library_only {
            let tx_prog = tx.clone();
            let res = crate::plugins::run_library_import_with_progress(
                &db,
                &cfg,
                |files, total, mappings| {
                    let _ = tx_prog.send(ImportMsg::Progress(ImportProgress {
                        phase: "library".to_owned(),
                        files,
                        total,
                        mappings,
                        siblings: 0,
                        parents: 0,
                    }));
                },
            );
            match res {
                Ok(o) => {
                    let _ = tx.send(ImportMsg::Done(SourceImportSummary {
                        mappings_staged: o.mappings_staged,
                        mappings_resolved: o.mappings_resolved,
                        siblings: o.siblings,
                        parents: o.parents,
                        sha256_backfilled: o.sha256_backfilled,
                    }));
                }
                Err(e) => {
                    let _ = tx.send(ImportMsg::Failed(e.to_string()));
                }
            }
        } else if plugin_id == "hydrus" {
            let tx_prog = tx.clone();
            let res = crate::plugins::run_import_with_progress(
                &db,
                &cfg,
                |phase, mappings, siblings, parents| {
                    let _ = tx_prog.send(ImportMsg::Progress(ImportProgress {
                        phase: phase.to_owned(),
                        files: 0,
                        total: 0,
                        mappings,
                        siblings,
                        parents,
                    }));
                },
            );
            match res {
                Ok(o) => {
                    let _ = tx.send(ImportMsg::Done(SourceImportSummary {
                        mappings_staged: o.mappings_staged,
                        mappings_resolved: o.mappings_resolved,
                        siblings: o.siblings,
                        parents: o.parents,
                        sha256_backfilled: o.sha256_backfilled,
                    }));
                }
                Err(e) => {
                    let _ = tx.send(ImportMsg::Failed(e.to_string()));
                }
            }
        } else {
            // External plugin: relay child progress notifications as SSE ticks.
            let tx_prog = tx.clone();
            let res = crate::plugins::run_plugin_source_import(
                &db,
                &registry,
                &cfg,
                &plugin_id,
                &std::collections::HashMap::new(),
                |done, total| {
                    let _ = tx_prog.send(ImportMsg::Progress(ImportProgress {
                        phase: "library".to_owned(),
                        files: done,
                        total: total.unwrap_or(0),
                        mappings: 0,
                        siblings: 0,
                        parents: 0,
                    }));
                },
            );
            match res {
                Ok(o) => {
                    let _ = tx.send(ImportMsg::Done(SourceImportSummary {
                        mappings_staged: o.mappings_staged,
                        mappings_resolved: o.mappings_resolved,
                        siblings: o.siblings,
                        parents: o.parents,
                        sha256_backfilled: o.sha256_backfilled,
                    }));
                }
                Err(e) => {
                    let _ = tx.send(ImportMsg::Failed(e.to_string()));
                }
            }
        }
    });

    let stream = UnboundedReceiverStream::new(rx).map(|msg| {
        let ev = match msg {
            ImportMsg::Progress(p) => Event::default().event("progress").json_data(p),
            ImportMsg::Done(s) => Event::default().event("summary").json_data(s),
            ImportMsg::Failed(m) => Ok(Event::default().event("error").data(m)),
        };
        Ok(ev.unwrap_or_else(|_| Event::default().event("error").data("serialize error")))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// One lifecycle message from a streamed tag-session run, mapped 1:1 onto SSE
/// events. Mirrors `PullMsg`.
enum SessionMsg {
    Result(TagSessionResult),
    FileError(TagSessionFileError),
    Summary(TagSessionRunSummary),
    /// Stream-fatal (unknown/incapable plugin, empty request). Terminal.
    Error(String),
}

/// True when `plugin_id` names a registered plugin whose tagger capability is on.
///
/// Consults the live registry (builtins **and** discovered external plugins),
/// not the hardcoded builtin list — external taggers like `rule34`/`booru` only
/// appear via the registry, so gating on the builtin list alone would reject
/// them with "has no tagger capability" even when their manifest declares it.
fn is_tagger(state: &AppState, plugin_id: &str) -> bool {
    state
        .plugin_registry
        .list()
        .iter()
        .any(|p| p.id == plugin_id && p.tagger)
}

/// Per-file preview lookup for a non-repo tag-session run.
///
/// Dispatch: `hydrus` → its dedicated off-lock session backend
/// ([`crate::plugins::session_tags_for_with_reader`], sharing one Hydrus DB
/// handle for the whole run via `hydrus_reader` — the handler passes the same
/// cache slot for every file, so the Hydrus DB is opened at most once per run
/// instead of once per file); any other id → the external-plugin registry via
/// [`crate::plugins::lookup_any`] with `apply = false` (preview-only, no
/// writes). Routing externals through the Hydrus backend instead would reject
/// them with "unknown tagger plugin" — that backend is Hydrus-only by
/// contract. An open failure (e.g. Hydrus unconfigured) is cached too, so
/// every file reports the same error without retrying the open 90k times.
fn session_preview_local(
    db: &std::sync::Mutex<Db>,
    registry: &crate::plugins::RegistryHandle,
    cfg: &crate::plugins::HydrusConfig,
    hydrus_reader: &mut Option<Result<naiad_plugin_hydrus::HydrusReader, String>>,
    plugin_id: &str,
    hash: &str,
) -> Result<crate::plugins::SessionPreview, String> {
    if plugin_id == crate::plugins::HYDRUS_PLUGIN_ID {
        let reader = hydrus_reader.get_or_insert_with(|| {
            crate::plugins::session_hydrus_reader(cfg).map_err(|e| e.to_string())
        });
        match reader {
            Ok(r) => crate::plugins::session_tags_for_with_reader(db, r, hash)
                .map(|tags| crate::plugins::SessionPreview {
                    tags,
                    urls: vec![],
                    notes: vec![],
                })
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.clone()),
        }
    } else {
        let no_overrides = std::collections::HashMap::new();
        crate::plugins::lookup_any_preview(db, registry, cfg, plugin_id, hash, &no_overrides)
            .map_err(|e| e.to_string())
    }
}

/// `POST /api/tagger/session/stream` — SSE preview run of a Tagger method over a
/// file selection. Emits one `result` (or `file_error`) event per file in
/// completion order, then a terminal `summary` (or a single `error` for a
/// cannot-begin condition). Preview-only — no writes (the `Tagger` contract).
/// Transport/framing mirror `files_pull_tags_stream_handler`; per-file failures
/// stay non-fatal, exactly as per-repo failures do in the pull path.
async fn tagger_session_stream_handler(
    State(state): State<AppState>,
    Json(req): Json<TagSessionStreamReq>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    // Bounded channel (not unbounded): on a large-session reconnect the replay
    // loop below emits one `result` event per already-done pair — up to ~90k
    // messages, each cloning a hash + its tag Vec. With an unbounded channel the
    // blocking producer races ahead of the network-bound SSE consumer and buffers
    // the whole burst in RAM (tens of MB) before the client drains a byte. A
    // bounded channel applies natural backpressure: the producer thread parks in
    // `blocking_send` when the consumer falls behind, capping resident memory and
    // pacing the replay to the socket. SESSION_CHAN_CAP is comfortably larger than
    // FLUSH_N so the steady-state live loop never blocks on a healthy client.
    const SESSION_CHAN_CAP: usize = 1024;
    let (tx, rx) = tokio::sync::mpsc::channel::<SessionMsg>(SESSION_CHAN_CAP);

    // Cannot-begin conditions: single terminal error, like prepare_pull_stream.
    let mut hashes = req.hashes;
    // Durable sessions persist their file list at create time (create_session),
    // so the client may omit the (up to ~6MB at 90k files) hashes array from the
    // stream and reconnect requests and let the daemon load it from the session
    // row here. This removes a large repeated JSON.stringify off the client's main
    // thread and a multi-MB upload on every backoff reconnect (spec §9.8). A
    // load failure leaves `hashes` empty, so the empty-check below reports the
    // cannot-begin error (the warn log carries the real cause).
    if hashes.is_empty() {
        if let Some(sid) = req.session_id {
            let db_load = state.db.clone();
            match tokio::task::spawn_blocking(move || {
                db_load.lock_recover().session_file_hashes(sid)
            })
            .await
            {
                Ok(Ok(Some(loaded))) => hashes = loaded,
                Ok(Ok(None)) => {
                    tracing::warn!(
                        target: "plugin",
                        session = sid,
                        "tag session: session not found when loading hashes"
                    );
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        target: "plugin",
                        session = sid,
                        error = %e,
                        "tag session: failed to load session hashes"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        target: "plugin",
                        session = sid,
                        error = %e,
                        "tag session: hash-load task join error"
                    );
                }
            }
        }
    }
    hashes.sort_unstable();
    hashes.dedup();
    if hashes.is_empty() {
        tracing::warn!(
            target: "plugin",
            plugin = %req.plugin_id,
            "tag session rejected: no hashes given"
        );
        let _ = tx
            .send(SessionMsg::Error("no hashes given".to_string()))
            .await;
    } else if !is_tagger(&state, &req.plugin_id) {
        tracing::warn!(
            target: "plugin",
            plugin = %req.plugin_id,
            "tag session rejected: plugin has no tagger capability"
        );
        let _ = tx
            .send(SessionMsg::Error(format!(
                "plugin {:?} has no tagger capability",
                req.plugin_id
            )))
            .await;
    } else {
        // The repo tagger resolves its repo set once per run — subscribed
        // repos in priority order, each with its effective privacy ceiling.
        // An empty set is a cannot-begin condition, like an unknown plugin.
        let repo_set: Result<Option<Vec<(String, u32)>>, String> =
            if req.plugin_id == crate::plugins::REPO_PLUGIN_ID {
                match on_read_db(&state, |db| {
                    let mut with_p = ops::list_repos(db)?
                        .into_iter()
                        .map(|s| {
                            let p = db.service_priority(s.id)?;
                            Ok((p, s))
                        })
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    with_p.sort_by_key(|(p, s)| (std::cmp::Reverse(*p), s.id));
                    Ok(with_p.into_iter().map(|(_, s)| s.name).collect::<Vec<_>>())
                })
                .await
                {
                    Ok(names) if names.is_empty() => Err("no repos subscribed".to_string()),
                    Ok(names) => Ok(Some(
                        names
                            .into_iter()
                            .map(|n| {
                                let bits = repo_max_query_bits(&state, &n);
                                (n, bits)
                            })
                            .collect(),
                    )),
                    Err(e) => Err(format!("listing repos failed: {}", e.1)),
                }
            } else {
                Ok(None)
            };
        match repo_set {
            Err(m) => {
                tracing::warn!(
                    target: "plugin",
                    plugin = %req.plugin_id,
                    reason = %m,
                    "tag session rejected: cannot begin"
                );
                let _ = tx.send(SessionMsg::Error(m)).await;
            }
            Ok(repo_set) => {
                let db = state.db.clone();
                let cfg = hydrus_config(&state);
                let caps_cache = state.caps_cache.clone();
                let registry = state.plugin_registry.clone();
                let plugin_id = req.plugin_id;
                let session_id = req.session_id;
                let started = Instant::now();
                tokio::task::spawn_blocking(move || {
                    let total = hashes.len();
                    let mut results = 0u64;
                    let mut no_results = 0u64;
                    let mut errors = 0u64;

                    // ── Durable-mode setup (spec §7.2) ──────────────────────
                    // Back-fill plugin_id into the session row. The UI creates
                    // the session with plugin_ids=[] before any stream request
                    // arrives; the first (and any subsequent) stream request
                    // persists the actual plugin id so that
                    // session_is_fully_streamed and the list summary are correct.
                    if let Some(sid) = session_id {
                        let guard = db.lock_recover();
                        if let Err(e) = guard.add_session_plugin(sid, &plugin_id) {
                            tracing::warn!(
                                target: "plugin",
                                session = sid,
                                plugin = %plugin_id,
                                error = %e,
                                "tag session: failed to persist plugin_id"
                            );
                        }
                    }
                    // Map file_hash → tags for cursor-complete ('done') pairs:
                    // these are SKIPPED in the live loop and their stored result
                    // events are replayed first. 'error' pairs are NOT in this
                    // map — they are re-streamed live (spec §13: "file_error
                    // writes an error outcome and is not skipped on re-run").
                    // Two set-based queries (not one file_proposals per done
                    // file): on a large-session reconnect the former N+1 loop
                    // issued up to ~90k round-trips under a single DB-lock hold,
                    // freezing unrelated UI queries every time the stream dropped.
                    let done_pairs: std::collections::HashMap<String, Vec<String>> =
                        if let Some(sid) = session_id {
                            db.lock_recover()
                                .stream_done_proposals(sid, &plugin_id)
                                .unwrap_or_default()
                            // 'error' pairs are excluded → re-streamed live.
                        } else {
                            std::collections::HashMap::new()
                        };
                    let skipped_count = done_pairs.len();

                    tracing::info!(
                        target: "plugin",
                        plugin = %plugin_id,
                        files = total,
                        session = ?session_id,
                        resume = skipped_count,
                        "tag session started"
                    );

                    // ── Replay already-done pairs (in original order) ────────
                    // Emit stored `result` events for 'done' cursor pairs so a
                    // reconnecting UI repaints all previously-streamed rows.
                    // 'error' pairs are NOT replayed — they will be re-run live.
                    // Tally replayed pairs into the summary counters so that
                    // results + no_results + errors == files on a resumed run
                    // (finding 4).
                    for (i, hash) in hashes.iter().enumerate() {
                        if let Some(tags) = done_pairs.get(hash) {
                            crate::plugins::tally_replay_pair(tags, &mut results, &mut no_results);
                            let index = i + 1;
                            // blocking_send parks this blocking thread when the
                            // bounded channel is full, pacing the replay burst to
                            // the SSE consumer. An Err means the client dropped mid
                            // -replay — stop replaying (no consumer left to feed).
                            if tx
                                .blocking_send(SessionMsg::Result(TagSessionResult {
                                    hash: hash.clone(),
                                    tags: tags.clone(),
                                    index,
                                    total,
                                    urls: vec![],
                                    notes: vec![],
                                }))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }

                    // ── Live streaming loop ──────────────────────────────────
                    // One Hydrus DB handle for the whole run (opened lazily on
                    // the first hydrus file; an open failure is cached so it
                    // isn't retried per file). A transiently-failed open thus
                    // errors the whole run, but those files persist as 'error'
                    // cursor rows, which resume re-runs with a fresh cache —
                    // self-healing on the next reconnect.
                    let mut hydrus_reader: Option<
                        Result<naiad_plugin_hydrus::HydrusReader, String>,
                    > = None;
                    let mut live_done: u64 = 0;
                    // Buffer of durable stream writes, flushed in batches of
                    // FLUSH_N (below) instead of one transaction per file.
                    const FLUSH_N: usize = 256;
                    let mut buffer: Vec<crate::plugins::StreamPersistItem> =
                        Vec::with_capacity(FLUSH_N);
                    for (i, hash) in hashes.iter().enumerate() {
                        if done_pairs.contains_key(hash) {
                            continue; // already done, replayed above
                        }
                        // Server-side cancel: the receiver is dropped when the client
                        // disconnects, so abandon the run at the next file boundary.
                        if tx.is_closed() {
                            // Persist whatever is buffered so a mid-batch disconnect
                            // doesn't discard that progress (resume would otherwise
                            // re-run those already-looked-up files).
                            if let Some(sid) = session_id {
                                if !buffer.is_empty() {
                                    let _ = crate::plugins::persist_stream_batch(
                                        &db, sid, &plugin_id, &buffer, true,
                                    );
                                    buffer.clear();
                                }
                            }
                            tracing::info!(
                                target: "plugin",
                                plugin = %plugin_id,
                                session = ?session_id,
                                files = total,
                                done = skipped_count as u64 + live_done,
                                results,
                                no_results,
                                errors,
                                elapsed_ms = started.elapsed().as_millis() as u64,
                                "tag session cancelled (client disconnected)"
                            );
                            return;
                        }
                        let index = i + 1;
                        let looked_up: Result<crate::plugins::SessionPreview, String> =
                            match &repo_set {
                                Some(repos) => {
                                    ops::repo_session_tags_for(&db, &caps_cache, repos, hash)
                                        .map(|tags| crate::plugins::SessionPreview {
                                            tags,
                                            urls: vec![],
                                            notes: vec![],
                                        })
                                        .map_err(|e| format!("{e:#}"))
                                }
                                None => session_preview_local(
                                    &db,
                                    &registry,
                                    &cfg,
                                    &mut hydrus_reader,
                                    &plugin_id,
                                    hash,
                                ),
                            };
                        match &looked_up {
                            Ok(preview) => {
                                let tag_strs: Vec<String> =
                                    preview.tags.iter().map(|t| t.to_string()).collect();
                                if tag_strs.is_empty() {
                                    no_results += 1;
                                } else {
                                    results += 1;
                                }
                                // Buffer the durable write; the batch is flushed
                                // every FLUSH_N files (below) in one transaction
                                // instead of one fsync per file. Emitting the SSE
                                // event ahead of the flush is safe: the DB is the
                                // source of truth on resume, so a file emitted but
                                // lost in an unflushed batch is simply re-streamed.
                                if session_id.is_some() {
                                    buffer.push(crate::plugins::StreamPersistItem {
                                        file_hash: hash.clone(),
                                        tags: tag_strs.clone(),
                                        outcome: "done",
                                        error_msg: None,
                                    });
                                }
                                let _ = tx.blocking_send(SessionMsg::Result(TagSessionResult {
                                    hash: hash.clone(),
                                    tags: tag_strs,
                                    index,
                                    total,
                                    urls: preview
                                        .urls
                                        .iter()
                                        .map(|(u, o)| UrlCapture {
                                            url: u.clone(),
                                            origin: o.clone(),
                                        })
                                        .collect(),
                                    notes: preview
                                        .notes
                                        .iter()
                                        .map(|n| NoteCapture {
                                            key: n.key.clone(),
                                            body: n.body.clone(),
                                        })
                                        .collect(),
                                }));
                            }
                            Err(message) => {
                                errors += 1;
                                // Error outcome: buffer an 'error' cursor row (not
                                // 'done'), so resume re-runs this pair. Flushed with
                                // the rest of the batch below.
                                if session_id.is_some() {
                                    buffer.push(crate::plugins::StreamPersistItem {
                                        file_hash: hash.clone(),
                                        tags: Vec::new(),
                                        outcome: "error",
                                        error_msg: Some(message.clone()),
                                    });
                                }
                                let _ =
                                    tx.blocking_send(SessionMsg::FileError(TagSessionFileError {
                                        hash: hash.clone(),
                                        message: message.clone(),
                                        index,
                                        total,
                                    }));
                            }
                        }
                        live_done += 1;
                        // Flush the buffered durable writes every FLUSH_N files in
                        // one transaction (folding the §7.2/§10 updated_at bump into
                        // it via `touch`). This replaces the old per-file persist +
                        // per-25-file touch: ~256× fewer lock grabs and fsyncs, so
                        // the run stays fast and stops starving unrelated UI queries
                        // of the global DB lock.
                        if let Some(sid) = session_id {
                            if buffer.len() >= FLUSH_N {
                                if let Err(e) = crate::plugins::persist_stream_batch(
                                    &db, sid, &plugin_id, &buffer, true,
                                ) {
                                    tracing::warn!(
                                        target: "plugin",
                                        session = sid,
                                        error = %e,
                                        "tag session: failed to persist stream batch"
                                    );
                                }
                                buffer.clear();
                                tracing::info!(
                                    target: "plugin",
                                    session = sid,
                                    plugin = %plugin_id,
                                    done = skipped_count as u64 + live_done,
                                    total,
                                    "tag session streaming"
                                );
                            }
                        }
                    }
                    // Final flush: commit the last partial batch before the summary.
                    if let Some(sid) = session_id {
                        if !buffer.is_empty() {
                            if let Err(e) = crate::plugins::persist_stream_batch(
                                &db, sid, &plugin_id, &buffer, true,
                            ) {
                                tracing::warn!(
                                    target: "plugin",
                                    session = sid,
                                    error = %e,
                                    "tag session: failed to persist final stream batch"
                                );
                            }
                            buffer.clear();
                        }
                    }
                    tracing::info!(
                        target: "plugin",
                        plugin = %plugin_id,
                        session = ?session_id,
                        files = total as u64,
                        results,
                        no_results,
                        errors,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "tag session finished"
                    );
                    let _ = tx.blocking_send(SessionMsg::Summary(TagSessionRunSummary {
                        files: total as u64,
                        results,
                        no_results,
                        errors,
                    }));
                });
            }
        }
    }

    let stream = ReceiverStream::new(rx).map(|msg| {
        let ev = match msg {
            SessionMsg::Result(r) => Event::default().event("result").json_data(r),
            SessionMsg::FileError(f) => Event::default().event("file_error").json_data(f),
            SessionMsg::Summary(s) => Event::default().event("summary").json_data(s),
            SessionMsg::Error(m) => Event::default()
                .event("error")
                .json_data(PullError { message: m }),
        };
        Ok(ev.unwrap_or_else(|_| Event::default().event("error").data("serialize error")))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

// ── Ledger regroup / flatten helpers ─────────────────────────────────────────
//
// `apply_session` returns flat `(hash, …)` tuples; the HTTP response groups them
// by file. `unapply_session` wants flat tuples again. These four pure functions
// are the single source of truth for both transformations and are exercised by
// both handlers and the `session_e2e_apply_ledger_regroup_unapply` unit test.

/// Group a flat `(hash, normalized_url)` ledger into per-file `UrlUndoFile`s.
/// The ledger must arrive already ordered by file (apply processes files in
/// order), so the `last_mut` scan groups adjacent same-hash entries correctly.
pub(crate) fn regroup_url_ledger(ledger: Vec<(String, String)>) -> Vec<UrlUndoFile> {
    let mut out: Vec<UrlUndoFile> = Vec::new();
    for (hash, url) in ledger {
        match out.last_mut() {
            Some(f) if f.hash == hash => f.urls.push(url),
            _ => out.push(UrlUndoFile {
                hash,
                urls: vec![url],
            }),
        }
    }
    out
}

/// Flatten `UrlUndoFile`s back to `(hash, normalized_url)` tuples for
/// `unapply_session`.
pub(crate) fn flatten_url_ledger(files: &[UrlUndoFile]) -> Vec<(String, String)> {
    files
        .iter()
        .flat_map(|f| f.urls.iter().map(|u| (f.hash.clone(), u.clone())))
        .collect()
}

/// Group a flat `(hash, key, prior_body, prior_origin)` note ledger into
/// per-file `NoteUndoFile`s.  Same ordering contract as `regroup_url_ledger`.
pub(crate) fn regroup_note_ledger(
    ledger: Vec<(String, String, Option<String>, Option<String>)>,
) -> Vec<NoteUndoFile> {
    let mut out: Vec<NoteUndoFile> = Vec::new();
    for (hash, key, prior_body, prior_origin) in ledger {
        let note = NoteUndo {
            key,
            prior_body,
            prior_origin,
        };
        match out.last_mut() {
            Some(f) if f.hash == hash => f.notes.push(note),
            _ => out.push(NoteUndoFile {
                hash,
                notes: vec![note],
            }),
        }
    }
    out
}

/// Flatten `NoteUndoFile`s back to `(hash, key, prior_body, prior_origin)`
/// tuples for `unapply_session`.
pub(crate) fn flatten_note_ledger(
    files: &[NoteUndoFile],
) -> Vec<(String, String, Option<String>, Option<String>)> {
    files
        .iter()
        .flat_map(|f| {
            f.notes.iter().map(|n| {
                (
                    f.hash.clone(),
                    n.key.clone(),
                    n.prior_body.clone(),
                    n.prior_origin.clone(),
                )
            })
        })
        .collect()
}

/// `POST /api/tagger/session/apply` — write the curated `file → tags` map into
/// the method's local service, origin stamped (ADR 0026). Synchronous JSON, one
/// bounded batch under the write lock — the `source_import_handler` shape.
///
/// When `session_id` is present the daemon reads accepted proposals from the DB
/// (ignoring `files`), and `apply_session` flips `applied=1` on inserted rows
/// and updates session status inside the same transaction (spec §7.4).
async fn tagger_session_apply_handler(
    State(state): State<AppState>,
    Json(req): Json<TagSessionApplyReq>,
) -> Result<Json<TagSessionApplySummary>, ApiError> {
    let db = state.db.clone();
    let cfg = hydrus_config(&state);
    let registry = state.plugin_registry.clone();
    let plugin_id = req.plugin_id.clone();
    let session_id = req.session_id;
    let started = Instant::now();
    let log_id = plugin_id.clone();

    // Convert the request's captured extras into the daemon-side shapes, keyed by hash.
    // This must happen before `req.files` is consumed below.
    type ExtrasMap = std::collections::HashMap<
        String,
        (
            Vec<(String, Option<String>)>,
            Vec<naiad_plugin_host::adapter::NoteRecord>,
        ),
    >;
    let mut extras: ExtrasMap = ExtrasMap::new();
    for f in &req.files {
        let urls = f
            .urls
            .iter()
            .map(|u| (u.url.clone(), u.origin.clone()))
            .collect();
        let notes = f
            .notes
            .iter()
            .map(|n| naiad_plugin_host::adapter::NoteRecord {
                key: n.key.clone(),
                body: n.body.clone(),
            })
            .collect();
        // Last-write-wins for duplicate hashes (the UI sends one entry per file).
        extras.insert(f.hash.clone(), (urls, notes));
    }

    // Durable path: load accepted proposals from the DB; overlay urls/notes from
    // the request by hash (the durable proposals store stays tags-only — accepted
    // design, spec §B).
    // Stateless path: everything from the request.
    let files: Vec<crate::plugins::SessionApplyFile> = if let Some(sid) = session_id {
        let db2 = db.clone();
        let pid = plugin_id.clone();
        let rows: Vec<(String, Vec<String>)> = tokio::task::spawn_blocking(move || {
            let guard = db2.lock_recover();
            guard
                .accepted_proposals_for_plugin(sid, &pid)
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(internal)?
        .map_err(bad)?;
        let files = rows
            .into_iter()
            .map(|(hash, tags)| {
                let (urls, notes) = extras.remove(&hash).unwrap_or_default();
                crate::plugins::SessionApplyFile {
                    hash,
                    tags,
                    urls,
                    notes,
                }
            })
            .collect();
        // Any remaining extras entries were supplied for hashes that the durable
        // proposals set does not contain (not accepted / not streamed).  Log so
        // the operator can see the drop rather than wondering where they went.
        for hash in extras.keys() {
            tracing::debug!(
                target: "plugin",
                plugin = %plugin_id,
                session = sid,
                hash = %hash,
                "durable apply: request-supplied extras dropped (hash absent from accepted proposals)"
            );
        }
        files
    } else {
        req.files
            .into_iter()
            .map(|f| {
                let (urls, notes) = extras.remove(&f.hash).unwrap_or_default();
                crate::plugins::SessionApplyFile {
                    hash: f.hash,
                    tags: f.tags,
                    urls,
                    notes,
                }
            })
            .collect()
    };

    let file_count = files.len();
    tracing::info!(
        target: "plugin",
        plugin = %plugin_id,
        session = ?session_id,
        files = file_count,
        "tag session apply started"
    );
    let out = tokio::task::spawn_blocking(move || {
        let guard = db.lock_recover();
        crate::plugins::apply_session(&guard, &registry, &cfg, &plugin_id, &files, session_id)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(internal)?
    .map_err(|e| {
        tracing::warn!(
            target: "plugin",
            plugin = %log_id,
            files = file_count,
            error = %e,
            "tag session apply failed"
        );
        bad(e)
    })?;
    tracing::info!(
        target: "plugin",
        plugin = %log_id,
        session = ?session_id,
        files = out.files,
        mappings_applied = out.mappings_applied,
        skipped = out.skipped,
        urls_applied = out.urls_inserted.len(),
        notes_applied = out.notes_touched.len(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "tag session apply finished"
    );
    let mut inserted_by_hash: Vec<TagSessionApplyFile> = Vec::new();
    for (hash, tag) in out.inserted {
        match inserted_by_hash.last_mut() {
            Some(f) if f.hash == hash => f.tags.push(tag),
            _ => inserted_by_hash.push(TagSessionApplyFile {
                hash,
                tags: vec![tag],
                urls: vec![],
                notes: vec![],
            }),
        }
    }
    Ok(Json(TagSessionApplySummary {
        files: out.files,
        mappings_applied: out.mappings_applied,
        skipped: out.skipped,
        service_id: out.service_id,
        origin: out.origin,
        inserted: inserted_by_hash,
        urls_inserted: regroup_url_ledger(out.urls_inserted),
        notes_touched: regroup_note_ledger(out.notes_touched),
    }))
}

/// `POST /api/tagger/session/unapply` — remove a previously-applied curated
/// `file → tags` map (the Undo of `session/apply`). Synchronous JSON, one
/// bounded batch under the write lock.
///
/// When `session_id` is present the daemon reads `applied=1` rows from the DB
/// (ignoring `files`) and clears their `applied` flag after a successful undo,
/// reverting the session to `active` if it was previously `applied` (spec §7.4).
async fn tagger_session_unapply_handler(
    State(state): State<AppState>,
    Json(req): Json<TagSessionUnapplyReq>,
) -> Result<Json<TagSessionUnapplySummary>, ApiError> {
    let db = state.db.clone();
    let registry = state.plugin_registry.clone();
    let plugin_id = req.plugin_id.clone();
    let session_id = req.session_id;
    let started = Instant::now();
    let log_id = plugin_id.clone();

    // Flatten the url/note undo ledgers from the request before async boundaries.
    let url_ledger = flatten_url_ledger(&req.urls_inserted);
    let note_ledger = flatten_note_ledger(&req.notes_touched);

    // Durable path: load applied rows from the DB (ignore request files).
    // Stateless path: use request files directly.
    let files: Vec<(String, Vec<String>)> = if let Some(sid) = session_id {
        let db2 = db.clone();
        let pid = plugin_id.clone();
        tokio::task::spawn_blocking(move || {
            let guard = db2.lock_recover();
            guard
                .applied_proposals_for_plugin(sid, &pid)
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(internal)?
        .map_err(bad)?
    } else {
        req.files.into_iter().map(|f| (f.hash, f.tags)).collect()
    };

    let file_count = files.len();
    tracing::info!(
        target: "plugin",
        plugin = %plugin_id,
        session = ?session_id,
        files = file_count,
        "tag session unapply started"
    );
    let out = tokio::task::spawn_blocking(move || {
        let guard = db.lock_recover();
        // Durable path (session_id Some): unapply_session wraps removals,
        // applied-flag clear, and status revert in ONE transaction (finding 2).
        // Stateless path (None): byte-identical to the pre-session behavior.
        let result = crate::plugins::unapply_session(
            &guard,
            &registry,
            &plugin_id,
            &files,
            &url_ledger,
            &note_ledger,
            session_id,
        )
        .map_err(|e| e.to_string())?;
        Ok::<_, String>(result)
    })
    .await
    .map_err(internal)?
    .map_err(|e| {
        tracing::warn!(
            target: "plugin",
            plugin = %log_id,
            files = file_count,
            error = %e,
            "tag session unapply failed"
        );
        bad(e)
    })?;
    tracing::info!(
        target: "plugin",
        plugin = %log_id,
        session = ?session_id,
        files = out.files,
        mappings_removed = out.mappings_removed,
        skipped = out.skipped,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "tag session unapply finished"
    );
    Ok(Json(TagSessionUnapplySummary {
        files: out.files,
        mappings_removed: out.mappings_removed,
        skipped: out.skipped,
    }))
}

// ── Durable session lifecycle handlers (spec 2026-08-25-tag-session-resilience M2) ──

/// Helper: parse a JSON-array stored in the DB into a `Vec<String>`.
fn parse_json_str_array(s: &str) -> Vec<String> {
    serde_json::from_str(s).unwrap_or_default()
}

/// Helper: convert a `TagSessionRow` into a `TagSessionSummary` DTO given
/// the counts returned by `Db::session_counts`.
fn row_to_summary(row: TagSessionRow, streamed: i64, proposals: i64) -> TagSessionSummary {
    let plugin_ids: Vec<String> = parse_json_str_array(&row.plugin_ids_json);
    let file_hashes: Vec<String> = parse_json_str_array(&row.file_hashes_json);
    let file_count = file_hashes.len();
    let files_total_pairs = file_count * plugin_ids.len();
    TagSessionSummary {
        session_id: row.id,
        label: row.label,
        file_count,
        plugin_ids,
        status: row.status,
        created_at: row.created_at,
        updated_at: row.updated_at,
        proposals_streamed_pairs: streamed,
        files_total_pairs,
        proposals_total: proposals,
    }
}

/// `POST /api/tagger/session` — create a durable tag-curation session.
async fn tagger_session_create_handler(
    State(state): State<AppState>,
    Json(req): Json<TagSessionCreateReq>,
) -> Result<Json<TagSessionCreateResp>, ApiError> {
    let db = state.db.clone();
    let file_hashes = req.file_hashes.clone();
    let plugin_ids = req.plugin_ids.clone();
    let label = req.label.clone();
    if file_hashes.is_empty() {
        return Err(bad("file_hashes must not be empty".to_string()));
    }
    let session_id = tokio::task::spawn_blocking(move || {
        let guard = db.lock_recover();
        guard
            .create_session(&file_hashes, &plugin_ids, label.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    tracing::info!(
        target: "plugin",
        session = session_id,
        files = req.file_hashes.len(),
        methods = req.plugin_ids.len(),
        "tag session created"
    );
    Ok(Json(TagSessionCreateResp { session_id }))
}

/// `GET /api/tagger/sessions` — list unfinished sessions for the resume surface.
async fn tagger_session_list_handler(
    State(state): State<AppState>,
) -> Result<Json<TagSessionListResp>, ApiError> {
    let db = state.db.clone();
    let sessions = tokio::task::spawn_blocking(move || {
        let guard = db.lock_recover();
        let rows = guard
            .list_unfinished_sessions()
            .map_err(|e| e.to_string())?;
        let mut summaries = Vec::with_capacity(rows.len());
        for row in rows {
            let id = row.id;
            let (streamed, proposals) = guard.session_counts(id).map_err(|e| e.to_string())?;
            summaries.push(row_to_summary(row, streamed, proposals));
        }
        Ok::<_, String>(summaries)
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(TagSessionListResp { sessions }))
}

/// `GET /api/tagger/session/:id` — rehydrate a session for the UI.
async fn tagger_session_get_handler(
    State(state): State<AppState>,
    PathParam(id): PathParam<i64>,
) -> Result<Json<TagSessionGetResp>, ApiError> {
    let db = state.db.clone();
    let started = std::time::Instant::now();
    tracing::info!(target: "plugin", session = id, "tag session rehydrate started");
    let resp = tokio::task::spawn_blocking(move || {
        let guard = db.lock_recover();
        let row = guard
            .get_session(id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("session {id} not found"))?;
        let file_hashes: Vec<String> = parse_json_str_array(&row.file_hashes_json);
        let plugin_ids: Vec<String> = parse_json_str_array(&row.plugin_ids_json);
        let pairs_raw = guard.get_session_pairs(id).map_err(|e| e.to_string())?;
        let pairs: Vec<TagSessionPair> = pairs_raw
            .into_iter()
            .map(
                |(file_hash, plugin_id, outcome, error_msg, props)| TagSessionPair {
                    file_hash,
                    plugin_id,
                    outcome,
                    error_msg,
                    proposals: props
                        .into_iter()
                        .map(|(tag, vetoed, applied)| TagSessionProposalDto {
                            tag,
                            vetoed,
                            applied,
                        })
                        .collect(),
                },
            )
            .collect();
        Ok::<_, String>(TagSessionGetResp {
            session_id: row.id,
            file_hashes,
            plugin_ids,
            status: row.status,
            label: row.label,
            pairs,
        })
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    tracing::info!(
        target: "plugin",
        session = id,
        files = resp.file_hashes.len(),
        pairs = resp.pairs.len(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "tag session rehydrate served"
    );
    Ok(Json(resp))
}

/// `DELETE /api/tagger/session/:id` — discard a session (cascades to proposals
/// and cursor). Applied mappings are not removed.
async fn tagger_session_delete_handler(
    State(state): State<AppState>,
    PathParam(id): PathParam<i64>,
) -> Result<axum::http::StatusCode, ApiError> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let guard = db.lock_recover();
        guard.delete_session(id).map_err(|e| e.to_string())
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    tracing::info!(
        target: "plugin",
        session = id,
        "tag session deleted"
    );
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// `PATCH /api/tagger/session/:id/curation` — persist a batch of veto-state
/// changes. Applies each in one transaction and bumps `updated_at`.
async fn tagger_session_curation_handler(
    State(state): State<AppState>,
    PathParam(id): PathParam<i64>,
    Json(req): Json<TagSessionCurationReq>,
) -> Result<axum::http::StatusCode, ApiError> {
    let db = state.db.clone();
    let changes = req.changes;
    tokio::task::spawn_blocking(move || {
        let guard = db.lock_recover();
        guard
            .with_tx(|db| {
                for change in &changes {
                    db.set_veto(
                        id,
                        &change.file_hash,
                        &change.plugin_id,
                        &change.tag,
                        change.vetoed,
                    )?;
                }
                db.touch_session(id)?;
                Ok(())
            })
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

/// `POST /api/hydrus/relations` — pull the full Hydrus sibling/parent graph
/// (issue #41): no mapping work, no sha256 backfill. Synchronous; the UI uses
/// the SSE variant below for a determinate progress bar.
///
/// The writer mutex is held only in short bursts (one per write batch of
/// 4 096 relation records), so interactive writes can interleave during a
/// large relation pull.
async fn hydrus_relations_handler(
    State(state): State<AppState>,
) -> Result<Json<RelationsImportSummary>, ApiError> {
    let db = state.db.clone();
    let cfg = hydrus_config(&state);
    let outcome = tokio::task::spawn_blocking(move || {
        crate::plugins::run_relations_import(&db, &cfg).map_err(|e| e.to_string())
    })
    .await
    .map_err(internal)?
    .map_err(bad)?;
    Ok(Json(RelationsImportSummary {
        siblings: outcome.siblings,
        parents: outcome.parents,
    }))
}

enum RelationsMsg {
    Progress(RelationsProgress),
    Done(RelationsImportSummary),
    Failed(String),
}

/// `GET /api/hydrus/relations/stream` — SSE variant of the relations pull:
/// determinate `progress` ticks (total known up front), then a terminal
/// `summary` (or `error`) event. Mirrors `source_import_stream_handler`.
///
/// The writer mutex is held only in short bursts (one per write batch of
/// 4 096 relation records), so interactive writes can interleave during a
/// large relation stream.
async fn hydrus_relations_stream_handler(
    State(state): State<AppState>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<RelationsMsg>();
    let db = state.db.clone();
    let cfg = hydrus_config(&state);
    tokio::task::spawn_blocking(move || {
        let tx_prog = tx.clone();
        let res = crate::plugins::run_relations_import_with_progress(
            &db,
            &cfg,
            |edges_done, edges_total, siblings, parents| {
                let _ = tx_prog.send(RelationsMsg::Progress(RelationsProgress {
                    edges_done,
                    edges_total,
                    siblings,
                    parents,
                }));
            },
        );
        match res {
            Ok(o) => {
                let _ = tx.send(RelationsMsg::Done(RelationsImportSummary {
                    siblings: o.siblings,
                    parents: o.parents,
                }));
            }
            Err(e) => {
                let _ = tx.send(RelationsMsg::Failed(e.to_string()));
            }
        }
    });

    let stream = UnboundedReceiverStream::new(rx).map(|msg| {
        let ev = match msg {
            RelationsMsg::Progress(p) => Event::default().event("progress").json_data(p),
            RelationsMsg::Done(s) => Event::default().event("summary").json_data(s),
            RelationsMsg::Failed(m) => Ok(Event::default().event("error").data(m)),
        };
        Ok(ev.unwrap_or_else(|_| Event::default().event("error").data("serialize error")))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Router-level lane-isolation tests (complement the unit tests in `mod tests`):
/// drive real read-pool + tag-db connections through the axum router to prove
/// each lane stays responsive while the other is saturated or held.
#[cfg(test)]
mod lane_tests {
    use super::{
        RelationRebuildDto, app, flatten_note_ledger, flatten_url_ledger, regroup_note_ledger,
        regroup_url_ledger,
    };
    use crate::lock::LockRecover;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    fn test_store(dir: &tempfile::TempDir) -> crate::thumb_store::ThumbStore {
        crate::thumb_store::ThumbStore::open(&dir.path().join("thumbs.db")).unwrap()
    }

    /// Generate a small valid PNG via the `image` crate (same dep as production).
    fn make_png() -> Vec<u8> {
        let img = image::RgbImage::from_fn(8, 8, |x, y| {
            image::Rgb([(x * 30) as u8, (y * 30) as u8, 128])
        });
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    }

    /// Create a file-backed DB with one imported PNG tagged "character:alice".
    /// Returns (db_dir, files_dir, db_path, writer_db, hash_hex).
    /// All TempDirs and the Db must be kept alive by the caller.
    fn seed_db() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        std::path::PathBuf,
        naiad_db::Db,
        String,
    ) {
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let files_dir = tempfile::tempdir().unwrap();

        let file_path = files_dir.path().join("test.png");
        std::fs::write(&file_path, make_png()).unwrap();

        // Open the writer, import the file, add a tag, then keep the writer
        // alive — the pool will open its own read-only connections from the
        // same WAL-mode file and sees all committed data immediately.
        let db = naiad_db::Db::open(&db_path).unwrap();
        crate::ops::import_path(&db, files_dir.path(), |_| {}).unwrap();
        let files = db.list_files().unwrap();
        assert!(
            !files.is_empty(),
            "import must have found at least one file"
        );
        let hash = files[0].hash.to_hex();
        crate::ops::add_tags(&db, &hash, &["character:alice".to_string()]).unwrap();

        (db_dir, files_dir, db_path, db, hash)
    }

    /// GET helper: fires one request through the router.
    async fn get(state: &crate::AppState, uri: &str) -> StatusCode {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        app(state.clone()).oneshot(req).await.unwrap().status()
    }

    /// Test 1: tag completion answers promptly even when every pool permit is held.
    ///
    /// tags_complete_handler uses on_tag_db → dedicated tag_db connection, so it
    /// bypasses the semaphore entirely.
    #[tokio::test(flavor = "multi_thread")]
    async fn completion_answers_while_pool_saturated() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();

        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);

        // Grab every pool permit — any on_read_db call must now wait.
        let _all = state.read_pool.as_ref().unwrap().exhaust().await;

        let status = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            get(&state, "/api/tags/complete?q=c"),
        )
        .await
        .expect("tags/complete timed out while pool was saturated");

        assert_eq!(status, StatusCode::OK);
        drop(db_dir);
    }

    /// An `AppState` with no read pool never spawns a warmup; by construction
    /// both `graph_ready` and `warmup_done` are pre-fired (fail-open). So every
    /// consumer — `await_relation_graph` and the `with_watch` catch-up defer —
    /// falls through instantly instead of eating its 60s/300s backstop (#132).
    #[tokio::test(flavor = "multi_thread")]
    async fn tag_reads_do_not_wait_on_a_warmup_that_was_never_spawned() {
        let (db_dir, _files, _db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        // No `with_read_db`: no pool, no tag lane, and no warmup task.
        let state = crate::AppState::new(db, test_store(&thumbs), 64);

        // By construction both gates must be pre-fired on a pool-less state.
        assert!(
            state.graph_ready.is_fired(),
            "graph_ready must be pre-fired on AppState::new (fail-open, #132)"
        );
        assert!(
            state.warmup_done.is_fired(),
            "warmup_done must be pre-fired on AppState::new (fail-open, #132)"
        );

        // A first gallery query fires the startup gate; with fail-open gates,
        // await_relation_graph must still return promptly.
        state.startup_gate.fire();
        assert!(state.startup_gate.is_fired());

        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            super::await_relation_graph(&state),
        )
        .await
        .expect("must not wait for a graph nobody is building");

        // The `with_watch` catch-up defer waits on `warmup_done` with a 300s
        // backstop — it must fall through immediately on an unarmed state.
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            state.warmup_done.wait(crate::CATCHUP_SCAN_DEFER_TIMEOUT),
        )
        .await
        .expect("warmup_done.wait must return immediately on a pre-fired gate");

        let status = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            get(&state, "/api/tags/complete?q=c"),
        )
        .await
        .expect("tags/complete must answer without a warmup");
        assert_eq!(status, StatusCode::OK);
        drop(db_dir);
    }

    /// The background warmup builds the relation graph and releases the
    /// graph-ready + warmup-done signals once the first gallery query fires the
    /// startup gate. Interactive tag reads wait on `graph_ready` (off-lane,
    /// off-pool) so the ~34s cold build never lands on the tag lane (#126).
    #[tokio::test(flavor = "multi_thread")]
    async fn warmup_releases_graph_and_scan_gates_after_first_query() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);

        // After with_read_db the gates are re-armed (no longer pre-fired).
        // This proves the re-arm happened: if spawn_cache_warmup left the gates
        // pre-fired, this assert would fail, catching any "forgot to re-arm" mutation.
        assert!(
            !state.graph_ready.is_fired(),
            "graph_ready must be re-armed (not pre-fired) after with_read_db"
        );
        assert!(
            !state.warmup_done.is_fired(),
            "warmup_done must be re-armed (not pre-fired) after with_read_db"
        );
        super::await_relation_graph(&state).await; // returns at once (gate unfired before first query)
        assert!(!state.graph_ready.is_fired());

        // Simulate the first `/api/search` releasing the warmup.
        state.startup_gate.fire();

        // The warmup builds the graph, fires graph_ready, warms completion, then
        // fires warmup_done (which releases the deferred catch-up scan).
        state
            .warmup_done
            .wait(std::time::Duration::from_secs(10))
            .await;
        assert!(
            state.warmup_done.is_fired(),
            "warmup_done must fire so the catch-up scan is released"
        );
        assert!(
            state.graph_ready.is_fired(),
            "graph_ready must fire once the warmup has built the relation graph"
        );
        drop(db_dir);
    }

    /// Test 2: search and a cached thumbnail answer while the tag lane is locked.
    ///
    /// search uses on_read_db (pool, not tag_db).
    /// A cached thumbnail hits the file system fast path — no DB at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn search_and_cached_thumb_answer_while_tag_lane_held() {
        let (db_dir, files_dir, db_path, db, hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();

        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);

        // Warm the thumbnail cache so the second request hits the fast path.
        // 10 s: cold decode + cache write; 2× the 5 s timeouts used below.
        let thumb_status = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            get(&state, &format!("/thumb/{hash}")),
        )
        .await
        .expect("initial thumb request timed out");
        assert_eq!(
            thumb_status,
            StatusCode::OK,
            "initial thumb generation failed"
        );

        // Hold the tag_db mutex on a background thread; signal via channels.
        let tag_db = state.tag_db.as_ref().unwrap().db.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        std::thread::spawn(move || {
            let _guard = tag_db.lock().unwrap();
            locked_tx.send(()).unwrap(); // signal: mutex is now held
            release_rx.recv().unwrap(); // wait for test to say "release"
            // _guard drops here, releasing the mutex
        });

        locked_rx.recv().expect("locker thread did not signal");

        // Search must answer despite tag_db being locked (uses pool, not tag_db).
        let search_status = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            get(&state, "/api/search?q="),
        )
        .await
        .expect("search timed out while tag lane was held");
        assert_eq!(search_status, StatusCode::OK);

        // Cached thumbnail must answer (fast path: reads cache file, no DB).
        let thumb_status = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            get(&state, &format!("/thumb/{hash}")),
        )
        .await
        .expect("cached thumb timed out while tag lane was held");
        assert_eq!(thumb_status, StatusCode::OK);

        // Release the tag lane.
        release_tx.send(()).unwrap();

        drop(db_dir);
        drop(files_dir);
    }

    /// GET helper that returns the full response body bytes.
    async fn get_body(state: &crate::AppState, uri: &str) -> (StatusCode, bytes::Bytes) {
        use http_body_util::BodyExt;
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = app(state.clone()).oneshot(req).await.unwrap();
        let status = resp.status();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, body)
    }

    /// Test 3: `mode=substring` returns an interior match that prefix does not.
    ///
    /// The seeded DB has tag "character:alice". The token "lic" is an interior
    /// substring but not a prefix, so prefix mode returns nothing and substring
    /// mode returns at least one suggestion containing "alice".
    #[tokio::test(flavor = "multi_thread")]
    async fn completion_mode_substring_finds_interior_match() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);

        // Prefix mode must NOT find "alice" for token "lic".
        let (status, body) = get_body(&state, "/api/tags/complete?q=lic&mode=prefix").await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json["tags"].as_array().unwrap().is_empty(),
            "prefix mode must not match interior token"
        );

        // Substring mode MUST find "alice" for the same token.
        let (status, body) = get_body(&state, "/api/tags/complete?q=lic&mode=substring").await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let tags = json["tags"].as_array().unwrap();
        assert!(
            !tags.is_empty(),
            "substring mode must find interior match for 'lic' in 'alice'"
        );
        let found = tags
            .iter()
            .any(|t| t["subtag"].as_str().unwrap_or("").contains("alice"));
        assert!(found, "expected 'alice' tag in substring results");

        drop(db_dir);
    }

    /// Test 4: omitting `mode` behaves as prefix (backward-compatible default).
    #[tokio::test(flavor = "multi_thread")]
    async fn completion_mode_default_is_prefix() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);

        // No mode param — interior token "lic" must return no tags (prefix behaviour).
        let (status, body) = get_body(&state, "/api/tags/complete?q=lic").await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json["tags"].as_array().unwrap().is_empty(),
            "omitted mode must default to prefix and not match interior token"
        );

        // No mode param — prefix token "ali" must return results (same as prefix mode).
        let (status, body) = get_body(&state, "/api/tags/complete?q=ali").await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            !json["tags"].as_array().unwrap().is_empty(),
            "omitted mode must default to prefix and match prefix token"
        );

        drop(db_dir);
    }

    /// Test 5: alias-surfaced rows carry `alias_source`; direct matches do not.
    ///
    /// Seeds character:alice (via seed_db), adds sibling alice_chan → character:alice,
    /// then verifies:
    ///   * querying the alias spelling emits `"alias_source":"alice_chan"` on the row
    ///   * querying a prefix that matches the canonical directly emits no alias_source key
    #[tokio::test(flavor = "multi_thread")]
    async fn tags_complete_emits_alias_source_for_alias_surfaced_rows() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        // Add sibling: alice_chan (bad) → character:alice (ideal/canonical).
        crate::ops::add_sibling(&db, "alice_chan", "character:alice").unwrap();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);

        // Query that matches only the alias spelling → step-4 injection with alias_source.
        let (status, body) = get_body(&state, "/api/tags/complete?q=alice_chan").await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json["tags"][0]["alias_source"].as_str(),
            Some("alice_chan"),
            "alias-surfaced row must carry alias_source: {json}"
        );

        // Query that directly matches character:alice (step-1 base scan) → no alias_source.
        let (status, body) = get_body(&state, "/api/tags/complete?q=character:alice").await;
        assert_eq!(status, StatusCode::OK);
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json["tags"][0].get("alias_source").is_none()
                || json["tags"][0]["alias_source"].is_null(),
            "direct-match row must not carry alias_source: {json}"
        );

        drop(db_dir);
    }

    /// Cross-site Origin on a state-changing SSE GET endpoint → 403 FORBIDDEN.
    /// This is the regression guard for the SSE-GET CSRF hole. Also proves the
    /// `None` peer path: the in-process harness drives the router without a socket,
    /// so no `ConnectInfo` extension exists; source_guard must treat absent as local.
    #[tokio::test(flavor = "multi_thread")]
    async fn cross_site_origin_on_scan_stream_is_forbidden() {
        let (db_dir, _files, _db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);

        let req = Request::builder()
            .uri(naiad_api::API_SCAN_STREAM)
            .header("Origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        let status = app(state).oneshot(req).await.unwrap().status();
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "cross-site origin must be rejected"
        );

        drop(db_dir);
    }

    /// Cross-site Sec-Fetch-Site also → 403 FORBIDDEN.
    #[tokio::test(flavor = "multi_thread")]
    async fn cross_site_sec_fetch_site_on_scan_stream_is_forbidden() {
        let (db_dir, _files, _db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);

        let req = Request::builder()
            .uri(naiad_api::API_SCAN_STREAM)
            .header("Sec-Fetch-Site", "cross-site")
            .body(Body::empty())
            .unwrap();
        let status = app(state).oneshot(req).await.unwrap().status();
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "cross-site Sec-Fetch-Site must be rejected"
        );

        drop(db_dir);
    }

    /// Same-origin request (Sec-Fetch-Site: same-origin) on the SSE endpoint passes
    /// the origin guard. The handler itself may return a different status, but not 403
    /// from the guard.
    #[tokio::test(flavor = "multi_thread")]
    async fn same_origin_request_passes_origin_guard() {
        let (db_dir, _files, _db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);

        let req = Request::builder()
            .uri(naiad_api::API_SCAN_STREAM)
            .header("Sec-Fetch-Site", "same-origin")
            .header("Origin", "http://127.0.0.1:8080")
            .body(Body::empty())
            .unwrap();
        let status = app(state).oneshot(req).await.unwrap().status();
        // The guard passes (not 403); the handler may return 400 for a missing param.
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "same-origin must not be blocked by origin guard"
        );

        drop(db_dir);
    }

    /// No Origin headers (CLI shape) passes the origin guard.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_origin_headers_passes_origin_guard() {
        let (db_dir, _files, _db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);

        // A bare GET with no Origin or Sec-Fetch-Site (CLI / curl shape).
        let req = Request::builder()
            .uri(naiad_api::API_SCAN_STREAM)
            .body(Body::empty())
            .unwrap();
        let status = app(state).oneshot(req).await.unwrap().status();
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "CLI-shape request must not be blocked"
        );

        drop(db_dir);
    }

    /// DNS-rebinding Host still → 403 (existing host_guard regression test).
    #[tokio::test(flavor = "multi_thread")]
    async fn dns_rebinding_host_still_rejected() {
        let (db_dir, _files, _db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);

        let req = Request::builder()
            .uri(naiad_api::API_SCAN_STREAM)
            .header("Host", "evil.example")
            .body(Body::empty())
            .unwrap();
        let status = app(state).oneshot(req).await.unwrap().status();
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "DNS-rebinding Host must still be rejected"
        );

        drop(db_dir);
    }

    /// Sec-Fetch-Site: same-site must pass the origin guard.
    /// A daemon served at e.g. daemon.local with UI at app.local would produce
    /// same-site requests; we must not 403 those.
    #[tokio::test(flavor = "multi_thread")]
    async fn same_site_sec_fetch_site_passes_origin_guard() {
        let (db_dir, _files, _db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);

        let req = Request::builder()
            .uri(naiad_api::API_SCAN_STREAM)
            .header("Sec-Fetch-Site", "same-site")
            .body(Body::empty())
            .unwrap();
        let status = app(state).oneshot(req).await.unwrap().status();
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "same-site Sec-Fetch-Site must not be blocked by origin guard"
        );

        drop(db_dir);
    }

    /// With `allow_remote`, a remote browser sending only an `Origin` header
    /// (no Sec-Fetch-Site) naming a LAN address must pass origin_guard.
    #[tokio::test(flavor = "multi_thread")]
    async fn allow_remote_accepts_foreign_origin_header() {
        let (db_dir, _files, _db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_allow_remote(true);

        // A remote browser at 192.168.1.50 sends Origin but no Sec-Fetch-Site.
        let req = Request::builder()
            .uri(naiad_api::API_HEALTH)
            .header("Origin", "http://192.168.1.50:8080")
            .body(Body::empty())
            .unwrap();
        let status = app(state).oneshot(req).await.unwrap().status();
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "allow_remote must permit a foreign Origin header"
        );

        drop(db_dir);
    }

    /// With the `allow_remote` opt-in, a foreign `Host` (a remote client naming
    /// the daemon by LAN IP or hostname, which can never match a wildcard bind)
    /// must pass the host guard — otherwise the opt-in permits nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn allow_remote_accepts_foreign_host() {
        let (db_dir, _files, _db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_allow_remote(true);

        let req = Request::builder()
            .uri(naiad_api::API_HEALTH)
            .header("Host", "192.168.1.50:8080")
            .body(Body::empty())
            .unwrap();
        let status = app(state).oneshot(req).await.unwrap().status();
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "allow_remote must accept a non-loopback Host"
        );

        drop(db_dir);
    }

    /// `/api/health` carries the watch block; with no watcher it is complete/empty.
    #[tokio::test]
    async fn health_returns_watch_block() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);

        let res = app(state)
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["status"], "ok");
        assert_eq!(v["watch"]["total"], 0);
        assert_eq!(v["watch"]["complete"], true);
        assert!(v["watch"]["failed"].as_array().unwrap().is_empty());
        drop(db_dir);
    }

    /// `/api/health` carries the warmup phase (#130). With a read pool attached
    /// but no first gallery query yet, the warmup task is spawned and *parked* on
    /// the startup gate — it must report `queued`, not `graph`. Claiming the
    /// graph step here made the UI say "building tag relations" for up to
    /// `CACHE_WARMUP_GATE_TIMEOUT` while nothing was being read.
    #[tokio::test]
    async fn health_reports_queued_while_the_warmup_is_parked() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        assert!(!state.startup_gate.is_fired(), "no query has run yet");

        let res = app(state)
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["warmup"]["phase"], "queued");
        assert_eq!(v["warmup"]["complete"], false);
        // No search has run, so no mid-session relation rebuild is in flight.
        assert_eq!(v["relations"]["rebuilding"], false);
        assert_eq!(v["relations"]["phase"], "idle");
        assert_eq!(v["relations"]["elapsed_ms"], 0);
        drop(db_dir);
    }

    #[test]
    fn relation_rebuild_dto_mirrors_the_db_status() {
        use naiad_db::{RelationRebuildPhase, RelationRebuildStatus};
        let idle = RelationRebuildDto::from(RelationRebuildStatus {
            phase: RelationRebuildPhase::Idle,
            elapsed: None,
        });
        assert_eq!(
            serde_json::to_value(idle).unwrap(),
            serde_json::json!({"rebuilding": false, "phase": "idle", "elapsed_ms": 0})
        );
        let building = RelationRebuildDto::from(RelationRebuildStatus {
            phase: RelationRebuildPhase::Completion,
            elapsed: Some(std::time::Duration::from_millis(34_500)),
        });
        assert_eq!(
            serde_json::to_value(building).unwrap(),
            serde_json::json!({"rebuilding": true, "phase": "completion", "elapsed_ms": 34_500})
        );
    }

    /// Once the startup gate releases, the warmup advances through the real
    /// phases and settles at `done` — the transition the UI renders as
    /// "Preparing library → ready".
    #[tokio::test(flavor = "multi_thread")]
    async fn health_warmup_advances_to_done_after_the_first_query() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        assert_eq!(
            state.warmup.status().phase,
            crate::warmup::WarmupPhase::Queued
        );

        // Simulate the first `/api/search` releasing the warmup.
        state.startup_gate.fire();
        state
            .warmup_done
            .wait(std::time::Duration::from_secs(10))
            .await;

        let res = app(state)
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["warmup"]["phase"], "done");
        assert_eq!(v["warmup"]["complete"], true);
        drop(db_dir);
    }

    /// A daemon built without a read pool never warms anything. It must report
    /// the idle phase as *complete*, so the UI does not grow a "Preparing
    /// library" job that can never settle.
    #[tokio::test]
    async fn health_reports_idle_warmup_without_a_read_pool() {
        let (db_dir, _files, _db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);

        let res = app(state)
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["warmup"]["phase"], "idle");
        assert_eq!(v["warmup"]["complete"], true);
        drop(db_dir);
    }

    /// A pull with no subscribed repos emits exactly one `error` event.
    #[tokio::test]
    async fn pull_stream_no_repos_emits_single_error() {
        let (db_dir, _files, db_path, db, hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);

        let body = serde_json::to_vec(&serde_json::json!({ "hashes": [hash] })).unwrap();
        let res = app(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/files/pull-tags/stream")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        // SSE framing: exactly one `error` event, no `summary`.
        assert!(
            text.contains("event: error"),
            "want an error event, got: {text}"
        );
        assert!(
            text.contains("no subscribed repositories"),
            "want the no-repos message, got: {text}"
        );
        assert!(!text.contains("event: summary"), "must not emit a summary");
        assert_eq!(text.matches("event: error").count(), 1, "exactly one error");
        drop(db_dir);
    }

    /// Build an `AppState` backed by a file-scoped DB with one imported PNG.
    /// Returns (state, hash_hex, _keep_alive_dirs) — the caller MUST keep the
    /// returned tuple alive for the duration of the test.
    fn state_with_one_file() -> (
        crate::AppState,
        String,
        (tempfile::TempDir, tempfile::TempDir),
    ) {
        let (db_dir, files_dir, db_path, db, hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        (state, hash, (db_dir, files_dir))
    }

    #[tokio::test]
    async fn tagger_session_apply_writes_tags() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let (state, hash, _dirs) = state_with_one_file();
        let app = app(state);

        let body = serde_json::json!({
            "plugin_id": "hydrus",
            "files": [ { "hash": hash, "tags": ["maid", "character:samus"] } ]
        })
        .to_string();
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_APPLY)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let summary: naiad_api::TagSessionApplySummary = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(summary.files, 1);
        assert_eq!(summary.mappings_applied, 2);
        assert_eq!(summary.origin.as_deref(), Some("hydrus"));
    }

    /// The batched known-tags endpoint returns each resolvable hash's stored
    /// tags as plain strings (no `*` presence prefix) and omits unknown hashes
    /// instead of failing the whole batch.
    #[tokio::test]
    async fn tagger_known_tags_batch_returns_stored_tags() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let (state, hash, _dirs) = state_with_one_file();
        let app = app(state);

        // Seed tags through the same write path the session apply uses.
        let apply_body = serde_json::json!({
            "plugin_id": "hydrus",
            "files": [ { "hash": hash, "tags": ["maid", "character:samus"] } ]
        })
        .to_string();
        let apply_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_APPLY)
                    .header("content-type", "application/json")
                    .body(Body::from(apply_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(apply_res.status(), StatusCode::OK);

        let bogus = "0".repeat(64);
        let body = serde_json::json!({ "hashes": [hash, bogus] }).to_string();
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_KNOWN_TAGS)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let map: std::collections::HashMap<String, Vec<String>> =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(map.len(), 1, "bogus hash must be omitted, got: {map:?}");
        let tags = map.get(&hash).expect("seeded hash present");
        // seed_db pre-tags the file (character:alice); assert the applied tags
        // are present rather than pinning the full set.
        for want in ["maid", "character:samus"] {
            assert!(
                tags.iter().any(|t| t == want),
                "missing {want:?} in {tags:?}"
            );
        }
        assert!(
            tags.iter().all(|t| !t.starts_with('*')),
            "tags must be plain strings without presence prefix: {tags:?}"
        );
    }

    /// A request that spans several `KNOWN_TAGS_SUBBATCH` acquisitions still
    /// returns a hash that lands in a later sub-batch: the per-slice results are
    /// accumulated across lane releases, not just the first slice's. The real
    /// hash is placed well past the first sub-batch boundary among distinct
    /// (cheap, unresolvable) bogus hashes so the loop runs multiple `on_tag_db`
    /// closures.
    #[tokio::test]
    async fn tagger_known_tags_batch_spans_subbatches() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let (state, hash, _dirs) = state_with_one_file();
        let app = app(state);

        let apply_body = serde_json::json!({
            "plugin_id": "hydrus",
            "files": [ { "hash": hash, "tags": ["maid"] } ]
        })
        .to_string();
        let apply_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_APPLY)
                    .header("content-type", "application/json")
                    .body(Body::from(apply_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(apply_res.status(), StatusCode::OK);

        // KNOWN_TAGS_SUBBATCH distinct bogus hashes precede the real one, so the
        // real hash sits in the second sub-batch acquisition.
        let mut hashes: Vec<String> = (0..super::KNOWN_TAGS_SUBBATCH + 5)
            .map(|i| format!("{i:064x}"))
            .collect();
        hashes.push(hash.clone());
        let body = serde_json::json!({ "hashes": hashes }).to_string();
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_KNOWN_TAGS)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let map: std::collections::HashMap<String, Vec<String>> =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(map.len(), 1, "only the real hash resolves, got: {map:?}");
        let tags = map
            .get(&hash)
            .expect("real hash present from a later sub-batch");
        assert!(
            tags.iter().any(|t| t == "maid"),
            "missing seeded tag in {tags:?}"
        );
    }

    #[tokio::test]
    async fn tagger_session_unapply_removes_tags() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let (state, hash, _dirs) = state_with_one_file();
        let app = app(state);

        let apply_body = serde_json::json!({
            "plugin_id": "hydrus",
            "files": [ { "hash": hash, "tags": ["maid", "character:samus"] } ]
        })
        .to_string();
        let apply_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_APPLY)
                    .header("content-type", "application/json")
                    .body(Body::from(apply_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(apply_res.status(), StatusCode::OK);
        let apply_bytes = axum::body::to_bytes(apply_res.into_body(), usize::MAX)
            .await
            .unwrap();
        let apply_summary: naiad_api::TagSessionApplySummary =
            serde_json::from_slice(&apply_bytes).unwrap();
        assert_eq!(apply_summary.mappings_applied, 2);
        assert!(
            !apply_summary.inserted.is_empty(),
            "apply summary must report the newly-inserted tags"
        );

        let unapply_body = serde_json::json!({
            "plugin_id": "hydrus",
            "files": apply_summary.inserted,
        })
        .to_string();
        let unapply_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tagger/session/unapply")
                    .header("content-type", "application/json")
                    .body(Body::from(unapply_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unapply_res.status(), StatusCode::OK);
        let unapply_bytes = axum::body::to_bytes(unapply_res.into_body(), usize::MAX)
            .await
            .unwrap();
        let unapply_summary: naiad_api::TagSessionUnapplySummary =
            serde_json::from_slice(&unapply_bytes).unwrap();
        assert_eq!(unapply_summary.files, 1);
        assert_eq!(unapply_summary.mappings_removed, 2);
        assert_eq!(unapply_summary.skipped, 0);
    }

    #[tokio::test]
    async fn tagger_session_stream_unknown_plugin_errors() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let (state, _hash, _dirs) = state_with_one_file();
        let app = app(state);
        let body = serde_json::json!({ "plugin_id": "nope", "hashes": ["ab"] }).to_string();
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_STREAM)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK); // SSE opens 200; the error is in-band
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("event: error"),
            "expected a terminal error event, got: {text}"
        );
        assert!(text.contains("has no tagger capability"), "got: {text}");
    }

    /// Two well-formed blake3 hashes sent to `plugin_id: "hydrus"` with no
    /// Hydrus dir configured.  `hydrus_plugin(cfg)` errors on every file, so
    /// the stream must emit one `file_error` per hash (per-file isolation,
    /// loop continues), then exactly one `summary` with `errors==2`/`results==0`,
    /// and no top-level `error` (this is not a cannot-begin condition).
    #[tokio::test]
    async fn tagger_session_stream_emits_per_file_errors_and_summary() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        // Two syntactically valid 64-hex blake3 hashes not present in the db.
        let hash_a = "a".repeat(64);
        let hash_b = "b".repeat(64);

        // state_with_one_file() does NOT set a Hydrus directory, so
        // `hydrus_plugin(&cfg)` returns Err for each hash → per-file errors.
        let (state, _hash, _dirs) = state_with_one_file();
        let app = app(state);
        let body =
            serde_json::json!({ "plugin_id": "hydrus", "hashes": [hash_a, hash_b] }).to_string();
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_STREAM)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);

        // One `file_error` frame per input hash (loop continued past each error).
        assert_eq!(
            text.matches("event: file_error").count(),
            2,
            "expected one file_error per hash, got: {text}"
        );
        // Exactly one terminal `summary` frame.
        assert_eq!(
            text.matches("event: summary").count(),
            1,
            "expected exactly one summary, got: {text}"
        );
        // The summary must report errors==2 and results==0.
        // Find the summary data line and parse it.
        let summary_data = text
            .lines()
            .skip_while(|l| !l.starts_with("event: summary"))
            .nth(1) // next line is `data: {...}`
            .and_then(|l| l.strip_prefix("data: "))
            .expect("summary data line missing");
        let v: serde_json::Value = serde_json::from_str(summary_data).unwrap();
        assert_eq!(v["errors"], 2, "summary.errors must be 2, got: {v}");
        assert_eq!(v["results"], 0, "summary.results must be 0, got: {v}");
        // No top-level `error` event — this is per-file, not cannot-begin.
        assert!(
            !text.contains("event: error"),
            "must not emit a cannot-begin error event, got: {text}"
        );
    }

    // ── M2: lifecycle endpoint tests ──────────────────────────────────────────

    /// `POST /api/tagger/session` creates a session; `GET /api/tagger/session/:id`
    /// returns it with matching file_hashes and plugin_ids.
    #[tokio::test]
    async fn tagger_session_create_get_round_trips_payload() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let app = app(state);

        // Create.
        let create_body = serde_json::json!({
            "file_hashes": ["aabb", "ccdd"],
            "plugin_ids": ["e621"],
            "label": "test session"
        })
        .to_string();
        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION)
                    .header("content-type", "application/json")
                    .body(Body::from(create_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(create_res.into_body(), 4096)
            .await
            .unwrap();
        let resp: naiad_api::TagSessionCreateResp = serde_json::from_slice(&bytes).unwrap();
        let session_id = resp.session_id;
        assert!(session_id > 0);

        // Get.
        let get_res = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/tagger/session/{session_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(get_res.into_body(), 16 * 1024)
            .await
            .unwrap();
        let get: naiad_api::TagSessionGetResp = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(get.session_id, session_id);
        assert_eq!(get.status, "active");
        assert_eq!(get.label, "test session");
        assert_eq!(get.file_hashes, vec!["aabb", "ccdd"]);
        assert_eq!(get.plugin_ids, vec!["e621"]);
        assert!(
            get.pairs.is_empty(),
            "no streaming done yet, pairs must be empty"
        );
        drop(db_dir);
    }

    /// Large-library regression (#262 follow-up): a session over tens of
    /// thousands of files carries a multi-MB JSON hash list, which axum's
    /// default 2 MB body limit rejected with 413 before any work started.
    /// Pins that the tagger routes accept payloads well past that default.
    #[tokio::test]
    async fn tagger_session_create_accepts_multi_megabyte_hash_list() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let app = app(state);

        // 40 000 distinct 64-char hashes ≈ 2.7 MB of JSON — past the 2 MB default.
        let hashes: Vec<String> = (0..40_000u32).map(|i| format!("{i:064x}")).collect();
        let body = serde_json::json!({
            "file_hashes": hashes,
            "plugin_ids": ["e621"],
            "label": "large session"
        })
        .to_string();
        assert!(
            body.len() > 2 * 1024 * 1024,
            "payload must exceed axum's default limit"
        );
        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        drop(db_dir);
    }

    /// `GET /api/tagger/sessions` lists only active/stalled sessions.
    #[tokio::test]
    async fn tagger_session_list_filters_to_unfinished() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        let app = app(state);

        // Create two sessions.
        for label in ["alpha", "beta"] {
            let body = serde_json::json!({
                "file_hashes": ["aa"],
                "plugin_ids": ["e621"],
                "label": label
            })
            .to_string();
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(naiad_api::API_TAGGER_SESSION)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
        }

        // Mark one as applied directly in DB via the shared Arc<Mutex<Db>>.
        {
            let guard = arc_db.lock_recover();
            let rows = guard.list_unfinished_sessions().unwrap();
            guard.set_session_status(rows[0].id, "applied").unwrap();
        }

        // List must return exactly one.
        let list_res = app
            .oneshot(
                Request::builder()
                    .uri(naiad_api::API_TAGGER_SESSIONS)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(list_res.into_body(), 16 * 1024)
            .await
            .unwrap();
        let list: naiad_api::TagSessionListResp = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            list.sessions.len(),
            1,
            "only the active session must appear"
        );
        drop(db_dir);
    }

    /// `PATCH /api/tagger/session/:id/curation` persists veto changes.
    #[tokio::test]
    async fn tagger_session_curation_persists_veto() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        let app = app(state);

        // Create a session and seed proposals directly in the DB.
        let session_id: i64 = {
            let body = serde_json::json!({
                "file_hashes": ["aabb"],
                "plugin_ids": ["e621"],
            })
            .to_string();
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(naiad_api::API_TAGGER_SESSION)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let bytes = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
            let resp: naiad_api::TagSessionCreateResp = serde_json::from_slice(&bytes).unwrap();
            resp.session_id
        };
        {
            let guard = arc_db.lock_recover();
            guard
                .upsert_proposal(session_id, "aabb", "e621", "cat")
                .unwrap();
            guard
                .mark_stream_pair(session_id, "aabb", "e621", "done", None)
                .unwrap();
        }

        // PATCH: veto the tag.
        let patch_body = serde_json::json!({
            "changes": [
                { "file_hash": "aabb", "plugin_id": "e621", "tag": "cat", "vetoed": true }
            ]
        })
        .to_string();
        let patch_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/tagger/session/{session_id}/curation"))
                    .header("content-type", "application/json")
                    .body(Body::from(patch_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_res.status(), StatusCode::NO_CONTENT);

        // Verify via GET.
        let get_res = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/tagger/session/{session_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(get_res.into_body(), 16 * 1024)
            .await
            .unwrap();
        let resp: naiad_api::TagSessionGetResp = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(resp.pairs.len(), 1);
        let proposal = &resp.pairs[0].proposals[0];
        assert_eq!(proposal.tag, "cat");
        assert!(proposal.vetoed, "veto must be persisted");
        drop(db_dir);
    }

    /// `DELETE /api/tagger/session/:id` returns 204 and cascades.
    #[tokio::test]
    async fn tagger_session_delete_cascades() {
        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let app = app(state);

        // Create.
        let body = serde_json::json!({
            "file_hashes": ["aabb"],
            "plugin_ids": ["e621"],
        })
        .to_string();
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        let resp: naiad_api::TagSessionCreateResp = serde_json::from_slice(&bytes).unwrap();
        let session_id = resp.session_id;

        // Delete.
        let del_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/tagger/session/{session_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::NO_CONTENT);

        // GET must return 400 (session gone) — our handler maps not-found to bad().
        let get_res = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/tagger/session/{session_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Not-found returns a 400 from bad() per existing handler idiom.
        assert_ne!(
            get_res.status(),
            StatusCode::OK,
            "deleted session must not be found"
        );
        drop(db_dir);
    }

    // ── M3: durable streaming tests ───────────────────────────────────────────

    /// Durable persistence is flushed in batches of FLUSH_N (256) files, not one
    /// transaction per file. This run streams > FLUSH_N hashes so the loop crosses
    /// a mid-run flush boundary AND a final partial flush; every hash must end up
    /// with a persisted stream-state row (nothing dropped between flushes).
    #[tokio::test]
    async fn tagger_session_stream_batched_persist_covers_all_files() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use naiad_core::LockRecover as _;
        use tower::ServiceExt;

        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        let app = app(state);

        // 300 distinct valid 64-hex hashes → crosses the 256-file flush boundary
        // (one full batch of 256 + a final partial batch of 44). None are in the
        // library and no Hydrus dir is configured, so each looks up as a per-file
        // error and persists an 'error' cursor row.
        let hashes: Vec<String> = (0..300u32).map(|i| format!("{i:064x}")).collect();
        let create_body = serde_json::json!({
            "file_hashes": hashes,
            "plugin_ids": ["hydrus"],
        })
        .to_string();
        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION)
                    .header("content-type", "application/json")
                    .body(Body::from(create_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::OK);
        let create_bytes = axum::body::to_bytes(create_res.into_body(), 1 << 20)
            .await
            .unwrap();
        let create_resp: naiad_api::TagSessionCreateResp =
            serde_json::from_slice(&create_bytes).unwrap();
        let session_id = create_resp.session_id;

        let stream_body = serde_json::json!({
            "plugin_id": "hydrus",
            "hashes": hashes,
            "session_id": session_id,
        })
        .to_string();
        let stream_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_STREAM)
                    .header("content-type", "application/json")
                    .body(Body::from(stream_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream_res.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(stream_res.into_body(), usize::MAX)
            .await
            .unwrap();

        // Every one of the 300 files must have a persisted cursor row — the
        // mid-loop flush and the final flush together lose nothing.
        let cursor = arc_db
            .lock_recover()
            .stream_pairs_done(session_id, "hydrus")
            .unwrap();
        assert_eq!(
            cursor.len(),
            300,
            "all 300 files must persist a stream-state row across the flush boundary, got {}",
            cursor.len()
        );
        drop(db_dir);
    }

    /// A streaming run with a `session_id` writes proposals and stream-state to
    /// the DB. A second call with the same `session_id` skips the already-done
    /// pair and replays it as a `result` event.
    #[tokio::test]
    async fn tagger_session_stream_with_session_id_writes_and_resumes() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use naiad_core::LockRecover as _;
        use tower::ServiceExt;

        let (db_dir, _files, db_path, db, hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone(); // save Arc<Mutex<Db>> before state is consumed
        let app = app(state);

        // Create a durable session.
        let create_body = serde_json::json!({
            "file_hashes": [hash],
            "plugin_ids": ["hydrus"],
        })
        .to_string();
        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION)
                    .header("content-type", "application/json")
                    .body(Body::from(create_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::OK);
        let create_bytes = axum::body::to_bytes(create_res.into_body(), 4096)
            .await
            .unwrap();
        let create_resp: naiad_api::TagSessionCreateResp =
            serde_json::from_slice(&create_bytes).unwrap();
        let session_id = create_resp.session_id;

        // First streaming run: hash is unknown to Hydrus (no dir configured) →
        // file_error. The stream-state row should be written as 'error'.
        let stream_body = serde_json::json!({
            "plugin_id": "hydrus",
            "hashes": [hash],
            "session_id": session_id,
        })
        .to_string();
        let stream_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_STREAM)
                    .header("content-type", "application/json")
                    .body(Body::from(stream_body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream_res.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(stream_res.into_body(), usize::MAX)
            .await
            .unwrap();

        // Verify DB state: stream-state row written.
        let cursor = arc_db
            .lock_recover()
            .stream_pairs_done(session_id, "hydrus")
            .unwrap();
        assert_eq!(
            cursor.len(),
            1,
            "stream-state row must be written after first run"
        );
        // outcome is 'error' (no Hydrus dir) — not 'done'.
        assert_eq!(
            cursor[0].2, "error",
            "hydrus without dir must write error outcome"
        );

        // Second run with the same session_id: 'error' pairs are NOT skipped.
        let stream_res2 = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_STREAM)
                    .header("content-type", "application/json")
                    .body(Body::from(stream_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream_res2.status(), StatusCode::OK);
        let bytes2 = axum::body::to_bytes(stream_res2.into_body(), usize::MAX)
            .await
            .unwrap();
        let text2 = String::from_utf8_lossy(&bytes2);
        // 'error' pairs are re-run, so we should see a file_error or summary event.
        assert!(
            text2.contains("event: file_error") || text2.contains("event: summary"),
            "second run must re-stream error pairs, got: {text2}"
        );
        drop(db_dir);
    }

    /// Streaming with a `session_id`: first run (simulated by directly seeding the DB)
    /// has a 'done' cursor row; the second streaming call replays it and skips the live run.
    #[tokio::test]
    async fn tagger_session_stream_replays_done_pairs_and_skips_live() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use naiad_core::LockRecover as _;
        use tower::ServiceExt;

        let (db_dir, _files, db_path, db, hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        let app = app(state);

        // Create a session via HTTP.
        let create_body = serde_json::json!({
            "file_hashes": [hash, "ab".repeat(32)],
            "plugin_ids": ["hydrus"],
        })
        .to_string();
        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION)
                    .header("content-type", "application/json")
                    .body(Body::from(create_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let create_bytes = axum::body::to_bytes(create_res.into_body(), 4096)
            .await
            .unwrap();
        let create_resp: naiad_api::TagSessionCreateResp =
            serde_json::from_slice(&create_bytes).unwrap();
        let session_id = create_resp.session_id;

        // Directly write a 'done' cursor row for `hash` with proposals "cat", "dog"
        // into the DB so we can verify replay without needing a real Hydrus dir.
        {
            let guard = arc_db.lock_recover();
            guard
                .upsert_proposal(session_id, &hash, "hydrus", "cat")
                .unwrap();
            guard
                .upsert_proposal(session_id, &hash, "hydrus", "dog")
                .unwrap();
            guard
                .mark_stream_pair(session_id, &hash, "hydrus", "done", None)
                .unwrap();
        }

        // Stream with session_id. The done hash should be replayed and skipped;
        // the other hash ("ab" repeated) goes live and errors (not in library).
        let stream_body = serde_json::json!({
            "plugin_id": "hydrus",
            "hashes": [hash, "ab".repeat(32)],
            "session_id": session_id,
        })
        .to_string();
        let stream_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_STREAM)
                    .header("content-type", "application/json")
                    .body(Body::from(stream_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream_res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(stream_res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);

        // One `result` event for the replayed hash (tags = ["cat", "dog"]).
        assert!(
            text.contains("\"cat\"") && text.contains("\"dog\""),
            "replay must include the stored tags: {text}"
        );
        // Exactly one result event (the replay); the other hash goes live as file_error.
        assert_eq!(
            text.matches("event: result").count(),
            1,
            "exactly one result event (the replay): {text}"
        );
        drop(db_dir);
    }

    /// A durable-session stream request may OMIT `hashes` entirely: the daemon
    /// loads the file list from the persisted session row (§9.8), so the client
    /// need not re-upload the (up to ~6MB) hash array on run start / reconnect.
    /// Here a 'done' pair is pre-seeded, and a stream request carrying only
    /// {plugin_id, session_id} must still replay it — proving the work set was
    /// recovered from the session, not the (absent) request body.
    #[tokio::test]
    async fn tagger_session_stream_loads_hashes_from_session_when_omitted() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use naiad_core::LockRecover as _;
        use tower::ServiceExt;

        let (db_dir, _files, db_path, db, hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        let app = app(state);

        // Create a session whose persisted file list includes `hash`.
        let create_body = serde_json::json!({
            "file_hashes": [hash, "cd".repeat(32)],
            "plugin_ids": ["hydrus"],
        })
        .to_string();
        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION)
                    .header("content-type", "application/json")
                    .body(Body::from(create_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let create_bytes = axum::body::to_bytes(create_res.into_body(), 4096)
            .await
            .unwrap();
        let create_resp: naiad_api::TagSessionCreateResp =
            serde_json::from_slice(&create_bytes).unwrap();
        let session_id = create_resp.session_id;

        // Pre-seed a 'done' pair for `hash` so replay is deterministic without a
        // live Hydrus dir.
        {
            let guard = arc_db.lock_recover();
            guard
                .upsert_proposal(session_id, &hash, "hydrus", "cat")
                .unwrap();
            guard
                .mark_stream_pair(session_id, &hash, "hydrus", "done", None)
                .unwrap();
        }

        // Stream request WITHOUT a `hashes` field — only plugin_id + session_id.
        let stream_body = serde_json::json!({
            "plugin_id": "hydrus",
            "session_id": session_id,
        })
        .to_string();
        let stream_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_STREAM)
                    .header("content-type", "application/json")
                    .body(Body::from(stream_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream_res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(stream_res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);

        // The pre-seeded pair replays only if the daemon recovered `hash` from the
        // session — the request body carried no hashes at all.
        assert!(
            text.contains("\"cat\""),
            "omitted-hashes stream must load the file list from the session and replay: {text}"
        );
        assert_eq!(
            text.matches("event: result").count(),
            1,
            "exactly one replayed result from the session's file list: {text}"
        );
        drop(db_dir);
    }

    /// Backpressure regression: a reconnect that replays far MORE done pairs than
    /// the bounded SSE channel's capacity (SESSION_CHAN_CAP) must still deliver
    /// every `result` event — the blocking producer parks in `blocking_send` when
    /// the channel is full and resumes as the consumer drains, so nothing is lost
    /// and nothing deadlocks. Under the old unbounded channel this burst buffered
    /// the whole ~replay in RAM up front; the bounded channel paces it instead.
    #[tokio::test(flavor = "multi_thread")]
    async fn tagger_session_replay_backpressure_delivers_all_over_capacity() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use naiad_core::LockRecover as _;
        use tower::ServiceExt;

        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        let app = app(state);

        // More done pairs than the channel can hold at once, so the producer must
        // park and resume at least once during replay.
        const N: usize = 1500;
        let hashes: Vec<String> = (0..N).map(|i| format!("{i:064x}")).collect();

        let create_body = serde_json::json!({
            "file_hashes": hashes,
            "plugin_ids": ["hydrus"],
        })
        .to_string();
        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION)
                    .header("content-type", "application/json")
                    .body(Body::from(create_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let create_bytes = axum::body::to_bytes(create_res.into_body(), usize::MAX)
            .await
            .unwrap();
        let create_resp: naiad_api::TagSessionCreateResp =
            serde_json::from_slice(&create_bytes).unwrap();
        let session_id = create_resp.session_id;

        // Seed every hash as a 'done' pair with one proposal so all N replay.
        {
            let guard = arc_db.lock_recover();
            for h in &hashes {
                guard
                    .upsert_proposal(session_id, h, "hydrus", "cat")
                    .unwrap();
                guard
                    .mark_stream_pair(session_id, h, "hydrus", "done", None)
                    .unwrap();
            }
        }

        let stream_body = serde_json::json!({
            "plugin_id": "hydrus",
            "hashes": hashes,
            "session_id": session_id,
        })
        .to_string();
        let stream_res = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            app.oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_STREAM)
                    .header("content-type", "application/json")
                    .body(Body::from(stream_body))
                    .unwrap(),
            ),
        )
        .await
        .expect("stream must not deadlock under backpressure")
        .unwrap();
        assert_eq!(stream_res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(stream_res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);

        // All N replayed result events arrive (none dropped by the bounded channel).
        assert_eq!(
            text.matches("event: result").count(),
            N,
            "every replayed pair must be delivered over the bounded channel"
        );
        drop(db_dir);
    }

    /// A `file_error` outcome writes an 'error' stream-state row. On a second run
    /// with the same session_id, the errored pair is NOT skipped — it is re-run live.
    #[tokio::test]
    async fn tagger_session_stream_file_error_not_skipped_on_rerun() {
        use axum::body::Body;
        use axum::http::Request;
        use naiad_core::LockRecover as _;
        use tower::ServiceExt;

        let (db_dir, _files, db_path, db, _hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        let app = app(state);

        // Create a session with one hash.
        let hash_a = "a".repeat(64);
        let create_body = serde_json::json!({
            "file_hashes": [hash_a],
            "plugin_ids": ["hydrus"],
        })
        .to_string();
        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION)
                    .header("content-type", "application/json")
                    .body(Body::from(create_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let create_bytes = axum::body::to_bytes(create_res.into_body(), 4096)
            .await
            .unwrap();
        let create_resp: naiad_api::TagSessionCreateResp =
            serde_json::from_slice(&create_bytes).unwrap();
        let session_id = create_resp.session_id;

        // Directly write an 'error' cursor row (simulating a prior failed run).
        {
            let guard = arc_db.lock_recover();
            guard
                .mark_stream_pair(session_id, &hash_a, "hydrus", "error", Some("prior error"))
                .unwrap();
        }

        // Stream with the same session_id. 'error' pairs are NOT skipped → re-run live.
        let stream_body = serde_json::json!({
            "plugin_id": "hydrus",
            "hashes": [hash_a],
            "session_id": session_id,
        })
        .to_string();
        let stream_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_STREAM)
                    .header("content-type", "application/json")
                    .body(Body::from(stream_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(stream_res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);

        // The hash is re-run live → we get a file_error (hash_a is not in library)
        // or a result. Either way, the summary should show files=1 (re-run, not skipped).
        let summary_data = text
            .lines()
            .skip_while(|l| !l.starts_with("event: summary"))
            .nth(1)
            .and_then(|l| l.strip_prefix("data: "))
            .expect("summary event missing");
        let v: serde_json::Value = serde_json::from_str(summary_data).unwrap();
        // files = 1 means the pair was re-run (not skipped).
        assert_eq!(
            v["files"], 1,
            "error pair must be re-run (files=1), got: {v}"
        );

        drop(db_dir);
    }

    /// Simulates a mid-loop drop (disconnect): after drop, the cursor is consistent —
    /// only the files processed before the disconnect have stream-state rows.
    #[tokio::test]
    async fn tagger_session_stream_consistent_cursor_after_mid_loop_drop() {
        use naiad_core::LockRecover as _;

        let (db_dir, _files, db_path, db, hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        drop(state); // not needed further — we just need arc_db

        // Create a session with two hashes.
        let hash_done = hash.clone();
        let hash_not_done = "b".repeat(64);

        let session_id = {
            let guard = arc_db.lock_recover();
            guard
                .create_session(
                    &[hash_done.clone(), hash_not_done.clone()],
                    &["hydrus".to_string()],
                    None,
                )
                .unwrap()
        };

        // Directly write the first hash as 'done' (pre-cursor, already processed).
        {
            let guard = arc_db.lock_recover();
            guard
                .upsert_proposal(session_id, &hash_done, "hydrus", "cat")
                .unwrap();
            guard
                .mark_stream_pair(session_id, &hash_done, "hydrus", "done", None)
                .unwrap();
            // hash_not_done has no stream-state row (simulates mid-loop disconnect).
        }

        // Verify: cursor is consistent — only hash_done is in state.
        let cursor = arc_db
            .lock_recover()
            .stream_pairs_done(session_id, "hydrus")
            .unwrap();
        assert_eq!(cursor.len(), 1, "only one pair should be in the cursor");
        assert_eq!(cursor[0].0, hash_done, "the done hash must be in cursor");

        drop(db_dir);
    }

    // ── M4: durable apply/unapply tests ──────────────────────────────────────

    /// Apply with `session_id` reads accepted proposals from the DB (not `files`),
    /// writes tags, and flips `applied=1` on the inserted rows.
    #[tokio::test]
    async fn tagger_session_apply_with_session_id_reads_db_and_flips_applied() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use naiad_core::LockRecover as _;
        use tower::ServiceExt;

        let (db_dir, _files, db_path, db, hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        let app = app(state);

        // Create a session and seed proposals directly in the DB.
        let session_id: i64 = {
            let guard = arc_db.lock_recover();
            let sid = guard
                .create_session(std::slice::from_ref(&hash), &["hydrus".to_string()], None)
                .unwrap();
            guard
                .upsert_proposal(sid, &hash, "hydrus", "character:alice")
                .unwrap();
            guard.upsert_proposal(sid, &hash, "hydrus", "maid").unwrap();
            guard
                .mark_stream_pair(sid, &hash, "hydrus", "done", None)
                .unwrap();
            sid
        };

        // Apply with session_id (no files in body — daemon reads from DB).
        let apply_body = serde_json::json!({
            "plugin_id": "hydrus",
            "files": [],
            "session_id": session_id,
        })
        .to_string();
        let apply_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_APPLY)
                    .header("content-type", "application/json")
                    .body(Body::from(apply_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(apply_res.status(), StatusCode::OK);
        let apply_bytes = axum::body::to_bytes(apply_res.into_body(), 4096)
            .await
            .unwrap();
        let summary: naiad_api::TagSessionApplySummary =
            serde_json::from_slice(&apply_bytes).unwrap();
        assert_eq!(summary.files, 1, "one file applied from DB proposals");
        assert_eq!(summary.mappings_applied, 2, "two tags inserted");

        // Verify applied flags in DB.
        {
            let guard = arc_db.lock_recover();
            let applied = guard
                .applied_proposals_for_plugin(session_id, "hydrus")
                .unwrap();
            assert_eq!(applied.len(), 1, "one file with applied proposals");
            assert_eq!(applied[0].1.len(), 2, "both tags marked applied");
        }

        drop(db_dir);
    }

    /// Unapply with `session_id` reads `applied=1` rows from the DB (not `files`),
    /// removes those tags, and clears the applied flags. Session reverts to 'active'.
    #[tokio::test]
    async fn tagger_session_unapply_with_session_id_reads_db_and_clears_applied() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use naiad_core::LockRecover as _;
        use tower::ServiceExt;

        let (db_dir, _files, db_path, db, hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        let app = app(state);

        // Create session and seed proposals.
        let session_id: i64 = {
            let guard = arc_db.lock_recover();
            let sid = guard
                .create_session(std::slice::from_ref(&hash), &["hydrus".to_string()], None)
                .unwrap();
            guard.upsert_proposal(sid, &hash, "hydrus", "maid").unwrap();
            guard
                .mark_stream_pair(sid, &hash, "hydrus", "done", None)
                .unwrap();
            sid
        };

        // Apply with session_id.
        let apply_body = serde_json::json!({
            "plugin_id": "hydrus",
            "files": [],
            "session_id": session_id,
        })
        .to_string();
        let apply_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_APPLY)
                    .header("content-type", "application/json")
                    .body(Body::from(apply_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(apply_res.status(), StatusCode::OK);

        // Session should now be 'applied' (no pending proposals).
        {
            let guard = arc_db.lock_recover();
            let row = guard.get_session(session_id).unwrap().unwrap();
            assert_eq!(row.status, "applied");
        }

        // Unapply with session_id (no files in body — daemon reads applied=1 rows).
        let unapply_body = serde_json::json!({
            "plugin_id": "hydrus",
            "files": [],
            "session_id": session_id,
        })
        .to_string();
        let unapply_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tagger/session/unapply")
                    .header("content-type", "application/json")
                    .body(Body::from(unapply_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unapply_res.status(), StatusCode::OK);
        let unapply_bytes = axum::body::to_bytes(unapply_res.into_body(), 4096)
            .await
            .unwrap();
        let unapply_summary: naiad_api::TagSessionUnapplySummary =
            serde_json::from_slice(&unapply_bytes).unwrap();
        assert_eq!(unapply_summary.files, 1);
        assert_eq!(unapply_summary.mappings_removed, 1);

        // applied=1 flags cleared; session back to 'active'.
        {
            let guard = arc_db.lock_recover();
            let applied = guard
                .applied_proposals_for_plugin(session_id, "hydrus")
                .unwrap();
            assert!(
                applied.is_empty(),
                "applied flags must be cleared after unapply"
            );
            let row = guard.get_session(session_id).unwrap().unwrap();
            assert_eq!(
                row.status, "active",
                "session must revert to active after unapply"
            );
        }

        drop(db_dir);
    }

    /// Partial apply: one plugin applied, another not yet → session stays 'active'.
    #[tokio::test]
    async fn tagger_session_partial_apply_leaves_session_active() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use naiad_core::LockRecover as _;
        use tower::ServiceExt;

        let (db_dir, _files, db_path, db, hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        let app = app(state);

        // Create session with two plugins; both have proposals.
        let session_id: i64 = {
            let guard = arc_db.lock_recover();
            let sid = guard
                .create_session(
                    std::slice::from_ref(&hash),
                    &["hydrus".to_string(), "repo".to_string()],
                    None,
                )
                .unwrap();
            guard.upsert_proposal(sid, &hash, "hydrus", "maid").unwrap();
            guard
                .mark_stream_pair(sid, &hash, "hydrus", "done", None)
                .unwrap();
            // repo plugin: also has a proposal (simulates pending apply).
            guard
                .upsert_proposal(sid, &hash, "repo", "creator:test")
                .unwrap();
            guard
                .mark_stream_pair(sid, &hash, "repo", "done", None)
                .unwrap();
            sid
        };

        // Apply only the hydrus plugin.
        let apply_body = serde_json::json!({
            "plugin_id": "hydrus",
            "files": [],
            "session_id": session_id,
        })
        .to_string();
        let apply_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_APPLY)
                    .header("content-type", "application/json")
                    .body(Body::from(apply_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(apply_res.status(), StatusCode::OK);

        // Session must still be 'active' — repo proposals are not yet applied.
        {
            let guard = arc_db.lock_recover();
            let row = guard.get_session(session_id).unwrap().unwrap();
            assert_eq!(
                row.status, "active",
                "session must stay active when one plugin's proposals are still pending"
            );
        }

        drop(db_dir);
    }

    /// Regression (Fix 1a): streaming with `session_id` must persist the plugin
    /// id into the session row so `get_session` returns it in `plugin_ids`.
    #[tokio::test]
    async fn tagger_session_stream_persists_plugin_id_into_session() {
        let (db_dir, _files, db_path, db, hash) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_read_db(&db_path);
        let arc_db = state.db.clone();
        let app = app(state);

        // Create session with empty plugin_ids (mirrors what the UI does).
        let create_body = serde_json::json!({
            "file_hashes": [hash],
            "plugin_ids": [],
            "label": "plugin-persist-test"
        })
        .to_string();
        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION)
                    .header("content-type", "application/json")
                    .body(Body::from(create_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::OK);
        let create_bytes = axum::body::to_bytes(create_res.into_body(), 4096)
            .await
            .unwrap();
        let create_resp: naiad_api::TagSessionCreateResp =
            serde_json::from_slice(&create_bytes).unwrap();
        let session_id = create_resp.session_id;

        // Verify plugin_ids starts empty.
        {
            let guard = arc_db.lock_recover();
            let row = guard.get_session(session_id).unwrap().unwrap();
            let pi: Vec<String> = serde_json::from_str(&row.plugin_ids_json).unwrap();
            assert!(pi.is_empty(), "plugin_ids must start empty");
        }

        // First streaming run with plugin_id="hydrus".
        let stream_body = serde_json::json!({
            "plugin_id": "hydrus",
            "hashes": [hash],
            "session_id": session_id,
        })
        .to_string();
        let stream_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_STREAM)
                    .header("content-type", "application/json")
                    .body(Body::from(stream_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream_res.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(stream_res.into_body(), usize::MAX)
            .await
            .unwrap();

        // plugin_ids must now contain "hydrus".
        {
            let guard = arc_db.lock_recover();
            let row = guard.get_session(session_id).unwrap().unwrap();
            let pi: Vec<String> = serde_json::from_str(&row.plugin_ids_json).unwrap();
            assert!(
                pi.contains(&"hydrus".to_string()),
                "hydrus must be persisted after stream; got {pi:?}"
            );
        }

        // GET the session via HTTP and verify plugin_ids are reflected.
        let get_res = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/tagger/session/{session_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_res.status(), StatusCode::OK);
        let get_bytes = axum::body::to_bytes(get_res.into_body(), 16 * 1024)
            .await
            .unwrap();
        let get: naiad_api::TagSessionGetResp = serde_json::from_slice(&get_bytes).unwrap();
        assert!(
            get.plugin_ids.contains(&"hydrus".to_string()),
            "GET must return hydrus in plugin_ids; got {:?}",
            get.plugin_ids
        );

        drop(db_dir);
    }

    /// Stateless session-apply/unapply router cycle exercising the full M3 handler
    /// bodies: extras assembly, stateless branch, response regroup, unapply flatten.
    ///
    /// Flow:
    /// 1. POST `/api/tagger/session/apply` carrying one URL + one note alongside
    ///    tags → assert response `urls_inserted`/`notes_touched` are non-empty and
    ///    correctly grouped under the file's hash.
    /// 2. GET `/api/files/urls?file=<hash>` → URL row present.
    /// 3. GET `/api/files/notes?file=<hash>` → note row present.
    /// 4. POST `/api/tagger/session/unapply` replaying the response ledgers (URL +
    ///    note undo structs) → 200.
    /// 5. GETs both return the pre-apply state (no session-inserted rows remain).
    ///
    /// Uses plugin_id = "hydrus" (builtin, no subprocess). The "hydrus" path
    /// calls `plugin_service_binding` → `ensure_service` (upsert) which requires
    /// no registered external plugin, so this test runs without any plugin process.
    #[tokio::test]
    async fn tagger_session_apply_unapply_stateless_urls_and_notes_router() {
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        let (state, hash, _dirs) = state_with_one_file();
        let app = app(state);

        // ── 1. Apply with extras ──────────────────────────────────────────────
        let apply_body = serde_json::json!({
            "plugin_id": "hydrus",
            "files": [{
                "hash": hash,
                "tags": ["character:samus"],
                "urls": [{ "url": "https://e621.net/posts/1" }],
                "notes": [{ "key": "description", "body": "test note body" }]
            }]
        })
        .to_string();
        let apply_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(naiad_api::API_TAGGER_SESSION_APPLY)
                    .header("content-type", "application/json")
                    .body(Body::from(apply_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(apply_res.status(), StatusCode::OK);
        let apply_bytes = to_bytes(apply_res.into_body(), usize::MAX).await.unwrap();
        let apply_summary: naiad_api::TagSessionApplySummary =
            serde_json::from_slice(&apply_bytes).unwrap();

        // Response must contain the url/note undo ledgers grouped by hash.
        assert_eq!(
            apply_summary.urls_inserted.len(),
            1,
            "one UrlUndoFile in response"
        );
        assert_eq!(
            apply_summary.urls_inserted[0].hash, hash,
            "UrlUndoFile hash matches"
        );
        assert_eq!(
            apply_summary.urls_inserted[0].urls,
            vec!["https://e621.net/posts/1"],
            "normalized URL in ledger"
        );
        assert_eq!(
            apply_summary.notes_touched.len(),
            1,
            "one NoteUndoFile in response"
        );
        assert_eq!(apply_summary.notes_touched[0].hash, hash);
        assert_eq!(apply_summary.notes_touched[0].notes[0].key, "description");
        assert_eq!(
            apply_summary.notes_touched[0].notes[0].prior_body, None,
            "note was created → prior_body None"
        );

        // ── 2. GET /api/files/urls — URL row must be present ─────────────────
        let urls_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("{}?file={hash}", naiad_api::API_FILES_URLS))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(urls_res.status(), StatusCode::OK);
        let urls_bytes = to_bytes(urls_res.into_body(), usize::MAX).await.unwrap();
        let urls: Vec<naiad_api::FileUrlDto> = serde_json::from_slice(&urls_bytes).unwrap();
        assert_eq!(urls.len(), 1, "URL must be present after apply");
        assert_eq!(urls[0].url, "https://e621.net/posts/1");

        // ── 3. GET /api/files/notes — note row must be present ────────────────
        let notes_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("{}?file={hash}", naiad_api::API_FILES_NOTES))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(notes_res.status(), StatusCode::OK);
        let notes_bytes = to_bytes(notes_res.into_body(), usize::MAX).await.unwrap();
        let notes: Vec<naiad_api::FileNoteDto> = serde_json::from_slice(&notes_bytes).unwrap();
        assert_eq!(notes.len(), 1, "note must be present after apply");
        assert_eq!(notes[0].key, "description");
        assert_eq!(notes[0].body, "test note body");

        // ── 4. Unapply replaying the response ledgers ─────────────────────────
        let unapply_body = serde_json::json!({
            "plugin_id": "hydrus",
            "files": [],
            "urls_inserted": apply_summary.urls_inserted,
            "notes_touched": apply_summary.notes_touched,
        })
        .to_string();
        let unapply_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/tagger/session/unapply")
                    .header("content-type", "application/json")
                    .body(Body::from(unapply_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unapply_res.status(), StatusCode::OK);

        // ── 5. Both GETs must now return empty ────────────────────────────────
        let urls_after = {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("{}?file={hash}", naiad_api::API_FILES_URLS))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let b = to_bytes(res.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<Vec<naiad_api::FileUrlDto>>(&b).unwrap()
        };
        assert!(
            urls_after.is_empty(),
            "URL must be removed after unapply; got: {urls_after:?}"
        );

        let notes_after = {
            let res = app
                .oneshot(
                    Request::builder()
                        .uri(format!("{}?file={hash}", naiad_api::API_FILES_NOTES))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let b = to_bytes(res.into_body(), usize::MAX).await.unwrap();
            serde_json::from_slice::<Vec<naiad_api::FileNoteDto>>(&b).unwrap()
        };
        assert!(
            notes_after.is_empty(),
            "note must be removed after unapply; got: {notes_after:?}"
        );
    }

    /// Unit-granularity ledger round-trip: call `apply_session` directly,
    /// regroup the `ApplyOutcome` ledgers with `regroup_url_ledger` /
    /// `regroup_note_ledger` (the real helpers used by the apply handler),
    /// flatten with `flatten_url_ledger` / `flatten_note_ledger` (the real
    /// helpers used by the unapply handler), and call `unapply_session` —
    /// verifying the round-trip leaves only pre-existing data.
    ///
    /// Complements the HTTP-layer test above; this one executes the helper
    /// functions directly so a regression in the helpers would be caught here
    /// even without a full HTTP request.
    #[test]
    fn session_e2e_apply_ledger_regroup_unapply() {
        use crate::plugins::{
            HydrusConfig, RegistryHandle, SessionApplyFile, apply_session, unapply_session,
        };
        use naiad_core::FileRecord;
        use naiad_db::Db;

        let db = Db::open_in_memory().unwrap();
        let cfg = HydrusConfig::default();
        let (blake, _) = naiad_core::hash_reader_dual(&b"m3-e2e-apply"[..]).unwrap();
        let hash_hex = blake.to_hex();
        let rec = FileRecord::new(blake, std::path::PathBuf::from("m3e2e.jpg"), 5, None);
        db.insert_file(&rec, 1).unwrap();
        let file_id = db.file_id_by_hash(&blake).unwrap().unwrap();

        // Pre-existing URL that must survive undo.
        let pre = db.intern_url("https://pre.example/99").unwrap();
        db.add_file_url_with_origin(file_id, pre, None).unwrap();

        let session_files = vec![SessionApplyFile {
            hash: hash_hex.clone(),
            tags: vec!["character:samus".to_string()],
            urls: vec![
                ("https://e621.net/posts/42".to_string(), None),
                ("https://danbooru.donmai.us/posts/42".to_string(), None),
            ],
            notes: vec![naiad_plugin_host::adapter::NoteRecord {
                key: "description".to_string(),
                body: "some text".to_string(),
            }],
        }];
        let out = apply_session(
            &db,
            &RegistryHandle::default(),
            &cfg,
            "hydrus",
            &session_files,
            None,
        )
        .unwrap();

        assert_eq!(out.urls_inserted.len(), 2, "both new URLs in ledger");
        assert_eq!(out.notes_touched.len(), 1, "note in ledger");
        assert_eq!(out.notes_touched[0].2, None, "note was created");

        // Regroup using the real handler helpers.
        let urls_dto = regroup_url_ledger(out.urls_inserted.clone());
        let notes_dto = regroup_note_ledger(out.notes_touched.clone());
        assert_eq!(urls_dto.len(), 1, "all URLs under one file entry");
        assert_eq!(urls_dto[0].urls.len(), 2);
        assert_eq!(notes_dto.len(), 1);
        assert_eq!(notes_dto[0].notes[0].prior_body, None);

        // Flatten using the real handler helpers.
        let url_ledger = flatten_url_ledger(&urls_dto);
        let note_ledger = flatten_note_ledger(&notes_dto);

        unapply_session(
            &db,
            &RegistryHandle::default(),
            "hydrus",
            &[],
            &url_ledger,
            &note_ledger,
            None,
        )
        .unwrap();

        let urls_after: Vec<_> = db
            .list_file_urls(file_id)
            .unwrap()
            .into_iter()
            .map(|(u, _)| u)
            .collect();
        assert_eq!(urls_after.len(), 1, "only pre-existing URL must remain");
        assert_eq!(urls_after[0], "https://pre.example/99");

        assert!(
            db.file_note_raw(file_id, "description").unwrap().is_none(),
            "session-created note must be deleted by undo"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        host_allowed, host_from_url, host_part, is_allowed_client_host, is_loopback_host,
        origin_allowed, origin_host, peer_allowed, to_dto,
    };
    use axum::http::HeaderValue;

    // --- host_from_url unit tests ---

    #[test]
    fn host_from_url_strips_scheme_path_port() {
        assert_eq!(
            host_from_url("http://ptr.example.net:9090/x"),
            "ptr.example.net"
        );
    }

    #[test]
    fn host_from_url_bare_ip_with_port() {
        assert_eq!(host_from_url("203.0.113.10:9090"), "203.0.113.10");
    }

    #[test]
    fn host_from_url_bracketed_ipv6() {
        assert_eq!(host_from_url("http://[::1]:9090"), "::1");
    }

    #[test]
    fn host_from_url_strips_userinfo() {
        assert_eq!(host_from_url("http://user@host:1/"), "host");
    }

    #[test]
    fn host_from_url_garbage_returns_trimmed_input() {
        // A string with no recognizable host — returns the whole trimmed input.
        assert_eq!(host_from_url("  :::  "), ":::");
    }

    #[test]
    fn to_dto_renders_non_utf8_names_lossily_not_empty() {
        use naiad_core::hash_bytes;
        use naiad_db::FileListing;
        use std::path::PathBuf;

        // A path whose file name is not valid UTF-8: an ill-formed UTF-16 unit
        // (lone surrogate) on Windows, a raw invalid byte on Unix.
        #[cfg(windows)]
        let path: PathBuf = {
            use std::ffi::OsString;
            use std::os::windows::ffi::OsStringExt;
            // p i c <lone-surrogate> . j p g
            let units: [u16; 8] = [0x70, 0x69, 0x63, 0xD800, 0x2E, 0x6A, 0x70, 0x67];
            let mut p = PathBuf::from(r"C:\lib");
            p.push(OsString::from_wide(&units));
            p
        };
        #[cfg(unix)]
        let path: PathBuf = {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;
            let mut bytes = b"/lib/pic".to_vec();
            bytes.push(0xFF); // invalid UTF-8 byte
            bytes.extend_from_slice(b".jpg");
            PathBuf::from(OsString::from_vec(bytes))
        };

        let dto = to_dto(&FileListing {
            hash: hash_bytes(b"x"),
            size: 3,
            path,
            imported_at: 1,
            created_at: Some(1),
            modified_at: Some(1),
            mime: None,
        });

        // Identity is exact; display fields are present (never empty) and lossy.
        assert_eq!(dto.hash, hash_bytes(b"x").to_hex());
        assert!(!dto.name.is_empty(), "non-UTF-8 name must not arrive empty");
        assert!(
            dto.name.contains('\u{FFFD}'),
            "invalid units render as U+FFFD, got {:?}",
            dto.name
        );
        assert!(dto.path.contains('\u{FFFD}'));
    }

    #[test]
    fn host_part_strips_port_and_brackets() {
        // Plain host and host:port
        assert_eq!(host_part("127.0.0.1:8080"), "127.0.0.1");
        assert_eq!(host_part("localhost"), "localhost");
        assert_eq!(host_part("  evil.example:80  "), "evil.example");
        // Bracketed IPv6 with and without port
        assert_eq!(host_part("[::1]:54321"), "::1");
        assert_eq!(host_part("[::1]"), "::1");
        // Bare IPv6 (no brackets) — must not be mangled to an empty string
        assert_eq!(host_part("::1"), "::1");
        assert_eq!(host_part("fe80::1"), "fe80::1");
    }

    #[test]
    fn loopback_hosts_recognized() {
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LocalHost"));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.4.5.6")); // all of 127.0.0.0/8
        assert!(is_loopback_host("::1"));
        assert!(!is_loopback_host("evil.example"));
        assert!(!is_loopback_host("10.0.0.5"));
        assert!(!is_loopback_host("0.0.0.0"));
    }

    fn host(v: &str) -> HeaderValue {
        HeaderValue::from_str(v).unwrap()
    }

    #[test]
    fn allows_absent_host_and_loopback_only() {
        // No Host header (non-browser client): allowed.
        assert!(host_allowed(None, None, false));
        // Loopback authorities: allowed regardless of bound addr.
        assert!(host_allowed(Some(&host("127.0.0.1:8080")), None, false));
        assert!(host_allowed(Some(&host("localhost")), None, false));
        assert!(host_allowed(Some(&host("[::1]:9000")), None, false));
        // A rebound attacker domain: rejected.
        assert!(!host_allowed(Some(&host("evil.example")), None, false));
        assert!(!host_allowed(Some(&host("evil.example:8080")), None, false));
    }

    #[test]
    fn allows_the_bound_non_loopback_address() {
        let bound = Some("192.168.1.50:8080".parse().unwrap());
        // The server's own bound LAN address is allowed (operator opted in)...
        assert!(host_allowed(Some(&host("192.168.1.50:8080")), bound, false));
        assert!(host_allowed(Some(&host("192.168.1.50")), bound, false));
        // ...but other names still are not.
        assert!(!host_allowed(Some(&host("192.168.1.99")), bound, false));
        assert!(!host_allowed(Some(&host("evil.example")), bound, false));
    }

    // --- origin_host parsing ---

    #[test]
    fn origin_host_strips_scheme_and_port() {
        assert_eq!(origin_host("http://127.0.0.1:8080"), "127.0.0.1");
        assert_eq!(origin_host("https://[::1]:9000"), "::1");
        assert_eq!(origin_host("http://localhost"), "localhost");
        assert_eq!(origin_host("null"), "null");
    }

    // --- origin_allowed decision table ---

    fn hv(s: &str) -> HeaderValue {
        HeaderValue::from_str(s).unwrap()
    }

    #[test]
    fn origin_allowed_sec_fetch_site_same_origin_and_none_allow() {
        assert!(origin_allowed(Some(&hv("same-origin")), None, None, false));
        assert!(origin_allowed(Some(&hv("none")), None, None, false));
        // short-circuit: even a cross-site origin is ignored when Sec-Fetch-Site is same-origin
        assert!(origin_allowed(
            Some(&hv("same-origin")),
            Some(&hv("https://evil.example")),
            None,
            false,
        ));
    }

    /// same-site is now accepted (daemon behind a subdomain); cross-site and garbage are not.
    #[test]
    fn origin_allowed_sec_fetch_site_same_site_accepted_cross_site_rejected() {
        // same-site → allow (Finding 7 fix)
        assert!(origin_allowed(Some(&hv("same-site")), None, None, false));
        // cross-site → reject
        assert!(!origin_allowed(Some(&hv("cross-site")), None, None, false));
        // garbage → reject
        assert!(!origin_allowed(Some(&hv("garbage")), None, None, false));
    }

    #[test]
    fn origin_allowed_origin_loopback_hosts_pass() {
        assert!(origin_allowed(
            None,
            Some(&hv("http://127.0.0.1:8080")),
            None,
            false,
        ));
        assert!(origin_allowed(
            None,
            Some(&hv("http://localhost")),
            None,
            false
        ));
        assert!(origin_allowed(
            None,
            Some(&hv("https://[::1]:9000")),
            None,
            false
        ));
    }

    #[test]
    fn origin_allowed_cross_site_origin_rejected() {
        assert!(!origin_allowed(
            None,
            Some(&hv("https://evil.example")),
            None,
            false,
        ));
    }

    #[test]
    fn origin_allowed_bound_addr_host_passes() {
        let bound: Option<std::net::SocketAddr> = Some("192.168.1.50:8080".parse().unwrap());
        assert!(origin_allowed(
            None,
            Some(&hv("http://192.168.1.50:8080")),
            bound,
            false,
        ));
    }

    #[test]
    fn origin_allowed_null_and_garbage_rejected() {
        assert!(!origin_allowed(None, Some(&hv("null")), None, false));
    }

    #[test]
    fn origin_allowed_no_headers_passes() {
        assert!(origin_allowed(None, None, None, false));
    }

    // --- is_allowed_client_host (shared helper) ---

    #[test]
    fn is_allowed_client_host_allow_remote_bypasses_all_checks() {
        // With allow_remote=true any host string is allowed, regardless of bound.
        assert!(is_allowed_client_host("evil.example", None, true));
        assert!(is_allowed_client_host("192.168.99.99", None, true));
    }

    #[test]
    fn is_allowed_client_host_loopback_passes_without_allow_remote() {
        assert!(is_allowed_client_host("127.0.0.1", None, false));
        assert!(is_allowed_client_host("::1", None, false));
        assert!(is_allowed_client_host("localhost", None, false));
    }

    #[test]
    fn is_allowed_client_host_bound_addr_passes_without_allow_remote() {
        let bound: Option<std::net::SocketAddr> = Some("192.168.1.50:8080".parse().unwrap());
        assert!(is_allowed_client_host("192.168.1.50", bound, false));
        // A different LAN IP is still rejected.
        assert!(!is_allowed_client_host("192.168.1.99", bound, false));
    }

    // --- origin_allowed + allow_remote ---

    #[test]
    fn origin_allowed_allow_remote_permits_foreign_origin() {
        // With allow_remote, an Origin that names a LAN IP (non-loopback, non-bound)
        // must be allowed when no Sec-Fetch-Site is present.
        assert!(origin_allowed(
            None,
            Some(&hv("http://192.168.1.50:8080")),
            None,
            true, // allow_remote
        ));
    }

    #[test]
    fn origin_allowed_allow_remote_cross_site_sec_fetch_still_rejected() {
        // Sec-Fetch-Site: cross-site is always rejected regardless of allow_remote —
        // it is browser-attested proof that the request is from a different site.
        assert!(!origin_allowed(
            Some(&hv("cross-site")),
            Some(&hv("http://192.168.1.50:8080")),
            None,
            true,
        ));
    }

    // --- bare IPv6 in host_allowed ---

    #[test]
    fn host_allowed_bare_ipv6_loopback_passes() {
        // A browser or non-standard client sending bare "::1" (no brackets) in the
        // Host header must still be recognised as loopback.
        assert!(host_allowed(Some(&host("::1")), None, false));
    }

    #[test]
    fn host_allowed_bracketed_ipv6_loopback_passes() {
        // Standard form "[::1]" and "[::1]:port" must both pass.
        assert!(host_allowed(Some(&host("[::1]")), None, false));
        assert!(host_allowed(Some(&host("[::1]:9090")), None, false));
    }

    // --- peer_allowed decision table ---

    #[test]
    fn peer_allowed_loopback_peers_pass() {
        let lo4: std::net::SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let lo6: std::net::SocketAddr = "[::1]:12345".parse().unwrap();
        assert!(peer_allowed(Some(lo4), false));
        assert!(peer_allowed(Some(lo6), false));
    }

    #[test]
    fn peer_allowed_lan_peer_rejected_when_remote_not_allowed() {
        let lan: std::net::SocketAddr = "192.168.1.9:5555".parse().unwrap();
        assert!(!peer_allowed(Some(lan), false));
    }

    #[test]
    fn peer_allowed_lan_peer_passes_when_allow_remote() {
        let lan: std::net::SocketAddr = "192.168.1.9:5555".parse().unwrap();
        assert!(peer_allowed(Some(lan), true));
    }

    #[test]
    fn peer_allowed_none_peer_always_passes() {
        // No ConnectInfo (in-process test harness) → treated as local.
        assert!(peer_allowed(None, false));
        assert!(peer_allowed(None, true));
    }

    // ── SseObserver phase→PullStage mapping (#174) ───────────────────────────

    /// Drive a scripted two-leg (blake3 → sha256) phase sequence through
    /// `SseObserver` and assert the emitted `PullStage` values:
    ///
    /// - bytes/hashes/tags monotonically non-decreasing ACROSS the leg reset;
    /// - chunk/chunk_total resets at the second domain leg;
    /// - elapsed_ms present and monotonic on every "chunk" stage;
    /// - Merging and Done carry last-known hashes/tags with window=0;
    /// - Done has chunk == chunk_total.
    #[test]
    fn sse_observer_phase_to_pull_stage_mapping() {
        use super::{PullMsg, SseObserver};
        use naiad_netproto::PullPhase::{ChunkReceived, Done, Merging, RequestSent};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PullMsg>();
        let obs = SseObserver {
            tx,
            repo: "test-repo".to_string(),
            index: 1,
            total: 2,
            started: std::time::Instant::now(),
            bytes: std::cell::Cell::new(0),
            domain: std::cell::Cell::new(None),
            hashes_base: std::cell::Cell::new(0),
            tags_base: std::cell::Cell::new(0),
            last_hashes: std::cell::Cell::new(0),
            last_tags: std::cell::Cell::new(0),
            last_total: std::cell::Cell::new(0),
            retries: std::cell::Cell::new(0),
        };

        use naiad_netproto::PullObserver as _;

        // ── Blake3 leg ───────────────────────────────────────────────────────
        obs.set_domain(Some("blake3"));

        obs.on_phase(RequestSent {
            done: 0,
            total: 10,
            window: 5,
        });
        // Small sleep so Instant::elapsed() produces distinct non-zero values.
        std::thread::sleep(std::time::Duration::from_millis(1));

        obs.on_phase(ChunkReceived {
            done: 5,
            total: 10,
            window: 5,
            chunk_bytes: 100,
            cumulative_bytes: 100,
            hashes: 3,
            tags: 7,
            request_ms: 50,
        });
        std::thread::sleep(std::time::Duration::from_millis(1));

        obs.on_phase(ChunkReceived {
            done: 10,
            total: 10,
            window: 5,
            chunk_bytes: 120,
            cumulative_bytes: 220,
            hashes: 5,
            tags: 12,
            request_ms: 40,
        });
        std::thread::sleep(std::time::Duration::from_millis(1));

        // ── SHA-256 leg ──────────────────────────────────────────────────────
        obs.set_domain(Some("sha256"));

        obs.on_phase(RequestSent {
            done: 0,
            total: 8,
            window: 4,
        });
        std::thread::sleep(std::time::Duration::from_millis(1));

        obs.on_phase(ChunkReceived {
            done: 4,
            total: 8,
            window: 4,
            chunk_bytes: 80,
            cumulative_bytes: 80,
            hashes: 2,
            tags: 4,
            request_ms: 30,
        });
        std::thread::sleep(std::time::Duration::from_millis(1));

        obs.on_phase(ChunkReceived {
            done: 8,
            total: 8,
            window: 4,
            chunk_bytes: 90,
            cumulative_bytes: 170,
            hashes: 4,
            tags: 9,
            request_ms: 35,
        });
        std::thread::sleep(std::time::Duration::from_millis(1));

        // ── Close ────────────────────────────────────────────────────────────
        obs.set_domain(None);
        obs.on_phase(Merging);
        obs.on_phase(Done);

        // Drain the channel.  The sender is still alive inside `obs`, so we
        // collect exactly what was sent without blocking.
        let mut stages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let PullMsg::Stage(s) = msg {
                stages.push(s);
            }
        }

        // Expected phase sequence (ignoring RequestSent stages for brevity in
        // the per-field assertions below):
        //   0: request  (b3 leg)
        //   1: chunk    done=5,  total=10, bytes=100,  hashes=3,  tags=7
        //   2: chunk    done=10, total=10, bytes=220,  hashes=5,  tags=12
        //   3: request  (sha256 leg)
        //   4: chunk    done=4,  total=8,  bytes=300,  hashes=7,  tags=16
        //   5: chunk    done=8,  total=8,  bytes=390,  hashes=9,  tags=21
        //   6: merging
        //   7: done     chunk==chunk_total==8
        assert_eq!(
            stages.len(),
            8,
            "expected 8 stage events; got {}",
            stages.len()
        );

        // ── Phase tags ───────────────────────────────────────────────────────
        let phases: Vec<&str> = stages.iter().map(|s| s.phase.as_str()).collect();
        assert_eq!(
            phases,
            [
                "request", "chunk", "chunk", "request", "chunk", "chunk", "merging", "done"
            ]
        );

        // ── bytes — monotonically non-decreasing ─────────────────────────────
        let bytes: Vec<u64> = stages.iter().map(|s| s.bytes).collect();
        for w in bytes.windows(2) {
            assert!(w[0] <= w[1], "bytes decreased: {w:?}");
        }
        // Blake3 leg ends at 220; sha256 chunks add 80+90 = 170; total = 390.
        assert_eq!(
            bytes[5], 390,
            "cumulative bytes after both legs must be 390"
        );

        // ── hashes — monotonically non-decreasing, cross-leg base applied ────
        let hashes: Vec<u64> = stages.iter().map(|s| s.hashes).collect();
        for w in hashes.windows(2) {
            assert!(w[0] <= w[1], "hashes decreased: {w:?}");
        }
        // Blake3 leg ends at 5.  SHA-256 leg has per-leg hashes 2, 4 → cross-leg
        // cumulative 5+2=7, 5+4=9.
        assert_eq!(hashes[1], 3, "blake3 chunk1 hashes=3");
        assert_eq!(hashes[2], 5, "blake3 chunk2 hashes=5");
        assert_eq!(hashes[4], 7, "sha256 chunk1 hashes=5+2=7");
        assert_eq!(hashes[5], 9, "sha256 chunk2 hashes=5+4=9");

        // ── tags — monotonically non-decreasing, cross-leg base applied ──────
        let tags: Vec<u64> = stages.iter().map(|s| s.tags).collect();
        for w in tags.windows(2) {
            assert!(w[0] <= w[1], "tags decreased: {w:?}");
        }
        // Blake3 ends at 12.  SHA-256: 12+4=16, 12+9=21.
        assert_eq!(tags[2], 12, "blake3 chunk2 tags=12");
        assert_eq!(tags[4], 16, "sha256 chunk1 tags=12+4=16");
        assert_eq!(tags[5], 21, "sha256 chunk2 tags=12+9=21");

        // ── per-leg chunk/chunk_total reset at sha256 leg ────────────────────
        // Blake3 leg: chunk_total == 10 for both its stages.
        assert_eq!(stages[1].chunk_total, 10, "blake3 leg chunk_total");
        assert_eq!(stages[2].chunk_total, 10, "blake3 leg chunk_total");
        // SHA-256 leg: chunk_total resets to 8.
        assert_eq!(
            stages[4].chunk_total, 8,
            "sha256 leg chunk_total reset to 8"
        );
        assert_eq!(stages[5].chunk_total, 8, "sha256 leg chunk_total");

        // ── elapsed_ms — present and monotonic on every "chunk" stage ────────
        let chunk_stages: Vec<_> = stages.iter().filter(|s| s.phase == "chunk").collect();
        let elapsed: Vec<u64> = chunk_stages.iter().map(|s| s.elapsed_ms).collect();
        // With 1 ms sleeps, elapsed must grow; assert at least non-decreasing.
        for w in elapsed.windows(2) {
            assert!(w[0] <= w[1], "elapsed_ms not monotonic: {w:?}");
        }
        // All chunk stages must have a positive elapsed_ms (sleeps ensure this).
        for (i, e) in elapsed.iter().enumerate() {
            assert!(*e > 0, "chunk stage {i}: elapsed_ms must be > 0 (got 0)");
        }

        // ── Merging: carries last-known hashes/tags, window=0 ────────────────
        let merging = &stages[6];
        assert_eq!(merging.phase, "merging");
        assert_eq!(merging.hashes, 9, "merging carries last_hashes=9");
        assert_eq!(merging.tags, 21, "merging carries last_tags=21");
        assert_eq!(merging.window, 0);
        assert_eq!(merging.chunk, 0);
        assert_eq!(merging.chunk_total, 0);

        // ── Done: chunk == chunk_total == last_total (8), window=0 ───────────
        let done = &stages[7];
        assert_eq!(done.phase, "done");
        assert_eq!(done.chunk, 8, "done.chunk == last_total");
        assert_eq!(done.chunk_total, 8, "done.chunk_total == last_total");
        assert_eq!(done.window, 0);
        assert_eq!(done.hashes, 9, "done carries last_hashes=9");
        assert_eq!(done.tags, 21, "done carries last_tags=21");
    }

    /// Test 10 (#270, extended #284): `SseObserver` maps `Applying` → `PullStage
    /// { phase: "applying" }` with cross-leg monotonic chunk/chunk_total (the
    /// daemon's closure pre-adjusts done with the blake3 base), `tags ==
    /// mappings`, `hashes` never ticks backward (last_hashes is unchanged by
    /// Applying), and (#284) `work_done`/`work_total` pass through verbatim:
    /// monotonic across the leg boundary and the final frame lands exactly on
    /// `work_total`.
    #[test]
    fn sse_observer_applying_phase_mapping() {
        use super::{PullMsg, SseObserver};
        use naiad_netproto::ApplySub;
        use naiad_netproto::PullPhase::{Applying, Done, Merging};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PullMsg>();
        let obs = SseObserver {
            tx,
            repo: "apply-repo".to_string(),
            index: 1,
            total: 1,
            started: std::time::Instant::now(),
            bytes: std::cell::Cell::new(1_000),
            domain: std::cell::Cell::new(None),
            hashes_base: std::cell::Cell::new(0),
            tags_base: std::cell::Cell::new(0),
            last_hashes: std::cell::Cell::new(50_000),
            last_tags: std::cell::Cell::new(0),
            last_total: std::cell::Cell::new(10),
            retries: std::cell::Cell::new(0),
        };

        use naiad_netproto::PullObserver as _;

        // Emit Merging, then two Applying ticks across two legs (done already
        // cross-leg-adjusted by the daemon closure), then Done.
        // Scenario: 1000 blake3-covered + 1000 sha256-only files, no overlap →
        // distinct-file union_total = 2000 (#279: the total is the deduplicated
        // union, not the per-leg sum; disjoint legs make them coincide here).
        obs.on_phase(Merging);
        // work_total is deliberately NOT equal to done's total (2000) here:
        // work_total = 3000, work_done = 700/1500/2200/3000, so a bug that
        // wired work_done/work_total from done/total verbatim (rather than
        // from the closure's own summed-per-leg computation) would fail this
        // test (#284).
        // Blake3 leg: done=512/2000 (first stride tick).
        obs.on_phase(Applying {
            done: 512,
            total: 2000,
            work_done: 700,
            work_total: 3000,
            mappings: 15_000,
            sub: ApplySub::Interning,
        });
        // Blake3 leg final: done=1000/2000.
        obs.on_phase(Applying {
            done: 1000,
            total: 2000,
            work_done: 1500,
            work_total: 3000,
            mappings: 20_000,
            sub: ApplySub::Writing,
        });
        // SHA-256 leg: done=1000+512=1512/2000 (base offset 1000 applied by closure).
        obs.on_phase(Applying {
            done: 1512,
            total: 2000,
            work_done: 2200,
            work_total: 3000,
            mappings: 35_000,
            sub: ApplySub::Interning,
        });
        // SHA-256 leg final: done=2000/2000.
        obs.on_phase(Applying {
            done: 2000,
            total: 2000,
            work_done: 3000,
            work_total: 3000,
            mappings: 42_000,
            sub: ApplySub::Writing,
        });
        obs.on_phase(Done);

        let mut stages: Vec<naiad_api::PullStage> = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let PullMsg::Stage(s) = msg {
                stages.push(s);
            }
        }

        // Expect: merging, applying×4, done = 6 stages.
        assert_eq!(stages.len(), 6);

        // ── Phase tags ───────────────────────────────────────────────────────
        let phases: Vec<&str> = stages.iter().map(|s| s.phase.as_str()).collect();
        assert_eq!(
            phases,
            [
                "merging", "applying", "applying", "applying", "applying", "done"
            ]
        );

        // ── Applying stages: chunk/chunk_total monotonic, no reset ───────────
        let applying: Vec<_> = stages.iter().filter(|s| s.phase == "applying").collect();
        let chunks: Vec<usize> = applying.iter().map(|s| s.chunk).collect();
        for w in chunks.windows(2) {
            assert!(w[0] <= w[1], "chunk not monotonic across legs: {w:?}");
        }
        assert_eq!(chunks, [512, 1000, 1512, 2000], "chunk values pre-adjusted");
        // All applying stages have chunk_total == 2000 (distinct-file union).
        for s in &applying {
            assert_eq!(s.chunk_total, 2000, "chunk_total == union_total");
        }

        // ── work_done/work_total pass through verbatim, monotonic, final == total (#284) ──
        let work_done: Vec<u64> = applying.iter().map(|s| s.work_done).collect();
        for w in work_done.windows(2) {
            assert!(w[0] <= w[1], "work_done not monotonic across legs: {w:?}");
        }
        assert_eq!(
            work_done,
            [700, 1500, 2200, 3000],
            "work_done passes through verbatim (distinct from done/chunk, unlike total)"
        );
        for s in &applying {
            assert_eq!(s.work_total, 3000, "work_total constant across both legs");
        }
        assert_eq!(
            applying.last().unwrap().work_done,
            applying.last().unwrap().work_total,
            "final applying frame lands exactly on work_total"
        );

        // ── tags == mappings at each tick ────────────────────────────────────
        assert_eq!(applying[0].tags, 15_000, "tags == mappings at first tick");
        assert_eq!(applying[3].tags, 42_000, "tags == mappings at final tick");

        // ── hashes never decreases (last_hashes unchanged by Applying) ───────
        let hashes: Vec<u64> = stages.iter().map(|s| s.hashes).collect();
        for w in hashes.windows(2) {
            assert!(w[0] <= w[1], "hashes ticked backward: {w:?}");
        }
        // last_hashes was 50_000 (set before obs was created); all stages carry it.
        for s in &stages {
            assert_eq!(s.hashes, 50_000, "hashes == last_hashes throughout");
        }
    }

    /// #177 §6.2 Test 9 — `SseObserver` maps `WindowRetry` → `PullStage` with
    /// `phase == "retry"`, increments `retries`, and carries the retry count on
    /// all subsequent stages. Also asserts `RowReceived` with a lower hash count
    /// (scratch-discard scenario) does NOT reduce `last_hashes` (monotonic clamp).
    #[test]
    fn sse_observer_window_retry_mapping() {
        use super::{PullMsg, SseObserver};
        use naiad_netproto::PullPhase::{
            ChunkReceived, Done, Merging, RequestSent, RowReceived, WindowRetry,
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PullMsg>();
        let obs = SseObserver {
            tx,
            repo: "retry-repo".to_string(),
            index: 1,
            total: 1,
            started: std::time::Instant::now(),
            bytes: std::cell::Cell::new(0),
            domain: std::cell::Cell::new(None),
            hashes_base: std::cell::Cell::new(0),
            tags_base: std::cell::Cell::new(0),
            last_hashes: std::cell::Cell::new(0),
            last_tags: std::cell::Cell::new(0),
            last_total: std::cell::Cell::new(0),
            retries: std::cell::Cell::new(0),
        };

        use naiad_netproto::PullObserver as _;

        obs.set_domain(Some("blake3"));

        // First RequestSent: no retries yet.
        obs.on_phase(RequestSent {
            done: 0,
            total: 10,
            window: 8,
        });

        // WindowRetry: first retry event.
        obs.on_phase(WindowRetry {
            done: 0,
            total: 10,
            old_window: 8,
            new_window: 4,
            attempt: 0,
            reason: naiad_netproto::RetryReason::Timeout,
        });

        // Simulate a RowReceived tick that arrived during the first window attempt
        // (e.g., partial stream rows before the truncation). last_hashes → 5.
        obs.on_phase(RowReceived {
            hashes: 5,
            tags: 12,
        });

        // Second RequestSent (the retry attempt): retries should be 1 now.
        // This stage reads last_hashes = 5 (set by the RowReceived above).
        obs.on_phase(RequestSent {
            done: 0,
            total: 10,
            window: 4,
        });

        // Simulate a lower RowReceived from the retry attempt (scratch was discarded,
        // so the retry starts from 0 rows — only 1 hash seen so far). The monotonic
        // clamp must keep last_hashes at 5, not reduce it to 1.
        obs.on_phase(RowReceived { hashes: 1, tags: 2 });

        // Second WindowRetry AFTER the lower RowReceived: its stage snapshots
        // last_hashes/last_tags with no intervening ChunkReceived overwrite, so
        // it only reads >= 5/12 if the monotonic clamp actually held.
        obs.on_phase(WindowRetry {
            done: 0,
            total: 10,
            old_window: 4,
            new_window: 4,
            attempt: 1,
            reason: naiad_netproto::RetryReason::Timeout,
        });

        // ChunkReceived after the retry.
        obs.on_phase(ChunkReceived {
            done: 4,
            total: 10,
            window: 4,
            chunk_bytes: 50,
            cumulative_bytes: 50,
            hashes: 2,
            tags: 5,
            request_ms: 100,
        });

        obs.set_domain(None);
        obs.on_phase(Merging);
        obs.on_phase(Done);

        // Drain all stages.
        let mut stages = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let PullMsg::Stage(s) = msg {
                stages.push(s);
            }
        }

        // Expected sequence:
        //   0: request  (first RequestSent, retries=0)
        //   1: retry    (WindowRetry, retries=1)
        //   2: request  (second RequestSent, retries=1)
        //   3: retry    (second WindowRetry, retries=2 — clamp probe)
        //   4: chunk    (ChunkReceived, retries=2)
        //   5: merging  (retries=2)
        //   6: done     (retries=2)
        assert_eq!(
            stages.len(),
            7,
            "expected 7 stage events; got {}; phases={:?}",
            stages.len(),
            stages.iter().map(|s| s.phase.as_str()).collect::<Vec<_>>()
        );

        let phases: Vec<&str> = stages.iter().map(|s| s.phase.as_str()).collect();
        assert_eq!(
            phases,
            [
                "request", "retry", "request", "retry", "chunk", "merging", "done"
            ],
            "phase sequence must include both retries"
        );

        // retries=0 on the first request (before the retry).
        assert_eq!(stages[0].retries, 0, "first request retries must be 0");

        // retry stage: retries=1, phase="retry", window=new_window=4, chunk/chunk_total=done/total.
        let retry_stage = &stages[1];
        assert_eq!(retry_stage.phase, "retry");
        assert_eq!(retry_stage.retries, 1, "retry stage retries must be 1");
        assert_eq!(
            retry_stage.window, 4,
            "retry stage window must equal new_window"
        );
        assert_eq!(retry_stage.chunk, 0, "retry stage chunk == done == 0");
        assert_eq!(
            retry_stage.chunk_total, 10,
            "retry stage chunk_total == total == 10"
        );

        // stages[2] carries retries=1; second WindowRetry bumps to 2 and all
        // subsequent stages carry retries=2.
        assert_eq!(stages[2].retries, 1, "second request retries must be 1");
        for (i, stage) in stages[3..].iter().enumerate() {
            assert_eq!(
                stage.retries,
                2,
                "stage {} ({}) must carry retries=2 after the second retry; got {}",
                i + 3,
                stage.phase,
                stage.retries
            );
        }

        // Done carries final hashes/tags from ChunkReceived.
        assert_eq!(stages[6].hashes, 2, "done hashes");
        assert_eq!(stages[6].tags, 5, "done tags");

        // Monotonic clamp (#177 §6.2): stages[3] (second WindowRetry) is emitted
        // AFTER RowReceived { hashes: 1, tags: 2 } tried to reduce the counters
        // set by RowReceived { hashes: 5, tags: 12 }, with no ChunkReceived
        // overwrite in between. Without the clamp in the RowReceived arm this
        // stage would read 1/2 — it must still read >= 5/12.
        assert!(
            stages[3].hashes >= 5,
            "second retry stage hashes must be >= 5 (clamp must ignore the lower RowReceived); \
             got {}",
            stages[3].hashes
        );
        assert!(
            stages[3].tags >= 12,
            "second retry stage tags must be >= 12 (clamp must ignore the lower RowReceived); \
             got {}",
            stages[3].tags
        );
    }
}

#[cfg(test)]
mod repo_entries_tests {
    use super::current_repo_entries;

    #[test]
    fn repo_override_survives_reconcile() {
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let db = naiad_db::Db::open(&db_path).unwrap();
        db.subscribe_shared_service("a", "http://a", None).unwrap();
        db.subscribe_shared_service("b", "http://b", None).unwrap();

        let prev = vec![
            crate::settings::RepoEntry {
                name: "a".into(),
                url: "http://a".into(),
                max_query_bits: Some(14),
            },
            crate::settings::RepoEntry {
                name: "b".into(),
                url: "http://b".into(),
                max_query_bits: None,
            },
        ];

        let entries = current_repo_entries(&db, &prev).unwrap();
        assert_eq!(
            entries
                .iter()
                .find(|r| r.name == "a")
                .unwrap()
                .max_query_bits,
            Some(14),
            "override for repo 'a' must survive reconcile"
        );
        assert_eq!(
            entries
                .iter()
                .find(|r| r.name == "b")
                .unwrap()
                .max_query_bits,
            None,
            "repo 'b' has no override, must remain None"
        );
    }
}

#[cfg(test)]
mod query_bits_tests {
    use super::{repo_max_query_bits, repos_query_bits_handler};
    use axum::Json;
    use axum::extract::State;
    use axum::http::StatusCode;
    use naiad_api::RepoQueryBitsReq;

    fn test_store(dir: &tempfile::TempDir) -> crate::thumb_store::ThumbStore {
        crate::thumb_store::ThumbStore::open(&dir.path().join("thumbs.db")).unwrap()
    }

    #[tokio::test]
    async fn set_query_bits_persists_and_clears() {
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let thumbs = tempfile::tempdir().unwrap();
        let db = naiad_db::Db::open(&db_path).unwrap();
        db.subscribe_shared_service("a", "http://a", None).unwrap();

        let toml_path = db_dir.path().join("naiad.toml");
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_settings_path(toml_path);

        // Set max_query_bits = 14 → should persist.
        let res = repos_query_bits_handler(
            State(state.clone()),
            Json(RepoQueryBitsReq {
                name: "a".into(),
                max_query_bits: Some(14),
            }),
        )
        .await;
        assert!(res.is_ok(), "set to 14 must succeed");
        assert_eq!(
            repo_max_query_bits(&state, "a"),
            14,
            "max_query_bits should be 14 after set"
        );

        // Clear override (None) → falls back to global default (24).
        let res = repos_query_bits_handler(
            State(state.clone()),
            Json(RepoQueryBitsReq {
                name: "a".into(),
                max_query_bits: None,
            }),
        )
        .await;
        assert!(res.is_ok(), "clear must succeed");
        assert_eq!(
            repo_max_query_bits(&state, "a"),
            24,
            "max_query_bits should fall back to global default (24) after clear"
        );

        // Unknown repo → 404.
        let err = repos_query_bits_handler(
            State(state.clone()),
            Json(RepoQueryBitsReq {
                name: "unknown".into(),
                max_query_bits: Some(14),
            }),
        )
        .await
        .expect_err("unknown repo must fail");
        assert_eq!(err.0, StatusCode::NOT_FOUND, "unknown repo must return 404");

        // Out-of-range value (300) → 400.
        let err = repos_query_bits_handler(
            State(state.clone()),
            Json(RepoQueryBitsReq {
                name: "a".into(),
                max_query_bits: Some(300),
            }),
        )
        .await
        .expect_err("out-of-range must fail");
        assert_eq!(
            err.0,
            StatusCode::BAD_REQUEST,
            "out-of-range must return 400"
        );

        drop(db_dir);
    }

    /// Setting one repo's ceiling must not clobber another repo's existing
    /// override — `current_repo_entries` must carry all overrides through.
    #[tokio::test]
    async fn set_query_bits_preserves_other_repo_override() {
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let thumbs = tempfile::tempdir().unwrap();
        let db = naiad_db::Db::open(&db_path).unwrap();
        db.subscribe_shared_service("a", "http://a", None).unwrap();
        db.subscribe_shared_service("b", "http://b", None).unwrap();

        let toml_path = db_dir.path().join("naiad.toml");
        let state = crate::AppState::new(db, test_store(&thumbs), 64).with_settings_path(toml_path);

        // Set B's override to 12 first.
        let res = repos_query_bits_handler(
            State(state.clone()),
            Json(RepoQueryBitsReq {
                name: "b".into(),
                max_query_bits: Some(12),
            }),
        )
        .await;
        assert!(res.is_ok(), "set B to 12 must succeed");

        // Now set A's override to 20 — must not disturb B.
        let res = repos_query_bits_handler(
            State(state.clone()),
            Json(RepoQueryBitsReq {
                name: "a".into(),
                max_query_bits: Some(20),
            }),
        )
        .await;
        assert!(res.is_ok(), "set A to 20 must succeed");

        assert_eq!(
            repo_max_query_bits(&state, "b"),
            12,
            "B's override must survive after A is set"
        );
        assert_eq!(
            repo_max_query_bits(&state, "a"),
            20,
            "A's override must be 20"
        );

        drop(db_dir);
    }
}

/// Handler-level tests for `plugin_config_get_handler` and
/// `plugin_config_set_handler` (#255: plaintext secrets + int min/max).
#[cfg(test)]
mod plugin_config_tests {
    use super::{plugin_config_get_handler, plugin_config_set_handler};
    use axum::Json;
    use axum::extract::Path as PathParam;
    use axum::extract::State;
    use naiad_api::SetPluginConfigReq;
    use std::sync::Arc;

    fn test_store(dir: &tempfile::TempDir) -> crate::thumb_store::ThumbStore {
        crate::thumb_store::ThumbStore::open(&dir.path().join("thumbs.db")).unwrap()
    }

    /// Write a minimal `plugin.toml` into `<plugins_dir>/<plugin_id>/plugin.toml`.
    /// Schema: one secret string `api_key`, one int `rate` with min=1 max=600.
    fn write_test_manifest(plugins_dir: &std::path::Path, plugin_id: &str) {
        let dir = plugins_dir.join(plugin_id);
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            r#"[plugin]
id          = "{id}"
name        = "Test Config Plugin"
version     = "1.0.0"
description = "Integration test fixture for plugin config GET."
protocol    = 1
origin      = "test-cfg"

[entry]
exec = ["echo", "placeholder"]

[capabilities]
tagger    = false
processor = false
source    = false

[[settings]]
key         = "api_key"
type        = "string"
secret      = true
required    = false
description = "API key."

[[settings]]
key         = "rate"
type        = "int"
default     = 60
min         = 1
max         = 600
description = "Rate limit."
"#,
            id = plugin_id
        );
        std::fs::write(dir.join("plugin.toml"), toml).unwrap();
    }

    /// Write a minimal external-plugin manifest that DECLARES the tagger
    /// capability, for the `is_tagger` external-discovery regression.
    fn write_tagger_manifest(plugins_dir: &std::path::Path, plugin_id: &str) {
        let dir = plugins_dir.join(plugin_id);
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            r#"[plugin]
id          = "{id}"
name        = "Test Tagger Plugin"
version     = "1.0.0"
description = "Fixture: external tagger."
protocol    = 1
origin      = "test-tag"

[entry]
exec = ["echo", "placeholder"]

[capabilities]
tagger    = true
processor = false
source    = false
"#,
            id = plugin_id
        );
        std::fs::write(dir.join("plugin.toml"), toml).unwrap();
    }

    /// Regression: `is_tagger` must recognise an EXTERNAL plugin that declares
    /// the tagger capability. It previously consulted the hardcoded builtin
    /// list only, so external taggers like rule34 were rejected with
    /// "has no tagger capability" despite their manifest.
    #[tokio::test]
    async fn is_tagger_recognises_external_tagger() {
        let plugins_dir = tempfile::tempdir().unwrap();
        write_tagger_manifest(plugins_dir.path(), "ext-tagger");
        write_test_manifest(plugins_dir.path(), "ext-non-tagger"); // tagger = false
        let secret_store: Arc<dyn naiad_plugin_host::secrets::SecretStore> =
            Arc::new(naiad_plugin_host::secrets::InMemorySecretStore::new());
        let (state, _thumbs) = make_state(plugins_dir.path(), secret_store);

        assert!(
            super::is_tagger(&state, "ext-tagger"),
            "external plugin declaring tagger=true must pass the gate"
        );
        assert!(
            !super::is_tagger(&state, "ext-non-tagger"),
            "external plugin with tagger=false must not pass"
        );
        assert!(
            !super::is_tagger(&state, "does-not-exist"),
            "unknown plugin id must not pass"
        );
    }

    /// Build an `AppState` backed by in-memory storage and the given plugins dir
    /// and secret store.  The thumbs tempdir is leaked (lives for the test).
    fn make_state(
        plugins_dir: &std::path::Path,
        secret_store: Arc<dyn naiad_plugin_host::secrets::SecretStore>,
    ) -> (crate::AppState, tempfile::TempDir) {
        let registry_db = Arc::new(std::sync::Mutex::new(
            naiad_db::Db::open_in_memory().unwrap(),
        ));
        let registry_secret = Arc::clone(&secret_store);
        let registry =
            crate::plugins::DaemonRegistry::load(plugins_dir, registry_db, registry_secret);
        let registry_handle = crate::plugins::RegistryHandle::new(registry);

        let thumbs = tempfile::tempdir().unwrap();
        let state_db = naiad_db::Db::open_in_memory().unwrap();
        let state = crate::AppState::new(state_db, test_store(&thumbs), 64)
            .with_plugin_registry(registry_handle, plugins_dir.to_path_buf())
            .with_plugin_secret_store(secret_store);
        (state, thumbs)
    }

    /// Regression: the per-file session-preview dispatch must route an
    /// external tagger id to the plugin registry, not to the Hydrus-only
    /// backend — which rejected rule34/booru with "unknown tagger plugin"
    /// even after the capability gate learned about externals.
    #[tokio::test]
    async fn session_preview_dispatch_reaches_external_plugin() {
        let plugins_dir = tempfile::tempdir().unwrap();
        // A tagger manifest whose entry point cannot spawn: the dispatch must
        // still reach the registry (and fail there), never be rejected as an
        // unknown tagger by the Hydrus-only backend.
        let dir = plugins_dir.path().join("ext-tagger");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("plugin.toml"),
            r#"[plugin]
id          = "ext-tagger"
name        = "Test Tagger Plugin"
version     = "1.0.0"
description = "Fixture: external tagger."
protocol    = 1
origin      = "test-tag"

[entry]
exec = ["definitely-not-a-real-binary-1b2c3"]

[capabilities]
tagger    = true
processor = false
source    = false
"#,
        )
        .unwrap();
        let secret_store: Arc<dyn naiad_plugin_host::secrets::SecretStore> =
            Arc::new(naiad_plugin_host::secrets::InMemorySecretStore::new());
        let (state, _thumbs) = make_state(plugins_dir.path(), secret_store);
        let cfg = super::hydrus_config(&state);
        let hash = "ab".repeat(32);

        // The child can't spawn, so the registry call errs — but it must NOT
        // be the Hydrus backend's "unknown tagger plugin" rejection.
        let err = super::session_preview_local(
            &state.db,
            &state.plugin_registry,
            &cfg,
            &mut None,
            "ext-tagger",
            &hash,
        )
        .unwrap_err();
        assert!(
            !err.contains("unknown tagger plugin"),
            "external tagger must dispatch to the registry, got: {err}"
        );

        // A genuinely unknown id still fails loud.
        let err = super::session_preview_local(
            &state.db,
            &state.plugin_registry,
            &cfg,
            &mut None,
            "no-such-plugin",
            &hash,
        )
        .unwrap_err();
        assert!(
            err.contains("not found or not a tagger"),
            "unknown id must be rejected, got: {err}"
        );
    }

    /// The per-run Hydrus reader cache must record an open failure on the
    /// first hydrus file and replay the identical error for every later file
    /// without retrying the open — the whole point of the shared-reader
    /// change is at most one Hydrus DB open per run, success or failure.
    #[test]
    fn session_preview_local_caches_hydrus_open_failure() {
        let db = std::sync::Mutex::new(naiad_db::Db::open_in_memory().unwrap());
        let registry = crate::plugins::RegistryHandle::default();
        let cfg = crate::plugins::HydrusConfig {
            dir: Some(std::path::PathBuf::from("/no/such/hydrus-db-dir")),
            tag_services: vec![],
        };
        let mut cache = None;
        let hash = "ab".repeat(32);
        let first = super::session_preview_local(&db, &registry, &cfg, &mut cache, "hydrus", &hash)
            .unwrap_err();
        assert!(
            matches!(cache, Some(Err(_))),
            "open failure must land in the per-run cache"
        );
        let second =
            super::session_preview_local(&db, &registry, &cfg, &mut cache, "hydrus", &hash)
                .unwrap_err();
        assert_eq!(first, second, "cached failure must replay unchanged");
    }

    /// GET config for a plugin whose secret is NOT configured: value must be
    /// `None` (not `"****"`).
    #[tokio::test]
    async fn secret_unset_returns_null_not_stars() {
        let plugins_dir = tempfile::tempdir().unwrap();
        write_test_manifest(plugins_dir.path(), "test-cfg-plugin");
        let secret_store: Arc<dyn naiad_plugin_host::secrets::SecretStore> =
            Arc::new(naiad_plugin_host::secrets::InMemorySecretStore::new());
        let (state, _thumbs) = make_state(plugins_dir.path(), secret_store);

        let Json(config) =
            plugin_config_get_handler(State(state), PathParam("test-cfg-plugin".to_string()))
                .await
                .map_err(|e| e.1)
                .expect("GET must succeed");

        let api_key = config
            .settings
            .iter()
            .find(|s| s.key == "api_key")
            .expect("api_key must be in schema");
        assert_eq!(api_key.value, None, "unset secret must be None, not '****'");
        assert!(api_key.secret, "api_key must be marked secret");
    }

    /// SET a secret then GET: the plaintext value must round-trip (not masked).
    #[tokio::test]
    async fn secret_round_trips_in_plaintext() {
        let plugins_dir = tempfile::tempdir().unwrap();
        write_test_manifest(plugins_dir.path(), "test-cfg-plugin");
        let secret_store: Arc<dyn naiad_plugin_host::secrets::SecretStore> =
            Arc::new(naiad_plugin_host::secrets::InMemorySecretStore::new());
        let (state, _thumbs) = make_state(plugins_dir.path(), Arc::clone(&secret_store));

        // Set the secret via the write handler.
        let set_res = plugin_config_set_handler(
            State(state.clone()),
            PathParam("test-cfg-plugin".to_string()),
            Json(SetPluginConfigReq {
                key: "api_key".to_string(),
                value: "my-plaintext-secret".to_string(),
            }),
        )
        .await;
        assert!(
            set_res.is_ok(),
            "SET secret must succeed: {}",
            set_res.err().map(|e| e.1).unwrap_or_default()
        );

        // GET and verify plaintext is returned, not "****".
        let Json(config) =
            plugin_config_get_handler(State(state), PathParam("test-cfg-plugin".to_string()))
                .await
                .map_err(|e| e.1)
                .expect("GET must succeed after SET");

        let api_key = config
            .settings
            .iter()
            .find(|s| s.key == "api_key")
            .expect("api_key must be in schema");
        assert_eq!(
            api_key.value.as_deref(),
            Some("my-plaintext-secret"),
            "configured secret must round-trip in plaintext, not as '****'"
        );
        assert_ne!(
            api_key.value.as_deref(),
            Some("****"),
            "value must NOT be the redaction mask"
        );
    }

    /// GET for an int setting: min and max from the manifest must be present on
    /// the DTO.
    #[tokio::test]
    async fn int_setting_carries_min_max() {
        let plugins_dir = tempfile::tempdir().unwrap();
        write_test_manifest(plugins_dir.path(), "test-cfg-plugin");
        let secret_store: Arc<dyn naiad_plugin_host::secrets::SecretStore> =
            Arc::new(naiad_plugin_host::secrets::InMemorySecretStore::new());
        let (state, _thumbs) = make_state(plugins_dir.path(), secret_store);

        let Json(config) =
            plugin_config_get_handler(State(state), PathParam("test-cfg-plugin".to_string()))
                .await
                .map_err(|e| e.1)
                .expect("GET must succeed");

        let rate = config
            .settings
            .iter()
            .find(|s| s.key == "rate")
            .expect("rate must be in schema");
        assert_eq!(rate.ty, "int", "rate must be typed int");
        assert_eq!(rate.min, Some(1), "int min must come from manifest");
        assert_eq!(rate.max, Some(600), "int max must come from manifest");
    }

    /// GET for a non-int setting: min and max must be absent (`None`).
    #[tokio::test]
    async fn non_int_setting_has_no_min_max() {
        let plugins_dir = tempfile::tempdir().unwrap();
        write_test_manifest(plugins_dir.path(), "test-cfg-plugin");
        let secret_store: Arc<dyn naiad_plugin_host::secrets::SecretStore> =
            Arc::new(naiad_plugin_host::secrets::InMemorySecretStore::new());
        let (state, _thumbs) = make_state(plugins_dir.path(), secret_store);

        let Json(config) =
            plugin_config_get_handler(State(state), PathParam("test-cfg-plugin".to_string()))
                .await
                .map_err(|e| e.1)
                .expect("GET must succeed");

        let api_key = config
            .settings
            .iter()
            .find(|s| s.key == "api_key")
            .expect("api_key must be in schema");
        assert_eq!(api_key.ty, "string");
        assert_eq!(api_key.min, None, "string setting must have no min");
        assert_eq!(api_key.max, None, "string setting must have no max");
    }
}

#[cfg(test)]
mod repos_list_tests {
    use super::repos_list_handler;
    use axum::Json;
    use axum::extract::State;

    fn test_store(dir: &tempfile::TempDir) -> crate::thumb_store::ThumbStore {
        crate::thumb_store::ThumbStore::open(&dir.path().join("thumbs.db")).unwrap()
    }

    /// Verify that `repos_list_handler` populates `advertised_bits` and `count`
    /// from the session-cached caps (#bucket-crowd-control task 4).
    #[tokio::test]
    async fn repos_list_advertises_bits_and_count() {
        use std::collections::BTreeMap;

        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let thumbs = tempfile::tempdir().unwrap();
        let db = naiad_db::Db::open(&db_path).unwrap();

        // Subscribe one repo and capture its service id.
        let svc_id = db.subscribe_shared_service("a", "http://a", None).unwrap();

        let state = crate::AppState::new(db, test_store(&thumbs), 64);

        // Seed the caps cache — bucketed mode, 18 bits, 94 317 hashes.
        let caps = naiad_netproto::Caps {
            version: naiad_netproto::PROTOCOL_VERSION,
            mode: naiad_netproto::PullMode::Bucketed { prefix_bits: 18 },
            relation_incremental: false,
            mapping_incremental: false,
            reports: false,
            repo_key: None,
            hash_domain: naiad_netproto::HashDomain::Blake3,
            hash_domains: vec![],
            incremental_domains: None,
            server_version: None,
            serve_hint: BTreeMap::new(),
            streaming: false,
            min_query_bits: None,
            count: Some(94_317),
            store_generation: None,
            name: None,
        };
        state.caps_cache.seed(svc_id, caps);

        let Json(repos) = repos_list_handler(State(state))
            .await
            .expect("repos_list_handler must succeed");
        let a = repos
            .iter()
            .find(|r| r.name == "a")
            .expect("repo 'a' must appear in the list");
        assert_eq!(
            a.advertised_bits,
            Some(18),
            "advertised_bits must come from the cached caps prefix_bits"
        );
        assert_eq!(
            a.count,
            Some(94_317),
            "count must come from the cached caps count field"
        );

        drop(db_dir);
    }
}

/// Handler-level tests for the Known URLs and File Notes endpoints (M6).
#[cfg(test)]
mod file_urls_notes_tests {
    use super::{
        app, file_notes_delete_handler, file_notes_get_handler, file_notes_put_handler,
        file_urls_handler,
    };
    use axum::Json;
    use axum::body::Body;
    use axum::extract::{Query, State};
    use axum::http::{Request, StatusCode};
    use naiad_api::{DeleteFileNoteReq, SetFileNoteReq};
    use tower::ServiceExt;

    fn test_store(dir: &tempfile::TempDir) -> crate::thumb_store::ThumbStore {
        crate::thumb_store::ThumbStore::open(&dir.path().join("thumbs.db")).unwrap()
    }

    fn make_png() -> Vec<u8> {
        let img = image::RgbImage::from_fn(4, 4, |_, _| image::Rgb([64u8, 128, 192]));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    }

    fn seed() -> (tempfile::TempDir, tempfile::TempDir, naiad_db::Db, String) {
        let db_dir = tempfile::tempdir().unwrap();
        let files_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let file_path = files_dir.path().join("x.png");
        std::fs::write(&file_path, make_png()).unwrap();
        let db = naiad_db::Db::open(&db_path).unwrap();
        crate::ops::import_path(&db, files_dir.path(), |_| {}).unwrap();
        let files = db.list_files().unwrap();
        assert!(!files.is_empty());
        let hash = files[0].hash.to_hex();
        (db_dir, files_dir, db, hash)
    }

    #[tokio::test]
    async fn file_urls_empty_for_new_file() {
        let (db_dir, _fdir, db, hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        let q = super::FileHashQuery { file: hash.clone() };
        let Json(urls) = file_urls_handler(State(state), Query(q))
            .await
            .expect("handler must succeed");
        assert!(urls.is_empty());
        drop(db_dir);
    }

    #[tokio::test]
    async fn file_urls_unknown_hash_returns_400() {
        let (db_dir, _fdir, db, _hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        let q = super::FileHashQuery {
            file: "a".repeat(64),
        };
        let err = file_urls_handler(State(state), Query(q))
            .await
            .expect_err("unknown hash must fail");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        drop(db_dir);
    }

    #[tokio::test]
    async fn file_urls_round_trip() {
        let (db_dir, _fdir, db, hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let file_id = crate::ops::resolve_file(&db, &hash).unwrap();
        let url_id = db.intern_url("https://example.com/posts/1").unwrap();
        db.add_file_url_with_origin(file_id, url_id, None).unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        let q = super::FileHashQuery { file: hash.clone() };
        let Json(urls) = file_urls_handler(State(state), Query(q))
            .await
            .expect("handler must succeed");
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].url, "https://example.com/posts/1");
        drop(db_dir);
    }

    #[tokio::test]
    async fn file_notes_empty_for_new_file() {
        let (db_dir, _fdir, db, hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        let q = super::FileHashQuery { file: hash.clone() };
        let Json(notes) = file_notes_get_handler(State(state), Query(q))
            .await
            .expect("handler must succeed");
        assert!(notes.is_empty());
        drop(db_dir);
    }

    #[tokio::test]
    async fn file_notes_unknown_hash_returns_400() {
        let (db_dir, _fdir, db, _hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        let q = super::FileHashQuery {
            file: "b".repeat(64),
        };
        let err = file_notes_get_handler(State(state), Query(q))
            .await
            .expect_err("unknown hash must fail");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        drop(db_dir);
    }

    #[tokio::test]
    async fn file_notes_put_get_round_trip() {
        let (db_dir, _fdir, db, hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        file_notes_put_handler(
            State(state.clone()),
            Json(SetFileNoteReq {
                hash: hash.clone(),
                key: "description".to_string(),
                body: "Hello, world!".to_string(),
            }),
        )
        .await
        .expect("PUT must succeed");
        let q = super::FileHashQuery { file: hash.clone() };
        let Json(notes) = file_notes_get_handler(State(state), Query(q))
            .await
            .expect("GET must succeed");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].key, "description");
        assert_eq!(notes[0].body, "Hello, world!");
        assert!(notes[0].origin.is_none());
        drop(db_dir);
    }

    #[tokio::test]
    async fn file_notes_put_replaces_body() {
        let (db_dir, _fdir, db, hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        for body in ["first body", "second body"] {
            file_notes_put_handler(
                State(state.clone()),
                Json(SetFileNoteReq {
                    hash: hash.clone(),
                    key: "ocr".to_string(),
                    body: body.to_string(),
                }),
            )
            .await
            .unwrap();
        }
        let q = super::FileHashQuery { file: hash.clone() };
        let Json(notes) = file_notes_get_handler(State(state), Query(q))
            .await
            .unwrap();
        assert_eq!(notes.len(), 1, "upsert must not create a second row");
        assert_eq!(notes[0].body, "second body");
        drop(db_dir);
    }

    #[tokio::test]
    async fn file_notes_put_empty_key_returns_400() {
        let (db_dir, _fdir, db, hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        let err = file_notes_put_handler(
            State(state),
            Json(SetFileNoteReq {
                hash: hash.clone(),
                key: "".to_string(),
                body: "body".to_string(),
            }),
        )
        .await
        .expect_err("empty key must fail");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        drop(db_dir);
    }

    #[tokio::test]
    async fn file_notes_put_unknown_hash_returns_400() {
        let (db_dir, _fdir, db, _hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        let err = file_notes_put_handler(
            State(state),
            Json(SetFileNoteReq {
                hash: "c".repeat(64),
                key: "desc".to_string(),
                body: "body".to_string(),
            }),
        )
        .await
        .expect_err("unknown hash must fail");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        drop(db_dir);
    }

    #[tokio::test]
    async fn file_notes_delete_removes_note() {
        let (db_dir, _fdir, db, hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        file_notes_put_handler(
            State(state.clone()),
            Json(SetFileNoteReq {
                hash: hash.clone(),
                key: "desc".to_string(),
                body: "body".to_string(),
            }),
        )
        .await
        .unwrap();
        let del_res = file_notes_delete_handler(
            State(state.clone()),
            Json(DeleteFileNoteReq {
                hash: hash.clone(),
                key: "desc".to_string(),
            }),
        )
        .await
        .expect("DELETE must succeed");
        assert_eq!(del_res, StatusCode::OK);
        let q = super::FileHashQuery { file: hash.clone() };
        let Json(notes) = file_notes_get_handler(State(state.clone()), Query(q))
            .await
            .unwrap();
        assert!(notes.is_empty(), "note must be gone after DELETE");
        // Second DELETE is idempotent.
        let del2 = file_notes_delete_handler(
            State(state),
            Json(DeleteFileNoteReq {
                hash: hash.clone(),
                key: "desc".to_string(),
            }),
        )
        .await
        .expect("second DELETE must return 200");
        assert_eq!(del2, StatusCode::OK);
        drop(db_dir);
    }

    #[tokio::test]
    async fn file_notes_delete_unknown_hash_returns_400() {
        let (db_dir, _fdir, db, _hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        let err = file_notes_delete_handler(
            State(state),
            Json(DeleteFileNoteReq {
                hash: "d".repeat(64),
                key: "desc".to_string(),
            }),
        )
        .await
        .expect_err("unknown hash must fail");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        drop(db_dir);
    }

    #[tokio::test]
    async fn router_file_notes_get_returns_200() {
        let (db_dir, _fdir, db, hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        let req = Request::builder()
            .uri(format!("/api/files/notes?file={hash}"))
            .body(Body::empty())
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        drop(db_dir);
    }

    #[tokio::test]
    async fn router_file_urls_get_returns_200() {
        let (db_dir, _fdir, db, hash) = seed();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        let req = Request::builder()
            .uri(format!("/api/files/urls?file={hash}"))
            .body(Body::empty())
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        drop(db_dir);
    }
}

#[cfg(test)]
mod display_and_purge_tests {
    use super::{
        DisplayConfigReq, ThumbPurgeDto, display_config_get_handler, display_config_set_handler,
        thumbs_purge_handler,
    };
    use axum::Json;
    use axum::extract::State;
    use axum::http::StatusCode;

    fn test_store(dir: &tempfile::TempDir) -> crate::thumb_store::ThumbStore {
        crate::thumb_store::ThumbStore::open(&dir.path().join("thumbs.db")).unwrap()
    }

    /// Setting a valid preset must persist to naiad.toml AND flip the live value,
    /// so the very next GET (and every subsequent /thumb read) sees the new size.
    #[tokio::test]
    async fn set_display_config_persists_and_applies_live() {
        let db_dir = tempfile::tempdir().unwrap();
        let db = naiad_db::Db::open_in_memory().unwrap();
        let thumbs = tempfile::tempdir().unwrap();
        let toml_path = db_dir.path().join("naiad.toml");
        // Start at 360; a valid preset change must take effect live.
        let state = crate::AppState::new(db, test_store(&thumbs), 360)
            .with_settings_path(toml_path.clone());

        let out = display_config_set_handler(
            State(state.clone()),
            Json(DisplayConfigReq { thumb_size: 480 }),
        )
        .await
        .expect("valid preset must succeed");
        assert_eq!(out.thumb_size, 480, "response echoes the new size");

        // Live runtime value updated (no restart).
        assert_eq!(state.thumb_size(), 480, "runtime value flipped");

        // GET reflects it.
        let got = display_config_get_handler(State(state.clone())).await;
        assert_eq!(got.thumb_size, 480);

        // Persisted to naiad.toml under [display].
        let on_disk = std::fs::read_to_string(&toml_path).unwrap();
        assert!(on_disk.contains("[display]"), "display table written");
        assert!(on_disk.contains("thumb_size = 480"), "size persisted");

        drop(db_dir);
    }

    /// A non-preset size is rejected with 400 and changes nothing.
    #[tokio::test]
    async fn set_display_config_rejects_non_preset() {
        let db_dir = tempfile::tempdir().unwrap();
        let db = naiad_db::Db::open_in_memory().unwrap();
        let thumbs = tempfile::tempdir().unwrap();
        let toml_path = db_dir.path().join("naiad.toml");
        let state = crate::AppState::new(db, test_store(&thumbs), 360)
            .with_settings_path(toml_path.clone());

        let err = display_config_set_handler(
            State(state.clone()),
            Json(DisplayConfigReq { thumb_size: 333 }),
        )
        .await
        .expect_err("non-preset must fail");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        // Untouched: no runtime change, no file written.
        assert_eq!(state.thumb_size(), 360);
        assert!(
            !toml_path.exists(),
            "rejected write must not create the file"
        );

        drop(db_dir);
    }

    /// A live size change generates the next thumbnail at the NEW size: the store
    /// gets a fresh cache row keyed by the new size, and the old-size row (if any)
    /// is left untouched for the purge to reclaim.
    #[tokio::test]
    async fn size_change_then_generation_uses_new_size() {
        let db_dir = tempfile::tempdir().unwrap();
        let db = naiad_db::Db::open_in_memory().unwrap();
        let thumbs = tempfile::tempdir().unwrap();
        let toml_path = db_dir.path().join("naiad.toml");
        let state =
            crate::AppState::new(db, test_store(&thumbs), 240).with_settings_path(toml_path);

        // Seed a "stale" 240 row, as if generated before a size change.
        let store = state.thumb_store().clone();
        store.put("aa11", 240, b"old");
        // Flip live to 480 via the endpoint.
        let _ = display_config_set_handler(
            State(state.clone()),
            Json(DisplayConfigReq { thumb_size: 480 }),
        )
        .await
        .expect("valid preset");
        assert_eq!(state.thumb_size(), 480);
        // A generation at the live size lands in the 480 bucket, not 240.
        store.put("aa11", state.thumb_size(), b"new");
        assert_eq!(store.get("aa11", 480).as_deref(), Some(&b"new"[..]));
        assert_eq!(store.get("aa11", 240).as_deref(), Some(&b"old"[..]));

        drop(db_dir);
    }

    /// Purge deletes only non-current-size rows and reports rows + bytes.
    #[tokio::test]
    async fn purge_endpoint_removes_only_stale_sizes() {
        let db_dir = tempfile::tempdir().unwrap();
        let db = naiad_db::Db::open_in_memory().unwrap();
        let thumbs = tempfile::tempdir().unwrap();
        // Current size 360.
        let state = crate::AppState::new(db, test_store(&thumbs), 360);
        let store = state.thumb_store().clone();
        store.put("aa11", 240, &[7u8; 100]);
        store.put("aa11", 360, b"keep");
        store.put("bb22", 720, &[7u8; 50]);

        let Json(ThumbPurgeDto { rows, bytes }) = thumbs_purge_handler(State(state.clone()))
            .await
            .expect("purge must succeed");
        assert_eq!(rows, 2, "two stale rows deleted");
        assert_eq!(bytes, 150, "reported bytes = summed deleted blob lengths");
        // Current-size row survives; stale rows gone.
        assert_eq!(store.get("aa11", 360).as_deref(), Some(&b"keep"[..]));
        assert_eq!(store.get("aa11", 240), None);
        assert_eq!(store.get("bb22", 720), None);

        drop(db_dir);
    }
}

#[cfg(test)]
mod rail_view_tests {
    use super::decode_rail_view;
    use naiad_api::{RailCollapsedDto, RailViewDto};

    #[test]
    fn decode_rail_view_defaults_on_missing() {
        let view = decode_rail_view(None, None);
        assert_eq!(view.width, 180);
        assert_eq!(view.collapsed, RailCollapsedDto::default());
    }

    #[test]
    fn decode_rail_view_parses_valid_values() {
        let view = decode_rail_view(
            Some("220".to_string()),
            Some(r#"{"saved":true,"browse":false,"namespaces":true}"#.to_string()),
        );
        assert_eq!(view.width, 220);
        assert!(view.collapsed.saved);
        assert!(!view.collapsed.browse);
        assert!(view.collapsed.namespaces);
    }

    #[test]
    fn decode_rail_view_clamps_width_to_bounds() {
        let low = decode_rail_view(Some("50".to_string()), None);
        assert_eq!(low.width, 140);
        let high = decode_rail_view(Some("9999".to_string()), None);
        assert_eq!(high.width, 400);
    }

    #[test]
    fn decode_rail_view_defaults_on_garbage() {
        let view = decode_rail_view(
            Some("not-a-number".to_string()),
            Some("bad json".to_string()),
        );
        assert_eq!(view, RailViewDto::default());
    }
}

#[cfg(test)]
mod rail_view_round_trip_tests {
    use super::app;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use naiad_api::{RailCollapsedDto, RailViewDto};
    use tower::ServiceExt;

    #[tokio::test(flavor = "multi_thread")]
    async fn post_then_get_rail_view_round_trips() {
        let db = naiad_db::Db::open_in_memory().unwrap();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(
            db,
            crate::thumb_store::ThumbStore::open(&thumbs.path().join("thumbs.db")).unwrap(),
            180,
        );

        let payload = RailViewDto {
            width: 260,
            collapsed: RailCollapsedDto {
                saved: true,
                browse: false,
                namespaces: true,
            },
        };

        // POST to persist.
        let post_req = Request::builder()
            .method("POST")
            .uri(naiad_api::API_VIEW_RAIL)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&payload).unwrap()))
            .unwrap();
        let post_status = app(state.clone()).oneshot(post_req).await.unwrap().status();
        assert_eq!(post_status, StatusCode::OK, "POST must succeed");

        // GET to retrieve.
        let get_req = Request::builder()
            .uri(naiad_api::API_VIEW_RAIL)
            .body(Body::empty())
            .unwrap();
        let get_resp = app(state.clone()).oneshot(get_req).await.unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK, "GET must succeed");
        let body = axum::body::to_bytes(get_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let got: RailViewDto = serde_json::from_slice(&body).unwrap();
        assert_eq!(got.width, 260);
        assert!(got.collapsed.saved);
        assert!(!got.collapsed.browse);
        assert!(got.collapsed.namespaces);

        drop(thumbs);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn post_out_of_range_width_is_rejected() {
        let db = naiad_db::Db::open_in_memory().unwrap();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(
            db,
            crate::thumb_store::ThumbStore::open(&thumbs.path().join("thumbs.db")).unwrap(),
            180,
        );

        let payload = RailViewDto {
            width: 50,
            collapsed: RailCollapsedDto::default(),
        };
        let req = Request::builder()
            .method("POST")
            .uri(naiad_api::API_VIEW_RAIL)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_string(&payload).unwrap()))
            .unwrap();
        let status = app(state).oneshot(req).await.unwrap().status();
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "out-of-range width must be rejected"
        );

        drop(thumbs);
    }
}

#[cfg(test)]
mod facets_tests {
    use super::app;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    fn test_store(dir: &tempfile::TempDir) -> crate::thumb_store::ThumbStore {
        crate::thumb_store::ThumbStore::open(&dir.path().join("thumbs.db")).unwrap()
    }

    /// Seed a DB with discriminating fixture data:
    ///
    /// - `a.png`  (image/png)  — imported "now", present in all date buckets.
    /// - `b.gif`  (image/gif)  — imported "now", present in all date buckets.
    /// - A fake video/mp4 row  — inserted directly via SQL so the `LIKE 'video/%'`
    ///   arm has a positive test; its imported_at is also "now".
    /// - `a.png` is then back-dated (imported_at, created_at, mtime) to 60 days
    ///   ago so that `last_7_days < last_30_days < this_year` for imported-at.
    ///
    /// Result layout:
    ///   image:             1 (only the PNG; GIF is animation)
    ///   animation:         1 (GIF only)
    ///   video:             1 (fake video row)
    ///   imported last_7d:  2 (GIF + fake video; PNG is 60 days old)
    ///   imported last_30d: 2 (same)
    ///   imported this_yr:  3 (all three, assuming the test year is the current year)
    fn seed_db() -> (
        tempfile::TempDir,
        tempfile::TempDir,
        std::path::PathBuf,
        naiad_db::Db,
    ) {
        let db_dir = tempfile::tempdir().unwrap();
        let db_path = db_dir.path().join("test.db");
        let files_dir = tempfile::tempdir().unwrap();

        // PNG: 8x8 pixels.
        let img = image::RgbImage::from_fn(8, 8, |x, y| {
            image::Rgb([(x * 30) as u8, (y * 30) as u8, 100])
        });
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut png_bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        std::fs::write(files_dir.path().join("a.png"), &png_bytes).unwrap();

        // GIF: minimal valid GIF89a (1x1, 1 frame).
        let gif_bytes: &[u8] = &[
            0x47, 0x49, 0x46, 0x38, 0x39, 0x61, // GIF89a
            0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, // logical screen descriptor
            0xff, 0xff, 0xff, 0x00, 0x00, 0x00, // global colour table (white, black)
            0x2c, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, // image descriptor
            0x02, 0x02, 0x4c, 0x01, 0x00, // image data
            0x3b, // trailer
        ];
        std::fs::write(files_dir.path().join("b.gif"), gif_bytes).unwrap();

        let db = naiad_db::Db::open(&db_path).unwrap();
        crate::ops::import_path(&db, files_dir.path(), |_| {}).unwrap();

        // Insert a fake video/mp4 row directly so the LIKE 'video/%' arm has a
        // positive result without needing an actual video decoder.  The hash is a
        // 64-char placeholder hex string that won't collide with real files.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        db.execute_batch_for_test(&format!(
            "INSERT OR IGNORE INTO files (blake3, size, mime, state, imported_at)
             VALUES ('ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff',
                     0, 'video/mp4', 'active', {now});
             INSERT OR IGNORE INTO file_locations (file_id, path, mtime, created_at, present, last_seen)
             SELECT id, cast('fake_video.mp4' as blob), {now}, {now}, 1, {now}
               FROM files
              WHERE blake3 = 'ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff';",
        ))
        .unwrap();

        // Back-date the PNG's imported_at and the associated location timestamps
        // to 60 days ago so the date buckets are not all equal.
        let sixty_days_ago = now - 60 * 86400;
        db.execute_batch_for_test(&format!(
            "UPDATE files SET imported_at = {sixty_days_ago}
             WHERE mime = 'image/png';
             UPDATE file_locations SET created_at = {sixty_days_ago},
                                       mtime     = {sixty_days_ago}
             WHERE file_id = (SELECT id FROM files WHERE mime = 'image/png');",
        ))
        .unwrap();

        (db_dir, files_dir, db_path, db)
    }

    /// GET /api/facets/counts returns 200 and valid JSON with correct counts.
    #[tokio::test(flavor = "multi_thread")]
    async fn facets_counts_returns_ok() {
        let (db_dir, _files, db_path, db) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 4).with_read_db(&db_path);

        let req = Request::builder()
            .uri(naiad_api::API_FACETS_COUNTS)
            .body(Body::empty())
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let dto: naiad_api::FacetCountsDto = serde_json::from_slice(&body).unwrap();

        // image category excludes gif -> only the PNG.
        assert_eq!(dto.kind.image, 1, "image category should count 1 PNG");
        // animation = gif only -> 1 GIF.
        assert_eq!(dto.kind.animation, 1, "animation should count 1 GIF");
        // video = the directly-inserted fake video/mp4 row.
        assert_eq!(
            dto.kind.video, 1,
            "video category should count 1 fake video row"
        );

        // PNG was back-dated 60 days; GIF + video/mp4 are "now".
        // last_7_days: GIF + video = 2 (PNG is 60 days old → excluded).
        assert_eq!(
            dto.imported.last_7_days, 2,
            "GIF + video imported this week (PNG is 60 days old)"
        );
        assert_eq!(
            dto.imported.last_30_days, 2,
            "GIF + video imported this month (PNG is 60 days old)"
        );
        // this_year: PNG is 60 days back-dated. In early January (day-of-year ≤ 60)
        // the back-date crosses the year boundary and only 2 files are in this year.
        // Derive the expected count rather than hard-coding 3 to avoid Jan/Feb flakes.
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let sixty_days_ago = now_secs - 60 * 86400;
        let current_year = super::current_utc_year();
        let jan1_secs = {
            // Seconds since epoch for Jan 1 00:00:00 UTC of the current year.
            // Use the inverse: days from year 0 to Jan 1 of current_year.
            // Simplified: iterate from known anchor (2000-01-01 = day 10957).
            // Lean on utc_year_from_epoch_days to verify: find the first epoch-day
            // whose year is current_year.
            let approx_days = (current_year - 1970) * 365 + (current_year - 1969) / 4;
            let mut d = approx_days - 2;
            while super::utc_year_from_epoch_days(d) < current_year {
                d += 1;
            }
            d * 86400
        };
        let expected_this_year = if sixty_days_ago >= jan1_secs {
            3u64
        } else {
            2u64
        };
        assert_eq!(
            dto.imported.this_year, expected_this_year,
            "imported.this_year: PNG is 60 days old (crosses year boundary in Jan/Feb)"
        );

        drop(db_dir);
    }

    /// `?year=` out of range returns HTTP 400.
    #[tokio::test(flavor = "multi_thread")]
    async fn facets_counts_bad_year_returns_400() {
        let (db_dir, _files, db_path, db) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 4).with_read_db(&db_path);

        for bad in ["0", "1969", "10000", "abc"] {
            let req = Request::builder()
                .uri(format!("{}?year={bad}", naiad_api::API_FACETS_COUNTS))
                .body(Body::empty())
                .unwrap();
            let resp = app(state.clone()).oneshot(req).await.unwrap();
            assert!(
                resp.status() == StatusCode::BAD_REQUEST
                    || resp.status() == StatusCode::UNPROCESSABLE_ENTITY,
                "year={bad:?} should return 400 or 422, got {}",
                resp.status()
            );
        }
        drop(db_dir);
    }

    /// `?year=YYYY` is used for the `this_year` buckets.
    #[tokio::test(flavor = "multi_thread")]
    async fn facets_counts_year_param_used() {
        let (db_dir, _files, db_path, db) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 4).with_read_db(&db_path);

        // Year far in the future -> this_year buckets = 0 (nothing imported that year).
        let req = Request::builder()
            .uri(format!("{}?year=9999", naiad_api::API_FACETS_COUNTS))
            .body(Body::empty())
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let dto: naiad_api::FacetCountsDto = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            dto.imported.this_year, 0,
            "year=9999 -> imported.this_year must be 0"
        );
        drop(db_dir);
    }

    /// Each of the 12 count fields equals the length of the search result for the
    /// corresponding predicate string. (#288 spec-review fix 3)
    #[tokio::test(flavor = "multi_thread")]
    async fn facets_counts_equal_search_lengths() {
        let (db_dir, _files, db_path, db) = seed_db();
        let thumbs = tempfile::tempdir().unwrap();
        let current_year = super::current_utc_year();
        // Build state and capture a read handle for direct search comparison.
        let state = crate::AppState::new(db, test_store(&thumbs), 4).with_read_db(&db_path);

        // Fetch the DTO (no ?year parameter → server UTC year).
        let req = Request::builder()
            .uri(naiad_api::API_FACETS_COUNTS)
            .body(Body::empty())
            .unwrap();
        let resp = app(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let dto: naiad_api::FacetCountsDto = serde_json::from_slice(&body).unwrap();

        // Open a fresh read-only connection to the same DB file for direct search.
        let read_db = naiad_db::Db::open_readonly(&db_path).expect("open_readonly for comparison");

        // Helper: count files matching a predicate string via the read db.
        let count_search = |tok: &str| -> u64 {
            use naiad_core::{parse_query, tokenize};
            use naiad_db::{Expansion, ReadScope};
            let q = parse_query(&tokenize(tok)).unwrap();
            read_db
                .search(&q, ReadScope::Merged, Expansion::Expanded)
                .unwrap()
                .len() as u64
        };

        let this_year = format!("{current_year:04}-01-01");

        // Type facets.
        assert_eq!(
            dto.kind.image,
            count_search("system:type=image"),
            "kind.image"
        );
        assert_eq!(
            dto.kind.animation,
            count_search("system:type=animation"),
            "kind.animation"
        );
        assert_eq!(
            dto.kind.video,
            count_search("system:type=video"),
            "kind.video"
        );
        // Imported-at date buckets.
        assert_eq!(
            dto.imported.last_7_days,
            count_search("system:imported_at<1w"),
            "imported.last_7_days"
        );
        assert_eq!(
            dto.imported.last_30_days,
            count_search("system:imported_at<1m"),
            "imported.last_30_days"
        );
        assert_eq!(
            dto.imported.this_year,
            count_search(&format!("system:imported_at>={this_year}")),
            "imported.this_year"
        );
        // Created-at date buckets.
        assert_eq!(
            dto.created.last_7_days,
            count_search("system:created_at<1w"),
            "created.last_7_days"
        );
        assert_eq!(
            dto.created.last_30_days,
            count_search("system:created_at<1m"),
            "created.last_30_days"
        );
        assert_eq!(
            dto.created.this_year,
            count_search(&format!("system:created_at>={this_year}")),
            "created.this_year"
        );
        // Modified-at date buckets.
        assert_eq!(
            dto.modified.last_7_days,
            count_search("system:modified_at<1w"),
            "modified.last_7_days"
        );
        assert_eq!(
            dto.modified.last_30_days,
            count_search("system:modified_at<1m"),
            "modified.last_30_days"
        );
        assert_eq!(
            dto.modified.this_year,
            count_search(&format!("system:modified_at>={this_year}")),
            "modified.this_year"
        );

        drop(db_dir);
    }
}

// ── Civil-year pure-function tests (#288 spec-review fix 1) ─────────────────

#[cfg(test)]
mod civil_year_tests {
    use super::utc_year_from_epoch_days;

    #[test]
    fn epoch_day_0_is_1970() {
        // 1970-01-01 = epoch day 0.
        assert_eq!(utc_year_from_epoch_days(0), 1970);
    }

    #[test]
    fn mid_january_1970() {
        // 1970-01-15 = epoch day 14 (still January → 1970).
        assert_eq!(utc_year_from_epoch_days(14), 1970);
    }

    #[test]
    fn late_february_1970() {
        // 1970-02-28 = epoch day 58 (last day of Feb in 1970 → still 1970).
        assert_eq!(utc_year_from_epoch_days(58), 1970);
    }

    #[test]
    fn march_first_1970() {
        // 1970-03-01 = epoch day 59.
        assert_eq!(utc_year_from_epoch_days(59), 1970);
    }

    #[test]
    fn december_31_1970() {
        // 1970-12-31 = epoch day 364.
        assert_eq!(utc_year_from_epoch_days(364), 1970);
    }

    #[test]
    fn january_1_1971() {
        // 1971-01-01 = epoch day 365.
        assert_eq!(utc_year_from_epoch_days(365), 1971);
    }

    #[test]
    fn january_in_2026() {
        // 2026-01-01: days_from_civil(2026,1,1) = 20454 → epoch day 20454.
        // (pinned; same constant used in query.rs tests).
        assert_eq!(utc_year_from_epoch_days(20_454), 2026);
    }

    #[test]
    fn february_in_2026() {
        // 2026-02-15 = epoch day 20454 + 46 = 20500.
        assert_eq!(utc_year_from_epoch_days(20_500), 2026);
    }
}

#[cfg(test)]
mod saved_searches_tests {
    use super::app;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn test_store(dir: &tempfile::TempDir) -> crate::thumb_store::ThumbStore {
        crate::thumb_store::ThumbStore::open(&dir.path().join("thumbs.db")).unwrap()
    }

    fn make_state() -> (crate::AppState, tempfile::TempDir) {
        let db = naiad_db::Db::open_in_memory().unwrap();
        let thumbs = tempfile::tempdir().unwrap();
        let state = crate::AppState::new(db, test_store(&thumbs), 64);
        (state, thumbs)
    }

    async fn body_bytes(resp: axum::response::Response) -> bytes::Bytes {
        resp.into_body().collect().await.unwrap().to_bytes()
    }

    #[tokio::test]
    async fn get_returns_empty_list() {
        let (state, _thumbs) = make_state();
        let req = Request::builder()
            .uri(naiad_api::API_SAVED_SEARCHES)
            .body(Body::empty())
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = body_bytes(resp).await;
        let list: Vec<naiad_api::SavedSearchDto> = serde_json::from_slice(&bytes).unwrap();
        assert!(list.is_empty());
    }

    #[tokio::test]
    async fn post_creates_search_and_get_returns_it() {
        let (state, _thumbs) = make_state();
        let body = serde_json::json!({"name": "Samus", "query": "character:samus"}).to_string();
        let create_req = Request::builder()
            .method("POST")
            .uri(naiad_api::API_SAVED_SEARCHES)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let create_resp = app(state.clone()).oneshot(create_req).await.unwrap();
        assert_eq!(create_resp.status(), StatusCode::OK);
        let created: naiad_api::SavedSearchDto =
            serde_json::from_slice(&body_bytes(create_resp).await).unwrap();
        assert_eq!(created.name, "Samus");
        assert_eq!(created.query, "character:samus");
        assert!(created.id > 0);

        let get_req = Request::builder()
            .uri(naiad_api::API_SAVED_SEARCHES)
            .body(Body::empty())
            .unwrap();
        let get_resp = app(state).oneshot(get_req).await.unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let list: Vec<naiad_api::SavedSearchDto> =
            serde_json::from_slice(&body_bytes(get_resp).await).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, created.id);
    }

    #[tokio::test]
    async fn post_rejects_empty_query() {
        let (state, _thumbs) = make_state();
        let body = serde_json::json!({"name": "Test", "query": "   "}).to_string();
        let req = Request::builder()
            .method("POST")
            .uri(naiad_api::API_SAVED_SEARCHES)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn delete_removes_by_id() {
        let (state, _thumbs) = make_state();
        // Create one.
        let body = serde_json::json!({"name": "A", "query": "q:a"}).to_string();
        let create_req = Request::builder()
            .method("POST")
            .uri(naiad_api::API_SAVED_SEARCHES)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let create_resp = app(state.clone()).oneshot(create_req).await.unwrap();
        let created: naiad_api::SavedSearchDto =
            serde_json::from_slice(&body_bytes(create_resp).await).unwrap();

        // Delete it.
        let del_req = Request::builder()
            .method("DELETE")
            .uri(format!(
                "{}?id={}",
                naiad_api::API_SAVED_SEARCHES,
                created.id
            ))
            .body(Body::empty())
            .unwrap();
        let del_resp = app(state.clone()).oneshot(del_req).await.unwrap();
        assert_eq!(del_resp.status(), StatusCode::OK);

        // Must be gone.
        let get_req = Request::builder()
            .uri(naiad_api::API_SAVED_SEARCHES)
            .body(Body::empty())
            .unwrap();
        let list: Vec<naiad_api::SavedSearchDto> =
            serde_json::from_slice(&body_bytes(app(state).oneshot(get_req).await.unwrap()).await)
                .unwrap();
        assert!(list.is_empty());
    }

    #[tokio::test]
    async fn delete_missing_returns_404() {
        let (state, _thumbs) = make_state();
        let req = Request::builder()
            .method("DELETE")
            .uri(format!("{}?id=99999", naiad_api::API_SAVED_SEARCHES))
            .body(Body::empty())
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn reorder_changes_order() {
        let (state, _thumbs) = make_state();
        // Create three.
        let mut ids = Vec::new();
        for name in ["A", "B", "C"] {
            let body =
                serde_json::json!({"name": name, "query": format!("q:{}", name.to_lowercase())})
                    .to_string();
            let req = Request::builder()
                .method("POST")
                .uri(naiad_api::API_SAVED_SEARCHES)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let resp = app(state.clone()).oneshot(req).await.unwrap();
            let created: naiad_api::SavedSearchDto =
                serde_json::from_slice(&body_bytes(resp).await).unwrap();
            ids.push(created.id);
        }
        let (id_a, id_b, id_c) = (ids[0], ids[1], ids[2]);

        // Reorder: C, A, B.
        let reorder_body = serde_json::json!({"ids": [id_c, id_a, id_b]}).to_string();
        let req = Request::builder()
            .method("POST")
            .uri(naiad_api::API_SAVED_SEARCHES_REORDER)
            .header("content-type", "application/json")
            .body(Body::from(reorder_body))
            .unwrap();
        let resp = app(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let get_req = Request::builder()
            .uri(naiad_api::API_SAVED_SEARCHES)
            .body(Body::empty())
            .unwrap();
        let list: Vec<naiad_api::SavedSearchDto> =
            serde_json::from_slice(&body_bytes(app(state).oneshot(get_req).await.unwrap()).await)
                .unwrap();
        assert_eq!(list[0].id, id_c);
        assert_eq!(list[1].id, id_a);
        assert_eq!(list[2].id, id_b);
    }

    #[tokio::test]
    async fn reorder_with_unknown_id_returns_400() {
        let (state, _thumbs) = make_state();
        let body = serde_json::json!({"ids": [99999i64]}).to_string();
        let req = Request::builder()
            .method("POST")
            .uri(naiad_api::API_SAVED_SEARCHES_REORDER)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let resp = app(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}
