/** Regression for the "applied 0 tags" trap: the default (real) deps must dedup
 *  proposals against raw stored mappings, not just display tags. Display is
 *  sibling-canonicalized, so a stored raw spelling (`anthro`, displayed as
 *  `anthropomorphism`) used to propose as "new" forever while apply upserted 0
 *  rows. */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import * as api from './api';
import { createTagSession } from './tag-session.svelte';
import type { FileDto } from './types';

vi.mock('./api', async (importOriginal) => {
  const actual = await importOriginal<typeof api>();
  return {
    ...actual,
    tagsDetailed: vi.fn(),
    fileTagsRaw: vi.fn(),
    taggerKnownTags: vi.fn(),
    tagSessionStream: vi.fn(),
    applyTagSession: vi.fn(),
  };
});

const file: FileDto = {
  hash: 'abc123', name: 'a.png', size: 1, path: '/a.png',
  imported_at: 0, created_at: null, modified_at: null, mime: null,
};

describe('tag-session real deps dedup', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.tagsDetailed).mockResolvedValue([
      { tag: 'anthropomorphism', presence: 'both', services: ['vps'], relations: true },
    ]);
    vi.mocked(api.fileTagsRaw).mockResolvedValue([
      { tag: 'anthro', service: 'my tags', status: 'current' },
      { tag: 'anthro', service: 'vps', status: 'current' },
    ]);
    // The raw ∪ display union is computed server-side by the batched endpoint
    // now (tagger_known_tags_batch_returns_stored_tags in server.rs); the real
    // deps must consume its map for dedup. `anthro` here is the stored raw
    // spelling that display alone would miss.
    vi.mocked(api.taggerKnownTags).mockResolvedValue({
      [file.hash]: ['anthropomorphism', 'anthro'],
    });
    vi.mocked(api.tagSessionStream).mockImplementation((_plugin, _hashes, handlers) => {
      handlers.onResult({ hash: file.hash, tags: ['anthro', 'brand new tag'], index: 1, total: 1 });
      handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
      return () => {};
    });
  });

  it('a raw-stored spelling counts as already present; only truly-new tags propose', async () => {
    const session = createTagSession([file]);
    session.setMethod('hydrus');
    await session.run();
    expect(api.taggerKnownTags).toHaveBeenCalledWith([file.hash]);
    const row = session.rows[0];
    // `anthro` is a stored raw row (invisible in display) — already present.
    expect(row.knownAllCount).toBe(1);
    expect(row.proposals.map((p) => p.tag)).toEqual(['brand new tag']);
  });
});

describe('tag-session real deps multi-plugin wiring', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(api.tagsDetailed).mockResolvedValue([]);
    vi.mocked(api.fileTagsRaw).mockResolvedValue([]);
    vi.mocked(api.tagSessionStream).mockImplementation((_plugin, _hashes, handlers) => {
      handlers.onSummary({ files: 1, results: 0, no_results: 1, errors: 0 });
      return () => {};
    });
    vi.mocked(api.applyTagSession).mockResolvedValue({
      files: 0, mappings_applied: 0, skipped: 0, service_id: 1, origin: null,
    });
  });

  it('setMethod still works via real deps — one tagSessionStream call per run', async () => {
    const session = createTagSession([file]);
    session.setMethod('plug-a');
    await session.run();
    expect(api.tagSessionStream).toHaveBeenCalledTimes(1);
    expect(api.tagSessionStream).toHaveBeenCalledWith('plug-a', [file.hash], expect.any(Object), null);
  });

  it('two selected methods → two tagSessionStream calls, one per plugin', async () => {
    const session = createTagSession([file]);
    session.setMethods(['plug-a', 'plug-b']);
    await session.run();
    expect(api.tagSessionStream).toHaveBeenCalledTimes(2);
    const ids = vi.mocked(api.tagSessionStream).mock.calls.map((c) => c[0]).sort();
    expect(ids).toEqual(['plug-a', 'plug-b']);
  });

  it('apply with two selected plugins → two applyTagSession calls, one per plugin', async () => {
    // Set up a stream that delivers one tag per plugin
    vi.mocked(api.tagSessionStream).mockImplementation((pluginId, _hashes, handlers) => {
      handlers.onResult({
        hash: file.hash,
        tags: [pluginId === 'plug-a' ? 'tag-a' : 'tag-b'],
        index: 1,
        total: 1,
      });
      handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
      return () => {};
    });
    const session = createTagSession([file]);
    session.setMethods(['plug-a', 'plug-b']);
    await session.run();
    await session.apply();
    expect(api.applyTagSession).toHaveBeenCalledTimes(2);
    const calledIds = vi.mocked(api.applyTagSession).mock.calls.map((c) => c[0]).sort();
    expect(calledIds).toEqual(['plug-a', 'plug-b']);
  });
});
