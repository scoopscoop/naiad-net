import { describe, it, expect, vi, afterEach } from 'vitest';
import { afterPaint } from './after-paint';

describe('afterPaint', () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it('resolves after two nested requestAnimationFrame callbacks', async () => {
    const callbacks: FrameRequestCallback[] = [];
    vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => {
      callbacks.push(cb);
      return callbacks.length;
    });

    let resolved = false;
    void afterPaint().then(() => {
      resolved = true;
    });

    await Promise.resolve();
    expect(callbacks).toHaveLength(1);

    // First callback only schedules the second rAF — must not resolve yet.
    callbacks[0](0);
    await Promise.resolve();
    expect(resolved).toBe(false);
    expect(callbacks).toHaveLength(2);

    // Second callback resolves.
    callbacks[1](0);
    await Promise.resolve();
    expect(resolved).toBe(true);
  });

  it('falls back to setTimeout(0) when requestAnimationFrame is unavailable', async () => {
    vi.useFakeTimers();
    vi.stubGlobal('requestAnimationFrame', undefined);

    let resolved = false;
    void afterPaint().then(() => {
      resolved = true;
    });

    await vi.advanceTimersByTimeAsync(0);
    expect(resolved).toBe(true);
  });
});
