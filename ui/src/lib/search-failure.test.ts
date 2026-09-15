import { describe, it, expect } from 'vitest';
import { ApiError } from './api';
import { classifySearchFailure, staleResultsLabel } from './search-failure';

describe('classifySearchFailure', () => {
  it('treats a 400 as a query error and keeps the daemon reason', () => {
    const f = classifySearchFailure(
      new ApiError(400, 'unsupported system predicate: bogus'),
    );
    expect(f.kind).toBe('query');
    expect(f.message).toContain('unsupported system predicate: bogus');
    // Repeating an invalid query cannot fix it, so the copy must not ask for it.
    expect(f.message).not.toMatch(/try again/i);
  });

  it('falls back to a generic query message when the 400 body is empty', () => {
    // ensureOk substitutes its own text for an empty body, but a hand-built
    // ApiError (or a daemon that ever sends "   ") must not produce "Invalid
    // search — " with nothing after the dash.
    const f = classifySearchFailure(new ApiError(400, '   '));
    expect(f.kind).toBe('query');
    expect(f.message).toBe('Invalid search — the daemon rejected the query.');
  });

  it('treats a 500 as transient', () => {
    const f = classifySearchFailure(new ApiError(500, 'database is locked'));
    expect(f).toEqual({ kind: 'transient', message: "Search didn't complete. Try again." });
  });

  it('treats a 404 from an old daemon as transient, not a query error', () => {
    expect(classifySearchFailure(new ApiError(404, '')).kind).toBe('transient');
  });

  it('treats a fetch network failure as transient', () => {
    const f = classifySearchFailure(new TypeError('Failed to fetch'));
    expect(f).toEqual({ kind: 'transient', message: "Search didn't complete. Try again." });
  });

  it('treats a non-Error rejection as transient', () => {
    expect(classifySearchFailure('boom').kind).toBe('transient');
    expect(classifySearchFailure(undefined).kind).toBe('transient');
  });
});

describe('staleResultsLabel', () => {
  it('names the previous query and pluralizes the count', () => {
    expect(staleResultsLabel(48, 'character:samus')).toBe(
      'showing 48 results from the previous search "character:samus"',
    );
    expect(staleResultsLabel(1, 'a')).toBe('showing 1 result from the previous search "a"');
  });

  it('describes an empty previous query as the whole library', () => {
    expect(staleResultsLabel(2, '   ')).toBe(
      'showing 2 results from the previous search (all files)',
    );
  });

  it('groups large counts the way the file count does', () => {
    expect(staleResultsLabel(95000, 'x')).toContain((95000).toLocaleString());
  });
});
