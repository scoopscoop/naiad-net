<script lang="ts">
  import { tick } from 'svelte';
  import { completeTags } from '../lib/api';
  import {
    lastToken,
    stripQuotes,
    applyCompletion,
    mergeNamespaces,
    systemHints,
    isSystemToken,
    type CompletionPick,
    type SystemHint,
  } from '../lib/completion';
  import { registerSearchFocus } from '../lib/search-focus';
  import { categories } from '../lib/categories.svelte';
  import { categoryOf, OTHER_COLOR } from '../lib/namespace';
  import { view } from '../lib/settings.svelte';
  import type { NamespaceSuggestion, TagSuggestion } from '../lib/types';
  import { contextMenu } from '../lib/context-menu.svelte';
  import { buildTagMenu } from '../lib/menu-items';
  import Icon from './Icon.svelte';
  import Spinner from './Spinner.svelte';

  interface Props {
    disabled?: boolean;
    initial?: string;
    /** Narrow toolbar (#305): the submit button drops to its glyph so the
     *  field keeps as much of the remaining width as possible. */
    compact?: boolean;
    onsearch: (q: string) => void;
    /** Open a new gallery tab searching for a tag (suggestion-row catalog menu). */
    onsearchtag: (tag: string) => void;
  }
  let { disabled = false, initial = '', compact = false, onsearch, onsearchtag }: Props = $props();

  let query = $state('');
  let nsSuggestions = $state<NamespaceSuggestion[]>([]);
  let tagSuggestions = $state<TagSuggestion[]>([]);
  let sysHints = $state<SystemHint[]>([]);
  let open = $state(false);
  let highlight = $state(-1);
  let busy = $state(false);
  let inputEl: HTMLInputElement;

  type Row =
    | { kind: 'namespace'; namespace: string; count: number }
    | { kind: 'tag'; namespace: string; subtag: string; count: number; alias_source?: string | null }
    | { kind: 'system'; insert: string; label: string; hint: string; space: boolean };

  const rows = $derived<Row[]>([
    ...sysHints.map((h): Row => ({ kind: 'system', ...h })),
    ...nsSuggestions.map(
      (n): Row => ({ kind: 'namespace', namespace: n.namespace, count: n.tag_count }),
    ),
    ...tagSuggestions.map(
      (t): Row => ({ kind: 'tag', namespace: t.namespace, subtag: t.subtag, count: t.count, alias_source: t.alias_source }),
    ),
  ]);

  let debounceId: ReturnType<typeof setTimeout> | undefined;
  let controller: AbortController | undefined;
  let graceId: ReturnType<typeof setTimeout> | undefined;

  $effect(() => {
    query = initial;
  });

  $effect(() => {
    registerSearchFocus(() => inputEl?.focus());
    return () => registerSearchFocus(null);
  });

  // Nothing scheduled may outlive the component: a debounce firing after
  // teardown would issue a request for a dropdown that no longer exists.
  $effect(() => () => {
    clearTimeout(debounceId);
    clearTimeout(graceId);
    controller?.abort();
  });

  const categoryNamespaceList = $derived(
    categories.list.flatMap((c) => c.namespaces).filter((ns) => ns !== ''),
  );

  // Suggestion rows use onmousedown + e.preventDefault() to prevent focus steal,
  // so clicking a row never blurs the input.  onblur fires only on Tab-away or
  // click-outside — both cases should close immediately, no timeout needed.
  //
  // closeDropdown() cancels only work already started. It deliberately leaves a
  // pending debounce alone, because it also runs on the error path of a request
  // the user has already typed past: killing that debounce would strand the
  // newer token with no suggestions. Use dismiss() for user-driven closes.
  function closeDropdown() {
    open = false;
    highlight = -1;
    nsSuggestions = [];
    tagSuggestions = [];
    sysHints = [];
    controller?.abort();
    clearTimeout(graceId);
    busy = false;
  }

  // The user is done with the dropdown (blur, Escape, submit): drop the
  // scheduled completion pass too. Without this, a token typed within 120ms of
  // leaving the field still ran afterwards and reopened the list over the
  // gallery — visibly so for `system:` hints, which need no request to render
  // and so were never covered by the abort above (#309).
  function dismiss() {
    clearTimeout(debounceId);
    debounceId = undefined;
    closeDropdown();
  }

  async function refresh(token: string) {
    controller?.abort();
    clearTimeout(graceId);
    // Quotes are phrase delimiters, not literal characters: `"some` queries as
    // `some` so multi-word tags are discoverable through typeahead (#49).
    const fragment = stripQuotes(token);
    if (fragment === '') {
      closeDropdown();
      return;
    }
    // A `system:` token replaces the dropdown with predicate hints and skips
    // the tag request (no tag can match it, even once the user is past the
    // predicate name); stale tag rows and the spinner are cleared so backspacing
    // from a real tag into `sys` shows hints alone (#283).
    if (isSystemToken(fragment)) {
      controller = undefined;
      sysHints = systemHints(fragment);
      nsSuggestions = [];
      tagSuggestions = [];
      busy = false;
      open = sysHints.length > 0;
      highlight = -1;
      return;
    }
    sysHints = [];
    const ac = new AbortController();
    controller = ac;
    // Grace period: only paint the spinner if the request is still in-flight
    // after 150ms. Warm-cache responses resolve in < 150ms and never flicker.
    // The `controller === ac` guard prevents a stale grace from painting for a
    // request that has already been superseded.
    graceId = setTimeout(() => { if (controller === ac) busy = true; }, 150);
    let res;
    try {
      res = await completeTags(fragment, 20, ac.signal, view.completionMatch);
    } catch {
      // Identity guard: only clear busy/graceId for the current request.
      // A stale request rejecting must not disturb the newer in-flight spinner.
      if (controller === ac) {
        clearTimeout(graceId);
        busy = false;
      }
      if (!ac.signal.aborted) closeDropdown();
      return;
    }
    if (ac.signal.aborted) return;
    if (controller === ac) {
      clearTimeout(graceId);
      busy = false;
    }
    const wantNs = !fragment.includes(':');
    nsSuggestions = wantNs
      ? mergeNamespaces(fragment, res.namespaces, categoryNamespaceList)
      : [];
    tagSuggestions = res.tags;
    open = nsSuggestions.length + tagSuggestions.length > 0;
    highlight = -1;
  }

  function onInput() {
    clearTimeout(debounceId);
    debounceId = undefined;
    if (query === '') {
      // Native ✕ or manual delete to empty → behave like Enter on an empty query.
      closeDropdown();
      onsearch('');
      return;
    }
    const { token } = lastToken(query);
    // Clearing the handle as the pass starts keeps `debounceId` an honest
    // "a completion pass is scheduled" flag for dismiss() and Escape.
    debounceId = setTimeout(() => { debounceId = undefined; refresh(token); }, 120);
  }

  function submit() {
    dismiss();
    onsearch(query);
  }

  async function complete(row: Row) {
    const pick: CompletionPick =
      row.kind === 'namespace'
        ? { kind: 'namespace', namespace: row.namespace }
        : row.kind === 'system'
          ? { kind: 'system', insert: row.insert, space: row.space }
          : { kind: 'tag', namespace: row.namespace, subtag: row.subtag };
    query = applyCompletion(query, pick);
    if (row.kind === 'namespace') {
      // Keep choosing: load subtag suggestions for the new `ns:` token.
      await tick();
      inputEl?.focus();
      refresh(lastToken(query).token);
    } else {
      closeDropdown();
      inputEl?.focus();
    }
  }

  function onKeydown(e: KeyboardEvent) {
    if (e.key === 'ArrowDown') {
      e.preventDefault();
      if (!open && rows.length > 0) {
        open = true;
        highlight = 0;
      } else if (rows.length > 0) {
        highlight = (highlight + 1) % rows.length;
      }
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      if (rows.length > 0) highlight = (highlight - 1 + rows.length) % rows.length;
    } else if (e.key === 'Escape') {
      // Escape always cancels completion work, including a debounce pending
      // from the keystroke just typed. It only swallows the key when something
      // is actually showing, so with a quiet dropdown the browser's native
      // "clear the search field" still runs.
      if (open || busy) e.preventDefault();
      dismiss();
    } else if (e.key === 'Tab') {
      if (open && highlight >= 0) {
        e.preventDefault();
        complete(rows[highlight]);
      }
    } else if (e.key === 'Enter') {
      // With a highlight, complete and swallow the keystroke; otherwise let the
      // form's submit handler run (submit()).
      if (open && highlight >= 0) {
        e.preventDefault();
        complete(rows[highlight]);
      }
    }
  }

  function dotColor(row: { namespace: string; subtag: string }): string {
    return categoryOf(fullTag(row), categories.list)?.color ?? OTHER_COLOR;
  }

  function rowKey(row: Row): string {
    return row.kind === 'namespace'
      ? `ns:${row.namespace}`
      : row.kind === 'system'
        ? `system:${row.insert}`
        : `tag:${row.namespace}:${row.subtag}`;
  }

  function fullTag(row: { namespace: string; subtag: string }): string {
    return row.namespace ? `${row.namespace}:${row.subtag}` : row.subtag;
  }

  function rowContext(e: MouseEvent, row: Row) {
    if (row.kind !== 'tag') { e.preventDefault(); return; } // namespace rows get no menu
    e.preventDefault();
    const tag = fullTag(row);
    const items = buildTagMenu(tag, 'both', 'catalog', false, {
      onSearch: () => onsearchtag(tag),
      onCopy: () => {
        void navigator.clipboard?.writeText(tag).catch(() => {});
      },
    });
    contextMenu.openAt({ x: e.clientX, y: e.clientY }, items, inputEl);
  }
</script>

<div
  class="search"
  class:dim={disabled}
  class:compact
>
  <form onsubmit={(e) => { e.preventDefault(); submit(); }}>
    <span class="field">
      <span class="glass"><Icon name="search" size={14} /></span>
      <input
        bind:this={inputEl}
        bind:value={query}
        type="search"
        placeholder="search tags…"
        aria-label="search"
        role="combobox"
        aria-expanded={open}
        aria-haspopup="listbox"
        aria-autocomplete="list"
        aria-controls="tag-suggest-list"
        aria-activedescendant={highlight >= 0 ? `tag-suggest-${highlight}` : undefined}
        {disabled}
        oninput={onInput}
        onkeydown={onKeydown}
        onblur={dismiss}
      />
      {#if busy}<Spinner size={12} />{/if}
    </span>
    <!-- Compact drops the word, not the control: the button stays a real,
         focusable submit at the same height, labelled for assistive tech. -->
    <button
      type="submit"
      class:icon={compact}
      aria-label={compact ? 'run search' : undefined}
      {disabled}
    >
      {#if compact}<Icon name="search" size={14} />{:else}Search{/if}
    </button>
  </form>

  {#if open && rows.length > 0}
    <ul class="suggest" class:stale={busy} id="tag-suggest-list" role="listbox">
      {#each rows as row, i (rowKey(row))}
        <li
          id={`tag-suggest-${i}`}
          role="option"
          aria-selected={i === highlight}
          class:active={i === highlight}
          onmousedown={(e) => { if (e.button !== 0) return; e.preventDefault(); complete(row); }}
          oncontextmenu={(e) => rowContext(e, row)}
        >
          {#if row.kind === 'namespace'}
            <span class="ns">{row.namespace}:</span>
            <span class="count">{row.count.toLocaleString()} tags</span>
          {:else if row.kind === 'system'}
            <span class="ns">{row.label}</span>
            <span class="count">{row.hint}</span>
          {:else}
            <span class="dot" style:background={dotColor(row)}></span>
            {#if view.showAliasSource && row.alias_source}
              <span class="sr">alias:</span>
              <span class="alias-src">{row.alias_source}</span>
              <span class="alias-arrow" aria-hidden="true">→</span>
            {/if}
            <span class="tag">{row.namespace ? `${row.namespace}:${row.subtag}` : row.subtag}</span>
            <span class="count">{row.count.toLocaleString()}</span>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}

  <!-- Live region: announced by screen readers when completion is in progress.
       Placed outside the listbox so result-set changes are not also read as
       status updates. The combobox ARIA contract on the input is unchanged. -->
  <span class="sr" role="status">{busy ? 'loading suggestions' : ''}</span>
</div>

<style>
  .search {
    position: relative;
    /* min-width:0 is the whole of #305: without it the flex item is floored at
       the input's min-content width (~190px) plus the submit button, so the bar
       overflowed its column and pushed Settings out of reach. */
    flex: 1 1 0;
    /* A floor low enough to still fit on one row in the compact toolbar, but
       high enough that when the bar does wrap the field lands on its own row
       with a usable width instead of collapsing to a few pixels (#305). */
    min-width: 96px;
    max-width: 640px;
  }
  .search.dim {
    opacity: 0.55;
  }
  form {
    display: flex;
    gap: 0.5rem;
  }
  .field {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 9px;
    height: 32px;
    padding: 0 12px;
    background: var(--ink-900);
    border: 1px solid var(--line-soft);
    border-radius: 8px;
  }
  /* Chrome around the input costs ~47px before a character is typed; compact
     trims the padding and gap so the shrinking field spends its width on text
     (#305). The field's own box — ground, border, radius — is untouched. */
  .search.compact .field {
    gap: 6px;
    padding: 0 8px;
  }
  .field:focus-within {
    border-color: var(--accent);
  }
  .glass {
    flex: none;
    display: flex;
    align-items: center;
    color: var(--accent);
  }
  .field input[type='search'] {
    flex: 1;
    min-width: 0;
    border: 0;
    background: transparent;
    color: var(--text);
    font: 13px/1 var(--mono);
    outline: none;
  }
  .field input::placeholder {
    color: var(--text-mute);
  }
  button {
    flex: none;
    height: 32px;
    padding: 0 14px;
    border: 0;
    border-radius: 8px;
    background: var(--accent-grad);
    color: var(--on-accent);
    font-weight: 600;
    cursor: pointer;
  }
  button.icon {
    width: 32px;
    padding: 0;
    display: inline-flex;
    align-items: center;
    justify-content: center;
  }
  button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .suggest {
    position: absolute;
    top: calc(100% + 4px);
    left: 0;
    right: 0;
    z-index: 20;
    margin: 0;
    padding: 4px;
    list-style: none;
    max-height: 320px;
    overflow-y: auto;
    background: var(--ink-900);
    border: 1px solid var(--line-soft);
    border-radius: 8px;
    box-shadow: var(--shadow-popover);
    transition: opacity 0.15s;
  }
  .suggest.stale {
    opacity: 0.7;
  }
  .suggest li {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 8px;
    border-radius: 6px;
    cursor: pointer;
    font: 13px/1 var(--mono);
    color: var(--text);
  }
  .suggest li.active {
    background: var(--ink-750);
  }
  .dot {
    flex: none;
    width: 8px;
    height: 8px;
    border-radius: 50%;
  }
  .ns {
    color: var(--accent);
  }
  .tag {
    flex: 1;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .count {
    margin-left: auto;
    color: var(--text-faint);
    font-size: 11px;
  }
  .alias-src {
    color: var(--text-faint);
    font-size: 11px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    max-width: 12em;
  }
  .alias-arrow {
    color: var(--text-faint);
    white-space: nowrap;
    flex: none;
  }
  .sr {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
</style>
