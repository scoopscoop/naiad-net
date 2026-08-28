import { describe, it, expect } from 'vitest';
import { render, fireEvent } from '@testing-library/svelte';
import TagSessionFilter from './TagSessionFilter.svelte';
import type { RowFilter } from './TagSessionFilter.svelte';

const props = (over: Partial<Record<string, unknown>> = {}) => ({
  counts: { all: 100, tagged: 30, noNew: 65, errors: 5 },
  value: 'all' as RowFilter,
  onchange: () => {},
  ...over,
});

describe('TagSessionFilter', () => {
  it('renders a segment per category with its count', () => {
    const { getByRole } = render(TagSessionFilter, props());
    expect(getByRole('radio', { name: /All/ }).textContent).toContain('100');
    expect(getByRole('radio', { name: /New tags/ }).textContent).toContain('30');
    expect(getByRole('radio', { name: /No new/ }).textContent).toContain('65');
    expect(getByRole('radio', { name: /Errors/ }).textContent).toContain('5');
  });

  it('marks the active segment checked', () => {
    const { getByRole } = render(TagSessionFilter, props({ value: 'errors' }));
    expect(getByRole('radio', { name: /Errors/ }).getAttribute('aria-checked')).toBe('true');
    expect(getByRole('radio', { name: /All/ }).getAttribute('aria-checked')).toBe('false');
  });

  it('emits onchange when a populated segment is clicked', async () => {
    let picked: RowFilter | null = null;
    const { getByRole } = render(TagSessionFilter, props({ onchange: (v: RowFilter) => { picked = v; } }));
    await fireEvent.click(getByRole('radio', { name: /Errors/ }));
    expect(picked).toBe('errors');
  });

  it('disables and ignores an empty non-all segment', async () => {
    let picked: RowFilter | null = null;
    const { getByRole } = render(
      TagSessionFilter,
      props({ counts: { all: 100, tagged: 30, noNew: 70, errors: 0 }, onchange: (v: RowFilter) => { picked = v; } }),
    );
    const errBtn = getByRole('radio', { name: /Errors/ }) as HTMLButtonElement;
    expect(errBtn.disabled).toBe(true);
    await fireEvent.click(errBtn);
    expect(picked).toBeNull();
  });

  it('never disables All even at zero resolved', () => {
    const { getByRole } = render(
      TagSessionFilter,
      props({ counts: { all: 0, tagged: 0, noNew: 0, errors: 0 } }),
    );
    expect((getByRole('radio', { name: /All/ }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('does not re-emit when the already-active segment is clicked', async () => {
    let calls = 0;
    const { getByRole } = render(TagSessionFilter, props({ value: 'tagged', onchange: () => { calls += 1; } }));
    await fireEvent.click(getByRole('radio', { name: /New tags/ }));
    expect(calls).toBe(0);
  });

  it('ArrowRight skips over empty segments to the next populated one', async () => {
    let picked: RowFilter | null = null;
    const { getByRole } = render(
      TagSessionFilter,
      props({
        value: 'tagged',
        counts: { all: 100, tagged: 30, noNew: 0, errors: 5 },
        onchange: (v: RowFilter) => { picked = v; },
      }),
    );
    // From 'tagged' (index 1), ArrowRight should skip empty 'noNew' and land on 'errors'.
    await fireEvent.keyDown(getByRole('radio', { name: /New tags/ }), { key: 'ArrowRight' });
    expect(picked).toBe('errors');
  });
});
