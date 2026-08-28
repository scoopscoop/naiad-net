<script lang="ts">
  import type { FileDto } from '../lib/types';
  import type { Row } from '../lib/tag-session.svelte';
  import TagSessionRow from './TagSessionRow.svelte';
  import { computeWindow } from '../lib/grid-window';
  import { untrack } from 'svelte';

  interface Props {
    rows: Row[];
    files: FileDto[];
    ontogglechip: (hash: string, tag: string) => void;
    onopen: (hash: string) => void;
    focusedRow: number;
    focusedChip: number;
    focusActive: boolean;
  }
  let { rows, files, ontogglechip, onopen, focusedRow, focusedChip, focusActive }: Props = $props();

  /** Fixed row height in px: 64px thumb + 2×8px padding + 1px border
   *  (border-box). TagSessionRow pins itself to this height so the window
   *  math stays exact — a 90k-file session must never mount 90k row
   *  components, which freezes the tab for tens of seconds before the first
   *  paint. Reuses the gallery's `computeWindow` with a single column. */
  const ROW_H = 81;
  /** Rows rendered above/below the viewport. Keyboard nav moves the cursor
   *  ±1 row per keypress, so the neighbour row is always mounted and its
   *  scrollIntoView effect can fire before the window catches up. */
  const OVERSCAN = 10;
  /** jsdom reports clientHeight 0; fall back to a sane viewport so tests (and
   *  the pre-measure first frame) still render the leading rows. */
  const FALLBACK_VIEWPORT = 600;

  let scrollTop = $state(0);
  let clientHeight = $state(0);
  let sheetEl = $state<HTMLElement | null>(null);

  // Measure the viewport manually with a guarded ResizeObserver rather than
  // bind:clientHeight — the bind requires ResizeObserver unconditionally,
  // which jsdom doesn't provide (same pattern as Grid.svelte).
  $effect(() => {
    const el = sheetEl;
    if (!el) return;
    clientHeight = el.clientHeight;
    if (typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      clientHeight = el.clientHeight;
    });
    ro.observe(el);
    return () => ro.disconnect();
  });

  const slice = $derived(
    computeWindow(rows.length, 1, ROW_H, scrollTop, clientHeight || FALLBACK_VIEWPORT, OVERSCAN),
  );

  // Keyboard cursor vs. window: a mounted focused row scrolls itself into view
  // (TagSessionRow's scrollIntoView effect), but after the user mouse-scrolls
  // far away the focused row may be unmounted — pressing j/k then did nothing
  // visible. Jump the window back to the cursor when (and only when) the
  // cursor moves while outside the window. Everything but focusedRow/
  // focusActive is read untracked so plain scrolling never yanks the view
  // back to the cursor.
  $effect(() => {
    void focusedRow;
    if (!focusActive) return;
    untrack(() => {
      const el = sheetEl;
      if (!el) return;
      if (focusedRow >= slice.startIndex && focusedRow < slice.endIndex) return;
      const vh = clientHeight || FALLBACK_VIEWPORT;
      const top = Math.max(0, focusedRow * ROW_H - vh / 2);
      el.scrollTop = top;
      scrollTop = top;
    });
  });

  const fileByHash = $derived(new Map(files.map((f) => [f.hash, f])));
</script>

<div
  class="sheet"
  data-scroll
  bind:this={sheetEl}
  onscroll={(e) => { scrollTop = e.currentTarget.scrollTop; }}
>
  <div class="spacer" style="height: {slice.totalHeight}px">
    <div class="window" style="transform: translateY({slice.offsetY}px)">
      {#each rows.slice(slice.startIndex, slice.endIndex) as row, wi (row.hash)}
        {@const i = slice.startIndex + wi}
        {@const f = fileByHash.get(row.hash)}
        {#if f}
          <TagSessionRow
            {row}
            file={f}
            {ontogglechip}
            {onopen}
            focused={i === focusedRow}
            focusedChip={i === focusedRow ? focusedChip : -1}
            {focusActive}
          />
        {/if}
      {/each}
    </div>
  </div>
</div>

<style>
  .sheet {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    background: var(--ink-850);
  }
  /* Full-height spacer sized to every row so the scrollbar reflects the whole
     session; the window block is translated to the visible slice. */
  .spacer {
    position: relative;
  }
  .window {
    will-change: transform;
  }
</style>
