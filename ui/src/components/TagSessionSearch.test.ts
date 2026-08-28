import { describe, it, expect } from 'vitest';
import { render, fireEvent } from '@testing-library/svelte';
import TagSessionSearch from './TagSessionSearch.svelte';

const props = (over: Partial<Record<string, unknown>> = {}) => ({
  value: '',
  matchCount: 0,
  total: 100,
  onchange: () => {},
  ...over,
});

describe('TagSessionSearch', () => {
  it('emits the typed value on input', async () => {
    let got: string | null = null;
    const { getByLabelText } = render(
      TagSessionSearch,
      props({ onchange: (v: string) => { got = v; } }),
    );
    const input = getByLabelText('Filter rows by filename') as HTMLInputElement;
    await fireEvent.input(input, { target: { value: 'sunset' } });
    expect(got).toBe('sunset');
  });

  it('hides the count and clear button while the query is empty', () => {
    const { queryByLabelText, queryByText } = render(TagSessionSearch, props());
    expect(queryByLabelText('Clear filename filter')).toBeNull();
    expect(queryByText(/of 100/)).toBeNull();
  });

  it('shows a "N of M" match readout once a query is present', () => {
    const { getByText } = render(
      TagSessionSearch,
      props({ value: 'cat', matchCount: 12, total: 90000 }),
    );
    expect(getByText('12 of 90000')).toBeTruthy();
  });

  it('clears the query when the × button is clicked', async () => {
    let got: string | null = null;
    const { getByLabelText } = render(
      TagSessionSearch,
      props({ value: 'cat', matchCount: 3, onchange: (v: string) => { got = v; } }),
    );
    await fireEvent.click(getByLabelText('Clear filename filter'));
    expect(got).toBe('');
  });

  it('Escape on a non-empty query clears it and stops propagation', async () => {
    let got: string | null = null;
    const { getByLabelText } = render(
      TagSessionSearch,
      props({ value: 'cat', onchange: (v: string) => { got = v; } }),
    );
    const input = getByLabelText('Filter rows by filename');
    const ev = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
    const stop = () => {};
    ev.stopPropagation = stop;
    let propagationStopped = false;
    ev.stopPropagation = () => { propagationStopped = true; };
    input.dispatchEvent(ev);
    expect(got).toBe('');
    expect(propagationStopped).toBe(true);
    expect(ev.defaultPrevented).toBe(true);
  });

  it('Escape on an empty query is left to bubble (does not stop propagation)', () => {
    let calls = 0;
    const { getByLabelText } = render(
      TagSessionSearch,
      props({ value: '', onchange: () => { calls += 1; } }),
    );
    const input = getByLabelText('Filter rows by filename');
    const ev = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
    let propagationStopped = false;
    ev.stopPropagation = () => { propagationStopped = true; };
    input.dispatchEvent(ev);
    expect(calls).toBe(0);
    expect(propagationStopped).toBe(false);
    expect(ev.defaultPrevented).toBe(false);
  });
});
