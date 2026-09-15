import { describe, expect, it, vi } from 'vitest';
import {
  buildTileMenu,
  buildTagMenu,
  buildBackgroundMenu,
  buildRawTagMenu,
  type MenuItem,
  type MenuList,
} from './menu-items';
import type { FileDto } from './types';

const file = (h: string): FileDto => ({
  hash: h, name: `${h}.png`, size: 1, path: `C:/img/${h}.png`,
  imported_at: 0, created_at: null, modified_at: null, mime: null,
});
const ids = (m: MenuList) => m.map((e) => (e === 'separator' ? 'separator' : e.id));
const item = (m: MenuList, id: string) => m.find((e): e is MenuItem => e !== 'separator' && e.id === id)!;

describe('buildTileMenu', () => {
  const actions = {
    onOpen: vi.fn(), onQuickLook: vi.fn(), onPullTags: vi.fn(), onPushTags: vi.fn(),
    onCopyHashes: vi.fn(), onCopyPaths: vi.fn(), onTagFiles: vi.fn(),
  };

  it('buildTileMenu omits push-tags with no repos and places it after pull-tags', () => {
    const acts = { ...actions, onPushTags: vi.fn() };
    expect(ids(buildTileMenu([file('a')], acts))).not.toContain('push-tags');
    const m = buildTileMenu([file('a')], acts, 2);
    expect(ids(m)).toEqual([
      'open', 'quick-look', 'pull-tags', 'push-tags', 'tag-files',
      'separator', 'copy-hash', 'copy-path',
    ]);
    expect(item(m, 'push-tags').label).toBe('Push tags…');
    expect(item(buildTileMenu([file('a'), file('b')], acts, 1), 'push-tags').label)
      .toBe('Push tags… (2)');
  });

  it('buildTileMenu still works with repoCount omitted', () => {
    const acts = { ...actions, onPushTags: vi.fn() };
    expect(() => buildTileMenu([file('a')], acts)).not.toThrow();
  });

  it('singular labels for one target, no reject item', () => {
    const m = buildTileMenu([file('a')], actions);
    expect(ids(m)).toEqual(['open', 'quick-look', 'pull-tags', 'tag-files', 'separator', 'copy-hash', 'copy-path']);
    expect(item(m, 'pull-tags').label).toBe('Pull tags');
    expect(item(m, 'copy-hash').label).toBe('Copy hash');
    expect(item(m, 'copy-path').label).toBe('Copy path');
    expect(m.some((e) => e !== 'separator' && e.id.includes('reject'))).toBe(false);
  });

  it('plural count labels for many targets', () => {
    const m = buildTileMenu([file('a'), file('b'), file('c')], actions);
    expect(item(m, 'pull-tags').label).toBe('Pull tags — 3 files');
    expect(item(m, 'copy-hash').label).toBe('Copy 3 hashes');
    expect(item(m, 'copy-path').label).toBe('Copy 3 paths');
  });

  it('wires onselect to the actions', () => {
    const m = buildTileMenu([file('a')], actions);
    item(m, 'open').onselect();
    item(m, 'copy-path').onselect();
    expect(actions.onOpen).toHaveBeenCalledOnce();
    expect(actions.onCopyPaths).toHaveBeenCalledOnce();
  });

  it('includes a tag-files item with the selection count', () => {
    const m1 = buildTileMenu([file('a')], actions);
    expect(item(m1, 'tag-files').label).toBe('Tag files… (1)');
    const m3 = buildTileMenu([file('a'), file('b'), file('c')], actions);
    expect(item(m3, 'tag-files').label).toBe('Tag files… (3)');
    item(m3, 'tag-files').onselect();
    expect(actions.onTagFiles).toHaveBeenCalledOnce();
  });
});

describe('buildTagMenu file-scoped', () => {
  const actions = { onSearch: vi.fn(), onCopy: vi.fn(), onHide: vi.fn(), onRemove: vi.fn() };

  it('pulled presence: search, copy, separator, hide, remove(danger,last)', () => {
    const m = buildTagMenu('series:x', 'pulled', 'file', false, actions);
    expect(ids(m)).toEqual(['tag-search', 'tag-copy', 'separator', 'tag-hide', 'tag-remove']);
    expect(item(m, 'tag-remove').danger).toBe(true);
    expect(item(m, 'tag-hide').disabled).toBeFalsy();
    expect(item(m, 'tag-remove').disabled).toBeFalsy();
  });

  it('non-pulled presence omits hide', () => {
    const m = buildTagMenu('character:x', 'local', 'file', false, actions);
    expect(ids(m)).toEqual(['tag-search', 'tag-copy', 'separator', 'tag-remove']);
    expect(m.some((e) => e !== 'separator' && e.id === 'tag-hide')).toBe(false);
  });

  it("presence 'both' omits hide (hide is pulled-only per spec §6.2)", () => {
    const actions = { onSearch: vi.fn(), onCopy: vi.fn(), onHide: vi.fn(), onRemove: vi.fn() };
    const m = buildTagMenu('series:x', 'both', 'file', false, actions);
    expect(ids(m)).toEqual(['tag-search', 'tag-copy', 'separator', 'tag-remove']);
  });

  it('while mutating, hide and remove are disabled but search/copy are not', () => {
    const m = buildTagMenu('series:x', 'pulled', 'file', true, actions);
    expect(item(m, 'tag-hide').disabled).toBe(true);
    expect(item(m, 'tag-remove').disabled).toBe(true);
    expect(item(m, 'tag-search').disabled).toBeFalsy();
    expect(item(m, 'tag-copy').disabled).toBeFalsy();
  });

  it('wires hide/remove/search/copy to the actions', () => {
    const m = buildTagMenu('series:x', 'pulled', 'file', false, actions);
    item(m, 'tag-search').onselect();
    item(m, 'tag-copy').onselect();
    item(m, 'tag-hide').onselect();
    item(m, 'tag-remove').onselect();
    expect(actions.onSearch).toHaveBeenCalledOnce();
    expect(actions.onCopy).toHaveBeenCalledOnce();
    expect(actions.onHide).toHaveBeenCalledOnce();
    expect(actions.onRemove).toHaveBeenCalledOnce();
  });

  it('file tag menu includes a Relations… row before the separator; catalog omits it', () => {
    const relActions = {
      onSearch: () => {}, onCopy: () => {}, onHide: () => {}, onRemove: () => {},
      onRelations: () => {},
    };
    const fileMenu = buildTagMenu('character:samus', 'local', 'file', false, relActions);
    const fileIds = ids(fileMenu);
    expect(fileIds).toContain('tag-relations');
    expect(fileIds.indexOf('tag-relations')).toBeLessThan(fileIds.indexOf('separator'));
    const catalog = buildTagMenu('character:samus', 'local', 'catalog', false, relActions);
    expect(ids(catalog)).not.toContain('tag-relations');
  });

  const tagActions = () => ({
    onSearch: vi.fn(), onCopy: vi.fn(), onHide: vi.fn(), onRemove: vi.fn(),
    onRelations: vi.fn(), onPush: vi.fn(), onPushDialog: vi.fn(),
  });

  it('no push rows when no repos are subscribed', () => {
    const m = buildTagMenu('character:samus', 'local', 'file', false, tagActions(), []);
    expect(ids(m).some((i) => i.startsWith('tag-push'))).toBe(false);
  });

  it('no push rows for a pulled or both tag — it is already upstream', () => {
    for (const presence of ['pulled', 'both'] as const) {
      const m = buildTagMenu('character:samus', presence, 'file', false, tagActions(), ['ptr']);
      expect(ids(m).some((i) => i.startsWith('tag-push'))).toBe(false);
    }
  });

  it('one row per repo, in order, at 1-3 repos', () => {
    const a = tagActions();
    const m = buildTagMenu('character:samus', 'local', 'file', false, a, ['ptr', 'vps']);
    expect(ids(m)).toEqual([
      'tag-search', 'tag-copy', 'tag-relations',
      'tag-push-ptr', 'tag-push-vps',
      'separator', 'tag-remove',
    ]);
    expect(item(m, 'tag-push-ptr').label).toBe('Push to ptr ↑');
    item(m, 'tag-push-vps').onselect();
    expect(a.onPush).toHaveBeenCalledWith('vps');
  });

  it('a single dialog row past the repo limit', () => {
    const a = tagActions();
    const m = buildTagMenu('character:samus', 'local', 'file', false, a, [
      'r1', 'r2', 'r3', 'r4',
    ]);
    expect(ids(m).filter((i) => i.startsWith('tag-push'))).toEqual(['tag-push']);
    expect(item(m, 'tag-push').label).toBe('Push tags… ↑');
    item(m, 'tag-push').onselect();
    expect(a.onPushDialog).toHaveBeenCalled();
  });

  it('a repo already pushed to renders as an explained dead row', () => {
    const m = buildTagMenu(
      'character:samus', 'local', 'file', false, tagActions(), ['ptr', 'vps'], ['ptr'],
    );
    expect(item(m, 'tag-push-ptr').disabled).toBe(true);
    expect(item(m, 'tag-push-ptr').hint).toBe('pushed');
    expect(item(m, 'tag-push-vps').disabled).toBe(false);
  });

  it('mutating gates the push rows like hide and remove', () => {
    const m = buildTagMenu('character:samus', 'local', 'file', true, tagActions(), ['ptr']);
    expect(item(m, 'tag-push-ptr').disabled).toBe(true);
    expect(item(m, 'tag-remove').disabled).toBe(true);
  });

  it('push rows sit after relations and before the destructive block', () => {
    const m = buildTagMenu('character:samus', 'local', 'file', false, tagActions(), ['ptr']);
    const order = ids(m);
    expect(order.indexOf('tag-push-ptr')).toBeGreaterThan(order.indexOf('tag-relations'));
    expect(order.indexOf('tag-push-ptr')).toBeLessThan(order.indexOf('separator'));
    expect(order[order.length - 1]).toBe('tag-remove');
  });

  it('buildTagMenu still works with the new parameters omitted', () => {
    expect(() =>
      buildTagMenu('character:samus', 'local', 'file', false, {
        onSearch: vi.fn(), onCopy: vi.fn(),
      }),
    ).not.toThrow();
  });
});

describe('buildTagMenu catalog-scoped', () => {
  it('is exactly search + copy', () => {
    const actions = { onSearch: vi.fn(), onCopy: vi.fn() };
    const m = buildTagMenu('series:x', 'both', 'catalog', false, actions);
    expect(ids(m)).toEqual(['tag-search', 'tag-copy']);
  });
});

describe('buildRawTagMenu', () => {
  it('one inert provenance row per stored mapping, then Copy', () => {
    const actions = { onCopy: vi.fn() };
    const m = buildRawTagMenu('anthro', [
      { tag: 'anthro', service: 'my tags', status: 'current' },
      { tag: 'anthro', service: 'vps', status: 'deleted' },
    ], actions);
    expect(ids(m)).toEqual(['raw-svc-0', 'raw-svc-1', 'separator', 'tag-copy']);
    expect(item(m, 'raw-svc-0').label).toBe('my tags');
    expect(item(m, 'raw-svc-0').disabled).toBe(true);
    // `current` is the norm and stays silent; anything else surfaces as hint.
    expect(item(m, 'raw-svc-0').hint).toBeUndefined();
    expect(item(m, 'raw-svc-1').label).toBe('vps');
    expect(item(m, 'raw-svc-1').hint).toBe('deleted');
    item(m, 'tag-copy').onselect();
    expect(actions.onCopy).toHaveBeenCalledOnce();
  });
});

describe('buildBackgroundMenu', () => {
  it('select-all disabled with no files, refresh always enabled', () => {
    const actions = { onSelectAll: vi.fn(), onRefresh: vi.fn() };
    const empty = buildBackgroundMenu(0, actions);
    expect(ids(empty)).toEqual(['select-all', 'refresh']);
    expect(item(empty, 'select-all').disabled).toBe(true);
    const some = buildBackgroundMenu(5, actions);
    expect(item(some, 'select-all').disabled).toBeFalsy();
    item(some, 'refresh').onselect();
    expect(actions.onRefresh).toHaveBeenCalledOnce();
    item(some, 'select-all').onselect();
    expect(actions.onSelectAll).toHaveBeenCalledOnce();
  });
});
