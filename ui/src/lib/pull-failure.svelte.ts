/** Pull failure notices raised by the shared pull runner (#228). A failed pull
 *  against a configured repo is significant enough to interrupt for: toasts are
 *  transient and were being missed entirely. The runner raises here; App hosts
 *  the single PullFailureModal that renders `current`. */

/** Discriminated union: repo failures carry the failing repo names; a fatal
 *  stream failure is not attributable to a single repo, so it carries no repos. */
export type PullFailureNotice =
  | { kind: 'repo'; repos: string[]; message: string }
  | { kind: 'fatal'; message: string };

/** Create an isolated notice store. The app uses the `pullFailure` singleton;
 *  tests call this for a fresh instance. */
export function createPullFailure() {
  let current = $state<PullFailureNotice | null>(null);
  // A6: the runner hands over a thunk that re-runs the exact pull that failed
  // (same hashes + callbacks), so the modal can offer "Retry pull" without the
  // user re-locating and re-triggering the pull. Kept off `current` so the
  // App-side `{...current}` spread stays a pure data payload (no function props).
  let retry = $state<(() => void) | null>(null);
  return {
    get current(): PullFailureNotice | null {
      return current;
    },
    /** The retry action for the open notice, or null if none was supplied. */
    get retry(): (() => void) | null {
      return retry;
    },
    /** Raise a notice, replacing any open one (#228 decision 5: latest wins).
     *  `onRetry` re-runs the failed pull; null when retry is not applicable. */
    raise(notice: PullFailureNotice, onRetry?: () => void): void {
      current = notice;
      retry = onRetry ?? null;
    },
    dismiss(): void {
      current = null;
      retry = null;
    },
  };
}

/** App-wide singleton. */
export const pullFailure = createPullFailure();
