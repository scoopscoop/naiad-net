import type { GallerySort } from './gallery-sort';
import type { RailCollapsed } from './rail-view';
import { parseSseFrame, readPostSseStream } from './sse';
import type { BackupSummary, CatchupStatus, Completions, FacetCounts, FileDto, FileNoteItem, FilePullRepoResult, FileUrlItem, HealthStatus, ImportProgress, NamespaceSuggestion, NoteUndoFile, PluginConfigResponse, PluginDto, PullConnecting, PullError, PullProgress, PullResumeToken, PullStage, PullSummary, PushConnecting, PushError, PushPreviewDto, PushProgress, PushSummary, RawTagRow, Rejection, RejectResponse, RelationRebuildStatus, RelationsImportSummary, RelationsProgress, RepoDto, SavedSearchRow, ScanProgress, ScanSummary, SourceImportSummary, TagDetail, TagRelations, TaggerLookupItem, TagSessionApplyFile, TagSessionApplySummary, TagSessionFileError, TagSessionGetResp, TagSessionListResp, TagSessionCreateResp, TagSessionResult, TagSessionRunSummary, TagSessionUnapplySummary, TagSessionVeto, TaggerMethod, UrlUndoFile, WarmupStatus, WatchStatus } from './types';
export type { CatchupStatus, HealthStatus, RelationRebuildPhase, RelationRebuildStatus, SavedSearchRow, WarmupPhase, WarmupStatus, WatchStatus } from './types';

export interface RailView {
  width: number;
  collapsed: RailCollapsed;
}

/**
 * A non-2xx response from the daemon. `message` is the daemon's plain-text
 * body exactly as before, so every `e.message` handler keeps working; `status`
 * is added so a caller can tell a *rejected request* (400 — the input is
 * wrong, repeating it cannot help) from a *failed connection* (#311).
 */
export class ApiError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
  }
}

/**
 * Resolve to the response when ok; otherwise throw an {@link ApiError} carrying
 * the status and the daemon's plain-text body (it returns 400/404/500 with a
 * human-readable message).
 */
async function ensureOk(res: Response): Promise<Response> {
  if (!res.ok) {
    const body = (await res.text()).trim();
    throw new ApiError(res.status, body || "The daemon didn't respond as expected. Try again.");
  }
  return res;
}

/** Run a search. An empty query returns all files. `localOnly` hides pulled
 *  (synced) tags from matching. */
export async function search(q: string, localOnly = false): Promise<FileDto[]> {
  const scope = localOnly ? '&local_only=true' : '';
  const res = await ensureOk(await fetch(`/api/search?q=${encodeURIComponent(q)}${scope}`));
  return (await res.json()) as FileDto[];
}

/** A file's effective (sibling/parent-expanded) tags, by content hash.
 *  `localOnly` excludes pulled tags from the merge. */
export async function fileTags(hash: string, localOnly = false): Promise<string[]> {
  const scope = localOnly ? '&local_only=true' : '';
  const res = await ensureOk(await fetch(`/api/tags?file=${encodeURIComponent(hash)}${scope}`));
  return (await res.json()) as string[];
}

/** A file's raw stored mappings — the literal rows, no sibling/parent
 *  resolution, across all services and statuses. One entry per mapping row —
 *  a tag present on two services appears twice — each carrying the storing
 *  service's display name and the row status (provenance). */
export async function fileTagsRaw(hash: string): Promise<RawTagRow[]> {
  const res = await ensureOk(
    await fetch(`/api/tags/raw?file=${encodeURIComponent(hash)}`),
  );
  return (await res.json()) as RawTagRow[];
}

/** A file's effective tags with provenance and supporting-author info. */
export async function tagsDetailed(hash: string, localOnly = false): Promise<TagDetail[]> {
  const scope = localOnly ? '&local_only=true' : '';
  const res = await ensureOk(
    await fetch(`/api/tags/detailed?file=${encodeURIComponent(hash)}${scope}`),
  );
  return (await res.json()) as TagDetail[];
}

/** Batched known-tags lookup for tag-session dedup: one POST per chunk of
 *  hashes instead of two GETs per file. Returns hash → union of display tags
 *  and raw stored mappings (plain strings); unresolvable hashes are omitted. */
export async function taggerKnownTags(hashes: string[]): Promise<Record<string, string[]>> {
  const res = await ensureOk(
    await fetch('/api/tagger/known-tags', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ hashes }),
    }),
  );
  return (await res.json()) as Record<string, string[]>;
}

/** Add tags to a file. */
export async function addTags(hash: string, tags: string[]): Promise<void> {
  await ensureOk(
    await fetch('/api/tags/add', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ file: hash, tags }),
    }),
  );
}

/** Add one manual tag to at most 256 files in a single local transaction. */
export async function addTagBatch(hashes: string[], tag: string): Promise<{ files: number; added: number; tag: string }> {
  const res = await ensureOk(await fetch('/api/tags/add-batch', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ hashes, tag }),
  }));
  return await res.json();
}

/** Remove tags from a file. */
export async function removeTags(hash: string, tags: string[]): Promise<void> {
  await ensureOk(
    await fetch('/api/tags/remove', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ file: hash, tags }),
    }),
  );
}

/** Scan (import/index) a server-side folder path; returns the indexer summary. */
export async function scan(folder: string): Promise<ScanSummary> {
  const res = await ensureOk(
    await fetch('/api/scan', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ folder }),
    }),
  );
  return (await res.json()) as ScanSummary;
}

export interface ScanStreamHandlers {
  onProgress?: (p: ScanProgress) => void;
  onSummary: (s: ScanSummary) => void;
  onError: (message: string) => void;
}

/**
 * Start a streaming scan over SSE. Returns a function that closes the stream.
 * `onSummary`/`onError` are terminal — the stream is closed after either fires.
 */
export function scanStream(folder: string, handlers: ScanStreamHandlers): () => void {
  const es = new EventSource(`/api/scan/stream?folder=${encodeURIComponent(folder)}`);
  const close = () => es.close();
  es.addEventListener('progress', (e) =>
    handlers.onProgress?.(JSON.parse((e as MessageEvent).data) as ScanProgress),
  );
  es.addEventListener('summary', (e) => {
    handlers.onSummary(JSON.parse((e as MessageEvent).data) as ScanSummary);
    close();
  });
  es.addEventListener('error', (e) => {
    const data = (e as MessageEvent).data;
    handlers.onError(typeof data === 'string' && data ? data : 'Lost the connection to the daemon. Try again.');
    close();
  });
  return close;
}

/** List the folders currently being watched (display strings). */
export async function listRoots(): Promise<string[]> {
  const res = await ensureOk(await fetch('/api/roots'));
  return (await res.json()) as string[];
}

/** Stop watching a folder. Indexed files are kept unless `hide` is set, which
 *  marks them missing so they drop out of the gallery (reversible via re-scan). */
export async function removeRoot(path: string, hide = false): Promise<void> {
  const url = `/api/roots?path=${encodeURIComponent(path)}${hide ? '&hide=true' : ''}`;
  await ensureOk(await fetch(url, { method: 'DELETE' }));
}

/** Read the DB-backed gallery sort preference. */
export async function getGallerySort(): Promise<GallerySort> {
  const res = await ensureOk(await fetch('/api/view/sort'));
  return (await res.json()) as GallerySort;
}

/** Persist the gallery sort preference in the library DB. */
export async function setGallerySort(sort: GallerySort): Promise<void> {
  await ensureOk(
    await fetch('/api/view/sort', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(sort),
    }),
  );
}

/** Read the nav rail view preference (width + collapsed sections) from the daemon. */
export async function getRailView(): Promise<RailView> {
  const res = await ensureOk(await fetch('/api/view/rail'));
  return (await res.json()) as RailView;
}

/** Persist the nav rail view preference to the daemon. */
export async function setRailView(view: RailView): Promise<void> {
  await ensureOk(
    await fetch('/api/view/rail', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(view),
    }),
  );
}

// ── Saved-searches API (#286) ─────────────────────────────────────────────────

/** List all DB-backed nav-rail saved searches. */
export async function listSavedSearches(): Promise<SavedSearchRow[]> {
  const res = await ensureOk(await fetch('/api/saved-searches'));
  return (await res.json()) as SavedSearchRow[];
}

/** Create a new saved search. `name` falls back to `query` when blank. */
export async function createSavedSearch(name: string, query: string): Promise<SavedSearchRow> {
  const res = await ensureOk(
    await fetch('/api/saved-searches', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name, query }),
    }),
  );
  return (await res.json()) as SavedSearchRow;
}

/** Delete a saved search by id. */
export async function deleteSavedSearch(id: number): Promise<void> {
  await ensureOk(
    await fetch(`/api/saved-searches?id=${encodeURIComponent(id)}`, { method: 'DELETE' }),
  );
}

/** Reorder saved searches. Ids not in the list are appended at the end. */
export async function reorderSavedSearches(ids: number[]): Promise<void> {
  await ensureOk(
    await fetch('/api/saved-searches/reorder', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ ids }),
    }),
  );
}

/** List subscribed repositories. */
export async function listRepos(): Promise<RepoDto[]> {
  const res = await ensureOk(await fetch('/api/repos'));
  return (await res.json()) as RepoDto[];
}

/** POST /api/repos/push/preview — the local services present in this
 *  selection, with counts, kinds and the tick state the dialog should open
 *  with. One round-trip: counts and the already-pushed subtraction come from
 *  the same enumeration, so they cannot disagree. */
export async function pushPreview(
  repo: string,
  hashes: string[],
  wholeLibrary = false,
): Promise<PushPreviewDto> {
  const res = await ensureOk(
    await fetch('/api/repos/push/preview', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ repo, hashes, whole_library: wholeLibrary }),
    }),
  );
  return (await res.json()) as PushPreviewDto;
}

/** POST /api/repos/submit — sign and send ONE tag for one file (#292 D2a).
 *  Adds only: `op` is always 'add'; retraction is a separate conversation. */
export async function submitTag(repo: string, hash: string, tag: string): Promise<void> {
  await ensureOk(
    await fetch('/api/repos/submit', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name: repo, file: hash, tag, op: 'add' }),
    }),
  );
}

/** Subscribe to a repository. The daemon validates the caps handshake first
 *  and takes the repo's advertised name (URL host for older servers). */
export async function addRepo(url: string): Promise<void> {
  await ensureOk(
    await fetch('/api/repos', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ url }),
    }),
  );
}

/** Set (or clear, with null) a repo's per-repo privacy ceiling in prefix bits. */
export async function setRepoQueryBits(name: string, maxQueryBits: number | null): Promise<void> {
  await ensureOk(
    await fetch('/api/repos/query-bits', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name, max_query_bits: maxQueryBits }),
    }),
  );
}

/** Re-subscribe a detached service under its kept name (#240), restoring its
 *  URL. The daemon validates the caps handshake and rejects a URL another
 *  service already subscribes to. */
export async function reattachRepo(name: string, url: string): Promise<void> {
  await ensureOk(
    await fetch('/api/repos/reattach', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name, url }),
    }),
  );
}

/** Unsubscribe. Pulled tags are KEPT unless `purge` is set. */
export async function removeRepo(name: string, purge = false): Promise<void> {
  const url = `/api/repos?name=${encodeURIComponent(name)}${purge ? '&purge=true' : ''}`;
  await ensureOk(await fetch(url, { method: 'DELETE' }));
}

/** Pull tags for specific files from every subscribed repo. Per-repo errors
 *  come back in the entries; the call itself only throws on transport/4xx.
 *
 *  @deprecated The UI pulls through {@link pullFileTagsStream} so progress
 *  reaches the activity indicator. This buffered form is kept only to match
 *  the daemon's retained `POST /api/files/pull-tags` endpoint. */
export async function pullFileTags(hashes: string[]): Promise<FilePullRepoResult[]> {
  const res = await ensureOk(
    await fetch('/api/files/pull-tags', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ hashes }),
    }),
  );
  return (await res.json()) as FilePullRepoResult[];
}

/** URL for a file's cached thumbnail. */
export function thumbUrl(hash: string): string {
  return `/thumb/${hash}`;
}

/** URL for a file's original bytes. */
export function fileUrl(hash: string): string {
  return `/file/${hash}`;
}

/** Poll daemon liveness plus background watch-registration, catch-up scan, and
 *  startup cache-warmup status. A network failure or non-200 resolves to
 *  offline with no info. `warmup` is absent on a pre-#130 daemon, so it falls
 *  back to null and the caller simply shows no warmup job. */
export async function health(): Promise<HealthStatus> {
  try {
    const res = await fetch('/api/health');
    if (!res.ok) return { ok: false, watch: null, scan: null, warmup: null, relations: null };
    const body = (await res.json()) as {
      status?: string;
      watch?: WatchStatus;
      scan?: CatchupStatus;
      warmup?: WarmupStatus;
      relations?: RelationRebuildStatus;
    };
    return {
      ok: true,
      watch: body.watch ?? null,
      scan: body.scan ?? null,
      warmup: body.warmup ?? null,
      relations: body.relations ?? null,
    };
  } catch {
    return { ok: false, watch: null, scan: null, warmup: null, relations: null };
  }
}

/** List registered plugins and their capabilities. */
export async function listPlugins(): Promise<PluginDto[]> {
  const res = await ensureOk(await fetch('/api/plugins'));
  return (await res.json()) as PluginDto[];
}

/** Registered plugins that advertise the Tagger capability, as pickable methods
 *  for a tag session. */
export async function taggerMethods(): Promise<TaggerMethod[]> {
  const plugins = await listPlugins();
  return plugins.filter((p) => p.tagger).map((p) => ({ id: p.id, name: p.name, kind: p.kind }));
}

/** POST /api/plugins/reload — re-scan the plugins dir and hot-swap the
 *  external plugin set. Resolves once the reload has completed server-side. */
export async function reloadPlugins(): Promise<void> {
  await ensureOk(await fetch('/api/plugins/reload', { method: 'POST' }));
}

/** GET /api/plugins/config/<id> — resolved settings for one plugin. */
export async function pluginConfig(id: string): Promise<PluginConfigResponse> {
  const res = await ensureOk(await fetch(`/api/plugins/config/${encodeURIComponent(id)}`));
  return (await res.json()) as PluginConfigResponse;
}

/** POST /api/plugins/config/<id> — set one setting; server-validated. */
export async function setPluginConfig(id: string, key: string, value: string): Promise<void> {
  await ensureOk(
    await fetch(`/api/plugins/config/${encodeURIComponent(id)}`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ key, value }),
    }),
  );
}

/** Configure the Hydrus importer: DB directory + which tag services to pull
 *  (empty array = all). */
export async function hydrusConfigure(dir: string, tagServices: number[]): Promise<void> {
  await ensureOk(
    await fetch('/api/hydrus/configure', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ dir, tag_services: tagServices }),
    }),
  );
}

/** Response shape of GET /api/hydrus/config. */
export interface HydrusConfigDto {
  dir: string | null;
  tag_services: number[];
}

/** Read the persisted Hydrus importer config (DB dir + tag services). */
export async function hydrusConfig(): Promise<HydrusConfigDto> {
  const res = await ensureOk(await fetch('/api/hydrus/config'));
  return (await res.json()) as HydrusConfigDto;
}

/** Response shape of GET/POST /api/display/config: the live thumbnail
 *  *generation* size (px) — daemon-side, not a localStorage view pref (#277). */
export interface DisplayConfigDto {
  thumb_size: number;
}

/** Read the daemon's current thumbnail generation size. */
export async function displayConfig(): Promise<DisplayConfigDto> {
  const res = await ensureOk(await fetch('/api/display/config'));
  return (await res.json()) as DisplayConfigDto;
}

/** Set the daemon's thumbnail generation size (one of 240/360/480/720). Applies
 *  live (no restart) and persists to naiad.toml; returns the new value. */
export async function setThumbSize(size: number): Promise<DisplayConfigDto> {
  const res = await ensureOk(
    await fetch('/api/display/config', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ thumb_size: size }),
    }),
  );
  return (await res.json()) as DisplayConfigDto;
}

/** Result of POST /api/thumbs/purge: cache rows deleted and thumbnail bytes freed. */
export interface ThumbPurgeResult {
  rows: number;
  bytes: number;
}

/** Purge cached thumbnails whose size is not the current generation size, then
 * * incremental vacuum. Reclaimed rows regenerate lazily on next view (#277). */
export async function purgeThumbs(): Promise<ThumbPurgeResult> {
  const res = await ensureOk(
    await fetch('/api/thumbs/purge', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({}),
    }),
  );
  return (await res.json()) as ThumbPurgeResult;
}

/** Per-file tag lookup via a tagger plugin. When `apply` is true, also writes the tags. */
export async function taggerLookup(
  pluginId: string,
  files: string[],
  apply: boolean,
): Promise<TaggerLookupItem[]> {
  const res = await ensureOk(
    await fetch('/api/tagger/lookup', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ plugin_id: pluginId, files, apply }),
    }),
  );
  return (await res.json()) as TaggerLookupItem[];
}

/** Run a bulk import from a source plugin. `libraryOnly` pulls tags just for the
 *  files already in the library (matched by SHA-256); otherwise every file the
 *  source owns plus its relation graph. */
export async function sourceImport(
  pluginId: string,
  libraryOnly = false,
): Promise<SourceImportSummary> {
  const res = await ensureOk(
    await fetch('/api/source/import', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ plugin_id: pluginId, library_only: libraryOnly }),
    }),
  );
  return (await res.json()) as SourceImportSummary;
}

export interface ImportStreamHandlers {
  onProgress?: (p: ImportProgress) => void;
  onSummary: (s: SourceImportSummary) => void;
  onError: (message: string) => void;
}

/**
 * Start a streaming Hydrus import over SSE. `libraryOnly` (default `true`)
 * selects the library-scoped import — tags committed and reported file-by-file
 * (`ImportProgress.phase === 'library'`); `false` selects the full import —
 * every Hydrus-owned file, reported as phase-level ticks
 * (`'backfill' | 'mappings' | 'resolve' | 'done'`) since it has no per-file
 * count. Returns a function that closes the stream. `onSummary`/`onError` are
 * terminal — the stream is closed after either fires.
 */
export function sourceImportStream(
  pluginId: string,
  handlers: ImportStreamHandlers,
  libraryOnly = true,
): () => void {
  const es = new EventSource(
    `/api/source/import/stream?plugin_id=${encodeURIComponent(pluginId)}&library_only=${libraryOnly}`,
  );
  const close = () => es.close();
  es.addEventListener('progress', (e) =>
    handlers.onProgress?.(JSON.parse((e as MessageEvent).data) as ImportProgress),
  );
  es.addEventListener('summary', (e) => {
    handlers.onSummary(JSON.parse((e as MessageEvent).data) as SourceImportSummary);
    close();
  });
  es.addEventListener('error', (e) => {
    const data = (e as MessageEvent).data;
    handlers.onError(typeof data === 'string' && data ? data : 'Lost the connection to the daemon. Try again.');
    close();
  });
  return close;
}

/** Pull the full Hydrus sibling/parent graph (no mappings). Synchronous variant;
 *  the UI uses `hydrusRelationsStream` for progress. */
export async function hydrusRelationsImport(): Promise<RelationsImportSummary> {
  const res = await ensureOk(await fetch('/api/hydrus/relations', { method: 'POST' }));
  return (await res.json()) as RelationsImportSummary;
}

export interface RelationsStreamHandlers {
  onProgress?: (p: RelationsProgress) => void;
  onSummary: (s: RelationsImportSummary) => void;
  onError: (message: string) => void;
}

/**
 * Start a streaming relations pull over SSE. Determinate: every progress tick
 * carries edges_done/edges_total. Returns a function that closes the stream;
 * `onSummary`/`onError` are terminal — the stream is closed after either fires.
 */
export function hydrusRelationsStream(handlers: RelationsStreamHandlers): () => void {
  const es = new EventSource('/api/hydrus/relations/stream');
  const close = () => es.close();
  es.addEventListener('progress', (e) =>
    handlers.onProgress?.(JSON.parse((e as MessageEvent).data) as RelationsProgress),
  );
  es.addEventListener('summary', (e) => {
    handlers.onSummary(JSON.parse((e as MessageEvent).data) as RelationsImportSummary);
    close();
  });
  es.addEventListener('error', (e) => {
    const data = (e as MessageEvent).data;
    handlers.onError(typeof data === 'string' && data ? data : 'Lost the connection to the daemon. Try again.');
    close();
  });
  return close;
}

export interface PullStreamHandlers {
  onConnecting?: (c: PullConnecting) => void;
  onProgress?: (p: PullProgress) => void;
  /** Sub-repo progress (#172). Optional; an old daemon never sends `stage`. */
  onStage?: (s: PullStage) => void;
  /** Terminal on success — the stream is closed after it fires. */
  onSummary: (s: PullSummary) => void;
  /** Terminal on failure (no repos, bad request, transport dead). */
  onError: (message: string) => void;
}

/**
 * Start a streaming tag pull over SSE. Unlike the relations stream this POSTs
 * a body (the hash list), so it cannot use `EventSource` (GET-only); it reads
 * the SSE frames off the fetch response instead. Same event names and terminal
 * semantics as `hydrusRelationsStream`. Returns a function that aborts the
 * request; `onSummary`/`onError` are terminal.
 */
/** Start a streaming tag pull. `resume` carries per-repo resume tokens from a
 *  prior failed pull (#270/#274); when present the daemon skips already-applied
 *  buckets. Omit (or pass undefined/empty) for a fresh pull — the key is not
 *  serialised into the request body when absent, preserving old-daemon compat. */
export function pullFileTagsStream(hashes: string[], handlers: PullStreamHandlers, resume?: PullResumeToken[]): () => void {
  const FAILED = "The pull didn't finish. Try again, or check the repo is reachable.";
  // Omit `resume` key when absent/empty for old-daemon compat (#270/#274).
  const body = resume?.length
    ? JSON.stringify({ hashes, resume })
    : JSON.stringify({ hashes });
  return readPostSseStream({
    url: '/api/files/pull-tags/stream',
    body,
    lostMessage: 'Lost the connection while pulling. Try again.',
    failMessage: FAILED,
    onError: handlers.onError,
    onFrame: ({ event, data }, fail) => {
      if (event === 'connecting') handlers.onConnecting?.(JSON.parse(data) as PullConnecting);
      else if (event === 'progress') handlers.onProgress?.(JSON.parse(data) as PullProgress);
      else if (event === 'stage') handlers.onStage?.(JSON.parse(data) as PullStage);
      else if (event === 'summary') {
        const s = JSON.parse(data) as PullSummary; // parse before settling
        handlers.onSummary(s);
        return 'done';
      } else if (event === 'error') {
        let msg = data;
        try {
          msg = (JSON.parse(data) as PullError).message;
        } catch {
          /* not JSON — use the raw data line */
        }
        fail(msg || FAILED);
      }
      return 'open';
    },
  });
}

export interface PushStreamHandlers {
  onConnecting?: (c: PushConnecting) => void;
  onProgress?: (p: PushProgress) => void;
  /** Terminal on success or partial failure — the stream closes after it. */
  onSummary: (s: PushSummary) => void;
  /** Terminal on failure (unknown repo, nothing selected, transport dead). */
  onError: (message: string) => void;
}

export interface PushStreamReq {
  repo: string;
  hashes: string[];
  services: number[];
  /** Push every file in the library rather than `hashes` (#295). The daemon
   *  resolves the file set, so `hashes` stays empty — sending ~95 k of them
   *  would be megabytes of JSON for a list the daemon already has. */
  whole_library?: boolean;
}

/**
 * Start a streaming push over SSE. Like `pullFileTagsStream` this POSTs a body
 * (the hash and service lists), so it cannot use `EventSource` (GET-only); it
 * reads the SSE frames off the fetch response instead. Returns a function that
 * aborts the request.
 *
 * Aborting stops the narration, not the work: the daemon's `spawn_blocking`
 * job runs to completion and its ledger writes land. That is the honest
 * behaviour — the submissions really were sent — and it matches the pull.
 */
export function pushTagsStream(req: PushStreamReq, handlers: PushStreamHandlers): () => void {
  const FAILED = "The push didn't finish. Try again, or check the repo is reachable.";
  return readPostSseStream({
    url: '/api/repos/push/stream',
    body: JSON.stringify(req),
    lostMessage: 'Lost the connection while pushing. Try again.',
    failMessage: FAILED,
    onError: handlers.onError,
    onFrame: ({ event, data }, fail) => {
      if (event === 'connecting') handlers.onConnecting?.(JSON.parse(data) as PushConnecting);
      else if (event === 'progress') handlers.onProgress?.(JSON.parse(data) as PushProgress);
      else if (event === 'summary') {
        const s = JSON.parse(data) as PushSummary; // parse before settling
        handlers.onSummary(s);
        return 'done';
      } else if (event === 'error') {
        let msg = data;
        try {
          msg = (JSON.parse(data) as PushError).message;
        } catch {
          /* not JSON — use the raw data line */
        }
        fail(msg || FAILED);
      }
      return 'open';
    },
  });
}

export interface TagSessionStreamHandlers {
  onResult: (r: TagSessionResult) => void;
  onFileError: (f: TagSessionFileError) => void;
  /** Terminal on success. */
  onSummary: (s: TagSessionRunSummary) => void;
  /** Terminal on failure (unknown plugin, empty request, transport dead). */
  onError: (message: string) => void;
  /** Called before each reconnect attempt (non-terminal); the run resumes after. */
  onReconnecting?: () => void;
}

/** Backoff steps for SSE reconnect (§9.4). Jitter is ±20% applied client-side. */
const RECONNECT_BACKOFF_MS = [250, 500, 1000, 2000, 4000];
const RECONNECT_MAX_ATTEMPTS = 6;

/**
 * Frames processed between main-thread yields while draining a single read
 * chunk. On a large-session reconnect the daemon replays every already-'done'
 * pair up front (§7.2), so one reader.read() can surface thousands of SSE frames
 * at once; ingesting them all synchronously froze the UI (no paint) for the
 * whole replay. Yielding a macrotask every FRAME_YIELD_N frames lets the browser
 * paint the growing counts mid-replay. Kept in step with the server flush batch.
 */
const FRAME_YIELD_N = 256;

/**
 * Start a streaming tag-session run over SSE. POSTs `{plugin_id, hashes}` and
 * reads the SSE frames off the fetch response (EventSource is GET-only), exactly
 * like `pullFileTagsStream`. Returns a function that aborts the request;
 * `onSummary`/`onError` are terminal.
 *
 * When `sessionId` is non-null the stream request carries `session_id` (durable
 * mode); on an unexpected body end the handler reconnects with jittered backoff
 * (§9.4) up to `RECONNECT_MAX_ATTEMPTS` times before settling as failed.
 *
 * `sendHashes` overrides the durable-mode hash omission (§9.8): a full run lets
 * the daemon load the whole persisted file list, but a *subset* re-run (retry of
 * only the errored files, §9.22) must send its explicit hash list so the daemon
 * streams just those — the server still persists their cursor rows via
 * `session_id`. Ignored in stateless mode (hashes are always sent there).
 */
export function tagSessionStream(
  pluginId: string,
  hashes: string[],
  handlers: TagSessionStreamHandlers,
  sessionId?: number | null,
  sendHashes = false,
): () => void {
  const controller = new AbortController();
  let settled = false;
  const fail = (m: string) => {
    if (settled) return;
    settled = true;
    handlers.onError(m);
  };

  // Shares the frame grammar with pull/push but not the reader: this stream
  // owns a reconnect-with-backoff policy and yields the main thread mid-chunk
  // during a replay burst, neither of which belongs in the shared reader (#297).
  const handleFrame = (rawFrame: string) => {
    if (settled) return;
    const parsed = parseSseFrame(rawFrame);
    if (!parsed) return; // keep-alive comment or blank frame
    const { event, data } = parsed;
    try {
      if (event === 'result') handlers.onResult(JSON.parse(data) as TagSessionResult);
      else if (event === 'file_error') handlers.onFileError(JSON.parse(data) as TagSessionFileError);
      else if (event === 'summary') {
        const s = JSON.parse(data) as TagSessionRunSummary; // parse before settling
        settled = true;
        handlers.onSummary(s);
      } else if (event === 'error') {
        let msg = data;
        try {
          msg = (JSON.parse(data) as { message: string }).message;
        } catch {
          /* not JSON — use the raw data line */
        }
        fail(msg || "The tagger run didn't finish. Try again, or check the plugin in Settings.");
      }
    } catch {
      fail("The tagger run didn't finish. Try again, or check the plugin in Settings.");
    }
  };

  // Serialize the request body ONCE and reuse it across every reconnect attempt.
  // For a durable session the daemon already persisted the file list at create
  // time, so we omit `hashes` entirely and send just {plugin_id, session_id}: the
  // daemon loads the hashes from the session row (§9.8). This drops the ~6MB
  // JSON.stringify of a 90k-file array off the main thread on the initial open
  // AND on every backoff reconnect — the last un-eliminated large stringify on
  // the run/reconnect path. Stateless previews (sessionId == null) still send the
  // hashes since there is nothing persisted to load.
  const requestBody = JSON.stringify(
    sessionId != null
      ? sendHashes
        ? { plugin_id: pluginId, session_id: sessionId, hashes }
        : { plugin_id: pluginId, session_id: sessionId }
      : { plugin_id: pluginId, hashes },
  );

  async function attempt(retryCount: number): Promise<void> {
    if (settled) return;
    let res: Response;
    try {
      res = await fetch('/api/tagger/session/stream', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: requestBody,
        signal: controller.signal,
      });
    } catch {
      if (controller.signal.aborted) return; // user cancelled
      if (sessionId != null && retryCount < RECONNECT_MAX_ATTEMPTS) {
        await scheduleRetry(retryCount);
      } else {
        fail('Lost the connection to the tagger run. Try again.');
      }
      return;
    }
    if (!res.ok || !res.body) {
      // For durable sessions, treat HTTP 5xx as a transient failure and retry
      // through the same backoff. 4xx errors are not retryable (bad request or
      // auth); non-durable sessions always fail fast.
      if (sessionId != null && res.status >= 500 && retryCount < RECONNECT_MAX_ATTEMPTS) {
        await scheduleRetry(retryCount);
        return;
      }
      const body = (await res.text().catch(() => '')).trim();
      fail(body || "The tagger run didn't finish. Try again, or check the plugin in Settings.");
      return;
    }
    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buf = '';
    let sinceYield = 0;
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        buf += decoder.decode(value, { stream: true });
        buf = buf.replace(/\r\n/g, '\n');
        let sep: number;
        while ((sep = buf.indexOf('\n\n')) !== -1) {
          handleFrame(buf.slice(0, sep));
          buf = buf.slice(sep + 2);
          if (settled) {
            controller.abort();
            return;
          }
          // Yield the main thread mid-chunk so a large replay burst (thousands
          // of frames in one read) can't monopolise it — lets the UI paint the
          // running counts instead of freezing until the whole chunk is drained.
          if (++sinceYield >= FRAME_YIELD_N) {
            sinceYield = 0;
            await new Promise<void>((r) => setTimeout(r));
            if (settled) {
              controller.abort();
              return;
            }
            if (controller.signal.aborted) return;
          }
        }
      }
    } catch {
      if (controller.signal.aborted) return;
      if (sessionId != null && retryCount < RECONNECT_MAX_ATTEMPTS) {
        await scheduleRetry(retryCount);
        return;
      }
      fail('Lost the connection to the tagger run. Try again.');
      return;
    }
    // Body ended without a terminal event.
    if (!settled) {
      if (sessionId != null && retryCount < RECONNECT_MAX_ATTEMPTS) {
        await scheduleRetry(retryCount);
      } else {
        fail('Lost the connection to the tagger run. Try again.');
      }
    }
  }

  async function scheduleRetry(retryCount: number): Promise<void> {
    if (settled) return;
    const baseMs = RECONNECT_BACKOFF_MS[Math.min(retryCount, RECONNECT_BACKOFF_MS.length - 1)];
    // ±20% jitter
    const jitter = baseMs * 0.2 * (Math.random() * 2 - 1);
    const delay = Math.max(0, Math.round(baseMs + jitter));
    handlers.onReconnecting?.();
    await new Promise<void>((r) => setTimeout(r, delay));
    if (!settled) await attempt(retryCount + 1);
  }

  attempt(0);

  return () => { settled = true; controller.abort(); };
}

/** Write a curated tag-session map. Each file's `tags` are the non-vetoed tags.
 *  When `sessionId` is non-null the daemon reads accepted proposals from the DB
 *  and ignores `files` (durable apply, spec §7.4). */
export async function applyTagSession(
  pluginId: string,
  files: TagSessionApplyFile[],
  sessionId?: number | null,
): Promise<TagSessionApplySummary> {
  const res = await ensureOk(
    await fetch('/api/tagger/session/apply', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        plugin_id: pluginId,
        files,
        ...(sessionId != null ? { session_id: sessionId } : {}),
      }),
    }),
  );
  return (await res.json()) as TagSessionApplySummary;
}

/** Undo a tag-session apply: remove the exact tags that apply inserted.
 *  When `sessionId` is non-null the daemon reads `applied=1` rows from the DB
 *  (durable unapply, spec §7.4). `urlsInserted` and `notesTouched` are the
 *  undo ledgers echoed back from the prior apply response; an older daemon
 *  ignores them (all fields `#[serde(default)]`). */
export async function unapplyTagSession(
  pluginId: string,
  files: TagSessionApplyFile[],
  sessionId?: number | null,
  urlsInserted: UrlUndoFile[] = [],
  notesTouched: NoteUndoFile[] = [],
): Promise<TagSessionUnapplySummary> {
  const res = await ensureOk(
    await fetch('/api/tagger/session/unapply', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        plugin_id: pluginId,
        files,
        urls_inserted: urlsInserted,
        notes_touched: notesTouched,
        ...(sessionId != null ? { session_id: sessionId } : {}),
      }),
    }),
  );
  return (await res.json()) as TagSessionUnapplySummary;
}

// ── Tag session lifecycle endpoints (spec 2026-08-25-tag-session-resilience) ──

/** Create a durable session. Returns its stable server-assigned id.
 *  Throws (404) when the daemon does not support durable sessions — callers
 *  should catch and fall back to in-memory mode (§11). */
export async function createTagSessionDurable(
  fileHashes: string[],
  pluginIds: string[],
  label?: string,
): Promise<TagSessionCreateResp> {
  const res = await ensureOk(
    await fetch('/api/tagger/session', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ file_hashes: fileHashes, plugin_ids: pluginIds, label }),
    }),
  );
  return (await res.json()) as TagSessionCreateResp;
}

/** List unfinished (active + stalled) durable sessions, newest first. */
export async function listTagSessions(): Promise<TagSessionListResp> {
  const res = await ensureOk(await fetch('/api/tagger/sessions'));
  return (await res.json()) as TagSessionListResp;
}

/** Rehydrate one session's full state (all pairs, proposals, veto flags). */
export async function getTagSession(id: number): Promise<TagSessionGetResp> {
  const res = await ensureOk(await fetch(`/api/tagger/session/${id}`));
  return (await res.json()) as TagSessionGetResp;
}

/** Discard a session and cascade-delete its proposals + cursor. Applied
 *  mappings are NOT removed (they are real tags now). */
export async function deleteTagSession(id: number): Promise<void> {
  await ensureOk(await fetch(`/api/tagger/session/${id}`, { method: 'DELETE' }));
}

/** Persist the accumulated veto-state changes to the daemon (§7.3).
 *  The body is a delta of only the rows whose veto state changed. */
export async function syncTagSessionCuration(
  id: number,
  changes: TagSessionVeto[],
): Promise<void> {
  await ensureOk(
    await fetch(`/api/tagger/session/${id}/curation`, {
      method: 'PATCH',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ changes }),
    }),
  );
}

/** Tag completion suggestions for the current search token. Empty token → empty
 *  result (no request). Pass an AbortSignal to cancel an in-flight lookup.
 *  `mode` controls whether suggestions are prefix-anchored (default) or
 *  substring-matched; it is forwarded to the daemon as `?mode=prefix|substring`. */
export async function completeTags(
  token: string,
  limit = 20,
  signal?: AbortSignal,
  mode: 'prefix' | 'substring' = 'prefix',
): Promise<Completions> {
  const q = token.trim();
  if (q === '') return { namespaces: [], tags: [] };
  const res = await ensureOk(
    await fetch(
      `/api/tags/complete?q=${encodeURIComponent(q)}&limit=${limit}&mode=${mode}`,
      { signal },
    ),
  );
  return (await res.json()) as Completions;
}

/** Every non-empty namespace in the library with its distinct-tag count, descending. */
export async function listNamespaces(): Promise<NamespaceSuggestion[]> {
  const res = await ensureOk(await fetch('/api/namespaces'));
  return (await res.json()) as NamespaceSuggestion[];
}

/** Reject one pulled mapping: this tag, on this file, from this repo.
 *  Reversible and purely local. Returns whether the repo accepts reports. */
export async function rejectTag(hash: string, tag: string, service: string): Promise<RejectResponse> {
  const res = await ensureOk(await fetch('/api/reject', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ hash, tag, service }),
  }));
  return (await res.json()) as RejectResponse;
}

/** Undo a rejection — the mapping reappears on the next refresh. */
export async function undoReject(hash: string, tag: string, service: string): Promise<void> {
  await ensureOk(await fetch(
    `/api/reject?hash=${encodeURIComponent(hash)}&tag=${encodeURIComponent(tag)}&service=${encodeURIComponent(service)}`,
    { method: 'DELETE' },
  ));
}

/** List rejections for a file (pass `hash`) or all rejections (omit `hash`). */
export async function listRejections(hash?: string): Promise<Rejection[]> {
  const q = hash != null ? `?hash=${encodeURIComponent(hash)}` : '';
  const res = await ensureOk(await fetch(`/api/rejections${q}`));
  return (await res.json()) as Rejection[];
}

/** Trigger a VACUUM INTO backup of the library DB. Posts an empty body, so the
 *  daemon uses its default destination (`<db_dir>/backups/naiad-YYYYMMDD-HHMMSS.db`).
 *  The request is synchronous — it resolves once the backup file is fully written. */
export async function backup(): Promise<BackupSummary> {
  const res = await ensureOk(
    await fetch('/api/backup', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({}),
    }),
  );
  return (await res.json()) as BackupSummary;
}

/** Send a fire-and-forget report to a repo: ask moderators to remove this
 *  tag from the file. This reveals the file's hash to the repo. */
export async function report(
  hash: string,
  tag: string,
  service: string,
  note: string | null,
): Promise<void> {
  await ensureOk(await fetch('/api/report', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ hash, tag, service, note }),
  }));
}

/** Fetch sibling/parent/child relations for a tag. When `fileHash` is provided
 *  the daemon uses the file's effective tags to resolve context; omitting it
 *  performs a library-wide lookup. `cap` limits each returned section.
 *  Pass an `AbortSignal` to cancel an in-flight request. */
export async function fetchTagRelations(
  tag: string,
  fileHash?: string,
  cap = 10,
  signal?: AbortSignal,
): Promise<TagRelations> {
  let url = `/api/tags/relations?tag=${encodeURIComponent(tag)}&cap=${cap}`;
  if (fileHash !== undefined) url += `&file=${encodeURIComponent(fileHash)}`;
  const res = await ensureOk(await fetch(url, { signal }));
  return (await res.json()) as TagRelations;
}

/** The Tauri app version string (e.g. "0.2.18"), read from the bundle manifest.
 *  Returns null outside a Tauri context (browser dev, vitest) or on any error. */
export async function getAppVersion(): Promise<string | null> {
  try {
    const { getVersion } = await import('@tauri-apps/api/app');
    return await getVersion();
  } catch {
    return null;
  }
}

// ── Known URLs and File Notes (spec 2026-08-28-known-urls-and-file-notes, M6) ──

/** List known URLs for a file. Returns an empty array if the file has none. */
export async function fileUrls(hash: string): Promise<FileUrlItem[]> {
  const res = await ensureOk(
    await fetch(`/api/files/urls?file=${encodeURIComponent(hash)}`),
  );
  return (await res.json()) as FileUrlItem[];
}

/** List notes for a file. Returns an empty array if the file has none. */
export async function fileNotes(hash: string): Promise<FileNoteItem[]> {
  const res = await ensureOk(
    await fetch(`/api/files/notes?file=${encodeURIComponent(hash)}`),
  );
  return (await res.json()) as FileNoteItem[];
}

/** Upsert a manual note for a file. Replaces the body if the key already exists. */
export async function setFileNote(hash: string, key: string, body: string): Promise<void> {
  await ensureOk(
    await fetch('/api/files/notes', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ hash, key, body }),
    }),
  );
}

/** Delete a manual note for a file by key. Idempotent — succeeds even if the note is absent. */
export async function deleteFileNote(hash: string, key: string): Promise<void> {
  await ensureOk(
    await fetch('/api/files/notes', {
      method: 'DELETE',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ hash, key }),
    }),
  );
}

// ── Facet counts (#288) ──────────────────────────────────────────────────────

/** Fetch type and date-bucket counts for the nav-rail BROWSE section.
 *
 * Predicate correspondence:
 *   type.image      ↔ system:type=image
 *   type.animation  ↔ system:type=animation
 *   type.video      ↔ system:type=video
 *   imported.last_7_days  ↔ system:imported_at<1w
 *   imported.last_30_days ↔ system:imported_at<1m
 *   imported.this_year    ↔ system:imported_at>=<YYYY>-01-01
 *   (same pattern for created / modified)
 *
 * @param year - Optional client-local calendar year (1970..9999) for the
 *   `this_year` buckets. When provided the client's year is sent so the count
 *   matches the query the rail will run locally. Omit to let the server use
 *   its UTC year.
 */
export async function getFacetCounts(year?: number): Promise<FacetCounts> {
  const url =
    year !== undefined ? `/api/facets/counts?year=${year}` : '/api/facets/counts';
  const res = await ensureOk(await fetch(url));
  return (await res.json()) as FacetCounts;
}
