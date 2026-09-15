import { describe, it, expect } from 'vitest';
import { summarizeErrors, errorReportText } from './tag-error-summary';

function row(status: string, error?: string) {
  return { status, error };
}

describe('summarizeErrors', () => {
  it('ignores non-error rows and counts only errored ones', () => {
    const s = summarizeErrors([
      row('done'),
      row('error', 'timeout'),
      row('no-results'),
      row('pending'),
      row('error', 'timeout'),
    ]);
    expect(s.total).toBe(2);
    expect(s.groups).toEqual([{ message: 'timeout', count: 2 }]);
    expect(s.truncated).toBe(false);
  });

  it('ranks by count desc then message asc', () => {
    const s = summarizeErrors([
      row('error', 'zeta'),
      row('error', 'alpha'),
      row('error', 'alpha'),
      row('error', 'zeta'),
      row('error', 'beta'),
    ]);
    // alpha(2) and zeta(2) tie -> alpha first by message; beta(1) last
    expect(s.groups).toEqual([
      { message: 'alpha', count: 2 },
      { message: 'zeta', count: 2 },
      { message: 'beta', count: 1 },
    ]);
  });

  it('normalizes whitespace so trivially-different messages group', () => {
    const s = summarizeErrors([
      row('error', 'network  error'),
      row('error', ' network error '),
      row('error', 'network\nerror'),
    ]);
    expect(s.total).toBe(3);
    expect(s.groups).toEqual([{ message: 'network error', count: 3 }]);
  });

  it('folds a missing/blank message into a single "no message recorded" group', () => {
    const s = summarizeErrors([
      row('error', undefined),
      row('error', '   '),
      row('error', 'real'),
    ]);
    const unknown = s.groups.find((g) => g.message === 'No error message was recorded');
    expect(unknown?.count).toBe(2);
  });

  it('caps to topN and folds the remainder into an other-causes group', () => {
    const rows = [
      ...Array(5).fill(0).map(() => row('error', 'a')),
      ...Array(4).fill(0).map(() => row('error', 'b')),
      ...Array(3).fill(0).map(() => row('error', 'c')),
      ...Array(2).fill(0).map(() => row('error', 'd')),
      row('error', 'e'),
      row('error', 'f'),
    ];
    const s = summarizeErrors(rows, 4);
    expect(s.truncated).toBe(true);
    expect(s.total).toBe(16);
    // top 4 are a,b,c,d; e and f fold into 'other'
    expect(s.groups.slice(0, 4).map((g) => g.message)).toEqual(['a', 'b', 'c', 'd']);
    const other = s.groups[4];
    expect(other.message).toBe('2 other causes');
    expect(other.count).toBe(2);
    // total reconciles: sum of group counts equals total
    expect(s.groups.reduce((n, g) => n + g.count, 0)).toBe(16);
  });

  it('singularizes the other-causes label for exactly one folded cause', () => {
    const rows = [
      ...Array(5).fill(0).map(() => row('error', 'a')),
      row('error', 'b'),
      row('error', 'c'),
      row('error', 'd'),
      row('error', 'e'),
    ];
    const s = summarizeErrors(rows, 4);
    expect(s.groups[4].message).toBe('1 other cause');
    expect(s.groups[4].count).toBe(1);
  });

  it('returns an empty summary when there are no errors', () => {
    const s = summarizeErrors([row('done'), row('no-results')]);
    expect(s).toEqual({ total: 0, groups: [], truncated: false });
  });
});

describe('errorReportText', () => {
  it('renders a header plus one tab-separated line per cause, ranked count-desc', () => {
    const rows = [
      row('done'),
      row('error', 'timeout'),
      row('error', 'timeout'),
      row('error', '404 not found'),
      row('no-results'),
    ];
    expect(errorReportText(rows)).toBe(
      ['Tagger run — 3 files failed', '', '2\ttimeout', '1\t404 not found'].join('\n'),
    );
  });

  it('keeps EVERY cause (no topN fold) unlike the on-screen banner', () => {
    // 6 distinct causes — the banner caps at 4 and folds; the report keeps all 6.
    const rows = ['a', 'b', 'c', 'd', 'e', 'f'].map((m) => row('error', m));
    const report = errorReportText(rows);
    const lines = report.split('\n');
    // header + blank + 6 cause lines
    expect(lines.length).toBe(8);
    for (const m of ['a', 'b', 'c', 'd', 'e', 'f']) {
      expect(report).toContain(`1\t${m}`);
    }
    expect(report).not.toContain('other cause');
  });

  it('normalizes whitespace and folds a blank message to the no-message fallback', () => {
    const rows = [row('error', '  rate   limited '), row('error', 'rate limited'), row('error', '')];
    expect(errorReportText(rows)).toBe(
      ['Tagger run — 3 files failed', '', '2\trate limited', '1\tNo error message was recorded'].join('\n'),
    );
  });

  it('singularizes the header for exactly one failure', () => {
    expect(errorReportText([row('error', 'boom')])).toBe(
      ['Tagger run — 1 file failed', '', '1\tboom'].join('\n'),
    );
  });

  it('returns an empty string when there are no errored rows', () => {
    expect(errorReportText([row('done'), row('no-results')])).toBe('');
  });
});
