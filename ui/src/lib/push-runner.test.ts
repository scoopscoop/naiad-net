/** Tests for runPushTags: the §8.6 copy table, the settle rules, and abort. */

import { describe, it, expect, vi, afterEach } from 'vitest';
import { activity } from './activity.svelte';
import { runPushTags, runSubmitTag } from './push-runner';
import type { PushStreamHandlers } from './api';

vi.mock('./api', () => ({ pushTagsStream: vi.fn(), submitTag: vi.fn() }));
import * as api from './api';

afterEach(() => {
  for (const a of [...activity.activities]) activity.dismiss(a.id);
  vi.restoreAllMocks();
});

/** Start a push and hand back the captured handlers plus the abort function. */
function start(): { h: PushStreamHandlers; abort: () => void; close: () => void } {
  let captured: PushStreamHandlers | undefined;
  const close = vi.fn();
  vi.mocked(api.pushTagsStream).mockImplementation((_req, handlers) => {
    captured = handlers;
    return close;
  });
  const abort = runPushTags({ repo: 'ptr', hashes: ['aa'], services: [1] });
  return { h: captured!, abort, close };
}

const job = () => activity.activities.find((a) => a.kind === 'push-tags');

describe('runPushTags', () => {
  it('connecting makes the job determinate with the right total', () => {
    const { h } = start();
    h.onConnecting!({ repo: 'ptr', files: 3, services: 2, rows_total: 133, skipped: 12 });
    expect(job()?.total).toBe(133);
    expect(job()?.done).toBe(0);
    expect(job()?.detail).toBe('pushing to ptr — 0/133 tags');
  });

  it('progress frames update done and the detail line', () => {
    const { h } = start();
    h.onConnecting!({ repo: 'ptr', files: 3, services: 2, rows_total: 133, skipped: 12 });
    h.onProgress!({ repo: 'ptr', done: 64, total: 133, pushed: 64, failed: 0 });
    expect(job()?.done).toBe(64);
    expect(job()?.detail).toBe('pushing to ptr — 64/133 tags');
  });

  it('a clean summary succeeds with the exact success line', () => {
    const { h } = start();
    h.onConnecting!({ repo: 'ptr', files: 3, services: 2, rows_total: 133, skipped: 0 });
    h.onSummary({ repo: 'ptr', pushed: 133, failed: 0, skipped: 0, errors: [] });
    expect(job()?.status).toBe('success');
    expect(job()?.detail).toBe('pushed 133 tags to ptr');
  });

  it('one tag is singular', () => {
    const { h } = start();
    h.onConnecting!({ repo: 'ptr', files: 1, services: 1, rows_total: 1, skipped: 0 });
    h.onSummary({ repo: 'ptr', pushed: 1, failed: 0, skipped: 0, errors: [] });
    expect(job()?.detail).toBe('pushed 1 tag to ptr');
  });

  it('a partial summary warns and points at the log', () => {
    const { h } = start();
    h.onConnecting!({ repo: 'ptr', files: 3, services: 2, rows_total: 133, skipped: 0 });
    h.onSummary({ repo: 'ptr', pushed: 128, failed: 5, skipped: 0, errors: [] });
    expect(job()?.status).toBe('warning');
    expect(job()?.message).toBe("pushed 128 tags to ptr · 5 didn't go through");
    expect(job()?.detail).toBe('5 tags refused — see naiad.log');
  });

  it('an aborted summary fails with the breaker line', () => {
    const { h } = start();
    h.onConnecting!({ repo: 'ptr', files: 3, services: 2, rows_total: 133, skipped: 0 });
    h.onSummary({ repo: 'ptr', pushed: 128, failed: 10, skipped: 0, errors: [], aborted: true });
    expect(job()?.status).toBe('error');
    expect(job()?.message).toBe(
      'ptr stopped accepting tags after 128 of 133. Check the repo is reachable, then push again.',
    );
  });

  it('rows_total 0 succeeds — the desired state already holds', () => {
    const { h } = start();
    h.onConnecting!({ repo: 'ptr', files: 3, services: 2, rows_total: 0, skipped: 41 });
    h.onSummary({ repo: 'ptr', pushed: 0, failed: 0, skipped: 41, errors: [] });
    expect(job()?.status).toBe('success');
    expect(job()?.detail).toBe('already on ptr — nothing to push');
  });

  it('a stream error fails, announced, with the daemon sentence', () => {
    const onSettled = vi.fn();
    let captured: PushStreamHandlers | undefined;
    vi.mocked(api.pushTagsStream).mockImplementation((_req, handlers) => {
      captured = handlers;
      return vi.fn();
    });
    runPushTags({ repo: 'ptr', hashes: ['aa'], services: [1], onSettled });
    captured!.onError("Couldn't reach ptr. Check its address in Settings, then try again.");
    expect(job()?.status).toBe('error');
    expect(job()?.message).toBe(
      "Couldn't reach ptr. Check its address in Settings, then try again.",
    );
    expect(job()?.announce).toBe(true);
    expect(onSettled).toHaveBeenCalledWith(false);
  });

  it('aborting mid-stream dismisses the still-running job', () => {
    const { abort, close } = start();
    expect(job()?.status).toBe('running');
    abort();
    expect(job()).toBeUndefined();
    expect(close).toHaveBeenCalledTimes(1);
  });
});

describe('runSubmitTag', () => {
  it('a successful single push succeeds with the exact line', async () => {
    vi.mocked(api.submitTag).mockResolvedValue(undefined);
    const onSettled = vi.fn();
    await runSubmitTag({ repo: 'ptr', hash: 'aa', tag: 'character:samus', onSettled });
    expect(api.submitTag).toHaveBeenCalledWith('ptr', 'aa', 'character:samus');
    expect(job()?.status).toBe('success');
    expect(job()?.detail).toBe('pushed character:samus to ptr');
    // One row: no bar, because an indeterminate bar means "duration unknown".
    expect(job()?.total).toBeFalsy();
    expect(onSettled).toHaveBeenCalledWith(true);
  });

  it('a failed single push fails, announced, with the §8.6 sentence', async () => {
    vi.mocked(api.submitTag).mockRejectedValue(new Error('boom'));
    const onSettled = vi.fn();
    await runSubmitTag({ repo: 'ptr', hash: 'aa', tag: 'character:samus', onSettled });
    expect(job()?.status).toBe('error');
    expect(job()?.message).toBe(
      "character:samus didn't reach ptr. Check the repo is reachable, then try again.",
    );
    expect(job()?.announce).toBe(true);
    expect(onSettled).toHaveBeenCalledWith(false);
  });
});
