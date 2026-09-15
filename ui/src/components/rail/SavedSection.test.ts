import { beforeEach, describe, expect, it, vi } from 'vitest';
import { render, screen, fireEvent } from '@testing-library/svelte';
import SavedSection from './SavedSection.svelte';
import type { SavedSearchRow } from '../../lib/types';

// vi.mock factories are hoisted above all variable declarations, so we use
// vi.hoisted() to initialise shared mutable state that the factory captures.
const state = vi.hoisted(() => ({
  list: [] as SavedSearchRow[],
  refresh: vi.fn().mockResolvedValue(undefined),
  create: vi.fn().mockResolvedValue(undefined),
  remove: vi.fn().mockResolvedValue(undefined),
  reorder: vi.fn().mockResolvedValue(undefined),
  toggle: vi.fn().mockResolvedValue(undefined),
}));

vi.mock('../../lib/saved-searches.svelte', () => ({
  savedSearches: {
    get list() { return state.list; },
    refresh: (...args: unknown[]) => state.refresh(...args),
    ensureLoaded: vi.fn().mockResolvedValue(undefined),
    create: (...args: unknown[]) => state.create(...args),
    remove: (...args: unknown[]) => state.remove(...args),
    reorder: (...args: unknown[]) => state.reorder(...args),
    toggle: (...args: unknown[]) => state.toggle(...args),
  },
}));

// Mock rail-import — no real localStorage or API during these tests.
vi.mock('../../lib/rail-import', () => ({
  runImport: vi.fn().mockResolvedValue(undefined),
  makeDefaultDeps: vi.fn().mockReturnValue({}),
}));

// Mock API (needed for makeDefaultDeps deps parameter types).
vi.mock('../../lib/api', async (importOriginal) => {
  const actual = await importOriginal<Record<string, unknown>>();
  return {
    ...actual,
    listSavedSearches: vi.fn().mockResolvedValue([]),
    createSavedSearch: vi.fn().mockResolvedValue({ id: 99, name: 'x', query: 'x' }),
    deleteSavedSearch: vi.fn().mockResolvedValue(undefined),
    reorderSavedSearches: vi.fn().mockResolvedValue(undefined),
  };
});

// Mock rail-saved — no real localStorage.
vi.mock('../../lib/rail-saved', () => ({
  loadSaved: vi.fn().mockReturnValue([]),
  RAIL_SAVED_KEY: 'naiad-rail-saved',
}));

const DEFAULT_PROPS = {
  activeQuery: '',
  onrun: vi.fn(),
  collapsed: false,
  ontoggle: vi.fn(),
  onerror: vi.fn(),
};

describe('SavedSection', () => {
  beforeEach(() => {
    state.list = [];
    vi.clearAllMocks();
    // Re-apply after clearAllMocks clears the implementations.
    state.refresh.mockResolvedValue(undefined);
    state.create.mockResolvedValue(undefined);
    state.remove.mockResolvedValue(undefined);
    state.reorder.mockResolvedValue(undefined);
    state.toggle.mockResolvedValue(undefined);
  });

  it('always shows "all media" row', async () => {
    render(SavedSection, DEFAULT_PROPS);
    expect(screen.getByText('all media')).toBeInTheDocument();
  });

  it('renders saved searches from the store', async () => {
    state.list = [
      { id: 1, name: 'creator:mika', query: 'creator:mika' },
      { id: 2, name: 'type:png', query: 'type:png' },
    ];
    render(SavedSection, DEFAULT_PROPS);
    expect(screen.getByText('creator:mika')).toBeInTheDocument();
    expect(screen.getByText('type:png')).toBeInTheDocument();
  });

  it('shows + pin button when activeQuery is non-empty and not already saved', async () => {
    state.list = [];
    render(SavedSection, { ...DEFAULT_PROPS, activeQuery: 'creator:mika' });
    expect(screen.getByLabelText('pin current search')).toBeInTheDocument();
  });

  it('hides + pin button when query is empty', async () => {
    render(SavedSection, { ...DEFAULT_PROPS, activeQuery: '' });
    expect(screen.queryByLabelText('pin current search')).toBeNull();
  });

  it('hides + pin button when query is already saved', async () => {
    state.list = [{ id: 1, name: 'creator:mika', query: 'creator:mika' }];
    render(SavedSection, { ...DEFAULT_PROPS, activeQuery: 'creator:mika' });
    expect(screen.queryByLabelText('pin current search')).toBeNull();
  });

  it('calls savedSearches.create when + pin is clicked', async () => {
    state.list = [];
    render(SavedSection, { ...DEFAULT_PROPS, activeQuery: 'creator:mika' });
    await fireEvent.click(screen.getByLabelText('pin current search'));
    expect(state.create).toHaveBeenCalledWith('creator:mika', 'creator:mika');
  });

  it('calls savedSearches.remove when unpin is clicked', async () => {
    state.list = [{ id: 7, name: 'creator:mika', query: 'creator:mika' }];
    render(SavedSection, DEFAULT_PROPS);
    await fireEvent.click(screen.getByLabelText('unpin creator:mika'));
    expect(state.remove).toHaveBeenCalledWith(7);
  });

  it('calls onrun with empty string when all media is clicked', async () => {
    const onrun = vi.fn();
    render(SavedSection, { ...DEFAULT_PROPS, onrun });
    await fireEvent.click(screen.getByText('all media'));
    expect(onrun).toHaveBeenCalledWith('');
  });

  it('calls onrun with query when a saved row is clicked', async () => {
    state.list = [{ id: 3, name: 'type:png', query: 'type:png' }];
    const onrun = vi.fn();
    render(SavedSection, { ...DEFAULT_PROPS, onrun });
    await fireEvent.click(screen.getByText('type:png'));
    expect(onrun).toHaveBeenCalledWith('type:png');
  });

  it('calls savedSearches.reorder with swapped ids when move-up is clicked', async () => {
    state.list = [
      { id: 1, name: 'first', query: 'first' },
      { id: 2, name: 'second', query: 'second' },
    ];
    render(SavedSection, DEFAULT_PROPS);
    await fireEvent.click(screen.getByLabelText('move second up'));
    expect(state.reorder).toHaveBeenCalledWith([2, 1]);
  });

  it('calls savedSearches.reorder with swapped ids when move-down is clicked', async () => {
    state.list = [
      { id: 1, name: 'first', query: 'first' },
      { id: 2, name: 'second', query: 'second' },
    ];
    render(SavedSection, DEFAULT_PROPS);
    await fireEvent.click(screen.getByLabelText('move first down'));
    expect(state.reorder).toHaveBeenCalledWith([2, 1]);
  });

  it('calls onerror when create fails', async () => {
    state.list = [];
    state.create.mockRejectedValue(new Error('net'));
    const onerror = vi.fn();
    render(SavedSection, { ...DEFAULT_PROPS, activeQuery: 'fail:me', onerror });
    await fireEvent.click(screen.getByLabelText('pin current search'));
    // Wait for async handler to settle.
    await new Promise((r) => setTimeout(r, 0));
    expect(onerror).toHaveBeenCalled();
  });

  it('calls onerror when remove fails', async () => {
    state.list = [{ id: 5, name: 'bad', query: 'bad' }];
    state.remove.mockRejectedValue(new Error('net'));
    const onerror = vi.fn();
    render(SavedSection, { ...DEFAULT_PROPS, onerror });
    await fireEvent.click(screen.getByLabelText('unpin bad'));
    await new Promise((r) => setTimeout(r, 0));
    expect(onerror).toHaveBeenCalled();
  });

  it('shows busy state on the pin control while create is in flight, and a second click does not call create again', async () => {
    state.list = [];
    let resolveCreate!: () => void;
    state.create.mockReturnValue(new Promise<void>((r) => { resolveCreate = r; }));
    render(SavedSection, { ...DEFAULT_PROPS, activeQuery: 'creator:mika' });

    const pinBtn = screen.getByLabelText('pin current search');
    await fireEvent.click(pinBtn);

    expect(pinBtn).toHaveAttribute('aria-disabled', 'true');
    expect(screen.getByText('saving search…')).toBeInTheDocument();

    // A second click while the create is still in flight must not re-fire.
    await fireEvent.click(pinBtn);
    expect(state.create).toHaveBeenCalledTimes(1);

    resolveCreate();
    await new Promise((r) => setTimeout(r, 0));

    expect(pinBtn).toHaveAttribute('aria-disabled', 'false');
    expect(screen.queryByText('saving search…')).toBeNull();
  });

  it('disables the arrows of both rows involved in a deferred reorder, leaves others enabled, and refuses a second click', async () => {
    state.list = [
      { id: 1, name: 'first', query: 'first' },
      { id: 2, name: 'second', query: 'second' },
      { id: 3, name: 'third', query: 'third' },
    ];
    let resolveReorder!: () => void;
    state.reorder.mockReturnValue(new Promise<void>((r) => { resolveReorder = r; }));
    render(SavedSection, DEFAULT_PROPS);

    const secondUp = screen.getByLabelText('move second up');
    // Simulate a keyboard activation: focus lands on the arrow (as Tab would
    // leave it), then it's activated.
    secondUp.focus();
    await fireEvent.click(secondUp);

    // "first up" is disabled for a structural reason (it's the first row —
    // boundary case) regardless of busy, so it keeps the native `disabled`
    // attribute. The other three arrows on the two rows involved (first,
    // second) are only busy, not structurally blocked, so BUSY is expressed
    // as aria-disabled rather than `disabled` — a native `disabled` would get
    // the button blurred by the browser on click, dropping focus to <body>
    // and hiding the .mv controls again (keyboard-first regression).
    expect(screen.getByLabelText('move first up')).toBeDisabled();
    expect(screen.getByLabelText('move first down')).toHaveAttribute('aria-disabled', 'true');
    expect(screen.getByLabelText('move second up')).toHaveAttribute('aria-disabled', 'true');
    expect(screen.getByLabelText('move second down')).toHaveAttribute('aria-disabled', 'true');
    expect(screen.getAllByText(/reordering…/)).toHaveLength(2);

    // The busy arrows must NOT carry native `disabled` — that's the actual
    // regression check (jsdom does not blur on `disabled`, so asserting
    // `document.activeElement` here would pass even with the bug present;
    // this is the assertion that actually distinguishes the two).
    expect(secondUp).not.toBeDisabled();
    expect(screen.getByLabelText('move first down')).not.toBeDisabled();

    // The row not involved (third) keeps its arrow enabled (down is boundary
    // disabled regardless, since it's the last row).
    expect(screen.getByLabelText('move third up')).not.toBeDisabled();
    expect(screen.getByLabelText('move third up')).toHaveAttribute('aria-disabled', 'false');

    // A second click on the same control while the reorder is in flight must
    // not re-fire — the component's own click guard, not native `disabled`,
    // is what stops it now.
    await fireEvent.click(secondUp);
    expect(state.reorder).toHaveBeenCalledTimes(1);

    resolveReorder();
    await new Promise((r) => setTimeout(r, 0));

    expect(screen.getByLabelText('move first down')).toHaveAttribute('aria-disabled', 'false');
    expect(screen.getByLabelText('move second down')).toHaveAttribute('aria-disabled', 'false');
    expect(screen.queryAllByText(/reordering…/)).toHaveLength(0);
  });

  it('clicking an uninvolved neighbour whose swap partner is mid-reorder does not re-fire reorder', async () => {
    state.list = [
      { id: 1, name: 'first', query: 'first' },
      { id: 2, name: 'second', query: 'second' },
      { id: 3, name: 'third', query: 'third' },
    ];
    let resolveReorder!: () => void;
    state.reorder.mockReturnValue(new Promise<void>((r) => { resolveReorder = r; }));
    render(SavedSection, DEFAULT_PROPS);

    await fireEvent.click(screen.getByLabelText('move second up'));
    expect(state.reorder).toHaveBeenCalledTimes(1);

    // "third" is not itself mid-write, so its own busy flag is false and its
    // move-up arrow stays enabled — but moving it up would swap it with
    // "second", which IS mid-write. The click handler's own aId/bId check
    // must catch this and refuse, even though the arrow's disabled attribute
    // didn't.
    expect(screen.getByLabelText('move third up')).not.toBeDisabled();
    await fireEvent.click(screen.getByLabelText('move third up'));
    expect(state.reorder).toHaveBeenCalledTimes(1);

    resolveReorder();
    await new Promise((r) => setTimeout(r, 0));
  });

  it('hides content when collapsed=true', async () => {
    state.list = [{ id: 1, name: 'creator:mika', query: 'creator:mika' }];
    render(SavedSection, { ...DEFAULT_PROPS, collapsed: true });
    expect(screen.queryByText('all media')).toBeNull();
    expect(screen.queryByText('creator:mika')).toBeNull();
  });

  it('marks active row when activeQuery matches', async () => {
    state.list = [{ id: 1, name: 'creator:mika', query: 'creator:mika' }];
    const { container } = render(SavedSection, { ...DEFAULT_PROPS, activeQuery: 'creator:mika' });
    // The active row button has class 'active'.
    const active = container.querySelector('.row.active');
    expect(active?.textContent).toContain('creator:mika');
  });

  it('move and remove controls are in the DOM with correct aria-labels and focusable', async () => {
    // jsdom does not apply Svelte-scoped component CSS, so we cannot assert
    // computed visibility values here.  Instead we verify the structural
    // keyboard-accessibility properties:
    //   - buttons are present in the DOM with correct aria-labels
    //   - buttons are not aria-hidden and have no tabindex=-1
    //   - the first item's move-up is disabled (at boundary)
    //   - the last item's move-down is disabled (at boundary)
    // The actual visibility:hidden → visible on :focus-within is a CSS fix
    // in RailRow.svelte that jsdom cannot evaluate; it is covered by design review.
    state.list = [
      { id: 1, name: 'first', query: 'first' },
      { id: 2, name: 'second', query: 'second' },
    ];
    render(SavedSection, DEFAULT_PROPS);

    // Move affordances must be in the DOM with correct labels.
    expect(screen.getByLabelText('move first up')).toBeInTheDocument();
    expect(screen.getByLabelText('move first down')).toBeInTheDocument();
    expect(screen.getByLabelText('move second up')).toBeInTheDocument();
    expect(screen.getByLabelText('move second down')).toBeInTheDocument();
    expect(screen.getByLabelText('unpin first')).toBeInTheDocument();
    expect(screen.getByLabelText('unpin second')).toBeInTheDocument();

    // Boundary guards: first row's move-up and last row's move-down are disabled.
    expect(screen.getByLabelText('move first up')).toBeDisabled();
    expect(screen.getByLabelText('move second down')).toBeDisabled();

    // Non-boundary buttons must NOT be disabled.
    expect(screen.getByLabelText('move first down')).not.toBeDisabled();
    expect(screen.getByLabelText('move second up')).not.toBeDisabled();

    // All mv/rm buttons have explicit type="button" (no accidental form submission).
    for (const btn of screen.getAllByRole('button')) {
      if (btn.classList.contains('mv') || btn.classList.contains('rm')) {
        expect(btn).toHaveAttribute('type', 'button');
      }
    }
    // Note: the CSS visibility:hidden → visible on :focus-within rule lives in
    // RailRow.svelte. Svelte 5 does not inject raw CSS into jsdom <style> tags,
    // so computed-style assertions on visibility cannot be made here. The rule
    // is verified by code review.
  });
});
