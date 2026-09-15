/**
 * Unit tests for the saved-searches rune store.
 * Uses vi.resetModules() + dynamic import to get a fresh module (and thus
 * fresh $state) for every test, avoiding inter-test state leak.
 */
import { beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('./api', () => ({
  listSavedSearches: vi.fn(),
  createSavedSearch: vi.fn(),
  deleteSavedSearch: vi.fn(),
  reorderSavedSearches: vi.fn(),
}));

// Dynamically imported each test so $state starts fresh.
type Store = typeof import('./saved-searches.svelte').savedSearches;
let savedSearches: Store;

// Re-import api to get the mocked references (same mock instance is preserved
// after resetModules because vi.mock is persistent).
import * as apiStatic from './api';

beforeEach(async () => {
  vi.resetModules();
  vi.clearAllMocks();

  // Default: empty list, successful mutations.
  vi.mocked(apiStatic.listSavedSearches).mockResolvedValue([]);
  vi.mocked(apiStatic.createSavedSearch).mockResolvedValue({ id: 1, name: 'x', query: 'x' });
  vi.mocked(apiStatic.deleteSavedSearch).mockResolvedValue(undefined);

  const mod = await import('./saved-searches.svelte');
  savedSearches = mod.savedSearches;
});

describe('savedSearches store', () => {
  it('trims and returns early on empty query (toggle)', async () => {
    await savedSearches.toggle('   ');
    expect(apiStatic.createSavedSearch).not.toHaveBeenCalled();
    expect(apiStatic.deleteSavedSearch).not.toHaveBeenCalled();
  });

  it('trims and returns early on empty query (create)', async () => {
    const result = await savedSearches.create('', '  ');
    // Returns a sentinel "empty" row or null — implementation returns early.
    // We just care that createSavedSearch was NOT called.
    expect(apiStatic.createSavedSearch).not.toHaveBeenCalled();
    void result; // shape irrelevant, no-op path
  });

  it('sequential dedupe: second create of same trimmed query does not POST', async () => {
    // Seed the list so the store knows the query already exists.
    vi.mocked(apiStatic.listSavedSearches).mockResolvedValue([
      { id: 1, name: 'creator:mika', query: 'creator:mika' },
    ]);
    await savedSearches.refresh();

    await savedSearches.create('creator:mika', 'creator:mika');
    expect(apiStatic.createSavedSearch).not.toHaveBeenCalled();
  });

  it('in-flight dedupe: two toggles fired synchronously → exactly one POST', async () => {
    // createSavedSearch resolves only when we release the latch.
    let resolveCreate!: (v: { id: number; name: string; query: string }) => void;
    vi.mocked(apiStatic.createSavedSearch).mockReturnValue(
      new Promise((res) => { resolveCreate = res; }),
    );
    vi.mocked(apiStatic.listSavedSearches).mockResolvedValue([]);

    // Fire both toggles before the first resolves.
    const p1 = savedSearches.toggle('creator:mika');
    const p2 = savedSearches.toggle('creator:mika');

    // Now release the pending create so both promises can settle.
    resolveCreate({ id: 1, name: 'creator:mika', query: 'creator:mika' });
    await p1;
    await p2;

    expect(apiStatic.createSavedSearch).toHaveBeenCalledTimes(1);
  });

  it('toggle deletes by id when query is already saved', async () => {
    vi.mocked(apiStatic.listSavedSearches).mockResolvedValue([
      { id: 42, name: 'creator:mika', query: 'creator:mika' },
    ]);
    await savedSearches.refresh();

    await savedSearches.toggle('creator:mika');

    expect(apiStatic.deleteSavedSearch).toHaveBeenCalledWith(42);
    expect(apiStatic.createSavedSearch).not.toHaveBeenCalled();
  });

  it('create uses trimmed query when building the API call', async () => {
    vi.mocked(apiStatic.listSavedSearches).mockResolvedValue([]);
    await savedSearches.refresh();

    await savedSearches.create('my name', '  creator:mika  ');

    expect(apiStatic.createSavedSearch).toHaveBeenCalledWith('my name', 'creator:mika');
  });
});
