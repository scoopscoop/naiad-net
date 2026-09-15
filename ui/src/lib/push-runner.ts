/** Shared push runner: every push entry point (the selection dialog, the
 *  tag-menu single push's bulk sibling) goes through here so a push always
 *  drives ONE announcing activity job of kind 'push-tags'.
 *
 *  Unlike the pull there is no blocking failure modal (§3 non-goals): a failed
 *  push leaves the library untouched, so the toast and the panel row carry it
 *  and `onError` announces. That is the one place push and pull deliberately
 *  differ. */

import { activity } from './activity.svelte';
import { pushTagsStream, submitTag } from './api';
import type { PushConnecting, PushProgress, PushSummary } from './types';

export interface PushRunOptions {
  /** Repo display name — the same string `listRepos()` returns. */
  repo: string;
  /** Files to push tags for. Empty when `wholeLibrary` is set. */
  hashes: string[];
  /** Local service ids the user ticked. */
  services: number[];
  /** Push the whole library instead of `hashes` (#295). */
  wholeLibrary?: boolean;
  /** Fires once the push settles; `ok` is false only on a fatal failure. */
  onSettled?: (ok: boolean) => void;
}

const tags = (n: number) => `${n} tag${n === 1 ? '' : 's'}`;

/** Start one streamed push. Returns a function that aborts it. */
export function runPushTags(opts: PushRunOptions): () => void {
  const job = activity.begin({ label: 'Push tags', kind: 'push-tags', announce: true });
  // The total the breaker's copy counts against; `summary` carries no
  // rows_total, so keep the one `connecting` gave us.
  let rowsTotal = 0;

  const close = pushTagsStream(
    {
      repo: opts.repo,
      hashes: opts.hashes,
      services: opts.services,
      whole_library: opts.wholeLibrary,
    },
    {
      onConnecting: (c: PushConnecting) => {
        rowsTotal = c.rows_total;
        // Determinate from the FIRST frame: unlike a pull the total is known
        // before the first request, so the taskbar shows a real bar for the
        // whole job and never the indeterminate animation.
        job.progress({
          detail: `pushing to ${c.repo} — 0/${c.rows_total} tags`,
          done: 0,
          total: c.rows_total,
        });
      },
      onProgress: (p: PushProgress) => {
        job.progress({
          detail: `pushing to ${p.repo} — ${p.done}/${p.total} tags`,
          done: p.done,
          total: p.total,
        });
      },
      onSummary: (s: PushSummary) => {
        if (s.aborted) {
          job.fail(
            `${s.repo} stopped accepting tags after ${s.pushed} of ${rowsTotal}. ` +
              'Check the repo is reachable, then push again.',
            { announce: true },
          );
        } else if (rowsTotal === 0) {
          // Succeed, not warn: the desired state already holds.
          job.succeed({ detail: `already on ${s.repo} — nothing to push` });
        } else if (s.failed > 0) {
          // The per-row sample is deliberately NOT in the toast: a repo
          // refusing individual tags is a data problem to read about.
          job.warn(
            `pushed ${tags(s.pushed)} to ${s.repo} · ${s.failed} didn't go through`,
            { detail: `${tags(s.failed)} refused — see naiad.log` },
          );
        } else {
          job.succeed({ detail: `pushed ${tags(s.pushed)} to ${s.repo}` });
        }
        opts.onSettled?.(true);
      },
      onError: (message) => {
        job.fail(message, { announce: true });
        opts.onSettled?.(false);
      },
    },
  );

  // The stream's close sets `settled = true` before aborting, so onError never
  // fires and the job would stay 'running' forever. Dismiss instead — an
  // intentional abort is not an error. Aborting does NOT stop the daemon-side
  // job; the UI simply stops narrating.
  return () => {
    close();
    if (activity.byId(job.id)?.status === 'running') {
      activity.dismiss(job.id);
    }
  };
}

export interface SubmitTagRunOptions {
  repo: string;
  /** BLAKE3 hex of the file the tag belongs to. */
  hash: string;
  tag: string;
  /** Fires once the push settles; `ok` is false on failure. */
  onSettled?: (ok: boolean) => void;
}

/**
 * The single-tag push (D2a), as a one-row activity job.
 *
 * It goes through the activity store rather than a bare `submitTag` call for
 * one reason: §8.6 promises `pushed character:samus to ptr` on success, and
 * `DetailView`/`Inspector` have no success surface — they expose an `onerror`
 * callback and one hard-coded "Report sent" line. Reusing the `push-tags` job
 * gives the toast, the panel row and the taskbar treatment for free rather
 * than inventing a second notice channel (spec §8.5 amendment, 2026-09-03).
 *
 * Indeterminate on purpose: there is exactly one row, so a bar would be
 * theatre.
 */
export async function runSubmitTag(opts: SubmitTagRunOptions): Promise<void> {
  const job = activity.begin({ label: 'Push tags', kind: 'push-tags', announce: true });
  job.progress({ detail: `pushing ${opts.tag} to ${opts.repo}` });
  try {
    await submitTag(opts.repo, opts.hash, opts.tag);
    job.succeed({ detail: `pushed ${opts.tag} to ${opts.repo}` });
    opts.onSettled?.(true);
  } catch {
    // The daemon's own text is not surfaced: a 500 from the submit path is an
    // anyhow chain, and §8.6 asks for one plain sentence instead.
    job.fail(
      `${opts.tag} didn't reach ${opts.repo}. Check the repo is reachable, then try again.`,
      { announce: true },
    );
    opts.onSettled?.(false);
  }
}
