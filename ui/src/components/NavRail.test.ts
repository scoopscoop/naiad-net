import { beforeEach, describe, expect, it, vi } from 'vitest';
import { flushSync } from 'svelte';
import { render, screen, fireEvent } from '@testing-library/svelte';
import NavRail from './NavRail.svelte';
import * as api from '../lib/api';
import { tagData } from '../lib/tag-data.svelte';

vi.mock('../lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof api>();
  return {
    ...actual,
    listNamespaces: vi.fn(),
    getAppVersion: vi.fn(),
    getRailView: vi.fn(),
    setRailView: vi.fn(),
    listSavedSearches: vi.fn(),
    createSavedSearch: vi.fn(),
    deleteSavedSearch: vi.fn(),
    reorderSavedSearches: vi.fn(),
  };
});

// Mock the saved-searches rune store so NavRail tests stay decoupled from
// the singleton module-level state (which persists across test runs).
const mockSavedList: import('../lib/types').SavedSearchRow[] = [];
vi.mock('../lib/saved-searches.svelte', () => ({
  savedSearches: {
    get list() { return mockSavedList; },
    refresh: vi.fn().mockResolvedValue(undefined),
    ensureLoaded: vi.fn().mockResolvedValue(undefined),
    toggle: vi.fn().mockResolvedValue(undefined),
    remove: vi.fn().mockResolvedValue(undefined),
    reorder: vi.fn().mockResolvedValue(undefined),
    create: vi.fn().mockResolvedValue(undefined),
  },
}));

// Mock rail-import so the one-time import never fires real localStorage reads.
vi.mock('../lib/rail-import', () => ({
  runImport: vi.fn().mockResolvedValue(undefined),
  makeDefaultDeps: vi.fn().mockReturnValue({}),
}));

describe('NavRail', () => {
  beforeEach(() => {
    localStorage.clear();
    vi.clearAllMocks();
    // Re-apply stable defaults after clearAllMocks.
    vi.mocked(api.listNamespaces).mockResolvedValue([{ namespace: 'artist', tag_count: 3 }]);
    vi.mocked(api.getAppVersion).mockResolvedValue(null);
    vi.mocked(api.getRailView).mockResolvedValue({ width: 180, collapsed: { saved: false, browse: false, namespaces: false } });
    vi.mocked(api.setRailView).mockResolvedValue(undefined);
    vi.mocked(api.listSavedSearches).mockResolvedValue([]);
    vi.mocked(api.createSavedSearch).mockResolvedValue({ id: 1, name: '', query: '' });
    vi.mocked(api.deleteSavedSearch).mockResolvedValue(undefined);
    vi.mocked(api.reorderSavedSearches).mockResolvedValue(undefined);
  });

  it('runs all-media and namespace queries', async () => {
    const onrun = vi.fn();
    render(NavRail, { activeQuery: '', onrun, onerror: () => {} });
    await fireEvent.click(screen.getByText('all media'));
    expect(onrun).toHaveBeenCalledWith('');

    await screen.findByText('artist');
    await fireEvent.click(screen.getByText('artist'));
    expect(onrun).toHaveBeenCalledWith('artist:*');
  });

  it('shows + pin button when activeQuery is non-empty and not already saved', async () => {
    render(NavRail, { activeQuery: 'creator:mika', onrun: () => {}, onerror: () => {} });
    await screen.findByText('all media');
    expect(screen.getByLabelText('pin current search')).toBeInTheDocument();
  });

  it('marks the matching row active', async () => {
    const { container } = render(NavRail, {
      activeQuery: 'artist:*',
      onrun: () => {},
      onerror: () => {},
    });
    await screen.findByText('artist');
    expect(container.querySelector('.row.active')?.textContent).toContain('artist');
  });

  it('displays the version stamp after getAppVersion resolves', async () => {
    vi.mocked(api.getAppVersion).mockResolvedValue('0.2.18');
    render(NavRail, { activeQuery: '', onrun: () => {}, onerror: () => {} });
    expect(await screen.findByLabelText('app version')).toHaveTextContent('0.2.18');
  });

  it('renders nothing for the version stamp when getAppVersion returns null', async () => {
    vi.mocked(api.getAppVersion).mockResolvedValue(null);
    render(NavRail, { activeQuery: '', onrun: () => {}, onerror: () => {} });
    await screen.findByText('all media');
    expect(screen.queryByLabelText('app version')).toBeNull();
  });

  it('renders all three section headers', async () => {
    render(NavRail, { activeQuery: '', onrun: () => {}, onerror: () => {} });
    await screen.findByText('all media');
    expect(screen.getByRole('button', { name: /SAVED/i })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /BROWSE/i })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /NAMESPACES/i })).toBeInTheDocument();
  });

  it('section headers are toggle buttons with aria-expanded', async () => {
    render(NavRail, { activeQuery: '', onrun: () => {}, onerror: () => {} });
    await screen.findByText('all media');
    const savedBtn = screen.getByRole('button', { name: /SAVED/i });
    expect(savedBtn).toHaveAttribute('aria-expanded', 'true');
    await fireEvent.click(savedBtn);
    expect(savedBtn).toHaveAttribute('aria-expanded', 'false');
  });

  it('a user toggle is not overwritten when GET resolves late', async () => {
    // Arrange: getRailView is a promise we resolve manually AFTER interaction.
    let resolveGet!: (v: { width: number; collapsed: { saved: boolean; browse: boolean; namespaces: boolean } }) => void;
    vi.mocked(api.getRailView).mockReturnValue(
      new Promise((res) => { resolveGet = res; })
    );
    render(NavRail, { activeQuery: '', onrun: () => {}, onerror: () => {} });
    await screen.findByText('all media');

    // Act: collapse SAVED before the GET resolves.
    const savedBtn = screen.getByRole('button', { name: /SAVED/i });
    expect(savedBtn).toHaveAttribute('aria-expanded', 'true');
    await fireEvent.click(savedBtn);
    expect(savedBtn).toHaveAttribute('aria-expanded', 'false');

    // Now resolve GET with all-open state — it must NOT clobber the toggle.
    resolveGet({ width: 180, collapsed: { saved: false, browse: false, namespaces: false } });
    await Promise.resolve(); // flush microtasks

    // The collapsed state must survive.
    expect(savedBtn).toHaveAttribute('aria-expanded', 'false');
  });

  it('unmounting mid-drag clears userSelect and cursor on documentElement', async () => {
    const { unmount } = render(NavRail, { activeQuery: '', onrun: () => {}, onerror: () => {} });
    await screen.findByText('all media');

    // Start a drag on the resize handle.
    // jsdom has no PointerEvent, so a testing-library pointerDown carries no
    // button/pointerId/clientX; build the event by hand so the handler's
    // left-button guard sees a real primary-button press.
    const handle = document.querySelector('.resize-handle') as HTMLElement;
    const down = new Event('pointerdown', { bubbles: true, cancelable: true });
    Object.assign(down, { button: 0, pointerId: 1, clientX: 200 });
    handle.dispatchEvent(down);
    await Promise.resolve();

    // Verify styles were applied.
    expect(document.documentElement.style.userSelect).toBe('none');
    expect(document.documentElement.style.cursor).toBe('col-resize');

    // Unmount without a pointerup — simulates Ctrl+B destroying NavRail mid-drag.
    unmount();

    // Both styles must be cleared by the $effect teardown.
    expect(document.documentElement.style.userSelect).toBe('');
    expect(document.documentElement.style.cursor).toBe('');
  });

  it('shows a loading line until namespaces arrive', async () => {
    vi.useFakeTimers();
    vi.mocked(api.listNamespaces).mockImplementation(() => new Promise(() => {}));
    render(NavRail, { activeQuery: '', onrun: () => {}, onerror: () => {} });
    await vi.advanceTimersByTimeAsync(200);
    flushSync();
    expect(screen.getByText(/loading namespaces/i)).toBeInTheDocument();
    // Regression: pending.start() reads `shown`, so the load $effect must not
    // pick up a dependency on it — else the 150ms delay-timer flip re-runs the
    // effect and issues a second identical fetch.
    expect(api.listNamespaces).toHaveBeenCalledTimes(1);
    vi.useRealTimers();
  });

  it('drops the loading line once namespaces render', async () => {
    vi.mocked(api.listNamespaces).mockResolvedValue([{ namespace: 'character', tag_count: 3 }]);
    render(NavRail, { activeQuery: '', onrun: () => {}, onerror: () => {} });
    expect(await screen.findByRole('button', { name: /^character/ })).toBeInTheDocument();
    expect(screen.queryByText(/loading namespaces/i)).toBeNull();
  });

  // #314: purging a repo can delete the last tag in a namespace, and the rail
  // is otherwise a load-once list.
  it('re-reads namespaces when the tag data is invalidated', async () => {
    vi.mocked(api.listNamespaces).mockResolvedValue([{ namespace: 'artist', tag_count: 3 }]);
    render(NavRail, { activeQuery: '', onrun: () => {}, onerror: () => {} });
    expect(await screen.findByRole('button', { name: /^artist/ })).toBeInTheDocument();
    expect(api.listNamespaces).toHaveBeenCalledTimes(1);

    vi.mocked(api.listNamespaces).mockResolvedValue([{ namespace: 'series', tag_count: 1 }]);
    tagData.invalidate();
    expect(await screen.findByRole('button', { name: /^series/ })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /^artist/ })).toBeNull();
  });
});
