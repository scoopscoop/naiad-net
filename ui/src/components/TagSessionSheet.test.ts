import { describe, it, expect } from 'vitest';
import { render } from '@testing-library/svelte';
import TagSessionSheet from './TagSessionSheet.svelte';
import type { FileDto } from '../lib/types';
import type { Row } from '../lib/tag-session.svelte';

const ROW_H = 81; // keep in sync with TagSessionSheet

function fixtures(n: number): { rows: Row[]; files: FileDto[] } {
  const files: FileDto[] = Array.from({ length: n }, (_, i) => ({
    hash: `h${i}`, name: `f${i}.png`, size: 1, path: `/f${i}.png`,
    imported_at: 0, created_at: null, modified_at: null, mime: null,
  }));
  const rows: Row[] = files.map((f) => ({
    hash: f.hash, status: 'idle', proposals: [], knownAllCount: 0, urls: [], notes: [], capturedFrom: null,
  }));
  return { rows, files };
}

const noop = () => {};
const props = (rows: Row[], files: FileDto[]) => ({
  rows, files, ontogglechip: noop, onopen: noop,
  focusedRow: 0, focusedChip: 0, focusActive: false,
});

describe('TagSessionSheet virtualization', () => {
  it('mounts only a window of rows for a large session, not all of them', () => {
    // 90k-file regression: an unvirtualized sheet mounts one component per row
    // and freezes the tab for tens of seconds. The window must stay bounded by
    // viewport + overscan regardless of session size.
    const { rows, files } = fixtures(5000);
    const { container } = render(TagSessionSheet, { props: props(rows, files) });
    const mounted = container.querySelectorAll('.row').length;
    expect(mounted).toBeGreaterThan(0);
    expect(mounted).toBeLessThan(50);
  });

  it('sizes the spacer to the full session so the scrollbar reflects all rows', () => {
    const { rows, files } = fixtures(5000);
    const { container } = render(TagSessionSheet, { props: props(rows, files) });
    const spacer = container.querySelector<HTMLElement>('.spacer');
    expect(spacer?.style.height).toBe(`${5000 * ROW_H}px`);
  });

  it('renders every row of a small session (window covers it fully)', () => {
    const { rows, files } = fixtures(5);
    const { container } = render(TagSessionSheet, { props: props(rows, files) });
    expect(container.querySelectorAll('.row').length).toBe(5);
  });

  it('jumps the window to a keyboard cursor that lands outside it', async () => {
    // After a mouse scroll far from the cursor, j/k must bring the cursor row
    // back into the rendered window (its own scrollIntoView effect can't run
    // while the row component is unmounted).
    const { rows, files } = fixtures(5000);
    const { container, rerender } = render(TagSessionSheet, {
      props: { ...props(rows, files), focusActive: true },
    });
    await rerender({ ...props(rows, files), focusActive: true, focusedRow: 4000 });
    const names = [...container.querySelectorAll('.name')].map((el) => el.textContent);
    expect(names).toContain('f4000.png');
  });

  it('renders the slice at the current scroll offset after scrolling', async () => {
    const { rows, files } = fixtures(5000);
    const { container } = render(TagSessionSheet, { props: props(rows, files) });
    const sheet = container.querySelector<HTMLElement>('.sheet')!;
    // Scroll deep into the session; the window must move with it.
    Object.defineProperty(sheet, 'scrollTop', { value: 2500 * ROW_H, writable: true });
    const { fireEvent } = await import('@testing-library/svelte');
    await fireEvent.scroll(sheet);
    const names = [...container.querySelectorAll('.name')].map((el) => el.textContent);
    expect(names).toContain('f2500.png');
    expect(names).not.toContain('f0.png');
    expect(names.length).toBeLessThan(50);
  });
});
