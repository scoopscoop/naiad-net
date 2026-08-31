import { describe, expect, it, vi } from 'vitest';
import { createTagSession, KNOWN_TAGS_CHUNK, RESET_YIELD_MIN, type TagSessionDeps } from './tag-session.svelte';
import type { FileDto, TagSessionApplyFile, TagSessionApplySummary, TagSessionUnapplySummary } from './types';

const file = (h: string): FileDto => ({
  hash: h, name: `${h}.png`, size: 1, path: `C:/img/${h}.png`,
  imported_at: 0, created_at: null, modified_at: null, mime: null,
});

/** A stream stub that captures the handlers so a test can drive events by hand.
 *  Returns the abort closer the store will call on cancel. */
function stubStream() {
  const calls: { pluginId: string; handlers: any; aborted: boolean }[] = [];
  const stream: TagSessionDeps['stream'] = (pluginId, _hashes, handlers) => {
    const rec = { pluginId, handlers, aborted: false };
    calls.push(rec);
    return () => { rec.aborted = true; };
  };
  return { stream, calls };
}

function deps(over: Partial<TagSessionDeps> = {}): TagSessionDeps {
  return {
    stream: stubStream().stream,
    apply: vi.fn(async () => ({ files: 0, mappings_applied: 0, skipped: 0, service_id: 1, origin: 'hydrus' } as TagSessionApplySummary)),
    unapply: vi.fn(async () => ({ files: 0, mappings_removed: 0, skipped: 0 } as TagSessionUnapplySummary)),
    knownTags: vi.fn(async () => []),
    ...over,
  };
}

// ---------------------------------------------------------------------------
// Backward-compat single-method tests (must keep passing unchanged)
// ---------------------------------------------------------------------------

describe('createTagSession', () => {
  it('one row per file, in order', () => {
    const s = createTagSession([file('a'), file('b')], deps());
    expect(s.rows.map((r) => r.hash)).toEqual(['a', 'b']);
    expect(s.rows.every((r) => r.status === 'pending' || r.status === 'idle')).toBe(true);
  });

  it('folds results, dedups known tags, sets no-results / +0 new', async () => {
    const st = stubStream();
    const known = vi.fn(async (h: string) => (h === 'a' ? ['maid'] : []));
    const s = createTagSession([file('a'), file('b')], deps({ stream: st.stream, knownTags: known }));
    s.setMethod('hydrus');
    await s.run();
    const h = st.calls[0].handlers;

    // File 'a': one new + one already-known → 1 proposal, knownAllCount 1.
    h.onResult({ hash: 'a', tags: ['maid', 'character:samus'], index: 1, total: 2 });
    // File 'b': method returned nothing → no-results.
    h.onResult({ hash: 'b', tags: [], index: 2, total: 2 });

    const rowA = s.rows.find((r) => r.hash === 'a')!;
    const rowB = s.rows.find((r) => r.hash === 'b')!;
    expect(rowA.status).toBe('done');
    expect(rowA.proposals.map((p) => p.tag)).toEqual(['character:samus']);
    expect(rowA.knownAllCount).toBe(1);
    expect(rowB.status).toBe('no-results');
    expect(s.acceptedCount).toBe(1);
    expect(s.canApply).toBe(false); // still running until summary
    h.onSummary({ files: 2, results: 1, no_results: 1, errors: 0 });
    expect(s.running).toBe(false);
    expect(s.canApply).toBe(true);
  });

  it('veto toggles drive acceptedCount', async () => {
    const st = stubStream();
    const s = createTagSession([file('a')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid', '1girl'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    expect(s.acceptedCount).toBe(2);
    s.toggleChip('a', 'maid');
    expect(s.acceptedCount).toBe(1);
    s.vetoRow('a');
    expect(s.acceptedCount).toBe(0);
    s.restoreRow('a');
    expect(s.acceptedCount).toBe(2);
  });

  it('tracks the terminal-outcome seen flag across a run (§9.24)', async () => {
    const st = stubStream();
    const s = createTagSession([file('a')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    // A fresh session has nothing to announce.
    expect(s.outcomeSeen).toBe(true);
    await s.run();
    // During a live run the badge is owned by the live progress indicator.
    expect(s.outcomeSeen).toBe(true);
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['x'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    // The run reached its terminal state → announce it.
    expect(s.outcomeSeen).toBe(false);
    expect(s.completed).toBe(true);
    // Viewing the pane (markOutcomeSeen) dismisses the badge.
    s.markOutcomeSeen();
    expect(s.outcomeSeen).toBe(true);
    // A subsequent run resets the flag while it is live and re-announces on finish.
    await s.run();
    expect(s.outcomeSeen).toBe(true);
    st.calls[1].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    expect(s.outcomeSeen).toBe(false);
  });

  it('does not announce a cancelled run on the tab strip (§9.24)', async () => {
    const st = stubStream();
    const s = createTagSession([file('a')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    await s.run();
    s.cancel(); // aborts before any stream summary → no terminal outcome
    expect(s.outcomeSeen).toBe(true);
    expect(s.completed).toBe(false);
  });

  it('file_error sets the row to error with the message', async () => {
    const st = stubStream();
    const s = createTagSession([file('a')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onFileError({ hash: 'a', message: 'hydrus: sha256 unavailable', index: 1, total: 1 });
    const row = s.rows.find((r) => r.hash === 'a')!;
    expect(row.status).toBe('error');
    expect(row.error).toContain('sha256');
  });

  it('re-run merges, preserves veto, keeps shared tag single', async () => {
    const st = stubStream();
    const s = createTagSession([file('a')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid', '1girl'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    s.toggleChip('a', 'maid'); // veto 'maid'

    s.setMethod('wd14');
    await s.run(); // rows reset to pending, second stream opened
    st.calls[1].handlers.onResult({ hash: 'a', tags: ['maid', 'solo'], index: 1, total: 1 });
    st.calls[1].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    const row = s.rows.find((r) => r.hash === 'a')!;
    expect(row.proposals.map((p) => p.tag).sort()).toEqual(['1girl', 'maid', 'solo']);
    expect(row.proposals.find((p) => p.tag === 'maid')!.vetoed).toBe(true); // veto preserved
    expect(s.acceptedCount).toBe(2); // 1girl + solo (maid vetoed)
  });

  it('cancel aborts the stream and reverts pending rows', async () => {
    const st = stubStream();
    const s = createTagSession([file('a'), file('b')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 2 });
    // 'b' still pending; cancel now.
    s.cancel();
    expect(st.calls[0].aborted).toBe(true);
    expect(s.running).toBe(false);
    expect(s.rows.find((r) => r.hash === 'a')!.status).toBe('done'); // keeps proposals
    expect(s.rows.find((r) => r.hash === 'b')!.status).not.toBe('pending'); // reverted
  });

  it('cancel during knownTags fetch prevents stream from opening', async () => {
    const st = stubStream();
    let resolveKnown!: () => void;
    const knownTags = vi.fn(
      () => new Promise<string[]>((resolve) => { resolveKnown = () => resolve([]); }),
    );
    const s = createTagSession([file('a')], deps({ stream: st.stream, knownTags }));
    s.setMethod('hydrus');
    const runPromise = s.run(); // starts but suspends in the knownTags await
    // cancel mid-fetch — increments generation, reverts rows
    s.cancel();
    resolveKnown(); // let the fetch complete; continuation should see gen mismatch
    await runPromise;
    expect(st.calls).toHaveLength(0); // stream was never opened
    expect(s.running).toBe(false);
  });

  it('apply excludes vetoed chips and empty-tag files, sets applied', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async () =>
      ({ files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'hydrus' } as TagSessionApplySummary),
    );
    const s = createTagSession([file('a'), file('b')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid', '1girl'], index: 1, total: 2 });
    st.calls[0].handlers.onResult({ hash: 'b', tags: ['solo'], index: 2, total: 2 });
    st.calls[0].handlers.onSummary({ files: 2, results: 2, no_results: 0, errors: 0 });
    s.toggleChip('a', 'maid'); // veto maid on row a
    s.vetoRow('b');             // veto all on row b → file dropped from payload

    const result = await s.apply();
    expect(result).not.toBeNull();
    // Row 'b' has no accepted tags and must be dropped; 'maid' must be absent.
    expect(applyFn).toHaveBeenCalledWith('hydrus', [expect.objectContaining({ hash: 'a', tags: ['1girl'] })], null);
    expect(s.applied).toBe(true);
    expect(s.canApply).toBe(false);
  });

  it('apply rejection sets store.error, applied stays false, session editable', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async (): Promise<TagSessionApplySummary> => { throw new Error('write failed'); });
    const s = createTagSession([file('a')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    const result = await s.apply();
    expect(result).toBeNull();
    expect(s.error).toContain('write failed');
    expect(s.applied).toBe(false);
    expect(s.canApply).toBe(true); // still editable, user can retry
  });

  it('a successful apply retry clears the stale error from a prior failed apply', async () => {
    const st = stubStream();
    let attempt = 0;
    const applyFn = vi.fn(async (): Promise<TagSessionApplySummary> => {
      attempt += 1;
      if (attempt === 1) throw new Error('write failed');
      return { files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'hydrus' } as TagSessionApplySummary;
    });
    const s = createTagSession([file('a')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    expect(await s.apply()).toBeNull();
    expect(s.error).toContain('write failed');

    const retry = await s.apply();
    expect(retry).not.toBeNull();
    expect(s.error).toBeNull(); // stale error cleared, not left over the success banner
    expect(s.applied).toBe(true);
  });

  it('a successful undo retry clears the stale error from a prior failed undo', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async () =>
      ({ files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'hydrus',
         inserted: [{ hash: 'a', tags: ['1girl'] }] } as TagSessionApplySummary),
    );
    let attempt = 0;
    const unapplyFn = vi.fn(async (): Promise<TagSessionUnapplySummary> => {
      attempt += 1;
      if (attempt === 1) throw new Error('undo failed');
      return { files: 1, mappings_removed: 1, skipped: 0 } as TagSessionUnapplySummary;
    });
    const s = createTagSession([file('a')], deps({ stream: st.stream, apply: applyFn, unapply: unapplyFn }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['1girl'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    await s.apply();

    expect(await s.undoApply()).toBeNull();
    expect(s.error).toContain('undo failed');
    expect(s.applied).toBe(true); // undo failed, still applied so a retry is possible

    const retry = await s.undoApply();
    expect(retry).not.toBeNull();
    expect(s.error).toBeNull(); // stale error cleared on the successful retry
    expect(s.applied).toBe(false);
  });

  it('apply is not re-entrant: a second synchronous call while in flight is rejected', async () => {
    const st = stubStream();
    let release!: (v: TagSessionApplySummary) => void;
    const applyFn = vi.fn(
      () => new Promise<TagSessionApplySummary>((res) => { release = res; }),
    );
    const s = createTagSession([file('a')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['1girl'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    const first = s.apply();       // in flight, busy latched
    expect(s.busy).toBe(true);
    expect(s.canApply).toBe(false);
    const second = await s.apply(); // rejected synchronously, no second write
    expect(second).toBeNull();
    expect(applyFn).toHaveBeenCalledTimes(1);

    release({ files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'hydrus' } as TagSessionApplySummary);
    await first;
    expect(s.busy).toBe(false);
    expect(s.applied).toBe(true);
  });

  it('undoApply is not re-entrant: a second synchronous call while in flight is rejected', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async () =>
      ({ files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'hydrus',
         inserted: [{ hash: 'a', tags: ['1girl'] }] } as TagSessionApplySummary),
    );
    let release!: (v: TagSessionUnapplySummary) => void;
    const unapplyFn = vi.fn(
      () => new Promise<TagSessionUnapplySummary>((res) => { release = res; }),
    );
    const s = createTagSession([file('a')], deps({ stream: st.stream, apply: applyFn, unapply: unapplyFn }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['1girl'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    await s.apply();

    const first = s.undoApply();     // in flight, busy latched
    expect(s.busy).toBe(true);
    expect(s.canUndo).toBe(false);
    const second = await s.undoApply(); // rejected synchronously, no second write
    expect(second).toBeNull();
    expect(unapplyFn).toHaveBeenCalledTimes(1);

    release({ files: 1, mappings_removed: 1, skipped: 0 } as TagSessionUnapplySummary);
    await first;
    expect(s.busy).toBe(false);
    expect(s.applied).toBe(false);
  });

  it('undoApply calls deps.unapply with the retained inserted files, resets applied/canUndo', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async () =>
      ({
        files: 1,
        mappings_applied: 1,
        skipped: 0,
        service_id: 1,
        origin: 'hydrus',
        inserted: [{ hash: 'a', tags: ['1girl'] }],
      } as TagSessionApplySummary),
    );
    const unapplyFn = vi.fn(async () =>
      ({ files: 1, mappings_removed: 1, skipped: 0 } as TagSessionUnapplySummary),
    );
    const s = createTagSession([file('a')], deps({ stream: st.stream, apply: applyFn, unapply: unapplyFn }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['1girl'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    await s.apply();
    expect(s.applied).toBe(true);
    expect(s.canUndo).toBe(true);

    const undoResult = await s.undoApply();
    expect(undoResult).toEqual({ files: 1, mappings_removed: 1, skipped: 0 });
    expect(unapplyFn).toHaveBeenCalledWith('hydrus', [expect.objectContaining({ hash: 'a', tags: ['1girl'] })], null, [], []);
    expect(s.applied).toBe(false);
    expect(s.canUndo).toBe(false);
  });

  it('undoApply failure routes error into store.error and leaves applied true', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async () =>
      ({
        files: 1,
        mappings_applied: 1,
        skipped: 0,
        service_id: 1,
        origin: 'hydrus',
        inserted: [{ hash: 'a', tags: ['1girl'] }],
      } as TagSessionApplySummary),
    );
    const unapplyFn = vi.fn(async (): Promise<TagSessionUnapplySummary> => { throw new Error('undo failed'); });
    const s = createTagSession([file('a')], deps({ stream: st.stream, apply: applyFn, unapply: unapplyFn }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['1girl'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    await s.apply();
    expect(s.applied).toBe(true);

    const undoResult = await s.undoApply();
    expect(undoResult).toBeNull();
    expect(s.error).toContain('undo failed');
    expect(s.applied).toBe(true);
  });

  it('all-known tags produce status done with knownAllCount>0 and no proposals', async () => {
    const st = stubStream();
    const known = vi.fn(async (_h: string) => ['maid', 'solo']);
    const s = createTagSession([file('a')], deps({ stream: st.stream, knownTags: known }));
    s.setMethod('hydrus');
    await s.run();
    // All returned tags are already in the known set.
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid', 'solo'], index: 1, total: 1 });
    const row = s.rows.find((r) => r.hash === 'a')!;
    // Status must be 'done' (not 'no-results') so the UI can show "+0 new".
    expect(row.status).toBe('done');
    expect(row.knownAllCount).toBe(2);
    expect(row.proposals).toHaveLength(0);
  });

  it('empty result tags produce no-results when nothing is known', async () => {
    const st = stubStream();
    const s = createTagSession([file('a')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    await s.run();
    // Method returned no tags at all.
    st.calls[0].handlers.onResult({ hash: 'a', tags: [], index: 1, total: 1 });
    const row = s.rows.find((r) => r.hash === 'a')!;
    expect(row.status).toBe('no-results');
    expect(row.knownAllCount).toBe(0);
  });
});

// ---------------------------------------------------------------------------
// Multi-stream fan-out tests (spec §7 store)
// ---------------------------------------------------------------------------

describe('createTagSession — multi-stream', () => {
  it('two selected methods → deps.stream called twice, once per plugin, both with full hashes', async () => {
    const st = stubStream();
    const s = createTagSession([file('a'), file('b')], deps({ stream: st.stream }));
    s.setMethods(['alpha', 'beta']);
    await s.run();
    expect(st.calls).toHaveLength(2);
    expect(st.calls.map((c) => c.pluginId).sort()).toEqual(['alpha', 'beta']);
    for (const c of st.calls) {
      expect(c.handlers).toBeTruthy();
    }
  });

  it('provenance: each proposal carries the plugin id of the stream that produced it', async () => {
    const st = stubStream();
    const s = createTagSession([file('F')], deps({ stream: st.stream }));
    s.setMethods(['plug-a', 'plug-b']);
    await s.run();
    const callA = st.calls.find((c) => c.pluginId === 'plug-a')!;
    const callB = st.calls.find((c) => c.pluginId === 'plug-b')!;
    callA.handlers.onResult({ hash: 'F', tags: ['tag-from-a'], index: 1, total: 1 });
    callB.handlers.onResult({ hash: 'F', tags: ['tag-from-b'], index: 1, total: 1 });
    const row = s.rows[0];
    expect(row.proposals.find((p) => p.tag === 'tag-from-a')!.origin).toBe('plug-a');
    expect(row.proposals.find((p) => p.tag === 'tag-from-b')!.origin).toBe('plug-b');
  });

  it('dedup: one chip per tag; origin = earliest-selected method regardless of arrival order', async () => {
    // Run this twice: once with 'a' landing first, once with 'b' landing first.
    // The surviving chip must always attribute to 'a' (index 0 < index 1).
    for (const firstCaller of ['a', 'b']) {
      const st = stubStream();
      const s = createTagSession([file('F')], deps({ stream: st.stream }));
      s.setMethods(['a', 'b']); // 'a' is index 0 (earlier)
      await s.run();
      const callA = st.calls.find((c) => c.pluginId === 'a')!;
      const callB = st.calls.find((c) => c.pluginId === 'b')!;
      if (firstCaller === 'a') {
        callA.handlers.onResult({ hash: 'F', tags: ['tag-T'], index: 1, total: 1 });
        callB.handlers.onResult({ hash: 'F', tags: ['tag-T'], index: 1, total: 1 });
      } else {
        callB.handlers.onResult({ hash: 'F', tags: ['tag-T'], index: 1, total: 1 });
        callA.handlers.onResult({ hash: 'F', tags: ['tag-T'], index: 1, total: 1 });
      }
      const row = s.rows[0];
      expect(row.proposals.filter((p) => p.tag === 'tag-T')).toHaveLength(1);
      expect(row.proposals.find((p) => p.tag === 'tag-T')!.origin).toBe('a');
    }
  });

  it('aggregate progress: unitsTotal = files × selected; unitsDone increments per result across both streams', async () => {
    const st = stubStream();
    const s = createTagSession([file('x'), file('y')], deps({ stream: st.stream }));
    s.setMethods(['p1', 'p2']); // 2 files × 2 methods = 4 total
    await s.run();
    expect(s.unitsTotal).toBe(4);
    expect(s.unitsDone).toBe(0);
    const callP1 = st.calls.find((c) => c.pluginId === 'p1')!;
    const callP2 = st.calls.find((c) => c.pluginId === 'p2')!;
    callP1.handlers.onResult({ hash: 'x', tags: [], index: 1, total: 2 });
    expect(s.unitsDone).toBe(1);
    callP2.handlers.onResult({ hash: 'x', tags: [], index: 1, total: 2 });
    expect(s.unitsDone).toBe(2);
    callP1.handlers.onFileError({ hash: 'y', message: 'err', index: 2, total: 2 });
    expect(s.unitsDone).toBe(3);
    callP2.handlers.onFileError({ hash: 'y', message: 'err', index: 2, total: 2 });
    expect(s.unitsDone).toBe(4);
  });

  it('single method: unitsTotal === filesTotal (backward compat)', async () => {
    const st = stubStream();
    const s = createTagSession([file('a'), file('b'), file('c')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    await s.run();
    expect(s.unitsTotal).toBe(3);
    expect(s.unitsDone).toBe(0);
    st.calls[0].handlers.onResult({ hash: 'a', tags: [], index: 1, total: 3 });
    expect(s.unitsDone).toBe(1);
  });

  it('completed latch: stays false until BOTH streams onSummary fire', async () => {
    const st = stubStream();
    const s = createTagSession([file('F')], deps({ stream: st.stream }));
    s.setMethods(['m1', 'm2']);
    await s.run();
    const c1 = st.calls.find((c) => c.pluginId === 'm1')!;
    const c2 = st.calls.find((c) => c.pluginId === 'm2')!;
    c1.handlers.onSummary({ files: 1, results: 0, no_results: 1, errors: 0 });
    expect(s.completed).toBe(false);
    expect(s.running).toBe(true); // second stream still outstanding
    c2.handlers.onSummary({ files: 1, results: 0, no_results: 1, errors: 0 });
    expect(s.completed).toBe(true);
    expect(s.running).toBe(false);
  });

  it('completed stays false when one stream onErrors and the other completes', async () => {
    const st = stubStream();
    const s = createTagSession([file('F')], deps({ stream: st.stream }));
    s.setMethods(['ok', 'bad']);
    await s.run();
    const okCall = st.calls.find((c) => c.pluginId === 'ok')!;
    const badCall = st.calls.find((c) => c.pluginId === 'bad')!;
    okCall.handlers.onSummary({ files: 1, results: 0, no_results: 1, errors: 0 });
    expect(s.running).toBe(true); // bad still outstanding
    badCall.handlers.onError('something failed');
    expect(s.running).toBe(false);
    expect(s.completed).toBe(false); // not all streams completed normally
    expect(s.error).toContain('something failed');
  });

  it('cancel mid-fanout calls BOTH abort closures; running false, completed false, pending reverted', async () => {
    const st = stubStream();
    const s = createTagSession([file('F')], deps({ stream: st.stream }));
    s.setMethods(['m1', 'm2']);
    await s.run();
    expect(s.running).toBe(true);
    s.cancel();
    expect(st.calls.every((c) => c.aborted)).toBe(true);
    expect(s.running).toBe(false);
    expect(s.completed).toBe(false);
    // Pending row reverted
    expect(s.rows[0].status).not.toBe('pending');
  });

  it('apply split: accepted proposals from a and b → deps.apply called twice, each with only its tags; summary summed; lastApplied has two entries', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async (pluginId: string) =>
      ({ files: 1, mappings_applied: pluginId === 'plug-a' ? 2 : 3, skipped: 0,
         service_id: 1, origin: pluginId } as TagSessionApplySummary),
    );
    const s = createTagSession([file('F')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethods(['plug-a', 'plug-b']);
    await s.run();
    const cA = st.calls.find((c) => c.pluginId === 'plug-a')!;
    const cB = st.calls.find((c) => c.pluginId === 'plug-b')!;
    cA.handlers.onResult({ hash: 'F', tags: ['tag-a1', 'tag-a2'], index: 1, total: 1 });
    cB.handlers.onResult({ hash: 'F', tags: ['tag-b1', 'tag-b2', 'tag-b3'], index: 1, total: 1 });
    cA.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    cB.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    const result = await s.apply();
    expect(result).not.toBeNull();
    // Two separate calls, each with only their plugin's tags.
    expect(applyFn).toHaveBeenCalledTimes(2);
    expect(applyFn).toHaveBeenCalledWith('plug-a', [expect.objectContaining({ hash: 'F', tags: ['tag-a1', 'tag-a2'] })], null);
    expect(applyFn).toHaveBeenCalledWith('plug-b', [expect.objectContaining({ hash: 'F', tags: ['tag-b1', 'tag-b2', 'tag-b3'] })], null);
    // Summary counters summed (2 + 3 = 5).
    expect(result!.mappings_applied).toBe(5);
    expect(s.applied).toBe(true);
  });

  it('undo split: undoApply calls deps.unapply twice, one per lastApplied entry; removals summed; applied cleared', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async (pluginId: string) =>
      ({ files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: pluginId,
         inserted: [{ hash: 'F', tags: pluginId === 'pa' ? ['ta'] : ['tb'] }] } as TagSessionApplySummary),
    );
    const unapplyFn = vi.fn(async () => ({ files: 1, mappings_removed: 1, skipped: 0 } as TagSessionUnapplySummary));
    const s = createTagSession([file('F')], deps({ stream: st.stream, apply: applyFn, unapply: unapplyFn }));
    s.setMethods(['pa', 'pb']);
    await s.run();
    const cA = st.calls.find((c) => c.pluginId === 'pa')!;
    const cB = st.calls.find((c) => c.pluginId === 'pb')!;
    cA.handlers.onResult({ hash: 'F', tags: ['ta'], index: 1, total: 1 });
    cB.handlers.onResult({ hash: 'F', tags: ['tb'], index: 1, total: 1 });
    cA.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    cB.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    await s.apply();
    expect(s.applied).toBe(true);

    const undoResult = await s.undoApply();
    expect(undoResult).not.toBeNull();
    expect(unapplyFn).toHaveBeenCalledTimes(2);
    expect(unapplyFn).toHaveBeenCalledWith('pa', [expect.objectContaining({ hash: 'F', tags: ['ta'] })], null, [], []);
    expect(unapplyFn).toHaveBeenCalledWith('pb', [expect.objectContaining({ hash: 'F', tags: ['tb'] })], null, [], []);
    // Removals summed (1 + 1 = 2).
    expect(undoResult!.mappings_removed).toBe(2);
    expect(s.applied).toBe(false);
  });

  it('partial apply failure: one plugin succeeds, one fails → applied true; error names failed plugin; lastApplied holds only succeeded plugin', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async (pluginId: string): Promise<TagSessionApplySummary> => {
      if (pluginId === 'bad') throw new Error('bad plugin failed');
      return { files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'good' };
    });
    const unapplyFn = vi.fn(async () => ({ files: 1, mappings_removed: 1, skipped: 0 } as TagSessionUnapplySummary));
    const s = createTagSession([file('F')], deps({ stream: st.stream, apply: applyFn, unapply: unapplyFn }));
    s.setMethods(['good', 'bad']); // good is index 0, bad is index 1
    await s.run();
    const cGood = st.calls.find((c) => c.pluginId === 'good')!;
    const cBad = st.calls.find((c) => c.pluginId === 'bad')!;
    cGood.handlers.onResult({ hash: 'F', tags: ['tag-good'], index: 1, total: 1 });
    cBad.handlers.onResult({ hash: 'F', tags: ['tag-bad'], index: 1, total: 1 });
    cGood.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    cBad.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    const result = await s.apply();
    expect(result).not.toBeNull(); // at least one succeeded → return summary
    expect(s.applied).toBe(true);
    expect(s.error).toContain('bad plugin failed');

    // Undo calls unapply only for 'good' (the succeeded plugin).
    await s.undoApply();
    expect(unapplyFn).toHaveBeenCalledTimes(1);
    expect(unapplyFn).toHaveBeenCalledWith('good', expect.any(Array), null, [], []);
  });

  it('all-apply failure: both reject → applied false, error set, session editable', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async (): Promise<TagSessionApplySummary> => {
      throw new Error('network error');
    });
    const s = createTagSession([file('F')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethods(['p1', 'p2']);
    await s.run();
    const c1 = st.calls.find((c) => c.pluginId === 'p1')!;
    const c2 = st.calls.find((c) => c.pluginId === 'p2')!;
    c1.handlers.onResult({ hash: 'F', tags: ['t1'], index: 1, total: 1 });
    c2.handlers.onResult({ hash: 'F', tags: ['t2'], index: 1, total: 1 });
    c1.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    c2.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    const result = await s.apply();
    expect(result).toBeNull();
    expect(s.applied).toBe(false);
    expect(s.error).toContain('network error');
    // Session stays editable.
    expect(s.canApply).toBe(true);
  });

  it('apply file count is DISTINCT hashes across plugins, not a per-plugin sum (§4.6 motivating case)', async () => {
    // Two md5-booru plugins over the SAME file, each proposing a distinct tag.
    // Both apply to file 'F'. The summed summary must report 1 file, not 2.
    const st = stubStream();
    const applyFn = vi.fn(async (pluginId: string): Promise<TagSessionApplySummary> =>
      ({ files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: pluginId }),
    );
    const s = createTagSession([file('F')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethods(['plug-a', 'plug-b']);
    await s.run();
    const cA = st.calls.find((c) => c.pluginId === 'plug-a')!;
    const cB = st.calls.find((c) => c.pluginId === 'plug-b')!;
    cA.handlers.onResult({ hash: 'F', tags: ['tag-a'], index: 1, total: 1 });
    cB.handlers.onResult({ hash: 'F', tags: ['tag-b'], index: 1, total: 1 });
    cA.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    cB.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    const result = await s.apply();
    expect(applyFn).toHaveBeenCalledTimes(2);
    expect(result!.mappings_applied).toBe(2); // 1 + 1 mappings summed
    expect(result!.files).toBe(1); // ONE distinct file, not 2
  });

  it('undo file count is DISTINCT hashes across plugins, not a per-plugin sum', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async (pluginId: string): Promise<TagSessionApplySummary> =>
      ({ files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: pluginId,
         inserted: [{ hash: 'F', tags: [pluginId === 'plug-a' ? 'tag-a' : 'tag-b'] }] }),
    );
    const unapplyFn = vi.fn(async () => ({ files: 1, mappings_removed: 1, skipped: 0 } as TagSessionUnapplySummary));
    const s = createTagSession([file('F')], deps({ stream: st.stream, apply: applyFn, unapply: unapplyFn }));
    s.setMethods(['plug-a', 'plug-b']);
    await s.run();
    const cA = st.calls.find((c) => c.pluginId === 'plug-a')!;
    const cB = st.calls.find((c) => c.pluginId === 'plug-b')!;
    cA.handlers.onResult({ hash: 'F', tags: ['tag-a'], index: 1, total: 1 });
    cB.handlers.onResult({ hash: 'F', tags: ['tag-b'], index: 1, total: 1 });
    cA.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    cB.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    await s.apply();
    const undo = await s.undoApply();
    expect(unapplyFn).toHaveBeenCalledTimes(2);
    expect(undo!.mappings_removed).toBe(2); // summed
    expect(undo!.files).toBe(1); // ONE distinct file, not 2
  });

  it('partial UNDO failure: one unapply rejects → applied stays true, failed entry retained, error set', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async (pluginId: string): Promise<TagSessionApplySummary> =>
      ({ files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: pluginId,
         inserted: [{ hash: 'F', tags: [pluginId === 'pa' ? 'ta' : 'tb'] }] }),
    );
    const unapplyFn = vi.fn(async (pluginId: string): Promise<TagSessionUnapplySummary> => {
      if (pluginId === 'pb') throw new Error('unapply pb failed');
      return { files: 1, mappings_removed: 1, skipped: 0 };
    });
    const s = createTagSession([file('F')], deps({ stream: st.stream, apply: applyFn, unapply: unapplyFn }));
    s.setMethods(['pa', 'pb']);
    await s.run();
    const cA = st.calls.find((c) => c.pluginId === 'pa')!;
    const cB = st.calls.find((c) => c.pluginId === 'pb')!;
    cA.handlers.onResult({ hash: 'F', tags: ['ta'], index: 1, total: 1 });
    cB.handlers.onResult({ hash: 'F', tags: ['tb'], index: 1, total: 1 });
    cA.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    cB.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    await s.apply();

    const undo = await s.undoApply();
    expect(undo).toBeNull(); // partial failure returns null
    expect(unapplyFn).toHaveBeenCalledTimes(2);
    expect(s.applied).toBe(true); // 'pb' still applied
    expect(s.error).toContain('unapply pb failed');
    // Only the failed plugin remains for a retry.
    expect(s.canUndo).toBe(true);
    // A retry unapplies just 'pb'.
    unapplyFn.mockResolvedValueOnce({ files: 1, mappings_removed: 1, skipped: 0 });
    const retry = await s.undoApply();
    expect(retry).not.toBeNull();
    expect(unapplyFn).toHaveBeenLastCalledWith('pb', [{ hash: 'F', tags: ['tb'] }], null, [], []);
    expect(s.applied).toBe(false);
  });

  it('setMethod convenience: sets selection to exactly one id, method getter returns it', () => {
    const s = createTagSession([file('a')], deps());
    s.setMethod('hydrus');
    expect(s.selected).toEqual(['hydrus']);
    expect(s.method).toBe('hydrus');
  });

  it('toggleMethod adds then removes, preserving order', () => {
    const s = createTagSession([file('a')], deps());
    s.toggleMethod('hydrus');
    s.toggleMethod('repo');
    expect(s.selected).toEqual(['hydrus', 'repo']);
    s.toggleMethod('hydrus');
    expect(s.selected).toEqual(['repo']);
  });

  it('method getter is null when zero or multiple methods selected', () => {
    const s = createTagSession([file('a')], deps());
    expect(s.method).toBeNull(); // zero
    s.setMethods(['a', 'b']);
    expect(s.method).toBeNull(); // multiple
    s.setMethod('a');
    expect(s.method).toBe('a'); // single
  });

  // ---
  // Review-finding regressions: failedBatches lifecycle (#4) and retryFailedApply
  // summary merge (#5).
  // ---

  it('(e) failedBatches cleared by run() so a re-run starts clean', async () => {
    // Set up a partial apply: one plugin succeeds, one fails → failedBatches non-empty.
    const st = stubStream();
    const applyFn = vi.fn(async (pluginId: string): Promise<TagSessionApplySummary> => {
      if (pluginId === 'bad') throw new Error('bad');
      return { files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'good' };
    });
    const s = createTagSession([file('F')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethods(['good', 'bad']);
    await s.run();
    const cG = st.calls.find((c) => c.pluginId === 'good')!;
    const cB = st.calls.find((c) => c.pluginId === 'bad')!;
    cG.handlers.onResult({ hash: 'F', tags: ['tg'], index: 1, total: 1 });
    cB.handlers.onResult({ hash: 'F', tags: ['tb'], index: 1, total: 1 });
    cG.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    cB.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    await s.apply();
    expect(s.failedBatches).toHaveLength(1); // 'bad' failed

    // A new run must clear failedBatches.
    await s.run();
    expect(s.failedBatches).toHaveLength(0);
  });

  it('(e) failedBatches cleared by fully-successful undoApply()', async () => {
    // partial apply → failedBatches non-empty; then undo the succeeded part → clear.
    const st = stubStream();
    const applyFn = vi.fn(async (pluginId: string): Promise<TagSessionApplySummary> => {
      if (pluginId === 'bad') throw new Error('bad');
      return { files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'good',
               inserted: [{ hash: 'F', tags: ['tg'] }] };
    });
    const unapplyFn = vi.fn(async () => ({ files: 1, mappings_removed: 1, skipped: 0 } as TagSessionUnapplySummary));
    const s = createTagSession([file('F')], deps({ stream: st.stream, apply: applyFn, unapply: unapplyFn }));
    s.setMethods(['good', 'bad']);
    await s.run();
    const cG = st.calls.find((c) => c.pluginId === 'good')!;
    const cB = st.calls.find((c) => c.pluginId === 'bad')!;
    cG.handlers.onResult({ hash: 'F', tags: ['tg'], index: 1, total: 1 });
    cB.handlers.onResult({ hash: 'F', tags: ['tb'], index: 1, total: 1 });
    cG.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    cB.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    await s.apply();
    expect(s.failedBatches).toHaveLength(1);

    // Undo succeeds fully → failedBatches must be cleared.
    const result = await s.undoApply();
    expect(result).not.toBeNull();
    expect(s.applied).toBe(false);
    expect(s.failedBatches).toHaveLength(0);
  });

  it('(f) retryFailedApply on full success: merges into lastApplied and clears failedBatches', async () => {
    const st = stubStream();
    let attempt = 0;
    const applyFn = vi.fn(async (pluginId: string): Promise<TagSessionApplySummary> => {
      if (pluginId === 'bad') {
        attempt += 1;
        if (attempt === 1) throw new Error('transient');
        return { files: 1, mappings_applied: 3, skipped: 0, service_id: 1, origin: 'bad',
                 inserted: [{ hash: 'F', tags: ['tb1', 'tb2', 'tb3'] }] };
      }
      return { files: 1, mappings_applied: 2, skipped: 0, service_id: 1, origin: pluginId,
               inserted: [{ hash: 'F', tags: ['tg1', 'tg2'] }] };
    });
    const s = createTagSession([file('F')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethods(['good', 'bad']);
    await s.run();
    const cG = st.calls.find((c) => c.pluginId === 'good')!;
    const cB = st.calls.find((c) => c.pluginId === 'bad')!;
    cG.handlers.onResult({ hash: 'F', tags: ['tg1', 'tg2'], index: 1, total: 1 });
    cB.handlers.onResult({ hash: 'F', tags: ['tb1', 'tb2', 'tb3'], index: 1, total: 1 });
    cG.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    cB.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });

    // First apply: 'good' succeeds, 'bad' fails.
    const firstResult = await s.apply();
    expect(firstResult).not.toBeNull();
    expect(s.failedBatches).toHaveLength(1);
    expect(s.failedBatches[0].pluginId).toBe('bad');

    // Retry: 'bad' now succeeds.
    const retryResult = await s.retryFailedApply();
    expect(retryResult).not.toBeNull();
    expect(retryResult!.mappings_applied).toBe(3);
    expect(s.failedBatches).toHaveLength(0); // cleared on success
    // lastApplied must include both plugins now (undo covers both).
    expect(s.canUndo).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// Batched known-tags prep (90k-file fix: chunked POSTs instead of 2 GETs/file)
// ---------------------------------------------------------------------------

describe('batched known-tags prep', () => {
  it('uses knownTagsBatch in KNOWN_TAGS_CHUNK-sized sequential chunks and never calls knownTags', async () => {
    const files = Array.from({ length: KNOWN_TAGS_CHUNK + 5 }, (_, i) => file(`h${i}`));
    const st = stubStream();
    const batchCalls: string[][] = [];
    const batch = vi.fn(async (hashes: string[]) => {
      batchCalls.push(hashes);
      return {} as Record<string, string[]>;
    });
    const perHash = vi.fn(async () => []);
    const s = createTagSession(files, deps({ stream: st.stream, knownTags: perHash, knownTagsBatch: batch }));
    s.setMethod('hydrus');
    await s.run();
    expect(perHash).not.toHaveBeenCalled();
    expect(batchCalls).toHaveLength(2);
    expect(batchCalls[0]).toHaveLength(KNOWN_TAGS_CHUNK);
    expect(batchCalls[1]).toHaveLength(5);
    expect(s.preparing).toBe(false);
    expect(s.prepDone).toBe(files.length);
    // The stream still opened normally after prep.
    expect(st.calls).toHaveLength(1);
  });

  it('batch results feed dedup; hashes missing from the map get empty sets', async () => {
    const st = stubStream();
    const batch = vi.fn(async () => ({ a: ['maid'] }) as Record<string, string[]>);
    const s = createTagSession([file('a'), file('b')], deps({ stream: st.stream, knownTagsBatch: batch }));
    s.setMethod('hydrus');
    await s.run();
    const h = st.calls[0].handlers;
    h.onResult({ hash: 'a', tags: ['maid', 'character:samus'], index: 1, total: 2 });
    h.onResult({ hash: 'b', tags: ['maid'], index: 2, total: 2 });
    const rowA = s.rows.find((r) => r.hash === 'a')!;
    const rowB = s.rows.find((r) => r.hash === 'b')!;
    expect(rowA.proposals.map((p) => p.tag)).toEqual(['character:samus']);
    expect(rowA.knownAllCount).toBe(1);
    // 'b' was absent from the batch map → empty known set → tag proposes.
    expect(rowB.proposals.map((p) => p.tag)).toEqual(['maid']);
  });

  it('prep progress advances per chunk and cancel mid-prep opens no stream', async () => {
    const files = Array.from({ length: KNOWN_TAGS_CHUNK * 2 }, (_, i) => file(`h${i}`));
    const st = stubStream();
    let release!: () => void;
    const gate = new Promise<void>((r) => { release = r; });
    let calls = 0;
    const batch = vi.fn(async () => {
      calls += 1;
      if (calls === 2) await gate; // hold the second chunk in flight
      return {} as Record<string, string[]>;
    });
    const s = createTagSession(files, deps({ stream: st.stream, knownTagsBatch: batch }));
    s.setMethod('hydrus');
    const run = s.run();
    // Let the first chunk resolve.
    await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
    expect(s.preparing).toBe(true);
    expect(s.prepDone).toBe(KNOWN_TAGS_CHUNK);
    expect(s.prepTotal).toBe(files.length);
    // Cancel while chunk 2 is in flight.
    s.cancel();
    expect(s.preparing).toBe(false);
    release();
    await run;
    expect(s.running).toBe(false);
    expect(st.calls).toHaveLength(0); // no stream ever opened
  });

  it('a failed batch chunk degrades to empty known sets and the run proceeds', async () => {
    const st = stubStream();
    const batch = vi.fn(async () => { throw new Error('boom'); });
    const s = createTagSession([file('a')], deps({ stream: st.stream, knownTagsBatch: batch }));
    s.setMethod('hydrus');
    await s.run();
    expect(st.calls).toHaveLength(1);
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 1 });
    // Known set empty → the tag proposes rather than being swallowed.
    expect(s.rows[0].proposals.map((p) => p.tag)).toEqual(['maid']);
  });
});

// ---------------------------------------------------------------------------
// Incremental counters (acceptedCount / runTally). These replaced $derived
// full-row scans that re-ran per SSE event — O(files²) over a 90k-file run —
// so every mutation site must keep the counters equal to what a scan would say.
// ---------------------------------------------------------------------------

describe('incremental runTally / acceptedCount', () => {
  /** Ground truth: what the old full-scan derived would have computed. */
  function scanTally(s: ReturnType<typeof createTagSession>) {
    let withTags = 0, noNew = 0, errored = 0;
    for (const r of s.rows) {
      if (r.status === 'error') errored += 1;
      else if (r.status === 'no-results') noNew += 1;
      else if (r.status === 'done') {
        if (r.proposals.length > 0) withTags += 1;
        else noNew += 1;
      }
    }
    return { withTags, noNew, errored, resolved: withTags + noNew + errored };
  }

  it('tracks mixed results, no-results and file errors', async () => {
    const st = stubStream();
    const s = createTagSession([file('a'), file('b'), file('c')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    await s.run();
    expect(s.runTally).toEqual({ withTags: 0, noNew: 0, errored: 0, resolved: 0 });
    const h = st.calls[0].handlers;
    h.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 3 });
    h.onResult({ hash: 'b', tags: [], index: 2, total: 3 });
    h.onFileError({ hash: 'c', message: 'boom', index: 3, total: 3 });
    expect(s.runTally).toEqual({ withTags: 1, noNew: 1, errored: 1, resolved: 3 });
    expect(s.runTally).toEqual(scanTally(s));
    h.onSummary({ files: 3, results: 1, no_results: 1, errors: 1 });
    expect(s.runTally).toEqual(scanTally(s));
  });

  it('a second stream moving a no-results row to done-with-tags shifts categories', async () => {
    const st = stubStream();
    const s = createTagSession([file('a')], deps({ stream: st.stream }));
    s.setMethods(['p1', 'p2']);
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: [], index: 1, total: 1 });
    expect(s.runTally).toEqual({ withTags: 0, noNew: 1, errored: 0, resolved: 1 });
    st.calls[1].handlers.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 1 });
    expect(s.runTally).toEqual({ withTags: 1, noNew: 0, errored: 0, resolved: 1 });
    expect(s.runTally).toEqual(scanTally(s));
  });

  it('re-run zeroes the tally while pending and cancel reverts rows into their prior categories', async () => {
    const st = stubStream();
    const s = createTagSession([file('a'), file('b')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    await s.run();
    let h = st.calls[0].handlers;
    h.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 2 });
    h.onResult({ hash: 'b', tags: [], index: 2, total: 2 });
    h.onSummary({ files: 2, results: 1, no_results: 1, errors: 0 });
    expect(s.runTally.resolved).toBe(2);
    // Re-run: rows go pending, tally must drop to zero.
    await s.run();
    expect(s.runTally).toEqual({ withTags: 0, noNew: 0, errored: 0, resolved: 0 });
    // Cancel: rows revert to prior status; tally counts them again.
    s.cancel();
    expect(s.runTally).toEqual({ withTags: 1, noNew: 1, errored: 0, resolved: 2 });
    expect(s.runTally).toEqual(scanTally(s));
  });

  it('seeds counters from rehydrated initialRows', () => {
    const s = createTagSession(
      [file('a'), file('b'), file('c'), file('d')],
      deps(),
      {
        sessionId: 7,
        initialRows: [
          { hash: 'a', status: 'done', proposals: [
            { tag: 'maid', origin: 'p1', selectionIndex: 0, vetoed: false },
            { tag: '1girl', origin: 'p1', selectionIndex: 0, vetoed: true },
          ], knownAllCount: 0, urls: [], notes: [], capturedFrom: null },
          { hash: 'b', status: 'no-results', proposals: [], knownAllCount: 0, urls: [], notes: [], capturedFrom: null },
          { hash: 'c', status: 'error', proposals: [], knownAllCount: 0, urls: [], notes: [], capturedFrom: null },
          { hash: 'd', status: 'idle', proposals: [], knownAllCount: 0, urls: [], notes: [], capturedFrom: null },
        ],
        initialSelected: ['p1'],
      },
    );
    expect(s.acceptedCount).toBe(1); // vetoed proposal excluded
    expect(s.runTally).toEqual({ withTags: 1, noNew: 1, errored: 1, resolved: 3 });
    expect(s.runTally).toEqual(scanTally(s));
  });

  it('a stream error reverting unresolved rows restores their categories', async () => {
    const st = stubStream();
    const s = createTagSession([file('a'), file('b')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 2 });
    // Hard stream error: 'b' never resolved → reverts to idle (no category);
    // 'a' keeps its done-with-tags standing.
    st.calls[0].handlers.onError('stream died');
    expect(s.runTally).toEqual({ withTags: 1, noNew: 0, errored: 0, resolved: 1 });
    expect(s.runTally).toEqual(scanTally(s));
  });

  it('a duplicate re-propose from a second stream leaves both counters unchanged', async () => {
    const st = stubStream();
    const s = createTagSession([file('a')], deps({ stream: st.stream }));
    s.setMethods(['p1', 'p2']);
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 1 });
    expect(s.acceptedCount).toBe(1);
    st.calls[1].handlers.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 1 });
    expect(s.acceptedCount).toBe(1);
    expect(s.runTally).toEqual({ withTags: 1, noNew: 0, errored: 0, resolved: 1 });
    expect(s.runTally).toEqual(scanTally(s));
  });

  it('a knownAllCount-only result counts as done/noNew', async () => {
    const st = stubStream();
    const s = createTagSession(
      [file('a')],
      deps({ stream: st.stream, knownTags: vi.fn(async () => ['maid']) }),
    );
    s.setMethod('hydrus');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 1 });
    expect(s.rows[0].status).toBe('done');
    expect(s.rows[0].knownAllCount).toBe(1);
    expect(s.acceptedCount).toBe(0);
    expect(s.runTally).toEqual({ withTags: 0, noNew: 1, errored: 0, resolved: 1 });
    expect(s.runTally).toEqual(scanTally(s));
  });

  it('a file error overwriting a done-with-tags row shifts withTags to errored', async () => {
    const st = stubStream();
    const s = createTagSession([file('a')], deps({ stream: st.stream }));
    s.setMethods(['p1', 'p2']);
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 1 });
    expect(s.runTally).toEqual({ withTags: 1, noNew: 0, errored: 0, resolved: 1 });
    st.calls[1].handlers.onFileError({ hash: 'a', message: 'boom', index: 1, total: 1 });
    expect(s.runTally).toEqual({ withTags: 0, noNew: 0, errored: 1, resolved: 1 });
    expect(s.runTally).toEqual(scanTally(s));
  });
});

// ---------------------------------------------------------------------------
// URL/note capture extras (M4, spec 2026-08-30-tagger-session-urls-notes)
// ---------------------------------------------------------------------------

describe('extras capture (M4)', () => {
  it('ingestResult stores urls/notes/capturedFrom when result carries extras', async () => {
    const st = stubStream();
    const s = createTagSession([file('a')], deps({ stream: st.stream }));
    s.setMethod('e621');
    await s.run();
    st.calls[0].handlers.onResult({
      hash: 'a',
      tags: ['character:samus'],
      urls: [{ url: 'https://e621.net/posts/1' }],
      notes: [{ key: 'ocr', body: 'hello' }],
      index: 1,
      total: 1,
    });
    const row = s.rows.find((r) => r.hash === 'a')!;
    expect(row.urls).toEqual([{ url: 'https://e621.net/posts/1' }]);
    expect(row.notes).toEqual([{ key: 'ocr', body: 'hello' }]);
    expect(row.capturedFrom).toBe('e621');
  });

  it('ingestResult leaves arrays empty when result has no extras (back-compat)', async () => {
    const st = stubStream();
    const s = createTagSession([file('a')], deps({ stream: st.stream }));
    s.setMethod('hydrus');
    await s.run();
    // Old-daemon result: no urls/notes fields.
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['maid'], index: 1, total: 1 });
    const row = s.rows.find((r) => r.hash === 'a')!;
    expect(row.urls).toEqual([]);
    expect(row.notes).toEqual([]);
    expect(row.capturedFrom).toBeNull();
  });

  it('apply() attaches captured extras to the single capturer plugin file', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async (): Promise<TagSessionApplySummary> => ({
      files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'e621',
    }));
    const s = createTagSession([file('a')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethod('e621');
    await s.run();
    st.calls[0].handlers.onResult({
      hash: 'a', tags: ['character:samus'],
      urls: [{ url: 'https://e621.net/posts/1' }],
      notes: [{ key: 'ocr', body: 'hi' }],
      index: 1, total: 1,
    });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    await s.apply();
    expect(applyFn).toHaveBeenCalledOnce();
    const sentFiles = (applyFn.mock.calls[0] as unknown as [string, TagSessionApplyFile[]])[1];
    const sentFile = sentFiles[0];
    expect(sentFile.hash).toBe('a');
    expect(sentFile.urls).toEqual([{ url: 'https://e621.net/posts/1' }]);
    expect(sentFile.notes).toEqual([{ key: 'ocr', body: 'hi' }]);
  });

  it('apply() sends extras only on the capturer plugin file, not on other plugins sharing the same file', async () => {
    // Two plugins: 'plug-a' captures extras, 'plug-b' does not.
    // Both propose accepted tags for the same file.
    const st = stubStream();
    const applyFn = vi.fn(async (pluginId: string): Promise<TagSessionApplySummary> => ({
      files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: pluginId,
    }));
    const s = createTagSession([file('F')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethods(['plug-a', 'plug-b']);
    await s.run();
    const cA = st.calls.find((c) => c.pluginId === 'plug-a')!;
    const cB = st.calls.find((c) => c.pluginId === 'plug-b')!;
    // plug-a result carries extras; plug-b result does not.
    cA.handlers.onResult({
      hash: 'F', tags: ['tag-a'],
      urls: [{ url: 'https://e621.net/posts/1' }],
      notes: [{ key: 'ocr', body: 'hi' }],
      index: 1, total: 1,
    });
    cB.handlers.onResult({ hash: 'F', tags: ['tag-b'], index: 1, total: 1 });
    cA.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    cB.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    await s.apply();
    expect(applyFn).toHaveBeenCalledTimes(2);
    // plug-a's file must carry the captured extras.
    const callA = applyFn.mock.calls.find((c) => (c as unknown[])[0] === 'plug-a')!;
    const fileA = ((callA as unknown as [string, TagSessionApplyFile[]])[1])[0];
    expect(fileA.urls).toEqual([{ url: 'https://e621.net/posts/1' }]);
    expect(fileA.notes).toEqual([{ key: 'ocr', body: 'hi' }]);
    // plug-b's file must have empty urls and notes.
    const callB = applyFn.mock.calls.find((c) => (c as unknown[])[0] === 'plug-b')!;
    const fileB = ((callB as unknown as [string, TagSessionApplyFile[]])[1])[0];
    expect(fileB.urls).toEqual([]);
    expect(fileB.notes).toEqual([]);
  });

  it('undoApply() passes the undo ledgers returned by apply back to unapply', async () => {
    const st = stubStream();
    const urlsInserted = [{ hash: 'a', urls: ['https://e621.net/posts/1'] }];
    const notesTouched = [{ hash: 'a', notes: [{ key: 'ocr', prior_body: null }] }];
    const applyFn = vi.fn(async (): Promise<TagSessionApplySummary> => ({
      files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'e621',
      urls_inserted: urlsInserted,
      notes_touched: notesTouched,
    }));
    const unapplyFn = vi.fn(async (): Promise<TagSessionUnapplySummary> => ({
      files: 1, mappings_removed: 1, skipped: 0,
    }));
    const s = createTagSession([file('a')], deps({ stream: st.stream, apply: applyFn, unapply: unapplyFn }));
    s.setMethod('e621');
    await s.run();
    st.calls[0].handlers.onResult({ hash: 'a', tags: ['character:samus'], index: 1, total: 1 });
    st.calls[0].handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    await s.apply();
    await s.undoApply();
    expect(unapplyFn).toHaveBeenCalledOnce();
    const callArgs = unapplyFn.mock.calls[0] as unknown as unknown[];
    expect(callArgs[3]).toEqual(urlsInserted); // urlsInserted
    expect(callArgs[4]).toEqual(notesTouched); // notesTouched
  });

  it('apply() creates an entry for the capturer even when no tags accepted on that file (urls-only row)', async () => {
    const st = stubStream();
    const applyFn = vi.fn(async (): Promise<TagSessionApplySummary> => ({
      files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'e621',
    }));
    // Two files: 'a' has only extras (no tags), 'b' has tags (provides acceptedCount > 0).
    const s = createTagSession([file('a'), file('b')], deps({ stream: st.stream, apply: applyFn }));
    s.setMethod('e621');
    await s.run();
    // File 'a': extras only, no tags.
    st.calls[0].handlers.onResult({
      hash: 'a', tags: [],
      urls: [{ url: 'https://e621.net/posts/99' }],
      notes: [],
      index: 1, total: 2,
    });
    // File 'b': one new tag, no extras — provides the acceptedCount to enable apply.
    st.calls[0].handlers.onResult({ hash: 'b', tags: ['solo'], index: 2, total: 2 });
    st.calls[0].handlers.onSummary({ files: 2, results: 2, no_results: 0, errors: 0 });
    await s.apply();
    // apply must have been called (not skipped because canApply was true due to 'b').
    expect(applyFn).toHaveBeenCalledOnce();
    const sent = (applyFn.mock.calls[0] as unknown as [string, TagSessionApplyFile[]])[1];
    // File 'a' must be in the group for 'e621' with empty tags but the captured url.
    const fileA = sent.find((f) => f.hash === 'a');
    expect(fileA).toBeDefined();
    expect(fileA!.tags).toEqual([]);
    expect(fileA!.urls).toEqual([{ url: 'https://e621.net/posts/99' }]);
  });
});

// ---------------------------------------------------------------------------
// Chunked, non-blocking run() prologue (90k-file "starting the plugins hangs
// the interface" fix). Over RESET_YIELD_MIN rows the per-row reset yields to
// the macrotask queue between chunks so the tab paints instead of freezing.
// ---------------------------------------------------------------------------

describe('chunked non-blocking run() prologue', () => {
  /** A large session (> RESET_YIELD_MIN) exercises the yielding reset path. */
  const bigFiles = () =>
    Array.from({ length: RESET_YIELD_MIN + 1 }, (_, i) => file(`h${i}`));

  it('surfaces preparing + full prepTotal synchronously, before yielding to fetch', async () => {
    const files = bigFiles();
    const st = stubStream();
    const batch = vi.fn(async () => ({}) as Record<string, string[]>);
    const s = createTagSession(files, deps({ stream: st.stream, knownTagsBatch: batch }));
    s.setMethod('hydrus');
    const run = s.run(); // do NOT await — the reset now yields a macrotask
    // preparing/prepTotal are set synchronously in the same tick as the call so
    // the header can paint the prep state immediately.
    expect(s.preparing).toBe(true);
    expect(s.prepTotal).toBe(files.length);
    await run;
    expect(s.preparing).toBe(false);
    expect(s.prepDone).toBe(files.length);
    expect(st.calls).toHaveLength(1); // stream opened after prep completed
  });

  it('yields mid-reset so not every row is flipped to pending in the first tick', async () => {
    const files = bigFiles();
    const st = stubStream();
    const batch = vi.fn(async () => ({}) as Record<string, string[]>);
    const s = createTagSession(files, deps({ stream: st.stream, knownTagsBatch: batch }));
    s.setMethod('hydrus');
    const run = s.run();
    // First chunk is flipped synchronously; the loop then awaits a macrotask, so
    // the tail rows are still at their pre-run status when control returns here.
    const pendingNow = s.rows.filter((r) => r.status === 'pending').length;
    expect(pendingNow).toBeGreaterThan(0);
    expect(pendingNow).toBeLessThan(files.length);
    await run;
    // After the run fully drains, every row was reset to pending then streamed.
    expect(s.rows.every((r) => r.status === 'pending')).toBe(true);
  });

  it('cancel() during the chunked reset opens no stream and reverts flipped rows', async () => {
    const files = bigFiles();
    const st = stubStream();
    const batch = vi.fn(async () => ({}) as Record<string, string[]>);
    const s = createTagSession(files, deps({ stream: st.stream, knownTagsBatch: batch }));
    s.setMethod('hydrus');
    const run = s.run();
    // Cancel while the reset loop is suspended between chunks.
    s.cancel();
    await run;
    expect(s.running).toBe(false);
    expect(s.preparing).toBe(false);
    expect(st.calls).toHaveLength(0); // no stream ever opened
    // Rows flipped before the cancel are reverted to their prior (idle) status;
    // none are left dangling in `pending`.
    expect(s.rows.every((r) => r.status !== 'pending')).toBe(true);
  });
});
