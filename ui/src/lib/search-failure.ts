/** Search failure classification and the copy that goes with it (#311).
 *
 *  A syntax error and a dead daemon are different events with different
 *  remedies: one needs the query fixed, the other needs a retry. Collapsing
 *  both into "Search didn't complete. Try again." told the user to repeat an
 *  action that could never succeed, and threw away the daemon's explanation of
 *  what was actually wrong with the query.
 */

import { ApiError } from './api';

export interface SearchFailure {
  /** `'query'` — the daemon rejected the query itself (HTTP 400); re-running it
   *  unchanged cannot succeed, so the copy must not say "try again".
   *  `'transient'` — anything else (network down, 5xx, unparsable response). */
  kind: 'query' | 'transient';
  /** User-facing message for the error toast. */
  message: string;
}

/** Copy for a failure the user can do nothing about except retry. */
const TRANSIENT_MESSAGE = "Search didn't complete. Try again.";

/**
 * Classify a rejection from {@link import('./api').search}.
 *
 * Only 400 is treated as a query error: it is the single status the search
 * handler returns for a query it could not parse. Every other status (404 from
 * an old daemon, 500 from a DB fault) and every non-HTTP rejection (fetch
 * TypeError, aborted request) is transient as far as the user's query is
 * concerned.
 */
export function classifySearchFailure(e: unknown): SearchFailure {
  if (e instanceof ApiError && e.status === 400) {
    const reason = e.message.trim();
    return {
      kind: 'query',
      // The daemon's body is the useful half ("unsupported system predicate:
      // bogus"); the prefix only says whose fault it is.
      message: reason ? `Invalid search — ${reason}` : 'Invalid search — the daemon rejected the query.',
    };
  }
  return { kind: 'transient', message: TRANSIENT_MESSAGE };
}

/**
 * Label for a result set that is still on screen after a failed search, naming
 * the query it actually belongs to. An empty previous query means the whole
 * library was listed, which has no quotable text of its own.
 */
export function staleResultsLabel(count: number, previousQuery: string): string {
  const results = `${count.toLocaleString()} result${count === 1 ? '' : 's'}`;
  const q = previousQuery.trim();
  return q
    ? `showing ${results} from the previous search "${q}"`
    : `showing ${results} from the previous search (all files)`;
}
