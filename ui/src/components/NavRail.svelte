<script lang="ts">
  import { untrack } from 'svelte';
  import type { NamespaceSuggestion } from '../lib/types';
  import { listNamespaces, getAppVersion, getRailView, setRailView } from '../lib/api';
  import { clampRailWidth, defaultCollapsed, RAIL_DEFAULT_WIDTH, type RailCollapsed } from '../lib/rail-view';
  import { createPending } from '../lib/pending.svelte';
  import { tagData } from '../lib/tag-data.svelte';
  import SavedSection from './rail/SavedSection.svelte';
  import BrowseSection from './rail/BrowseSection.svelte';
  import NamespacesSection from './rail/NamespacesSection.svelte';

  interface Props {
    activeQuery: string;
    onrun: (query: string) => void;
    onerror: (message: string) => void;
  }
  let { activeQuery, onrun, onerror }: Props = $props();

  let namespaces = $state<NamespaceSuggestion[]>([]);
  const nsPending = createPending();
  let appVersion = $state<string | null>(null);
  let railWidth = $state<number>(RAIL_DEFAULT_WIDTH);
  let collapsed = $state<RailCollapsed>(defaultCollapsed());

  // Set once the user performs any interaction (drag or toggle).
  // Once set, the mount GET result is ignored to prevent clobbering user changes
  // that arrived before a slow first-load response resolved.
  let interacted = false;

  // Load persisted rail view from daemon on mount.
  $effect(() => {
    getRailView()
      .then((v) => {
        if (interacted) return;
        railWidth = clampRailWidth(v.width);
        collapsed = v.collapsed;
      })
      .catch(() => {
        // Non-fatal: keep defaults.
      });
  });

  $effect(() => {
    // #314: read the tick so a repo purge re-runs this. Namespaces are derived
    // from the tags that exist, so purging a repo that supplied a whole
    // namespace has to drop its row — nothing else re-fetches this list.
    void tagData.tick;
    // untrack: start() reads `shown` ($state); without this the effect would
    // pick up a dependency on it and the 150ms delay-timer flip would re-run
    // the effect, firing a second identical fetch.
    untrack(() => nsPending.start());
    listNamespaces()
      .then((ns) => (namespaces = ns))
      .catch((e) => {
        console.warn('listNamespaces failed', e);
        onerror("Couldn't load namespaces. Try again.");
      })
      .finally(() => nsPending.end());
  });
  $effect(() => () => nsPending.reset());

  $effect(() => {
    getAppVersion().then((v) => { appVersion = v; }).catch(() => {});
  });

  // Drag-resize state.
  let dragging = $state(false);
  let dragPointerId: number | null = null;
  let dragStartX = 0;
  let dragStartWidth = 0;

  /** Shared cleanup called by pointerup, pointercancel, and destroy-time teardown. */
  function endDrag(persist: boolean) {
    if (!dragging) return;
    dragging = false;
    dragPointerId = null;
    document.documentElement.style.userSelect = '';
    document.documentElement.style.cursor = '';
    if (persist) setRailView({ width: railWidth, collapsed }).catch(() => {});
  }

  // If the component is destroyed while a drag is in progress (e.g. Ctrl+B fires mid-drag
  // and the {#if !railHidden} block unmounts NavRail before pointerup reaches the handler),
  // clean up the global style overrides so the app doesn't stay text-unselectable.
  $effect(() => {
    return () => endDrag(false);
  });

  function onPointerDown(e: PointerEvent) {
    if (e.button !== 0) return; // left button only
    if (dragging) return; // ignore a second touch pointer landing mid-drag
    dragging = true;
    interacted = true;
    dragPointerId = e.pointerId;
    dragStartX = e.clientX;
    dragStartWidth = railWidth;
    // Prevent text selection during drag.
    document.documentElement.style.userSelect = 'none';
    document.documentElement.style.cursor = 'col-resize';
    // Capture so pointerup/pointercancel keep reaching the handle even when the
    // button is released outside the webview. Guarded: jsdom lacks
    // setPointerCapture, and a browser throws InvalidPointerId if the pointer is
    // no longer active; without capture the drag still ends on the next
    // pointerup/pointercancel delivered to the handle.
    try {
      (e.currentTarget as HTMLElement).setPointerCapture?.(e.pointerId);
    } catch {
      // non-fatal
    }
    e.preventDefault();
  }

  function onPointerMove(e: PointerEvent) {
    if (!dragging || e.pointerId !== dragPointerId) return;
    railWidth = clampRailWidth(dragStartWidth + (e.clientX - dragStartX));
  }

  function onPointerUp(e: PointerEvent) {
    if (!dragging || e.pointerId !== dragPointerId) return;
    // Persist on drag end (write once per drag gesture).
    endDrag(true);
  }

  function toggleSection(section: keyof RailCollapsed) {
    interacted = true;
    collapsed = { ...collapsed, [section]: !collapsed[section] };
    setRailView({ width: railWidth, collapsed }).catch(() => {});
  }
</script>

<nav class="rail" aria-label="navigation rail" style="width: {railWidth}px">
  <div class="rail-content">
    <SavedSection
      {activeQuery}
      {onrun}
      {onerror}
      collapsed={collapsed.saved}
      ontoggle={() => toggleSection('saved')}
    />

    <BrowseSection
      {activeQuery}
      {onrun}
      {onerror}
      collapsed={collapsed.browse}
      ontoggle={() => toggleSection('browse')}
    />

    <NamespacesSection
      {activeQuery}
      {onrun}
      {namespaces}
      collapsed={collapsed.namespaces}
      ontoggle={() => toggleSection('namespaces')}
      loading={nsPending.busy}
    />

    {#if appVersion}
      <div class="version-stamp" aria-label="app version">{appVersion}</div>
    {/if}
  </div>

  <!-- Drag handle on the right edge; pointer capture keeps tracking outside the webview. -->
  <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
  <div
    class="resize-handle"
    class:dragging
    role="none"
    onpointerdown={onPointerDown}
    onpointermove={onPointerMove}
    onpointerup={onPointerUp}
    onpointercancel={onPointerUp}
  ></div>
</nav>

<style>
  .rail {
    flex: none;
    display: flex;
    position: relative;
    background: var(--ink-800);
    border-right: 1px solid var(--line);
    min-width: 140px;
    max-width: 400px;
  }
  /* Below 450px the rail hides entirely; the gallery fills the full width.
     Auto-restores when the window widens — no toggle button needed.
     (Distinct from App.svelte's 700px breakpoint, which collapses the inspector.) */
  @media (max-width: 450px) {
    .rail {
      display: none;
    }
  }
  .rail-content {
    flex: 1;
    min-width: 0;
    overflow-y: auto;
    padding: 10px 8px;
  }
  .resize-handle {
    position: absolute;
    right: -3px;
    top: 0;
    bottom: 0;
    width: 6px;
    cursor: col-resize;
    /* Local stacking only — sits above rail content but below any overlay. */
    z-index: 1;
  }
  .resize-handle:hover,
  .resize-handle.dragging {
    background: var(--accent);
    opacity: 0.35;
  }
  .version-stamp {
    margin-top: 12px;
    padding: 0 6px 4px;
    font: 500 10px/1 var(--mono);
    color: var(--text-faint);
    user-select: none;
  }
</style>
