/** Pure keymap for the tag-session pane (spec §13). DOM-free → unit-testable. */
export type TagSessionKeyAction =
  | { kind: 'row'; dir: 1 | -1 }
  | { kind: 'page'; dir: 1 | -1 }
  | { kind: 'jump'; to: 'first' | 'last' }
  | { kind: 'seek-error'; dir: 1 | -1 }
  | { kind: 'chip'; dir: 1 | -1 }
  | { kind: 'veto-chip' }
  | { kind: 'veto-row' }
  | { kind: 'apply' }
  | { kind: 'focus-search' }
  | { kind: 'cycle-filter' }
  | { kind: 'cancel' };

/** `inEditable`: the event target is an input-like element — the pane stands down. */
export function tagSessionKey(e: KeyboardEvent, inEditable: boolean): TagSessionKeyAction | null {
  if (inEditable) return null;
  if (e.ctrlKey && !e.altKey && !e.metaKey && e.key === 'Enter') return { kind: 'apply' };
  if (e.ctrlKey || e.altKey || e.metaKey) return null;
  switch (e.key) {
    case 'ArrowDown':
    case 'j':
      return { kind: 'row', dir: 1 };
    case 'ArrowUp':
    case 'k':
      return { kind: 'row', dir: -1 };
    // Home/End jump the cursor to the first/last row in one press. j/k move ±1
    // per keypress, so reaching the far end of the 90k-row sheet a large run
    // leaves is impractical on the keyboard — Home/End (and their vim aliases
    // `g`/`G`) close that gap so a keyboard-first reviewer can land on the top
    // or bottom of the (filtered) view instantly. The sheet's scroll-into-view
    // effect follows the cursor to the new position.
    case 'Home':
    case 'g':
      return { kind: 'jump', to: 'first' };
    case 'End':
    case 'G':
      return { kind: 'jump', to: 'last' };
    // PageUp/PageDown move the cursor a screenful at a time — the middle gear
    // between j/k (±1 row) and Home/End (the extremes). Scanning through one of
    // the status buckets a 90k-file run leaves (e.g. stepping past a run of
    // no-new rows to reach the next error) is impractical ±1 at a time yet
    // doesn't warrant jumping clean to the end. The parent moves by a fixed
    // page of rows and lets the sheet's scroll-into-view effect re-window.
    case 'PageDown':
      return { kind: 'page', dir: 1 };
    case 'PageUp':
      return { kind: 'page', dir: -1 };
    // `n`/`N` hop the cursor to the next/previous *errored* row (find-next
    // style, wrapping). Errors are the actionable exceptions a 90k-file run
    // scatters through tens of thousands of otherwise-fine rows; the `f`
    // status filter reaches them but only by hiding every non-error row, losing
    // the surrounding context. `n`/`N` keep the full (or currently-filtered)
    // sheet visible and jump error-to-error, so a reviewer can triage failures
    // in place without committing to the errors-only bucket. No-op when the view
    // holds no errored rows. Guarded by inEditable so `n`/`N` typed in the search
    // box stay literal.
    case 'n':
      return { kind: 'seek-error', dir: 1 };
    case 'N':
      return { kind: 'seek-error', dir: -1 };
    case 'ArrowRight':
      return { kind: 'chip', dir: 1 };
    case 'ArrowLeft':
      return { kind: 'chip', dir: -1 };
    case ' ':
      return { kind: 'veto-chip' };
    case 'x':
      return { kind: 'veto-row' };
    // `/` is the universal quick-find key (browsers, vim, GitHub): jump the
    // cursor into the filename search box without reaching for the mouse. The
    // pane is keyboard-first, so locating one file among thousands after a 90k
    // run should stay on the keyboard. The parent no-ops it when the search box
    // isn't rendered (unsettled session). Guarded by inEditable above, so typing
    // "/" *inside* the search box is a literal character, not a re-focus.
    case '/':
      return { kind: 'focus-search' };
    // `f` cycles the post-run status filter (All → New tags → No new → Errors,
    // skipping empty buckets) without tabbing into the filter bar or reaching
    // for the mouse. Companion to `/`: both keep the keyboard-first reviewer's
    // hands on the keys while triaging a 90k-file run's results. The parent
    // no-ops it while the filter bar isn't shown (unsettled session). Guarded by
    // inEditable above, so typing "f" inside the search box stays literal.
    case 'f':
      return { kind: 'cycle-filter' };
    case 'Escape':
      return { kind: 'cancel' };
    // bare Enter is reserved for the future stepper focus mode — no-op.
    default:
      return null;
  }
}
