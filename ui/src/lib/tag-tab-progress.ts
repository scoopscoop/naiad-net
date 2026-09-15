/** Pure tab-strip progress badge for a tag-session (spec §9.17). DOM-free →
 *  unit-testable.
 *
 *  A 90k-file run is expected to take a long time, so a reviewer will often
 *  switch to a gallery tab and come back later. The in-pane header shows full
 *  progress (count / tally / ETA / reconnecting), but that view disappears the
 *  moment another tab is active — the run then *looks* idle from the strip. This
 *  helper condenses the session's live phase into a compact badge the tab strip
 *  can render beside the tab label, so a run in flight stays visibly alive from
 *  anywhere in the app. Returns null for a settled/idle session (no badge). */
export interface TabProgressInput {
  running: boolean;
  preparing: boolean;
  hydrating: boolean;
  reconnecting: boolean;
  unitsDone: number;
  unitsTotal: number;
}

export type TabProgressPhase = 'prep' | 'resume' | 'run' | 'reconnect';

export interface TabProgress {
  /** Short badge text, e.g. "47%", "prep", "resume", "reconnecting…". */
  label: string;
  /** Longer text for the tab's title/aria (screen-reader + hover). */
  title: string;
  /** Fraction 0..1 for an optional determinate fill, or null when the phase is
   *  indeterminate (prep/resume/reconnect, or a run with no known total). */
  fraction: number | null;
  /** Coarse phase for styling. */
  phase: TabProgressPhase;
}

/** Condense a session's live phase into a compact tab-strip badge, or null when
 *  the session is settled/idle (nothing in flight → no badge).
 *
 *  Precedence mirrors the in-pane header: a reconnect is surfaced over the raw
 *  running state (the stream is momentarily not producing), then the two
 *  pre-stream phases (hydrate/prep), then the live percentage. */
export function tabProgress(s: TabProgressInput): TabProgress | null {
  if (s.reconnecting) {
    return { label: 'reconnecting…', title: 'reconnecting…', fraction: null, phase: 'reconnect' };
  }
  if (s.hydrating) {
    return { label: 'resume', title: 'resuming session…', fraction: null, phase: 'resume' };
  }
  if (s.preparing) {
    return { label: 'prep', title: 'preparing…', fraction: null, phase: 'prep' };
  }
  if (s.running) {
    if (s.unitsTotal > 0) {
      const frac = Math.min(1, Math.max(0, s.unitsDone / s.unitsTotal));
      const pct = Math.floor(frac * 100);
      return { label: `${pct}%`, title: `tagging ${pct}%`, fraction: frac, phase: 'run' };
    }
    return { label: '…', title: 'tagging…', fraction: null, phase: 'run' };
  }
  return null;
}

/** Terminal-outcome tab badge for a *settled* tag-session (spec §9.24). The live
 *  `tabProgress` badge vanishes the instant a run settles, so a long 90k-file run
 *  that finishes while the reviewer is on another tab leaves the strip silent —
 *  there is no signal that the hour-long job is done, or that it failed. This
 *  helper returns a compact "done / N⚠ / failed" badge for a session that has
 *  finished a run the reviewer has not yet seen (see `outcomeSeen`), and null
 *  otherwise (in-flight → tabProgress owns the badge; already-seen or never-run →
 *  no badge). The two helpers are mutually exclusive: exactly one (or neither) is
 *  non-null for a given session. */
export interface TabOutcomeInput {
  running: boolean;
  preparing: boolean;
  hydrating: boolean;
  /** True once every launched stream ended normally (no stream-level error). */
  completed: boolean;
  /** Stream-level error message from the most recent run, or null. */
  error: string | null;
  /** Count of rows that errored in the most recent run. */
  errored: number;
  /** Count of rows that produced ≥1 new tag / no new tag (used only to decide
   *  whether a run actually happened when there was no error and no completion). */
  withTags: number;
  noNew: number;
  /** True once the reviewer has seen this outcome (badge dismissed). */
  outcomeSeen: boolean;
}

export type TabOutcomePhase = 'done' | 'done-warn' | 'failed';

export interface TabOutcome {
  label: string;
  title: string;
  phase: TabOutcomePhase;
}

export function tabOutcome(s: TabOutcomeInput): TabOutcome | null {
  // A run in flight (or its pre-stream phases) is owned by tabProgress; never
  // show a terminal badge over a live one.
  if (s.running || s.preparing || s.hydrating) return null;
  // Already acknowledged, or no run has produced a terminal outcome yet.
  if (s.outcomeSeen) return null;
  const resolved = s.errored + s.withTags + s.noNew;
  if (!s.completed && s.error === null && resolved === 0) return null;

  if (s.error !== null) {
    // The raw daemon/plugin text isn't shown in the tab tooltip — it's already
    // demoted behind a Details toggle in the session pane itself (copy audit,
    // 2026-09); this badge just points the reviewer there.
    return { label: 'failed', title: 'run failed — open the tab to see why', phase: 'failed' };
  }
  if (s.errored > 0) {
    const noun = s.errored === 1 ? 'error' : 'errors';
    return { label: `${s.errored}⚠`, title: `run complete · ${s.errored} ${noun}`, phase: 'done-warn' };
  }
  return { label: 'done', title: 'run complete', phase: 'done' };
}
