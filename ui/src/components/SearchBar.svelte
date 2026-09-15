<script lang="ts">
  import type { ScanSummary } from '../lib/types';
  import type { GallerySort } from '../lib/gallery-sort';
  import GallerySortMenu from './GallerySortMenu.svelte';
  import SettingsPanel from './SettingsPanel.svelte';
  import TagSearchInput from './TagSearchInput.svelte';
  import Spinner from './Spinner.svelte';
  import { LEVEL_MIN, LEVEL_MAX } from '../lib/settings.svelte';
  import { savedSearches } from '../lib/saved-searches.svelte';
  import { elapsedLabel } from '../lib/elapsed';

  interface Props {
    count: number;
    selectedCount?: number;
    /** Zoom level: thumbs per row, LEVEL_MAX (16, min zoom) .. LEVEL_MIN (2, max zoom). */
    level: number;
    sort: GallerySort;
    disabled?: boolean;
    loading?: boolean;
    tabId: number;
    query: string;
    onsearch: (q: string) => void;
    onsearchtag: (tag: string) => void;
    onzoom: (level: number) => void;
    onsort: (sort: GallerySort) => void;
    onimported: (summary: ScanSummary) => void;
    onremoved: () => void;
    onrescope: () => void;
    /** Forwarded to SettingsPanel: the attached repo set changed (#298). */
    onreposchanged: () => void;
    onerror: (message: string) => void;
  }

  let {
    count,
    selectedCount = 0,
    level,
    sort,
    disabled = false,
    loading = false,
    tabId,
    query,
    onsearch,
    onsearchtag,
    onzoom,
    onsort,
    onimported,
    onremoved,
    onrescope,
    onreposchanged,
    onerror,
  }: Props = $props();

  /** Below this toolbar width the full layout cannot fit its controls, so they
   *  overflow the centre column and end up under the inspector (#305). The
   *  threshold is measured against the *bar*, not the window: what squeezes the
   *  toolbar is the rail and inspector, and at 1000px wide with both open the
   *  bar gets ~557px. It is set for the worst case — a pinned query and a
   *  selection readout — so the layout does not flip as those come and go. */
  const COMPACT_BELOW = 900;

  let barEl = $state<HTMLElement>();
  let compact = $state(false);

  $effect(() => {
    const el = barEl;
    if (!el) return;
    const measure = () => (compact = el.clientWidth > 0 && el.clientWidth < COMPACT_BELOW);
    measure();
    // jsdom has no ResizeObserver; the one measure above still settles the
    // initial state, which is what component tests assert.
    if (typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  });

  const trimmed = $derived(query.trim());
  const isSaved = $derived(savedSearches.list.some((s) => s.query === trimmed));
  const showPin = $derived(trimmed !== '');

  // Ensure the saved-searches list is loaded even when the rail is hidden.
  $effect(() => {
    void savedSearches.ensureLoaded().catch(() => {
      // Silent — the pin state will just appear unsaved until the daemon is up.
    });
  });

  /** Elapsed-time cue past a threshold: a heavy query on a 100k-file library
   *  can run several seconds, and past ~5s the static spinner reads as hung.
   *  Ticks once a second only while `loading` is true — the interval starts
   *  when loading flips true and is cleared when it flips false or on
   *  destroy, so none runs while idle. `elapsedLabel` is shared with
   *  ActivityIndicator and ImageStage (lib/elapsed.ts) — same readout
   *  everywhere. */
  const ELAPSED_CUE_MS = 5000;
  let elapsedMs = $state(0);

  $effect(() => {
    // Tracked so a tab switch or a new query fired on the same tab restarts
    // the clock, even though `loading` (refcounted per tab, see App.svelte)
    // can stay continuously true across the boundary — e.g. switching from
    // one loading tab to another loading tab, or firing an overlapping
    // second search. Mirrors ImageStage's file.hash tracking.
    tabId;
    query;
    if (!loading) {
      elapsedMs = 0;
      return;
    }
    const startedAt = Date.now();
    elapsedMs = 0;
    const timer = setInterval(() => {
      elapsedMs = Date.now() - startedAt;
    }, 1000);
    return () => clearInterval(timer);
  });

  /** Visible-only readout, not part of the live region below: the raw
   *  seconds tick every 1s, and re-announcing it that often would drown the
   *  screen-reader user in noise for the whole search. */
  const elapsedText = $derived(elapsedMs >= ELAPSED_CUE_MS ? `· ${elapsedLabel(elapsedMs)}` : '');

  /** Live region text: transition-only ("" → "searching" → ""). It must NOT
   *  include the ticking elapsed time — that would requeue a new announcement
   *  every second for the whole search, exactly the noise this region exists
   *  to avoid (see the comment above the `.sr` span). */
  const srStatus = $derived(loading ? 'searching' : '');

  async function togglePin() {
    if (!trimmed) return;
    try {
      await savedSearches.toggle(trimmed);
    } catch {
      onerror("Couldn't save search. Try again.");
    }
  }
</script>

<header class="bar" class:dim={disabled} class:compact bind:this={barEl}>
  {#key tabId}
    <TagSearchInput {disabled} {compact} {onsearch} {onsearchtag} initial={query} />
  {/key}
  {#if showPin}
    <button
      type="button"
      class="pin"
      class:saved={isSaved}
      aria-pressed={isSaved}
      aria-label={isSaved ? 'unpin current search' : 'pin current search'}
      onclick={togglePin}
    >pin</button>
  {/if}
  <GallerySortMenu {sort} {compact} disabled={disabled} onchange={onsort} />

  <!-- The selection readout is the widest thing here, so compact drops the
       trailing word and the spaces around the slash. `title` keeps the long
       form one hover away; the visible ratio is unchanged. -->
  <span
    class="count"
    title={selectedCount > 0 && compact
      ? `${selectedCount.toLocaleString()} of ${count.toLocaleString()} selected`
      : undefined}
  >
    {#if loading}
      <Spinner size={12} />
      {#if !compact}searching{/if}
      <span class="elapsed">{elapsedText}</span>
    {:else if selectedCount > 0}
      {#if compact}
        <!-- One flex child, so the bar's 6px gap cannot open up around the
             slash and read as "12,345 / 48,123" again. -->
        <span class="ratio"><b>{selectedCount.toLocaleString()}</b>/{count.toLocaleString()}</span>
      {:else}
        <b>{selectedCount.toLocaleString()}</b> / {count.toLocaleString()} selected
      {/if}
    {:else}
      <b>{count.toLocaleString()}</b> files
    {/if}
  </span>
  <!-- A live region of its own, present from first render so the transition into
       "searching" is announced. Keeping it off .count stops every search result
       and every selection change from being read out as a status update. Text
       stays transition-only (never includes the ticking elapsed time) — see
       srStatus above. -->
  <span class="sr" role="status">{srStatus}</span>

  <!-- The slider runs over the level range but inverted (right = zoom in =
       fewer thumbs per row), so it feels like the old pixel slider. The same
       reflection maps both directions: slider = LEVEL_MIN + LEVEL_MAX - level. -->
  <label class="zoom">
    <!-- The visible word goes in compact; `aria-label` on the input carries the
         name either way, so the control is never left unnamed. -->
    {#if !compact}zoom{/if}
    <input
      type="range"
      min={LEVEL_MIN}
      max={LEVEL_MAX}
      step="1"
      value={LEVEL_MIN + LEVEL_MAX - level}
      aria-label="zoom"
      aria-valuetext="{level} per row"
      oninput={(e) => onzoom(LEVEL_MIN + LEVEL_MAX - Number(e.currentTarget.value))}
    />
  </label>

  <SettingsPanel {onimported} {onremoved} {onrescope} {onreposchanged} />
</header>

<style>
  .bar {
    display: flex;
    align-items: center;
    gap: 0.9rem;
    /* Backstop for widths past what the compact tier can absorb — a rail
       dragged to its 400px maximum in a 1000px window, say. Wrapping to a
       second row keeps every control visible and clickable instead of pushing
       Settings out under the inspector (#305). The bar stays exactly 48px and
       one row at every width the compact tier covers, so this never fires in
       normal use. */
    flex-wrap: wrap;
    min-height: 48px;
    padding: 0 14px;
    background: var(--ink-750);
    border-bottom: 1px solid var(--line);
  }
  /* Compact: tighter rhythm, same controls, still one row. Nothing is removed
     — Settings, zoom, sort, the count and the field all stay operable (#305). */
  .bar.compact {
    gap: 0.5rem;
    padding: 0 10px;
  }
  .bar.compact .zoom input {
    width: 84px;
  }
  .pin {
    flex: none;
    border: 0;
    background: transparent;
    color: var(--text-faint);
    font: 500 11px/1 var(--mono);
    cursor: pointer;
    padding: 0 2px;
    letter-spacing: 0;
  }
  .pin:hover {
    color: var(--accent);
  }
  .pin.saved {
    color: var(--accent);
  }
  .pin:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .count {
    flex: none;
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font: 500 12px/1 var(--mono);
    color: var(--text-faint);
    white-space: nowrap;
  }
  .count b {
    font-weight: 500;
    color: var(--text-mute);
  }
  .count .ratio {
    white-space: nowrap;
  }
  .elapsed {
    /* Always rendered while loading (content empty until 5s) with a fixed
       min-width sized for the widest common case, "· 1m 34s" (8 ch) — so the
       readout appearing at 5s reserves its space up front instead of
       shifting the zoom slider / search input when it pops in. */
    display: inline-block;
    min-width: 9ch;
    color: var(--text-mute);
    font: 600 11px/1 var(--mono);
    white-space: nowrap;
  }
  .sr {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
  .zoom {
    flex: none;
    display: inline-flex;
    align-items: center;
    gap: 0.4rem;
    font: 500 11px/1 var(--mono);
    color: var(--text-faint);
  }
  .zoom input {
    accent-color: var(--accent);
  }
  .zoom input:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  /* Dim only the secondary controls on a detail tab; the search affordance dims
     itself, and the settings modal must not be faded (see #25). */
  .bar.dim .count,
  .bar.dim .zoom {
    opacity: 0.55;
  }
</style>
