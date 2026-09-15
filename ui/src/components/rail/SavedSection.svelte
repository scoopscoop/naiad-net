<script lang="ts">
  import { savedSearches } from '../../lib/saved-searches.svelte';
  import { loadSaved } from '../../lib/rail-saved';
  import { listSavedSearches, createSavedSearch } from '../../lib/api';
  import { runImport, makeDefaultDeps } from '../../lib/rail-import';
  import RailRow from './RailRow.svelte';
  import SectionHeader from './SectionHeader.svelte';
  import Spinner from '../Spinner.svelte';

  interface Props {
    activeQuery: string;
    onrun: (query: string) => void;
    collapsed: boolean;
    ontoggle: () => void;
    onerror: (message: string) => void;
  }
  let { activeQuery, onrun, collapsed, ontoggle, onerror }: Props = $props();

  /** Write in flight for the "+ pin" control (no row exists yet to key off). */
  let pinBusy = $state(false);

  /** Write in flight per saved-search id, keyed like NotesPanel's `rowBusy`
   *  (NotesPanel.svelte:29) so the guard and the spinner share one source of
   *  truth. A row can be busy from its own unpin, or from a reorder that
   *  involves it (both swapped ids are marked). Any second click on the same
   *  id while it's set is a no-op — writes go through the daemon's single
   *  writer mutex, which a large import can hold for seconds. */
  let rowBusy = $state<Record<number, 'unpin' | 'move'>>({});

  function rowBusyLabel(id: number): string {
    return rowBusy[id] === 'unpin' ? 'removing search…' : 'reordering…';
  }

  /** Purely structural — boundary only. RailRow renders this as native
   *  `disabled`, so folding `busy` in here would natively-disable the very
   *  arrow the user just activated, and a real browser blurs a button that
   *  goes disabled under the pointer/keyboard that's driving it. The busy
   *  case is carried instead by the `busy` prop (RailRow's aria-disabled +
   *  click guard) and by moveUp/moveDown's own swap-partner re-checks below,
   *  so a stale-looking enabled arrow on a neighbor still can't double-fire. */
  function canMoveUp(i: number): boolean {
    return i > 0;
  }
  function canMoveDown(i: number): boolean {
    return i < savedSearches.list.length - 1;
  }

  const CAT_VARS = ['--cat-rose', '--cat-sage', '--cat-peri', '--cat-butter', '--cat-lilac', '--cat-sky'];
  function dot(i: number): string {
    return `var(${CAT_VARS[i % CAT_VARS.length]})`;
  }

  const canPin = $derived(
    activeQuery.trim() !== '' && !savedSearches.list.some((s) => s.query === activeQuery.trim()),
  );

  // On mount: run the one-time localStorage import (silent), then refresh.
  $effect(() => {
    const deps = makeDefaultDeps(loadSaved, listSavedSearches, createSavedSearch);
    runImport(deps)
      .catch(() => {
        // Silent — leave the localStorage key for retry.
      })
      .then(() => savedSearches.refresh())
      .catch((e) => {
        onerror("Couldn't load saved searches. Try again.");
        console.warn('savedSearches.refresh failed', e);
      });
  });

  async function pinCurrent() {
    const q = activeQuery.trim();
    if (!q || pinBusy) return;
    pinBusy = true;
    try {
      await savedSearches.create(q, q);
    } catch (e) {
      onerror("Couldn't save search. Try again.");
      console.warn('pinCurrent failed', e);
    } finally {
      pinBusy = false;
    }
  }

  async function unpin(id: number) {
    if (rowBusy[id]) return;
    rowBusy[id] = 'unpin';
    try {
      await savedSearches.remove(id);
    } catch (e) {
      onerror("Couldn't remove saved search. Try again.");
      console.warn('unpin failed', e);
    } finally {
      delete rowBusy[id];
    }
  }

  async function moveUp(i: number) {
    const list = savedSearches.list;
    if (i === 0) return;
    const aId = list[i - 1].id;
    const bId = list[i].id;
    if (rowBusy[aId] || rowBusy[bId]) return;
    const ids = list.map((s) => s.id);
    [ids[i - 1], ids[i]] = [ids[i], ids[i - 1]];
    rowBusy[aId] = 'move';
    rowBusy[bId] = 'move';
    try {
      await savedSearches.reorder(ids);
    } catch (e) {
      onerror("Couldn't reorder saved searches. Try again.");
      console.warn('moveUp failed', e);
    } finally {
      delete rowBusy[aId];
      delete rowBusy[bId];
    }
  }

  async function moveDown(i: number) {
    const list = savedSearches.list;
    if (i >= list.length - 1) return;
    const aId = list[i].id;
    const bId = list[i + 1].id;
    if (rowBusy[aId] || rowBusy[bId]) return;
    const ids = list.map((s) => s.id);
    [ids[i], ids[i + 1]] = [ids[i + 1], ids[i]];
    rowBusy[aId] = 'move';
    rowBusy[bId] = 'move';
    try {
      await savedSearches.reorder(ids);
    } catch (e) {
      onerror("Couldn't reorder saved searches. Try again.");
      console.warn('moveDown failed', e);
    } finally {
      delete rowBusy[aId];
      delete rowBusy[bId];
    }
  }
</script>

<SectionHeader label="SAVED" {collapsed} {ontoggle}>
  {#snippet right()}
    {#if canPin && !collapsed}
      {#if pinBusy}
        <span class="pin-busy" role="status">
          <Spinner size={12} />
          <span class="sr">saving search…</span>
        </span>
      {/if}
      <button
        type="button"
        class="pin"
        onclick={pinCurrent}
        aria-label="pin current search"
        aria-disabled={pinBusy}
      >+ pin</button>
    {/if}
  {/snippet}
</SectionHeader>

{#if !collapsed}
  <RailRow
    dotColor="var(--text-faint)"
    label="all media"
    active={activeQuery === ''}
    onclick={() => onrun('')}
  />
  {#each savedSearches.list as s, i (s.id)}
    <div class="row-slot">
      <RailRow
        dotColor={dot(i)}
        label={s.name}
        active={activeQuery === s.query}
        removable={true}
        removeLabel={`unpin ${s.name}`}
        movable={true}
        canMoveUp={canMoveUp(i)}
        canMoveDown={canMoveDown(i)}
        busy={!!rowBusy[s.id]}
        onclick={() => onrun(s.query)}
        onremove={() => unpin(s.id)}
        onmoveup={() => moveUp(i)}
        onmovedown={() => moveDown(i)}
      />
      {#if rowBusy[s.id]}
        <span class="row-busy" role="status">
          <Spinner size={12} />
          <span class="sr">{rowBusyLabel(s.id)} {s.name}</span>
        </span>
      {/if}
    </div>
  {/each}
{/if}

<style>
  .pin {
    border: 0;
    background: transparent;
    color: var(--text-faint);
    font: 500 10px/1 var(--mono);
    cursor: pointer;
    letter-spacing: 0;
  }
  .pin:hover {
    color: var(--accent);
  }
  .pin:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .pin[aria-disabled='true'] {
    opacity: 0.5;
    cursor: default;
  }
  .pin-busy {
    display: inline-flex;
    align-items: center;
    margin-right: 4px;
  }
  .row-slot {
    display: flex;
    align-items: center;
  }
  .row-slot > :global(.row-wrap) {
    flex: 1;
    min-width: 0;
  }
  .row-busy {
    flex: none;
    display: inline-flex;
    align-items: center;
    margin-left: 4px;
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
