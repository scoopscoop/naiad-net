<script lang="ts">
  import { untrack } from 'svelte';
  import type { FileDto } from '../lib/types';
  import { displayCause, type Row } from '../lib/tag-session.svelte';
  import { categories } from '../lib/categories.svelte';
  import { categoryOf, OTHER_COLOR } from '../lib/namespace';
  import { createPending } from '../lib/pending.svelte';
  import Spinner from './Spinner.svelte';

  interface Props {
    row: Row;
    file: FileDto;
    ontogglechip: (hash: string, tag: string) => void;
    onopen: (hash: string) => void;
    focused?: boolean;
    focusedChip?: number;
    focusActive?: boolean;
  }
  let {
    row,
    file,
    ontogglechip,
    onopen,
    focused = false,
    focusedChip = -1,
    focusActive = false,
  }: Props = $props();

  // Double-click or middle-click the thumbnail opens the file in a background
  // detail tab (Grid parity, #63). Suppress the middle-button mousedown so the
  // browser's autoscroll puck never appears.
  function thumbAux(e: MouseEvent) {
    if (e.button === 1) {
      e.preventDefault();
      onopen(row.hash);
    }
  }
  function thumbDown(e: MouseEvent) {
    if (e.button === 1) e.preventDefault();
  }

  let el = $state<HTMLElement | null>(null);

  $effect(() => {
    if (focused && el && typeof el.scrollIntoView === 'function') {
      el.scrollIntoView({ block: 'nearest' });
    }
  });

  // Roving DOM focus (review B6). The pane owns keyboard handling and paints a
  // visual cursor via `.cfocus`, but real focus never moved — so assistive tech
  // was never notified as the user arrowed across chips, and `aria-pressed`
  // updates went unheard. Move real focus onto the active chip so the SR cursor
  // tracks the visual one; roving `tabindex` (0 active / -1 others) keeps only
  // one chip in the Tab order. `focusActive` is only true once the user has
  // actually navigated by keyboard, so results rendering mid-run never yanks
  // focus (or scroll) off wherever the user is.
  let chipEls = $state<(HTMLButtonElement | null)[]>([]);
  $effect(() => {
    if (focusActive && focused && focusedChip >= 0) {
      chipEls[focusedChip]?.focus();
    }
  });

  function dot(tag: string): string {
    return categoryOf(tag, categories.list)?.color ?? OTHER_COLOR;
  }
  const shortHash = $derived(file.hash.slice(0, 12));
  const extrasLabel = $derived(
    [
      row.urls.length ? `+${row.urls.length} URL${row.urls.length === 1 ? '' : 'S'}` : '',
      row.notes.length ? `${row.notes.length} NOTE${row.notes.length === 1 ? '' : 'S'}` : '',
    ].filter(Boolean).join(' · '),
  );
  const extrasTitle = $derived(
    row.capturedFrom
      ? `Captured from ${row.capturedFrom} — applied with the tags`
      : 'Captured — applied with the tags',
  );

  // Delay/hold primitive: fast methods never flash the spinner (150ms delay,
  // 300ms hold — same thresholds as the shared pending primitive).
  const rowPending = createPending();
  const isPendingStatus = $derived(row.status === 'pending');
  $effect(() => {
    if (isPendingStatus) {
      // untrack: start() reads `shown` ($state); without this the effect
      // would pick up a dependency on it and the 150ms delay-timer flip
      // would re-run the effect, firing a second identical start (#291).
      untrack(() => rowPending.start());
      return () => rowPending.end();
    }
  });
  $effect(() => () => rowPending.reset());
</script>

<div class="row" class:focused={focused} bind:this={el}>
  <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
  <img
    class="thumb"
    src={`/thumb/${row.hash}`}
    alt=""
    loading="lazy"
    title="Double-click or middle-click to open in a background tab"
    ondblclick={() => onopen(row.hash)}
    onauxclick={thumbAux}
    onmousedown={thumbDown}
  />
  <div class="meta">
    <span class="name" title={file.name}>{file.name}</span>
    <span class="hash">{shortHash}</span>
  </div>
  <div class="chips" role="group" aria-label="proposed tags">
    {#if row.status === 'pending' || rowPending.busy}
      {#if rowPending.busy}
        <span class="status" role="status" aria-label="looking up tags"><Spinner size={12} /></span>
      {/if}
    {:else if row.status === 'error'}
      <span class="err" role="status">{displayCause(row.error)}</span>
    {:else if row.status === 'no-results'}
      <span class="muted">no tags</span>
    {:else if row.status === 'done'}
      {#each row.proposals as p, ci (p.tag)}
        <button
          type="button"
          class="chip"
          class:vetoed={p.vetoed}
          class:cfocus={focused && ci === focusedChip}
          bind:this={chipEls[ci]}
          tabindex={focused && ci === focusedChip ? 0 : -1}
          onclick={() => ontogglechip(row.hash, p.tag)}
          aria-pressed={!p.vetoed}
        >
          <span class="cdot" style="background: {dot(p.tag)}"></span>
          <span class="ctag">{p.tag}</span>
          <span class="origin">{p.origin}</span>
        </button>
      {/each}
      {#if row.proposals.length === 0}
        <span class="muted">+0 new</span>
      {/if}
      {#if row.knownAllCount > 0}
        <span class="known" title="Already on this file — not re-applied"
          >{row.knownAllCount} already present</span
        >
      {/if}
      {#if row.urls.length > 0 || row.notes.length > 0}
        <span class="extras" title={extrasTitle}>{extrasLabel}</span>
      {/if}
    {/if}
  </div>
</div>

<style>
  .row {
    display: flex;
    align-items: flex-start;
    gap: 10px;
    padding: 8px 12px;
    border-bottom: 1px solid var(--line);
    /* Fixed height (ROW_H in TagSessionSheet): the sheet is virtualized with
       exact row geometry, so a row must never grow with its content. Rows
       with more chips than fit scroll inside .chips instead. */
    box-sizing: border-box;
    height: 81px;
    overflow: hidden;
  }
  .thumb {
    width: 64px;
    height: 64px;
    flex: none;
    object-fit: cover;
    border-radius: 7px;
    background: var(--ink-900);
    cursor: pointer;
  }
  .meta {
    width: 160px;
    flex: none;
    display: flex;
    flex-direction: column;
    gap: 3px;
    min-width: 0;
  }
  .name {
    font: 500 13px/1.3 var(--mono);
    color: var(--text);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .hash {
    font: 500 11.5px/1.4 var(--mono);
    color: var(--text-mute);
  }
  .chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    align-items: center;
    align-content: flex-start;
    min-height: 25px;
    /* Chips beyond two lines scroll within the fixed-height row; keyboard
       chip focus auto-scrolls the active chip into view. */
    max-height: 64px;
    overflow-y: auto;
    flex: 1;
    min-width: 0;
  }
  .muted {
    font: 500 11.5px/1.4 var(--mono);
    color: var(--text-faint);
  }
  .known,
  .extras {
    font: 500 11px/1 var(--mono);
    color: var(--text-mute);
    padding: 0 7px;
    height: 25px;
    display: inline-flex;
    align-items: center;
    border: 1px dashed var(--chip-line);
    border-radius: 6px;
  }
  .err {
    font: 500 11.5px/1.4 var(--mono);
    color: var(--warn);
  }
  .chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 25px;
    padding: 0 9px;
    border: 1px solid var(--chip-line);
    border-radius: 6px;
    background: var(--chip);
    color: var(--text);
    font: 500 12px/1 var(--mono);
    cursor: pointer;
  }
  .chip.vetoed {
    opacity: 0.5;
    text-decoration: line-through;
  }
  .row.focused {
    box-shadow: inset 2px 0 0 var(--accent);
  }
  .chip.cfocus {
    border-color: var(--accent);
  }
  .cdot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    flex: none;
  }
  .origin {
    font: 600 10px/1 var(--mono);
    letter-spacing: 0.04em;
    color: var(--text-mute);
  }
</style>
