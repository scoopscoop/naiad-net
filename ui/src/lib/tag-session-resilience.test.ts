/**
 * M5 tests: tag-session resilience — rehydrate, debounced curation, SSE
 * reconnect, and 404 feature-detect. All tests are DOM-free and use injected
 * deps, following the idiom in tag-session.test.ts (stubStream pattern).
 */
import { describe, expect, it, vi, beforeEach, afterEach } from 'vitest';
import { createTagSession, rehydrateTagSession, RESET_YIELD_MIN, type TagSessionDeps } from './tag-session.svelte';
import type {
  FileDto,
  TagSessionApplyFile,
  TagSessionApplySummary,
  TagSessionGetResp,
  TagSessionUnapplySummary,
  TagSessionVeto,
} from './types';

// ---------------------------------------------------------------------------
// Helpers (follow tag-session.test.ts idiom)
// ---------------------------------------------------------------------------

const file = (h: string): FileDto => ({
  hash: h, name: `${h}.png`, size: 1, path: `/img/${h}.png`,
  imported_at: 0, created_at: null, modified_at: null, mime: null,
});

/** Capture handlers so a test can drive events by hand. */
function stubStream() {
  const calls: { pluginId: string; handlers: any; sessionId: number | null | undefined }[] = [];
  const stream: TagSessionDeps['stream'] = (pluginId, _hashes, handlers, sessionId) => {
    calls.push({ pluginId, handlers, sessionId });
    return () => {};
  };
  return { stream, calls };
}

function baseDeps(over: Partial<TagSessionDeps> = {}): TagSessionDeps {
  return {
    stream: stubStream().stream,
    apply: vi.fn(async (): Promise<TagSessionApplySummary> => ({
      files: 0, mappings_applied: 0, skipped: 0, service_id: 1, origin: null,
    })),
    unapply: vi.fn(async (): Promise<TagSessionUnapplySummary> => ({
      files: 0, mappings_removed: 0, skipped: 0,
    })),
    knownTags: vi.fn(async () => []),
    syncCuration: vi.fn(async () => {}),
    ...over,
  };
}

function buildGetResp(overrides: Partial<TagSessionGetResp> = {}): TagSessionGetResp {
  return {
    session_id: 42,
    file_hashes: ['aaa', 'bbb'],
    plugin_ids: ['plug-a', 'plug-b'],
    status: 'active',
    label: 'tag: 2 files',
    pairs: [
      {
        file_hash: 'aaa',
        plugin_id: 'plug-a',
        outcome: 'done',
        proposals: [
          { tag: 'character:samus', vetoed: false, applied: false },
          { tag: 'blue', vetoed: true, applied: false },
        ],
      },
      {
        file_hash: 'aaa',
        plugin_id: 'plug-b',
        outcome: 'done',
        proposals: [{ tag: 'sci-fi', vetoed: false, applied: true }],
      },
      // bbb: only plug-a streamed; plug-b absent → partial cursor → 'pending'
      {
        file_hash: 'bbb',
        plugin_id: 'plug-a',
        outcome: 'done',
        proposals: [],
      },
    ],
    ...overrides,
  };
}

// ---------------------------------------------------------------------------
// § rehydrateTagSession rebuilds rows/veto/applied from a TagSessionGetResp
// ---------------------------------------------------------------------------

describe('rehydrateTagSession', () => {
  it('creates rows in file_hashes order', () => {
    const resp = buildGetResp();
    const s = rehydrateTagSession(resp, [file('aaa'), file('bbb')], baseDeps());
    expect(s.rows.map((r) => r.hash)).toEqual(['aaa', 'bbb']);
  });

  it('derives status: done when all plugins streamed', () => {
    const resp = buildGetResp();
    const s = rehydrateTagSession(resp, [file('aaa'), file('bbb')], baseDeps());
    // aaa: both plug-a and plug-b streamed → 'done'
    expect(s.rows[0].status).toBe('done');
  });

  it('derives status: pending when only some plugins streamed', () => {
    const resp = buildGetResp();
    const s = rehydrateTagSession(resp, [file('aaa'), file('bbb')], baseDeps());
    // bbb: plug-a done, plug-b absent → partial
    expect(s.rows[1].status).toBe('pending');
  });

  it('derives status: no-results when all plugins done with empty proposals', () => {
    const resp = buildGetResp({
      file_hashes: ['ccc'],
      plugin_ids: ['plug-a'],
      pairs: [{ file_hash: 'ccc', plugin_id: 'plug-a', outcome: 'done', proposals: [] }],
    });
    const s = rehydrateTagSession(resp, [file('ccc')], baseDeps());
    expect(s.rows[0].status).toBe('no-results');
  });

  it('derives status: error when any pair has error outcome', () => {
    const resp = buildGetResp({
      file_hashes: ['ddd'],
      plugin_ids: ['plug-a'],
      pairs: [{
        file_hash: 'ddd', plugin_id: 'plug-a', outcome: 'error',
        error_msg: 'lookup failed', proposals: [],
      }],
    });
    const s = rehydrateTagSession(resp, [file('ddd')], baseDeps());
    expect(s.rows[0].status).toBe('error');
    expect(s.rows[0].error).toBe('lookup failed');
  });

  it('preserves vetoed flag from DTO proposals', () => {
    const resp = buildGetResp();
    const s = rehydrateTagSession(resp, [file('aaa'), file('bbb')], baseDeps());
    const blue = s.rows[0].proposals.find((p) => p.tag === 'blue');
    expect(blue?.vetoed).toBe(true);
    const samus = s.rows[0].proposals.find((p) => p.tag === 'character:samus');
    expect(samus?.vetoed).toBe(false);
  });

  it('sets sessionId from resp.session_id', () => {
    const resp = buildGetResp();
    const s = rehydrateTagSession(resp, [file('aaa'), file('bbb')], baseDeps());
    expect(s.sessionId).toBe(42);
  });

  it('pre-selects plugin_ids from resp', () => {
    const resp = buildGetResp();
    const s = rehydrateTagSession(resp, [file('aaa'), file('bbb')], baseDeps());
    expect(s.selected).toEqual(['plug-a', 'plug-b']);
  });

  it('deduplicates proposals across plugins — earliest-selected origin wins', () => {
    // Both plug-a (si=0) and plug-b (si=1) propose 'shared'; plug-a wins.
    const resp = buildGetResp({
      pairs: [
        {
          file_hash: 'aaa',
          plugin_id: 'plug-a',
          outcome: 'done',
          proposals: [{ tag: 'shared', vetoed: false, applied: false }],
        },
        {
          file_hash: 'aaa',
          plugin_id: 'plug-b',
          outcome: 'done',
          proposals: [{ tag: 'shared', vetoed: true, applied: false }],
        },
      ],
      file_hashes: ['aaa'],
    });
    const s = rehydrateTagSession(resp, [file('aaa')], baseDeps());
    const shared = s.rows[0].proposals.filter((p) => p.tag === 'shared');
    expect(shared).toHaveLength(1);
    expect(shared[0].origin).toBe('plug-a');
  });

  it('sets applied=true when resp.status is "applied"', () => {
    const resp = buildGetResp({ status: 'applied' });
    const s = rehydrateTagSession(resp, [file('aaa'), file('bbb')], baseDeps());
    expect(s.applied).toBe(true);
  });

  it('applied=false when resp.status is "active"', () => {
    const resp = buildGetResp({ status: 'active' });
    const s = rehydrateTagSession(resp, [file('aaa'), file('bbb')], baseDeps());
    expect(s.applied).toBe(false);
  });

  // Regression: plugin_ids=[] (created before a stream runs) — pairs carry
  // real plugin ids that must be used to rebuild rows.
  it('unions plugin ids from pairs when resp.plugin_ids is empty (create-before-stream regression)', () => {
    const resp: TagSessionGetResp = {
      session_id: 99,
      file_hashes: ['aaa'],
      plugin_ids: [], // empty — UI created session before stream ran
      status: 'active',
      label: 'tag: 1 file',
      pairs: [
        {
          file_hash: 'aaa',
          plugin_id: 'e621',
          outcome: 'done',
          proposals: [{ tag: 'solo', vetoed: false, applied: false }],
        },
      ],
    };
    const s = rehydrateTagSession(resp, [file('aaa')], baseDeps());
    // Rows must be built using pairs' plugin id, not the empty resp.plugin_ids.
    expect(s.rows[0].status).toBe('done');
    expect(s.rows[0].proposals).toHaveLength(1);
    expect(s.rows[0].proposals[0].tag).toBe('solo');
    // The plugin must appear in selected so a re-run picks it up.
    expect(s.selected).toContain('e621');
  });
});

// ---------------------------------------------------------------------------
// § Two-phase chunked hydrate() — the resume-path counterpart to the run()
//   prologue fix (§9.6). Building all rows synchronously (the sync
//   rehydrateTagSession) froze the main thread on a 90k-file resume; hydrate()
//   fills an empty session's rows in yielding chunks with an "N/M files"
//   progress phase, so the tab opens instantly and never looks hung.
// ---------------------------------------------------------------------------

describe('two-phase hydrate()', () => {
  it('fills rows equivalently to the synchronous rehydrate path', async () => {
    const resp = buildGetResp();
    const files = [file('aaa'), file('bbb')];
    const sync = rehydrateTagSession(resp, files, baseDeps());

    const s = createTagSession(files, baseDeps(), { sessionId: resp.session_id });
    await s.hydrate(resp);

    expect(s.rows.map((r) => r.hash)).toEqual(sync.rows.map((r) => r.hash));
    expect(s.rows.map((r) => r.status)).toEqual(sync.rows.map((r) => r.status));
    expect(s.rows[0].proposals.map((p) => [p.tag, p.origin, p.vetoed]))
      .toEqual(sync.rows[0].proposals.map((p) => [p.tag, p.origin, p.vetoed]));
    expect(s.selected).toEqual(sync.selected);
    expect(s.sessionId).toBe(42);
    // acceptedCount seeded incrementally must match the sync seed loop
    // (aaa: character:samus + sci-fi non-vetoed = 2; blue vetoed excluded).
    expect(s.acceptedCount).toBe(sync.acceptedCount);
    expect(s.acceptedCount).toBe(2);
  });

  it('sets applied=true when resp.status is "applied"', async () => {
    const s = createTagSession([file('aaa'), file('bbb')], baseDeps(), { sessionId: 42 });
    await s.hydrate(buildGetResp({ status: 'applied' }));
    expect(s.applied).toBe(true);
  });

  /** A large session (> RESET_YIELD_MIN) exercises the yielding fill path. */
  const bigFiles = () => Array.from({ length: RESET_YIELD_MIN + 1 }, (_, i) => file(`h${i}`));
  /** A done-with-one-proposal pair per file, so every filled row is 'done'. */
  const bigResp = (files: FileDto[], over: Partial<TagSessionGetResp> = {}) =>
    buildGetResp({
      session_id: 7,
      file_hashes: files.map((f) => f.hash),
      plugin_ids: ['plug-a'],
      status: 'active',
      pairs: files.map((f) => ({
        file_hash: f.hash, plugin_id: 'plug-a', outcome: 'done' as const,
        proposals: [{ tag: 'x', vetoed: false, applied: false }],
      })),
      ...over,
    });

  it('surfaces hydrating + prepTotal synchronously and clears it when done', async () => {
    const files = bigFiles();
    const s = createTagSession(files, baseDeps(), { sessionId: 7 });
    const p = s.hydrate(bigResp(files));
    // hydrating/prepTotal are set synchronously in the same tick as the call —
    // before the loop yields — so the header can paint the resume progress.
    expect(s.hydrating).toBe(true);
    expect(s.prepTotal).toBe(files.length);
    await p;
    expect(s.hydrating).toBe(false);
    expect(s.prepDone).toBe(files.length);
  });

  it('yields mid-fill so not every row is hydrated in the first tick', async () => {
    const files = bigFiles();
    const s = createTagSession(files, baseDeps(), { sessionId: 7 });
    const p = s.hydrate(bigResp(files));
    // First chunk fills synchronously; the loop then awaits a macrotask, so the
    // tail rows are still idle when control returns here.
    const filledNow = s.rows.filter((r) => r.status === 'done').length;
    expect(filledNow).toBeGreaterThan(0);
    expect(filledNow).toBeLessThan(files.length);
    await p;
    expect(s.rows.every((r) => r.status === 'done')).toBe(true);
    expect(s.prepDone).toBe(files.length);
  });

  it('blocks canApply while hydrating, then allows it once filled', async () => {
    const files = bigFiles();
    const s = createTagSession(files, baseDeps(), { sessionId: 7 });
    const p = s.hydrate(bigResp(files));
    expect(s.hydrating).toBe(true);
    expect(s.canApply).toBe(false); // not reviewable until fully hydrated
    await p;
    expect(s.hydrating).toBe(false);
    expect(s.acceptedCount).toBe(files.length);
    expect(s.canApply).toBe(true);
  });

  it('run() is a no-op while hydrating (no stream opens)', async () => {
    const files = bigFiles();
    const st = stubStream();
    const s = createTagSession(files, baseDeps({ stream: st.stream }), { sessionId: 7 });
    const p = s.hydrate(bigResp(files));
    await s.run(); // must bail immediately because hydrating is true
    expect(st.calls).toHaveLength(0);
    await p;
  });

  it('apply() yields before the group-building walk on a large session', async () => {
    const files = bigFiles();
    const applySpy = vi.fn(async (): Promise<TagSessionApplySummary> => ({
      files: files.length, mappings_applied: files.length, skipped: 0, service_id: 1, origin: null,
    }));
    const s = createTagSession(files, baseDeps({ apply: applySpy }), { sessionId: 7 });
    await s.hydrate(bigResp(files)); // every row 'done' with one accepted proposal
    expect(s.canApply).toBe(true);

    const p = s.apply();
    // The group-building walk is preceded by a macrotask yield so the
    // "Applying…" CTA can paint before the tab-freezing burst — the apply dep
    // must therefore NOT have fired yet in this synchronous turn, while busy is
    // already latched to reject a second click.
    expect(s.busy).toBe(true);
    expect(applySpy).not.toHaveBeenCalled();

    await p;
    // After the chunked walk completes, every file (including the tail rows past
    // the first RESET_CHUNK) is sent in exactly one apply call.
    expect(applySpy).toHaveBeenCalledTimes(1);
    const sentFiles = (applySpy.mock.calls[0] as unknown as [string, TagSessionApplyFile[]])[1];
    expect(sentFiles).toHaveLength(files.length);
    expect(new Set(sentFiles.map((f) => f.hash)).size).toBe(files.length);
  });
});

// ---------------------------------------------------------------------------
// § debounce batches veto changes and flushes on blur (§7.3)
// ---------------------------------------------------------------------------

describe('debounced curation flush', () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  /** Run the session with a stub stream, fire one result to populate proposals,
   *  and return a session with 'foo' and 'bar' proposals ready for curation. */
  async function sessionWithProposals(sidOpt?: number | null) {
    const st = stubStream();
    const sync = vi.fn(async () => {});
    const sid = sidOpt === undefined ? 10 : sidOpt;
    const d = baseDeps({ stream: st.stream, syncCuration: sync });
    const s = createTagSession([file('a')], d, { sessionId: sid });
    s.setMethod('plug-x');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['foo', 'bar'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    return { s, sync, st };
  }

  it('multiple toggles within 300ms fire exactly one syncCuration call', async () => {
    const { s, sync } = await sessionWithProposals();
    s.toggleChip('a', 'foo');
    s.toggleChip('a', 'bar');
    expect(sync).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(350);
    expect(sync).toHaveBeenCalledTimes(1);
    const [sid, changes] = sync.mock.calls[0] as unknown as [number, TagSessionVeto[]];
    expect(sid).toBe(10);
    expect(changes).toHaveLength(2);
    expect(changes.find((c) => c.tag === 'foo')?.vetoed).toBe(true);
    expect(changes.find((c) => c.tag === 'bar')?.vetoed).toBe(true);
  });

  it('each toggle resets the 300ms window (debounce, not throttle)', async () => {
    const { s, sync } = await sessionWithProposals();
    s.toggleChip('a', 'foo');
    await vi.advanceTimersByTimeAsync(200);
    // Second toggle resets window.
    s.toggleChip('a', 'bar');
    await vi.advanceTimersByTimeAsync(200);
    // Only 200ms since the last toggle — not fired yet.
    expect(sync).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(150);
    expect(sync).toHaveBeenCalledTimes(1);
  });

  it('flushCuration() flushes immediately (blur / apply path)', async () => {
    const { s, sync } = await sessionWithProposals();
    s.toggleChip('a', 'foo');
    await s.flushCuration();
    expect(sync).toHaveBeenCalledTimes(1);
    expect((sync.mock.calls[0] as unknown as [number, ...unknown[]])[0]).toBe(10);
  });

  it('does not sync when sessionId is null (in-memory mode)', async () => {
    const { s, sync } = await sessionWithProposals(null);
    s.toggleChip('a', 'foo');
    await vi.advanceTimersByTimeAsync(500);
    expect(sync).not.toHaveBeenCalled();
  });

  it('retains pending changes on sync failure for retry on next flush', async () => {
    let attempt = 0;
    const sync = vi.fn(async () => {
      attempt++;
      if (attempt === 1) throw new Error('transient');
    });
    const st = stubStream();
    const d = baseDeps({ stream: st.stream, syncCuration: sync });
    const s = createTagSession([file('a')], d, { sessionId: 3 });
    s.setMethod('plug-x');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['w'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    s.toggleChip('a', 'w');
    // First flush fails.
    await vi.advanceTimersByTimeAsync(350);
    expect(sync).toHaveBeenCalledTimes(1);

    // Second flush retries the same pending change.
    await s.flushCuration();
    expect(sync).toHaveBeenCalledTimes(2);
    const [, changes2] = sync.mock.calls[1] as unknown as [number, TagSessionVeto[]];
    expect(changes2).toHaveLength(1);
    expect(changes2[0].tag).toBe('w');
  });
});

// ---------------------------------------------------------------------------
// § SSE reconnect resumes after simulated body end (§9.4)
// ---------------------------------------------------------------------------

describe('SSE reconnect (§9.4)', () => {
  it('onReconnecting sets reconnecting=true; next event clears it', async () => {
    const st = stubStream();
    const d = baseDeps({ stream: st.stream });
    const s = createTagSession([file('a')], d, { sessionId: 1 });
    s.setMethod('plug');
    await s.run();

    expect(s.reconnecting).toBe(false);
    st.calls[0].handlers.onReconnecting?.();
    expect(s.reconnecting).toBe(true);

    // Next result from the reconnected stream clears the flag.
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['foo'], index: 1, total: 1 });
    expect(s.reconnecting).toBe(false);
  });

  it('onReconnecting clears on onSummary too', async () => {
    const st = stubStream();
    const d = baseDeps({ stream: st.stream });
    const s = createTagSession([file('a')], d, { sessionId: 2 });
    s.setMethod('plug');
    await s.run();

    st.calls[0].handlers.onReconnecting?.();
    expect(s.reconnecting).toBe(true);
    st.calls[0].handlers.onSummary({ files: 1, results: 0, no_results: 1, errors: 0 });
    expect(s.reconnecting).toBe(false);
  });

  it('sessionId is forwarded to the stream call', async () => {
    const st = stubStream();
    const d = baseDeps({ stream: st.stream });
    const s = createTagSession([file('a')], d, { sessionId: 77 });
    s.setMethod('plug');
    await s.run();
    expect(st.calls[0].sessionId).toBe(77);
  });

  it('cancel() clears reconnecting flag', async () => {
    const st = stubStream();
    const d = baseDeps({ stream: st.stream });
    const s = createTagSession([file('a')], d, { sessionId: 2 });
    s.setMethod('plug');
    await s.run();

    st.calls[0].handlers.onReconnecting?.();
    expect(s.reconnecting).toBe(true);
    s.cancel();
    expect(s.reconnecting).toBe(false);
  });
});

// ---------------------------------------------------------------------------
// § in-memory fallback / feature-detect path (§11)
// ---------------------------------------------------------------------------

describe('in-memory fallback (§11)', () => {
  beforeEach(() => { vi.useFakeTimers(); });
  afterEach(() => { vi.useRealTimers(); });

  it('sessionId is null by default (no opts)', () => {
    const s = createTagSession([file('a')], baseDeps());
    expect(s.sessionId).toBeNull();
  });

  it('syncCuration is never called when sessionId stays null', async () => {
    const sync = vi.fn(async () => {});
    const st = stubStream();
    const d = baseDeps({ stream: st.stream, syncCuration: sync });
    const s = createTagSession([file('a')], d); // no sessionId → null
    s.setMethod('plug');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['q'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    s.toggleChip('a', 'q');
    await vi.advanceTimersByTimeAsync(500);
    expect(sync).not.toHaveBeenCalled();
  });

  it('setSessionId() upgrades to durable mode for subsequent curation', async () => {
    const sync = vi.fn(async () => {});
    const st = stubStream();
    const d = baseDeps({ stream: st.stream, syncCuration: sync });
    const s = createTagSession([file('a')], d); // starts in-memory
    s.setMethod('plug');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['r'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    // Simulate async POST create resolving with a session id.
    s.setSessionId(99);
    expect(s.sessionId).toBe(99);

    s.toggleChip('a', 'r');
    await vi.advanceTimersByTimeAsync(350);
    expect(sync).toHaveBeenCalledTimes(1);
    expect((sync.mock.calls[0] as unknown as [number, ...unknown[]])[0]).toBe(99);
  });
});

// ---------------------------------------------------------------------------
// §9.22 — errored-only retry
// ---------------------------------------------------------------------------

/** Stream stub that also records the passed hash subset and the durable-mode
 *  `sendHashes` flag, so the retry path can be asserted precisely. */
function retryStub() {
  const calls: {
    pluginId: string;
    hashes: string[];
    handlers: any;
    sessionId: number | null | undefined;
    sendHashes: boolean | undefined;
  }[] = [];
  const stream: TagSessionDeps['stream'] = (pluginId, hashes, handlers, sessionId, sendHashes) => {
    calls.push({ pluginId, hashes: [...hashes], handlers, sessionId, sendHashes });
    return () => {};
  };
  return { stream, calls };
}

/** Run a session over three files where 'b' and 'c' error and 'a' succeeds. */
async function runWithTwoErrors(st: ReturnType<typeof retryStub>, sessionId?: number) {
  const known = vi.fn(async () => []);
  const kb = vi.fn(async (hs: string[]) => Object.fromEntries(hs.map((h) => [h, []])));
  const s = createTagSession(
    [file('a'), file('b'), file('c')],
    baseDeps({ stream: st.stream, knownTags: known, knownTagsBatch: kb }),
    sessionId != null ? { sessionId } : {},
  );
  s.setMethod('plug');
  await s.run();
  const h = st.calls[0].handlers;
  h.onResult({ hash: 'a', tags: ['x'], index: 1, total: 3 });
  h.onFileError({ hash: 'b', message: 'tagger offline', index: 2, total: 3 });
  h.onFileError({ hash: 'c', message: 'tagger offline', index: 3, total: 3 });
  h.onSummary({ files: 3, results: 1, no_results: 0, errors: 2 });
  return { s, kb };
}

describe('retryErrored (§9.22)', () => {
  it('streams only the errored hashes, leaving resolved rows untouched', async () => {
    const st = retryStub();
    const { s } = await runWithTwoErrors(st, 42);
    expect(s.running).toBe(false);
    expect(s.runTally.errored).toBe(2);
    expect(s.canRetryErrored).toBe(true);

    await s.retryErrored();
    // Second stream call carries only the errored subset, in row order.
    const retry = st.calls[1];
    expect(retry.hashes).toEqual(['b', 'c']);
    expect(retry.sessionId).toBe(42);
    expect(retry.sendHashes).toBe(true);
    // Errored rows flipped back to pending; the successful row is unchanged.
    expect(s.rows.find((r) => r.hash === 'a')!.status).toBe('done');
    expect(s.rows.find((r) => r.hash === 'b')!.status).toBe('pending');
    expect(s.runTally.errored).toBe(0);
    expect(s.running).toBe(true);
  });

  it('resolves the retried rows and updates the tally', async () => {
    const st = retryStub();
    const { s } = await runWithTwoErrors(st, 42);
    await s.retryErrored();
    const h2 = st.calls[1].handlers;
    h2.onResult({ hash: 'b', tags: ['y'], index: 1, total: 2 });
    h2.onFileError({ hash: 'c', message: 'still offline', index: 2, total: 2 });
    h2.onSummary({ files: 2, results: 1, no_results: 0, errors: 1 });

    expect(s.running).toBe(false);
    expect(s.rows.find((r) => r.hash === 'b')!.status).toBe('done');
    expect(s.rows.find((r) => r.hash === 'c')!.status).toBe('error');
    expect(s.runTally.withTags).toBe(2); // 'a' + 'b'
    expect(s.runTally.errored).toBe(1); // 'c' still failing
    expect(s.canRetryErrored).toBe(true); // can retry the remaining failure
  });

  it('reuses the known-tags cache from the prior run (no re-fetch on retry)', async () => {
    const st = retryStub();
    const { s, kb } = await runWithTwoErrors(st, 42);
    kb.mockClear();
    await s.retryErrored();
    // The errored files were cached by run(); a post-run retry issues no fetch.
    expect(kb).not.toHaveBeenCalled();
  });

  it('restricts to a passed hash subset (per-cause retry), leaving other errors alone', async () => {
    const st = retryStub();
    const { s } = await runWithTwoErrors(st, 42);
    // Retry only 'b'; 'c' stays errored and untouched.
    await s.retryErrored(['b']);
    const retry = st.calls[1];
    expect(retry.hashes).toEqual(['b']);
    expect(retry.sendHashes).toBe(true);
    expect(s.rows.find((r) => r.hash === 'b')!.status).toBe('pending');
    expect(s.rows.find((r) => r.hash === 'c')!.status).toBe('error');
    expect(s.runTally.errored).toBe(1); // 'c' still counted as errored
  });

  it('intersects the subset with errored rows (ignores non-errored hashes)', async () => {
    const st = retryStub();
    const { s } = await runWithTwoErrors(st, 42);
    // 'a' succeeded; passing it in must not stream it, only 'b' is retried.
    await s.retryErrored(['a', 'b']);
    expect(st.calls[1].hashes).toEqual(['b']);
    expect(s.rows.find((r) => r.hash === 'a')!.status).toBe('done');
  });

  it('is a no-op when the subset matches no errored row', async () => {
    const st = retryStub();
    const { s } = await runWithTwoErrors(st, 42);
    await s.retryErrored(['a']); // 'a' is done, not errored
    expect(st.calls.length).toBe(1); // no second stream opened
    expect(s.running).toBe(false);
  });

  it('is a no-op when nothing errored', async () => {
    const st = retryStub();
    const s = createTagSession([file('a')], baseDeps({ stream: st.stream }), { sessionId: 1 });
    s.setMethod('plug');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['x'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    expect(s.canRetryErrored).toBe(false);
    await s.retryErrored();
    expect(st.calls.length).toBe(1); // no second stream opened
  });
});
