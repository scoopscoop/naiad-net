import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, within } from '@testing-library/svelte';
import TitleBar from './TitleBar.svelte';
import { tabs } from '../lib/tabs.svelte';
import * as api from '../lib/api';
import { DEFAULT_SORT } from '../lib/gallery-sort';
import { createTagSession, type TagSessionDeps } from '../lib/tag-session.svelte';
import type { TagSessionApplySummary, TagSessionUnapplySummary } from '../lib/types';

// onResized hands back a promise that resolves to an unlisten fn; the test
// captures the callback so it can drive a fake resize.
let resizeCb: (() => void) | undefined;
const win = {
  minimize: vi.fn(),
  toggleMaximize: vi.fn(),
  close: vi.fn(),
  isMaximized: vi.fn(async () => false),
  onResized: vi.fn(async (cb: () => void) => {
    resizeCb = cb;
    return () => {};
  }),
};
vi.mock('@tauri-apps/api/window', () => ({ getCurrentWindow: () => win }));

const file = (hash: string, name: string) => ({
  hash,
  name,
  size: 1,
  path: `/${name}`,
  imported_at: 100,
  created_at: 80,
  modified_at: 90,
  mime: 'image/png',
});

function resetTabs() {
  for (const tab of [...tabs.list]) {
    if (tab.kind === 'detail' || tab.kind === 'tag-session') tabs.close(tab.id);
  }
  while (tabs.galleryCount > 1) {
    const gallery = [...tabs.list].reverse().find((t) => t.kind === 'gallery');
    if (gallery) tabs.close(gallery.id);
  }
  const gallery = tabs.list.find((t) => t.kind === 'gallery');
  if (gallery?.kind === 'gallery') {
    gallery.query = '';
    gallery.files = [];
    gallery.sort = { ...DEFAULT_SORT };
    gallery.scrollTop = 0;
    tabs.activate(gallery.id);
  }
}

async function makeStripOverflow(container: HTMLElement) {
  const strip = container.querySelector('.strip') as HTMLDivElement;
  const tabNav = container.querySelector('.tab-nav') as HTMLDivElement;
  Object.defineProperties(strip, {
    scrollWidth: { configurable: true, value: 600 },
    clientWidth: { configurable: true, value: 200 },
    scrollLeft: { configurable: true, writable: true, value: 0 },
  });
  Object.defineProperty(tabNav, 'clientWidth', { configurable: true, value: 200 });
  await fireEvent.scroll(strip);
  return strip;
}

describe('TitleBar', () => {
  beforeEach(() => {
    // Reset the shared singleton between tests.
    resetTabs();
    vi.spyOn(api, 'health').mockResolvedValue({
      ok: true,
      watch: null,
      scan: null,
      warmup: null,
      relations: null,
    });
    win.minimize.mockReset();
    win.toggleMaximize.mockReset();
    win.close.mockReset();
    resizeCb = undefined;
    win.isMaximized.mockReset();
    win.isMaximized.mockResolvedValue(false);
    win.onResized.mockReset();
    win.onResized.mockImplementation(async (cb: () => void) => {
      resizeCb = cb;
      return () => {};
    });
  });

  it('always shows the gallery tab', () => {
    render(TitleBar);
    expect(screen.getByText('all media')).toBeInTheDocument();
  });

  it('renders a tab per open detail file', () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    tabs.openDetail([file('b', 'b.png')], 0);
    render(TitleBar);
    expect(screen.getByText('a.png')).toBeInTheDocument();
    expect(screen.getByText('b.png')).toBeInTheDocument();
  });

  it('clicking the gallery tab activates it', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    render(TitleBar);
    expect(tabs.activeGallery).toBeNull();
    await fireEvent.click(screen.getByText('all media'));
    expect(tabs.activeGallery).not.toBeNull();
  });

  it('clicking a detail tab close button removes it', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    render(TitleBar);
    await fireEvent.click(screen.getByLabelText('close a.png'));
    expect(tabs.list.filter((t) => t.kind === 'detail')).toHaveLength(0);
  });

  it('renders and closes extra gallery tabs', async () => {
    const g = tabs.openGallery();
    g.query = 'character:samus';
    render(TitleBar);
    expect(screen.getByText('character:samus')).toBeInTheDocument();
    await fireEvent.click(screen.getByLabelText('close character:samus'));
    expect(tabs.galleryCount).toBe(1);
  });

  it('shows overflow controls only when tabs overflow and updates their edge state', async () => {
    const { container } = render(TitleBar);
    expect(screen.queryByLabelText('scroll tabs left')).not.toBeInTheDocument();

    const strip = await makeStripOverflow(container);
    expect(screen.getByLabelText('scroll tabs left')).toBeDisabled();
    expect(screen.getByLabelText('scroll tabs right')).not.toBeDisabled();
    expect(screen.getByLabelText('show all tabs')).toBeInTheDocument();

    strip.scrollLeft = 400;
    await fireEvent.scroll(strip);
    expect(screen.getByLabelText('scroll tabs left')).not.toBeDisabled();
    expect(screen.getByLabelText('scroll tabs right')).toBeDisabled();
  });

  it('hides overflow controls when tabs fit without the controls themselves', async () => {
    const { container } = render(TitleBar);
    const strip = await makeStripOverflow(container);
    const tabNav = container.querySelector('.tab-nav') as HTMLDivElement;

    Object.defineProperty(tabNav, 'clientWidth', { configurable: true, value: 600 });
    await fireEvent.scroll(strip);

    expect(screen.queryByLabelText('scroll tabs left')).not.toBeInTheDocument();
    expect(screen.queryByLabelText('show all tabs')).not.toBeInTheDocument();
  });

  it('maps the vertical wheel to horizontal tab scrolling', async () => {
    const { container } = render(TitleBar);
    const strip = await makeStripOverflow(container);
    const wheel = new WheelEvent('wheel', { deltaY: 40, bubbles: true, cancelable: true });

    strip.dispatchEvent(wheel);

    expect(wheel.defaultPrevented).toBe(true);
    expect(strip.scrollLeft).toBe(40);
  });

  it('lists every tab in the overflow menu and activates the selected tab', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    expect(screen.getByRole('menu', { name: 'open tabs' })).toBeInTheDocument();
    expect(screen.getByRole('menuitem', { name: 'a.png' }).querySelector('img.chip')).toHaveAttribute(
      'src',
      api.thumbUrl('a'),
    );
    await fireEvent.click(screen.getByRole('menuitem', { name: 'all media' }));

    expect(tabs.activeGallery).not.toBeNull();
    expect(screen.queryByRole('menu', { name: 'open tabs' })).not.toBeInTheDocument();
  });

  it('closes the overflow menu when the tabs stop overflowing', async () => {
    const { container } = render(TitleBar);
    const strip = await makeStripOverflow(container);
    const tabNav = container.querySelector('.tab-nav') as HTMLDivElement;

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    expect(screen.getByRole('menu', { name: 'open tabs' })).toBeInTheDocument();

    Object.defineProperty(tabNav, 'clientWidth', { configurable: true, value: 600 });
    await fireEvent.scroll(strip);
    expect(screen.queryByLabelText('show all tabs')).not.toBeInTheDocument();

    Object.defineProperty(tabNav, 'clientWidth', { configurable: true, value: 200 });
    await fireEvent.scroll(strip);
    expect(screen.getByLabelText('show all tabs')).toHaveAttribute('aria-expanded', 'false');
    expect(screen.queryByRole('menu', { name: 'open tabs' })).not.toBeInTheDocument();
  });

  it('gives the overflow menu a single tab stop with roving focus', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    tabs.openDetail([file('b', 'b.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    const trigger = screen.getByLabelText('show all tabs');
    await fireEvent.click(trigger);
    expect(trigger).toHaveAttribute('aria-controls', 'tab-overflow-menu');
    expect(screen.getByRole('menu', { name: 'open tabs' })).toHaveAttribute('id', 'tab-overflow-menu');

    const menu = screen.getByRole('menu', { name: 'open tabs' });
    // Every owned element of the menu carries role=menuitem, close buttons
    // included, but only the rows take part in the roving sequence.
    const items = () => Array.from(menu.querySelectorAll('[role="menuitem"]'));
    const rows = () => Array.from(menu.querySelectorAll('.menu-open'));
    expect(items()).toHaveLength(5);
    expect(rows()).toHaveLength(3);
    expect(menu.querySelectorAll('.menu-x')).toHaveLength(2);
    const stops = () => items().filter((el) => el.getAttribute('tabindex') === '0');
    expect(stops()).toHaveLength(1);
    expect(stops()[0]).toBe(rows()[0]);

    // One press per row, not one press per focusable control.
    await fireEvent.keyDown(menu, { key: 'ArrowDown' });
    expect(stops()[0]).toBe(rows()[1]);
    expect(rows()[1]).toHaveFocus();
    await fireEvent.keyDown(menu, { key: 'ArrowDown' });
    expect(rows()[2]).toHaveFocus();

    await fireEvent.keyDown(menu, { key: 'End' });
    expect(rows()[2]).toHaveFocus();
    await fireEvent.keyDown(menu, { key: 'ArrowDown' });
    expect(rows()[0]).toHaveFocus();
    await fireEvent.keyDown(menu, { key: 'ArrowUp' });
    expect(rows()[2]).toHaveFocus();
    expect(stops()).toHaveLength(1);
  });

  it('keeps exactly one tab stop while focus rests on a row close button', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    const menu = screen.getByRole('menu', { name: 'open tabs' });
    const stops = () =>
      Array.from(menu.querySelectorAll('[role="menuitem"]')).filter(
        (el) => el.getAttribute('tabindex') === '0',
      );

    await fireEvent.keyDown(menu, { key: 'ArrowDown' });
    await fireEvent.keyDown(menu, { key: 'ArrowRight' });

    const closer = screen.getByLabelText('close a.png from menu');
    await vi.waitFor(() => expect(closer).toHaveFocus());
    expect(stops()).toEqual([closer]);
  });

  it('moves focus from the expanded trigger into the menu with ArrowDown and ArrowUp', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    // ArrowDown on the collapsed trigger opens the menu on the first row.
    const trigger = screen.getByLabelText('show all tabs');
    await fireEvent.keyDown(trigger, { key: 'ArrowDown' });
    await vi.waitFor(() => expect(screen.getByRole('menuitem', { name: 'all media' })).toHaveFocus());

    // Re-focusing the trigger while expanded keeps the arrows live.
    trigger.focus();
    await fireEvent.keyDown(trigger, { key: 'ArrowUp' });
    await vi.waitFor(() => expect(screen.getByRole('menuitem', { name: 'a.png' })).toHaveFocus());

    trigger.focus();
    await fireEvent.keyDown(trigger, { key: 'ArrowDown' });
    await vi.waitFor(() => expect(screen.getByRole('menuitem', { name: 'all media' })).toHaveFocus());
    expect(screen.getByRole('menu', { name: 'open tabs' })).toBeInTheDocument();
  });

  it('reaches a row close button with ArrowRight and returns with ArrowLeft', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    const menu = screen.getByRole('menu', { name: 'open tabs' });

    // The single gallery tab is not closable, so ArrowRight is a no-op there.
    await fireEvent.keyDown(menu, { key: 'ArrowRight' });
    expect(screen.getByRole('menuitem', { name: 'all media' })).not.toHaveFocus();

    await fireEvent.keyDown(menu, { key: 'ArrowDown' });
    expect(screen.getByRole('menuitem', { name: 'a.png' })).toHaveFocus();

    await fireEvent.keyDown(menu, { key: 'ArrowRight' });
    await vi.waitFor(() => expect(screen.getByLabelText('close a.png from menu')).toHaveFocus());
    await fireEvent.keyDown(menu, { key: 'ArrowLeft' });
    await vi.waitFor(() => expect(screen.getByRole('menuitem', { name: 'a.png' })).toHaveFocus());
  });

  it('closes the focused row with Delete', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    tabs.openDetail([file('b', 'b.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    const menu = screen.getByRole('menu', { name: 'open tabs' });
    await fireEvent.keyDown(menu, { key: 'ArrowDown' });
    await fireEvent.keyDown(menu, { key: 'Delete' });

    await vi.waitFor(() => expect(screen.queryByText('a.png')).not.toBeInTheDocument());
    expect(tabs.list.filter((t) => t.kind === 'detail')).toHaveLength(1);
  });

  it('keeps the overflow menu open while a scroll arrow is used', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    const { container } = render(TitleBar);
    const strip = await makeStripOverflow(container);
    (strip as HTMLDivElement & { scrollBy: unknown }).scrollBy = vi.fn();

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    const arrow = screen.getByLabelText('scroll tabs right');
    await fireEvent.pointerDown(arrow);
    await fireEvent.click(arrow);

    expect(screen.getByRole('menu', { name: 'open tabs' })).toBeInTheDocument();
  });

  it('dismisses the overflow menu when a strip tab is activated', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    const strip = container.querySelector('.strip') as HTMLElement;
    await fireEvent.click(within(strip).getByText('a.png'));

    expect(screen.queryByRole('menu', { name: 'open tabs' })).not.toBeInTheDocument();
    expect(document.activeElement).not.toBe(document.body);
  });

  it('dismisses the overflow menu when a strip tab is closed', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    tabs.openDetail([file('b', 'b.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    const strip = container.querySelector('.strip') as HTMLElement;
    await fireEvent.click(within(strip).getByLabelText('close a.png'));

    await vi.waitFor(() =>
      expect(screen.queryByRole('menu', { name: 'open tabs' })).not.toBeInTheDocument(),
    );
    await vi.waitFor(() => expect(document.activeElement).not.toBe(document.body));
  });

  it('keeps exactly one menu tab stop after the tab list shrinks', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    tabs.openDetail([file('b', 'b.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    const menu = screen.getByRole('menu', { name: 'open tabs' });
    await fireEvent.keyDown(menu, { key: 'End' });
    await vi.waitFor(() => expect(screen.getByRole('menuitem', { name: 'b.png' })).toHaveFocus());
    await fireEvent.keyDown(menu, { key: 'ArrowRight' });
    await vi.waitFor(() =>
      expect(screen.getByLabelText('close b.png from menu')).toHaveFocus(),
    );

    for (const tab of tabs.list.filter((t) => t.kind === 'detail')) tabs.close(tab.id);

    await vi.waitFor(() => {
      const stops = Array.from(menu.querySelectorAll('[role="menuitem"]')).filter(
        (el) => el.getAttribute('tabindex') === '0',
      );
      expect(stops).toHaveLength(1);
    });
  });

  it('dismisses the overflow menu when focus leaves the tab navigation', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    const menu = screen.getByRole('menu', { name: 'open tabs' });
    await fireEvent.focusOut(menu, { relatedTarget: screen.getByLabelText('minimize') });

    expect(screen.queryByRole('menu', { name: 'open tabs' })).not.toBeInTheDocument();
  });

  it('closes a tab straight from the overflow menu without activating it', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    tabs.openDetail([file('b', 'b.png')], 0);
    const galleryId = tabs.list[0].id;
    tabs.activate(galleryId);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    await fireEvent.click(screen.getByLabelText('close a.png from menu'));

    expect(tabs.list.filter((t) => t.kind === 'detail').map((t) => t.id)).toHaveLength(1);
    expect(screen.queryByLabelText('close a.png from menu')).not.toBeInTheDocument();
    // Activation must not have followed the close.
    expect(tabs.activeId).toBe(galleryId);
    // Menu stays open, focus moves to the row that took the closed tab's place.
    expect(screen.getByRole('menu', { name: 'open tabs' })).toBeInTheDocument();
    await vi.waitFor(() => expect(screen.getByRole('menuitem', { name: 'b.png' })).toHaveFocus());
  });

  it('dismisses the overflow menu when closing a row stops the overflow', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);
    const tabNav = container.querySelector('.tab-nav') as HTMLDivElement;

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    // The remaining tabs will fit once this one is gone.
    Object.defineProperty(tabNav, 'clientWidth', { configurable: true, value: 600 });
    await fireEvent.click(screen.getByLabelText('close a.png from menu'));

    await vi.waitFor(() => {
      expect(screen.queryByRole('menu', { name: 'open tabs' })).not.toBeInTheDocument();
      expect(screen.queryByLabelText('show all tabs')).not.toBeInTheDocument();
    });
    // The trigger unmounted with the overflow: focus falls back to the strip.
    await vi.waitFor(() => expect(document.activeElement).not.toBe(document.body));
    expect(container.querySelector('.strip')).toContainElement(
      document.activeElement as HTMLElement,
    );
  });

  it('keeps focus in the strip when a resize collapses the overflow menu', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    const { container } = render(TitleBar);
    const strip = await makeStripOverflow(container);
    const tabNav = container.querySelector('.tab-nav') as HTMLDivElement;

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    screen.getByRole('menuitem', { name: 'a.png' }).focus();

    Object.defineProperty(tabNav, 'clientWidth', { configurable: true, value: 600 });
    await fireEvent.scroll(strip);

    await vi.waitFor(() => expect(document.activeElement).not.toBe(document.body));
    expect(strip).toContainElement(document.activeElement as HTMLElement);
  });

  it('single gallery tab offers no close row in the overflow menu', async () => {
    const { container } = render(TitleBar);
    await makeStripOverflow(container);
    await fireEvent.click(screen.getByLabelText('show all tabs'));
    expect(screen.queryByLabelText('close all media from menu')).not.toBeInTheDocument();
  });

  it('dismisses the overflow menu and refocuses the trigger on Escape', async () => {
    tabs.openDetail([file('a', 'a.png')], 0);
    const { container } = render(TitleBar);
    await makeStripOverflow(container);

    await fireEvent.click(screen.getByLabelText('show all tabs'));
    await fireEvent.keyDown(screen.getByRole('menu', { name: 'open tabs' }), { key: 'Escape' });
    expect(screen.queryByRole('menu', { name: 'open tabs' })).not.toBeInTheDocument();
    expect(screen.getByLabelText('show all tabs')).toHaveFocus();
  });

  it('scrolls a newly active tab into view', async () => {
    const scrollIntoView = vi.fn();
    Object.defineProperty(HTMLElement.prototype, 'scrollIntoView', {
      configurable: true,
      value: scrollIntoView,
    });
    try {
      render(TitleBar);
      tabs.openDetail([file('a', 'a.png')], 0);
      await vi.waitFor(() => expect(scrollIntoView).toHaveBeenCalled());
    } finally {
      delete (HTMLElement.prototype as { scrollIntoView?: unknown }).scrollIntoView;
    }
  });

  // --- §9.17 tag-session tab progress badge ----------------------------------

  function stubStream() {
    const calls: { handlers: any }[] = [];
    const stream: TagSessionDeps['stream'] = (_pluginId, _hashes, handlers) => {
      calls.push({ handlers });
      return () => {};
    };
    return { stream, calls };
  }

  function sessionDeps(over: Partial<TagSessionDeps> = {}): TagSessionDeps {
    return {
      stream: stubStream().stream,
      apply: vi.fn(async () => ({ files: 0, mappings_applied: 0, skipped: 0, service_id: 1, origin: 'hydrus' } as TagSessionApplySummary)),
      unapply: vi.fn(async () => ({ files: 0, mappings_removed: 0, skipped: 0 } as TagSessionUnapplySummary)),
      knownTags: vi.fn(async () => []),
      ...over,
    };
  }

  /** Push a tag-session tab whose session is driven by an injected stub stream,
   *  so the badge's live state is controllable (openTagSession would give a real
   *  idle session with no way to enter the running state). */
  function pushRunningSession(files = 4) {
    const st = stubStream();
    const fs = Array.from({ length: files }, (_, i) => file(`h${i}`, `f${i}.png`));
    const session = createTagSession(fs, sessionDeps({ stream: st.stream }));
    session.setMethod('hydrus');
    const tab = { kind: 'tag-session' as const, id: 90000, files: fs, session, sessionId: null };
    tabs.list.push(tab);
    return { tab, session, st };
  }

  it('shows a live percentage badge on a running tag-session tab', async () => {
    const { tab, session, st } = pushRunningSession(4);
    await session.run(); // enters the streaming phase (unitsTotal = 4 files × 1 method)
    st.calls[0].handlers.onResult({ hash: 'h0', tags: ['a'], index: 1, total: 4 }); // unitsDone = 1
    const { container } = render(TitleBar);
    const badge = await vi.waitFor(() => {
      const b = container.querySelector('.tab .badge.run');
      if (!b) throw new Error('badge not rendered');
      return b as HTMLElement;
    });
    expect(badge.textContent).toContain('25%');
    tabs.close(tab.id);
  });

  it('shows no badge on a settled (idle) tag-session tab', () => {
    const { tab } = pushRunningSession(4);
    // Never call run() → session stays idle → tabProgress returns null.
    const { container } = render(TitleBar);
    expect(container.querySelector('.tab .badge')).toBeNull();
    tabs.close(tab.id);
  });

  // --- §9.24 terminal-outcome badge on a background tab ----------------------

  /** Drive a session through a full run to its terminal state via the injected
   *  stub, resolving/erroring the given counts then firing onSummary. */
  async function finishRun(session: any, st: ReturnType<typeof stubStream>, resolved: number, errored: number) {
    await session.run();
    const h = st.calls[0].handlers;
    const total = resolved + errored;
    // Use the session's real file hashes (h0..) so the store's rowIndexByHash
    // resolves each event to a row and the tallies actually move.
    for (let i = 0; i < resolved; i++) h.onResult({ hash: `h${i}`, tags: ['a'], index: i + 1, total });
    for (let i = 0; i < errored; i++) h.onFileError({ hash: `h${resolved + i}`, message: 'boom', index: resolved + i + 1, total });
    h.onSummary({});
  }

  it('shows a "done" outcome badge on a completed background tag-session tab', async () => {
    const { tab, session, st } = pushRunningSession(4);
    await finishRun(session, st, 4, 0);
    // tab is not active (gallery stays active) → outcome badge announces it.
    const { container } = render(TitleBar);
    const badge = await vi.waitFor(() => {
      const b = container.querySelector('.tab .badge.outcome.done');
      if (!b) throw new Error('outcome badge not rendered');
      return b as HTMLElement;
    });
    expect(badge.textContent).toContain('done');
    tabs.close(tab.id);
  });

  it('shows a warn outcome badge with the error count when a run errored', async () => {
    const { tab, session, st } = pushRunningSession(4);
    await finishRun(session, st, 2, 2);
    const { container } = render(TitleBar);
    const badge = await vi.waitFor(() => {
      const b = container.querySelector('.tab .badge.outcome.done-warn');
      if (!b) throw new Error('warn outcome badge not rendered');
      return b as HTMLElement;
    });
    expect(badge.textContent).toContain('2⚠');
    tabs.close(tab.id);
  });

  it('hides the outcome badge on the active tab (the reviewer is looking at it)', async () => {
    const { tab, session, st } = pushRunningSession(4);
    await finishRun(session, st, 4, 0);
    tabs.activate(tab.id); // reviewer switches to the finished session
    const { container } = render(TitleBar);
    expect(container.querySelector('.tab .badge.outcome')).toBeNull();
    tabs.close(tab.id);
  });

  it('clears the outcome once markOutcomeSeen() runs (pane mounted)', async () => {
    const { tab, session, st } = pushRunningSession(4);
    await finishRun(session, st, 4, 0);
    expect(session.outcomeSeen).toBe(false);
    session.markOutcomeSeen(); // the pane's mounted-and-settled effect
    const { container } = render(TitleBar);
    expect(container.querySelector('.tab .badge.outcome')).toBeNull();
    tabs.close(tab.id);
  });

  it('wires the window control buttons', async () => {
    render(TitleBar);
    await fireEvent.click(screen.getByLabelText('minimize'));
    await fireEvent.click(screen.getByLabelText('maximize'));
    await fireEvent.click(screen.getByLabelText('close window'));
    expect(win.minimize).toHaveBeenCalled();
    expect(win.toggleMaximize).toHaveBeenCalled();
    expect(win.close).toHaveBeenCalled();
  });

  // --- #278 maximize/restore glyph -----------------------------------------

  /** The single maximize/restore button lives in the window controls; identify
   *  it by whichever of the two aria-labels is currently rendered. */
  function maxButton() {
    return screen.queryByLabelText('maximize') ?? screen.queryByLabelText('restore');
  }

  it('shows the maximize glyph when the window is not maximized', async () => {
    win.isMaximized.mockResolvedValue(false);
    render(TitleBar);
    await vi.waitFor(() => expect(screen.getByLabelText('maximize')).toBeInTheDocument());
    expect(screen.queryByLabelText('restore')).not.toBeInTheDocument();
    // The maximize glyph is a single square, no back-window path.
    expect(maxButton()?.querySelectorAll('rect')).toHaveLength(1);
    expect(maxButton()?.querySelectorAll('path')).toHaveLength(0);
  });

  it('shows the restore glyph when the window starts maximized', async () => {
    win.isMaximized.mockResolvedValue(true);
    render(TitleBar);
    await vi.waitFor(() => expect(screen.getByLabelText('restore')).toBeInTheDocument());
    expect(screen.queryByLabelText('maximize')).not.toBeInTheDocument();
    // The restore glyph adds the offset back-window behind the front square.
    expect(maxButton()?.querySelectorAll('rect')).toHaveLength(1);
    expect(maxButton()?.querySelectorAll('path')).toHaveLength(1);
    // The button still drives toggleMaximize.
    await fireEvent.click(screen.getByLabelText('restore'));
    expect(win.toggleMaximize).toHaveBeenCalled();
  });

  it('flips the glyph to restore when a resize maximizes the window', async () => {
    win.isMaximized.mockResolvedValue(false);
    render(TitleBar);
    await vi.waitFor(() => expect(screen.getByLabelText('maximize')).toBeInTheDocument());

    // A resize event from any route (button, drag-region double-click, Win+Up,
    // snap) re-queries isMaximized — simulate the window becoming maximized.
    win.isMaximized.mockResolvedValue(true);
    resizeCb?.();
    await vi.waitFor(() => expect(screen.getByLabelText('restore')).toBeInTheDocument());

    // ...and back to maximize when it is restored.
    win.isMaximized.mockResolvedValue(false);
    resizeCb?.();
    await vi.waitFor(() => expect(screen.getByLabelText('maximize')).toBeInTheDocument());
  });
});
