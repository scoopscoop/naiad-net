import { describe, it, expect } from 'vitest';
import { etaText, formatRemaining, ETA_MIN_ELAPSED_MS, ETA_MIN_UNITS } from './tag-eta';

describe('formatRemaining', () => {
  it('renders sub-10s at 1s granularity', () => {
    expect(formatRemaining(4000)).toBe('~4s left');
    expect(formatRemaining(9400)).toBe('~9s left');
  });
  it('rounds 10s..60s to the nearest 5s', () => {
    expect(formatRemaining(32000)).toBe('~30s left');
    expect(formatRemaining(34000)).toBe('~35s left');
  });
  it('switches to minutes at/above a minute', () => {
    expect(formatRemaining(90000)).toBe('~2 min left'); // 90s rounds to 2 min
    expect(formatRemaining(240000)).toBe('~4 min left');
  });
  it('renders hours with minutes past an hour', () => {
    expect(formatRemaining(3_600_000)).toBe('~1h left');
    expect(formatRemaining(3_600_000 + 15 * 60_000)).toBe('~1h 15m left');
  });
  it('never goes negative', () => {
    expect(formatRemaining(-500)).toBe('~0s left');
  });
});

describe('etaText', () => {
  it('extrapolates remaining time from observed throughput', () => {
    // 100 units in 10s ⇒ 10 units/s. 900 remaining ⇒ ~90s ⇒ ~2 min.
    expect(etaText(100, 1000, 10_000)).toBe('~2 min left');
  });
  it('is null before the minimum elapsed window', () => {
    expect(etaText(50, 1000, ETA_MIN_ELAPSED_MS - 1)).toBeNull();
  });
  it('is null before enough units have resolved', () => {
    expect(etaText(ETA_MIN_UNITS - 1, 1000, 10_000)).toBeNull();
  });
  it('is null when the run has no total or is already complete', () => {
    expect(etaText(10, 0, 10_000)).toBeNull();
    expect(etaText(1000, 1000, 10_000)).toBeNull();
    expect(etaText(0, 1000, 10_000)).toBeNull();
  });
  it('shrinks as more units complete at a steady rate', () => {
    // Same 10 units/s rate, later in the run ⇒ smaller estimate.
    const early = etaText(100, 1000, 10_000); // 900 left ⇒ ~90s
    const late = etaText(900, 1000, 90_000); // 100 left ⇒ ~10s
    expect(early).toBe('~2 min left');
    expect(late).toBe('~10s left');
  });
});
