/** Mirror of `naiad_api::FileDto` — one library file as returned by the API. */
export interface FileDto {
  hash: string;
  name: string;
  size: number;
  path: string;
  /** Unix seconds when this content first entered the Naiad library. */
  imported_at: number;
  /** Filesystem creation time for the displayed path, when the OS reports it. */
  created_at: number | null;
  /** Filesystem modification time for the displayed path, when the OS reports it. */
  modified_at: number | null;
  /** Detected MIME type, when content metadata extraction knows it. */
  mime: string | null;
}

/** Mirror of `naiad_api::ScanError` — one file skipped during a scan. */
export interface ScanError {
  path: string;
  message: string;
}

/** Mirror of `naiad_api::ScanSummary` — the result of a scan. */
export interface ScanSummary {
  imported: number;
  marked_missing: number;
  errors: ScanError[];
}

/** Mirror of `naiad_api::ScanProgress` — a progress tick during a scan. */
export interface ScanProgress {
  imported: number;
  skipped: number;
  /** Supported-image count from the pre-count walk; the bar's denominator.
   *  `0` (empty tree) → the UI shows an indeterminate bar. */
  total: number;
}

/** Mirror of `naiad_api::TagDetailDto` — a displayed tag with its presence and
 *  the shared service names that supply it for this file. `presence` is which of
 *  this client's services carry the tag; `services` is empty when presence is
 *  "local". Used by the ghost-reject flow. */
/** Mirror of `naiad_api::RawTagDto` — one literal stored mapping row: the tag,
 *  the display name of the service storing it, and the row status. A tag stored
 *  by N services appears in N rows. Feeds the raw list's provenance menu. */
export interface RawTagRow {
  tag: string;
  service: string;
  status: string;
}

export interface TagDetail {
  tag: string;
  presence: 'local' | 'pulled' | 'both';
  /** Shared repo display names carrying this tag for the current file. */
  services: string[];
  /** Whether this tag has sibling/parent/child relations in the library. */
  relations: boolean;
  /** Generation source (ADR 0026): the tool that made this tag, e.g. 'hydrus'
   *  or 'wd14-tagger'. Absent = manual/local. Read-only display metadata. */
  origin?: string;
  /** Shared repo display names this tag has already been pushed to (#292).
   *  Absent or empty = not pushed. Drives the ↑ chip glyph. */
  pushed?: string[];
}

// ── Push to repo (#292) ──────────────────────────────────────────────────

/** Mirror of `naiad_api::PushServiceDto` — one local service supplying tags in
 *  the current selection. `kind` is 'manual' | 'scraped' | 'generated'. */
export interface PushServiceDto {
  id: number;
  name: string;
  /** `services.origin` (ADR 0026). Absent = manual. */
  origin?: string;
  kind: string;
  /** (file, tag) pairs attributed to this service in the selection. */
  mappings: number;
  /** Of those, pairs already in this repo's ledger. */
  pushed: number;
  /** Whether the dialog should tick this row on open. */
  selected: boolean;
}

/** Mirror of `naiad_api::PushPreviewDto`. */
export interface PushPreviewDto {
  repo: string;
  files: number;
  /** Requested hashes that resolved to no file in the library. */
  skipped_files: number;
  services: PushServiceDto[];
}

/** SSE `connecting`: after this frame nothing can fail-fast any more. */
export interface PushConnecting {
  repo: string;
  files: number;
  services: number;
  rows_total: number;
  skipped: number;
}

/** SSE `progress`. */
export interface PushProgress {
  repo: string;
  done: number;
  total: number;
  pushed: number;
  failed: number;
}

/** One row the repo would not take. */
export interface PushRowError {
  file: string;
  tag: string;
  message: string;
}

/** SSE `summary` — terminal on success or partial failure. */
export interface PushSummary {
  repo: string;
  pushed: number;
  failed: number;
  skipped: number;
  errors: PushRowError[];
  /** Failures beyond the daemon's sample cap. Absent on an old daemon. */
  errors_truncated?: number;
  /** True when the consecutive-failure breaker stopped the job early. */
  aborted?: boolean;
}

/** SSE `error` — terminal, cannot-begin only. */
export interface PushError {
  message: string;
}

// ── Tagger-session URL/note capture DTOs (spec 2026-08-30-tagger-session-urls-notes, M4) ──

/** Mirror of `naiad_api::UrlCapture` — one URL captured during a tagger preview. */
export interface UrlCapture { url: string; origin?: string | null }

/** Mirror of `naiad_api::NoteCapture` — one note captured during a tagger preview. */
export interface NoteCapture { key: string; body: string }

/** Mirror of `naiad_api::UrlUndoFile` — per-file URL undo ledger entry. */
export interface UrlUndoFile { hash: string; urls: string[] }

/** Mirror of `naiad_api::NoteUndo` — one note's prior state for undo. */
export interface NoteUndo { key: string; prior_body?: string | null; prior_origin?: string | null }

/** Mirror of `naiad_api::NoteUndoFile` — per-file note undo ledger entry. */
export interface NoteUndoFile { hash: string; notes: NoteUndo[] }

/** Mirror of `naiad_api::TagSessionResult` — one method's proposed tags for one
 *  file. `tags` empty = no-results. */
export interface TagSessionResult {
  hash: string;
  tags: string[];
  index: number;
  total: number;
  /** Preview-captured source URLs (external taggers only; absent/empty for hydrus/repo). */
  urls?: UrlCapture[];
  /** Preview-captured file notes (external taggers only; absent/empty for hydrus/repo). */
  notes?: NoteCapture[];
}

/** Mirror of `naiad_api::TagSessionFileError` — the method errored for one file
 *  (non-fatal; the run continues). */
export interface TagSessionFileError {
  hash: string;
  message: string;
  index: number;
  total: number;
}

/** Mirror of `naiad_api::TagSessionRunSummary` — terminal run tally. */
export interface TagSessionRunSummary {
  files: number;
  results: number;
  no_results: number;
  errors: number;
}

/** Mirror of `naiad_api::TagSessionApplyFile` — one curated file for apply. */
export interface TagSessionApplyFile {
  hash: string;
  tags: string[];
  /** Preview-captured URLs to apply alongside the tags (optional; absent = none). */
  urls?: UrlCapture[];
  /** Preview-captured notes to apply alongside the tags (optional; absent = none). */
  notes?: NoteCapture[];
}

/** Mirror of `naiad_api::TagSessionApplySummary`. */
export interface TagSessionApplySummary {
  files: number;
  mappings_applied: number;
  skipped: number;
  service_id: number;
  origin: string | null;
  inserted?: TagSessionApplyFile[];
  /** Per-file URL undo ledger: normalized URLs genuinely inserted by this apply. */
  urls_inserted?: UrlUndoFile[];
  /** Per-file note undo ledger: notes touched (created or overwritten) by this apply. */
  notes_touched?: NoteUndoFile[];
}

/** Mirror of `naiad_api::TagSessionUnapplySummary`. */
export interface TagSessionUnapplySummary {
  files: number;
  mappings_removed: number;
  skipped: number;
}

/** A pickable method in the tag-session header: a Tagger-capable plugin. */
export interface TaggerMethod {
  id: string;
  name: string;
  /**
   * Plugin origin ("builtin" | "external"), mirrored from `PluginDto.kind`.
   * Lets the header caption external taggers — whose ids are not the built-in
   * `hydrus`/`repo` — instead of leaving them with no source context at all.
   */
  kind?: string;
}

/** One tag in a relation section — tag text plus how many files share the relation. */
export interface RelationTag {
  tag: string;
  count: number;
}

/** A capped section of related tags. `total - items.length` = "… N more". */
export interface RelationSection {
  items: RelationTag[];
  total: number;
}

/** Mirror of `GET /api/tags/relations` response. */
export interface TagRelations {
  /** The canonical form of the queried tag (after sibling resolution). */
  canonical: string;
  /**
   * Merged display count for the canonical: raw(canonical) + Σ raw(aliases).
   * Consistent with tag-completion counts. 0 if unmapped.
   */
  count: number;
  /** True when the queried tag reached `canonical` via an alias hop. */
  via_alias: boolean;
  aliases: RelationSection;
  parents: RelationSection;
  children: RelationSection;
}

/** Mirror of `naiad_api::RepoDto` — a subscribed repository. */
export interface RepoDto {
  name: string;
  url: string;
  /** Effective privacy ceiling for pulls from this repo, in prefix bits (#179).
   *  Always `Some` when the daemon populates it; absent from older daemons. */
  max_query_bits?: number;
  /** Advertised repo minimum query width, from cached caps (#179). Some only once
   *  the repo has been handshaken and runs a snapshot backend. */
  min_query_bits?: number;
  /** Advertised bucket width (prefix bits) from cached caps. Some once
   *  handshaken in bucketed mode; None for WholeRepo or not-yet-handshaken. The
   *  UI shows the EFFECTIVE width min(advertised_bits, max_query_bits). */
  advertised_bits?: number;
  /** Distinct-hash count from cached caps. Drives crowd↔bits conversion and
   *  download estimate. None → bits-only control with no size estimate. */
  count?: number;
  /** True for a detached service (#240): unsubscribed but keeping the tags it
   *  contributed. `url` is empty and no caps fields are populated. */
  detached?: boolean;
  /** For a detached service: the number of mapping rows it still contributes. */
  kept_mappings?: number;
}

/** Mirror of `naiad_api::FilePullRepoResult` — one repo's per-file pull outcome. */
export interface FilePullRepoResult {
  repo: string;
  mappings_added: number;
  /** Requested files with no SHA-256 interop hash, so this repo was never asked
   *  about them. Aggregate across repos with max, not sum — see `PullSummary`.
   *  Optional on the wire: absent when the daemon omits the field (e.g. older
   *  builds), treat as 0. */
  missing_sha256?: number;
  error?: string;
  /** Advisory notice from the daemon, e.g. a refused floor leg (#179, #300). At most
   *  one per repo+domain per daemon session. */
  notice?: string;
}

/** Mirror of `naiad_api::PluginDto` — a registered plugin and its capabilities. */
export interface PluginDto {
  id: string;
  name: string;
  tagger: boolean;
  processor: boolean;
  source: boolean;
  /** "builtin" | "external" */
  kind: string;
  /** "unspawned" | "live" | "failed" | "quarantined" */
  state: string;
  /**
   * Last spawn/handshake/request failure reason for a "failed"/"quarantined"
   * external plugin; empty for healthy/built-in plugins. Optional so older
   * daemons (no `reason` field) still deserialize.
   */
  reason?: string;
}

/** Mirror of `naiad_api::PluginSettingDto`. */
export interface PluginSettingDto {
  key: string;
  /** "string" | "int" | "bool" | "enum" (serde-renamed from Rust `ty`). */
  type: string;
  secret: boolean;
  runtime: boolean;
  required: boolean;
  description: string;
  /** Present only for enum; absent → treat as []. */
  values?: string[];
  /** Resolved value as a string (secrets in plaintext), or null when unset with no default. */
  value: string | null;
  is_default: boolean;
  /** Int bounds from the manifest; absent for non-int. */
  min?: number | null;
  max?: number | null;
}

/** Mirror of `naiad_api::PluginConfigResponse`. */
export interface PluginConfigResponse {
  plugin_id: string;
  settings: PluginSettingDto[];
}

/** One file's tag candidates from a tagger plugin lookup. */
export interface TaggerLookupItem {
  file: string;
  tags: string[];
}

/** Summary returned after a source plugin bulk import. */
export interface SourceImportSummary {
  mappings_staged: number;
  mappings_resolved: number;
  siblings: number;
  parents: number;
  sha256_backfilled: number;
}

/** Mirror of `naiad_api::ImportProgress` — a tick during a streamed Hydrus import.
 *  `phase` names the stage: `"library"` for a library-scoped import (the only
 *  phase it has); `"backfill" | "mappings" | "resolve" | "done"` for a full
 *  import. `files`/`total` are only meaningful during `"library"` (0 otherwise);
 *  `mappings`/`siblings`/`parents` are running totals applied so far. */
export interface ImportProgress {
  phase: string;
  files: number;
  total: number;
  mappings: number;
  siblings: number;
  parents: number;
}

/** Result of a relations-only Hydrus import (issue #41). */
export interface RelationsImportSummary {
  siblings: number;
  parents: number;
}

/** Mirror of `naiad_api::RelationsProgress` — a tick during a streamed relations pull. */
export interface RelationsProgress {
  edges_done: number;
  edges_total: number;
  siblings: number;
  parents: number;
}

/** Mirror of `naiad-daemon` `WatchFailure` — a root that failed to register. */
export interface WatchFailure {
  path: string;
  error: string;
}

/** Mirror of `naiad-daemon` `WatchStatus` — background watch-registration. */
export interface WatchStatus {
  total: number;
  done: number;
  current: string | null;
  failed: WatchFailure[];
  complete: boolean;
}

/** Mirror of `naiad-daemon` `CatchupStatus` — startup catch-up rescan progress. */
export interface CatchupStatus {
  running: boolean;
  imported: number;
  errors: number;
  roots_total: number;
  roots_done: number;
  current: string | null;
  complete: boolean;
}

/** Which step of the startup cache warmup is in flight (`naiad-daemon`
 *  `WarmupPhase`). `idle` means no warmup was spawned — reported alongside
 *  `complete: true`, so it never grows an activity job. `queued` means spawned
 *  but parked on the startup gate: incomplete, yet nothing is being read, so the
 *  UI must not claim work has begun. */
export type WarmupPhase = 'idle' | 'queued' | 'graph' | 'completion' | 'done';

/** Mirror of `naiad-daemon` `WarmupStatus` — startup cache-warmup progress.
 *  The catch-up scan defers behind this (#126), so during the warmup the scan
 *  counters are all zero and this is the only signal that work is happening. */
export interface WarmupStatus {
  phase: WarmupPhase;
  complete: boolean;
}

/** Step of a mid-session relation-graph rebuild (mirror of the daemon's
 *  `RelationRebuildDto.phase`). Same two working steps as the warmup: every tag
 *  write invalidates the cached graph, and the next search rebuilds it inline —
 *  tens of seconds cold on a large library, otherwise invisible. */
export type RelationRebuildPhase = 'idle' | 'graph' | 'completion';

/** Mirror of `naiad-daemon` `RelationRebuildDto` — a relation-graph rebuild in
 *  flight on the read cache. `rebuilding` is false exactly when `phase` is
 *  `idle`; `elapsed_ms` is 0 while idle. */
export interface RelationRebuildStatus {
  rebuilding: boolean;
  phase: RelationRebuildPhase;
  elapsed_ms: number;
}

/** Parsed `GET /api/health`: liveness, watch-registration, catch-up scan,
 *  startup cache warmup, and any relation-graph rebuild in flight. */
export interface HealthStatus {
  ok: boolean;
  watch: WatchStatus | null;
  scan: CatchupStatus | null;
  warmup: WarmupStatus | null;
  /** `null` from a daemon that predates the field. */
  relations: RelationRebuildStatus | null;
}

export interface TagSuggestion {
  namespace: string;
  subtag: string;
  count: number;
  /** Pre-formatted surfacing alias (`badtag` / `character:badtag`), display-only.
   *  Present (from the daemon) whenever the row came via an alias; the UI gates
   *  rendering on the `view.showAliasSource` pref. */
  alias_source?: string | null;
}

export interface NamespaceSuggestion {
  namespace: string;
  tag_count: number;
}

export interface Completions {
  namespaces: NamespaceSuggestion[];
  tags: TagSuggestion[];
}

/** Mirror of `naiad_api::RejectResponse` — returned by POST /api/reject. */
export interface RejectResponse {
  /** Whether the source repo accepts fire-and-forget reports, so the caller can offer escalation. */
  reports: boolean;
}

/** Mirror of `naiad_api::RejectionDto` — one rejected pulled mapping. */
export interface Rejection {
  /** Blake3 hex hash of the rejected file. */
  hash: string;
  service: string;
  tag: string;
  note: string | null;
  created_at: string;
}

/** Mirror of `naiad_api::PullConnecting` — one repo, before its fetch. */
export interface PullConnecting {
  repo: string;
  index: number;
  total: number;
}

/** Mirror of `naiad_api::PullProgress` — cumulative, after each repo. */
export interface PullProgress {
  repos_done: number;
  repos_total: number;
  repo: string;
  matched_files: number;
  mappings: number;
}

/** Mirror of `naiad_api::PullKeyFingerprint` — identifies the key list a resume
 *  token was cut against. Validated server-side on retry; stale tokens fall back
 *  to a full pull. `digest` is an opaque u64 echoed verbatim (#270). */
export interface PullKeyFingerprint {
  count: number;
  /** Opaque u64 digest from the daemon. Stored as a JSON number and echoed
   *  back verbatim on retry; the UI never inspects it. */
  digest: number;
}

/** Mirror of `naiad_api::PullResumeLeg` — per-domain bucket cursor in a resume
 *  token (#270/#274). All legs that participated in the pull are recorded,
 *  including fully-done ones (`buckets_done === total`). */
export interface PullResumeLeg {
  domain: string;
  /** Buckets applied so far. Equal to `total` when this leg is fully done. */
  buckets_done: number;
  total: number;
  /** Per-leg fingerprint of this domain's sorted key list. Validated
   *  server-side on retry; a mismatch resets this leg to 0. Opaque to the UI:
   *  round-tripped verbatim. */
  fingerprint: PullKeyFingerprint;
}

/** Mirror of `naiad_api::PullResumeToken` — client-held checkpoint for a failed
 *  per-file pull (#270/#274). Posted back in `FilePullReq.resume` on retry so
 *  the daemon can pick up from the completed buckets. Opaque to the UI:
 *  round-tripped verbatim from the failure summary into the retry request. */
export interface PullResumeToken {
  repo: string;
  prefix_bits: number;
  /** All legs that participated, including done ones. */
  legs: PullResumeLeg[];
}

/** Mirror of `naiad_api::PullRepoOutcome` — one repo's row in the summary. */
export interface PullRepoOutcome {
  repo: string;
  matched_files: number;
  mappings: number;
  /** Requested files this repo was never asked about, for want of a SHA-256
   *  interop hash. Optional on the wire; absent means 0. */
  missing_sha256?: number;
  error?: string;
  /** Advisory notice from the daemon, e.g. a refused floor leg (#179, #300). At most one
   *  per repo+domain per daemon session; absent otherwise.
   *
   *  The streamed pull path populates this (#192): `naiad_api::PullRepoOutcome`
   *  carries `notice`, and the SSE `summary` handler in `daemon/src/server.rs`
   *  drains the pending clamp notice into it — mirroring the non-streamed
   *  `FilePullRepoResult` path. Optional because older daemons omit the field. */
  notice?: string;
  /** Partial-apply fields (#270/#274): populated only on a resumable failure.
   *  Absent on old daemons (treat as 0/undefined). `#[serde(default)]` on
   *  the wire so old-UI + new-daemon is safe too. */
  applied_files?: number;
  applied_mappings?: number;
  windows_done?: number;
  windows_total?: number;
  /** Resume token for this repo, present only when the failure is resumable
   *  and the outcome carries partial-apply data. Absent on old daemons. */
  resume?: PullResumeToken;
}

/** Mirror of `naiad_api::PullSummary` — terminal event of a streamed pull.
 *
 *  No cumulative `missing_sha256`: every SHA-256 repo reports the *same*
 *  un-resolvable files, so summing would multiply one problem by the repo
 *  count. Take the maximum over `results`. */
export interface PullSummary {
  results: PullRepoOutcome[];
  matched_files: number;
  mappings: number;
}

/** Mirror of `naiad_api::PullError` — stream-fatal error payload. */
export interface PullError {
  message: string;
}

/** Mirror of `naiad_api::PullStage` — sub-repo progress within one repo's
 *  fetch. Additive (#172): absent on old daemons, ignored by old UIs. `chunk`/
 *  `chunk_total`/`bytes` are always serialized (0 when N/A); `domain` is omitted
 *  for `merging`/`done`. `hashes`/`tags`/`elapsed_ms`/`window` are additive
 *  (#174): absent on older daemons, default to 0. */
export interface PullStage {
  repo: string;
  index: number;
  total: number;
  /** "request" | "chunk" | "merging" | "done". */
  phase: string;
  chunk: number;
  chunk_total: number;
  bytes: number;
  domain?: string;
  /** Cumulative distinct file hashes seen so far in this pull (#174). */
  hashes?: number;
  /** Cumulative tag mappings staged so far in this pull (#174). */
  tags?: number;
  /** Wall-clock milliseconds elapsed in this pull (#174). */
  elapsed_ms?: number;
  /** Sliding-window size used for rate estimates (#174). */
  window?: number;
  /** Bar-only apply-work progress (#284): summed per-leg apply work, distinct
   *  from the `hashes`/`tags` label figures and from the `applying` phase's
   *  distinct-file `chunk`/`chunk_total` (#279). Optional/additive — old
   *  daemons omit both and the UI falls back to `chunk`/`chunk_total`. */
  work_done?: number;
  /** See `work_done`. Constant across both apply legs for a given repo. */
  work_total?: number;
}

/** Mirror of `naiad_api::BackupSummary` — result of a successful VACUUM INTO backup. */
export interface BackupSummary {
  /** Absolute path of the written snapshot file. */
  dest: string;
  /** Size of the snapshot in bytes. */
  bytes: number;
  /** Wall-clock duration of the backup in milliseconds. */
  duration_ms: number;
}

// ── Tag session lifecycle DTOs (spec 2026-08-25-tag-session-resilience, M5) ──

/** Mirror of `naiad_api::TagSessionCreateResp` — returned by POST /api/tagger/session. */
export interface TagSessionCreateResp {
  session_id: number;
}

/** Mirror of `naiad_api::TagSessionSummary` — one entry in the resume list. */
export interface TagSessionSummary {
  session_id: number;
  label: string;
  file_count: number;
  plugin_ids: string[];
  /** "active" | "applied" | "stalled" */
  status: string;
  created_at: number;
  updated_at: number;
  /** How many (file, plugin) pairs have finished streaming for this session. */
  proposals_streamed_pairs: number;
  /** Total expected pairs: file_count × plugin_ids.length. */
  files_total_pairs: number;
  /** Total proposal rows in the session. */
  proposals_total: number;
}

/** Mirror of `naiad_api::TagSessionListResp` — GET /api/tagger/sessions response. */
export interface TagSessionListResp {
  sessions: TagSessionSummary[];
}

/** Mirror of `naiad_api::TagSessionProposalDto` — one proposed tag inside a rehydrated pair. */
export interface TagSessionProposalDto {
  tag: string;
  vetoed: boolean;
  applied: boolean;
}

/** Mirror of `naiad_api::TagSessionPair` — one (file, plugin) pair with its cursor outcome. */
export interface TagSessionPair {
  file_hash: string;
  plugin_id: string;
  /** "done" | "error" */
  outcome: string;
  error_msg?: string;
  proposals: TagSessionProposalDto[];
}

/** Mirror of `naiad_api::TagSessionGetResp` — GET /api/tagger/session/{id} rehydrate response. */
export interface TagSessionGetResp {
  session_id: number;
  file_hashes: string[];
  plugin_ids: string[];
  /** "active" | "applied" | "stalled" */
  status: string;
  label: string;
  /** One entry per (file, plugin) pair that has finished streaming. */
  pairs: TagSessionPair[];
}

/** Mirror of `naiad_api::TagSessionVeto` — one veto-state change in a curation batch. */
export interface TagSessionVeto {
  file_hash: string;
  plugin_id: string;
  tag: string;
  vetoed: boolean;
}

// ── Known URLs and File Notes DTOs (spec 2026-08-28-known-urls-and-file-notes, M6) ──

/** Mirror of `naiad_api::FileUrlDto` — one URL entry for a file. */
export interface FileUrlItem {
  url: string;
  /** Origin (plugin name) that first added this URL; absent for unknown. */
  origin?: string;
}

/** Mirror of `naiad_api::FileNoteDto` — one note entry for a file. */
export interface FileNoteItem {
  key: string;
  body: string;
  /** Origin (plugin name) that produced this note; absent for manually-added notes. */
  origin?: string;
}

// ── Saved Searches (#286) ─────────────────────────────────────────────────────

/** Mirror of `naiad_api::SavedSearchDto` — one DB-backed saved search row. */
export interface SavedSearchRow {
  id: number;
  name: string;
  query: string;
}

// ── Facet counts (#288) ──────────────────────────────────────────────────────

/** File-type breakdown from `GET /api/facets/counts`.
 *
 * Counts match the corresponding predicate strings exactly:
 *   image     ↔ system:type=image
 *   animation ↔ system:type=animation
 *   video     ↔ system:type=video
 */
export interface FacetTypeCounts {
  image: number;
  animation: number;
  video: number;
}

/** Date-bucket counts for one date field.
 *
 *   last_7_days  ↔ system:<field><1w
 *   last_30_days ↔ system:<field><1m
 *   this_year    ↔ system:<field>>=<YYYY>-01-01 (current calendar year)
 */
export interface FacetDateCounts {
  last_7_days: number;
  last_30_days: number;
  this_year: number;
}

/** Mirror of `naiad_api::FacetCountsDto` — all facet counts for the nav rail. */
export interface FacetCounts {
  type: FacetTypeCounts;
  imported: FacetDateCounts;
  created: FacetDateCounts;
  modified: FacetDateCounts;
}
