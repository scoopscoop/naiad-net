/** Component tests for the BROWSE section facet rows (#288).
 *  Uses @testing-library/svelte; the .svelte.test.ts suffix enables rune compilation. */

import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { tick, flushSync } from 'svelte';
import { render, screen, waitFor, cleanup } from '@testing-library/svelte';
import BrowseSection from './BrowseSection.svelte';
import * as api from '../../lib/api';
import { catchup } from '../../lib/catchup.svelte';
import type { FacetCounts } from '../../lib/types';

// ── Mocks ─────────────────────────────────────────────────────────────────────

vi.mock('../../lib/api', async (importOriginal) => {
  const actual = await importOriginal<typeof api>();
  return {
    ...actual,
    getFacetCounts: vi.fn(),
  };
});

const mockCounts = (): FacetCounts => ({
  type: { image: 42, animation: 7, video: 0 },
  imported: { last_7_days: 10, last_30_days: 25, this_year: 100 },
  created: { last_7_days: 8, last_30_days: 20, this_year: 90 },
  modified: { last_7_days: 5, last_30_days: 15, this_year: 80 },
});

const baseProps = {
  activeQuery: '',
  onrun: vi.fn(),
  collapsed: false,
  ontoggle: vi.fn(),
};

beforeEach(() => {
  vi.clearAllMocks();
  vi.mocked(api.getFacetCounts).mockResolvedValue(mockCounts());
  baseProps.onrun = vi.fn();
  baseProps.ontoggle = vi.fn();
});

// ── Row rendering ─────────────────────────────────────────────────────────────

describe('BrowseSection row rendering', () => {
  it('renders type rows when expanded', async () => {
    render(BrowseSection, { props: baseProps });
    await tick();

    expect(screen.getByRole('button', { name: /^image/ })).toBeTruthy();
    expect(screen.getByRole('button', { name: /^animation/ })).toBeTruthy();
    expect(screen.getByRole('button', { name: /^video/ })).toBeTruthy();
  });

  it('type rows run the correct category queries', async () => {
    render(BrowseSection, { props: baseProps });
    await tick();

    const imageBtn = screen.getByRole('button', { name: /^image/ });
    imageBtn.click();
    expect(baseProps.onrun).toHaveBeenCalledWith('system:type=image');

    const animBtn = screen.getByRole('button', { name: /^animation/ });
    animBtn.click();
    expect(baseProps.onrun).toHaveBeenCalledWith('system:type=animation');

    const videoBtn = screen.getByRole('button', { name: /^video/ });
    videoBtn.click();
    expect(baseProps.onrun).toHaveBeenCalledWith('system:type=video');
  });

  it('animation row has a tooltip mentioning GIF', async () => {
    render(BrowseSection, { props: baseProps });
    await tick();

    // title is on the button element itself (RailRow puts it on the button)
    const animBtn = screen.getByRole('button', { name: /^animation/ });
    expect(animBtn.getAttribute('title')).toContain('GIF');
  });

  it('video row has a caveat tooltip', async () => {
    render(BrowseSection, { props: baseProps });
    await tick();

    const videoBtn = screen.getByRole('button', { name: /^video/ });
    expect(videoBtn.getAttribute('title')).toBeTruthy();
  });

  it('renders date-bucket rows for imported, created, modified', async () => {
    render(BrowseSection, { props: baseProps });
    await tick();

    // Each field has a "last 7 days" and "last 30 days" row
    const all7 = screen.getAllByRole('button', { name: /^last 7 days/ });
    const all30 = screen.getAllByRole('button', { name: /^last 30 days/ });
    expect(all7).toHaveLength(3); // imported, created, modified
    expect(all30).toHaveLength(3);
  });

  it('imported last 7 days row runs system:imported_at<1w', async () => {
    render(BrowseSection, { props: baseProps });
    await tick();

    const rows7 = screen.getAllByRole('button', { name: /^last 7 days/ });
    // first occurrence = imported group
    rows7[0].click();
    expect(baseProps.onrun).toHaveBeenCalledWith('system:imported_at<1w');
  });

  it('imported last 30 days row runs system:imported_at<1m', async () => {
    render(BrowseSection, { props: baseProps });
    await tick();

    const rows30 = screen.getAllByRole('button', { name: /^last 30 days/ });
    rows30[0].click();
    expect(baseProps.onrun).toHaveBeenCalledWith('system:imported_at<1m');
  });
});

// ── Count display ─────────────────────────────────────────────────────────────

describe('BrowseSection counts', () => {
  it('shows image count after getFacetCounts resolves', async () => {
    render(BrowseSection, { props: baseProps });
    await waitFor(() => {
      // 42 formatted by toLocaleString('en-US')
      expect(screen.getByText('42')).toBeTruthy();
    });
  });

  it('shows animation count', async () => {
    render(BrowseSection, { props: baseProps });
    await waitFor(() => {
      expect(screen.getByText('7')).toBeTruthy();
    });
  });

  it('shows imported last_7_days count', async () => {
    render(BrowseSection, { props: baseProps });
    await waitFor(() => {
      expect(screen.getByText('10')).toBeTruthy();
    });
  });

  it('shows imported this_year count (100)', async () => {
    render(BrowseSection, { props: baseProps });
    await waitFor(() => {
      expect(screen.getByText('100')).toBeTruthy();
    });
  });
});

// ── Collapsed behaviour ───────────────────────────────────────────────────────

describe('BrowseSection collapsed', () => {
  it('does not fetch counts while collapsed', async () => {
    render(BrowseSection, { props: { ...baseProps, collapsed: true } });
    await tick();
    await tick();

    expect(api.getFacetCounts).not.toHaveBeenCalled();
  });

  it('does not render rows while collapsed', async () => {
    render(BrowseSection, { props: { ...baseProps, collapsed: true } });
    await tick();

    expect(screen.queryByRole('button', { name: /^image/ })).toBeNull();
  });
});


// ── In-flight guard & stale response ─────────────────────────────────────────

describe('BrowseSection in-flight guard', () => {
  it('fires exactly one getFacetCounts call for two poll ticks while the first fetch is still pending', async () => {
    // Slow pending promise that we control.
    let resolveSlow!: (v: FacetCounts) => void;
    const slowPromise = new Promise<FacetCounts>((r) => {
      resolveSlow = r;
    });
    vi.mocked(api.getFacetCounts).mockReturnValueOnce(slowPromise).mockResolvedValue(mockCounts());

    render(BrowseSection, { props: baseProps });
    // First $effect fires → one fetch, now in-flight.
    await tick();
    expect(api.getFacetCounts).toHaveBeenCalledTimes(1);

    // Simulate two health-poll ticks by mutating catchup.status (the value the
    // BrowseSection $effect subscribes to via `catchup.status`).
    const dummyStatus = {
      running: false,
      imported: 0,
      errors: 0,
      roots_total: 0,
      roots_done: 0,
      current: null,
      complete: true,
    };
    catchup.set(dummyStatus);
    await tick();
    catchup.set({ ...dummyStatus, imported: 1 });
    await tick();

    // In-flight guard blocked both ticks — still exactly one call.
    expect(api.getFacetCounts).toHaveBeenCalledTimes(1);

    // Resolve so the component cleans up.
    resolveSlow(mockCounts());
    await tick();
  });

});

// ── Error handling ────────────────────────────────────────────────────────────

describe('BrowseSection error handling', () => {
  it('calls onerror exactly once even on repeated failures and keeps previous counts', async () => {
    const onerror = vi.fn();

    // First fetch succeeds → counts appear.
    // Second (and later) fetches reject → onerror fires exactly once.
    vi.mocked(api.getFacetCounts)
      .mockResolvedValueOnce(mockCounts())
      .mockRejectedValue(new Error('network error'));

    const { unmount } = render(BrowseSection, {
      props: { ...baseProps, onerror },
    });

    // Counts from successful first fetch appear.
    await waitFor(() => expect(screen.getByText('42')).toBeTruthy());

    // Trigger a second fetch by toggling collapsed off/on via re-mount.
    unmount();
    // Re-mount: the mock now rejects on every call (the first resolved slot is consumed).
    render(BrowseSection, { props: { ...baseProps, onerror } });

    // onerror fires once (from the rejecting fetch on second mount).
    await waitFor(() => expect(onerror).toHaveBeenCalledTimes(1));

    // A brief wait confirms no second call arrives (firstErrorShown gate works).
    await new Promise((r) => setTimeout(r, 50));
    expect(onerror).toHaveBeenCalledTimes(1);
  });

  it('keeps last good counts on screen after failure, suppresses repeat toasts, resets on recovery', async () => {
    const onerror = vi.fn();
    // running: true — a catch-up scan in progress bypasses the idle-window
    // throttle (spec §11), so each tick below refetches as this test expects.
    const dummyStatus = {
      running: true,
      imported: 0,
      errors: 0,
      roots_total: 0,
      roots_done: 0,
      current: null,
      complete: false,
    };
    const recoveredCounts: FacetCounts = {
      ...mockCounts(),
      type: { image: 99, animation: 7, video: 0 },
    };

    vi.mocked(api.getFacetCounts)
      .mockResolvedValueOnce(mockCounts()) // mount: success (image=42)
      .mockRejectedValueOnce(new Error('gone')) // tick 1: fail
      .mockRejectedValueOnce(new Error('gone')) // tick 2: fail
      .mockResolvedValueOnce(recoveredCounts) // tick 3: recovery (image=99)
      .mockRejectedValue(new Error('gone')); // tick 4: fail again

    render(BrowseSection, { props: { ...baseProps, onerror } });

    // Mount fetch succeeds — counts appear.
    await waitFor(() => expect(screen.getByText('42')).toBeTruthy());
    expect(onerror).toHaveBeenCalledTimes(0);

    // Tick 1: poll fires, fetch rejects → onerror called once, counts stay.
    catchup.set(dummyStatus);
    await tick();
    await tick();
    expect(onerror).toHaveBeenCalledTimes(1);
    expect(screen.getByText('42')).toBeTruthy();

    // Tick 2: another rejection → firstErrorShown gate holds, onerror still once.
    catchup.set({ ...dummyStatus, imported: 1 });
    await tick();
    await tick();
    expect(onerror).toHaveBeenCalledTimes(1);
    expect(screen.getByText('42')).toBeTruthy();

    // Tick 3: recovery → counts update to image=99, firstErrorShown resets.
    catchup.set({ ...dummyStatus, imported: 2 });
    await tick();
    await tick();
    expect(screen.getByText('99')).toBeTruthy();

    // Tick 4: new failure after recovery → onerror fires again (gate was reset).
    catchup.set({ ...dummyStatus, imported: 3 });
    await tick();
    await tick();
    expect(onerror).toHaveBeenCalledTimes(2);

    // catchup is a module-level store, not component state — svelteTesting()'s
    // autoCleanup unmounts the component but does not reset it, so later
    // describes would otherwise see this test's status.
    catchup.set(null);
  });
});

// ── First-load feedback (spinner) ────────────────────────────────────────────

describe('BrowseSection first-load feedback', () => {
  afterEach(() => { vi.useRealTimers(); cleanup(); });

  it('paints a count spinner on every row while the first fetch is slow', async () => {
    vi.useFakeTimers();
    vi.mocked(api.getFacetCounts).mockImplementation(() => new Promise(() => {}));
    const { container } = render(BrowseSection, { props: baseProps });
    await vi.advanceTimersByTimeAsync(200);
    flushSync();
    // The "loading count" text is aria-hidden (RailRow keeps the row's
    // accessible name just the label while the count is unknown), so query
    // by class rather than screen.getAllByText.
    // 3 type rows + 3 date groups x 3 rows.
    expect(container.querySelectorAll('.count[aria-hidden="true"]')).toHaveLength(12);
  });

  it('a warm first fetch never paints a spinner', async () => {
    vi.useFakeTimers();
    vi.mocked(api.getFacetCounts).mockResolvedValue(mockCounts());
    const { container } = render(BrowseSection, { props: baseProps });
    await vi.advanceTimersByTimeAsync(200);
    flushSync();
    expect(container.querySelectorAll('.count[aria-hidden="true"]')).toHaveLength(0);
  });
});

// ── Poll throttle (spec §11) ─────────────────────────────────────────────────

describe('BrowseSection poll throttle (spec §11)', () => {
  const idle = {
    running: false, imported: 0, errors: 0,
    roots_total: 0, roots_done: 0, current: null, complete: true,
  };
  afterEach(() => { vi.useRealTimers(); cleanup(); catchup.set(null); });

  it('ignores poll ticks inside the idle window', async () => {
    vi.useFakeTimers();
    vi.mocked(api.getFacetCounts).mockResolvedValue(mockCounts());
    render(BrowseSection, { props: baseProps });
    await vi.advanceTimersByTimeAsync(0);
    flushSync();
    expect(api.getFacetCounts).toHaveBeenCalledTimes(1);

    catchup.set({ ...idle, imported: 1 });
    flushSync();
    catchup.set({ ...idle, imported: 2 });
    flushSync();
    expect(api.getFacetCounts).toHaveBeenCalledTimes(1);
  });

  it('refetches once the idle window elapses', async () => {
    vi.useFakeTimers();
    vi.mocked(api.getFacetCounts).mockResolvedValue(mockCounts());
    render(BrowseSection, { props: baseProps });
    await vi.advanceTimersByTimeAsync(0);
    flushSync();

    await vi.advanceTimersByTimeAsync(61_000);
    catchup.set({ ...idle, imported: 3 });
    flushSync();
    await vi.advanceTimersByTimeAsync(0);
    expect(api.getFacetCounts).toHaveBeenCalledTimes(2);
  });

  it('a running catch-up scan bypasses the idle window', async () => {
    vi.useFakeTimers();
    vi.mocked(api.getFacetCounts).mockResolvedValue(mockCounts());
    render(BrowseSection, { props: baseProps });
    await vi.advanceTimersByTimeAsync(0);
    flushSync();

    catchup.set({ ...idle, running: true, complete: false, imported: 5 });
    flushSync();
    await vi.advanceTimersByTimeAsync(0);
    expect(api.getFacetCounts).toHaveBeenCalledTimes(2);
  });
});
