//! `naiad-api` — the wire contract shared by the daemon and its clients.
//!
//! Pure data: serde DTOs plus the route path constants, so the daemon's router
//! and every client build URLs from one source of truth. No HTTP, DB, or async
//! deps live here (mirrors `core`'s dependency-light philosophy).

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

/// One file in a `list` or `search` response.
///
/// `hash` is the identity: reference a file by `hash` (e.g. `/file/{hash}`,
/// tag requests), never by round-tripping `path`. `name`/`path` are best-effort
/// *display* strings — a non-UTF-8 on-disk name is rendered lossily (`U+FFFD`),
/// so they must not be used as a key back into the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDto {
    pub hash: String,
    pub name: String,
    pub size: u64,
    pub path: String,
    pub imported_at: i64,
    pub created_at: Option<i64>,
    pub modified_at: Option<i64>,
    pub mime: Option<String>,
}

/// Request body for `POST /api/scan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReq {
    pub folder: String,
}

/// Result of a scan. `errors` lists per-file failures that were skipped (not
/// fatal); `imported` and `marked_missing` mirror the indexer's summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanSummary {
    pub imported: usize,
    pub marked_missing: usize,
    pub errors: Vec<ScanError>,
}

/// One skipped file during a scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanError {
    pub path: String,
    pub message: String,
}

/// A progress tick streamed during a scan over `GET /api/scan/stream`.
/// `total` is the determinate count of supported images that will be walked
/// (computed once before the scan via a cheap path-only pre-count).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanProgress {
    pub imported: u64,
    pub skipped: u64,
    pub total: u64,
}

/// Request body for `POST /api/tags/add` and `/api/tags/remove`. `file` is a
/// path-or-hash reference resolved by the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagsReq {
    pub file: String,
    pub tags: Vec<String>,
}

/// One manual tag for a bounded set of files. The entire batch is atomic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagBatchReq {
    pub hashes: Vec<String>,
    pub tag: String,
}

/// Counts unique files and newly inserted local mappings; `tag` is normalized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagBatchSummary {
    pub files: u64,
    pub added: u64,
    pub tag: String,
}

pub const TAG_BATCH_MAX_FILES: usize = 256;

/// A sibling alias `bad -> ideal`. Used both as a list item (`GET /api/siblings`)
/// and as the `POST /api/siblings/add` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiblingDto {
    pub bad: String,
    pub ideal: String,
}

/// Request body for `POST /api/siblings/remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiblingRemoveReq {
    pub bad: String,
}

/// A parent implication `child -> parent`. Used as a list item
/// (`GET /api/parents`), the add body, and the remove body (both fields needed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentDto {
    pub child: String,
    pub parent: String,
}

/// A subscribed tag repository: `POST /api/repos` body, `GET /api/repos` item.
/// `url` is the repository's base URL (it serves `GET /repo/snapshot`).
///
/// The `origin` field was removed in v0.2.6x (#166): the `repo add --origin`
/// flag was inert (no local producer stamps a non-null origin). The Hydrus
/// bridge (#124) is the first intended producer; origin wiring is deferred
/// to that issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDto {
    pub name: String,
    pub url: String,
    /// The effective privacy ceiling (max bucket-query width, prefix bits) that
    /// governs pulls from this repo — the #169 per-repo override if set, else the
    /// global `[privacy].max_query_bits` (#179). Always resolvable, so always
    /// `Some` when the daemon populates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_query_bits: Option<u32>,
    /// This repo's advertised minimum query width (prefix bits), from its cached
    /// caps (#179). `Some` only once the repo has been handshaken this session and
    /// runs a snapshot backend; `None` otherwise (unknown until first pull, or the
    /// repo enforces no floor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_query_bits: Option<u32>,
    /// This repo's advertised bucket width (prefix bits) from its cached caps —
    /// `Some` once handshaken this session and serving in bucketed mode, else
    /// `None`. The UI shows the EFFECTIVE width `min(advertised, ceiling)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertised_bits: Option<u32>,
    /// This repo's distinct-hash count from its cached caps. `Some` once
    /// handshaken this session against a count-advertising server. Drives the
    /// crowd↔bits conversion and the download estimate; `None` → the UI shows a
    /// bits-only control with no size estimate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// True for a detached service (#240): unsubscribed but keeping the tags it
    /// contributed. `url` is empty and no caps fields are populated. Additive —
    /// old clients that ignore it simply render an inert row.
    #[serde(default)]
    pub detached: bool,
    /// For a detached service: the number of mapping rows it still contributes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_mappings: Option<u64>,
}

/// Request body for `POST /api/repos/reattach` (#240): re-subscribe a detached
/// service under its kept name, restoring its URL. Distinct from `POST
/// /api/repos`, which never implicitly re-attaches under a server-advertised
/// name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoReattachReq {
    pub name: String,
    pub url: String,
}

/// Request body for `POST /api/repos`. `name` is an optional fallback used
/// only when the repo's caps advertise no name (older servers); the
/// server-advertised name always wins. Absent both → the URL hostname.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoAddReq {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Request body for `POST /api/repos/pull`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPullReq {
    pub name: String,
}

/// Result of a pull: how many owned files matched the snapshot and how many
/// mapping rows the service holds afterward (each pull is authoritative).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPullSummary {
    pub matched_files: u64,
    pub mappings: u64,
    /// Advisory notice from the daemon, e.g. a refused floor leg (#179, #300).
    /// `Some` at most once per repo+domain per daemon session; `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// Fingerprint of the sorted bucket-key list a [`PullResumeToken`] was cut
/// against (#270 §5.6). Used to detect stale tokens: if the owned-hash set
/// changes between failure and retry, the bucket-cursor maps to different keys
/// and would apply the wrong subset. The daemon recomputes the fingerprint on
/// retry and rejects tokens where `count` or `digest` mismatches.
///
/// `digest` is a stable, cheap hash (FNV-1a 64-bit) of the concatenated sorted
/// keys — stable across runs, not tied to `HashMap`/`BTreeMap` randomisation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullKeyFingerprint {
    /// Number of distinct bucket keys in the sorted list.
    pub count: usize,
    /// FNV-1a 64-bit hash of the concatenated sorted key strings.
    pub digest: u64,
}

/// Per-domain bucket cursor inside a [`PullResumeToken`] (#270 §5.6). Every
/// leg that participated in the pull (blake3 or sha256) is recorded; a leg with
/// `buckets_done == total` is fully done and will be skipped on retry, not
/// refetched from zero. A leg with `buckets_done == 0` has nothing applied and
/// will be pulled fresh.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullResumeLeg {
    /// Hash domain name (`"blake3"` or `"sha256"`).
    pub domain: String,
    /// How many sorted bucket-keys are already applied; the daemon resumes at
    /// this index. Absolute (not relative to `resume_from`). Equal to `total`
    /// when the leg is fully done (no re-fetch needed on retry).
    pub buckets_done: usize,
    /// Total sorted bucket-key count for this domain leg.
    pub total: usize,
    /// FNV-1a fingerprint of THIS leg's sorted key list at the time the token
    /// was cut. The daemon recomputes the fingerprint for each leg on retry; a
    /// mismatch (the owned-hash set changed) causes the whole token to be
    /// treated as stale and the pull restarts from zero. Per-leg so that both
    /// blake3 and sha256 key lists are validated independently (#270 §5.6).
    pub fingerprint: PullKeyFingerprint,
}

/// Client-held resume token for a failed per-file pull (#270 §5.6). Opaque to
/// the UI: it round-trips verbatim from the failure summary (`PullRepoOutcome`)
/// back into the retry request (`FilePullReq`). Plain serializable data — no
/// functions — so it survives an App `{...notice}` spread.
///
/// On retry the daemon recomputes each leg's key list, fingerprints it, and
/// compares against `leg.fingerprint`. Any mismatch (stale token: the
/// owned-hash set changed between failure and retry) causes a silent full pull
/// from zero rather than an error. Legs with `buckets_done == total` are
/// skipped entirely (already applied).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullResumeToken {
    /// The repo this token applies to (matched by name in the retry request).
    pub repo: String,
    /// Prefix-bits width the key list was built at.
    pub prefix_bits: u32,
    /// Per-domain cursors. All legs that participated in the pull are recorded
    /// here (including fully-done ones with `buckets_done == total`). A leg at
    /// 0 will be pulled fresh; a done leg is skipped; a partial leg resumes.
    pub legs: Vec<PullResumeLeg>,
}

/// Request body for `POST /api/files/pull-tags`: hex hashes of the files to
/// pull tags for (the Inspector sends the current selection).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePullReq {
    pub hashes: Vec<String>,
    /// Resume tokens from a previous partial pull (#270 §5.8). One per repo to
    /// resume; absent or empty = fresh pull from bucket 0 for all repos. An old
    /// daemon that does not recognise this field ignores it (additive).
    #[serde(default)]
    pub resume: Vec<PullResumeToken>,
}

/// One repo's outcome in a per-file pull. `error` present = that repo failed
/// (unreachable, protocol mismatch, ...); the others still merged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePullRepoResult {
    pub repo: String,
    pub mappings_added: u64,
    /// How many of the requested files this repo could not be asked about,
    /// because they have no SHA-256 interop hash. Without it the caller cannot
    /// tell "upstream has no tags for this file" from "we never asked" (#144),
    /// and so cannot prompt the backfill that would fix it. Always 0 for a repo
    /// that serves no SHA-256 domain. **Not additive across repos** — every
    /// SHA-256 repo reports the same un-resolvable files, so a caller
    /// aggregating several results wants the maximum, not the sum.
    #[serde(default)]
    pub missing_sha256: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Advisory notice from the daemon, e.g. a refused floor leg (#179, #300).
    /// `Some` at most once per repo+domain per daemon session; `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// SSE `connecting` event: emitted once per repo, before its remote fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullConnecting {
    pub repo: String,
    pub index: usize,
    pub total: usize,
}

/// SSE `progress` event: emitted after each repo completes; cumulative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullProgress {
    pub repos_done: usize,
    pub repos_total: usize,
    /// The repo that just finished.
    pub repo: String,
    /// Cumulative matched files across repos so far.
    pub matched_files: u64,
    /// Cumulative new mappings across repos so far.
    pub mappings: u64,
}

/// One repo's outcome in the terminal `summary` event of a streamed pull.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRepoOutcome {
    pub repo: String,
    pub matched_files: u64,
    pub mappings: u64,
    /// Requested files with no SHA-256 interop hash, so this repo was never
    /// asked about them. See [`FilePullRepoResult::missing_sha256`] — same
    /// meaning, same "aggregate with max, not sum" caveat.
    #[serde(default)]
    pub missing_sha256: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Advisory notice from the daemon, e.g. a refused floor leg (#179, #300).
    /// `Some` at most once per repo+domain per daemon session; `None` otherwise.
    /// Mirrors [`FilePullRepoResult::notice`] for the streamed pull path (#192).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    // ── Additive partial-outcome fields (#270 §5.8) ─────────────────────────
    /// Files for which mappings were actually applied before a failure. On
    /// success equals `matched_files`. Zero when the pull completed fully (a
    /// new daemon omits it; old daemons omit it too — both default to 0).
    #[serde(default)]
    pub applied_files: u64,
    /// Mappings applied before a failure. On success equals `mappings`.
    #[serde(default)]
    pub applied_mappings: u64,
    /// Bucket windows successfully fetched and applied before give-up.
    #[serde(default)]
    pub windows_done: u64,
    /// Total bucket windows in the attempted fetch (0 if unknown).
    #[serde(default)]
    pub windows_total: u64,
    /// Resume token for a failed resumable pull (#270 §5.6). Present only on a
    /// partial failure; absent on full success or on non-resumable failures.
    /// An old UI that does not recognise this field ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<PullResumeToken>,
}

/// SSE `summary` event: final, once. Cumulative totals plus per-repo results.
///
/// There is deliberately no cumulative `missing_sha256` here: the counts in
/// `results` describe the *same* set of un-resolvable files repo after repo, so
/// summing them would multiply one problem by the repo count. Take the maximum
/// over `results` instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullSummary {
    pub results: Vec<PullRepoOutcome>,
    pub matched_files: u64,
    pub mappings: u64,
}

/// SSE `stage` event: sub-repo progress within one repo's fetch. Additive
/// (#172); a client that does not recognise the event ignores it and falls back
/// to per-repo `connecting`/`progress` granularity. Emitted many times per repo
/// (bounded by the request chunk count), so it carries no cumulative cross-repo
/// totals — only this repo's position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullStage {
    /// The repo currently being fetched.
    pub repo: String,
    /// 1-based repo index within the pull, and the repo count — identical to
    /// `PullConnecting.index`/`.total`, so the UI can place the sub-progress
    /// inside the correct repo slice without tracking `connecting` separately.
    pub index: usize,
    pub total: usize,
    /// `"request"` | `"chunk"` | `"merging"` | `"done"` — the `PullPhase` mapped
    /// to a stable string. Stringly-typed so the wire stays additive if a phase
    /// is ever added.
    pub phase: String,
    /// 1-based bucket index and bucket count for the active fetch; `0`/`0` when
    /// the phase carries no bucket (`merging`, `done`). Previously carried the
    /// chunk index; now carries buckets done / buckets total (#174). The ratio
    /// `chunk / chunk_total` remains a valid 0→1 fraction so old UIs render a
    /// correct progress fraction without any changes.
    #[serde(default)]
    pub chunk: usize,
    /// See `chunk`. Bucket count for the active fetch window; `0` when the
    /// phase carries no bucket (`merging`, `done`, WholeRepo single request).
    #[serde(default)]
    pub chunk_total: usize,
    /// Cumulative bytes received for THIS repo so far (across both hash
    /// domains). The label figure; monotonic within a repo.
    #[serde(default)]
    pub bytes: u64,
    /// Hash domain of the active fetch (`"blake3"`/`"sha256"`), for the log and
    /// to explain a mid-repo chunk-count reset. Omitted for `merging`/`done`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Cumulative distinct hashes merged for THIS repo so far. Label figure.
    #[serde(default)]
    pub hashes: u64,
    /// Cumulative tag entries merged for THIS repo so far. Label figure.
    #[serde(default)]
    pub tags: u64,
    /// Wall time since this repo's fetch began, ms. Informational.
    #[serde(default)]
    pub elapsed_ms: u64,
    /// Current adaptive window size in buckets (informational; 0 for
    /// merging/done and the WholeRepo single request). Lets a debugger see the window adapting.
    #[serde(default)]
    pub window: usize,
    /// Cumulative window shrink-retries for THIS repo so far (#177). A non-zero
    /// value tells the UI the pull hit transport stalls and recovered by
    /// shrinking windows. Additive; `#[serde(default)]` keeps old
    /// daemons/UIs interoperable.
    #[serde(default)]
    pub retries: u64,
    /// Bar-only apply-work progress (#284): summed per-leg apply work
    /// (`blake3_n + sha256_n`), distinct from the `hashes`/`tags` label
    /// figures and from the `"applying"` phase's distinct-file
    /// `chunk`/`chunk_total` (#279). `0` for every non-`"applying"` phase.
    /// Additive per Maxim 16: an old daemon omits these and
    /// `#[serde(default)]` yields `0`/`0`, so a new UI falls back to its
    /// existing `chunk`/`chunk_total` fraction; an old UI ignores them
    /// outright.
    #[serde(default)]
    pub work_done: u64,
    /// See `work_done`. Constant across both apply legs for a given repo.
    #[serde(default)]
    pub work_total: u64,
}

/// SSE `error` event: stream-fatal only (no repos, bad request).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullError {
    pub message: String,
}

/// Request body for `POST /api/repos/push/preview` and
/// `POST /api/repos/push/stream`. One repo per request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushReq {
    /// Repo display name, as listed by `GET /api/repos`.
    pub repo: String,
    /// BLAKE3 content hashes (hex) of the selected files.
    pub hashes: Vec<String>,
    /// Local service ids to push from. **Preview ignores this field** (it
    /// reports every local service present, plus which ones it would tick).
    /// The stream requires it non-empty.
    #[serde(default)]
    pub services: Vec<i64>,
    /// Push every file in the library rather than `hashes` (#295). The daemon
    /// resolves the file set itself, so the client sends no hashes at all —
    /// a whole-library request would otherwise be megabytes of JSON. When set,
    /// `hashes` is ignored and may be empty.
    #[serde(default)]
    pub whole_library: bool,
}

/// One local service present in the selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushServiceDto {
    pub id: i64,
    /// Display name, e.g. "my tags" or "Plugin: booru (danbooru)".
    pub name: String,
    /// `services.origin` (ADR 0026). Absent = manual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// "manual" | "scraped" | "generated". Stringly-typed on the wire,
    /// matching `PullStage.phase`'s precedent.
    pub kind: String,
    /// (file, tag) pairs attributed to this service in the selection.
    pub mappings: u64,
    /// Of those, pairs already in the ledger for this repo.
    pub pushed: u64,
    /// Whether the dialog should tick this row: the remembered choice for this
    /// repo, or `kind != "generated"` when there is no remembered choice.
    pub selected: bool,
}

/// Response body for `POST /api/repos/push/preview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushPreviewDto {
    pub repo: String,
    /// Requested hashes resolved to a file in the library.
    pub files: u64,
    /// Requested hashes that resolved to nothing (deleted, never imported).
    /// Never pushed, never counted.
    pub skipped_files: u64,
    /// Every local service supplying at least one pair in the selection,
    /// ordered `priority DESC, id ASC` — the attribution order, so the list
    /// reads top-down as "who wins what".
    pub services: Vec<PushServiceDto>,
}

/// SSE `connecting` — emitted once, after the repo, the account and the caps
/// handshake are all resolved and the work list is built. Its arrival is the
/// signal that nothing can fail-fast any more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushConnecting {
    pub repo: String,
    pub files: u64,
    pub services: u64,
    /// Rows that will actually be sent (already-pushed rows excluded).
    pub rows_total: u64,
    /// Rows skipped because the ledger already has them.
    pub skipped: u64,
}

/// SSE `progress` — every `PUSH_PROGRESS_STRIDE` rows and once at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushProgress {
    pub repo: String,
    pub done: u64,
    pub total: u64,
    pub pushed: u64,
    pub failed: u64,
}

/// One row the repo would not take. `file` is the BLAKE3 hex; `tag` is the
/// canonical tag text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushRowError {
    pub file: String,
    pub tag: String,
    pub message: String,
}

/// SSE `summary` — terminal on success or partial failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushSummary {
    pub repo: String,
    pub pushed: u64,
    pub failed: u64,
    pub skipped: u64,
    /// At most `PUSH_ERROR_SAMPLE` entries.
    pub errors: Vec<PushRowError>,
    /// Failures beyond the sample cap.
    #[serde(default)]
    pub errors_truncated: u64,
    /// True when the consecutive-failure breaker stopped the job early.
    #[serde(default)]
    pub aborted: bool,
}

/// SSE `error` — terminal, cannot-begin only.
///
/// Deliberately a separate type from [`PullError`] despite the identical
/// shape: a handler named `repos_push_stream_handler` emitting a `PullError`
/// is the kind of thing that survives into a grep three months later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushError {
    pub message: String,
}

/// Request body for `POST /api/repos/submit`. `file` is a path-or-hash reference;
/// `op` is `"add"` or `"remove"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitReq {
    pub name: String,
    pub file: String,
    pub tag: String,
    pub op: String,
}

/// Request body for `POST /api/relations/submit`. `kind` is `"sibling"` or
/// `"parent"`; `op` is `"add"` or `"remove"`. For a sibling, `from` is the alias
/// and `to` the ideal; for a parent, `from` is the child and `to` the parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationSubmitReq {
    pub name: String,
    pub kind: String,
    pub from: String,
    pub to: String,
    pub op: String,
}

/// Request body for `POST /api/relations/pull`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationPullReq {
    pub name: String,
}

/// Result of a relation pull: how many sibling and parent edges the service holds
/// afterward (each pull is authoritative).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationPullSummary {
    pub siblings: u64,
    pub parents: u64,
}

/// A relation edge with provenance: `GET /api/relations` list item. `kind` is
/// `"sibling"` or `"parent"`; `author` is the submitter's public-key hex for a
/// pulled edge, `None` for a locally-created one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationEdgeDto {
    pub kind: String,
    pub from: String,
    pub to: String,
    pub service: String,
    pub author: Option<String>,
}

/// Per-service relation summary: `GET /api/relations/status` list item.
/// `last_pull` is unix-seconds of the last relation pull, or `None` if never.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationStatusDto {
    pub service: String,
    pub siblings: u64,
    pub parents: u64,
    pub last_pull: Option<i64>,
}

/// The local account, as seen by `GET /api/account`. `public_key` is `None` until
/// the key is created (on first submit); `key_path` is always the file location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountDto {
    pub public_key: Option<String>,
    pub key_path: String,
}

/// One registered plugin: `GET /api/plugins` item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDto {
    pub id: String,
    pub name: String,
    pub tagger: bool,
    pub processor: bool,
    pub source: bool,
    /// `"builtin"` for compiled-in plugins, `"external"` for out-of-process ones.
    #[serde(default = "plugin_kind_builtin")]
    pub kind: String,
    /// Coarse process state for external plugins.  `"unspawned"`, `"live"`,
    /// `"failed"`, or `"quarantined"`.  Always `"live"` for built-in plugins.
    #[serde(default = "plugin_state_live")]
    pub state: String,
    /// For a `"failed"`/`"quarantined"` external plugin: the last
    /// spawn/handshake/request failure reason, so the UI can show *why* a card
    /// is red instead of a bare state label.  Empty for healthy/built-in
    /// plugins.  Defaulted for backward-compatible deserialization.
    #[serde(default)]
    pub reason: String,
}

fn plugin_kind_builtin() -> String {
    "builtin".to_owned()
}
fn plugin_state_live() -> String {
    "live".to_owned()
}

/// Request body for `POST /api/hydrus/configure`. `tag_services` empty = all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HydrusConfigReq {
    pub dir: String,
    pub tag_services: Vec<i64>,
}

/// Response body for `GET /api/hydrus/config`. `dir: None` = not yet configured;
/// `tag_services` empty = all services.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HydrusConfigDto {
    pub dir: Option<String>,
    pub tag_services: Vec<i64>,
}

/// Request body for `POST /api/tagger/lookup`. `files` are hash references.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaggerLookupReq {
    pub plugin_id: String,
    pub files: Vec<String>,
    pub apply: bool,
    /// Per-invocation runtime overrides for settings marked `runtime = true`
    /// in the plugin manifest.  Only honored for external plugins; Hydrus does
    /// not expose a settings schema here.  Omit or pass `{}` for defaults.
    #[serde(default)]
    pub runtime: Option<std::collections::HashMap<String, JsonValue>>,
}

/// Candidate tags for one file: `POST /api/tagger/lookup` response item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaggerLookupItem {
    pub file: String,
    pub tags: Vec<String>,
}

/// Request body for `POST /api/source/import`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceImportReq {
    pub plugin_id: String,
    /// When true, import tags only for files already in the library (matched by
    /// SHA-256) rather than every file the source owns. Defaults to false (full
    /// import) for older clients.
    #[serde(default)]
    pub library_only: bool,
}

/// A progress tick streamed during a Hydrus import over
/// `GET /api/source/import/stream`. `phase` names the stage: `"library"` for
/// a library-scoped import (the only phase it has); `"backfill"`,
/// `"mappings"`, `"resolve"`, `"done"` for a full import.
/// `files`/`total` count files processed during the `"library"` phase (0 for
/// full-import phases, which are not file-counted). `mappings`/`siblings`/
/// `parents` are running totals applied so far (`siblings`/`parents` are
/// always 0 during `"library"`, which does no relation work).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportProgress {
    pub phase: String,
    pub files: u64,
    pub total: u64,
    pub mappings: u64,
    pub siblings: u64,
    pub parents: u64,
}

/// Result of a bulk import: `POST /api/source/import` response.
/// `siblings`/`parents` count applied (non-deleted, non-self) relations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceImportSummary {
    pub mappings_staged: u64,
    pub mappings_resolved: u64,
    pub siblings: u64,
    pub parents: u64,
    pub sha256_backfilled: u64,
}

/// Request body for `POST /api/tagger/known-tags`: one chunk of file hashes to
/// resolve. The response is a plain `{hash: [tag, …]}` map — for each
/// resolvable hash, the union of its effective (display) tags and its raw
/// stored mappings, exactly the "known" set the tag-session dedup needs.
/// Unresolvable hashes are omitted (the client treats them as empty sets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaggerKnownTagsReq {
    pub hashes: Vec<String>,
}

/// A single URL captured by an external tagger during a preview run.
/// Used in `TagSessionResult` (SSE) and `TagSessionApplyFile` (apply request).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlCapture {
    pub url: String,
    #[serde(default)]
    pub origin: Option<String>,
}

/// A single file note captured by an external tagger during a preview run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteCapture {
    pub key: String,
    pub body: String,
}

/// Part of an apply-response / unapply-request undo ledger: the normalized URLs
/// this apply inserted for one file. Undo deletes exactly these rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlUndoFile {
    pub hash: String,
    /// Normalized URLs to delete on undo.
    pub urls: Vec<String>,
}

/// One note undo record: how to reverse a note that was created or overwritten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteUndo {
    pub key: String,
    /// `None` → the note was created by this session apply; Undo deletes it.
    /// `Some(body)` → prior body to restore on undo.
    #[serde(default)]
    pub prior_body: Option<String>,
    /// Prior origin name (may be `None` even when `prior_body` is `Some`).
    #[serde(default)]
    pub prior_origin: Option<String>,
}

/// Part of an apply-response / unapply-request undo ledger: the notes this apply
/// touched for one file (in ledger order, LIFO reversal on undo).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteUndoFile {
    pub hash: String,
    pub notes: Vec<NoteUndo>,
}

/// Request body for `POST /api/tagger/session/stream` and the run half of a
/// tag session: which method to run against which files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionStreamReq {
    pub plugin_id: String,
    /// The file hashes to run against. May be omitted (empty) when `session_id`
    /// is present: durable sessions persist their file list at create time, so
    /// the daemon loads the hashes from the session row instead of the client
    /// re-uploading the (up to ~6MB at 90k files) array on every run start and
    /// backoff reconnect (spec §9.8). Stateless previews (no `session_id`) must
    /// still send the hashes here.
    #[serde(default)]
    pub hashes: Vec<String>,
    /// Durable session id (spec 2026-08-25 §7.2). When present the handler
    /// persists proposals to the DB and skips already-done pairs on resume.
    /// `None` (absent field) = legacy stateless preview, byte-for-byte unchanged.
    #[serde(default)]
    pub session_id: Option<i64>,
}

/// SSE `result` event: one method's proposed tags for one file. `tags` empty =
/// no-results (legitimate, distinct from a `file_error`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionResult {
    pub hash: String,
    pub tags: Vec<String>,
    /// 1-based position in the run and the file count (progress denominator).
    pub index: usize,
    pub total: usize,
    /// Captured source URLs (empty for Hydrus/repo backends).
    #[serde(default)]
    pub urls: Vec<UrlCapture>,
    /// Captured file notes (empty for Hydrus/repo backends).
    #[serde(default)]
    pub notes: Vec<NoteCapture>,
}

/// SSE `file_error` event: the method errored for this one file; non-fatal, the
/// run continues for the others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionFileError {
    pub hash: String,
    pub message: String,
    pub index: usize,
    pub total: usize,
}

/// SSE `summary` event: terminal, once, on a completed run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionRunSummary {
    pub files: u64,
    pub results: u64,
    pub no_results: u64,
    pub errors: u64,
}

/// One curated file in an apply request: the non-vetoed tags for a hash, plus
/// any captured URLs and notes to persist alongside them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionApplyFile {
    pub hash: String,
    pub tags: Vec<String>,
    /// Captured source URLs to persist (UI echoes the preview result back).
    #[serde(default)]
    pub urls: Vec<UrlCapture>,
    /// Captured file notes to persist (UI echoes the preview result back).
    #[serde(default)]
    pub notes: Vec<NoteCapture>,
}

/// Request body for `POST /api/tagger/session/apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionApplyReq {
    pub plugin_id: String,
    pub files: Vec<TagSessionApplyFile>,
    /// Durable session id (spec 2026-08-25 §7.4). When present the daemon
    /// reads accepted proposals from the DB and ignores `files`.
    /// `None` = legacy stateless apply, unchanged.
    #[serde(default)]
    pub session_id: Option<i64>,
}

/// Response body for `POST /api/tagger/session/apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionApplySummary {
    pub files: u64,
    pub mappings_applied: u64,
    pub skipped: u64,
    pub service_id: i64,
    pub origin: Option<String>,
    /// The exact (hash → newly-inserted tags) set this apply wrote, grouped by
    /// file. An Undo replays this to `POST /api/tagger/session/unapply`. Empty
    /// or absent from older daemons.
    #[serde(default)]
    pub inserted: Vec<TagSessionApplyFile>,
    /// URL rows genuinely inserted by this apply, grouped by file.
    /// Undo deletes exactly these (pre-existing URLs are not listed).
    #[serde(default)]
    pub urls_inserted: Vec<UrlUndoFile>,
    /// Notes touched by this apply, grouped by file (LIFO order for undo).
    /// `prior_body = None` means the note was created; `Some` means overwritten.
    #[serde(default)]
    pub notes_touched: Vec<NoteUndoFile>,
}

/// Request body for `POST /api/tagger/session/unapply` — the Undo of an apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionUnapplyReq {
    pub plugin_id: String,
    pub files: Vec<TagSessionApplyFile>,
    /// Durable session id (spec 2026-08-25 §7.4). When present the daemon
    /// reads `applied=1` rows from the DB and ignores `files`.
    /// `None` = legacy stateless unapply, unchanged.
    #[serde(default)]
    pub session_id: Option<i64>,
    /// URL undo ledger from the paired apply response; used to delete exactly
    /// the URL rows this apply inserted.
    #[serde(default)]
    pub urls_inserted: Vec<UrlUndoFile>,
    /// Note undo ledger from the paired apply response; used to restore or
    /// delete notes this apply created/overwrote (replayed LIFO).
    #[serde(default)]
    pub notes_touched: Vec<NoteUndoFile>,
}

/// Response body for `POST /api/tagger/session/unapply`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionUnapplySummary {
    pub files: u64,
    pub mappings_removed: u64,
    pub skipped: u64,
}

/// Result of a relations-only Hydrus import: `POST /api/hydrus/relations`
/// response and the terminal `summary` event of its SSE stream (issue #41).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationsImportSummary {
    pub siblings: u64,
    pub parents: u64,
}

/// One `progress` SSE event of `GET /api/hydrus/relations/stream`. Determinate:
/// `edges_total` is known up front from the Hydrus relation tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationsProgress {
    pub edges_done: u64,
    pub edges_total: u64,
    pub siblings: u64,
    pub parents: u64,
}

/// Request body for `POST /api/backup`. `dest: None` (or absent) triggers the
/// default destination: `<db_dir>/backups/naiad-YYYYMMDD-HHMMSS.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupReq {
    pub dest: Option<String>,
}

/// Result of a `POST /api/backup`: the path written, file size, and elapsed time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSummary {
    pub dest: String,
    pub bytes: u64,
    pub duration_ms: u64,
}

/// Gallery sort preference persisted as internal UI state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GallerySortDto {
    pub key: String,
    pub direction: String,
}

/// Per-section collapse state for the nav rail, persisted as internal UI state.
/// All sections default to open (`false`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RailCollapsedDto {
    pub saved: bool,
    pub browse: bool,
    pub namespaces: bool,
}

/// Nav rail width and collapse state persisted as internal UI state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RailViewDto {
    pub width: u32,
    pub collapsed: RailCollapsedDto,
}

impl Default for RailViewDto {
    fn default() -> Self {
        Self {
            width: 180,
            collapsed: RailCollapsedDto::default(),
        }
    }
}

// Route paths — the single source of truth for daemon router and clients.
pub const THUMB_STREAM: &str = "/thumb-stream";
pub const API_SCAN: &str = "/api/scan";
pub const API_SCAN_STREAM: &str = "/api/scan/stream";
pub const API_FILES: &str = "/api/files";
pub const API_SEARCH: &str = "/api/search";
pub const API_TAGS: &str = "/api/tags";
pub const API_TAGS_RAW: &str = "/api/tags/raw";
pub const API_TAGS_DETAILED: &str = "/api/tags/detailed";
pub const API_TAGS_RELATIONS: &str = "/api/tags/relations";
pub const API_TAGS_ADD: &str = "/api/tags/add";
pub const API_TAGS_ADD_BATCH: &str = "/api/tags/add-batch";
pub const API_TAGS_REMOVE: &str = "/api/tags/remove";
pub const API_TAGS_COMPLETE: &str = "/api/tags/complete";
pub const API_NAMESPACES: &str = "/api/namespaces";
pub const API_SIBLINGS: &str = "/api/siblings";
pub const API_SIBLINGS_ADD: &str = "/api/siblings/add";
pub const API_SIBLINGS_REMOVE: &str = "/api/siblings/remove";
pub const API_PARENTS: &str = "/api/parents";
pub const API_PARENTS_ADD: &str = "/api/parents/add";
pub const API_PARENTS_REMOVE: &str = "/api/parents/remove";
pub const API_ROOTS: &str = "/api/roots";
/// `GET /api/repos` — list subscribed repositories.
/// `POST /api/repos` — subscribe; body is `{"url":"…","name":"…(optional)"}`.
/// Validates the `/repo/caps` handshake first; uses the server-advertised name
/// if present, else the client-supplied `name`, else the URL hostname. Suffixes
/// (`-2`, `-3`, …) resolve name collisions. 400 if the URL is already
/// subscribed. `DELETE /api/repos?name=X` — detach (tags kept). Add
/// `&purge=true` to delete every tag the repo contributed (irreversible). 404
/// if not subscribed.
pub const API_REPOS: &str = "/api/repos";
pub const API_REPOS_REATTACH: &str = "/api/repos/reattach";
pub const API_REPOS_PULL: &str = "/api/repos/pull";
pub const API_REPOS_SUBMIT: &str = "/api/repos/submit";
/// `POST /api/repos/push/preview` — enumerate the local services present in a
/// selection, with per-service counts, kind and default tick state (#292).
pub const API_REPOS_PUSH_PREVIEW: &str = "/api/repos/push/preview";
/// `POST /api/repos/push/stream` — SSE: sign and submit every not-yet-pushed
/// (file, tag) pair in the selection to one repo (#292).
pub const API_REPOS_PUSH_STREAM: &str = "/api/repos/push/stream";
pub const API_RELATIONS_SUBMIT: &str = "/api/relations/submit";
pub const API_RELATIONS_PULL: &str = "/api/relations/pull";
pub const API_RELATIONS: &str = "/api/relations";
pub const API_RELATIONS_STATUS: &str = "/api/relations/status";
pub const API_REPOS_PRIORITY: &str = "/api/repos/priority";
pub const API_REPOS_QUERY_BITS: &str = "/api/repos/query-bits";
pub const API_FILES_PULL_TAGS: &str = "/api/files/pull-tags";
pub const API_FILES_PULL_TAGS_STREAM: &str = "/api/files/pull-tags/stream";
/// `GET /api/files/urls?file=<hash>` — list known URLs for a file.
pub const API_FILES_URLS: &str = "/api/files/urls";
/// `GET /api/files/notes?file=<hash>` — list notes for a file.
/// `PUT /api/files/notes` — upsert a manual note (`{hash, key, body}`).
/// `DELETE /api/files/notes` — delete a manual note (`{hash, key}`).
pub const API_FILES_NOTES: &str = "/api/files/notes";
pub const API_ACCOUNT: &str = "/api/account";
pub const API_BLOCKS: &str = "/api/blocks";
pub const API_REJECT: &str = "/api/reject";
pub const API_REJECTIONS: &str = "/api/rejections";
pub const API_HEALTH: &str = "/api/health";
pub const API_VIEW_SORT: &str = "/api/view/sort";

pub const API_VIEW_RAIL: &str = "/api/view/rail";
/// `GET /api/saved-searches` — list nav-rail saved searches.
/// `POST /api/saved-searches` — create a new saved search.
/// `DELETE /api/saved-searches?id=<n>` — delete by id.
pub const API_SAVED_SEARCHES: &str = "/api/saved-searches";
/// `POST /api/saved-searches/reorder` — reorder saved searches.
pub const API_SAVED_SEARCHES_REORDER: &str = "/api/saved-searches/reorder";

/// One saved search as returned by the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSearchDto {
    pub id: i64,
    pub name: String,
    pub query: String,
}

/// Request body for `POST /api/saved-searches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSearchCreateDto {
    pub name: String,
    pub query: String,
}

/// Request body for `POST /api/saved-searches/reorder`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSearchReorderDto {
    pub ids: Vec<i64>,
}

pub const API_FACETS_COUNTS: &str = "/api/facets/counts";

/// Request body for `POST /api/repos/priority`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPriorityReq {
    pub name: String,
    pub priority: i64,
}

/// Request body for `POST /api/repos/query-bits`. `max_query_bits: None`
/// clears the per-repo override so the repo falls back to the global ceiling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoQueryBitsReq {
    pub name: String,
    #[serde(default)]
    pub max_query_bits: Option<u32>,
}

/// A block rule: `GET /api/blocks` list item. `kind` is `"tag"`,
/// `"tag_pattern"`, or `"author"`; `target` is the matched value; `id` is used
/// by `DELETE /api/blocks?id=`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockRuleDto {
    pub id: i64,
    pub kind: String,
    pub target: String,
    pub note: Option<String>,
    pub created_at: i64,
}

/// Request body for `POST /api/blocks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockAddReq {
    pub kind: String,
    pub target: String,
    pub note: Option<String>,
}

/// Body of `POST /api/reject` — reject one pulled mapping (ADR 0020 §6).
#[derive(Debug, Serialize, Deserialize)]
pub struct RejectRequest {
    pub hash: String,
    pub tag: String,
    pub service: String,
    #[serde(default)]
    pub note: Option<String>,
}

/// Response of `POST /api/reject`: whether the repo advertises the reports
/// capability, so the UI can offer escalation without a second round-trip.
#[derive(Debug, Serialize, Deserialize)]
pub struct RejectResponse {
    pub reports: bool,
}

/// Body of `POST /api/report` — file an anonymous report against a pulled
/// mapping, forwarded to the originating repository.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReportRequest {
    pub hash: String,
    pub tag: String,
    pub service: String,
    #[serde(default)]
    pub note: Option<String>,
}

/// One rejection row for the per-file "Rejected" disclosure.
#[derive(Debug, Serialize, Deserialize)]
pub struct RejectionDto {
    /// Blake3 hex hash of the rejected file. Always present so unscoped
    /// `GET /api/rejections` rows are distinguishable across files.
    pub hash: String,
    pub service: String,
    pub tag: String,
    pub note: Option<String>,
    pub created_at: i64,
}

/// A tag completion suggestion (`GET /api/tags/complete` → `tags[]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSuggestionDto {
    pub namespace: String,
    pub subtag: String,
    pub count: i64,
    /// The surfacing alias, pre-formatted (`character:badtag` / bare `badtag`),
    /// display-only. `Some` on rows surfaced via an alias, `None` otherwise.
    /// Absent from the wire when `None` so non-alias rows stay byte-identical
    /// to the pre-#116 shape; old clients that see no key deserialise to `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias_source: Option<String>,
}

/// A namespace completion suggestion (`GET /api/tags/complete` → `namespaces[]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceSuggestionDto {
    pub namespace: String,
    pub tag_count: i64,
}

/// Response body for `GET /api/tags/complete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteResponse {
    pub namespaces: Vec<NamespaceSuggestionDto>,
    pub tags: Vec<TagSuggestionDto>,
}

pub const API_BACKUP: &str = "/api/backup";
pub const API_REPORT: &str = "/api/report";
pub const API_PLUGINS: &str = "/api/plugins";
pub const API_PLUGINS_RELOAD: &str = "/api/plugins/reload";
/// `GET <id>` lists resolved settings; `POST <id>` sets one setting.
pub const API_PLUGINS_CONFIG: &str = "/api/plugins/config";
/// `GET` reads the live display config (thumbnail generation size); `POST`
/// sets it (validated preset), applying live and persisting to naiad.toml (#277).
pub const API_DISPLAY_CONFIG: &str = "/api/display/config";
/// `POST` purges cached thumbnails whose size is not the current generation
/// size, then incremental-vacuums; returns rows + bytes reclaimed (#277).
pub const API_THUMBS_PURGE: &str = "/api/thumbs/purge";
pub const API_HYDRUS_CONFIGURE: &str = "/api/hydrus/configure";
pub const API_HYDRUS_CONFIG: &str = "/api/hydrus/config";
pub const API_TAGGER_LOOKUP: &str = "/api/tagger/lookup";
pub const API_SOURCE_IMPORT: &str = "/api/source/import";
pub const API_SOURCE_IMPORT_STREAM: &str = "/api/source/import/stream";
pub const API_TAGGER_SESSION_STREAM: &str = "/api/tagger/session/stream";
/// `POST` — batched known-tags lookup for tag-session dedup (one request per
/// chunk of hashes instead of two GETs per file, which at 90k files was 180k
/// requests fired at once and froze the tab before any stream opened).
pub const API_TAGGER_KNOWN_TAGS: &str = "/api/tagger/known-tags";
pub const API_TAGGER_SESSION_APPLY: &str = "/api/tagger/session/apply";
/// `POST` creates a durable session.
pub const API_TAGGER_SESSION: &str = "/api/tagger/session";
/// `GET` lists unfinished durable sessions.
pub const API_TAGGER_SESSIONS: &str = "/api/tagger/sessions";
/// `GET /{id}` rehydrates; `DELETE /{id}` discards. `{id}` is an axum path parameter.
pub const API_TAGGER_SESSION_ID: &str = "/api/tagger/session/{id}";
/// `PATCH /{id}/curation` persists veto batch. `{id}` is an axum path parameter.
pub const API_TAGGER_SESSION_CURATION: &str = "/api/tagger/session/{id}/curation";
pub const API_HYDRUS_RELATIONS: &str = "/api/hydrus/relations";
pub const API_HYDRUS_RELATIONS_STREAM: &str = "/api/hydrus/relations/stream";

// ── Facet counts (#288) ─────────────────────────────────────────────────────

/// File-type breakdown returned by `GET /api/facets/counts`.
///
/// Counts have the exact semantics of the corresponding predicate strings, so
/// the UI count and the query result are never out of step.
///
/// `image`     ↔ `system:type=image`
/// `animation` ↔ `system:type=animation`
/// `video`     ↔ `system:type=video`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetTypeCountsDto {
    pub image: u64,
    pub animation: u64,
    pub video: u64,
}

/// Date-bucket counts for one date field (imported_at / created_at / modified_at).
///
/// `last_7_days`  ↔ `system:<field><1w`
/// `last_30_days` ↔ `system:<field><1m`
/// `this_year`    ↔ `system:<field>>=<YYYY>-01-01` (current calendar year)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetDateCountsDto {
    pub last_7_days: u64,
    pub last_30_days: u64,
    pub this_year: u64,
}

/// Response body for `GET /api/facets/counts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetCountsDto {
    #[serde(rename = "type")]
    pub kind: FacetTypeCountsDto,
    pub imported: FacetDateCountsDto,
    pub created: FacetDateCountsDto,
    pub modified: FacetDateCountsDto,
}

// ── Known URLs and File Notes DTOs (spec 2026-08-28-known-urls-and-file-notes, M6) ──

/// One URL entry returned by `GET /api/files/urls?file=<hash>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileUrlDto {
    pub url: String,
    /// Origin (plugin name) that first added this URL; null for unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// One note entry returned by `GET /api/files/notes?file=<hash>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileNoteDto {
    pub key: String,
    pub body: String,
    /// Origin (plugin name) that produced this note; null for manually-added notes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// Request body for `PUT /api/files/notes` — upsert a manual note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetFileNoteReq {
    pub hash: String,
    pub key: String,
    pub body: String,
}

/// Request body for `DELETE /api/files/notes` — delete a manual note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteFileNoteReq {
    pub hash: String,
    pub key: String,
}

// ── Tag session lifecycle DTOs (spec 2026-08-25-tag-session-resilience, M2) ──

/// Request body for `POST /api/tagger/session` — create a durable session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionCreateReq {
    pub file_hashes: Vec<String>,
    pub plugin_ids: Vec<String>,
    #[serde(default)]
    pub label: Option<String>,
}

/// Response body for `POST /api/tagger/session`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionCreateResp {
    pub session_id: i64,
}

/// One entry in the `GET /api/tagger/sessions` resume list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionSummary {
    pub session_id: i64,
    pub label: String,
    pub file_count: usize,
    pub plugin_ids: Vec<String>,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// How many `(file, plugin)` pairs have finished streaming for this session.
    pub proposals_streamed_pairs: i64,
    /// Total expected pairs: `file_count * plugin_ids.len()`.
    pub files_total_pairs: usize,
    /// Total proposal rows in the session (all tags streamed so far).
    pub proposals_total: i64,
}

/// Response body for `GET /api/tagger/sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionListResp {
    pub sessions: Vec<TagSessionSummary>,
}

/// One proposed tag inside a rehydrated session pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionProposalDto {
    pub tag: String,
    pub vetoed: bool,
    pub applied: bool,
}

/// One `(file, plugin)` pair with its cursor outcome and proposals, for the
/// `GET /api/tagger/session/{id}` rehydrate response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionPair {
    pub file_hash: String,
    pub plugin_id: String,
    /// `"done"` | `"error"`.
    pub outcome: String,
    #[serde(default)]
    pub error_msg: Option<String>,
    pub proposals: Vec<TagSessionProposalDto>,
}

/// Response body for `GET /api/tagger/session/{id}` — full session rehydrate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionGetResp {
    pub session_id: i64,
    pub file_hashes: Vec<String>,
    pub plugin_ids: Vec<String>,
    /// `"active"` | `"applied"` | `"stalled"`.
    pub status: String,
    pub label: String,
    /// One entry per `(file, plugin)` that has finished streaming.
    pub pairs: Vec<TagSessionPair>,
}

/// One veto-state change in a curation sync batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionVeto {
    pub file_hash: String,
    pub plugin_id: String,
    pub tag: String,
    pub vetoed: bool,
}

/// Request body for `PATCH /api/tagger/session/{id}/curation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagSessionCurationReq {
    /// Only the rows whose veto state changed since the last sync.
    pub changes: Vec<TagSessionVeto>,
}

// ── Plugin config DTOs (M4) ───────────────────────────────────────────────────

/// One setting entry in `GET /api/plugins/config/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSettingDto {
    /// Setting key (machine name from the manifest schema).
    pub key: String,
    /// JSON type: `"string"`, `"int"`, `"bool"`, `"enum"`.
    #[serde(rename = "type")]
    pub ty: String,
    /// Whether the value is secret (stored in keyring/file; returned in plaintext).
    pub secret: bool,
    /// Whether the value may be overridden per-invocation.
    pub runtime: bool,
    /// Whether a value is required for the plugin to start.
    pub required: bool,
    /// Human description from the manifest.
    pub description: String,
    /// Allowed values for `type = "enum"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
    /// Resolved value as a string (plaintext, even for secrets).  `null` when unset and no default.
    pub value: Option<String>,
    /// Whether the value is configured (true) or falling back to the default.
    pub is_default: bool,
    /// Inclusive lower bound for `type = "int"`; `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    /// Inclusive upper bound for `type = "int"`; `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
}

/// Response body for `GET /api/plugins/config/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginConfigResponse {
    pub plugin_id: String,
    pub settings: Vec<PluginSettingDto>,
}

/// Request body for `POST /api/plugins/config/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetPluginConfigReq {
    /// Setting key to set.
    pub key: String,
    /// New value as a string (parsed/validated against the schema on write).
    pub value: String,
}

/// A displayed tag with its presence and the shared service names that carry it
/// for this file. `presence` is `"local" | "pulled" | "both"` — which of this
/// client's services supply the tag. `services` lists the display names of
/// shared repos supplying the tag; empty when `presence == "local"`. Used by the
/// client to call `rejectTag` per service. `relations` is true iff the tag has at
/// least one relation (alias/parent/child); drives the detail-chip relations glyph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagDetailDto {
    pub tag: String,
    pub presence: String,
    pub services: Vec<String>,
    /// True iff the tag has at least one relation (alias/parent/child); drives
    /// the detail-chip relations glyph. Additive — old clients tolerate absence.
    #[serde(default)]
    pub relations: bool,
    /// Generation source (ADR 0026): the tool that produced this tag, or None =
    /// manual/local. Distinct from `presence` (which of my services carry it).
    /// Display/filter metadata only — asserted, not proven.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Shared-service display names this file's tag has already been pushed to
    /// (#292). Empty = not pushed. Additive; old clients ignore it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pushed: Vec<String>,
}

/// One literal stored mapping row for a file (the `/api/tags/raw` view): the
/// tag, the display name of the service storing it, and the row status
/// (`"current"`, `"deleted"`, …). No relation resolution and no status/service
/// filtering — a tag stored by N services appears in N rows. Drives the raw
/// list's per-tag provenance menu.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawTagDto {
    pub tag: String,
    pub service: String,
    pub status: String,
}

/// One tag in a relation section: the tag string and the number of files
/// carrying it in the local library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationTagDto {
    pub tag: String,
    pub count: i64,
}

/// A paginated section of related tags (aliases, parents, or children).
/// `total` is the full relation count from the DB; `items.len()` is the
/// truncated display set — `total - items.len()` gives the "… N more" row
/// the UI shows when there are more relations than the display limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationSectionDto {
    pub items: Vec<RelationTagDto>,
    pub total: usize,
}

/// Full relation graph for one tag: response body of `GET /api/tags/relations`.
/// `canonical` is the resolved canonical form after alias-following; `count` is
/// the merged display count for the canonical (raw of canonical + Σ raw of its
/// aliases); `via_alias` is true when the queried tag was itself an alias (so
/// the UI can show a "redirected from …" notice). `aliases`, `parents`, and
/// `children` are each a capped section — see `RelationSectionDto.total` for
/// the "… N more" row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagRelationsDto {
    pub canonical: String,
    /// Merged display count: raw(canonical) + Σ raw(aliases). 0 if unmapped.
    pub count: i64,
    pub via_alias: bool,
    pub aliases: RelationSectionDto,
    pub parents: RelationSectionDto,
    pub children: RelationSectionDto,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_dto_round_trips() {
        let f = FileDto {
            hash: "a".repeat(64),
            name: "pic.png".into(),
            size: 1234,
            path: "/lib/pic.png".into(),
            imported_at: 100,
            created_at: Some(80),
            modified_at: Some(90),
            mime: Some("image/png".into()),
        };
        let json = serde_json::to_string(&f).unwrap();
        let back: FileDto = serde_json::from_str(&json).unwrap();
        assert_eq!(f, back);
        // Field names are the wire contract the gallery JS reads.
        assert!(json.contains("\"hash\""));
        assert!(json.contains("\"name\""));
        assert!(json.contains("\"size\""));
        assert!(json.contains("\"imported_at\""));
        assert!(json.contains("\"created_at\""));
        assert!(json.contains("\"modified_at\""));
        assert!(json.contains("\"mime\""));
    }

    #[test]
    fn repo_add_req_name_absent() {
        // A body with no `name` field must deserialise cleanly with name = None.
        let req: RepoAddReq = serde_json::from_str(r#"{"url":"http://x"}"#).unwrap();
        assert_eq!(req.url, "http://x");
        assert!(req.name.is_none(), "absent name must deserialise as None");

        // A body with an explicit name must deserialise as Some.
        let req: RepoAddReq = serde_json::from_str(r#"{"url":"http://x","name":"mine"}"#).unwrap();
        assert_eq!(req.name, Some("mine".to_string()));
    }

    #[test]
    fn repo_dtos_round_trip() {
        let r = RepoDto {
            name: "ptr".into(),
            url: "http://127.0.0.1:9090".into(),
            max_query_bits: None,
            min_query_bits: None,
            advertised_bits: None,
            count: None,
            detached: false,
            kept_mappings: None,
        };
        let back: RepoDto = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(r, back);

        let s = RepoPullSummary {
            matched_files: 3,
            mappings: 7,
            notice: None,
        };
        let back: RepoPullSummary =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(s, back);

        let p = RepoPullReq { name: "ptr".into() };
        let back: RepoPullReq = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(p, back);
    }

    /// #144: the per-file pull DTOs must carry `missing_sha256` on the wire —
    /// it is the only thing that lets a caller tell "upstream has no tags for
    /// this file" from "we never asked". It is also the newest field, so the
    /// absent case has to keep deserializing for older payloads.
    #[test]
    fn per_file_pull_dtos_carry_missing_sha256() {
        let r = FilePullRepoResult {
            repo: "ptr".into(),
            mappings_added: 7,
            missing_sha256: 2,
            error: None,
            notice: None,
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(
            json.contains("\"missing_sha256\":2"),
            "the count must reach the client, not die in a WARN log: {json}"
        );
        assert_eq!(
            r,
            serde_json::from_str::<FilePullRepoResult>(&json).unwrap()
        );

        let o = PullRepoOutcome {
            repo: "ptr".into(),
            matched_files: 3,
            mappings: 7,
            missing_sha256: 2,
            error: None,
            notice: None,
            applied_files: 0,
            applied_mappings: 0,
            windows_done: 0,
            windows_total: 0,
            resume: None,
        };
        let json = serde_json::to_string(&o).unwrap();
        assert!(json.contains("\"missing_sha256\":2"), "{json}");
        // notice is skip_serializing_if None, so a plain outcome omits it.
        assert!(!json.contains("notice"), "{json}");
        assert_eq!(o, serde_json::from_str::<PullRepoOutcome>(&json).unwrap());

        // Additive: a payload predating the field reads back as "none missing".
        let old: PullRepoOutcome =
            serde_json::from_str(r#"{"repo":"ptr","matched_files":3,"mappings":7}"#).unwrap();
        assert_eq!(old.missing_sha256, 0);
        let old: FilePullRepoResult =
            serde_json::from_str(r#"{"repo":"ptr","mappings_added":7}"#).unwrap();
        assert_eq!(old.missing_sha256, 0);
    }

    /// #192: the streamed summary's per-repo rows carry the #179 floor-clamp
    /// notice, mirroring `FilePullRepoResult`. It is additive, so a payload
    /// predating the field must still deserialize (`notice` = `None`).
    #[test]
    fn pull_repo_outcome_carries_notice() {
        let o = PullRepoOutcome {
            repo: "ptr".into(),
            matched_files: 3,
            mappings: 7,
            missing_sha256: 0,
            error: None,
            notice: Some("repo ptr: privacy ceiling below floor; querying at 16 bits".into()),
            applied_files: 0,
            applied_mappings: 0,
            windows_done: 0,
            windows_total: 0,
            resume: None,
        };
        let json = serde_json::to_string(&o).unwrap();
        assert!(json.contains("\"notice\":\"repo ptr:"), "{json}");
        assert_eq!(o, serde_json::from_str::<PullRepoOutcome>(&json).unwrap());

        // Additive: an older daemon's row (no notice key) reads back as None.
        let old: PullRepoOutcome = serde_json::from_str(
            r#"{"repo":"ptr","matched_files":3,"mappings":7,"missing_sha256":0}"#,
        )
        .unwrap();
        assert_eq!(old.notice, None);
    }

    #[test]
    fn scan_summary_round_trips() {
        let s = ScanSummary {
            imported: 3,
            marked_missing: 1,
            errors: vec![ScanError {
                path: "/x".into(),
                message: "boom".into(),
            }],
        };
        let json = serde_json::to_string(&s).unwrap();
        let back: ScanSummary = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn submit_and_account_dtos_round_trip() {
        let r = SubmitReq {
            name: "ptr".into(),
            file: "a".repeat(64),
            tag: "character:samus".into(),
            op: "add".into(),
        };
        let back: SubmitReq = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(r, back);
    }

    #[test]
    fn push_dtos_round_trip() {
        let req = PushReq {
            repo: "ptr".into(),
            hashes: vec!["9".repeat(64)],
            services: vec![4, 1],
            whole_library: false,
        };
        let back: PushReq = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
        assert_eq!(req, back);
        // The preview omits `services`; it must still deserialise.
        let req: PushReq = serde_json::from_str(r#"{"repo":"ptr","hashes":["aa"]}"#).unwrap();
        assert!(
            req.services.is_empty(),
            "absent services deserialises as empty"
        );
        // #295: an old client sends no `whole_library`, which must mean "the
        // selection", not "the whole library".
        assert!(
            !req.whole_library,
            "absent whole_library deserialises as false"
        );
        let whole: PushReq =
            serde_json::from_str(r#"{"repo":"ptr","hashes":[],"whole_library":true}"#).unwrap();
        assert!(whole.whole_library);
        assert!(
            whole.hashes.is_empty(),
            "a whole-library push sends no hashes"
        );
    }

    #[test]
    fn push_service_dto_manual_omits_origin() {
        let manual = PushServiceDto {
            id: 1,
            name: "my tags".into(),
            origin: None,
            kind: "manual".into(),
            mappings: 27,
            pushed: 12,
            selected: true,
        };
        let json = serde_json::to_string(&manual).unwrap();
        assert!(!json.contains("\"origin\""), "manual omits origin: {json}");
        let back: PushServiceDto = serde_json::from_str(&json).unwrap();
        assert_eq!(manual, back);
        assert!(back.origin.is_none());
    }

    #[test]
    fn push_summary_defaults_the_additive_fields() {
        let s: PushSummary =
            serde_json::from_str(r#"{"repo":"ptr","pushed":3,"failed":0,"skipped":1,"errors":[]}"#)
                .unwrap();
        assert_eq!(
            s.errors_truncated, 0,
            "absent errors_truncated defaults to 0"
        );
        assert!(!s.aborted, "absent aborted defaults to false");
    }

    #[test]
    fn tag_detail_dto_pushed_is_additive() {
        // Absent on the wire (an old daemon) → empty.
        let d: TagDetailDto =
            serde_json::from_str(r#"{"tag":"character:samus","presence":"local","services":[]}"#)
                .unwrap();
        assert!(d.pushed.is_empty());
        // Empty → omitted, so today's JSON does not move.
        let json = serde_json::to_string(&d).unwrap();
        assert!(
            !json.contains("\"pushed\""),
            "empty pushed is omitted: {json}"
        );
    }

    #[test]
    fn relation_submit_req_round_trips() {
        let r = RelationSubmitReq {
            name: "ptr".into(),
            kind: "sibling".into(),
            from: "character:samus_aran".into(),
            to: "character:samus".into(),
            op: "add".into(),
        };
        let back: RelationSubmitReq =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(r, back);
    }

    #[test]
    fn relation_pull_summary_round_trips() {
        let s = RelationPullSummary {
            siblings: 3,
            parents: 2,
        };
        let back: RelationPullSummary =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn tag_relations_dto_round_trips() {
        let r = TagRelationsDto {
            canonical: "character:samus".into(),
            count: 51,
            via_alias: true,
            aliases: RelationSectionDto {
                items: vec![RelationTagDto {
                    tag: "samus_aran".into(),
                    count: 7,
                }],
                total: 3,
            },
            parents: RelationSectionDto {
                items: vec![RelationTagDto {
                    tag: "series:metroid".into(),
                    count: 40,
                }],
                total: 1,
            },
            children: RelationSectionDto {
                items: vec![],
                total: 0,
            },
        };
        let json = serde_json::to_string(&r).unwrap();
        let back: TagRelationsDto = serde_json::from_str(&json).unwrap();
        assert_eq!(r, back);
        // Verify `relations` default works on TagDetailDto (serde(default)).
        let partial = r#"{"tag":"x","presence":"local","services":[]}"#;
        let d: TagDetailDto = serde_json::from_str(partial).unwrap();
        assert!(!d.relations);
    }

    #[test]
    fn relation_edge_dto_round_trips() {
        let e = RelationEdgeDto {
            kind: "sibling".into(),
            from: "samus".into(),
            to: "character:samus".into(),
            service: "ptr".into(),
            author: Some("aa".repeat(32)),
        };
        let json = serde_json::to_string(&e).unwrap();
        let back: RelationEdgeDto = serde_json::from_str(&json).unwrap();
        assert_eq!(e, back);
    }

    #[test]
    fn relation_status_dto_round_trips() {
        let s = RelationStatusDto {
            service: "local".into(),
            siblings: 3,
            parents: 1,
            last_pull: None,
        };
        let json = serde_json::to_string(&s).unwrap();
        let back: RelationStatusDto = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn account_dto_round_trips() {
        let a = AccountDto {
            public_key: Some("ab".repeat(32)),
            key_path: "/lib/naiad.key".into(),
        };
        let back: AccountDto = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
        assert_eq!(a, back);
    }

    #[test]
    fn block_dtos_round_trip() {
        let r = BlockRuleDto {
            id: 3,
            kind: "tag_pattern".into(),
            target: "meme:*".into(),
            note: Some("noise".into()),
            created_at: 1234,
        };
        let back: BlockRuleDto = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(r, back);

        let a = BlockAddReq {
            kind: "author".into(),
            target: "ab".repeat(32),
            note: None,
        };
        let back: BlockAddReq = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
        assert_eq!(a, back);
    }

    #[test]
    fn plugin_dtos_round_trip() {
        let p = PluginDto {
            id: "hydrus".into(),
            name: "Hydrus importer".into(),
            tagger: true,
            processor: false,
            source: true,
            kind: "builtin".into(),
            state: "live".into(),
            reason: String::new(),
        };
        let back: PluginDto = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(p, back);
        // A failed external plugin round-trips its reason.
        let f = PluginDto {
            id: "acme".into(),
            name: "Acme tagger".into(),
            tagger: true,
            processor: false,
            source: false,
            kind: "external".into(),
            state: "failed".into(),
            reason: "handshake timed out after 10s".into(),
        };
        let back: PluginDto = serde_json::from_str(&serde_json::to_string(&f).unwrap()).unwrap();
        assert_eq!(f, back);
        assert_eq!(back.reason, "handshake timed out after 10s");
        let s = SourceImportSummary {
            mappings_staged: 3,
            mappings_resolved: 2,
            siblings: 1,
            parents: 0,
            sha256_backfilled: 5,
        };
        let back: SourceImportSummary =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(s, back);
        let r = RelationsImportSummary {
            siblings: 2,
            parents: 1,
        };
        let back: RelationsImportSummary =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
        assert_eq!(r, back);
        let p = RelationsProgress {
            edges_done: 4096,
            edges_total: 614_000,
            siblings: 4000,
            parents: 96,
        };
        let back: RelationsProgress =
            serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(p, back);
    }

    #[test]
    fn hydrus_config_dto_round_trips() {
        let h = HydrusConfigDto {
            dir: Some("/db".into()),
            tag_services: vec![1, 2],
        };
        let back: HydrusConfigDto =
            serde_json::from_str(&serde_json::to_string(&h).unwrap()).unwrap();
        assert_eq!(h, back);
    }

    // --- Task 3 (M3): TagSession DTO back-compat and round-trip tests ---

    #[test]
    fn tag_session_result_urls_notes_default_when_absent() {
        // Old daemon shape: no urls/notes fields — must deserialise cleanly.
        let r: TagSessionResult =
            serde_json::from_str(r#"{"hash":"aa","tags":["x"],"index":1,"total":1}"#).unwrap();
        assert!(r.urls.is_empty(), "absent urls must default to empty");
        assert!(r.notes.is_empty(), "absent notes must default to empty");
    }

    #[test]
    fn tag_session_result_round_trips_extras() {
        let r = TagSessionResult {
            hash: "aa".into(),
            tags: vec!["char:x".into()],
            index: 1,
            total: 2,
            urls: vec![UrlCapture {
                url: "https://e/1".into(),
                origin: Some("e621".into()),
            }],
            notes: vec![NoteCapture {
                key: "ocr".into(),
                body: "text".into(),
            }],
        };
        let s = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<TagSessionResult>(&s).unwrap(), r);
    }

    #[test]
    fn tag_session_apply_file_back_compat_no_extras() {
        // Old client shape: no urls/notes fields.
        let f: TagSessionApplyFile = serde_json::from_str(r#"{"hash":"bb","tags":["x"]}"#).unwrap();
        assert!(f.urls.is_empty(), "absent urls must default to empty");
        assert!(f.notes.is_empty(), "absent notes must default to empty");
    }

    #[test]
    fn tag_session_apply_file_round_trips_extras() {
        let f = TagSessionApplyFile {
            hash: "aa".into(),
            tags: vec!["x".into()],
            urls: vec![UrlCapture {
                url: "https://e/1".into(),
                origin: Some("e621".into()),
            }],
            notes: vec![NoteCapture {
                key: "ocr".into(),
                body: "b".into(),
            }],
        };
        let s = serde_json::to_string(&f).unwrap();
        assert_eq!(serde_json::from_str::<TagSessionApplyFile>(&s).unwrap(), f);
    }

    #[test]
    fn tag_session_apply_summary_back_compat_no_ledgers() {
        // Old daemon shape: no urls_inserted/notes_touched fields.
        let s: TagSessionApplySummary = serde_json::from_str(
            r#"{"files":1,"mappings_applied":2,"skipped":0,"service_id":1,"origin":"e621","inserted":[]}"#,
        )
        .unwrap();
        assert!(
            s.urls_inserted.is_empty(),
            "absent urls_inserted must default to empty"
        );
        assert!(
            s.notes_touched.is_empty(),
            "absent notes_touched must default to empty"
        );
    }

    #[test]
    fn tag_session_apply_summary_round_trips_ledgers() {
        let s = TagSessionApplySummary {
            files: 1,
            mappings_applied: 1,
            skipped: 0,
            service_id: 42,
            origin: Some("e621".into()),
            inserted: vec![],
            urls_inserted: vec![UrlUndoFile {
                hash: "aa".into(),
                urls: vec!["https://e/1".into()],
            }],
            notes_touched: vec![NoteUndoFile {
                hash: "aa".into(),
                notes: vec![NoteUndo {
                    key: "ocr".into(),
                    prior_body: None,
                    prior_origin: None,
                }],
            }],
        };
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(
            serde_json::from_str::<TagSessionApplySummary>(&json).unwrap(),
            s
        );
    }

    #[test]
    fn tag_session_unapply_req_back_compat_no_ledgers() {
        // Old client shape: no urls_inserted/notes_touched fields.
        let r: TagSessionUnapplyReq =
            serde_json::from_str(r#"{"plugin_id":"e621","files":[]}"#).unwrap();
        assert!(r.urls_inserted.is_empty());
        assert!(r.notes_touched.is_empty());
    }

    #[test]
    fn url_undo_file_and_note_undo_round_trip() {
        let u = UrlUndoFile {
            hash: "cc".into(),
            urls: vec!["https://e/2".into()],
        };
        let back: UrlUndoFile = serde_json::from_str(&serde_json::to_string(&u).unwrap()).unwrap();
        assert_eq!(u, back);

        let n = NoteUndo {
            key: "ocr".into(),
            prior_body: Some("old text".into()),
            prior_origin: Some("e621".into()),
        };
        let back: NoteUndo = serde_json::from_str(&serde_json::to_string(&n).unwrap()).unwrap();
        assert_eq!(n, back);

        // Absent optional fields default to None.
        let n2: NoteUndo = serde_json::from_str(r#"{"key":"ocr"}"#).unwrap();
        assert_eq!(n2.prior_body, None);
        assert_eq!(n2.prior_origin, None);
    }
}
