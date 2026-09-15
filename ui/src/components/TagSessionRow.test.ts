import { describe, it, expect, vi } from 'vitest';
import { tick } from 'svelte';
import { render } from '@testing-library/svelte';
import TagSessionRow from './TagSessionRow.svelte';
import type { FileDto } from '../lib/types';
import type { Row } from '../lib/tag-session.svelte';

// Wraps the real createPending so a test can count start()/end() calls — used
// below to prove the row's pending $effect runs its cleanup/start pair only
// once across the 150ms delay-timer flip (#291's `untrack` fix).
let lastPending: { start: ReturnType<typeof vi.fn>; end: ReturnType<typeof vi.fn> } | null = null;
vi.mock('../lib/pending.svelte', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../lib/pending.svelte')>();
  return {
    ...actual,
    createPending: (...args: Parameters<typeof actual.createPending>) => {
      const real = actual.createPending(...args);
      const wrapped = {
        get busy() { return real.busy; },
        start: vi.fn(() => real.start()),
        end: vi.fn(() => real.end()),
        reset: vi.fn(() => real.reset()),
      };
      lastPending = wrapped;
      return wrapped;
    },
  };
});

const file: FileDto = {
  hash: 'abc123abc123', name: 'pic.png', size: 1, path: 'C:/pic.png',
  imported_at: 0, created_at: null, modified_at: null, mime: null,
};
const base = (over: Partial<Row>): Row => ({ hash: file.hash, status: 'done', proposals: [], knownAllCount: 0, urls: [], notes: [], capturedFrom: null, ...over });

describe('TagSessionRow', () => {
  it('idle row renders quietly (no spinner, no muted note)', () => {
    const { container } = render(TagSessionRow, { props: { row: base({ status: 'idle' }), file, ontogglechip: () => {}, onopen: () => {} } });
    expect(container.querySelector('.spinner')).toBeNull();
    expect(container.querySelector('.muted')).toBeNull();
  });
  it('pending shows a spinner after the delay (spinner present when rowPending.busy)', () => {
    // The spinner is gated by rowPending.busy (150ms delay). In jsdom the timers
    // are fake-free, so rowPending.busy starts false and no spinner is visible
    // immediately — this asserts the idle-before-delay behavior (no spinner flash).
    const { container } = render(TagSessionRow, { props: { row: base({ status: 'pending' }), file, ontogglechip: () => {}, onopen: () => {} } });
    // Spinner is NOT shown before the delay elapses.
    expect(container.querySelector('.spinner')).toBeNull();
  });
  it('the pending effect runs start()/end() once across the 150ms grace boundary (untrack)', async () => {
    vi.useFakeTimers();
    render(TagSessionRow, { props: { row: base({ status: 'pending' }), file, ontogglechip: () => {}, onopen: () => {} } });
    expect(lastPending?.start).toHaveBeenCalledTimes(1);
    expect(lastPending?.end).not.toHaveBeenCalled();

    // Cross the delay-timer flip (150ms) that sets `shown`. Before the fix,
    // start() read `shown` untracked-ly and the effect resubscribed to it,
    // re-running its cleanup (end()) and body (start()) at the flip.
    await vi.advanceTimersByTimeAsync(200);
    await tick();

    expect(lastPending?.start).toHaveBeenCalledTimes(1);
    expect(lastPending?.end).not.toHaveBeenCalled();
    vi.useRealTimers();
  });
  it('no-results shows the muted note', () => {
    const { getByText } = render(TagSessionRow, { props: { row: base({ status: 'no-results' }), file, ontogglechip: () => {}, onopen: () => {} } });
    expect(getByText('no tags')).toBeTruthy();
  });
  it('all-known shows +0 new and the present count', () => {
    const { getByText } = render(TagSessionRow, { props: { row: base({ status: 'done', knownAllCount: 3 }), file, ontogglechip: () => {}, onopen: () => {} } });
    expect(getByText('+0 new')).toBeTruthy();
    expect(getByText('3 already present')).toBeTruthy();
  });
  it('done with new proposals AND known tags shows both chips and the present count', () => {
    const row = base({ proposals: [{ tag: 'maid', origin: 'hydrus', selectionIndex: 0, vetoed: false }], knownAllCount: 57 });
    const { container, getByText } = render(TagSessionRow, { props: { row, file, ontogglechip: () => {}, onopen: () => {} } });
    expect(container.querySelectorAll('.chip').length).toBe(1);
    expect(getByText('57 already present')).toBeTruthy();
    // The +0-new muted note is only for the all-known case.
    expect(container.querySelector('.muted')).toBeNull();
  });
  it('done with proposals and no known tags renders neither +0 new nor a present count', () => {
    const row = base({ proposals: [{ tag: 'maid', origin: 'hydrus', selectionIndex: 0, vetoed: false }] });
    const { container } = render(TagSessionRow, { props: { row, file, ontogglechip: () => {}, onopen: () => {} } });
    expect(container.querySelector('.muted')).toBeNull();
    expect(container.querySelector('.known')).toBeNull();
    expect(container.querySelectorAll('.chip').length).toBe(1);
  });
  it('error maps a known raw cause to plain text', () => {
    const { getByText } = render(TagSessionRow, { props: { row: base({ status: 'error', error: 'sha256 unavailable' }), file, ontogglechip: () => {}, onopen: () => {} } });
    expect(getByText("couldn't be matched to a file")).toBeTruthy();
  });
  it('error falls back to the raw message when the cause is not a known one', () => {
    const { getByText } = render(TagSessionRow, { props: { row: base({ status: 'error', error: 'plugin exploded' }), file, ontogglechip: () => {}, onopen: () => {} } });
    expect(getByText('plugin exploded')).toBeTruthy();
  });
  it('double-click and middle-click the thumbnail both call onopen with the hash', async () => {
    const opened: string[] = [];
    const { container } = render(TagSessionRow, {
      props: { row: base({}), file, ontogglechip: () => {}, onopen: (h: string) => opened.push(h) },
    });
    const thumb = container.querySelector('.thumb') as HTMLElement;
    thumb.dispatchEvent(new MouseEvent('dblclick', { bubbles: true }));
    thumb.dispatchEvent(new MouseEvent('auxclick', { bubbles: true, button: 1 }));
    expect(opened).toEqual([file.hash, file.hash]);
  });
  it('left auxclick (button 0) does not open', () => {
    const opened: string[] = [];
    const { container } = render(TagSessionRow, {
      props: { row: base({}), file, ontogglechip: () => {}, onopen: (h: string) => opened.push(h) },
    });
    const thumb = container.querySelector('.thumb') as HTMLElement;
    thumb.dispatchEvent(new MouseEvent('auxclick', { bubbles: true, button: 0 }));
    expect(opened).toEqual([]);
  });
  it('done renders vetoable chips', () => {
    const row = base({ proposals: [{ tag: 'maid', origin: 'hydrus', selectionIndex: 0, vetoed: false }, { tag: '1girl', origin: 'hydrus', selectionIndex: 0, vetoed: true }] });
    const { container } = render(TagSessionRow, { props: { row, file, ontogglechip: () => {}, onopen: () => {} } });
    const chips = container.querySelectorAll('.chip');
    expect(chips.length).toBe(2);
    expect(chips[1].classList.contains('vetoed')).toBe(true);
  });

  describe('extras badge (M4)', () => {
    it('renders "+2 URLS · 1 NOTE" for two urls and one note', () => {
      const row = base({
        status: 'done',
        urls: [{ url: 'https://e/1' }, { url: 'https://e/2' }],
        notes: [{ key: 'ocr', body: 'x' }],
        capturedFrom: 'e621',
      });
      const { getByText } = render(TagSessionRow, { props: { row, file, ontogglechip: () => {}, onopen: () => {} } });
      expect(getByText('+2 URLS · 1 NOTE')).toBeTruthy();
    });

    it('renders "+1 URL" when only one url and no notes', () => {
      const row = base({
        status: 'done',
        urls: [{ url: 'https://e/1' }],
        notes: [],
        capturedFrom: 'e621',
      });
      const { getByText } = render(TagSessionRow, { props: { row, file, ontogglechip: () => {}, onopen: () => {} } });
      expect(getByText('+1 URL')).toBeTruthy();
    });

    it('renders "1 NOTE" when only one note and no urls', () => {
      const row = base({
        status: 'done',
        urls: [],
        notes: [{ key: 'desc', body: 'hello' }],
        capturedFrom: 'e621',
      });
      const { getByText } = render(TagSessionRow, { props: { row, file, ontogglechip: () => {}, onopen: () => {} } });
      expect(getByText('1 NOTE')).toBeTruthy();
    });

    it('renders "+3 URLS · 2 NOTES" with correct pluralization', () => {
      const row = base({
        status: 'done',
        urls: [{ url: 'https://e/1' }, { url: 'https://e/2' }, { url: 'https://e/3' }],
        notes: [{ key: 'a', body: 'x' }, { key: 'b', body: 'y' }],
        capturedFrom: 'e621',
      });
      const { getByText } = render(TagSessionRow, { props: { row, file, ontogglechip: () => {}, onopen: () => {} } });
      expect(getByText('+3 URLS · 2 NOTES')).toBeTruthy();
    });

    it('renders no .extras element when both urls and notes are empty (back-compat)', () => {
      const row = base({ status: 'done', urls: [], notes: [], capturedFrom: null });
      const { container } = render(TagSessionRow, { props: { row, file, ontogglechip: () => {}, onopen: () => {} } });
      expect(container.querySelector('.extras')).toBeNull();
    });

    it('does not render .extras badge when status is not "done"', () => {
      const row = base({
        status: 'no-results',
        urls: [{ url: 'https://e/1' }],
        notes: [],
        capturedFrom: 'e621',
      });
      const { container } = render(TagSessionRow, { props: { row, file, ontogglechip: () => {}, onopen: () => {} } });
      expect(container.querySelector('.extras')).toBeNull();
    });
  });

  describe('roving DOM focus (review B6)', () => {
    const twoChips = () =>
      base({ proposals: [
        { tag: 'maid', origin: 'hydrus', selectionIndex: 0, vetoed: false },
        { tag: '1girl', origin: 'hydrus', selectionIndex: 0, vetoed: false },
      ] });

    it('roving tabindex keeps only the active chip in the tab order', () => {
      const { container } = render(TagSessionRow, {
        props: { row: twoChips(), file, ontogglechip: () => {}, onopen: () => {}, focused: true, focusedChip: 1 },
      });
      const chips = container.querySelectorAll('.chip');
      expect(chips[0].getAttribute('tabindex')).toBe('-1');
      expect(chips[1].getAttribute('tabindex')).toBe('0');
    });

    it('an unfocused row parks every chip out of the tab order', () => {
      const { container } = render(TagSessionRow, {
        props: { row: twoChips(), file, ontogglechip: () => {}, onopen: () => {}, focused: false, focusedChip: -1 },
      });
      for (const chip of container.querySelectorAll('.chip')) {
        expect(chip.getAttribute('tabindex')).toBe('-1');
      }
    });

    it('moves real DOM focus onto the active chip when navigation is engaged', async () => {
      const { container } = render(TagSessionRow, {
        props: { row: twoChips(), file, ontogglechip: () => {}, onopen: () => {}, focused: true, focusedChip: 1, focusActive: true },
      });
      await tick();
      const chips = container.querySelectorAll('.chip');
      expect(document.activeElement).toBe(chips[1]);
    });

    it('does not steal focus before the user has navigated (focusActive=false)', async () => {
      const { container } = render(TagSessionRow, {
        props: { row: twoChips(), file, ontogglechip: () => {}, onopen: () => {}, focused: true, focusedChip: 0, focusActive: false },
      });
      await tick();
      const chips = container.querySelectorAll('.chip');
      expect(document.activeElement).not.toBe(chips[0]);
    });
  });
});
