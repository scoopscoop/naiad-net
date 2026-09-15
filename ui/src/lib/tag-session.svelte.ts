/** Tag-session state machine (spec §6, M5). DOM-free and network-injectable so
 *  the whole veto/apply/merge/cancel/curation logic is unit-testable. The UI
 *  passes no deps (real api); tests pass stubs. */
import type {
  FileDto,
  NoteCapture,
  NoteUndoFile,
  TagSessionApplyFile,
  TagSessionApplySummary,
  TagSessionFileError,
  TagSessionGetResp,
  TagSessionResult,
  TagSessionRunSummary,
  TagSessionUnapplySummary,
  TagSessionVeto,
  UrlCapture,
  UrlUndoFile,
} from './types';
import { tagSessionStream, applyTagSession, unapplyTagSession, tagsDetailed, fileTagsRaw, taggerKnownTags, syncTagSessionCuration } from './api';
import { createManualTags } from './manual-tags.svelte';

export type RowStatus = 'idle' | 'pending' | 'done' | 'no-results' | 'error';

/** Known per-file tagger error causes, mapped to plain text for display
 *  (copy audit, 2026-09 — "map known causes to plain text; fall back to raw
 *  only when unmapped"). A cause not in this table renders as-is: the
 *  daemon/plugin surface is open-ended, so an exhaustive table isn't
 *  realistic, and an unmapped message is at least shown rather than hidden.
 *  Internal identity (the per-cause sub-filter, the copyable report) always
 *  keys on the raw message via `normalizeErrorMessage` — only what's shown
 *  to the user goes through this map. */
const KNOWN_CAUSES: Record<string, string> = {
  'sha256 unavailable': "couldn't be matched to a file",
  'source 404': 'file not found at source',
};

/** Map a row/cause error message to plain text for display, falling back to
 *  the raw message when it isn't a known cause. */
export function displayCause(raw: string | undefined): string {
  const msg = raw ?? '';
  return KNOWN_CAUSES[msg] ?? msg;
}

export interface Proposal {
  tag: string;
  origin: string;
  /** 0-based index of the origin method in the selected-methods list at run time.
   *  Used for deterministic dedup: when two streams both propose the same tag,
   *  the chip keeps the origin with the lowest selection index (earliest-selected
   *  wins, independent of network arrival order). */
  selectionIndex: number;
  vetoed: boolean;
}
export interface Row {
  hash: string;
  status: RowStatus;
  error?: string;
  proposals: Proposal[];
  knownAllCount: number;
  /** Preview-captured extras (informational; not persisted across resume). */
  urls: UrlCapture[];
  notes: NoteCapture[];
  /** Plugin id that produced the captured extras (origin attribution on apply). */
  capturedFrom: string | null;
}

/** Injected effects; defaults hit the real api. `stream` returns an abort closer. */
export interface TagSessionDeps {
  stream: (
    pluginId: string,
    hashes: string[],
    handlers: {
      onResult: (r: TagSessionResult) => void;
      onFileError: (f: TagSessionFileError) => void;
      onSummary: (s: TagSessionRunSummary) => void;
      onError: (message: string) => void;
      onReconnecting?: () => void;
    },
    sessionId?: number | null,
    /** Durable-mode only: send the explicit `hashes` subset instead of letting
     *  the daemon load the whole persisted file list (§9.8). Used by the
     *  errored-only retry (§9.22) to stream just the failed files. */
    sendHashes?: boolean,
  ) => () => void;
  apply: (pluginId: string, files: TagSessionApplyFile[], sessionId?: number | null) => Promise<TagSessionApplySummary>;
  unapply: (
    pluginId: string,
    files: TagSessionApplyFile[],
    sessionId?: number | null,
    urlsInserted?: UrlUndoFile[],
    notesTouched?: NoteUndoFile[],
  ) => Promise<TagSessionUnapplySummary>;
  knownTags: (hash: string) => Promise<string[]>;
  /** Batched known-tags fetch: hash → known set for a chunk of hashes, one
   *  request. Optional: when present run() uses it in sequential chunks
   *  (KNOWN_TAGS_CHUNK) instead of two GETs per file — at 90k files the
   *  per-file path fired 180k concurrent fetches and froze the tab before any
   *  stream opened. Hashes missing from the result map to empty sets. */
  knownTagsBatch?: (hashes: string[]) => Promise<Record<string, string[]>>;
  /** Persist a batch of veto changes to the daemon. Optional: absent → no curation sync. */
  syncCuration?: (sessionId: number, changes: TagSessionVeto[]) => Promise<void>;
}

/** Hashes per known-tags batch request. ~66 B/hash keeps a chunk's body well
 *  under 300 KB, and 90k files become ~22 sequential requests with a progress
 *  tick after each — small enough for steady feedback, big enough that request
 *  overhead is negligible. */
export const KNOWN_TAGS_CHUNK = 4096;

/** Rows reset per chunk in run()'s pre-stream prologue. The reset flips every
 *  row to `pending`, snapshots its prior status, and clears knownAllCount — at
 *  90k files that is ~270k operations (incl. reactive $state writes) which, run
 *  in one synchronous burst, froze the tab the instant Run was clicked (the
 *  "starting the plugins hangs the interface" symptom). Chunking lets a macro-
 *  task yield fall between chunks so the browser paints the "preparing" header. */
export const RESET_CHUNK = 4096;
/** Only chunk-with-yield the prologue reset above this row count. Below it the
 *  reset is a sub-frame synchronous pass, so the yields (which cost a macrotask
 *  each and complicate cancel timing) buy nothing — small/normal sessions and
 *  the whole existing test suite stay fully synchronous. */
export const RESET_YIELD_MIN = 16384;

/** Yield to the macrotask queue so the browser can paint between chunks of a
 *  large synchronous loop. A microtask (Promise.resolve) is NOT enough — it
 *  runs before rendering; only a macrotask lets a frame paint. */
const yieldToPaint = (): Promise<void> => new Promise((resolve) => setTimeout(resolve, 0));

const realDeps: TagSessionDeps = {
  stream: tagSessionStream,
  apply: applyTagSession,
  unapply: unapplyTagSession,
  // Known = display tags ∪ raw stored mappings. Display alone is not enough:
  // it is sibling-canonicalized, so a raw spelling already stored (`anthro`
  // displayed as `anthropomorphism`) would keep proposing as "new" and every
  // apply would upsert 0 rows. Raw (any status) matches exactly what the
  // apply upsert cannot insert.
  knownTags: async (hash) => {
    const [display, raw] = await Promise.all([tagsDetailed(hash), fileTagsRaw(hash)]);
    return [...display.map((t) => t.tag), ...raw.map((r) => r.tag)];
  },
  knownTagsBatch: taggerKnownTags,
  syncCuration: syncTagSessionCuration,
};

export interface TagSessionOpts {
  /** Durable session id (null = in-memory mode). Can be updated later via setSessionId(). */
  sessionId?: number | null;
  /** Pre-populated rows for rehydration (§9.2). If absent, rows are created from `files`. */
  initialRows?: Row[];
  /** Pre-selected plugin ids for rehydration. */
  initialSelected?: string[];
  /** Whether the session has already been fully applied (rehydrate from 'applied' status). */
  initialApplied?: boolean;
}

export function createTagSession(files: FileDto[], deps: TagSessionDeps = realDeps, opts: TagSessionOpts = {}) {
  let rows = $state<Row[]>(
    opts.initialRows ?? files.map((f) => ({ hash: f.hash, status: 'idle', proposals: [], knownAllCount: 0, urls: [], notes: [], capturedFrom: null })),
  );
  /** Ordered list of selected plugin ids. Order = menu order, which determines
   *  selection index for deterministic dedup (§4.5). */
  let selected = $state<string[]>(opts.initialSelected ?? []);
  /** Durable session id. null = in-memory (legacy stateless) mode. */
  let sessionId = $state<number | null>(opts.sessionId ?? null);
  let running = $state(false);
  /** True only after ALL launched streams end *normally* (every stream's onSummary
   *  fired). Distinct from `!running`: a cancelled, partially-errored, or single-
   *  stream-errored run also clears `running` but leaves `completed` false so the
   *  UI never claims "Run complete" for an aborted or failed run. Reset at the top
   *  of each run(). (gnhf-28 invariant, extended to N streams per spec §4.7.) */
  let completed = $state(false);
  /** True once the reviewer has "seen" the terminal outcome of the most recent
   *  run — i.e. the tab-strip completion badge (§9.24) has served its purpose and
   *  should be hidden. Reset to `true` at the top of every run/retry (a fresh run
   *  has no outcome yet), flipped to `false` in finishRun() the moment a run
   *  reaches its terminal state (done / errors / stream-failed), and flipped back
   *  to `true` when the session pane is mounted-and-settled (the reviewer is
   *  looking at the result, so the announce-badge has done its job). A long 90k
   *  run finishing while the user is on another tab is otherwise silent from the
   *  strip — this drives the "done / N⚠ / failed" badge that says it is over. */
  let outcomeSeen = $state(true);
  let error = $state<string | null>(null);
  let applied = $state(opts.initialApplied ?? false);
  /** Per-plugin apply records: one entry per plugin whose apply() succeeded.
   *  Undo iterates this list and calls unapply once per entry, so it removes
   *  exactly what landed (not more). Keyed by pluginId so partial failures leave
   *  only the succeeded plugins here. */
  let lastApplied = $state<Array<{ pluginId: string; files: TagSessionApplyFile[]; urlsUndo: UrlUndoFile[]; notesUndo: NoteUndoFile[] }>>([]);
  /** Plugin batches whose apply() failed in the most recent apply()/retryFailedApply()
   *  call. Non-empty only when at least one plugin succeeded (applied=true) but some
   *  failed — the user can retry just the failed ones. Cleared on a successful retry
   *  or when a new apply() is started. Empty in the all-failure case because the user
   *  can just click Apply again (canApply remains true). */
  let failedBatches = $state<Array<{ pluginId: string; files: TagSessionApplyFile[] }>>([]);
  /** True while an apply() or undoApply() network write is in flight. A dedicated
   *  latch (not derivable from `applied`, which only flips *after* the await
   *  resolves) so a second synchronous click is rejected before it can fire a
   *  duplicate write. Without it a fast double-apply issues two writes; the
   *  second sees nothing newly inserted, so `lastApplied` falls back to the full
   *  payload and a later Undo would over-remove tags that predated the session. */
  let busy = $state(false);
  /** File-count progress for the in-flight apply()/undoApply() write, so the
   *  CTA/Undo button shows "N/M files" instead of a bare "Applying…"/"Undoing…"
   *  label while the JSON POST(s) are in flight (audit: tagger apply/unapply
   *  are silent for their whole duration). `busyTotal` is the number of files
   *  in this write (summed across concurrent per-plugin apply batches, or
   *  across the sequential per-plugin undo batches); `busyDone` increments as
   *  each batch's request settles — real progress on a multi-plugin write, a
   *  single 0→N jump on the common single-plugin case. Neither is reset after
   *  completion (only rendered while `busy`). */
  let busyTotal = $state(0);
  let busyDone = $state(0);
  /** True while the SSE stream is reconnecting after an unexpected body end (§9.4).
   *  Reset to false on the first event after reconnect. Drives the "reconnecting…"
   *  state in the header. */
  let reconnecting = $state(false);
  /** One abort closer per active stream (one per selected method). cancel() calls
   *  every entry and clears the array. */
  let aborts: Array<() => void> = [];
  /** Pending veto-state changes not yet flushed to the daemon (§7.3).
   *  Key = "hash:pluginId:tag"; value = the change to send. */
  const pendingCuration = new Map<string, TagSessionVeto>();
  /** Debounce timer handle for the 300ms curation flush window. */
  let curationTimer: ReturnType<typeof setTimeout> | null = null;
  /** Aggregate progress counters. unitsTotal = files × selected methods at run
   *  start; unitsDone increments on every onResult or onFileError across all
   *  streams. Single-method runs: unitsTotal === filesTotal (unchanged). */
  let unitsTotal = $state(0);
  let unitsDone = $state(0);
  /** True while run() is fetching known tags (the pre-stream phase). Drives a
   *  distinct "N/M known tags" progress readout so a long prep over 90k files
   *  never looks like a hung run. prepDone/prepTotal count files fetched. */
  let preparing = $state(false);
  let prepTotal = $state(0);
  let prepDone = $state(0);
  /** True while a durable session is being rehydrated from the daemon in the
   *  chunked `hydrate()` pass (§9.6). Distinct from `preparing` (a run's
   *  known-tags prep) and `running` (live streams): during hydration Run/Apply
   *  stay disabled and the header shows an "N/M files" resume progress readout,
   *  but there is no Cancel and no stream to abort. Reuses prepTotal/prepDone
   *  for the count. */
  let hydrating = $state(false);
  const manual = createManualTags(files.map((f) => f.hash), () => !running && !hydrating && !busy);
  /** Stream accounting for the completed latch and terminal event. */
  let outstanding = 0;
  let completedNormally = 0;
  let streamsLaunched = 0;
  /** Snapshot of row status before a run, for cancel-revert of still-pending rows. */
  let priorStatus = new Map<string, RowStatus>();
  /** Monotone counter incremented on each new run() and on cancel(). Any
   *  continuation that resumes after the knownTags await compares its captured
   *  gen against this; a mismatch means cancel() fired mid-fetch and the
   *  continuation must not open a new stream. */
  let generation = 0;

  const known = new Map<string, Set<string>>();

  /** hash → row index. `rows` is created once and only ever mutated in place,
   *  so this map stays valid for the session's lifetime. A linear rows.find
   *  per SSE event is O(files²) over a run — ~8×10⁹ comparisons at 90k files —
   *  which alone locks up the tab. Rows are looked up via the $state proxy
   *  (rows[i]) so mutations through the result stay reactive. */
  const rowIndexByHash = new Map<string, number>(rows.map((r, i) => [r.hash, i]));

  function rowOf(hash: string): Row | undefined {
    const i = rowIndexByHash.get(hash);
    return i === undefined ? undefined : rows[i];
  }

  // ── Debounced curation sync (§7.3) ─────────────────────────────────────────

  /** Mark a veto-state change as pending and arm the 300ms debounce flush. */
  function markDirty(fileHash: string, pluginId: string, tag: string, vetoed: boolean): void {
    if (sessionId === null) return; // in-memory mode — no sync needed
    const key = `${fileHash}:${pluginId}:${tag}`;
    pendingCuration.set(key, { file_hash: fileHash, plugin_id: pluginId, tag, vetoed });
    if (curationTimer !== null) clearTimeout(curationTimer);
    curationTimer = setTimeout(() => {
      curationTimer = null;
      flushCuration().catch(() => { /* failures retry on next flush */ });
    }, 300);
  }

  /** Flush all pending veto changes to the daemon. Returns a promise that
   *  resolves when the flush completes (or silently on no-op / error). */
  async function flushCuration(): Promise<void> {
    if (sessionId === null || pendingCuration.size === 0 || !deps.syncCuration) return;
    if (curationTimer !== null) { clearTimeout(curationTimer); curationTimer = null; }
    const changes = [...pendingCuration.values()];
    try {
      await deps.syncCuration(sessionId, changes);
      // Success — remove the flushed changes from the pending set.
      for (const c of changes) {
        pendingCuration.delete(`${c.file_hash}:${c.plugin_id}:${c.tag}`);
      }
    } catch {
      // Failure — leave changes in the pending set; retry on next flush.
    }
  }

  /** Incrementally-maintained counters, updated at every mutation site instead
   *  of derived by scanning `rows`. The former $derived full scans re-ran on
   *  every SSE event (each event invalidates the deep rows proxy), costing
   *  O(files) per event — ~8×10⁹ row visits over a 90k-file run, which alone
   *  froze the tab during streaming. An O(n) init pass below seeds them from
   *  initialRows on rehydrate. */
  let acceptedCount = $state(0);
  /** End-of-run tally by row category (drives the "Run complete · …" summary
   *  line in TagSession.svelte). pending/idle rows belong to no category. */
  let tallyWithTags = $state(0);
  let tallyNoNew = $state(0);
  let tallyErrored = $state(0);

  type TallyCat = 'withTags' | 'noNew' | 'errored' | null;
  function catOf(status: RowStatus, proposalCount: number): TallyCat {
    if (status === 'error') return 'errored';
    if (status === 'no-results') return 'noNew';
    if (status === 'done') return proposalCount > 0 ? 'withTags' : 'noNew';
    return null; // idle / pending
  }
  /** Move one row between tally categories. Call with the category computed
   *  BEFORE a mutation and the one computed after. */
  function shiftTally(from: TallyCat, to: TallyCat): void {
    if (from === to) return;
    if (from === 'withTags') tallyWithTags -= 1;
    else if (from === 'noNew') tallyNoNew -= 1;
    else if (from === 'errored') tallyErrored -= 1;
    if (to === 'withTags') tallyWithTags += 1;
    else if (to === 'noNew') tallyNoNew += 1;
    else if (to === 'errored') tallyErrored += 1;
  }

  // Seed the counters from the initial rows (one O(n) pass at creation; rows
  // are non-empty only on rehydrate).
  for (const r of rows) {
    for (const p of r.proposals) if (!p.vetoed) acceptedCount += 1;
    shiftTally(null, catOf(r.status, r.proposals.length));
  }

  const canApply = $derived(
    acceptedCount >= 1 && !running && !hydrating && !applied && !busy && !manual.busy && selected.length >= 1,
  );

  /** Ingest one stream result. `pluginId` is the id of the stream that produced
   *  it; `selectionIndex` is its 0-based position in `selected` at run start.
   *  Dedup: if another stream already proposed the same tag for this file,
   *  compare selection indexes and keep the earlier-selected origin. */
  function ingestResult(r: TagSessionResult, pluginId: string, selectionIndex: number) {
    const row = rowOf(r.hash);
    if (!row) return;
    const catBefore = catOf(row.status, row.proposals.length);
    const knownSet = known.get(r.hash) ?? new Set<string>();
    // Map tag → existing proposal for O(1) dedup lookup.
    const byTag = new Map<string, Proposal>(row.proposals.map((p) => [p.tag, p]));
    let added = 0;
    for (const tag of r.tags) {
      if (knownSet.has(tag)) {
        row.knownAllCount += 1;
        continue;
      }
      const existing = byTag.get(tag);
      if (existing !== undefined) {
        // Duplicate across streams: keep origin of earliest-selected method.
        if (selectionIndex < existing.selectionIndex) {
          existing.origin = pluginId;
          existing.selectionIndex = selectionIndex;
        }
        continue;
      }
      const proposal: Proposal = { tag, origin: pluginId, selectionIndex, vetoed: false };
      row.proposals.push(proposal);
      byTag.set(tag, proposal);
      added += 1;
    }
    row.status =
      row.proposals.length === 0 && added === 0 && row.knownAllCount === 0
        ? 'no-results'
        : 'done';
    acceptedCount += added; // new proposals are always vetoed:false
    // Store captured extras when the result carries any. Note: extras persist on
    // the row until a subsequent result for the same plugin re-captures them
    // (consistent with the proposals-accumulate model). A re-run whose result
    // has no extras leaves the prior urls/notes in place — callers that care
    // about freshness should restart the session.
    if ((r.urls && r.urls.length) || (r.notes && r.notes.length)) {
      row.urls = r.urls ?? [];
      row.notes = r.notes ?? [];
      row.capturedFrom = pluginId;
    }
    shiftTally(catBefore, catOf(row.status, row.proposals.length));
  }

  function ingestFileError(f: TagSessionFileError) {
    const row = rowOf(f.hash);
    if (!row) return;
    shiftTally(catOf(row.status, row.proposals.length), 'errored');
    row.status = 'error';
    row.error = f.message;
  }

  /** Called when any stream reaches a terminal state (summary or error).
   *  When the last outstanding stream finishes, finalises the run. */
  function onStreamDone() {
    outstanding -= 1;
    if (outstanding === 0) finishRun();
  }

  /** Finalise the run after all streams are terminal. */
  function finishRun() {
    running = false;
    aborts = [];
    completed = completedNormally === streamsLaunched;
    // Announce the terminal outcome on the tab strip (§9.24). A run that reaches
    // finishRun() (all streams terminal — done, errored, or stream-failed) is
    // over; mark it unseen so the tab badge appears. If the session pane is
    // mounted (its tab is active), an $effect there immediately re-marks it seen,
    // so the badge only shows for a run that finished while the user was elsewhere.
    outcomeSeen = false;
    // Revert rows that no stream ever resolved (still pending after all streams done).
    for (const r of rows) if (r.status === 'pending') {
      r.status = priorStatus.get(r.hash) ?? 'idle';
      shiftTally(null, catOf(r.status, r.proposals.length));
    }
  }

  return {
    get rows() { return rows; },
    manual,
    /** Compatibility getter: returns the single selected id when exactly one
     *  method is selected, else null. Used by TagSession.svelte source captions
     *  and runBlockedReason which are single-method-specific by design. */
    get method() { return selected.length === 1 ? selected[0] : null; },
    get selected() { return selected; },
    get unitsTotal() { return unitsTotal; },
    get unitsDone() { return unitsDone; },
    /** True while run() is in its known-tags prep phase (before any stream opens). */
    get preparing() { return preparing; },
    get prepTotal() { return prepTotal; },
    get prepDone() { return prepDone; },
    /** True while a durable session is rehydrating from the daemon (§9.6). The
     *  header shows prepDone/prepTotal as an "N/M files" resume readout. */
    get hydrating() { return hydrating; },
    get running() { return running; },
    get completed() { return completed; },
    /** True once the reviewer has seen the most recent run's terminal outcome, so
     *  the tab-strip completion badge (§9.24) should be hidden. False only in the
     *  window between a run finishing and the reviewer viewing the pane. */
    get outcomeSeen() { return outcomeSeen; },
    /** Mark the most recent run's terminal outcome as seen (dismiss the tab
     *  completion badge). Called by the session pane's mounted-and-settled
     *  $effect — viewing the result acknowledges it. Idempotent. */
    markOutcomeSeen(): void { outcomeSeen = true; },
    get error() { return error; },
    get applied() { return applied; },
    get busy() { return busy; },
    /** Files in the in-flight apply()/undoApply() write, and how many of that
     *  write's per-plugin batches have settled so far. 0/0 outside a write. */
    get busyTotal() { return busyTotal; },
    get busyDone() { return busyDone; },
    /** True while the SSE stream is reconnecting after an unexpected body end (§9.4). */
    get reconnecting() { return reconnecting; },
    /** The durable session id, or null in in-memory mode. */
    get sessionId() { return sessionId; },
    get canUndo() { return applied && lastApplied.length > 0 && !busy && !manual.busy; },
    get acceptedCount() { return acceptedCount; },
    get canApply() { return canApply; },
    /** True when an errored-only retry (§9.22) can run: the session is settled
     *  (not running/hydrating/applying), a method is selected, and at least one
     *  row errored in the last run. Drives the "Retry N errored" affordance. */
    get canRetryErrored() {
      return !running && !hydrating && !busy && !manual.busy && selected.length >= 1 && tallyErrored > 0;
    },
    /** End-of-run tally by row category, maintained incrementally (a per-event
     *  full-row scan is O(files²) over a run — see the counter block above).
     *  pending/idle rows count toward no category. */
    get runTally() {
      return {
        withTags: tallyWithTags,
        noNew: tallyNoNew,
        errored: tallyErrored,
        resolved: tallyWithTags + tallyNoNew + tallyErrored,
      };
    },
    /** Plugin batches that failed in the most recent apply()/retryFailedApply().
     *  Non-empty only in the partial-failure case (some succeeded, some failed).
     *  Use retryFailedApply() to re-POST only these. */
    get failedBatches() { return failedBatches; },
    /** Update the session id after the async POST create resolves (§9.1). */
    setSessionId(id: number | null): void { sessionId = id; },

    /** Surface an out-of-band failure (e.g. the background session create) in
     *  the session's error bar instead of degrading silently. */
    setError(msg: string): void { error = msg; },

    /** Set the selection to exactly one method (used by auto-select on load and
     *  tests; keeps its name so TagSession.svelte:36 and existing tests are
     *  untouched). */
    setMethod(id: string) { selected = [id]; },

    /** Toggle a method in/out of the selection. Menu order is stable (the method
     *  list order), so selection index remains deterministic across toggles. */
    toggleMethod(id: string) {
      if (selected.includes(id)) {
        selected = selected.filter((s) => s !== id);
      } else {
        selected = [...selected, id];
      }
    },

    /** Set the selection to exactly the given ids (convenience for tests). */
    setMethods(ids: string[]) { selected = [...ids]; },

    /** Rehydrate this freshly-created (idle, empty-rowed) session from a durable
     *  GET response in chunks, so resuming a 90k-file session never freezes the
     *  main thread (§9.6). The two-phase counterpart to the synchronous
     *  `rehydrateTagSession`: the tab opens instantly with placeholder rows and
     *  this fills each row's status/proposals plus the running counters
     *  (acceptedCount, tallies) incrementally, yielding a macrotask between
     *  chunks above RESET_YIELD_MIN so the browser paints the "N/M files" resume
     *  progress. Run/Apply stay disabled via `hydrating` until it completes.
     *  Must be called once on a session created without initialRows. */
    async hydrate(resp: TagSessionGetResp): Promise<void> {
      if (hydrating) return;
      const plan = prepareRehydration(resp);
      // Surface the method selection up front so the header shows the plugin
      // name (not "Select methods") while the rows fill in.
      selected = plan.effectivePluginIds;
      hydrating = true;
      prepTotal = rows.length;
      prepDone = 0;
      const large = rows.length > RESET_YIELD_MIN;
      for (let i = 0; i < rows.length; i += RESET_CHUNK) {
        const end = Math.min(rows.length, i + RESET_CHUNK);
        for (let j = i; j < end; j++) {
          const row = rows[j];
          // Rows start idle+empty (prior tally category null); this mirrors the
          // seed loop createTagSession runs for the synchronous rehydrate path.
          const { status, error, proposals } = buildRehydratedRow(row.hash, plan);
          row.status = status;
          row.error = error;
          row.proposals = proposals;
          for (const p of proposals) if (!p.vetoed) acceptedCount += 1;
          shiftTally(null, catOf(status, proposals.length));
        }
        prepDone = end;
        if (large && end < rows.length) await yieldToPaint();
      }
      applied = plan.applied;
      prepDone = prepTotal;
      hydrating = false;
    },

    /** Open a streamed run of all selected methods concurrently. Rows reset to
     *  pending; known tags are (re)fetched so dedup is correct on a re-run too.
     *
     *  Re-entrancy: `running` is set synchronously before the knownTags await so
     *  a second caller is rejected immediately. `cancel()` increments the
     *  generation counter so any in-flight continuation after the await silently
     *  discards itself instead of opening a stale stream. */
    async run(): Promise<void> {
      if (running || hydrating || manual.busy || selected.length === 0) return;
      // Set running synchronously — this is the real latch.
      running = true;
      const gen = ++generation;
      error = null;
      applied = false;
      completed = false;
      outcomeSeen = true; // fresh run — clear any prior completion badge (§9.24)
      failedBatches = [];
      // Surface the prep phase and reset the tallies *before* the heavy per-row
      // work so the header paints "preparing" immediately instead of the tab
      // freezing through the whole reset+fetch prologue (the 90k-file "starting
      // the plugins hangs the interface" symptom).
      preparing = true;
      prepTotal = rows.length;
      prepDone = 0;
      tallyWithTags = 0; tallyNoNew = 0; tallyErrored = 0;

      // Reset every row to pending, snapshot its prior status (for cancel-revert)
      // and clear stale knownAllCount. Over a large session this is chunked with
      // a macrotask yield between chunks so a 90k-row reset never blocks the main
      // thread in one synchronous burst; small sessions stay fully synchronous.
      // `hashes` is accumulated in the same pass so we don't walk `rows` twice.
      const large = rows.length > RESET_YIELD_MIN;
      const priorSnapshot = new Map<string, RowStatus>();
      // Publish the snapshot up front: a cancel() during a yield reverts only the
      // rows already flipped to pending, and each such row's true prior status is
      // recorded below *before* the flip, so the revert stays correct mid-reset.
      priorStatus = priorSnapshot;
      const hashes: string[] = new Array(rows.length);
      for (let i = 0; i < rows.length; i += RESET_CHUNK) {
        const end = Math.min(rows.length, i + RESET_CHUNK);
        for (let j = i; j < end; j++) {
          const r = rows[j];
          hashes[j] = r.hash;
          priorSnapshot.set(r.hash, r.status);
          r.status = 'pending';
          r.knownAllCount = 0;
        }
        if (large && end < rows.length) {
          await yieldToPaint();
          // cancel() (or a newer run()) fired during the yield — bail without
          // touching running/preparing, which the newer owner controls now.
          if (gen !== generation) return;
        }
      }

      // Fetch known tags for dedup (best-effort; failures yield empty sets).
      // Batched path: sequential chunks with a progress tick after each, so a
      // 90k-file prep issues ~22 requests instead of 180k concurrent GETs and
      // the header shows "N/M known tags" instead of looking hung.
      if (deps.knownTagsBatch) {
        const allHashes = hashes;
        for (let i = 0; i < allHashes.length; i += KNOWN_TAGS_CHUNK) {
          const chunk = allHashes.slice(i, i + KNOWN_TAGS_CHUNK);
          let got: Record<string, string[]> = {};
          try { got = (await deps.knownTagsBatch(chunk)) ?? {}; }
          catch (e) {
            // Best-effort degrade: this chunk's files get empty known sets, so
            // their already-stored tags will re-propose (apply then upserts 0
            // rows for them). Surface it — silently losing dedup for up to
            // KNOWN_TAGS_CHUNK files at once would be undebuggable.
            console.warn(
              `known-tags chunk ${i}..${i + chunk.length} failed; dedup degraded for ${chunk.length} files`,
              e,
            );
          }
          // cancel() mid-chunk: bail without opening any stream. Return WITHOUT
          // touching running/preparing — cancel() already cleared them, and a
          // newer run() may own them again by the time this stale continuation
          // resumes (cancel → immediate rerun with this chunk still in flight).
          if (gen !== generation) return;
          for (const h of chunk) known.set(h, new Set(got[h] ?? []));
          prepDone = Math.min(prepTotal, i + chunk.length);
        }
      } else {
        await Promise.all(
          rows.map(async (r) => {
            try { known.set(r.hash, new Set(await deps.knownTags(r.hash))); }
            catch { known.set(r.hash, new Set()); }
            prepDone += 1;
          }),
        );
      }
      // If cancel() fired while we were fetching, bail without opening any
      // stream — and without touching running/preparing, which cancel()
      // already cleared and a newer run() may own again (see the mid-chunk
      // check above for the cancel-then-rerun race).
      if (gen !== generation) return;
      preparing = false;

      // Snapshot run-level accounting.
      const snapshot = selected.slice(); // stable copy for this run
      unitsTotal = rows.length * snapshot.length;
      unitsDone = 0;
      streamsLaunched = snapshot.length;
      outstanding = snapshot.length;
      completedNormally = 0;
      aborts = [];

      // `hashes` was built once during the chunked reset above and reused here
      // (and by the batched known-tags fetch) — no second O(files) walk.
      for (let si = 0; si < snapshot.length; si++) {
        const pluginId = snapshot[si];
        const selectionIndex = si;
        const closer = deps.stream(pluginId, hashes, {
          onResult: (r) => { reconnecting = false; ingestResult(r, pluginId, selectionIndex); unitsDone += 1; },
          onFileError: (f) => { reconnecting = false; ingestFileError(f); unitsDone += 1; },
          onSummary: () => { reconnecting = false; completedNormally += 1; onStreamDone(); },
          onError: (m) => {
            reconnecting = false;
            // Prefix error with the plugin name when multiple streams are in flight
            // so the user knows which one failed. Single-stream case is unchanged.
            error = snapshot.length > 1 ? `[${pluginId}] ${m}` : m;
            onStreamDone();
          },
          onReconnecting: () => { reconnecting = true; },
        }, sessionId);
        aborts.push(closer);
      }
    },

    /** Stop the run: abort all streams, revert still-pending rows. Done rows keep
     *  their proposals. Incrementing the generation counter also invalidates any
     *  run() continuation that is still awaiting knownTags. */
    cancel(): void {
      generation++; // invalidate any in-flight run() continuation
      for (const abort of aborts) abort();
      aborts = [];
      running = false;
      preparing = false;
      reconnecting = false;
      completed = false; // an aborted run is not a completed run
      for (const r of rows) if (r.status === 'pending') {
        r.status = priorStatus.get(r.hash) ?? 'idle';
        shiftTally(null, catOf(r.status, r.proposals.length));
      }
    },

    /** Re-run streaming for only the rows that errored in the previous run,
     *  leaving every resolved (done / no-results) row untouched. A 90k-file run
     *  that fails en masse under a transient cause (tagger offline, rate limit,
     *  a repo briefly unreachable) otherwise forces a full re-run of all 90k
     *  files to recover a handful — or thousands — of failures; this streams
     *  only the errored hashes (§9.22).
     *
     *  Known-tags reuse: a post-run retry finds the errored files already in the
     *  `known` cache from the run that produced them, so it needs no DB re-read
     *  and streams immediately; a *resumed* durable session (whose `known` cache
     *  was never populated) re-fetches only the errored subset, with the same
     *  "N/M known tags" prep readout and best-effort degrade as run().
     *
     *  Durable mode sends the subset hashes explicitly (deps.stream sendHashes=
     *  true) so the daemon streams just them and still persists their cursor
     *  rows via session_id. No-op while running/hydrating/applying, with no
     *  selection, or when nothing errored. Does NOT touch `applied` — errored
     *  files were never applied, so a retry only resolves the failures.
     *
     *  `only`, when given, restricts the retry to that subset of hashes (still
     *  intersected with the currently-errored rows) — used by the §9.20
     *  error-cause banner to retry just one failure mode (e.g. a transient
     *  rate-limit cause) without re-streaming files that failed for an
     *  unfixable reason. Omitting it retries every errored row (§9.22). */
    async retryErrored(only?: readonly string[]): Promise<void> {
      if (running || hydrating || busy || manual.busy || selected.length === 0) return;
      const onlySet = only ? new Set(only) : null;
      const erroredHashes: string[] = [];
      for (const r of rows) {
        if (r.status !== 'error') continue;
        if (onlySet && !onlySet.has(r.hash)) continue;
        erroredHashes.push(r.hash);
      }
      if (erroredHashes.length === 0) return;

      running = true;
      const gen = ++generation;
      error = null;
      completed = false;
      outcomeSeen = true; // fresh retry — clear any prior completion badge (§9.24)

      // Reset only the errored rows to pending. Chunked with a macrotask yield
      // above RESET_YIELD_MIN so a mass failure (tens of thousands of errored
      // rows) never freezes the tab in one synchronous burst — the same guard
      // run()'s prologue uses. priorStatus is published up front so a cancel()
      // mid-yield reverts each flipped row to its recorded prior ('error').
      const large = erroredHashes.length > RESET_YIELD_MIN;
      const priorSnapshot = new Map<string, RowStatus>();
      priorStatus = priorSnapshot;
      for (let i = 0; i < erroredHashes.length; i += RESET_CHUNK) {
        const end = Math.min(erroredHashes.length, i + RESET_CHUNK);
        for (let j = i; j < end; j++) {
          const row = rowOf(erroredHashes[j]);
          if (!row) continue;
          priorSnapshot.set(row.hash, row.status); // 'error'
          shiftTally('errored', null); // errored → pending (no category)
          row.status = 'pending';
          row.error = undefined;
          row.knownAllCount = 0;
        }
        if (large && end < erroredHashes.length) {
          await yieldToPaint();
          if (gen !== generation) return; // cancel()/newer run() won ownership
        }
      }

      // Known tags: reuse the cache the prior run populated; fetch only hashes
      // with no cached set (a resumed session never filled `known`). Best-effort
      // — a failed chunk degrades dedup for those files exactly like run().
      const needFetch = deps.knownTagsBatch
        ? erroredHashes.filter((h) => !known.has(h))
        : [];
      if (needFetch.length > 0 && deps.knownTagsBatch) {
        preparing = true;
        prepTotal = needFetch.length;
        prepDone = 0;
        for (let i = 0; i < needFetch.length; i += KNOWN_TAGS_CHUNK) {
          const chunk = needFetch.slice(i, i + KNOWN_TAGS_CHUNK);
          let got: Record<string, string[]> = {};
          try { got = (await deps.knownTagsBatch(chunk)) ?? {}; }
          catch (e) {
            console.warn(
              `known-tags retry chunk ${i}..${i + chunk.length} failed; dedup degraded for ${chunk.length} files`,
              e,
            );
          }
          if (gen !== generation) { preparing = false; return; }
          for (const h of chunk) known.set(h, new Set(got[h] ?? []));
          prepDone = Math.min(prepTotal, i + chunk.length);
        }
        preparing = false;
      }
      if (gen !== generation) return;

      const snapshot = selected.slice();
      unitsTotal = erroredHashes.length * snapshot.length;
      unitsDone = 0;
      streamsLaunched = snapshot.length;
      outstanding = snapshot.length;
      completedNormally = 0;
      aborts = [];
      for (let si = 0; si < snapshot.length; si++) {
        const pluginId = snapshot[si];
        const selectionIndex = si;
        const closer = deps.stream(pluginId, erroredHashes, {
          onResult: (r) => { reconnecting = false; ingestResult(r, pluginId, selectionIndex); unitsDone += 1; },
          onFileError: (f) => { reconnecting = false; ingestFileError(f); unitsDone += 1; },
          onSummary: () => { reconnecting = false; completedNormally += 1; onStreamDone(); },
          onError: (m) => {
            reconnecting = false;
            error = snapshot.length > 1 ? `[${pluginId}] ${m}` : m;
            onStreamDone();
          },
          onReconnecting: () => { reconnecting = true; },
        }, sessionId, true);
        aborts.push(closer);
      }
    },

    toggleChip(hash: string, tag: string): void {
      const p = rowOf(hash)?.proposals.find((x) => x.tag === tag);
      if (p) {
        p.vetoed = !p.vetoed;
        acceptedCount += p.vetoed ? -1 : 1;
        markDirty(hash, p.origin, tag, p.vetoed);
      }
    },
    vetoRow(hash: string): void {
      for (const p of rowOf(hash)?.proposals ?? []) {
        if (!p.vetoed) acceptedCount -= 1;
        p.vetoed = true;
        markDirty(hash, p.origin, p.tag, true);
      }
    },
    restoreRow(hash: string): void {
      for (const p of rowOf(hash)?.proposals ?? []) {
        if (p.vetoed) acceptedCount += 1;
        p.vetoed = false;
        markDirty(hash, p.origin, p.tag, false);
      }
    },
    /** Immediately flush any pending curation changes to the daemon. Call on
     *  blur or before apply. No-op in in-memory mode. */
    async flushCuration(): Promise<void> {
      return flushCuration();
    },

    /** Build the curated map grouped by origin plugin and write each group.
     *  On full success marks applied and returns the summed summary; the caller
     *  settles the tab. On partial success sets applied and returns summed
     *  summary for the banner while also setting error for the failed plugin(s).
     *  On total failure, routes the error into `store.error` and returns null —
     *  callers read `store.error` rather than catching. */
    async apply(): Promise<TagSessionApplySummary | null> {
      if (!canApply) return null;
      // Latch synchronously so a second click (canApply reads !busy) is rejected
      // before it can issue a duplicate write.
      busy = true;
      // Reset the write-progress counters; busyTotal is filled in once the
      // per-plugin groups are known below (0 until then, so the CTA shows a
      // bare "Applying…" during the pre-request walk rather than a stale count).
      busyTotal = 0;
      busyDone = 0;
      // Clear any stale error from a prior failed write, so a successful retry
      // doesn't leave the old error bar showing above the applied confirmation.
      error = null;
      // Flush pending curation changes before applying so the daemon has the
      // latest veto state (§7.3 "flush on apply"). Only await when there is
      // actually something to send — the no-op early-return in an async
      // function still yields a microtask tick, which breaks re-entrancy
      // timing in tests and is wasteful in the in-memory path.
      if (sessionId !== null && pendingCuration.size > 0 && deps.syncCuration) {
        await flushCuration();
      }

      // Group accepted proposals by origin plugin. This walk touches every row
      // and is immediately followed by a ~MB JSON.stringify inside deps.apply,
      // so over a large session it is the last synchronous main-thread burst
      // that can freeze the tab at 90k files — the symmetric twin of run()'s
      // chunked prologue (§9.5) and hydrate() (§9.6). Chunk it above
      // RESET_YIELD_MIN with a macrotask yield so the "Applying…" CTA paints
      // before the walk and the walk never monopolises the thread in one burst;
      // small sessions stay fully synchronous. busy is already latched, so the
      // yields cannot let a second apply() slip through (canApply reads !busy).
      const groups = new Map<string, TagSessionApplyFile[]>();
      const largeApply = rows.length > RESET_YIELD_MIN;
      // Paint the "Applying…" state before the heavy walk begins.
      if (largeApply) await yieldToPaint();
      for (let i = 0; i < rows.length; i += RESET_CHUNK) {
        const end = Math.min(rows.length, i + RESET_CHUNK);
        for (let j = i; j < end; j++) {
          const row = rows[j];
          const byPlugin = new Map<string, string[]>();
          for (const p of row.proposals) {
            if (p.vetoed) continue;
            if (!byPlugin.has(p.origin)) byPlugin.set(p.origin, []);
            byPlugin.get(p.origin)!.push(p.tag);
          }
          // A urls/notes-only file (no accepted tags from its capturer) still
          // needs an entry so its extras apply under the correct origin.
          // CAVEAT (durable sessions): the server's apply-side assembles the tag
          // list from DB proposals, not from this request's tags field. A file
          // with zero accepted tag proposals is absent from the DB accepted set,
          // so the server skips it and the extras are silently dropped. This
          // zero-tags entry is effective only in the stateless path.
          if ((row.urls.length || row.notes.length) && row.capturedFrom && !byPlugin.has(row.capturedFrom)) {
            byPlugin.set(row.capturedFrom, []);
          }
          for (const [pluginId, tags] of byPlugin) {
            if (!groups.has(pluginId)) groups.set(pluginId, []);
            const isCapturer = row.capturedFrom === pluginId;
            groups.get(pluginId)!.push({
              hash: row.hash,
              tags,
              urls: isCapturer ? row.urls : [],
              notes: isCapturer ? row.notes : [],
            });
          }
        }
        if (largeApply && end < rows.length) await yieldToPaint();
      }

      // One apply per plugin, concurrent. busyTotal/busyDone give the CTA a
      // real "N/M files" readout: total is known now (sum of each batch's file
      // count — the same figure the daemon receives in each POST body), done
      // increments as each batch's request settles (success or failure) so a
      // multi-plugin apply shows real progress and the common single-plugin
      // case jumps 0→N when its one request completes.
      const groupEntries = [...groups.entries()];
      busyTotal = groupEntries.reduce((sum, [, files]) => sum + files.length, 0);
      const results = await Promise.allSettled(
        groupEntries.map(([pluginId, files]) =>
          deps.apply(pluginId, files, sessionId)
            .then((summary) => ({ pluginId, files, summary }))
            .finally(() => { busyDone += files.length; }),
        ),
      );

      let totalMappings = 0;
      // Distinct hashes across succeeded plugins, NOT a sum of per-plugin file
      // counts (§4.6). Two plugins writing to the same file (the motivating
      // two-boorus-over-the-same-selection case writes every file from both)
      // must count that file once, else the toast reports 2× the real file count.
      const appliedHashes = new Set<string>();
      let totalSkipped = 0;
      const newLastApplied: Array<{ pluginId: string; files: TagSessionApplyFile[]; urlsUndo: UrlUndoFile[]; notesUndo: NoteUndoFile[] }> = [];
      const newFailedBatches: Array<{ pluginId: string; files: TagSessionApplyFile[] }> = [];
      const failedMessages: string[] = [];
      // Backward compat (§4.8): with exactly one succeeded plugin the returned
      // file count is that plugin's server-reported `files` verbatim (the server
      // is authoritative and may count differently from the payload hashes).
      // Only when >1 plugin succeeds do we fall back to the distinct-hash union.
      let singleServerFiles = 0;

      for (let i = 0; i < results.length; i++) {
        const result = results[i];
        const [pluginId, files] = groupEntries[i];
        if (result.status === 'fulfilled') {
          const { summary } = result.value;
          totalMappings += summary.mappings_applied;
          totalSkipped += summary.skipped;
          singleServerFiles = summary.files;
          // Prefer the server-confirmed inserted set if present; fall back to
          // the sent payload (same fallback rule as the original single-plugin path).
          const appliedFiles =
            summary.inserted && summary.inserted.length > 0 ? summary.inserted : files;
          for (const f of appliedFiles) appliedHashes.add(f.hash);
          newLastApplied.push({
            pluginId, files: appliedFiles,
            urlsUndo: summary.urls_inserted ?? [],
            notesUndo: summary.notes_touched ?? [],
          });
        } else {
          const msg = result.reason instanceof Error
            ? result.reason.message
            : String(result.reason);
          failedMessages.push(msg);
          newFailedBatches.push({ pluginId, files });
        }
      }

      if (newLastApplied.length > 0) {
        applied = true;
        lastApplied = newLastApplied;
        // Track the failed batches only in the partial-failure case so the UI
        // can offer a targeted retry. In the all-failure case canApply stays
        // true and the user can just click Apply again.
        failedBatches = newFailedBatches;
        if (failedMessages.length > 0) {
          error = failedMessages.join('; ');
        }
        busy = false;
        return {
          mappings_applied: totalMappings,
          files: newLastApplied.length === 1 ? singleServerFiles : appliedHashes.size,
          skipped: totalSkipped,
          service_id: 0,
          origin: null,
        };
      } else {
        // All plugins failed — leave failedBatches empty so canApply (still true
        // since applied stays false) lets the user retry via the Apply button.
        applied = false;
        lastApplied = [];
        failedBatches = [];
        error = failedMessages.join('; ');
        busy = false;
        return null;
      }
    },

    /** Undo the last apply: one unapply per entry in lastApplied, processed
     *  sequentially to preserve the same async-boundary depth as the original
     *  single-plugin code (avoids an extra allSettled microtask that would break
     *  backward-compat timing in UI tests). On full success resets
     *  applied/lastApplied and returns summed removals. On partial/full failure
     *  keeps the still-applied entries, sets error, returns null. */
    async undoApply(): Promise<TagSessionUnapplySummary | null> {
      if (!applied || lastApplied.length === 0 || busy || manual.busy) return null;
      // Latch synchronously so a double-click doesn't fire two unapply writes.
      busy = true;
      // Clear any stale error from a prior failed undo so a successful retry
      // doesn't leave the old error bar showing.
      error = null;

      const entries = lastApplied.slice(); // stable snapshot
      // busyTotal/busyDone give the Undo button a real "N/M files" readout.
      // Unlike apply()'s concurrent batches, undo processes entries
      // sequentially, so done grows one real step at a time as each
      // plugin's unapply request completes.
      busyTotal = entries.reduce((sum, e) => sum + e.files.length, 0);
      busyDone = 0;
      let totalRemoved = 0;
      // Distinct hashes across succeeded unapplies (mirror of apply §4.6): two
      // plugins that both wrote a file undo that one file once, so the toast
      // reports the real file count rather than a per-plugin sum.
      const removedHashes = new Set<string>();
      let totalSkipped = 0;
      // Mirror apply's backward-compat rule (§4.8): a single succeeded unapply
      // returns the server's `files` verbatim; only >1 uses the distinct union.
      let singleServerFiles = 0;
      let succeeded = 0;
      const stillApplied: typeof lastApplied = [];
      const failedMessages: string[] = [];

      for (const entry of entries) {
        try {
          const result = await deps.unapply(entry.pluginId, entry.files, sessionId, entry.urlsUndo, entry.notesUndo);
          totalRemoved += result.mappings_removed;
          for (const f of entry.files) removedHashes.add(f.hash);
          totalSkipped += result.skipped;
          singleServerFiles = result.files;
          succeeded += 1;
        } catch (e) {
          stillApplied.push(entry);
          failedMessages.push(e instanceof Error ? e.message : String(e));
        }
        busyDone += entry.files.length;
      }

      if (stillApplied.length === 0) {
        // Full success.
        applied = false;
        lastApplied = [];
        failedBatches = [];
        busy = false;
        return {
          mappings_removed: totalRemoved,
          files: succeeded === 1 ? singleServerFiles : removedHashes.size,
          skipped: totalSkipped,
        };
      } else {
        // Partial or full failure: keep still-applied entries so Undo can be retried.
        lastApplied = stillApplied;
        applied = true; // still some applied
        error = failedMessages.join('; ');
        busy = false;
        return null;
      }
    },

    /** Re-POST only the plugin batches that failed in the most recent apply().
     *  Apply is idempotent server-side (INSERT … ON CONFLICT DO NOTHING), so a
     *  retry after an ambiguous failure is safe.  Merges any newly-succeeded
     *  batches into `lastApplied`; keeps still-failed ones in `failedBatches`.
     *  Returns a summary of what this retry wrote, or null if all batches failed
     *  again (error is set in that case; the caller reads it). */
    async retryFailedApply(): Promise<TagSessionApplySummary | null> {
      if (failedBatches.length === 0 || busy || manual.busy) return null;
      // Latch synchronously so a second click is rejected before the await.
      busy = true;
      // Reset the apply/undo write-progress counters (shared with apply() and
      // undoApply() via `busy`) so a stale count from a prior write can't leak
      // into the Undo button's label — this codepath doesn't render one itself.
      busyTotal = 0;
      busyDone = 0;
      error = null;

      const toRetry = failedBatches.slice(); // stable snapshot
      failedBatches = []; // optimistic clear; re-filled below for persistent failures

      const results = await Promise.allSettled(
        toRetry.map(({ pluginId, files }) =>
          deps.apply(pluginId, files, sessionId).then((summary) => ({ pluginId, files, summary })),
        ),
      );

      let totalMappings = 0;
      const appliedHashes = new Set<string>();
      let totalSkipped = 0;
      const newLastApplied: Array<{ pluginId: string; files: TagSessionApplyFile[]; urlsUndo: UrlUndoFile[]; notesUndo: NoteUndoFile[] }> = [];
      const newFailedBatches: Array<{ pluginId: string; files: TagSessionApplyFile[] }> = [];
      const failedMessages: string[] = [];
      let singleServerFiles = 0;

      for (let i = 0; i < results.length; i++) {
        const result = results[i];
        if (result.status === 'fulfilled') {
          const { pluginId, files, summary } = result.value;
          totalMappings += summary.mappings_applied;
          totalSkipped += summary.skipped;
          singleServerFiles = summary.files;
          const appliedFiles =
            summary.inserted && summary.inserted.length > 0 ? summary.inserted : files;
          for (const f of appliedFiles) appliedHashes.add(f.hash);
          newLastApplied.push({
            pluginId, files: appliedFiles,
            urlsUndo: summary.urls_inserted ?? [],
            notesUndo: summary.notes_touched ?? [],
          });
        } else {
          const msg = result.reason instanceof Error
            ? result.reason.message
            : String(result.reason);
          failedMessages.push(msg);
          newFailedBatches.push(toRetry[i]);
        }
      }

      // Merge succeeded retries into the existing lastApplied so Undo covers all
      // written tags, not just those from the first apply.
      if (newLastApplied.length > 0) {
        lastApplied = [...lastApplied, ...newLastApplied];
      }
      failedBatches = newFailedBatches;

      if (failedMessages.length > 0) {
        error = failedMessages.join('; ');
      }
      busy = false;

      if (newLastApplied.length > 0) {
        return {
          mappings_applied: totalMappings,
          files: newLastApplied.length === 1 ? singleServerFiles : appliedHashes.size,
          skipped: totalSkipped,
          service_id: 0,
          origin: null,
        };
      }
      return null;
    },
  };
}

export type TagSession = ReturnType<typeof createTagSession>;

/** Static plan derived once from a rehydrate response: the (file:plugin) pair
 *  lookup and the effective plugin-id list. Built by [`prepareRehydration`] and
 *  consumed by [`buildRehydratedRow`] so the sync ([`rehydrateTagSession`]) and
 *  chunked-async (`TagSession.hydrate`) paths share one row-building rule. */
interface RehydratePlan {
  pairMap: Map<string, TagSessionGetResp['pairs'][number]>;
  effectivePluginIds: string[];
  applied: boolean;
}

/** Build the (file:plugin) → pair lookup and the effective plugin id list from a
 *  rehydrate response. One O(pairs) pass; the per-file work is in
 *  [`buildRehydratedRow`]. */
function prepareRehydration(resp: TagSessionGetResp): RehydratePlan {
  // Build a lookup of (fileHash:pluginId) → pair.
  const pairMap = new Map<string, TagSessionGetResp['pairs'][number]>();
  for (const pair of resp.pairs) {
    pairMap.set(`${pair.file_hash}:${pair.plugin_id}`, pair);
  }

  // Defense: the session may have been created with plugin_ids=[] (UI sends []
  // on create; the daemon back-fills via add_session_plugin when a stream
  // starts). Union any plugin ids found in the pairs so that rows are built
  // correctly even when the server hasn't yet persisted the plugin list.
  const pluginIdsFromPairs = [...new Set(resp.pairs.map((p) => p.plugin_id))];
  const effectivePluginIds = [
    ...resp.plugin_ids,
    ...pluginIdsFromPairs.filter((pid) => !resp.plugin_ids.includes(pid)),
  ];

  return { pairMap, effectivePluginIds, applied: resp.status === 'applied' };
}

/** Reconstruct one file's status + proposals from the persisted cursor pairs.
 *  Pure over the plan — no reactive state — so it is safe to call in a chunked
 *  loop that yields between chunks (`TagSession.hydrate`). */
function buildRehydratedRow(
  hash: string,
  { pairMap, effectivePluginIds }: RehydratePlan,
): { status: RowStatus; error: string | undefined; proposals: Proposal[] } {
  // Collect all streamed pairs for this file, in plugin-selection order.
  const filePairs = effectivePluginIds
    .map((pid) => pairMap.get(`${hash}:${pid}`))
    .filter((p): p is NonNullable<typeof p> => p !== undefined);

  let status: RowStatus = 'idle';
  let error: string | undefined;
  const proposals: Proposal[] = [];

  if (filePairs.length > 0) {
    const hasError = filePairs.some((p) => p.outcome === 'error');
    const allPluginsDone = effectivePluginIds.every((pid) =>
      pairMap.has(`${hash}:${pid}`),
    );

    if (hasError) {
      status = 'error';
      error = filePairs.find((p) => p.outcome === 'error')?.error_msg ?? 'stream error';
    } else if (allPluginsDone) {
      const allProps = filePairs.flatMap((p) => p.proposals);
      status = allProps.length === 0 ? 'no-results' : 'done';
    } else {
      // Partial cursor: some plugins streamed, some haven't.
      status = 'pending';
    }

    // Build proposals deduped by tag across plugins (earliest-selected wins).
    for (let si = 0; si < effectivePluginIds.length; si++) {
      const pluginId = effectivePluginIds[si];
      const pair = pairMap.get(`${hash}:${pluginId}`);
      if (!pair) continue;
      for (const dto of pair.proposals) {
        const existingIdx = proposals.findIndex((x) => x.tag === dto.tag);
        if (existingIdx >= 0) {
          const ex = proposals[existingIdx];
          if (si < ex.selectionIndex) {
            ex.origin = pluginId;
            ex.selectionIndex = si;
            // Preserve the existing vetoed state from whichever origin was
            // first inserted — the user's curation decision wins over replay.
          }
        } else {
          proposals.push({
            tag: dto.tag,
            origin: pluginId,
            selectionIndex: si,
            vetoed: dto.vetoed,
          });
        }
      }
    }
  }

  return { status, error, proposals };
}

/**
 * Reconstruct a TagSession from a server-side rehydrate response (§9.2),
 * synchronously — all rows built up front. Suitable for tests and small
 * sessions. The interactive resume path uses the two-phase
 * `createTagSession(...).hydrate(resp)` instead so a 90k-file open does not
 * freeze the main thread (§9.6).
 *
 * Builds rows from `TagSessionGetResp.pairs`: each file's status is derived from
 * its (file, plugin) cursor outcomes, and proposals carry their persisted
 * vetoed/applied flags. KnownTags caches are not populated here — they re-fetch
 * lazily on the next run (thumbnails and known-tags are out-of-scope for
 * persistence, §3). The session starts in a non-running state ready for review
 * and/or further streaming.
 *
 * @param resp   - The full rehydrate response from GET /api/tagger/session/{id}.
 * @param files  - FileDto array ordered by resp.file_hashes (hash is the key).
 * @param deps   - Optional dep overrides (for testing).
 */
export function rehydrateTagSession(
  resp: TagSessionGetResp,
  files: FileDto[],
  deps?: TagSessionDeps,
): TagSession {
  const plan = prepareRehydration(resp);
  const initialRows: Row[] = files.map((f): Row => {
    const { status, error, proposals } = buildRehydratedRow(f.hash, plan);
    return { hash: f.hash, status, error, proposals, knownAllCount: 0, urls: [], notes: [], capturedFrom: null };
  });

  return createTagSession(files, deps, {
    sessionId: resp.session_id,
    initialRows,
    initialSelected: plan.effectivePluginIds,
    initialApplied: plan.applied,
  });
}
