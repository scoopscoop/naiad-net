<script lang="ts">
  /** Shared nav-rail row: dot + label + optional count + optional remove button.
   *  Sections compose this rather than duplicating the .row styles. */
  import Spinner from '../Spinner.svelte';

  interface Props {
    /** CSS custom-property name for the dot color, e.g. "var(--cat-rose)". */
    dotColor: string;
    label: string;
    count?: number | null;
    /** Show a busy ring in the count slot while the count is still unknown.
     *  Only meaningful when `count` is null/undefined. */
    loading?: boolean;
    active?: boolean;
    removable?: boolean;
    removeLabel?: string;
    /** Whether to show ▲▼ move affordances next to the remove button. */
    movable?: boolean;
    /** Whether moving up is allowed (false when this row is first). */
    canMoveUp?: boolean;
    /** Whether moving down is allowed (false when this row is last). */
    canMoveDown?: boolean;
    /** This row (or its reorder swap partner) has a write in flight — disables
     *  the remove and move affordances in-component rather than a parent
     *  reaching in with a `:global(.row-wrap .mv)` style override. */
    busy?: boolean;
    /** Tooltip text on the row button. Defaults to the label. */
    title?: string;
    onclick: () => void;
    onremove?: () => void;
    onmoveup?: () => void;
    onmovedown?: () => void;
  }
  let {
    dotColor,
    label,
    count = null,
    loading = false,
    active = false,
    removable = false,
    removeLabel = `remove ${label}`,
    movable = false,
    canMoveUp = true,
    canMoveDown = true,
    busy = false,
    title,
    onclick,
    onremove,
    onmoveup,
    onmovedown,
  }: Props = $props();
</script>

<div class="row-wrap">
  <button class="row" class:active title={title ?? label} onclick={onclick}>
    <span class="dot" style="background: {dotColor}"></span>
    <span class="label">{label}</span>
    {#if count !== null && count !== undefined}
      <span class="count">{count.toLocaleString('en-US')}</span>
    {:else if loading}
      <!-- aria-hidden: the sr-only text below would otherwise fold into this
           button's accessible name (e.g. "images loading count"); the row's
           name should stay just the label while the count is unknown. -->
      <span class="count" aria-hidden="true"><Spinner size={12} /><span class="sr">loading count</span></span>
    {/if}
  </button>
  {#if movable}
    <!-- `disabled` stays reserved for the structural "cannot move" cases
         (boundary rows) so the browser still blocks the click natively.
         BUSY is expressed as aria-disabled with a click guard instead of
         `disabled`, because a disabled button gets blurred by the browser
         on click — which drops focus to <body> and collapses .mv back to
         `visibility: hidden` (keyboard-first rule; covered by
         SavedSection.test.ts, RailRow's only current caller with reorder
         controls). -->
    <button
      type="button"
      class="mv"
      onclick={() => { if (!busy) onmoveup?.(); }}
      aria-label="move {label} up"
      disabled={!canMoveUp}
      aria-disabled={busy}
    >▲</button>
    <button
      type="button"
      class="mv"
      onclick={() => { if (!busy) onmovedown?.(); }}
      aria-label="move {label} down"
      disabled={!canMoveDown}
      aria-disabled={busy}
    >▼</button>
  {/if}
  {#if removable && onremove}
    <button
      type="button"
      class="rm"
      onclick={() => { if (!busy) onremove?.(); }}
      aria-label={removeLabel}
      aria-disabled={busy}
    >x</button>
  {/if}
</div>

<style>
  .row-wrap {
    display: flex;
    align-items: center;
  }
  .row-wrap .row {
    flex: 1;
    min-width: 0;
  }
  .row {
    display: flex;
    align-items: center;
    gap: 7px;
    width: 100%;
    height: 26px;
    padding: 0 6px;
    border: 0;
    border-radius: 6px;
    background: transparent;
    color: var(--text-dim);
    font: 500 12px/1 var(--mono);
    cursor: pointer;
    text-align: left;
  }
  .row:hover {
    background: var(--raise);
    color: var(--text);
  }
  .row.active {
    background: var(--raise);
    color: var(--accent);
  }
  .dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    flex: none;
  }
  .label {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .count {
    flex: none;
    color: var(--text-faint);
    font-size: 10.5px;
  }
  .sr {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
  .mv {
    border: 0;
    background: transparent;
    color: var(--text-faint);
    cursor: pointer;
    padding: 0 2px;
    visibility: hidden;
    font: 500 10px/1 var(--mono);
    line-height: 1;
  }
  .mv:disabled {
    opacity: 0.3;
    cursor: default;
  }
  /* :not(:disabled) so a boundary arrow that also happens to be busy (its
     swap partner is mid-write) keeps the more prominent 0.3 boundary dim
     from .mv:disabled above, rather than this rule's 0.5 overriding it. */
  .mv[aria-disabled='true']:not(:disabled) {
    opacity: 0.5;
    cursor: default;
  }
  .row-wrap:hover .mv,
  .row-wrap:focus-within .mv {
    visibility: visible;
  }
  .mv:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .mv:hover:not(:disabled) {
    color: var(--accent);
  }
  /* Same specificity as .mv:hover:not(:disabled) above, so this must come
     after it to win the cascade and keep a busy arrow from lighting up on
     hover (mirrors NotesPanel.svelte's .note-action[aria-disabled='true']:hover). */
  .mv[aria-disabled='true']:not(:disabled):hover {
    color: var(--text-faint);
  }
  .rm {
    border: 0;
    background: transparent;
    color: var(--text-faint);
    cursor: pointer;
    padding: 0 4px;
    visibility: hidden;
    font-size: 10px;
  }
  .rm[aria-disabled='true'] {
    opacity: 0.5;
    cursor: default;
  }
  .row-wrap:hover .rm,
  .row-wrap:focus-within .rm {
    visibility: visible;
  }
  .rm:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .rm:hover:not(:disabled) {
    color: var(--accent);
  }
  /* Same specificity as .rm:hover:not(:disabled) above, so this must come
     after it to win the cascade and keep a busy remove button from lighting
     up on hover. */
  .rm[aria-disabled='true']:hover {
    color: var(--text-faint);
  }
</style>
