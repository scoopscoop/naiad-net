import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import {
  taskbarProgress,
  createTaskbarSink,
  sameProgress,
  TASKBAR_MIN_INTERVAL_MS,
  type TaskbarProgress,
} from './taskbar';
import { createActivity } from './activity.svelte';

const running = (done?: number, total?: number, queued?: boolean) =>
  ({ status: 'running' as const, done, total, queued });

describe('taskbarProgress (#281 §3.3)', () => {
  it('shows nothing for an empty store', () =>
    expect(taskbarProgress([])).toEqual({ state: 'none', fraction: null }));

  it('is indeterminate while a running job has no totals (pull fetch phase)', () =>
    expect(taskbarProgress([running()])).toEqual({ state: 'indeterminate', fraction: null }));

  it('is determinate once totals arrive (pull apply phase)', () =>
    expect(taskbarProgress([running(100, 200)])).toEqual({ state: 'normal', fraction: 0.5 }));

  it('sums done and total across concurrent jobs', () =>
    // 40 / 150 = 0.2666… → 3dp
    expect(taskbarProgress([running(30, 100), running(10, 50)])).toEqual({
      state: 'normal',
      fraction: 0.267,
    }));

  it('goes indeterminate when any running job is still queued', () =>
    expect(taskbarProgress([running(30, 100), running(undefined, undefined, true)])).toEqual({
      state: 'indeterminate',
      fraction: null,
    }));

  it('ignores finished jobs lingering in the store', () =>
    expect(taskbarProgress([{ status: 'success', done: 100, total: 100 }])).toEqual({
      state: 'none',
      fraction: null,
    }));

  it('lets an error beat a healthy runner', () =>
    expect(taskbarProgress([{ status: 'error' }, running(30, 100)])).toEqual({
      state: 'error',
      fraction: null,
    }));

  it('does not let a warning colour the taskbar', () =>
    expect(taskbarProgress([{ status: 'warning' }, running()])).toEqual({
      state: 'indeterminate',
      fraction: null,
    }));

  it('treats total <= 0 as no total', () =>
    expect(taskbarProgress([running(5, 0)])).toEqual({ state: 'indeterminate', fraction: null }));

  it('treats done-without-total and total-without-done as no total', () => {
    expect(taskbarProgress([running(5, undefined)]).state).toBe('indeterminate');
    expect(taskbarProgress([running(undefined, 5)]).state).toBe('indeterminate');
  });

  it('clamps an overshooting producer to 1', () =>
    expect(taskbarProgress([running(120, 100)])).toEqual({ state: 'normal', fraction: 1 }));

  it('quantises the fraction to three decimals', () =>
    expect(taskbarProgress([running(1, 3)]).fraction).toBe(0.333));
});

describe('sameProgress', () => {
  it('compares state and fraction together', () => {
    expect(sameProgress({ state: 'normal', fraction: 0.5 }, { state: 'normal', fraction: 0.5 })).toBe(true);
    expect(sameProgress({ state: 'normal', fraction: 0.5 }, { state: 'normal', fraction: 0.6 })).toBe(false);
  });
});

describe('taskbarProgress against the real store (#281 §4.2)', () => {
  it('keeps the error until the entry is dismissed', () => {
    const a = createActivity();
    const job = a.begin({ label: 'Pull tags', kind: 'pull-tags' });
    job.fail('boom');
    expect(taskbarProgress(a.activities).state).toBe('error');
    a.dismiss(job.id);
    expect(taskbarProgress(a.activities).state).toBe('none');
  });

  it("clears the error when the same kind's job is re-run (terminal replacement)", () => {
    const a = createActivity();
    a.begin({ label: 'Pull tags', kind: 'pull-tags' }).fail('boom');
    expect(taskbarProgress(a.activities).state).toBe('error');
    a.begin({ label: 'Pull tags', kind: 'pull-tags' });
    expect(taskbarProgress(a.activities).state).toBe('indeterminate');
  });
});

describe('createTaskbarSink (#281 §5)', () => {
  beforeEach(() => vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'Date', 'performance'] }));
  afterEach(() => vi.useRealTimers());

  const p = (state: TaskbarProgress['state'], fraction: number | null = null) =>
    ({ state, fraction }) as TaskbarProgress;

  it('sends the first value synchronously (leading edge)', () => {
    const send = vi.fn();
    createTaskbarSink(send).push(p('indeterminate'));
    expect(send).toHaveBeenCalledTimes(1);
  });

  it('coalesces a burst and delivers the LAST value on the trailing edge', () => {
    const send = vi.fn();
    const sink = createTaskbarSink(send);
    sink.push(p('normal', 0.1));
    sink.push(p('normal', 0.2));
    sink.push(p('normal', 0.3));
    expect(send).toHaveBeenCalledTimes(1);
    expect(send).toHaveBeenLastCalledWith(p('normal', 0.1));
    vi.advanceTimersByTime(TASKBAR_MIN_INTERVAL_MS);
    expect(send).toHaveBeenCalledTimes(2);
    expect(send).toHaveBeenLastCalledWith(p('normal', 0.3));
  });

  it('drops a duplicate of the last value sent', () => {
    const send = vi.fn();
    const sink = createTaskbarSink(send);
    sink.push(p('indeterminate'));
    vi.advanceTimersByTime(TASKBAR_MIN_INTERVAL_MS);
    sink.push(p('indeterminate'));
    vi.advanceTimersByTime(TASKBAR_MIN_INTERVAL_MS);
    expect(send).toHaveBeenCalledTimes(1);
  });

  it('cancels a pending value that a returning duplicate supersedes', () => {
    const send = vi.fn();
    const sink = createTaskbarSink(send);
    sink.push(p('normal', 0.1)); // sent
    sink.push(p('normal', 0.2)); // pending
    sink.push(p('normal', 0.1)); // == lastSent: cancels the pending 0.2
    vi.advanceTimersByTime(TASKBAR_MIN_INTERVAL_MS);
    expect(send).toHaveBeenCalledTimes(1);
  });

  // #281 G3: the clear must always land, however busy the window was.
  it('always delivers a trailing "none"', () => {
    const send = vi.fn();
    const sink = createTaskbarSink(send);
    sink.push(p('normal', 0.9));
    vi.advanceTimersByTime(1);
    sink.push(p('none'));
    vi.advanceTimersByTime(TASKBAR_MIN_INTERVAL_MS);
    expect(send).toHaveBeenLastCalledWith(p('none'));
  });

  // #291: a wall-clock step (NTP correction, manual clock change) must not
  // stall updates. `now()` is monotonic (performance.now()), so it is
  // unaffected by vi.setSystemTime stepping Date backwards.
  it('is not stalled by a backwards wall-clock step', () => {
    const send = vi.fn();
    const sink = createTaskbarSink(send);
    sink.push(p('normal', 0.1)); // leading edge, sent immediately
    expect(send).toHaveBeenCalledTimes(1);

    vi.setSystemTime(Date.now() - 60_000); // wall clock steps backwards

    sink.push(p('normal', 0.2)); // queued; throttle window not yet elapsed
    expect(send).toHaveBeenCalledTimes(1);

    vi.advanceTimersByTime(TASKBAR_MIN_INTERVAL_MS);
    expect(send).toHaveBeenCalledTimes(2);
    expect(send).toHaveBeenLastCalledWith(p('normal', 0.2));
  });

  it('flushes a pending value on dispose and sends nothing after', () => {
    const send = vi.fn();
    const sink = createTaskbarSink(send);
    sink.push(p('normal', 0.1));
    sink.push(p('none'));
    sink.dispose();
    expect(send).toHaveBeenLastCalledWith(p('none'));
    const calls = send.mock.calls.length;
    vi.advanceTimersByTime(10_000);
    expect(send).toHaveBeenCalledTimes(calls);
  });
});

describe('sendTaskbarProgress invoke gating (#281 §6.3)', () => {
  afterEach(() => {
    delete (window as Window & { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
    vi.resetModules();
    vi.doUnmock('@tauri-apps/api/core');
  });

  it('does nothing outside Tauri', async () => {
    const invoke = vi.fn();
    const factory = vi.fn(() => ({ invoke }));
    vi.doMock('@tauri-apps/api/core', factory);
    const { sendTaskbarProgress } = await import('./taskbar');
    sendTaskbarProgress({ state: 'normal', fraction: 0.5 });
    await Promise.resolve();
    expect(invoke).not.toHaveBeenCalled();
    // The dynamic import must never even be attempted outside Tauri — the
    // module factory itself should not run.
    expect(factory).not.toHaveBeenCalled();
  });

  it('invokes set_taskbar_progress inside Tauri', async () => {
    const invoke = vi.fn(async () => null);
    Object.defineProperty(window, '__TAURI_INTERNALS__', { configurable: true, value: {} });
    vi.doMock('@tauri-apps/api/core', () => ({ invoke }));
    const { sendTaskbarProgress } = await import('./taskbar');
    sendTaskbarProgress({ state: 'normal', fraction: 0.5 });
    await vi.waitFor(() =>
      expect(invoke).toHaveBeenCalledWith('set_taskbar_progress', {
        state: 'normal',
        fraction: 0.5,
      }),
    );
  });

  it('swallows a rejected invoke', async () => {
    const invoke = vi.fn(async () => {
      throw new Error('denied');
    });
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    Object.defineProperty(window, '__TAURI_INTERNALS__', { configurable: true, value: {} });
    vi.doMock('@tauri-apps/api/core', () => ({ invoke }));
    const { sendTaskbarProgress } = await import('./taskbar');
    sendTaskbarProgress({ state: 'none', fraction: null });
    await vi.waitFor(() => expect(warn).toHaveBeenCalled());
    warn.mockRestore();
  });
});
