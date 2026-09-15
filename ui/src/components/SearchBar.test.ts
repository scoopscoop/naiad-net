import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import { flushSync } from 'svelte';
import SearchBar from './SearchBar.svelte';
import type { SavedSearchRow } from '../lib/types';
import { DEFAULT_SORT } from '../lib/gallery-sort';

// Hoist shared state so the factory can close over it.
const state = vi.hoisted(() => ({
  list: [] as SavedSearchRow[],
  toggle: vi.fn().mockResolvedValue(undefined),
  refresh: vi.fn().mockResolvedValue(undefined),
  ensureLoaded: vi.fn().mockResolvedValue(undefined),
  create: vi.fn().mockResolvedValue(undefined),
  remove: vi.fn().mockResolvedValue(undefined),
  reorder: vi.fn().mockResolvedValue(undefined),
}));

vi.mock('../lib/saved-searches.svelte', () => ({
  savedSearches: {
    get list() { return state.list; },
    toggle: (...args: unknown[]) => state.toggle(...args),
    refresh: (...args: unknown[]) => state.refresh(...args),
    ensureLoaded: (...args: unknown[]) => state.ensureLoaded(...args),
    create: (...args: unknown[]) => state.create(...args),
    remove: (...args: unknown[]) => state.remove(...args),
    reorder: (...args: unknown[]) => state.reorder(...args),
  },
}));

// Suppress TagSearchInput's completeTags API calls.
vi.mock('../lib/api', async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  return { ...actual, completeTags: vi.fn().mockResolvedValue({ namespaces: [], tags: [] }) };
});

const BASE_PROPS = {
  count: 0,
  level: 4,
  sort: DEFAULT_SORT,
  tabId: 1,
  query: '',
  onsearch: vi.fn(),
  onsearchtag: vi.fn(),
  onzoom: vi.fn(),
  onsort: vi.fn(),
  onimported: vi.fn(),
  onremoved: vi.fn(),
  onrescope: vi.fn(), onreposchanged: vi.fn(),
  onerror: vi.fn(),
};

describe('SearchBar', () => {
  beforeEach(() => {
    state.list = [];
    vi.clearAllMocks();
    state.toggle.mockResolvedValue(undefined);
  });

  it('hides the pin button when the query is empty', async () => {
    render(SearchBar, { ...BASE_PROPS, query: '' });
    expect(screen.queryByLabelText('pin current search')).toBeNull();
    expect(screen.queryByLabelText('unpin current search')).toBeNull();
  });

  it('hides the pin button when the query is only whitespace', async () => {
    render(SearchBar, { ...BASE_PROPS, query: '   ' });
    expect(screen.queryByLabelText('pin current search')).toBeNull();
  });

  it('shows pin button (aria-pressed="false") when query is non-empty and not saved', async () => {
    state.list = [];
    const { container } = render(SearchBar, { ...BASE_PROPS, query: 'creator:mika' });
    const btn = screen.getByLabelText('pin current search');
    expect(btn).toBeInTheDocument();
    expect(btn).toHaveAttribute('aria-pressed', 'false');
    // Must not have the .saved class when not in the list.
    expect(btn).not.toHaveClass('saved');
    void container;
  });

  it('shows pin as aria-pressed="true" and .saved class when query is in the store list', async () => {
    state.list = [{ id: 1, name: 'creator:mika', query: 'creator:mika' }];
    render(SearchBar, { ...BASE_PROPS, query: 'creator:mika' });
    const btn = screen.getByLabelText('unpin current search');
    expect(btn).toHaveAttribute('aria-pressed', 'true');
    expect(btn).toHaveClass('saved');
  });

  it('clicking the pin button calls savedSearches.toggle with the trimmed query', async () => {
    state.list = [];
    render(SearchBar, { ...BASE_PROPS, query: 'creator:mika' });
    await fireEvent.click(screen.getByLabelText('pin current search'));
    expect(state.toggle).toHaveBeenCalledWith('creator:mika');
  });

  it('clicking the pin button calls toggle even when query has surrounding whitespace', async () => {
    state.list = [];
    render(SearchBar, { ...BASE_PROPS, query: '  type:png  ' });
    await fireEvent.click(screen.getByLabelText('pin current search'));
    expect(state.toggle).toHaveBeenCalledWith('type:png');
  });
});

describe('SearchBar elapsed-time cue', () => {
  beforeEach(() => {
    state.list = [];
    vi.clearAllMocks();
    state.toggle.mockResolvedValue(undefined);
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  /** The `.sr` live region, scoped away from TagSearchInput's own `.sr`
   *  (which sits inside its own `div.search` wrapper, not a direct child of
   *  `header.bar`). */
  const srRegion = (container: HTMLElement) => container.querySelector('.bar > .sr');

  it('shows the spinner without a visible readout at 3s, and an exact "searching" live-region status', async () => {
    vi.useFakeTimers();
    const { container } = render(SearchBar, { ...BASE_PROPS, loading: true });

    await vi.advanceTimersByTimeAsync(3000);
    flushSync();

    expect(container.querySelector('.spinner')).toBeInTheDocument();
    // The elapsed span is always present while loading (it reserves layout
    // space — see the .elapsed min-width comment), but empty under 5s.
    expect(container.querySelector('.elapsed')).toHaveTextContent('');
    // Exact match, not substring: the live region must say precisely
    // "searching", never "searching · Ns" (that would requeue an
    // announcement every second — see the .sr live-region test below).
    expect(srRegion(container)?.textContent).toBe('searching');
  });

  it('shows "searching · 5s" once loading for 5s, then "· 6s" and "· 8s" as it keeps ticking once a second', async () => {
    vi.useFakeTimers();
    const { container } = render(SearchBar, { ...BASE_PROPS, loading: true });

    await vi.advanceTimersByTimeAsync(5000);
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('· 5s');

    await vi.advanceTimersByTimeAsync(1000);
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('· 6s');

    await vi.advanceTimersByTimeAsync(2000);
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('· 8s');
  });

  it('never announces the ticking elapsed time — the live region stays exactly "searching" past 5s', async () => {
    vi.useFakeTimers();
    const { container } = render(SearchBar, { ...BASE_PROPS, loading: true });

    await vi.advanceTimersByTimeAsync(8000);
    flushSync();

    // Visible readout has advanced …
    expect(container.querySelector('.elapsed')).toHaveTextContent('· 8s');
    // … but the accessible live region has not: it is transition-only, so
    // re-reading it after 8s of ticking still says exactly "searching".
    expect(srRegion(container)?.textContent).toBe('searching');
  });

  it('removes the readout and clears its timer when loading flips false', async () => {
    vi.useFakeTimers();
    const { container, rerender } = render(SearchBar, { ...BASE_PROPS, loading: true });

    await vi.advanceTimersByTimeAsync(5000);
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('· 5s');

    await rerender({ ...BASE_PROPS, loading: false });
    flushSync();

    expect(container.querySelector('.elapsed')).toBeNull();
    expect(container.querySelector('.spinner')).toBeNull();
    expect(srRegion(container)?.textContent).toBe('');
    expect(vi.getTimerCount()).toBe(0);
  });

  it('restarts the clock from zero on a true → false → true cycle, with exactly one live timer', async () => {
    vi.useFakeTimers();
    const { container, rerender } = render(SearchBar, { ...BASE_PROPS, loading: true });

    await vi.advanceTimersByTimeAsync(5000);
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('· 5s');

    await rerender({ ...BASE_PROPS, loading: false });
    flushSync();
    expect(vi.getTimerCount()).toBe(0);

    await rerender({ ...BASE_PROPS, loading: true });
    flushSync();
    // Freshly started: under the 5s threshold again, not resuming at "5s".
    expect(container.querySelector('.elapsed')).toHaveTextContent('');
    expect(vi.getTimerCount()).toBe(1);

    await vi.advanceTimersByTimeAsync(5000);
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('· 5s');
    expect(vi.getTimerCount()).toBe(1);
  });

  it('restarts the clock when the tab switches to another loading tab (tabId changes) mid-search', async () => {
    vi.useFakeTimers();
    const { container, rerender } = render(SearchBar, {
      ...BASE_PROPS,
      loading: true,
      tabId: 1,
      query: 'creator:mika',
    });

    // 3s into tab 1's search.
    await vi.advanceTimersByTimeAsync(3000);
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('');

    // Switch to tab 2, which is *also* loading (`loading` stays continuously
    // true across the switch — it's a refcounted flag on the active tab, not
    // per-search — so an effect keyed only on `loading` would keep tab 1's
    // stale start time).
    await rerender({ ...BASE_PROPS, loading: true, tabId: 2, query: 'creator:yuki' });
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('');

    // 3s further (6s of wall-clock time, but only 3s since the tab 2 switch)
    // must still be under tab 2's own 5s threshold.
    await vi.advanceTimersByTimeAsync(3000);
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('');

    // 2s further — 5s since the tab 2 switch — the cue appears, counting
    // tab 2's own time.
    await vi.advanceTimersByTimeAsync(2000);
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('· 5s');
  });

  it('restarts the clock when a new query is fired on the same tab mid-search (overlapping search)', async () => {
    vi.useFakeTimers();
    const { container, rerender } = render(SearchBar, {
      ...BASE_PROPS,
      loading: true,
      tabId: 1,
      query: 'creator:mika',
    });

    await vi.advanceTimersByTimeAsync(3000);
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('');

    // Same tab, but the committed query changes — an overlapping second
    // search fired before the first returned. `loading` never dips false.
    await rerender({ ...BASE_PROPS, loading: true, tabId: 1, query: 'creator:yuki' });
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('');

    await vi.advanceTimersByTimeAsync(5000);
    flushSync();
    expect(container.querySelector('.elapsed')).toHaveTextContent('· 5s');
  });

  it('leaks no interval after unmount mid-search', async () => {
    vi.useFakeTimers();
    const { unmount } = render(SearchBar, { ...BASE_PROPS, loading: true });

    await vi.advanceTimersByTimeAsync(3000);
    flushSync();

    unmount();

    expect(vi.getTimerCount()).toBe(0);
  });
});

// --- #305: the toolbar must not overflow its column at narrow desktop widths ---

describe('SearchBar compact toolbar (#305)', () => {
  /** jsdom reports 0 for every width, so stub the one measurement the bar
   *  makes. `clientWidth` is the property the component reads. */
  function withBarWidth(px: number) {
    const desc = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'clientWidth');
    Object.defineProperty(HTMLElement.prototype, 'clientWidth', {
      configurable: true,
      get(this: HTMLElement) {
        return this.tagName === 'HEADER' ? px : 0;
      },
    });
    return () => {
      if (desc) Object.defineProperty(HTMLElement.prototype, 'clientWidth', desc);
      else delete (HTMLElement.prototype as unknown as Record<string, unknown>).clientWidth;
    };
  }

  let restore: (() => void) | null = null;

  beforeEach(() => {
    state.list = [];
    vi.clearAllMocks();
  });

  afterEach(() => {
    restore?.();
    restore = null;
  });

  it('stays in the full layout when the toolbar has room', async () => {
    restore = withBarWidth(1000);
    const { container } = render(SearchBar, { ...BASE_PROPS, count: 48123, selectedCount: 12345 });
    flushSync();

    expect(container.querySelector('header')).not.toHaveClass('compact');
    expect(screen.getByRole('button', { name: 'Search' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /^Sort:/ })).toHaveTextContent('Sort: Import date');
    expect(container.querySelector('.count')).toHaveTextContent('12,345 / 48,123 selected');
    expect(container.querySelector('.zoom')).toHaveTextContent('zoom');
  });

  it('switches to the compact layout when the toolbar is squeezed', async () => {
    // 1000x700 with the rail and inspector open leaves the bar ~557px.
    restore = withBarWidth(557);
    const { container } = render(SearchBar, { ...BASE_PROPS, count: 48123, selectedCount: 12345 });
    flushSync();

    expect(container.querySelector('header')).toHaveClass('compact');
    // Trimmed chrome: the words go, never the controls. The submit keeps a
    // distinct name from the field so the two are not confusable.
    expect(screen.getByRole('button', { name: 'run search' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Search' })).toBeNull();
    expect(screen.getByRole('button', { name: /^Sort:/ })).toHaveTextContent('Import date');
    expect(screen.getByRole('button', { name: /^Sort:/ })).not.toHaveTextContent('Sort:');
    expect(container.querySelector('.count')).toHaveTextContent('12,345/48,123');
    expect(container.querySelector('.zoom')).not.toHaveTextContent('zoom');
  });

  it('keeps every control present and named in the compact layout', async () => {
    restore = withBarWidth(557);
    render(SearchBar, { ...BASE_PROPS, count: 48123, selectedCount: 12345, query: 'cats' });
    flushSync();

    // The four the acceptance criteria name, plus the two that share the row.
    expect(screen.getByLabelText('settings')).toBeInTheDocument();
    expect(screen.getByLabelText('zoom')).toBeInTheDocument();
    expect(screen.getByRole('combobox', { name: 'search' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'run search' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /^Sort:/ })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /pin current search/ })).toBeInTheDocument();
  });

  it('keeps the zoom slider operable when its visible label is dropped', async () => {
    restore = withBarWidth(557);
    const onzoom = vi.fn();
    render(SearchBar, { ...BASE_PROPS, onzoom });
    flushSync();

    const slider = screen.getByLabelText('zoom');
    await fireEvent.input(slider, { target: { value: '6' } });
    expect(onzoom).toHaveBeenCalled();
  });

  it('keeps the long selection wording one hover away in the compact layout', async () => {
    restore = withBarWidth(557);
    const { container } = render(SearchBar, {
      ...BASE_PROPS,
      count: 48123,
      selectedCount: 12345,
    });
    flushSync();

    expect(container.querySelector('.count')).toHaveAttribute(
      'title',
      '12,345 of 48,123 selected',
    );
  });

  it('leaves the plain file count unabbreviated when nothing is selected', async () => {
    restore = withBarWidth(557);
    const { container } = render(SearchBar, { ...BASE_PROPS, count: 48123 });
    flushSync();

    expect(container.querySelector('.count')).toHaveTextContent('48,123 files');
    expect(container.querySelector('.count')).not.toHaveAttribute('title');
  });
});
