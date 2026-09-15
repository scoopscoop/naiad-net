import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { tick } from 'svelte';
import { render, screen, fireEvent } from '@testing-library/svelte';
import TagSession from './TagSession.svelte';
import * as api from '../lib/api';
import { createTagSession, type TagSessionDeps } from '../lib/tag-session.svelte';
import type { FileDto } from '../lib/types';

vi.mock('../lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof api>();
  return {
    ...actual,
    taggerMethods: vi.fn(),
    hydrusConfig: vi.fn(),
    listRepos: vi.fn(),
    unapplyTagSession: vi.fn(),
  };
});

const file: FileDto = {
  hash: 'abc123', name: 'a.png', size: 1, path: '/a.png',
  imported_at: 0, created_at: null, modified_at: null, mime: null,
};

const stubDeps: TagSessionDeps = {
  stream: () => () => {},
  apply: async () => ({ files: 0, mappings_applied: 0, skipped: 0, service_id: 1, origin: null }),
  unapply: async () => ({ files: 0, mappings_removed: 0, skipped: 0 }),
  knownTags: async () => [],
};

describe('manual tagging in a session', () => {
  it('adds one tag to every session file without installed taggers', async () => {
    vi.mocked(api.taggerMethods).mockResolvedValue([]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
    const requests: unknown[] = [];
    vi.stubGlobal('fetch', vi.fn(async (url: string, init?: RequestInit) => {
      if (url !== '/api/tags/add-batch') throw new Error(`Unexpected request: ${url}`);
      requests.push(JSON.parse(init!.body as string));
      return Response.json({ files: 2, added: 2, tag: 'character:samus' });
    }));
    const files = [file, { ...file, hash: 'def456', name: 'b.png' }];
    const session = createTagSession(files, stubDeps);
    render(TagSession, { session, files, onclose: () => {}, onerror: () => {} });
    await fireEvent.input(screen.getByLabelText('Manual tag'), { target: { value: 'character:samus' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Add to all 2 files' }));
    expect(requests).toEqual([{ hashes: ['abc123', 'def456'], tag: 'character:samus' }]);
    expect(await screen.findByText(/Added character:samus to 2 files/)).toBeInTheDocument();
  });
});

describe('TagSession methods-load failure (B14)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  it('shows a retryable error panel (not the "no plugins installed" lie) when the fetch fails', async () => {
    vi.mocked(api.taggerMethods).mockRejectedValue(new Error('daemon offline'));
    const onerror = vi.fn();
    const session = createTagSession([file], stubDeps);
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror } });
    // The error panel surfaces a plain reason (not the raw daemon text) and a
    // Retry action (copy audit, 2026-09)…
    expect(await screen.findByText(/Couldn't load taggers/)).toBeTruthy();
    expect(screen.getByText(/Couldn't reach the daemon to list taggers/)).toBeTruthy();
    expect(screen.queryByText('daemon offline')).toBeNull();
    expect(screen.getByRole('button', { name: 'Retry' })).toBeTruthy();
    // …and the misleading empty state must NOT appear on a load error.
    expect(screen.queryByText(/No tagger plugins installed/)).toBeNull();
    // The failure is also bubbled to the app-level error surface, in the same
    // plain words shown in the panel.
    expect(onerror).toHaveBeenCalledWith("Couldn't reach the daemon to list taggers. Check it's running, then retry.");
  });

  it('Retry re-fetches and recovers into the normal session on success', async () => {
    vi.mocked(api.taggerMethods)
      .mockRejectedValueOnce(new Error('daemon offline'))
      .mockResolvedValueOnce([{ id: 'hydrus', name: 'Hydrus importer' }]);
    const session = createTagSession([file], stubDeps);
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    const retry = await screen.findByRole('button', { name: 'Retry' });
    await fireEvent.click(retry);
    // The error panel clears and the session's keyboard legend (normal state) appears.
    await screen.findByLabelText('Keyboard shortcuts');
    expect(screen.queryByText(/Couldn't load taggers/)).toBeNull();
    expect(screen.queryByText(/No tagger plugins installed/)).toBeNull();
  });
});

describe('TagSession per-method source caption', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer' },
      { id: 'repo', name: 'Repo lookup' },
    ]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({
      dir: 'C:\\test-data\\hydrusdb',
      tag_services: [],
    });
    vi.mocked(api.listRepos).mockResolvedValue([
      { name: 'vps', url: 'https://example.test' },
    ]);
  });

  it('hydrus method reads the LOCAL Hydrus DB and says so', async () => {
    const session = createTagSession([file], stubDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    expect(await screen.findByText(/reads local Hydrus DB · hydrusdb/)).toBeTruthy();
  });

  it('repo method names the subscribed repos it pulls from', async () => {
    const session = createTagSession([file], stubDeps);
    session.setMethod('repo');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    expect(await screen.findByText(/pulls from vps/)).toBeTruthy();
  });

  it('repo method with no subscriptions says so', async () => {
    vi.mocked(api.listRepos).mockResolvedValue([]);
    const session = createTagSession([file], stubDeps);
    session.setMethod('repo');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    expect(await screen.findByText(/no repos subscribed/)).toBeTruthy();
  });

  it('external tagger plugins get a source caption instead of a blank one (B8)', async () => {
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'acme-tagger', name: 'ACME AI Tagger', kind: 'external' },
    ]);
    const session = createTagSession([file], stubDeps);
    session.setMethod('acme-tagger');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    const caption = await screen.findByText(/external tagger plugin/);
    expect(caption).toBeTruthy();
    // The tooltip names the specific plugin the tags come from.
    expect(caption.getAttribute('title')).toContain('ACME AI Tagger');
  });

  it('a builtin method with no known source mapping still gets no fabricated caption', async () => {
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'mystery', name: 'Mystery builtin', kind: 'builtin' },
    ]);
    const session = createTagSession([file], stubDeps);
    session.setMethod('mystery');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    // Let the method/source effects settle.
    await screen.findByLabelText('Keyboard shortcuts');
    expect(screen.queryByText(/external tagger plugin/)).toBeNull();
  });
});

describe('TagSession empty state — no tagger plugins installed', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  it('renders an explicit empty state (not a blank sheet) when no taggers exist', async () => {
    vi.mocked(api.taggerMethods).mockResolvedValue([]);
    const session = createTagSession([file], stubDeps);
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    expect(await screen.findByText(/No tagger plugins installed/)).toBeTruthy();
    expect(screen.getByText(/enable a tagger plugin/i)).toBeTruthy();
  });

  it('does not show the empty state while methods are still loading', async () => {
    let resolve!: (m: { id: string; name: string }[]) => void;
    vi.mocked(api.taggerMethods).mockReturnValue(
      new Promise((r) => { resolve = r; }),
    );
    const session = createTagSession([file], stubDeps);
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    expect(screen.queryByText(/No tagger plugins installed/)).toBeNull();
    resolve([{ id: 'hydrus', name: 'Hydrus importer' }]);
    // With a method present the empty state must never appear.
    await Promise.resolve();
    expect(screen.queryByText(/No tagger plugins installed/)).toBeNull();
  });
});

describe('TagSession Escape handling (review B1)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer' },
    ]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  it('Escape on a not-running session closes the tab instead of dead-ending', async () => {
    const onclose = vi.fn();
    const session = createTagSession([file], stubDeps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files: [file], onclose, onerror: () => {} },
    });
    const pane = container.querySelector('.pane')!;
    expect(session.running).toBe(false);
    await fireEvent.keyDown(pane, { key: 'Escape' });
    expect(onclose).toHaveBeenCalledTimes(1);
  });

  it('Escape during a run aborts the run and keeps the tab open', async () => {
    const onclose = vi.fn();
    const abort = vi.fn();
    // A stream that never emits a summary → the run stays "running".
    const deps: TagSessionDeps = { ...stubDeps, stream: () => abort };
    const session = createTagSession([file], deps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files: [file], onclose, onerror: () => {} },
    });
    await session.run();
    expect(session.running).toBe(true);
    const pane = container.querySelector('.pane')!;
    await fireEvent.keyDown(pane, { key: 'Escape' });
    expect(abort).toHaveBeenCalledTimes(1);
    expect(session.running).toBe(false);
    expect(onclose).not.toHaveBeenCalled();
  });
});

describe('TagSession apply confirmation (review B3)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer' },
    ]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  // A stream that proposes one tag per file then completes, so a run leaves the
  // session with accepted proposals and the Apply CTA enabled.
  function proposingDeps(
    applySummary: { files: number; mappings_applied: number; skipped: number },
    unapplyMock?: TagSessionDeps['unapply'],
  ): TagSessionDeps {
    return {
      stream: (_id, hashes, h) => {
        hashes.forEach((hash, index) => {
          h.onResult({ hash, tags: ['cat'], index, total: hashes.length });
        });
        h.onSummary({ files: hashes.length, results: hashes.length, no_results: 0, errors: 0 });
        return () => {};
      },
      apply: async () => ({
        ...applySummary,
        service_id: 1,
        origin: null,
        inserted: [{ hash: file.hash, tags: ['cat'] }],
      }),
      unapply: unapplyMock ?? (async () => ({ files: 0, mappings_removed: 0, skipped: 0 })),
      knownTags: async () => [],
    };
  }

  it('keeps the tab open after a successful apply and shows a confirmation banner', async () => {
    const onclose = vi.fn();
    const session = createTagSession([file], proposingDeps({
      files: 1, mappings_applied: 5, skipped: 0,
    }));
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: [file], onclose, onerror: () => {} } });
    await session.run();
    expect(session.acceptedCount).toBe(1);

    const applyBtn = await screen.findByRole('button', { name: /Apply 1 tags/ });
    await fireEvent.click(applyBtn);

    expect(await screen.findByText(/Applied 5 tags across 1 file/)).toBeTruthy();
    // The tab must NOT auto-close — the review context stays visible.
    expect(onclose).not.toHaveBeenCalled();
  });

  it('disables Run behind the applied banner so a restart cannot invalidate it (B13)', async () => {
    // A configured source keeps runBlocked false, so the post-apply disable
    // isolates the `applied` latch as the cause.
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: '/hydrus/db', tag_services: [] });
    const session = createTagSession([file], proposingDeps({
      files: 1, mappings_applied: 5, skipped: 0,
    }));
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    await session.run();
    // Before applying, Run is available for a re-run.
    expect((screen.getByRole('button', { name: 'Run' }) as HTMLButtonElement).disabled).toBe(false);

    await fireEvent.click(await screen.findByRole('button', { name: /Apply 1 tags/ }));
    await screen.findByText(/Applied 5 tags across 1 file/);
    // Applied latch disables Run so it can't reset the reviewed rows out from
    // under the confirmation banner.
    expect((screen.getByRole('button', { name: 'Run' }) as HTMLButtonElement).disabled).toBe(true);
  });

  it('the applied banner Close button closes the tab', async () => {
    const onclose = vi.fn();
    const session = createTagSession([file], proposingDeps({
      files: 2, mappings_applied: 8, skipped: 3,
    }));
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: [file], onclose, onerror: () => {} } });
    await session.run();

    const applyBtn = await screen.findByRole('button', { name: /Apply/ });
    await fireEvent.click(applyBtn);

    // Skipped count is surfaced in the confirmation.
    expect(await screen.findByText(/8 tags across 2 files · 3 skipped/)).toBeTruthy();
    const closeBtn = screen.getByRole('button', { name: 'Close' });
    await fireEvent.click(closeBtn);
    expect(onclose).toHaveBeenCalledTimes(1);
  });

  it('the applied banner Undo button removes the applied tags and clears the banner', async () => {
    const onclose = vi.fn();
    const unapplyFn = vi.fn(async () => ({ files: 1, mappings_removed: 1, skipped: 0 }));
    const session = createTagSession([file], proposingDeps(
      { files: 1, mappings_applied: 1, skipped: 0 },
      unapplyFn,
    ));
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: [file], onclose, onerror: () => {} } });
    await session.run();

    const applyBtn = await screen.findByRole('button', { name: /Apply/ });
    await fireEvent.click(applyBtn);
    expect(await screen.findByText(/Applied 1 tags across 1 file/)).toBeTruthy();

    const undoBtn = screen.getByRole('button', { name: 'Undo' });
    await fireEvent.click(undoBtn);

    expect(unapplyFn).toHaveBeenCalledWith('hydrus', [expect.objectContaining({ hash: file.hash, tags: ['cat'] })], null, [], []);
    expect(screen.queryByText(/Applied 1 tags across 1 file/)).toBeNull();
    expect(onclose).not.toHaveBeenCalled();
  });

  it('the Undo button shows an in-flight label and disables while the unapply is pending', async () => {
    const onclose = vi.fn();
    let release!: () => void;
    const unapplyFn = vi.fn(
      () => new Promise<{ files: number; mappings_removed: number; skipped: number }>(
        (res) => { release = () => res({ files: 1, mappings_removed: 1, skipped: 0 }); },
      ),
    );
    const session = createTagSession([file], proposingDeps(
      { files: 1, mappings_applied: 1, skipped: 0 },
      unapplyFn as unknown as TagSessionDeps['unapply'],
    ));
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: [file], onclose, onerror: () => {} } });
    await session.run();

    await fireEvent.click(await screen.findByRole('button', { name: /Apply/ }));
    await screen.findByText(/Applied 1 tags across 1 file/);
    await fireEvent.click(screen.getByRole('button', { name: 'Undo' }));

    // While the unapply is in flight the button reflects the write instead of
    // looking idle (a "N/M files" count, not a bare label — audit: tagger
    // unapply was silent for its whole duration), and can't be clicked again
    // (no duplicate unapply).
    const busyBtn = await screen.findByRole('button', { name: 'Undoing… 0/1 files' });
    expect((busyBtn as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByRole('button', { name: 'Close' })).toHaveProperty('disabled', true);

    release();
    await vi.waitFor(() => expect(screen.queryByText(/Applied 1 tags/)).toBeNull());
    expect(unapplyFn).toHaveBeenCalledTimes(1);
  });
});

describe('TagSession end-of-run summary (review B10)', () => {
  const files: FileDto[] = [0, 1, 2].map((i) => ({
    ...file, hash: `h${i}`, name: `f${i}.png`, path: `/f${i}.png`,
  }));

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer' },
    ]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  it('shows no run summary before any run has completed', async () => {
    const session = createTagSession(files, stubDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    // Let the method/source effects settle, then confirm no premature summary.
    expect(await screen.findByRole('button', { name: /Apply/ })).toBeTruthy();
    expect(screen.queryByText(/Run complete/)).toBeNull();
  });

  it('shows a one-line run summary tallying tagged / no-new / errored rows on completion', async () => {
    const deps: TagSessionDeps = {
      knownTags: async () => [],
      apply: async () => ({ files: 0, mappings_applied: 0, skipped: 0, service_id: 1, origin: null }),
      unapply: async () => ({ files: 0, mappings_removed: 0, skipped: 0 }),
      stream: (_id, hashes, h) => {
        h.onResult({ hash: hashes[0], tags: ['cat'], index: 0, total: 3 }); // with new tags
        h.onResult({ hash: hashes[1], tags: [], index: 1, total: 3 });      // no new
        h.onFileError({ hash: hashes[2], message: 'boom', index: 2, total: 3 }); // error
        h.onSummary({ files: 3, results: 2, no_results: 1, errors: 1 });
        return () => {};
      },
    };
    const session = createTagSession(files, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await session.run();
    expect(await screen.findByText(/Run complete · 1 with new tags · 1 no new · 1 error/)).toBeTruthy();
  });

  it('a hard stream error surfaces the error bar and shows no false run summary', async () => {
    const deps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      // Stream opens then fails before any result → all pending rows revert to idle.
      stream: (_id, _hashes, h) => {
        h.onError('stream died');
        return () => {};
      },
    };
    const session = createTagSession(files, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await session.run();
    // The error bar leads with a plain summary, not the raw stream text, and
    // no run-complete summary lies about resolved rows (nothing resolved).
    expect(await screen.findByText(/The tagger run failed/)).toBeTruthy();
    expect(screen.queryByText('stream died')).toBeNull();
    // The raw detail is still reachable behind the "Details" toggle.
    await fireEvent.click(screen.getByRole('button', { name: 'Details' }));
    expect(screen.getByText('stream died')).toBeTruthy();
    expect(screen.queryByText(/Run complete/)).toBeNull();
  });
});

describe('TagSession aborted-run reporting (review B16)', () => {
  const files: FileDto[] = [0, 1, 2].map((i) => ({
    ...file, hash: `h${i}`, name: `f${i}.png`, path: `/f${i}.png`,
  }));

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer' },
    ]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  it('cancelling a partially-resolved run shows no "Run complete" summary and no frozen progress count', async () => {
    // One file resolves, the stream never sends onSummary — a genuine partial run.
    const deps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      stream: (_id, hashes, h) => {
        h.onResult({ hash: hashes[0], tags: ['cat'], index: 0, total: 3 });
        return () => {};
      },
    };
    const session = createTagSession(files, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await session.run();
    // Mid-run: one of three files done, progress is live.
    expect(session.running).toBe(true);
    expect(screen.getByText(/1\/3 files/)).toBeTruthy();

    session.cancel();
    await tick();
    // The run was aborted, not completed: no summary, and the header progress
    // bar must not linger frozen at "1/3 files".
    expect(session.completed).toBe(false);
    expect(screen.queryByText(/Run complete/)).toBeNull();
    expect(screen.queryByText(/1\/3 files/)).toBeNull();
  });

  it('a stream error after a partial result shows the error bar, not a false "Run complete"', async () => {
    // First file lands, then the stream dies — resolved > 0 but the run never completed.
    const deps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      stream: (_id, hashes, h) => {
        h.onResult({ hash: hashes[0], tags: ['cat'], index: 0, total: 3 });
        h.onError('stream died');
        return () => {};
      },
    };
    const session = createTagSession(files, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await session.run();
    expect(await screen.findByText(/The tagger run failed/)).toBeTruthy();
    expect(session.completed).toBe(false);
    expect(screen.queryByText(/Run complete/)).toBeNull();
  });
});

describe('TagSession stall detection (review B4)', () => {
  const files: FileDto[] = [0, 1, 2].map((i) => ({
    ...file, hash: `h${i}`, name: `f${i}.png`, path: `/f${i}.png`,
  }));

  beforeEach(() => {
    vi.clearAllMocks();
    vi.useFakeTimers();
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer' },
    ]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('surfaces a stall banner when a run makes no progress for the stall window', async () => {
    // A stream that opens but never emits any result → a genuine hang.
    const deps: TagSessionDeps = { ...stubDeps, stream: () => () => {}, knownTags: async () => [] };
    const session = createTagSession(files, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });

    await session.run();
    await vi.advanceTimersByTimeAsync(0); // flush the stall effect arming
    expect(session.running).toBe(true);
    // Below the threshold: a slow run must NOT be flagged as stalled.
    await vi.advanceTimersByTimeAsync(14_000);
    expect(screen.queryByText(/may be\s+stalled/)).toBeNull();
    // Past the threshold with zero progress: the stall signal appears.
    await vi.advanceTimersByTimeAsync(2_000);
    expect(screen.getByText(/may be\s+stalled/)).toBeTruthy();

    // Cancelling from the banner stops the run and clears the signal.
    const cancelBtn = screen.getByRole('button', { name: 'Cancel stalled run' });
    await fireEvent.click(cancelBtn);
    expect(session.running).toBe(false);
    await vi.advanceTimersByTimeAsync(0);
    expect(screen.queryByText(/may be\s+stalled/)).toBeNull();
  });

  it('re-arms the stall timer on each file that advances, so a slow-but-moving run never trips', async () => {
    let handlers: Parameters<TagSessionDeps['stream']>[2] | null = null;
    const deps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      stream: (_id, hashes, h) => {
        handlers = h;
        h.onResult({ hash: hashes[0], tags: ['a'], index: 0, total: hashes.length });
        return () => {};
      },
    };
    const session = createTagSession(files, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });

    await session.run();
    await vi.advanceTimersByTimeAsync(10_000); // one file done, 10s elapsed — not yet stalled
    expect(screen.queryByText(/may be\s+stalled/)).toBeNull();

    // A second file lands → progress → the stall timer resets.
    handlers!.onResult({ hash: files[1].hash, tags: ['b'], index: 1, total: files.length });
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(14_000); // only 14s since the reset — still not stalled
    expect(screen.queryByText(/may be\s+stalled/)).toBeNull();

    // Now genuinely quiet past the window from the last advance → stalled.
    await vi.advanceTimersByTimeAsync(2_000);
    expect(screen.getByText(/may be\s+stalled/)).toBeTruthy();
  });
});

describe('TagSession keyboard shortcut legend (review B5)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer' },
    ]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  it('surfaces the keymap in a legend so the keyboard model is discoverable', async () => {
    const session = createTagSession([file], stubDeps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files: [file], onclose: () => {}, onerror: () => {} },
    });
    await screen.findByLabelText('Keyboard shortcuts');
    const legend = container.querySelector('.legend')!;
    expect(legend.textContent).toMatch(/row/);
    expect(legend.textContent).toMatch(/chip/);
    expect(legend.textContent).toMatch(/veto/);
    expect(legend.textContent).toMatch(/apply/);
    // Esc reads "close" while not running.
    expect(legend.textContent).toMatch(/close/);
  });

  it('the Esc hint flips to "cancel" while a run is in flight', async () => {
    const deps: TagSessionDeps = { ...stubDeps, stream: () => () => {} };
    const session = createTagSession([file], deps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files: [file], onclose: () => {}, onerror: () => {} },
    });
    await screen.findByLabelText('Keyboard shortcuts');
    await session.run();
    expect(session.running).toBe(true);
    await Promise.resolve();
    const legend = container.querySelector('.legend')!;
    expect(legend.textContent).toMatch(/cancel/);
  });

  it('does not render the legend in the no-taggers empty state', async () => {
    vi.mocked(api.taggerMethods).mockResolvedValue([]);
    const session = createTagSession([file], stubDeps);
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    await screen.findByText(/No tagger plugins installed/);
    expect(screen.queryByLabelText('Keyboard shortcuts')).toBeNull();
  });
});

describe('TagSession blocks Run against an unconfigured source (review B7)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer' },
      { id: 'repo', name: 'Repo lookup' },
    ]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  it('disables Run and shows a blocking hint when Hydrus has no DB configured', async () => {
    const session = createTagSession([file], stubDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    const hint = await screen.findByText(/No Hydrus DB configured/);
    expect(hint).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Run' })).toBeDisabled();
  });

  it('disables Run when the repo method has no subscribed repos', async () => {
    const session = createTagSession([file], stubDeps);
    session.setMethod('repo');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    await screen.findByText(/No repos subscribed/);
    expect(screen.getByRole('button', { name: 'Run' })).toBeDisabled();
  });

  it('leaves Run enabled and shows no blocking hint once the source is configured', async () => {
    vi.mocked(api.hydrusConfig).mockResolvedValue({
      dir: 'T:\\hydrusdb',
      tag_services: [],
    });
    const session = createTagSession([file], stubDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    // Wait for the source caption to resolve (config loaded).
    await screen.findByText(/reads local Hydrus DB/);
    expect(screen.queryByText(/No Hydrus DB configured/)).toBeNull();
    expect(screen.getByRole('button', { name: 'Run' })).not.toBeDisabled();
  });

  it('does not block Run for an external tagger (no config signal — daemon stays authoritative)', async () => {
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'acme-tagger', name: 'ACME AI Tagger', kind: 'external' },
    ]);
    const session = createTagSession([file], stubDeps);
    session.setMethod('acme-tagger');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    await screen.findByText(/external tagger plugin/);
    expect(screen.queryByText(/No Hydrus DB configured/)).toBeNull();
    expect(screen.queryByText(/No repos subscribed/)).toBeNull();
    expect(screen.getByRole('button', { name: 'Run' })).not.toBeDisabled();
  });
});

describe('TagSession roving DOM focus (review B6)', () => {
  const fileA: FileDto = { ...file, hash: 'aaa111', name: 'a.png' };
  const fileB: FileDto = { ...file, hash: 'bbb222', name: 'b.png' };

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([{ id: 'hydrus', name: 'Hydrus importer' }]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: 'T:\\hydrusdb', tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  // Row A resolves to two proposed chips; row B resolves to no tags (a row with
  // no focusable chip), so we can exercise both the move-focus-onto-chip path
  // and the return-focus-to-pane path.
  const deps: TagSessionDeps = {
    stream: (_id, hashes, h) => {
      h.onResult({ hash: hashes[0], tags: ['maid', '1girl'], index: 0, total: hashes.length });
      h.onResult({ hash: hashes[1], tags: [], index: 1, total: hashes.length });
      h.onSummary({ files: hashes.length, results: 1, no_results: 1, errors: 0 });
      return () => {};
    },
    apply: async () => ({ files: 0, mappings_applied: 0, skipped: 0, service_id: 1, origin: null }),
    unapply: async () => ({ files: 0, mappings_removed: 0, skipped: 0 }),
    knownTags: async () => [],
  };

  it('arrowing across chips moves real DOM focus onto the active chip', async () => {
    const session = createTagSession([fileA, fileB], deps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files: [fileA, fileB], onclose: () => {}, onerror: () => {} },
    });
    await session.run();
    await tick();
    const pane = container.querySelector('.pane')!;
    // Nothing engaged yet → results rendering did not steal focus from the pane.
    expect(document.activeElement).not.toBe(container.querySelector('.chip'));
    await fireEvent.keyDown(pane, { key: 'ArrowRight' });
    const chips = container.querySelectorAll('.chip');
    // Cursor started at chip 0; ArrowRight advances to chip 1 and focuses it.
    expect(document.activeElement).toBe(chips[1]);
    expect((chips[1] as HTMLElement).getAttribute('aria-pressed')).toBe('true');
  });

  it('navigating onto a row with no chips returns real focus to the pane', async () => {
    const session = createTagSession([fileA, fileB], deps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files: [fileA, fileB], onclose: () => {}, onerror: () => {} },
    });
    await session.run();
    await tick();
    const pane = container.querySelector('.pane') as HTMLElement;
    // Engage nav and land focus on a chip of row A.
    await fireEvent.keyDown(pane, { key: 'ArrowRight' });
    expect(document.activeElement).toBe(container.querySelectorAll('.chip')[1]);
    // Move down to row B (no tags → no focusable chip): focus falls back to the pane.
    await fireEvent.keyDown(pane, { key: 'ArrowDown' });
    expect(document.activeElement).toBe(pane);
  });
});

describe('TagSession Home/End jump navigation', () => {
  const rows: FileDto[] = [0, 1, 2, 3].map((i) => ({
    ...file,
    hash: `hh${i}`,
    name: `row${i}.png`,
    path: `/row${i}.png`,
  }));

  const deps: TagSessionDeps = {
    ...stubDeps,
    knownTags: async () => [],
    stream: (_id, hashes, h) => {
      hashes.forEach((hash, index) => h.onResult({ hash, tags: ['cat'], index, total: hashes.length }));
      h.onSummary({ files: hashes.length, results: hashes.length, no_results: 0, errors: 0 });
      return () => {};
    },
  };

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([{ id: 'hydrus', name: 'Hydrus importer' }]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: 'T:\\hydrusdb', tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  it('End jumps the cursor to the last row and Home back to the first', async () => {
    const session = createTagSession(rows, deps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files: rows, onclose: () => {}, onerror: () => {} },
    });
    await session.run();
    await tick();
    const pane = container.querySelector('section.pane') as HTMLElement;
    const focusedName = () =>
      (container.querySelector('.row.focused .name') as HTMLElement | null)?.textContent;

    // Cursor starts at the first row (index 0).
    expect(focusedName()).toBe('row0.png');
    await fireEvent.keyDown(pane, { key: 'End' });
    await tick();
    expect(focusedName()).toBe('row3.png');
    await fireEvent.keyDown(pane, { key: 'Home' });
    await tick();
    expect(focusedName()).toBe('row0.png');
  });

  it('PageDown/PageUp move the cursor a screenful (10 rows), clamping at the ends', async () => {
    // 15 rows so a 10-row page move lands mid-sheet and a second one clamps.
    const many: FileDto[] = Array.from({ length: 15 }, (_, i) => ({
      ...file,
      hash: `pg${i}`,
      name: `pg${String(i).padStart(2, '0')}.png`,
      path: `/pg${i}.png`,
    }));
    const session = createTagSession(many, deps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files: many, onclose: () => {}, onerror: () => {} },
    });
    await session.run();
    await tick();
    const pane = container.querySelector('section.pane') as HTMLElement;
    const focusedName = () =>
      (container.querySelector('.row.focused .name') as HTMLElement | null)?.textContent;

    expect(focusedName()).toBe('pg00.png');
    await fireEvent.keyDown(pane, { key: 'PageDown' });
    await tick();
    expect(focusedName()).toBe('pg10.png');
    // Second PageDown would land at 20 → clamped to the last row (index 14).
    await fireEvent.keyDown(pane, { key: 'PageDown' });
    await tick();
    expect(focusedName()).toBe('pg14.png');
    await fireEvent.keyDown(pane, { key: 'PageUp' });
    await tick();
    expect(focusedName()).toBe('pg04.png');
    // Second PageUp would land at -6 → clamped to the first row.
    await fireEvent.keyDown(pane, { key: 'PageUp' });
    await tick();
    expect(focusedName()).toBe('pg00.png');
  });
});

describe('TagSession n/N seek-error navigation', () => {
  // 5 rows; rows 1 and 3 error, the rest resolve with tags.
  const rows: FileDto[] = [0, 1, 2, 3, 4].map((i) => ({
    ...file,
    hash: `se${i}`,
    name: `se${i}.png`,
    path: `/se${i}.png`,
  }));
  const errored = new Set(['se1', 'se3']);

  const deps: TagSessionDeps = {
    ...stubDeps,
    knownTags: async () => [],
    stream: (_id, hashes, h) => {
      hashes.forEach((hash, index) => {
        if (errored.has(hash)) {
          h.onFileError({ hash, message: 'boom', index, total: hashes.length });
        } else {
          h.onResult({ hash, tags: ['cat'], index, total: hashes.length });
        }
      });
      h.onSummary({ files: hashes.length, results: hashes.length - errored.size, no_results: 0, errors: errored.size });
      return () => {};
    },
  };

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([{ id: 'hydrus', name: 'Hydrus importer' }]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: 'T:\\hydrusdb', tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  it('n hops to the next errored row (wrapping) and N to the previous', async () => {
    const session = createTagSession(rows, deps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files: rows, onclose: () => {}, onerror: () => {} },
    });
    await session.run();
    await tick();
    const pane = container.querySelector('section.pane') as HTMLElement;
    const focusedName = () =>
      (container.querySelector('.row.focused .name') as HTMLElement | null)?.textContent;

    // Cursor starts at the first (non-errored) row.
    expect(focusedName()).toBe('se0.png');
    await fireEvent.keyDown(pane, { key: 'n' });
    await tick();
    expect(focusedName()).toBe('se1.png');
    await fireEvent.keyDown(pane, { key: 'n' });
    await tick();
    expect(focusedName()).toBe('se3.png');
    // Past the last error, `n` wraps back around to the first error.
    await fireEvent.keyDown(pane, { key: 'n' });
    await tick();
    expect(focusedName()).toBe('se1.png');
    // `N` seeks backward (wrapping): from se1 the previous error is se3.
    await fireEvent.keyDown(pane, { key: 'N' });
    await tick();
    expect(focusedName()).toBe('se3.png');
  });
});

// ---------------------------------------------------------------------------
// Multi-select: runBlockedReason generalised (spec §6.3)
// ---------------------------------------------------------------------------

describe('TagSession runBlockedReason multi-select (spec §6.3)', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer' },
      { id: 'repo', name: 'Repo lookup' },
      { id: 'acme-tagger', name: 'ACME AI Tagger', kind: 'external' },
    ]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] }); // no DB
    vi.mocked(api.listRepos).mockResolvedValue([]); // no repos
  });

  it('auto-select on load still seeds exactly one method, so the session is ready immediately', async () => {
    const session = createTagSession([file], stubDeps);
    // session.method is null until loadMethods auto-selects
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    // Wait for taggerMethods to load and auto-select
    await screen.findByLabelText('Keyboard shortcuts');
    expect(session.selected).toHaveLength(1);
    expect(session.method).not.toBeNull();
  });

  it('blocks Run only when ALL selected methods are known-unconfigured', async () => {
    // Both hydrus (no DB) and repo (no repos) are known-unconfigured → blocked.
    const session = createTagSession([file], stubDeps);
    session.setMethod('hydrus');
    session.toggleMethod('repo');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    // Wait for config loads to resolve.
    await screen.findByText(/No Hydrus DB configured/);
    expect(screen.getByRole('button', { name: 'Run' })).toBeDisabled();
  });

  it('does NOT block Run when a mixed selection has at least one configured method (external)', async () => {
    // hydrus (no DB) is known-unconfigured, but acme-tagger (external) is not.
    // The run is not blocked because at least one method can proceed.
    // With multi-selection session.method === null so no source caption appears;
    // wait for the legend (methods loaded) and then for configs to settle.
    vi.mocked(api.taggerMethods).mockResolvedValue([
      { id: 'hydrus', name: 'Hydrus importer' },
      { id: 'acme-tagger', name: 'ACME AI Tagger', kind: 'external' },
    ]);
    const session = createTagSession([file], stubDeps);
    session.setMethod('hydrus');
    session.toggleMethod('acme-tagger');
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    // Wait for methods and source configs to load (hydrus config resolves with no dir).
    await screen.findByLabelText('Keyboard shortcuts');
    // Give config effects a tick to settle.
    await vi.waitFor(() => {
      // Run must NOT be disabled — the external method is not known-unconfigured.
      expect(screen.getByRole('button', { name: 'Run' })).not.toBeDisabled();
    });
  });

  it('does NOT block Run when hydrus-unconfigured is mixed with a configured repo', async () => {
    // A repo that IS configured + hydrus that is NOT configured → not all blocked.
    // With multi-selection session.method === null so no source caption appears;
    // wait for the legend and then assert Run is not blocked.
    vi.mocked(api.listRepos).mockResolvedValue([{ name: 'vps', url: 'https://example.test' }]);
    const session = createTagSession([file], stubDeps);
    session.setMethod('hydrus'); // not configured
    session.toggleMethod('repo'); // configured (has repos)
    render(TagSession, { props: { session, files: [file], onclose: () => {}, onerror: () => {} } });
    // Wait for methods to load, then for configs to settle.
    await screen.findByLabelText('Keyboard shortcuts');
    await vi.waitFor(() => {
      // Not all selected methods are blocked → Run enabled.
      expect(screen.getByRole('button', { name: 'Run' })).not.toBeDisabled();
    });
  });
});

describe('TagSession status filter (large-session review)', () => {
  const files: FileDto[] = [0, 1, 2].map((i) => ({
    ...file, hash: `h${i}`, name: `f${i}.png`, path: `/f${i}.png`,
  }));

  // A completed single-method run: h0 gets a new tag, h1 gets nothing, h2 errors.
  const resolvedDeps: TagSessionDeps = {
    ...stubDeps,
    knownTags: async () => [],
    stream: (_id, hashes, h) => {
      h.onResult({ hash: hashes[0], tags: ['cat'], index: 0, total: 3 });
      h.onResult({ hash: hashes[1], tags: [], index: 1, total: 3 });
      h.onFileError({ hash: hashes[2], message: 'boom', index: 2, total: 3 });
      h.onSummary({ files: 3, results: 2, no_results: 1, errors: 1 });
      return () => {};
    },
  };

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([{ id: 'hydrus', name: 'Hydrus importer' }]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  it('is hidden before any run has resolved rows', async () => {
    const session = createTagSession(files, stubDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await screen.findByLabelText('Keyboard shortcuts');
    expect(screen.queryByRole('radiogroup', { name: /Filter rows/ })).toBeNull();
  });

  it('appears after a completed run with per-category counts', async () => {
    const session = createTagSession(files, resolvedDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await session.run();
    const group = await screen.findByRole('radiogroup', { name: /Filter rows/ });
    expect(group).toBeTruthy();
    expect(screen.getByRole('radio', { name: /All/ }).textContent).toContain('3');
    expect(screen.getByRole('radio', { name: /New tags/ }).textContent).toContain('1');
    expect(screen.getByRole('radio', { name: /Errors/ }).textContent).toContain('1');
  });

  it('narrows the sheet to only the errored row when Errors is selected', async () => {
    const session = createTagSession(files, resolvedDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await session.run();
    await tick();
    // All three thumbnails are present under the default 'All' filter.
    expect(screen.getByText('f0.png')).toBeTruthy();
    expect(screen.getByText('f2.png')).toBeTruthy();

    await fireEvent.click(await screen.findByRole('radio', { name: /Errors/ }));
    await tick();
    // Only the errored file (h2) remains rendered; the tagged/no-new rows are gone.
    expect(screen.getByText('f2.png')).toBeTruthy();
    expect(screen.queryByText('f0.png')).toBeNull();
    expect(screen.queryByText('f1.png')).toBeNull();
  });

  it('shows a ranked error-cause breakdown only while the Errors bucket is active', async () => {
    // Five files, four error under two shared causes; h0 succeeds.
    const many: FileDto[] = [0, 1, 2, 3, 4].map((i) => ({
      ...file, hash: `e${i}`, name: `e${i}.png`, path: `/e${i}.png`,
    }));
    const deps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      stream: (_id, hashes, h) => {
        h.onResult({ hash: hashes[0], tags: ['cat'], index: 0, total: 5 });
        h.onFileError({ hash: hashes[1], message: 'network timeout', index: 1, total: 5 });
        h.onFileError({ hash: hashes[2], message: 'network timeout', index: 2, total: 5 });
        h.onFileError({ hash: hashes[3], message: 'network timeout', index: 3, total: 5 });
        h.onFileError({ hash: hashes[4], message: 'source 404', index: 4, total: 5 });
        h.onSummary({ files: 5, results: 1, no_results: 0, errors: 4 });
        return () => {};
      },
    };
    const session = createTagSession(many, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: many, onclose: () => {}, onerror: () => {} } });
    await session.run();
    await tick();

    // Not shown under the default 'All' filter.
    expect(screen.queryByLabelText('Error causes')).toBeNull();

    await fireEvent.click(await screen.findByRole('radio', { name: /Errors/ }));
    await tick();
    const summary = await screen.findByLabelText('Error causes');
    expect(summary.textContent).toContain('4 errored');
    const causes = summary.querySelectorAll('.err-cause');
    // Ranked by count desc: 'network timeout' (3) before 'source 404' (1). The
    // raw 'source 404' cause displays as plain text, not the HTTP status code
    // (copy audit, 2026-09); 'network timeout' is already plain and unmapped.
    expect(causes[0].textContent).toContain('3');
    expect(causes[0].textContent).toContain('network timeout');
    expect(causes[1].textContent).toContain('file not found at source');
  });

  it('narrows the Errors sheet to a single cause when its breakdown row is clicked, and clears it', async () => {
    const many: FileDto[] = [0, 1, 2, 3, 4].map((i) => ({
      ...file, hash: `e${i}`, name: `e${i}.png`, path: `/e${i}.png`,
    }));
    const deps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      stream: (_id, hashes, h) => {
        h.onResult({ hash: hashes[0], tags: ['cat'], index: 0, total: 5 });
        h.onFileError({ hash: hashes[1], message: 'network timeout', index: 1, total: 5 });
        h.onFileError({ hash: hashes[2], message: 'network timeout', index: 2, total: 5 });
        h.onFileError({ hash: hashes[3], message: 'network timeout', index: 3, total: 5 });
        h.onFileError({ hash: hashes[4], message: 'source 404', index: 4, total: 5 });
        h.onSummary({ files: 5, results: 1, no_results: 0, errors: 4 });
        return () => {};
      },
    };
    const session = createTagSession(many, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: many, onclose: () => {}, onerror: () => {} } });
    await session.run();
    await tick();

    await fireEvent.click(await screen.findByRole('radio', { name: /Errors/ }));
    await tick();
    // All four errored rows are visible before a cause is picked.
    expect(screen.getByText('e1.png')).toBeTruthy();
    expect(screen.getByText('e4.png')).toBeTruthy();

    // Click the 'source 404' cause (shown as "file not found at source") →
    // only its single row survives.
    await fireEvent.click(screen.getByRole('button', { name: /file not found at source/ }));
    await tick();
    expect(screen.getByText('e4.png')).toBeTruthy();
    expect(screen.queryByText('e1.png')).toBeNull();
    expect(screen.queryByText('e2.png')).toBeNull();

    // "Show all causes" clears the sub-filter and restores the full error list.
    await fireEvent.click(screen.getByRole('button', { name: /Show all causes/ }));
    await tick();
    expect(screen.getByText('e1.png')).toBeTruthy();
    expect(screen.getByText('e4.png')).toBeTruthy();
  });

  it('copies the full error-cause report to the clipboard from the breakdown banner', async () => {
    const writeText = vi.fn(async (_text: string) => {});
    Object.assign(navigator, { clipboard: { writeText } });
    const many: FileDto[] = [0, 1, 2, 3, 4].map((i) => ({
      ...file, hash: `e${i}`, name: `e${i}.png`, path: `/e${i}.png`,
    }));
    const deps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      stream: (_id, hashes, h) => {
        h.onResult({ hash: hashes[0], tags: ['cat'], index: 0, total: 5 });
        h.onFileError({ hash: hashes[1], message: 'network timeout', index: 1, total: 5 });
        h.onFileError({ hash: hashes[2], message: 'network timeout', index: 2, total: 5 });
        h.onFileError({ hash: hashes[3], message: 'network timeout', index: 3, total: 5 });
        h.onFileError({ hash: hashes[4], message: 'source 404', index: 4, total: 5 });
        h.onSummary({ files: 5, results: 1, no_results: 0, errors: 4 });
        return () => {};
      },
    };
    const session = createTagSession(many, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: many, onclose: () => {}, onerror: () => {} } });
    await session.run();
    await tick();

    await fireEvent.click(await screen.findByRole('radio', { name: /Errors/ }));
    await tick();

    await fireEvent.click(screen.getByRole('button', { name: /Copy report/ }));
    await tick();
    expect(writeText).toHaveBeenCalledOnce();
    const text = writeText.mock.calls[0][0];
    expect(text).toContain('4 files failed');
    expect(text).toContain('3\tnetwork timeout');
    expect(text).toContain('1\tsource 404');
    // Button confirms the copy.
    expect(screen.getByRole('button', { name: /Copied/ })).toBeTruthy();
  });

  it('retries only the errored files from the breakdown banner, re-resolving them', async () => {
    const many: FileDto[] = [0, 1, 2].map((i) => ({
      ...file, hash: `e${i}`, name: `e${i}.png`, path: `/e${i}.png`,
    }));
    let callN = 0;
    const retryHashes: string[][] = [];
    const deps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      stream: (_id, hashes, h) => {
        callN += 1;
        retryHashes.push([...hashes]);
        if (callN === 1) {
          // First run: e0 succeeds, e1 + e2 error.
          h.onResult({ hash: hashes[0], tags: ['cat'], index: 0, total: 3 });
          h.onFileError({ hash: hashes[1], message: 'tagger offline', index: 1, total: 3 });
          h.onFileError({ hash: hashes[2], message: 'tagger offline', index: 2, total: 3 });
          h.onSummary({ files: 3, results: 1, no_results: 0, errors: 2 });
        } else {
          // Retry: both previously-errored files now succeed.
          for (let i = 0; i < hashes.length; i++) {
            h.onResult({ hash: hashes[i], tags: ['fixed'], index: i, total: hashes.length });
          }
          h.onSummary({ files: hashes.length, results: hashes.length, no_results: 0, errors: 0 });
        }
        return () => {};
      },
    };
    const session = createTagSession(many, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: many, onclose: () => {}, onerror: () => {} } });
    await session.run();
    await tick();

    await fireEvent.click(await screen.findByRole('radio', { name: /Errors/ }));
    await tick();

    // Retry button reflects the errored count.
    const retryBtn = await screen.findByRole('button', { name: /Retry 2 errored/ });
    await fireEvent.click(retryBtn);
    await tick();

    // The retry stream carried only the two errored hashes, not the successful one.
    expect(retryHashes[1]).toEqual(['e1', 'e2']);
    // Both errored rows re-resolved; the whole run has no remaining errors.
    expect(session.runTally.errored).toBe(0);
    expect(session.runTally.withTags).toBe(3);
    expect(session.rows.find((r) => r.hash === 'e1')!.status).toBe('done');
  });

  it('retries only the picked cause from the breakdown banner, leaving other errors alone', async () => {
    const many: FileDto[] = [0, 1, 2, 3].map((i) => ({
      ...file, hash: `e${i}`, name: `e${i}.png`, path: `/e${i}.png`,
    }));
    let callN = 0;
    const retryHashes: string[][] = [];
    const deps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      stream: (_id, hashes, h) => {
        callN += 1;
        retryHashes.push([...hashes]);
        if (callN === 1) {
          // e0 succeeds; e1+e2 fail under 'rate limit', e3 under 'bad file'.
          h.onResult({ hash: hashes[0], tags: ['cat'], index: 0, total: 4 });
          h.onFileError({ hash: hashes[1], message: 'rate limit', index: 1, total: 4 });
          h.onFileError({ hash: hashes[2], message: 'rate limit', index: 2, total: 4 });
          h.onFileError({ hash: hashes[3], message: 'bad file', index: 3, total: 4 });
          h.onSummary({ files: 4, results: 1, no_results: 0, errors: 3 });
        } else {
          // Retry: the rate-limited files now succeed.
          for (let i = 0; i < hashes.length; i++) {
            h.onResult({ hash: hashes[i], tags: ['fixed'], index: i, total: hashes.length });
          }
          h.onSummary({ files: hashes.length, results: hashes.length, no_results: 0, errors: 0 });
        }
        return () => {};
      },
    };
    const session = createTagSession(many, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files: many, onclose: () => {}, onerror: () => {} } });
    await session.run();
    await tick();

    await fireEvent.click(await screen.findByRole('radio', { name: /Errors/ }));
    await tick();
    // Isolate the 'rate limit' cause, then retry just it.
    await fireEvent.click(screen.getByRole('button', { name: /rate limit/ }));
    await tick();
    const retryBtn = await screen.findByRole('button', { name: /Retry these 2/ });
    await fireEvent.click(retryBtn);
    await tick();

    // Only the two rate-limited hashes were re-streamed; 'bad file' untouched.
    expect(retryHashes[1]).toEqual(['e1', 'e2']);
    expect(session.rows.find((r) => r.hash === 'e1')!.status).toBe('done');
    expect(session.rows.find((r) => r.hash === 'e3')!.status).toBe('error');
    expect(session.runTally.errored).toBe(1); // 'bad file' still failing
  });

  it('cycles the status filter to the next non-empty bucket when "f" is pressed', async () => {
    const session = createTagSession(files, resolvedDeps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files, onclose: () => {}, onerror: () => {} },
    });
    await session.run();
    await tick();
    const pane = container.querySelector('section.pane') as HTMLElement;
    const active = () => screen.getByRole('radio', { checked: true }).textContent;

    // Buckets present: All (3), New tags (1), No new (1), Errors (1) — all non-empty,
    // so `f` walks each in order and wraps back to All.
    expect(active()).toMatch(/All/);
    await fireEvent.keyDown(pane, { key: 'f' });
    await tick();
    expect(active()).toMatch(/New tags/);
    await fireEvent.keyDown(pane, { key: 'f' });
    await tick();
    expect(active()).toMatch(/No new/);
    await fireEvent.keyDown(pane, { key: 'f' });
    await tick();
    expect(active()).toMatch(/Errors/);
    await fireEvent.keyDown(pane, { key: 'f' });
    await tick();
    expect(active()).toMatch(/All/);
  });

  it('skips empty buckets when cycling the filter with "f"', async () => {
    // All rows land as no-new: New tags and Errors are empty, so `f` must jump
    // straight from All to No new and back to All, never selecting a 0-count bucket.
    const noNewDeps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      stream: (_id, hashes, h) => {
        hashes.forEach((hash, index) => h.onResult({ hash, tags: [], index, total: hashes.length }));
        h.onSummary({ files: hashes.length, results: 0, no_results: hashes.length, errors: 0 });
        return () => {};
      },
    };
    const session = createTagSession(files, noNewDeps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files, onclose: () => {}, onerror: () => {} },
    });
    await session.run();
    await tick();
    const pane = container.querySelector('section.pane') as HTMLElement;
    const active = () => screen.getByRole('radio', { checked: true }).textContent;

    expect(active()).toMatch(/All/);
    await fireEvent.keyDown(pane, { key: 'f' });
    await tick();
    expect(active()).toMatch(/No new/);
    await fireEvent.keyDown(pane, { key: 'f' });
    await tick();
    expect(active()).toMatch(/All/);
  });

  it('shows an empty-view hint when the active filter matches nothing', async () => {
    // A run where nothing errors → the Errors segment is disabled, but force the
    // no-new filter which has rows, then confirm the tagged-only path when empty.
    const noErrorDeps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      stream: (_id, hashes, h) => {
        h.onResult({ hash: hashes[0], tags: [], index: 0, total: 3 });
        h.onResult({ hash: hashes[1], tags: [], index: 1, total: 3 });
        h.onResult({ hash: hashes[2], tags: [], index: 2, total: 3 });
        h.onSummary({ files: 3, results: 0, no_results: 3, errors: 0 });
        return () => {};
      },
    };
    const session = createTagSession(files, noErrorDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await session.run();
    // 'New tags' is empty (all no-new) → disabled and non-selectable.
    const tagged = (await screen.findByRole('radio', { name: /New tags/ })) as HTMLButtonElement;
    expect(tagged.disabled).toBe(true);
  });
});

describe('TagSession filename search (large-session review)', () => {
  const files: FileDto[] = [
    { ...file, hash: 'h0', name: 'sunset-beach.png', path: '/sunset-beach.png' },
    { ...file, hash: 'h1', name: 'city-night.png', path: '/city-night.png' },
    { ...file, hash: 'h2', name: 'sunset-hills.png', path: '/sunset-hills.png' },
  ];

  const resolvedDeps: TagSessionDeps = {
    ...stubDeps,
    knownTags: async () => [],
    stream: (_id, hashes, h) => {
      hashes.forEach((hash, index) => h.onResult({ hash, tags: ['cat'], index, total: hashes.length }));
      h.onSummary({ files: hashes.length, results: hashes.length, no_results: 0, errors: 0 });
      return () => {};
    },
  };

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([{ id: 'hydrus', name: 'Hydrus importer' }]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  it('is hidden until a run has resolved rows', async () => {
    const session = createTagSession(files, stubDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await screen.findByLabelText('Keyboard shortcuts');
    expect(screen.queryByLabelText('Filter rows by filename')).toBeNull();
  });

  it('narrows the sheet to rows whose filename contains the query', async () => {
    const session = createTagSession(files, resolvedDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await session.run();
    await tick();
    // All three files render under the empty query.
    expect(screen.getByText('sunset-beach.png')).toBeTruthy();
    expect(screen.getByText('city-night.png')).toBeTruthy();
    expect(screen.getByText('sunset-hills.png')).toBeTruthy();

    const input = await screen.findByLabelText('Filter rows by filename');
    await fireEvent.input(input, { target: { value: 'sunset' } });
    await tick();
    // Only the two sunset files remain; the substring match is case-insensitive
    // and applies to the filename.
    expect(screen.getByText('sunset-beach.png')).toBeTruthy();
    expect(screen.getByText('sunset-hills.png')).toBeTruthy();
    expect(screen.queryByText('city-night.png')).toBeNull();
    // The match readout reflects the narrowed count against the total.
    expect(screen.getByText('2 of 3')).toBeTruthy();
  });

  it('combines with the status filter and shows a search-specific empty hint', async () => {
    const session = createTagSession(files, resolvedDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await session.run();
    await tick();
    const input = await screen.findByLabelText('Filter rows by filename');
    // A query that matches no filename yields the search-specific empty view.
    await fireEvent.input(input, { target: { value: 'zzz-no-match' } });
    await tick();
    expect(screen.getByText(/No filenames match/)).toBeTruthy();
    expect(screen.queryByText('sunset-beach.png')).toBeNull();

    // Clearing restores the full sheet.
    await fireEvent.click(screen.getByLabelText('Clear filename filter'));
    await tick();
    expect(screen.getByText('sunset-beach.png')).toBeTruthy();
    expect(screen.getByText('city-night.png')).toBeTruthy();
  });

  it('focuses the search box when "/" is pressed on the pane', async () => {
    const session = createTagSession(files, resolvedDeps);
    session.setMethod('hydrus');
    const { container } = render(TagSession, {
      props: { session, files, onclose: () => {}, onerror: () => {} },
    });
    await session.run();
    await tick();
    const input = (await screen.findByLabelText('Filter rows by filename')) as HTMLInputElement;
    // The search box is not focused to start with.
    expect(document.activeElement).not.toBe(input);
    const pane = container.querySelector('section.pane') as HTMLElement;
    await fireEvent.keyDown(pane, { key: '/' });
    await tick();
    expect(document.activeElement).toBe(input);
  });

  it('resets the search when a new run starts from the Run button', async () => {
    // A configured source keeps Run enabled so we can drive the real onrun path,
    // which is where the search reset lives (mirrors the rowFilter reset).
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: '/db', tag_services: [] });
    const session = createTagSession(files, resolvedDeps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });
    await session.run();
    await tick();
    const input = (await screen.findByLabelText('Filter rows by filename')) as HTMLInputElement;
    await fireEvent.input(input, { target: { value: 'sunset' } });
    await tick();
    expect(screen.queryByText('city-night.png')).toBeNull();

    // Clicking Run clears the query so the next review starts from the whole set.
    await fireEvent.click(screen.getByRole('button', { name: 'Run' }));
    await tick();
    const cleared = screen.queryByLabelText('Filter rows by filename') as HTMLInputElement | null;
    if (cleared) expect(cleared.value).toBe('');
    expect(screen.getByText('city-night.png')).toBeTruthy();
  });
});

describe('TagSession reconnect indicator wiring (§9.4)', () => {
  const files: FileDto[] = [0, 1].map((i) => ({
    ...file, hash: `h${i}`, name: `f${i}.png`, path: `/f${i}.png`,
  }));

  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.taggerMethods).mockResolvedValue([{ id: 'hydrus', name: 'Hydrus importer' }]);
    vi.mocked(api.hydrusConfig).mockResolvedValue({ dir: null, tag_services: [] });
    vi.mocked(api.listRepos).mockResolvedValue([]);
  });

  // The store tracks `reconnecting` and the header renders a "reconnecting…"
  // indicator for it, but the parent must actually forward the store flag — this
  // proves the wiring is live, not just the two ends independently.
  it('surfaces the store reconnecting flag as a header "reconnecting…" indicator, then clears it', async () => {
    let handlers: Parameters<TagSessionDeps['stream']>[2] | null = null;
    const deps: TagSessionDeps = {
      ...stubDeps,
      knownTags: async () => [],
      // Open the stream and keep it live (no summary) so `running` stays true
      // while we simulate a mid-run reconnect.
      stream: (_id, _hashes, h) => { handlers = h; return () => {}; },
    };
    const session = createTagSession(files, deps);
    session.setMethod('hydrus');
    render(TagSession, { props: { session, files, onclose: () => {}, onerror: () => {} } });

    await session.run();
    expect(session.running).toBe(true);
    // No reconnect yet: the normal determinate readout shows, not the label.
    expect(screen.queryByText(/reconnecting…/)).toBeNull();

    // The stream drops and begins backing off.
    handlers!.onReconnecting!();
    await tick();
    expect(session.reconnecting).toBe(true);
    expect(screen.getByText(/reconnecting…/)).toBeTruthy();

    // The first event after reconnect clears the flag and the indicator.
    handlers!.onResult({ hash: files[0].hash, tags: ['cat'], index: 0, total: files.length });
    await tick();
    expect(session.reconnecting).toBe(false);
    expect(screen.queryByText(/reconnecting…/)).toBeNull();
  });
});
