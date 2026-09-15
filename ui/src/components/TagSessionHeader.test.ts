import { describe, it, expect } from 'vitest';
import { render, fireEvent } from '@testing-library/svelte';
import TagSessionHeader from './TagSessionHeader.svelte';
import type { TaggerMethod } from '../lib/types';

const methods: TaggerMethod[] = [{ id: 'hydrus', name: 'Hydrus importer' }];

const multiMethods: TaggerMethod[] = [
  { id: 'hydrus', name: 'Hydrus importer' },
  { id: 'repo', name: 'Repo tagger' },
  { id: 'ext', name: 'External tagger', kind: 'external' },
];

/** Build a default-valid props object with the new prop names. */
const props = (over: Partial<Record<string, unknown>> = {}) => ({
  methods,
  selected: ['hydrus'] as string[],
  sourceLabel: 'reads Hydrus DB · hydrusdb' as string | null,
  sourceTitle: null as string | null,
  running: false,
  runBlocked: false,
  canApply: false,
  applying: false,
  applied: false,
  acceptedCount: 0,
  unitsDone: 0,
  unitsTotal: 1,
  showProgress: false,
  ontoggle: () => {},
  onrun: () => {},
  oncancel: () => {},
  onapply: () => {},
  ...over,
});

// ---------------------------------------------------------------------------
// Source label (unchanged from before; single-selection passes through)
// ---------------------------------------------------------------------------

describe('TagSessionHeader source label', () => {
  it('shows the source caption verbatim next to the trigger', () => {
    const { getByText } = render(TagSessionHeader, { props: props() });
    expect(getByText(/reads Hydrus DB · hydrusdb/)).toBeTruthy();
  });
  it('renders no source caption when sourceLabel is null', () => {
    const { container } = render(TagSessionHeader, { props: props({ sourceLabel: null }) });
    expect(container.querySelector('.source')).toBeNull();
  });
  it('surfaces the unconfigured label verbatim', () => {
    const { getByText } = render(TagSessionHeader, {
      props: props({ sourceLabel: 'no Hydrus DB configured' }),
    });
    expect(getByText(/no Hydrus DB configured/)).toBeTruthy();
  });
  it('uses sourceTitle as the caption tooltip when provided', () => {
    const { container } = render(TagSessionHeader, {
      props: props({ sourceTitle: 'Reads tags from the local Hydrus database at T:\\hydrusdb — not from a sync repo' }),
    });
    expect(container.querySelector('.source')?.getAttribute('title')).toContain('T:\\hydrusdb');
  });
  it('shows the source as a subtitle under the selected method in the open menu (single selection)', async () => {
    const { getByRole, container } = render(TagSessionHeader, { props: props() });
    await fireEvent.click(getByRole('button', { name: /Method:/ }));
    const src = container.querySelector('.m-src');
    expect(src?.textContent).toContain('hydrusdb');
  });
  it('hides source caption when multiple methods are selected', () => {
    const { container } = render(TagSessionHeader, {
      props: props({ methods: multiMethods, selected: ['hydrus', 'repo'] }),
    });
    expect(container.querySelector('.source')).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// Run gating (B13 and multi-select)
// ---------------------------------------------------------------------------

describe('TagSessionHeader Run gating', () => {
  it('disables Run once the session has applied so a restart cannot reset reviewed rows', () => {
    const { getByRole } = render(TagSessionHeader, { props: props({ applied: true }) });
    expect((getByRole('button', { name: 'Run' }) as HTMLButtonElement).disabled).toBe(true);
  });
  it('leaves Run enabled before an apply', () => {
    const { getByRole } = render(TagSessionHeader, { props: props({ applied: false }) });
    expect((getByRole('button', { name: 'Run' }) as HTMLButtonElement).disabled).toBe(false);
  });
  it('disables Run when zero methods are selected', () => {
    const { getByRole } = render(TagSessionHeader, { props: props({ selected: [] }) });
    expect((getByRole('button', { name: 'Run' }) as HTMLButtonElement).disabled).toBe(true);
  });
  it('enables Run when at least one method is selected', () => {
    const { getByRole } = render(TagSessionHeader, { props: props({ selected: ['hydrus'] }) });
    expect((getByRole('button', { name: 'Run' }) as HTMLButtonElement).disabled).toBe(false);
  });
  it('enables Run when multiple methods are selected', () => {
    const { getByRole } = render(TagSessionHeader, {
      props: props({ methods: multiMethods, selected: ['hydrus', 'repo'] }),
    });
    expect((getByRole('button', { name: 'Run' }) as HTMLButtonElement).disabled).toBe(false);
  });
});

// ---------------------------------------------------------------------------
// Trigger label derives from selection count
// ---------------------------------------------------------------------------

describe('TagSessionHeader trigger label', () => {
  it('shows "Select methods" when nothing is selected', () => {
    const { getByRole } = render(TagSessionHeader, { props: props({ selected: [] }) });
    expect(getByRole('button', { name: /Method: Select methods/ })).toBeTruthy();
  });
  it('shows the single method name when exactly one is selected', () => {
    const { getByRole } = render(TagSessionHeader, { props: props({ selected: ['hydrus'] }) });
    expect(getByRole('button', { name: /Method: Hydrus importer/ })).toBeTruthy();
  });
  it('shows "N methods" when multiple are selected', () => {
    const { getByRole } = render(TagSessionHeader, {
      props: props({ methods: multiMethods, selected: ['hydrus', 'repo'] }),
    });
    expect(getByRole('button', { name: /Method: 2 methods/ })).toBeTruthy();
  });
  it('shows "3 methods" when all three are selected', () => {
    const { getByRole } = render(TagSessionHeader, {
      props: props({ methods: multiMethods, selected: ['hydrus', 'repo', 'ext'] }),
    });
    expect(getByRole('button', { name: /Method: 3 methods/ })).toBeTruthy();
  });
});

// ---------------------------------------------------------------------------
// Progress count unit label
// ---------------------------------------------------------------------------

describe('TagSessionHeader progress unit label', () => {
  it('says "files" when exactly one method is selected', () => {
    const { container } = render(TagSessionHeader, {
      props: props({ selected: ['hydrus'], unitsDone: 1, unitsTotal: 3, showProgress: true }),
    });
    expect(container.querySelector('.count')?.textContent).toContain('files');
    expect(container.querySelector('.count')?.textContent).toContain('1/3');
  });
  it('says "lookups" when more than one method is selected', () => {
    const { container } = render(TagSessionHeader, {
      props: props({
        methods: multiMethods,
        selected: ['hydrus', 'repo'],
        unitsDone: 2, unitsTotal: 6, showProgress: true,
      }),
    });
    expect(container.querySelector('.count')?.textContent).toContain('lookups');
    expect(container.querySelector('.count')?.textContent).toContain('2/6');
  });
});

// ---------------------------------------------------------------------------
// Checklist menu items (role="menuitemcheckbox", aria-checked, stays open)
// ---------------------------------------------------------------------------

describe('TagSessionHeader checklist menu', () => {
  it('menu items render role="menuitemcheckbox" with correct aria-checked', async () => {
    const { getByRole, container } = render(TagSessionHeader, {
      props: props({ methods: multiMethods, selected: ['hydrus'] }),
    });
    await fireEvent.click(getByRole('button', { name: /Method:/ }));
    const items = container.querySelectorAll('[role="menuitemcheckbox"]');
    expect(items.length).toBe(3);
    expect(items[0].getAttribute('aria-checked')).toBe('true'); // hydrus selected
    expect(items[1].getAttribute('aria-checked')).toBe('false');
    expect(items[2].getAttribute('aria-checked')).toBe('false');
  });

  it('clicking an item calls ontoggle with its id and the menu stays open', async () => {
    const toggled: string[] = [];
    const { getByRole, container } = render(TagSessionHeader, {
      props: props({
        methods: multiMethods,
        selected: ['hydrus'],
        ontoggle: (id: string) => toggled.push(id),
      }),
    });
    await fireEvent.click(getByRole('button', { name: /Method:/ }));
    const items = container.querySelectorAll('[role="menuitemcheckbox"]');
    await fireEvent.click(items[1]); // click 'repo'
    expect(toggled).toContain('repo');
    // Menu must still be open after a toggle.
    expect(container.querySelector('[role="menu"]')).not.toBeNull();
  });

  it('clicking a second item adds it without closing — two items can be selected', async () => {
    const toggled: string[] = [];
    const { getByRole, container } = render(TagSessionHeader, {
      props: props({
        methods: multiMethods,
        selected: ['hydrus'],
        ontoggle: (id: string) => toggled.push(id),
      }),
    });
    await fireEvent.click(getByRole('button', { name: /Method:/ }));
    const items = container.querySelectorAll('[role="menuitemcheckbox"]');
    await fireEvent.click(items[1]); // repo
    await fireEvent.click(items[2]); // ext — menu still open from above
    expect(toggled).toEqual(['repo', 'ext']);
    expect(container.querySelector('[role="menu"]')).not.toBeNull();
  });
});

// ---------------------------------------------------------------------------
// Keyboard: checklist items toggle, menu stays open; Escape closes
// ---------------------------------------------------------------------------

describe('TagSessionHeader method menu keyboarding', () => {
  it('ArrowDown on the trigger opens the menu and moves DOM focus onto an item', async () => {
    const { getByRole, container } = render(TagSessionHeader, {
      props: props({ methods: multiMethods, selected: ['hydrus'] }),
    });
    const trigger = getByRole('button', { name: /Method:/ });
    await fireEvent.keyDown(trigger, { key: 'ArrowDown' });
    const items = container.querySelectorAll('[role="menuitemcheckbox"]');
    expect(items.length).toBe(3);
    // Opening on the selected method ('hydrus', index 0) focuses that item.
    expect(document.activeElement).toBe(items[0]);
    expect(items[0].getAttribute('tabindex')).toBe('0');
  });

  it('ArrowDown/ArrowUp wrap around the item list, moving real focus', async () => {
    const { getByRole, container } = render(TagSessionHeader, {
      props: props({ methods: multiMethods, selected: ['hydrus'] }),
    });
    const trigger = getByRole('button', { name: /Method:/ });
    await fireEvent.keyDown(trigger, { key: 'ArrowDown' });
    const menu = container.querySelector('[role="menu"]')!;
    const items = container.querySelectorAll('[role="menuitemcheckbox"]');
    await fireEvent.keyDown(menu, { key: 'ArrowDown' });
    expect(document.activeElement).toBe(items[1]);
    await fireEvent.keyDown(menu, { key: 'ArrowUp' });
    await fireEvent.keyDown(menu, { key: 'ArrowUp' });
    // wrapped past the top to the last item
    expect(document.activeElement).toBe(items[2]);
  });

  it('Escape closes the menu and returns focus to the trigger', async () => {
    const { getByRole, container } = render(TagSessionHeader, {
      props: props({ methods: multiMethods, selected: ['hydrus'] }),
    });
    const trigger = getByRole('button', { name: /Method:/ });
    await fireEvent.keyDown(trigger, { key: 'ArrowDown' });
    const menu = container.querySelector('[role="menu"]')!;
    await fireEvent.keyDown(menu, { key: 'Escape' });
    expect(container.querySelector('[role="menu"]')).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });

  it('clicking an item in the keyboard-navigated menu toggles it and keeps the menu open', async () => {
    const toggled: string[] = [];
    const { getByRole, container } = render(TagSessionHeader, {
      props: props({
        methods: multiMethods,
        selected: ['hydrus'],
        ontoggle: (id: string) => toggled.push(id),
      }),
    });
    const trigger = getByRole('button', { name: /Method:/ });
    await fireEvent.keyDown(trigger, { key: 'ArrowDown' });
    const menu = container.querySelector('[role="menu"]')!;
    await fireEvent.keyDown(menu, { key: 'ArrowDown' });
    const items = container.querySelectorAll('[role="menuitemcheckbox"]');
    await fireEvent.click(items[1]); // click repo (index 1)
    expect(toggled).toContain('repo');
    // Menu stays open after the toggle.
    expect(container.querySelector('[role="menu"]')).not.toBeNull();
  });

  it('Enter key toggles the focused item and keeps the menu open', async () => {
    const toggled: string[] = [];
    const { getByRole, container } = render(TagSessionHeader, {
      props: props({
        methods: multiMethods,
        selected: ['hydrus'],
        ontoggle: (id: string) => toggled.push(id),
      }),
    });
    const trigger = getByRole('button', { name: /Method:/ });
    await fireEvent.keyDown(trigger, { key: 'ArrowDown' }); // open at index 0
    const menu = container.querySelector('[role="menu"]')!;
    await fireEvent.keyDown(menu, { key: 'ArrowDown' }); // move to index 1 (repo)
    await fireEvent.keyDown(menu, { key: 'Enter' });
    expect(toggled).toContain('repo');
    expect(container.querySelector('[role="menu"]')).not.toBeNull();
  });

  it('Space key toggles the focused item and keeps the menu open', async () => {
    const toggled: string[] = [];
    const { getByRole, container } = render(TagSessionHeader, {
      props: props({
        methods: multiMethods,
        selected: ['hydrus'],
        ontoggle: (id: string) => toggled.push(id),
      }),
    });
    const trigger = getByRole('button', { name: /Method:/ });
    await fireEvent.keyDown(trigger, { key: 'ArrowDown' });
    const menu = container.querySelector('[role="menu"]')!;
    await fireEvent.keyDown(menu, { key: 'ArrowDown' }); // index 1 (repo)
    await fireEvent.keyDown(menu, { key: ' ' });
    expect(toggled).toContain('repo');
    expect(container.querySelector('[role="menu"]')).not.toBeNull();
  });
});

// ---------------------------------------------------------------------------
// Live run tally (surfaced next to the progress readout during a run)
// ---------------------------------------------------------------------------

describe('TagSessionHeader live run tally', () => {
  const running = (over: Partial<Record<string, unknown>> = {}) =>
    props({ running: true, showProgress: true, unitsDone: 40, unitsTotal: 100, ...over });

  it('shows the running with-tags count during a run', () => {
    const { getByText } = render(TagSessionHeader, { props: running({ runWithTags: 7 }) });
    expect(getByText(/· 7 tagged/)).toBeTruthy();
  });

  it('shows the running error count with singular/plural during a run', () => {
    const one = render(TagSessionHeader, { props: running({ runErrored: 1 }) });
    expect(one.getByText(/· 1 error$/)).toBeTruthy();
    const many = render(TagSessionHeader, { props: running({ runErrored: 3 }) });
    expect(many.getByText(/· 3 errors/)).toBeTruthy();
  });

  it('hides both tally chips when their counts are zero', () => {
    const { queryByText } = render(TagSessionHeader, {
      props: running({ runWithTags: 0, runErrored: 0 }),
    });
    expect(queryByText(/tagged/)).toBeNull();
    expect(queryByText(/error/)).toBeNull();
  });

  it('does not show the tally during the known-tags prep phase', () => {
    const { queryByText } = render(TagSessionHeader, {
      props: running({ preparing: true, runWithTags: 5, runErrored: 2 }),
    });
    expect(queryByText(/tagged/)).toBeNull();
    expect(queryByText(/error/)).toBeNull();
  });

  it('does not show the tally while rehydrating', () => {
    const { queryByText } = render(TagSessionHeader, {
      props: props({ hydrating: true, showProgress: true, unitsDone: 10, unitsTotal: 100, runWithTags: 5, runErrored: 2 }),
    });
    expect(queryByText(/tagged/)).toBeNull();
    expect(queryByText(/error/)).toBeNull();
  });

  it('does not show the tally when no run is active', () => {
    const { queryByText } = render(TagSessionHeader, {
      props: props({ running: false, runWithTags: 5, runErrored: 2 }),
    });
    expect(queryByText(/tagged/)).toBeNull();
    expect(queryByText(/error/)).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// Time-remaining estimate (§9.11). During a live run the parent passes an `eta`
// string computed from throughput; the header renders it after the count/tally.
// ---------------------------------------------------------------------------

describe('TagSessionHeader eta', () => {
  const running = (over: Partial<Record<string, unknown>> = {}) =>
    props({ running: true, showProgress: true, unitsDone: 40, unitsTotal: 100, ...over });

  it('renders the eta string during a live run', () => {
    const { getByText } = render(TagSessionHeader, { props: running({ eta: '~4 min left' }) });
    expect(getByText(/· ~4 min left/)).toBeTruthy();
  });

  it('renders nothing when eta is null', () => {
    const { queryByText } = render(TagSessionHeader, { props: running({ eta: null }) });
    expect(queryByText(/left/)).toBeNull();
  });

  it('suppresses the eta during the known-tags prep phase', () => {
    const { queryByText } = render(TagSessionHeader, {
      props: running({ preparing: true, eta: '~4 min left' }),
    });
    expect(queryByText(/left/)).toBeNull();
  });

  it('suppresses the eta while reconnecting', () => {
    const { queryByText } = render(TagSessionHeader, {
      props: running({ reconnecting: true, eta: '~4 min left' }),
    });
    expect(queryByText(/left/)).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// Reconnect indicator (§9.4). During an SSE reconnect the store flips
// `reconnecting` on; the header must show an indeterminate bar + "reconnecting…"
// label instead of the frozen count so a 90k-file run never looks idle.
// ---------------------------------------------------------------------------

describe('TagSessionHeader reconnect indicator', () => {
  const running = (over: Partial<Record<string, unknown>> = {}) =>
    props({ running: true, showProgress: true, unitsDone: 40, unitsTotal: 100, ...over });

  it('shows the reconnecting label and an indeterminate bar while reconnecting', () => {
    const { getByText, container } = render(TagSessionHeader, {
      props: running({ reconnecting: true, runWithTags: 7 }),
    });
    expect(getByText(/reconnecting…/)).toBeTruthy();
    expect(container.querySelector('.bar.indeterminate')).not.toBeNull();
    expect(
      container.querySelector('[role="progressbar"]')?.getAttribute('aria-label'),
    ).toBe('reconnecting');
  });

  it('suppresses the normal count and live tally while reconnecting', () => {
    const { queryByText } = render(TagSessionHeader, {
      props: running({ reconnecting: true, runWithTags: 7, runErrored: 2 }),
    });
    // The determinate readout and tally chips are hidden by the reconnect branch.
    expect(queryByText(/40\/100/)).toBeNull();
    expect(queryByText(/tagged/)).toBeNull();
    expect(queryByText(/error/)).toBeNull();
  });

  it('shows the normal determinate count once reconnecting clears', () => {
    const { container, queryByText } = render(TagSessionHeader, {
      props: running({ reconnecting: false }),
    });
    expect(container.querySelector('.bar.indeterminate')).toBeNull();
    expect(queryByText(/reconnecting…/)).toBeNull();
    expect(container.querySelector('.count')?.textContent).toContain('40/100');
  });
});

// ---------------------------------------------------------------------------
// Apply CTA progress (audit: tagger apply was a static "Applying…" label for
// its whole duration; the CTA now shows a file count while the write is
// in flight).
// ---------------------------------------------------------------------------

describe('TagSessionHeader apply CTA progress', () => {
  it('shows "Apply N tags" before a write starts', () => {
    const { getByText } = render(TagSessionHeader, {
      props: props({ acceptedCount: 42 }),
    });
    expect(getByText('Apply 42 tags')).toBeTruthy();
  });

  it('shows a bare "Applying…" while applyingTotal is not yet known', () => {
    const { getByText } = render(TagSessionHeader, {
      props: props({ applying: true, applyingDone: 0, applyingTotal: 0 }),
    });
    expect(getByText('Applying…')).toBeTruthy();
  });

  it('shows "Applying… N/M files" once the write total is known', () => {
    const { getByText } = render(TagSessionHeader, {
      props: props({ applying: true, applyingDone: 3, applyingTotal: 10 }),
    });
    expect(getByText('Applying… 3/10 files')).toBeTruthy();
  });

  it('updates the count as more of the write settles', async () => {
    const { getByText, rerender } = render(TagSessionHeader, {
      props: props({ applying: true, applyingDone: 0, applyingTotal: 10 }),
    });
    expect(getByText('Applying… 0/10 files')).toBeTruthy();
    await rerender(props({ applying: true, applyingDone: 10, applyingTotal: 10 }));
    expect(getByText('Applying… 10/10 files')).toBeTruthy();
  });
});
