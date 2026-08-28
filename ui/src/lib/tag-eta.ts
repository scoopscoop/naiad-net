/** Time-remaining estimate for a live tagger run (§9.11).
 *
 *  A 90k-file run is expected to take minutes; a bare "N/M files" readout says
 *  how far along it is but not how long is left, so the user cannot tell a slow
 *  run from a hung one, nor plan around it. This computes a smoothed ETA from the
 *  observed throughput (units done ÷ elapsed since streaming began) — no server
 *  cooperation needed, and it degrades to null until the estimate is meaningful.
 *
 *  Kept DOM-free and pure so it is unit-testable in isolation; the parent feeds
 *  it a ticking `elapsedMs` (a 1s wall-clock timer) so the readout counts down
 *  live even between SSE events. */

/** Don't show an estimate until this much streaming has elapsed. Very early on,
 *  a couple of fast results extrapolate to wildly optimistic totals ("~2s left"
 *  for a 90k-file run), which is worse than showing nothing. */
export const ETA_MIN_ELAPSED_MS = 3000;
/** …and not until at least this many units have resolved, for the same reason:
 *  one lucky-fast unit is not a rate. */
export const ETA_MIN_UNITS = 8;

/** Format a millisecond duration as a compact "~… left" string, rounding coarsely
 *  so the readout doesn't jitter every tick. */
export function formatRemaining(ms: number): string {
  const totalSec = Math.max(0, Math.round(ms / 1000));
  if (totalSec < 60) {
    // Round to the nearest 5s above 10s so the last-minute countdown is steady
    // rather than flickering 34→33→31; keep 1s granularity near the finish.
    const s = totalSec <= 10 ? totalSec : Math.round(totalSec / 5) * 5;
    return `~${s}s left`;
  }
  const totalMin = Math.round(totalSec / 60);
  if (totalMin < 60) return `~${totalMin} min left`;
  const h = Math.floor(totalMin / 60);
  const m = totalMin % 60;
  return m > 0 ? `~${h}h ${m}m left` : `~${h}h left`;
}

/** Estimate the time-remaining string for a run, or null when no meaningful
 *  estimate can be made yet (too little elapsed / too few units / already done /
 *  no total). `elapsedMs` is measured from the moment streaming began (after the
 *  known-tags prep phase), so the rate reflects only stream work. */
export function etaText(unitsDone: number, unitsTotal: number, elapsedMs: number): string | null {
  if (unitsTotal <= 0) return null;
  if (unitsDone <= 0 || unitsDone >= unitsTotal) return null;
  if (elapsedMs < ETA_MIN_ELAPSED_MS || unitsDone < ETA_MIN_UNITS) return null;
  const ratePerMs = unitsDone / elapsedMs; // units per millisecond
  if (ratePerMs <= 0) return null;
  const remainingMs = (unitsTotal - unitsDone) / ratePerMs;
  return formatRemaining(remainingMs);
}
