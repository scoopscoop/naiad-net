import { describe, it, expect, beforeEach, vi } from 'vitest';
import { createTabs } from './tabs.svelte';
import { createTagSession, type TagSessionDeps } from './tag-session.svelte';
import { DEFAULT_SORT, saveSort } from './gallery-sort';
import type { FileDto, TagSessionApplySummary } from './types';

const file = (hash: string, name: string): FileDto => ({
  hash,
  name,
  size: 1,
  path: `/${name}`,
  imported_at: 100,
  created_at: 80,
  modified_at: 90,
  mime: 'image/png',
});

describe('tabs store - uniform model', () => {
  beforeEach(() => localStorage.clear());

  it('starts with a single active empty gallery tab', () => {
    const t = createTabs();
    expect(t.list).toHaveLength(1);
    const g = t.activeGallery;
    expect(g).not.toBeNull();
    expect(g!.query).toBe('');
    expect(g!.files).toEqual([]);
    expect(g!.sort).toEqual(DEFAULT_SORT);
    expect(g!.scrollTop).toBe(0);
    expect(g!.focused).toBeNull();
    expect(t.activeDetail).toBeNull();
    expect(t.galleryCount).toBe(1);
  });

  it('restores the persisted sort as the initial sort of every gallery tab', () => {
    saveSort({ key: 'name', direction: 'asc' });
    // A fresh store (as on app reload) starts from the saved sort, not DEFAULT_SORT.
    const t = createTabs();
    expect(t.activeGallery!.sort).toEqual({ key: 'name', direction: 'asc' });
    expect(t.openGallery().sort).toEqual({ key: 'name', direction: 'asc' });
  });

  it('gallery tabs never share one sort object', () => {
    saveSort({ key: 'name', direction: 'asc' });
    const t = createTabs();
    const first = t.activeGallery!;
    const second = t.openGallery();
    second.sort = { key: 'size', direction: 'desc' };
    expect(first.sort).toEqual({ key: 'name', direction: 'asc' });
  });

  it('openGallery appends, activates, and returns the reactive tab', () => {
    const t = createTabs();
    const g = t.openGallery();
    expect(t.list).toHaveLength(2);
    expect(t.activeId).toBe(g.id);
    expect(t.galleryCount).toBe(2);
    g.query = 'character:samus';
    expect((t.list[1] as { query: string }).query).toBe('character:samus');
  });

  it('gallery tabs hold independent state', () => {
    const t = createTabs();
    const first = t.activeGallery!;
    first.query = 'a';
    first.scrollTop = 500;
    const second = t.openGallery();
    expect(second.query).toBe('');
    expect(second.scrollTop).toBe(0);
    expect(second.focused).toBeNull();
    expect(first.query).toBe('a');
  });

  it('displayGallery tracks the last-active gallery behind a detail tab (#55)', () => {
    const t = createTabs();
    const first = t.activeGallery!;
    const second = t.openGallery();

    // A detail opened from `second` keeps `second` as the displayed gallery.
    t.openDetail([file('a', 'a.png')], 0);
    expect(t.activeGallery).toBeNull();
    expect(t.displayGallery?.id).toBe(second.id);

    // Cycling back to a gallery makes it both active and displayed.
    t.activate(first.id);
    expect(t.displayGallery?.id).toBe(first.id);
  });

  it('displayGallery falls back to a remaining gallery when the displayed one closes', () => {
    const t = createTabs();
    const first = t.activeGallery!;
    const second = t.openGallery();
    t.openDetail([file('a', 'a.png')], 0);
    expect(t.displayGallery?.id).toBe(second.id);

    // Closing the displayed gallery while a detail tab is active must not
    // leave the grid without a gallery to show.
    t.close(second.id);
    expect(t.displayGallery?.id).toBe(first.id);
  });

  it('refuses to close the last remaining gallery tab', () => {
    const t = createTabs();
    const only = t.activeGallery!;
    t.close(only.id);
    expect(t.list).toHaveLength(1);
    expect(t.activeGallery).not.toBeNull();
  });

  it('closes a gallery tab when another gallery remains', () => {
    const t = createTabs();
    const first = t.activeGallery!;
    t.openGallery();
    t.close(first.id);
    expect(t.galleryCount).toBe(1);
    expect(t.list.find((x) => x.id === first.id)).toBeUndefined();
  });

  it('still refuses when only detail tabs would remain', () => {
    const t = createTabs();
    const g = t.activeGallery!;
    t.openDetail([file('a', 'a.png')], 0);
    t.close(g.id);
    expect(t.galleryCount).toBe(1);
  });

  it('openDetail appends a tab and activates it', () => {
    const t = createTabs();
    t.openDetail([file('a', 'a.png')], 0);
    expect(t.activeGallery).toBeNull();
    expect(t.activeDetail?.file.hash).toBe('a');
  });

  it('closing the active detail tab falls back to the right neighbour, else left', () => {
    const t = createTabs();
    t.openDetail([file('a', 'a.png')], 0);
    t.openDetail([file('b', 'b.png')], 0);
    t.openDetail([file('c', 'c.png')], 0);
    const [, b] = t.list.filter((x) => x.kind === 'detail');
    t.activate(b.id);
    t.close(b.id);
    expect(t.activeDetail?.file.hash).toBe('c');
    t.close(t.activeId);
    expect(t.activeDetail?.file.hash).toBe('a');
  });

  it('closing the only detail tab returns to a gallery tab', () => {
    const t = createTabs();
    t.openDetail([file('a', 'a.png')], 0);
    t.close(t.activeId);
    expect(t.activeGallery).not.toBeNull();
  });

  it('closing an inactive tab leaves the active tab unchanged', () => {
    const t = createTabs();
    t.openDetail([file('a', 'a.png')], 0);
    const a = t.activeId;
    t.openDetail([file('b', 'b.png')], 0);
    t.close(a);
    expect(t.activeDetail?.file.hash).toBe('b');
  });

  it('cycle wraps in both directions', () => {
    const t = createTabs();
    const g = t.activeGallery!;
    t.openDetail([file('a', 'a.png')], 0);
    const d = t.activeId;
    t.cycle(1);
    expect(t.activeId).toBe(g.id);
    t.cycle(-1);
    expect(t.activeId).toBe(d);
  });

  it('activateAt clamps out-of-range indices', () => {
    const t = createTabs();
    const g = t.activeGallery!;
    t.openDetail([file('a', 'a.png')], 0);
    const d = t.activeId;
    t.activateAt(0);
    expect(t.activeId).toBe(g.id);
    t.activateAt(99);
    expect(t.activeId).toBe(d);
    t.activateAt(-5);
    expect(t.activeId).toBe(g.id);
  });

  it('activateLast activates the rightmost tab', () => {
    const t = createTabs();
    t.openDetail([file('a', 'a.png')], 0);
    const d = t.activeId;
    t.activateAt(0);
    t.activateLast();
    expect(t.activeId).toBe(d);
  });

  it('activate ignores unknown ids', () => {
    const t = createTabs();
    const before = t.activeId;
    t.activate(9999);
    expect(t.activeId).toBe(before);
  });

  it('findByHash locates an open detail tab', () => {
    const t = createTabs();
    t.openDetail([file('a', 'a.png')], 0);
    expect(t.findByHash('a')?.file.name).toBe('a.png');
    expect(t.findByHash('zzz')).toBeUndefined();
  });

  it('openDetail snapshots the list, clamps the index, next/prev clamp at ends', () => {
    const t = createTabs();
    const files = [file('a', 'a.png'), file('b', 'b.png'), file('c', 'c.png')];
    t.openDetail(files, 99);
    expect(t.activeDetail?.file.hash).toBe('c');
    t.next();
    expect(t.activeDetail?.file.hash).toBe('c');
    t.prev();
    t.prev();
    expect(t.activeDetail?.file.hash).toBe('a');
    t.prev();
    expect(t.activeDetail?.file.hash).toBe('a');
  });

  it('openDetail with background appends without activating', () => {
    const t = createTabs();
    const g = t.activeGallery!;
    t.openDetail([file('a', 'a.png')], 0, { background: true });
    expect(t.list).toHaveLength(2);
    expect(t.list[1].kind).toBe('detail');
    expect(t.activeId).toBe(g.id);
    expect(t.activeDetail).toBeNull();
  });

  it('openDetail without background still activates', () => {
    const t = createTabs();
    t.openDetail([file('a', 'a.png')], 0);
    expect(t.activeDetail).not.toBeNull();
  });

  it('a fresh gallery tab is not loading', () => {
    const t = createTabs();
    const g = t.list[0];
    expect(g.kind === 'gallery' && g.loading).toBe(false);
  });

  it('openTagSession appends and activates a tag-session tab', () => {
    const t = createTabs();
    t.openTagSession([{ hash: 'a', name: 'a.png', size: 1, path: 'C:/a.png', imported_at: 0, created_at: null, modified_at: null, mime: null }]);
    expect(t.activeTagSession?.kind).toBe('tag-session');
    expect(t.activeTagSession?.files.map((f) => f.hash)).toEqual(['a']);
  });

  it('close() calls session.cancel() when closing a tag-session tab', () => {
    const t = createTabs();
    t.openTagSession([{ hash: 'a', name: 'a.png', size: 1, path: 'C:/a.png', imported_at: 0, created_at: null, modified_at: null, mime: null }]);
    const tab = t.activeTagSession!;
    const cancelSpy = vi.spyOn(tab.session, 'cancel');
    t.close(tab.id);
    expect(cancelSpy).toHaveBeenCalledOnce();
    expect(t.activeTagSession).toBeNull();
  });

  // ---
  // Close-confirm guardrail tests (#1, #3 regression + new behaviour from the
  // Tier-1 review).
  // ---

  const sessionFile = { hash: 'a', name: 'a.png', size: 1, path: 'C:/a.png', imported_at: 0, created_at: null, modified_at: null, mime: null };

  it('(a) requestClose on a dirty session sets pendingClose without closing', () => {
    const t = createTabs();
    t.openTagSession([sessionFile]);
    const tab = t.activeTagSession!;
    // Inject a proposal so the session is dirty.
    (tab.session.rows[0] as any).proposals = [{ tag: 't', origin: 'p', selectionIndex: 0, vetoed: false }];
    t.requestClose(tab.id);
    expect(t.pendingClose).toBe(tab.id);
    expect(t.activeTagSession).not.toBeNull();
  });

  it('(a) confirmClose closes the tab and clears pendingClose', () => {
    const t = createTabs();
    t.openTagSession([sessionFile]);
    const tab = t.activeTagSession!;
    (tab.session.rows[0] as any).proposals = [{ tag: 't', origin: 'p', selectionIndex: 0, vetoed: false }];
    t.requestClose(tab.id);
    expect(t.pendingClose).toBe(tab.id);
    t.confirmClose();
    expect(t.pendingClose).toBeNull();
    expect(t.list.find((x) => x.id === tab.id)).toBeUndefined();
  });

  it('(a) cancelClose keeps the tab open and clears pendingClose', () => {
    const t = createTabs();
    t.openTagSession([sessionFile]);
    const tab = t.activeTagSession!;
    (tab.session.rows[0] as any).proposals = [{ tag: 't', origin: 'p', selectionIndex: 0, vetoed: false }];
    t.requestClose(tab.id);
    t.cancelClose();
    expect(t.pendingClose).toBeNull();
    expect(t.list.find((x) => x.id === tab.id)).toBeDefined();
  });

  it('(b) requestClose on a clean session (no proposals, not running) closes immediately', () => {
    const t = createTabs();
    t.openTagSession([sessionFile]);
    const tab = t.activeTagSession!;
    // Session starts idle with no proposals — clean.
    t.requestClose(tab.id);
    expect(t.pendingClose).toBeNull();
    expect(t.list.find((x) => x.id === tab.id)).toBeUndefined();
  });

  it('(c) partial-apply state (applied=true + failedBatches non-empty) is considered dirty [regression #1]', async () => {
    // Drive a real createTagSession to partial-apply state (one plugin succeeds,
    // one fails), then inject it into a tab so requestClose sees the real flags.
    // We cannot use vi.spyOn with a getter accessor on $state-proxied objects (Svelte
    // rejects Object.defineProperty with accessor descriptors); the real-API route is
    // the only reliable approach.
    const calls: { pluginId: string; handlers: any }[] = [];
    const stream: TagSessionDeps['stream'] = (pluginId, _hashes, handlers) => {
      calls.push({ pluginId, handlers });
      return () => {};
    };
    const apply = vi.fn(async (pluginId: string): Promise<TagSessionApplySummary> => {
      if (pluginId === 'bad') throw new Error('bad');
      return { files: 1, mappings_applied: 1, skipped: 0, service_id: 1, origin: 'good' };
    });
    const session = createTagSession(
      [sessionFile],
      { stream, apply, unapply: vi.fn(), knownTags: vi.fn(async () => []) },
    );
    session.setMethods(['good', 'bad']);
    await session.run();
    const cGood = calls.find((c) => c.pluginId === 'good')!;
    const cBad  = calls.find((c) => c.pluginId === 'bad')!;
    cGood.handlers.onResult({ hash: sessionFile.hash, tags: ['tg'], index: 1, total: 1 });
    cBad.handlers.onResult({ hash: sessionFile.hash, tags: ['tb'], index: 1, total: 1 });
    cGood.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    cBad.handlers.onSummary({ files: 1, results: 1, no_results: 0, errors: 0 });
    await session.apply(); // good succeeds, bad fails → applied=true, failedBatches.length=1

    expect(session.applied).toBe(true);
    expect(session.failedBatches).toHaveLength(1);

    // Inject the real partial-apply session into a tab.
    const t = createTabs();
    t.openTagSession([sessionFile]);
    const tab = t.activeTagSession!;
    // Replacing the session reference works through the $state proxy (plain assignment,
    // not Object.defineProperty — Svelte allows this).
    (tab as any).session = session;

    t.requestClose(tab.id);
    // failedBatches non-empty → dirty → must require confirmation.
    expect(t.pendingClose).toBe(tab.id);
  });

  it('(d) requestClose while pendingClose is already set does not repoint the modal [#3]', () => {
    const t = createTabs();
    t.openTagSession([sessionFile]);
    const first = t.activeTagSession!;
    (first.session.rows[0] as any).proposals = [{ tag: 't', origin: 'p', selectionIndex: 0, vetoed: false }];

    // Open a second dirty session tab.
    t.openTagSession([{ ...sessionFile, hash: 'b' }]);
    const second = t.activeTagSession!;
    (second.session.rows[0] as any).proposals = [{ tag: 'u', origin: 'p', selectionIndex: 0, vetoed: false }];

    // Request close on first — sets pendingClose.
    t.requestClose(first.id);
    expect(t.pendingClose).toBe(first.id);

    // A second requestClose on the second tab must not repoint.
    t.requestClose(second.id);
    expect(t.pendingClose).toBe(first.id);
  });
});
