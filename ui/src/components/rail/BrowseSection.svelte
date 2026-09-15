<script lang="ts">
  import { untrack } from 'svelte';
  import { getFacetCounts } from '../../lib/api';
  import type { FacetCounts } from '../../lib/types';
  import { catchup } from '../../lib/catchup.svelte';
  import { createPending } from '../../lib/pending.svelte';
  import { TYPE_ROWS, dateRows, DATE_FIELD_GROUPS } from '../../lib/facets';
  import RailRow from './RailRow.svelte';
  import SectionHeader from './SectionHeader.svelte';

  interface Props {
    activeQuery: string;
    onrun: (query: string) => void;
    collapsed: boolean;
    ontoggle: () => void;
    onerror?: (message: string) => void;
  }
  let { activeQuery, onrun, collapsed, ontoggle, onerror }: Props = $props();

  let counts = $state<FacetCounts | null>(null);
  // After the first fetch error we suppress further toasts to avoid a storm.
  // Reset on next success so a sustained outage can be reported once again.
  let firstErrorShown = false;
  // In-flight guard: skip a poll tick if a request is already pending.
  let fetching = false;
  const year = new Date().getFullYear();

  const countsPending = createPending();
  /** Idle floor between poll-driven refreshes. The health poll ticks every 5s,
   *  but the counts only move when files are imported or removed, and each
   *  request runs twelve `search_count` id-set builds on the shared read pool
   *  (spec §11 — ruled out a daemon-side cache; throttle at the caller instead).
   *  A running catch-up scan bypasses this: that is when the numbers move. */
  const IDLE_REFRESH_MS = 60_000;
  let lastFetchedAt = 0;

  async function fetchCounts() {
    if (fetching) return;
    fetching = true;
    // untrack: start() reads `shown` ($state). This is already guarded by the
    // `fetching` early-return above so no duplicate fetch can occur, but keep
    // the dependency out of the effect explicitly rather than relying on that.
    untrack(() => countsPending.start());
    try {
      const result = await getFacetCounts(year);
      counts = result;
      firstErrorShown = false; // reset so future sustained outages can be reported once
    } catch (e) {
      if (!firstErrorShown) {
        firstErrorShown = true;
        onerror?.(e instanceof Error ? e.message : 'Could not load facet counts.');
      }
      // Leave the previous counts in place on failure.
    } finally {
      fetching = false;
      lastFetchedAt = Date.now();
      countsPending.end();
    }
  }

  // Fetch on expand/mount AND whenever the health-poll tick fires (catchup.status changes).
  // Reading catchup.status subscribes this effect to poll ticks; the collapsed guard
  // keeps us from fetching while the section is hidden. The in-flight guard skips poll
  // ticks that arrive while a fetch is still pending. Never adds a new timer.
  //
  // `counts` is read via untrack(): fetchCounts() itself writes `counts`, and while a
  // catch-up scan is running (scanning === true, which bypasses the idle floor below)
  // that write must NOT be a trigger for this effect, or the fetch's own completion
  // re-fires the effect, refetches, completes, re-fires — a self-sustaining microtask
  // loop with no real poll tick involved (it starves even fake/real timers, since
  // nothing ever yields to a macrotask). Reading `counts` for its current value here
  // is still correct: we want "was this a first load," not "run again when it changes."
  $effect(() => {
    const status = catchup.status; // subscribe to health-poll ticks
    if (collapsed) return;
    const scanning = status?.running === true;
    const isFirstLoad = untrack(() => counts === null);
    if (isFirstLoad || scanning || Date.now() - lastFetchedAt >= IDLE_REFRESH_MS) {
      fetchCounts();
    }
  });
  $effect(() => () => countsPending.reset());

  /** Dot colour for each type row (stable colours, not indexed). */
  const TYPE_DOT: Record<string, string> = {
    image: 'var(--cat-peri)',
    animation: 'var(--cat-rose)',
    video: 'var(--cat-sage)',
  };
</script>

<SectionHeader label="BROWSE" {collapsed} {ontoggle} />

{#if !collapsed}
  <!-- ── Type ──────────────────────────────────────────────────────────── -->
  <div class="sub-label">type</div>

  {#each TYPE_ROWS as row (row.query)}
    <RailRow
      dotColor={TYPE_DOT[row.label] ?? 'var(--text-faint)'}
      label={row.label}
      title={row.title}
      active={activeQuery === row.query}
      count={counts?.type[row.countKey] ?? null}
      loading={counts === null && countsPending.busy}
      onclick={() => onrun(row.query)}
    />
  {/each}

  <!-- ── Date buckets ───────────────────────────────────────────────────── -->
  {#each DATE_FIELD_GROUPS as group (group.key)}
    <div class="sub-label">{group.label}</div>

    {#each dateRows(group.key, year) as row (row.query)}
      <RailRow
        dotColor="var(--text-faint)"
        label={row.label}
        active={activeQuery === row.query}
        count={counts?.[group.key]?.[row.countKey] ?? null}
        loading={counts === null && countsPending.busy}
        onclick={() => onrun(row.query)}
      />
    {/each}
  {/each}
{/if}

<style>
  .sub-label {
    margin: 10px 6px 3px;
    font: 600 9.5px/1 var(--mono);
    letter-spacing: 0.08em;
    color: var(--text-faint);
    text-transform: uppercase;
  }
</style>
