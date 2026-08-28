<script lang="ts">
  /** Filename search for the tag-session sheet. The status filter (§9.10) narrows
   *  a 90k-file session to one outcome bucket, but finding a *specific* file among
   *  thousands of matches is still impossible by scrolling. This box filters the
   *  virtualized sheet to rows whose filename contains the query, live as the user
   *  types. It combines with the status filter — the match count reflects rows
   *  visible after both are applied — so "the errored file called foo" is one
   *  filter click plus a few keystrokes away instead of an unreachable needle.
   *
   *  Pure/presentational: the parent owns the query state and the actual filtering
   *  (a single O(files) pass gated on a non-empty query), so this component never
   *  walks the row set itself. */
  interface Props {
    value: string;
    /** Rows matching the query within the current status filter. */
    matchCount: number;
    /** Total rows in the session (denominator for the "N of M" readout). */
    total: number;
    onchange: (v: string) => void;
  }
  let { value, matchCount, total, onchange }: Props = $props();

  let inputEl = $state<HTMLInputElement | null>(null);

  // Called by the pane's `/` shortcut so keyboard-first users can jump into the
  // filter without a mouse. select() so the cursor lands on any existing query
  // ready to overwrite. Exposed as a component instance method (bind:this).
  export function focus() {
    inputEl?.focus();
    inputEl?.select();
  }

  function onInput(e: Event) {
    onchange((e.currentTarget as HTMLInputElement).value);
  }

  // Escape clears a non-empty query (a keyboard-first way to drop the filter);
  // stopPropagation keeps it from bubbling to the pane's contextual Escape, which
  // would otherwise cancel a run or close the tab out from under the search. When
  // the query is already empty, let Escape bubble so it still closes the pane.
  function onKey(e: KeyboardEvent) {
    if (e.key !== 'Escape') return;
    if (value === '') return;
    e.preventDefault();
    e.stopPropagation();
    onchange('');
  }

  function clear() {
    onchange('');
    inputEl?.focus();
  }
</script>

<div class="search">
  <input
    bind:this={inputEl}
    type="text"
    class="search-input"
    placeholder="Filter by filename…"
    aria-label="Filter rows by filename"
    {value}
    oninput={onInput}
    onkeydown={onKey}
  />
  {#if value !== ''}
    <span class="search-count" aria-live="polite">{matchCount} of {total}</span>
    <button type="button" class="search-clear" aria-label="Clear filename filter" onclick={clear}>
      ×
    </button>
  {/if}
</div>

<style>
  .search {
    flex: none;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 5px 14px;
    background: var(--ink-800);
    border-bottom: 1px solid var(--line);
  }
  .search-input {
    flex: 1;
    min-width: 0;
    height: 24px;
    padding: 0 9px;
    background: var(--ink-900);
    color: var(--text-dim);
    border: 1px solid var(--line);
    border-radius: 7px;
    font: 500 11px/1 var(--mono);
  }
  .search-input::placeholder { color: var(--text-faint); }
  .search-input:focus-visible {
    outline: none;
    border-color: var(--accent-deep);
    color: var(--text);
  }
  .search-count {
    flex: none;
    font: 500 10px/1 var(--mono);
    color: var(--text-faint);
  }
  .search-clear {
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 22px;
    height: 22px;
    padding: 0;
    background: var(--ink-900);
    color: var(--text-mute);
    border: 1px solid var(--line);
    border-radius: 6px;
    font: 500 13px/1 var(--mono);
    cursor: pointer;
  }
  .search-clear:hover { color: var(--text-dim); }
  .search-clear:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
</style>
