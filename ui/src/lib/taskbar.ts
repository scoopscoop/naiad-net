/** Project the activity store onto the OS taskbar button (#281).
 *
 *  The store (`activity.svelte.ts`) is already the single record of "what is
 *  this app doing"; `ActivityIndicator` renders it as a dot, a ring, a panel
 *  and a toast — all of them *inside* the window. This module adds the one
 *  surface that survives minimizing, by boiling the store down to a single
 *  `(state, fraction)` and handing it to the Tauri shell.
 *
 *  Pure and rune-free on purpose (a plain `.ts`, like `aggregate()` in
 *  activity.svelte.ts): the rules are unit-tested here, and the reactivity is
 *  the caller's problem — see `ActivityIndicator.svelte`. */

import type { Activity } from './activity.svelte';

export type TaskbarState = 'none' | 'indeterminate' | 'normal' | 'error';

export interface TaskbarProgress {
  state: TaskbarState;
  /** 0..1, quantised to 3dp. Non-null only when `state === 'normal'`. */
  fraction: number | null;
}

/** Everything the aggregate reads. A `Pick<>` so tests can pass literals. */
type ActivitySlice = Pick<Activity, 'status' | 'done' | 'total' | 'queued'>;

/** 3dp — the same granularity as `PROGRESS_SCALE = 1000` in `naiad-taskbar`,
 *  so two aggregates that would paint the same pixel compare equal and the
 *  sink can drop the second one before it costs an IPC. */
function quantise(f: number): number {
  return Math.round(Math.max(0, Math.min(1, f)) * 1000) / 1000;
}

/** A running job is *measurable* when it has really started and carries both
 *  halves of a fraction. `total <= 0` counts as absent, matching
 *  `percent()` in ActivityIndicator.svelte. */
function measurable(a: ActivitySlice): boolean {
  return (
    a.queued !== true &&
    typeof a.total === 'number' &&
    a.total > 0 &&
    typeof a.done === 'number'
  );
}

/** Collapse the store to what the taskbar should show.
 *
 *  Order matters (#281 §3.2):
 *  1. any `error` wins outright — and keeps winning until the entry leaves
 *     the store (dismissed, or replaced by a re-run of the same kind). The
 *     in-app dot's 6s linger is deliberately NOT honoured: the taskbar exists
 *     for the user who is not looking at the window.
 *  2. nothing running → nothing shown (`success`/`warning` entries linger in
 *     the store indefinitely and must not keep the button lit).
 *  3. any running-but-unmeasurable job → indeterminate. A `queued` job has
 *     not started, so there is no honest number to show.
 *  4. otherwise Σdone / Σtotal. Coarse — a file counter and a row counter are
 *     not commensurable — but summing at least lets the big job dominate,
 *     which is the one being waited on. `warning` never colours the taskbar:
 *     TBPF_PAUSED reads as "waiting for you", which a completed-with-skips
 *     job is not. */
export function taskbarProgress(items: readonly ActivitySlice[]): TaskbarProgress {
  if (items.some((a) => a.status === 'error')) return { state: 'error', fraction: null };

  const running = items.filter((a) => a.status === 'running');
  if (running.length === 0) return { state: 'none', fraction: null };
  if (!running.every(measurable)) return { state: 'indeterminate', fraction: null };

  let done = 0;
  let total = 0;
  for (const a of running) {
    done += a.done ?? 0;
    total += a.total ?? 0;
  }
  if (total <= 0) return { state: 'indeterminate', fraction: null };
  return { state: 'normal', fraction: quantise(done / total) };
}

export function sameProgress(a: TaskbarProgress, b: TaskbarProgress): boolean {
  return a.state === b.state && a.fraction === b.fraction;
}

/** Monotonic clock for throttling. `Date.now()` can jump backwards (NTP
 *  correction, a manual system-clock change); `performance.now()` cannot, so
 *  a wall-clock step can never make `wait` in `createTaskbarSink` balloon and
 *  freeze the trailing timer for the size of the step. */
function now(): number {
  return typeof performance !== 'undefined' && typeof performance.now === 'function'
    ? performance.now()
    : Date.now();
}

/** 5 updates/second. The apply leg ticks every second or every stride,
 *  whichever is sooner (#280), and the SSE pull stage ticks per chunk; each
 *  update is a webview→native IPC hop plus a main-thread hop plus a COM call. */
export const TASKBAR_MIN_INTERVAL_MS = 200;

/** Rate-limit the stream of aggregates, leading + trailing edge.
 *
 *  The trailing edge is not an optimisation, it is a correctness property:
 *  whatever was pushed last is *always* eventually sent, so a `{state:'none'}`
 *  arriving 1ms into a busy window still lands (≤ `minIntervalMs` late) and
 *  the bar always clears. Duplicates are dropped against the last value
 *  actually sent, which is what makes a long indeterminate phase cost one IPC
 *  instead of hundreds.
 *
 *  There is deliberately no "send terminal states immediately" bypass: a
 *  second path could let a bypassed `none` overtake a pending `normal` and
 *  leave the bar lit. One path, one ordering. */
export function createTaskbarSink(
  send: (p: TaskbarProgress) => void,
  minIntervalMs: number = TASKBAR_MIN_INTERVAL_MS,
): { push(p: TaskbarProgress): void; dispose(): void } {
  let lastSent: TaskbarProgress | null = null;
  let lastSentAt = Number.NEGATIVE_INFINITY;
  let pending: TaskbarProgress | null = null;
  let timer: ReturnType<typeof setTimeout> | undefined;

  function fire(p: TaskbarProgress) {
    lastSent = p;
    lastSentAt = now();
    pending = null;
    send(p);
  }

  return {
    push(p) {
      // Already showing this? Drop it, and cancel anything queued that this
      // supersedes — otherwise a stale pending value would repaint.
      if (lastSent && sameProgress(lastSent, p)) {
        pending = null;
        return;
      }
      const wait = minIntervalMs - (now() - lastSentAt);
      if (wait <= 0 && timer === undefined) {
        fire(p);
        return;
      }
      pending = p;
      if (timer === undefined) {
        timer = setTimeout(() => {
          timer = undefined;
          if (pending) fire(pending);
        }, Math.max(0, wait));
      }
    },
    dispose() {
      if (timer !== undefined) {
        clearTimeout(timer);
        timer = undefined;
      }
      if (pending) fire(pending);
    },
  };
}

function isTauriRuntime(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

/** Hand one value to the shell. Fire and forget: a missing taskbar is not a
 *  user-facing failure. Same shape as `saveDesktopInspectorCollapsed` in
 *  settings.svelte.ts — the dynamic import is never even attempted outside
 *  Tauri, so the Tauri API package stays out of the browser bundle path. */
export function sendTaskbarProgress(p: TaskbarProgress): void {
  if (!isTauriRuntime()) return;
  void import('@tauri-apps/api/core')
    .then(({ invoke }) => invoke('set_taskbar_progress', { state: p.state, fraction: p.fraction }))
    .catch((err: unknown) => {
      // Inside Tauri this means the command lost its capability grant or the
      // shell rejected the state word — a regression worth seeing, not a
      // reason to break anything.
      console.warn('set_taskbar_progress failed', err);
    });
}
