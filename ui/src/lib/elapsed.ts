/** Live elapsed readout: `12s`, then `1m 34s` past a minute.
 *
 *  Shared by every elapsed-time cue in the UI (ActivityIndicator's relation
 *  rebuild detail, ImageStage's stalled-load cue, SearchBar's slow-search
 *  cue) — they all render the same format, so it lives in one place instead
 *  of three identical copies. */
export function elapsedLabel(ms: number): string {
  const sec = Math.floor(ms / 1000);
  return sec < 60 ? `${sec}s` : `${Math.floor(sec / 60)}m ${sec % 60}s`;
}
