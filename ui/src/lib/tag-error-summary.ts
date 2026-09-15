/** Aggregate a settled tagger session's errored rows into a compact
 *  cause breakdown.
 *
 *  On a 90k-file run, errors are scattered and per-row: the status filter
 *  reaches the Errors bucket but leaves the reviewer scrolling thousands of
 *  rows to learn *why* things failed. In practice mass errors share a handful
 *  of causes (network timeout, source 404, rate-limit), so grouping the
 *  per-row messages by identical text and ranking by frequency answers
 *  "how is this run turning out?" at a glance — the objective's "progress must
 *  be displayed / load handled gracefully" applied to failures.
 *
 *  Pure and O(errored rows): called only for a settled session (never per SSE
 *  event), so the single walk is off the streaming hot path. */

export interface ErrorGroup {
  /** The shared error message (or the FALLBACK text when a row carried none). */
  message: string;
  /** How many errored rows reported this message. */
  count: number;
}

export interface ErrorSummary {
  /** Total errored rows across the session. */
  total: number;
  /** Distinct causes, ranked by count desc then message asc, capped at
   *  `topN`; any remainder is folded into a trailing 'other' group. */
  groups: ErrorGroup[];
  /** True when at least one cause was folded into the trailing 'other' group. */
  truncated: boolean;
}

interface RowLike {
  status: string;
  error?: string;
}

const FALLBACK = 'No error message was recorded';

/** Collapse whitespace and trim so trivially-different renderings of the same
 *  message (a stray newline, doubled spaces) group together. Exported so the
 *  sheet's per-cause sub-filter keys a row's raw `error` the same way the
 *  breakdown groups it — one source of truth for "which cause is this row". */
export function normalizeErrorMessage(msg: string | undefined): string {
  const t = (msg ?? '').replace(/\s+/g, ' ').trim();
  return t === '' ? FALLBACK : t;
}

/** Count errored rows by normalized message and return them ranked count-desc
 *  then message-asc — the shared, un-truncated basis for both the on-screen
 *  breakdown (which caps + folds) and the copyable report (which keeps every
 *  cause). One walk, O(errored rows). */
function rankCauses(rows: readonly RowLike[]): { total: number; ranked: ErrorGroup[] } {
  const counts = new Map<string, number>();
  let total = 0;
  for (const r of rows) {
    if (r.status !== 'error') continue;
    total += 1;
    const key = normalizeErrorMessage(r.error);
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  const ranked = [...counts.entries()]
    .map(([message, count]) => ({ message, count }))
    .sort((a, b) => (b.count - a.count) || a.message.localeCompare(b.message));
  return { total, ranked };
}

/** Group errored rows by message. `topN` caps the returned distinct causes;
 *  causes past the cap are summed into one trailing 'other' group so the total
 *  always reconciles. */
export function summarizeErrors(rows: readonly RowLike[], topN = 4): ErrorSummary {
  const { total, ranked } = rankCauses(rows);

  if (ranked.length <= topN) {
    return { total, groups: ranked, truncated: false };
  }

  const head = ranked.slice(0, topN);
  const rest = ranked.slice(topN);
  const otherCount = rest.reduce((s, g) => s + g.count, 0);
  head.push({
    message: `${rest.length} other cause${rest.length === 1 ? '' : 's'}`,
    count: otherCount,
  });
  return { total, groups: head, truncated: true };
}

/** Render the *complete* (un-truncated) cause breakdown as a plain-text report
 *  for the clipboard. Where the on-screen banner caps to `topN` + folds the
 *  rest, this keeps every distinct cause so a mass-failure 90k run can be
 *  copied whole into a bug report or retry decision in one click — the reviewer
 *  no longer transcribes scattered per-row messages by hand.
 *
 *  Layout: a header line, a blank line, then one `count<TAB>message` line per
 *  cause (tab-separated so it pastes cleanly into a spreadsheet), ranked
 *  identically to the banner. Returns '' when there are no errored rows. */
export function errorReportText(rows: readonly RowLike[]): string {
  const { total, ranked } = rankCauses(rows);
  if (total === 0) return '';
  const header = `Tagger run — ${total} file${total === 1 ? '' : 's'} failed`;
  const lines = ranked.map((g) => `${g.count}\t${g.message}`);
  return [header, '', ...lines].join('\n');
}
