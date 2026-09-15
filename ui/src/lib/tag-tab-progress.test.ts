import { describe, it, expect } from 'vitest';
import { tabProgress, tabOutcome, type TabProgressInput, type TabOutcomeInput } from './tag-tab-progress';

const idle: TabProgressInput = {
  running: false,
  preparing: false,
  hydrating: false,
  reconnecting: false,
  unitsDone: 0,
  unitsTotal: 0,
};

describe('tabProgress', () => {
  it('returns null for a settled/idle session', () => {
    expect(tabProgress(idle)).toBeNull();
    // Applied/completed sessions look idle here too (running false).
    expect(tabProgress({ ...idle, unitsDone: 100, unitsTotal: 100 })).toBeNull();
  });

  it('shows a floored percentage during a determinate run', () => {
    const p = tabProgress({ ...idle, running: true, unitsDone: 47, unitsTotal: 100 });
    expect(p).toMatchObject({ label: '47%', phase: 'run', fraction: 0.47 });
    expect(p?.title).toBe('tagging 47%');
  });

  it('floors the percentage (does not round up mid-file)', () => {
    // 4999/10000 = 49.99% must read 49%, never 50%.
    expect(tabProgress({ ...idle, running: true, unitsDone: 4999, unitsTotal: 10000 })?.label).toBe('49%');
  });

  it('clamps the fraction into [0,1]', () => {
    const over = tabProgress({ ...idle, running: true, unitsDone: 150, unitsTotal: 100 });
    expect(over?.fraction).toBe(1);
    expect(over?.label).toBe('100%');
  });

  it('is indeterminate when running with an unknown total', () => {
    const p = tabProgress({ ...idle, running: true, unitsDone: 0, unitsTotal: 0 });
    expect(p).toMatchObject({ label: '…', phase: 'run', fraction: null });
  });

  it('surfaces prep before a determinate run', () => {
    const p = tabProgress({ ...idle, preparing: true, unitsTotal: 100 });
    expect(p).toMatchObject({ label: 'prep', phase: 'prep', fraction: null });
  });

  it('surfaces resume while hydrating', () => {
    const p = tabProgress({ ...idle, hydrating: true });
    expect(p).toMatchObject({ label: 'resume', phase: 'resume', fraction: null });
  });

  it('surfaces reconnect over the raw running state', () => {
    // reconnecting is only true while running; it must win so the badge does not
    // freeze at a stale percentage while the stream is momentarily silent.
    const p = tabProgress({ ...idle, running: true, reconnecting: true, unitsDone: 30, unitsTotal: 100 });
    expect(p).toMatchObject({ label: 'reconnecting…', phase: 'reconnect', fraction: null });
  });
});

const unseen: TabOutcomeInput = {
  running: false,
  preparing: false,
  hydrating: false,
  completed: true,
  error: null,
  errored: 0,
  withTags: 0,
  noNew: 0,
  outcomeSeen: false,
};

describe('tabOutcome', () => {
  it('returns null while a run (or its pre-stream phases) is in flight', () => {
    expect(tabOutcome({ ...unseen, running: true })).toBeNull();
    expect(tabOutcome({ ...unseen, preparing: true })).toBeNull();
    expect(tabOutcome({ ...unseen, hydrating: true })).toBeNull();
  });

  it('returns null once the outcome has been seen', () => {
    expect(tabOutcome({ ...unseen, outcomeSeen: true })).toBeNull();
  });

  it('returns null when no run has produced a terminal outcome', () => {
    // Fresh session: not completed, no error, nothing resolved.
    expect(tabOutcome({ ...unseen, completed: false })).toBeNull();
  });

  it('announces a clean completion as a quiet "done" badge', () => {
    const o = tabOutcome({ ...unseen, withTags: 40, noNew: 10 });
    expect(o).toMatchObject({ label: 'done', phase: 'done' });
    expect(o?.title).toBe('run complete');
  });

  it('announces row errors with a count and warn phase (singular/plural)', () => {
    const one = tabOutcome({ ...unseen, withTags: 5, errored: 1 });
    expect(one).toMatchObject({ label: '1⚠', phase: 'done-warn' });
    expect(one?.title).toBe('run complete · 1 error');

    const many = tabOutcome({ ...unseen, withTags: 5, errored: 12 });
    expect(many).toMatchObject({ label: '12⚠', phase: 'done-warn' });
    expect(many?.title).toBe('run complete · 12 errors');
  });

  it('announces a stream-level failure as "failed" over any row counts', () => {
    // A stream error settles the run with completed=false and error set; it must
    // win over the row-error branch so the badge names the whole-run failure.
    const o = tabOutcome({ ...unseen, completed: false, error: 'tagger offline', errored: 3 });
    expect(o).toMatchObject({ label: 'failed', phase: 'failed' });
    expect(o?.title).toBe('run failed — open the tab to see why');
  });

  it('is mutually exclusive with a live tabProgress badge', () => {
    // A running session yields a tabProgress badge and no tabOutcome; a settled
    // unseen session yields the reverse.
    const running = { running: true, preparing: false, hydrating: false, reconnecting: false, unitsDone: 5, unitsTotal: 10 };
    expect(tabProgress(running)).not.toBeNull();
    expect(tabOutcome({ ...unseen, running: true })).toBeNull();

    expect(tabProgress(idle)).toBeNull();
    expect(tabOutcome(unseen)).not.toBeNull();
  });
});
