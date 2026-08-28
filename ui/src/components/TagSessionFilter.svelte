<script lang="ts">
  /** Post-run review filter for the tag-session sheet. At 90k files a handful of
   *  errored or newly-tagged rows are impossible to find by scrolling — this
   *  segmented control narrows the virtualized sheet to one status category so
   *  the user can actually reach them. Counts come from the store's incremental
   *  runTally (O(1)), so this bar doubles as a persistent post-run tally that the
   *  transient header progress readout can't provide once a run ends. */
  export type RowFilter = 'all' | 'tagged' | 'noNew' | 'errors';

  interface Props {
    /** Category counts, all O(1) from the store: all = total rows, the rest are
     *  the live runTally buckets. */
    counts: { all: number; tagged: number; noNew: number; errors: number };
    value: RowFilter;
    onchange: (v: RowFilter) => void;
  }
  let { counts, value, onchange }: Props = $props();

  // Each segment: key, label, and the count that gates it. `all` is never
  // disabled (it always shows the whole session); a category with zero rows is
  // rendered disabled so the user can't select an empty view.
  const segments = $derived([
    { key: 'all' as const, label: 'All', count: counts.all },
    { key: 'tagged' as const, label: 'New tags', count: counts.tagged },
    { key: 'noNew' as const, label: 'No new', count: counts.noNew },
    { key: 'errors' as const, label: 'Errors', count: counts.errors },
  ]);

  function pick(seg: { key: RowFilter; count: number }) {
    if (seg.key !== 'all' && seg.count === 0) return;
    if (seg.key === value) return;
    onchange(seg.key);
  }

  // Arrow-key roving between enabled segments so the control is keyboard-usable
  // as a radiogroup (matches the pane's keyboard-first idiom).
  function onKey(e: KeyboardEvent, idx: number) {
    if (e.key !== 'ArrowRight' && e.key !== 'ArrowLeft') return;
    e.preventDefault();
    e.stopPropagation();
    const dir = e.key === 'ArrowRight' ? 1 : -1;
    const n = segments.length;
    for (let step = 1; step <= n; step++) {
      const seg = segments[(idx + dir * step + n * step) % n];
      if (seg.key === 'all' || seg.count > 0) { onchange(seg.key); break; }
    }
  }
</script>

<div class="filter" role="radiogroup" aria-label="Filter rows by status">
  {#each segments as seg, i (seg.key)}
    <button
      type="button"
      role="radio"
      aria-checked={seg.key === value}
      class:active={seg.key === value}
      class:errors={seg.key === 'errors'}
      disabled={seg.key !== 'all' && seg.count === 0}
      tabindex={seg.key === value ? 0 : -1}
      onclick={() => pick(seg)}
      onkeydown={(e) => onKey(e, i)}
    >
      <span class="seg-label">{seg.label}</span>
      <span class="seg-count">{seg.count}</span>
    </button>
  {/each}
</div>

<style>
  .filter {
    flex: none;
    display: flex;
    align-items: center;
    gap: 4px;
    padding: 5px 14px;
    background: var(--ink-800);
    border-bottom: 1px solid var(--line);
  }
  .filter button {
    display: inline-flex;
    align-items: baseline;
    gap: 6px;
    height: 24px;
    padding: 0 9px;
    background: var(--ink-900);
    color: var(--text-mute);
    border: 1px solid var(--line);
    border-radius: 7px;
    font: 500 11px/1 var(--mono);
    cursor: pointer;
  }
  .filter button:hover:not(:disabled):not(.active) { color: var(--text-dim); }
  .filter button:disabled { opacity: 0.4; cursor: default; }
  .filter button.active {
    color: var(--accent);
    border-color: var(--accent-deep);
    background: var(--ink-850);
  }
  .filter button.active.errors { color: var(--warn); border-color: var(--err-line); }
  .filter button:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .seg-count {
    font: 500 10px/1 var(--mono);
    color: var(--text-faint);
  }
  .filter button.active .seg-count { color: inherit; }
</style>
