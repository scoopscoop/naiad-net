/** Label for an in-flight tagger-session apply/unapply write (audit: both
 *  routes were silent for their whole duration, showing only a static
 *  "Applying…"/"Undoing…" label — CLAUDE.md "never look idle mid-work").
 *
 *  Apply/unapply are one or more blocking JSON POSTs with a known file count
 *  per request, so rather than a bare verb the CTA/Undo button renders how
 *  far the write has gotten. `total` is 0 until the caller has resolved the
 *  file count for this write (e.g. apply()'s pre-request curated-map walk),
 *  in which case this degrades to the bare "<verb>…" label.
 *
 *  Pure and DOM-free so the cadence is unit-testable without mounting a
 *  component — mirrors `tag-eta.ts`'s `formatRemaining`. */
export function busyWriteLabel(verb: string, done: number, total: number): string {
  return total > 0 ? `${verb}… ${done}/${total} files` : `${verb}…`;
}
