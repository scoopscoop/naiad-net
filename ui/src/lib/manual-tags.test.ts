import { describe, it, expect, vi } from 'vitest';
import { createTagSession } from './tag-session.svelte';
import { tagData } from './tag-data.svelte';
import type { FileDto } from './types';

const files = (count: number): FileDto[] => Array.from({ length: count }, (_, i) => ({
  hash: `hash${i}`, name: `${i}.png`, path: `/${i}.png`, size: 1,
  imported_at: 0, created_at: null, modified_at: null, mime: null,
}));

describe('manual tag batches', () => {
  it('captures the tag and files, blocks duplicate starts and advances between bounded batches', async () => {
    let finish!: (response: Response) => void;
    const bodies: Array<{ hashes: string[]; tag: string }> = [];
    vi.stubGlobal('fetch', vi.fn((_url: string, init: RequestInit) => {
      bodies.push(JSON.parse(init.body as string));
      return new Promise<Response>((resolve) => { finish = resolve; });
    }));
    const original = files(257);
    const session = createTagSession(original);
    const manual = session.manual;
    manual.tag = ' test:bulk ';
    const run = manual.add();
    expect(manual.busy).toBe(true);
    expect(manual.done).toBe(0);
    expect(manual.total).toBe(257);
    expect(bodies[0].hashes).toHaveLength(256);
    original[256].hash = 'changed';
    manual.tag = 'test:next';
    await manual.add();
    expect(bodies).toHaveLength(1);
    session.setMethod('repo');
    await session.run();
    expect(session.running).toBe(false);
    finish(Response.json({ files: 256, added: 250, tag: 'test:bulk' }));
    await vi.waitFor(() => expect(bodies).toHaveLength(2));
    expect(manual.done).toBe(256);
    expect(bodies[1]).toEqual({ hashes: ['hash256'], tag: 'test:bulk' });
    finish(Response.json({ files: 1, added: 1, tag: 'test:bulk' }));
    await run;
    expect(manual.busy).toBe(false);
    expect(manual.done).toBe(257);
    expect(manual.message).toContain('251 files');
    expect(manual.message).toContain('6 already tagged');
    expect(manual.tag).toBe('test:next');
  });

  it('keeps input and refreshes confirmed changes on partial failure so retry is safe', async () => {
    let call = 0;
    vi.stubGlobal('fetch', vi.fn(async () => {
      if (++call === 1) return Response.json({ files: 256, added: 256, tag: 'test:bulk' });
      return new Response('database unavailable', { status: 500 });
    }));
    const manual = createTagSession(files(257)).manual;
    const before = tagData.tick;
    manual.tag = 'test:bulk';
    await manual.add();
    expect(manual.busy).toBe(false);
    expect(manual.done).toBe(256);
    expect(manual.error).toContain('256/257');
    expect(manual.error).toContain('retry');
    expect(manual.tag).toBe('test:bulk');
    expect(tagData.tick).toBeGreaterThan(before);
  });

  it('ignores blank input, empty sessions, and attempts during a tagger run', async () => {
    const fetch = vi.fn();
    vi.stubGlobal('fetch', fetch);
    const empty = createTagSession([]).manual;
    empty.tag = 'test:bulk';
    await empty.add();
    const session = createTagSession(files(1), {
      knownTags: async () => [], stream: () => () => {}, apply: vi.fn(), unapply: vi.fn(),
    });
    session.manual.tag = '   ';
    await session.manual.add();
    session.setMethod('repo');
    const run = session.run();
    session.manual.tag = 'test:bulk';
    await session.manual.add();
    expect(fetch).not.toHaveBeenCalled();
    session.cancel();
    await run;
  });
});
