import { describe, expect, it, vi } from 'vitest';
import { runImport } from './rail-import';
import type { ImportDeps, LocalPin } from './rail-import';
import type { SavedSearchRow } from './types';

function makeDeps(overrides: Partial<ImportDeps> = {}): ImportDeps {
  return {
    loadLocal: () => [],
    listRemote: vi.fn().mockResolvedValue([]),
    createRemote: vi.fn().mockResolvedValue({ id: 1, name: 'x', query: 'x' } as SavedSearchRow),
    removeLocalKey: vi.fn(),
    ...overrides,
  };
}

describe('runImport', () => {
  it('is a no-op when both local and remote are empty', async () => {
    const deps = makeDeps();
    await runImport(deps);
    expect(deps.createRemote).not.toHaveBeenCalled();
    expect(deps.removeLocalKey).not.toHaveBeenCalled();
  });

  it('removes the local key when remote already has data (without posting)', async () => {
    const remote: SavedSearchRow[] = [{ id: 1, name: 'existing', query: 'existing' }];
    const deps = makeDeps({
      loadLocal: () => [{ name: 'local', query: 'local' }],
      listRemote: vi.fn().mockResolvedValue(remote),
    });
    await runImport(deps);
    expect(deps.createRemote).not.toHaveBeenCalled();
    expect(deps.removeLocalKey).toHaveBeenCalledTimes(1);
  });

  it('posts each local pin in order and removes the key on full success', async () => {
    const local: LocalPin[] = [
      { name: 'a', query: 'a' },
      { name: 'b', query: 'b' },
    ];
    const deps = makeDeps({ loadLocal: () => local });
    await runImport(deps);
    expect(deps.createRemote).toHaveBeenNthCalledWith(1, 'a', 'a');
    expect(deps.createRemote).toHaveBeenNthCalledWith(2, 'b', 'b');
    expect(deps.removeLocalKey).toHaveBeenCalledTimes(1);
  });

  it('leaves the local key when a post fails (partial failure)', async () => {
    const local: LocalPin[] = [
      { name: 'ok', query: 'ok' },
      { name: 'fail', query: 'fail' },
    ];
    let calls = 0;
    const createRemote = vi.fn().mockImplementation(async () => {
      calls++;
      if (calls === 2) throw new Error('network error');
      return { id: calls, name: 'x', query: 'x' };
    });
    const deps = makeDeps({ loadLocal: () => local, createRemote });
    await expect(runImport(deps)).rejects.toThrow('network error');
    expect(deps.removeLocalKey).not.toHaveBeenCalled();
  });

  it('is a no-op when local is empty even if remote is also empty', async () => {
    const deps = makeDeps({ loadLocal: () => [] });
    await runImport(deps);
    expect(deps.createRemote).not.toHaveBeenCalled();
    expect(deps.removeLocalKey).not.toHaveBeenCalled();
  });
});
